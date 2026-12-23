//! `ext-info`, `ext-ls` y `ext-extract` (#92) de extremo a extremo sobre volúmenes Ext sintéticos
//! (`mr_fs_ext::testvol`, generador escrito aparte del lector): salida, JSON, códigos de salida
//! (0 íntegro, 3 no íntegro o borrado, 2 uso, 1 error) y que el origen no cambia.

use std::path::{Path, PathBuf};
use std::process::Command;

use mr_fs_ext::testvol::{content, Builder, Options};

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
