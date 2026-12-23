//! Corpus Ext (#92): imágenes de `mke2fs -d` y `debugfs` comparadas con The Sleuth Kit y debugfs.
//!
//! Se ejecuta en el workflow `ext-corpus.yml` (ejecutor Linux desechable) con
//! `cargo test -p mr-fs-ext --test ext_corpus -- --ignored` y las variables `MR_EXT_CORPUS`
//! (directorio de las imágenes) y `MR_EXT_MANIFESTS` (manifiestos de `build_manifests.py`).
//!
//! Por cada imagen: la variante (ext2/ext3/ext4) es la del nombre de la imagen; no hay anomalías
//! sospechosas ni inválidas; cada fichero, directorio y enlace vivo de TSK existe vivo en la misma
//! ruta con el mismo tipo y, los ficheros, con el mismo tamaño y SHA-256 (mapa completo); no hay
//! vivos de más; cada borrado de TSK aparece borrado en la misma ruta; cada borrado limpio del
//! generador se recupera con su SHA-256 original y recuperabilidad `full`; y cada inodo de
//! `debugfs lsdel` está en el examen de inodos borrados.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use mr_fs_ext::{
    CopyPolicy, DirEntry, ExtVolume, FileType, NoObserver, OpenOptions, Recoverability, Severity,
    ROOT_INO,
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

/// SHA-256, recuperabilidad, si es íntegro y número de extents.
fn sha(vol: &ExtVolume, e: &DirEntry) -> (String, Option<Recoverability>, bool, usize) {
    let l = vol.entry_layout(e).unwrap();
    let mut h = Hasher(Sha256::new());
    let r = vol.copy(&l, CopyPolicy::default(), &mut h).unwrap();
    (
        hex::encode(h.0.finalize()),
        l.recoverability,
        l.issues.is_empty() && r.untrusted_bytes() == 0,
        l.extents.len(),
    )
}

fn kind_of(e: &DirEntry) -> &'static str {
    match e.file_type() {
        FileType::Regular => "r",
        FileType::Directory => "d",
        FileType::Symlink => "l",
        _ => "o",
    }
}

#[test]
#[ignore = "necesita el corpus Ext generado (workflow ext-corpus.yml)"]
fn corpus_matches_the_sleuth_kit_and_debugfs() {
    let images = PathBuf::from(std::env::var_os("MR_EXT_CORPUS").expect("MR_EXT_CORPUS"));
    let manifests = PathBuf::from(std::env::var_os("MR_EXT_MANIFESTS").expect("MR_EXT_MANIFESTS"));
    let mut checked = 0;
    let mut recovered = 0;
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
        let vol = ExtVolume::open(dev, OpenOptions::default()).unwrap();
        let mut err = |e: String| errors.push(format!("{stem}: {e}"));
        let info = vol.info();
        let want_kind = stem.split('_').next().unwrap();
        if info.sb.kind() != want_kind {
            err(format!(
                "variante {} y se esperaba {want_kind}",
                info.sb.kind()
            ));
        }
        if info.groups_ok != info.sb.group_count {
            err(format!(
                "{} de {} descriptores válidos",
                info.groups_ok, info.sb.group_count
            ));
        }
        let serious: Vec<_> = info
            .anomalies
            .iter()
            .filter(|a| a.severity() >= Severity::Suspicious)
            .map(|a| a.code())
            .collect();
        if !serious.is_empty() {
            err(format!("anomalías: {serious:?}"));
        }
        let text = std::fs::read_to_string(&m).unwrap();
        let mut lines = text.lines();
        let tsk_type = lines
            .next()
            .unwrap()
            .split('\t')
            .nth(1)
            .unwrap()
            .to_string();
        let lsdel: Vec<u32> = lines
            .next()
            .unwrap()
            .split('\t')
            .nth(1)
            .unwrap_or("")
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().unwrap())
            .collect();
        let mut all: Vec<(String, DirEntry)> = Vec::new();
        let walk = vol
            .walk(ROOT_INO, "", true, &mut |it| {
                all.push((it.path.clone(), it.entry.clone()));
                true
            })
            .unwrap()
            .unwrap();
        if !walk.problems.is_empty() || walk.truncated || walk.cycles > 0 {
            let p: Vec<String> = walk
                .problems
                .iter()
                .flat_map(|p| p.issues.iter().map(move |i| format!("{}: {i}", p.path)))
                .collect();
            // Los directorios borrados pueden tener bloques reutilizados: solo se informa.
            eprintln!("{stem}: problemas del recorrido: {p:?}");
        }
        let live: HashMap<&str, &DirEntry> = all
            .iter()
            .filter(|(_, e)| !e.is_deleted())
            .map(|(p, e)| (p.as_str(), e))
            .collect();
        let mut tsk_live = HashSet::new();
        let mut max_extents = 0;
        for line in lines {
            let f: Vec<&str> = line.split('\t').collect();
            let (kind, deleted, size, tsk_sha, path) = (f[0], f[1] == "1", f[2], f[3], f[6]);
            if !deleted {
                tsk_live.insert(path.to_string());
                let Some(e) = live.get(path) else {
                    err(format!("{path}: TSK lo ve vivo y el lector no"));
                    continue;
                };
                if kind_of(e) != kind {
                    err(format!("{path}: tipo {} y TSK {kind}", kind_of(e)));
                }
                if kind == "r" {
                    if e.size().to_string() != size {
                        err(format!("{path}: tamaño {} y TSK {size}", e.size()));
                    }
                    let (s, _, complete, n) = sha(&vol, e);
                    max_extents = max_extents.max(n);
                    if s != tsk_sha || !complete {
                        err(format!("{path}: contenido distinto o incompleto"));
                    }
                }
                checked += 1;
                continue;
            }
            if kind == "o" {
                // TSK propone entradas borradas de tipo desconocido a partir de restos del hueco
                // (p. ej. en los nodos de un htree); el lector exige un tipo válido con `filetype`.
                eprintln!("{stem}: {path}: borrado de tipo desconocido según TSK (no se exige)");
                continue;
            }
            let found = all
                .iter()
                .any(|(p, e)| e.is_deleted() && p == path && kind_of(e) == kind);
            if !found {
                err(format!("{path}: TSK lo ve borrado ({kind}) y el lector no"));
            }
            checked += 1;
        }
        for p in live.keys() {
            if !tsk_live.contains(*p) {
                err(format!("{p}: vivo en el lector y no en TSK"));
            }
        }
        // Borrados limpios del generador: contenido original y recuperabilidad completa.
        let intent_text =
            std::fs::read_to_string(manifests.join(format!("{stem}.intent.tsv"))).unwrap();
        for line in intent_text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f[2] != "deleted_clean" {
                continue;
            }
            let Some((_, e)) = all
                .iter()
                .find(|(p, e)| e.is_deleted() && p == f[0] && !e.is_dir())
            else {
                err(format!("{}: borrado limpio no encontrado", f[0]));
                continue;
            };
            let (s, rec, _, _) = sha(&vol, e);
            if s != f[1] || rec != Some(Recoverability::Full) {
                err(format!("{}: borrado limpio no recuperado ({rec:?})", f[0]));
            } else {
                recovered += 1;
            }
        }
        // Inodos borrados de debugfs lsdel.
        let scan = vol.deleted_inodes(&NoObserver).unwrap().unwrap();
        let ours: HashSet<u32> = scan.inodes.iter().map(|d| d.ino).collect();
        for i in &lsdel {
            if !ours.contains(i) {
                err(format!("inodo {i}: lsdel lo da borrado y el examen no"));
            }
        }
        eprintln!(
            "{stem}: {} (TSK: {tsk_type}), {} entradas, {} inodos borrados (lsdel {}), hasta {max_extents} tramos por fichero",
            info.sb.kind(),
            all.len(),
            ours.len(),
            lsdel.len()
        );
    }
    eprintln!("{checked} entradas comparadas, {recovered} borrados limpios recuperados");
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    assert!(checked > 0 && recovered > 0);
}
