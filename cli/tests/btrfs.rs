//! `btrfs-info`, `btrfs-subvols`, `btrfs-ls` y `btrfs-extract` (#95) de extremo a extremo sobre
//! volúmenes Btrfs sintéticos (`mr_fs_btrfs::testvol`, generador escrito aparte del lector):
//! salida, JSON, códigos de salida (0 fiable, 3 no fiable, 2 uso, 1 error) y que el origen no
//! cambia.

use std::path::{Path, PathBuf};
use std::process::Command;

use mr_fs_btrfs::testvol::{content, Body, Builder, Options, Segment};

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
