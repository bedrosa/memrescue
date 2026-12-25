//! Disposición de un fichero en clústeres (cadena de la FAT o reconstrucción heurística) y lectura
//! con el estado de cada tramo (ADR-019, `INV-04-fat.md` §8.5 y §8.6).
//!
//! | Estado | Bytes | Fiable |
//! |---|---|---|
//! | `data` | del disco, en un clúster cuya posición se conoce (cadena de la FAT o clúster inicial de la entrada) | sí |
//! | `assumed` | del disco, en un clúster cuya posición es una **hipótesis** (contigüidad en borrados o sin FAT, o inicio dudoso) | no, sin patrón |
//! | `possibly_overwritten` | del disco, de un clúster que la FAT da como asignado (o no se sabe) en un borrado | no, sin patrón |
//! | `unreadable` | sector ilegible o saltado del origen | no: patrón |
//! | `unmapped` | sin clúster conocido (cadena cortada, inicio no válido) | no: patrón |
//! | `outside_source` | clúster más allá del final del origen | no: patrón |
//!
//! **Memoria acotada**: como mucho [`MAX_EXTENTS`] tramos de clústeres por fichero, lecturas de
//! [`MAX_READ`] bytes por petición y copia por trozos de [`COPY_CHUNK`].

use std::fmt;

use mr_io::BlockDevice;

use crate::boot::BootSector;
use crate::read::read_span;
use crate::table::{FatEntry, FatSelection, FatTable};
use crate::FatError;

/// Máximo de bytes por lectura.
pub const MAX_READ: usize = 16 << 20;
/// Trozo de copia.
pub const COPY_CHUNK: usize = 1 << 20;
/// Máximo de tramos de clústeres contiguos por fichero.
pub const MAX_EXTENTS: usize = 1 << 20;
/// Patrón de relleno de los tramos no fiables sin bytes (el mismo que los sectores ilegibles).
pub const DEFAULT_FILL: [u8; 4] = mr_io::resilient::DEFAULT_BAD_FILL;
/// Máximo de tramos no fiables que guarda el informe de una copia (los recuentos son exactos).
pub const MAX_REPORTED_RANGES: usize = 10_000;

/// Estado de un tramo de bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RangeState {
    Data,
    Assumed,
    PossiblyOverwritten,
    Unreadable,
    Unmapped,
    OutsideSource,
}

impl RangeState {
    pub const ALL: [RangeState; 6] = [
        RangeState::Data,
        RangeState::Assumed,
        RangeState::PossiblyOverwritten,
        RangeState::Unreadable,
        RangeState::Unmapped,
        RangeState::OutsideSource,
    ];

    pub fn is_trustworthy(self) -> bool {
        self == RangeState::Data
    }

    /// `true` si los bytes son el patrón de relleno (no hay nada del disco).
    pub fn is_filled(self) -> bool {
        matches!(
            self,
            RangeState::Unreadable | RangeState::Unmapped | RangeState::OutsideSource
        )
    }

    pub fn code(self) -> &'static str {
        match self {
            RangeState::Data => "data",
            RangeState::Assumed => "assumed",
            RangeState::PossiblyOverwritten => "possibly_overwritten",
            RangeState::Unreadable => "unreadable",
            RangeState::Unmapped => "unmapped",
            RangeState::OutsideSource => "outside_source",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RangeState::Data => "datos",
            RangeState::Assumed => "POSICIÓN SUPUESTA",
            RangeState::PossiblyOverwritten => "POSIBLEMENTE SOBRESCRITO",
            RangeState::Unreadable => "ILEGIBLE",
            RangeState::Unmapped => "SIN CADENA",
            RangeState::OutsideSource => "FUERA DEL ORIGEN",
        }
    }
}

/// Estado de un tramo de clústeres (antes de leer el disco).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterState {
    Data,
    Assumed,
    PossiblyOverwritten,
}

impl ClusterState {
    fn range(self) -> RangeState {
        match self {
            ClusterState::Data => RangeState::Data,
            ClusterState::Assumed => RangeState::Assumed,
            ClusterState::PossiblyOverwritten => RangeState::PossiblyOverwritten,
        }
    }
}

/// Tramo de clústeres consecutivos (`first..first + count`) o hueco sin clúster conocido.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extent {
    Clusters {
        first: u32,
        count: u32,
        state: ClusterState,
    },
    Unmapped {
        clusters: u64,
    },
}

impl Extent {
    pub fn clusters(&self) -> u64 {
        match self {
            Extent::Clusters { count, .. } => u64::from(*count),
            Extent::Unmapped { clusters } => *clusters,
        }
    }
}

/// Cómo se reconstruye la cadena de un borrado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeletedStrategy {
    /// `⌈tamaño / clúster⌉` clústeres consecutivos desde el inicial (como `fsck.fat -u`).
    #[default]
    Contiguous,
    /// Los siguientes clústeres **libres** desde el inicial (saltando los asignados).
    SkipAllocated,
}

impl DeletedStrategy {
    pub fn code(self) -> &'static str {
        match self {
            DeletedStrategy::Contiguous => "contiguous",
            DeletedStrategy::SkipAllocated => "skip_allocated",
        }
    }
}

/// Recuperabilidad de un borrado (sin leer los datos).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Recoverability {
    /// Vacío, o un solo clúster libre (su posición la da la entrada).
    Full,
    /// Todos los clústeres libres, más de uno (contigüidad supuesta).
    Likely,
    /// Algún clúster libre.
    Partial,
    /// Ninguno libre o inicio no válido.
    None,
    /// Sin FAT seleccionada (no se puede saber si están libres) o con el clúster inicial dudoso
    /// ([`ChainIssue::StartHighWordMissing`]).
    Unknown,
}

impl Recoverability {
    pub fn code(self) -> &'static str {
        match self {
            Recoverability::Full => "full",
            Recoverability::Likely => "likely",
            Recoverability::Partial => "partial",
            Recoverability::None => "none",
            Recoverability::Unknown => "unknown",
        }
    }
}

/// Qué pasó al seguir o reconstruir la cadena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainIssue {
    /// Clúster inicial 0 o fuera del volumen con tamaño > 0.
    StartInvalid { cluster: u32 },
    /// Borrado en FAT32 con la palabra alta del clúster inicial a cero en un volumen con clústeres por
    /// encima de 0xFFFF: algunos sistemas la borran, así que el inicio real puede ser otro.
    StartHighWordMissing { cluster: u32 },
    /// La cadena termina antes de cubrir el tamaño.
    EndsEarly { clusters: u64, expected: u64 },
    /// Enlace a un clúster libre, defectuoso, reservado o fuera del volumen.
    BadLink { cluster: u32, entry: FatEntry },
    /// Entrada de la FAT ilegible en todas las copias usables.
    FatUnreadable { cluster: u32 },
    /// Bucle: la cadena vuelve a un clúster ya visitado.
    Loop { cluster: u32 },
    /// La cadena sigue más allá del tamaño (aviso).
    LongerThanSize { cluster: u32 },
    /// Demasiados tramos (límite de memoria): el resto queda sin cadena.
    TooManyExtents,
    /// Borrado: clústeres que la FAT da como asignados (posiblemente sobrescritos).
    Allocated { clusters: u64 },
    /// Borrado: clústeres cuya entrada de la FAT no se pudo leer.
    AllocationUnknown { clusters: u64 },
    /// Borrado: la hipótesis se sale del volumen.
    BeyondVolume { clusters: u64 },
    /// Borrado con «saltar asignados»: clústeres asignados que se saltaron.
    Skipped { clusters: u64 },
    /// Entradas leídas de otra copia de la FAT porque la elegida no era fiable.
    FallbackCopy { entries: u64 },
}

impl ChainIssue {
    pub fn code(&self) -> &'static str {
        match self {
            ChainIssue::StartInvalid { .. } => "start_invalid",
            ChainIssue::StartHighWordMissing { .. } => "start_high_word_missing",
            ChainIssue::EndsEarly { .. } => "chain_ends_early",
            ChainIssue::BadLink { .. } => "chain_bad_link",
            ChainIssue::FatUnreadable { .. } => "fat_entry_unreadable",
            ChainIssue::Loop { .. } => "chain_loop",
            ChainIssue::LongerThanSize { .. } => "chain_longer_than_size",
            ChainIssue::TooManyExtents => "too_many_extents",
            ChainIssue::Allocated { .. } => "clusters_allocated",
            ChainIssue::AllocationUnknown { .. } => "allocation_unknown",
            ChainIssue::BeyondVolume { .. } => "beyond_volume",
            ChainIssue::Skipped { .. } => "clusters_skipped",
            ChainIssue::FallbackCopy { .. } => "fat_fallback_copy",
        }
    }
}

impl fmt::Display for ChainIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChainIssue::StartInvalid { cluster } => {
                write!(f, "clúster inicial no válido ({cluster})")
            }
            ChainIssue::StartHighWordMissing { cluster } => write!(
                f,
                "el clúster inicial ({cluster}) puede haber perdido su palabra alta al borrarse: la posición no es segura"
            ),
            ChainIssue::EndsEarly { clusters, expected } => write!(
                f,
                "la cadena termina tras {clusters} clústeres y el tamaño pide {expected}"
            ),
            ChainIssue::BadLink { cluster, entry } => {
                write!(f, "el clúster {cluster} enlaza con «{entry}»")
            }
            ChainIssue::FatUnreadable { cluster } => {
                write!(f, "la entrada de la FAT del clúster {cluster} es ilegible")
            }
            ChainIssue::Loop { cluster } => write!(f, "bucle: vuelve al clúster {cluster}"),
            ChainIssue::LongerThanSize { cluster } => write!(
                f,
                "la cadena sigue tras el último clúster del tamaño ({cluster})"
            ),
            ChainIssue::TooManyExtents => write!(f, "demasiados tramos: el resto no se sigue"),
            ChainIssue::Allocated { clusters } => write!(
                f,
                "{clusters} clústeres asignados a otro fichero (posiblemente sobrescritos)"
            ),
            ChainIssue::AllocationUnknown { clusters } => write!(
                f,
                "{clusters} clústeres con la entrada de la FAT ilegible (asignación desconocida)"
            ),
            ChainIssue::BeyondVolume { clusters } => {
                write!(f, "{clusters} clústeres quedarían fuera del volumen")
            }
            ChainIssue::Skipped { clusters } => {
                write!(f, "{clusters} clústeres asignados saltados")
            }
            ChainIssue::FallbackCopy { entries } => write!(
                f,
                "{entries} entradas leídas de otra copia de la FAT (la elegida era ilegible)"
            ),
        }
    }
}

/// Disposición de un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLayout {
    pub size: u64,
    pub cluster_size: u32,
    pub extents: Vec<Extent>,
    pub issues: Vec<ChainIssue>,
    /// Solo en borrados (o sin FAT).
    pub recoverability: Option<Recoverability>,
}

impl FileLayout {
    /// Clústeres con contenido conocido o supuesto.
    pub fn clusters(&self) -> impl Iterator<Item = u32> + '_ {
        self.extents.iter().flat_map(|e| match *e {
            Extent::Clusters { first, count, .. } => first..first + count,
            Extent::Unmapped { .. } => 0..0,
        })
    }

    /// `true` si todos los tramos tienen estado `data` y no faltan clústeres.
    pub fn is_complete(&self) -> bool {
        self.extents.iter().all(|e| {
            matches!(
                e,
                Extent::Clusters {
                    state: ClusterState::Data,
                    ..
                }
            )
        })
    }
}

/// Acumulador de tramos.
struct Extents {
    v: Vec<Extent>,
    full: bool,
}

impl Extents {
    fn new() -> Self {
        Extents {
            v: Vec::new(),
            full: false,
        }
    }

    /// Añade un clúster; `false` si se superó el límite.
    fn push(&mut self, c: u32, state: ClusterState) -> bool {
        if let Some(Extent::Clusters {
            first,
            count,
            state: s,
        }) = self.v.last_mut()
        {
            if *s == state && first.checked_add(*count) == Some(c) {
                *count += 1;
                return true;
            }
        }
        if self.v.len() >= MAX_EXTENTS {
            self.full = true;
            return false;
        }
        self.v.push(Extent::Clusters {
            first: c,
            count: 1,
            state,
        });
        true
    }

    fn gap(&mut self, clusters: u64) {
        if clusters == 0 {
            return;
        }
        if let Some(Extent::Unmapped { clusters: n }) = self.v.last_mut() {
            *n += clusters;
            return;
        }
        self.v.push(Extent::Unmapped { clusters });
    }

    fn contains(&self, c: u32) -> bool {
        self.v.iter().any(|e| match *e {
            Extent::Clusters { first, count, .. } => c >= first && c - first < count,
            Extent::Unmapped { .. } => false,
        })
    }
}

/// Visitados de una cadena: lista para cadenas cortas, mapa de bits del volumen para las largas.
struct Visited {
    bits: Option<Vec<u64>>,
    max: u32,
}

impl Visited {
    const LINEAR: u64 = 64;

    fn new(max: u32) -> Self {
        Visited { bits: None, max }
    }

    /// `true` si `c` ya estaba (se marca).
    fn check(&mut self, c: u32, ext: &Extents, len: u64) -> bool {
        if self.bits.is_none() && len <= Self::LINEAR {
            return ext.contains(c);
        }
        if self.bits.is_none() {
            let mut bits = vec![0u64; (self.max as usize + 64) / 64];
            for x in ext.v.iter() {
                if let Extent::Clusters { first, count, .. } = *x {
                    for k in first..first + count {
                        bits[k as usize / 64] |= 1 << (k % 64);
                    }
                }
            }
            self.bits = Some(bits);
        }
        let bits = self.bits.as_mut().expect("creado arriba");
        let (w, b) = (c as usize / 64, c % 64);
        let seen = bits[w] & (1 << b) != 0;
        bits[w] |= 1 << b;
        seen
    }
}

/// Clústeres que ocupa `size` bytes.
fn clusters_for(size: u64, cs: u32) -> u64 {
    size.div_ceil(u64::from(cs))
}

/// Cadena de un fichero vivo (o de un directorio con `size` = `None`: hasta el fin de cadena, con
/// `limit` clústeres como mucho).
pub(crate) fn chain_layout(
    boot: &BootSector,
    fat: &FatTable,
    first: u32,
    size: Option<u64>,
    limit: u64,
) -> Result<FileLayout, FatError> {
    let cs = boot.cluster_size;
    let expected = size.map(|s| clusters_for(s, cs));
    let mut layout = FileLayout {
        size: size.unwrap_or(0),
        cluster_size: cs,
        extents: Vec::new(),
        issues: Vec::new(),
        recoverability: None,
    };
    if expected == Some(0) {
        return Ok(layout);
    }
    let want = expected.unwrap_or(limit);
    if first < 2 || first > boot.max_cluster() {
        layout
            .issues
            .push(ChainIssue::StartInvalid { cluster: first });
        if let Some(e) = expected {
            layout.extents.push(Extent::Unmapped { clusters: e });
        }
        return Ok(layout);
    }
    let fallbacks0 = fat.fallbacks();
    let mut ext = Extents::new();
    let mut visited = Visited::new(boot.max_cluster());
    let mut cur = first;
    let mut n: u64 = 0;
    loop {
        if !ext.push(cur, ClusterState::Data) {
            layout.issues.push(ChainIssue::TooManyExtents);
            break;
        }
        n += 1;
        let lk = fat.lookup(cur)?;
        if n == want {
            if expected.is_some() && !matches!(lk.entry, Some(FatEntry::Eoc) | None) {
                layout
                    .issues
                    .push(ChainIssue::LongerThanSize { cluster: cur });
            }
            break;
        }
        match lk.entry {
            Some(FatEntry::Next(c)) => {
                if visited.check(c, &ext, n) {
                    layout.issues.push(ChainIssue::Loop { cluster: c });
                    break;
                }
                cur = c;
            }
            Some(FatEntry::Eoc) => {
                if let Some(e) = expected {
                    layout.issues.push(ChainIssue::EndsEarly {
                        clusters: n,
                        expected: e,
                    });
                }
                break;
            }
            Some(entry) => {
                layout.issues.push(ChainIssue::BadLink {
                    cluster: cur,
                    entry,
                });
                break;
            }
            None => {
                layout
                    .issues
                    .push(ChainIssue::FatUnreadable { cluster: cur });
                break;
            }
        }
    }
    if let Some(e) = expected {
        let have: u64 = ext.v.iter().map(Extent::clusters).sum();
        ext.gap(e.saturating_sub(have));
    }
    let fb = fat.fallbacks() - fallbacks0;
    if fb > 0 {
        layout.issues.push(ChainIssue::FallbackCopy { entries: fb });
    }
    layout.extents = ext.v;
    Ok(layout)
}

/// Disposición supuesta de un borrado (`live` = `false`) o de un fichero vivo sin FAT seleccionada
/// (`live` = `true`: su primer clúster es suyo; la recuperabilidad no se calcula). Con
/// `doubtful_start` ni siquiera el primer clúster es fiable: todo es supuesto y la recuperabilidad,
/// desconocida.
#[allow(clippy::too_many_arguments)]
pub(crate) fn assumed_layout(
    boot: &BootSector,
    fat: &FatTable,
    first: u32,
    size: u64,
    strategy: DeletedStrategy,
    live: bool,
    doubtful_start: bool,
) -> Result<FileLayout, FatError> {
    let cs = boot.cluster_size;
    let n = clusters_for(size, cs);
    let mut layout = FileLayout {
        size,
        cluster_size: cs,
        extents: Vec::new(),
        issues: Vec::new(),
        recoverability: (!live).then_some(Recoverability::Full),
    };
    if n == 0 {
        return Ok(layout);
    }
    if doubtful_start {
        layout
            .issues
            .push(ChainIssue::StartHighWordMissing { cluster: first });
    }
    let max = boot.max_cluster();
    if first < 2 || first > max {
        layout
            .issues
            .push(ChainIssue::StartInvalid { cluster: first });
        layout.extents.push(Extent::Unmapped { clusters: n });
        layout.recoverability = (!live).then_some(Recoverability::None);
        return Ok(layout);
    }
    let no_fat = fat.selection() == FatSelection::None;
    let mut ext = Extents::new();
    let (mut free, mut allocated, mut unknown, mut skipped) = (0u64, 0u64, 0u64, 0u64);
    let mut taken = 0u64;
    let mut c = u64::from(first);
    while taken < n {
        if c > u64::from(max) {
            let rest = n - taken;
            layout
                .issues
                .push(ChainIssue::BeyondVolume { clusters: rest });
            ext.gap(rest);
            break;
        }
        let cl = c as u32;
        let state = if no_fat {
            if live && taken == 0 {
                ClusterState::Data
            } else {
                ClusterState::Assumed
            }
        } else {
            match fat.lookup(cl)?.entry {
                Some(FatEntry::Free) => {
                    free += 1;
                    if taken == 0 && !doubtful_start {
                        ClusterState::Data
                    } else {
                        ClusterState::Assumed
                    }
                }
                other => {
                    if strategy == DeletedStrategy::SkipAllocated && taken > 0 {
                        skipped += 1;
                        c += 1;
                        continue;
                    }
                    if other.is_none() {
                        unknown += 1;
                    } else {
                        allocated += 1;
                    }
                    ClusterState::PossiblyOverwritten
                }
            }
        };
        if !ext.push(cl, state) {
            layout.issues.push(ChainIssue::TooManyExtents);
            ext.gap(n - taken);
            break;
        }
        taken += 1;
        c += 1;
    }
    if allocated > 0 {
        layout.issues.push(ChainIssue::Allocated {
            clusters: allocated,
        });
    }
    if unknown > 0 {
        layout
            .issues
            .push(ChainIssue::AllocationUnknown { clusters: unknown });
    }
    if skipped > 0 {
        layout
            .issues
            .push(ChainIssue::Skipped { clusters: skipped });
    }
    layout.recoverability = (!live).then_some(if no_fat || doubtful_start {
        Recoverability::Unknown
    } else if free == n {
        if n == 1 {
            Recoverability::Full
        } else {
            Recoverability::Likely
        }
    } else if free > 0 {
        Recoverability::Partial
    } else {
        Recoverability::None
    });
    layout.extents = ext.v;
    Ok(layout)
}

/// Tramo `[offset, offset + length)` del fichero con su estado; `lbas` = primer LBA y número de
/// sectores no fiables (solo en `unreadable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileRange {
    pub offset: u64,
    pub length: u64,
    pub state: RangeState,
    pub lbas: Option<(u64, u64)>,
}

impl fmt::Display for FileRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "bytes {}..{} ({} B): {}",
            self.offset,
            self.offset + self.length,
            self.length,
            self.state.label()
        )?;
        if let Some((l, n)) = self.lbas {
            write!(f, " (LBA {l}, {n} sectores)")?;
        }
        Ok(())
    }
}

/// Bytes leídos y sus tramos (contiguos, en orden, cubren exactamente `data`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub offset: u64,
    pub data: Vec<u8>,
    pub ranges: Vec<FileRange>,
}

impl Chunk {
    pub fn all_trustworthy(&self) -> bool {
        self.ranges.iter().all(|r| r.state.is_trustworthy())
    }
}

struct Builder {
    offset: u64,
    data: Vec<u8>,
    ranges: Vec<FileRange>,
    fill: [u8; 4],
}

impl Builder {
    fn pos(&self) -> u64 {
        self.offset + self.data.len() as u64
    }

    fn mark(&mut self, at: u64, len: u64, state: RangeState, lbas: Option<(u64, u64)>) {
        if len == 0 {
            return;
        }
        if let Some(last) = self.ranges.last_mut() {
            if last.state == state && last.offset + last.length == at {
                let joined = match (last.lbas, lbas) {
                    (None, None) => Some(None),
                    (Some((a, n)), Some((b, m))) if a + n == b => Some(Some((a, n + m))),
                    (Some((a, n)), Some((b, _))) if b < a + n => Some(Some((a, n))),
                    _ => None,
                };
                if let Some(l) = joined {
                    last.length += len;
                    last.lbas = l;
                    return;
                }
            }
        }
        self.ranges.push(FileRange {
            offset: at,
            length: len,
            state,
            lbas,
        });
    }

    fn bytes(&mut self, b: &[u8], state: RangeState) {
        let at = self.pos();
        self.data.extend_from_slice(b);
        self.mark(at, b.len() as u64, state, None);
    }

    fn pattern(&mut self, n: u64, state: RangeState, lbas: Option<(u64, u64)>) {
        let at = self.pos();
        for i in 0..n {
            self.data.push(self.fill[((at + i) % 4) as usize]);
        }
        self.mark(at, n, state, lbas);
    }
}

/// Lee `len` bytes desde `offset` del fichero con la disposición `layout`.
pub(crate) fn read_layout(
    dev: &dyn BlockDevice,
    boot: &BootSector,
    layout: &FileLayout,
    offset: u64,
    len: usize,
    fill: [u8; 4],
    retries: u32,
) -> Result<Chunk, FatError> {
    if len > MAX_READ {
        return Err(FatError::ReadTooLarge { len, max: MAX_READ });
    }
    let end = offset.saturating_add(len as u64).min(layout.size);
    let mut b = Builder {
        offset,
        data: Vec::with_capacity(end.saturating_sub(offset) as usize),
        ranges: Vec::new(),
        fill,
    };
    if offset >= end {
        return Ok(Chunk {
            offset,
            data: b.data,
            ranges: b.ranges,
        });
    }
    let cs = u64::from(boot.cluster_size);
    let mut file_pos = 0u64;
    for e in &layout.extents {
        let ext_len = e.clusters() * cs;
        let (ext_from, ext_to) = (file_pos, file_pos + ext_len);
        file_pos = ext_to;
        if ext_to <= offset {
            continue;
        }
        if ext_from >= end {
            break;
        }
        let from = offset.max(ext_from);
        let to = end.min(ext_to);
        match *e {
            Extent::Unmapped { .. } => b.pattern(to - from, RangeState::Unmapped, None),
            Extent::Clusters { first, state, .. } => {
                // Desplazamiento en el disco del byte `from`.
                let disk0 = boot
                    .cluster_offset(first)
                    .ok_or(FatError::Internal("clúster fuera del volumen en un tramo"))?;
                let mut p = from;
                while p < to {
                    let n = (to - p).min(4 << 20);
                    let disk = disk0 + (p - ext_from);
                    read_disk(dev, disk, n, state.range(), &mut b, retries)?;
                    p += n;
                }
            }
        }
    }
    // Tamaño más allá de los tramos (no debería pasar: los tramos cubren el tamaño).
    let have = b.pos();
    if have < end {
        b.pattern(end - have, RangeState::Unmapped, None);
    }
    Ok(Chunk {
        offset,
        data: b.data,
        ranges: b.ranges,
    })
}

fn read_disk(
    dev: &dyn BlockDevice,
    disk: u64,
    n: u64,
    state: RangeState,
    b: &mut Builder,
    retries: u32,
) -> Result<(), FatError> {
    let span = read_span(dev, disk, n as usize, retries)?;
    let ss = u64::from(dev.sector_size());
    let mut pos = 0usize;
    let mut bad = span.untrusted.clone();
    bad.sort_unstable_by_key(|&(_, a, _)| a);
    for (lba, a, z) in bad {
        let a = a.min(span.inside);
        if a > pos {
            b.bytes(&span.data[pos..a], state);
        }
        let z2 = z.min(span.inside);
        if z2 > a {
            let first_lba = lba;
            let count = (z2 - a).div_ceil(ss as usize) as u64;
            b.pattern(
                (z2 - a) as u64,
                RangeState::Unreadable,
                Some((first_lba, count.max(1))),
            );
        }
        pos = pos.max(z2);
    }
    if span.inside > pos {
        b.bytes(&span.data[pos..span.inside], state);
        pos = span.inside;
    }
    if (n as usize) > pos {
        b.pattern(n - pos as u64, RangeState::OutsideSource, None);
    }
    Ok(())
}

/// Informe de una copia.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyReport {
    pub bytes: u64,
    /// Bytes por estado (en el orden de [`RangeState::ALL`]).
    pub by_state: [u64; 6],
    /// Tramos no fiables (como mucho [`MAX_REPORTED_RANGES`]).
    pub untrusted: Vec<FileRange>,
    pub untrusted_truncated: bool,
}

impl CopyReport {
    pub fn count(&self, s: RangeState) -> u64 {
        let i = RangeState::ALL.iter().position(|&x| x == s).unwrap_or(0);
        self.by_state[i]
    }

    pub fn untrusted_bytes(&self) -> u64 {
        self.bytes - self.count(RangeState::Data)
    }

    pub(crate) fn add(&mut self, r: FileRange) {
        self.bytes += r.length;
        let i = RangeState::ALL
            .iter()
            .position(|&x| x == r.state)
            .unwrap_or(0);
        self.by_state[i] += r.length;
        if r.state.is_trustworthy() {
            return;
        }
        if let Some(last) = self.untrusted.last_mut() {
            if last.state == r.state && last.offset + last.length == r.offset {
                last.length += r.length;
                return;
            }
        }
        if self.untrusted.len() < MAX_REPORTED_RANGES {
            self.untrusted.push(r);
        } else {
            self.untrusted_truncated = true;
        }
    }
}

/// Qué se escribe en los tramos posiblemente sobrescritos y supuestos al copiar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyPolicy {
    pub fill: [u8; 4],
    /// Escribir los bytes del disco en los tramos `possibly_overwritten` (por defecto, el patrón).
    pub include_reallocated_bytes: bool,
}

impl Default for CopyPolicy {
    fn default() -> Self {
        CopyPolicy {
            fill: DEFAULT_FILL,
            include_reallocated_bytes: false,
        }
    }
}

/// Error de una copia: del volumen o de la escritura.
#[derive(Debug)]
pub enum CopyError {
    Fat(FatError),
    Write(std::io::Error),
}

impl From<FatError> for CopyError {
    fn from(e: FatError) -> Self {
        CopyError::Fat(e)
    }
}

/// Copia el fichero a `w` por trozos.
pub(crate) fn copy_layout(
    dev: &dyn BlockDevice,
    boot: &BootSector,
    layout: &FileLayout,
    policy: CopyPolicy,
    retries: u32,
    w: &mut dyn std::io::Write,
) -> Result<CopyReport, CopyError> {
    let mut report = CopyReport::default();
    let mut off = 0u64;
    while off < layout.size {
        let n = (layout.size - off).min(COPY_CHUNK as u64) as usize;
        let mut chunk = read_layout(dev, boot, layout, off, n, policy.fill, retries)?;
        if !policy.include_reallocated_bytes {
            for r in &chunk.ranges {
                if r.state == RangeState::PossiblyOverwritten {
                    let a = (r.offset - off) as usize;
                    for i in 0..r.length as usize {
                        chunk.data[a + i] = policy.fill[((r.offset + i as u64) % 4) as usize];
                    }
                }
            }
        }
        w.write_all(&chunk.data).map_err(CopyError::Write)?;
        for r in chunk.ranges {
            report.add(r);
        }
        off += n as u64;
    }
    Ok(report)
}
