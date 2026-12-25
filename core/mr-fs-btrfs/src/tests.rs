//! Pruebas del lector sobre volúmenes sintéticos (`testvol`): lectura completa, subvolúmenes e
//! instantáneas, copias DUP, sectores ilegibles, checksums erróneos, superbloques y raíces de
//! respaldo, características no soportadas y fuzzing.

use std::collections::BTreeMap;
use std::sync::Arc;

use mr_io::{BlockDevice, FaultyDevice, MemDevice};

use crate::csum::CsumType;
use crate::file::{CopyPolicy, RangeState, DEFAULT_FILL};
use crate::items::FileType;
use crate::node::{key_type, objectid, Key};
use crate::testvol::{content, Body, Builder, Image, Options, Segment};
use crate::tree::Mode;
use crate::volume::{
    BtrfsAnomaly, BtrfsVolume, EntryIssue, InodeId, OpenOptions, RootChoice, RootSource, WalkLimits,
};
use crate::BtrfsError;

fn dev(bytes: Vec<u8>) -> Arc<dyn BlockDevice> {
    Arc::new(MemDevice::new(bytes, 512).unwrap())
}

fn open(img: &Image, opts: OpenOptions) -> Result<BtrfsVolume, BtrfsError> {
    BtrfsVolume::open(dev(img.bytes.clone()), opts)
}

fn tolerant() -> OpenOptions {
    OpenOptions {
        mode: Mode::Tolerant,
        ..OpenOptions::default()
    }
}

/// Todas las entradas del volumen desde la raíz de nivel superior: ruta → entrada.
fn all(vol: &BtrfsVolume) -> BTreeMap<String, crate::DirEntry> {
    let mut m = BTreeMap::new();
    vol.walk(vol.top().unwrap(), "", &mut |it| {
        m.insert(it.path.clone(), it.entry.clone());
        true
    })
    .unwrap()
    .unwrap();
    m
}

/// Compara contenidos sin volcar los bytes si difieren.
fn same(got: &[u8], want: &[u8], what: &str) {
    let first = got.iter().zip(want).position(|(a, b)| a != b);
    assert!(
        got == want,
        "{what}: {} y {} bytes, primera diferencia en {first:?}",
        got.len(),
        want.len()
    );
}

/// Contenido y estados de un fichero.
fn read_all(vol: &BtrfsVolume, id: InodeId) -> (Vec<u8>, Vec<RangeState>) {
    let l = vol.layout(id).unwrap();
    let mut out = Vec::new();
    let r = vol.copy(&l, CopyPolicy::default(), &mut out).unwrap();
    let states = RangeState::ALL
        .into_iter()
        .filter(|&s| r.count(s) > 0)
        .collect();
    (out, states)
}

fn rich(opts: Options) -> (Image, BTreeMap<&'static str, Vec<u8>>) {
    let mut b = Builder::new(opts);
    let root = b.root();
    let mut want = BTreeMap::new();
    let docs = b.mkdir(root, "docs");
    let hola = b"hola, mundo\n".to_vec();
    b.file(docs, "hola.txt", Body::Inline(hola.clone()), false);
    want.insert("/docs/hola.txt", hola);
    let big = content(1, 300_000);
    let g = b.file(
        root,
        "grande.bin",
        Body::Segments(vec![Segment::Data(big.clone())]),
        false,
    );
    want.insert("/grande.bin", big);
    let text: Vec<u8> = b"linea de texto repetida\n".repeat(9000);
    b.file(
        root,
        "comprimido.txt",
        Body::Segments(vec![Segment::Zlib(text.clone())]),
        false,
    );
    want.insert("/comprimido.txt", text);
    let small: Vec<u8> = b"abcabcabc".repeat(100);
    b.file(
        root,
        "en linea zlib.txt",
        Body::InlineZlib(small.clone()),
        false,
    );
    want.insert("/en linea zlib.txt", small);
    let a = content(2, 5000);
    let c = content(3, 7000);
    let mut sparse = a.clone();
    sparse.resize(5000 + 20_000, 0);
    sparse.extend_from_slice(&c);
    b.file(
        root,
        "disperso.bin",
        Body::Segments(vec![
            Segment::Data(a),
            Segment::Hole(20_000),
            Segment::Data(c),
        ]),
        false,
    );
    want.insert("/disperso.bin", sparse);
    b.file(
        root,
        "reservado.bin",
        Body::Segments(vec![Segment::Prealloc(8192)]),
        false,
    );
    want.insert("/reservado.bin", vec![0u8; 8192]);
    let nocsum = content(4, 10_000);
    b.file(
        root,
        "sin checksum.bin",
        Body::Segments(vec![Segment::Data(nocsum.clone())]),
        true,
    );
    want.insert("/sin checksum.bin", nocsum);
    b.symlink(root, "enlace", "docs/hola.txt");
    b.hardlink(docs, "duro.bin", g);
    want.insert("/docs/duro.bin", content(1, 300_000));
    let many = b.mkdir(root, "muchos");
    for i in 0..150u64 {
        b.file(
            many,
            &format!("fichero número {i}.txt"),
            Body::Inline(format!("contenido {i}").into_bytes()),
            false,
        );
    }
    let sub = b.subvolume(root, "sub");
    let inner = content(5, 9000);
    b.file(
        sub,
        "dentro.bin",
        Body::Segments(vec![Segment::Data(inner.clone())]),
        false,
    );
    want.insert("/sub/dentro.bin", inner.clone());
    let nested = b.subvolume(sub, "anidado");
    b.file(nested, "n.txt", Body::Inline(b"n".to_vec()), false);
    want.insert("/sub/anidado/n.txt", b"n".to_vec());
    let snaps = b.mkdir(root, "instantáneas");
    b.snapshot(sub.tree, snaps, "sub-1", true);
    want.insert("/instantáneas/sub-1/dentro.bin", inner);
    b.set_default_subvolume(sub.tree);
    (b.finish(), want)
}

#[test]
fn reads_a_rich_volume_like_linux() {
    for opts in [
        Options::default(),
        Options {
            nodesize: 16384,
            no_holes: false,
            ..Options::default()
        },
        Options {
            csum: CsumType::XxHash64,
            metadata_dup: true,
            data_dup: true,
            ..Options::default()
        },
        Options {
            csum: CsumType::Sha256,
            ..Options::default()
        },
    ] {
        let (img, want) = rich(opts.clone());
        let vol = open(&img, OpenOptions::default()).unwrap();
        let info = vol.info();
        assert_eq!(info.superblock.label, "PRUEBA");
        assert_eq!(info.root_source, RootSource::Current);
        assert!(
            info.anomalies.is_empty(),
            "{:?}: {:?}",
            opts.csum,
            info.anomalies
        );
        assert_eq!(info.chunks.len(), 3);
        let entries = all(&vol);
        for (path, data) in &want {
            let e = entries.get(*path).unwrap_or_else(|| panic!("falta {path}"));
            let (got, states) = read_all(&vol, e.id().unwrap());
            same(&got, data, path);
            let expect: &[RangeState] = match *path {
                "/disperso.bin" => &[RangeState::Verified, RangeState::Sparse],
                "/reservado.bin" => &[RangeState::Sparse],
                "/sin checksum.bin" => &[RangeState::Data],
                _ => &[RangeState::Verified],
            };
            assert_eq!(states, expect, "{path}");
        }
        assert_eq!(
            entries.keys().filter(|p| p.starts_with("/muchos/")).count(),
            150
        );
        let link = &entries["/enlace"];
        assert_eq!(link.kind, FileType::Symlink);
        assert_eq!(
            vol.symlink_target(link.id().unwrap()).unwrap(),
            (b"docs/hola.txt".to_vec(), true)
        );
        assert_eq!(
            entries["/docs/duro.bin"].inode.as_ref().unwrap().item.nlink,
            2
        );
        // La instantánea no incluye el subvolumen anidado: directorio vacío, como en Linux.
        let ph = &entries["/instantáneas/sub-1/anidado"];
        assert!(ph.is_dir() && ph.id().is_none());
        assert!(ph.issues.contains(&EntryIssue::SubvolumeNotLinked));
        assert!(!entries.contains_key("/instantáneas/sub-1/anidado/n.txt"));
        let s = vol.subvolumes();
        assert!(s.outcome.complete);
        assert_eq!(s.default, Some(256));
        let paths: Vec<(u64, Option<String>, bool, Option<u64>)> = s
            .subvolumes
            .iter()
            .map(|v| (v.id, v.path.clone(), v.root.readonly(), v.snapshot_of))
            .collect();
        assert_eq!(
            paths,
            vec![
                (5, Some("/".into()), false, None),
                (256, Some("/sub".into()), false, None),
                (257, Some("/sub/anidado".into()), false, None),
                (258, Some("/instantáneas/sub-1".into()), true, Some(256)),
            ]
        );
        let r = vol
            .resolve(vol.top().unwrap(), "/sub/anidado/n.txt")
            .unwrap();
        assert_eq!(r.id.unwrap().tree, 257);
        assert!(matches!(
            vol.resolve(vol.top().unwrap(), "/docs/nada"),
            Err(BtrfsError::NotFound { .. })
        ));
        assert!(matches!(
            vol.resolve(vol.top().unwrap(), "/grande.bin/x"),
            Err(BtrfsError::NotADirectory { .. })
        ));
        let sr = vol.subvolume_root(256).unwrap();
        assert!(vol.resolve(sr, "dentro.bin").is_ok());
        let g = entries["/grande.bin"].id().unwrap();
        let l = vol.layout(g).unwrap();
        let c = vol.read(&l, 131_000, 2000, DEFAULT_FILL).unwrap();
        same(&c.data, &want["/grande.bin"][131_000..133_000], "parcial");
        assert!(vol.read(&l, 0, 64 << 20, DEFAULT_FILL).is_err());
        assert!(vol
            .read(&l, 400_000, 10, DEFAULT_FILL)
            .unwrap()
            .data
            .is_empty());
    }
}

/// Invierte un byte de una copia física (el checksum deja de cuadrar).
fn smash(img: &mut Image, physical: u64, at: usize) {
    img.bytes[physical as usize + at] ^= 0xFF;
}

#[test]
fn dup_metadata_and_data_survive_one_bad_copy() {
    let (mut img, want) = rich(Options {
        metadata_dup: true,
        data_dup: true,
        ..Options::default()
    });
    let leaves: Vec<u64> = img
        .nodes_of(objectid::FS_TREE)
        .iter()
        .map(|n| n.logical)
        .collect();
    for l in leaves {
        let p = img.physical(l)[0];
        smash(&mut img, p, 4000);
    }
    let (_, first, _) = img.data[0];
    let p = img.physical(first)[0];
    smash(&mut img, p, 10);
    let vol = open(&img, OpenOptions::default()).unwrap();
    let entries = all(&vol);
    let (got, states) = read_all(&vol, entries["/grande.bin"].id().unwrap());
    same(&got, &want["/grande.bin"], "grande");
    assert_eq!(states, vec![RangeState::Verified]);
    let vol = open(&img, OpenOptions::default()).unwrap();
    let l = vol.list_dir(vol.top().unwrap()).unwrap();
    assert!(l.outcome.complete);
    assert!(l
        .outcome
        .issues
        .iter()
        .any(|i| i.code() == "node_checksum_mismatch"));
}

#[test]
fn bad_checksums_strict_tolerant_and_policy() {
    let (mut img, want) = rich(Options::default());
    let (_, first, _) = img.data[0];
    let p = img.physical(first)[0];
    smash(&mut img, p, 10);
    let vol = open(&img, OpenOptions::default()).unwrap();
    let id = all(&vol)["/grande.bin"].id().unwrap();
    let l = vol.layout(id).unwrap();
    let mut out = Vec::new();
    let r = vol.copy(&l, CopyPolicy::default(), &mut out).unwrap();
    assert_eq!(r.count(RangeState::ChecksumMismatch), 4096);
    assert_eq!(&out[..4], &DEFAULT_FILL, "patrón por defecto");
    same(&out[4096..], &want["/grande.bin"][4096..], "resto");
    let mut out2 = Vec::new();
    vol.copy(
        &l,
        CopyPolicy {
            include_mismatched_bytes: true,
            ..CopyPolicy::default()
        },
        &mut out2,
    )
    .unwrap();
    assert_eq!(out2[10], want["/grande.bin"][10] ^ 0xFF);
    // Hoja del directorio raíz dañada (una sola copia): estricto la descarta, tolerante la usa.
    let mut img2 = rich(Options::default()).0;
    let leaf = img2
        .nodes_of(objectid::FS_TREE)
        .iter()
        .find(|n| n.level == 0)
        .map(|n| n.logical)
        .unwrap();
    let p = img2.physical(leaf)[0];
    smash(&mut img2, p, 1500);
    let strict = open(&img2, OpenOptions::default()).unwrap();
    let ls = strict.list_dir(strict.top().unwrap()).unwrap();
    assert!(!ls.outcome.complete);
    let tol = open(&img2, tolerant()).unwrap();
    let lt = tol.list_dir(tol.top().unwrap()).unwrap();
    assert!(lt.outcome.suspect);
    assert!(lt
        .entries
        .iter()
        .any(|e| e.issues.contains(&EntryIssue::Suspect)));
    let e = lt.entries.iter().find(|e| e.name == b"docs").unwrap();
    let hola = tol.resolve(e.id().unwrap(), "hola.txt").unwrap();
    let (got, _) = read_all(&tol, hola.id.unwrap());
    assert_eq!(got, want["/docs/hola.txt"]);
}

#[test]
fn unreadable_sectors_are_never_data() {
    let (img, want) = rich(Options::default());
    let (_, first, _) = img.data[0];
    let p = img.physical(first)[0];
    let bad_lba = p / 512 + 3;
    let d = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([bad_lba]);
    let vol = BtrfsVolume::open(Arc::new(d), OpenOptions::default()).unwrap();
    let id = all(&vol)["/grande.bin"].id().unwrap();
    let l = vol.layout(id).unwrap();
    let mut out = Vec::new();
    let r = vol.copy(&l, CopyPolicy::default(), &mut out).unwrap();
    assert_eq!(r.count(RangeState::Unreadable), 4096);
    assert_eq!(r.untrusted[0].lba, Some(bad_lba));
    assert!(out[..4096].chunks(4).all(|c| c == DEFAULT_FILL));
    same(&out[4096..], &want["/grande.bin"][4096..], "resto");
    // Un nodo ilegible: el recorrido lo informa y sigue.
    let leaf = img
        .nodes_of(objectid::FS_TREE)
        .iter()
        .find(|n| n.level == 0 && n.first_key.objectid > 256)
        .map(|n| n.logical)
        .unwrap();
    let lba = img.physical(leaf)[0] / 512;
    let d = FaultyDevice::new(MemDevice::new(img.bytes.clone(), 512).unwrap()).with_bad([lba]);
    let vol = BtrfsVolume::open(Arc::new(d), OpenOptions::default()).unwrap();
    let s = vol
        .walk(vol.top().unwrap(), "", &mut |_| true)
        .unwrap()
        .unwrap();
    assert!(s.entries > 0);
    assert!(s
        .problems
        .iter()
        .any(|p| p.issues.iter().any(|i| i.code() == "node_unreadable")));
}

#[test]
fn superblock_copies_strict_and_tolerant() {
    let (img, _) = rich(Options {
        mirror_super: true,
        ..Options::default()
    });
    let mut bad = img.clone();
    bad.bytes[0x10000 + 0x100] ^= 1;
    let vol = open(&bad, OpenOptions::default()).unwrap();
    assert_eq!(vol.info().super_used, 1);
    assert!(matches!(
        vol.info().anomalies[0],
        BtrfsAnomaly::SuperFallback { used: 1, .. }
    ));
    let (mut img2, _) = rich(Options::default());
    img2.bytes[0x10000 + 0x100] ^= 1;
    let e = open(&img2, OpenOptions::default()).unwrap_err();
    assert_eq!(e.code(), "not_btrfs");
    let vol = open(&img2, tolerant()).unwrap();
    assert!(vol
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "super_accepted_tolerant"));
    let e = BtrfsVolume::open(dev(vec![0u8; 1 << 20]), OpenOptions::default()).unwrap_err();
    assert_eq!(e.code(), "not_btrfs");
    let e = BtrfsVolume::open(dev(vec![0u8; 4096]), OpenOptions::default()).unwrap_err();
    assert!(e.to_string().contains("fuera del origen"));
}

fn resign_super(img: &mut Image) {
    let s = &mut img.bytes[0x10000..0x10000 + 4096];
    let c = crate::csum::compute(CsumType::Crc32c, &s[0x20..]).unwrap();
    s[..32].copy_from_slice(&c);
}

#[test]
fn unsupported_features_and_checksums() {
    let sb = 0x10000;
    let (mut img, _) = rich(Options::default());
    img.bytes[sb + 0xBC + 5] |= 0x80;
    resign_super(&mut img);
    assert_eq!(
        open(&img, OpenOptions::default()).unwrap_err().code(),
        "not_btrfs"
    );
    let vol = open(&img, tolerant()).unwrap();
    assert!(vol
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "unsupported_features"));
    // BLAKE2b: no se puede comprobar nada.
    let (mut img, _) = rich(Options::default());
    img.bytes[sb + 0xC4] = 3;
    assert_eq!(
        open(&img, OpenOptions::default()).unwrap_err().code(),
        "not_btrfs"
    );
    let vol = open(&img, tolerant()).unwrap();
    assert!(vol
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "checksum_unsupported"));
    // Extent LZO: tramo no soportado con patrón.
    let mut b = Builder::new(Options::default());
    let root = b.root();
    let m = b.file(
        root,
        "lzo.bin",
        Body::Segments(vec![Segment::Data(content(9, 8192))]),
        false,
    );
    let mut fe = vec![0u8; 53];
    fe[8..16].copy_from_slice(&8192u64.to_le_bytes());
    fe[16] = 2;
    fe[20] = 1;
    fe[21..29].copy_from_slice(&(64u64 << 20).to_le_bytes());
    fe[29..37].copy_from_slice(&4096u64.to_le_bytes());
    fe[45..53].copy_from_slice(&8192u64.to_le_bytes());
    b.raw_item(m.tree, Key::new(m.ino, 108, 0), fe);
    let img = b.finish();
    let vol = open(&img, OpenOptions::default()).unwrap();
    let (out, states) = read_all(
        &vol,
        InodeId {
            tree: 5,
            ino: m.ino,
        },
    );
    assert_eq!(states, vec![RangeState::Unsupported]);
    assert!(out.chunks(4).all(|c| c == DEFAULT_FILL));
}

#[test]
fn backup_roots_give_older_generations() {
    let mut b = Builder::new(Options::default());
    let root = b.root();
    let keep = content(11, 20_000);
    let gone = content(12, 9000);
    let nosum = content(13, 4096);
    b.file(
        root,
        "queda.bin",
        Body::Segments(vec![Segment::Data(keep)]),
        false,
    );
    b.file(
        root,
        "borrado.bin",
        Body::Segments(vec![Segment::Data(gone.clone())]),
        false,
    );
    b.file(
        root,
        "nocow.bin",
        Body::Segments(vec![Segment::Data(nosum)]),
        true,
    );
    b.commit();
    let old_gen = b.generation() - 1;
    b.unlink(root, "borrado.bin");
    b.file(root, "nuevo.txt", Body::Inline(b"nuevo".to_vec()), false);
    let img = b.finish();
    let vol = open(&img, OpenOptions::default()).unwrap();
    let now = all(&vol);
    assert!(!now.contains_key("/borrado.bin") && now.contains_key("/nuevo.txt"));
    assert_eq!(
        vol.superblock()
            .backup_roots
            .iter()
            .filter(|r| r.is_used())
            .count(),
        2
    );
    let old = open(
        &img,
        OpenOptions {
            root: RootChoice::Generation(old_gen),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert!(old.info().is_older_generation());
    assert!(old
        .info()
        .anomalies
        .iter()
        .any(|a| a.code() == "older_generation"));
    let then = all(&old);
    assert!(!then.contains_key("/nuevo.txt"));
    let (got, states) = read_all(&old, then["/borrado.bin"].id().unwrap());
    same(&got, &gone, "borrado");
    assert_eq!(states, vec![RangeState::Verified]);
    let (_, states) = read_all(&old, then["/nocow.bin"].id().unwrap());
    assert_eq!(states, vec![RangeState::PossiblyOverwritten]);
    assert_eq!(
        open(
            &img,
            OpenOptions {
                root: RootChoice::Generation(999),
                ..OpenOptions::default()
            }
        )
        .unwrap_err()
        .code(),
        "generation_not_found"
    );
    // Raíz actual dañada: Auto usa la de respaldo y lo informa; Current falla.
    let mut bad = img.clone();
    let rt = vol.root_tree().bytenr;
    let p = bad.physical(rt)[0];
    smash(&mut bad, p, 300);
    let fb = open(&bad, OpenOptions::default()).unwrap();
    assert_eq!(
        fb.info().root_source,
        RootSource::Backup {
            slot: 0,
            generation: old_gen
        }
    );
    assert!(all(&fb).contains_key("/borrado.bin"));
    assert_eq!(
        open(
            &bad,
            OpenOptions {
                root: RootChoice::Current,
                ..OpenOptions::default()
            }
        )
        .unwrap_err()
        .code(),
        "root_tree_unreadable"
    );
}

#[test]
fn fuzzed_volumes_never_panic() {
    let (img, _) = rich(Options::default());
    let meta: Vec<u64> = img
        .nodes
        .iter()
        .flat_map(|n| img.physical(n.logical))
        .collect();
    let mut s: u64 = 0xC0FFEE;
    let mut next = || {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        s >> 16
    };
    for round in 0..120 {
        let mut bytes = img.bytes.clone();
        for _ in 0..12 {
            let node = meta[next() as usize % meta.len()] as usize;
            let at = node + next() as usize % 4096;
            bytes[at] = next() as u8;
        }
        if round % 10 == 0 {
            let at = 0x10000 + next() as usize % 4096;
            bytes[at] = next() as u8;
        }
        for mode in [Mode::Strict, Mode::Tolerant] {
            let Ok(vol) = BtrfsVolume::open(
                dev(bytes.clone()),
                OpenOptions {
                    mode,
                    ..OpenOptions::default()
                },
            ) else {
                continue;
            };
            let _ = vol.subvolumes();
            let Ok(top) = vol.top() else { continue };
            let mut ids = Vec::new();
            let _ = vol.walk(top, "", &mut |it| {
                if let Some(id) = it.entry.id() {
                    ids.push(id);
                }
                ids.len() < 400
            });
            for id in ids.into_iter().take(60) {
                if let Some(l) = vol.layout(id).ok().filter(|l| l.size <= 1 << 20) {
                    let _ = vol.copy(&l, CopyPolicy::default(), &mut std::io::sink());
                }
            }
        }
    }
}

/// Volumen con un único fichero `/x.bin` y su inodo.
fn one_file(opts: Options, segs: Vec<Segment>, nodatasum: bool) -> (Image, InodeId) {
    let mut b = Builder::new(opts);
    let root = b.root();
    let m = b.file(root, "x.bin", Body::Segments(segs), nodatasum);
    (
        b.finish(),
        InodeId {
            tree: m.tree,
            ino: m.ino,
        },
    )
}

/// Copia entera: bytes escritos e informe.
fn copy_of(vol: &BtrfsVolume, id: InodeId) -> (Vec<u8>, crate::CopyReport) {
    let l = vol.layout(id).unwrap();
    let mut out = Vec::new();
    let r = vol.copy(&l, CopyPolicy::default(), &mut out).unwrap();
    (out, r)
}

fn extent_item(kind: u8, comp: u8, ram: u64, reg: [u64; 4]) -> Vec<u8> {
    let mut b = vec![0u8; 53];
    b[8..16].copy_from_slice(&ram.to_le_bytes());
    b[16] = comp;
    b[20] = kind;
    for (i, v) in reg.iter().enumerate() {
        b[21 + i * 8..29 + i * 8].copy_from_slice(&v.to_le_bytes());
    }
    b
}

#[test]
fn data_without_its_checksum_is_not_trustworthy() {
    let data = content(21, 40_000);
    let make = |nodatasum| {
        one_file(
            Options::default(),
            vec![Segment::Data(data.clone())],
            nodatasum,
        )
    };
    let rot = |img: &mut Image| {
        let p = img.physical(img.data[0].1)[0];
        smash(img, p, 5);
    };
    // Hoja de checksums dañada y datos alterados.
    let (mut img, id) = make(false);
    rot(&mut img);
    let leaf = img.nodes_of(objectid::CSUM_TREE)[0].logical;
    let p = img.physical(leaf)[0];
    smash(&mut img, p, 4000);
    for opts in [OpenOptions::default(), tolerant()] {
        let vol = open(&img, opts).unwrap();
        let (_, r) = copy_of(&vol, id);
        assert_eq!(r.untrusted_bytes(), 40_000);
    }
    // Falta el elemento de checksums de un fichero que debe tenerlos.
    let (mut img, id) = make(false);
    rot(&mut img);
    let first = img.data[0].1;
    img.patch_item(
        objectid::CSUM_TREE,
        Key::new(objectid::EXTENT_CSUM, key_type::EXTENT_CSUM, first),
        true,
        |k, _| k[8] -= 1,
    );
    let vol = open(&img, OpenOptions::default()).unwrap();
    assert_eq!(copy_of(&vol, id).1.untrusted_bytes(), 40_000);
    // Sin árbol de checksums: ningún fichero normal es fiable; uno nodatasum sí.
    for nodatasum in [false, true] {
        let (mut img, id) = make(nodatasum);
        img.patch_item(
            objectid::ROOT_TREE,
            Key::new(objectid::CSUM_TREE, key_type::ROOT_ITEM, 0),
            true,
            |k, _| k[8] += 1,
        );
        let vol = open(&img, OpenOptions::default()).unwrap();
        assert!(vol
            .info()
            .anomalies
            .contains(&BtrfsAnomaly::CsumTreeMissing));
        let (out, r) = copy_of(&vol, id);
        same(&out, &data, "los bytes se escriben");
        assert_eq!(r.untrusted_bytes(), if nodatasum { 0 } else { 40_000 });
    }
    // Lo mismo con un extent comprimido.
    let (mut img, id) = one_file(
        Options::default(),
        vec![Segment::Zlib(b"zeta ".repeat(4000))],
        false,
    );
    let leaf = img.nodes_of(objectid::CSUM_TREE)[0].logical;
    let p = img.physical(leaf)[0];
    smash(&mut img, p, 4000);
    let vol = open(&img, OpenOptions::default()).unwrap();
    assert_eq!(copy_of(&vol, id).1.untrusted_bytes(), 20_000);
}

#[test]
fn an_uninterpretable_extent_is_not_a_hole() {
    for bad in [
        extent_item(3, 0, 8192, [64 << 20, 8192, 0, 8192]),
        extent_item(1, 0, 8192, [64 << 20, 8192, 0, 8192])[..40].to_vec(),
        // Longitud cero: no cubre nada y dejaría un hueco falso.
        extent_item(1, 0, 8192, [64 << 20, 8192, 0, 0]),
        extent_item(2, 0, 8192, [64 << 20, 8192, 0, 0]),
    ] {
        let mut b = Builder::new(Options::default());
        let root = b.root();
        let m = b.file(
            root,
            "x.bin",
            Body::Segments(vec![Segment::Data(content(22, 8192))]),
            false,
        );
        b.raw_item(m.tree, Key::new(m.ino, key_type::EXTENT_DATA, 0), bad);
        let vol = open(&b.finish(), OpenOptions::default()).unwrap();
        let id = InodeId {
            tree: m.tree,
            ino: m.ino,
        };
        let l = vol.layout(id).unwrap();
        assert!(!l.complete && !l.implicit_holes);
        assert!(l.issues.iter().any(|i| i.code() == "bad_extent_item"));
        let (out, r) = copy_of(&vol, id);
        assert_eq!(r.untrusted_bytes(), 8192);
        assert!(out.chunks(4).all(|c| c == DEFAULT_FILL));
    }
    // Extent en línea más corto que lo que declara: lo que falta no es un hueco.
    let mut b = Builder::new(Options::default());
    let root = b.root();
    let m = b.file(root, "i.txt", Body::Inline(vec![b'a'; 100]), false);
    let mut short = vec![0u8; 21];
    short[8..16].copy_from_slice(&100u64.to_le_bytes());
    short.extend_from_slice(&[b'a'; 60]);
    b.raw_item(m.tree, Key::new(m.ino, key_type::EXTENT_DATA, 0), short);
    let vol = open(&b.finish(), OpenOptions::default()).unwrap();
    let id = InodeId {
        tree: m.tree,
        ino: m.ino,
    };
    assert_eq!(copy_of(&vol, id).1.untrusted_bytes(), 40);
}

#[test]
fn zeros_from_suspect_nodes_are_suspect() {
    let key = |id: InodeId, off| Key::new(id.ino, key_type::EXTENT_DATA, off);
    let make = || {
        one_file(
            Options::default(),
            vec![Segment::Data(content(23, 8192))],
            false,
        )
    };
    type Patch = fn(&mut [u8], &mut [u8]);
    let patches: [(&str, Patch); 3] = [
        ("tipo reservado", |_, d| d[20] = 2),
        ("disk_bytenr a cero", |_, d| d[21..29].fill(0)),
        ("clave desplazada", |k, _| {
            k[9..17].copy_from_slice(&8192u64.to_le_bytes())
        }),
    ];
    for (what, f) in patches {
        let (mut img, id) = make();
        img.patch_item(id.tree, key(id, 0), false, f);
        let vol = open(&img, tolerant()).unwrap();
        let (_, r) = copy_of(&vol, id);
        assert_eq!(r.untrusted_bytes(), 8192, "{what}");
        assert_eq!(r.count(RangeState::Suspect), 8192, "{what}");
    }
    // NODATASUM en un inodo sospechoso: no basta para dar los datos por buenos.
    let (mut img, id) = make();
    img.patch_item(
        id.tree,
        Key::new(id.ino, key_type::INODE_ITEM, 0),
        false,
        |_, d| d[64] = 1,
    );
    let vol = open(&img, tolerant()).unwrap();
    assert_eq!(copy_of(&vol, id).1.untrusted_bytes(), 8192);
}

#[test]
fn extents_near_the_address_limit_do_not_panic() {
    let top = 0xFFFF_FFFF_FFFF_F000u64;
    for (kind, item) in [
        (
            "normal",
            extent_item(1, 0, 1 << 20, [top, 1 << 20, 0, 1 << 20]),
        ),
        (
            "un sector",
            extent_item(1, 0, 1 << 20, [top, 4096, 0, 1 << 20]),
        ),
        (
            "zlib",
            extent_item(1, 1, 1 << 20, [top, 1 << 20, 0, 1 << 20]),
        ),
        (
            "último byte",
            extent_item(1, 0, 1 << 20, [u64::MAX, 1, 0, 1 << 20]),
        ),
    ] {
        let mut b = Builder::new(Options::default());
        let root = b.root();
        let m = b.file(
            root,
            "x.bin",
            Body::Segments(vec![Segment::Prealloc(1 << 20)]),
            false,
        );
        b.raw_item(m.tree, Key::new(m.ino, key_type::EXTENT_DATA, 0), item);
        let vol = open(&b.finish(), OpenOptions::default()).unwrap();
        let id = InodeId {
            tree: m.tree,
            ino: m.ino,
        };
        let (out, r) = copy_of(&vol, id);
        assert_eq!(out.len(), 1 << 20, "{kind}");
        assert_eq!(r.count(RangeState::Unmapped), 1 << 20, "{kind}");
    }
}

#[test]
fn a_stripe_near_the_address_limit_does_not_panic() {
    let (mut img, id) = one_file(
        Options {
            data_dup: true,
            ..Options::default()
        },
        vec![Segment::Data(content(24, 16_384))],
        false,
    );
    // La primera copia falla en el segundo sector y la segunda «está» al final del espacio.
    let first = img.data[0].1;
    let p = img.physical(first)[0];
    smash(&mut img, p, 4096 + 7);
    img.patch_item(
        objectid::CHUNK_TREE,
        Key::new(objectid::FIRST_CHUNK_TREE, key_type::CHUNK_ITEM, 64 << 20),
        true,
        |_, d| d[48 + 32 + 8..48 + 32 + 16].copy_from_slice(&(u64::MAX - 100).to_le_bytes()),
    );
    let vol = open(&img, OpenOptions::default()).unwrap();
    let (_, r) = copy_of(&vol, id);
    assert_eq!(r.count(RangeState::ChecksumMismatch), 4096);
    assert_eq!(r.count(RangeState::Verified), 12_288);
}

/// Cadena de `n` directorios anidados con nombres de 255 bytes.
fn deep_chain(n: usize) -> Image {
    let mut b = Builder::new(Options::default());
    let mut d = b.root();
    for _ in 0..n {
        d = b.mkdir(d, &"d".repeat(255));
    }
    b.file(d, "fondo.txt", Body::Inline(b"x".to_vec()), false);
    b.finish()
}

#[test]
fn deep_directory_chains_have_bounded_paths() {
    let vol = open(&deep_chain(200), OpenOptions::default()).unwrap();
    let mut longest = 0;
    let s = vol
        .walk(vol.top().unwrap(), "", &mut |it| {
            longest = longest.max(it.path.len());
            true
        })
        .unwrap()
        .unwrap();
    assert!(longest <= (32 << 10) + 1024, "ruta de {longest} bytes");
    assert_eq!(s.too_deep, 1);
    assert!(!s.is_reliable() && !s.messages().is_empty());
    // Límites del recorrido completo: entradas y suma de las rutas.
    for limits in [
        WalkLimits {
            entries: 10,
            ..WalkLimits::default()
        },
        WalkLimits {
            total_path_bytes: 10 * 11 / 2 * 256,
            ..WalkLimits::default()
        },
    ] {
        let mut n = 0;
        let s = vol
            .walk_limited(vol.top().unwrap(), "", limits, &mut |_| {
                n += 1;
                true
            })
            .unwrap()
            .unwrap();
        assert_eq!((n, s.entries, s.limited), (10, 10, true));
        assert!(!s.is_reliable());
    }
}

#[test]
fn an_incomplete_root_tree_is_an_anomaly() {
    // Bastantes subvolúmenes para que el árbol de raíces tenga varias hojas.
    let mut b = Builder::new(Options::default());
    let root = b.root();
    for i in 0..30 {
        b.subvolume(root, &format!("s{i}"));
    }
    let mut img = b.finish();
    let has = |img: &Image| {
        open(img, OpenOptions::default())
            .unwrap()
            .info()
            .anomalies
            .iter()
            .any(|a| a.code() == "root_tree_incomplete")
    };
    assert!(!has(&img));
    let last = img
        .nodes_of(objectid::ROOT_TREE)
        .iter()
        .filter(|n| n.level == 0)
        .map(|n| n.logical)
        .max()
        .unwrap();
    let p = img.physical(last)[0];
    smash(&mut img, p, 4000);
    assert!(has(&img));
}
