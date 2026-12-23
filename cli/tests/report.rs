//! `report` y `recover --report-dir` (#27) de extremo a extremo: volumen NTFS sintético (siempre) y
//! corpus NTFS (`--ignored`, requiere `python -I -X utf8 tools/fetch_ntfs_corpus.py`). En el corpus
//! se comparan los hashes de la lista CSV con los del manifiesto (The Sleuth Kit como oráculo) y
//! con los ficheros escritos, su ámbito, y la lista de sectores con los runs del manifiesto.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn generated() -> PathBuf {
    std::env::var_os("MR_NTFS_CORPUS")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo().join("tests/corpus/ntfs/generated"))
}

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

fn hashes(data: &[u8]) -> Vec<String> {
    use mr_common::HashAlgorithm::*;
    let mut h = mr_common::MultiHasher::new(&[Crc32, Md5, Sha1, Sha256]);
    h.update(data);
    h.finish().into_iter().map(|(_, x)| x).collect()
}

fn journal_path(stdout: &str) -> PathBuf {
    PathBuf::from(
        stdout
            .lines()
            .find_map(|l| l.strip_prefix("Diario: "))
            .expect("ruta del diario"),
    )
}

/// CSV RFC 4180 (comillas, comillas duplicadas, CRLF) como mapas columna → valor. Quita la BOM.
fn csv(bytes: &[u8]) -> Vec<HashMap<String, String>> {
    let text = std::str::from_utf8(bytes).unwrap();
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let (mut row, mut field, mut quoted) = (Vec::new(), String::new(), false);
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match (quoted, c) {
            (true, '"') if it.peek() == Some(&'"') => {
                it.next();
                field.push('"');
            }
            (true, '"') => quoted = false,
            (true, c) => field.push(c),
            (false, '"') => quoted = true,
            (false, ',') => row.push(std::mem::take(&mut field)),
            (false, '\r') => {
                assert_eq!(it.next(), Some('\n'));
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            (false, c) => field.push(c),
        }
    }
    let head = rows.remove(0);
    rows.into_iter()
        .map(|r| {
            assert_eq!(r.len(), head.len());
            head.iter().cloned().zip(r).collect()
        })
        .collect()
}

fn find(dir: &Path, suffix: &str) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with(suffix))
        .unwrap_or_else(|| panic!("falta *{suffix} en {}", dir.display()))
}

#[test]
fn synthetic_volume_reports_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("arbol.img");
    std::fs::write(&img, mr_fs_ntfs::testvol::tree_volume(true).image).unwrap();
    let img_s = img.to_str().unwrap();
    let before = std::fs::read(&img).unwrap();
    let to = dir.path().join("rec");
    let rep = dir.path().join("informes");
    // Recuperación con todos los informes al terminar: el código sigue siendo el de recover.
    let (code, out, err) = run(&[
        "recover",
        img_s,
        "--to",
        to.to_str().unwrap(),
        "--report-dir",
        rep.to_str().unwrap(),
    ]);
    assert_eq!(code, 3, "{out}\n{err}");
    assert_eq!(std::fs::read_dir(&rep).unwrap().count(), 8, "{out}");
    let j = journal_path(&out);
    let j_s = j.to_str().unwrap();
    let rows = csv(&std::fs::read(find(&rep, "-lista.csv")).unwrap());
    let r = rows
        .iter()
        .find(|r| r["ruta_virtual"] == "/Docs/ñandú.bin")
        .unwrap();
    let data = mr_fs_ntfs::testvol::tree_data();
    let h = hashes(&data);
    assert_eq!(r["ambito_hash"], "contenido");
    for (col, v) in ["crc32", "md5", "sha1", "sha256"].iter().zip(&h) {
        assert_eq!(&r[&format!("{col}_contenido")], v);
        assert!(r[&format!("{col}_escrito_con_relleno")].is_empty());
    }
    // Lista de sectores: ñandú.bin en su clúster.
    let lba = mr_fs_ntfs::testvol::TREE_DATA_LCN * 8;
    let sec = csv(&std::fs::read(find(&rep, "-sectores.csv")).unwrap());
    let s = sec
        .iter()
        .find(|r| r["ruta_virtual"] == "/Docs/ñandú.bin")
        .unwrap();
    assert_eq!(s["lba_origen"], lba.to_string());
    assert_eq!(s["sectores"], "6");
    // Un informe suelto; sin --overwrite no se sustituye (2); con --overwrite, sí.
    let one = dir.path().join("uno.html");
    let one_s = one.to_str().unwrap();
    let (code, _, err) = run(&["report", j_s, "--format", "html", "-o", one_s]);
    assert_eq!(code, 0, "{err}");
    let html = std::fs::read_to_string(&one).unwrap();
    assert!(html.contains(&h[3]) && html.contains("default-src 'none'"));
    let (code, _, err) = run(&["report", j_s, "--format", "html", "-o", one_s]);
    assert_eq!(code, 2, "{err}");
    let (code, _, err) = run(&["report", j_s, "--format", "txt", "-o", one_s, "--overwrite"]);
    assert_eq!(code, 0, "{err}");
    assert!(std::fs::read_to_string(&one).unwrap().contains("COMPLETA"));
    // Consulta inversa por LBA.
    let (code, out, err) = run(&[
        "report",
        j_s,
        "--lookup",
        &format!("{}+2", lba + 1),
        "--json",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("[{\"linea\":"), "{out}");
    assert!(
        out.contains("\"ruta_virtual\":\"/Docs/ñandú.bin\""),
        "{out}"
    );
    assert!(out.contains("\"tramo_no_fiable\":null"), "{out}");
    // Nunca sobre el diario ni sobre el origen (tampoco con --overwrite).
    for target in [j_s, img_s] {
        let (code, _, err) = run(&[
            "report",
            j_s,
            "--format",
            "csv",
            "-o",
            target,
            "--overwrite",
        ]);
        assert_eq!(code, 1, "{target}: {err}");
    }
    assert_eq!(std::fs::read(&img).unwrap(), before, "origen intacto");
    // Diario retocado: código 1 y ninguna salida.
    let bad = dir.path().join("retocado.jsonl");
    let raw = std::fs::read_to_string(&j).unwrap();
    std::fs::write(&bad, raw.replacen(&h[3], &"0".repeat(64), 1)).unwrap();
    let out2 = dir.path().join("retocado.csv");
    let (code, _, err) = run(&[
        "report",
        bad.to_str().unwrap(),
        "--format",
        "csv",
        "-o",
        out2.to_str().unwrap(),
    ]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("diario alterado"), "{err}");
    assert!(!out2.exists());
    // Diario sin «fin»: código 1, y con --allow-incomplete el informe sale marcado (código 3).
    let cut = dir.path().join("cortado.jsonl");
    let mut lines: Vec<&str> = raw.lines().collect();
    lines.pop();
    std::fs::write(&cut, lines.join("\n") + "\n").unwrap();
    let out3 = dir.path().join("cortado.txt");
    let args = [
        "report",
        cut.to_str().unwrap(),
        "--format",
        "txt",
        "-o",
        out3.to_str().unwrap(),
    ];
    assert_eq!(run(&args).0, 1);
    let mut allow = args.to_vec();
    allow.push("--allow-incomplete");
    let (code, _, err) = run(&allow);
    assert_eq!(code, 3, "{err}");
    assert!(std::fs::read_to_string(&out3)
        .unwrap()
        .contains("INCOMPLETA"));
    // Errores de uso.
    for args in [
        vec!["report", j_s],
        vec!["report", j_s, "--format", "pdf", "-o", one_s],
        vec!["report", j_s, "--format", "csv"],
        vec!["report", j_s, "--lookup", "x"],
        vec!["report", j_s, "--lookup", "5+0"],
        vec!["report", j_s, "--lookup", "5", "--format", "csv"],
        vec!["report", j_s, "--json", "--format", "csv", "-o", one_s],
        vec!["recover", img_s, "--to", to.to_str().unwrap(), "--no-bom"],
        vec!["ntfs-info", img_s, "--report-dir", one_s],
    ] {
        let (code, _, err) = run(&args);
        assert_eq!(code, 2, "{args:?}: {err}");
    }
}

// ---------------------------------------------------------------------------------------------
// Corpus
// ---------------------------------------------------------------------------------------------

type Kv = HashMap<String, String>;

struct Manifest {
    volume: Kv,
    partition: Option<Kv>,
    /// Ficheros con sus flujos alternativos.
    files: Vec<(Kv, Vec<Kv>)>,
}

fn manifest(name: &str) -> Manifest {
    let text = std::fs::read_to_string(
        repo().join(format!("tests/corpus/ntfs/manifests/{name}.manifest.toml")),
    )
    .unwrap();
    let mut m = Manifest {
        volume: Kv::new(),
        partition: None,
        files: Vec::new(),
    };
    let mut cur = "";
    for l in text.lines().map(str::trim) {
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if l.starts_with('[') {
            cur = match l {
                "[volume]" => "volume",
                "[partition]" => {
                    m.partition = Some(Kv::new());
                    "partition"
                }
                "[[files]]" => {
                    m.files.push((Kv::new(), Vec::new()));
                    "file"
                }
                "[[files.ads]]" => {
                    m.files.last_mut().unwrap().1.push(Kv::new());
                    "ads"
                }
                _ => "",
            };
            continue;
        }
        let Some((k, v)) = l.split_once(" = ") else {
            continue;
        };
        let (k, v) = (k.to_string(), v.trim_matches('"').to_string());
        match cur {
            "volume" => {
                m.volume.insert(k, v);
            }
            "partition" => {
                m.partition.as_mut().unwrap().insert(k, v);
            }
            "file" => {
                m.files.last_mut().unwrap().0.insert(k, v);
            }
            "ads" => {
                m.files
                    .last_mut()
                    .unwrap()
                    .1
                    .last_mut()
                    .unwrap()
                    .insert(k, v);
            }
            _ => {}
        }
    }
    m
}

/// `[[a, b, c], ...]` del manifiesto.
fn runs(s: &str) -> Vec<Vec<u64>> {
    s.split(']')
        .map(|p| p.trim_start_matches([',', ' ', '[']))
        .filter(|p| !p.is_empty())
        .map(|p| p.split(',').map(|n| n.trim().parse().unwrap()).collect())
        .collect()
}

/// Extensiones esperadas `(desplazamiento, longitud, lba_origen, sectores)` de un flujo de
/// `size` bytes con esos runs, unidas como las une el motor.
fn want_extents(
    size: u64,
    runs: &[Vec<u64>],
    cluster: u64,
    base: u64,
) -> Vec<(u64, u64, u64, u64)> {
    let mut v: Vec<(u64, u64, u64, u64)> = Vec::new();
    for r in runs {
        let (vcn, lcn, n) = (r[0], r[1], r[2]);
        let off = vcn * cluster;
        if off >= size {
            continue;
        }
        let len = (n * cluster).min(size - off);
        let lba = base + lcn * cluster / 512;
        match v.last_mut() {
            Some(l) if l.0 + l.1 == off && off.is_multiple_of(512) && l.2 + l.3 == lba => {
                l.1 += len;
                l.3 += len.div_ceil(512);
            }
            _ => v.push((off, len, lba, len.div_ceil(512))),
        }
    }
    v
}

fn image(name: &str) -> String {
    let p = generated().join(format!("{name}.img"));
    assert!(
        p.exists(),
        "falta {}: descargue el corpus con python -I -X utf8 tools/fetch_ntfs_corpus.py",
        p.display()
    );
    p.to_string_lossy().into_owned()
}

/// Recupera con informes y devuelve (destino, lista CSV, lista de sectores).
type Rows = Vec<HashMap<String, String>>;

fn recover_with_reports(
    name: &str,
    part: Option<&str>,
    extra: &[&str],
) -> (tempfile::TempDir, Rows, Rows) {
    let img = image(name);
    let before = hashes(&std::fs::read(&img).unwrap())[3].clone();
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("rec");
    let rep = dir.path().join("informes");
    let mut args = vec![
        "recover",
        &img,
        "--to",
        to.to_str().unwrap(),
        "--report-dir",
        rep.to_str().unwrap(),
    ];
    if let Some(p) = part {
        args.extend(["--partition", p]);
    }
    args.extend(extra);
    let (code, out, err) = run(&args);
    assert!(code == 0 || code == 3, "{name}: {out}\n{err}");
    assert_eq!(
        hashes(&std::fs::read(&img).unwrap())[3].clone(),
        before,
        "{name}: origen intacto"
    );
    let list = csv(&std::fs::read(find(&rep, "-lista.csv")).unwrap());
    let sectors = csv(&std::fs::read(find(&rep, "-sectores.csv")).unwrap());
    (dir, list, sectors)
}

#[test]
#[ignore = "requiere el corpus NTFS descargado"]
fn corpus_report_hashes_scopes_and_sectors_match_the_manifests() {
    let mut checked = [0usize; 5];
    for name in [
        "ntfs_basic",
        "ntfs_gpt",
        "ntfs_fragmented",
        "ntfs_sparse_ads",
        "ntfs_deleted",
        "ntfs_overwritten",
    ] {
        let m = manifest(name);
        let part = m
            .partition
            .as_ref()
            .map(|p| (p["index"].parse::<usize>().unwrap() + 1).to_string());
        let base = m
            .partition
            .as_ref()
            .map_or(0, |p| p["start_lba"].parse().unwrap());
        let cluster: u64 = m.volume["cluster_size"].parse().unwrap();
        let (dir, list, sectors) = recover_with_reports(name, part.as_deref(), &[]);
        let row = |path: &str, stream: &str| {
            list.iter()
                .find(|r| r["ruta_virtual"] == path && r["flujo"] == stream)
                .unwrap_or_else(|| panic!("{name}: sin fila {path}:{stream}"))
        };
        for (f, ads) in &m.files {
            if f["type"] != "file" || f.get("mft_damaged").is_some_and(|d| d == "true") {
                continue;
            }
            let path = f["path"].as_str();
            let r = row(path, "");
            let content: Vec<&str> = ["crc32", "md5", "sha1", "sha256"]
                .iter()
                .map(|c| r[&format!("{c}_contenido")].as_str())
                .collect();
            let written: Vec<&str> = ["crc32", "md5", "sha1", "sha256"]
                .iter()
                .map(|c| r[&format!("{c}_escrito_con_relleno")].as_str())
                .collect();
            match (f["state"].as_str(), f["recoverable"].as_str()) {
                // Íntegros (vivos y borrados recuperables): hash del contenido = manifiesto, y
                // los cuatro valores son los del fichero escrito.
                (_, "full") => {
                    assert_eq!(r["ambito_hash"], "contenido", "{name}: {path}");
                    assert_eq!(content[3], f["sha256"], "{name}: {path}");
                    assert!(written.iter().all(|w| w.is_empty()), "{name}: {path}");
                    let data = std::fs::read(dir.path().join("rec").join(&r["destino"])).unwrap();
                    assert_eq!(hashes(&data), content, "{name}: {path}");
                    checked[0] += 1;
                }
                // Parciales: el hash solo en la columna de lo escrito con relleno, y no es el
                // del original.
                (_, "partial") => {
                    assert_eq!(r["ambito_hash"], "escrito_con_relleno", "{name}: {path}");
                    assert!(content.iter().all(|c| c.is_empty()), "{name}: {path}");
                    assert_ne!(written[3], f["sha256"], "{name}: {path}");
                    assert_ne!(r["bytes_relleno"], "0");
                    checked[1] += 1;
                }
                // Sobrescritos: omitidos por defecto, sin hash.
                (_, "none") => {
                    assert_eq!(r["ambito_hash"], "no_calculado", "{name}: {path}");
                    assert!(content.iter().chain(&written).all(|c| c.is_empty()));
                    checked[2] += 1;
                }
                other => panic!("{other:?}"),
            }
            // Flujos alternativos.
            if f["state"] == "live" {
                for a in ads {
                    let ar = row(path, &a["name"]);
                    assert_eq!(ar["ambito_hash"], "contenido");
                    assert_eq!(ar["sha256_contenido"], a["sha256"], "{name}: {path}");
                }
            }
            // Lista de sectores: los runs del manifiesto (ficheros vivos no residentes y sin
            // tramos dispersos).
            if f["state"] == "live"
                && f["resident"] == "false"
                && f.get("sparse").is_none()
                && f.get("init_size").is_none()
            {
                let size: u64 = f["size"].parse().unwrap();
                let want = want_extents(size, &runs(&f["runs"]), cluster, base);
                let got: Vec<(u64, u64, u64, u64)> = sectors
                    .iter()
                    .filter(|s| s["ruta_virtual"] == path && s["flujo"].is_empty())
                    .map(|s| {
                        let n = |c: &str| s[c].parse::<u64>().unwrap();
                        (
                            n("desplazamiento"),
                            n("longitud"),
                            n("lba_origen"),
                            n("sectores"),
                        )
                    })
                    .collect();
                assert_eq!(got, want, "{name}: {path}");
                checked[3] += 1;
                if want.len() > 1 {
                    checked[4] += 1;
                }
            }
        }
    }
    // Sobrescritos con los bytes reasignados: el hash es el de lo recuperado del manifiesto y va
    // en la columna de lo escrito, nunca en la del contenido.
    let m = manifest("ntfs_overwritten");
    let (_dir, list, _) = recover_with_reports(
        "ntfs_overwritten",
        None,
        &[
            "--category",
            "borrado",
            "--include-overwritten",
            "--include-reallocated-bytes",
        ],
    );
    let mut over = 0;
    for (f, _) in m.files.iter().filter(|(f, _)| f["state"] == "overwritten") {
        let r = list
            .iter()
            .find(|r| r["ruta_virtual"] == f["path"] && r["flujo"].is_empty())
            .unwrap();
        assert_eq!(r["ambito_hash"], "escrito_con_relleno");
        assert!(r["sha256_contenido"].is_empty());
        assert_eq!(r["sha256_escrito_con_relleno"], f["recovered_sha256"]);
        over += 1;
    }
    assert!(over >= 3, "{over}");
    assert!(
        checked[0] >= 200
            && checked[1] >= 1
            && checked[2] >= 2
            && checked[3] >= 150
            && checked[4] >= 4,
        "{checked:?}"
    );
}
