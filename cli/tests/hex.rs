//! `hex-template` y `hex-search` (#98) sobre imágenes sintéticas en un directorio temporal.

use std::path::Path;
use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memrescue-cli"))
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Imagen de 64 sectores: MBR con una partición en el sector 0, texto en los sectores 10 y 11
/// (la cadena cruza el límite) y el resto a cero.
fn image(dir: &Path) -> String {
    let mut d = vec![0u8; 64 * 512];
    d[446] = 0x80;
    d[446 + 4] = 0x07;
    d[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
    d[446 + 12..446 + 16].copy_from_slice(&4096u32.to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
    d[11 * 512 - 3..11 * 512 + 3].copy_from_slice(b"Hola!!");
    let u: Vec<u8> = "Año".encode_utf16().flat_map(u16::to_le_bytes).collect();
    d[20 * 512 + 7..20 * 512 + 7 + u.len()].copy_from_slice(&u);
    let p = dir.join("disco.img");
    std::fs::write(&p, d).unwrap();
    p.to_string_lossy().into_owned()
}

#[test]
fn template_list_and_mbr_decode() {
    let o = run(&["hex-template", "--list", "--json"]);
    assert!(o.status.success());
    let s = stdout(&o);
    for id in [
        "mbr",
        "ebr",
        "gpt_header",
        "ntfs_file",
        "ntfs_indx",
        "fat_dir",
    ] {
        assert!(s.contains(&format!("\"id\":\"{id}\"")), "{s}");
    }

    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path());
    let o = run(&["hex-template", &img, "--template", "mbr"]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let s = stdout(&o);
    assert!(s.contains("lba_start = 2048"), "{s}");
    assert!(s.contains("sectors = 4096"), "{s}");
    assert!(s.contains("NTFS"), "tipo 0x07 con nombre: {s}");

    let o = run(&["hex-template", &img, "--template", "mbr", "--json"]);
    let s = stdout(&o);
    assert!(s.contains("\"path\":\"partitions[0].lba_start\""), "{s}");
    assert!(s.contains("\"value\":2048"), "{s}");
    assert!(s.contains("\"complete\":true"), "{s}");
}

#[test]
fn template_file_with_offset_and_error_position() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path());
    let t = dir.path().join("saludo.mrt");
    std::fs::write(
        &t,
        "root struct s {\n  text: ascii[6]\n  n: u16 expect 0x1234\n}\n",
    )
    .unwrap();
    let off = (11 * 512 - 3).to_string();
    let o = run(&[
        "hex-template",
        &img,
        "--template-file",
        t.to_str().unwrap(),
        "--offset",
        &off,
        "--length",
        "8",
    ]);
    assert_eq!(o.status.code(), Some(0));
    let s = stdout(&o);
    assert!(s.contains("text = \"Hola!!\""), "{s}");
    assert!(s.contains("AVISO"), "expect fallido como aviso: {s}");

    std::fs::write(&t, "root struct s {\n  a: u17\n}\n").unwrap();
    let o = run(&["hex-template", &img, "--template-file", t.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    let e = String::from_utf8_lossy(&o.stderr);
    assert!(e.contains("línea 2, columna 6"), "{e}");
}

#[test]
fn search_text_utf16_hex_and_special() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path());
    let o = run(&[
        "hex-search",
        &img,
        "--text",
        "hola",
        "--ignore-case",
        "--json",
    ]);
    assert_eq!(o.status.code(), Some(0));
    let s = stdout(&o);
    assert!(
        s.contains(&format!("{{\"offset\":{},\"length\":4", 11 * 512 - 3)),
        "{s}"
    );

    let o = run(&["hex-search", &img, "--utf16", "año", "-i", "--json"]);
    assert!(
        stdout(&o).contains(&format!("\"offset\":{}", 20 * 512 + 7)),
        "{}",
        stdout(&o)
    );

    let o = run(&["hex-search", &img, "--hex", "55 AA", "--json"]);
    assert!(stdout(&o).contains("\"offset\":510"), "{}", stdout(&o));

    let o = run(&["hex-search", &img, "--special", "mbr,zeros", "--json"]);
    let s = stdout(&o);
    assert!(
        s.contains("{\"offset\":0,\"length\":512,\"kind\":\"mbr\"}"),
        "{s}"
    );
    assert!(s.contains("\"kind\":\"zeros\""), "{s}");
    assert!(s.contains("\"status\":\"complete\""), "{s}");

    let o = run(&["hex-search", &img, "--text", "a", "--max-matches", "1"]);
    assert!(stdout(&o).contains("límite"), "{}", stdout(&o));
}

#[test]
fn hex_usage_errors_exit_with_2() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path());
    for args in [
        vec!["hex-search", &img],
        vec!["hex-search", &img, "--text", "a", "--hex", "00"],
        vec!["hex-search", &img, "--hex", "4G"],
        vec!["hex-search", &img, "--special", "nada"],
        vec!["hex-search", &img, "--text", "a", "--fill", "00"],
        vec!["hex-search", &img, "--text", "a", "--template", "mbr"],
        vec!["hex-template", &img],
        vec!["hex-template", &img, "--template", "no_existe"],
        vec!["hex-template", &img, "--template", "mbr", "--text", "a"],
        vec![
            "hex-template",
            &img,
            "--template",
            "mbr",
            "--lba",
            "1",
            "--offset",
            "0",
        ],
    ] {
        let o = run(&args);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
}
