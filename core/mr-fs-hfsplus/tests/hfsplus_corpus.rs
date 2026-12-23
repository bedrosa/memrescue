//! Corpus HFS+/HFSX (#93): imágenes de `mkfs.hfsplus` (hfsprogs) rellenadas con el controlador
//! hfsplus de Linux y comparadas con The Sleuth Kit.
//!
//! Se ejecuta en el workflow `hfsplus-corpus.yml` (ejecutor Linux desechable) con
//! `cargo test -p mr-fs-hfsplus --test hfsplus_corpus -- --ignored` y las variables
//! `MR_HFSPLUS_CORPUS` (directorio de las imágenes) y `MR_HFSPLUS_MANIFESTS` (manifiestos de
//! `build_manifests.py`, con el intent del generador).
//!
//! Por cada imagen: TSK la reconoce como HFS; el lector la abre sin anomalías sospechosas; cada
//! fichero, directorio y enlace simbólico vivo de TSK existe vivo en la misma ruta con el mismo
//! tipo; los ficheros vivos tienen el tamaño y el SHA-256 del generador (o los de TSK si el
//! generador no los conoce), leídos enteros y sin tramos dudosos; no hay vivos de más; y cada
//! borrado «limpio» del generador que el lector encuentre con su tamaño original y recuperabilidad
//! `full` o `likely` tiene su contenido original.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use mr_fs_hfsplus::{
    CatalogEntry, CopyPolicy, ForkKind, HfsVolume, OpenOptions, Recoverability, Severity, ROOT_ID,
};
use mr_io::{BlockDevice, ImageFile};
use sha2::{Digest, Sha256};

struct Hasher(Sha256);

impl std::io::Write for Hasher {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// SHA-256 del fork de datos (o del contenido comprimido), recuperabilidad y si se leyó entero
/// sin tramos dudosos ni problemas.
fn sha(vol: &HfsVolume, e: &CatalogEntry) -> (String, u64, Option<Recoverability>, bool) {
    let c = vol.content(e, ForkKind::Data).unwrap();
    let mut h = Hasher(Sha256::new());
    let r = vol.copy(&c, CopyPolicy::default(), &mut h).unwrap();
    (
        hex::encode(h.0.finalize()),
        c.size(),
        c.recoverability(),
        c.issue_codes().is_empty() && r.untrusted_bytes() == 0,
    )
}

struct Intent {
    sha: String,
    state: String,
    size: u64,
}

#[test]
#[ignore = "necesita el corpus HFS+ generado (workflow hfsplus-corpus.yml)"]
fn corpus_matches_the_sleuth_kit() {
    let images = PathBuf::from(std::env::var_os("MR_HFSPLUS_CORPUS").expect("MR_HFSPLUS_CORPUS"));
    let manifests =
        PathBuf::from(std::env::var_os("MR_HFSPLUS_MANIFESTS").expect("MR_HFSPLUS_MANIFESTS"));
    let mut errors: Vec<String> = Vec::new();
    let mut names: Vec<PathBuf> = std::fs::read_dir(&manifests)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.extension().is_some_and(|x| x == "tsv")
                && !p.to_string_lossy().ends_with(".intent.tsv")
        })
        .collect();
    names.sort();
    assert!(
        !names.is_empty(),
        "sin manifiestos en {}",
        manifests.display()
    );
    for m in names {
        let stem = m.file_stem().unwrap().to_string_lossy().into_owned();
        let img = images.join(format!("{stem}.img"));
        let dev: Arc<dyn BlockDevice> = Arc::new(ImageFile::open(&img, 512).unwrap());
        let vol = HfsVolume::open(dev, OpenOptions::default()).unwrap();
        let mut err = |e: String| errors.push(format!("{stem}: {e}"));

        let intent_text =
            std::fs::read_to_string(manifests.join(format!("{stem}.intent.tsv"))).unwrap();
        let intent: HashMap<&str, Intent> = intent_text
            .lines()
            .map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                (
                    f[0],
                    Intent {
                        sha: f[1].to_string(),
                        state: f[2].to_string(),
                        size: f[4].parse().unwrap(),
                    },
                )
            })
            .collect();

        let text = std::fs::read_to_string(&m).unwrap();
        let mut lines = text.lines();
        let fs = lines
            .next()
            .unwrap()
            .split('\t')
            .nth(1)
            .unwrap()
            .to_string();
        if !fs.contains("HFS") {
            err(format!("TSK da el tipo {fs}"));
        }
        let info = vol.info();
        let codes: Vec<_> = info.anomalies.iter().map(|a| a.code()).collect();
        println!(
            "{stem}: {} ({:?}), bloque {}, anomalías {codes:?}",
            fs,
            vol.header().flavor,
            vol.header().block_size
        );
        for a in &info.anomalies {
            if a.severity() == Severity::Suspicious {
                err(format!("anomalía sospechosa {}", a.code()));
            }
        }

        let mut all: Vec<(String, CatalogEntry)> = Vec::new();
        let summary = vol
            .walk(ROOT_ID, "", true, &mut |it| {
                all.push((it.path.clone(), it.entry.clone()));
                true
            })
            .unwrap()
            .unwrap();
        for (p, issue) in &summary.problems {
            err(format!("{p}: problema de listado {}", issue.code()));
        }
        let live: HashMap<&str, &CatalogEntry> = all
            .iter()
            .filter(|(_, e)| !e.is_deleted() && !e.is_synthetic())
            .map(|(p, e)| (p.as_str(), e))
            .collect();

        let mut tsk_live = HashSet::new();
        let mut checked = 0;
        for line in lines {
            let f: Vec<&str> = line.split('\t').collect();
            let (kind, size, tsk_sha, path) = (f[0], f[1], f[2], f[3]);
            tsk_live.insert(path.to_string());
            let Some(e) = live.get(path) else {
                err(format!("{path}: TSK lo ve vivo y el lector no"));
                continue;
            };
            let our_kind = if e.is_dir() {
                "d"
            } else if e.is_symlink() {
                "l"
            } else {
                "r"
            };
            if our_kind != kind {
                err(format!("{path}: tipo {our_kind} y TSK {kind}"));
                continue;
            }
            if kind != "d" {
                let (want_sha, want_size) = match intent.get(path) {
                    Some(i) if i.state == "live" || i.state == "symlink" => {
                        (i.sha.clone(), i.size.to_string())
                    }
                    _ => (tsk_sha.to_string(), size.to_string()),
                };
                let (s, n, _, complete) = sha(&vol, e);
                if n.to_string() != want_size {
                    err(format!("{path}: tamaño {n}, se esperaba {want_size}"));
                }
                if s != want_sha || !complete {
                    err(format!("{path}: contenido distinto o incompleto"));
                }
            }
            checked += 1;
        }
        // Lo que TSK no lista (TSK no muestra el contenido de la carpeta de los enlaces duros) se
        // contrasta con la intención del generador.
        let mut intent_only = 0;
        for (p, i) in &intent {
            if i.state != "live" && i.state != "symlink" {
                continue;
            }
            let Some(e) = live.get(p) else {
                err(format!(
                    "{p}: el generador lo dejó vivo y el lector no lo ve"
                ));
                continue;
            };
            if tsk_live.contains(*p) {
                continue;
            }
            intent_only += 1;
            if e.is_symlink() != (i.state == "symlink") || e.is_dir() {
                err(format!("{p}: tipo distinto del del generador"));
                continue;
            }
            let (s, n, _, complete) = sha(&vol, e);
            if s != i.sha || n != i.size || !complete {
                err(format!(
                    "{p}: contenido distinto del del generador o incompleto"
                ));
            }
        }
        for (p, e) in &live {
            let known = tsk_live.contains(*p)
                || intent.contains_key(p)
                || (e.is_dir() && intent.keys().any(|k| k.starts_with(&format!("{p}/"))));
            if !known {
                err(format!(
                    "{p}: el lector lo ve vivo y ni TSK ni el generador"
                ));
            }
        }

        // Borrados «limpios» del generador: si aparecen con su tamaño y se dan por recuperables,
        // su contenido debe ser el original.
        let (mut found, mut matched) = (0, 0);
        for (p, e) in all.iter().filter(|(_, e)| e.is_deleted() && !e.is_dir()) {
            let tail = p.rsplit('/').next().unwrap_or_default();
            let Some((_, want)) = intent
                .iter()
                .find(|(ip, i)| i.state == "deleted_clean" && ip.rsplit('/').next() == Some(tail))
            else {
                continue;
            };
            found += 1;
            let (s, n, rec, _) = sha(&vol, e);
            let trusted = matches!(rec, Some(Recoverability::Full | Recoverability::Likely));
            println!(
                "  borrado {p}: {n} B (generador {} B), {:?}, origen {:?}",
                want.size,
                rec,
                e.deleted.as_ref().map(|d| d.origin.code())
            );
            if trusted && n == want.size {
                if s != want.sha {
                    err(format!(
                        "{p}: borrado recuperable con su tamaño y otro contenido"
                    ));
                } else {
                    matched += 1;
                }
            }
        }
        let clean = intent
            .values()
            .filter(|i| i.state == "deleted_clean")
            .count();
        println!(
            "{stem}: {checked} entradas vivas comprobadas con TSK y {intent_only} solo con el \
             generador, {} recorridas; borrados limpios {clean}, \
             encontrados {found}, con contenido original {matched}",
            all.len()
        );
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}
