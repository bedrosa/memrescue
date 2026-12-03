//! `exfat-info`, `exfat-ls` y `exfat-extract` (#86) de extremo a extremo sobre imágenes exFAT
//! sintéticas: salida, códigos (0 íntegro, 3 no íntegro o no fiable, 2 uso, 1 error), destino
//! validado y origen sin cambios.

use std::path::Path;
use std::process::Command;

use mr_fs_exfat::testimg::{pattern_data, Geometry, ImageBuilder, Placement, Spec};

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

fn image(dir: &Path) -> (String, Vec<u8>) {
    let bytes = ImageBuilder::new(Geometry::default())
        .label("CLI")
        .with(Spec::file("/vivo.txt", b"contenido vivo"))
        .with(Spec::dir("/carpeta"))
        .with(Spec::file("/carpeta/vdl.bin", &pattern_data(1, 6000)).valid_length(10))
        .with(
            Spec::file("/carpeta/borrado.bin", &pattern_data(2, 9000))
                .placement(Placement::Fragmented)
                .deleted(),
        )
        .build()
        .bytes;
    let p = dir.join("exfat.img");
    std::fs::write(&p, &bytes).unwrap();
    (p.to_string_lossy().into_owned(), bytes)
}

#[test]
fn info_and_ls() {
    let dir = tempfile::tempdir().unwrap();
    let (img, _) = image(dir.path());
    let (code, out, err) = run(&["exfat-info", &img]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Etiqueta: CLI"), "{out}");
    assert!(out.contains("Confianza: válido"), "{out}");
    let (code, out, _) = run(&["exfat-info", &img, "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"boot_source\":\"main\""), "{out}");
    let (code, out, _) = run(&["exfat-ls", &img, "-r"]);
    assert_eq!(code, 0);
    assert!(out.contains("/carpeta/vdl.bin"), "{out}");
    assert!(!out.contains("borrado.bin"), "{out}");
    let (code, out, _) = run(&["exfat-ls", &img, "/CARPETA", "--deleted", "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"recoverability\":\"probable\""), "{out}");
    assert!(out.contains("\"valid_data_length\":10"), "{out}");
}

#[test]
fn extract_into_a_validated_folder() {
    let dir = tempfile::tempdir().unwrap();
    let (img, original) = image(dir.path());
    let to = dir.path().join("salida");
    let to_s = to.to_string_lossy().into_owned();
    // Solo vivos: todo íntegro.
    let (code, out, err) = run(&["exfat-extract", &img, "--to", &to_s]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("5990 ceros tras ValidDataLength"), "{out}");
    assert_eq!(
        std::fs::read(to.join("vivo.txt")).unwrap(),
        b"contenido vivo"
    );
    let vdl = std::fs::read(to.join("carpeta").join("vdl.bin")).unwrap();
    assert_eq!(&vdl[..10], &pattern_data(1, 10)[..]);
    assert!(vdl[10..].iter().all(|&b| b == 0));
    // Con borrados: código 3 y el borrado escrito con sus tramos no verificados.
    let to2 = dir.path().join("salida2");
    let (code, out, _) = run(&[
        "exfat-extract",
        &img,
        "/carpeta",
        "--to",
        to2.to_str().unwrap(),
        "--deleted",
    ]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("UBICACIÓN NO VERIFICADA"), "{out}");
    assert_eq!(
        std::fs::read(to2.join("carpeta").join("borrado.bin")).unwrap(),
        pattern_data(2, 9000)
    );
    // Destino dentro del propio origen: rechazado sin escribir.
    let inside = format!("{img}\\x");
    let (code, _, err) = run(&["exfat-extract", &img, "--to", &inside]);
    assert_eq!(code, 1, "{err}");
    // El origen no cambia.
    assert_eq!(std::fs::read(&img).unwrap(), original);
}

#[test]
fn usage_and_open_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (img, mut bytes) = image(dir.path());
    for args in [
        vec!["exfat-extract", img.as_str()],
        vec!["exfat-info", img.as_str(), "-r"],
        vec!["exfat-ls", img.as_str(), "--to", "x"],
        vec!["exfat-ls", img.as_str(), "-o", "x"],
        vec!["exfat-info"],
    ] {
        assert_eq!(run(&args).0, 2, "{args:?}");
    }
    // Suma incorrecta en las dos regiones: estricto falla, tolerante abre con aviso.
    bytes[300] ^= 1;
    bytes[12 * 512 + 300] ^= 1;
    let bad = dir.path().join("mala.img");
    std::fs::write(&bad, &bytes).unwrap();
    let bad = bad.to_string_lossy().into_owned();
    let (code, _, err) = run(&["exfat-info", &bad]);
    assert_eq!(code, 1);
    assert!(err.contains("modo tolerante"), "{err}");
    let (code, out, err) = run(&["exfat-info", &bad, "--exfat-tolerant"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("AVISO"), "{err}");
    assert!(out.contains("boot_checksum_ignored"), "{out}");
}
