//! Mapa de clústeres (#100): qué objeto del sistema de archivos ocupa cada clúster del volumen,
//! cuáles están libres o son metadatos, cuáles reclaman los borrados y dónde hay conflictos. Formato,
//! clases e informe en `docs/formatos/mapa-clusteres.md`; decisiones en ADR-044.
//!
//! **Independiente del sistema de archivos.** El motor solo conoce [`ClaimSource`]: una pasada
//! completa por los metadatos que entrega las **reclamaciones** ([`Claim`]: tramo de clústeres,
//! objeto dueño y tipo), la **asignación** del propio sistema de archivos ([`Allocation`]: mapa de
//! bits de NTFS, FAT...) y los tramos de un objeto (consulta por nodo). NTFS lo implementa en
//! [`crate::clusters_ntfs`]; FAT, exFAT y otros podrán añadirse sin tocar el motor.
//!
//! **Clases** ([`ClusterClass`]), por tramo, a partir de las reclamaciones de objetos en uso (vivo,
//! metadatos, clústeres defectuosos), las de borrados y la asignación:
//!
//! | Dueños en uso | Asignación | Borrados | Clase |
//! |---|---|---|---|
//! | 2 o más | cualquiera | cualquiera | `conflicto_varios_duenos` |
//! | 1 | libre | cualquiera | `conflicto_dueno_libre` |
//! | 1 | asignado o desconocida | cualquiera | `vivo`, `metadatos` o `defectuoso` |
//! | 0 | asignado | cualquiera | `asignado_sin_dueno` |
//! | 0 | desconocida | cualquiera | `desconocido` |
//! | 0 | libre | 0 / 1 / 2 o más | `libre` / `borrado` / `conflicto_varios_borrados` |
//!
//! Un dueño solo sale de metadatos leídos e interpretados: lo ilegible nunca da un dueño (un
//! registro ilegible no reclama nada y un bit ilegible del mapa es asignación desconocida). Si el
//! límite de reclamaciones obliga a descartar alguna en un clúster, ese clúster es
//! `conflicto_limite`, nunca una clase segura.
//!
//! **Memoria acotada.** El volumen se recorre por **ventanas** de clústeres `[lo, hi)`: en cada
//! pasada por los metadatos solo se guardan las reclamaciones que cortan la ventana; si superan
//! [`ClusterMapOptions::max_claims`], la ventana se reduce a la mediana de los inicios y se
//! descartan las que quedan fuera (se recogerán en la pasada siguiente). La asignación se pide por
//! trozos de [`ClusterMapOptions::chunk_clusters`]. Los tramos resultantes se entregan en orden de
//! clúster a un receptor (informe CSV, página, consulta) y no se guardan: la memoria es la de las
//! reclamaciones de una ventana más la del receptor. Un volumen sin presión de memoria se hace en
//! una sola pasada.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::io::{self, Write};

use crate::arena::Vfs;
use crate::ntfs::BuildObserver;
use crate::{flags, NodeId, NodeKind, Result, VfsError};

/// Reclamaciones guardadas por ventana por defecto (32 B cada una: 64 MiB).
pub const MAX_CLAIMS: usize = 2_000_000;
/// Clústeres de asignación pedidos de una vez por defecto.
pub const CHUNK_CLUSTERS: u64 = 1 << 20;
/// Tramos por defecto de una página o una consulta.
pub const DEFAULT_MAX_EXTENTS: usize = 10_000;
/// Tramos del sweep entre dos comprobaciones de cancelación.
const CHECK_EVERY: u64 = 1 << 16;

/// Asignación de un clúster según la estructura de asignación del propio sistema de archivos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Allocation {
    Free,
    Allocated,
    /// No se pudo leer (sector ilegible, mapa corto o inutilizable).
    Unknown,
}

impl Allocation {
    pub fn code(self) -> &'static str {
        match self {
            Allocation::Free => "libre",
            Allocation::Allocated => "asignado",
            Allocation::Unknown => "desconocida",
        }
    }
}

/// Tipo de una reclamación.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClaimKind {
    /// Objeto en uso del usuario (fichero o directorio).
    Live,
    /// Objeto en uso del sistema de archivos (NTFS: registros 0 a 15 salvo la raíz y el contenido
    /// de `$Extend`).
    Metadata,
    /// Lista de clústeres defectuosos del sistema de archivos (NTFS: `$BadClus:$Bad`).
    BadClusters,
    /// Objeto no en uso (borrado) que conserva su lista de clústeres.
    Deleted,
}

impl ClaimKind {
    pub fn code(self) -> &'static str {
        match self {
            ClaimKind::Live => "vivo",
            ClaimKind::Metadata => "metadatos",
            ClaimKind::BadClusters => "defectuoso",
            ClaimKind::Deleted => "borrado",
        }
    }

    /// `true` salvo en los borrados.
    pub fn in_use(self) -> bool {
        self != ClaimKind::Deleted
    }
}

/// Clústeres `[start, end)` reclamados por el objeto `owner` (NTFS: registro base de la MFT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Claim {
    pub start: u64,
    pub end: u64,
    pub owner: u64,
    pub kind: ClaimKind,
}

/// Problema del origen que limita el mapa (registros ilegibles, mapa de asignación corto...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapIssue {
    pub code: &'static str,
    pub count: u64,
    pub text: String,
}

/// Origen de un mapa de clústeres (ver el módulo).
pub trait ClaimSource {
    fn total_clusters(&self) -> u64;
    fn cluster_size(&self) -> u32;
    /// Una pasada completa por los metadatos: cada reclamación va a `sink`. Progreso en las
    /// unidades del origen; `Ok(false)` si se canceló.
    fn claims(&mut self, sink: &mut dyn FnMut(Claim), obs: &dyn BuildObserver) -> Result<bool>;
    /// Asignación de `[lcn, lcn + count)` en tramos `(lcn, clústeres, asignación)` ordenados.
    fn allocation(&mut self, lcn: u64, count: u64) -> Result<Vec<(u64, u64, Allocation)>>;
    /// Problemas encontrados (después de una pasada).
    fn issues(&self) -> Vec<MapIssue>;
    /// Tramos que reclama el objeto `object` (consulta por nodo). Con `generation` (NTFS: número
    /// de secuencia de la referencia), solo si el objeto sigue siendo el de esa generación: si su
    /// registro se reutilizó, los tramos son de otro y no se entregan. Lo que no se pueda saber va
    /// en [`ObjectExtents::issues`].
    fn object_extents(&mut self, object: u64, generation: Option<u16>) -> Result<ObjectExtents>;
}

/// Tramos de un objeto.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectExtents {
    /// `(lcn, clústeres)`.
    pub ranges: Vec<(u64, u64)>,
    /// Motivos por los que los tramos no se conocen o no están todos.
    pub issues: Vec<MapIssue>,
}

/// Conflicto tipado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConflictKind {
    /// Dos o más objetos en uso reclaman el clúster (clústeres cruzados).
    MultipleOwners,
    /// Un objeto en uso lo reclama pero la asignación dice libre.
    OwnerMarkedFree,
    /// Libre y reclamado por dos o más borrados: no se sabe cuál lo escribió el último.
    MultipleDeleted,
    /// Se descartaron reclamaciones por el límite de memoria: la clase no es segura.
    Truncated,
}

/// Clase de un tramo de clústeres (ver la tabla del módulo).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClusterClass {
    Free,
    Live,
    Metadata,
    BadClusters,
    Deleted,
    AllocatedUnowned,
    Unknown,
    Conflict(ConflictKind),
}

impl ClusterClass {
    pub const ALL: [ClusterClass; 11] = [
        ClusterClass::Free,
        ClusterClass::Live,
        ClusterClass::Metadata,
        ClusterClass::BadClusters,
        ClusterClass::Deleted,
        ClusterClass::AllocatedUnowned,
        ClusterClass::Unknown,
        ClusterClass::Conflict(ConflictKind::MultipleOwners),
        ClusterClass::Conflict(ConflictKind::OwnerMarkedFree),
        ClusterClass::Conflict(ConflictKind::MultipleDeleted),
        ClusterClass::Conflict(ConflictKind::Truncated),
    ];

    /// Código estable (CLI, CSV, JSON).
    pub fn code(self) -> &'static str {
        match self {
            ClusterClass::Free => "libre",
            ClusterClass::Live => "vivo",
            ClusterClass::Metadata => "metadatos",
            ClusterClass::BadClusters => "defectuoso",
            ClusterClass::Deleted => "borrado",
            ClusterClass::AllocatedUnowned => "asignado_sin_dueno",
            ClusterClass::Unknown => "desconocido",
            ClusterClass::Conflict(ConflictKind::MultipleOwners) => "conflicto_varios_duenos",
            ClusterClass::Conflict(ConflictKind::OwnerMarkedFree) => "conflicto_dueno_libre",
            ClusterClass::Conflict(ConflictKind::MultipleDeleted) => "conflicto_varios_borrados",
            ClusterClass::Conflict(ConflictKind::Truncated) => "conflicto_limite",
        }
    }

    pub fn from_code(s: &str) -> Option<ClusterClass> {
        ClusterClass::ALL.into_iter().find(|c| c.code() == s)
    }

    /// Texto para mostrar.
    pub fn label(self) -> &'static str {
        match self {
            ClusterClass::Free => "libres",
            ClusterClass::Live => "de ficheros y directorios vivos",
            ClusterClass::Metadata => "de metadatos del sistema de archivos",
            ClusterClass::BadClusters => "marcados como defectuosos",
            ClusterClass::Deleted => "libres reclamados por un borrado",
            ClusterClass::AllocatedUnowned => "asignados sin dueño conocido",
            ClusterClass::Unknown => "de asignación desconocida",
            ClusterClass::Conflict(ConflictKind::MultipleOwners) => {
                "CONFLICTO: varios dueños en uso"
            }
            ClusterClass::Conflict(ConflictKind::OwnerMarkedFree) => {
                "CONFLICTO: con dueño pero libres en el mapa"
            }
            ClusterClass::Conflict(ConflictKind::MultipleDeleted) => {
                "CONFLICTO: libres reclamados por varios borrados"
            }
            ClusterClass::Conflict(ConflictKind::Truncated) => {
                "CONFLICTO: límite de reclamaciones alcanzado"
            }
        }
    }

    pub fn is_conflict(self) -> bool {
        matches!(self, ClusterClass::Conflict(_))
    }

    /// Posición en [`ClusterClass::ALL`].
    pub fn index(self) -> usize {
        ClusterClass::ALL
            .iter()
            .position(|c| *c == self)
            .expect("todas las clases están en ALL")
    }
}

/// Tramo de clústeres contiguos con la misma clasificación.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterExtent {
    pub lcn: u64,
    pub count: u64,
    pub class: ClusterClass,
    pub allocation: Allocation,
    /// Dueño en uso (el menor si hay varios).
    pub owner: Option<u64>,
    /// Dueños en uso distintos.
    pub owners: u32,
    /// Borrado que lo reclama (el menor si hay varios).
    pub deleted: Option<u64>,
    /// Borrados distintos que lo reclaman.
    pub deleted_claims: u32,
}

impl ClusterExtent {
    pub fn end(&self) -> u64 {
        self.lcn + self.count
    }

    fn same_class(&self, o: &ClusterExtent) -> bool {
        self.class == o.class
            && self.allocation == o.allocation
            && self.owner == o.owner
            && self.owners == o.owners
            && self.deleted == o.deleted
            && self.deleted_claims == o.deleted_claims
    }
}

/// Opciones del motor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterMapOptions {
    /// Reclamaciones guardadas por ventana (mínimo 1).
    pub max_claims: usize,
    /// Clústeres de asignación pedidos de una vez (mínimo 1).
    pub chunk_clusters: u64,
}

impl Default for ClusterMapOptions {
    fn default() -> Self {
        ClusterMapOptions {
            max_claims: MAX_CLAIMS,
            chunk_clusters: CHUNK_CLUSTERS,
        }
    }
}

/// Resumen de un recorrido.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClusterSummary {
    pub total_clusters: u64,
    pub cluster_size: u32,
    /// Clústeres clasificados (los de los tramos pedidos, o hasta `stopped_at`).
    pub covered: u64,
    /// Clústeres por clase (índice = [`ClusterClass::index`]).
    pub by_class: [u64; 11],
    pub extents: u64,
    /// Pasadas por los metadatos (ventanas).
    pub passes: u32,
    /// Máximo de reclamaciones guardadas a la vez.
    pub peak_claims: usize,
    pub issues: Vec<MapIssue>,
    /// El receptor pidió parar: siguiente clúster sin entregar.
    pub stopped_at: Option<u64>,
}

impl ClusterSummary {
    pub fn clusters(&self, c: ClusterClass) -> u64 {
        self.by_class[c.index()]
    }

    /// Clústeres en conflicto (todas las clases de conflicto).
    pub fn conflicts(&self) -> u64 {
        ClusterClass::ALL
            .iter()
            .filter(|c| c.is_conflict())
            .map(|c| self.clusters(*c))
            .sum()
    }
}

/// Tramos `(lcn, clústeres)` ordenados, unidos y recortados al volumen, como `[inicio, fin)`.
fn normalize(ranges: &[(u64, u64)], total: u64) -> Vec<(u64, u64)> {
    let mut v: Vec<(u64, u64)> = ranges
        .iter()
        .filter_map(|&(l, n)| {
            let e = l.saturating_add(n).min(total);
            (l < e).then_some((l, e))
        })
        .collect();
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// ¿Corta `[s, e)` alguno de los tramos?
fn intersects(ranges: &[(u64, u64)], s: u64, e: u64) -> bool {
    let i = ranges.partition_point(|r| r.1 <= s);
    ranges.get(i).is_some_and(|r| r.0 < e)
}

/// Progreso global: clústeres de los tramos pedidos, monótono.
struct Progress<'a> {
    obs: &'a dyn BuildObserver,
    total: u64,
    last: Cell<u64>,
    /// Clústeres pedidos antes de la ventana y los de la ventana actual.
    before: Cell<u64>,
    window: Cell<u64>,
}

impl Progress<'_> {
    fn report(&self, v: u64) {
        let v = v.min(self.total).max(self.last.get());
        self.last.set(v);
        self.obs.progress(v, self.total);
    }
}

impl BuildObserver for Progress<'_> {
    fn cancelled(&self) -> bool {
        self.obs.cancelled()
    }
    fn progress(&self, done: u64, total: u64) {
        let part = if total == 0 {
            0
        } else {
            (u128::from(done.min(total)) * u128::from(self.window.get()) / u128::from(total)) as u64
        };
        self.report(self.before.get() + part);
    }
}

/// Clústeres de `ranges` dentro de `[lo, hi)`.
fn covered_in(ranges: &[(u64, u64)], lo: u64, hi: u64) -> u64 {
    ranges
        .iter()
        .map(|&(s, e)| e.min(hi).saturating_sub(s.max(lo)))
        .sum()
}

/// Reclamaciones de una ventana.
struct Window {
    hi: u64,
    claims: Vec<Claim>,
    truncated: bool,
}

/// Una pasada: reclamaciones que cortan `[lo, hi)` y los tramos pedidos, reduciendo `hi` si no
/// caben. `None` si se canceló.
fn collect(
    src: &mut dyn ClaimSource,
    ranges: &[(u64, u64)],
    lo: u64,
    hi: u64,
    budget: usize,
    prog: &Progress<'_>,
) -> Result<Option<Window>> {
    let hi = Cell::new(hi);
    prog.window.set(covered_in(ranges, lo, hi.get()));
    let mut claims: Vec<Claim> = Vec::new();
    let mut truncated = false;
    let mut sink = |c: Claim| {
        let s = c.start.max(lo);
        let e = c.end.min(hi.get());
        if s >= e || !intersects(ranges, s, e) {
            return;
        }
        claims.push(Claim {
            start: s,
            end: e,
            ..c
        });
        if claims.len() <= budget {
            return;
        }
        if hi.get() - lo > 1 {
            let k = claims.len() / 2;
            claims.select_nth_unstable_by_key(k, |c| c.start);
            let new_hi = claims[k].start.max(lo + 1);
            hi.set(new_hi);
            claims.retain(|c| c.start < new_hi);
            for c in &mut claims {
                c.end = c.end.min(new_hi);
            }
            prog.window.set(covered_in(ranges, lo, new_hi));
        }
        while claims.len() > budget {
            // Solo queda un clúster en la ventana: no cabe todo lo que lo reclama.
            claims.pop();
            truncated = true;
        }
    };
    if !src.claims(&mut sink, prog)? {
        return Ok(None);
    }
    Ok(Some(Window {
        hi: hi.get(),
        claims,
        truncated,
    }))
}

/// Reclamaciones activas en el barrido.
#[derive(Default)]
struct Active {
    /// Fin de cada reclamación activa.
    ends: BinaryHeap<Reverse<(u64, u8, u64)>>,
    /// (grupo: 0 en uso, 1 borrado; dueño) → (multiplicidad, tipo de la primera).
    owners: BTreeMap<(u8, u64), (u32, ClaimKind)>,
    in_use: u32,
    deleted: u32,
}

impl Active {
    fn add(&mut self, c: &Claim) {
        let g = u8::from(!c.kind.in_use());
        self.ends.push(Reverse((c.end, g, c.owner)));
        let e = self.owners.entry((g, c.owner)).or_insert((0, c.kind));
        if e.0 == 0 {
            if g == 0 {
                self.in_use += 1;
            } else {
                self.deleted += 1;
            }
        }
        e.0 += 1;
    }

    fn expire(&mut self, at: u64) {
        while let Some(Reverse((end, g, owner))) = self.ends.peek().copied() {
            if end > at {
                break;
            }
            self.ends.pop();
            if let Some(e) = self.owners.get_mut(&(g, owner)) {
                e.0 -= 1;
                if e.0 == 0 {
                    self.owners.remove(&(g, owner));
                    if g == 0 {
                        self.in_use -= 1;
                    } else {
                        self.deleted -= 1;
                    }
                }
            }
        }
    }

    fn next_end(&self) -> Option<u64> {
        self.ends.peek().map(|Reverse((e, _, _))| *e)
    }

    fn classify(&self, lcn: u64, count: u64, a: Allocation, truncated: bool) -> ClusterExtent {
        let first_in_use = self.owners.range(..(1, 0)).next();
        let first_deleted = self.owners.range((1, 0)..).next();
        let class = if truncated {
            ClusterClass::Conflict(ConflictKind::Truncated)
        } else if self.in_use >= 2 {
            ClusterClass::Conflict(ConflictKind::MultipleOwners)
        } else if let Some((_, (_, kind))) = first_in_use {
            if a == Allocation::Free {
                ClusterClass::Conflict(ConflictKind::OwnerMarkedFree)
            } else {
                match kind {
                    ClaimKind::Metadata => ClusterClass::Metadata,
                    ClaimKind::BadClusters => ClusterClass::BadClusters,
                    _ => ClusterClass::Live,
                }
            }
        } else {
            match (a, self.deleted) {
                (Allocation::Allocated, _) => ClusterClass::AllocatedUnowned,
                (Allocation::Unknown, _) => ClusterClass::Unknown,
                (Allocation::Free, 0) => ClusterClass::Free,
                (Allocation::Free, 1) => ClusterClass::Deleted,
                (Allocation::Free, _) => ClusterClass::Conflict(ConflictKind::MultipleDeleted),
            }
        };
        ClusterExtent {
            lcn,
            count,
            class,
            allocation: a,
            owner: first_in_use.map(|((_, o), _)| *o),
            owners: self.in_use,
            deleted: first_deleted.map(|((_, o), _)| *o),
            deleted_claims: self.deleted,
        }
    }
}

/// Une tramos contiguos iguales y los entrega al receptor.
struct Merger<'a> {
    pending: Option<ClusterExtent>,
    sink: &'a mut dyn FnMut(&ClusterExtent) -> bool,
    summary: ClusterSummary,
    stopped: bool,
}

impl Merger<'_> {
    fn push(&mut self, e: ClusterExtent) {
        if self.stopped {
            return;
        }
        if let Some(p) = &mut self.pending {
            if p.end() == e.lcn && p.same_class(&e) {
                p.count += e.count;
                return;
            }
        }
        if let Some(p) = self.pending.replace(e) {
            self.emit(p);
        }
    }

    fn emit(&mut self, p: ClusterExtent) {
        self.summary.by_class[p.class.index()] += p.count;
        self.summary.covered += p.count;
        self.summary.extents += 1;
        if !(self.sink)(&p) {
            self.stopped = true;
            self.pending = None;
            self.summary.stopped_at = Some(p.end());
        }
    }

    fn flush(&mut self) {
        if let Some(p) = self.pending.take() {
            if !self.stopped {
                self.emit(p);
            }
        }
    }
}

/// Asignación de `[a, b)` sin huecos (lo que el origen no cubra es desconocido).
fn allocation_runs(
    src: &mut dyn ClaimSource,
    a: u64,
    b: u64,
) -> Result<Vec<(u64, u64, Allocation)>> {
    let mut out = Vec::new();
    let mut at = a;
    for (l, n, s) in src.allocation(a, b - a)? {
        let (s0, e0) = (l.max(at), l.saturating_add(n).min(b));
        if s0 >= e0 {
            continue;
        }
        if s0 > at {
            out.push((at, s0 - at, Allocation::Unknown));
        }
        out.push((s0, e0 - s0, s));
        at = e0;
    }
    if at < b {
        out.push((at, b - at, Allocation::Unknown));
    }
    Ok(out)
}

/// Recorre los tramos `ranges` (`(lcn, clústeres)`) del volumen y entrega al receptor los tramos
/// clasificados en orden de clúster (ver el módulo). El receptor devuelve `false` para parar.
/// `claim_sink` recibe cada reclamación activa (recortada a su ventana) para las consultas.
/// `Ok(None)` si se canceló.
fn run(
    src: &mut dyn ClaimSource,
    ranges: &[(u64, u64)],
    opts: &ClusterMapOptions,
    sink: &mut dyn FnMut(&ClusterExtent) -> bool,
    mut claim_sink: Option<&mut dyn FnMut(&Claim)>,
    obs: &dyn BuildObserver,
) -> Result<Option<ClusterSummary>> {
    let total = src.total_clusters();
    let ranges = normalize(ranges, total);
    let want: u64 = ranges.iter().map(|r| r.1 - r.0).sum();
    let budget = opts.max_claims.max(1);
    let chunk = opts.chunk_clusters.max(1);
    let prog = Progress {
        obs,
        total: want,
        last: Cell::new(0),
        before: Cell::new(0),
        window: Cell::new(0),
    };
    let mut m = Merger {
        pending: None,
        sink,
        summary: ClusterSummary {
            total_clusters: total,
            cluster_size: src.cluster_size(),
            ..ClusterSummary::default()
        },
        stopped: false,
    };
    let end_all = ranges.last().map_or(0, |r| r.1);
    let mut lo = ranges.first().map_or(0, |r| r.0);
    let mut steps = 0u64;
    while lo < end_all && !m.stopped {
        prog.before.set(covered_in(&ranges, 0, lo));
        let Some(mut w) = collect(src, &ranges, lo, end_all, budget, &prog)? else {
            return Ok(None);
        };
        m.summary.passes += 1;
        m.summary.peak_claims = m.summary.peak_claims.max(w.claims.len());
        w.claims.sort_unstable();
        let mut idx = 0usize;
        let mut act = Active::default();
        for &(rs, re) in &ranges {
            let (a, b) = (rs.max(lo), re.min(w.hi));
            if a >= b {
                continue;
            }
            let mut p = a;
            while p < b && !m.stopped {
                let chunk_end = b.min(p.saturating_add(chunk));
                for (al, an, st) in allocation_runs(src, p, chunk_end)? {
                    let mut q = al;
                    let qe = al + an;
                    while q < qe && !m.stopped {
                        while let Some(c) = w.claims.get(idx) {
                            if c.start > q {
                                break;
                            }
                            if c.end > q {
                                act.add(c);
                                if let Some(cs) = claim_sink.as_mut() {
                                    cs(c);
                                }
                            }
                            idx += 1;
                        }
                        act.expire(q);
                        let mut nxt = qe;
                        if let Some(c) = w.claims.get(idx) {
                            nxt = nxt.min(c.start);
                        }
                        if let Some(e) = act.next_end() {
                            nxt = nxt.min(e);
                        }
                        m.push(act.classify(q, nxt - q, st, w.truncated));
                        q = nxt;
                        steps += 1;
                        if steps.is_multiple_of(CHECK_EVERY) && obs.cancelled() {
                            return Ok(None);
                        }
                    }
                }
                p = chunk_end;
            }
        }
        lo = w.hi;
        prog.before.set(covered_in(&ranges, 0, lo));
        prog.window.set(0);
        prog.report(prog.before.get());
    }
    m.flush();
    if obs.cancelled() {
        return Ok(None);
    }
    m.summary.issues = src.issues();
    if m.summary.stopped_at.is_none() {
        prog.report(want);
    }
    Ok(Some(m.summary))
}

/// Recorre los tramos `ranges` (`(lcn, clústeres)`; todo el volumen con
/// `&[(0, src.total_clusters())]`) y entrega los tramos clasificados en orden de clúster al
/// receptor, que devuelve `false` para parar ([`ClusterSummary::stopped_at`]). La memoria no
/// depende del tamaño del volumen (ver el módulo). `Ok(None)` si se canceló.
pub fn scan(
    src: &mut dyn ClaimSource,
    ranges: &[(u64, u64)],
    opts: &ClusterMapOptions,
    sink: &mut dyn FnMut(&ClusterExtent) -> bool,
    obs: &dyn BuildObserver,
) -> Result<Option<ClusterSummary>> {
    run(src, ranges, opts, sink, None, obs)
}

/// Página del mapa completo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterMapPage {
    /// Resumen de **todo** el volumen.
    pub summary: ClusterSummary,
    /// Tramos que terminan después de `from`, como mucho `max_extents`.
    pub extents: Vec<ClusterExtent>,
    /// Primer clúster de la página siguiente (`None` si no hay más).
    pub next: Option<u64>,
}

/// Mapa completo del volumen con los tramos desde el clúster `from` (como mucho `max_extents`,
/// 1 o más). El resumen es siempre el del volumen entero: cada página es una pasada completa.
pub fn map_page(
    src: &mut dyn ClaimSource,
    from: u64,
    max_extents: usize,
    opts: &ClusterMapOptions,
    obs: &dyn BuildObserver,
) -> Result<Option<ClusterMapPage>> {
    if max_extents == 0 {
        return Err(VfsError::InvalidFilter(
            "el máximo de tramos de una página debe ser al menos 1".into(),
        ));
    }
    let total = src.total_clusters();
    let mut extents = Vec::new();
    let mut next = None;
    let mut sink = |e: &ClusterExtent| {
        if e.end() > from && next.is_none() {
            if extents.len() < max_extents {
                extents.push(*e);
            } else {
                next = Some(e.lcn);
            }
        }
        true
    };
    let Some(summary) = scan(src, &[(0, total)], opts, &mut sink, obs)? else {
        return Ok(None);
    };
    Ok(Some(ClusterMapPage {
        summary,
        extents,
        next,
    }))
}

/// Respuesta de una consulta por clústeres o por nodo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterQuery {
    /// Tramos consultados `(lcn, clústeres)`, ordenados y unidos.
    pub ranges: Vec<(u64, u64)>,
    /// Tramos clasificados (como mucho `max_extents`).
    pub extents: Vec<ClusterExtent>,
    pub extents_truncated: bool,
    /// Todas las reclamaciones que cortan los tramos consultados, recortadas a ellos y sin
    /// repetir (como mucho [`ClusterMapOptions::max_claims`]).
    pub claims: Vec<Claim>,
    pub claims_truncated: bool,
    /// Consulta por objeto: motivos por los que sus tramos no se conocen o no están todos (también
    /// en los avisos del resumen).
    pub object_issues: Vec<MapIssue>,
    /// De todos los tramos consultados, aunque `extents` esté truncado.
    pub summary: ClusterSummary,
}

impl ClusterQuery {
    /// Dueños distintos `(objeto, tipo)` de las reclamaciones, en orden.
    pub fn owners(&self) -> Vec<(u64, ClaimKind)> {
        let mut v: Vec<(u64, ClaimKind)> = self.claims.iter().map(|c| (c.owner, c.kind)).collect();
        v.sort_unstable();
        v.dedup();
        v
    }
}

/// Clasifica los clústeres de `ranges` (`(lcn, clústeres)`) y lista quién los reclama.
pub fn query(
    src: &mut dyn ClaimSource,
    ranges: &[(u64, u64)],
    max_extents: usize,
    opts: &ClusterMapOptions,
    obs: &dyn BuildObserver,
) -> Result<Option<ClusterQuery>> {
    let total = src.total_clusters();
    if let Some(&(l, n)) = ranges
        .iter()
        .find(|(l, n)| *n == 0 || l.saturating_add(*n) > total)
    {
        return Err(VfsError::InvalidFilter(format!(
            "tramo de clústeres no válido: {l}+{n} (el volumen tiene {total})"
        )));
    }
    let norm = normalize(ranges, total);
    let mut extents = Vec::new();
    let mut extents_truncated = false;
    let mut sink = |e: &ClusterExtent| {
        // Se sigue hasta el final: las reclamaciones y el resumen son de todos los tramos
        // consultados, no solo de los que caben en la lista.
        if extents.len() < max_extents.max(1) {
            extents.push(*e);
        } else {
            extents_truncated = true;
        }
        true
    };
    let limit = opts.max_claims.max(1);
    let mut claims: Vec<Claim> = Vec::new();
    let mut claims_truncated = false;
    let mut cs = |c: &Claim| {
        for &(s, e) in &norm {
            let (a, b) = (s.max(c.start), e.min(c.end));
            if a < b {
                if claims.len() >= limit {
                    claims_truncated = true;
                    return;
                }
                claims.push(Claim {
                    start: a,
                    end: b,
                    ..*c
                });
            }
        }
    };
    let Some(summary) = run(src, ranges, opts, &mut sink, Some(&mut cs), obs)? else {
        return Ok(None);
    };
    claims.sort_unstable();
    claims.dedup();
    // Las reclamaciones partidas por ventanas vuelven a unirse.
    let mut merged: Vec<Claim> = Vec::with_capacity(claims.len());
    for c in claims {
        match merged
            .iter_mut()
            .rev()
            .take(64)
            .find(|m| m.owner == c.owner && m.kind == c.kind && m.end == c.start)
        {
            Some(m) => m.end = c.end,
            None => merged.push(c),
        }
    }
    merged.sort_unstable();
    Ok(Some(ClusterQuery {
        ranges: norm.iter().map(|&(s, e)| (s, e - s)).collect(),
        extents,
        extents_truncated,
        claims: merged,
        claims_truncated,
        object_issues: Vec::new(),
        summary,
    }))
}

/// Consulta por objeto (nodo): sus tramos, clasificados, y quién más los reclama. `generation`:
/// ver [`ClaimSource::object_extents`].
pub fn query_object(
    src: &mut dyn ClaimSource,
    object: u64,
    generation: Option<u16>,
    max_extents: usize,
    opts: &ClusterMapOptions,
    obs: &dyn BuildObserver,
) -> Result<Option<ClusterQuery>> {
    let ObjectExtents { ranges, issues } = src.object_extents(object, generation)?;
    if ranges.is_empty() {
        let mut all = issues.clone();
        all.extend(src.issues());
        return Ok(Some(ClusterQuery {
            ranges: Vec::new(),
            extents: Vec::new(),
            extents_truncated: false,
            claims: Vec::new(),
            claims_truncated: false,
            object_issues: issues,
            summary: ClusterSummary {
                total_clusters: src.total_clusters(),
                cluster_size: src.cluster_size(),
                issues: all,
                ..ClusterSummary::default()
            },
        }));
    }
    let Some(mut q) = query(src, &ranges, max_extents, opts, obs)? else {
        return Ok(None);
    };
    q.summary.issues.splice(0..0, issues.iter().cloned());
    q.object_issues = issues;
    Ok(Some(q))
}

/// Índice de los nodos del árbol virtual por objeto de origen, para nombrar a los dueños.
#[derive(Debug, Clone, Default)]
pub struct OwnerIndex {
    /// (objeto, 1 si el nodo es una entrada borrada, nodo), ordenado.
    entries: Vec<(u64, u8, u32)>,
}

impl OwnerIndex {
    /// Índice de todos los nodos con referencia al origen (12 a 16 B por nodo).
    pub fn new(vfs: &Vfs) -> Self {
        let mut entries: Vec<(u64, u8, u32)> = (0..vfs.len() as u32)
            .map(NodeId)
            .filter(|id| vfs.kind(*id) != Some(NodeKind::Synthetic))
            .filter_map(|id| {
                let n = vfs.node(id)?;
                let o = n.origin?;
                // Un borrado que solo da una entrada de índice residual puede ser de una generación
                // anterior del registro: no nombra las reclamaciones del registro actual.
                if n.flags & flags::DELETED != 0 && n.flags & flags::FROM_MFT == 0 {
                    return None;
                }
                Some((o.record, u8::from(n.flags & flags::DELETED != 0), id.0))
            })
            .collect();
        entries.sort_unstable();
        OwnerIndex { entries }
    }

    /// Nodo de un dueño: para una reclamación en uso, el primer nodo no borrado con ese objeto;
    /// para un borrado, el nodo borrado que sale de su registro de la MFT (no una entrada residual,
    /// que puede ser de otro fichero con el mismo registro). Nunca se nombra a un fichero vivo como dueño de una
    /// reclamación de un borrado que reutilizó el mismo registro (ni al revés).
    pub fn node(&self, object: u64, kind: ClaimKind) -> Option<NodeId> {
        let want = u8::from(!kind.in_use());
        let i = self
            .entries
            .partition_point(|e| (e.0, e.1) < (object, want));
        self.entries
            .get(i)
            .filter(|e| e.0 == object && e.1 == want)
            .map(|e| NodeId(e.2))
    }
}

/// Cabecera del CSV de tramos.
pub const CSV_HEADER: &str = "lcn,clusteres,clase,asignacion,dueno,duenos,borrado,borrados,ruta";

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Fila CSV de un tramo (`ruta`: la del dueño en uso o, si no hay, la del borrado).
pub fn csv_row(e: &ClusterExtent, path: Option<&str>) -> String {
    let opt = |v: Option<u64>| v.map_or_else(String::new, |v| v.to_string());
    format!(
        "{},{},{},{},{},{},{},{},{}",
        e.lcn,
        e.count,
        e.class.code(),
        e.allocation.code(),
        opt(e.owner),
        e.owners,
        opt(e.deleted),
        e.deleted_claims,
        path.map(csv_field).unwrap_or_default()
    )
}

/// Informe de texto del resumen.
pub fn write_summary(w: &mut dyn Write, s: &ClusterSummary) -> io::Result<()> {
    let bytes = u128::from(s.total_clusters) * u128::from(s.cluster_size);
    writeln!(
        w,
        "Mapa de clústeres: {} clústeres de {} B ({} bytes); clasificados {}",
        s.total_clusters, s.cluster_size, bytes, s.covered
    )?;
    for c in ClusterClass::ALL {
        let n = s.clusters(c);
        if n == 0 && c.is_conflict() {
            continue;
        }
        let pct = if s.covered == 0 {
            0.0
        } else {
            n as f64 * 100.0 / s.covered as f64
        };
        writeln!(
            w,
            "  {:<27} {:>14}  {:>6.2} %  {}",
            c.code(),
            n,
            pct,
            c.label()
        )?;
    }
    writeln!(
        w,
        "Tramos: {}; pasadas por los metadatos: {}; reclamaciones en memoria como máximo: {}",
        s.extents, s.passes, s.peak_claims
    )?;
    if s.conflicts() > 0 {
        writeln!(w, "CONFLICTOS: {} clústeres", s.conflicts())?;
    }
    for i in &s.issues {
        writeln!(w, "aviso: {} ({}): {}", i.code, i.count, i.text)?;
    }
    if let Some(at) = s.stopped_at {
        writeln!(w, "recorrido detenido en el clúster {at}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ntfs::NoBuildObserver;

    /// Origen de prueba: reclamaciones y asignación fijas.
    struct Mock {
        total: u64,
        claims: Vec<Claim>,
        alloc: Vec<(u64, u64, Allocation)>,
        passes: u32,
    }

    fn cl(start: u64, n: u64, owner: u64, kind: ClaimKind) -> Claim {
        Claim {
            start,
            end: start + n,
            owner,
            kind,
        }
    }

    impl ClaimSource for Mock {
        fn total_clusters(&self) -> u64 {
            self.total
        }
        fn cluster_size(&self) -> u32 {
            4096
        }
        fn claims(&mut self, sink: &mut dyn FnMut(Claim), obs: &dyn BuildObserver) -> Result<bool> {
            self.passes += 1;
            let n = self.claims.len() as u64;
            for (i, c) in self.claims.iter().enumerate() {
                if obs.cancelled() {
                    return Ok(false);
                }
                sink(*c);
                obs.progress(i as u64 + 1, n);
            }
            Ok(true)
        }
        fn allocation(&mut self, lcn: u64, count: u64) -> Result<Vec<(u64, u64, Allocation)>> {
            let end = lcn + count;
            Ok(self
                .alloc
                .iter()
                .filter_map(|&(l, n, s)| {
                    let (a, b) = (l.max(lcn), (l + n).min(end));
                    (a < b).then(|| (a, b - a, s))
                })
                .collect())
        }
        fn issues(&self) -> Vec<MapIssue> {
            Vec::new()
        }
        fn object_extents(&mut self, object: u64, _: Option<u16>) -> Result<ObjectExtents> {
            Ok(ObjectExtents {
                ranges: self
                    .claims
                    .iter()
                    .filter(|c| c.owner == object)
                    .map(|c| (c.start, c.end - c.start))
                    .collect(),
                issues: Vec::new(),
            })
        }
    }

    use Allocation::{Allocated as A, Free as F, Unknown as U};
    use ClaimKind::{BadClusters as Bad, Deleted as Del, Live, Metadata as Meta};

    /// Volumen de 100 clústeres con todas las clases.
    fn mock() -> Mock {
        Mock {
            total: 100,
            claims: vec![
                cl(0, 10, 0, Meta),
                cl(10, 5, 40, Live),
                cl(15, 5, 41, Live),
                cl(18, 4, 42, Live), // 18-19 cruzado con 41, 20-21 solo 42
                cl(30, 5, 50, Del),  // libre: borrado
                cl(33, 5, 51, Del),  // 33-34 dos borrados, 35-37 uno
                cl(40, 5, 43, Live), // 40-44 marcado libre: conflicto
                cl(45, 5, 52, Del),  // 45-49 asignado sin dueño (con borrado)
                cl(60, 2, 8, Bad),   // defectuosos
                cl(70, 5, 44, Live), // asignación desconocida: vivo
                cl(12, 2, 53, Del),  // borrado bajo un vivo
                cl(99, 5, 60, Live), // fuera del volumen por el final: se recorta
            ],
            alloc: vec![
                (0, 30, A),
                (30, 15, F),
                (45, 5, A),
                (50, 10, F),
                (60, 2, A),
                (62, 8, F),
                (70, 10, U),
                (80, 19, F),
                (99, 1, A),
            ],
            passes: 0,
        }
    }

    fn all(m: &mut Mock, opts: &ClusterMapOptions) -> (Vec<ClusterExtent>, ClusterSummary) {
        let mut v = Vec::new();
        let s = scan(
            m,
            &[(0, 100)],
            opts,
            &mut |e| {
                v.push(*e);
                true
            },
            &NoBuildObserver,
        )
        .unwrap()
        .unwrap();
        (v, s)
    }

    fn class_at(v: &[ClusterExtent], lcn: u64) -> ClusterExtent {
        *v.iter().find(|e| e.lcn <= lcn && lcn < e.end()).unwrap()
    }

    #[test]
    fn every_class_and_typed_conflicts() {
        let (v, s) = all(&mut mock(), &ClusterMapOptions::default());
        // Cubre el volumen sin huecos ni solapes, en orden.
        let mut at = 0;
        for e in &v {
            assert_eq!(e.lcn, at);
            at = e.end();
        }
        assert_eq!(at, 100);
        assert_eq!(s.covered, 100);
        assert_eq!(s.by_class.iter().sum::<u64>(), 100);
        let c = |l| class_at(&v, l);
        assert_eq!(c(0).class, ClusterClass::Metadata);
        assert_eq!((c(0).lcn, c(0).count, c(0).owner), (0, 10, Some(0)));
        assert_eq!(c(10).class, ClusterClass::Live);
        assert_eq!(c(12).deleted, Some(53), "borrado bajo un vivo");
        assert_eq!(c(12).class, ClusterClass::Live);
        assert_eq!(
            c(18).class,
            ClusterClass::Conflict(ConflictKind::MultipleOwners)
        );
        assert_eq!((c(18).owner, c(18).owners), (Some(41), 2));
        assert_eq!((c(20).class, c(20).owner), (ClusterClass::Live, Some(42)));
        assert_eq!(c(25).class, ClusterClass::AllocatedUnowned);
        assert_eq!(
            (c(30).class, c(30).deleted),
            (ClusterClass::Deleted, Some(50))
        );
        assert_eq!(
            c(33).class,
            ClusterClass::Conflict(ConflictKind::MultipleDeleted)
        );
        assert_eq!(c(33).deleted_claims, 2);
        assert_eq!(
            (c(36).class, c(36).deleted),
            (ClusterClass::Deleted, Some(51))
        );
        assert_eq!(
            c(40).class,
            ClusterClass::Conflict(ConflictKind::OwnerMarkedFree)
        );
        assert_eq!(c(46).class, ClusterClass::AllocatedUnowned);
        assert_eq!(c(46).deleted, Some(52));
        assert_eq!(c(55).class, ClusterClass::Free);
        assert_eq!(c(60).class, ClusterClass::BadClusters);
        assert_eq!(
            (c(70).class, c(70).allocation),
            (ClusterClass::Live, Allocation::Unknown)
        );
        assert_eq!(c(77).class, ClusterClass::Unknown);
        assert_eq!((c(99).class, c(99).owner), (ClusterClass::Live, Some(60)));
        assert_eq!(s.clusters(ClusterClass::Metadata), 10);
        assert_eq!(s.conflicts(), 2 + 2 + 5);
        assert_eq!(s.passes, 1);
        // Tramos contiguos iguales unidos.
        assert!(v.windows(2).all(|w| !w[0].same_class(&w[1])));
    }

    /// Con un límite de reclamaciones muy pequeño el resultado es idéntico (más pasadas).
    #[test]
    fn windows_give_the_same_map_with_bounded_memory() {
        let (base, _) = all(&mut mock(), &ClusterMapOptions::default());
        for max in [2usize, 3, 5] {
            for chunk in [1u64, 7, 1 << 20] {
                let mut m = mock();
                let opts = ClusterMapOptions {
                    max_claims: max,
                    chunk_clusters: chunk,
                };
                let (v, s) = all(&mut m, &opts);
                assert_eq!(v, base, "max_claims {max}, chunk {chunk}");
                assert!(s.peak_claims <= max);
                assert!(s.passes > 1);
                assert_eq!(s.passes, m.passes);
            }
        }
    }

    /// Más reclamaciones de un mismo clúster que el límite: `conflicto_limite`, nunca un dueño.
    #[test]
    fn claims_beyond_the_limit_are_never_a_safe_class() {
        let mut m = Mock {
            total: 10,
            claims: (0..5).map(|o| cl(3, 1, 100 + o, Live)).collect(),
            alloc: vec![(0, 10, A)],
            passes: 0,
        };
        let opts = ClusterMapOptions {
            max_claims: 2,
            chunk_clusters: 4,
        };
        let mut v = Vec::new();
        scan(
            &mut m,
            &[(0, 10)],
            &opts,
            &mut |e| {
                v.push(*e);
                true
            },
            &NoBuildObserver,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            class_at(&v, 3).class,
            ClusterClass::Conflict(ConflictKind::Truncated)
        );
        assert_eq!(class_at(&v, 3).count, 1);
        assert_eq!(class_at(&v, 2).class, ClusterClass::AllocatedUnowned);
        assert_eq!(class_at(&v, 4).class, ClusterClass::AllocatedUnowned);
    }

    #[test]
    fn pages_queries_and_objects() {
        let opts = ClusterMapOptions::default();
        let p = map_page(&mut mock(), 0, 3, &opts, &NoBuildObserver)
            .unwrap()
            .unwrap();
        assert_eq!(p.extents.len(), 3);
        assert_eq!(p.summary.covered, 100, "el resumen es del volumen entero");
        let next = p.next.unwrap();
        assert_eq!(next, p.extents[2].end());
        let p2 = map_page(&mut mock(), next, 1000, &opts, &NoBuildObserver)
            .unwrap()
            .unwrap();
        assert_eq!(p2.extents[0].lcn, next);
        assert_eq!(p2.next, None);
        assert!(map_page(&mut mock(), 0, 0, &opts, &NoBuildObserver).is_err());

        let q = query(
            &mut mock(),
            &[(17, 3), (33, 1)],
            100,
            &opts,
            &NoBuildObserver,
        )
        .unwrap()
        .unwrap();
        assert_eq!(q.ranges, vec![(17, 3), (33, 1)]);
        assert_eq!(q.summary.covered, 4);
        assert_eq!(
            q.owners(),
            vec![(41, Live), (42, Live), (50, Del), (51, Del)]
        );
        assert!(q.claims.iter().all(|c| c.start >= 17));
        assert!(query(&mut mock(), &[(99, 2)], 10, &opts, &NoBuildObserver).is_err());
        assert!(query(&mut mock(), &[(5, 0)], 10, &opts, &NoBuildObserver).is_err());

        // Por objeto: el 42 comparte 18-19 con el 41.
        let q = query_object(&mut mock(), 42, None, 100, &opts, &NoBuildObserver)
            .unwrap()
            .unwrap();
        assert_eq!(q.ranges, vec![(18, 4)]);
        assert_eq!(q.extents.len(), 2);
        assert_eq!(q.owners(), vec![(41, Live), (42, Live)]);
        // Las reclamaciones partidas por ventanas se vuelven a unir.
        let small = ClusterMapOptions {
            max_claims: 1,
            chunk_clusters: 1,
        };
        let q = query_object(&mut mock(), 0, None, 100, &small, &NoBuildObserver)
            .unwrap()
            .unwrap();
        assert_eq!(q.claims, vec![cl(0, 10, 0, Meta)]);
        let q = query_object(&mut mock(), 999, None, 100, &opts, &NoBuildObserver)
            .unwrap()
            .unwrap();
        assert!(q.extents.is_empty());
        // Máximo de tramos.
        let q = query(&mut mock(), &[(0, 100)], 2, &opts, &NoBuildObserver)
            .unwrap()
            .unwrap();
        assert!(q.extents_truncated && q.extents.len() == 2);
    }

    struct CancelAfter(Cell<u32>, Cell<u64>);

    impl BuildObserver for CancelAfter {
        fn cancelled(&self) -> bool {
            let n = self.0.get();
            self.0.set(n.saturating_sub(1));
            n == 0
        }
        fn progress(&self, done: u64, total: u64) {
            assert!(done >= self.1.get(), "progreso monótono");
            assert!(done <= total);
            self.1.set(done);
        }
    }

    #[test]
    fn cancellation_and_progress() {
        for after in [0u32, 1, 3] {
            let o = CancelAfter(Cell::new(after), Cell::new(0));
            let r = scan(
                &mut mock(),
                &[(0, 100)],
                &ClusterMapOptions::default(),
                &mut |_| true,
                &o,
            )
            .unwrap();
            assert!(r.is_none(), "cancelado tras {after}");
        }
        let o = CancelAfter(Cell::new(u32::MAX), Cell::new(0));
        let opts = ClusterMapOptions {
            max_claims: 2,
            chunk_clusters: 3,
        };
        scan(&mut mock(), &[(0, 100)], &opts, &mut |_| true, &o)
            .unwrap()
            .unwrap();
        assert_eq!(o.1.get(), 100);
    }

    #[test]
    fn report_text_and_csv() {
        let (v, s) = all(&mut mock(), &ClusterMapOptions::default());
        let mut out = Vec::new();
        write_summary(&mut out, &s).unwrap();
        let t = String::from_utf8(out).unwrap();
        assert!(t.contains("conflicto_varios_duenos"));
        assert!(t.contains("CONFLICTOS: 9"));
        assert!(!t.contains("conflicto_limite"));
        assert_eq!(
            csv_row(&v[0], Some("/[Metadatos]/$MFT")),
            "0,10,metadatos,asignado,0,1,,0,/[Metadatos]/$MFT"
        );
        assert_eq!(
            csv_row(&class_at(&v, 33), Some("a,\"b\"")),
            "33,2,conflicto_varios_borrados,libre,,0,50,2,\"a,\"\"b\"\"\""
        );
        assert_eq!(CSV_HEADER.split(',').count(), 9);
        for c in ClusterClass::ALL {
            assert_eq!(ClusterClass::from_code(c.code()), Some(c));
            assert_eq!(ClusterClass::ALL[c.index()], c);
        }
    }

    #[test]
    fn owners_and_conflicts_are_complete_beyond_the_extent_limit() {
        let opts = ClusterMapOptions::default();
        let full = query(&mut mock(), &[(0, 100)], 1000, &opts, &NoBuildObserver)
            .unwrap()
            .unwrap();
        let q = query(&mut mock(), &[(0, 100)], 1, &opts, &NoBuildObserver)
            .unwrap()
            .unwrap();
        assert!(q.extents_truncated && q.extents.len() == 1);
        assert_eq!(q.owners(), full.owners());
        assert_eq!(q.claims, full.claims);
        assert_eq!(q.summary, full.summary);
        assert_eq!(q.summary.conflicts(), 9);
    }
}
