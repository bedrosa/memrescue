//! `vfs-find` y `cluster-map` (#100) sobre el volumen NTFS sintético `tree_volume` (sin
//! `$Bitmap`: la asignación es desconocida y el mapa termina con código 3). Las comparaciones con
//! el corpus y con The Sleuth Kit están en `core/mr-vfs/tests`.

use std::path::{Path, PathBuf};
use std::process::Command;

use mr_fs_ntfs::testvol::{tree_volume, TREE_DATA_LCN};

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

fn image(dir: &Path) -> PathBuf {
    let p = dir.join("arbol.img");
    std::fs::write(&p, tree_volume(true).image).unwrap();
    p
}

#[test]
fn vfs_find_text_json_case_and_errors() {
    let d = tempfile::tempdir().unwrap();
    let img = image(d.path());
    let img = img.to_str().unwrap();
    let (code, out, err) = run(&["vfs-find", img, "ÑANDÚ*"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("/Docs/ñandú.bin"), "{out}");
    assert!(err.contains("1 resultados"), "{err}");
    assert!(err.contains("$UpCase del volumen"), "{err}");
    let (code, out, _) = run(&["vfs-find", img, "ÑANDÚ*", "--case", "exacta", "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"hits\":[]"), "{out}");
    // Ámbito, tipos y paginación.
    let (code, out, _) = run(&["vfs-find", img, "*", "/Docs", "--dirs", "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"kind\":\"directorio\""), "{out}");
    assert!(!out.contains("\"kind\":\"fichero\""), "{out}");
    let (code, _, err) = run(&["vfs-find", img, "*", "--files", "--max", "1"]);
    assert_eq!(code, 0);
    assert!(err.contains("continúe con --after"), "{err}");
    // Errores de uso.
    for bad in [
        vec!["vfs-find", img],
        vec!["vfs-find", img, "*", "--max", "0"],
        vec!["vfs-find", img, "*", "--files", "--dirs"],
        vec!["vfs-find", img, "*", "--case", "otra"],
        vec!["vfs-find", img, "*", "--cluster", "3"],
        vec!["vfs-find", img, "!"],
        vec!["vfs-find", img, "*", "--record", "3"],
    ] {
        assert_eq!(run(&bad).0, 2, "{bad:?}");
    }
    assert_eq!(run(&["vfs-find", img, "*", "/no/existe"]).0, 1);
}

#[test]
fn cluster_map_summary_csv_and_queries() {
    let d = tempfile::tempdir().unwrap();
    let img = image(d.path());
    let img = img.to_str().unwrap();
    // Sin `$Bitmap`: aviso y código 3, nada libre.
    let (code, out, err) = run(&["cluster-map", img]);
    assert_eq!(code, 3, "{err}");
    assert!(out.contains("Mapa de clústeres"), "{out}");
    assert!(out.contains("aviso: bitmap_"), "{out}");
    // CSV completo: cubre el volumen sin huecos.
    let (code, csv, err) = run(&["cluster-map", img, "--csv"]);
    assert_eq!(code, 3, "{err}");
    let mut lines = csv.lines();
    assert_eq!(
        lines.next(),
        Some("lcn,clusteres,clase,asignacion,dueno,duenos,borrado,borrados,ruta")
    );
    let mut at = 0u64;
    let mut data_row = None;
    for l in lines {
        let f: Vec<&str> = l.splitn(9, ',').collect();
        assert_eq!(f[0].parse::<u64>().unwrap(), at, "{l}");
        at += f[1].parse::<u64>().unwrap();
        if f[0] == TREE_DATA_LCN.to_string() {
            data_row = Some(l.to_string());
        }
    }
    assert!(err.contains("Mapa de clústeres"), "{err}");
    assert_eq!(
        data_row.as_deref(),
        Some(format!("{TREE_DATA_LCN},1,vivo,desconocida,20,1,,0,/Docs/ñandú.bin").as_str())
    );
    // Consulta por clúster y por nodo.
    let lcn = TREE_DATA_LCN.to_string();
    let (code, out, _) = run(&["cluster-map", img, "--cluster", &lcn, "--json"]);
    assert_eq!(code, 3);
    assert!(
        out.contains("\"owner\":20,\"kind\":\"vivo\",\"path\":\"/Docs/ñandú.bin\""),
        "{out}"
    );
    let (_, out, _) = run(&["cluster-map", img, "--node", "/Docs/ñandú.bin"]);
    assert!(out.contains("Reclaman estos clústeres"), "{out}");
    assert!(out.contains(&lcn), "{out}");
    // Lista paginada.
    let (_, out, err) = run(&["cluster-map", img, "--list", "--max-extents", "2"]);
    assert!(out.contains("CLASE"), "{out}");
    assert!(err.contains("continúe con --from"), "{err}");
    let (_, out, _) = run(&["cluster-map", img, "--list", "--json", "--max-extents", "2"]);
    assert!(out.starts_with("{\"summary\":{"), "{out}");
    assert!(out.contains("\"next\":"), "{out}");
    // Errores de uso.
    for bad in [
        vec!["cluster-map"],
        vec!["cluster-map", img, "--csv", "--list"],
        vec!["cluster-map", img, "--cluster", "1", "--node", "/"],
        vec!["cluster-map", img, "--count", "2"],
        vec!["cluster-map", img, "--max-extents", "0"],
        vec!["cluster-map", img, "--max-claims", "0"],
        vec!["cluster-map", img, "--deleted"],
        vec!["cluster-map", img, "--cluster", "999999999"],
    ] {
        assert_eq!(run(&bad).0, 2, "{bad:?}");
    }
}

#[test]
fn cluster_map_node_of_a_reused_record_is_unknown_not_empty() {
    let d = tempfile::tempdir().unwrap();
    let img = image(d.path());
    let img = img.to_str().unwrap();
    let (code, out, err) = run(&["cluster-map", img, "--node", "/Docs/reusado.txt"]);
    assert_eq!(code, 3, "{out}{err}");
    assert!(out.contains("No se sabe"), "{out}");
    assert!(err.contains("record_reused"), "{err}");
    let (code, out, _) = run(&["cluster-map", img, "--node", "/Docs/reusado.txt", "--json"]);
    assert_eq!(code, 3);
    assert!(out.contains("\"ranges\":[]"), "{out}");
    assert!(out.contains("\"code\":\"record_reused\""), "{out}");
}

#[test]
fn cluster_map_with_truncated_claims_says_so_and_exits_with_3() {
    let d = tempfile::tempdir().unwrap();
    let img = image(d.path());
    let (code, out, err) = run(&[
        "cluster-map",
        img.to_str().unwrap(),
        "--cluster",
        "0",
        "--count",
        "200",
        "--max-claims",
        "1",
    ]);
    assert_eq!(code, 3, "{out}");
    assert!(err.contains("lista de dueños incompleta"), "{err}");
}
