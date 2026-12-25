//! Disposición de un fichero en bloques y lectura con el estado de cada tramo (ADR-019,
//! `INV-04-ext.md` §8.5 y §8.7).
//!
//! | Estado | Bytes | Fiable |
//! |---|---|---|
//! | `data` | del disco, en un bloque del mapa del inodo (en un borrado, libre en el mapa de bits) | sí |
//! | `sparse` | ceros de un hueco de un fichero vivo | sí |
//! | `unwritten` | ceros de un extent reservado sin escribir | sí |
//! | `possibly_overwritten` | del disco, en un bloque de un borrado que hoy está asignado (o no se sabe), o que describe un bloque del árbol reutilizado | no: patrón al copiar salvo petición |
//! | `unreadable` | sector ilegible o saltado del origen | no: patrón |
//! | `unmapped` | sin bloque conocido (mapa dañado, borrado o vacío en un borrado) | no: patrón |
//! | `outside_source` | bloque más allá del final del origen | no: patrón |
//!
//! **Memoria acotada**: lecturas de [`MAX_READ`] bytes por petición y copia por trozos de
//! [`COPY_CHUNK`].

use std::fmt;

use mr_io::BlockDevice;

use crate::map::MapIssue;
use crate::read::read_span;
use crate::ExtError;

/// Máximo de bytes por lectura.
pub const MAX_READ: usize = 16 << 20;
/// Trozo de copia.
pub const COPY_CHUNK: usize = 1 << 20;
/// Patrón de relleno de los tramos no fiables sin bytes (el mismo que los sectores ilegibles).
pub const DEFAULT_FILL: [u8; 4] = mr_io::resilient::DEFAULT_BAD_FILL;
/// Máximo de tramos no fiables que guarda el informe de una copia (los recuentos son exactos).
pub const MAX_REPORTED_RANGES: usize = 10_000;

/// Estado de un tramo de bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RangeState {
    Data,
    Sparse,
    Unwritten,
    PossiblyOverwritten,
    Unreadable,
    Unmapped,
    OutsideSource,
}

impl RangeState {
    pub const ALL: [RangeState; 7] = [
        RangeState::Data,
        RangeState::Sparse,
        RangeState::Unwritten,
        RangeState::PossiblyOverwritten,
        RangeState::Unreadable,
        RangeState::Unmapped,
        RangeState::OutsideSource,
    ];

    /// `true` si los bytes son el contenido del fichero.
    pub fn is_trustworthy(self) -> bool {
        matches!(
            self,
            RangeState::Data | RangeState::Sparse | RangeState::Unwritten
        )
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
            RangeState::Sparse => "sparse",
            RangeState::Unwritten => "unwritten",
            RangeState::PossiblyOverwritten => "possibly_overwritten",
            RangeState::Unreadable => "unreadable",
            RangeState::Unmapped => "unmapped",
            RangeState::OutsideSource => "outside_source",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RangeState::Data => "datos",
            RangeState::Sparse => "hueco (ceros)",
            RangeState::Unwritten => "reservado sin escribir (ceros)",
            RangeState::PossiblyOverwritten => "POSIBLEMENTE SOBRESCRITO",
            RangeState::Unreadable => "ILEGIBLE",
            RangeState::Unmapped => "SIN MAPA",
            RangeState::OutsideSource => "FUERA DEL ORIGEN",
        }
    }
}

/// Tramo de bloques lógicos con su estado (`physical` en `data` y `possibly_overwritten`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub logical: u64,
    pub len: u64,
    pub physical: Option<u64>,
    pub state: RangeState,
}

/// Recuperabilidad de un inodo borrado (sin leer los datos).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Recoverability {
    /// Todos los bloques del tamaño están en el mapa y libres, y el inodo y su mapa son coherentes.
    Full,
    /// Algunos bloques libres y otros sin mapa o asignados hoy; o todos libres con el inodo o el
    /// mapa dañados (suma incorrecta, extents desordenados...).
    Partial,
    /// Nada recuperable: mapa borrado (Ext3/4 lo borran al eliminar), tamaño 0, inodo reutilizado o
    /// todos los bloques asignados.
    None,
    /// No se pudo saber si los bloques están libres (mapa de bits ilegible).
    Unknown,
}

impl Recoverability {
    pub fn code(self) -> &'static str {
        match self {
            Recoverability::Full => "full",
            Recoverability::Partial => "partial",
            Recoverability::None => "none",
            Recoverability::Unknown => "unknown",
        }
    }
}

/// Problema de la disposición de un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutIssue {
    Map(MapIssue),
    /// Borrado sin mapa ni tamaño: Ext3/4 los borran al eliminar.
    MapErased,
    /// Entrada borrada cuyo inodo está hoy en uso (u otro tipo): no se presentan sus datos.
    InodeReused,
    /// Entrada borrada sin número de inodo (primera entrada del bloque).
    NoInode,
    /// Inodo ilegible o fuera del volumen.
    InodeUnavailable,
    /// Suma del inodo incorrecta (`metadata_csum`).
    InodeChecksum,
    /// Datos en línea sin el atributo `system.data` o más cortos que el tamaño.
    InlineIncomplete,
    /// Tamaño mayor que el que admite el formato (`i_size` dañado): la disposición llega solo hasta
    /// el último bloque con mapa.
    SizeImpossible {
        declared: u64,
        max: u64,
    },
    /// Demasiados tramos con distinta asignación: el resto queda sin mapa.
    TooManyExtents,
    /// Fichero cifrado: los bytes son el texto cifrado.
    Encrypted,
    /// Fichero comprimido (característica no soportada).
    Compressed,
    /// Borrado: bloques asignados hoy a otro fichero.
    BlocksAllocated {
        blocks: u64,
    },
    /// Borrado: bloques con el mapa de bits ilegible.
    AllocationUnknown {
        blocks: u64,
    },
}

impl LayoutIssue {
    pub fn code(&self) -> &'static str {
        match self {
            LayoutIssue::Map(m) => m.code(),
            LayoutIssue::MapErased => "map_erased",
            LayoutIssue::InodeReused => "inode_reused",
            LayoutIssue::NoInode => "no_inode",
            LayoutIssue::InodeUnavailable => "inode_unavailable",
            LayoutIssue::InodeChecksum => "inode_checksum",
            LayoutIssue::InlineIncomplete => "inline_incomplete",
            LayoutIssue::SizeImpossible { .. } => "size_impossible",
            LayoutIssue::TooManyExtents => "too_many_extents",
            LayoutIssue::Encrypted => "encrypted",
            LayoutIssue::Compressed => "compressed",
            LayoutIssue::BlocksAllocated { .. } => "blocks_allocated",
            LayoutIssue::AllocationUnknown { .. } => "allocation_unknown",
        }
    }
}

impl fmt::Display for LayoutIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutIssue::Map(m) => m.fmt(f),
            LayoutIssue::MapErased => write!(
                f,
                "el inodo borrado no conserva mapa de bloques ni tamaño (Ext3/4 los borran al eliminar)"
            ),
            LayoutIssue::InodeReused => write!(
                f,
                "el inodo de esta entrada borrada está hoy en uso o es de otro tipo: sus datos no son los de la entrada"
            ),
            LayoutIssue::NoInode => write!(f, "la entrada borrada no conserva el número de inodo"),
            LayoutIssue::InodeUnavailable => write!(f, "el inodo no se pudo leer"),
            LayoutIssue::InodeChecksum => write!(f, "suma del inodo incorrecta"),
            LayoutIssue::InlineIncomplete => {
                write!(f, "los datos en línea están incompletos")
            }
            LayoutIssue::SizeImpossible { declared, max } => write!(
                f,
                "el inodo declara {declared} bytes y el máximo del formato es {max}: solo se presenta la parte con mapa"
            ),
            LayoutIssue::TooManyExtents => {
                write!(f, "demasiados tramos: el resto queda sin mapa")
            }
            LayoutIssue::Encrypted => write!(f, "fichero cifrado: los bytes son el texto cifrado"),
            LayoutIssue::Compressed => write!(f, "fichero comprimido (no soportado)"),
            LayoutIssue::BlocksAllocated { blocks } => write!(
                f,
                "{blocks} bloques asignados hoy a otro fichero (posiblemente sobrescritos)"
            ),
            LayoutIssue::AllocationUnknown { blocks } => write!(
                f,
                "{blocks} bloques con el mapa de bits ilegible (asignación desconocida)"
            ),
        }
    }
}

/// Disposición de un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLayout {
    pub ino: u32,
    pub size: u64,
    pub block_size: u32,
    pub extents: Vec<Extent>,
    /// Datos en línea (`inline_data`): bytes del inodo, fiables.
    pub inline: Option<Vec<u8>>,
    pub issues: Vec<LayoutIssue>,
    /// Solo en borrados.
    pub recoverability: Option<Recoverability>,
}

impl FileLayout {
    /// `true` si todos los bytes del tamaño son fiables según la disposición (sin leer): cada
    /// tramo es fiable y no hay **ningún** problema (inodo no disponible, suma incorrecta, mapa
    /// dañado, tamaño imposible, cifrado...).
    pub fn is_complete(&self) -> bool {
        let inline_ok = self
            .inline
            .as_ref()
            .is_none_or(|d| d.len() as u64 >= self.size);
        inline_ok && self.extents.iter().all(|e| e.state.is_trustworthy()) && self.issues.is_empty()
    }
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

    fn zeros(&mut self, n: u64, state: RangeState) {
        let at = self.pos();
        self.data.resize(self.data.len() + n as usize, 0);
        self.mark(at, n, state, None);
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
    layout: &FileLayout,
    offset: u64,
    len: usize,
    fill: [u8; 4],
    retries: u32,
) -> Result<Chunk, ExtError> {
    if len > MAX_READ {
        return Err(ExtError::ReadTooLarge { len, max: MAX_READ });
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
    if let Some(inline) = &layout.inline {
        let have = (inline.len() as u64).min(end);
        if offset < have {
            b.bytes(&inline[offset as usize..have as usize], RangeState::Data);
        }
        let pos = b.pos();
        if pos < end {
            b.pattern(end - pos, RangeState::Unmapped, None);
        }
        return Ok(Chunk {
            offset,
            data: b.data,
            ranges: b.ranges,
        });
    }
    let bs = u64::from(layout.block_size);
    for e in &layout.extents {
        let (ext_from, ext_to) = (e.logical * bs, (e.logical + e.len).saturating_mul(bs));
        if ext_to <= offset {
            continue;
        }
        if ext_from >= end {
            break;
        }
        let from = offset.max(ext_from);
        let to = end.min(ext_to);
        // Un tramo anterior que no llegó hasta aquí (no debería pasar: los tramos son contiguos).
        let pos = b.pos();
        if pos < from {
            b.pattern(from - pos, RangeState::Unmapped, None);
        }
        match (e.state, e.physical) {
            (RangeState::Sparse | RangeState::Unwritten, _) => b.zeros(to - from, e.state),
            (RangeState::Data | RangeState::PossiblyOverwritten, Some(phys)) => {
                let disk0 = phys
                    .checked_mul(bs)
                    .ok_or(ExtError::Internal("bloque fuera de rango"))?;
                let mut p = from;
                while p < to {
                    let n = (to - p).min(4 << 20);
                    read_disk(dev, disk0 + (p - ext_from), n, e.state, &mut b, retries)?;
                    p += n;
                }
            }
            _ => b.pattern(to - from, RangeState::Unmapped, None),
        }
    }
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
) -> Result<(), ExtError> {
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
    pub by_state: [u64; 7],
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
        RangeState::ALL
            .iter()
            .filter(|s| !s.is_trustworthy())
            .map(|&s| self.count(s))
            .sum()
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
    Ext(ExtError),
    Write(std::io::Error),
}

impl From<ExtError> for CopyError {
    fn from(e: ExtError) -> Self {
        CopyError::Ext(e)
    }
}

/// Copia el fichero a `w` por trozos.
pub(crate) fn copy_layout(
    dev: &dyn BlockDevice,
    layout: &FileLayout,
    policy: CopyPolicy,
    retries: u32,
    w: &mut dyn std::io::Write,
) -> Result<CopyReport, CopyError> {
    let mut report = CopyReport::default();
    let mut off = 0u64;
    while off < layout.size {
        let n = (layout.size - off).min(COPY_CHUNK as u64) as usize;
        let mut chunk = read_layout(dev, layout, off, n, policy.fill, retries)?;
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
