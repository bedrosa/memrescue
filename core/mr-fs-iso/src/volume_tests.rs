//! Pruebas de volumen sobre imágenes sintéticas (`testiso`, generador escrito aparte del lector):
//! espacios de nombres, multiextensión, Rock Ridge con continuaciones, El Torito, sesiones,
//! tabla de rutas y daños (descriptores, sectores ilegibles, truncado, ciclos, profundidad y
//! fuzzing).

use std::sync::Arc;

use mr_io::{BlockDevice, FaultyDevice, MemDevice};

use crate::descriptor::ValidationMode;
use crate::file::RangeState;
use crate::testiso::{content, two_sessions, Builder, Image, Options, BS};
use crate::volume::{IsoVolume, Namespace, NoObserver, OpenOptions, TableWhich};
use crate::{CopyPolicy, IsoError, NameSource};

const LONG: &str = "un nombre de fichero muy largo que no cabe en el registro de directorio y \
                    necesita un area de continuacion SUSP para guardar el NM de Rock Ridge.txt";

fn sample(options: Options) -> Image {
    let mut b = Builder::new(options);
    let r = b.root();
    b.file(r, "Léeme.txt", &content(1, 3000));
    b.file(r, "vacío.dat", &[]);
    let d = b.dir(r, "Documentos");
    b.file(d, "informe final.pdf", &content(2, 10_000));
    let sub = b.dir(d, "sub");
    b.file(sub, "hondo.bin", &content(3, 5000));
    b.file_multi(r, "grande.bin", &content(4, 5 * BS + 77), 2 * BS as u32);
    b.file(r, LONG, &content(5, 100));
    b.symlink(r, "enlace", "Documentos/sub/hondo.bin");
    b.finish()
}

fn dev(bytes: Vec<u8>) -> Arc<dyn BlockDevice> {
    Arc::new(MemDevice::new(bytes, 512).unwrap())
}

fn open(bytes: Vec<u8>, opts: OpenOptions) -> Result<IsoVolume, IsoError> {
    IsoVolume::open(dev(bytes), opts)
}

fn faulty(bytes: Vec<u8>, bad: &[u64]) -> IsoVolume {
    let d = FaultyDevice::new(MemDevice::new(bytes, 512).unwrap()).with_bad(bad.iter().copied());
    IsoVolume::open(Arc::new(d), OpenOptions::default()).unwrap()
}

fn read_all(v: &IsoVolume, path: &str) -> (Vec<u8>, crate::CopyReport) {
    let e = v.resolve(path).unwrap().entry.unwrap();
    let l = v.layout(&e);
    let mut out = Vec::new();
    let r = v.copy(&l, CopyPolicy::default(), &mut out).unwrap();
    (out, r)
}

fn names(v: &IsoVolume) -> Vec<String> {
    let mut n: Vec<String> = Vec::new();
    v.walk(v.root(), "", &mut |it| {
        n.push(it.path.clone());
        true
    })
    .unwrap()
    .unwrap();
    n.sort();
    n
}

fn codes(v: &IsoVolume) -> Vec<&'static str> {
    v.info().anomalies.iter().map(|a| a.code()).collect()
}

fn opts(ns: Namespace) -> OpenOptions {
    OpenOptions {
        namespace: ns,
        ..OpenOptions::default()
    }
}

#[test]
fn rock_ridge_tree_with_multi_extent_symlink_and_continuation() {
    let img = sample(Options::default());
    let v = open(img.bytes.clone(), OpenOptions::default()).unwrap();
    let i = v.info();
    assert_eq!(i.namespace, Namespace::RockRidge);
    assert!(i.anomalies.is_empty(), "{:?}", i.anomalies);
    assert_eq!(i.confidence(), crate::Confidence::Valid);
    assert_eq!(
        i.rock_ridge.as_ref().unwrap().extensions,
        vec!["RRIP_1991A"]
    );
    assert_eq!(i.joliet.as_ref().unwrap().joliet_level, Some(3));
    assert_eq!(i.sessions.len(), 1);
    assert_eq!(i.session_in_use, Some(1));
    let long = format!("/{LONG}");
    assert_eq!(
        names(&v),
        vec![
            "/Documentos",
            "/Documentos/informe final.pdf",
            "/Documentos/sub",
            "/Documentos/sub/hondo.bin",
            "/Léeme.txt",
            "/enlace",
            "/grande.bin",
            long.as_str(),
            "/vacío.dat",
        ]
    );
    let (d, r) = read_all(&v, "/Documentos/sub/hondo.bin");
    assert_eq!(d, content(3, 5000));
    assert_eq!(r.untrusted_bytes(), 0);
    let e = v.resolve("/grande.bin").unwrap().entry.unwrap();
    assert_eq!(e.extents.len(), 3);
    assert!(e.complete);
    assert_eq!(e.attr_string(), "----m");
    assert!(e.modified().valid().is_some());
    assert_eq!(read_all(&v, "/grande.bin").0, content(4, 5 * BS + 77));
    assert_eq!(read_all(&v, &long).0, content(5, 100));
    assert!(img.nodes[&long].ce_block.is_some());
    let l = v.resolve("/enlace").unwrap().entry.unwrap();
    assert!(l.is_symlink());
    assert_eq!(l.symlink_target().unwrap(), "Documentos/sub/hondo.bin");
    assert_eq!(l.name_source, NameSource::RockRidge);
    assert_eq!(l.rock.as_ref().unwrap().mode, Some(0o120777));
    assert_eq!(read_all(&v, "/vacío.dat").0, Vec::<u8>::new());
    // Sin distinguir mayúsculas y con `\`.
    assert!(v
        .resolve("\\documentos\\SUB")
        .unwrap()
        .entry
        .unwrap()
        .is_dir());
    assert!(matches!(v.resolve("/nada"), Err(IsoError::NotFound { .. })));
    assert!(matches!(
        v.resolve("/Léeme.txt/x"),
        Err(IsoError::NotADirectory { .. })
    ));
    assert!(v.resolve("rel").is_err());
    assert!(v.resolve("/a/../b").is_err());
    // Tablas de rutas coherentes con los dos árboles.
    for w in [TableWhich::Primary, TableWhich::Joliet] {
        let c = v.check_path_tables(w, &NoObserver).unwrap().unwrap();
        assert!(c.consistent(), "{c:?}");
        assert_eq!(c.entries, 3);
        assert_eq!(c.copies_equal, Some(true));
    }
}

#[test]
fn joliet_and_plain_iso_namespaces() {
    let img = sample(Options::default());
    let j = open(img.bytes.clone(), opts(Namespace::Joliet)).unwrap();
    let n = names(&j);
    assert!(
        n.contains(&"/Documentos/informe final.pdf".to_string()),
        "{n:?}"
    );
    assert!(n.contains(&"/Léeme.txt".to_string()));
    let e = j.resolve("/Léeme.txt").unwrap().entry.unwrap();
    assert_eq!((e.name_source, e.version), (NameSource::Joliet, Some(1)));
    assert_eq!(read_all(&j, "/grande.bin").0, content(4, 5 * BS + 77));
    let iso = open(img.bytes.clone(), opts(Namespace::Iso)).unwrap();
    let n = names(&iso);
    assert!(
        n.contains(&"/DOCUMENTOS/INFORME_FINAL.PDF".to_string()),
        "{n:?}"
    );
    assert!(n.contains(&"/ENLACE".to_string()));
    assert_eq!(read_all(&iso, "/l_eme.txt").0, content(1, 3000));
    // Sin Rock Ridge ni Joliet: auto elige ISO9660; pedir lo que no hay es un error.
    let plain = sample(Options {
        joliet: false,
        rock_ridge: false,
        ..Options::default()
    });
    let v = open(plain.bytes.clone(), OpenOptions::default()).unwrap();
    assert_eq!(v.info().namespace, Namespace::Iso);
    for ns in [Namespace::Joliet, Namespace::RockRidge] {
        let e = open(plain.bytes.clone(), opts(ns)).unwrap_err();
        assert_eq!(e.code(), "namespace_unavailable");
    }
    // Solo Joliet: auto lo elige.
    let jo = sample(Options {
        rock_ridge: false,
        ..Options::default()
    });
    let v = open(jo.bytes, OpenOptions::default()).unwrap();
    assert_eq!(v.info().namespace, Namespace::Joliet);
}

#[test]
fn el_torito_catalog_is_reported() {
    let img = sample(Options {
        el_torito: true,
        ..Options::default()
    });
    let v = open(img.bytes.clone(), OpenOptions::default()).unwrap();
    let c = v.info().boot.as_ref().unwrap();
    assert_eq!(Some(c.catalog_block), img.catalog_block);
    assert!(c.issues.is_empty(), "{:?}", c.issues);
    assert_eq!(c.entries.len(), 1);
    assert!(c.entries[0].bootable);
    assert_eq!(c.entries[0].load_rba, img.catalog_block.unwrap() + 1);
    // Catálogo ilegible: se informa y el volumen se abre igual.
    let v = faulty(img.bytes, &[u64::from(img.catalog_block.unwrap()) * 4]);
    assert!(codes(&v).contains(&"boot_catalog_unreadable"));
}

#[test]
fn sessions_are_detected_and_older_ones_can_be_opened() {
    let img = two_sessions(
        &[
            ("viejo.txt", content(10, 900)),
            ("comun.txt", content(11, 50)),
        ],
        &[
            ("comun.txt", content(12, 60)),
            ("nuevo.txt", content(13, 70)),
        ],
    );
    let v = open(img.clone(), OpenOptions::default()).unwrap();
    let s = &v.info().sessions;
    assert_eq!(s.len(), 2, "{s:?}");
    assert_eq!(s[0].start, 32);
    assert!(!s[0].at_sector_16 && s[1].at_sector_16);
    assert_eq!(v.info().session_in_use, Some(2));
    assert!(v.info().anomalies.is_empty(), "{:?}", v.info().anomalies);
    assert_eq!(names(&v), vec!["/comun.txt", "/nuevo.txt"]);
    assert_eq!(read_all(&v, "/comun.txt").0, content(12, 60));
    let old = open(
        img.clone(),
        OpenOptions {
            session: Some(1),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert_eq!(names(&old), vec!["/comun.txt", "/viejo.txt"]);
    assert_eq!(read_all(&old, "/viejo.txt").0, content(10, 900));
    assert!(codes(&old).contains(&"newer_session"));
    // libisoburn escribe en cada sesión añadida su tamaño relativo a su inicio.
    let mut rel = img.clone();
    for x in s.iter().filter(|x| x.start > 0) {
        let at = (x.start as usize + 16) * BS + 80;
        let size = (x.volume_space_size - x.start as u32).to_le_bytes();
        rel[at..at + 4].copy_from_slice(&size);
        rel[at + 4..at + 8].copy_from_slice(&(x.volume_space_size - x.start as u32).to_be_bytes());
    }
    let v = open(rel.clone(), OpenOptions::default()).unwrap();
    let starts: Vec<u64> = v.info().sessions.iter().map(|x| x.start).collect();
    assert_eq!(starts, s.iter().map(|x| x.start).collect::<Vec<_>>());
    let old = open(
        rel,
        OpenOptions {
            session: Some(1),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let e = old.resolve("/viejo.txt").unwrap().entry.unwrap();
    assert!(
        old.layout(&e).issues.is_empty(),
        "{:?}",
        old.layout(&e).issues
    );
    assert_eq!(read_all(&old, "/viejo.txt").0, content(10, 900));
    let e = open(
        img,
        OpenOptions {
            session: Some(3),
            ..OpenOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(e.code(), "session_out_of_range");
}

#[test]
fn damaged_descriptors_strict_and_tolerant() {
    let img = sample(Options::default());
    let pvd = img.pvd_sector as usize * BS;
    // Mitades distintas del tamaño del volumen: estricto rechaza el primario y usa Joliet.
    let mut b = img.bytes.clone();
    b[pvd + 87] ^= 1;
    let v = open(b.clone(), OpenOptions::default()).unwrap();
    assert_eq!(v.info().namespace, Namespace::Joliet);
    assert!(codes(&v).contains(&"primary_rejected"));
    assert!(matches!(
        v.info().confidence(),
        crate::Confidence::ValidWithFixes(_)
    ));
    let t = open(
        b,
        OpenOptions {
            mode: ValidationMode::Tolerant,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert_eq!(t.info().namespace, Namespace::RockRidge);
    assert!(codes(&t).contains(&"vd_both_endian_mismatch"));
    assert!(matches!(
        t.info().confidence(),
        crate::Confidence::Suspicious(_)
    ));
    // Primario ilegible: Joliet, con la anomalía.
    let v = faulty(img.bytes.clone(), &[img.pvd_sector * 4 + 1]);
    assert_eq!(v.info().namespace, Namespace::Joliet);
    let c = codes(&v);
    assert!(c.contains(&"descriptor_unreadable") && c.contains(&"primary_missing"));
    // Sin terminador.
    let mut b = img.bytes.clone();
    b[img.terminator_sector as usize * BS + 1] = b'X';
    let v = open(b, OpenOptions::default()).unwrap();
    assert!(codes(&v).contains(&"no_terminator"));
    // Ni primario ni Joliet.
    let mut b = img.bytes.clone();
    b[pvd + 1] = b'X';
    let e = open(b, OpenOptions::default()).unwrap_err();
    assert_eq!(e.code(), "not_iso");
    assert!(e.to_string().contains("sector 16"), "{e}");
    let e = open(vec![0u8; 4096], OpenOptions::default()).unwrap_err();
    assert_eq!(e.code(), "not_iso");
    // Truncado: los bytes que faltan son «fuera del origen», nunca datos.
    let mut b = img.bytes.clone();
    let big = img.nodes["/grande.bin"].extents[2] as usize * BS;
    b.truncate(big + 512);
    let v = open(b, OpenOptions::default()).unwrap();
    assert!(codes(&v).contains(&"volume_truncated"));
    let (data, r) = read_all(&v, "/grande.bin");
    assert_eq!(data.len(), 5 * BS + 77);
    assert!(r.count(RangeState::OutsideSource) > 0);
}

#[test]
fn unreadable_sectors_are_never_data() {
    let img = sample(Options::default());
    let root = img.nodes["/"].extents[0];
    let hondo = img.nodes["/Documentos/sub/hondo.bin"].extents[0];
    let v = faulty(img.bytes.clone(), &[u64::from(hondo) * 4 + 1]);
    let (data, r) = read_all(&v, "/Documentos/sub/hondo.bin");
    assert_eq!(r.count(RangeState::Unreadable), 512);
    assert_eq!(&data[512..516], b"BAD!");
    assert_eq!(&data[..512], &content(3, 5000)[..512]);
    assert_eq!(r.untrusted[0].lbas, Some((u64::from(hondo) * 4 + 1, 1)));
    // Raíz del primario ilegible: el listado queda vacío y lo dice.
    let pvd = img.pvd_sector as usize * BS + 156 + 10;
    let size = u32::from_le_bytes(img.bytes[pvd..pvd + 4].try_into().unwrap()) as usize;
    let sectors = size / BS;
    let bad: Vec<u64> = (0..sectors as u64)
        .map(|k| u64::from(root) * 4 + k * 4 + 2)
        .collect();
    // Sin el «.» de la raíz no se ve Rock Ridge: auto pasaría a Joliet; se pide ISO9660.
    assert_eq!(
        faulty(img.bytes.clone(), &bad).info().namespace,
        Namespace::Joliet
    );
    let d = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap())
        .with_bad(bad.iter().copied());
    let v = IsoVolume::open(Arc::new(d), opts(Namespace::Iso)).unwrap();
    let l = v.list_dir(v.root()).unwrap();
    assert!(l.entries.is_empty());
    assert_eq!(l.unreadable_sectors(), sectors);
    let w = v.walk(v.root(), "", &mut |_| true).unwrap().unwrap();
    assert_eq!(w.unreadable_sectors(), sectors);
    // La tabla de rutas ve los directorios que el árbol ya no alcanza.
    let c = v
        .check_path_tables(TableWhich::Primary, &NoObserver)
        .unwrap()
        .unwrap();
    assert!(c.tree_incomplete);
    assert_eq!(c.missing_in_tree.len(), 2, "{c:?}");
    assert!(c
        .missing_in_tree
        .iter()
        .any(|(p, _)| p == "/DOCUMENTOS/SUB"));
    // Una copia de la tabla ilegible: se usa la otra.
    let v = faulty(img.bytes.clone(), &[u64::from(img.path_tables[0]) * 4]);
    let c = v
        .check_path_tables(TableWhich::Primary, &NoObserver)
        .unwrap()
        .unwrap();
    assert!(c.unreadable());
    assert_eq!(c.used, Some('M'));
    assert!(c.consistent(), "{c:?}");
}

#[test]
fn path_table_disagreements_are_reported() {
    let img = sample(Options::default());
    let mut b = img.bytes.clone();
    // Entrada 2 (DOCUMENTOS) de la tabla L apunta a otro bloque.
    let at = img.path_tables[0] as usize * BS + 10 + 2;
    b[at] = b[at].wrapping_add(50);
    let v = open(b, OpenOptions::default()).unwrap();
    let c = v
        .check_path_tables(TableWhich::Primary, &NoObserver)
        .unwrap()
        .unwrap();
    assert_eq!(c.copies_equal, Some(false));
    assert!(!c.consistent());
    assert_eq!(c.missing_in_tree.len(), 1, "{c:?}");
    assert_eq!(c.missing_in_table.len(), 1);
    assert_eq!(c.missing_in_table[0].0, "/DOCUMENTOS");
    // Cancelación.
    struct Stop;
    impl crate::IsoObserver for Stop {
        fn cancelled(&self) -> bool {
            true
        }
        fn progress(&self, _: u64, _: u64) {}
    }
    assert!(v
        .check_path_tables(TableWhich::Joliet, &Stop)
        .unwrap()
        .is_none());
}

#[test]
fn directory_loops_depth_and_continuation_loops_are_bounded() {
    let img = sample(Options::default());
    // «sub» apunta a la raíz: ciclo.
    let mut b = img.bytes.clone();
    let rec = img.nodes["/Documentos/sub"].iso_record as usize;
    let root = img.nodes["/"].extents[0];
    b[rec + 2..rec + 6].copy_from_slice(&root.to_le_bytes());
    b[rec + 6..rec + 10].copy_from_slice(&root.to_be_bytes());
    let v = open(b, OpenOptions::default()).unwrap();
    let w = v.walk(v.root(), "", &mut |_| true).unwrap().unwrap();
    assert_eq!(w.cycles, 1);
    // Bucle de continuaciones: el PX del área del nombre largo pasa a ser un CE hacia ella misma.
    let mut b = img.bytes.clone();
    let blk = img.nodes[&format!("/{LONG}")].ce_block.unwrap();
    let ce = blk as usize * BS;
    assert_eq!(&b[ce..ce + 2], b"PX");
    let px_len = usize::from(b[ce + 2]);
    let mut d = Vec::new();
    for x in [blk, 0, 28] {
        d.extend_from_slice(&crate::susp::both(x));
    }
    let mut e = crate::susp::entry(b"CE", &d);
    let pad = px_len - e.len() - 4;
    e.extend(crate::susp::entry(b"PD", &vec![0; pad]));
    b[ce..ce + px_len].copy_from_slice(&e);
    let v = open(b, OpenOptions::default()).unwrap();
    let l = v.list_dir(v.root()).unwrap();
    assert!(
        l.issues.iter().any(|i| i.code() == "susp_ce_loop"),
        "{:?}",
        l.issues
    );
    // Árbol más profundo que el límite.
    let mut bd = Builder::new(Options {
        joliet: false,
        ..Options::default()
    });
    let mut d = bd.root();
    for k in 0..(crate::volume::MAX_DEPTH + 4) {
        d = bd.dir(d, &format!("d{k}"));
    }
    let v = open(bd.finish().bytes, OpenOptions::default()).unwrap();
    let w = v.walk(v.root(), "", &mut |_| true).unwrap().unwrap();
    assert_eq!(w.depth_limited, 1);
    assert_eq!(w.directories as usize, crate::volume::MAX_DEPTH);
    let c = v
        .check_path_tables(TableWhich::Primary, &NoObserver)
        .unwrap()
        .unwrap();
    assert!(c.tree_incomplete);
}

#[test]
fn rock_ridge_relocated_directories_are_followed() {
    // Reubicación al estilo de genisoimage: «hondo» vive en /rr_moved con RE y su lugar lógico
    // tiene un registro de fichero con CL.
    let mut bd = Builder::new(Options {
        joliet: false,
        ..Options::default()
    });
    let r = bd.root();
    let a = bd.dir(r, "a");
    bd.file(a, "marcador", &[]);
    let moved = bd.dir(r, "rr_moved");
    let deep = bd.dir(moved, "hondo");
    bd.file(deep, "f.txt", &content(7, 300));
    let img = bd.finish();
    let mut b = img.bytes.clone();
    let deep_blk = img.nodes["/rr_moved/hondo"].extents[0];
    // Se sustituye el PX del registro por la entrada nueva y relleno (PD).
    let mut swap = |rec: usize, ident_len: usize, new: Vec<u8>| {
        let su = rec + 33 + ident_len + usize::from(ident_len.is_multiple_of(2));
        assert_eq!(&b[su..su + 2], b"PX");
        let px_len = usize::from(b[su + 2]);
        let mut repl = new;
        let pad = px_len - repl.len() - 4;
        repl.extend(crate::susp::entry(b"PD", &vec![0; pad]));
        b[su..su + px_len].copy_from_slice(&repl);
    };
    swap(
        img.nodes["/rr_moved/hondo"].iso_record as usize,
        5,
        crate::susp::entry(b"RE", b""),
    );
    swap(
        img.nodes["/a/marcador"].iso_record as usize,
        "MARCADOR.;1".len(),
        crate::susp::entry(b"CL", &crate::susp::both(deep_blk)),
    );
    let v = open(b, OpenOptions::default()).unwrap();
    let n = names(&v);
    assert!(n.contains(&"/a/marcador/f.txt".to_string()), "{n:?}");
    assert!(!n.contains(&"/rr_moved/hondo".to_string()), "{n:?}");
    let moved = v.resolve("/rr_moved").unwrap().entry.unwrap();
    let l = v.list_dir(v.subdir(&moved).unwrap()).unwrap();
    assert_eq!(l.relocated_hidden, 1);
    let e = v.resolve("/a/marcador").unwrap().entry.unwrap();
    assert!(e.relocated && e.is_dir());
    assert_eq!(read_all(&v, "/a/marcador/f.txt").0, content(7, 300));
}

#[test]
fn multi_extent_without_its_last_record_is_flagged() {
    let img = sample(Options::default());
    let mut b = img.bytes.clone();
    // El último registro de «grande.bin» pasa a tener el indicador de multiextensión.
    let first = img.nodes["/grande.bin"].iso_record as usize;
    let second = first + usize::from(b[first]);
    let third = second + usize::from(b[second]);
    b[third + 25] |= 0x80;
    let v = open(b, OpenOptions::default()).unwrap();
    let l = v.list_dir(v.root()).unwrap();
    let e = l.entries.iter().find(|e| e.name == "grande.bin").unwrap();
    assert!(!e.complete);
    assert!(l
        .issues
        .iter()
        .any(|i| i.code() == "multi_extent_incomplete"));
    assert!(v
        .layout(e)
        .issues
        .contains(&crate::LayoutIssue::MultiExtentIncomplete));
}

#[test]
fn fuzzed_images_never_panic() {
    let img = sample(Options {
        el_torito: true,
        ..Options::default()
    });
    let mut x = 0x9E37_79B9u32;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x as usize
    };
    // Zona de metadatos: descriptores, tablas, directorios y áreas de continuación.
    let meta_end = img.nodes["/Léeme.txt"].extents[0] as usize * BS;
    for round in 0..300usize {
        let mut b = img.bytes.clone();
        for _ in 0..(1 + round % 40) {
            let at = 16 * BS + rnd() % (meta_end - 16 * BS);
            b[at] = rnd() as u8;
        }
        let mode = if round % 2 == 0 {
            ValidationMode::Strict
        } else {
            ValidationMode::Tolerant
        };
        let ns = [
            Namespace::Auto,
            Namespace::Iso,
            Namespace::RockRidge,
            Namespace::Joliet,
        ][round % 4];
        let Ok(v) = open(
            b,
            OpenOptions {
                mode,
                namespace: ns,
                ..OpenOptions::default()
            },
        ) else {
            continue;
        };
        let mut files = Vec::new();
        let _ = v.walk(v.root(), "", &mut |it| {
            if !it.entry.is_dir() && files.len() < 20 {
                files.push(it.entry.clone());
            }
            true
        });
        for e in files {
            let l = v.layout(&e);
            let _ = v.read(&l, 0, 4096);
        }
        for w in [TableWhich::Primary, TableWhich::Joliet] {
            let _ = v.check_path_tables(w, &NoObserver);
        }
    }
}
