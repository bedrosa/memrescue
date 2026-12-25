//! `fat-info`, `fat-ls` y `fat-extract` (#85) de extremo a extremo sobre volúmenes FAT sintéticos
//! (`mr_fs_fat::testvol`, generador escrito aparte del lector): salida, JSON, códigos de salida
//! (0 íntegro, 3 no íntegro o borrado, 2 uso, 1 error) y que el origen no cambia.

use std::path::Path;
use std::process::Command;

use mr_fs_fat::testvol::{content, Builder, Geometry};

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

fn image(dir: &Path, geo: Geometry) -> (std::path::PathBuf, usize) {
    let mut b = Builder::new(geo);
    let cs = b.cluster_size();
    let root = b.root();
    b.label("PRUEBA");
    b.file(
        root,
        Some("Léeme primero.txt"),
        "LEEMEP~1.TXT",
        &content(1, 3000),
    );
    let (d, _) = b.mkdir(root, Some("Fotos"), "FOTOS");
    b.file(d, None, "A.JPG", &content(2, cs * 2));
    let gone = b.file(d, Some("borrada.jpg"), "BORRADA.JPG", &content(3, cs * 3));
    b.delete(&gone);
    let p = dir.join("fat.img");
    std::fs::write(&p, b.finish().bytes).unwrap();
    (p, cs)
}

#[test]
fn info_ls_and_extract_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    for (i, geo) in [Geometry::fat12(), Geometry::fat16(), Geometry::fat32()]
        .into_iter()
        .enumerate()
    {
        let sub = tmp.path().join(i.to_string());
        std::fs::create_dir(&sub).unwrap();
        let (img, cs) = image(&sub, geo);
        let before = std::fs::read(&img).unwrap();
        let img_s = img.to_str().unwrap();
        let (code, out, err) = run(&["fat-info", img_s, "--json"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains(&format!("\"fat_type\":\"fat{}\"", [12, 16, 32][i])),
            "{out}"
        );
        assert!(out.contains("\"differing\":0"));
        assert!(out.contains("\"label\":\"NO NAME\""));
        let (code, out, _) = run(&["fat-info", img_s]);
        assert_eq!(code, 0);
        assert!(out.contains("Tabla usada: FAT1 (auto)"), "{out}");
        // Listado: vivos por defecto, borrados con --deleted.
        let (code, out, _) = run(&["fat-ls", img_s, "-r"]);
        assert_eq!(code, 0);
        assert!(out.contains("/Léeme primero.txt"));
        assert!(out.contains("/Fotos/A.JPG"));
        assert!(!out.contains("borrada.jpg"));
        let (code, out, _) = run(&["fat-ls", img_s, "/fotos", "--deleted", "--json"]);
        assert_eq!(code, 0);
        assert!(out.contains("\"path\":\"/fotos/borrada.jpg\""), "{out}");
        // FAT32 con más de 65 535 clústeres: el inicio con la palabra alta a cero es dudoso.
        let rec = if i == 2 { "unknown" } else { "likely" };
        assert!(out.contains(&format!("\"recoverability\":\"{rec}\"")));
        assert!(out.contains("\"first_char_recovered\":true"));
        // Extracción: borrados incluidos, código 3 (un borrado no es verificable).
        let to = sub.join("salida");
        let to_s = to.to_str().unwrap();
        let (code, out, err) = run(&["fat-extract", img_s, "--to", to_s, "--deleted"]);
        assert_eq!(code, 3, "{out}{err}");
        assert_eq!(
            std::fs::read(to.join("Léeme primero.txt")).unwrap(),
            content(1, 3000)
        );
        assert_eq!(
            std::fs::read(to.join("Fotos").join("borrada.jpg")).unwrap(),
            content(3, cs * 3)
        );
        assert!(out.contains(&format!("borrado, {rec}")), "{out}");
        // Solo vivos: código 0; repetir no sustituye.
        let to2 = sub.join("vivos");
        let to2_s = to2.to_str().unwrap();
        let (code, _, err) = run(&["fat-extract", img_s, "--to", to2_s, "/Fotos"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            std::fs::read(to2.join("Fotos").join("A.JPG")).unwrap(),
            content(2, cs * 2)
        );
        let (code, _, _) = run(&["fat-extract", img_s, "--to", to2_s, "/Fotos/A.JPG"]);
        assert_eq!(code, 0);
        assert!(to2.join("A.JPG").exists());
        let (code, _, _) = run(&["fat-extract", img_s, "--to", to2_s, "/Fotos/A.JPG"]);
        assert_eq!(code, 0);
        assert!(to2.join("A (2).JPG").exists());
        // Nunca en el origen ni dentro de él.
        let inside = format!("{img_s}/dentro");
        for bad in [img_s, inside.as_str()] {
            let (code, _, err) = run(&["fat-extract", img_s, "--to", bad]);
            assert_eq!(code, 1, "{bad}: {err}");
        }
        assert_eq!(std::fs::read(&img).unwrap(), before, "el origen no cambia");
    }
}

#[test]
fn usage_errors_and_damaged_volumes() {
    let tmp = tempfile::tempdir().unwrap();
    let (img, _) = image(tmp.path(), Geometry::fat16());
    let img_s = img.to_str().unwrap();
    for args in [
        vec!["fat-extract", img_s],
        vec!["fat-info", img_s, "-r"],
        vec!["fat-ls", img_s, "--to", "x"],
        vec!["fat-ls", img_s, "--fat", "0"],
        vec!["fat-ls", img_s, "--record", "3"],
        vec!["fat-nada", img_s],
    ] {
        let (code, _, err) = run(&args);
        assert_eq!(code, 2, "{args:?}: {err}");
    }
    let (code, _, err) = run(&["fat-ls", img_s, "--fat", "3"]);
    assert_eq!(code, 1);
    assert!(err.contains("fat_copy_out_of_range"), "{err}");
    let (code, _, _) = run(&["fat-ls", img_s, "/nada"]);
    assert_eq!(code, 1);
    // Sin firma: estricto lo rechaza; --boot-tolerant lo abre.
    let mut bytes = std::fs::read(&img).unwrap();
    bytes[511] = 0;
    let bad = tmp.path().join("sinfirma.img");
    std::fs::write(&bad, &bytes).unwrap();
    let bad_s = bad.to_str().unwrap();
    let (code, _, err) = run(&["fat-info", bad_s]);
    assert_eq!(code, 1);
    assert!(err.contains("not_fat"), "{err}");
    let (code, out, _) = run(&["fat-info", bad_s, "--boot-tolerant"]);
    assert_eq!(code, 0);
    assert!(out.contains("boot_no_signature"), "{out}");
    // Volumen truncado: el fichero grande queda FUERA DEL ORIGEN, código 3.
    let mut b = Builder::new(Geometry::fat16());
    let root = b.root();
    let m = b.file(root, None, "BIG.BIN", &content(9, 8192));
    let mut im = b.finish();
    let cut = im.cluster_offset(m.clusters[2]);
    im.bytes.truncate(cut);
    let t = tmp.path().join("truncada.img");
    std::fs::write(&t, &im.bytes).unwrap();
    let to = tmp.path().join("trunc-out");
    let (code, _, err) = run(&[
        "fat-extract",
        t.to_str().unwrap(),
        "--to",
        to.to_str().unwrap(),
    ]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("FUERA DEL ORIGEN"), "{err}");
    let out = std::fs::read(to.join("BIG.BIN")).unwrap();
    assert_eq!(
        &out[..cut - im.cluster_offset(m.clusters[0])],
        &content(9, 8192)[..2048]
    );
    assert_eq!(&out[2048..2052], b"BAD!");
    // Ayuda específica.
    let (code, out, _) = run(&["help", "fat"]);
    assert_eq!(code, 0);
    assert!(out.contains("--skip-allocated"));
}

/// Si un directorio vivo no se pudo leer entero faltan ficheros: `fat-extract` y `fat-ls -r` acaban
/// con 3 aunque todo lo extraído sea íntegro.
#[test]
fn lost_directory_entries_change_the_exit_code() {
    let tmp = tempfile::tempdir().unwrap();
    let build = |damage: &str| {
        let mut b = Builder::new(Geometry::fat16());
        let cs = b.cluster_size();
        let root = b.root();
        b.file(root, None, "BIEN.TXT", &content(1, 100));
        let (d, m) = b.mkdir(root, None, "MUCHOS");
        for i in 0..cs / 32 + 5 {
            b.file(d, None, &format!("F{i}.TXT"), &content(2, 10));
        }
        if damage == "start" {
            b.entry_mut(root, m.slot)[26..28].fill(0);
        }
        if damage == "entry" {
            b.entry_mut(d, 5)[11] = 0x40;
        }
        let mut img = b.finish();
        if damage == "chain" {
            for k in 0..2 {
                img.set_fat(k, m.clusters[0], 0);
            }
        }
        let p = tmp.path().join(format!("{damage}.img"));
        std::fs::write(&p, &img.bytes).unwrap();
        p
    };
    for (damage, want) in [("chain", 3), ("start", 3), ("entry", 3), ("none", 0)] {
        let img = build(damage);
        let img_s = img.to_str().unwrap();
        let to = tmp.path().join(format!("{damage}-out"));
        let (code, _, err) = run(&["fat-extract", img_s, "--to", to.to_str().unwrap()]);
        assert_eq!(code, want, "fat-extract {damage}: {err}");
        assert_eq!(err.contains("PROBLEMA"), want != 0, "{damage}: {err}");
        let (code, out, err) = run(&["fat-ls", img_s, "-r", "--json"]);
        assert_eq!(code, want, "fat-ls {damage}: {err}");
        assert!(
            out.contains(&format!("\"complete\":{}", want == 0)),
            "{damage}: {}",
            &out[out.len().saturating_sub(400)..]
        );
    }
}
