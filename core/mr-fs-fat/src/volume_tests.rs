//! Pruebas del lector sobre volúmenes sintéticos de `testvol` (generador escrito aparte).

use std::sync::Arc;

use mr_io::{BlockDevice, FaultyDevice, MemDevice};

use crate::boot::{BootMode, FatType};
use crate::file::{
    ChainIssue, CopyPolicy, DeletedStrategy, Extent, RangeState, Recoverability, DEFAULT_FILL,
};
use crate::table::{FatSelection, HeadState, NoObserver};
use crate::testvol::{content, Builder, DirId, Geometry, Image, Kind, Made};
use crate::volume::{BackupState, BootSource, DirRef, FsInfoState, ListingIssue, OpenOptions};
use crate::{DirEntry, FatError, FatVolume, NameSource, SlotIssue};

fn open_img(img: &Image, opts: OpenOptions) -> Result<FatVolume, FatError> {
    let dev: Arc<dyn BlockDevice> =
        Arc::new(MemDevice::new(img.bytes.clone(), img.geo.bytes_per_sector).unwrap());
    FatVolume::open(dev, opts)
}

fn open_faulty(img: &Image, bad: &[u64], opts: OpenOptions) -> Result<FatVolume, FatError> {
    let dev: Arc<dyn BlockDevice> = Arc::new(
        FaultyDevice::new(MemDevice::new(img.bytes.clone(), img.geo.bytes_per_sector).unwrap())
            .with_bad(bad.iter().copied()),
    );
    FatVolume::open(dev, opts)
}

fn read_all(v: &FatVolume, e: &DirEntry) -> crate::Chunk {
    let l = v.layout(e).unwrap();
    v.read(&l, 0, e.size as usize, DEFAULT_FILL).unwrap()
}

fn find<'a>(entries: &'a [DirEntry], name: &str) -> &'a DirEntry {
    entries.iter().find(|e| e.name == name).unwrap_or_else(|| {
        panic!(
            "no está {name}: {:?}",
            entries.iter().map(|e| &e.name).collect::<Vec<_>>()
        )
    })
}

fn is_pattern(data: &[u8], offset: u64) -> bool {
    data.iter()
        .enumerate()
        .all(|(i, &b)| b == DEFAULT_FILL[((offset + i as u64) % 4) as usize])
}

/// Volumen de referencia: raíz con etiqueta, ficheros cortos y largos (también no ASCII), un
/// fichero fragmentado y un subdirectorio con un fichero.
struct Sample {
    img: Image,
    small: Made,
    big: Made,
    frag: Made,
}

const BIG: &str = "Informe anual de ventas.pdf";
const FRAG: &str = "ñandú año.bin";
const SUB: &str = "Carpeta con nombre largo";

fn sample(geo: Geometry) -> Sample {
    let mut b = Builder::new(geo);
    let cs = b.cluster_size();
    let root = b.root();
    b.label("MEMRESCUE");
    let small = b.file(root, None, "SMALL.TXT", &content(1, 100));
    let big = b.file(root, Some(BIG), "INFORM~1.PDF", &content(2, cs * 5 + 17));
    // Fragmentado: 2 clústeres, hueco de 3, 2 más.
    let mut clusters = b.take_run(2);
    b.skip(3);
    clusters.extend(b.take_run(2));
    let frag = b.file_at(
        root,
        Some(FRAG),
        "NANDUA~1.BIN",
        &content(3, cs * 4 - 5),
        clusters,
    );
    let (sub, _) = b.mkdir(root, Some(SUB), "CARPET~1");
    b.file(sub, Some("dentro.txt"), "DENTRO.TXT", &content(4, cs + 1));
    Sample {
        img: b.finish(),
        small,
        big,
        frag,
    }
}

fn geos() -> [Geometry; 3] {
    [Geometry::fat12(), Geometry::fat16(), Geometry::fat32()]
}

fn root_entry(v: &FatVolume, name: &str) -> DirEntry {
    find(&v.list_dir(DirRef::Root).unwrap().entries, name).clone()
}

#[test]
fn reads_the_three_fat_types_with_long_names_and_fragmentation() {
    for (geo, ty) in geos()
        .into_iter()
        .zip([FatType::Fat12, FatType::Fat16, FatType::Fat32])
    {
        let s = sample(geo);
        let cs = s.img.cluster_size();
        let v = open_img(&s.img, OpenOptions::default()).unwrap();
        let i = v.info();
        assert_eq!(i.boot.fat_type, ty);
        assert_eq!(i.boot_source, BootSource::Primary);
        assert!(i.anomalies.is_empty(), "{ty}: {:?}", i.anomalies);
        assert_eq!(i.heads, vec![HeadState::Ok, HeadState::Ok]);
        if ty == FatType::Fat32 {
            assert_eq!(i.backup_boot, BackupState::Matches);
            assert!(matches!(i.fsinfo, FsInfoState::Valid(_)));
        } else {
            assert_eq!(i.backup_boot, BackupState::NotApplicable);
        }
        let root = v.list_dir(DirRef::Root).unwrap();
        assert_eq!(root.label.as_deref(), Some("MEMRESCUE"));
        assert!(
            root.slot_issues.is_empty() && root.issues.is_empty(),
            "{root:?}"
        );
        let names: Vec<&str> = root.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["SMALL.TXT", BIG, FRAG, SUB]);
        let big = find(&root.entries, BIG);
        assert_eq!(big.name_source, NameSource::Long);
        assert_eq!(big.short_name, "INFORM~1.PDF");
        assert_eq!(
            big.modified.valid().unwrap().to_string(),
            "2024-05-06 07:08:10"
        );
        let c = read_all(&v, big);
        assert!(c.all_trustworthy());
        assert_eq!(c.data, content(2, cs * 5 + 17));
        let frag = find(&root.entries, FRAG);
        let l = v.layout(frag).unwrap();
        assert_eq!(l.extents.len(), 2);
        assert_eq!(l.clusters().collect::<Vec<_>>(), s.frag.clusters);
        assert_eq!(read_all(&v, frag).data, content(3, cs * 4 - 5));
        assert_eq!(
            read_all(&v, find(&root.entries, "SMALL.TXT")).data,
            content(1, 100)
        );
        // Rutas sin distinguir mayúsculas, por nombre largo o corto.
        for p in [
            "/carpeta CON nombre largo/DENTRO.txt",
            "/CARPET~1/dentro.TXT",
            "\\Carpeta con nombre largo\\dentro.txt",
        ] {
            let e = v.resolve(p).unwrap().entry.unwrap();
            assert_eq!(e.name, "dentro.txt");
            assert_eq!(read_all(&v, &e).data, content(4, cs + 1));
        }
        assert!(matches!(v.resolve("/nada"), Err(FatError::NotFound { .. })));
        assert!(matches!(
            v.resolve("/SMALL.TXT/x"),
            Err(FatError::NotADirectory { .. })
        ));
        assert!(matches!(
            v.resolve("sin/barra"),
            Err(FatError::InvalidPath { .. })
        ));
        assert!(v.resolve("/").unwrap().entry.is_none());
        // Recorrido completo.
        let mut paths = Vec::new();
        let sum = v
            .walk(DirRef::Root, "", false, &mut |it| {
                paths.push(it.path.clone());
                true
            })
            .unwrap()
            .unwrap();
        assert_eq!(sum.directories, 2);
        assert_eq!(paths.len(), 5);
        assert!(paths.contains(&format!("/{SUB}/dentro.txt")));
        // Comparación de copias: iguales; libres = los de FSInfo en FAT32.
        let cmp = v.compare_fats(&NoObserver).unwrap().unwrap();
        assert_eq!(cmp.differing_entries, 0);
        assert_eq!(cmp.entries, u64::from(s.img.clusters));
        if let FsInfoState::Valid(fi) = i.fsinfo {
            assert_eq!(cmp.free_clusters(), fi.free_count.map(u64::from));
        }
    }
}

#[test]
fn deleted_files_are_rebuilt_contiguously_with_their_long_name() {
    for geo in geos() {
        let mut b = Builder::new(geo);
        let cs = b.cluster_size();
        let root = b.root();
        b.file(root, None, "KEEP.BIN", &content(10, cs));
        let gone = b.file(
            root,
            Some("borrado largo.dat"),
            "BORRAD~1.DAT",
            &content(11, cs * 3 + 1),
        );
        let one = b.file(root, None, "ONE.TXT", &content(12, 10));
        b.delete(&gone);
        b.delete(&one);
        let img = b.finish();
        let v = open_img(&img, OpenOptions::default()).unwrap();
        let root = v.list_dir(DirRef::Root).unwrap();
        let d = find(&root.entries, "borrado largo.dat");
        assert!(d.deleted && d.first_char_recovered && !d.first_char_unknown);
        assert_eq!(d.short_name, "BORRAD~1.DAT");
        // En FAT32 con clústeres por encima de 0xFFFF, la palabra alta a cero no es fiable.
        let doubtful = v.boot().fat_type == FatType::Fat32;
        let l = v.layout(d).unwrap();
        let c = read_all(&v, d);
        assert_eq!(c.data, content(11, cs * 3 + 1));
        if doubtful {
            assert_eq!(l.recoverability, Some(Recoverability::Unknown));
            assert_eq!(c.ranges.len(), 1);
            assert_eq!(c.ranges[0].state, RangeState::Assumed);
        } else {
            assert_eq!(l.recoverability, Some(Recoverability::Likely));
            assert_eq!(c.ranges[0].state, RangeState::Data);
            assert_eq!(c.ranges[0].length, cs as u64);
            assert_eq!(c.ranges[1].state, RangeState::Assumed);
        }
        // Sin nombre largo: primer carácter desconocido.
        let o = find(&root.entries, "_NE.TXT");
        assert!(o.first_char_unknown && o.name_source == NameSource::Short);
        assert_eq!(
            v.layout(o).unwrap().recoverability,
            Some(if doubtful {
                Recoverability::Unknown
            } else {
                Recoverability::Full
            })
        );
        let c = read_all(&v, o);
        assert_eq!(c.all_trustworthy(), !doubtful);
        assert_eq!(c.data, content(12, 10));
        assert_eq!(root.live().count(), 1);
        assert!(v.resolve("/borrado largo.dat").is_err());
    }
}

#[test]
fn reused_clusters_are_possibly_overwritten_and_skip_allocated_follows_free_ones() {
    let mut b = Builder::new(Geometry::fat16());
    let cs = b.cluster_size();
    let root = b.root();
    // B fragmentado alrededor de C: B = [x, x+2, x+3], C = [x+1].
    let x = b.take_run(1)[0];
    let c_cl = b.take_run(1);
    let rest = b.take_run(2);
    let fb = b.file_at(
        root,
        None,
        "B.BIN",
        &content(20, cs * 3),
        vec![x, rest[0], rest[1]],
    );
    b.file_at(root, None, "C.BIN", &content(21, cs), c_cl);
    b.delete(&fb);
    let img = b.finish();
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let e = root_entry(&v, "_.BIN");
    let l = v.layout(&e).unwrap();
    assert_eq!(l.recoverability, Some(Recoverability::Partial));
    assert!(l.issues.contains(&ChainIssue::Allocated { clusters: 1 }));
    let c = read_all(&v, &e);
    assert!(c
        .ranges
        .iter()
        .any(|r| r.state == RangeState::PossiblyOverwritten));
    // Copia por defecto: el tramo posiblemente sobrescrito lleva el patrón.
    let mut out = Vec::new();
    let rep = v.copy(&l, CopyPolicy::default(), &mut out).unwrap();
    assert_eq!(rep.count(RangeState::PossiblyOverwritten), cs as u64);
    assert!(is_pattern(&out[cs..2 * cs], cs as u64));
    let mut raw = Vec::new();
    v.copy(
        &l,
        CopyPolicy {
            include_reallocated_bytes: true,
            ..CopyPolicy::default()
        },
        &mut raw,
    )
    .unwrap();
    assert_eq!(&raw[cs..2 * cs], &content(21, cs)[..]);
    // Saltando asignados se reconstruye bien.
    let v2 = open_img(
        &img,
        OpenOptions {
            deleted: DeletedStrategy::SkipAllocated,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let l2 = v2.layout(&e).unwrap();
    assert_eq!(l2.recoverability, Some(Recoverability::Likely));
    assert!(l2.issues.contains(&ChainIssue::Skipped { clusters: 1 }));
    assert_eq!(
        v2.read(&l2, 0, cs * 3, DEFAULT_FILL).unwrap().data,
        content(20, cs * 3)
    );
    // Un borrado cuyo primer clúster está asignado: nada libre.
    let mut b = Builder::new(Geometry::fat12());
    let root = b.root();
    let f = b.file(root, None, "OLD.TXT", &content(30, 700));
    b.delete(&f);
    b.file_at(root, None, "NEW.TXT", &content(31, 700), f.clusters.clone());
    let img = b.finish();
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let e = root_entry(&v, "_LD.TXT");
    assert_eq!(
        v.layout(&e).unwrap().recoverability,
        Some(Recoverability::None)
    );
}

#[test]
fn deleted_directories_are_listed_and_their_files_rebuilt() {
    for geo in geos() {
        let mut b = Builder::new(geo);
        let cs = b.cluster_size();
        let root = b.root();
        let (d, dm) = b.mkdir(root, Some("Fotos viejas"), "FOTOSV~1");
        let f = b.file(d, Some("playa.jpg"), "PLAYA.JPG", &content(40, cs * 2));
        b.delete(&f);
        b.delete(&dm);
        let img = b.finish();
        let v = open_img(&img, OpenOptions::default()).unwrap();
        let de = root_entry(&v, "Fotos viejas");
        let sub = v.subdir(&de).unwrap();
        assert_eq!(
            sub,
            DirRef::Cluster {
                first: dm.clusters[0],
                deleted: true
            }
        );
        let l = v.list_dir(sub).unwrap();
        let codes: Vec<&str> = l.issues.iter().map(|i| i.code()).collect();
        let want: &[&str] = if v.boot().fat_type == FatType::Fat32 {
            &["start_high_word_missing"]
        } else {
            &[]
        };
        assert!(l.heuristic);
        assert_eq!(codes, want);
        let p = find(&l.entries, "playa.jpg");
        assert!(p.in_deleted_dir && p.is_deleted());
        assert_eq!(read_all(&v, p).data, content(40, cs * 2));
        let mut seen = Vec::new();
        v.walk(DirRef::Root, "", true, &mut |it| {
            seen.push(it.path.clone());
            true
        })
        .unwrap()
        .unwrap();
        assert_eq!(seen, ["/Fotos viejas", "/Fotos viejas/playa.jpg"]);
        let mut live = 0;
        v.walk(DirRef::Root, "", false, &mut |_| {
            live += 1;
            true
        })
        .unwrap();
        assert_eq!(live, 0);
    }
    // Directorio borrado cuyo primer clúster se reutilizó: no se lista.
    let mut b = Builder::new(Geometry::fat16());
    let root = b.root();
    let (_, dm) = b.mkdir(root, None, "OLDDIR");
    b.delete(&dm);
    b.file_at(root, None, "X.BIN", &content(41, 100), dm.clusters.clone());
    let img = b.finish();
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let e = root_entry(&v, "_LDDIR");
    let l = v.list_dir(v.subdir(&e).unwrap()).unwrap();
    assert!(l.entries.is_empty());
    assert_eq!(l.issues, vec![ListingIssue::FirstClusterAllocated]);
}

#[test]
fn unreadable_fat1_sectors_fall_back_to_fat2_only_in_auto() {
    for geo in geos() {
        let kind = geo.kind;
        let mut b = Builder::new(geo);
        let cs = b.cluster_size();
        let root = b.root();
        // El fichero lejos del principio: su entrada no comparte sector con la cabecera.
        b.skip(700);
        let f = b.file(root, Some(BIG), "INFORM~1.PDF", &content(2, cs * 5 + 17));
        let img = b.finish();
        let c0 = f.clusters[0] as usize;
        let bits = match kind {
            Kind::F12 => 12,
            Kind::F16 => 16,
            Kind::F32 => 32,
        };
        let lba = img.lba_of(img.fat_offset(0) + c0 * bits / 8);
        assert_ne!(lba, img.lba_of(img.fat_offset(0)));
        let v = open_faulty(&img, &[lba], OpenOptions::default()).unwrap();
        assert_eq!(v.table().preferred(), Some(0));
        let big = root_entry(&v, BIG);
        let l = v.layout(&big).unwrap();
        assert!(
            l.issues
                .iter()
                .any(|i| matches!(i, ChainIssue::FallbackCopy { .. })),
            "{:?}",
            l.issues
        );
        assert_eq!(read_all(&v, &big).data, content(2, cs * 5 + 17));
        // Con FAT1 forzada la cadena se corta: lo demás no es dato.
        let v1 = open_faulty(
            &img,
            &[lba],
            OpenOptions {
                fat: FatSelection::Copy(0),
                ..OpenOptions::default()
            },
        )
        .unwrap();
        let big = root_entry(&v1, BIG);
        let l = v1.layout(&big).unwrap();
        assert!(l
            .issues
            .iter()
            .any(|i| matches!(i, ChainIssue::FatUnreadable { .. })));
        assert!(matches!(l.extents.last(), Some(Extent::Unmapped { .. })));
        let c = read_all(&v1, &big);
        let un = c
            .ranges
            .iter()
            .find(|r| r.state == RangeState::Unmapped)
            .unwrap();
        let a = un.offset as usize;
        assert!(is_pattern(&c.data[a..], un.offset));
        // La comparación ve el sector ilegible.
        let cmp = v.compare_fats(&NoObserver).unwrap().unwrap();
        assert!(cmp.copies[0].unreadable_entries > 0);
        assert_eq!(cmp.copies[0].unreadable_lbas, vec![lba]);
        assert_eq!(cmp.copies[1].unreadable_entries, 0);
        assert_eq!(cmp.free_clusters(), None);
        // La cabecera ilegible hace preferir FAT2.
        let head = img.lba_of(img.fat_offset(0));
        let v = open_faulty(&img, &[head], OpenOptions::default()).unwrap();
        assert_eq!(v.table().preferred(), Some(1));
        assert!(matches!(
            open_img(
                &img,
                OpenOptions {
                    fat: FatSelection::Copy(2),
                    ..OpenOptions::default()
                }
            ),
            Err(FatError::FatCopyOutOfRange { copy: 2, count: 2 })
        ));
    }
}

#[test]
fn differing_fats_are_reported_and_a_bad_fat1_head_prefers_fat2() {
    let s = sample(Geometry::fat16());
    let cs = s.img.cluster_size();
    let mut img = s.img.clone();
    // FAT1 dice que el fichero grande termina tras el primer clúster.
    img.set_fat(0, s.big.clusters[0], 0xFFFF);
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let cmp = v.compare_fats(&NoObserver).unwrap().unwrap();
    assert_eq!(cmp.differing_entries, 1);
    assert_eq!(cmp.differences[0].cluster, s.big.clusters[0]);
    assert_eq!(
        cmp.differences[0].values,
        vec![Some(0xFFFF), Some(s.big.clusters[1])]
    );
    let big = root_entry(&v, BIG);
    let l = v.layout(&big).unwrap();
    assert!(matches!(
        l.issues[0],
        ChainIssue::EndsEarly {
            clusters: 1,
            expected: 6
        }
    ));
    let v2 = open_img(
        &img,
        OpenOptions {
            fat: FatSelection::Copy(1),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert_eq!(read_all(&v2, &big).data, content(2, cs * 5 + 17));
    // Cabecera de FAT1 incoherente: auto prefiere FAT2.
    img.set_fat(0, 0, 0x1234);
    let v = open_img(&img, OpenOptions::default()).unwrap();
    assert_eq!(v.table().preferred(), Some(1));
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "fat_preferred"));
    assert!(v.info().anomalies.iter().any(|a| a.code() == "fat_head"));
    assert_eq!(read_all(&v, &big).data, content(2, cs * 5 + 17));
}

#[test]
fn boot_copy_strict_and_tolerant_modes() {
    // FAT32: principal ilegible o dañado: copia del sector 6.
    let s = sample(Geometry::fat32());
    let v = open_faulty(&s.img, &[0], OpenOptions::default()).unwrap();
    assert_eq!(v.info().boot_source, BootSource::Backup { sector: 6 });
    assert_eq!(v.info().backup_boot, BackupState::InUse);
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "boot_primary_unreadable"));
    assert!(matches!(
        v.info().confidence(),
        crate::Confidence::ValidWithFixes(_)
    ));
    let mut img = s.img.clone();
    img.bytes[0x0B] = 3;
    let v = open_img(&img, OpenOptions::default()).unwrap();
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "boot_primary_invalid"));
    assert_eq!(v.list_dir(DirRef::Root).unwrap().entries.len(), 4);
    // Copia que no coincide con el principal.
    let mut img = s.img.clone();
    img.bytes[6 * 512 + 0x18] = 99;
    let v = open_img(&img, OpenOptions::default()).unwrap();
    assert_eq!(v.info().backup_boot, BackupState::Differs);
    // Sin copia válida: no es FAT.
    let mut img = s.img.clone();
    img.bytes[0x0B] = 3;
    img.bytes[6 * 512 + 0x0B] = 3;
    assert!(matches!(
        open_img(&img, OpenOptions::default()),
        Err(FatError::NotFat { .. })
    ));
    // FAT16 sin firma: estricto lo rechaza, tolerante lo abre y lo informa.
    let s = sample(Geometry::fat16());
    let mut img = s.img.clone();
    img.bytes[511] = 0;
    match open_img(&img, OpenOptions::default()) {
        Err(FatError::NotFat {
            primary: crate::BootProbe::Invalid(e),
            ..
        }) => assert_eq!(e.code(), "boot_no_signature"),
        other => panic!("{other:?}"),
    }
    let v = open_img(
        &img,
        OpenOptions {
            mode: BootMode::Tolerant,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "boot_no_signature"));
    assert!(matches!(
        v.info().confidence(),
        crate::Confidence::Suspicious(_)
    ));
    assert_eq!(v.list_dir(DirRef::Root).unwrap().entries.len(), 4);
}

#[test]
fn broken_chains_loops_and_out_of_range_links_are_cut_never_guessed() {
    let s = sample(Geometry::fat16());
    let cs = s.img.cluster_size();
    let c = &s.big.clusters;
    let cases: [(u32, &str); 4] = [
        (c[0], "chain_loop"),
        (0, "chain_bad_link"),
        (0xFFF0, "chain_bad_link"),
        (0xFFF7, "chain_bad_link"),
    ];
    for (val, code) in cases {
        let mut img = s.img.clone();
        for k in 0..2 {
            img.set_fat(k, c[2], val);
        }
        let v = open_img(&img, OpenOptions::default()).unwrap();
        let big = root_entry(&v, BIG);
        let l = v.layout(&big).unwrap();
        assert_eq!(l.issues[0].code(), code, "{val:#x}");
        assert_eq!(l.clusters().count(), 3);
        let ch = read_all(&v, &big);
        assert_eq!(&ch.data[..3 * cs], &content(2, cs * 5 + 17)[..3 * cs]);
        assert_eq!(ch.ranges.last().unwrap().state, RangeState::Unmapped);
    }
    // Cadena más larga que el tamaño: aviso, datos íntegros.
    let mut img = s.img.clone();
    for k in 0..2 {
        img.set_fat(k, s.small.clusters[0], c[0]);
    }
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let e = root_entry(&v, "SMALL.TXT");
    let l = v.layout(&e).unwrap();
    assert!(matches!(l.issues[0], ChainIssue::LongerThanSize { .. }));
    assert!(read_all(&v, &e).all_trustworthy());
}

#[test]
fn unreadable_data_and_directory_sectors_are_never_shown_as_data() {
    // FAT32: la raíz tiene clústeres de 512 B; su sector ilegible no se interpreta.
    let s = sample(Geometry::fat32());
    let root_slot_lba = s.img.lba_of(s.img.slot_offset(DirId::ROOT, 0));
    let v = open_faulty(&s.img, &[root_slot_lba], OpenOptions::default()).unwrap();
    let root = v.list_dir(DirRef::Root).unwrap();
    assert!(root.entries.is_empty() && root.label.is_none());
    assert_eq!(root.unreadable_slots(), 16);
    assert!(root
        .slot_issues
        .iter()
        .all(|i| matches!(i, SlotIssue::Unreadable { lba: Some(l), .. } if *l == root_slot_lba)));
    // Sector de datos ilegible: patrón solo en esos bytes, con su LBA.
    let s = sample(Geometry::fat16());
    let cs = s.img.cluster_size();
    let data_lba = s.img.lba_of(s.img.cluster_offset(s.big.clusters[1]));
    let v = open_faulty(&s.img, &[data_lba], OpenOptions::default()).unwrap();
    let big = root_entry(&v, BIG);
    let mut out = Vec::new();
    let rep = v
        .copy(&v.layout(&big).unwrap(), CopyPolicy::default(), &mut out)
        .unwrap();
    assert_eq!(rep.count(RangeState::Unreadable), 512);
    let r = rep.untrusted[0];
    assert_eq!((r.offset, r.lbas), (cs as u64, Some((data_lba, 1))));
    assert!(is_pattern(&out[cs..cs + 512], cs as u64));
    let orig = content(2, cs * 5 + 17);
    assert_eq!(&out[..cs], &orig[..cs]);
    assert_eq!(&out[cs + 512..], &orig[cs + 512..]);
    // Sector de la raíz fija ilegible: no se interpreta nada de él.
    let lba = s.img.lba_of(s.img.slot_offset(DirId::ROOT, 0));
    let v = open_faulty(&s.img, &[lba], OpenOptions::default()).unwrap();
    let root = v.list_dir(DirRef::Root).unwrap();
    assert_eq!(root.unreadable_slots(), 16);
    assert!(root.entries.is_empty());
}

#[test]
fn bad_long_names_fall_back_to_the_short_name() {
    let mut b = Builder::new(Geometry::fat12());
    let root = b.root();
    let m = b.file(
        root,
        Some("nombre largo.txt"),
        "NOMBRE~1.TXT",
        &content(50, 10),
    );
    // Suma alterada (igual en todas sus entradas largas).
    for k in 1..=m.long_slots {
        b.entry_mut(root, m.slot - k)[13] ^= 0x55;
    }
    let m2 = b.file(
        root,
        Some("otro nombre muy largo que ocupa dos.txt"),
        "OTRONO~1.TXT",
        &content(51, 10),
    );
    // Orden roto: sin el bit de última entrada.
    b.entry_mut(root, m2.slot - m2.long_slots)[0] &= !0x40;
    let img = b.finish();
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let l = v.list_dir(DirRef::Root).unwrap();
    let names: Vec<&str> = l.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["NOMBRE~1.TXT", "OTRONO~1.TXT"]);
    assert_eq!(l.entries[0].lfn_issue, Some(crate::LfnIssue::Checksum));
    assert!(l.slot_issues.iter().any(|i| i.code() == "lfn_checksum"));
    assert!(l.slot_issues.iter().any(|i| i.code() == "lfn_order"));
}

#[test]
fn truncated_volumes_read_outside_source_and_no_fat_mode_assumes() {
    let s = sample(Geometry::fat16());
    let cs = s.img.cluster_size();
    let cut = s.img.cluster_offset(s.big.clusters[2]);
    let mut img = s.img.clone();
    img.bytes.truncate(cut);
    let v = open_img(&img, OpenOptions::default()).unwrap();
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "volume_truncated"));
    let big = root_entry(&v, BIG);
    let c = read_all(&v, &big);
    assert_eq!(c.ranges.last().unwrap().state, RangeState::OutsideSource);
    assert_eq!(c.ranges[0].length, 2 * cs as u64);
    // Sin FAT: el fragmentado se lee como contiguo y su posición es supuesta.
    let v = open_img(
        &s.img,
        OpenOptions {
            fat: FatSelection::None,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert!(v
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "no_fat_selected"));
    let frag = root_entry(&v, FRAG);
    let c = read_all(&v, &frag);
    assert_eq!(c.ranges[0].state, RangeState::Data);
    assert!(c.ranges[1..].iter().all(|r| r.state == RangeState::Assumed));
    assert_ne!(c.data, content(3, cs * 4 - 5));
    // El subdirectorio se lista sin cadena.
    let sub = v.subdir(&root_entry(&v, SUB)).unwrap();
    let l = v.list_dir(sub).unwrap();
    assert!(l.heuristic);
    assert_eq!(l.entries.len(), 1);
}

#[test]
fn directory_cycles_terminate() {
    // Un subdirectorio con una entrada que apunta a su propio padre.
    let mut b = Builder::new(Geometry::fat16());
    let root = b.root();
    let (d, dm) = b.mkdir(root, None, "A");
    b.mkdir(d, None, "B");
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(b"LOOP       ");
    e[11] = 0x10;
    e[26..28].copy_from_slice(&(dm.clusters[0] as u16).to_le_bytes());
    b.raw_entry(d, e);
    let img = b.finish();
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let mut n = 0;
    let sum = v
        .walk(DirRef::Root, "", false, &mut |_| {
            n += 1;
            true
        })
        .unwrap()
        .unwrap();
    assert_eq!(sum.cycles, 1);
    assert_eq!(n, 3);
}

/// Mutaciones deterministas de metadatos y datos: sin pánicos ni bucles sin fin, y los tramos de
/// cada lectura cubren exactamente lo leído.
#[test]
fn fuzzed_volumes_never_panic() {
    for (gi, geo) in geos().into_iter().enumerate() {
        let s = sample(geo);
        let meta_end = s
            .img
            .cluster_offset(s.frag.clusters[3] + 4)
            .min(s.img.bytes.len());
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ gi as u64;
        for round in 0..150 {
            let mut img = s.img.clone();
            for _ in 0..(1 + round % 24) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let at = (x % meta_end as u64) as usize;
                img.bytes[at] = (x >> 32) as u8;
            }
            for mode in [BootMode::Strict, BootMode::Tolerant] {
                let opts = OpenOptions {
                    mode,
                    ..OpenOptions::default()
                };
                let Ok(v) = open_img(&img, opts) else {
                    continue;
                };
                if round % 10 == 0 {
                    let _ = v.compare_fats(&NoObserver);
                }
                let mut items = Vec::new();
                let _ = v.walk(DirRef::Root, "", true, &mut |it| {
                    items.push(it.entry.clone());
                    items.len() < 2000
                });
                for e in items.iter().filter(|e| !e.is_dir()).take(50) {
                    if let Ok(l) = v.layout(e) {
                        let n = (e.size as usize).min(1 << 16);
                        if let Ok(c) = v.read(&l, 0, n, DEFAULT_FILL) {
                            let total: u64 = c.ranges.iter().map(|r| r.length).sum();
                            assert_eq!(total as usize, c.data.len());
                        }
                    }
                }
            }
        }
    }
}

/// Entrada de directorio borrada (0xE5) sin nombre largo que apunta a `cluster`.
fn deleted_dir_entry(name: &[u8; 11], cluster: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(name);
    e[0] = 0xE5;
    e[11] = 0x10;
    e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    e
}

fn walk_paths(v: &FatVolume, deleted: bool) -> (Vec<(String, bool)>, crate::WalkSummary) {
    let mut paths = Vec::new();
    let sum = v
        .walk(DirRef::Root, "", deleted, &mut |it| {
            paths.push((it.path.clone(), it.entry.is_deleted()));
            true
        })
        .unwrap()
        .unwrap();
    (paths, sum)
}

/// Un directorio renombrado deja una entrada borrada con su mismo clúster antes de la viva: el
/// contenido vivo se recorre siempre, con y sin FAT.
#[test]
fn a_deleted_entry_never_hides_the_live_directory_with_the_same_cluster() {
    for geo in geos() {
        let mut b = Builder::new(geo);
        let root = b.root();
        let slot = b.raw_entry(root, [0u8; 32]);
        let (d, dm) = b.mkdir(root, Some("Nombre nuevo"), "NOMBRE~1");
        b.file(d, None, "DENTRO.TXT", &content(60, 100));
        *b.entry_mut(root, slot) = deleted_dir_entry(b"VIEJO      ", dm.clusters[0]);
        let img = b.finish();
        for fat in [FatSelection::Auto, FatSelection::None] {
            let v = open_img(
                &img,
                OpenOptions {
                    fat,
                    ..OpenOptions::default()
                },
            )
            .unwrap();
            let (paths, _) = walk_paths(&v, true);
            assert!(
                paths.contains(&("/Nombre nuevo/DENTRO.TXT".into(), false)),
                "{fat:?}: {paths:?}"
            );
            assert_eq!(paths.len(), 3, "{fat:?}: {paths:?}");
        }
    }
}

/// Algunos sistemas ponen a cero la palabra alta del clúster al borrar: el clúster que queda es
/// válido pero puede ser de otro fichero.
#[test]
fn fat32_deleted_start_without_its_high_word_is_never_trusted() {
    let mut b = Builder::new(Geometry::fat32());
    let cs = b.cluster_size();
    let root = b.root();
    let real = 0x1_0200u32;
    let one = b.file_at(root, None, "UNO.BIN", &content(61, cs), vec![real]);
    let three = b.file_at(
        root,
        None,
        "TRES.BIN",
        &content(62, cs * 3),
        vec![real + 1, real + 2, real + 3],
    );
    // Con la palabra alta intacta el inicio es fiable.
    let keep = b.file_at(root, None, "ALTA.BIN", &content(63, cs), vec![real + 9]);
    for m in [&one, &three, &keep] {
        b.delete(m);
    }
    for m in [&one, &three] {
        b.entry_mut(root, m.slot)[20..22].fill(0);
    }
    let img = b.finish();
    let v = open_img(&img, OpenOptions::default()).unwrap();
    for name in ["_NO.BIN", "_RES.BIN"] {
        let e = root_entry(&v, name);
        let l = v.layout(&e).unwrap();
        assert_eq!(l.recoverability, Some(Recoverability::Unknown), "{name}");
        assert!(l
            .issues
            .iter()
            .any(|i| i.code() == "start_high_word_missing"));
        let c = read_all(&v, &e);
        assert!(
            c.ranges.iter().all(|r| !r.state.is_trustworthy()),
            "{name}: {:?}",
            c.ranges
        );
    }
    let e = root_entry(&v, "_LTA.BIN");
    assert_eq!(
        v.layout(&e).unwrap().recoverability,
        Some(Recoverability::Full)
    );
    assert_eq!(read_all(&v, &e).data, content(63, cs));
}

/// En FAT12/16 los bytes 20-21 no son parte del clúster (OS/2 y NT guardan ahí el identificador de
/// atributos extendidos).
#[test]
fn fat12_16_ignore_the_high_cluster_word() {
    for geo in [Geometry::fat12(), Geometry::fat16()] {
        let mut b = Builder::new(geo);
        let cs = b.cluster_size();
        let root = b.root();
        let f = b.file(root, None, "EA.BIN", &content(64, cs * 2));
        let (d, dm) = b.mkdir(root, None, "SUB");
        b.file(d, None, "HIJO.TXT", &content(65, 10));
        let (g, gm) = b.mkdir(root, None, "GONE");
        b.file(g, None, "NIETO.TXT", &content(66, 10));
        b.delete(&gm);
        for (dir, slot) in [
            (root, f.slot),
            (root, dm.slot),
            (d, 0),
            (root, gm.slot),
            (g, 0),
        ] {
            b.entry_mut(dir, slot)[20] = 3;
        }
        let img = b.finish();
        let v = open_img(&img, OpenOptions::default()).unwrap();
        let c = read_all(&v, &root_entry(&v, "EA.BIN"));
        assert!(c.all_trustworthy());
        assert_eq!(c.data, content(64, cs * 2));
        let (paths, sum) = walk_paths(&v, true);
        assert!(
            paths.contains(&("/SUB/HIJO.TXT".into(), false)),
            "{paths:?}"
        );
        assert!(
            paths.contains(&("/_ONE/NIETO.TXT".into(), true)),
            "{paths:?}"
        );
        assert!(sum.problems.is_empty(), "{:?}", sum.problems);
    }
}

/// Un directorio borrado de varios clústeres cuyo segundo clúster se reutilizó: se lista lo que
/// queda y se informa de que puede faltar el resto.
#[test]
fn a_deleted_directory_cut_short_is_reported() {
    let mut b = Builder::new(Geometry::fat16());
    let cs = b.cluster_size();
    let root = b.root();
    let (d, dm) = b.mkdir(root, None, "OLD");
    for i in 0..cs / 32 - 2 {
        b.file(d, None, &format!("F{i}"), &[]);
    }
    b.delete(&dm);
    let next = dm.clusters[0] + 1;
    b.file_at(root, None, "NUEVO.BIN", &content(69, 10), vec![next]);
    let img = b.finish();
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let l = v
        .list_dir(v.subdir(&root_entry(&v, "_LD")).unwrap())
        .unwrap();
    assert_eq!(l.entries.len(), cs / 32 - 2);
    assert_eq!(l.issues, vec![ListingIssue::EndNotFound]);
    let (_, sum) = walk_paths(&v, true);
    assert!(!sum.is_complete());
}

#[test]
fn directories_with_an_invalid_start_are_reported() {
    for bad in [0u16, 0xFF00] {
        let mut b = Builder::new(Geometry::fat16());
        let root = b.root();
        let (_, dm) = b.mkdir(root, None, "PERDIDO");
        b.entry_mut(root, dm.slot)[26..28].copy_from_slice(&bad.to_le_bytes());
        let img = b.finish();
        let v = open_img(&img, OpenOptions::default()).unwrap();
        let (_, sum) = walk_paths(&v, false);
        assert_eq!(sum.problems.len(), 1, "{bad:#x}");
        assert_eq!(sum.problems[0].path, "/PERDIDO");
        assert_eq!(sum.problems[0].issues[0].code(), "start_invalid");
    }
}

/// Imagen con `n` directorios de un clúster cuyas cadenas siguen en una cadena común llena de
/// entradas no válidas de motivos alternos (no se pueden agrupar).
pub(crate) fn shared_garbage(n: usize) -> Image {
    let mut b = Builder::new(Geometry::fat16());
    let cs = b.cluster_size();
    let root = b.root();
    let mut reserved = [b'A'; 32];
    reserved[11] = 0x40;
    let mut bad_name = [b'*'; 32];
    bad_name[11] = 0x20;
    let mut data = Vec::new();
    while data.len() < cs * 2040 {
        data.extend_from_slice(&reserved);
        data.extend_from_slice(&bad_name);
    }
    let shared = b.file(root, None, "COMUN.BIN", &data);
    let mut firsts = Vec::new();
    for i in 0..n {
        let (d, dm) = b.mkdir(root, None, &format!("D{i}"));
        for _ in 0..cs / 32 - 2 {
            b.raw_entry(d, reserved);
        }
        firsts.push(dm.clusters[0]);
    }
    let mut img = b.finish();
    for c in firsts {
        for k in 0..2 {
            img.set_fat(k, c, shared.clusters[0]);
        }
    }
    img
}

#[test]
fn stored_directory_problems_are_bounded() {
    let img = shared_garbage(20);
    let v = open_img(&img, OpenOptions::default()).unwrap();
    let l = v
        .list_dir(v.subdir(&root_entry(&v, "D0")).unwrap())
        .unwrap();
    assert!(l.slot_issues.len() <= 1000, "{}", l.slot_issues.len());
    let (_, sum) = walk_paths(&v, false);
    let stored: usize = sum
        .problems
        .iter()
        .map(|p| p.issues.len() + p.slot_issues.len())
        .sum();
    assert!(stored <= 10_000, "{stored}");
    // Los recuentos son exactos aunque no se guarde todo.
    let per_dir = 2039 * 32 + 30;
    assert!(l.slot_counts.lost() >= per_dir, "{:?}", l.slot_counts);
    assert_eq!(sum.lost, 20 * l.slot_counts.lost());
    assert!(sum.problems_omitted > 0 && !sum.is_complete());
}

/// Con el reflejo desactivado las demás copias están anticuadas, y una copia con la cabecera dañada
/// no es de fiar: ninguna sustituye a la elegida.
#[test]
fn stale_or_damaged_fat_copies_are_never_a_fallback() {
    // FAT32 con FAT2 activa: el sector ilegible de FAT2 no se toma de FAT1.
    let mut b = Builder::new(Geometry::fat32());
    let cs = b.cluster_size();
    let root = b.root();
    b.skip(700);
    let f = b.file(root, None, "F.BIN", &content(67, cs * 4));
    let mut img = b.finish();
    for s in [0, 6] {
        img.bytes[s * 512 + 0x28] = 0x81;
    }
    let lba = img.lba_of(img.fat_offset(1) + f.clusters[0] as usize * 4);
    let v = open_faulty(&img, &[lba], OpenOptions::default()).unwrap();
    assert_eq!(v.table().preferred(), Some(1));
    let l = v.layout(&root_entry(&v, "F.BIN")).unwrap();
    assert_eq!(l.issues[0].code(), "fat_entry_unreadable", "{:?}", l.issues);
    assert!(!l.is_complete());
    // FAT16: la cabecera de FAT2 es incoherente.
    let mut b = Builder::new(Geometry::fat16());
    let cs = b.cluster_size();
    let root = b.root();
    b.skip(700);
    let f = b.file(root, None, "F.BIN", &content(68, cs * 4));
    let mut img = b.finish();
    img.set_fat(1, 0, 0x1234);
    let lba = img.lba_of(img.fat_offset(0) + f.clusters[0] as usize * 2);
    let v = open_faulty(&img, &[lba], OpenOptions::default()).unwrap();
    let l = v.layout(&root_entry(&v, "F.BIN")).unwrap();
    assert_eq!(l.issues[0].code(), "fat_entry_unreadable", "{:?}", l.issues);
}
