//! `raw-scan` (#84) de extremo a extremo sobre una imagen sintética: listado (texto y JSON),
//! exportación a una carpeta validada (nunca el origen ni algo dentro de él, nunca sustituye),
//! firmas de usuario con errores por línea, `--partition`/`--range` como en el resto de comandos
//! y códigos de salida (0 todo íntegro, 3 algo no íntegro, 2 uso, 1 error).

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

fn sha256(data: &[u8]) -> String {
    let mut h = mr_common::MultiHasher::new(&[mr_common::HashAlgorithm::Sha256]);
    h.update(data);
    h.finish().pop().unwrap().1
}

fn png() -> Vec<u8> {
    fn chunk(ty: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut v = (data.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(ty);
        v.extend_from_slice(data);
        let mut c = ty.to_vec();
        c.extend_from_slice(data);
        v.extend_from_slice(&mr_common::hash::crc32(&c).to_be_bytes());
        v
    }
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend(chunk(b"IHDR", &[0, 0, 0, 8, 0, 0, 0, 8, 8, 2, 0, 0, 0]));
    v.extend(chunk(b"IDAT", &[0x5A; 900]));
    v.extend(chunk(b"IEND", &[]));
    v
}

fn gif() -> Vec<u8> {
    let mut v = b"GIF89a".to_vec();
    v.extend_from_slice(&[2, 0, 2, 0, 0, 0, 0]);
    v.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 2, 0, 0, 2, 3, 1, 2, 3, 0, 0x3B]);
    v
}

/// Imagen de 64 KiB: PNG en 4096, GIF en 9216 y un tipo de usuario en 20480.
fn image(dir: &Path) -> (std::path::PathBuf, Vec<u8>, Vec<u8>) {
    let mut v = vec![0u8; 64 * 1024];
    let (p, g) = (png(), gif());
    v[4096..4096 + p.len()].copy_from_slice(&p);
    v[9216..9216 + g.len()].copy_from_slice(&g);
    v[20480..20490].copy_from_slice(b"<MRX>hola<");
    v[20490..20496].copy_from_slice(b"/MRX>!");
    let path = dir.join("disco.img");
    std::fs::write(&path, &v).unwrap();
    (path, p, g)
}

#[test]
fn lists_findings_in_text_and_json() {
    let d = tempfile::tempdir().unwrap();
    let (img, p, g) = image(d.path());
    let img = img.to_str().unwrap();
    let (code, out, err) = run(&["raw-scan", img]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("raw_000000001000.png"), "{out}");
    assert!(out.contains("raw_000000002400.gif"), "{out}");
    assert!(out.contains("fin_verificado"));
    let (code, json, _) = run(&["raw-scan", img, "--json", "--mode", "byte"]);
    assert_eq!(code, 0);
    assert!(
        json.starts_with("{\"status\":\"completo\",\"granularity\":\"byte\""),
        "{json}"
    );
    assert!(json.contains(&format!(
        "\"offset\":4096,\"length\":{},\"type\":\"png\",\"extension\":\"png\",\"category\":\"imagen\",\"reliable\":true,\"size_source\":\"estructura\",\"end_verified\":true,\"mark\":\"fin_verificado\"",
        p.len()
    )), "{json}");
    assert!(json.contains(&format!("\"offset\":9216,\"length\":{}", g.len())));
    assert!(json.contains("\"data_state\":\"integro\""));
    assert!(json.ends_with("\"export\":null}\n"));
    // Selección por tipo y por categoría.
    let (_, only, _) = run(&["raw-scan", img, "--types", "gif", "--json"]);
    assert!(!only.contains("\"type\":\"png\"") && only.contains("\"type\":\"gif\""));
    let (_, none, _) = run(&["raw-scan", img, "--categories", "video", "--json"]);
    assert!(none.contains("\"findings\":[]"));
    // Rango del origen: desplazamientos relativos al rango.
    let (_, r, _) = run(&["raw-scan", img, "--range", "16:100", "--json"]);
    assert!(
        r.contains("\"offset\":1024,") && r.contains("\"type\":\"gif\""),
        "{r}"
    );
}

#[test]
fn export_writes_only_to_a_validated_folder_and_never_replaces() {
    let d = tempfile::tempdir().unwrap();
    let (img, p, g) = image(d.path());
    let before = std::fs::read(&img).unwrap();
    let s = img.to_str().unwrap();
    let out = d.path().join("salida");
    let o = out.to_str().unwrap();
    let (code, text, err) = run(&["raw-scan", s, "--export", o]);
    assert_eq!(code, 0, "{text}{err}");
    assert!(text.contains("2 escritos"), "{text}");
    assert_eq!(
        sha256(&std::fs::read(out.join("imagen/png/raw_000000001000.png")).unwrap()),
        sha256(&p)
    );
    assert_eq!(
        std::fs::read(out.join("imagen/gif/raw_000000002400.gif")).unwrap(),
        g
    );
    let (code, json, _) = run(&["raw-scan", s, "--export", o, "--json"]);
    assert_eq!(code, 0);
    assert!(json.contains("\"status\":\"exists\""), "{json}");
    assert!(!json.contains("\"status\":\"written\""));
    // Nunca el origen ni algo dentro de él.
    for bad in [s.to_string(), format!("{s}/dentro")] {
        let (code, _, err) = run(&["raw-scan", s, "--export", &bad]);
        assert_eq!(code, 1, "{err}");
        assert!(err.contains("origen"), "{err}");
    }
    assert_eq!(std::fs::read(&img).unwrap(), before);
}

#[test]
fn user_signatures_and_usage_errors() {
    let d = tempfile::tempdir().unwrap();
    let (img, _, _) = image(d.path());
    let s = img.to_str().unwrap();
    let sig = d.path().join("firmas.toml");
    std::fs::write(
        &sig,
        "[[tipo]]\nid = \"mrx\"\nextensiones = [\"mrx\"]\ncategoria = \"texto\"\n[[tipo.cabecera]]\npatron = '\"<MRX>\"'\n[tipo.pie]\npatron = '\"</MRX>\"'\n\n[[tipo]]\nid = \"roto\"\nextensiones = [\"r\"]\ncategoria = \"nada\"\n[[tipo.cabecera]]\npatron = '\"ROTO\"'\n",
    )
    .unwrap();
    let (code, json, err) = run(&[
        "raw-scan",
        s,
        "--signatures",
        sig.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("FIRMA DESCARTADA") && err.contains(":13:"),
        "{err}"
    );
    assert!(
        json.contains("\"offset\":20480,\"length\":15,\"type\":\"mrx\""),
        "{json}"
    );
    assert_eq!(run(&["raw-scan"]).0, 2);
    assert_eq!(run(&["raw-scan", s, "--mode", "cluster:0"]).0, 2);
    assert_eq!(run(&["raw-scan", s, "--types", "nada"]).0, 2);
    assert_eq!(run(&["raw-scan", s, "--categories", "x"]).0, 2);
    assert_eq!(run(&["raw-scan", s, "--max-results", "0"]).0, 2);
    assert_eq!(
        run(&["raw-scan", s, "--partition", "1", "--range", "0:1"]).0,
        2
    );
    assert_eq!(run(&["raw-scan", s, "--bogus"]).0, 2);
    assert_eq!(run(&["raw-scan", s, "--signatures", "no-existe.toml"]).0, 1);
}
