//! Pruebas de la capa de cambios: modelo de propiedades, lectura combinada, modo de solo lectura,
//! memoria acotada, fichero de cambios (incluido fuzzing del lector) y exportación.

use std::collections::HashSet;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_io::resilient::{read_range, OnError, ReadPolicy};
use mr_io::{Allocation, BlockDevice, FaultyDevice, MemDevice, SectorState};

use crate::format::{self, FileError, Header, RawSet};
use crate::mode::test_guard;
use crate::{
    ChangeError, ChangeLayer, CombinedState, ExportOptions, Limits, WriteOp, MAX_WRITE_BYTES,
};

const SS: usize = 512;
const SECTORS: u64 = 48;
const TRAIL: usize = 100;
const BAD: [u64; 3] = [5, 17, 18];
const SPARSE: (u64, u64) = (30, 4);

fn xorshift(seed: u64) -> impl FnMut() -> u64 {
    let mut x = seed.max(1);
    move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    }
}

/// Contenido del origen: byte `i` = `(i * 7 + i / 512) as u8`, ceros en la región dispersa.
fn base_bytes() -> Vec<u8> {
    let mut d: Vec<u8> = (0..SECTORS as usize * SS + TRAIL)
        .map(|i| (i * 7 + i / SS) as u8)
        .collect();
    let (s, n) = SPARSE;
    d[s as usize * SS..(s + n) as usize * SS].fill(0);
    d
}

fn source() -> Arc<dyn BlockDevice> {
    Arc::new(
        FaultyDevice::new(MemDevice::new(base_bytes(), SS as u32).unwrap())
            .with_bad(BAD)
            .with_sparse(SPARSE.0, SPARSE.1),
    )
}

fn clean_source() -> Arc<dyn BlockDevice> {
    Arc::new(MemDevice::new(base_bytes(), SS as u32).unwrap())
}

fn fill_policy() -> ReadPolicy {
    ReadPolicy {
        on_error: OnError::FillAndContinue,
        retries: 0,
        ..ReadPolicy::default()
    }
}

fn source_state(lba: u64) -> SectorState {
    if BAD.contains(&lba) {
        SectorState::Unreadable
    } else if (SPARSE.0..SPARSE.0 + SPARSE.1).contains(&lba) {
        SectorState::Sparse
    } else {
        SectorState::Read
    }
}

/// Publica como lo haría `create_output`: temporal en el mismo directorio y renombrado.
fn save_to(layer: &mut ChangeLayer, target: &Path) -> crate::Result<crate::SaveReport> {
    let tmp = target.with_extension("tmpsave");
    let f = std::fs::File::create(&tmp)?;
    let t = target.to_path_buf();
    layer.save(BufWriter::new(f), move |w| {
        let f = w.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &t)?;
        Ok(t)
    })
}

// ---------------------------------------------------------------------------------------------
// Modelo de propiedades
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct Snap {
    data: Vec<u8>,
    written: Vec<bool>,
}

struct Model {
    base: Vec<u8>,
    snaps: Vec<Snap>,
    cursor: usize,
    points: Vec<(String, usize)>,
}

impl Model {
    fn new() -> Self {
        let n = SECTORS as usize * SS;
        Self {
            base: base_bytes(),
            snaps: vec![Snap {
                data: vec![0; n],
                written: vec![false; n],
            }],
            cursor: 0,
            points: Vec::new(),
        }
    }

    fn cur(&self) -> &Snap {
        &self.snaps[self.cursor]
    }

    fn write(&mut self, off: usize, bytes: &[u8]) {
        self.snaps.truncate(self.cursor + 1);
        let mut s = self.cur().clone();
        s.data[off..off + bytes.len()].copy_from_slice(bytes);
        s.written[off..off + bytes.len()].fill(true);
        self.snaps.push(s);
        let c = self.cursor;
        self.points.retain(|p| p.1 <= c);
        self.cursor += 1;
    }

    /// (algún byte escrito, todos escritos) del sector `lba`.
    fn sector_written(snap: &Snap, lba: u64) -> (bool, bool) {
        let w = &snap.written[lba as usize * SS..(lba as usize + 1) * SS];
        (w.iter().any(|&x| x), w.iter().all(|&x| x))
    }

    /// Lectura exacta esperada: `None` si algún byte no escrito cae en un sector ilegible.
    fn read_at(&self, off: usize, len: usize) -> Option<Vec<u8>> {
        let s = self.cur();
        let mut out = Vec::with_capacity(len);
        for i in off..off + len {
            if i < s.written.len() && s.written[i] {
                out.push(s.data[i]);
            } else {
                if BAD.contains(&((i / SS) as u64)) {
                    return None;
                }
                out.push(self.base[i]);
            }
        }
        Some(out)
    }

    fn mapped(&self, lba: u64, count: u64) -> (Vec<u8>, Vec<CombinedState>) {
        let s = self.cur();
        let mut data = Vec::new();
        let mut st = Vec::new();
        for l in lba..lba + count {
            let src_state = source_state(l);
            let (any, all) = Self::sector_written(s, l);
            for k in 0..SS {
                let i = l as usize * SS + k;
                data.push(if s.written[i] {
                    s.data[i]
                } else {
                    match src_state {
                        SectorState::Unreadable => b"BAD!"[k % 4],
                        SectorState::Sparse => 0,
                        _ => self.base[i],
                    }
                });
            }
            st.push(if !any {
                CombinedState::Source(src_state)
            } else if all || src_state.is_trustworthy() {
                CombinedState::Modified
            } else {
                CombinedState::ModifiedOverFill(src_state)
            });
        }
        (data, st)
    }

    fn modified_sectors(&self) -> u64 {
        (0..SECTORS)
            .filter(|&l| Self::sector_written(self.cur(), l).0)
            .count() as u64
    }
}

fn check(layer: &ChangeLayer, m: &Model, rng: &mut impl FnMut() -> u64) {
    let size = SECTORS as usize * SS + TRAIL;
    for _ in 0..4 {
        let off = (rng() % size as u64) as usize;
        let len = (1 + (rng() % 2000) as usize).min(size - off);
        let mut buf = vec![0u8; len];
        let got = layer.read_at(off as u64, &mut buf).ok().map(|_| buf);
        assert_eq!(got, m.read_at(off, len), "read_at({off}, {len})");
    }
    let lba = rng() % SECTORS;
    let count = 1 + rng() % (SECTORS - lba);
    let (d, s) = layer.read_mapped(lba, count, &fill_policy()).unwrap();
    let (md, ms) = m.mapped(lba, count);
    assert_eq!(s, ms, "estados de {lba}+{count}");
    assert!(d == md, "datos de {lba}+{count}");
    let sum = layer.summary();
    assert_eq!(sum.modified_sectors, m.modified_sectors());
    assert_eq!(sum.position, m.cursor);
    assert_eq!(sum.steps, m.snaps.len() - 1);
    assert_eq!(layer.can_undo(), m.cursor > 0);
    assert_eq!(layer.can_redo(), m.cursor + 1 < m.snaps.len());
    let names: Vec<(String, usize)> = layer
        .restore_points()
        .iter()
        .map(|p| (p.name.clone(), p.position))
        .collect();
    assert_eq!(names, m.points);
    if layer.limits().spill_dir.is_some() {
        assert!(sum.resident_bytes <= layer.limits().mem_budget);
    }
}

fn check_diff(layer: &ChangeLayer, m: &Model, a: usize, b: usize) {
    let diff: HashSet<u64> = layer
        .diff(a, b)
        .unwrap()
        .into_iter()
        .flat_map(|(s, n)| s..s + n)
        .collect();
    let (sa, sb) = (&m.snaps[a], &m.snaps[b]);
    for l in 0..SECTORS as usize {
        let r = l * SS..(l + 1) * SS;
        let differs = r
            .clone()
            .any(|i| sa.written[i] != sb.written[i] || (sa.written[i] && sa.data[i] != sb.data[i]));
        if differs {
            assert!(diff.contains(&(l as u64)), "diff({a},{b}) sin {l}");
        }
        let touched = sa.written[r.clone()].iter().any(|&x| x) || sb.written[r].iter().any(|&x| x);
        if diff.contains(&(l as u64)) {
            assert!(touched, "diff({a},{b}) con {l} sin escribir");
        }
    }
}

fn run_model(seed: u64, limits: &Limits, ops: usize, dir: &Path) {
    let mut rng = xorshift(seed);
    let mut layer = ChangeLayer::new(source(), "modelo", limits.clone()).unwrap();
    let mut m = Model::new();
    let total = SECTORS as usize * SS;
    let mut saves = 0;
    for op in 0..ops {
        match rng() % 20 {
            0..=8 => {
                // Escrituras cortas (dentro de un sector o cruzando uno) o largas.
                let off = (rng() % total as u64) as usize;
                let max = if rng().is_multiple_of(4) { 3 * SS } else { 64 };
                let len = (1 + (rng() % max as u64) as usize).min(total - off);
                let bytes: Vec<u8> = (0..len).map(|_| rng() as u8).collect();
                layer.write(off as u64, &bytes, "w").unwrap();
                m.write(off, &bytes);
            }
            9..=11 => {
                let did = layer.undo().unwrap();
                assert_eq!(did, m.cursor > 0);
                m.cursor = m.cursor.saturating_sub(1);
            }
            12..=13 => {
                let did = layer.redo().unwrap();
                assert_eq!(did, m.cursor + 1 < m.snaps.len());
                if did {
                    m.cursor += 1;
                }
            }
            14 => {
                let name = format!("p{op}");
                layer.create_restore_point(&name).unwrap();
                m.points.push((name, m.cursor));
            }
            15 => {
                if !m.points.is_empty() {
                    let (name, pos) = m.points[(rng() % m.points.len() as u64) as usize].clone();
                    layer.restore(&name).unwrap();
                    m.cursor = pos;
                }
            }
            16 => {
                let a = (rng() % m.snaps.len() as u64) as usize;
                let b = (rng() % m.snaps.len() as u64) as usize;
                check_diff(&layer, &m, a, b);
            }
            17 => {
                if rng().is_multiple_of(3) {
                    layer.flatten("consolidado").unwrap();
                    let cur = m.cur().clone();
                    let any = cur.written.iter().any(|&x| x);
                    m.snaps.truncate(1);
                    if any {
                        m.snaps.push(cur);
                    }
                    m.cursor = m.snaps.len() - 1;
                    m.points.clear();
                } else if rng().is_multiple_of(4) {
                    layer.discard().unwrap();
                    m.snaps.truncate(1);
                    m.cursor = 0;
                    m.points.clear();
                }
            }
            _ => {
                // Guardar y volver a cargar: la capa cargada sustituye a la original.
                saves += 1;
                let p = dir.join(format!("m{seed}-{}.mrchg", saves % 2));
                save_to(&mut layer, &p).unwrap();
                let mut loaded = ChangeLayer::load(source(), &p, limits.clone()).unwrap();
                assert_eq!(loaded.history(), layer.history());
                assert_eq!(loaded.restore_points(), layer.restore_points());
                let all = |l: &ChangeLayer| l.read_mapped(0, SECTORS, &fill_policy()).unwrap();
                assert!(all(&loaded) == all(&layer));
                if rng().is_multiple_of(2) {
                    // Volver a guardar sobre el mismo fichero que tiene abierto.
                    save_to(&mut loaded, &p).unwrap();
                    assert!(all(&loaded) == all(&layer));
                }
                layer = loaded;
            }
        }
        check(&layer, &m, &mut rng);
    }
}

#[test]
fn random_sequences_match_a_simple_model() {
    let _g = test_guard(false);
    let dir = tempfile::tempdir().unwrap();
    for seed in 1..=12u64 {
        run_model(seed * 0x9E37_79B9, &Limits::default(), 300, dir.path());
    }
}

#[test]
fn random_sequences_with_spill_keep_memory_bounded() {
    let _g = test_guard(false);
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        mem_budget: 4 * SS,
        spill_dir: Some(dir.path().to_path_buf()),
        ..Limits::default()
    };
    for seed in 1..=6u64 {
        run_model(seed * 0x5151, &limits, 250, dir.path());
    }
    // Los ficheros de desbordamiento se borran al cerrar las capas.
    let left: Vec<PathBuf> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "mrspill"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

// ---------------------------------------------------------------------------------------------
// Lectura combinada y mapa de validez
// ---------------------------------------------------------------------------------------------

#[test]
fn combined_reads_are_exact_across_sector_boundaries() {
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(clean_source(), "", Limits::default()).unwrap();
    let base = base_bytes();
    // Desde la mitad del sector 2 hasta la mitad del 5.
    let patch: Vec<u8> = (0..3 * SS).map(|i| (i % 251) as u8 ^ 0x5A).collect();
    let off = 2 * SS + SS / 2;
    l.write(off as u64, &patch, "p").unwrap();
    let mut expect = base.clone();
    expect[off..off + patch.len()].copy_from_slice(&patch);
    for (o, n) in [
        (0, base.len()),
        (off - 1, 2),
        (off + patch.len() - 1, 2),
        (3 * SS - 1, SS + 2),
        (1, 7),
    ] {
        let mut b = vec![0u8; n];
        l.read_at(o as u64, &mut b).unwrap();
        assert!(b == expect[o..o + n], "({o}, {n})");
    }
    let mut b = vec![0u8; 8 * SS];
    l.read_sectors(0, 8, &mut b).unwrap();
    assert!(b == expect[..8 * SS]);
    // Los sectores 2 y 5 son parciales; 3 y 4, completos.
    let s = l.summary();
    assert_eq!((s.modified_sectors, s.partial_sectors), (4, 2));
    assert_eq!(l.modified_runs(), vec![(2, 4)]);
    // Escribir el resto del sector 2 lo convierte en completo.
    l.write(2 * SS as u64, &[1u8; SS / 2], "q").unwrap();
    assert_eq!(l.summary().partial_sectors, 1);
    // Fuera de los sectores completos (bytes finales) no se puede escribir.
    let end = SECTORS * SS as u64;
    assert!(matches!(
        l.write(end - 1, &[0, 0], "x"),
        Err(ChangeError::InvalidArgument(_))
    ));
    assert!(matches!(
        l.write(u64::MAX, &[0], "x"),
        Err(ChangeError::InvalidArgument(_))
    ));
    assert!(matches!(
        l.write(0, &[], "x"),
        Err(ChangeError::InvalidArgument(_))
    ));
    assert!(l.write(0, &vec![0; MAX_WRITE_BYTES + 1], "x").is_err());
    assert!(l.write(0, &[0], &"e".repeat(257)).is_err());
    // Los bytes finales se leen del origen.
    let mut t = vec![0u8; TRAIL];
    l.read_at(end, &mut t).unwrap();
    assert!(t == base[end as usize..]);
    assert!(l.read_at(end, &mut [0u8; TRAIL + 1]).is_err());
}

#[test]
fn unreadable_sectors_follow_the_documented_rule() {
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(source(), "", Limits::default()).unwrap();
    // Sector 5 (ilegible) sobrescrito por completo: datos modificados y fiables.
    l.write_sectors(5, &[0xAB; SS], "completo").unwrap();
    // Sector 17 (ilegible) escrito en parte: no fiable.
    l.write(17 * SS as u64 + 10, &[0xCD; 20], "parcial")
        .unwrap();
    let (d, s) = l.read_mapped(4, 15, &fill_policy()).unwrap();
    assert_eq!(s[0], CombinedState::Source(SectorState::Read));
    assert_eq!(s[1], CombinedState::Modified);
    assert!(d[SS..2 * SS].iter().all(|&b| b == 0xAB));
    assert_eq!(
        s[13],
        CombinedState::ModifiedOverFill(SectorState::Unreadable)
    );
    assert!(!s[13].is_trustworthy() && s[13].is_modified());
    let s17 = &d[13 * SS..14 * SS];
    assert_eq!(&s17[..4], b"BAD!");
    assert!(s17[10..30].iter().all(|&b| b == 0xCD));
    assert_eq!(s[14], CombinedState::Source(SectorState::Unreadable));
    // Lectura exacta: el sector completo se lee; el parcial falla si se piden bytes no escritos.
    let mut b = vec![0u8; SS];
    l.read_at(5 * SS as u64, &mut b).unwrap();
    let mut w = [0u8; 20];
    l.read_at(17 * SS as u64 + 10, &mut w).unwrap();
    assert_eq!(w, [0xCD; 20]);
    assert!(l.read_at(17 * SS as u64 + 9, &mut w).is_err());
    // Como dispositivo, el lector tolerante ve el 5 legible y el 17 ilegible.
    let rep = read_range(
        &l,
        0,
        SECTORS,
        &fill_policy(),
        |_, _, _| Ok(()),
        |_, _| true,
    )
    .unwrap();
    let bad: Vec<(u64, u64, SectorState)> = rep.map.untrusted_runs().collect();
    assert_eq!(bad, vec![(17, 2, SectorState::Unreadable)]);
    assert_eq!(rep.map.count(SectorState::Sparse), SPARSE.1);
}

#[test]
fn allocation_marks_modified_sparse_sectors_as_data() {
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(source(), "", Limits::default()).unwrap();
    l.write(31 * SS as u64 + 3, &[9], "x").unwrap();
    let a = l.allocation(28, 8).unwrap();
    assert_eq!(
        a,
        vec![
            (28, 2, Allocation::Data),
            (30, 1, Allocation::Sparse),
            (31, 1, Allocation::Data),
            (32, 2, Allocation::Sparse),
            (34, 2, Allocation::Data),
        ]
    );
    let (d, s) = l.read_mapped(31, 1, &fill_policy()).unwrap();
    assert_eq!(s, vec![CombinedState::Modified]);
    assert_eq!(d[3], 9);
    assert!(d.iter().enumerate().all(|(i, &b)| i == 3 || b == 0));
}

// ---------------------------------------------------------------------------------------------
// Modo de solo lectura
// ---------------------------------------------------------------------------------------------

#[test]
fn read_only_mode_blocks_every_write_path() {
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join("c.mrchg");
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(source(), "", Limits::default()).unwrap();
    l.write(0, &[1, 2, 3], "a").unwrap();
    l.write(600, &[4], "b").unwrap();
    l.create_restore_point("p").unwrap();
    l.undo().unwrap();
    save_to(&mut l, &saved).unwrap();
    crate::set_read_only(true);
    let before_hist = l.history();
    let before = l.read_mapped(0, SECTORS, &fill_policy()).unwrap();
    let saved_bytes = std::fs::read(&saved).unwrap();
    let ro = |r: crate::Result<()>, op: WriteOp| match r {
        Err(ChangeError::ReadOnly(o)) => assert_eq!(o, op),
        other => panic!("{op:?}: {other:?}"),
    };
    ro(l.write(0, &[9], "x"), WriteOp::Edit);
    ro(l.write_sectors(1, &[0; SS], "x"), WriteOp::Edit);
    ro(l.undo().map(drop), WriteOp::Undo);
    ro(l.redo().map(drop), WriteOp::Redo);
    ro(l.goto(0), WriteOp::Restore);
    ro(l.restore("p"), WriteOp::Restore);
    ro(l.create_restore_point("q"), WriteOp::RestorePoint);
    ro(l.delete_restore_point("p").map(drop), WriteOp::RestorePoint);
    ro(l.flatten("f"), WriteOp::Flatten);
    ro(l.discard(), WriteOp::Discard);
    let other = dir.path().join("otro.mrchg");
    let tmp = std::fs::File::create(dir.path().join("sumidero")).unwrap();
    ro(l.save(tmp, |_| Ok(other.clone())).map(drop), WriteOp::Save);
    std::fs::remove_file(dir.path().join("sumidero")).unwrap();
    let mut sink = Vec::new();
    ro(
        l.export(&mut sink, &ExportOptions::default(), &mut |_, _| true)
            .map(drop),
        WriteOp::Export,
    );
    assert!(sink.is_empty());
    // Nada cambió: ni la capa, ni el fichero guardado, ni hay ficheros nuevos.
    assert_eq!(l.history(), before_hist);
    assert!(l.read_mapped(0, SECTORS, &fill_policy()).unwrap() == before);
    assert_eq!(std::fs::read(&saved).unwrap(), saved_bytes);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    // Leer, comparar y cargar siguen permitidos.
    l.diff(0, 2).unwrap();
    l.compare_with_source(&fill_policy()).unwrap();
    let loaded = ChangeLayer::load(source(), &saved, Limits::default()).unwrap();
    assert_eq!(loaded.history(), before_hist);
    // La exportación se detiene si el modo se activa a mitad.
    crate::set_read_only(false);
    let mut calls = 0;
    let r = l.export(
        &mut sink,
        &ExportOptions {
            policy: ReadPolicy {
                chunk_sectors: 4,
                ..fill_policy()
            },
        },
        &mut |_, _| {
            calls += 1;
            if calls == 3 {
                crate::set_read_only(true);
            }
            true
        },
    );
    assert!(matches!(r, Err(ChangeError::ReadOnly(WriteOp::Export))));
}

#[test]
fn spill_is_a_write_path_too() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        mem_budget: SS,
        spill_dir: Some(dir.path().to_path_buf()),
        ..Limits::default()
    };
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(clean_source(), "", limits).unwrap();
    l.write_sectors(0, &[1; SS], "a").unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let ok = l.write_sectors(1, &[2; SS], "b");
    assert!(ok.is_ok());
    assert_eq!(l.summary().spilled_bytes, SS as u64);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    drop(l);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

// ---------------------------------------------------------------------------------------------
// Memoria acotada y límites
// ---------------------------------------------------------------------------------------------

#[test]
fn memory_budget_without_spill_dir_fails_atomically() {
    let _g = test_guard(false);
    let limits = Limits {
        mem_budget: 3 * SS,
        ..Limits::default()
    };
    let mut l = ChangeLayer::new(clean_source(), "", limits).unwrap();
    l.write_sectors(0, &[1; 2 * SS], "a").unwrap();
    let before = l.read_mapped(0, SECTORS, &fill_policy()).unwrap();
    assert!(matches!(
        l.write_sectors(4, &[2; 2 * SS], "b"),
        Err(ChangeError::MemoryBudgetExceeded { .. })
    ));
    assert!(l.read_mapped(0, SECTORS, &fill_policy()).unwrap() == before);
    assert_eq!(l.summary().resident_bytes, 2 * SS);
    assert_eq!(l.summary().versions, 2);
    assert_eq!(l.history().len(), 1);
    // Al escribir después de deshacer se libera lo que se podía rehacer.
    l.undo().unwrap();
    l.write_sectors(4, &[2; SS], "c").unwrap();
    assert_eq!(l.summary().resident_bytes, SS);
    l.write_sectors(5, &[2; 2 * SS], "c2").unwrap();
    assert_eq!(l.summary().resident_bytes, 3 * SS);
    // Tras guardar, los datos se leen del fichero y la memoria queda libre.
    let dir = tempfile::tempdir().unwrap();
    save_to(&mut l, &dir.path().join("x.mrchg")).unwrap();
    let s = l.summary();
    assert_eq!((s.resident_bytes, s.file_backed), (0, true));
    l.write_sectors(10, &[3; 3 * SS], "d").unwrap();
    let (d, _) = l.read_mapped(4, 9, &fill_policy()).unwrap();
    assert!(d[..3 * SS].iter().all(|&b| b == 2) && d[6 * SS..].iter().all(|&b| b == 3));
}

#[test]
fn version_and_step_limits() {
    let _g = test_guard(false);
    let limits = Limits {
        max_versions: 4,
        max_steps: 3,
        ..Limits::default()
    };
    let mut l = ChangeLayer::new(clean_source(), "", limits).unwrap();
    l.write_sectors(0, &[1; 3 * SS], "a").unwrap();
    assert!(matches!(
        l.write_sectors(0, &[1; 2 * SS], "b"),
        Err(ChangeError::LimitExceeded { .. })
    ));
    l.write_sectors(0, &[1; SS], "b").unwrap();
    l.undo().unwrap();
    // Lo que se podía rehacer se descuenta: cabe.
    l.write_sectors(9, &[1; SS], "c").unwrap();
    assert_eq!(l.summary().versions, 4);
    // Tercer paso: cabe por pasos pero no por versiones.
    assert!(matches!(
        l.write(5 * SS as u64, &[1], "d"),
        Err(ChangeError::LimitExceeded { .. })
    ));
    l.write(0, &[7], "d").unwrap_err();
    l.flatten("f").unwrap();
    assert_eq!(l.history().len(), 1);
    assert_eq!(l.summary().versions, 4);
    l.undo().unwrap();
    l.write(7, &[1], "g").unwrap();
    l.write(8, &[1], "h").unwrap();
    l.write(9, &[1], "i").unwrap();
    assert!(matches!(
        l.write(10, &[1], "j"),
        Err(ChangeError::LimitExceeded { .. })
    ));
}

#[test]
fn restore_points_and_history_branches() {
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(clean_source(), "", Limits::default()).unwrap();
    l.write(0, b"uno", "1").unwrap();
    l.create_restore_point("tras uno").unwrap();
    l.write(0, b"dos", "2").unwrap();
    l.create_restore_point("tras dos").unwrap();
    assert!(l.create_restore_point("tras dos").is_err());
    assert!(l.create_restore_point("").is_err());
    l.restore("tras uno").unwrap();
    let mut b = [0u8; 3];
    l.read_at(0, &mut b).unwrap();
    assert_eq!(&b, b"uno");
    assert_eq!(l.diff(1, 2).unwrap(), vec![(0, 1)]);
    assert_eq!(l.diff(0, 0).unwrap(), vec![]);
    assert!(l.diff(0, 3).is_err());
    // Una rama nueva descarta «tras dos» (apuntaba a la rama abandonada).
    l.write(SS as u64, b"tres", "3").unwrap();
    let names: Vec<&str> = l.restore_points().iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["tras uno"]);
    assert!(l.restore("tras dos").is_err());
    assert!(l.delete_restore_point("tras uno").unwrap());
    assert!(!l.delete_restore_point("tras uno").unwrap());
    l.goto(0).unwrap();
    assert!(!l.is_modified());
    assert!(!l.undo().unwrap());
    l.goto(2).unwrap();
    assert!(!l.redo().unwrap());
    assert!(l.goto(3).is_err());
    let h = l.history();
    assert_eq!(h.len(), 2);
    assert_eq!(
        (h[1].label.as_str(), h[1].first_lba, h[1].applied),
        ("3", 1, true)
    );
}

#[test]
fn compare_with_source_counts_changed_bytes() {
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(source(), "", Limits::default()).unwrap();
    let base = base_bytes();
    // Mismo byte que el origen en 0, distinto en 1.
    l.write(0, &[base[0], base[1] ^ 1], "a").unwrap();
    l.write_sectors(5, &[0; SS], "b").unwrap();
    let c = l.compare_with_source(&fill_policy()).unwrap();
    assert_eq!(c.len(), 2);
    assert_eq!(
        (
            c[0].lba,
            c[0].bytes_written,
            c[0].bytes_changed,
            c[0].partial_sectors
        ),
        (0, 2, 1, 1)
    );
    assert_eq!(
        (c[1].lba, c[1].untrusted_source_sectors, c[1].bytes_changed),
        (5, 1, 0)
    );
}

// ---------------------------------------------------------------------------------------------
// Fichero de cambios
// ---------------------------------------------------------------------------------------------

fn sample_file(dir: &Path) -> (PathBuf, Vec<u8>) {
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(source(), "imagen de prueba ñ", Limits::default()).unwrap();
    l.write(10, b"hola", "uno").unwrap();
    l.write(SS as u64 - 2, &[7; 600], "dos").unwrap();
    l.write(12, b"adios", "tres").unwrap();
    l.create_restore_point("antes de deshacer").unwrap();
    l.undo().unwrap();
    let p = dir.join("muestra.mrchg");
    let r = save_to(&mut l, &p).unwrap();
    assert_eq!((r.versions, r.steps), (5, 3));
    let bytes = std::fs::read(&p).unwrap();
    assert_eq!(r.bytes, bytes.len() as u64);
    (p, bytes)
}

fn parse(b: &[u8]) -> Result<format::Parsed, FileError> {
    format::parse(b, &Limits::default())
}

#[test]
fn saved_file_round_trips_and_is_bound_to_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let (p, bytes) = sample_file(dir.path());
    let parsed = parse(&bytes).unwrap();
    assert_eq!(parsed.header.description, "imagen de prueba ñ");
    assert_eq!((parsed.header.cursor, parsed.points.len()), (2, 1));
    let l = ChangeLayer::load(source(), &p, Limits::default()).unwrap();
    assert_eq!(l.position(), 2);
    assert!(l.can_redo());
    // El origen de la muestra tiene un sector ilegible entre los 16 primeros: sin huella, solo
    // se comprueban tamaño y sector.
    assert_eq!(parsed.header.fingerprint, None);
    let short: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(vec![0; SS * 8], SS as u32).unwrap());
    assert!(matches!(
        ChangeLayer::load(short, &p, Limits::default()),
        Err(ChangeError::SourceMismatch(_))
    ));
    // Con huella: otro contenido o huella no comprobable se rechazan.
    let fp = dir.path().join("huella.mrchg");
    {
        let _g = test_guard(false);
        let mut c = ChangeLayer::new(clean_source(), "", Limits::default()).unwrap();
        c.write(0, &[1], "x").unwrap();
        save_to(&mut c, &fp).unwrap();
    }
    assert!(parse(&std::fs::read(&fp).unwrap())
        .unwrap()
        .header
        .fingerprint
        .is_some());
    ChangeLayer::load(clean_source(), &fp, Limits::default()).unwrap();
    let mut other = base_bytes();
    other[3] ^= 1;
    let o: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(other, SS as u32).unwrap());
    assert!(matches!(
        ChangeLayer::load(o, &fp, Limits::default()),
        Err(ChangeError::SourceMismatch(_))
    ));
    let unreadable: Arc<dyn BlockDevice> =
        Arc::new(FaultyDevice::new(MemDevice::new(base_bytes(), SS as u32).unwrap()).with_bad([0]));
    assert!(matches!(
        ChangeLayer::load(unreadable, &fp, Limits::default()),
        Err(ChangeError::SourceMismatch(_))
    ));
    // Límites más estrictos que el fichero.
    let tight = Limits {
        max_versions: 2,
        ..Limits::default()
    };
    assert!(matches!(
        ChangeLayer::load(source(), &p, tight),
        Err(ChangeError::File(FileError::Invalid { .. }))
    ));
    // Un fichero que no es de cambios.
    let junk = dir.path().join("otro.bin");
    std::fs::write(&junk, b"MZ no es un conjunto de cambios").unwrap();
    assert!(matches!(
        ChangeLayer::load(source(), &junk, Limits::default()),
        Err(ChangeError::File(FileError::NotAChangeSet))
    ));
}

#[test]
fn fuzz_truncated_and_corrupted_files_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (_, bytes) = sample_file(dir.path());
    for n in 0..bytes.len() {
        let e = parse(&bytes[..n]).unwrap_err();
        assert!(
            matches!(e, FileError::Truncated { .. } | FileError::NotAChangeSet),
            "longitud {n}: {e:?}"
        );
    }
    let mut extra = bytes.clone();
    extra.push(0);
    assert_eq!(parse(&extra).unwrap_err(), FileError::TrailingData);
    let mut rng = xorshift(0xC0FF_EE01);
    for _ in 0..3000 {
        let mut b = bytes.clone();
        for _ in 0..1 + rng() % 4 {
            let i = (rng() % b.len() as u64) as usize;
            b[i] ^= 1 << (rng() % 8);
        }
        assert!(parse(&b).is_err());
    }
    // Basura y prefijos válidos seguidos de basura: nunca un pánico.
    for _ in 0..2000 {
        let n = (rng() % 400) as usize;
        let mut b: Vec<u8> = (0..n).map(|_| rng() as u8).collect();
        if rng().is_multiple_of(2) {
            let k = (rng() % bytes.len() as u64) as usize;
            b = [&bytes[..k], &b[..]].concat();
        }
        let _ = parse(&b);
    }
}

fn raw_ok() -> RawSet {
    let full = vec![0x11u8; SS];
    let mut partial = vec![0x22u8; SS + SS / 8];
    partial[SS..].fill(0);
    partial[SS] = 0b0000_0011;
    RawSet {
        version: format::FORMAT_VERSION,
        header: Header {
            sector_size: SS as u32,
            source_size: (SECTORS as usize * SS + TRAIL) as u64,
            source_sectors: SECTORS,
            fingerprint: None,
            versions: 3,
            steps: 2,
            cursor: 2,
            points: 1,
            description: "raw".into(),
        },
        versions: vec![
            (1, false, full.clone()),
            (2, true, partial),
            (1, false, full),
        ],
        steps: vec![
            ("a".into(), vec![(1, format::NONE, 0), (2, format::NONE, 1)]),
            ("b".into(), vec![(1, 0, 2)]),
        ],
        points: vec![(1, "p".into())],
    }
}

#[test]
fn structurally_invalid_files_with_valid_checksums_are_rejected() {
    assert!(parse(&format::encode(&raw_ok())).is_ok());
    let bad = |f: &dyn Fn(&mut RawSet)| {
        let mut r = raw_ok();
        f(&mut r);
        parse(&format::encode(&r)).unwrap_err()
    };
    assert_eq!(bad(&|r| r.version = 2), FileError::UnsupportedVersion(2));
    assert_eq!(bad(&|r| r.version = 0), FileError::UnsupportedVersion(0));
    // Registros solapados: el mismo sector dos veces en un paso, o desordenado.
    let e = bad(&|r| r.steps[0].1 = vec![(1, format::NONE, 0), (1, format::NONE, 1)]);
    assert_eq!(e, FileError::Overlap { step: 0, lba: 1 });
    let e = bad(&|r| r.steps[0].1 = vec![(2, format::NONE, 1), (1, format::NONE, 0)]);
    assert_eq!(e, FileError::Overlap { step: 0, lba: 1 });
    let inv = |e: FileError| assert!(matches!(e, FileError::Invalid { .. }), "{e:?}");
    // Versión usada por dos cambios, inexistente, de otro sector, sin paso.
    inv(bad(&|r| r.steps[1].1 = vec![(1, 0, 0)]));
    inv(bad(&|r| r.steps[1].1 = vec![(1, 0, 9)]));
    inv(bad(&|r| r.steps[1].1 = vec![(2, 1, 2)]));
    inv(bad(&|r| {
        r.steps.pop();
        r.header.steps = 1;
        r.header.cursor = 1;
        r.points.clear();
        r.header.points = 0;
    }));
    // «Antes» incoherente con el historial.
    inv(bad(&|r| r.steps[1].1 = vec![(1, format::NONE, 2)]));
    // Cabecera: posición, sectores, tamaño de sector que no corresponden.
    inv(bad(&|r| r.header.cursor = 3));
    inv(bad(&|r| r.header.source_sectors += 1));
    inv(bad(&|r| r.header.sector_size = 500));
    let e = bad(&|r| r.header.versions = 4);
    assert!(
        matches!(e, FileError::Truncated { .. } | FileError::Invalid { .. }),
        "{e:?}"
    );
    // Versiones: sector fuera del origen, máscara no canónica.
    inv(bad(&|r| r.versions[0].0 = SECTORS));
    inv(bad(&|r| r.versions[1].2[SS..].fill(0xFF)));
    inv(bad(&|r| r.versions[1].2[SS..].fill(0)));
    // Puntos: fuera del historial, repetidos.
    inv(bad(&|r| r.points[0].0 = 3));
    inv(bad(&|r| {
        r.points.push((0, "p".into()));
        r.header.points = 2;
    }));
    // Un paso sin cambios.
    inv(bad(&|r| r.steps[1].1.clear()));
}

#[test]
fn fuzz_random_structures_never_panic() {
    let mut rng = xorshift(0xFACE_0001);
    let mut accepted = 0;
    for _ in 0..1500 {
        let mut r = raw_ok();
        for _ in 0..1 + rng() % 3 {
            match rng() % 9 {
                0 => r.header.versions = rng() % 6,
                1 => r.header.steps = rng() % 4,
                2 => r.header.cursor = rng() % 4,
                3 => r.header.points = (rng() % 3) as u32,
                4 => {
                    let i = (rng() % r.steps.len() as u64) as usize;
                    let ch = &mut r.steps[i].1;
                    let j = (rng() % ch.len() as u64) as usize;
                    let v = match rng() % 3 {
                        0 => format::NONE,
                        1 => rng() % 5,
                        _ => rng(),
                    };
                    match rng() % 3 {
                        0 => ch[j].0 = rng() % (SECTORS + 2),
                        1 => ch[j].1 = v,
                        _ => ch[j].2 = v,
                    }
                }
                5 => {
                    let n = r.versions.len();
                    r.versions.swap(0, n - 1);
                }
                6 => {
                    r.versions.pop();
                }
                7 => r.points.push((rng() % 4, format!("x{}", rng() % 2))),
                _ => r.header.source_size = rng() % 100_000,
            }
        }
        if parse(&format::encode(&r)).is_ok() {
            accepted += 1;
        }
    }
    // Algunas mutaciones son inocuas (p. ej. cambiar la posición dentro del historial).
    assert!(accepted < 1500);
}

#[test]
fn change_set_magic_is_detectable() {
    assert!(format::has_magic(b"MRCHANGE..."));
    assert!(!format::has_magic(b"MRCHANG"));
    assert!(!format::has_magic(b"MZ\x90\x00\x03\x00\x00\x00"));
}

// ---------------------------------------------------------------------------------------------
// Exportación
// ---------------------------------------------------------------------------------------------

#[test]
fn export_writes_the_combined_view_and_reports_untrusted_sectors() {
    use sha2::Digest;
    let _g = test_guard(false);
    let mut l = ChangeLayer::new(source(), "", Limits::default()).unwrap();
    l.write_sectors(5, &[0xEE; SS], "a").unwrap();
    l.write(17 * SS as u64, &[1, 2], "b").unwrap();
    l.write(40 * SS as u64 + 1, &[3], "c").unwrap();
    let mut out = Vec::new();
    let opts = ExportOptions {
        policy: ReadPolicy {
            chunk_sectors: 7,
            ..fill_policy()
        },
    };
    let mut last = (0, 0);
    let r = l
        .export(&mut out, &opts, &mut |d, t| {
            last = (d, t);
            true
        })
        .unwrap();
    assert_eq!(last, (SECTORS, SECTORS));
    assert_eq!(out.len(), SECTORS as usize * SS + TRAIL);
    assert_eq!(r.bytes, out.len() as u64);
    let (d, _) = l.read_mapped(0, SECTORS, &opts.policy).unwrap();
    assert!(out[..d.len()] == d[..]);
    assert!(out[d.len()..] == base_bytes()[d.len()..]);
    assert_eq!(
        (r.modified, r.modified_over_fill, r.source_untrusted),
        (2, 1, 1)
    );
    assert_eq!(
        r.untrusted_runs,
        vec![
            (
                17,
                1,
                CombinedState::ModifiedOverFill(SectorState::Unreadable)
            ),
            (18, 1, CombinedState::Source(SectorState::Unreadable)),
        ]
    );
    assert!(!r.all_trustworthy());
    assert_eq!(r.sha256, hex::encode(sha2::Sha256::digest(&out)));
    // Estricto: el primer sector ilegible detiene la exportación.
    let strict = ExportOptions {
        policy: ReadPolicy::default(),
    };
    assert!(l
        .export(&mut Vec::new(), &strict, &mut |_, _| true)
        .is_err());
    // Cancelación.
    assert!(matches!(
        l.export(&mut Vec::new(), &opts, &mut |d, _| d < 14),
        Err(ChangeError::Cancelled)
    ));
    // Sin daño, todo fiable.
    let mut c = ChangeLayer::new(clean_source(), "", Limits::default()).unwrap();
    c.write(3, &[1], "x").unwrap();
    let mut out = Vec::new();
    assert!(c
        .export(&mut out, &ExportOptions::default(), &mut |_, _| true)
        .unwrap()
        .all_trustworthy());
    let mut exp = base_bytes();
    exp[3] = 1;
    assert!(out == exp);
}
