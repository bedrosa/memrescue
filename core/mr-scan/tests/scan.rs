//! Escaneo completo sobre imágenes sintéticas desechables (en memoria): volúmenes NTFS desplazados
//! fuera de rejilla sin tabla de particiones, arranques destruidos, MFT parcialmente sobrescrita,
//! registro 0 perdido en las dos copias, sectores ilegibles, pausa, cancelación, interrupción
//! abrupta y reanudación con el mismo resultado, determinismo entre modos y negativos.

mod common;

use std::cell::Cell;
use std::panic::{self, AssertUnwindSafe};

use common::{image, overwrite, Spec};
use mr_io::{BlockDevice, FaultyDevice, MemDevice, NullDevice, SectorState};
use mr_part::search::Check;
use mr_scan::db;
use mr_scan::runs::RunKind;
use mr_scan::{
    create_job, run, Candidate, CandidateOptions, NoObserver, ScanError, ScanMode, ScanObserver,
    ScanOptions, ScanProgress, ScanReport, ScanStatus, Stop,
};
use mr_store::{JobState, Store};

const MIB: u64 = 1 << 20;

fn mem(img: Vec<u8>) -> MemDevice {
    MemDevice::new(img, 512).unwrap()
}

fn opts(mode: ScanMode) -> ScanOptions {
    ScanOptions {
        mode,
        commit_chunks: 3,
        ..ScanOptions::default()
    }
}

fn scan_with(dev: &dyn BlockDevice, o: &ScanOptions) -> (Store, ScanReport) {
    let mut store = Store::open_in_memory().unwrap();
    let job = create_job(&mut store, dev, "sintetica.img", o).unwrap();
    let r = run(
        &mut store,
        job,
        dev,
        &NoObserver,
        &CandidateOptions::default(),
    )
    .unwrap();
    (store, r)
}

fn scan(dev: &dyn BlockDevice) -> (Store, ScanReport) {
    scan_with(dev, &opts(ScanMode::Jump))
}

fn check_valid(c: &Candidate, start: i64, s: &Spec) {
    assert!(c.is_valid(), "{c:#?}");
    assert_eq!(c.start_byte, start);
    assert_eq!(c.cluster_size as u64, s.cluster);
    assert_eq!(c.record_size as u64, s.record_size);
    assert_eq!(c.serial, Some(s.serial));
    assert_eq!(c.size_bytes, s.len());
    assert!(!c.size_estimated);
    assert_eq!(c.own_records, s.records);
    assert_eq!(c.min_used_bytes, s.records * s.record_size);
    assert_eq!(c.coherence_ppm(), Some(1_000_000), "{:?}", c.links);
    assert!(c.links_checked() >= 64);
    assert_eq!(c.coverage_ppm, 1_000_000);
}

/// Un volumen en una posición arbitraria no alineada a MiB, sin tabla de particiones.
#[test]
fn shifted_offgrid_volume_without_table() {
    let s = Spec::new(0x1111_2222_3333_4444);
    let at = 3 * MIB + 7 * 512;
    let dev = mem(image(24 * MIB as usize, &[(at, &s)]));
    let (store, r) = scan(&dev);
    assert_eq!(r.status, ScanStatus::Complete);
    assert_eq!(r.candidates.len(), 1, "{:#?}", r.candidates);
    let c = &r.candidates[0];
    check_valid(c, at as i64, &s);
    assert_eq!(c.indicators.text(), "P+ C+ M+ m+ R+ G-");
    assert_eq!(c.references, vec!["boot", "record0", "mirror"]);
    assert_eq!(c.damaged_records, 0);
    let index = c.links.iter().find(|l| l.kind == "index").unwrap();
    assert_eq!((index.correct, index.checked), (1, 1));
    // Los candidatos guardados se leen igual sin el origen.
    let sum = mr_scan::summary(&store, r.job).unwrap();
    assert_eq!(sum.state, JobState::Completed);
    assert_eq!(sum.candidates, r.candidates);
    assert_eq!(sum.counters.chunks_done, 24);
    assert_eq!(sum.counters.hits_boot, 2);
    // 256 registros en la MFT y 4 en la copia.
    assert_eq!(sum.counters.hits_file, 260);
    // Corridas compactadas: la MFT entera y la copia son dos filas.
    let runs = db::all_runs(store.connection(), r.job, RunKind::File).unwrap();
    assert_eq!(runs.len(), 2, "{runs:?}");
}

/// Dos volúmenes con la tabla de particiones borrada (MBR con firma y sin entradas): los dos.
#[test]
fn deleted_partition_table_two_volumes() {
    let a = Spec::new(0xAAAA);
    let b = Spec::new(0xBBBB);
    let mut img = image(32 * MIB as usize, &[(MIB, &a), (13 * MIB + 3 * 512, &b)]);
    img[510] = 0x55;
    img[511] = 0xAA;
    let dev = mem(img);
    let (_, r) = scan(&dev);
    assert_eq!(r.candidates.len(), 2, "{:#?}", r.candidates);
    let mut c = r.candidates.clone();
    c.sort_by_key(|c| c.start_byte);
    check_valid(&c[0], MIB as i64, &a);
    check_valid(&c[1], (13 * MIB + 3 * 512) as i64, &b);
}

/// Sin ningún sector de arranque: la geometría sale del registro 0 y de `$MFTMirr` (G+), con el
/// tamaño estimado por `$Bitmap`.
#[test]
fn both_boots_destroyed_geometry_from_mft() {
    let s = Spec::new(0x5555);
    let at = 5 * MIB;
    let mut img = image(16 * MIB as usize, &[(at, &s)]);
    overwrite(&mut img, at, 512, 0);
    overwrite(&mut img, at + s.bytes, 512, 0);
    let dev = mem(img);
    let (_, r) = scan(&dev);
    assert_eq!(r.candidates.len(), 1, "{:#?}", r.candidates);
    let c = &r.candidates[0];
    assert!(c.is_valid(), "{c:#?}");
    assert_eq!(c.start_byte, at as i64);
    assert_eq!((c.cluster_size, c.record_size), (4096, 1024));
    assert_eq!(c.serial, None);
    assert_eq!(c.indicators.text(), "Px C- M+ m+ R+ G+");
    assert_eq!(c.references, vec!["record0", "mirror"]);
    assert!(c.size_estimated);
    // $Bitmap: 2047 clústeres en 256 bytes -> cota de 2048 clústeres.
    assert_eq!(c.size_bytes, 2048 * 4096);
    assert_eq!(c.coherence_ppm(), Some(1_000_000));
}

/// MFT parcialmente sobrescrita: registros a cero y registros con fixups rotos.
#[test]
fn partially_overwritten_mft() {
    let s = Spec::new(0x7777);
    let at = 2 * MIB;
    let mut img = image(12 * MIB as usize, &[(at, &s)]);
    // 40 registros (40..80) a cero y 5 (100..105) con la secuencia de actualización rota.
    overwrite(&mut img, at + s.record_at(40), 40 * s.record_size, 0);
    for n in 100..105 {
        let p = (at + s.record_at(n) + 510) as usize;
        img[p] ^= 0xFF;
    }
    let dev = mem(img);
    let (store, r) = scan(&dev);
    assert_eq!(r.candidates.len(), 1, "{:#?}", r.candidates);
    let c = &r.candidates[0];
    assert!(c.is_valid(), "{c:#?}");
    assert_eq!(c.start_byte, at as i64);
    assert_eq!(c.own_records, s.records - 45);
    assert_eq!(c.damaged_records, 5);
    assert_eq!(c.coherence_ppm(), Some(1_000_000));
    // 40 huecos superan el máximo de la corrida: la MFT son dos corridas válidas.
    let runs: Vec<_> = db::all_runs(store.connection(), r.job, RunKind::File)
        .unwrap()
        .into_iter()
        .filter(|r| r.anchor == (at + s.record_at(0)) as i64)
        .collect();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!((runs[0].first, runs[0].last), (0, 39));
    assert_eq!((runs[1].first, runs[1].last, runs[1].valid), (80, 255, 171));
    let bad = db::all_runs(store.connection(), r.job, RunKind::FileBad).unwrap();
    assert_eq!(bad.len(), 1);
    assert_eq!((bad[0].first, bad[0].last, bad[0].valid), (100, 104, 5));
}

/// El registro 0 perdido en `$MFT` y en `$MFTMirr` (lo que el lector NTFS no abre): el candidato
/// sale del arranque y de la copia de la MFT.
#[test]
fn record0_lost_in_both_copies() {
    let s = Spec::new(0x9999);
    let at = MIB;
    let mut img = image(10 * MIB as usize, &[(at, &s)]);
    overwrite(&mut img, at + s.record_at(0), s.record_size, 0);
    overwrite(&mut img, at + s.mirror_at(), s.record_size, 0);
    let dev = mem(img);
    let (_, r) = scan(&dev);
    assert_eq!(r.candidates.len(), 1, "{:#?}", r.candidates);
    let c = &r.candidates[0];
    assert!(c.is_valid(), "{c:#?}");
    assert_eq!(c.start_byte, at as i64);
    assert_eq!(c.indicators.text(), "P+ C+ M+ m+ R+ G-");
    assert_eq!(c.references, vec!["boot", "mirror"]);
    assert_eq!(c.own_records, s.records - 1);
}

/// Sectores ilegibles en el arranque principal y en la MFT: se registran como tales, nunca son
/// hallazgos, y el indicador P queda «no verificable».
#[test]
fn unreadable_sectors_are_recorded_and_never_found() {
    let s = Spec::new(0x4242);
    let at = 2 * MIB;
    let img = image(12 * MIB as usize, &[(at, &s)]);
    let boot_lba = at / 512;
    // Registros 30 y 31 (dos sectores cada uno).
    let mft_lba = (at + s.record_at(30)) / 512;
    let bad: Vec<u64> = std::iter::once(boot_lba)
        .chain(mft_lba..mft_lba + 4)
        .collect();
    let dev = FaultyDevice::new(mem(img)).with_bad(bad.clone());
    let (store, r) = scan(&dev);
    assert_eq!(r.counters.sectors_unreadable, 5);
    assert!(r.counters.chunks_unreliable >= 1);
    let un = db::unreliable(store.connection(), r.job).unwrap();
    let got: Vec<u64> = un
        .iter()
        .flat_map(|(l, n, st)| {
            assert_eq!(st, "unreadable");
            *l..*l + *n
        })
        .collect();
    assert_eq!(got, bad);
    assert_eq!(r.candidates.len(), 1, "{:#?}", r.candidates);
    let c = &r.candidates[0];
    assert_eq!(c.indicators.primary, Check::Unverifiable);
    assert_eq!(c.indicators.backup, Check::Yes);
    assert_eq!(c.own_records, s.records - 2);
    assert!(c.is_valid(), "{c:#?}");
    // Nada de lo encontrado empieza en un sector ilegible.
    for b in db::load_boots(store.connection(), r.job).unwrap() {
        assert_ne!(b.pos, at);
    }
}

/// Mismos hallazgos y candidatos en lineal y a saltos (invariante de determinismo).
#[test]
fn linear_and_jump_give_the_same_result() {
    let a = Spec::new(0x1);
    let b = Spec::new(0x2);
    let img = image(30 * MIB as usize, &[(MIB + 512, &a), (17 * MIB, &b)]);
    let dev = mem(img);
    let (sl, rl) = scan_with(&dev, &opts(ScanMode::Linear));
    let (sj, rj) = scan_with(&dev, &opts(ScanMode::Jump));
    assert_eq!(rl.candidates, rj.candidates);
    assert_eq!(snapshot(&sl, rl.job), snapshot(&sj, rj.job));
}

/// Todo lo confirmado de un escaneo, en orden determinista (sin identificadores de fila).
fn snapshot(store: &Store, job: i64) -> String {
    let c = store.connection();
    format!(
        "{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}",
        db::all_runs(c, job, RunKind::File).unwrap(),
        db::all_runs(c, job, RunKind::FileBad).unwrap(),
        db::load_boots(c, job).unwrap(),
        db::load_meta(c, job, None).unwrap(),
        db::all_indx(c, job).unwrap(),
        db::unreliable(c, job).unwrap(),
        mr_scan::summary(store, job).unwrap().candidates,
    )
}

/// Para tras `n` tramos (pausa o cancelación) o simula un cierre abrupto (pánico).
struct After {
    n: u64,
    stop: Option<Stop>,
    seen: Cell<u64>,
}

impl ScanObserver for After {
    fn stop(&self) -> Option<Stop> {
        (self.seen.get() >= self.n).then_some(self.stop).flatten()
    }
    fn progress(&self, p: &ScanProgress) {
        self.seen.set(p.chunks_this_run);
        if self.stop.is_none() && p.chunks_this_run == self.n {
            panic!("cierre abrupto simulado");
        }
    }
}

fn after(n: u64, stop: Option<Stop>) -> After {
    After {
        n,
        stop,
        seen: Cell::new(0),
    }
}

/// Interrupción abrupta a mitad de lote, reanudación, pausa y reanudación: el resultado final es
/// idéntico al de una ejecución sin cortes, y el progreso nunca retrocede.
#[test]
fn interrupt_pause_and_resume_give_identical_results() {
    let a = Spec::new(0xA1);
    let b = Spec::new(0xB2);
    let mut img = image(40 * MIB as usize, &[(2 * MIB + 1024, &a), (25 * MIB, &b)]);
    overwrite(
        &mut img,
        25 * MIB + b.record_at(60),
        10 * b.record_size,
        0xEE,
    );
    let dev = FaultyDevice::new(mem(img)).with_bad([30 * MIB / 512 + 9]);
    let o = opts(ScanMode::Jump);
    let (reference_store, reference) = scan_with(&dev, &o);
    assert_eq!(reference.candidates.len(), 2);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("escaneo.mrdb");
    let job = {
        let mut store = Store::open(&path).unwrap();
        create_job(&mut store, &dev, "sintetica.img", &o).unwrap()
    };
    // 1) Cierre abrupto en el tramo 8 (el lote en curso, tramos 7 y 8, no se confirma).
    {
        let mut store = Store::open(&path).unwrap();
        let obs = after(8, None);
        let r = panic::catch_unwind(AssertUnwindSafe(|| {
            run(&mut store, job, &dev, &obs, &CandidateOptions::default())
        }));
        assert!(r.is_err());
    }
    let done_after_crash;
    {
        let store = Store::open(&path).unwrap();
        let j = store.job(job).unwrap();
        assert_eq!(j.state, JobState::Interrupted);
        done_after_crash = j.progress_done;
        assert_eq!(done_after_crash, 6, "dos lotes de 3 confirmados");
    }
    // 2) Reanudación con pausa tras 10 tramos.
    {
        let mut store = Store::open(&path).unwrap();
        let reads_before = dev.read_calls();
        let r = run(
            &mut store,
            job,
            &dev,
            &after(10, Some(Stop::Pause)),
            &CandidateOptions::default(),
        )
        .unwrap();
        assert_eq!(r.status, ScanStatus::Paused);
        assert_eq!(r.counters.chunks_done, 16);
        assert!(dev.read_calls() > reads_before);
        assert_eq!(store.job(job).unwrap().state, JobState::Paused);
        // Resultados parciales presentables.
        assert_eq!(
            mr_scan::summary(&store, job).unwrap().candidates,
            r.candidates
        );
    }
    // 3) Reanudación hasta el final.
    let mut store = Store::open(&path).unwrap();
    let r = run(
        &mut store,
        job,
        &dev,
        &NoObserver,
        &CandidateOptions::default(),
    )
    .unwrap();
    assert_eq!(r.status, ScanStatus::Complete);
    assert_eq!(r.counters.chunks_done, 40);
    assert_eq!(r.candidates, reference.candidates);
    assert_eq!(
        snapshot(&store, job),
        snapshot(&reference_store, reference.job)
    );
    let mut rc = r.counters;
    let mut ref_c = reference.counters;
    // `bytes_read` y los tramos con ilegibles cuentan lo releído del lote perdido; el resto, igual.
    rc.bytes_read = 0;
    ref_c.bytes_read = 0;
    assert_eq!(rc, ref_c);
    // Terminado: no se puede continuar.
    assert!(matches!(
        run(
            &mut store,
            job,
            &dev,
            &NoObserver,
            &CandidateOptions::default()
        ),
        Err(ScanError::NotResumable(JobState::Completed))
    ));
}

/// Cancelación: estado cancelado con resultados parciales; no se puede continuar.
#[test]
fn cancellation_keeps_partial_results() {
    let s = Spec::new(0xC0);
    let dev = mem(image(20 * MIB as usize, &[(4 * MIB, &s)]));
    let mut store = Store::open_in_memory().unwrap();
    let job = create_job(&mut store, &dev, "x.img", &opts(ScanMode::Linear)).unwrap();
    let r = run(
        &mut store,
        job,
        &dev,
        &after(14, Some(Stop::Cancel)),
        &CandidateOptions::default(),
    )
    .unwrap();
    assert_eq!(r.status, ScanStatus::Cancelled);
    assert_eq!(r.counters.chunks_done, 14);
    assert_eq!(store.job(job).unwrap().state, JobState::Cancelled);
    // El volumen (4 a 12 MiB) ya está cubierto: candidato presentable.
    assert_eq!(r.candidates.len(), 1);
    assert!(r.candidates[0].is_valid());
    assert!(matches!(
        run(
            &mut store,
            job,
            &dev,
            &NoObserver,
            &CandidateOptions::default()
        ),
        Err(ScanError::NotResumable(JobState::Cancelled))
    ));
}

/// Un escaneo pausado solo continúa sobre un origen con el mismo tamaño y sector.
#[test]
fn resume_requires_the_same_source() {
    let dev = mem(vec![0u8; 8 * MIB as usize]);
    let mut store = Store::open_in_memory().unwrap();
    let job = create_job(&mut store, &dev, "x.img", &opts(ScanMode::Jump)).unwrap();
    run(
        &mut store,
        job,
        &dev,
        &after(2, Some(Stop::Pause)),
        &CandidateOptions::default(),
    )
    .unwrap();
    let other = mem(vec![0u8; 9 * MIB as usize]);
    assert!(matches!(
        run(
            &mut store,
            job,
            &other,
            &NoObserver,
            &CandidateOptions::default()
        ),
        Err(ScanError::SourceMismatch { .. })
    ));
    assert!(matches!(
        mr_scan::recompute_candidates(&mut store, job, &other, &CandidateOptions::default()),
        Err(ScanError::SourceMismatch { .. })
    ));
}

/// Negativos: ceros, datos aleatorios con firmas plantadas y todo ilegible: ningún candidato.
#[test]
fn negatives_give_no_candidates() {
    let zeros = mem(vec![0u8; 6 * MIB as usize]);
    assert!(scan(&zeros).1.candidates.is_empty());
    let mut rng = mr_fs_ntfs::testvol::xorshift(11);
    let mut noise: Vec<u8> = (0..6 * MIB).map(|_| rng() as u8).collect();
    for k in 0..2000usize {
        let o = k * 1536;
        noise[o..o + 4].copy_from_slice(if k % 2 == 0 { b"FILE" } else { b"INDX" });
    }
    assert!(scan(&mem(noise)).1.candidates.is_empty());
    // Todo ilegible, con un volumen debajo: el relleno nunca es evidencia.
    let s = Spec::new(0xDEAD);
    let img = image(10 * MIB as usize, &[(MIB, &s)]);
    let dev = FaultyDevice::new(mem(img)).with_bad(0..10 * MIB / 512);
    let (store, r) = scan(&dev);
    assert!(r.candidates.is_empty());
    assert_eq!(r.counters.sectors_unreadable, 10 * MIB / 512);
    assert_eq!(
        r.counters.hits_file + r.counters.hits_boot + r.counters.hits_indx,
        0
    );
    assert!(db::load_boots(store.connection(), r.job)
        .unwrap()
        .is_empty());
    let _ = SectorState::Unreadable;
}

/// Un origen disperso grande se cubre sin leer datos (coste proporcional a los datos reales).
#[test]
fn sparse_source_is_covered_without_reading() {
    let dev = NullDevice::new(64 << 30, 512).unwrap();
    let (_, r) = scan(&dev);
    assert_eq!(r.status, ScanStatus::Complete);
    assert_eq!(r.counters.chunks_done, 64 * 1024);
    assert_eq!(r.counters.chunks_sparse, 64 * 1024);
    assert_eq!(r.counters.bytes_read, 0);
    assert!(r.candidates.is_empty());
}

/// Área parcial y opciones no válidas.
#[test]
fn area_and_option_validation() {
    let s = Spec::new(0x33);
    let dev = mem(image(16 * MIB as usize, &[(6 * MIB, &s)]));
    let o = ScanOptions {
        start_byte: 4 * MIB,
        length: Some(6 * MIB),
        ..opts(ScanMode::Jump)
    };
    let (_, r) = scan_with(&dev, &o);
    assert_eq!(r.counters.chunks_done, 6);
    // La copia del arranque (14 MiB) queda fuera del área: no verificable, sin cobertura completa.
    assert_eq!(r.candidates.len(), 1);
    let c = &r.candidates[0];
    assert_eq!(c.indicators.backup, Check::Unverifiable);
    assert!(c.coverage_ppm < 1_000_000);
    assert!(c.reasons().contains(&"partial_coverage".to_string()));
    let mut store = Store::open_in_memory().unwrap();
    for bad in [
        ScanOptions {
            chunk_bytes: 1000,
            ..ScanOptions::default()
        },
        ScanOptions {
            start_byte: 513,
            ..ScanOptions::default()
        },
        ScanOptions {
            length: Some(20 * MIB),
            ..ScanOptions::default()
        },
        ScanOptions {
            commit_chunks: 0,
            ..ScanOptions::default()
        },
    ] {
        assert!(matches!(
            create_job(&mut store, &dev, "x", &bad),
            Err(ScanError::InvalidOptions(_))
        ));
    }
}
