//! Corpus sintético de la búsqueda RAW (INV-02 §9.1) contra el oráculo independiente (§9.2,
//! punto 1): el generador `tests/generators/gen_raw_corpus.py` construye los ficheros con la
//! biblioteca estándar de Python (zlib, zipfile, wave y estructuras escritas a mano según cada
//! especificación) y escribe en el manifiesto la verdad de cada uno (posición, longitud, SHA-256,
//! marca y estado esperados), los sectores ilegibles y los inicios que no deben dar resultado.
//!
//! Requiere Python 3 en el PATH (`python` o `python3`), como el resto de generadores del
//! repositorio en la CI.

use mr_io::{FaultyDevice, MemDevice};
use mr_raw::{scan, Granularity, Library, NoObserver, ScanOptions, ScanStatus};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Command;

struct Expected {
    ty: String,
    ext: String,
    offset: u64,
    length: u64,
    sha: String,
    mark: String,
    state: String,
    fragmented: bool,
    modes: String,
}

struct Corpus {
    data: Vec<u8>,
    bad: Vec<u64>,
    files: Vec<Expected>,
    absent: Vec<(u64, String)>,
}

fn generate() -> (tempfile::TempDir, Corpus) {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let script = repo.join("tests/generators/gen_raw_corpus.py");
    let dir = tempfile::tempdir().unwrap();
    let run = |exe: &str| {
        Command::new(exe)
            .args(["-I", "-X", "utf8"])
            .arg(&script)
            .arg(dir.path())
            .output()
    };
    let out = run("python")
        .or_else(|_| run("python3"))
        .expect("se necesita Python 3 en el PATH para generar el corpus RAW");
    assert!(
        out.status.success(),
        "el generador falló: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest = std::fs::read_to_string(dir.path().join("raw_corpus.tsv")).unwrap();
    let mut c = Corpus {
        data: Vec::new(),
        bad: Vec::new(),
        files: Vec::new(),
        absent: Vec::new(),
    };
    for line in manifest.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f[0] {
            "image" => {
                assert_eq!(f[2], "512");
                c.data = std::fs::read(dir.path().join(f[1])).unwrap();
            }
            "bad" => c.bad.push(f[1].parse().unwrap()),
            "file" => c.files.push(Expected {
                ty: f[1].into(),
                ext: f[2].into(),
                offset: f[3].parse().unwrap(),
                length: f[4].parse().unwrap(),
                sha: f[5].into(),
                mark: f[6].into(),
                state: f[7].into(),
                fragmented: f[8] == "1",
                modes: f[9].into(),
            }),
            "absent" => c.absent.push((f[1].parse().unwrap(), f[3].into())),
            other => panic!("línea de manifiesto desconocida: {other}"),
        }
    }
    (dir, c)
}

fn device(c: &Corpus) -> FaultyDevice<MemDevice> {
    FaultyDevice::new(MemDevice::new(c.data.clone(), 512).unwrap()).with_bad(c.bad.iter().copied())
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn check(c: &Corpus, mode: Granularity) {
    let mname = mode.name();
    let dev = device(c);
    let opts = ScanOptions {
        granularity: mode,
        ..ScanOptions::default()
    };
    let r = scan(&dev, &Library::builtin(), &opts, &NoObserver).unwrap();
    assert_eq!(r.status, ScanStatus::Complete);
    let mut expected_offsets = Vec::new();
    for e in &c.files {
        let found = r.findings.iter().find(|f| f.offset == e.offset);
        if !e.modes.split(',').any(|m| m == mname) {
            assert!(
                found.is_none(),
                "[{mname}] no debía encontrarse {} en {}",
                e.ty,
                e.offset
            );
            continue;
        }
        expected_offsets.push(e.offset);
        let f = found.unwrap_or_else(|| panic!("[{mname}] falta {} en {}", e.ty, e.offset));
        let ctx = format!("[{mname}] {} en {}: {f:?}", e.ty, e.offset);
        assert_eq!(f.type_id, e.ty, "{ctx}");
        assert_eq!(f.extension, e.ext, "{ctx}");
        assert_eq!(f.length, e.length, "{ctx}");
        assert_eq!(f.mark.name(), e.mark, "{ctx}");
        assert_eq!(f.data_state.name(), e.state, "{ctx}");
        assert_eq!(f.probably_fragmented, e.fragmented, "{ctx}");
        if e.sha != "-" {
            let bytes = &c.data[f.offset as usize..f.end() as usize];
            assert_eq!(sha(bytes), e.sha, "{ctx}");
        }
        if e.state == "parcial" {
            assert!(f.untrusted_bytes > 0 && f.unreadable_at.is_some(), "{ctx}");
        } else {
            assert_eq!(f.untrusted_bytes, 0, "{ctx}");
        }
    }
    for (off, modes) in &c.absent {
        if modes.split(',').any(|m| m == mname) {
            assert!(
                r.findings.iter().all(|f| f.offset != *off),
                "[{mname}] resultado inesperado en {off}"
            );
        }
    }
    // Ningún resultado de más (precisión 100 % sobre el corpus).
    let mut got: Vec<u64> = r.findings.iter().map(|f| f.offset).collect();
    got.sort_unstable();
    expected_offsets.sort_unstable();
    assert_eq!(
        got, expected_offsets,
        "[{mname}] resultados distintos de la verdad"
    );
    // Sectores ilegibles: la cabecera ilegible cuenta como inicio no verificable.
    assert!(r.stats.unverifiable_starts >= 1);
    assert_eq!(r.stats.untrusted_sectors, c.bad.len() as u64);
}

#[test]
fn sector_mode_matches_the_generator_truth() {
    let (_d, c) = generate();
    check(&c, Granularity::Sector);
}

#[test]
fn byte_mode_matches_the_generator_truth_and_finds_unaligned_files() {
    let (_d, c) = generate();
    check(&c, Granularity::Byte);
}

#[test]
fn embedded_option_reports_the_exif_thumbnail_as_a_child() {
    let (_d, c) = generate();
    let dev = device(&c);
    let opts = ScanOptions {
        granularity: Granularity::Byte,
        embedded: true,
        ..ScanOptions::default()
    };
    let r = scan(&dev, &Library::builtin(), &opts, &NoObserver).unwrap();
    let jpeg = c.files.iter().find(|e| e.ty == "jpeg").unwrap().offset;
    let child = r
        .findings
        .iter()
        .find(|f| f.parent == Some(jpeg))
        .expect("miniatura Exif como hija");
    assert_eq!(child.type_id, "jpeg");
    assert!(child.name.contains("_en_raw_"));
    assert!(child.offset > jpeg && child.end() < jpeg + 6718);
    // Sin la opción, la miniatura no aparece (no es un fichero independiente).
    let plain = scan(
        &dev,
        &Library::builtin(),
        &ScanOptions {
            granularity: Granularity::Byte,
            ..ScanOptions::default()
        },
        &NoObserver,
    )
    .unwrap();
    assert!(plain.findings.iter().all(|f| f.parent.is_none()));
}

#[test]
fn results_are_deterministic_and_independent_of_the_cache_size() {
    let (_d, c) = generate();
    let dev = device(&c);
    let a = scan(
        &dev,
        &Library::builtin(),
        &ScanOptions::default(),
        &NoObserver,
    )
    .unwrap();
    let b = scan(
        &dev,
        &Library::builtin(),
        &ScanOptions {
            page_bytes: 4096,
            cache_pages: 2,
            ..ScanOptions::default()
        },
        &NoObserver,
    )
    .unwrap();
    assert_eq!(a.findings, b.findings);
}
