//! Pruebas de daños e imágenes hostiles en las que el lector podría dar por bueno lo que no ha
//! podido verificar o usar memoria sin límite: conjuntos de volúmenes, multiextensión con
//! registros perdidos, sesiones grandes con tamaño relativo, tabla de rutas y nombres que se
//! multiplican, puente UDF, reubicaciones rotas y ficheros asociados.

use std::sync::Arc;

use mr_io::{BlockDevice, FaultyDevice, MemDevice};

use crate::dir::encode_record;
use crate::file::RangeState;
use crate::susp::{both, entry};
use crate::testiso::{content, two_sessions, Builder, Image, Options, BS, RECORDED};
use crate::volume::{DirListing, IsoVolume, Namespace, NoObserver, OpenOptions, TableWhich};
use crate::{CopyPolicy, IsoError};

fn open_with(bytes: Vec<u8>, opts: OpenOptions) -> IsoVolume {
    let d: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(bytes, 512).unwrap());
    IsoVolume::open(d, opts).unwrap()
}

fn open(bytes: Vec<u8>) -> IsoVolume {
    open_with(bytes, OpenOptions::default())
}

fn session(bytes: Vec<u8>, n: u32) -> IsoVolume {
    open_with(
        bytes,
        OpenOptions {
            session: Some(n),
            ..OpenOptions::default()
        },
    )
}

fn plain() -> Options {
    Options {
        joliet: false,
        rock_ridge: false,
        ..Options::default()
    }
}

fn rock_ridge() -> Options {
    Options {
        joliet: false,
        ..Options::default()
    }
}

fn read_all(v: &IsoVolume, path: &str) -> (Vec<u8>, crate::CopyReport) {
    let e = v.resolve(path).unwrap().entry.unwrap();
    let mut out = Vec::new();
    let r = v
        .copy(&v.layout(&e), CopyPolicy::default(), &mut out)
        .unwrap();
    (out, r)
}

fn layout_codes(v: &IsoVolume, path: &str) -> Vec<&'static str> {
    let e = v.resolve(path).unwrap().entry.unwrap();
    v.layout(&e).issues.iter().map(|i| i.code()).collect()
}

fn listing_codes(l: &DirListing) -> Vec<&'static str> {
    l.issues.iter().map(|i| i.code()).collect()
}

fn anomalies(v: &IsoVolume) -> Vec<&'static str> {
    v.info().anomalies.iter().map(|a| a.code()).collect()
}

fn walk_paths(v: &IsoVolume) -> Vec<String> {
    let mut n = Vec::new();
    v.walk(v.root(), "", &mut |it| {
        n.push(it.path.clone());
        true
    })
    .unwrap()
    .unwrap();
    n
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    b[at + 2..at + 4].copy_from_slice(&v.to_be_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 8].copy_from_slice(&both(v));
}

// ---- Conjuntos de volúmenes ----

#[test]
fn files_of_another_volume_of_the_set_are_never_read_from_this_one() {
    let mut bd = Builder::new(rock_ridge());
    let r = bd.root();
    bd.file(r, "aqui.txt", &content(1, 3000));
    bd.file(r, "otro.txt", &content(2, 3000));
    bd.file_multi(r, "partido.bin", &content(3, 3 * BS), BS as u32);
    let d = bd.dir(r, "lejos");
    bd.file(d, "dentro.txt", &content(4, 10));
    let img = bd.finish();
    let mut b = img.bytes.clone();
    let pvd = img.pvd_sector as usize * BS;
    put16(&mut b, pvd + 120, 2);
    for p in ["/otro.txt", "/lejos"] {
        put16(&mut b, img.nodes[p].iso_record as usize + 28, 2);
    }
    // Solo la segunda extensión del fichero partido está en el otro volumen.
    let first = img.nodes["/partido.bin"].iso_record as usize;
    let second = first + usize::from(b[first]);
    put16(&mut b, second + 28, 2);
    let v = open(b.clone());
    assert!(anomalies(&v).contains(&"volume_set"));
    assert_eq!(read_all(&v, "/aqui.txt").1.untrusted_bytes(), 0);
    assert!(layout_codes(&v, "/aqui.txt").is_empty());
    let (data, rep) = read_all(&v, "/otro.txt");
    assert_eq!(rep.count(RangeState::Unmapped), 3000);
    assert_eq!(&data[..4], b"BAD!");
    assert_eq!(layout_codes(&v, "/otro.txt"), vec!["other_volume"]);
    let (data, rep) = read_all(&v, "/partido.bin");
    assert_eq!(rep.count(RangeState::Unmapped), BS as u64);
    assert_eq!(&data[2 * BS..], &content(3, 3 * BS)[2 * BS..]);
    // El directorio del otro volumen no se recorre y se informa.
    assert!(!walk_paths(&v).contains(&"/lejos/dentro.txt".to_string()));
    let l = v.list_dir(v.root()).unwrap();
    assert_eq!(listing_codes(&l), vec!["other_volume"]);
    let c = v
        .check_path_tables(TableWhich::Primary, &NoObserver)
        .unwrap()
        .unwrap();
    assert!(c.tree_incomplete && c.missing_in_tree.is_empty(), "{c:?}");
    // Un disco suelto mal masterizado (conjunto de 1) se lee igual.
    put16(&mut b, pvd + 120, 1);
    let v = open(b);
    assert_eq!(read_all(&v, "/otro.txt").0, content(2, 3000));
    assert!(walk_paths(&v).contains(&"/lejos/dentro.txt".to_string()));
}

// ---- Multiextensión con registros perdidos ----

/// Imagen con un fichero de tres extensiones cuyo segundo registro es el último de su sector de
/// directorio y el tercero el primero del siguiente. Devuelve también el byte del segundo.
fn split_multi_extent() -> (Image, usize) {
    for n in 0..200 {
        let mut bd = Builder::new(plain());
        let r = bd.root();
        for k in 0..n {
            bd.file(r, &format!("a{k:03}"), b"x");
        }
        bd.file_multi(r, "m_fichero_grande.bin", &content(9, 3 * BS), BS as u32);
        bd.file(r, "z.txt", &content(8, 100));
        let img = bd.finish();
        let first = img.nodes["/m_fichero_grande.bin"].iso_record as usize;
        let len = usize::from(img.bytes[first]);
        let second = first + len;
        let used = second % BS;
        if used >= len && used + len <= BS && used + 2 * len > BS {
            return (img, second);
        }
    }
    panic!("ningún relleno deja el segundo registro al final del sector");
}

#[test]
fn a_multi_extent_file_with_a_lost_middle_record_is_never_complete() {
    let (img, second) = split_multi_extent();
    assert_eq!(
        read_all(&open(img.bytes.clone()), "/M_FICHERO_GRANDE.BIN").0,
        content(9, 3 * BS)
    );
    // Longitud no válida, y longitud 0 (que parece el relleno del final del sector).
    for (len, code) in [(5u8, "record_bad_length"), (0, "record_bad_length")] {
        let mut b = img.bytes.clone();
        b[second] = len;
        let v = open(b);
        let l = v.list_dir(v.root()).unwrap();
        let parts: Vec<_> = l
            .entries
            .iter()
            .filter(|e| e.name == "M_FICHERO_GRANDE.BIN")
            .collect();
        assert_eq!(parts.len(), 2, "longitud {len}: {parts:?}");
        for e in &parts {
            assert!(!e.complete);
            assert_eq!(e.extents.len(), 1);
            assert!(!v.layout(e).issues.is_empty());
        }
        let c = listing_codes(&l);
        assert!(c.contains(&code), "{c:?}");
        assert!(c.contains(&"multi_extent_incomplete"), "{c:?}");
        // El fichero siguiente, sin hueco delante, sigue siendo íntegro.
        assert!(layout_codes(&v, "/Z.TXT").is_empty());
    }
}

#[test]
fn an_unreadable_directory_sector_breaks_the_files_around_it() {
    // Un fichero de muchas extensiones ocupa varios sectores de directorio; se pierde uno.
    let mut bd = Builder::new(plain());
    let r = bd.root();
    bd.file_multi(r, "m.bin", &content(9, 200 * BS), BS as u32);
    let img = bd.finish();
    let root = u64::from(img.nodes["/"].extents[0]);
    let d = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap())
        .with_bad([(root + 1) * 4]);
    let v = IsoVolume::open(Arc::new(d), OpenOptions::default()).unwrap();
    let l = v.list_dir(v.root()).unwrap();
    assert_eq!(l.entries.len(), 2, "{:?}", listing_codes(&l));
    assert!(l.entries.iter().all(|e| !e.complete));
    // Si lo perdido es el principio, lo que queda tampoco se da por completo.
    let d = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([root * 4]);
    let v = IsoVolume::open(Arc::new(d), OpenOptions::default()).unwrap();
    let l = v.list_dir(v.root()).unwrap();
    assert_eq!(l.entries.len(), 1);
    assert!(!v.layout(&l.entries[0]).issues.is_empty());
}

#[test]
fn an_associated_file_never_joins_the_main_one() {
    // Asociado multiextensión sin su final, seguido del principal con el mismo identificador.
    let mut bd = Builder::new(plain());
    let r = bd.root();
    bd.file(r, "a1.txt", &content(1, BS));
    bd.file(r, "a2.txt", &content(2, 700));
    let img = bd.finish();
    let mut b = img.bytes.clone();
    let at = img.nodes["/a1.txt"].iso_record as usize;
    b[at + 33 + 1] = b'2';
    b[at + 25] |= 0x84;
    let v = open(b);
    let l = v.list_dir(v.root()).unwrap();
    assert_eq!(l.entries.len(), 2);
    assert!(l.entries[0].is_associated() && !l.entries[0].complete);
    assert!(!l.entries[1].is_associated() && l.entries[1].complete);
}

// ---- Sesiones ----

/// Dos sesiones con la primera de más de 48 bloques y los tamaños relativos de libisoburn.
fn large_first_session() -> (Vec<u8>, u64) {
    let mut img = two_sessions(
        &[("grande.bin", content(20, 1000 * BS))],
        &[("nuevo.txt", content(21, 70))],
    );
    let v = open(img.clone());
    let s = v.info().sessions.clone();
    assert_eq!(s.len(), 2, "{s:?}");
    for x in &s {
        let at = (x.start as usize + 16) * BS + 80;
        put32(&mut img, at, x.volume_space_size - x.start as u32);
    }
    (img, s[1].start)
}

#[test]
fn large_sessions_with_relative_sizes_are_chained() {
    let (img, second) = large_first_session();
    let v = open(img.clone());
    let s = &v.info().sessions;
    let starts: Vec<u64> = s.iter().map(|x| x.start).collect();
    assert_eq!(starts, vec![32, second]);
    assert!(s[1].at_sector_16);
    assert_eq!(v.info().session_in_use, Some(2));
    assert!(anomalies(&v).is_empty(), "{:?}", anomalies(&v));
    let old = session(img.clone(), 1);
    assert!(anomalies(&old).contains(&"newer_session"));
    // El fichero llega al final de la sesión: dentro del volumen.
    assert!(layout_codes(&old, "/grande.bin").is_empty());
    assert_eq!(read_all(&old, "/grande.bin").0, content(20, 1000 * BS));
    // La copia del principio lleva un tamaño absoluto aunque su sesión lo lleve relativo.
    assert!(layout_codes(&v, "/nuevo.txt").is_empty());
}

#[test]
fn an_unmatched_copy_of_the_last_session_is_not_the_oldest_one() {
    let (mut img, second) = large_first_session();
    // Se pierden los descriptores de la segunda sesión: solo queda la copia del principio.
    img[(second as usize + 16) * BS + 1] = b'X';
    let v = open(img.clone());
    assert_eq!(v.info().sessions.len(), 2);
    assert!(
        !anomalies(&v).contains(&"newer_session"),
        "{:?}",
        v.info().anomalies
    );
    assert_eq!(v.info().session_in_use, Some(2));
    assert_eq!(walk_paths(&v), vec!["/nuevo.txt"]);
    let old = session(img, 1);
    assert_eq!(walk_paths(&old), vec!["/grande.bin"]);
    assert!(anomalies(&old).contains(&"newer_session"));
}

// ---- Memoria acotada ----

/// Añade a la imagen una tabla de rutas (las dos copias) de `n` directorios encadenados.
fn chained_path_table(n: usize) -> Vec<u8> {
    let mut bd = Builder::new(plain());
    let r = bd.root();
    bd.file(r, "a", b"x");
    let img = bd.finish();
    let mut b = img.bytes.clone();
    let root = img.nodes["/"].extents[0];
    let entries: Vec<(Vec<u8>, u32, u16)> = (0..n)
        .map(|i| {
            if i == 0 {
                (vec![0], root, 1)
            } else {
                (b"D".to_vec(), 1_000_000 + i as u32, i as u16)
            }
        })
        .collect();
    let pvd = img.pvd_sector as usize * BS;
    for (be, at) in [(false, 140), (true, 148)] {
        let t = crate::pathtable::encode_path_table(&entries, be);
        let block = (b.len() / BS) as u32;
        put32(&mut b, pvd + 132, t.len() as u32);
        let loc = if be {
            block.to_be_bytes()
        } else {
            block.to_le_bytes()
        };
        b[pvd + at..pvd + at + 4].copy_from_slice(&loc);
        b.extend_from_slice(&t);
        b.resize(b.len().next_multiple_of(BS), 0);
    }
    let blocks = (b.len() / BS) as u32;
    put32(&mut b, pvd + 80, blocks);
    b
}

const CHAIN: usize = 65_535;

#[test]
fn a_chained_path_table_does_not_multiply_the_paths() {
    let v = open(chained_path_table(CHAIN));
    let c = v
        .check_path_tables(TableWhich::Primary, &NoObserver)
        .unwrap()
        .unwrap();
    assert_eq!(c.entries, CHAIN);
    assert_eq!(c.missing_in_tree.len(), crate::volume::MAX_REPORTED);
    assert_eq!(c.missing_in_tree[2].0, "/D/D/D");
    let longest = c.missing_in_tree.iter().map(|x| x.0.len()).max().unwrap();
    assert!(longest <= 2 * crate::volume::MAX_DEPTH + 8, "{longest}");
    assert!(c.missing_in_tree.last().unwrap().0.starts_with(".../"));
}

/// Directorio raíz de `n` registros cuyo `CE` apunta a la misma área de `area` bytes.
fn shared_continuation(n: usize, area: &[u8]) -> Vec<u8> {
    let mut bd = Builder::new(rock_ridge());
    let r = bd.root();
    bd.file(r, "a", b"x");
    let img = bd.finish();
    let mut b = img.bytes.clone();
    let old_root = img.nodes["/"].extents[0] as usize * BS;
    let area_block = (b.len() / BS) as u32;
    b.extend_from_slice(area);
    b.resize(b.len().next_multiple_of(BS), 0);
    let root = (b.len() / BS) as u32;
    let mut d = Vec::new();
    for x in [area_block, 0, area.len() as u32] {
        d.extend_from_slice(&both(x));
    }
    let ce = entry(b"CE", &d);
    // «.» y «..» de la raíz original con la extensión nueva.
    let dot = usize::from(b[old_root]);
    let dotdot = usize::from(b[old_root + dot]);
    let mut dir = b[old_root..old_root + dot + dotdot].to_vec();
    for i in 0..n {
        let rec = encode_record(0, 0, 0, format!("F{i:06}").as_bytes(), &ce, RECORDED);
        if dir.len() % BS + rec.len() > BS {
            dir.resize(dir.len().next_multiple_of(BS), 0);
        }
        dir.extend_from_slice(&rec);
    }
    dir.resize(dir.len().next_multiple_of(BS), 0);
    let size = dir.len() as u32;
    put32(&mut dir, 2, root);
    put32(&mut dir, 10, size);
    b.extend_from_slice(&dir);
    let pvd = img.pvd_sector as usize * BS;
    let blocks = (b.len() / BS) as u32;
    put32(&mut b, pvd + 80, blocks);
    put32(&mut b, pvd + 156 + 2, root);
    put32(&mut b, pvd + 156 + 10, size);
    b
}

#[test]
fn records_that_share_a_continuation_area_do_not_multiply_the_names() {
    // Área de 60 000 bytes: nombre que no termina nunca.
    let mut d = vec![1u8];
    d.extend_from_slice(&[b'n'; 235]);
    let nm = entry(b"NM", &d);
    let area = nm.repeat(60_000 / nm.len());
    let v = open(shared_continuation(3000, &area));
    let l = v.list_dir(v.root()).unwrap();
    let c = listing_codes(&l);
    assert!(c.contains(&"rr_name_too_long"), "{:?}", c.first());
    let longest = l.entries.iter().map(|e| e.name.len()).max().unwrap();
    assert!(longest <= 1024, "{longest}");
    // El total por listado también está acotado y el corte se dice.
    assert!(c.contains(&"listing_continuations_limit"));
    assert!(l.entries.len() < 3000);
}

#[test]
fn records_that_share_a_continuation_area_do_not_multiply_the_issues() {
    // Entradas NM sin datos: un problema cada una.
    let area = entry(b"NM", b"").repeat(2000);
    let v = open(shared_continuation(1000, &area));
    let l = v.list_dir(v.root()).unwrap();
    assert_eq!(l.entries.len(), 1000);
    assert!(l.issues.len() <= 10_001, "{}", l.issues.len());
    assert!(listing_codes(&l).contains(&"listing_issues_limit"));
}

#[test]
fn symlink_targets_are_bounded() {
    let mut d = vec![1u8, 0, 200];
    d.extend_from_slice(&[b's'; 200]);
    let sl = entry(b"SL", &d);
    let v = open(shared_continuation(1, &sl.repeat(200)));
    let l = v.list_dir(v.root()).unwrap();
    let t = l.entries[0].symlink_target().unwrap();
    assert!(t.len() <= 4096, "{}", t.len());
    assert!(listing_codes(&l).contains(&"rr_symlink_too_long"));
}

#[test]
fn a_directory_beyond_the_source_is_one_problem() {
    let mut bd = Builder::new(plain());
    let r = bd.root();
    let d = bd.dir(r, "d");
    bd.file(d, "f", b"x");
    let img = bd.finish();
    let mut b = img.bytes.clone();
    let at = img.nodes["/d"].iso_record as usize;
    put32(&mut b, at + 2, 0x00F0_0000);
    put32(&mut b, at + 10, 16 << 20);
    let v = open(b);
    let e = v.resolve("/D").unwrap().entry.unwrap();
    let l = v.list_dir(v.subdir(&e).unwrap()).unwrap();
    assert_eq!(listing_codes(&l), vec!["dir_sector_outside_source"]);
}

#[test]
fn deep_and_wide_trees_do_not_multiply_the_paths() {
    // 250 niveles de nombres de 200 bytes y, en el último, muchos ficheros: cada ruta mide 50 KB.
    let mut bd = Builder::new(rock_ridge());
    let mut d = bd.root();
    for _ in 0..250 {
        d = bd.dir(d, &"n".repeat(200));
    }
    for k in 0..12_000 {
        bd.file(d, &format!("f{k}"), b"");
    }
    let v = open(bd.finish().bytes);
    let mut bytes = 0usize;
    let s = v
        .walk(v.root(), "", &mut |it| {
            bytes += it.path.len();
            true
        })
        .unwrap()
        .unwrap();
    assert!(s.truncated, "{bytes} bytes de rutas");
    assert!(bytes <= 512 << 20, "{bytes}");
}

// ---- Puente UDF ----

#[test]
fn udf_bridges_are_detected_after_the_terminator() {
    let mut bd = Builder::new(Options {
        udf_bridge: true,
        ..Options::default()
    });
    let r = bd.root();
    bd.file(r, "README.TXT", b"UDF");
    let img = bd.finish();
    let v = open(img.bytes.clone());
    assert_eq!(anomalies(&v), vec!["udf_bridge"]);
    let slots: Vec<&str> = v
        .info()
        .descriptors
        .iter()
        .map(|s| s.state.code())
        .collect();
    assert_eq!(
        &slots[slots.len() - 4..],
        ["terminator", "udf", "udf", "udf"]
    );
    // Un sector ilegible tras el terminador no es una anomalía de los descriptores.
    let d = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap())
        .with_bad([(img.terminator_sector + 1) * 4]);
    let v = IsoVolume::open(Arc::new(d), OpenOptions::default()).unwrap();
    assert!(anomalies(&v).is_empty(), "{:?}", anomalies(&v));
    // Sin NSR no hay UDF.
    let mut b = img.bytes;
    b[(img.terminator_sector as usize + 2) * BS + 1] = b'X';
    assert!(anomalies(&open(b)).is_empty());
}

// ---- Reubicación y asociados ----

#[test]
fn a_relocated_directory_with_a_lost_target_is_not_a_file() {
    let mut bd = Builder::new(rock_ridge());
    let r = bd.root();
    bd.file(r, "marcador", &content(1, 100));
    let img = bd.finish();
    let mut b = img.bytes.clone();
    let su = img.nodes["/marcador"].iso_record as usize + 33 + "MARCADOR.;1".len();
    assert_eq!(&b[su..su + 2], b"PX");
    let px = usize::from(b[su + 2]);
    // Destino: el bloque de datos del propio fichero, que no es un directorio.
    let target = img.nodes["/marcador"].extents[0];
    let mut repl = entry(b"CL", &both(target));
    repl.extend(entry(b"PD", &vec![0; px - repl.len() - 4]));
    b[su..su + px].copy_from_slice(&repl);
    let v = open(b);
    let l = v.list_dir(v.root()).unwrap();
    assert_eq!(listing_codes(&l), vec!["rr_relocation_target"]);
    let e = &l.entries[0];
    assert!(e.is_dir(), "{e:?}");
    assert!(e.extents.is_empty() && v.subdir(e).is_none());
    assert_eq!(e.size, 0);
    let s = v.walk(v.root(), "", &mut |_| true).unwrap().unwrap();
    assert_eq!((s.directories, s.files), (1, 0));
    let err = v.resolve("/marcador/x").unwrap_err();
    assert!(!matches!(err, IsoError::NotADirectory { .. }), "{err}");
    assert_eq!(err.code(), "directory_unavailable");
}

#[test]
fn resolving_a_path_prefers_the_main_file_to_the_associated_one() {
    let mut bd = Builder::new(plain());
    let r = bd.root();
    bd.file(r, "a1.txt", &content(1, 50));
    bd.file(r, "a2.txt", &content(2, 700));
    let img = bd.finish();
    let mut b = img.bytes.clone();
    let at = img.nodes["/a1.txt"].iso_record as usize;
    b[at + 33 + 1] = b'2';
    b[at + 25] |= 0x04;
    let v = open_with(
        b.clone(),
        OpenOptions {
            namespace: Namespace::Iso,
            ..OpenOptions::default()
        },
    );
    for p in ["/A2.TXT", "/a2.txt"] {
        assert_eq!(read_all(&v, p).0, content(2, 700), "{p}");
    }
    // Si solo queda el asociado, se resuelve a él.
    let main = img.nodes["/a2.txt"].iso_record as usize;
    b[main + 33 + 1] = b'3';
    assert_eq!(read_all(&open(b), "/A2.TXT").0, content(1, 50));
}
