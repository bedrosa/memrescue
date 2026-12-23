//! `iso-info`, `iso-ls` e `iso-extract` (#94) de extremo a extremo sobre imágenes ISO9660
//! sintéticas (`mr_fs_iso::testiso`, generador escrito aparte del lector): salida, JSON, códigos
//! de salida (0 íntegro, 3 no íntegro o ilegible, 2 uso, 1 error) y que el origen no cambia.

use std::path::{Path, PathBuf};
use std::process::Command;

use mr_fs_iso::testiso::{content, two_sessions, Builder, Options, BS};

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

fn image(dir: &Path) -> (PathBuf, mr_fs_iso::testiso::Image) {
    let mut b = Builder::new(Options {
        el_torito: true,
        ..Options::default()
    });
    let r = b.root();
    b.file(r, "Léeme primero.txt", &content(1, 3000));
    let d = b.dir(r, "Fotos");
    b.file(d, "a.jpg", &content(2, 3 * BS + 5));
    b.file_multi(d, "grande.bin", &content(3, 4 * BS + 1), 2 * BS as u32);
    b.symlink(r, "enlace", "Fotos/a.jpg");
    let img = b.finish();
    let p = dir.join("disco.iso");
    std::fs::write(&p, &img.bytes).unwrap();
    (p, img)
}

#[test]
fn info_ls_and_extract_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let (img, _) = image(tmp.path());
    let before = std::fs::read(&img).unwrap();
    let s = img.to_str().unwrap();
    let (code, out, err) = run(&["iso-info", s, "--json"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("\"namespace\":\"rock_ridge\""), "{out}");
    assert!(out.contains("\"joliet_level\":3"));
    assert!(out.contains("\"consistent\":true"));
    assert!(out.contains("\"platform\":\"x86\""));
    let (code, out, _) = run(&["iso-info", s]);
    assert_eq!(code, 0);
    assert!(out.contains("El Torito: catálogo"), "{out}");
    assert!(out.contains("Confianza: Valid"));
    let (code, out, _) = run(&["iso-ls", s, "-r"]);
    assert_eq!(code, 0);
    assert!(out.contains("/Léeme primero.txt"), "{out}");
    assert!(out.contains("/enlace -> Fotos/a.jpg"));
    assert!(out.contains("----m"));
    let (code, out, _) = run(&["iso-ls", s, "/fotos", "--names", "joliet", "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"path\":\"/fotos/a.jpg\""), "{out}");
    assert!(out.contains("\"name_source\":\"joliet\""));
    let (code, out, _) = run(&["iso-ls", s, "--names", "iso"]);
    assert_eq!(code, 0);
    assert!(out.contains("/FOTOS"), "{out}");
    // Extracción: todo íntegro (el enlace se omite).
    let to = tmp.path().join("salida");
    let to_s = to.to_str().unwrap();
    let (code, out, err) = run(&["iso-extract", s, "--to", to_s]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(err.contains("OMITIDO: /enlace"), "{err}");
    assert_eq!(
        std::fs::read(to.join("Léeme primero.txt")).unwrap(),
        content(1, 3000)
    );
    assert_eq!(
        std::fs::read(to.join("Fotos").join("grande.bin")).unwrap(),
        content(3, 4 * BS + 1)
    );
    let (code, _, _) = run(&["iso-extract", s, "--to", to_s, "/Fotos/a.jpg"]);
    assert_eq!(code, 0);
    assert!(to.join("a.jpg").exists());
    let (code, _, _) = run(&["iso-extract", s, "--to", to_s, "/Fotos/a.jpg"]);
    assert_eq!(code, 0);
    assert!(to.join("a (2).jpg").exists());
    // Nunca en el origen ni dentro de él.
    let inside = format!("{s}/dentro");
    for bad in [s, inside.as_str()] {
        let (code, _, err) = run(&["iso-extract", s, "--to", bad]);
        assert_eq!(code, 1, "{bad}: {err}");
    }
    assert_eq!(std::fs::read(&img).unwrap(), before, "el origen no cambia");
}

#[test]
fn usage_errors_sessions_and_damage() {
    let tmp = tempfile::tempdir().unwrap();
    let (img, built) = image(tmp.path());
    let s = img.to_str().unwrap();
    for args in [
        vec!["iso-info"],
        vec!["iso-info", s, "--names", "x"],
        vec!["iso-info", s, "--session", "0"],
        vec!["iso-ls", s, "/a", "/b"],
        vec!["iso-info", s, "-r"],
        vec!["iso-info", s, "--deleted"],
        vec!["iso-extract", s],
        vec!["iso-extract", s, "--to", "x", "--json"],
        vec!["iso-ls", s, "--to", "x"],
        vec!["iso-nada", s],
    ] {
        let (code, _, err) = run(&args);
        assert_eq!(code, 2, "{args:?}: {err}");
    }
    let (code, out, _) = run(&["help", "iso"]);
    assert_eq!(code, 0);
    assert!(out.contains("--iso-tolerant"));
    let (code, _, err) = run(&["iso-ls", s, "/nada"]);
    assert_eq!(code, 1);
    assert!(err.contains("not_found"), "{err}");
    let (code, _, err) = run(&["iso-info", s, "--session", "4"]);
    assert_eq!(code, 1);
    assert!(err.contains("session_out_of_range"), "{err}");
    // Sesiones.
    let ms = tmp.path().join("multi.iso");
    std::fs::write(
        &ms,
        two_sessions(
            &[("viejo.txt", content(9, 100))],
            &[("nuevo.txt", content(8, 100))],
        ),
    )
    .unwrap();
    let m = ms.to_str().unwrap();
    let (code, out, _) = run(&["iso-info", m]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Sesión 2"), "{out}");
    let (code, out, _) = run(&["iso-ls", m, "--session", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("/viejo.txt"), "{out}");
    // Tabla de rutas que no coincide: código 3.
    let mut b = built.bytes.clone();
    let at = built.path_tables[0] as usize * BS + 10 + 2;
    b[at] = b[at].wrapping_add(40);
    let bad = tmp.path().join("tabla.iso");
    std::fs::write(&bad, &b).unwrap();
    let (code, out, _) = run(&["iso-info", bad.to_str().unwrap()]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("solo en la tabla"), "{out}");
    // Descriptor primario no conforme: estricto usa Joliet, tolerante Rock Ridge.
    let mut b = built.bytes.clone();
    b[built.pvd_sector as usize * BS + 6] = 9;
    let nc = tmp.path().join("version.iso");
    std::fs::write(&nc, &b).unwrap();
    let n = nc.to_str().unwrap();
    let (_, out, _) = run(&["iso-info", n, "--json"]);
    assert!(out.contains("\"namespace\":\"joliet\""), "{out}");
    assert!(out.contains("primary_rejected"));
    let (_, out, _) = run(&["iso-info", n, "--json", "--iso-tolerant"]);
    assert!(out.contains("\"namespace\":\"rock_ridge\""), "{out}");
    assert!(out.contains("vd_version"));
    // No es ISO9660.
    let z = tmp.path().join("ceros.img");
    std::fs::write(&z, vec![0u8; 64 * 1024]).unwrap();
    let (code, _, err) = run(&["iso-info", z.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(err.contains("not_iso"), "{err}");
}
