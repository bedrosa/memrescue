//! Origen NTFS del mapa de clústeres ([`crate::clusters`], #100), solo con interfaces públicas de
//! `mr-fs-ntfs`.
//!
//! - **Reclamaciones**: una pasada por la MFT ([`NtfsVolume::records`]). Cada registro leído e
//!   interpretado aporta los runs de **todos** sus atributos no residentes (de cualquier tipo:
//!   `$DATA`, `$INDEX_ALLOCATION`, `$BITMAP`, `$ATTRIBUTE_LIST`...), atribuidos a su registro base
//!   (un registro de extensión reclama para su base). En uso: `vivo`, o `metadatos` si el registro
//!   base es del sistema (0 a 15 salvo la raíz, y el contenido de `$Extend`, recorrido por su
//!   índice), o `defectuoso` en `$BadClus:$Bad`. No en uso: `borrado` (lista de clústeres que el
//!   registro conserva, aunque sea antigua). Los registros ilegibles, dañados, fuera del origen o
//!   sin mapa no reclaman nada y se cuentan como avisos; los runs no válidos tampoco.
//! - **Asignación**: `$Bitmap` por páginas ([`ClusterBitmap`]): un bit ilegible, un mapa corto o
//!   inutilizable dan asignación desconocida, nunca libre.
//! - **Tramos de un objeto** (consulta por nodo): los runs de los atributos no residentes del
//!   fichero (registro base y extensiones de su `$ATTRIBUTE_LIST`, [`NtfsVolume::file`]), solo si
//!   el registro conserva la secuencia de la referencia (o la siguiente, si está liberado).

use std::collections::{HashSet, VecDeque};

use mr_fs_ntfs::attr::AttrBody;
use mr_fs_ntfs::bitmap::{ClusterAlloc, ClusterBitmap};
use mr_fs_ntfs::dir::{EXTEND_RECORD, FIRST_USER_RECORD, ROOT_RECORD};
use mr_fs_ntfs::file::{AttrValue, FileAnomaly};
use mr_fs_ntfs::runs::decode_runs;
use mr_fs_ntfs::{NtfsError, NtfsVolume, RecordOutcome};

use crate::clusters::{Allocation, Claim, ClaimKind, ClaimSource, MapIssue, ObjectExtents};
use crate::ntfs::BuildObserver;
use crate::{Result, VfsError};

/// Registro de `$BadClus`.
pub const BADCLUS_RECORD: u64 = 8;
/// Máximo de registros del contenido de `$Extend` reconocidos como metadatos.
pub const MAX_EXTEND_RECORDS: usize = 65_536;
/// Profundidad máxima del recorrido de `$Extend`.
const MAX_EXTEND_DEPTH: usize = 16;
/// Registros entre dos comprobaciones de cancelación.
const CHECK_EVERY: u64 = 256;

/// Recuentos de la última pasada por la MFT.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassStats {
    pub records: u64,
    pub unreadable: u64,
    pub damaged: u64,
    pub outside_source: u64,
    pub unmapped: u64,
    /// Atributos no residentes de registros en uso con runs no válidos.
    pub invalid_runs: u64,
    /// Registros en uso cuyo recorrido de atributos se detuvo en uno mal formado.
    pub attribute_errors: u64,
}

/// Origen NTFS (ver el módulo).
pub struct NtfsClaims<'v> {
    vol: &'v NtfsVolume,
    bitmap: ClusterBitmap<'v>,
    /// Registros (≥ 16) del contenido de `$Extend`.
    extend: HashSet<u64>,
    extend_issue: Option<String>,
    stats: Option<PassStats>,
}

impl std::fmt::Debug for NtfsClaims<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NtfsClaims")
            .field("bitmap", &self.bitmap)
            .field("extend", &self.extend.len())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl<'v> NtfsClaims<'v> {
    /// Abre `$Bitmap` y recorre el índice de `$Extend`. Solo los errores de E/S son errores.
    pub fn new(vol: &'v NtfsVolume) -> Result<Self> {
        let (extend, extend_issue) = extend_records(vol)?;
        Ok(NtfsClaims {
            vol,
            bitmap: ClusterBitmap::open(vol),
            extend,
            extend_issue,
            stats: None,
        })
    }

    /// Recuentos de la última pasada (`None` antes de la primera).
    pub fn stats(&self) -> Option<PassStats> {
        self.stats
    }

    #[cfg(test)]
    pub(crate) fn total_clusters_for_tests(&self) -> u64 {
        self.vol.geometry().total_clusters
    }

    /// ¿Es un registro base de metadatos?
    pub fn is_metadata(&self, record: u64) -> bool {
        (record < FIRST_USER_RECORD && record != ROOT_RECORD) || self.extend.contains(&record)
    }
}

/// Registros del contenido de `$Extend` (recorrido en anchura de su índice) y el motivo si el
/// recorrido no fue completo.
fn extend_records(vol: &NtfsVolume) -> Result<(HashSet<u64>, Option<String>)> {
    let mut set = HashSet::new();
    let mut issue = None;
    let mut queue = VecDeque::from([(EXTEND_RECORD, 0usize)]);
    let mut seen = HashSet::from([EXTEND_RECORD]);
    while let Some((dir, depth)) = queue.pop_front() {
        let listing = match vol.list_dir(dir) {
            Ok(l) => l,
            Err(NtfsError::Io(e)) => return Err(VfsError::Ntfs(NtfsError::Io(e))),
            Err(e) => {
                issue.get_or_insert(format!("no se pudo listar el registro {dir}: {e}"));
                continue;
            }
        };
        if listing.has_unreadable() {
            issue.get_or_insert(format!(
                "el índice del registro {dir} tiene partes ilegibles"
            ));
        }
        for e in listing.live() {
            let r = e.record();
            if r < FIRST_USER_RECORD || !seen.insert(r) {
                continue;
            }
            if set.len() >= MAX_EXTEND_RECORDS {
                issue.get_or_insert(format!("más de {MAX_EXTEND_RECORDS} registros en $Extend"));
                return Ok((set, issue));
            }
            set.insert(r);
            if e.is_directory {
                if depth + 1 < MAX_EXTEND_DEPTH {
                    queue.push_back((r, depth + 1));
                } else {
                    issue.get_or_insert("$Extend demasiado profundo".into());
                }
            }
        }
    }
    Ok((set, issue))
}

/// ¿Es el registro (secuencia `found`) todavía el de la referencia de secuencia `referenced`? Al
/// liberar un registro su secuencia avanza una (de 65535 pasa a 1: el 0 no se usa).
fn same_generation(found: u16, referenced: u16, in_use: bool) -> bool {
    let freed = referenced.checked_add(1).unwrap_or(1);
    found == referenced || (!in_use && found == freed)
}

fn object_issue(code: &'static str, count: u64, text: String) -> MapIssue {
    MapIssue { code, count, text }
}

impl ClaimSource for NtfsClaims<'_> {
    fn total_clusters(&self) -> u64 {
        self.vol.geometry().total_clusters
    }

    fn cluster_size(&self) -> u32 {
        self.vol.geometry().cluster_size
    }

    fn claims(&mut self, sink: &mut dyn FnMut(Claim), obs: &dyn BuildObserver) -> Result<bool> {
        let total = self.total_clusters();
        let count = self.vol.record_count();
        let mut st = PassStats::default();
        for item in self.vol.records() {
            let (n, o) = item?;
            st.records += 1;
            match &o {
                RecordOutcome::Parsed(r) => {
                    let h = r.header();
                    let owner = if h.is_base() { n } else { h.base_record.record };
                    let in_use = r.in_use();
                    let kind = if !in_use {
                        ClaimKind::Deleted
                    } else if self.is_metadata(owner) {
                        ClaimKind::Metadata
                    } else {
                        ClaimKind::Live
                    };
                    for a in r.attributes() {
                        let Ok(a) = a else {
                            if in_use {
                                st.attribute_errors += 1;
                            }
                            break;
                        };
                        let AttrBody::NonResident(nr) = &a.body else {
                            continue;
                        };
                        let Ok(runs) = decode_runs(nr.mapping_pairs, nr.start_vcn, total) else {
                            if in_use {
                                st.invalid_runs += 1;
                            }
                            continue;
                        };
                        let kind = if in_use && owner == BADCLUS_RECORD && a.name() == "$Bad" {
                            ClaimKind::BadClusters
                        } else {
                            kind
                        };
                        for run in runs {
                            if let Some(l) = run.lcn {
                                sink(Claim {
                                    start: l,
                                    end: l + run.length,
                                    owner,
                                    kind,
                                });
                            }
                        }
                    }
                }
                RecordOutcome::Unreadable { .. } => st.unreadable += 1,
                RecordOutcome::Damaged(_) => st.damaged += 1,
                RecordOutcome::OutsideSource => st.outside_source += 1,
                RecordOutcome::Unmapped => st.unmapped += 1,
                RecordOutcome::Empty | RecordOutcome::Uninitialized => {}
            }
            if st.records.is_multiple_of(CHECK_EVERY) {
                if obs.cancelled() {
                    return Ok(false);
                }
                obs.progress(st.records, count);
            }
        }
        if obs.cancelled() {
            return Ok(false);
        }
        obs.progress(count, count);
        self.stats = Some(st);
        Ok(true)
    }

    fn allocation(&mut self, lcn: u64, count: u64) -> Result<Vec<(u64, u64, Allocation)>> {
        Ok(self
            .bitmap
            .runs(lcn, count)?
            .into_iter()
            .map(|(l, n, s)| {
                let a = match s {
                    ClusterAlloc::Free => Allocation::Free,
                    ClusterAlloc::Allocated => Allocation::Allocated,
                    ClusterAlloc::Unknown => Allocation::Unknown,
                };
                (l, n, a)
            })
            .collect())
    }

    fn issues(&self) -> Vec<MapIssue> {
        let mut v = Vec::new();
        if let Some(i) = self.bitmap.issue() {
            v.push(MapIssue {
                code: i.code(),
                count: 1,
                text: i.to_string(),
            });
        }
        if let Some(t) = &self.extend_issue {
            v.push(MapIssue {
                code: "extend_incomplete",
                count: 1,
                text: format!(
                    "contenido de $Extend incompleto ({t}): algún fichero del sistema puede figurar como vivo"
                ),
            });
        }
        if let Some(s) = self.stats {
            for (code, n, text) in [
                (
                    "records_unreadable",
                    s.unreadable,
                    "registros de la MFT ilegibles",
                ),
                ("records_damaged", s.damaged, "registros de la MFT dañados"),
                (
                    "records_outside_source",
                    s.outside_source,
                    "registros de la MFT fuera del origen",
                ),
                (
                    "records_unmapped",
                    s.unmapped,
                    "registros de la MFT sin run que los cubra",
                ),
                (
                    "invalid_runs",
                    s.invalid_runs,
                    "atributos no residentes de registros en uso con runs no válidos",
                ),
                (
                    "attribute_errors",
                    s.attribute_errors,
                    "registros en uso con un atributo mal formado",
                ),
            ] {
                if n > 0 {
                    v.push(MapIssue {
                        code,
                        count: n,
                        text: format!(
                            "{n} {text}: no reclaman nada; sus clústeres asignados quedan sin dueño conocido y un clúster con dueño podría estar reclamado también por ellos"
                        ),
                    });
                }
            }
        }
        v
    }

    fn object_extents(&mut self, object: u64, generation: Option<u16>) -> Result<ObjectExtents> {
        let total = self.total_clusters();
        let mut out = ObjectExtents::default();
        let reused = |detail: String| {
            object_issue(
                "record_reused",
                1,
                format!(
                    "el registro {object} de la MFT es ahora de otro fichero ({detail}): no se sabe qué clústeres ocupaba este"
                ),
            )
        };
        let f = match self.vol.file(object) {
            Ok(f) => f,
            Err(NtfsError::NotBaseRecord { base, .. }) => {
                out.issues
                    .push(reused(format!("extensión del registro {}", base.record)));
                return Ok(out);
            }
            Err(e @ NtfsError::RecordUnusable { .. }) => {
                out.issues.push(object_issue(
                    "record_unusable",
                    1,
                    format!("no se sabe qué clústeres ocupa el objeto: {e}"),
                ));
                return Ok(out);
            }
            Err(e) => return Err(e.into()),
        };
        if let Some(g) = generation {
            let found = f.header.sequence;
            if !same_generation(found, g, f.in_use()) {
                out.issues
                    .push(reused(format!("secuencia {found}, se esperaba {g}")));
                return Ok(out);
            }
        }
        // Anomalías que pueden ocultar atributos (y sus runs).
        let mut missing = f.anomalies.iter().filter(|a| {
            !matches!(
                a,
                FileAnomaly::Value { .. } | FileAnomaly::ExtensionInUseMismatch { .. }
            )
        });
        if let Some(first) = missing.next() {
            out.issues.push(object_issue(
                "object_incomplete",
                1 + missing.count() as u64,
                format!("los tramos del registro {object} pueden no estar todos: {first}"),
            ));
        }
        for a in &f.attributes {
            if let AttrValue::NonResident(nr) = &a.value {
                match decode_runs(&nr.mapping_pairs, nr.start_vcn, total) {
                    Ok(runs) => out
                        .ranges
                        .extend(runs.iter().filter_map(|r| r.lcn.map(|l| (l, r.length)))),
                    Err(e) => out.issues.push(object_issue(
                        "object_invalid_runs",
                        1,
                        format!(
                            "runs no válidos en el registro {} (atributo {:#x}), sin sus tramos: {e}",
                            a.record, a.type_code
                        ),
                    )),
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::same_generation;

    #[test]
    fn generations_follow_the_ntfs_sequence_rules() {
        assert!(same_generation(3, 3, true));
        assert!(same_generation(3, 3, false));
        assert!(same_generation(4, 3, false));
        assert!(!same_generation(4, 3, true));
        assert!(!same_generation(5, 3, false));
        assert!(same_generation(1, u16::MAX, false));
        assert!(!same_generation(0, u16::MAX, false));
    }
}
