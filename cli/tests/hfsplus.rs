//! `hfsplus-info`, `hfsplus-ls` y `hfsplus-extract` (#93) de extremo a extremo sobre un volumen
//! HFS+ sintético: salida, JSON, códigos (0 íntegro, 3 algo no íntegro o dañado, 2 uso, 1 error)
//! y que el origen no cambia.

use std::path::PathBuf;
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

/// Extrae `img` entera y devuelve código, salida, errores y carpeta de destino.
fn extract_all(dir: &std::path::Path, name: &str, bytes: &[u8]) -> (i32, String, String, PathBuf) {
    let img = dir.join(format!("{name}.img"));
    std::fs::write(&img, bytes).unwrap();
    let to = dir.join(name);
    let (c, out, err) = run(&[
        "hfsplus-extract",
        img.to_str().unwrap(),
        "--to",
        to.to_str().unwrap(),
    ]);
    (c, out, err, to)
}

/// Un comprimido cuyo atributo no se puede leer no se da por extraído y su fork de recursos (los
/// datos comprimidos) se guarda tal cual.
#[test]
fn compressed_without_readable_attribute_is_a_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    b.compressed(r, "z.txt", &b"zz".repeat(40_000), 4);
    let img = b.finish();
    let leaf = img.attributes_node(img.attributes_leaves[0]);
    let header = img.attributes_node(0);
    // Hoja dañada, cabecera del árbol dañada, atributo ausente y cabecera decmpfs no válida.
    let magic = leaf.start
        + img.bytes[leaf.clone()]
            .windows(4)
            .position(|w| w == b"fpmc")
            .unwrap();
    for (name, at) in [
        ("hoja", leaf.start + 8),
        ("arbol", header.start + 8),
        ("ausente", leaf.start + 14 + 7),
        ("cabecera", magic),
    ] {
        let mut bytes = img.bytes.clone();
        bytes[at] ^= 0x46;
        let (c, out, err, to) = extract_all(tmp.path(), name, &bytes);
        assert_eq!(c, 1, "{name}: {out}{err}");
        assert!(err.contains("NO ESCRITO: /z.txt"), "{name}: {err}");
        assert!(!to.join("z.txt").exists(), "{name}");
        assert!(
            std::fs::metadata(to.join("z.txt.rsrc")).unwrap().len() > 0x100,
            "{name}"
        );
    }
}

/// Los datos comprimidos con un método no admitido no se pierden: van a `nombre.rsrc`.
#[test]
fn undecodable_compressed_file_keeps_its_raw_resource_fork() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    b.compressed(r, "z.txt", &b"zz".repeat(40_000), 4);
    let mut img = b.finish();
    let leaf = img.attributes_node(img.attributes_leaves[0]);
    let magic = img.bytes[leaf.clone()]
        .windows(4)
        .position(|w| w == b"fpmc")
        .unwrap();
    img.bytes[leaf.start + magic + 4] = 8;
    let (c, out, err, to) = extract_all(tmp.path(), "lzvn", &img.bytes);
    assert_eq!(c, 3, "{out}{err}");
    assert!(to.join("z.txt.rsrc").exists(), "{out}{err}");
}

#[test]
fn unresolved_hard_links_are_failures() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    let t = b.file(r, "original.bin", &content(3, 9000));
    b.hard_link(r, "enlace.bin", t);
    let d = b.mkdir(r, "carpeta");
    b.file(d, "dentro.txt", b"hola");
    b.dir_link(r, "atajo", d);
    let mut img = b.finish();
    // Sano: la carpeta con dos nombres se extrae una vez y se avisa de la otra.
    let (c, out, err, to) = extract_all(tmp.path(), "sano", &img.bytes);
    assert_eq!(c, 0, "{out}{err}");
    assert_eq!(
        std::fs::read(to.join("enlace.bin")).unwrap(),
        content(3, 9000)
    );
    assert!(
        err.contains("AVISO: /carpeta: misma carpeta que /atajo"),
        "{err}"
    );
    img.rename_everywhere("iNode", "jNode");
    img.rename_everywhere("dir_", "dis_");
    let (c, out, err, to) = extract_all(tmp.path(), "roto", &img.bytes);
    assert_eq!(c, 1, "{out}{err}");
    for n in ["original.bin", "enlace.bin", "carpeta", "atajo"] {
        assert!(err.contains(&format!("NO ESCRITO: /{n}")), "{n}: {err}");
        assert!(!to.join(n).exists(), "{n}");
    }
    let img = tmp.path().join("roto.img");
    let (c, out, _) = run(&["hfsplus-ls", img.to_str().unwrap(), "/enlace.bin"]);
    assert_eq!(c, 3, "{out}");
    assert!(out.contains("hard_link_unresolved"), "{out}");
}

/// Con una hoja del catálogo dañada faltan ficheros: el código no puede ser 0.
#[test]
fn damaged_catalog_leaf_changes_the_exit_code() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    let d = b.mkdir(r, "Fotos");
    for i in 0..30 {
        b.file(d, &format!("f{i:02}.jpg"), &content(i, 300));
    }
    let mut img = b.finish();
    let (leaf, _) = img.catalog_record(d, "f20.jpg");
    let at = img.catalog_node(leaf).start + 8;
    img.bytes[at] = 5;
    let (c, out, err, to) = extract_all(tmp.path(), "hoja", &img.bytes);
    assert_eq!(c, 3, "{out}{err}");
    assert!(!to.join("Fotos").join("f20.jpg").exists());
    assert!(to.join("Fotos").join("f00.jpg").exists());
    assert!(err.contains("PROBLEMA: /Fotos"), "{err}");
    // Con --deleted se rescatan los registros de la hoja dañada, con sus datos.
    let path = tmp.path().join("hoja.img");
    let path = path.to_str().unwrap();
    let to = tmp.path().join("rescate");
    let (c, out, err) = run(&[
        "hfsplus-extract",
        path,
        "--deleted",
        "--to",
        to.to_str().unwrap(),
    ]);
    assert_eq!(c, 3, "{out}{err}");
    assert_eq!(
        std::fs::read(to.join("Fotos").join("f20.jpg")).unwrap(),
        content(20, 300)
    );
    let (c, out, _) = run(&["hfsplus-ls", path, "-r", "--deleted"]);
    assert_eq!(c, 3);
    assert!(out.contains("RESCATADO:damaged_node"), "{out}");
}

/// Un enlace simbólico cuyo destino no se puede leer no es un resultado íntegro.
#[test]
fn unreadable_symlink_target_changes_the_exit_code() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = Builder::new(Geometry::standard());
    let r = b.root();
    b.symlink(r, "atajo", "destino");
    let mut img = b.finish();
    let (_, at) = img.catalog_record(r, "atajo");
    // Primer tramo del fork de datos fuera del volumen.
    img.bytes[at + 88 + 16] = 0x7F;
    let (c, out, err, _) = extract_all(tmp.path(), "enlace", &img.bytes);
    assert_eq!(c, 3, "{out}{err}");
    assert!(out.contains("(destino ilegible)"), "{out}");
}
