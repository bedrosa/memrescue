//! `clone` y `clone-map` de extremo a extremo (#96).

use std::path::Path;
use std::process::{Command, Output};

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memrescue-cli"))
        .args(args)
        .output()
        .unwrap()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 13 + i / 512) as u8 | 1).collect()
}

#[test]
fn clone_copies_a_range_resumes_retries_and_exports() {
    let dir = tempfile::tempdir().unwrap();
    let data = content(512 * 200);
    let img = dir.path().join("origen.img");
    std::fs::write(&img, &data).unwrap();
    let dest = dir.path().join("copia.img");
    let map = dir.path().join("copia.mapfile");
    let ranges = dir.path().join("rangos.txt");
    let o = cli(&[
        "clone",
        s(&img),
        "--to",
        s(&dest),
        "--range",
        "10:150",
        "--reverse",
        "--block",
        "16",
        "--part-size",
        "32K",
        "--threads",
        "2",
        "--mapfile",
        s(&map),
        "--bad-ranges",
        s(&ranges),
        "--json",
    ]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let out = String::from_utf8(o.stdout).unwrap();
    assert!(out.contains("\"completo\":true"), "{out}");
    let mut copy = Vec::new();
    for i in 1..=3 {
        copy.extend(std::fs::read(dir.path().join(format!("copia.img.00{i}"))).unwrap());
    }
    assert_eq!(copy, data[10 * 512..160 * 512]);
    // Un clonado terminado se «reanuda» sin hacer nada y el destino ya existe para uno nuevo.
    let o = cli(&["clone", s(&img), "--to", s(&dest), "--range", "10:150"]);
    assert_eq!(o.status.code(), Some(1));
    let o = cli(&[
        "clone",
        s(&img),
        "--to",
        s(&dest),
        "--range",
        "10:150",
        "--resume",
    ]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    // El registro y el mapfile se leen con clone-map.
    let log = dir.path().join("copia.img.mrclone");
    for f in [&log, &map] {
        let o = cli(&["clone-map", s(f), "--json"]);
        assert_eq!(o.status.code(), Some(0));
        let j = String::from_utf8(o.stdout).unwrap();
        assert!(j.contains("\"fase\":\"terminado\""), "{j}");
        assert!(j.contains(&format!("\"copiado\":{}", 150 * 512)), "{j}");
    }
    let o = cli(&["clone-map", s(&map), "--list", "-*/?"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(o.stdout.is_empty());
    // Nunca sobre el origen ni sobre un dispositivo.
    for d in [s(&img), r"\\.\PhysicalDrive0"] {
        let o = cli(&["clone", s(&img), "--to", d]);
        assert_ne!(o.status.code(), Some(0));
    }
    assert_eq!(std::fs::read(&img).unwrap(), data);
    let o = cli(&["clone", s(&img), "--to", s(&dest), "--resume", "--reverse"]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn clone_map_imports_a_ddrescue_mapfile_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let m = dir.path().join("rescate.mapfile");
    std::fs::write(
        &m,
        "# Mapfile. Created by GNU ddrescue version 1.30\n\
         0x00120000     ?               1\n\
         0x00000000  0x00117000  +\n\
         0x00117000  0x00000200  -\n\
         0x00117200  0x00001000  /\n\
         0x00118200  0x00007E00  *\n\
         0x00120000  0x00048000  ?\n",
    )
    .unwrap();
    let o = cli(&["clone-map", s(&m), "--list", "-"]);
    assert_eq!(String::from_utf8(o.stdout).unwrap().trim(), "2232");
    let o = cli(&["clone-map", s(&m), "--json", "--sector-size", "4096"]);
    let j = String::from_utf8(o.stdout).unwrap();
    assert!(j.contains("\"fase\":\"copia\""), "{j}");
    assert!(j.contains("\"ilegible\":512"), "{j}");
    assert!(
        j.contains("\"sector\":279,\"sectores\":1,\"estado\":\"ilegible\""),
        "{j}"
    );
    let o = cli(&["clone-map", s(&m)]);
    assert_eq!(o.status.code(), Some(0));
    std::fs::write(&m, "0 ?\n0 10 +\n20 10 -\n").unwrap();
    let o = cli(&["clone-map", s(&m)]);
    assert_eq!(o.status.code(), Some(1));
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(names.len(), 1);
}
