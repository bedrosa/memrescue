//! `ext-info`, `ext-ls` y `ext-extract` (#92) de extremo a extremo sobre volúmenes Ext sintéticos
//! (`mr_fs_ext::testvol`, generador escrito aparte del lector): salida, JSON, códigos de salida
//! (0 íntegro, 3 no íntegro o borrado, 2 uso, 1 error) y que el origen no cambia.

use std::path::{Path, PathBuf};
use std::process::Command;

use mr_fs_ext::testvol::{content, inode_offset, put32, Builder, Options};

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

fn image(dir: &Path, o: Options) -> (PathBuf, usize) {
    let mut b = Builder::new(o);
    let bs = b.block_size();
    let root = b.root();
    b.file(root, "Léeme primero.txt", &content(1, 3000));
    let d = b.mkdir(root, "Fotos");
    b.file(d, "a.jpg", &content(2, bs * 2));
    b.file(d, "borrada.jpg", &content(3, bs * 3));
    b.symlink(root, "enlace", "Fotos/a.jpg");
    b.file(root, "huerfano.bin", &content(4, bs));
    b.delete(d, "borrada.jpg", false);
    b.delete(root, "huerfano.bin", false);
    b.drop_deleted_entry(root, "huerfano.bin");
    let p = dir.join("ext.img");
    std::fs::write(&p, b.finish()).unwrap();
    (p, bs)
}

#[test]
fn info_ls_and_extract_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    for (i, o) in [Options::ext2(), Options::ext4()].into_iter().enumerate() {
        let sub = tmp.path().join(i.to_string());
        std::fs::create_dir(&sub).unwrap();
        let (img, bs) = image(&sub, o);
        let before = std::fs::read(&img).unwrap();
        let img_s = img.to_str().unwrap();
        let kind = ["ext2", "ext4"][i];

        let (code, out, err) = run(&["ext-info", img_s, "--json"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains(&format!("\"kind\":\"{kind}\"")), "{out}");
        assert!(out.contains("\"superblock_source\":\"primary\""), "{out}");
        assert!(out.contains("\"groups_unusable\":0"), "{out}");
        let (code, out, _) = run(&["ext-info", img_s]);
        assert_eq!(code, 0);
        assert!(out.starts_with(kind), "{out}");

        // Listado: vivos por defecto, borrados con --deleted.
        let (code, out, _) = run(&["ext-ls", img_s, "-r"]);
        assert_eq!(code, 0);
        assert!(out.contains("/Léeme primero.txt"), "{out}");
        assert!(out.contains("/Fotos/a.jpg"));
        assert!(!out.contains("borrada.jpg"));
        let (code, out, _) = run(&["ext-ls", img_s, "/Fotos", "--deleted"]);
        assert_eq!(code, 0);
        assert!(out.contains("BORRADO"), "{out}");
        assert!(out.contains("/Fotos/borrada.jpg"), "{out}");
        let (code, out, _) = run(&["ext-ls", img_s, "-r", "--deleted", "--json"]);
        assert_eq!(code, 0);
        assert!(out.starts_with("{\"entries\":["), "{out}");
        assert!(out.contains("\"status\":\"deleted\""), "{out}");
        assert!(out.contains("\"type\":\"symlink\""), "{out}");
        let (code, out, _) = run(&["ext-ls", img_s, "--orphans", "--json"]);
        assert_eq!(code, 0);
        assert!(out.contains("\"inodes\":[{"), "{out}");

        // Extracción: vivos, borrados y huérfanos.
        let to = sub.join("salida");
        let to_s = to.to_str().unwrap();
        let (code, _, err) = run(&["ext-extract", img_s, "--to", to_s]);
        assert_eq!(code, 0, "{err}");
        assert!(std::fs::read(to.join("Fotos").join("a.jpg")).unwrap() == content(2, bs * 2));
        assert!(std::fs::read(to.join("Léeme primero.txt")).unwrap() == content(1, 3000));
        assert!(!to.join("enlace").exists());
        let to2 = sub.join("salida2");
        let (code, out, err) = run(&[
            "ext-extract",
            img_s,
            "--to",
            to2.to_str().unwrap(),
            "--deleted",
            "--orphans",
        ]);
        assert_eq!(code, 3, "{out}\n{err}");
        assert!(out.contains("borrado"), "{out}");
        let rec = to2.join("Fotos").join("borrada.jpg");
        if kind == "ext2" {
            // Ext2 conserva el mapa de bloques del borrado.
            assert!(std::fs::read(&rec).unwrap() == content(3, bs * 3));
        }
        assert!(to2.join("[Inodos borrados sin nombre]").is_dir(), "{err}");

        // Uso incorrecto.
        let (code, _, _) = run(&["ext-info", img_s, "--deleted"]);
        assert_eq!(code, 2);
        let (code, _, _) = run(&["ext-extract", img_s]);
        assert_eq!(code, 2);
        let (code, _, _) = run(&["ext-ls", img_s, "--to", to_s]);
        assert_eq!(code, 2);

        assert!(std::fs::read(&img).unwrap() == before, "el origen cambió");
    }
}

#[test]
fn not_ext_and_help() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("cero.img");
    std::fs::write(&p, vec![0u8; 1 << 20]).unwrap();
    let (code, _, err) = run(&["ext-info", p.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(err.contains("[not_ext]"), "{err}");
    let (code, out, _) = run(&["help", "ext"]);
    assert_eq!(code, 0);
    assert!(out.contains("ext-extract"));
}

fn small_groups() -> Options {
    Options {
        inodes_per_group: 16,
        ..Options::ext2()
    }
}

/// Deja inutilizable el descriptor del grupo 1 (tabla de inodos en el bloque 0).
fn break_group_1(img: &mut [u8]) {
    put32(img, 2048 + 32 + 8, 0);
}

/// Escribe la imagen, extrae con `extra` y devuelve código, errores y carpeta.
fn extract(dir: &Path, img: &[u8], extra: &[&str]) -> (i32, String, PathBuf) {
    let p = dir.join("v.img");
    std::fs::write(&p, img).unwrap();
    let to = dir.join("salida");
    let mut args = vec![
        "ext-extract",
        p.to_str().unwrap(),
        "--to",
        to.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    let (code, out, err) = run(&args);
    (code, out + &err, to)
}

/// Ficheros y directorios vivos cuyo inodo no se puede leer: código 3 y nada con su nombre.
#[test]
fn live_entries_with_unavailable_inodes_exit_3() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(small_groups());
    let root = b.root();
    for k in 0..7 {
        b.file(root, &format!("f{k}"), &content(k, 1000));
    }
    let mut img = b.finish();
    break_group_1(&mut img);
    let (code, out, to) = extract(tmp.path(), &img, &[]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("NO LEÍDO: /f6"), "{out}");
    assert!(to.join("f5").exists() && !to.join("f6").exists());
    let v = tmp.path().join("v.img");
    let (code, out, _) = run(&["ext-ls", v.to_str().unwrap()]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("unavailable"), "{out}");
    let (code, out, _) = run(&["ext-ls", v.to_str().unwrap(), "--json"]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("\"incomplete\":true"), "{out}");

    // Lo mismo con un directorio: se pierde todo su contenido.
    let sub = tmp.path().join("dir");
    std::fs::create_dir(&sub).unwrap();
    let mut b = Builder::new(small_groups());
    let root = b.root();
    for k in 0..6 {
        b.file(root, &format!("f{k}"), &content(k, 1000));
    }
    let d = b.mkdir(root, "d");
    b.file(d, "dentro", &content(9, 10));
    let mut img = b.finish();
    break_group_1(&mut img);
    let (code, out, _) = extract(&sub, &img, &[]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("NO LEÍDO: /d"), "{out}");
    let (code, out, _) = extract(&sub, &img, &["/d"]);
    assert_eq!(code, 3, "{out}");
}

/// Entrada viva con el inodo a cero: no es un «fichero especial» omitido sin más.
#[test]
fn live_entry_with_a_zeroed_inode_exits_3() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Options::ext2());
    let root = b.root();
    let ino = b.file(root, "f", &content(1, 1000));
    let mut img = b.finish();
    let at = inode_offset(&img, ino);
    img[at..at + 128].fill(0);
    let (code, out, to) = extract(tmp.path(), &img, &[]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("NO LEÍDO: /f"), "{out}");
    assert!(!to.join("f").exists());
}

/// Bloque de directorio sin mapa: faltan entradas y tanto `ext-extract` como `ext-ls` lo dicen.
#[test]
fn unmapped_directory_blocks_exit_3() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Options::ext2());
    let root = b.root();
    let d = b.mkdir(root, "d");
    b.file(d, "dentro", &content(1, 1000));
    let mut img = b.finish();
    let at = inode_offset(&img, d);
    put32(&mut img, at + 0x28, 0xFFFF_FFF0);
    let (code, out, _) = extract(tmp.path(), &img, &[]);
    assert_eq!(code, 3, "{out}");
    let v = tmp.path().join("v.img");
    let (code, out, _) = run(&["ext-ls", v.to_str().unwrap(), "-r"]);
    assert_eq!(code, 3, "{out}");
}

/// Árbol más profundo que el límite: la extracción y el listado parciales no parecen completos.
#[test]
fn truncated_walks_exit_3() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Options {
        inodes_per_group: 512,
        ..Options::ext2()
    });
    let mut d = b.root();
    for _ in 0..260 {
        d = b.mkdir(d, "d");
    }
    let img = b.finish();
    let (code, out, _) = extract(tmp.path(), &img, &[]);
    assert_eq!(code, 3, "{out}");
    let v = tmp.path().join("v.img");
    let (code, _, err) = run(&["ext-ls", v.to_str().unwrap(), "-r"]);
    assert_eq!(code, 3, "{err}");
}

/// Búsqueda de huérfanos con un grupo inutilizable: puede faltar alguno.
#[test]
fn incomplete_orphan_scan_exits_3() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(small_groups());
    let root = b.root();
    b.file(root, "f", &content(1, 1000));
    let mut img = b.finish();
    break_group_1(&mut img);
    let (code, out, _) = extract(tmp.path(), &img, &[]);
    assert_eq!(code, 0, "{out}");
    let (code, out, _) = extract(tmp.path(), &img, &["--orphans"]);
    assert_eq!(code, 3, "{out}");
}

/// Suma incorrecta de un nodo de extents o del inodo: los bytes se copian, pero con código 3.
#[test]
fn wrong_checksums_exit_3() {
    for leaf in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = Builder::new(Options::ext4());
        let root = b.root();
        let ino = b.fragmented_file(root, "f", &content(7, 13 * 4096));
        let mut img = b.finish();
        let at = inode_offset(&img, ino);
        if leaf {
            let l = u32::from_le_bytes(img[at + 0x38..at + 0x3C].try_into().unwrap());
            img[l as usize * 4096 + 12 + 12 + 8] ^= 1;
        } else {
            img[at + 0x10] ^= 1;
        }
        let (code, out, to) = extract(tmp.path(), &img, &[]);
        assert_eq!(code, 3, "{out}");
        assert!(out.contains("1 no íntegros"), "{out}");
        assert_eq!(std::fs::metadata(to.join("f")).unwrap().len(), 13 * 4096);
        if !leaf {
            let v = tmp.path().join("v.img");
            let (code, out, _) = run(&["ext-ls", v.to_str().unwrap(), "--json"]);
            assert_eq!(code, 3, "{out}");
            assert!(out.contains("\"inode_checksum_ok\":false"), "{out}");
        }
    }
}
