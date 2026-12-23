//! Corpus Btrfs (#95): imágenes de `mkfs.btrfs` pobladas por el controlador de Linux.
//!
//! Se ejecuta en el workflow `btrfs-corpus.yml` (ejecutor Linux desechable) con
//! `cargo test -p mr-fs-btrfs --test btrfs_corpus -- --ignored` y las variables `MR_BTRFS_CORPUS`
//! (directorio de las imágenes) y `MR_BTRFS_MANIFESTS` (manifiestos de `build_manifests.py`).
//!
//! Por cada imagen, en modo estricto: el volumen abre sin anomalías sospechosas; el recorrido
//! desde el subvolumen de nivel superior da exactamente las entradas que vio Linux (tipo, tamaño,
//! SHA-256 de los ficheros con todos sus tramos fiables, destino de los enlaces simbólicos); los
//! subvolúmenes coinciden con `btrfs subvolume list` (id, padre, solo lectura, instantánea, ruta y
//! subvolumen por defecto); el fichero borrado tras una transacción se encuentra con su SHA-256 en
//! alguna raíz de respaldo; y, con un nodo del árbol de raíces dañado en memoria, el volumen DUP
//! se lee igual desde la otra copia.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_btrfs::{
    BtrfsVolume, CopyPolicy, EntryTarget, FileType, InodeId, OpenOptions, Profile, RangeState,
    RootChoice,
};
use mr_io::{BlockDevice, ImageFile, MemDevice};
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

/// SHA-256 del fichero y si todos sus tramos son fiables.
fn sha(vol: &BtrfsVolume, id: InodeId) -> (String, bool) {
    let l = vol.layout(id).unwrap();
    let mut h = Hasher(Sha256::new());
    let r = vol.copy(&l, CopyPolicy::default(), &mut h).unwrap();
    (
        hex::encode(h.0.finalize()),
        l.issues.is_empty() && r.untrusted_bytes() == 0,
    )
}

fn letter(k: FileType) -> char {
    match k {
        FileType::Regular => 'r',
        other => other.letter(),
    }
}

/// Lo que ve el lector: ruta -> línea con el formato del manifiesto.
fn ours(vol: &BtrfsVolume, errors: &mut Vec<String>, name: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut items = Vec::new();
    let summary = vol
        .walk(vol.top().unwrap(), "", &mut |w| {
            items.push(w.clone());
            true
        })
        .unwrap()
        .unwrap();
    for p in &summary.problems {
        errors.push(format!(
            "{name}: problema en el directorio {}: {p:?}",
            p.path
        ));
    }
    for w in items {
        let e = &w.entry;
        let kind = if matches!(e.target, EntryTarget::Subvolume { .. }) {
            'd'
        } else {
            letter(e.kind)
        };
        if !e.issues.is_empty() && !matches!(e.target, EntryTarget::Subvolume { root: None, .. }) {
            errors.push(format!("{name}: {}: {:?}", w.path, e.issues));
        }
        let (size, extra) = match (kind, e.id()) {
            ('r', Some(id)) => {
                let (h, ok) = sha(vol, id);
                if !ok {
                    errors.push(format!("{name}: {}: tramos no fiables", w.path));
                }
                (e.size(), h)
            }
            ('l', Some(id)) => {
                let (t, ok) = vol.symlink_target(id).unwrap();
                if !ok {
                    errors.push(format!("{name}: {}: enlace no fiable", w.path));
                }
                (e.size(), String::from_utf8_lossy(&t).into_owned())
            }
            _ => (0, "-".to_string()),
        };
        out.insert(
            w.path.clone(),
            format!("{kind}\t{size}\t{extra}\t{}", w.path),
        );
    }
    out
}

fn manifest(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| (l.rsplit('\t').next().unwrap().to_string(), l.to_string()))
        .collect()
}

fn mem(bytes: Vec<u8>) -> Arc<dyn BlockDevice> {
    Arc::new(MemDevice::new(bytes, 512).unwrap())
}

fn file(path: &Path) -> Arc<dyn BlockDevice> {
    Arc::new(ImageFile::open(path, 512).unwrap())
}

fn check_subvolumes(vol: &BtrfsVolume, path: &Path, name: &str, errors: &mut Vec<String>) {
    let list = vol.subvolumes();
    let text = std::fs::read_to_string(path).unwrap();
    let mut want = Vec::new();
    for l in text.lines().filter(|l| !l.is_empty()) {
        if let Some(d) = l.strip_prefix("#default\t") {
            let d: u64 = d.trim().parse().unwrap();
            if list.default.unwrap_or(5) != d {
                errors.push(format!(
                    "{name}: subvolumen por defecto {:?}, Linux {d}",
                    list.default
                ));
            }
            continue;
        }
        want.push(l.to_string());
    }
    let mut got: Vec<String> = list
        .subvolumes
        .iter()
        .filter(|s| s.id != 5 && !s.deleted)
        .map(|s| {
            format!(
                "{}\t{}\t{}\t{}\t{}",
                s.id,
                s.parent.unwrap_or(0),
                u8::from(s.root.readonly()),
                u8::from(s.is_snapshot),
                s.path.clone().unwrap_or_default()
            )
        })
        .collect();
    got.sort();
    want.sort();
    if got != want {
        errors.push(format!(
            "{name}: subvolúmenes distintos\n  nuestros: {got:?}\n  Linux:    {want:?}"
        ));
    }
}

/// Busca `path` con SHA-256 `want` en las raíces de respaldo de generación anterior.
fn found_in_backup(img: &Path, path: &str, want: &str) -> Option<u64> {
    let vol = BtrfsVolume::open(file(img), OpenOptions::default()).ok()?;
    let current = vol.superblock().generation;
    let mut gens: Vec<u64> = vol
        .superblock()
        .backup_roots
        .iter()
        .filter(|b| b.is_used() && b.tree_root_gen < current)
        .map(|b| b.tree_root_gen)
        .collect();
    gens.sort_unstable_by(|a, b| b.cmp(a));
    for g in gens {
        let opts = OpenOptions {
            root: RootChoice::Generation(g),
            ..OpenOptions::default()
        };
        let Ok(old) = BtrfsVolume::open(file(img), opts) else {
            println!("  generación {g}: no se abre");
            continue;
        };
        let Ok(r) = old.resolve(old.top().unwrap(), path) else {
            println!("  generación {g}: {path} no está");
            continue;
        };
        let Some(id) = r.id else { continue };
        let l = old.layout(id).unwrap();
        let policy = CopyPolicy {
            include_reallocated_bytes: true,
            ..CopyPolicy::default()
        };
        let mut h = Hasher(Sha256::new());
        let rep = old.copy(&l, policy, &mut h).unwrap();
        let got = hex::encode(h.0.finalize());
        println!(
            "  generación {g}: {path} SHA-256 {}, posiblemente sobrescritos {} bytes",
            if got == want { "igual" } else { "distinto" },
            rep.count(RangeState::PossiblyOverwritten)
        );
        if got == want {
            return Some(g);
        }
    }
    None
}

/// Daña en memoria la primera copia del nodo raíz del árbol de raíces de un volumen con metadatos
/// DUP y comprueba que se lee igual desde la otra copia.
fn check_dup_fallback(
    img: &Path,
    want: &BTreeMap<String, String>,
    name: &str,
    errors: &mut Vec<String>,
) {
    let vol = BtrfsVolume::open(file(img), OpenOptions::default()).unwrap();
    let root = vol.superblock().root;
    let Some(c) = vol
        .info()
        .chunks
        .iter()
        .find(|c| c.logical <= root && root < c.logical + c.length)
    else {
        errors.push(format!("{name}: el nodo raíz no está en ningún chunk"));
        return;
    };
    if c.profile() != Profile::Dup {
        println!("  {name}: metadatos sin DUP, no se prueba la segunda copia");
        return;
    }
    let mut smashed = std::fs::read(img).unwrap();
    let at = (c.stripes[0].offset + (root - c.logical)) as usize + 3000;
    smashed[at..at + 64].fill(0xA5);
    let vol = match BtrfsVolume::open(mem(smashed), OpenOptions::default()) {
        Ok(v) => v,
        Err(e) => {
            errors.push(format!("{name}: con una copia dañada no abre: {e}"));
            return;
        }
    };
    if vol.info().is_older_generation() {
        errors.push(format!(
            "{name}: con una copia dañada usa una raíz de respaldo"
        ));
    }
    let mut e2 = Vec::new();
    let got = ours(&vol, &mut e2, name);
    if &got != want || !e2.is_empty() {
        errors.push(format!(
            "{name}: con una copia dañada el contenido cambia ({} problemas)",
            e2.len()
        ));
    }
    println!("  {name}: copia DUP dañada superada");
}

#[test]
#[ignore = "necesita el corpus Btrfs generado (workflow btrfs-corpus.yml)"]
fn corpus_matches_the_linux_driver() {
    let images = PathBuf::from(std::env::var_os("MR_BTRFS_CORPUS").expect("MR_BTRFS_CORPUS"));
    let manifests =
        PathBuf::from(std::env::var_os("MR_BTRFS_MANIFESTS").expect("MR_BTRFS_MANIFESTS"));
    let mut names: Vec<String> = std::fs::read_dir(&images)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "img"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert!(!names.is_empty(), "sin imágenes en {}", images.display());
    let mut errors: Vec<String> = Vec::new();
    for name in &names {
        println!("{name}");
        let img = images.join(format!("{name}.img"));
        let vol = BtrfsVolume::open(file(&img), OpenOptions::default()).unwrap();
        let info = vol.info();
        println!(
            "  generación {}, csum {:?}, nodesize {}, anomalías {:?}",
            info.generation,
            vol.superblock().csum_type,
            vol.superblock().nodesize,
            info.anomalies
        );
        if matches!(info.confidence(), mr_fs_btrfs::Confidence::Suspicious(_)) {
            errors.push(format!("{name}: confianza {:?}", info.confidence()));
        }
        let want = manifest(&manifests.join(format!("{name}.tsv")));
        let got = ours(&vol, &mut errors, name);
        for (p, l) in &want {
            match got.get(p) {
                None => errors.push(format!("{name}: falta {l}")),
                Some(g) if g != l => {
                    errors.push(format!("{name}: distinto\n  nuestro: {g}\n  Linux:   {l}"))
                }
                _ => {}
            }
        }
        for (p, g) in &got {
            if !want.contains_key(p) {
                errors.push(format!("{name}: de más {g}"));
            }
        }
        println!("  {} entradas comparadas", want.len());
        check_subvolumes(
            &vol,
            &manifests.join(format!("{name}.subvols.tsv")),
            name,
            &mut errors,
        );
        let intent = manifests.join(format!("{name}.intent.tsv"));
        if let Ok(text) = std::fs::read_to_string(&intent) {
            for l in text.lines().filter(|l| !l.is_empty()) {
                let (p, h) = l.split_once('\t').unwrap();
                match found_in_backup(&img, p, h) {
                    Some(g) => println!("  {p} recuperado de la generación {g}"),
                    None => errors.push(format!("{name}: {p} no está en ninguna raíz de respaldo")),
                }
            }
        }
        check_dup_fallback(&img, &want, name, &mut errors);
    }
    for e in &errors {
        println!("ERROR {e}");
    }
    assert!(errors.is_empty(), "{} diferencias con Linux", errors.len());
}
