//! Corpus ISO9660 (#94): imágenes de xorriso y genisoimage comparadas con isoinfo y The Sleuth
//! Kit.
//!
//! Se ejecuta en el workflow `iso-corpus.yml` (ejecutor Linux desechable) con
//! `cargo test -p mr-fs-iso --test iso_corpus -- --ignored` y las variables `MR_ISO_CORPUS`
//! (directorio de las imágenes) y `MR_ISO_MANIFESTS` (manifiestos de `build_manifests.py`).
//!
//! Por cada imagen: identificador, tamaño, bloque, nivel Joliet, Rock Ridge, El Torito y número
//! de sesiones coinciden con `isoinfo -d` y `xorriso -toc`; el conjunto de rutas de cada espacio
//! de nombres coincide con `isoinfo -f` (ISO9660, `-R`, `-J`); cada fichero de TSK existe en el
//! espacio de nombres que TSK presenta con el mismo tamaño y SHA-256 (sin bytes no fiables); las
//! tablas de rutas coinciden con el árbol; y ninguna anomalía pasa de aviso.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_iso::{CopyPolicy, IsoVolume, Namespace, NoObserver, OpenOptions, Severity, TableWhich};
use mr_io::{BlockDevice, ImageFile};
use sha2::{Digest, Sha256};

/// `isoinfo -R` no aplica la reubicación de Rock Ridge (CL/RE): muestra los directorios profundos
/// bajo `/rr_moved`. Se acepta la diferencia si es solo esa: cada ruta que solo da isoinfo está
/// bajo `/rr_moved` y su cola aparece en su sitio original en el lector, y cada ruta que solo da
/// el lector es una de esas.
fn relocated_only(ns: Namespace, want: &BTreeSet<String>, got: &BTreeSet<String>) -> bool {
    if ns != Namespace::RockRidge {
        return false;
    }
    let tails: Vec<&str> = want
        .difference(got)
        .map(|p| p.strip_prefix("/rr_moved").filter(|t| t.starts_with('/')))
        .collect::<Option<_>>()
        .unwrap_or_default();
    let moved =
        |p: &String, t: &str| p.len() > t.len() && p.ends_with(t) && !p.starts_with("/rr_moved/");
    !tails.is_empty()
        && tails.iter().all(|t| got.iter().any(|p| moved(p, t)))
        && got
            .difference(want)
            .all(|p| tails.iter().any(|t| moved(p, t)))
}

/// Texto de un manifiesto (bytes no UTF-8 como U+FFFD, para que se vean en la diferencia).
fn read_text(p: impl AsRef<Path>) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(p)?).into_owned())
}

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

fn open(img: &Path, ns: Namespace) -> IsoVolume {
    let dev: Arc<dyn BlockDevice> = Arc::new(ImageFile::open(img, 512).unwrap());
    IsoVolume::open(
        dev,
        OpenOptions {
            namespace: ns,
            ..OpenOptions::default()
        },
    )
    .unwrap()
}

/// Rutas (ficheros y directorios) y entradas del árbol.
fn tree(v: &IsoVolume) -> HashMap<String, mr_fs_iso::DirEntry> {
    let mut m = HashMap::new();
    let s = v
        .walk(v.root(), "", &mut |it| {
            m.insert(it.path.clone(), it.entry.clone());
            true
        })
        .unwrap()
        .unwrap();
    assert_eq!(s.unreadable_sectors(), 0);
    assert_eq!(s.cycles, 0);
    m
}

#[test]
#[ignore = "necesita el corpus ISO9660 generado (workflow iso-corpus.yml)"]
fn corpus_matches_isoinfo_and_the_sleuth_kit() {
    let images = PathBuf::from(std::env::var_os("MR_ISO_CORPUS").expect("MR_ISO_CORPUS"));
    let manifests = PathBuf::from(std::env::var_os("MR_ISO_MANIFESTS").expect("MR_ISO_MANIFESTS"));
    let mut names: Vec<PathBuf> = std::fs::read_dir(&images)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "iso"))
        .collect();
    names.sort();
    assert!(names.len() >= 5, "pocas imágenes en {}", images.display());
    let mut errors: Vec<String> = Vec::new();
    let mut checked = 0usize;
    for img in names {
        let stem = img.file_stem().unwrap().to_string_lossy().into_owned();
        let mut err = |e: String| errors.push(format!("{stem}: {e}"));
        let info: HashMap<String, String> = read_text(manifests.join(format!("{stem}.info")))
            .unwrap()
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let v = open(&img, Namespace::Auto);
        let i = v.info();
        let p = i.primary.as_ref().expect("primario");
        if info.get("volume_id").map(String::as_str) != Some(p.volume_id.as_str()) {
            err(format!(
                "identificador {:?} e isoinfo {:?}",
                p.volume_id,
                info.get("volume_id")
            ));
        }
        if info.get("volume_size") != Some(&p.volume_space_size.to_string()) {
            err(format!(
                "tamaño {} e isoinfo {:?}",
                p.volume_space_size,
                info.get("volume_size")
            ));
        }
        if info.get("block_size") != Some(&p.block_size.to_string()) {
            err("tamaño de bloque distinto".into());
        }
        let jl = i
            .joliet
            .as_ref()
            .and_then(|j| j.joliet_level)
            .map(|l| l.to_string());
        if jl.as_ref() != info.get("joliet_level") {
            err(format!(
                "Joliet {jl:?} e isoinfo {:?}",
                info.get("joliet_level")
            ));
        }
        if i.rock_ridge.is_some() != info.contains_key("rock_ridge") {
            err(format!("Rock Ridge {}", i.rock_ridge.is_some()));
        }
        if i.boot.is_some() != info.contains_key("el_torito") {
            err(format!("El Torito {}", i.boot.is_some()));
        }
        if let Some(n) = info.get("sessions").filter(|n| *n != "0") {
            if i.sessions.len().to_string() != *n {
                err(format!(
                    "{} sesiones y xorriso -toc da {n}",
                    i.sessions.len()
                ));
            }
        }
        if let Some(s) = info.get("session_starts").filter(|s| !s.is_empty()) {
            let got: Vec<String> = i.sessions.iter().map(|x| x.start.to_string()).collect();
            if got.join(",") != *s {
                err(format!("sesiones en {got:?} y xorriso -toc en {s}"));
            }
        }
        let bad: Vec<String> = i
            .anomalies
            .iter()
            .filter(|a| a.severity() > Severity::Notice)
            .map(|a| format!("{} ({a})", a.code()))
            .collect();
        if !bad.is_empty() {
            err(format!("anomalías: {bad:?}"));
        }
        for (w, present) in [
            (TableWhich::Primary, true),
            (TableWhich::Joliet, i.joliet.is_some()),
        ] {
            if present {
                let c = v.check_path_tables(w, &NoObserver).unwrap().unwrap();
                if !c.consistent() {
                    err(format!("tabla de rutas {w:?}: {c:?}"));
                }
            }
        }
        // Rutas de cada espacio de nombres frente a isoinfo -f.
        let mut trees: Vec<(Namespace, HashMap<String, mr_fs_iso::DirEntry>)> = Vec::new();
        for (ns, file) in [
            (Namespace::Iso, "iso9660"),
            (Namespace::RockRidge, "rock_ridge"),
            (Namespace::Joliet, "joliet"),
        ] {
            let f = manifests.join(format!("{stem}.{file}.paths"));
            if !f.exists() {
                continue;
            }
            let want: BTreeSet<String> = read_text(&f)
                .unwrap()
                .lines()
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect();
            let t = tree(&open(&img, ns));
            let got: BTreeSet<String> = t.keys().cloned().collect();
            if got != want && !relocated_only(ns, &want, &got) {
                let a: Vec<_> = want.difference(&got).take(10).collect();
                let b: Vec<_> = got.difference(&want).take(10).collect();
                err(format!("{file}: solo isoinfo {a:?}; solo el lector {b:?}"));
            }
            checked += got.len();
            trees.push((ns, t));
        }
        // TSK: tamaño y contenido en el espacio de nombres que presenta.
        let rows: Vec<Vec<String>> = read_text(manifests.join(format!("{stem}.tsk.tsv")))
            .unwrap()
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.split('\t').map(String::from).collect())
            .collect();
        let ns_tree = trees
            .iter()
            .filter(|(_, t)| rows.iter().filter(|r| t.contains_key(&r[3])).count() == rows.len())
            .map(|(n, t)| (*n, t))
            .next();
        let Some((ns, t)) = ns_tree else {
            let sample: Vec<_> = rows.iter().take(5).map(|r| r[3].clone()).collect();
            err(format!(
                "ningún espacio de nombres contiene las rutas de TSK ({sample:?})"
            ));
            continue;
        };
        let vol = open(&img, ns);
        for r in &rows {
            let e = &t[&r[3]];
            if r[0] != "r" || e.is_dir() || e.is_symlink() {
                continue;
            }
            if e.size.to_string() != r[1] {
                err(format!("{}: tamaño {} y TSK {}", r[3], e.size, r[1]));
            }
            let l = vol.layout(e);
            let mut h = Hasher(Sha256::new());
            let rep = vol.copy(&l, CopyPolicy::default(), &mut h).unwrap();
            if hex::encode(h.0.finalize()) != r[2] || rep.untrusted_bytes() != 0 {
                err(format!("{}: contenido distinto de TSK o no fiable", r[3]));
            }
            checked += 1;
        }
        println!("{stem}: {} entradas de TSK en {}", rows.len(), ns.code());
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    assert!(checked > 300, "solo {checked} comprobaciones");
    println!("{checked} comprobaciones");
}
