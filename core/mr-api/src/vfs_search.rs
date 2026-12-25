//! Búsqueda por nombre en el árbol virtual y mapa de clústeres NTFS (#100) como operaciones y
//! tareas cancelables con progreso (`mr_vfs::search`, `mr_vfs::clusters`,
//! `mr_vfs::clusters_ntfs`). Formatos en `docs/formatos/vfs.md` y
//! `docs/formatos/mapa-clusteres.md`.

use std::sync::Arc;

use mr_fs_ntfs::NtfsVolume;
use mr_vfs::clusters::{
    self, ClusterExtent, ClusterMapOptions, ClusterMapPage, ClusterQuery, ClusterSummary,
};
use mr_vfs::clusters_ntfs::NtfsClaims;
use mr_vfs::{NodeId, SearchQuery, SearchResult, Vfs, VfsError};

use crate::task::{Task, TaskContext};
use crate::{ApiError, Result};

/// Busca por nombre en el árbol virtual (orden del recorrido, resultados acotados). Progreso:
/// nodos visitados sobre el total; al cancelar, [`ApiError::Cancelled`].
pub fn vfs_find(vfs: &Vfs, q: &SearchQuery, ctx: &TaskContext) -> Result<SearchResult> {
    mr_vfs::search(vfs, q, ctx)?.ok_or(ApiError::Cancelled)
}

/// Lanza [`vfs_find`] en segundo plano.
pub fn start_vfs_find_task(vfs: Arc<Vfs>, q: SearchQuery) -> Result<Arc<Task<SearchResult>>> {
    Task::spawn(move |ctx| vfs_find(&vfs, &q, ctx))
}

/// Recorre el mapa de clústeres de todo el volumen NTFS y entrega cada tramo, en orden, al
/// receptor (que devuelve `false` para parar). Memoria acotada por `opts`, no por el volumen.
/// Progreso en clústeres.
pub fn cluster_map_ntfs_scan(
    vol: &NtfsVolume,
    opts: &ClusterMapOptions,
    sink: &mut dyn FnMut(&ClusterExtent) -> bool,
    ctx: &TaskContext,
) -> Result<ClusterSummary> {
    let mut src = NtfsClaims::new(vol)?;
    let total = vol.geometry().total_clusters;
    clusters::scan(&mut src, &[(0, total)], opts, sink, ctx)?.ok_or(ApiError::Cancelled)
}

/// Página del mapa de clústeres desde el clúster `from` (como mucho `max_extents` tramos) con el
/// resumen de todo el volumen.
pub fn cluster_map_ntfs(
    vol: &NtfsVolume,
    from: u64,
    max_extents: usize,
    opts: &ClusterMapOptions,
    ctx: &TaskContext,
) -> Result<ClusterMapPage> {
    let mut src = NtfsClaims::new(vol)?;
    clusters::map_page(&mut src, from, max_extents, opts, ctx)?.ok_or(ApiError::Cancelled)
}

/// Lanza [`cluster_map_ntfs`] en segundo plano.
pub fn start_cluster_map_task(
    vol: Arc<NtfsVolume>,
    from: u64,
    max_extents: usize,
    opts: ClusterMapOptions,
) -> Result<Arc<Task<ClusterMapPage>>> {
    Task::spawn(move |ctx| cluster_map_ntfs(&vol, from, max_extents, &opts, ctx))
}

/// Qué se consulta en el mapa de clústeres.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClusterTarget {
    /// Tramos `(lcn, clústeres)` del volumen.
    Clusters(Vec<(u64, u64)>),
    /// Un nodo del árbol virtual: los clústeres de su registro de origen.
    Node(NodeId),
}

/// Clasifica los clústeres de `target` y lista quién los reclama (dueños en uso y borrados). Un
/// nodo sin referencia al origen (carpeta sintética) es un argumento no válido. Si el registro del
/// nodo se reutilizó o no se puede leer, el resultado no tiene tramos y lleva el motivo en
/// [`ClusterQuery::object_issues`]: nunca los clústeres de otro fichero.
pub fn cluster_query_ntfs(
    vol: &NtfsVolume,
    vfs: Option<&Vfs>,
    target: &ClusterTarget,
    max_extents: usize,
    opts: &ClusterMapOptions,
    ctx: &TaskContext,
) -> Result<ClusterQuery> {
    let mut src = NtfsClaims::new(vol)?;
    let r = match target {
        ClusterTarget::Clusters(ranges) => {
            clusters::query(&mut src, ranges, max_extents, opts, ctx)?
        }
        ClusterTarget::Node(n) => {
            let vfs = vfs.ok_or_else(|| {
                ApiError::InvalidArgument("la consulta por nodo necesita el árbol virtual".into())
            })?;
            let info = vfs.node(*n).ok_or(VfsError::NoSuchNode(n.0))?;
            let origin = info.origin.ok_or_else(|| {
                ApiError::InvalidArgument(format!(
                    "el nodo {} es una carpeta sintética: no ocupa clústeres",
                    n.0
                ))
            })?;
            clusters::query_object(
                &mut src,
                origin.record,
                Some(origin.sequence),
                max_extents,
                opts,
                ctx,
            )?
        }
    };
    r.ok_or(ApiError::Cancelled)
}

/// Lanza [`cluster_query_ntfs`] en segundo plano.
pub fn start_cluster_query_task(
    vol: Arc<NtfsVolume>,
    vfs: Option<Arc<Vfs>>,
    target: ClusterTarget,
    max_extents: usize,
    opts: ClusterMapOptions,
) -> Result<Arc<Task<ClusterQuery>>> {
    Task::spawn(move |ctx| {
        cluster_query_ntfs(&vol, vfs.as_deref(), &target, max_extents, &opts, ctx)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_fs_ntfs::testvol::{tree_volume, TREE_DATA_LCN};
    use mr_vfs::clusters::{ClaimKind, ClusterClass};
    use mr_vfs::{NamePattern, NtfsBuildOptions};

    fn volume() -> (tempfile::TempDir, Arc<NtfsVolume>) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("arbol.img");
        std::fs::write(&p, tree_volume(true).image).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        (dir, Arc::new(crate::ntfs_open(&src).unwrap()))
    }

    #[test]
    fn find_task_and_cancellation() {
        let (_d, vol) = volume();
        let v = crate::vfs_build_ntfs(&vol, &NtfsBuildOptions::default(), &TaskContext::detached())
            .unwrap();
        let q = SearchQuery {
            pattern: NamePattern::parse("ÑANDÚ*").unwrap(),
            ..SearchQuery::default()
        };
        let t = start_vfs_find_task(Arc::clone(&v), q.clone()).unwrap();
        let r = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(r.hits.len(), 1);
        assert_eq!(v.path(r.hits[0]), "/Docs/ñandú.bin");
        let (done, total) = t.progress();
        assert_eq!(done, total);
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        assert!(matches!(vfs_find(&v, &q, &ctx), Err(ApiError::Cancelled)));
        let bad = SearchQuery {
            max_results: 0,
            ..q
        };
        assert!(matches!(
            vfs_find(&v, &bad, &TaskContext::detached()),
            Err(ApiError::Vfs(_))
        ));
    }

    #[test]
    fn cluster_map_tasks_pages_and_queries() {
        let (_d, vol) = volume();
        let total = vol.geometry().total_clusters;
        let t =
            start_cluster_map_task(Arc::clone(&vol), 0, 4, ClusterMapOptions::default()).unwrap();
        let p = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(t.progress(), (total, total));
        assert_eq!(p.summary.covered, total);
        assert_eq!(p.extents.len(), 4);
        assert!(p.next.is_some());
        let mut n = 0u64;
        let s = cluster_map_ntfs_scan(
            &vol,
            &ClusterMapOptions::default(),
            &mut |e| {
                n += e.count;
                true
            },
            &TaskContext::detached(),
        )
        .unwrap();
        assert_eq!((n, s.covered), (total, total));

        let v = crate::vfs_build_ntfs(&vol, &NtfsBuildOptions::default(), &TaskContext::detached())
            .unwrap();
        let node = v.find("/Docs/ñandú.bin").unwrap();
        let t = start_cluster_query_task(
            Arc::clone(&vol),
            Some(Arc::clone(&v)),
            ClusterTarget::Node(node),
            100,
            ClusterMapOptions::default(),
        )
        .unwrap();
        let q = t.wait().unwrap();
        assert_eq!(q.ranges, vec![(TREE_DATA_LCN, 1)]);
        assert_eq!(q.extents[0].class, ClusterClass::Live);
        assert_eq!(q.owners(), vec![(20, ClaimKind::Live)]);
        let q = cluster_query_ntfs(
            &vol,
            None,
            &ClusterTarget::Clusters(vec![(TREE_DATA_LCN, 1)]),
            10,
            &ClusterMapOptions::default(),
            &TaskContext::detached(),
        )
        .unwrap();
        assert_eq!(q.extents[0].owner, Some(20));
        // Errores: carpeta sintética, sin árbol, tramo fuera del volumen y cancelación.
        let meta = *v
            .children(NodeId::ROOT)
            .iter()
            .find(|c| v.kind(**c) == Some(mr_vfs::NodeKind::Synthetic))
            .unwrap();
        for (vfs, target) in [
            (Some(&*v), ClusterTarget::Node(meta)),
            (None, ClusterTarget::Node(node)),
            (None, ClusterTarget::Clusters(vec![(total, 1)])),
        ] {
            assert!(cluster_query_ntfs(
                &vol,
                vfs,
                &target,
                10,
                &ClusterMapOptions::default(),
                &TaskContext::detached()
            )
            .is_err());
        }
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        assert!(matches!(
            cluster_map_ntfs(&vol, 0, 10, &ClusterMapOptions::default(), &ctx),
            Err(ApiError::Cancelled)
        ));
    }

    /// Volumen del árbol con el registro 23 (citado con secuencia 1 por /Docs/reusado.txt)
    /// sustituido por uno de secuencia `seq` cuyo `$DATA` ocupa el clúster 250.
    fn query_reused(seq: u16, in_use: bool) -> ClusterQuery {
        use mr_fs_ntfs::testvol::{encode_runs, file_name, fref, non_resident, record, res};
        let mut s = tree_volume(true);
        s.put_record(
            23,
            &record(
                23,
                seq,
                u16::from(in_use),
                &[
                    res(0x10, "", &[0x10; 72], 0),
                    res(
                        0x30,
                        "",
                        &file_name(fref(16, 1), "nuevo.bin", 1, 0x20, 4096),
                        1,
                    ),
                    non_resident(
                        0x80,
                        "",
                        0,
                        0,
                        &encode_runs(&[(Some(250), 1)]),
                        4096,
                        4096,
                        4096,
                    ),
                ],
                1024,
            ),
        );
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("arbol.img");
        std::fs::write(&p, s.image).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = crate::ntfs_open(&src).unwrap();
        let ctx = TaskContext::detached();
        let v = crate::vfs_build_ntfs(&vol, &NtfsBuildOptions::default(), &ctx).unwrap();
        // El nodo citado con secuencia 1, sea residual o (si el registro es suyo) el de la MFT.
        let n = v
            .find("/Docs/reusado.txt")
            .or_else(|| v.find("/Docs/nuevo.bin"))
            .unwrap();
        cluster_query_ntfs(
            &vol,
            Some(&v),
            &ClusterTarget::Node(n),
            100,
            &ClusterMapOptions::default(),
            &ctx,
        )
        .unwrap()
    }

    #[test]
    fn a_node_whose_record_was_reused_never_gets_the_clusters_of_the_new_file() {
        // En uso por otro fichero, o liberado otra vez por uno posterior.
        for (seq, in_use) in [(2, true), (3, false)] {
            let q = query_reused(seq, in_use);
            assert!(q.ranges.is_empty(), "{seq} {in_use}: {:?}", q.ranges);
            assert!(q.claims.is_empty() && q.extents.is_empty());
            assert!(
                q.summary.issues.iter().any(|i| i.code == "record_reused"),
                "{:?}",
                q.summary.issues
            );
        }
        // Liberado sin reutilizar (la secuencia avanza una): sus runs son los suyos.
        let q = query_reused(2, false);
        assert_eq!(q.ranges, vec![(250, 1)]);
        assert!(q.summary.issues.iter().all(|i| i.code != "record_reused"));
    }

    #[test]
    fn a_node_with_an_unusable_record_reports_unknown_clusters() {
        let (_d, vol) = volume();
        let ctx = TaskContext::detached();
        let v = crate::vfs_build_ntfs(&vol, &NtfsBuildOptions::default(), &ctx).unwrap();
        // El registro 25 está dañado.
        let n = v.find("/Docs/roto.txt").unwrap();
        let q = cluster_query_ntfs(
            &vol,
            Some(&v),
            &ClusterTarget::Node(n),
            100,
            &ClusterMapOptions::default(),
            &ctx,
        )
        .unwrap();
        assert!(q.ranges.is_empty());
        assert!(q.summary.issues.iter().any(|i| i.code == "record_unusable"));
    }
}
