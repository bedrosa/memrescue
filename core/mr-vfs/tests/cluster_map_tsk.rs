//! Mapa de clústeres (#100) contra The Sleuth Kit como oráculo independiente (ADR-024, ADR-044).
//!
//! Se ejecuta en el ejecutor Linux desechable del workflow `NTFS corpus`, que genera las imágenes
//! y, con TSK, los datos de referencia de cada una en `MR_TSK_CLUSTERS`:
//!
//! - `<nombre>.blkls`: `blkls -e -l` (cada clúster con `a` asignado o `f` libre, de `$Bitmap`).
//! - `<nombre>.ils`: `ils -e` (cada registro de la MFT con `a` en uso o `f` no en uso).
//! - `<nombre>.istat`: `istat` de cada registro, precedido de `### INODE N` (las direcciones de los
//!   atributos no residentes).
//!
//! Comprobaciones exactas: la asignación de cada clúster coincide con `blkls`; para cada registro
//! base en uso, los clústeres que `istat` lista (sin los ceros de los tramos dispersos) son suyos en
//! el mapa y los demás que el mapa le da están en la cola asignada de sus atributos, más allá del
//! tamaño de los datos (`istat` no la lista; `$Bitmap` la marca asignada); y cada clúster que `istat` lista para un registro
//! base no en uso tiene al menos una reclamación de borrado en el mapa. No hay TSK en el equipo del
//! desarrollador ni en la CI de Windows: sin `MR_TSK_CLUSTERS` la prueba falla e indica cómo
//! obtener los datos.
//!
//! `cargo test -p mr-vfs --test cluster_map_tsk -- --ignored` con `MR_NTFS_CORPUS` (imágenes) y
//! `MR_TSK_CLUSTERS` (referencia) como rutas absolutas.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_ntfs::file::AttrValue;
use mr_fs_ntfs::runs::decode_runs;
use mr_fs_ntfs::{NtfsVolume, RecordOutcome};
use mr_io::{BlockDevice, ImageFile, RangeView};
use mr_part::{open_coordinates, read_partition_table};
use mr_vfs::clusters::{self, Allocation, ClusterClass, ClusterExtent, ClusterMapOptions};
use mr_vfs::clusters_ntfs::NtfsClaims;
use mr_vfs::NoBuildObserver;

fn env_dir(var: &str) -> PathBuf {
    let p = std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| {
        panic!("falta {var}: esta prueba se ejecuta en el workflow NTFS corpus (ver el módulo)")
    });
    assert!(p.is_absolute(), "{var} debe ser una ruta absoluta");
    p
}

/// Nombre, fichero e índice de partición (desde 1) de cada manifiesto versionado.
fn manifests() -> Vec<(String, String, Option<usize>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus/ntfs/manifests");
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".manifest.toml"))
        .collect();
    v.sort();
    v.iter()
        .map(|p| {
            let text = std::fs::read_to_string(p).unwrap();
            let get = |k: &str| {
                text.lines()
                    .find_map(|l| l.strip_prefix(&format!("{k} = ")))
                    .map(|v| v.trim().trim_matches('"').to_string())
            };
            let index = text
                .contains("[partition]")
                .then(|| get("index").unwrap().parse().unwrap());
            (get("name").unwrap(), get("file").unwrap(), index)
        })
        .collect()
}

fn open(file: &Path, index: Option<usize>) -> NtfsVolume {
    let img: Arc<dyn BlockDevice> = Arc::new(ImageFile::open(file, 512).unwrap());
    let dev = match index {
        None => img,
        Some(i) => {
            let t = read_partition_table(img.as_ref()).unwrap();
            let c = open_coordinates(&t, i, img.sector_size(), img.sector_count(), false).unwrap();
            Arc::new(RangeView::new(img, c.image_start, c.count).unwrap())
        }
    };
    NtfsVolume::open(dev).unwrap()
}

/// Filas `número|a` o `número|f` de `blkls -l` o `ils`.
fn alloc_rows(text: &str) -> BTreeMap<u64, bool> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('|');
            let n = f.next()?.trim().parse().ok()?;
            match f.next()?.trim() {
                "a" => Some((n, true)),
                "f" => Some((n, false)),
                _ => None,
            }
        })
        .collect()
}

/// Direcciones de los atributos no residentes de cada registro según `istat`.
fn istat_blocks(text: &str) -> BTreeMap<u64, BTreeSet<u64>> {
    let mut out: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    let mut cur: Option<u64> = None;
    let mut in_nonres = false;
    for l in text.lines() {
        if let Some(n) = l.strip_prefix("### INODE ") {
            cur = n.trim().parse().ok();
            in_nonres = false;
            continue;
        }
        let t = l.trim();
        if t.starts_with("Type:") {
            in_nonres = t.contains("Non-Resident");
            continue;
        }
        if in_nonres && !t.is_empty() && t.split_whitespace().all(|w| w.parse::<u64>().is_ok()) {
            if let Some(n) = cur {
                let set = out.entry(n).or_default();
                set.extend(t.split_whitespace().map(|w| w.parse::<u64>().unwrap()));
            }
        } else if !t.is_empty() {
            in_nonres = false;
        }
    }
    out
}

/// Clústeres de los atributos no residentes del registro más allá del tamaño de sus datos (la
/// cola asignada que `istat` no lista).
fn allocated_tail(vol: &NtfsVolume, record: u64) -> BTreeSet<u64> {
    let g = vol.geometry();
    let cs = u64::from(g.cluster_size);
    let mut out = BTreeSet::new();
    let Ok(f) = vol.file(record) else {
        return out;
    };
    for a in &f.attributes {
        let AttrValue::NonResident(nr) = &a.value else {
            continue;
        };
        let Ok(runs) = decode_runs(&nr.mapping_pairs, nr.start_vcn, g.total_clusters) else {
            continue;
        };
        let used = nr.data_size.div_ceil(cs);
        for r in runs {
            let Some(l) = r.lcn else {
                continue;
            };
            for v in r.vcn.max(used)..r.vcn + r.length {
                out.insert(l + (v - r.vcn));
            }
        }
    }
    out
}

fn full_map(vol: &NtfsVolume) -> Vec<ClusterExtent> {
    let mut src = NtfsClaims::new(vol).unwrap();
    let total = vol.geometry().total_clusters;
    let mut v = Vec::new();
    clusters::scan(
        &mut src,
        &[(0, total)],
        &ClusterMapOptions::default(),
        &mut |e| {
            v.push(*e);
            true
        },
        &NoBuildObserver,
    )
    .unwrap()
    .unwrap();
    v
}

#[test]
#[ignore = "requiere el corpus NTFS y la referencia de TSK (workflow NTFS corpus)"]
fn cluster_map_agrees_with_the_sleuth_kit() {
    let images = env_dir("MR_NTFS_CORPUS");
    let tsk = env_dir("MR_TSK_CLUSTERS");
    let mut compared = 0;
    let mut owners_checked = 0usize;
    let mut deleted_checked = 0usize;
    for (name, file, index) in manifests() {
        let blkls = std::fs::read_to_string(tsk.join(format!("{name}.blkls"))).unwrap_or_default();
        let tsk_alloc = alloc_rows(&blkls);
        if tsk_alloc.is_empty() {
            eprintln!("{name}: TSK no abre la imagen; se omite");
            continue;
        }
        let ils = alloc_rows(&std::fs::read_to_string(tsk.join(format!("{name}.ils"))).unwrap());
        let istat =
            istat_blocks(&std::fs::read_to_string(tsk.join(format!("{name}.istat"))).unwrap());
        let vol = open(&images.join(&file), index);
        let map = full_map(&vol);
        let total = vol.geometry().total_clusters;
        // 1. Asignación de cada clúster.
        let mut mismatches = Vec::new();
        for e in &map {
            for c in e.lcn..e.end() {
                let Some(&a) = tsk_alloc.get(&c) else {
                    continue;
                };
                let ours = match e.allocation {
                    Allocation::Allocated => Some(true),
                    Allocation::Free => Some(false),
                    Allocation::Unknown => None,
                };
                if ours != Some(a) {
                    mismatches.push((c, a, e.allocation));
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "{name}: asignación distinta de blkls en {} clústeres: {:?}",
            mismatches.len(),
            &mismatches[..mismatches.len().min(20)]
        );
        // 2. Dueños de los registros base en uso.
        let mut ours: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        for e in &map {
            if matches!(
                e.class,
                ClusterClass::Live | ClusterClass::Metadata | ClusterClass::BadClusters
            ) {
                ours.entry(e.owner.unwrap())
                    .or_default()
                    .extend(e.lcn..e.end());
            }
        }
        let at = |c: u64| map[map.partition_point(|e| e.end() <= c)];
        for (&n, &in_use) in ils.iter().filter(|(n, _)| **n < vol.record_count()) {
            let Ok(RecordOutcome::Parsed(r)) = vol.read_record(n) else {
                continue;
            };
            if !r.header().is_base() {
                continue;
            }
            let mut want: BTreeSet<u64> = istat.get(&n).cloned().unwrap_or_default();
            if n != 7 {
                // Ceros de los tramos dispersos (el clúster 0 solo es de `$Boot`).
                want.remove(&0);
            }
            want.retain(|c| *c < total);
            if in_use {
                let got = ours.get(&n).cloned().unwrap_or_default();
                let missing: Vec<&u64> = want.difference(&got).take(20).collect();
                assert!(
                    missing.is_empty(),
                    "{name}: el mapa no da al registro {n} clústeres que istat le atribuye: {missing:?}"
                );
                // istat solo lista hasta el tamaño de los datos; el mapa da al dueño todo lo
                // asignado por sus runs (la cola, que `$Bitmap` también marca asignada).
                let tail = allocated_tail(&vol, n);
                let extra: Vec<&u64> = got
                    .difference(&want)
                    .filter(|c| !tail.contains(c))
                    .take(20)
                    .collect();
                assert!(
                    extra.is_empty(),
                    "{name}: clústeres del registro {n} fuera de istat y de la cola asignada: {extra:?}"
                );
                owners_checked += 1;
            } else {
                for c in want {
                    assert!(
                        at(c).deleted_claims >= 1,
                        "{name}: el clúster {c} del registro no en uso {n} no tiene reclamación de borrado: {:?}",
                        at(c)
                    );
                    deleted_checked += 1;
                }
            }
        }
        compared += 1;
        eprintln!("{name}: {total} clústeres comparados con TSK");
    }
    assert!(compared >= 8, "imágenes comparadas: {compared}");
    assert!(
        owners_checked > 400,
        "registros comparados: {owners_checked}"
    );
    assert!(
        deleted_checked > 0,
        "clústeres de borrados: {deleted_checked}"
    );
}

#[test]
fn reference_parsers() {
    let rows = alloc_rows("class|host|image\naddr|alloc\n0|a\n1|f\n2|a\nbasura\n");
    assert_eq!(rows.len(), 3);
    assert!(!rows[&1]);
    let s = istat_blocks(
        "### INODE 64\nAttributes:\nType: $STANDARD_INFORMATION (16-0)   Name: N/A   Resident   size: 72\n\
         Type: $DATA (128-3)   Name: N/A   Non-Resident   size: 9000  init_size: 9000\n\
         4608 4609 4610 \n\n### INODE 65\nType: $DATA (128-1) Name: N/A Resident size: 3\n",
    );
    assert_eq!(s[&64], BTreeSet::from([4608, 4609, 4610]));
    assert!(!s.contains_key(&65));
}
