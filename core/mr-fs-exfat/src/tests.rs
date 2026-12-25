//! Pruebas del volumen con imágenes sintéticas (`testimg`) y daños deterministas.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use mr_io::{BlockDevice, FaultyDevice, MemDevice};

use crate::data::Recoverability;
use crate::testimg::{fix_region_checksum, pattern_data, Geometry, ImageBuilder, Placement, Spec};
use crate::*;

const CS: usize = 4096;

fn open(bytes: Vec<u8>, mode: OpenMode) -> Result<ExfatVolume, ExfatError> {
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(bytes, 512).unwrap());
    ExfatVolume::open(dev, OpenOptions { mode, retries: 0 })
}

fn open_dev(dev: impl BlockDevice + 'static, mode: OpenMode) -> Result<ExfatVolume, ExfatError> {
    ExfatVolume::open(Arc::new(dev), OpenOptions { mode, retries: 0 })
}

fn read_all(v: &ExfatVolume, e: &DirEntry) -> (Vec<u8>, CopyReport) {
    let mut out = Vec::new();
    let r = v.content(e).unwrap().copy_to(&mut out).unwrap();
    (out, r)
}

fn entry(v: &ExfatVolume, path: &str, deleted: bool) -> DirEntry {
    match v.resolve(path, deleted).unwrap() {
        Target::Entry(e) => e,
        Target::Root => panic!("raíz"),
    }
}

/// Volumen con un poco de todo.
fn sample() -> crate::testimg::TestImage {
    ImageBuilder::new(Geometry::default())
        .label("PRUEBA")
        .guid([7; 16])
        .with(Spec::file("/hola.txt", b"hola, mundo"))
        .with(Spec::dir("/docs"))
        .with(
            Spec::file("/docs/fragmentado.bin", &pattern_data(1, 5 * CS + 100))
                .placement(Placement::Fragmented),
        )
        .with(
            Spec::file("/docs/fat.bin", &pattern_data(2, 2 * CS))
                .placement(Placement::ContiguousFat),
        )
        .with(Spec::file("/docs/vdl.bin", &pattern_data(3, 3 * CS)).valid_length(5000))
        .with(Spec::file("/vacío", b""))
        .with(Spec::file(
            "/un nombre largo de más de quince caracteres ñ.txt",
            &pattern_data(4, 10),
        ))
        .with(Spec::file("/borrado.bin", &pattern_data(5, 2 * CS + 7)).deleted())
        .with(
            Spec::file("/borrado-frag.bin", &pattern_data(6, 3 * CS))
                .placement(Placement::Fragmented)
                .deleted(),
        )
        .with(Spec::dir("/viejo").deleted())
        .with(Spec::file("/viejo/dentro.txt", b"dentro de un borrado").deleted())
        .build()
}

#[test]
fn opens_a_clean_volume_with_all_metadata() {
    let img = sample();
    let v = open(img.bytes.clone(), OpenMode::Strict).unwrap();
    let i = v.info();
    assert_eq!(i.boot_source, BootSource::Main);
    assert_eq!(i.main_region, RegionProbe::Valid);
    assert_eq!(i.backup_region, RegionProbe::Valid);
    assert_eq!(i.label.as_deref(), Some("PRUEBA"));
    assert_eq!(
        i.guid_string().unwrap(),
        "07070707-0707-0707-0707-070707070707"
    );
    assert!(i.upcase_from_volume);
    assert!(v.has_bitmap());
    assert_eq!(i.boot.cluster_size(), CS as u64);
    assert!(i.anomalies.is_empty(), "{:?}", i.anomalies);
    assert_eq!(i.confidence(), Confidence::Valid);
}

#[test]
fn live_files_are_read_exactly() {
    let img = sample();
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    let root = v.list_root().unwrap();
    let live: Vec<_> = root.live().map(|e| e.name.as_str()).collect();
    assert_eq!(
        live,
        [
            "hola.txt",
            "docs",
            "vacío",
            "un nombre largo de más de quince caracteres ñ.txt"
        ]
    );
    assert!(root.anomalies.is_empty(), "{:?}", root.anomalies);
    let e = entry(&v, "/HOLA.TXT", false);
    assert_eq!(e.checksum, SetChecksum::Ok);
    assert_eq!(
        e.modified.iso().as_deref(),
        Some("2024-05-06T07:08:10.50+02:00")
    );
    assert_eq!(read_all(&v, &e).0, b"hola, mundo");
    for (path, seed, len) in [
        ("/docs/fragmentado.bin", 1, 5 * CS + 100),
        ("/Docs/FAT.bin", 2, 2 * CS),
    ] {
        let e = entry(&v, path, false);
        let (data, r) = read_all(&v, &e);
        assert_eq!(data, pattern_data(seed, len), "{path}");
        assert_eq!(r.untrusted_bytes(), 0);
        assert_eq!(r.count(RangeState::Data), len as u64);
    }
    let frag = entry(&v, "/docs/fragmentado.bin", false);
    assert!(!frag.no_fat_chain);
    assert_eq!(v.layout_of(&frag).unwrap().extents.len(), 6);
    let empty = entry(&v, "/vacío", false);
    assert_eq!(read_all(&v, &empty).0, b"");
    let long = entry(
        &v,
        "/UN NOMBRE LARGO de más de quince caracteres ñ.TXT",
        false,
    );
    assert_eq!(read_all(&v, &long).0, pattern_data(4, 10));
    let a = v.assess(&long).unwrap();
    assert_eq!(
        (a.content_clusters, a.exact_free, a.live_marked_free),
        (1, 1, 0)
    );
    assert_eq!(a.recoverability, None);
}

#[test]
fn bytes_beyond_valid_data_length_are_zeros_and_never_read() {
    let img = sample();
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    let e = entry(&v, "/docs/vdl.bin", false);
    assert_eq!((e.valid_data_length, e.data_length), (5000, 3 * CS as u64));
    let (data, r) = read_all(&v, &e);
    let full = pattern_data(3, 3 * CS);
    assert_eq!(&data[..5000], &full[..5000]);
    // En el disco hay datos tras ValidDataLength, pero se entregan ceros del formato.
    assert!(full[5000..].iter().any(|&b| b != 0));
    assert!(data[5000..].iter().all(|&b| b == 0));
    assert_eq!(r.count(RangeState::Data), 5000);
    assert_eq!(r.beyond_valid_bytes(), 3 * CS as u64 - 5000);
    assert_eq!(r.untrusted_bytes(), 0);
    let c = v.content(&e).unwrap().read(4990, 20).unwrap();
    assert_eq!(c.ranges.len(), 2);
    assert_eq!(c.ranges[1].state, RangeState::BeyondValidData);
    // Solo los clústeres hasta ValidDataLength cuentan como contenido.
    assert_eq!(v.assess(&e).unwrap().content_clusters, 2);
}

#[test]
fn deleted_entries_with_reliability() {
    let img = sample();
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    assert!(v.resolve("/borrado.bin", false).is_err());
    let d = entry(&v, "/borrado.bin", true);
    assert!(d.deleted);
    assert_eq!(d.checksum, SetChecksum::OkInUseRestored);
    assert!(d.no_fat_chain);
    let (data, r) = read_all(&v, &d);
    assert_eq!(data, pattern_data(5, 2 * CS + 7));
    assert_eq!(r.untrusted_bytes(), 0);
    assert_eq!(
        v.assess(&d).unwrap().recoverability,
        Some(Recoverability::Full)
    );
    // Fragmentado: el primer clúster es exacto, el resto sale de enlaces FAT no verificables.
    let f = entry(&v, "/borrado-frag.bin", true);
    let (data, r) = read_all(&v, &f);
    assert_eq!(data, pattern_data(6, 3 * CS));
    assert_eq!(r.count(RangeState::Data), CS as u64);
    assert_eq!(r.count(RangeState::Unverified), 2 * CS as u64);
    let a = v.assess(&f).unwrap();
    assert_eq!((a.exact_free, a.stale_free), (1, 2));
    assert_eq!(a.recoverability, Some(Recoverability::Probable));
    // Directorio borrado: su contenido se lista con las reglas de los borrados.
    let old = entry(&v, "/viejo", true);
    let l = v.list_dir(&old).unwrap();
    assert_eq!(l.entries.len(), 1);
    assert!(l.entries[0].deleted && l.entries[0].in_deleted_dir);
    assert_eq!(read_all(&v, &l.entries[0]).0, b"dentro de un borrado");
    assert_eq!(entry(&v, "/viejo/dentro.txt", true).name, "dentro.txt");
}

#[test]
fn reused_or_broken_clusters_of_deleted_files_are_never_data() {
    let mut img = sample();
    let info = img.files["/borrado.bin"].clone();
    img.set_allocated(info.clusters[1], true);
    let frag = img.files["/borrado-frag.bin"].clone();
    img.set_fat(frag.clusters[0], 0);
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    let d = entry(&v, "/borrado.bin", true);
    let (data, r) = read_all(&v, &d);
    assert_eq!(r.count(RangeState::PossiblyOverwritten), CS as u64);
    assert_eq!(r.count(RangeState::Data), (CS + 7) as u64);
    // Posiblemente sobrescrito: bytes del disco, sin patrón.
    assert_eq!(data, pattern_data(5, 2 * CS + 7));
    assert_eq!(
        v.assess(&d).unwrap().recoverability,
        Some(Recoverability::Partial)
    );
    let f = entry(&v, "/borrado-frag.bin", true);
    let (data, r) = read_all(&v, &f);
    assert_eq!(r.count(RangeState::Unmapped), 2 * CS as u64);
    assert_eq!(&data[CS..CS + 4], b"BAD!");
    let a = v.assess(&f).unwrap();
    assert_eq!(
        (a.unmapped, a.recoverability),
        (2, Some(Recoverability::Partial))
    );
    assert_eq!(
        v.layout_of(&f).unwrap().issue.unwrap().code(),
        "chain_zero_link"
    );
}

#[test]
fn main_region_damage_falls_back_to_the_backup() {
    let img = sample();
    // Suma incorrecta en la principal.
    let mut b = img.bytes.clone();
    b[300] ^= 1;
    let v = open(b, OpenMode::Strict).unwrap();
    assert_eq!(v.info().boot_source, BootSource::Backup);
    assert!(matches!(
        v.info().main_region,
        RegionProbe::ChecksumMismatch { .. }
    ));
    assert!(matches!(
        v.info().confidence(),
        Confidence::ValidWithFixes(_)
    ));
    // Sector de arranque ilegible.
    let dev = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([0]);
    let v = open_dev(dev, OpenMode::Strict).unwrap();
    assert_eq!(v.info().boot_source, BootSource::Backup);
    assert!(matches!(
        v.info().main_region,
        RegionProbe::Unreadable { .. }
    ));
    // Sector de la suma ilegible.
    let dev = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([11]);
    let v = open_dev(dev, OpenMode::Strict).unwrap();
    assert!(matches!(
        v.info().main_region,
        RegionProbe::ChecksumUnverifiable { .. }
    ));
    // Copia distinta (otro número de serie con su suma rehecha).
    let mut b = img.bytes.clone();
    b[12 * 512 + 100] ^= 0xFF;
    fix_region_checksum(&mut b, 12 * 512, 512);
    let v = open(b, OpenMode::Strict).unwrap();
    assert_eq!(v.info().boot_source, BootSource::Main);
    assert!(v
        .info()
        .anomalies
        .contains(&ExfatAnomaly::BackupRegionDiffers));
    // Copia ilegible con la principal válida.
    let dev = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([12]);
    let v = open_dev(dev, OpenMode::Strict).unwrap();
    assert_eq!(v.info().anomalies[0].code(), "backup_boot_region_unusable");
}

#[test]
fn checksum_damage_in_both_regions_needs_tolerant_mode() {
    let img = sample();
    let mut b = img.bytes.clone();
    b[300] ^= 1;
    b[12 * 512 + 300] ^= 1;
    match open(b.clone(), OpenMode::Strict) {
        Err(ExfatError::NotExfat {
            tolerant_possible: true,
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
    let v = open(b, OpenMode::Tolerant).unwrap();
    assert_eq!(v.info().boot_source, BootSource::Main);
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "boot_checksum_ignored"));
    assert!(matches!(v.info().confidence(), Confidence::Suspicious(_)));
    assert_eq!(v.list_root().unwrap().live().count(), 4);
    // Ningún arranque válido: ni en modo tolerante.
    let mut b = img.bytes.clone();
    b[3] = b'X';
    b[12 * 512 + 3] = b'X';
    let e = open(b, OpenMode::Tolerant).unwrap_err();
    assert_eq!(e.code(), "not_exfat");
    // TexFAT: detectado, no admitido (geometría con sitio para dos FAT).
    let mut b = ImageBuilder::new(Geometry {
        sector_shift: 9,
        cluster_shift: 4,
        cluster_count: 500,
    })
    .build()
    .bytes;
    b[110] = 2;
    fix_region_checksum(&mut b, 0, 512);
    assert_eq!(
        open(b, OpenMode::Tolerant).unwrap_err().code(),
        "texfat_unsupported"
    );
}

/// Byte de la imagen de la entrada número `slot` de la raíz.
fn root_slot(img: &crate::testimg::TestImage, slot: usize) -> usize {
    img.cluster_offset(img.root_clusters[0]) as usize + slot * 32
}

#[test]
fn critical_root_entries_strict_and_tolerant() {
    let img = sample();
    // Slot 0 etiqueta, 1 bitmap, 2 mayúsculas, 3 GUID.
    let mut b = img.bytes.clone();
    b[root_slot(&img, 1)] = 0x01;
    let e = open(b.clone(), OpenMode::Strict).unwrap_err();
    assert_eq!(e.code(), "bitmap_missing");
    let v = open(b, OpenMode::Tolerant).unwrap();
    assert!(!v.has_bitmap());
    // Sin bitmap, ningún dato de un borrado es fiable.
    let d = entry(&v, "/borrado.bin", true);
    let (_, r) = read_all(&v, &d);
    assert_eq!(r.count(RangeState::PossiblyOverwritten), 2 * CS as u64 + 7);
    assert_eq!(
        v.assess(&d).unwrap().recoverability,
        Some(Recoverability::None)
    );
    // Los vivos se siguen leyendo.
    assert_eq!(
        read_all(&v, &entry(&v, "/hola.txt", false)).0,
        b"hola, mundo"
    );
    // Suma de la tabla de mayúsculas incorrecta.
    let mut b = img.bytes.clone();
    b[root_slot(&img, 2) + 4] ^= 1;
    assert_eq!(
        open(b.clone(), OpenMode::Strict).unwrap_err().code(),
        "upcase_invalid"
    );
    let v = open(b, OpenMode::Tolerant).unwrap();
    assert!(!v.info().upcase_from_volume);
    assert!(v.resolve("/HOLA.TXT", false).is_ok());
    // GUID con la suma incorrecta: se ignora (aviso).
    let mut b = img.bytes.clone();
    b[root_slot(&img, 3) + 8] ^= 1;
    let v = open(b, OpenMode::Strict).unwrap();
    assert_eq!(v.info().guid, None);
    assert_eq!(v.info().confidence(), Confidence::Valid);
}

#[test]
fn unreadable_sectors_are_never_data() {
    let img = sample();
    let frag = img.files["/docs/fragmentado.bin"].clone();
    let lba = img.lba_of(img.cluster_offset(frag.clusters[2]) + 1024);
    let dev = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([lba]);
    let v = open_dev(dev, OpenMode::Strict).unwrap();
    let e = entry(&v, "/docs/fragmentado.bin", false);
    let (data, r) = read_all(&v, &e);
    assert_eq!(r.count(RangeState::Unreadable), 512);
    let bad = r.untrusted[0];
    assert_eq!(
        (bad.offset, bad.lbas),
        (2 * CS as u64 + 1024, Some((lba, 1)))
    );
    assert_eq!(&data[2 * CS + 1024..2 * CS + 1028], b"BAD!");
    let good = pattern_data(1, 5 * CS + 100);
    assert_eq!(&data[..2 * CS + 1024], &good[..2 * CS + 1024]);
    // Sector ilegible en un directorio: lo demás se lista.
    let entry_lba = img.lba_of(img.files["/docs/fat.bin"].entry_offset);
    let dev =
        FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([entry_lba]);
    let v = open_dev(dev, OpenMode::Strict).unwrap();
    let l = v.list_dir(&entry(&v, "/docs", false)).unwrap();
    assert!(l.anomalies.iter().any(|a| matches!(
        a,
        DirAnomaly::Untrusted {
            state: RangeState::Unreadable,
            ..
        }
    )));
    assert!(!l.entries.iter().any(|e| e.name == "fat.bin"));
}

#[test]
fn damaged_sets_and_chains() {
    let img = sample();
    // Suma del conjunto incorrecta: se lista con la anomalía y sus bytes no son verificables.
    let mut b = img.bytes.clone();
    let off = img.files["/hola.txt"].entry_offset as usize;
    b[off + 2] ^= 1;
    let v = open(b, OpenMode::Strict).unwrap();
    let e = entry(&v, "/hola.txt", false);
    assert_eq!(e.issues[0].code(), "set_checksum");
    let (data, r) = read_all(&v, &e);
    assert_eq!(data, b"hola, mundo");
    assert_eq!(r.count(RangeState::Unverified), 11);
    // NameHash incorrecto: aviso, la entrada sigue siendo válida.
    let mut b = img.bytes.clone();
    b[off + 32 + 4] ^= 1;
    // Se rehace la suma del conjunto para que solo falle el hash.
    let mut set = [[0u8; 32]; 3];
    for (k, s) in set.iter_mut().enumerate() {
        s.copy_from_slice(&b[off + 32 * k..off + 32 * k + 32]);
    }
    let c = crate::dir::set_checksum(&set);
    b[off + 2..off + 4].copy_from_slice(&c.to_le_bytes());
    let v = open(b, OpenMode::Strict).unwrap();
    let e = entry(&v, "/hola.txt", false);
    assert_eq!(e.checksum, SetChecksum::Ok);
    assert_eq!(e.issues[0].code(), "name_hash");
    // Ciclo en la FAT de un vivo.
    let mut img2 = sample();
    let frag = img2.files["/docs/fragmentado.bin"].clone();
    img2.set_fat(frag.clusters[3], frag.clusters[1]);
    let v = open(img2.bytes, OpenMode::Strict).unwrap();
    let e = entry(&v, "/docs/fragmentado.bin", false);
    let (_, r) = read_all(&v, &e);
    assert_eq!(r.count(RangeState::Data), 4 * CS as u64);
    assert_eq!(r.count(RangeState::Unmapped), CS as u64 + 100);
    // Conjunto truncado (SecondaryCount imposible): nunca se presenta.
    let mut b = img.bytes.clone();
    b[off + 1] = 1;
    let v = open(b, OpenMode::Strict).unwrap();
    let root = v.list_root().unwrap();
    assert!(!root.entries.iter().any(|e| e.name == "hola.txt"));
    assert!(root.anomalies.iter().any(|a| a.code() == "broken_set"));
}

#[test]
fn truncated_source_is_outside_source() {
    let img = sample();
    let frag = img.files["/docs/fragmentado.bin"].clone();
    let cut = img.cluster_offset(frag.clusters[4]) as usize;
    let v = open(img.bytes[..cut].to_vec(), OpenMode::Strict).unwrap();
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "volume_truncated"));
    let e = entry(&v, "/docs/fragmentado.bin", false);
    let (_, r) = read_all(&v, &e);
    assert_eq!(r.count(RangeState::OutsideSource), CS as u64 + 100);
}

#[test]
fn tree_walk_with_deleted_and_cancellation() {
    let img = sample();
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    let t = v
        .walk(&Target::Root, "/", &TreeOptions::default(), &())
        .unwrap();
    assert_eq!(t.status, TreeStatus::Complete);
    let paths: Vec<_> = t.items.iter().map(|i| i.path.as_str()).collect();
    assert_eq!(paths.len(), 7, "{paths:?}");
    assert!(paths.contains(&"/docs/vdl.bin"));
    let all = TreeOptions {
        include_deleted: true,
        ..Default::default()
    };
    let t = v.walk(&Target::Root, "/", &all, &()).unwrap();
    assert_eq!(t.items.len(), 11);
    assert!(t.items.iter().any(|i| i.path == "/viejo/dentro.txt"));
    struct Cancel(AtomicBool);
    impl TreeObserver for Cancel {
        fn cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
        fn progress(&self, _: u64) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let t = v
        .walk(&Target::Root, "/", &all, &Cancel(AtomicBool::new(false)))
        .unwrap();
    assert_eq!(t.status, TreeStatus::Cancelled);
    let lim = TreeOptions {
        max_items: 3,
        ..Default::default()
    };
    assert_eq!(
        v.walk(&Target::Root, "/", &lim, &()).unwrap().status,
        TreeStatus::Truncated
    );
    assert_eq!(v.resolve("docs", false).unwrap_err().code(), "invalid_path");
    assert_eq!(v.resolve("/nada", false).unwrap_err().code(), "not_found");
    assert_eq!(
        v.resolve("/hola.txt/x", false).unwrap_err().code(),
        "not_a_directory"
    );
}

#[test]
fn sectors_of_4096_bytes() {
    let img = ImageBuilder::new(Geometry {
        sector_shift: 12,
        cluster_shift: 0,
        cluster_count: 600,
    })
    .with(Spec::file("/a.bin", &pattern_data(9, 9000)).placement(Placement::Fragmented))
    .build();
    let dev = MemDevice::new(img.bytes.clone(), 4096).unwrap();
    let v = open_dev(dev, OpenMode::Strict).unwrap();
    assert!(v.info().anomalies.is_empty(), "{:?}", v.info().anomalies);
    let e = entry(&v, "/a.bin", false);
    assert_eq!(read_all(&v, &e).0, pattern_data(9, 9000));
    // La misma imagen leída con sectores de 512 B: aviso, mismo contenido.
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    assert_eq!(v.info().anomalies[0].code(), "sector_size_mismatch");
    assert_eq!(
        read_all(&v, &entry(&v, "/a.bin", false)).0,
        pattern_data(9, 9000)
    );
}

#[test]
fn fuzzed_metadata_never_panics() {
    let img = sample();
    // Región de metadatos: arranque, FAT y los primeros clústeres (bitmap, tabla, raíz, docs).
    let meta_end = img.cluster_offset(img.root_clusters[0]) as usize + 3 * CS;
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..300 {
        let mut b = img.bytes.clone();
        for _ in 0..(1 + round % 8) {
            let r = next();
            // La mitad de los cambios en la raíz y los directorios.
            let at = if r & 1 == 0 {
                img.cluster_offset(img.root_clusters[0]) as usize + (r >> 8) as usize % (3 * CS)
            } else {
                (r >> 8) as usize % meta_end
            };
            b[at] = (r >> 40) as u8;
        }
        for mode in [OpenMode::Strict, OpenMode::Tolerant] {
            let Ok(v) = open(b.clone(), mode) else {
                continue;
            };
            let all = TreeOptions {
                include_deleted: true,
                max_items: 10_000,
                ..Default::default()
            };
            let t = v.walk(&Target::Root, "/", &all, &()).unwrap();
            for it in t.items.iter().take(20) {
                if !it.entry.is_dir() && it.entry.data_length < (1 << 20) {
                    if let Ok(c) = v.content(&it.entry) {
                        let mut sink = std::io::sink();
                        c.copy_to(&mut sink).unwrap();
                    }
                }
                let _ = v.assess(&it.entry);
            }
        }
    }
}

/// Con la suma del conjunto incorrecta `ValidDataLength` tampoco es verificable: lo que queda
/// tras él no son «ceros del formato» fiables.
#[test]
fn zeros_beyond_an_unverified_valid_length_are_not_trustworthy() {
    let mut img = sample();
    img.edit_set("/docs/vdl.bin", false, |s| s[1][8..16].fill(0));
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    let e = entry(&v, "/docs/vdl.bin", false);
    let (data, r) = read_all(&v, &e);
    assert!(data.iter().all(|&b| b == 0));
    assert_eq!(r.count(RangeState::BeyondValidData), 0);
    assert_eq!(r.untrusted_bytes(), 3 * CS as u64);
}

/// El daño de la entrada de un directorio puede vaciarlo o recortarlo: su listado lo informa.
#[test]
fn a_damaged_directory_entry_is_reported_by_its_listing() {
    let mut img = sample();
    img.edit_set("/docs", false, |s| s[1][1] &= !1);
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    let l = v.list(&v.resolve("/docs", false).unwrap()).unwrap();
    assert!(l.entries.is_empty());
    let codes: Vec<_> = l.anomalies.iter().map(|a| a.code()).collect();
    assert!(codes.contains(&"set_checksum"), "{codes:?}");
    assert!(codes.contains(&"allocation_inconsistent"), "{codes:?}");
}

/// Al llegar al máximo de anomalías, las que faltan se cuentan: nunca se pierden en silencio.
#[test]
fn anomalies_over_the_limit_are_counted() {
    let mut data = vec![0u8; 10_010 * 32];
    for e in data.as_chunks_mut::<32>().0 {
        e[0] = 0x05;
    }
    data[10_009 * 32] = 0x85;
    let mut img = ImageBuilder::new(Geometry::default())
        .with(Spec::file("/d", &data))
        .build();
    img.edit_set("/d", true, |s| s[0][4] = 0x10);
    let v = open(img.bytes, OpenMode::Strict).unwrap();
    let l = v.list(&v.resolve("/d", false).unwrap()).unwrap();
    let last = l.anomalies.last().unwrap();
    assert_eq!(last.code(), "anomalies_omitted", "{last}");
    assert!(last.is_loss());
    // El árbol también acota las que guarda y se da por recortado.
    let opts = TreeOptions {
        max_anomalies: 5,
        ..Default::default()
    };
    let t = v.walk(&Target::Root, "/", &opts, &()).unwrap();
    assert_eq!(t.anomalies.len(), 5);
    assert_eq!(t.status, TreeStatus::Truncated);
}
