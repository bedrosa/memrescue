//! Forks de datos y de recursos: disposición en bloques de asignación (8 tramos del registro más
//! los del árbol de extents de desbordamiento) y lectura con el estado de cada tramo (ADR-019).
//!
//! | Estado | Bytes | Fiable |
//! |---|---|---|
//! | `data` | del disco, en un bloque que da el registro (vivo) o en un bloque libre (borrado) | sí |
//! | `possibly_overwritten` | del disco, en un bloque que el fichero de asignación da como ocupado (o no se sabe) en un borrado | no: patrón al copiar salvo petición |
//! | `unreadable` | sector ilegible o saltado del origen | no: patrón |
//! | `unmapped` | sin bloque conocido (tramos que no cubren el tamaño, tramo fuera del volumen) | no: patrón |
//! | `outside_source` | bloque más allá del final del origen | no: patrón |
//! | `undecodable` | datos comprimidos (decmpfs) que no se pudieron descomprimir o de un método no admitido | no: patrón |
//!
//! **Memoria acotada**: como mucho [`MAX_EXTENTS`] tramos por fork, lecturas de [`MAX_READ`] bytes
//! por petición y copia por trozos de [`COPY_CHUNK`].

use std::fmt;

use mr_io::BlockDevice;

use crate::header::{ExtentDescriptor, ForkData};
use crate::read::read_span;
use crate::HfsError;

/// Máximo de bytes por lectura.
pub const MAX_READ: usize = 16 << 20;
/// Trozo de copia.
pub const COPY_CHUNK: usize = 1 << 20;
/// Máximo de tramos por fork.
pub const MAX_EXTENTS: usize = 1 << 20;
/// Patrón de relleno de los tramos no fiables sin bytes (el mismo que los sectores ilegibles).
pub const DEFAULT_FILL: [u8; 4] = mr_io::resilient::DEFAULT_BAD_FILL;
/// Máximo de tramos no fiables que guarda el informe de una copia (los recuentos son exactos).
pub const MAX_REPORTED_RANGES: usize = 10_000;

/// Fork de un fichero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForkKind {
    Data,
    Resource,
}

impl ForkKind {
    /// Byte `forkType` de la clave del árbol de extents.
    pub fn key_byte(self) -> u8 {
        match self {
            ForkKind::Data => 0x00,
            ForkKind::Resource => 0xFF,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            ForkKind::Data => "data",
            ForkKind::Resource => "resource",
        }
    }
}

/// Estado de un tramo de bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RangeState {
    Data,
    PossiblyOverwritten,
    Unreadable,
    Unmapped,
    OutsideSource,
    Undecodable,
}

impl RangeState {
    pub const ALL: [RangeState; 6] = [
        RangeState::Data,
        RangeState::PossiblyOverwritten,
        RangeState::Unreadable,
        RangeState::Unmapped,
        RangeState::OutsideSource,
        RangeState::Undecodable,
    ];

    pub fn is_trustworthy(self) -> bool {
        self == RangeState::Data
    }

    /// `true` si los bytes son el patrón de relleno (no hay nada del disco).
    pub fn is_filled(self) -> bool {
        !matches!(self, RangeState::Data | RangeState::PossiblyOverwritten)
    }

    pub fn code(self) -> &'static str {
        match self {
            RangeState::Data => "data",
            RangeState::PossiblyOverwritten => "possibly_overwritten",
            RangeState::Unreadable => "unreadable",
            RangeState::Unmapped => "unmapped",
            RangeState::OutsideSource => "outside_source",
            RangeState::Undecodable => "undecodable",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RangeState::Data => "datos",
            RangeState::PossiblyOverwritten => "POSIBLEMENTE SOBRESCRITO",
            RangeState::Unreadable => "ILEGIBLE",
            RangeState::Unmapped => "SIN TRAMO",
            RangeState::OutsideSource => "FUERA DEL ORIGEN",
            RangeState::Undecodable => "NO DESCOMPRIMIBLE",
        }
    }
}

/// Estado de un tramo de bloques (antes de leer el disco).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockState {
    Data,
    PossiblyOverwritten,
}

/// Tramo de bloques consecutivos o hueco sin bloque conocido.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extent {
    Blocks {
        start: u32,
        count: u32,
        state: BlockState,
    },
    Unmapped {
        blocks: u64,
    },
}

impl Extent {
    pub fn blocks(&self) -> u64 {
        match self {
            Extent::Blocks { count, .. } => u64::from(*count),
            Extent::Unmapped { blocks } => *blocks,
        }
    }
}

/// Recuperabilidad de un fork borrado (sin leer los datos).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Recoverability {
    /// Vacío.
    Full,
    /// Todos los bloques libres y los tramos del registro cubren el tamaño.
    Likely,
    /// Algún bloque libre.
    Partial,
    /// Ningún bloque libre o sin tramos.
    None,
}

impl Recoverability {
    pub fn code(self) -> &'static str {
        match self {
            Recoverability::Full => "full",
            Recoverability::Likely => "likely",
            Recoverability::Partial => "partial",
            Recoverability::None => "none",
        }
    }
}

/// Problema de la disposición de un fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkIssue {
    /// Un tramo se sale del volumen (se trata como hueco).
    ExtentOutside { start: u32, count: u32 },
    /// Los tramos cubren menos bloques de los que pide el tamaño.
    ExtentsShort { blocks: u64, needed: u64 },
    /// El árbol de extents no se pudo consultar (nodo ilegible o dañado).
    OverflowUnavailable,
    /// Un registro de desbordamiento no empieza donde acaba el anterior.
    OverflowGap { expected: u64, found: u32 },
    /// Demasiados tramos (límite de memoria): el resto queda sin tramo.
    TooManyExtents,
    /// Borrado: los tramos de desbordamiento ya no están en el árbol (no se buscan).
    DeletedOverflowLost { blocks: u64 },
    /// Borrado: bloques que el fichero de asignación da como ocupados.
    Allocated { blocks: u64 },
    /// Borrado: bloques cuyo bit de asignación no se pudo leer.
    AllocationUnknown { blocks: u64 },
    /// El tamaño lógico supera el del volumen (un fork de HFS+ no puede ser disperso): se usa solo
    /// lo que cubren los tramos y el tamaño real no se conoce.
    SizeAboveVolume { size: u64 },
}

impl ForkIssue {
    pub fn code(&self) -> &'static str {
        match self {
            ForkIssue::ExtentOutside { .. } => "extent_outside_volume",
            ForkIssue::ExtentsShort { .. } => "extents_short",
            ForkIssue::OverflowUnavailable => "overflow_unavailable",
            ForkIssue::OverflowGap { .. } => "overflow_gap",
            ForkIssue::TooManyExtents => "too_many_extents",
            ForkIssue::DeletedOverflowLost { .. } => "deleted_overflow_lost",
            ForkIssue::Allocated { .. } => "blocks_allocated",
            ForkIssue::AllocationUnknown { .. } => "allocation_unknown",
            ForkIssue::SizeAboveVolume { .. } => "size_above_volume",
        }
    }
}

impl fmt::Display for ForkIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ForkIssue::ExtentOutside { start, count } => write!(
                f,
                "el tramo de {count} bloques desde el {start} se sale del volumen"
            ),
            ForkIssue::ExtentsShort { blocks, needed } => write!(
                f,
                "los tramos cubren {blocks} bloques y el tamaño pide {needed}"
            ),
            ForkIssue::OverflowUnavailable => {
                write!(f, "no se pudo consultar el árbol de extents")
            }
            ForkIssue::OverflowGap { expected, found } => write!(
                f,
                "el registro de desbordamiento empieza en el bloque {found} del fork y se esperaba el {expected}"
            ),
            ForkIssue::TooManyExtents => write!(f, "demasiados tramos: el resto no se sigue"),
            ForkIssue::DeletedOverflowLost { blocks } => write!(
                f,
                "{blocks} bloques estaban en tramos de desbordamiento (perdidos al borrar)"
            ),
            ForkIssue::Allocated { blocks } => write!(
                f,
                "{blocks} bloques ocupados por otro fichero (posiblemente sobrescritos)"
            ),
            ForkIssue::AllocationUnknown { blocks } => write!(
                f,
                "{blocks} bloques con el bit de asignación ilegible (asignación desconocida)"
            ),
            ForkIssue::SizeAboveVolume { size } => write!(
                f,
                "tamaño de {size} B, mayor que el volumen: solo se da lo que cubren los tramos"
            ),
        }
    }
}

/// Disposición de un fork.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkLayout {
    pub kind: ForkKind,
    pub size: u64,
    pub block_size: u32,
    pub extents: Vec<Extent>,
    pub issues: Vec<ForkIssue>,
    /// Solo en borrados.
    pub recoverability: Option<Recoverability>,
}

impl ForkLayout {
    /// `true` si todos los tramos son `data` y no falta nada.
    pub fn is_complete(&self) -> bool {
        self.extents.iter().all(|e| {
            matches!(
                e,
                Extent::Blocks {
                    state: BlockState::Data,
                    ..
                }
            )
        })
    }

    /// Bloques que pide el tamaño.
    pub fn needed_blocks(&self) -> u64 {
        self.size.div_ceil(u64::from(self.block_size))
    }
}

/// Acumulador de tramos con límite.
struct Acc {
    v: Vec<Extent>,
    blocks: u64,
}

impl Acc {
    fn push(&mut self, e: Extent) -> bool {
        if e.blocks() == 0 {
            return true;
        }
        self.blocks += e.blocks();
        if let (Some(last), e) = (self.v.last_mut(), e) {
            match (last, e) {
                (
                    Extent::Blocks {
                        start,
                        count,
                        state,
                    },
                    Extent::Blocks {
                        start: s2,
                        count: c2,
                        state: st2,
                    },
                ) if *state == st2
                    && u64::from(*start) + u64::from(*count) == u64::from(s2)
                    && u64::from(*count) + u64::from(c2) <= u64::from(u32::MAX) =>
                {
                    *count += c2;
                    return true;
                }
                (Extent::Unmapped { blocks }, Extent::Unmapped { blocks: b2 }) => {
                    *blocks += b2;
                    return true;
                }
                _ => {}
            }
        }
        if self.v.len() >= MAX_EXTENTS {
            return false;
        }
        self.v.push(e);
        true
    }
}

/// Recorta un tamaño lógico mayor que el volumen y lo informa. Devuelve si lo hizo: entonces el
/// tamaño final es el que cubren los tramos, sin añadir un hueco hasta el límite.
fn cut_size(l: &mut ForkLayout, total_blocks: u32) -> bool {
    let max = u64::from(total_blocks) * u64::from(l.block_size);
    if l.size <= max {
        return false;
    }
    l.issues.push(ForkIssue::SizeAboveVolume { size: l.size });
    l.size = max;
    true
}

/// Disposición de un fork **vivo**: los 8 tramos del registro y, si no bastan, los registros de
/// desbordamiento (`overflow`: clave `startBlock` y sus 8 tramos, en orden; `None` si el árbol no
/// se pudo consultar). Solo se usan los bloques que pide el tamaño.
pub(crate) fn layout_live(
    kind: ForkKind,
    fork: &ForkData,
    overflow: Option<&[(u32, [ExtentDescriptor; 8])]>,
    block_size: u32,
    total_blocks: u32,
) -> ForkLayout {
    let mut l = ForkLayout {
        kind,
        size: fork.logical_size,
        block_size,
        extents: Vec::new(),
        issues: Vec::new(),
        recoverability: None,
    };
    let above = cut_size(&mut l, total_blocks);
    let needed = l.needed_blocks();
    let mut acc = Acc {
        v: Vec::new(),
        blocks: 0,
    };
    let add = |acc: &mut Acc, issues: &mut Vec<ForkIssue>, e: &ExtentDescriptor| -> bool {
        let rest = needed - acc.blocks;
        let take = u64::from(e.block_count).min(rest) as u32;
        let ext = if u64::from(e.start_block) + u64::from(take) > u64::from(total_blocks) {
            issues.push(ForkIssue::ExtentOutside {
                start: e.start_block,
                count: e.block_count,
            });
            Extent::Unmapped {
                blocks: u64::from(take),
            }
        } else {
            Extent::Blocks {
                start: e.start_block,
                count: take,
                state: BlockState::Data,
            }
        };
        if !acc.push(ext) {
            issues.push(ForkIssue::TooManyExtents);
            return false;
        }
        true
    };
    let mut ok = true;
    for e in fork.extents.iter().take_while(|e| e.block_count != 0) {
        if acc.blocks >= needed {
            break;
        }
        if !add(&mut acc, &mut l.issues, e) {
            ok = false;
            break;
        }
    }
    if ok && acc.blocks < needed {
        match overflow {
            None => l.issues.push(ForkIssue::OverflowUnavailable),
            Some(records) => {
                // Los tramos del registro cuentan aunque se pasen del tamaño (para la clave).
                let mut fork_pos = fork.record_blocks();
                'outer: for (start, exts) in records {
                    if acc.blocks >= needed {
                        break;
                    }
                    if u64::from(*start) != fork_pos {
                        l.issues.push(ForkIssue::OverflowGap {
                            expected: fork_pos,
                            found: *start,
                        });
                        break;
                    }
                    for e in exts.iter().take_while(|e| e.block_count != 0) {
                        fork_pos += u64::from(e.block_count);
                        if acc.blocks >= needed {
                            break 'outer;
                        }
                        if !add(&mut acc, &mut l.issues, e) {
                            break 'outer;
                        }
                    }
                }
            }
        }
    }
    if above {
        l.size = acc.blocks * u64::from(block_size);
    }
    let needed = l.needed_blocks();
    if acc.blocks < needed && !l.issues.contains(&ForkIssue::TooManyExtents) {
        l.issues.push(ForkIssue::ExtentsShort {
            blocks: acc.blocks,
            needed,
        });
    }
    if acc.blocks < needed {
        let gap = needed - acc.blocks;
        if !acc.push(Extent::Unmapped { blocks: gap }) {
            // Límite alcanzado: el último tramo absorbe el hueco como sin tramo.
            acc.v.pop();
            acc.v.push(Extent::Unmapped { blocks: gap });
        }
    }
    l.extents = acc.v;
    l
}

/// Estado de asignación de un bloque.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allocation {
    Free,
    Used,
    Unknown,
}

/// Disposición de un fork **borrado**: solo los 8 tramos del registro (los de desbordamiento se
/// liberan al borrar). `alloc(start, count)` da el estado de asignación de cada bloque del tramo
/// en tramos `(bloques, estado)`.
pub(crate) fn layout_deleted(
    kind: ForkKind,
    fork: &ForkData,
    block_size: u32,
    total_blocks: u32,
    alloc: &mut dyn FnMut(u32, u32) -> Vec<(u32, Allocation)>,
) -> ForkLayout {
    let mut l = ForkLayout {
        kind,
        size: fork.logical_size,
        block_size,
        extents: Vec::new(),
        issues: Vec::new(),
        recoverability: None,
    };
    let above = cut_size(&mut l, total_blocks);
    let needed = l.needed_blocks();
    let mut acc = Acc {
        v: Vec::new(),
        blocks: 0,
    };
    let (mut free, mut used, mut unknown) = (0u64, 0u64, 0u64);
    for e in fork.extents.iter().take_while(|e| e.block_count != 0) {
        if acc.blocks >= needed {
            break;
        }
        let take = u64::from(e.block_count).min(needed - acc.blocks) as u32;
        if u64::from(e.start_block) + u64::from(take) > u64::from(total_blocks) {
            l.issues.push(ForkIssue::ExtentOutside {
                start: e.start_block,
                count: e.block_count,
            });
            acc.push(Extent::Unmapped {
                blocks: u64::from(take),
            });
            continue;
        }
        let mut b = e.start_block;
        for (n, a) in alloc(e.start_block, take) {
            let state = match a {
                Allocation::Free => {
                    free += u64::from(n);
                    BlockState::Data
                }
                Allocation::Used => {
                    used += u64::from(n);
                    BlockState::PossiblyOverwritten
                }
                Allocation::Unknown => {
                    unknown += u64::from(n);
                    BlockState::PossiblyOverwritten
                }
            };
            acc.push(Extent::Blocks {
                start: b,
                count: n,
                state,
            });
            b += n;
        }
    }
    if above {
        l.size = acc.blocks * u64::from(block_size);
    } else if acc.blocks < needed {
        let gap = needed - acc.blocks;
        if fork.total_blocks > 8 && u64::from(fork.total_blocks) > fork.record_blocks() {
            l.issues
                .push(ForkIssue::DeletedOverflowLost { blocks: gap });
        } else {
            l.issues.push(ForkIssue::ExtentsShort {
                blocks: acc.blocks,
                needed,
            });
        }
        acc.push(Extent::Unmapped { blocks: gap });
    }
    if used > 0 {
        l.issues.push(ForkIssue::Allocated { blocks: used });
    }
    if unknown > 0 {
        l.issues
            .push(ForkIssue::AllocationUnknown { blocks: unknown });
    }
    l.recoverability = Some(if needed == 0 {
        Recoverability::Full
    } else if free == needed && !above {
        Recoverability::Likely
    } else if free > 0 {
        Recoverability::Partial
    } else {
        Recoverability::None
    });
    l.extents = acc.v;
    l
}

/// Tramo `[offset, offset + length)` con su estado; `lbas` = primer LBA y número de sectores no
/// fiables (solo en `unreadable`).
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

pub(crate) struct ChunkBuilder {
    pub offset: u64,
    pub data: Vec<u8>,
    pub ranges: Vec<FileRange>,
    pub fill: [u8; 4],
}

impl ChunkBuilder {
    pub fn new(offset: u64, capacity: usize, fill: [u8; 4]) -> Self {
        ChunkBuilder {
            offset,
            data: Vec::with_capacity(capacity),
            ranges: Vec::new(),
            fill,
        }
    }

    pub fn pos(&self) -> u64 {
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

    pub fn bytes(&mut self, b: &[u8], state: RangeState) {
        let at = self.pos();
        self.data.extend_from_slice(b);
        self.mark(at, b.len() as u64, state, None);
    }

    pub fn pattern(&mut self, n: u64, state: RangeState, lbas: Option<(u64, u64)>) {
        let at = self.pos();
        for i in 0..n {
            self.data.push(self.fill[((at + i) % 4) as usize]);
        }
        self.mark(at, n, state, lbas);
    }

    pub fn finish(self) -> Chunk {
        Chunk {
            offset: self.offset,
            data: self.data,
            ranges: self.ranges,
        }
    }
}

/// Lee `len` bytes desde `offset` del fork con la disposición `layout`; `base` = byte del origen
/// donde empieza el volumen.
pub(crate) fn read_layout(
    dev: &dyn BlockDevice,
    base: u64,
    layout: &ForkLayout,
    offset: u64,
    len: usize,
    fill: [u8; 4],
    retries: u32,
) -> Result<Chunk, HfsError> {
    if len > MAX_READ {
        return Err(HfsError::ReadTooLarge { len, max: MAX_READ });
    }
    let end = offset.saturating_add(len as u64).min(layout.size);
    let mut b = ChunkBuilder::new(offset, end.saturating_sub(offset) as usize, fill);
    if offset >= end {
        return Ok(b.finish());
    }
    let bs = u64::from(layout.block_size);
    let mut pos = 0u64;
    for e in &layout.extents {
        let ext_len = e.blocks().saturating_mul(bs);
        let (from_f, to_f) = (pos, pos.saturating_add(ext_len));
        pos = to_f;
        if to_f <= offset {
            continue;
        }
        if from_f >= end {
            break;
        }
        let from = offset.max(from_f);
        let to = end.min(to_f);
        match *e {
            Extent::Unmapped { .. } => b.pattern(to - from, RangeState::Unmapped, None),
            Extent::Blocks { start, state, .. } => {
                let disk0 = base
                    .checked_add(u64::from(start) * bs)
                    .ok_or(HfsError::Internal("tramo fuera del rango direccionable"))?;
                let state = match state {
                    BlockState::Data => RangeState::Data,
                    BlockState::PossiblyOverwritten => RangeState::PossiblyOverwritten,
                };
                let mut p = from;
                while p < to {
                    let n = (to - p).min(4 << 20);
                    read_disk(dev, disk0 + (p - from_f), n, state, &mut b, retries)?;
                    p += n;
                }
            }
        }
    }
    let have = b.pos();
    if have < end {
        b.pattern(end - have, RangeState::Unmapped, None);
    }
    Ok(b.finish())
}

pub(crate) fn read_disk(
    dev: &dyn BlockDevice,
    disk: u64,
    n: u64,
    state: RangeState,
    b: &mut ChunkBuilder,
    retries: u32,
) -> Result<(), HfsError> {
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
            let count = (z2 - a).div_ceil(ss as usize) as u64;
            b.pattern(
                (z2 - a) as u64,
                RangeState::Unreadable,
                Some((lba, count.max(1))),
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

/// Qué se escribe en los tramos posiblemente sobrescritos al copiar.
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
    Hfs(HfsError),
    Write(std::io::Error),
}

impl From<HfsError> for CopyError {
    fn from(e: HfsError) -> Self {
        CopyError::Hfs(e)
    }
}

/// Aplica la política a un trozo leído (patrón en los posiblemente sobrescritos).
pub(crate) fn apply_policy(chunk: &mut Chunk, policy: CopyPolicy) {
    if policy.include_reallocated_bytes {
        return;
    }
    let off = chunk.offset;
    for r in &chunk.ranges {
        if r.state == RangeState::PossiblyOverwritten {
            let a = (r.offset - off) as usize;
            for i in 0..r.length as usize {
                chunk.data[a + i] = policy.fill[((r.offset + i as u64) % 4) as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_io::{FaultyDevice, MemDevice};

    fn fork(size: u64, exts: &[(u32, u32)], total: u32) -> ForkData {
        let mut f = ForkData {
            logical_size: size,
            total_blocks: total,
            ..ForkData::default()
        };
        for (i, &(s, c)) in exts.iter().enumerate() {
            f.extents[i] = ExtentDescriptor {
                start_block: s,
                block_count: c,
            };
        }
        f
    }

    #[test]
    fn live_layout_uses_overflow_and_reports_gaps() {
        let mut exts: Vec<(u32, u32)> = (0..8).map(|i| (10 + i * 2, 1)).collect();
        exts[0] = (10, 1);
        let f = fork(10 * 512, &exts, 10);
        let ovf = [(
            8u32,
            [
                ExtentDescriptor {
                    start_block: 40,
                    block_count: 2,
                },
                ExtentDescriptor::default(),
                ExtentDescriptor::default(),
                ExtentDescriptor::default(),
                ExtentDescriptor::default(),
                ExtentDescriptor::default(),
                ExtentDescriptor::default(),
                ExtentDescriptor::default(),
            ],
        )];
        let l = layout_live(ForkKind::Data, &f, Some(&ovf), 512, 100);
        assert!(l.issues.is_empty(), "{:?}", l.issues);
        assert!(l.is_complete());
        assert_eq!(l.extents.iter().map(Extent::blocks).sum::<u64>(), 10);
        let l = layout_live(ForkKind::Data, &f, None, 512, 100);
        assert_eq!(
            l.issues,
            vec![
                ForkIssue::OverflowUnavailable,
                ForkIssue::ExtentsShort {
                    blocks: 8,
                    needed: 10
                }
            ]
        );
        assert_eq!(l.extents.last(), Some(&Extent::Unmapped { blocks: 2 }));
        // Registro que no empieza donde debe.
        let bad = [(7u32, ovf[0].1)];
        let l = layout_live(ForkKind::Data, &f, Some(&bad), 512, 100);
        assert_eq!(l.issues[0].code(), "overflow_gap");
        // Tramo fuera del volumen.
        let l = layout_live(ForkKind::Data, &fork(1024, &[(99, 2)], 2), None, 512, 100);
        assert_eq!(l.issues[0].code(), "extent_outside_volume");
        assert!(!l.is_complete());
    }

    #[test]
    fn deleted_layout_marks_allocated_blocks() {
        let f = fork(3 * 512 + 1, &[(5, 4)], 4);
        let l = layout_deleted(ForkKind::Data, &f, 512, 100, &mut |s, c| {
            assert_eq!((s, c), (5, 4));
            vec![
                (2, Allocation::Free),
                (1, Allocation::Used),
                (1, Allocation::Unknown),
            ]
        });
        assert_eq!(l.recoverability, Some(Recoverability::Partial));
        assert_eq!(
            l.issues,
            vec![
                ForkIssue::Allocated { blocks: 1 },
                ForkIssue::AllocationUnknown { blocks: 1 }
            ]
        );
        let f = fork(20 * 512, &[(5, 4)], 20);
        let l = layout_deleted(ForkKind::Data, &f, 512, 100, &mut |_, c| {
            vec![(c, Allocation::Free)]
        });
        assert_eq!(l.issues[0].code(), "deleted_overflow_lost");
        let l = layout_deleted(
            ForkKind::Data,
            &fork(0, &[], 0),
            512,
            100,
            &mut |_, _| vec![],
        );
        assert_eq!(l.recoverability, Some(Recoverability::Full));
    }

    #[test]
    fn reading_never_presents_unreadable_bytes() {
        let data: Vec<u8> = (0..16 * 512u32).map(|i| (i % 251) as u8).collect();
        let dev = FaultyDevice::new(MemDevice::new(data.clone(), 512).unwrap()).with_bad([3]);
        let l = layout_live(
            ForkKind::Data,
            &fork(7 * 512, &[(2, 3), (14, 4)], 7),
            None,
            512,
            100,
        );
        let c = read_layout(&dev, 0, &l, 0, 7 * 512, DEFAULT_FILL, 0).unwrap();
        assert_eq!(&c.data[..512], &data[1024..1536]);
        assert_eq!(c.ranges[1].state, RangeState::Unreadable);
        assert_eq!(c.ranges[1].lbas, Some((3, 1)));
        assert_eq!(&c.data[512..516], &DEFAULT_FILL);
        // Bloques 14 y 15 dentro, 16 fuera del origen.
        assert_eq!(c.ranges.last().unwrap().state, RangeState::OutsideSource);
        assert!(read_layout(&dev, 0, &l, 0, MAX_READ + 1, DEFAULT_FILL, 0).is_err());
        let mut r = CopyReport::default();
        for x in c.ranges {
            r.add(x);
        }
        assert_eq!(r.bytes, 7 * 512);
        assert_eq!(r.count(RangeState::OutsideSource), 1024);
        assert_eq!(r.count(RangeState::Unreadable), 512);
    }
}
