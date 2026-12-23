//! `hfsplus-info`, `hfsplus-ls` y `hfsplus-extract` (#93) de extremo a extremo sobre un volumen
//! HFS+ sintético: salida, JSON, códigos (0 íntegro, 3 algo no íntegro o dañado, 2 uso, 1 error)
//! y que el origen no cambia.

use std::process::Command;

use mr_fs_hfsplus::testvol::{content, Builder, Geometry};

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

fn image(dir: &std::path::Path, deleted: bool) -> String {
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    let d = b.mkdir(r, "Fotos");
    b.file(d, "playa.jpg", &content(1, 20_000));
    b.file_with_rsrc(r, "nota.txt", b"hola", &content(2, 100));
    b.symlink(r, "atajo", "Fotos/playa.jpg");
    b.compressed(r, "z.txt", &b"zz".repeat(40_000), 4);
    if deleted {
        b.deleted_in_free_node(d, "borrada.jpg", &content(3, 5000));
    }
    let p = dir.join(if deleted { "borrados.img" } else { "vivos.img" });
    std::fs::write(&p, b.finish().bytes).unwrap();
    p.to_string_lossy().into_owned()
}

#[test]
fn info_and_ls() {
    let tmp = tempfile::tempdir().unwrap();
    let img = image(tmp.path(), true);
    let (c, out, err) = run(&["hfsplus-info", &img, "--deleted"]);
    assert_eq!(c, 0, "{err}");
    assert!(out.contains("HFS+ versión 4"), "{out}");
    assert!(out.contains("Borrados: 1 registros"), "{out}");
    let (c, out, _) = run(&["hfsplus-info", &img, "--json"]);
    assert_eq!(c, 0);
    assert!(out.contains("\"flavor\":\"hfsplus\""), "{out}");
    assert!(out.contains("\"alternate_header\":\"matches\""), "{out}");
    let (c, out, err) = run(&["hfsplus-ls", &img, "-r", "--deleted"]);
    assert_eq!(c, 0, "{err}");
    assert!(out.contains("/Fotos/playa.jpg"), "{out}");
    assert!(out.contains("BORRADO:free_node"), "{out}");
    assert!(out.contains("-> Fotos/playa.jpg"), "{out}");
    assert!(out.contains("decmpfs resource_zlib"), "{out}");
    assert!(out.contains("80000"), "tamaño descomprimido: {out}");
    let (c, out, _) = run(&["hfsplus-ls", &img, "/fotos", "--json"]);
    assert_eq!(c, 0);
    assert!(
        out.starts_with("{\"entries\":[{\"path\":\"/fotos/playa.jpg\""),
        "{out}"
    );
    // Errores de uso y de origen.
    assert_eq!(run(&["hfsplus-ls", &img, "--to", "x"]).0, 2);
    assert_eq!(run(&["hfsplus-info", &img, "--header", "otra"]).0, 2);
    assert_eq!(run(&["hfsplus-nada", &img]).0, 2);
    let (c, _, err) = run(&["hfsplus-ls", &img, "/no/existe"]);
    assert_eq!(c, 1);
    assert!(err.contains("not_found"), "{err}");
    let zeros = tmp.path().join("ceros.img");
    std::fs::write(&zeros, vec![0u8; 65536]).unwrap();
    let (c, _, err) = run(&["hfsplus-info", zeros.to_str().unwrap()]);
    assert_eq!(c, 1);
    assert!(err.contains("not_hfsplus"), "{err}");
    let (c, out, _) = run(&["help", "hfsplus"]);
    assert_eq!(c, 0);
    assert!(out.contains("hfsplus-extract"));
}

#[test]
fn extract_codes_and_source_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let img = image(tmp.path(), false);
    let before = std::fs::read(&img).unwrap();
    let to = tmp.path().join("out");
    let (c, out, err) = run(&["hfsplus-extract", &img, "--to", to.to_str().unwrap()]);
    assert_eq!(c, 0, "{out}{err}");
    assert_eq!(
        std::fs::read(to.join("Fotos").join("playa.jpg")).unwrap(),
        content(1, 20_000)
    );
    assert_eq!(
        std::fs::read(to.join("nota.txt.rsrc")).unwrap(),
        content(2, 100)
    );
    assert_eq!(
        std::fs::read(to.join("z.txt")).unwrap(),
        b"zz".repeat(40_000)
    );
    assert!(out.contains("ENLACE SIMBÓLICO no creado: /atajo -> Fotos/playa.jpg"));
    assert_eq!(std::fs::read(&img).unwrap(), before);
    // Con borrados: código 3.
    let img2 = image(tmp.path(), true);
    let to2 = tmp.path().join("out2");
    let (c, out, _) = run(&[
        "hfsplus-extract",
        &img2,
        "--to",
        to2.to_str().unwrap(),
        "--deleted",
        "--no-rsrc",
    ]);
    assert_eq!(c, 3, "{out}");
    assert_eq!(
        std::fs::read(to2.join("Fotos").join("borrada.jpg")).unwrap(),
        content(3, 5000)
    );
    assert!(!to2.join("nota.txt.rsrc").exists());
    // Nunca dentro del origen.
    let inside = format!("{img}/x");
    assert_eq!(run(&["hfsplus-extract", &img, "--to", &inside]).0, 1);
    assert_eq!(run(&["hfsplus-extract", &img, "--to", "y", "--json"]).0, 2);
}
