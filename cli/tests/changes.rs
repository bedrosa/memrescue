//! Cambios diferidos (#101) de extremo a extremo con `memrescue-cli changes`, sobre una imagen
//! sintética en un directorio temporal. La imagen nunca cambia.

use std::path::Path;
use std::process::{Command, Output};

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memrescue-cli"))
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

fn p(x: &Path) -> &str {
    x.to_str().unwrap()
}

#[test]
fn changes_end_to_end_never_writes_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("disco.img");
    let data: Vec<u8> = (0..64 * 512u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&img, &data).unwrap();
    let cs = dir.path().join("cambios.mrchg");
    let (i, c) = (p(&img), p(&cs));

    // Sin --allow-changes: código 2 y no se crea nada.
    let o = cli(&[
        "changes",
        "write",
        i,
        "--changes",
        c,
        "--lba",
        "1",
        "--hex",
        "41 42",
    ]);
    assert_eq!(code(&o), 2, "{}", text(&o));
    assert!(text(&o).contains("--allow-changes"));
    assert!(!cs.exists());
    // Las opciones de lectura del origen no se ignoran en silencio donde no se aplican.
    let o = cli(&["changes", "show", i, "--changes", c, "--retries", "5"]);
    assert_eq!(code(&o), 2, "{}", text(&o));
    // Orden de lectura sin fichero de cambios: error de operación.
    assert_eq!(code(&cli(&["changes", "show", i, "--changes", c])), 1);

    let w = |args: &[&str]| {
        let mut v = vec!["changes"];
        v.extend_from_slice(args);
        let o = cli(&v);
        assert_eq!(code(&o), 0, "{args:?}: {}", text(&o));
        o
    };
    w(&[
        "write",
        i,
        "--changes",
        c,
        "--lba",
        "1",
        "--hex",
        "41 42",
        "--allow-changes",
    ]);
    w(&[
        "write",
        i,
        "--changes",
        c,
        "--offset",
        "1030",
        "--hex",
        "FF",
        "--allow-changes",
        "--label",
        "segundo",
    ]);
    let o = w(&["show", i, "--changes", c, "--json"]);
    let s = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(s.contains(r#""read_only":true"#), "{s}");
    assert!(s.contains(r#""modified_sectors":2"#), "{s}");
    assert!(s.contains(r#""label":"segundo""#), "{s}");
    let o = w(&["read", i, "--changes", c, "--lba", "1", "--count", "2"]);
    assert!(text(&o).contains("MODIFICADO"));
    w(&["undo", i, "--changes", c, "--allow-changes"]);
    let s = text(&w(&["show", i, "--changes", c, "--json"]));
    assert!(s.contains(r#""position":1"#), "{s}");
    w(&["redo", i, "--changes", c, "--allow-changes"]);
    w(&[
        "point",
        i,
        "--changes",
        c,
        "--name",
        "antes",
        "--allow-changes",
    ]);
    let s = text(&w(&["diff", i, "--changes", c, "--json"]));
    assert!(
        s.contains(r#""lba":1"#) && s.contains(r#""bytes_changed":"#),
        "{s}"
    );
    let s = text(&w(&[
        "diff",
        i,
        "--changes",
        c,
        "--from-step",
        "1",
        "--to-step",
        "2",
        "--json",
    ]));
    assert!(s.contains("[[2,1]]"), "{s}");

    // Exportación a una imagen nueva; nunca sobre la imagen ni sobre un fichero existente.
    let out = dir.path().join("exportada.img");
    w(&[
        "export",
        i,
        "--changes",
        c,
        "-o",
        p(&out),
        "--allow-changes",
    ]);
    let mut expect = data.clone();
    expect[512..514].copy_from_slice(b"AB");
    expect[1030] = 0xFF;
    assert!(std::fs::read(&out).unwrap() == expect);
    let o = cli(&[
        "changes",
        "export",
        i,
        "--changes",
        c,
        "-o",
        p(&out),
        "--allow-changes",
    ]);
    assert_eq!(code(&o), 1, "{}", text(&o));
    let o = cli(&[
        "changes",
        "export",
        i,
        "--changes",
        c,
        "-o",
        i,
        "--allow-changes",
    ]);
    assert_eq!(code(&o), 1, "{}", text(&o));
    // Errores de uso.
    assert_eq!(
        code(&cli(&[
            "changes",
            "show",
            i,
            "--changes",
            c,
            "--allow-changes"
        ])),
        2
    );
    assert_eq!(code(&cli(&["changes", "frobnicate", i, "--changes", c])), 2);
    assert_eq!(
        code(&cli(&[
            "changes",
            "write",
            i,
            "--changes",
            c,
            "--lba",
            "1",
            "--allow-changes"
        ])),
        2
    );

    w(&["discard", i, "--changes", c, "--allow-changes"]);
    let s = text(&w(&["show", i, "--changes", c, "--json"]));
    assert!(s.contains(r#""modified_sectors":0"#), "{s}");
    assert!(std::fs::read(&img).unwrap() == data, "la imagen cambió");
}
