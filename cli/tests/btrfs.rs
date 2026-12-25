//! `btrfs-info`, `btrfs-subvols`, `btrfs-ls` y `btrfs-extract` (#95) de extremo a extremo sobre
//! volúmenes Btrfs sintéticos (`mr_fs_btrfs::testvol`, generador escrito aparte del lector):
//! salida, JSON, códigos de salida (0 fiable, 3 no fiable, 2 uso, 1 error) y que el origen no
//! cambia.

use std::path::{Path, PathBuf};
use std::process::Command;

use mr_fs_btrfs::node::{key_type, objectid};
use mr_fs_btrfs::testvol::{content, Body, Builder, Image, Options, Segment};
use mr_fs_btrfs::Key;

fn run(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_memrescue-cli"))
        .args(args)
        .output()
        .unwrap();
    (
        o.status.code().unwrap(),
        String::from_utf8(o.stdout).unwrap(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn image(dir: &Path) -> (PathBuf, u64) {
    let mut b = Builder::new(Options::default());
    let root = b.root();
    b.file(root, "Léeme.txt", Body::Inline(b"hola".to_vec()), false);
    b.file(
        root,
        "datos.bin",
        Body::Segments(vec![Segment::Data(content(1, 40_000))]),
        false,
    );
    b.symlink(root, "enlace", "Léeme.txt");
    let sub = b.subvolume(root, "sub");
    b.file(
        sub,
        "z.txt",
        Body::Segments(vec![Segment::Zlib(b"zeta ".repeat(4000))]),
        false,
    );
    let snaps = b.mkdir(root, "snaps");
    b.snapshot(sub.tree, snaps, "sub-ro", true);
    b.commit();
    let first = b.generation() - 1;
    b.unlink(root, "datos.bin");
    let p = dir.join("btrfs.img");
    std::fs::write(&p, b.finish().bytes).unwrap();
    (p, first)
}

#[test]
fn info_subvols_ls_and_extract_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let (img, first) = image(tmp.path());
    let before = std::fs::read(&img).unwrap();
    let img_s = img.to_str().unwrap();
    let (code, out, err) = run(&["btrfs-info", img_s, "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"label\":\"PRUEBA\""), "{out}");
    assert!(out.contains("\"confidence\":\"valid\""));
    assert!(out.contains(&format!("\"generation\":{first},")));
    let (code, out, _) = run(&["btrfs-info", img_s]);
    assert_eq!(code, 0);
    assert!(out.contains("Raíz de respaldo"), "{out}");
    let (code, out, _) = run(&["btrfs-subvols", img_s]);
    assert_eq!(code, 0);
    assert!(
        out.contains("/snaps/sub-ro [solo lectura, instantánea de 256]"),
        "{out}"
    );
    let (code, out, _) = run(&["btrfs-subvols", img_s, "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"path\":\"/sub\""));
    let (code, out, _) = run(&["btrfs-ls", img_s, "-r"]);
    assert_eq!(code, 0);
    assert!(out.contains("/sub/z.txt"));
    assert!(out.contains("/snaps/sub-ro/z.txt"));
    assert!(!out.contains("datos.bin"));
    let (code, out, _) = run(&["btrfs-ls", img_s, "/", "--subvol", "256", "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"path\":\"/z.txt\""), "{out}");
    // Generación anterior: el fichero borrado vuelve, verificado por su checksum.
    let g = first.to_string();
    let (code, out, _) = run(&["btrfs-ls", img_s, "--generation", &g]);
    assert_eq!(code, 0);
    assert!(out.contains("/datos.bin"));
    let to = tmp.path().join("antes");
    let (code, out, err) = run(&[
        "btrfs-extract",
        img_s,
        "--to",
        to.to_str().unwrap(),
        "/datos.bin",
        "--generation",
        &g,
    ]);
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(
        std::fs::read(to.join("datos.bin")).unwrap(),
        content(1, 40_000)
    );
    // Extracción completa: el enlace simbólico se omite.
    let to = tmp.path().join("salida");
    let (code, out, err) = run(&["btrfs-extract", img_s, "--to", to.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(err.contains("OMITIDO (symlink): /enlace"));
    assert_eq!(std::fs::read(to.join("Léeme.txt")).unwrap(), b"hola");
    assert_eq!(
        std::fs::read(to.join("snaps").join("sub-ro").join("z.txt")).unwrap(),
        b"zeta ".repeat(4000)
    );
    // Errores de uso y de apertura.
    assert_eq!(run(&["btrfs-info", img_s, "-r"]).0, 2);
    assert_eq!(run(&["btrfs-extract", img_s]).0, 2);
    assert_eq!(run(&["btrfs-info", img_s, "--generation", "x"]).0, 2);
    let (code, _, err) = run(&["btrfs-info", img_s, "--generation", "999"]);
    assert_eq!(code, 1);
    assert!(err.contains("generation_not_found"));
    let (code, _, err) = run(&["btrfs-ls", img_s, "/nada"]);
    assert_eq!(code, 1);
    assert!(err.contains("not_found"));
    let (code, out, _) = run(&["help", "btrfs"]);
    assert_eq!(code, 0);
    assert!(out.contains("--metadata-tolerant"));
    assert_eq!(std::fs::read(&img).unwrap(), before, "el origen no cambia");
}

#[test]
fn damaged_data_gives_exit_code_3() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Options::default());
    let root = b.root();
    b.file(
        root,
        "x.bin",
        Body::Segments(vec![Segment::Data(content(3, 8192))]),
        false,
    );
    let mut img = b.finish();
    let (_, l, _) = img.data[0];
    let p = img.physical(l)[0] as usize;
    img.bytes[p + 5] ^= 0xFF;
    let path = tmp.path().join("x.img");
    std::fs::write(&path, &img.bytes).unwrap();
    let to = tmp.path().join("o");
    let (code, _, err) = run(&[
        "btrfs-extract",
        path.to_str().unwrap(),
        "--to",
        to.to_str().unwrap(),
    ]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("CHECKSUM ERRÓNEO"), "{err}");
    let got = std::fs::read(to.join("x.bin")).unwrap();
    assert_eq!(&got[..4], b"BAD!");
}

/// Volumen con `/x.bin` (8 KiB); devuelve también su inodo.
fn small() -> (Builder, u64) {
    let mut b = Builder::new(Options::default());
    let root = b.root();
    let m = b.file(
        root,
        "x.bin",
        Body::Segments(vec![Segment::Data(content(3, 8192))]),
        false,
    );
    (b, m.ino)
}

fn save(dir: &Path, name: &str, img: &Image) -> String {
    let p = dir.join(name);
    std::fs::write(&p, &img.bytes).unwrap();
    p.to_str().unwrap().to_string()
}

/// Extrae todo a una carpeta nueva.
fn extract(dir: &Path, img: &str, extra: &[&str]) -> (i32, String, String) {
    let to = tempfile::tempdir_in(dir).unwrap().keep();
    let mut a = vec!["btrfs-extract", img, "--to", to.to_str().unwrap()];
    a.extend_from_slice(extra);
    run(&a)
}

#[test]
fn volume_anomalies_reach_every_command() {
    let tmp = tempfile::tempdir().unwrap();
    let mut img = small().0.finish();
    img.patch_item(
        objectid::ROOT_TREE,
        Key::new(objectid::CSUM_TREE, key_type::ROOT_ITEM, 0),
        true,
        |k, _| k[8] += 1,
    );
    let p = save(tmp.path(), "a.img", &img);
    let (code, _, err) = extract(tmp.path(), &p, &[]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("csum_tree_missing"), "{err}");
    assert!(err.contains("NO VERIFICADO"), "{err}");
    let (code, out, err) = run(&["btrfs-ls", &p]);
    assert_eq!(code, 3, "{err}");
    assert!(out.contains("/x.bin"));
    assert!(err.contains("csum_tree_missing"), "{err}");
    for cmd in ["btrfs-ls", "btrfs-subvols"] {
        let (code, out, _) = run(&[cmd, &p, "--json"]);
        assert_eq!(code, 3, "{out}");
        assert!(out.contains("\"code\":\"csum_tree_missing\""), "{out}");
        assert!(out.contains("\"confidence\":\"suspicious\""), "{out}");
    }
}

#[test]
fn a_bad_extent_item_is_reported_by_the_extraction() {
    let tmp = tempfile::tempdir().unwrap();
    let (b, ino) = small();
    let mut img = b.finish();
    img.patch_item(
        objectid::FS_TREE,
        Key::new(ino, key_type::EXTENT_DATA, 0),
        true,
        |_, d| d[20] = 3,
    );
    let p = save(tmp.path(), "b.img", &img);
    let (code, _, err) = extract(tmp.path(), &p, &[]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("bad_extent_item"), "{err}");
}

#[test]
fn suspect_metadata_is_reported_by_the_extraction_and_the_listing() {
    let tmp = tempfile::tempdir().unwrap();
    let (b, ino) = small();
    let mut img = b.finish();
    img.patch_item(
        objectid::FS_TREE,
        Key::new(ino, key_type::EXTENT_DATA, 0),
        false,
        |_, d| d[20] = 2,
    );
    let p = save(tmp.path(), "c.img", &img);
    let (code, _, err) = extract(tmp.path(), &p, &["--metadata-tolerant"]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("extents_suspect"), "{err}");
    // El directorio también sale de la hoja sospechosa.
    for args in [
        vec!["btrfs-ls", &p, "--metadata-tolerant", "--json"],
        vec!["btrfs-ls", &p, "-r", "--metadata-tolerant", "--json"],
    ] {
        let (code, out, _) = run(&args);
        assert_eq!(code, 3, "{out}");
        assert!(out.contains("\"complete\":false"), "{out}");
    }
}

#[test]
fn malformed_directory_items_make_the_listing_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let mut img = small().0.finish();
    // `name_len` de la única entrada, tanto en DIR_INDEX como en DIR_ITEM (hash del nombre).
    let hash = {
        let mut c: u32 = !1;
        for b in b"x.bin" {
            c ^= u32::from(*b);
            for _ in 0..8 {
                c = (c >> 1) ^ (0x82F6_3B78 & (0u32.wrapping_sub(c & 1)));
            }
        }
        u64::from(c)
    };
    for k in [
        Key::new(256, key_type::DIR_INDEX, 2),
        Key::new(256, key_type::DIR_ITEM, hash),
    ] {
        img.patch_item(objectid::FS_TREE, k, true, |_, d| d[27] = 200);
    }
    let p = save(tmp.path(), "d.img", &img);
    for args in [
        vec!["btrfs-ls", &p, "--json"],
        vec!["btrfs-ls", &p, "-r", "--json"],
    ] {
        let (code, out, _) = run(&args);
        assert_eq!(code, 3, "{out}");
        assert!(out.contains("\"complete\":false"), "{out}");
        assert!(out.contains("no interpretables"), "{out}");
    }
    assert_eq!(extract(tmp.path(), &p, &[]).0, 3);
}

#[test]
fn repeated_directories_are_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut b, _) = small();
    let root = b.root();
    let d = b.mkdir(root, "d");
    // Entrada de `d` que vuelve al directorio raíz (ciclo).
    let mut e = Key::new(256, key_type::INODE_ITEM, 0).to_bytes().to_vec();
    e.extend_from_slice(&1u64.to_le_bytes());
    e.extend_from_slice(&[0, 0, 5, 0, 2]);
    e.extend_from_slice(b"ciclo");
    b.raw_item(d.tree, Key::new(d.ino, key_type::DIR_INDEX, 2), e);
    let p = save(tmp.path(), "e.img", &b.finish());
    let (code, _, err) = extract(tmp.path(), &p, &[]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("repetidos"), "{err}");
    let (code, out, _) = run(&["btrfs-ls", &p, "-r", "--json"]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("\"complete\":false"), "{out}");
}

#[test]
fn unreadable_subvolumes_are_not_empty_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut b, _) = small();
    let root = b.root();
    let sub = b.subvolume(root, "sub");
    b.file(sub, "z.txt", Body::Inline(b"z".to_vec()), false);
    let mut img = b.finish();
    // Sin su ROOT_ITEM (la clave cambia de tipo) el subvolumen no se puede leer.
    img.patch_item(
        objectid::ROOT_TREE,
        Key::new(sub.tree, key_type::ROOT_ITEM, 0),
        true,
        |k, _| k[8] += 1,
    );
    let p = save(tmp.path(), "f.img", &img);
    let (code, _, err) = extract(tmp.path(), &p, &[]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("subvolume_unreadable"), "{err}");
    let (code, out, _) = run(&["btrfs-ls", &p, "--json"]);
    assert_eq!(code, 3, "{out}");
}
