//! Lector EWF-E01 contra el corpus generado con ewfacquire en un ejecutor Linux desechable
//! (workflow `ewf-corpus.yml`, issue #97, ADR-041).
//!
//! El corpus se toma de `MR_EWF_CORPUS` (artefacto `ewf-corpus` descargado: `manifest.txt`,
//! `inputs/`, `images/`, `damaged/`). Sin esa variable la prueba no hace nada (la CI general no
//! tiene el corpus); con ella exige encontrar todos los casos. Comprobaciones:
//! - Imágenes válidas: lectura completa byte a byte igual a la entrada (que ewfexport también
//!   reprodujo), por el lector tolerante sin ningún sector no fiable, en ambos modos; tamaño y
//!   sector; MD5 y SHA-1 almacenados iguales a los de la entrada y verificados; metadatos del caso;
//!   un conjunto de varios segmentos abierto como fichero suelto da `ExternalReference`.
//! - Variantes dañadas (situadas por un lector Python independiente): exactamente los sectores de
//!   los trozos dañados o perdidos son `Unreadable`; el resto, igual a la entrada; los hashes quedan
//!   como no verificables; la tabla dañada con `table2` intacta se lee entera en modo estricto;
//!   segmentos fuera de orden y volumen dañado se rechazan.

use mr_image::ewf::{open_ewf, AnomalyKind, HashOutcome};
use mr_image::{open_image, open_split, OpenOptions, OpenedImage};
use mr_io::resilient::{read_range, OnError, ReadPolicy};
use mr_io::{BlockDevice, ImageFormat, IoError, SectorState};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

type Case = BTreeMap<String, String>;

fn manifest(root: &Path) -> Vec<(String, Case)> {
    let text = std::fs::read_to_string(root.join("manifest.txt")).expect("manifest.txt");
    let mut out: Vec<(String, Case)> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push((name.to_string(), Case::new()));
        } else if let Some((k, v)) = line.split_once('=') {
            out.last_mut()
                .expect("clave fuera de sección")
                .1
                .insert(k.to_string(), v.to_string());
        }
    }
    out
}

fn files(root: &Path, c: &Case) -> Vec<PathBuf> {
    c["files"].split(',').map(|f| root.join(f)).collect()
}

fn opts(tolerant: bool) -> OpenOptions {
    OpenOptions {
        tolerant,
        ..OpenOptions::default()
    }
}

fn open(files: &[PathBuf], tolerant: bool) -> mr_io::Result<OpenedImage> {
    if files.len() > 1 {
        open_split(&files[0], opts(tolerant))
    } else {
        open_image(&files[0], opts(tolerant))
    }
}

/// Lectura completa con el lector tolerante: (datos, estado de cada sector).
fn read_all(dev: &dyn BlockDevice) -> (Vec<u8>, Vec<SectorState>) {
    let policy = ReadPolicy {
        chunk_sectors: 256,
        on_error: OnError::FillAndContinue,
        ..ReadPolicy::default()
    };
    let mut data = Vec::new();
    let mut states = Vec::new();
    read_range(
        dev,
        0,
        dev.sector_count(),
        &policy,
        |_, d, s| {
            data.extend_from_slice(d);
            states.extend_from_slice(s);
            Ok(())
        },
        |_, _| true,
    )
    .expect("lectura tolerante");
    (data, states)
}

/// Comprueba que los sectores de los trozos `bad` (intervalo de trozos) son ilegibles y el resto
/// igual a `input`.
fn check_bad(
    dev: &dyn BlockDevice,
    input: &[u8],
    bad: &dyn Fn(u64) -> bool,
    chunk: u64,
    what: &str,
) {
    let (data, states) = read_all(dev);
    let ss = dev.sector_size() as u64;
    assert_eq!(data.len(), input.len(), "{what}: tamaño");
    let mut unreadable = 0;
    for (lba, st) in states.iter().enumerate() {
        let lba = lba as u64;
        let k = lba * ss / chunk;
        let r = (lba * ss) as usize..((lba + 1) * ss) as usize;
        if bad(k) {
            assert_eq!(
                *st,
                SectorState::Unreadable,
                "{what}: LBA {lba} (trozo {k})"
            );
            unreadable += 1;
        } else {
            assert_eq!(*st, SectorState::Read, "{what}: LBA {lba} (trozo {k})");
            assert!(data[r.clone()] == input[r], "{what}: LBA {lba} distinto");
        }
    }
    assert!(unreadable > 0, "{what}: ningún sector ilegible");
}

fn check_ok(root: &Path, name: &str, c: &Case) {
    let fs = files(root, c);
    let input = std::fs::read(root.join("inputs").join(format!("{}.raw", c["input"]))).unwrap();
    assert_eq!(
        hex::encode(Sha256::digest(&input)),
        c["sha256"],
        "{name}: entrada"
    );
    let bps: u32 = c["bytes_per_sector"].parse().unwrap();
    let spc: u32 = c["sectors_per_chunk"].parse().unwrap();
    for tolerant in [false, true] {
        let o = open(&fs, tolerant).unwrap_or_else(|e| panic!("{name}: apertura: {e}"));
        assert_eq!(o.format, ImageFormat::Ewf, "{name}");
        assert_eq!(o.device.size(), input.len() as u64, "{name}: tamaño");
        assert_eq!(o.device.sector_size(), bps, "{name}: sector");
        assert_eq!(o.discarded_blocks, tolerant.then_some(0), "{name}");
        let (data, states) = read_all(o.device.as_ref());
        assert!(
            states.iter().all(|s| *s == SectorState::Read),
            "{name}: estados"
        );
        assert!(data == input, "{name}: contenido distinto de la entrada");
        // Lecturas desalineadas que cruzan trozos.
        let mut b = vec![0u8; 100_000];
        let at = (input.len() - b.len()) as u64 / 3 + 7;
        o.device.read_at(at, &mut b).unwrap();
        assert!(b[..] == input[at as usize..at as usize + b.len()], "{name}");
        if !tolerant {
            println!("{name}: {}", o.description);
        }
    }
    let img = open_ewf(&fs[0], opts(false), fs.len() > 1).unwrap();
    let i = img.info();
    assert_eq!(i.segments as usize, fs.len(), "{name}: segmentos");
    assert_eq!(i.sectors_per_chunk, spc, "{name}");
    assert_eq!(
        i.stored_md5.map(hex::encode).as_deref(),
        Some(c["md5"].as_str()),
        "{name}: MD5"
    );
    if c["digest"] == "sha1" {
        assert_eq!(
            i.stored_sha1.map(hex::encode).as_deref(),
            Some(c["sha1"].as_str()),
            "{name}"
        );
    }
    assert_eq!(
        i.metadata_value("c"),
        Some(c["case_number"].as_str()),
        "{name}: caso"
    );
    assert_eq!(
        i.metadata_value("n"),
        Some(c["evidence_number"].as_str()),
        "{name}"
    );
    assert_eq!(
        i.metadata_value("e"),
        Some(c["examiner"].as_str()),
        "{name}"
    );
    assert!(
        i.metadata_value("p").is_none(),
        "{name}: hash de contraseña"
    );
    assert!(
        i.anomalies
            .iter()
            .all(|a| a.kind.severity() != mr_image::ewf::Severity::DataLoss),
        "{name}: {:?}",
        i.anomalies
    );
    let check = img.verify_stored_hashes(&mut |_, _| true).unwrap();
    assert!(check.verified(), "{name}: {check:?}");
    assert!(matches!(check.md5, HashOutcome::Match { .. }), "{name}");
    if fs.len() > 1 {
        match open_image(&fs[0], opts(false)) {
            Err(IoError::ExternalReference { reference, .. }) => {
                assert!(reference.ends_with("E02"), "{name}: {reference}")
            }
            r => panic!("{name}: segmento suelto: {:?}", r.map(|o| o.description)),
        }
    }
}

fn check_damaged(root: &Path, name: &str, c: &Case, inputs: &BTreeMap<String, Case>) {
    let fs = files(root, c);
    let src = &inputs[&c["from"]];
    let input = std::fs::read(root.join("inputs").join(format!("{}.raw", src["input"]))).unwrap();
    let chunk = src["sectors_per_chunk"].parse::<u64>().unwrap()
        * src["bytes_per_sector"].parse::<u64>().unwrap();
    let strict = open(&fs, false);
    let tolerant = open(&fs, true);
    match c["kind"].as_str() {
        "bad_chunks" => {
            let k: u64 = c["bad_chunks"].parse().unwrap();
            for o in [strict.unwrap(), tolerant.unwrap()] {
                check_bad(o.device.as_ref(), &input, &|x| x == k, chunk, name);
            }
            let check = open_ewf(&fs[0], opts(false), false)
                .unwrap()
                .verify_stored_hashes(&mut |_, _| true)
                .unwrap();
            assert!(
                matches!(check.md5, HashOutcome::Unverifiable { .. }),
                "{name}"
            );
            assert_eq!(check.first_unreadable_chunks, vec![k], "{name}");
        }
        "mirror" => {
            let o = strict.unwrap_or_else(|e| panic!("{name}: {e}"));
            let (data, states) = read_all(o.device.as_ref());
            assert!(
                states.iter().all(|s| *s == SectorState::Read) && data == input,
                "{name}"
            );
            let i = open_ewf(&fs[0], opts(false), false).unwrap();
            assert!(
                i.info()
                    .anomalies
                    .iter()
                    .any(|a| a.kind == AnomalyKind::TableFromMirror),
                "{name}"
            );
        }
        "lost_table" => {
            assert!(
                matches!(strict, Err(IoError::Corrupt { .. })),
                "{name}: {:?}",
                strict.err()
            );
            let (a, n) = c["lost_chunks"].split_once(':').unwrap();
            let (a, n): (u64, u64) = (a.parse().unwrap(), n.parse().unwrap());
            let o = tolerant.unwrap();
            check_bad(
                o.device.as_ref(),
                &input,
                &|x| x >= a && x < a + n,
                chunk,
                name,
            );
        }
        "lost_tail" | "missing_segment" => {
            let e = strict.err().unwrap();
            if c["kind"] == "missing_segment" {
                assert!(
                    matches!(e, IoError::ExternalReference { .. }),
                    "{name}: {e}"
                );
            } else {
                assert!(matches!(e, IoError::Corrupt { .. }), "{name}: {e}");
            }
            let first: u64 = c["first_lost_chunk"].parse().unwrap();
            let o = tolerant.unwrap();
            assert!(o.description.contains("modo tolerante"), "{name}");
            check_bad(o.device.as_ref(), &input, &|x| x >= first, chunk, name);
        }
        "wrong_order" => {
            for r in [strict, tolerant] {
                assert!(
                    matches!(r, Err(IoError::ExternalMismatch { .. })),
                    "{name}: {:?}",
                    r.err()
                );
            }
        }
        "critical" => {
            for r in [strict, tolerant] {
                assert!(
                    matches!(r, Err(IoError::Corrupt { .. })),
                    "{name}: {:?}",
                    r.err()
                );
            }
        }
        k => panic!("{name}: tipo desconocido {k}"),
    }
    println!("{name}: {} correcto", c["kind"]);
}

#[test]
#[ignore = "necesita el corpus EWF (MR_EWF_CORPUS, workflow ewf-corpus.yml)"]
fn ewf_reader_matches_the_ewfacquire_corpus() {
    let Some(root) = std::env::var_os("MR_EWF_CORPUS").map(PathBuf::from) else {
        println!("omitida: MR_EWF_CORPUS no está definido");
        return;
    };
    let cases = manifest(&root);
    let ok: BTreeMap<String, Case> = cases
        .iter()
        .filter(|(_, c)| c["kind"] == "ok")
        .cloned()
        .collect();
    assert!(ok.len() >= 15, "faltan casos válidos: {}", ok.len());
    assert!(cases.len() - ok.len() >= 8, "faltan variantes dañadas");
    for (name, c) in &cases {
        if c["kind"] == "ok" {
            check_ok(&root, name, c);
        } else {
            check_damaged(&root, name, c, &ok);
        }
    }
}
