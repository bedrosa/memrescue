//! `raid` (#82) de extremo a extremo: configuración creada y validada por la CLI, información,
//! particiones del RAID, exportación de rangos con reconstrucción y patrón de relleno, y
//! verificación de paridad, con sus códigos de salida (0, 1, 2, 3 y 4).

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

const CHUNK: usize = 4096;
const ROWS: usize = 16;

/// RAID-5 right-asymmetric de 4 miembros escrito a mano (paridad XOR); el contenido lógico
/// empieza con un MBR con una partición NTFS (tipo 0x07) en LBA 64, 128 sectores.
fn write_members(dir: &Path) -> Vec<u8> {
    let n = 4;
    let mut logical: Vec<u8> = (0..ROWS * (n - 1) * CHUNK)
        .map(|i| (i % 253) as u8 ^ (i / 4096) as u8)
        .collect();
    logical[..512].fill(0);
    logical[446 + 4] = 0x07;
    logical[446 + 8..446 + 12].copy_from_slice(&64u32.to_le_bytes());
    logical[446 + 12..446 + 16].copy_from_slice(&128u32.to_le_bytes());
    logical[510] = 0x55;
    logical[511] = 0xAA;
    let mut members = vec![vec![0u8; ROWS * CHUNK]; n];
    for s in 0..ROWS {
        let p = s % n;
        for d in 0..n - 1 {
            let m = if d < p { d } else { d + 1 };
            let l = s * (n - 1) + d;
            members[m][s * CHUNK..(s + 1) * CHUNK]
                .copy_from_slice(&logical[l * CHUNK..(l + 1) * CHUNK]);
        }
        for i in 0..CHUNK {
            members[p][s * CHUNK + i] = (0..n)
                .filter(|&m| m != p)
                .fold(0, |x, m| x ^ members[m][s * CHUNK + i]);
        }
    }
    for (i, m) in members.iter().enumerate() {
        // El miembro 3 tiene 1 MiB de cabecera antes de los datos.
        let mut data = if i == 2 {
            vec![0xCCu8; 2048 * 512]
        } else {
            Vec::new()
        };
        data.extend_from_slice(m);
        std::fs::write(dir.join(format!("d{i}.img")), data).unwrap();
    }
    logical
}

#[test]
fn create_info_partitions_export_and_verify() {
    let dir = tempfile::tempdir().unwrap();
    let logical = write_members(dir.path());
    let conf = dir.path().join("r5.toml");
    let c = conf.to_str().unwrap();
    let base = [
        "raid",
        "create",
        "-o",
        c,
        "--level",
        "raid5",
        "--layout",
        "right-asymmetric",
        "--chunk",
        "4K",
        "--member",
        "d0.img",
        "--member",
        "null",
        "--member",
        "d2.img",
        "--member",
        "d3.img",
        "--offset",
        "3=2048",
    ];
    let (code, out, err) = run(&base);
    assert_eq!(code, 0, "{out}{err}");
    let text = std::fs::read_to_string(&conf).unwrap();
    assert!(text.contains("layout = \"right-asymmetric\"") && text.contains("missing = true"));
    // Ya existe: código 2 sin --overwrite.
    assert_eq!(run(&base).0, 2);

    let (code, out, err) = run(&["raid", "info", c, "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"level\":\"raid5\""), "{out}");
    assert!(out.contains(&format!("\"size_bytes\":{}", logical.len())));
    assert!(out.contains("\"missing\":true"));
    let (code, out, _) = run(&["raid", "info", c]);
    assert_eq!(code, 0);
    assert!(out.contains("AUSENTE") && out.contains("RAID-5 right-asymmetric"));

    let (code, out, err) = run(&["raid", "partitions", c, "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"start_lba\":64"), "{out}");

    // Exportación con el miembro 2 ausente: reconstruida, SHA-256 y código 0.
    let o = dir.path().join("p1.bin");
    let os = o.to_str().unwrap();
    let (code, out, err) = run(&[
        "raid", "export", c, "--lba", "64", "--count", "128", "-o", os,
    ]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        out.contains("SHA-256") && out.contains("reconstruidos"),
        "{out}"
    );
    assert_eq!(std::fs::read(&o).unwrap(), logical[64 * 512..192 * 512]);
    assert_eq!(
        run(&["raid", "export", c, "--lba", "64", "--count", "128", "-o", os]).0,
        2
    );
    // Nunca sobre un miembro.
    let m0 = dir.path().join("d0.img");
    let (code, _, err) = run(&[
        "raid",
        "export",
        c,
        "--lba",
        "0",
        "--count",
        "1",
        "-o",
        m0.to_str().unwrap(),
        "--overwrite",
    ]);
    assert_eq!(code, 1, "{err}");

    // Verificación: con un ausente, ninguna fila es verificable (código 3).
    let (code, out, _) = run(&["raid", "verify", c]);
    assert_eq!(code, 3, "{out}");

    // Configuración completa y una fila alterada: código 4 y la fila en la salida.
    let full = dir.path().join("full.toml");
    let f = full.to_str().unwrap();
    let mut args = base.to_vec();
    args[3] = f;
    args[13] = "d1.img";
    assert_eq!(run(&args).0, 0);
    let (code, out, _) = run(&["raid", "verify", f, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains(&format!("\"rows_consistent\":{ROWS}")),
        "{out}"
    );
    let mut d1 = std::fs::read(dir.path().join("d1.img")).unwrap();
    d1[5 * CHUNK + 1000] ^= 0xFF;
    std::fs::write(dir.path().join("d1.img"), &d1).unwrap();
    let (code, out, _) = run(&["raid", "verify", f]);
    assert_eq!(code, 4, "{out}");
    assert!(out.contains("fila 5:"), "{out}");
}

#[test]
fn unrecoverable_ranges_exit_with_3_and_list_the_lbas() {
    let dir = tempfile::tempdir().unwrap();
    let logical = write_members(dir.path());
    let conf = dir.path().join("r0.toml");
    let c = conf.to_str().unwrap();
    // RAID-5 sin dos miembros: los bloques de los ausentes son ilegibles.
    let (code, _, err) = run(&[
        "raid",
        "create",
        "-o",
        c,
        "--level",
        "raid5",
        "--layout",
        "right-asymmetric",
        "--chunk",
        "4096",
        "--member",
        "d0.img",
        "--member",
        "null",
        "--member",
        "null",
        "--member",
        "d3.img",
    ]);
    assert_eq!(code, 0, "{err}");
    let o = dir.path().join("x.bin");
    let (code, out, err) = run(&[
        "raid",
        "export",
        c,
        "--lba",
        "0",
        "--count",
        "24",
        "-o",
        o.to_str().unwrap(),
    ]);
    assert_eq!(code, 3, "{out}{err}");
    // Fila 0: P en el miembro 1 y datos en los miembros 2, 3 y 4: los bloques 0 y 1 (miembros
    // ausentes 2 y 3) son ilegibles; el bloque 2 (miembro 4) se lee.
    assert!(err.contains("NO FIABLE: LBA 0..15"), "{err}");
    let w = std::fs::read(&o).unwrap();
    assert!(w[..8192].chunks(4).all(|c| c == b"BAD!"));
    assert_eq!(w[8192..], logical[8192..12288]);
}

#[test]
fn usage_errors() {
    let dir = tempfile::tempdir().unwrap();
    let c = dir.path().join("c.toml");
    let c = c.to_str().unwrap();
    for args in [
        vec!["raid"],
        vec!["raid", "zap"],
        vec![
            "raid", "create", "-o", c, "--level", "raid9", "--member", "a",
        ],
        vec!["raid", "create", "-o", c, "--level", "raid5"],
        vec![
            "raid", "create", "--level", "raid0", "--member", "a", "--member", "b",
        ],
        vec![
            "raid", "create", "-o", c, "--level", "raid1", "--member", "a", "--member", "b",
            "--chunk", "64K",
        ],
        vec![
            "raid", "create", "-o", c, "--level", "raid5", "--member", "a", "--member", "b",
            "--member", "c", "--layout", "zigzag",
        ],
        vec![
            "raid", "create", "-o", c, "--level", "raid0", "--member", "a", "--member", "b",
            "--offset", "3=1",
        ],
        vec!["raid", "info", c, "--level", "raid0"],
        vec!["raid", "verify", c, "--lba", "1"],
        vec!["raid", "export", c, "--lba", "1", "--count", "1"],
        vec!["raid", "info", c, "--bogus"],
    ] {
        let (code, _, err) = run(&args);
        assert_eq!(code, 2, "{args:?}: {err}");
    }
    // Configuración inexistente o no válida: error de operación.
    assert_eq!(run(&["raid", "info", c]).0, 1);
    std::fs::write(
        dir.path().join("c.toml"),
        "format = \"memrescue-raid\"\nversion = 1\n",
    )
    .unwrap();
    let (code, _, err) = run(&["raid", "info", c]);
    assert_eq!(code, 1);
    assert!(err.contains("falta level"), "{err}");
    let (code, out, _) = run(&["raid", "help"]);
    assert_eq!(code, 0);
    assert!(out.contains("RAID VIRTUAL"));
}
