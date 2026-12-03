//! `scan` y `scan-results` (#83) de extremo a extremo sobre una imagen sintética desechable: un
//! volumen NTFS fuera de rejilla sin tabla de particiones, pausa y continuación con el mismo
//! resultado que sin cortes, lectura de lo guardado sin el origen y errores de uso.

use std::path::Path;
use std::process::Command;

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

const AT: usize = (5 << 20) + 3 * 512;

/// Imagen de 12 MiB con el volumen sintético de `mr-fs-ntfs` en `AT` (sin tabla).
fn image(dir: &Path) -> String {
    let v = mr_fs_ntfs::testvol::tree_volume(false);
    let mut img = vec![0u8; 12 << 20];
    img[AT..AT + v.image.len()].copy_from_slice(&v.image);
    let p = dir.join("disco.img");
    std::fs::write(&p, img).unwrap();
    p.to_string_lossy().into_owned()
}

/// Candidatos del JSON (todo lo que sigue a `"candidates":`).
fn candidates(json: &str) -> &str {
    &json[json.find("\"candidates\":").unwrap()..]
}

#[test]
fn scan_pause_resume_and_results() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path());
    let db = dir.path().join("e.mrdb");
    let db = db.to_str().unwrap();
    let full = dir.path().join("full.mrdb");
    let (code, out, err) = run(&["scan", &img, "--db", full.to_str().unwrap(), "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"state\":\"complete\""), "{out}");
    assert!(
        out.contains(&format!("\"start_byte\":{AT},")),
        "volumen encontrado: {out}"
    );
    assert!(out.contains("\"primary\":\"yes\""));
    let reference = candidates(&out).to_string();

    let (code, out, err) = run(&[
        "scan",
        &img,
        "--db",
        db,
        "--pause-after",
        "4",
        "--mode",
        "linear",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("(en pausa)"), "{out}");
    assert!(out.contains("--resume 1"), "{out}");
    let (code, out, _) = run(&["scan-results", db, "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"state\":\"paused\""));
    assert!(out.contains("\"chunks_done\":4,"));
    let (code, out, err) = run(&["scan", &img, "--db", db, "--resume", "1", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"chunks_done\":12,"), "{out}");
    // Lineal con pausa frente a saltos sin cortes: mismos candidatos.
    assert_eq!(candidates(&out), reference);
    let (code, out, _) = run(&["scan-results", db, "--job", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("Escaneo #1 (completado)"), "{out}");
    assert!(out.contains("P+ C+ M+"), "{out}");
    // Terminado: no se puede continuar.
    let (code, _, err) = run(&["scan", &img, "--db", db, "--resume", "1"]);
    assert_eq!(code, 1, "{err}");
}

#[test]
fn usage_errors_exit_with_2() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path());
    let db = dir.path().join("u.mrdb");
    let db = db.to_str().unwrap();
    for args in [
        vec!["scan", img.as_str()],
        vec!["scan", img.as_str(), "--db", db, "--mode", "zigzag"],
        vec!["scan", img.as_str(), "--db", db, "--job", "1"],
        vec![
            "scan",
            img.as_str(),
            "--db",
            db,
            "--resume",
            "1",
            "--mode",
            "linear",
        ],
        vec!["scan", img.as_str(), "--db", db, "--pause-after", "0"],
        vec!["scan", img.as_str(), "--db", db, "--max-links", "0"],
        vec!["scan-results", db, "--resume", "1"],
    ] {
        let (code, _, err) = run(&args);
        assert_eq!(code, 2, "{args:?}: {err}");
    }
    let (code, _, _) = run(&["scan-results", db]);
    assert_eq!(code, 1, "base sin escaneos");
}
