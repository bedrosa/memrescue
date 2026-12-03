//! Disposición de un fichero o directorio en el montículo: tramos de clústeres (`Extent`) desde
//! su primer clúster, contiguos (`NoFatChain`, §6.3.4.2 y §7.6.2) o siguiendo la FAT (§4.1).
//!
//! - Con `NoFatChain` = 1 los clústeres son `FirstCluster` .. `FirstCluster` + n - 1 y la FAT no se
//!   lee (sus entradas no son válidas para esa asignación, §6.3.4.2).
//! - Con `NoFatChain` = 0 se sigue la FAT clúster a clúster hasta cubrir los clústeres necesarios,
//!   con detección exacta de repeticiones (un clúster ya visitado corta la cadena: nunca se leen
//!   dos veces los mismos bytes como partes distintas del fichero) y un máximo de tramos.
//! - **Borrados** con cadena FAT: el primer clúster sale de la entrada (`Exact`); los siguientes
//!   salen de entradas de la FAT de clústeres liberados, que ningún requisito del formato obliga a
//!   conservar (`Stale`): sus bytes se entregan como no verificados (ADR-035).

use std::collections::BTreeMap;
use std::fmt;

use mr_io::IoError;

use crate::alloc::{Fat, FatEntry};
use crate::boot::BootSector;

/// Máximo de tramos de una disposición (16 MiB de memoria como mucho).
pub const MAX_EXTENTS: usize = 1 << 20;

/// De dónde sale la posición de un tramo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtentKind {
    /// Posición exacta: `NoFatChain`, cadena FAT de un fichero vivo o primer clúster de la entrada.
    Exact,
    /// Enlace de la FAT de un fichero borrado: la entrada puede haber cambiado tras liberarse.
    Stale,
}

/// `count` clústeres desde `cluster`, que son los clústeres `vcn ..` del fichero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub vcn: u64,
    pub cluster: u32,
    pub count: u64,
    pub kind: ExtentKind,
}

/// Por qué la disposición no cubre todos los clústeres necesarios (el resto queda sin mapa).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainIssue {
    /// `FirstCluster` fuera del montículo.
    FirstCluster(u32),
    /// Asignación contigua que se sale del montículo en el clúster `vcn`.
    BeyondHeap { vcn: u64 },
    /// La FAT termina la cadena (`FFFFFFFFh`) antes de tiempo.
    EarlyEnd { vcn: u64 },
    /// Entrada de la FAT a 0 dentro de la cadena.
    ZeroLink { vcn: u64, cluster: u32 },
    /// Entrada de la FAT que marca un clúster defectuoso dentro de la cadena.
    BadLink { vcn: u64, cluster: u32 },
    /// Entrada con un valor fuera del montículo.
    InvalidLink { vcn: u64, cluster: u32, value: u32 },
    /// Entrada de la FAT ilegible.
    UnreadableLink { vcn: u64, cluster: u32 },
    /// La cadena vuelve a un clúster ya visitado (ciclo o cruce).
    Repeated { vcn: u64, cluster: u32 },
    /// Más de [`MAX_EXTENTS`] tramos.
    TooFragmented { vcn: u64 },
}

impl ChainIssue {
    pub fn code(&self) -> &'static str {
        match self {
            ChainIssue::FirstCluster(_) => "first_cluster_invalid",
            ChainIssue::BeyondHeap { .. } => "beyond_heap",
            ChainIssue::EarlyEnd { .. } => "chain_early_end",
            ChainIssue::ZeroLink { .. } => "chain_zero_link",
            ChainIssue::BadLink { .. } => "chain_bad_cluster",
            ChainIssue::InvalidLink { .. } => "chain_invalid_link",
            ChainIssue::UnreadableLink { .. } => "chain_unreadable_link",
            ChainIssue::Repeated { .. } => "chain_repeated_cluster",
            ChainIssue::TooFragmented { .. } => "chain_too_fragmented",
        }
    }

    /// Primer clúster del fichero (VCN) que queda sin mapa.
    pub fn vcn(&self) -> u64 {
        match *self {
            ChainIssue::FirstCluster(_) => 0,
            ChainIssue::BeyondHeap { vcn }
            | ChainIssue::EarlyEnd { vcn }
            | ChainIssue::ZeroLink { vcn, .. }
            | ChainIssue::BadLink { vcn, .. }
            | ChainIssue::InvalidLink { vcn, .. }
            | ChainIssue::UnreadableLink { vcn, .. }
            | ChainIssue::Repeated { vcn, .. }
            | ChainIssue::TooFragmented { vcn } => vcn,
        }
    }
}

impl fmt::Display for ChainIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChainIssue::FirstCluster(c) => write!(f, "primer clúster {c} fuera del montículo"),
            ChainIssue::BeyondHeap { vcn } => {
                write!(f, "la asignación contigua se sale del montículo en el clúster {vcn}")
            }
            ChainIssue::EarlyEnd { vcn } => {
                write!(f, "la cadena FAT termina tras {vcn} clústeres")
            }
            ChainIssue::ZeroLink { vcn, cluster } => write!(
                f,
                "la entrada FAT del clúster {cluster} vale 0 (cadena rota tras {vcn} clústeres)"
            ),
            ChainIssue::BadLink { vcn, cluster } => write!(
                f,
                "la entrada FAT del clúster {cluster} marca un clúster defectuoso (tras {vcn} clústeres)"
            ),
            ChainIssue::InvalidLink {
                vcn,
                cluster,
                value,
            } => write!(
                f,
                "la entrada FAT del clúster {cluster} vale {value:#010X} (tras {vcn} clústeres)"
            ),
            ChainIssue::UnreadableLink { vcn, cluster } => write!(
                f,
                "la entrada FAT del clúster {cluster} es ilegible (tras {vcn} clústeres)"
            ),
            ChainIssue::Repeated { vcn, cluster } => write!(
                f,
                "la cadena vuelve al clúster {cluster} (ciclo o cruce, tras {vcn} clústeres)"
            ),
            ChainIssue::TooFragmented { vcn } => write!(
                f,
                "más de {MAX_EXTENTS} tramos (tras {vcn} clústeres)"
            ),
        }
    }
}

/// Disposición resuelta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub extents: Vec<Extent>,
    /// Clústeres que hacían falta (o los encontrados hasta el fin de cadena si no se conocía el
    /// tamaño).
    pub clusters: u64,
    pub no_fat_chain: bool,
    pub issue: Option<ChainIssue>,
}

impl Layout {
    pub fn empty() -> Self {
        Layout {
            extents: Vec::new(),
            clusters: 0,
            no_fat_chain: false,
            issue: None,
        }
    }

    /// Clústeres con posición conocida.
    pub fn mapped_clusters(&self) -> u64 {
        self.extents.iter().map(|e| e.count).sum()
    }

    /// Tramo que contiene el clúster `vcn` del fichero.
    pub fn extent_at(&self, vcn: u64) -> Option<&Extent> {
        let i = self.extents.partition_point(|e| e.vcn + e.count <= vcn);
        self.extents.get(i).filter(|e| e.vcn <= vcn)
    }

    /// Clústeres del montículo en orden del fichero.
    pub fn clusters_iter(&self) -> impl Iterator<Item = (u64, u32, ExtentKind)> + '_ {
        self.extents
            .iter()
            .flat_map(|e| (0..e.count).map(move |i| (e.vcn + i, e.cluster + i as u32, e.kind)))
    }
}

/// Construye tramos con detección exacta de clústeres repetidos.
struct Builder {
    closed: BTreeMap<u32, u64>,
    extents: Vec<Extent>,
}

impl Builder {
    fn seen(&self, c: u32) -> bool {
        let in_closed = self
            .closed
            .range(..=c)
            .next_back()
            .is_some_and(|(&s, &n)| u64::from(c) < u64::from(s) + n);
        in_closed
            || self
                .extents
                .last()
                .is_some_and(|e| c >= e.cluster && u64::from(c) < u64::from(e.cluster) + e.count)
    }

    /// Añade el clúster `c` como el `vcn` del fichero. `Err` si hay demasiados tramos.
    fn push(&mut self, vcn: u64, c: u32, kind: ExtentKind) -> Result<(), ()> {
        if let Some(e) = self.extents.last_mut() {
            if e.kind == kind && u64::from(e.cluster) + e.count == u64::from(c) {
                e.count += 1;
                return Ok(());
            }
            self.closed.insert(e.cluster, e.count);
        }
        if self.extents.len() >= MAX_EXTENTS {
            return Err(());
        }
        self.extents.push(Extent {
            vcn,
            cluster: c,
            count: 1,
            kind,
        });
        Ok(())
    }
}

/// Resuelve la disposición de `clusters` clústeres desde `first`. `deleted` marca como `Stale`
/// los enlaces de la FAT (no el primer clúster). `clusters = None` sigue la cadena hasta su fin
/// (directorio raíz) con un máximo de `max_clusters`.
pub(crate) fn resolve(
    boot: &BootSector,
    fat: &Fat,
    first: u32,
    clusters: Option<u64>,
    max_clusters: u64,
    no_fat_chain: bool,
    deleted: bool,
) -> Result<Layout, IoError> {
    let needed = clusters.unwrap_or(max_clusters).min(max_clusters);
    let mut layout = Layout {
        extents: Vec::new(),
        clusters: needed,
        no_fat_chain,
        issue: None,
    };
    if needed == 0 {
        return Ok(layout);
    }
    if !boot.is_valid_cluster(first) {
        layout.issue = Some(ChainIssue::FirstCluster(first));
        return Ok(layout);
    }
    if no_fat_chain {
        let last_valid = u64::from(boot.cluster_count) + 1;
        let avail = last_valid - u64::from(first) + 1;
        let count = needed.min(avail);
        layout.extents.push(Extent {
            vcn: 0,
            cluster: first,
            count,
            kind: ExtentKind::Exact,
        });
        if count < needed {
            layout.issue = Some(ChainIssue::BeyondHeap { vcn: count });
        }
        return Ok(layout);
    }
    let mut b = Builder {
        closed: BTreeMap::new(),
        extents: Vec::new(),
    };
    let mut c = first;
    let mut vcn = 0u64;
    let kind_of = |vcn: u64| {
        if deleted && vcn > 0 {
            ExtentKind::Stale
        } else {
            ExtentKind::Exact
        }
    };
    loop {
        if b.seen(c) {
            layout.issue = Some(ChainIssue::Repeated { vcn, cluster: c });
            break;
        }
        if b.push(vcn, c, kind_of(vcn)).is_err() {
            layout.issue = Some(ChainIssue::TooFragmented { vcn });
            break;
        }
        vcn += 1;
        if vcn == needed {
            break;
        }
        match fat.entry(c)? {
            FatEntry::Next(n) => c = n,
            FatEntry::EndOfChain => {
                if clusters.is_some() {
                    layout.issue = Some(ChainIssue::EarlyEnd { vcn });
                } else {
                    layout.clusters = vcn;
                }
                break;
            }
            FatEntry::Zero => {
                layout.issue = Some(ChainIssue::ZeroLink { vcn, cluster: c });
                break;
            }
            FatEntry::Bad => {
                layout.issue = Some(ChainIssue::BadLink { vcn, cluster: c });
                break;
            }
            FatEntry::Invalid(value) => {
                layout.issue = Some(ChainIssue::InvalidLink {
                    vcn,
                    cluster: c,
                    value,
                });
                break;
            }
            FatEntry::Unreadable => {
                layout.issue = Some(ChainIssue::UnreadableLink { vcn, cluster: c });
                break;
            }
        }
    }
    layout.extents = b.extents;
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::PagedTable;
    use mr_io::MemDevice;
    use std::sync::Arc;

    fn boot(count: u32) -> BootSector {
        let mut s = crate::boot::tests::sample();
        s[92..96].copy_from_slice(&count.to_le_bytes());
        crate::boot::parse_boot(&s).unwrap()
    }

    fn fat(entries: &[(u32, u32)]) -> Fat {
        let mut data = vec![0u8; 4096];
        for &(c, v) in entries {
            let o = c as usize * 4;
            data[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        let dev = Arc::new(MemDevice::new(data, 512).unwrap());
        Fat::new(PagedTable::contiguous(dev, 0, 4000, 0), 1000)
    }

    const EOC: u32 = 0xFFFF_FFFF;

    #[test]
    fn contiguous_and_chained_layouts() {
        let b = boot(1000);
        let f = fat(&[(10, 11), (11, 20), (20, 21), (21, EOC)]);
        let l = resolve(&b, &f, 10, Some(4), 1 << 20, false, false).unwrap();
        assert_eq!(l.issue, None);
        assert_eq!(
            l.extents,
            vec![
                Extent {
                    vcn: 0,
                    cluster: 10,
                    count: 2,
                    kind: ExtentKind::Exact
                },
                Extent {
                    vcn: 2,
                    cluster: 20,
                    count: 2,
                    kind: ExtentKind::Exact
                },
            ]
        );
        assert_eq!(l.extent_at(3).unwrap().cluster, 20);
        assert!(l.extent_at(4).is_none());
        // Borrado: el primer clúster es exacto y los enlaces, no verificados.
        let d = resolve(&b, &f, 10, Some(4), 1 << 20, false, true).unwrap();
        assert_eq!(d.extents[0].count, 1);
        assert!(d.extents[1..].iter().all(|e| e.kind == ExtentKind::Stale));
        assert_eq!(d.mapped_clusters(), 4);
        // Contiguo: la FAT no se lee.
        let n = resolve(&b, &f, 500, Some(10), 1 << 20, true, true).unwrap();
        assert_eq!(
            n.extents,
            vec![Extent {
                vcn: 0,
                cluster: 500,
                count: 10,
                kind: ExtentKind::Exact
            }]
        );
        let o = resolve(&b, &f, 995, Some(10), 1 << 20, true, false).unwrap();
        assert_eq!(o.mapped_clusters(), 7);
        assert_eq!(o.issue, Some(ChainIssue::BeyondHeap { vcn: 7 }));
        // Raíz: hasta el fin de cadena.
        let r = resolve(&b, &f, 10, None, 100, false, false).unwrap();
        assert_eq!((r.clusters, r.issue), (4, None));
    }

    #[test]
    fn broken_chains_are_typed_and_never_repeat_clusters() {
        let b = boot(1000);
        type Case = (Vec<(u32, u32)>, &'static str, u64);
        let cases: Vec<Case> = vec![
            (vec![(10, 11), (11, EOC)], "chain_early_end", 2),
            (vec![(10, 11)], "chain_zero_link", 2),
            (vec![(10, 0xFFFF_FFF7)], "chain_bad_cluster", 1),
            (vec![(10, 5000)], "chain_invalid_link", 1),
            (
                vec![(10, 11), (11, 12), (12, 11)],
                "chain_repeated_cluster",
                3,
            ),
            (vec![(10, 11), (11, 10)], "chain_repeated_cluster", 2),
            (vec![(10, 10)], "chain_repeated_cluster", 1),
        ];
        for (entries, code, mapped) in cases {
            let l = resolve(&b, &fat(&entries), 10, Some(8), 1 << 20, false, false).unwrap();
            assert_eq!(l.issue.unwrap().code(), code, "{entries:?}");
            assert_eq!(l.mapped_clusters(), mapped, "{entries:?}");
            assert_eq!(l.issue.unwrap().vcn(), mapped);
        }
        let l = resolve(&b, &fat(&[]), 1, Some(1), 1 << 20, false, false).unwrap();
        assert_eq!(l.issue, Some(ChainIssue::FirstCluster(1)));
        // FAT ilegible (la entrada 1000 queda fuera de la tabla de 4000 bytes).
        let l = resolve(&b, &fat(&[(10, 1000)]), 10, Some(3), 1 << 20, false, false).unwrap();
        assert_eq!(l.issue.unwrap().code(), "chain_unreadable_link");
    }

    #[test]
    fn crossing_into_an_earlier_extent_is_detected() {
        // 10 -> 11 -> 12 -> 30 -> 31 -> 11: vuelve al interior de un tramo cerrado.
        let b = boot(1000);
        let f = fat(&[(10, 11), (11, 12), (12, 30), (30, 31), (31, 11)]);
        let l = resolve(&b, &f, 10, Some(10), 1 << 20, false, false).unwrap();
        assert_eq!(
            l.issue,
            Some(ChainIssue::Repeated {
                vcn: 5,
                cluster: 11
            })
        );
        let all: Vec<u32> = l.clusters_iter().map(|(_, c, _)| c).collect();
        assert_eq!(all, [10, 11, 12, 30, 31]);
    }
}
