//! Pruebas del volumen sobre imágenes sintéticas (`testvol`).

use std::sync::Arc;

use mr_io::{BlockDevice, FaultyDevice, MemDevice};

use crate::catalog::{LinkKind, ParentState, RecordOrigin, ROOT_ID};
use crate::fork::{CopyPolicy, ForkKind, RangeState, Recoverability, DEFAULT_FILL};
use crate::header::Mode;
use crate::testvol::{content, Builder, Geometry, Image};
use crate::volume::{
    AlternateState, Content, HeaderChoice, HeaderSource, HfsVolume, OpenOptions, ORPHANS_FOLDER,
};
use crate::{CatalogEntry, HfsError, Method};

fn open_dev(dev: Arc<dyn BlockDevice>, opts: OpenOptions) -> Result<HfsVolume, HfsError> {
    HfsVolume::open(dev, opts)
}

fn open(bytes: Vec<u8>) -> HfsVolume {
    open_dev(
        Arc::new(MemDevice::new(bytes, 512).unwrap()),
        OpenOptions::default(),
    )
    .unwrap()
}

fn read_all(v: &HfsVolume, e: &CatalogEntry, kind: ForkKind) -> (Vec<u8>, Content) {
    let c = v.content(e, kind).unwrap();
    let mut out = Vec::new();
    let r = v.copy(&c, CopyPolicy::default(), &mut out).unwrap();
    assert_eq!(r.bytes, c.size());
    (out, c)
}

fn get(v: &HfsVolume, path: &str) -> CatalogEntry {
    v.resolve(path).unwrap().entry.unwrap()
}

fn sample() -> (Image, Vec<(&'static str, Vec<u8>)>) {
    let mut b = Builder::new(Geometry::standard());
    let root = b.root();
    let docs = b.mkdir(root, "Documentos");
    let sub = b.mkdir(docs, "Sub");
    let mut files = Vec::new();
    for (i, (dir, name, path, len)) in [
        (root, "léame.txt", "/léame.txt", 100),
        (root, "vacío.bin", "/vacío.bin", 0),
        (docs, "informe.pdf", "/Documentos/informe.pdf", 4096 * 3 + 7),
        (sub, "hondo.dat", "/Documentos/Sub/hondo.dat", 5000),
    ]
    .into_iter()
    .enumerate()
    {
        let data = content(i as u32 + 1, len);
        b.file(dir, name, &data);
        files.push((path, data));
    }
    for i in 0..30 {
        b.file(docs, &format!("f{i:02}.txt"), &content(100 + i, 300));
    }
    (b.finish(), files)
}

#[test]
fn opens_lists_and_reads_live_files() {
    let (img, files) = sample();
    let v = open(img.bytes.clone());
    let i = v.info();
    assert!(i.anomalies.is_empty(), "{:?}", i.anomalies);
    assert_eq!(i.alternate, AlternateState::Matches);
    assert_eq!(i.source, HeaderSource::Primary);
    assert!(!i.case_sensitive);
    assert!(i.catalog.depth >= 2, "el catálogo de prueba tiene índices");
    assert_eq!(i.confidence(), crate::Confidence::Valid);
    let root = v.list_dir(ROOT_ID, false).unwrap();
    assert!(root.issues.is_empty());
    let names: Vec<&str> = root.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Documentos", "léame.txt", "vacío.bin"]);
    for (path, data) in &files {
        let e = get(&v, path);
        let (got, c) = read_all(&v, &e, ForkKind::Data);
        assert_eq!(&got, data, "{path}");
        assert!(matches!(c, Content::Fork(ref l) if l.is_complete() && l.issues.is_empty()));
    }
    // Rutas sin distinguir mayúsculas y con el nombre compuesto o descompuesto.
    assert_eq!(get(&v, "/documentos/SUB/Hondo.DAT").name, "hondo.dat");
    assert_eq!(get(&v, "/LE\u{301}AME.TXT").name, "léame.txt");
    assert!(matches!(v.resolve("/nada"), Err(HfsError::NotFound { .. })));
    assert!(matches!(
        v.resolve("/léame.txt/x"),
        Err(HfsError::NotADirectory { .. })
    ));
    assert!(matches!(
        v.resolve("/../x"),
        Err(HfsError::InvalidPath { .. })
    ));
    let docs = v.list_dir(get(&v, "/Documentos").cnid, false).unwrap();
    assert_eq!(docs.entries.len(), 32);
    let mut seen = Vec::new();
    let s = v
        .walk(ROOT_ID, "", false, &mut |it| {
            seen.push(it.path.clone());
            true
        })
        .unwrap()
        .unwrap();
    assert_eq!(s.files, 34);
    assert_eq!(s.directories, 2);
    assert!(seen.contains(&"/Documentos/Sub/hondo.dat".to_string()));
    // Cancelación del recorrido.
    assert!(v
        .walk(ROOT_ID, "", false, &mut |_| false)
        .unwrap()
        .is_none());
}

#[test]
fn hfsx_case_sensitive_names_are_distinct() {
    let mut b = Builder::new(Geometry::hfsx_case_sensitive());
    let r = b.root();
    b.file(r, "a.txt", b"minuscula");
    b.file(r, "A.txt", b"MAYUSCULA");
    // Nombre guardado descompuesto (como lo escribe HFS+).
    let units: Vec<u16> = "n\u{303}u.txt".encode_utf16().collect();
    b.file_units(r, &units, b"enie");
    let v = open(b.finish().bytes);
    assert!(v.info().case_sensitive);
    assert_eq!(v.header().flavor, crate::Flavor::Hfsx);
    let (a, _) = read_all(&v, &get(&v, "/a.txt"), ForkKind::Data);
    let (b2, _) = read_all(&v, &get(&v, "/A.txt"), ForkKind::Data);
    assert_eq!(
        (a.as_slice(), b2.as_slice()),
        (&b"minuscula"[..], &b"MAYUSCULA"[..])
    );
    assert!(v.resolve("/A.TXT").is_err());
    assert_eq!(get(&v, "/ñu.txt").name_units, units);
}

#[test]
fn overflow_extents_resource_forks_and_small_blocks() {
    for geo in [Geometry::standard(), Geometry::small_blocks()] {
        let bs = geo.block_size as usize;
        let mut b = Builder::new(geo);
        let r = b.root();
        let big = content(7, bs * 21 + 5);
        b.fragmented(r, "fragmentado.bin", &big);
        let rsrc = content(8, 777);
        b.file_with_rsrc(r, "con recursos", b"datos", &rsrc);
        let v = open(b.finish().bytes);
        let e = get(&v, "/fragmentado.bin");
        assert!(e.data_fork.record_blocks() < 22);
        let (got, c) = read_all(&v, &e, ForkKind::Data);
        assert_eq!(got, big);
        let Content::Fork(l) = c else { panic!() };
        assert!(l.is_complete() && l.issues.is_empty(), "{:?}", l.issues);
        assert_eq!(l.extents.len(), 22);
        let e = get(&v, "/con recursos");
        assert_eq!(read_all(&v, &e, ForkKind::Resource).0, rsrc);
        assert_eq!(read_all(&v, &e, ForkKind::Data).0, b"datos");
        // Lectura parcial con desplazamiento.
        let c = v
            .content(&get(&v, "/fragmentado.bin"), ForkKind::Data)
            .unwrap();
        let ch = v.read(&c, bs as u64 - 3, 10, DEFAULT_FILL).unwrap();
        assert_eq!(ch.data, &big[bs - 3..bs + 7]);
        assert!(ch.all_trustworthy());
    }
}

#[test]
fn hard_links_symlinks_and_directory_links() {
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    let d = b.mkdir(r, "dir");
    let data = content(3, 9000);
    let t = b.file(d, "original.bin", &data);
    b.hard_link(r, "enlace.bin", t);
    b.symlink(r, "simbolico", "dir/original.bin");
    let target = b.mkdir(r, "carpeta");
    b.file(target, "dentro.txt", b"hola");
    b.dir_link(r, "atajo", target);
    let v = open(b.finish().bytes);
    assert!(v.info().private_data_dir.is_some());
    assert!(v.info().private_dir_dir.is_some());
    for p in ["/dir/original.bin", "/enlace.bin"] {
        let e = get(&v, p);
        assert!(matches!(e.link, LinkKind::Hard { .. }), "{p}");
        assert!(e.link_target.is_some());
        assert_eq!(read_all(&v, &e, ForkKind::Data).0, data, "{p}");
    }
    let s = get(&v, "/simbolico");
    assert!(s.is_symlink());
    assert_eq!(
        v.symlink_target(&s).unwrap().as_deref(),
        Some("dir/original.bin")
    );
    let a = get(&v, "/atajo");
    assert!(a.is_dir());
    assert_eq!(get(&v, "/atajo/dentro.txt").name, "dentro.txt");
    assert_eq!(get(&v, "/carpeta/dentro.txt").name, "dentro.txt");
    // El recorrido no entra en las carpetas privadas y no repite la carpeta enlazada.
    let mut paths = Vec::new();
    let s = v
        .walk(ROOT_ID, "", false, &mut |it| {
            paths.push(it.path.clone());
            true
        })
        .unwrap()
        .unwrap();
    assert!(paths.iter().all(|p| !p.contains("Private")), "{paths:?}");
    // «carpeta» y «atajo» llevan a la misma carpeta: la segunda no se repite.
    assert_eq!(s.cycles, 1);
    assert!(paths.iter().any(|p| p.ends_with("/dentro.txt")));
}

#[test]
fn decmpfs_inline_resource_and_unsupported() {
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    let small = b"texto repetido ".repeat(50);
    let big: Vec<u8> = (0..200_000u32)
        .map(|i| (i % 7) as u8 + (i / 9000) as u8)
        .collect();
    b.compressed(r, "inline.txt", &small, 3);
    b.compressed(r, "crudo.txt", b"sin comprimir", 1);
    b.compressed(r, "recursos.bin", &big, 4);
    b.compressed(r, "lzvn.bin", b"xxxx", 8);
    let v = open(b.finish().bytes);
    let (got, c) = read_all(&v, &get(&v, "/inline.txt"), ForkKind::Data);
    assert_eq!(got, small);
    assert_eq!(c.method(), Some(Method::InlineZlib));
    assert_eq!(
        read_all(&v, &get(&v, "/crudo.txt"), ForkKind::Data).0,
        b"sin comprimir"
    );
    let e = get(&v, "/recursos.bin");
    assert!(e.is_compressed());
    let (got, c) = read_all(&v, &e, ForkKind::Data);
    assert_eq!(got.len(), big.len());
    assert!(got == big);
    assert_eq!(c.method(), Some(Method::ResourceZlib));
    // Lectura que cruza bloques de 64 KiB.
    let ch = v.read(&c, 65_530, 20, DEFAULT_FILL).unwrap();
    assert_eq!(ch.data, &big[65_530..65_550]);
    let e = get(&v, "/lzvn.bin");
    let c = v.content(&e, ForkKind::Data).unwrap();
    assert_eq!(c.issue_codes(), ["decmpfs_unsupported"]);
    let mut out = Vec::new();
    let rep = v.copy(&c, CopyPolicy::default(), &mut out).unwrap();
    assert_eq!(rep.count(RangeState::Undecodable), 4);
    assert_eq!(out, DEFAULT_FILL);
}

#[test]
fn deleted_records_are_found_with_their_reliability() {
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    let d = b.mkdir(r, "docs");
    let free_data = content(11, 10_000);
    b.deleted_in_free_node(d, "borrado.bin", &free_data);
    let slack_data = content(12, 3000);
    b.deleted_in_slack(r, "en hueco.txt", &slack_data);
    let new = b.file(r, "nuevo.bin", &content(13, 8192));
    b.deleted_reused(r, "pisado.bin", 8192, new);
    let gone = b.deleted_dir_in_free_node(r, "carpeta borrada");
    b.deleted_in_free_node(gone, "hijo.txt", b"hijo");
    b.deleted_in_free_node(999, "huerfano.txt", b"sin padre");
    let live = b.file(r, "vivo.txt", b"vivo");
    b.stale_copy(live);
    let v = open(b.finish().bytes);
    let scan = v.deleted(&crate::NoObserver).unwrap().unwrap();
    assert_eq!(scan.stale_live_copies, 1, "{scan:?}");
    assert!(scan.unreadable_nodes.is_empty());
    let find = |n: &str| {
        scan.entries
            .iter()
            .find(|e| e.name == n)
            .unwrap_or_else(|| panic!("{n} no encontrado"))
            .clone()
    };
    let e = find("borrado.bin");
    let di = e.deleted.unwrap();
    assert_eq!(
        (di.origin, di.parent),
        (RecordOrigin::FreeNode, ParentState::Live)
    );
    let (got, c) = read_all(&v, &e, ForkKind::Data);
    assert_eq!(got, free_data);
    assert_eq!(c.recoverability(), Some(Recoverability::Likely));
    let e = find("en hueco.txt");
    assert_eq!(e.deleted.unwrap().origin, RecordOrigin::NodeSlack);
    assert_eq!(read_all(&v, &e, ForkKind::Data).0, slack_data);
    let e = find("pisado.bin");
    let (got, c) = read_all(&v, &e, ForkKind::Data);
    assert_eq!(c.recoverability(), Some(Recoverability::None));
    assert_eq!(got, DEFAULT_FILL.repeat(2048), "patrón en lo reasignado");
    assert_eq!(c.issue_codes(), ["blocks_allocated"]);
    assert_eq!(
        find("hijo.txt").deleted.unwrap().parent,
        ParentState::Deleted
    );
    assert_eq!(
        find("huerfano.txt").deleted.unwrap().parent,
        ParentState::Missing
    );
    // Listados y recorrido con borrados.
    let l = v.list_dir(get(&v, "/docs").cnid, true).unwrap();
    assert_eq!(l.entries.iter().filter(|e| e.is_deleted()).count(), 1);
    let mut paths = Vec::new();
    v.walk(ROOT_ID, "", true, &mut |it| {
        paths.push((it.path.clone(), it.entry.is_deleted()));
        true
    })
    .unwrap()
    .unwrap();
    for p in [
        "/docs/borrado.bin",
        "/en hueco.txt",
        "/carpeta borrada/hijo.txt",
    ] {
        assert!(paths.contains(&(p.to_string(), true)), "{p}: {paths:?}");
    }
    assert!(paths
        .iter()
        .any(|(p, _)| p == &format!("/{ORPHANS_FOLDER}/huerfano.txt")));
    assert!(!paths.iter().any(|(p, d)| p == "/vivo.txt" && *d));
    // Sin borrados, nada de eso.
    let mut n = 0;
    v.walk(ROOT_ID, "", false, &mut |it| {
        assert!(!it.entry.is_deleted());
        n += 1;
        true
    })
    .unwrap();
    assert_eq!(n, 3);
}

#[test]
fn unreadable_sectors_never_become_data_or_structure() {
    let (img, files) = sample();
    let v = open(img.bytes.clone());
    let e = get(&v, "/Documentos/informe.pdf");
    let first = e.data_fork.extents[0].start_block as u64 * 4096 / 512;
    // Hoja con el registro de «f20.txt» (dentro de /Documentos).
    let needle: Vec<u8> = "f20.txt"
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    let leaf = *img
        .catalog_leaves
        .iter()
        .find(|&&n| {
            img.bytes[img.catalog_node(n)]
                .windows(needle.len())
                .any(|w| w == needle)
        })
        .unwrap();
    let leaf_lba = img.catalog_node(leaf).start as u64 / 512;
    let dev = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap())
        .with_bad([first + 1, leaf_lba + 2]);
    let v = open_dev(Arc::new(dev), OpenOptions::default()).unwrap();
    let docs = v.list_dir(get(&v, "/Documentos").cnid, false).unwrap();
    assert!(
        docs.issues.iter().any(|i| i.code() == "tree_chain_broken"),
        "{:?}",
        docs.issues
    );
    let e = get(&v, "/Documentos/informe.pdf");
    let c = v.content(&e, ForkKind::Data).unwrap();
    let mut out = Vec::new();
    let rep = v.copy(&c, CopyPolicy::default(), &mut out).unwrap();
    assert_eq!(rep.count(RangeState::Unreadable), 512);
    assert_eq!(rep.untrusted[0].lbas, Some((first + 1, 1)));
    assert_eq!(&out[512..516], &DEFAULT_FILL);
    assert_eq!(&out[..512], &files[2].1[..512]);
    // La búsqueda de borrados informa el nodo ilegible y no lo talla.
    let scan = v.deleted(&crate::NoObserver).unwrap().unwrap();
    assert_eq!(scan.unreadable_nodes, vec![leaf]);
}

#[test]
fn headers_alternate_wrapper_and_modes() {
    let (img, _) = sample();
    // Principal destruida: se usa la alternativa.
    let mut bad = img.bytes.clone();
    bad[1024] = 0;
    let v = open(bad.clone());
    assert_eq!(v.info().source, HeaderSource::Alternate);
    assert_eq!(v.info().anomalies[0].code(), "header_primary_invalid");
    assert_eq!(v.list_dir(ROOT_ID, false).unwrap().entries.len(), 3);
    let only_primary = OpenOptions {
        header: HeaderChoice::Primary,
        ..OpenOptions::default()
    };
    let e = open_dev(Arc::new(MemDevice::new(bad, 512).unwrap()), only_primary).unwrap_err();
    assert_eq!(e.code(), "not_hfsplus");
    // Alternativa distinta.
    let mut alt = img.bytes.clone();
    let a = alt.len() - 1024 + 44;
    alt[a + 3] ^= 1;
    let v = open(alt);
    assert_eq!(v.info().anomalies[0].code(), "header_alternate_differs");
    // Versión rara: estricto la rechaza, tolerante la informa.
    let mut ver = img.bytes.clone();
    ver[1027] = 9;
    let dev = || Arc::new(MemDevice::new(ver.clone(), 512).unwrap()) as Arc<dyn BlockDevice>;
    let tolerant = OpenOptions {
        mode: Mode::Tolerant,
        ..OpenOptions::default()
    };
    let v = open_dev(dev(), tolerant).unwrap();
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "header_version"));
    // En estricto la principal no vale; la alternativa (sana) la sustituye.
    let v = open_dev(dev(), OpenOptions::default()).unwrap();
    assert_eq!(v.info().source, HeaderSource::Alternate);
    // Envoltorio HFS.
    let v = open(img.wrapped());
    assert_eq!(v.info().base, 16 * 512 + 4096);
    assert!(v.info().anomalies.iter().any(|a| a.code() == "hfs_wrapper"));
    assert_eq!(get(&v, "/Documentos/Sub/hondo.dat").name, "hondo.dat");
    // Nada de HFS+.
    let e = open_dev(
        Arc::new(MemDevice::new(vec![0u8; 64 * 1024], 512).unwrap()),
        OpenOptions::default(),
    )
    .unwrap_err();
    assert_eq!(e.code(), "not_hfsplus");
    // Diario.
    let mut b = Builder::new(Geometry::standard());
    b.journaled();
    let v = open(b.finish().bytes);
    assert_eq!(v.info().anomalies[0].code(), "journaled");
    // Truncado.
    let mut t = img.bytes.clone();
    t.truncate(t.len() - 8192);
    let v = open(t);
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "volume_truncated"));
}

#[test]
fn loops_in_the_tree_are_detected() {
    let (img, _) = sample();
    // Cadena de hojas que vuelve a la primera.
    let mut b = img.bytes.clone();
    let last = *img.catalog_leaves.last().unwrap();
    let first = img.catalog_leaves[0];
    let r = img.catalog_node(last);
    b[r.start..r.start + 4].copy_from_slice(&first.to_be_bytes());
    let v = open(b);
    let mut n = 0;
    let s = v
        .walk(ROOT_ID, "", false, &mut |_| {
            n += 1;
            true
        })
        .unwrap()
        .unwrap();
    assert!(n >= 35);
    let _ = s;
    // Índice que apunta a sí mismo: se recorre la cadena desde la primera hoja.
    let mut b = img.bytes.clone();
    let r = img.catalog_node(img.catalog_root);
    let first_rec = 14usize;
    let klen = u16::from_be_bytes([b[r.start + first_rec], b[r.start + first_rec + 1]]) as usize;
    let p = r.start + first_rec + 2 + klen;
    b[p..p + 4].copy_from_slice(&img.catalog_root.to_be_bytes());
    let v = open(b);
    let l = v.list_dir(ROOT_ID, false).unwrap();
    assert_eq!(l.entries.len(), 3);
    assert!(l
        .issues
        .iter()
        .any(|i| matches!(i.code(), "tree_descent_loop" | "tree_descent_failed")));
}

fn codes(v: &HfsVolume, path: &str) -> Vec<&'static str> {
    v.content(&get(v, path), ForkKind::Data)
        .unwrap()
        .issue_codes()
}

#[test]
fn unreadable_attribute_is_not_an_absent_attribute() {
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    b.compressed(r, "z.txt", &b"zz".repeat(40_000), 4);
    let img = b.finish();
    // Hoja de los atributos con un sector ilegible.
    let lba = img.attributes_node(img.attributes_leaves[0]).start as u64 / 512;
    let dev = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([lba]);
    let v = open_dev(Arc::new(dev), OpenOptions::default()).unwrap();
    assert_eq!(codes(&v, "/z.txt"), ["decmpfs_attribute_unreadable"]);
    // Cabecera del árbol dañada: el árbol entero no se puede usar.
    let mut bytes = img.bytes.clone();
    bytes[img.attributes_node(0).start + 8] = 7;
    let v = open(bytes);
    assert_eq!(codes(&v, "/z.txt"), ["decmpfs_attribute_unreadable"]);
    // Árbol sano sin el atributo: ausente de verdad.
    let mut bytes = img.bytes.clone();
    let leaf = img.attributes_node(img.attributes_leaves[0]);
    bytes[leaf.start + 14 + 7] ^= 0x40;
    let v = open(bytes);
    assert_eq!(codes(&v, "/z.txt"), ["decmpfs_attribute_missing"]);
}

#[test]
fn unresolved_hard_links_have_no_content() {
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    let t = b.file(r, "original.bin", &content(3, 9000));
    b.hard_link(r, "enlace.bin", t);
    let mut img = b.finish();
    img.rename_everywhere("iNode", "jNode");
    let v = open(img.bytes);
    let l = v.list_dir(ROOT_ID, false).unwrap();
    assert!(l.issues.iter().any(|i| i.code() == "hard_link_unresolved"));
    for kind in [ForkKind::Data, ForkKind::Resource] {
        let e = v.content(&get(&v, "/enlace.bin"), kind).unwrap_err();
        assert_eq!(e.code(), "hard_link_unresolved");
    }
}

#[test]
fn records_of_a_damaged_leaf_in_use_are_recovered() {
    let (img, _) = sample();
    let docs = get(&open(img.bytes.clone()), "/Documentos").cnid;
    let (leaf, _) = img.catalog_record(docs, "f20.txt");
    let mut bytes = img.bytes.clone();
    let end = img.catalog_node(leaf).end;
    bytes[end - 2..end].copy_from_slice(&16u16.to_be_bytes());
    let v = open(bytes);
    assert!(v.resolve("/Documentos/f20.txt").is_err());
    let scan = v.deleted(&crate::NoObserver).unwrap().unwrap();
    let e = scan
        .entries
        .iter()
        .find(|e| e.name == "f20.txt")
        .expect("registro del nodo dañado");
    assert_eq!(e.deleted.unwrap().origin, RecordOrigin::DamagedNode);
    assert_eq!(e.deleted.unwrap().parent, ParentState::Live);
    // Sus bloques están asignados a él mismo: no son «posiblemente sobrescritos».
    assert_eq!(read_all(&v, e, ForkKind::Data).0, content(120, 300));
    let mut paths = Vec::new();
    v.walk(ROOT_ID, "", true, &mut |it| {
        paths.push(it.path.clone());
        true
    })
    .unwrap()
    .unwrap();
    for i in 0..30 {
        let p = format!("/Documentos/f{i:02}.txt");
        assert_eq!(paths.iter().filter(|x| **x == p).count(), 1, "{p}");
    }
}

#[test]
fn children_of_a_folder_lost_in_a_damaged_leaf_are_reached() {
    let (img, files) = sample();
    let mut bytes = img.bytes.clone();
    let docs = get(&open(img.bytes.clone()), "/Documentos").cnid;
    let (leaf, _) = img.catalog_record(docs, "Sub");
    let end = img.catalog_node(leaf).end;
    bytes[end - 2..end].copy_from_slice(&16u16.to_be_bytes());
    let v = open(bytes);
    let mut found = None;
    v.walk(ROOT_ID, "", true, &mut |it| {
        // La hoja también tenía el registro y el hilo de «Documentos»: cuelga de los huérfanos.
        if it.path.ends_with("/Documentos/Sub/hondo.dat") {
            found = Some(it.entry.clone());
        }
        true
    })
    .unwrap()
    .unwrap();
    let e = found.expect("hijo de la carpeta del nodo dañado");
    assert_eq!(read_all(&v, &e, ForkKind::Data).0, files[3].1);
}

#[test]
fn damaged_index_or_chain_does_not_make_the_walk_quadratic() {
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    for i in 0..200 {
        let d = b.mkdir(r, &format!("d{i:03}"));
        b.file(d, "f", b"x");
    }
    let img = b.finish();
    let mid = img.catalog_leaves[img.catalog_leaves.len() / 2];
    for (bad, complete) in [(img.catalog_root, true), (mid, false)] {
        let lba = img.catalog_node(bad).start as u64 / 512;
        let dev = Arc::new(
            FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([lba]),
        );
        let v = open_dev(dev.clone(), OpenOptions::default()).unwrap();
        let before = dev.read_calls();
        let s = v.walk(ROOT_ID, "", true, &mut |_| true).unwrap().unwrap();
        let reads = dev.read_calls() - before;
        if complete {
            assert_eq!((s.files, s.directories), (200, 200));
            // El nodo ilegible se recuerda: no se relee en cada búsqueda.
            assert!(dev.reads_of(lba) < 20, "{}", dev.reads_of(lba));
        }
        assert!(!s.problems.is_empty());
        let limit = 10 * 200 + 4 * u64::from(img.catalog_nodes);
        assert!(reads < limit, "{reads} lecturas (límite {limit})");
    }
}

#[test]
fn cancellation_reaches_the_tree_scans() {
    /// Se cancela a partir de la consulta `limit`.
    struct After {
        calls: std::sync::atomic::AtomicU32,
        limit: u32,
    }
    impl crate::ScanObserver for After {
        fn cancelled(&self) -> bool {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                >= self.limit
        }
    }
    let (img, _) = sample();
    let lba = img.catalog_node(img.catalog_root).start as u64 / 512;
    let mut complete = 0;
    for n in 1..200 {
        let dev = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap());
        let v = open_dev(Arc::new(dev.with_bad([lba])), OpenOptions::default()).unwrap();
        let obs = After {
            calls: 0.into(),
            limit: n,
        };
        let r = v
            .walk_observed(ROOT_ID, "", false, &obs, &mut |_| true)
            .unwrap();
        // O se cancela o el resultado está completo: nunca un recorrido a medias.
        if let Some(s) = r {
            assert_eq!((s.files, s.directories), (34, 2));
            complete += 1;
        }
        // Lo cancelado no queda en las cachés.
        let l = v.list_dir(ROOT_ID, false).unwrap();
        assert_eq!(l.entries.len(), 3);
        assert!(l.issues.iter().all(|i| i.code() != "cancelled"));
    }
    assert!(complete > 0 && complete < 199, "{complete}");
}

/// Imagen cuyo catálogo declara `nodes` nodos (y un fork de ese tamaño) sin tramos que los cubran.
fn inflated_catalog(nodes: u32) -> Image {
    let (mut img, _) = sample();
    let size = u64::from(nodes) * u64::from(img.node_size);
    let blocks = (size / u64::from(img.block_size)) as u32;
    let alt = img.bytes.len() - 1024;
    for h in [1024, alt] {
        img.bytes[h + 272..h + 280].copy_from_slice(&size.to_be_bytes());
        img.bytes[h + 284..h + 288].copy_from_slice(&blocks.to_be_bytes());
    }
    let n0 = img.catalog_node(0).start;
    img.bytes[n0 + 14 + 22..n0 + 14 + 26].copy_from_slice(&nodes.to_be_bytes());
    img
}

#[test]
fn declared_node_count_is_bounded_by_the_mapped_blocks() {
    let img = inflated_catalog(200_000);
    let real = u64::from(img.catalog_nodes);
    let tolerant = OpenOptions {
        mode: Mode::Tolerant,
        ..OpenOptions::default()
    };
    let dev = || Arc::new(MemDevice::new(img.bytes.clone(), 512).unwrap());
    let v = open_dev(dev(), tolerant).unwrap();
    assert_eq!(v.list_dir(ROOT_ID, false).unwrap().entries.len(), 3);
    let scan = v.deleted(&crate::NoObserver).unwrap().unwrap();
    assert!(scan.nodes_scanned < real, "{}", scan.nodes_scanned);
    assert!(scan.unreadable_nodes.is_empty());
    // En estricto, un fork especial con más bloques que el volumen se rechaza.
    let e = open_dev(dev(), OpenOptions::default()).unwrap_err();
    assert!(e.to_string().contains("más bloques que el volumen"), "{e}");
}

#[test]
fn a_size_above_the_volume_is_cut_and_reported() {
    let (mut img, files) = sample();
    let docs = get(&open(img.bytes.clone()), "/Documentos").cnid;
    let (_, at) = img.catalog_record(docs, "informe.pdf");
    for size in [1u64 << 56, u64::MAX] {
        img.bytes[at + 88..at + 96].copy_from_slice(&size.to_be_bytes());
        let v = open(img.bytes.clone());
        let c = v
            .content(&get(&v, "/Documentos/informe.pdf"), ForkKind::Data)
            .unwrap();
        assert_eq!(c.size(), 4096 * 4);
        assert_eq!(c.issue_codes(), ["size_above_volume"]);
        let mut out = Vec::new();
        v.copy(&c, CopyPolicy::default(), &mut out).unwrap();
        assert_eq!(&out[..files[2].1.len()], &files[2].1[..]);
    }
    // Lo mismo en un comprimido cuyo método no se admite.
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    b.compressed(r, "lzvn.bin", b"xxxx", 8);
    let mut img = b.finish();
    let leaf = img.attributes_node(img.attributes_leaves[0]);
    let magic = img.bytes[leaf.clone()]
        .windows(4)
        .position(|w| w == b"fpmc")
        .unwrap();
    let p = leaf.start + magic + 8;
    img.bytes[p..p + 8].copy_from_slice(&(1u64 << 56).to_le_bytes());
    let v = open(img.bytes);
    let e = v.content(&get(&v, "/lzvn.bin"), ForkKind::Data).unwrap();
    assert_eq!(e.size(), 0);
    assert!(e.issue_codes().contains(&"decmpfs_size_implausible"));
}

/// Generador pseudoaleatorio determinista.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn fuzzed_volumes_never_panic_or_hang() {
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    let d = b.mkdir(r, "d");
    for i in 0..20 {
        b.file(d, &format!("f{i}"), &content(i, 700 * i as usize));
    }
    b.fragmented(r, "frag", &content(99, 4096 * 12));
    b.compressed(r, "z", &content(5, 70_000), 4);
    b.deleted_in_free_node(d, "x", b"y");
    let img = b.finish();
    let cat = img.catalog_offset as usize;
    let cat_len = img.catalog_nodes as usize * img.node_size as usize;
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for round in 0..300 {
        let mut bytes = img.bytes.clone();
        let flips = 1 + (rng.next() % 24) as usize;
        for _ in 0..flips {
            let p = match rng.next() % 4 {
                0 => 1024 + (rng.next() % 512) as usize,
                _ => cat + (rng.next() as usize % cat_len),
            };
            bytes[p] = rng.next() as u8;
        }
        let mode = if round % 2 == 0 {
            Mode::Strict
        } else {
            Mode::Tolerant
        };
        let opts = OpenOptions {
            mode,
            ..OpenOptions::default()
        };
        let Ok(v) = open_dev(Arc::new(MemDevice::new(bytes, 512).unwrap()), opts) else {
            continue;
        };
        let mut items = Vec::new();
        let _ = v.walk(ROOT_ID, "", true, &mut |it| {
            items.push(it.entry.clone());
            items.len() < 10_000
        });
        for e in items.iter().take(50) {
            if let Ok(c) = v.content(e, ForkKind::Data) {
                if c.size() < 1 << 22 {
                    let _ = v.copy(&c, CopyPolicy::default(), &mut std::io::sink());
                }
            }
        }
    }
}
