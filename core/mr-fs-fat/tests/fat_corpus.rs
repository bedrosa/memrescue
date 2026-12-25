//! Corpus FAT (#85): imágenes de `mkfs.fat` y mtools comparadas con The Sleuth Kit.
//!
//! Se ejecuta en el workflow `fat-corpus.yml` (ejecutor Linux desechable) con
//! `cargo test -p mr-fs-fat --test fat_corpus -- --ignored` y las variables `MR_FAT_CORPUS`
//! (directorio de las imágenes) y `MR_FAT_MANIFESTS` (manifiestos de `build_manifests.py`).
//!
//! Por cada imagen: el tipo de FAT coincide con `fsstat`; cada fichero y directorio vivo de TSK
//! existe vivo en la misma ruta con el mismo tamaño y el mismo SHA-256 (cadena completa, sin
//! anomalías); no hay vivos de más; cada borrado de TSK aparece borrado en la misma ruta (con el
//! primer carácter desconocido si no tiene nombre largo); y cada borrado «limpio» del generador se
//! recupera con su SHA-256 original y recuperabilidad `full` o `likely` (`unknown` si es FAT32 y su
//! clúster inicial pudo perder la palabra alta).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use mr_fs_fat::{CopyPolicy, DirEntry, DirRef, FatVolume, OpenOptions, Recoverability};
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

fn sha(vol: &FatVolume, e: &DirEntry) -> (String, Option<Recoverability>, bool) {
    let l = vol.layout(e).unwrap();
    let mut h = Hasher(Sha256::new());
    let r = vol.copy(&l, CopyPolicy::default(), &mut h).unwrap();
    (
        hex::encode(h.0.finalize()),
        l.recoverability,
        l.issues.is_empty() && r.untrusted_bytes() == 0,
    )
}

/// `true` si `ours` es la ruta `theirs` salvo, en los componentes de `ours` que empiezan por `_`
/// (borrados sin nombre largo), el primer carácter.
fn same_but_first_char(ours: &str, theirs: &str) -> bool {
    let a: Vec<&str> = ours.split('/').collect();
    let b: Vec<&str> = theirs.split('/').collect();
    a.len() == b.len()
        && a.iter().zip(&b).all(|(x, y)| {
            x == y
                || (x.starts_with('_')
                    && x.chars().count() == y.chars().count()
                    && x.chars().skip(1).eq(y.chars().skip(1)))
        })
}

#[test]
#[ignore = "necesita el corpus FAT generado (workflow fat-corpus.yml)"]
fn corpus_matches_the_sleuth_kit() {
    let images = PathBuf::from(std::env::var_os("MR_FAT_CORPUS").expect("MR_FAT_CORPUS"));
    let manifests = PathBuf::from(std::env::var_os("MR_FAT_MANIFESTS").expect("MR_FAT_MANIFESTS"));
    let mut checked = 0;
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
        let vol = FatVolume::open(dev, OpenOptions::default()).unwrap();
        let mut err = |e: String| errors.push(format!("{stem}: {e}"));
        let text = std::fs::read_to_string(&m).unwrap();
        let mut lines = text.lines();
        let fs = lines
            .next()
            .unwrap()
            .split('\t')
            .nth(1)
            .unwrap()
            .to_string();
        if fs != vol.boot().fat_type.to_string() {
            err(format!("tipo {fs} y el lector da {}", vol.boot().fat_type));
        }
        let unexpected: Vec<_> = vol
            .info()
            .anomalies
            .iter()
            .filter(|a| a.code() != "sector_size_mismatch")
            .map(|a| a.code())
            .collect();
        if !unexpected.is_empty() {
            err(format!("anomalías: {unexpected:?}"));
        }
        let mut all: Vec<(String, DirEntry)> = Vec::new();
        vol.walk(DirRef::Root, "", true, &mut |it| {
            all.push((it.path.clone(), it.entry.clone()));
            true
        })
        .unwrap()
        .unwrap();
        let live: HashMap<&str, &DirEntry> = all
            .iter()
            .filter(|(_, e)| !e.is_deleted())
            .map(|(p, e)| (p.as_str(), e))
            .collect();
        let mut tsk_live = HashSet::new();
        for line in lines {
            let f: Vec<&str> = line.split('\t').collect();
            let (kind, deleted, size, tsk_sha, path) = (f[0], f[1] == "1", f[2], f[3], f[6]);
            if !deleted {
                tsk_live.insert(path.to_string());
                let Some(e) = live.get(path) else {
                    err(format!("{path}: TSK lo ve vivo y el lector no"));
                    continue;
                };
                if e.is_dir() != (kind == "d") {
                    err(format!("{path}: tipo distinto"));
                }
                if kind == "r" {
                    if e.size.to_string() != size {
                        err(format!("{path}: tamaño {} y TSK {size}", e.size));
                    }
                    let (s, _, complete) = sha(&vol, e);
                    if s != tsk_sha || !complete {
                        err(format!("{path}: contenido distinto o incompleto"));
                    }
                }
                checked += 1;
                continue;
            }
            let found = all.iter().find(|(p, e)| {
                e.is_deleted()
                    && e.is_dir() == (kind == "d")
                    && (p == path || same_but_first_char(p, path))
            });
            match found {
                None => err(format!("{path}: TSK lo ve borrado y el lector no")),
                Some((_, e)) => {
                    if kind == "r" && e.size.to_string() != size {
                        err(format!(
                            "{path}: tamaño del borrado {} y TSK {size}",
                            e.size
                        ));
                    }
                    checked += 1;
                }
            }
        }
        for p in live.keys() {
            if !tsk_live.contains(*p) {
                err(format!("{p}: el lector lo ve vivo y TSK no"));
            }
        }
        // Borrados limpios del generador: contenido original.
        let intent = std::fs::read_to_string(manifests.join(format!("{stem}.intent.tsv"))).unwrap();
        for line in intent.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f[2] != "deleted_clean" {
                continue;
            }
            let (path, orig) = (f[0], f[1]);
            let found = all.iter().find(|(p, e)| {
                e.is_deleted() && !e.is_dir() && (p == path || same_but_first_char(p, path))
            });
            match found {
                None => err(format!("{path}: borrado limpio no encontrado")),
                Some((_, e)) => {
                    let (s, rec, _) = sha(&vol, e);
                    if s != orig {
                        err(format!("{path}: borrado limpio con otro contenido"));
                    }
                    let doubtful =
                        e.size > 0 && vol.boot().start_high_word_doubtful(e.first_cluster);
                    let ok = if doubtful {
                        rec == Some(Recoverability::Unknown)
                    } else {
                        matches!(rec, Some(Recoverability::Full | Recoverability::Likely))
                    };
                    if !ok {
                        err(format!("{path}: recuperabilidad {rec:?}"));
                    }
                    checked += 1;
                }
            }
        }
        // Las copias de la FAT de mkfs.fat y mtools son idénticas.
        let cmp = vol
            .compare_fats(&mr_fs_fat::table::NoObserver)
            .unwrap()
            .unwrap();
        if cmp.differing_entries != 0 {
            err(format!(
                "{} entradas distintas entre FAT1 y FAT2",
                cmp.differing_entries
            ));
        }
        println!("{stem}: {} entradas del lector", all.len());
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    assert!(checked > 100, "solo {checked} comprobaciones");
    println!("{checked} comprobaciones");
}
