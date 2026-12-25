//! Pruebas del volumen sobre imágenes sintéticas (`testvol`), con daños simulados y fuzzing.

use std::sync::Arc;

use mr_io::{BlockDevice, FaultyDevice, MemDevice};

use crate::testvol::{content, inode_offset, put32, Builder, Options};
use crate::*;

fn open(img: Vec<u8>) -> ExtVolume {
    open_with(img, OpenOptions::default())
}

fn open_with(img: Vec<u8>, o: OpenOptions) -> ExtVolume {
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(img, 512).unwrap());
    ExtVolume::open(dev, o).unwrap()
}

fn read_all(vol: &ExtVolume, l: &FileLayout) -> (Vec<u8>, CopyReport) {
    let mut out = Vec::new();
    let r = vol
        .copy(
            l,
            CopyPolicy {
                include_reallocated_bytes: true,
                ..CopyPolicy::default()
            },
            &mut out,
        )
        .unwrap();
    (out, r)
}

fn entry(vol: &ExtVolume, dir: u32, name: &str, deleted: bool) -> DirEntry {
    vol.list_dir(dir)
        .unwrap()
        .entries
        .into_iter()
        .find(|e| e.name == name.as_bytes() && e.is_deleted() == deleted)
        .unwrap_or_else(|| panic!("{name} (borrado: {deleted})"))
}

#[test]
fn ext2_live_files_indirect_maps_holes_and_symlinks() {
    let mut b = Builder::new(Options::ext2());
    let root = b.root();
    let docs = b.mkdir(root, "docs");
    let small = content(1, 700);
    let big = content(2, 300 * 1024); // 12 directos + indirecto simple + doble (bloques de 1 KiB)
    let mut sparse = content(3, 8 * 1024);
    sparse[2048..5120].fill(0);
    let small_ino = b.file(root, "léeme.txt", &small);
    b.file(docs, "grande.bin", &big);
    b.sparse_file(docs, "disperso.bin", &sparse, &[2, 3, 4]);
    b.symlink(root, "enlace", "docs/grande.bin");
    b.file(root, "vacío", &[]);
    let vol = open(b.finish());
    let i = vol.info();
    assert!(i.anomalies.is_empty(), "{:?}", i.anomalies);
    assert_eq!(i.sb.kind(), "ext2");
    assert_eq!(i.backup, BackupState::Matches);
    assert_eq!(i.journal, JournalState::None);
    assert_eq!(i.confidence(), Confidence::Valid);
    let r = vol.resolve("/docs/grande.bin").unwrap();
    let l = vol.entry_layout(r.entry.as_ref().unwrap()).unwrap();
    assert!(l.is_complete());
    let (data, rep) = read_all(&vol, &l);
    assert_eq!(data, big);
    assert_eq!(rep.untrusted_bytes(), 0);
    let e = entry(&vol, ROOT_INO, "léeme.txt", false);
    assert_eq!(read_all(&vol, &vol.entry_layout(&e).unwrap()).0, small);
    assert_eq!(
        e.info.as_ref().unwrap().mtime.secs,
        1_700_000_000 + i64::from(small_ino)
    );
    let e = vol.resolve("/docs/disperso.bin").unwrap().entry.unwrap();
    let l = vol.entry_layout(&e).unwrap();
    let (data, rep) = read_all(&vol, &l);
    assert_eq!(data, sparse);
    assert_eq!(rep.count(RangeState::Sparse), 3 * 1024);
    let e = entry(&vol, ROOT_INO, "enlace", false);
    assert_eq!(e.file_type(), FileType::Symlink);
    assert_eq!(vol.symlink_target(&e).unwrap().unwrap(), b"docs/grande.bin");
    let e = entry(&vol, ROOT_INO, "vacío", false);
    assert_eq!(vol.entry_layout(&e).unwrap().size, 0);
    assert!(matches!(
        vol.resolve("/docs/nada"),
        Err(ExtError::NotFound { .. })
    ));
    assert!(matches!(
        vol.resolve("/léeme.txt/x"),
        Err(ExtError::NotADirectory { .. })
    ));
    assert!(matches!(
        vol.resolve("rel"),
        Err(ExtError::InvalidPath { .. })
    ));
    let mut paths = Vec::new();
    vol.walk(ROOT_INO, "", false, &mut |it| {
        paths.push(it.path.clone());
        true
    })
    .unwrap()
    .unwrap();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "/docs",
            "/docs/disperso.bin",
            "/docs/grande.bin",
            "/enlace",
            "/léeme.txt",
            "/vacío"
        ]
    );
}

#[test]
fn deleted_entries_and_inodes_with_honest_recoverability() {
    let mut b = Builder::new(Options::ext2());
    let root = b.root();
    let keep = content(10, 3000);
    let gone = content(11, 5000);
    let reused = content(12, 2048);
    b.file(root, "a.txt", &keep);
    b.file(root, "borrado.bin", &gone);
    b.file(root, "pisado.bin", &reused);
    let old = b.mkdir(root, "viejo");
    b.file(old, "foto.jpg", &content(13, 1500));
    b.delete(old, "foto.jpg", false);
    b.delete(root, "viejo", false);
    b.delete(root, "borrado.bin", false);
    b.delete(root, "pisado.bin", false);
    // Reutiliza los bloques libres más bajos: los de borrado.bin.
    b.file(root, "nuevo.bin", &content(14, 2048));
    let vol = open(b.finish());
    let l = vol.list_dir(ROOT_INO).unwrap();
    assert!(l.issues.is_empty(), "{:?}", l.issues);
    let del: Vec<String> = l
        .entries
        .iter()
        .filter(|e| e.deleted)
        .map(DirEntry::display_name)
        .collect();
    assert!(del.contains(&"borrado.bin".to_string()), "{del:?}");
    assert!(del.contains(&"viejo".to_string()), "{del:?}");
    let e = entry(&vol, ROOT_INO, "borrado.bin", true);
    assert_eq!(e.status, EntryStatus::Deleted);
    let lay = vol.entry_layout(&e).unwrap();
    assert_eq!(lay.recoverability, Some(Recoverability::Partial));
    let (data, rep) = read_all(&vol, &lay);
    assert_eq!(rep.count(RangeState::PossiblyOverwritten), 2048);
    assert_eq!(&data[2048..], &gone[2048..], "bloques libres intactos");
    let mut out = Vec::new();
    vol.copy(&lay, CopyPolicy::default(), &mut out).unwrap();
    assert_eq!(&out[..4], &crate::file::DEFAULT_FILL);
    let e = entry(&vol, ROOT_INO, "pisado.bin", true);
    let lay = vol.entry_layout(&e).unwrap();
    assert_eq!(lay.recoverability, Some(Recoverability::Full));
    assert_eq!(read_all(&vol, &lay).0, reused);
    let mut seen = Vec::new();
    vol.walk(ROOT_INO, "", true, &mut |it| {
        seen.push((it.path.clone(), it.entry.is_deleted()));
        true
    })
    .unwrap()
    .unwrap();
    assert!(
        seen.contains(&("/viejo/foto.jpg".to_string(), true)),
        "{seen:?}"
    );
    assert!(seen.contains(&("/a.txt".to_string(), false)));
    let s = vol.deleted_inodes(&NoObserver).unwrap().unwrap();
    assert_eq!(
        s.inodes.len(),
        4,
        "{:?}",
        s.inodes.iter().map(|d| d.ino).collect::<Vec<_>>()
    );
    assert!(s.inodes.iter().all(|d| d.inode.dtime != 0));
    // Un borrado como el del núcleo Ext4 (mapa y tamaño a cero) no tiene nada que recuperar.
    let mut b = Builder::new(Options::ext4());
    let root = b.root();
    b.file(root, "x.bin", &content(20, 9000));
    b.delete(root, "x.bin", true);
    let vol = open(b.finish());
    let e = entry(&vol, ROOT_INO, "x.bin", true);
    let lay = vol.entry_layout(&e).unwrap();
    assert_eq!(lay.recoverability, Some(Recoverability::None));
    assert!(lay.issues.contains(&LayoutIssue::MapErased));
    assert_eq!(lay.size, 0);
}

#[test]
fn ext4_checksums_extent_trees_htree_and_journal() {
    let mut o = Options::ext4();
    o.groups = 2;
    let mut b = Builder::new(o);
    let root = b.root();
    let frag = content(30, 4096 * 12 + 100);
    b.fragmented_file(root, "fragmentado.bin", &frag);
    let many = b.mkdir_indexed(root, "muchos");
    for k in 0..300 {
        b.file(
            many,
            &format!("fichero número {k}.txt"),
            &content(100 + k, 60),
        );
    }
    b.delete(many, "fichero número 7.txt", false);
    b.inline_file(root, "corto.txt", &content(40, 30));
    b.inline_file(root, "en línea.txt", &content(41, 100));
    b.inline_file(root, "borrado en línea.txt", &content(42, 90));
    b.delete(root, "borrado en línea.txt", false);
    let vol = open(b.finish());
    let i = vol.info();
    assert!(i.anomalies.is_empty(), "{:?}", i.anomalies);
    assert_eq!(i.sb.kind(), "ext4");
    assert!(i.sb.feature_names().iter().any(|f| f == "inline_data"));
    for (name, seed, len) in [("corto.txt", 40, 30), ("en línea.txt", 41, 100)] {
        let e = entry(&vol, ROOT_INO, name, false);
        let l = vol.entry_layout(&e).unwrap();
        assert!(l.is_complete(), "{name}: {:?}", l.issues);
        assert_eq!(read_all(&vol, &l).0, content(seed, len), "{name}");
    }
    let e = entry(&vol, ROOT_INO, "borrado en línea.txt", true);
    let l = vol.entry_layout(&e).unwrap();
    assert_eq!(l.recoverability, Some(Recoverability::Full));
    assert_eq!(read_all(&vol, &l).0, content(42, 90));
    assert_eq!(i.sb.checksum_ok, Some(true));
    assert!(vol
        .groups()
        .iter()
        .all(|g| g.desc().unwrap().checksum_ok == Some(true)));
    match &i.journal {
        JournalState::Internal(j) => {
            assert_eq!(j.inode, 8);
            assert!(!j.has_pending());
        }
        j => panic!("{j:?}"),
    }
    let e = entry(&vol, ROOT_INO, "fragmentado.bin", false);
    assert_eq!(e.info.as_ref().unwrap().checksum_ok, Some(true));
    let l = vol.entry_layout(&e).unwrap();
    assert!(l.issues.is_empty(), "{:?}", l.issues);
    assert!(l.extents.len() > 4);
    assert_eq!(read_all(&vol, &l).0, frag);
    let d = vol.list_dir(many).unwrap();
    assert!(d.issues.is_empty(), "{:?}", d.issues);
    assert!(d.htree.is_some());
    assert_eq!(d.live().count(), 299);
    let del: Vec<&DirEntry> = d.entries.iter().filter(|e| e.deleted).collect();
    assert_eq!(del.len(), 1);
    assert_eq!(del[0].display_name(), "fichero número 7.txt");
    let lay = vol.entry_layout(del[0]).unwrap();
    assert_eq!(read_all(&vol, &lay).0, content(107, 60));
    let mut o = Options::ext4();
    o.needs_recovery = true;
    let vol = open(Builder::new(o).finish());
    let codes: Vec<&str> = vol.info().anomalies.iter().map(ExtAnomaly::code).collect();
    assert!(codes.contains(&"journal_needs_recovery"), "{codes:?}");
    assert!(codes.contains(&"journal_pending"), "{codes:?}");
    assert!(matches!(vol.info().confidence(), Confidence::Suspicious(_)));
}

#[test]
fn damaged_superblock_descriptors_and_unreadable_sectors() {
    let mut b = Builder::new(Options::ext2());
    let root = b.root();
    let data = content(40, 6000);
    let ino = b.file(root, "f.bin", &data);
    let img = b.finish();
    // Superbloque principal destruido: copia del grupo 1.
    let mut bad = img.clone();
    bad[1024 + 0x38] = 0;
    let vol = open(bad.clone());
    assert!(matches!(
        vol.info().source,
        SuperSource::Backup { group: 1, .. }
    ));
    assert_eq!(vol.info().anomalies[0].code(), "sb_primary_invalid");
    assert!(matches!(
        vol.info().confidence(),
        Confidence::ValidWithFixes(_)
    ));
    let e = vol.resolve("/f.bin").unwrap().entry.unwrap();
    assert_eq!(read_all(&vol, &vol.entry_layout(&e).unwrap()).0, data);
    let mut worse = bad;
    worse[(1 + 8192) * 1024 + 0x38] = 0;
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(worse, 512).unwrap());
    let err = ExtVolume::open(dev, OpenOptions::default()).unwrap_err();
    assert_eq!(err.code(), "not_ext");
    // Sectores ilegibles en los datos: patrón y LBA, nunca datos.
    let vol0 = open(img.clone());
    let lay = vol0
        .layout(vol0.inode(ino).unwrap().inode().unwrap(), false)
        .unwrap();
    let first = lay.extents[0].physical.unwrap();
    let lba = first * 2 + 2;
    let dev: Arc<dyn BlockDevice> =
        Arc::new(FaultyDevice::new(MemDevice::new(img.clone(), 512).unwrap()).with_bad([lba]));
    let vol = ExtVolume::open(dev, OpenOptions::default()).unwrap();
    let (out, rep) = read_all(&vol, &lay);
    assert_eq!(rep.count(RangeState::Unreadable), 512);
    assert_eq!(rep.untrusted[0].lbas, Some((lba, 1)));
    assert_eq!(&out[..1024], &data[..1024]);
    assert_eq!(&out[1024..1028], &crate::file::DEFAULT_FILL);
    // Bloque del directorio raíz ilegible: se informa y no se interpreta.
    let root_blk = vol0.inode(ROOT_INO).unwrap().inode().unwrap().block;
    let rb = u64::from(u32::from_le_bytes(root_blk[..4].try_into().unwrap()));
    let dev: Arc<dyn BlockDevice> =
        Arc::new(FaultyDevice::new(MemDevice::new(img.clone(), 512).unwrap()).with_bad([rb * 2]));
    let vol = ExtVolume::open(dev, OpenOptions::default()).unwrap();
    let l = vol.list_dir(ROOT_INO).unwrap();
    assert_eq!(l.unreadable_blocks(), 1);
    assert!(l.entries.is_empty());
    // Descriptor de grupo con suma incorrecta: copia de reserva (Ext4 con dos grupos).
    let mut o = Options::ext4();
    o.groups = 2;
    let mut b = Builder::new(o);
    let root = b.root();
    b.file(root, "g.bin", &content(41, 100));
    let img = b.finish();
    let mut img1 = img.clone();
    img1[4096 + 0x0C] ^= 0xFF;
    let vol = open(img1);
    let codes: Vec<&str> = vol.info().anomalies.iter().map(ExtAnomaly::code).collect();
    assert_eq!(codes, vec!["group_desc_from_backup"]);
    assert!(vol.groups()[0].desc().unwrap().from_backup);
    assert!(vol.resolve("/g.bin").is_ok());
    // Suma del superbloque incorrecta: el estricto usa la copia; el tolerante lo informa.
    let mut img2 = img;
    img2[1024 + 0x78] = b'X';
    let vol = open(img2.clone());
    assert!(matches!(vol.info().source, SuperSource::Backup { .. }));
    let vol = open_with(
        img2,
        OpenOptions {
            mode: SuperMode::Tolerant,
            ..OpenOptions::default()
        },
    );
    assert_eq!(vol.info().source, SuperSource::Primary);
    assert!(vol
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "sb_checksum"));
}

#[test]
fn fuzzed_images_never_panic() {
    let mut b = Builder::new(Options::ext2());
    let root = b.root();
    let d = b.mkdir(root, "d");
    b.file(d, "a", &content(1, 20_000));
    b.file(root, "b", &content(2, 300 * 1024));
    b.file(root, "c", &content(3, 10));
    b.delete(root, "c", false);
    let base = b.finish();
    let mut o4 = Options::ext4();
    o4.block_size = 1024;
    let mut b = Builder::new(o4);
    let root = b.root();
    b.fragmented_file(root, "f", &content(5, 20_000));
    let i = b.mkdir_indexed(root, "i");
    for k in 0..40 {
        b.file(i, &format!("n{k}"), &content(k, 10));
    }
    let base4 = b.finish();
    let mut x: u64 = 0xDEAD_BEEF;
    for round in 0..300 {
        let (src, hot) = if round % 2 == 0 {
            (&base, 120 * 1024)
        } else {
            (&base4, 160 * 1024)
        };
        let mut img = src.clone();
        for _ in 0..24 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            img[(x % hot) as usize] = (x >> 40) as u8;
        }
        for mode in [SuperMode::Strict, SuperMode::Tolerant] {
            let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(img.clone(), 512).unwrap());
            let Ok(vol) = ExtVolume::open(
                dev,
                OpenOptions {
                    mode,
                    ..OpenOptions::default()
                },
            ) else {
                continue;
            };
            let _ = vol.info().confidence();
            let mut entries = Vec::new();
            let _ = vol.walk(ROOT_INO, "", true, &mut |it| {
                entries.push(it.entry.clone());
                entries.len() < 2000
            });
            for e in entries.iter().take(50) {
                if let Ok(l) = vol.entry_layout(e) {
                    let _ = vol.read(&l, 0, 64 * 1024);
                }
            }
            let _ = vol.deleted_inodes(&NoObserver);
        }
    }
}

#[test]
fn names_are_lossless() {
    assert_eq!(
        name_units("año".as_bytes()),
        "año".encode_utf16().collect::<Vec<_>>()
    );
    assert_eq!(name_units(&[b'a', 0xFF, b'b']), vec![0x61, 0xDCFF, 0x62]);
}

fn ext4_without_checksums() -> Options {
    Options {
        metadata_csum: false,
        ..Options::ext4()
    }
}

/// Sector ilegible en la tabla de inodos: los ficheros vivos de ese sector no están completos.
#[test]
fn unreadable_inode_is_never_a_complete_empty_file() {
    let mut b = Builder::new(Options::ext4());
    let root = b.root();
    let inos: Vec<u32> = (0..8)
        .map(|k| b.file(root, &format!("f{k}"), &content(k, 1000)))
        .collect();
    let img = b.finish();
    let lba = (inode_offset(&img, inos[4]) / 512) as u64;
    let dev: Arc<dyn BlockDevice> =
        Arc::new(FaultyDevice::new(MemDevice::new(img, 512).unwrap()).with_bad([lba]));
    let vol = ExtVolume::open(dev, OpenOptions::default()).unwrap();
    let bad: Vec<DirEntry> = vol
        .list_dir(ROOT_INO)
        .unwrap()
        .entries
        .into_iter()
        .filter(|e| e.status == EntryStatus::Unavailable)
        .collect();
    assert_eq!(bad.len(), 2);
    for e in &bad {
        let l = vol.entry_layout(e).unwrap();
        assert!(l.issues.contains(&LayoutIssue::InodeUnavailable));
        assert!(!l.is_complete());
    }
}

/// Un extent dañado descarta los siguientes: su sitio es `unmapped`, nunca un hueco fiable.
#[test]
fn skipped_extents_are_unmapped_and_not_trusted_zeros() {
    let mut b = Builder::new(ext4_without_checksums());
    let root = b.root();
    let data = content(7, 4 * 4096);
    let ino = b.fragmented_file(root, "f", &data);
    let mut img = b.finish();
    let at = inode_offset(&img, ino) + 0x28 + 12;
    put32(&mut img, at, 1_000_000);
    let vol = open(img);
    let e = entry(&vol, ROOT_INO, "f", false);
    let l = vol.entry_layout(&e).unwrap();
    assert!(l
        .issues
        .iter()
        .any(|i| matches!(i, LayoutIssue::Map(MapIssue::ExtentOrder { .. }))));
    assert!(!l.is_complete());
    let (_, rep) = read_all(&vol, &l);
    assert_eq!(rep.count(RangeState::Sparse), 0);
    assert_eq!(rep.untrusted_bytes(), data.len() as u64);
}

/// Sumas incorrectas del inodo o de un nodo de extents: el fichero no es íntegro.
#[test]
fn wrong_checksums_make_the_file_incomplete() {
    let mut b = Builder::new(Options::ext4());
    let root = b.root();
    let ino = b.fragmented_file(root, "f", &content(7, 13 * 4096));
    let good = b.finish();
    let at = inode_offset(&good, ino);
    // Hoja de extents: el segundo extent apunta a otro bloque del volumen.
    let leaf = u32::from_le_bytes(good[at + 0x38..at + 0x3C].try_into().unwrap()) as usize * 4096;
    let mut img = good.clone();
    img[leaf + 12 + 12 + 8] ^= 1;
    let vol = open(img);
    let l = vol
        .entry_layout(&entry(&vol, ROOT_INO, "f", false))
        .unwrap();
    assert!(l
        .issues
        .iter()
        .any(|i| matches!(i, LayoutIssue::Map(MapIssue::ExtentChecksum { .. }))));
    assert!(!l.is_complete());
    let mut img = good;
    img[at + 0x10] ^= 1;
    let vol = open(img);
    let l = vol
        .entry_layout(&entry(&vol, ROOT_INO, "f", false))
        .unwrap();
    assert_eq!(l.issues, vec![LayoutIssue::InodeChecksum]);
    assert!(!l.is_complete());
}

/// Lo mismo en un borrado: con una suma incorrecta la recuperabilidad no puede ser `full`.
#[test]
fn wrong_checksums_lower_the_recoverability_of_deleted_files() {
    let mut b = Builder::new(Options::ext4());
    let root = b.root();
    let ino = b.fragmented_file(root, "f", &content(7, 13 * 4096));
    let small = b.inline_file(root, "g", &content(8, 90));
    b.delete(root, "f", false);
    b.delete(root, "g", false);
    let mut img = b.finish();
    for i in [ino, small] {
        let at = inode_offset(&img, i);
        img[at + 0x10] ^= 1;
    }
    let vol = open(img);
    for n in ["f", "g"] {
        let l = vol.entry_layout(&entry(&vol, ROOT_INO, n, true)).unwrap();
        assert_eq!(l.recoverability, Some(Recoverability::Partial), "{n}");
    }
}

/// Bloques indirectos que se apuntan a sí mismos: trabajo y problemas acotados.
#[test]
fn self_referencing_indirect_blocks_are_bounded() {
    let mut b = Builder::new(Options::ext2());
    let root = b.root();
    let ino = b.file(root, "f", &content(1, 4 * 1024));
    let mut img = b.finish();
    let at = inode_offset(&img, ino);
    let blocks: Vec<u32> = (0..4)
        .map(|k| {
            u32::from_le_bytes(
                img[at + 0x28 + 4 * k..at + 0x2C + 4 * k]
                    .try_into()
                    .unwrap(),
            )
        })
        .collect();
    // i_block[14] -> A; A -> B siempre; B -> C siempre; C -> punteros imposibles.
    for (k, v) in [(0, blocks[1]), (1, blocks[2]), (2, u32::MAX)] {
        for i in 0..256 {
            put32(&mut img, blocks[k] as usize * 1024 + 4 * i, v);
        }
    }
    for k in 0..14 {
        put32(&mut img, at + 0x28 + 4 * k, 0);
    }
    put32(&mut img, at + 0x28 + 4 * 14, blocks[0]);
    put32(&mut img, at + 4, 0);
    put32(&mut img, at + 0x6C, 4); // 16 GiB
    let vol = open(img);
    let l = vol
        .entry_layout(&entry(&vol, ROOT_INO, "f", false))
        .unwrap();
    assert!(l.issues.len() <= 1001, "{}", l.issues.len());
    assert!(!l.is_complete());
}

/// `i_size` imposible para el formato: el tamaño se limita a lo que tiene mapa y se informa.
#[test]
fn impossible_sizes_are_reported_and_limited_to_the_map() {
    let data = content(1, 4 * 1024);
    for o in [Options::ext2(), ext4_without_checksums()] {
        let mut b = Builder::new(o);
        let root = b.root();
        let ino = b.file(root, "f", &data);
        let mut img = b.finish();
        let at = inode_offset(&img, ino);
        put32(&mut img, at + 0x6C, 0x0010_0000);
        let vol = open(img);
        let l = vol
            .entry_layout(&entry(&vol, ROOT_INO, "f", false))
            .unwrap();
        assert_eq!(l.size, 4096);
        assert!(!l.is_complete());
        assert_eq!(read_all(&vol, &l).0, data);
    }
}

/// Un árbol más profundo que el límite se informa como truncado.
#[test]
fn walks_deeper_than_the_limit_are_truncated() {
    let mut b = Builder::new(Options {
        inodes_per_group: 512,
        ..Options::ext2()
    });
    let mut d = b.root();
    for _ in 0..crate::volume::MAX_DEPTH + 4 {
        d = b.mkdir(d, "d");
    }
    let vol = open(b.finish());
    let w = vol
        .walk(ROOT_INO, "", false, &mut |_| true)
        .unwrap()
        .unwrap();
    assert_eq!(w.entries, crate::volume::MAX_DEPTH);
    assert!(w.truncated);
}
