//! Lectura del contenido de ficheros y directorios con su mapa de validez por tramos (ADR-019,
//! ADR-035) y recuperabilidad de los borrados sin leer datos.
//!
//! | Estado | Origen de los bytes | Fiable |
//! |---|---|---|
//! | `data` | leídos del disco, de un clúster con posición exacta (y, en un borrado, libre en el bitmap) | sí |
//! | `beyond_valid_data` | entre `ValidDataLength` y `DataLength`: ceros por especificación, **nunca** se leen ni se cuentan como recuperados | sí (son ceros del formato) |
//! | `unverified` | leídos del disco, pero la posición sale de un enlace FAT de un borrado o de un conjunto de entradas con la suma incorrecta; en ese conjunto, también los ceros tras un `ValidDataLength` que no se puede verificar (no se leen del disco) | no: bytes tal como están |
//! | `possibly_overwritten` | leídos del disco, de un clúster de un borrado que el bitmap da por asignado o desconocido | no: bytes tal como están |
//! | `unreadable` | sector ilegible o saltado del origen | no: patrón de relleno |
//! | `unmapped` | sin posición conocida (cadena rota, ciclo) | no: patrón |
//! | `outside_source` | clúster más allá del final del origen | no: patrón |
//!
//! **Memoria acotada**: cada lectura pide como mucho [`MAX_READ`] bytes; el disco se lee por
//! tramos de [`DISK_PIECE`].

use std::fmt;

use crate::alloc::Alloc;
use crate::dir::DirEntry;
use crate::layout::{ExtentKind, Layout};
use crate::read::{read_span, source_bytes};
use crate::volume::ExfatVolume;
use crate::ExfatError;

/// Máximo de bytes por lectura.
pub const MAX_READ: usize = 16 << 20;
/// Tramo máximo del disco por lectura.
pub const DISK_PIECE: usize = 4 << 20;
/// Patrón de relleno de los tramos no fiables (el mismo que los sectores ilegibles de `mr-io`).
pub const DEFAULT_FILL: [u8; 4] = mr_io::resilient::DEFAULT_BAD_FILL;
/// Trozo de [`FileContent::copy_to`].
pub const COPY_CHUNK: usize = 1 << 20;
/// Máximo de tramos no fiables que guarda el informe de una copia (los recuentos son exactos).
pub const MAX_REPORTED_RANGES: usize = 10_000;

/// Estado de un tramo de bytes (ver la tabla del módulo).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RangeState {
    Data,
    BeyondValidData,
    Unverified,
    PossiblyOverwritten,
    Unreadable,
    Unmapped,
    OutsideSource,
}

impl RangeState {
    pub const ALL: [RangeState; 7] = [
        RangeState::Data,
        RangeState::BeyondValidData,
        RangeState::Unverified,
        RangeState::PossiblyOverwritten,
        RangeState::Unreadable,
        RangeState::Unmapped,
        RangeState::OutsideSource,
    ];

    /// `true` si los bytes son contenido del fichero (datos o ceros definidos por el formato).
    pub fn is_trustworthy(self) -> bool {
        matches!(self, RangeState::Data | RangeState::BeyondValidData)
    }

    /// `true` si los bytes son el patrón de relleno.
    pub fn is_filled(self) -> bool {
        matches!(
            self,
            RangeState::Unreadable | RangeState::Unmapped | RangeState::OutsideSource
        )
    }

    pub fn code(self) -> &'static str {
        match self {
            RangeState::Data => "data",
            RangeState::BeyondValidData => "beyond_valid_data",
            RangeState::Unverified => "unverified",
            RangeState::PossiblyOverwritten => "possibly_overwritten",
            RangeState::Unreadable => "unreadable",
            RangeState::Unmapped => "unmapped",
            RangeState::OutsideSource => "outside_source",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RangeState::Data => "datos",
            RangeState::BeyondValidData => {
                "más allá de ValidDataLength (ceros por especificación, no son datos recuperados)"
            }
            RangeState::Unverified => "UBICACIÓN NO VERIFICADA",
            RangeState::PossiblyOverwritten => "POSIBLEMENTE SOBRESCRITO",
            RangeState::Unreadable => "ILEGIBLE",
            RangeState::Unmapped => "SIN MAPA",
            RangeState::OutsideSource => "FUERA DEL ORIGEN",
        }
    }
}

/// Tramo `[offset, offset + length)` con su estado. `lbas` = primer LBA y número de sectores no
/// fiables que lo causan (solo en `unreadable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub offset: u64,
    pub length: u64,
    pub state: RangeState,
    pub lbas: Option<(u64, u64)>,
}

impl fmt::Display for ByteRange {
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

/// Resultado de una lectura: bytes y tramos (contiguos, en orden, cubren exactamente `data`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub offset: u64,
    pub data: Vec<u8>,
    pub ranges: Vec<ByteRange>,
}

impl Chunk {
    pub fn all_trustworthy(&self) -> bool {
        self.ranges.iter().all(|r| r.state.is_trustworthy())
    }

    pub fn untrusted(&self) -> impl Iterator<Item = &ByteRange> {
        self.ranges.iter().filter(|r| !r.state.is_trustworthy())
    }
}

struct Builder {
    offset: u64,
    data: Vec<u8>,
    ranges: Vec<ByteRange>,
}

impl Builder {
    fn pos(&self) -> u64 {
        self.offset + self.data.len() as u64
    }

    fn mark(&mut self, len: u64, state: RangeState, lbas: Option<(u64, u64)>) {
        if len == 0 {
            return;
        }
        let at = self.pos() - len;
        if let Some(last) = self.ranges.last_mut() {
            let join = match (last.lbas, lbas) {
                (None, None) => Some(None),
                (Some((a, n)), Some((b, m))) if a + n == b => Some(Some((a, n + m))),
                (Some((a, n)), Some((b, _))) if b >= a && b < a + n => Some(Some((a, n))),
                _ => None,
            };
            if last.state == state && last.offset + last.length == at {
                if let Some(l) = join {
                    last.length += len;
                    last.lbas = l;
                    return;
                }
            }
        }
        self.ranges.push(ByteRange {
            offset: at,
            length: len,
            state,
            lbas,
        });
    }

    fn bytes(&mut self, b: &[u8], state: RangeState) {
        self.data.extend_from_slice(b);
        self.mark(b.len() as u64, state, None);
    }

    fn zeros(&mut self, n: u64, state: RangeState) {
        self.data.resize(self.data.len() + n as usize, 0);
        self.mark(n, state, None);
    }

    fn pattern(&mut self, n: u64, state: RangeState, lbas: Option<(u64, u64)>) {
        let start = self.pos();
        for i in 0..n {
            self.data.push(DEFAULT_FILL[((start + i) % 4) as usize]);
        }
        self.mark(n, state, lbas);
    }
}

/// Contenido de una entrada (fichero o directorio) listo para leer.
pub struct FileContent<'v> {
    vol: &'v ExfatVolume,
    layout: Layout,
    data_length: u64,
    valid_length: u64,
    /// La entrada está borrada o cuelga de un directorio borrado: el bitmap decide qué es dato.
    deleted: bool,
    /// Conjunto de entradas con la suma incorrecta: ninguna posición es verificable.
    unverified: bool,
}

impl<'v> FileContent<'v> {
    pub(crate) fn new(
        vol: &'v ExfatVolume,
        layout: Layout,
        data_length: u64,
        valid_length: u64,
        deleted: bool,
        unverified: bool,
    ) -> Self {
        FileContent {
            vol,
            layout,
            data_length,
            valid_length: valid_length.min(data_length),
            deleted,
            unverified,
        }
    }

    pub fn len(&self) -> u64 {
        self.data_length
    }

    pub fn is_empty(&self) -> bool {
        self.data_length == 0
    }

    pub fn valid_length(&self) -> u64 {
        self.valid_length
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Bytes del fichero que no pueden estar en el origen: los de clústeres situados más allá de
    /// su final o, si es más, lo que `DataLength` excede del tamaño del origen.
    pub fn bytes_outside_source(&self) -> u64 {
        let boot = &self.vol.info.boot;
        let cs = boot.cluster_size();
        let src = source_bytes(&*self.vol.dev);
        let mut outside = 0u64;
        for e in &self.layout.extents {
            let from = (e.vcn * cs).min(self.data_length);
            let len = ((e.vcn + e.count) * cs).min(self.data_length) - from;
            let avail = src.saturating_sub(boot.cluster_byte_offset(e.cluster));
            outside = outside.saturating_add(len.saturating_sub(avail));
        }
        outside.max(self.data_length.saturating_sub(src))
    }

    /// Lee `len` bytes (como mucho [`MAX_READ`]) desde `offset`; se recorta al final.
    pub fn read(&self, offset: u64, len: usize) -> Result<Chunk, ExfatError> {
        if len > MAX_READ {
            return Err(ExfatError::ReadTooLarge { len, max: MAX_READ });
        }
        let end = offset.saturating_add(len as u64).min(self.data_length);
        let mut b = Builder {
            offset,
            data: Vec::with_capacity(end.saturating_sub(offset) as usize),
            ranges: Vec::new(),
        };
        let cs = self.vol.info.boot.cluster_size();
        while b.pos() < end {
            let pos = b.pos();
            if pos >= self.valid_length {
                // Con la suma del conjunto incorrecta `ValidDataLength` no es fiable: esos ceros
                // no son contenido definido por el formato.
                let state = if self.unverified {
                    RangeState::Unverified
                } else {
                    RangeState::BeyondValidData
                };
                b.zeros(end - pos, state);
                break;
            }
            let lim = end.min(self.valid_length);
            let vcn = pos / cs;
            let Some(e) = self.layout.extent_at(vcn).copied() else {
                let i = self.layout.extents.partition_point(|x| x.vcn <= vcn);
                let next = self
                    .layout
                    .extents
                    .get(i)
                    .map_or(lim, |x| (x.vcn * cs).min(lim));
                b.pattern(next.max(pos + 1).min(lim) - pos, RangeState::Unmapped, None);
                continue;
            };
            let ext_end = ((e.vcn + e.count) * cs).min(lim);
            let piece_end = ext_end.min(pos + DISK_PIECE as u64);
            // Estado de cada clúster del tramo; se agrupan los iguales.
            let mut p = pos;
            while p < piece_end {
                let v = p / cs;
                let state = self.cluster_state(e.cluster + (v - e.vcn) as u32, e.kind)?;
                let mut q = ((v + 1) * cs).min(piece_end);
                while q < piece_end {
                    let v2 = q / cs;
                    if self.cluster_state(e.cluster + (v2 - e.vcn) as u32, e.kind)? != state {
                        break;
                    }
                    q = ((v2 + 1) * cs).min(piece_end);
                }
                let abs = self.vol.info.boot.cluster_byte_offset(e.cluster) + (p - e.vcn * cs);
                self.read_disk(&mut b, abs, q - p, state)?;
                p = q;
            }
        }
        Ok(Chunk {
            offset: b.offset,
            data: b.data,
            ranges: b.ranges,
        })
    }

    fn cluster_state(&self, c: u32, kind: ExtentKind) -> Result<RangeState, ExfatError> {
        let base = if self.unverified || kind == ExtentKind::Stale {
            RangeState::Unverified
        } else {
            RangeState::Data
        };
        if !self.deleted {
            return Ok(base);
        }
        Ok(match self.vol.bitmap.state(c)? {
            Alloc::Free => base,
            Alloc::Allocated | Alloc::Unknown => RangeState::PossiblyOverwritten,
        })
    }

    fn read_disk(
        &self,
        b: &mut Builder,
        abs: u64,
        len: u64,
        state: RangeState,
    ) -> Result<(), ExfatError> {
        let dev = &*self.vol.dev;
        let src = source_bytes(dev);
        let avail = src.saturating_sub(abs).min(len);
        if avail > 0 {
            let s = read_span(dev, abs, avail as usize, self.vol.retries)?;
            let mut at = 0usize;
            for &(lba, a, z) in &s.untrusted {
                if a > at {
                    b.bytes(&s.data[at..a], state);
                }
                b.pattern((z - a) as u64, RangeState::Unreadable, Some((lba, 1)));
                at = z;
            }
            if at < s.data.len() {
                b.bytes(&s.data[at..], state);
            }
        }
        if avail < len {
            b.pattern(len - avail, RangeState::OutsideSource, None);
        }
        Ok(())
    }

    /// Copia todo el contenido a `out` por trozos de [`COPY_CHUNK`], con el recuento por estado.
    pub fn copy_to(&self, out: &mut dyn std::io::Write) -> Result<CopyReport, CopyError> {
        let mut r = CopyReport::default();
        let mut pos = 0u64;
        while pos < self.data_length {
            let n = (self.data_length - pos).min(COPY_CHUNK as u64) as usize;
            let c = self.read(pos, n).map_err(CopyError::Exfat)?;
            out.write_all(&c.data).map_err(CopyError::Write)?;
            r.add(&c);
            pos += c.data.len() as u64;
            if c.data.is_empty() {
                break;
            }
        }
        Ok(r)
    }
}

/// Error de una copia: de lectura (exFAT) o de escritura (salida).
#[derive(Debug, thiserror::Error)]
pub enum CopyError {
    #[error(transparent)]
    Exfat(ExfatError),
    #[error("error de escritura: {0}")]
    Write(std::io::Error),
}

/// Recuento por estado e informe de una copia completa.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CopyReport {
    pub bytes: u64,
    /// Bytes por estado (en el orden de [`RangeState::ALL`]).
    pub counts: Vec<(RangeState, u64)>,
    /// Tramos no fiables (como mucho [`MAX_REPORTED_RANGES`]).
    pub untrusted: Vec<ByteRange>,
    pub truncated: bool,
}

impl CopyReport {
    fn add(&mut self, c: &Chunk) {
        self.bytes += c.data.len() as u64;
        for r in &c.ranges {
            match self.counts.iter_mut().find(|(s, _)| *s == r.state) {
                Some((_, n)) => *n += r.length,
                None => {
                    self.counts.push((r.state, r.length));
                    self.counts.sort_by_key(|(s, _)| *s);
                }
            }
            if !r.state.is_trustworthy() {
                let len = self.untrusted.len();
                match self.untrusted.last_mut() {
                    Some(l)
                        if l.state == r.state
                            && l.offset + l.length == r.offset
                            && l.lbas.is_none()
                            && r.lbas.is_none() =>
                    {
                        l.length += r.length;
                    }
                    _ if len < MAX_REPORTED_RANGES => self.untrusted.push(*r),
                    _ => self.truncated = true,
                }
            }
        }
    }

    pub fn count(&self, s: RangeState) -> u64 {
        self.counts
            .iter()
            .find(|(x, _)| *x == s)
            .map_or(0, |(_, n)| *n)
    }

    /// Bytes no fiables.
    pub fn untrusted_bytes(&self) -> u64 {
        self.counts
            .iter()
            .filter(|(s, _)| !s.is_trustworthy())
            .map(|(_, n)| n)
            .sum()
    }

    /// Bytes entre `ValidDataLength` y `DataLength` (ceros del formato, no datos recuperados).
    pub fn beyond_valid_bytes(&self) -> u64 {
        self.count(RangeState::BeyondValidData)
    }
}

/// Recuperabilidad de un borrado, sin leer datos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Recoverability {
    /// Todos los clústeres con contenido tienen posición exacta y están libres.
    Full,
    /// Todos libres, pero alguno se localiza con enlaces FAT de un borrado (no verificables).
    Probable,
    /// Algunos clústeres libres y otros asignados, desconocidos o sin posición.
    Partial,
    /// Ningún clúster libre con posición conocida.
    None,
}

impl Recoverability {
    pub fn code(self) -> &'static str {
        match self {
            Recoverability::Full => "full",
            Recoverability::Probable => "probable",
            Recoverability::Partial => "partial",
            Recoverability::None => "none",
        }
    }
}

/// Clasificación de los clústeres con contenido (los que cubren `[0, ValidDataLength)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub content_clusters: u64,
    /// Con posición exacta y libres (borrado) o del fichero (vivo).
    pub exact_free: u64,
    /// Con posición por enlaces FAT de un borrado, libres.
    pub stale_free: u64,
    /// Asignados según el bitmap (en un borrado: posiblemente de otro fichero).
    pub allocated: u64,
    /// Bit del bitmap ilegible o sin bitmap.
    pub unknown: u64,
    /// Sin posición.
    pub unmapped: u64,
    /// Vivo: clústeres que el bitmap da por libres (incoherencia, no cambia la lectura).
    pub live_marked_free: u64,
    pub recoverability: Option<Recoverability>,
}

/// Evalúa los clústeres de una entrada (ver [`Assessment`]).
pub(crate) fn assess(
    vol: &ExfatVolume,
    entry: &DirEntry,
    layout: &Layout,
) -> Result<Assessment, ExfatError> {
    let cs = vol.info.boot.cluster_size();
    let content = entry.valid_data_length.min(entry.data_length).div_ceil(cs);
    let deleted = entry.deleted_context();
    let mut a = Assessment {
        content_clusters: content,
        exact_free: 0,
        stale_free: 0,
        allocated: 0,
        unknown: 0,
        unmapped: 0,
        live_marked_free: 0,
        recoverability: None,
    };
    let mut seen = 0u64;
    for (vcn, c, kind) in layout.clusters_iter() {
        if vcn >= content {
            break;
        }
        seen += 1;
        let st = vol.bitmap.state(c)?;
        if !deleted {
            a.exact_free += 1;
            if st == Alloc::Free {
                a.live_marked_free += 1;
            }
            continue;
        }
        match (st, kind) {
            (Alloc::Free, ExtentKind::Exact) => a.exact_free += 1,
            (Alloc::Free, ExtentKind::Stale) => a.stale_free += 1,
            (Alloc::Allocated, _) => a.allocated += 1,
            (Alloc::Unknown, _) => a.unknown += 1,
        }
    }
    a.unmapped = content - seen;
    if deleted {
        let good = a.exact_free + a.stale_free;
        a.recoverability = Some(if content == 0 || a.exact_free == content {
            Recoverability::Full
        } else if good == content {
            Recoverability::Probable
        } else if good > 0 {
            Recoverability::Partial
        } else {
            Recoverability::None
        });
    }
    Ok(a)
}
