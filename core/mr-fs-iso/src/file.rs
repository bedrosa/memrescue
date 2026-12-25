//! Disposición de un fichero (extensiones, multiextensión, intercalado y atributos extendidos)
//! y lectura con el estado de cada tramo (ADR-019).
//!
//! | Estado | Bytes | Fiable |
//! |---|---|---|
//! | `data` | del disco, en la posición que dicen los registros | sí |
//! | `unreadable` | sector ilegible o saltado del origen | no: patrón |
//! | `unmapped` | sin extensión conocida (límite de tramos) o grabada en otro volumen del conjunto | no: patrón |
//! | `outside_source` | más allá del final del origen | no: patrón |
//!
//! **Memoria acotada**: como mucho [`MAX_SEGMENTS`] tramos por fichero, lecturas de [`MAX_READ`]
//! bytes por petición y copia por trozos de [`COPY_CHUNK`].

use std::fmt;

use mr_io::BlockDevice;

use crate::read::read_span;
use crate::IsoError;

/// Máximo de bytes por lectura.
pub const MAX_READ: usize = 16 << 20;
/// Trozo de copia.
pub const COPY_CHUNK: usize = 1 << 20;
/// Máximo de tramos por fichero (el intercalado puede generar muchos).
pub const MAX_SEGMENTS: usize = 1 << 20;
/// Patrón de relleno de los tramos no fiables (el mismo que los sectores ilegibles).
pub const DEFAULT_FILL: [u8; 4] = mr_io::resilient::DEFAULT_BAD_FILL;
/// Máximo de tramos no fiables que guarda el informe de una copia (los recuentos son exactos).
pub const MAX_REPORTED_RANGES: usize = 10_000;

/// Estado de un tramo de bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RangeState {
    Data,
    Unreadable,
    Unmapped,
    OutsideSource,
}

impl RangeState {
    pub const ALL: [RangeState; 4] = [
        RangeState::Data,
        RangeState::Unreadable,
        RangeState::Unmapped,
        RangeState::OutsideSource,
    ];

    pub fn is_trustworthy(self) -> bool {
        self == RangeState::Data
    }

    pub fn code(self) -> &'static str {
        match self {
            RangeState::Data => "data",
            RangeState::Unreadable => "unreadable",
            RangeState::Unmapped => "unmapped",
            RangeState::OutsideSource => "outside_source",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RangeState::Data => "datos",
            RangeState::Unreadable => "ILEGIBLE",
            RangeState::Unmapped => "SIN EXTENSIÓN",
            RangeState::OutsideSource => "FUERA DEL ORIGEN",
        }
    }
}

/// Extensión de un registro de fichero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Extent {
    /// Bloque lógico del registro de atributos extendidos (o de los datos si no lo hay).
    pub block: u32,
    pub size: u32,
    /// Bloques de atributos extendidos antes de los datos.
    pub ext_attr_len: u8,
    /// Intercalado: bloques de datos por unidad y bloques de hueco (0 = contiguo).
    pub unit_size: u8,
    pub gap: u8,
    /// Número del volumen del conjunto donde está grabada, si no es el abierto: su bloque no se
    /// refiere a este origen y no se lee.
    pub other_volume: Option<u16>,
}

/// Problema de la disposición.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutIssue {
    /// Una extensión que no es la última no ocupa bloques completos (ECMA-119 6.5.1).
    PartialExtent { index: usize },
    /// La extensión se sale del volumen declarado.
    BeyondVolume { block: u32 },
    /// Intercalado con tamaño de unidad 0 y hueco distinto de 0 (o al revés).
    BadInterleave,
    /// Demasiados tramos: el resto queda sin extensión.
    TooManySegments,
    /// Multiextensión a la que le falta algún registro: puede faltar contenido.
    MultiExtentIncomplete,
    /// Primer registro tras una zona perdida del directorio: puede ser la continuación de un
    /// fichero multiextensión cuyo principio se ha perdido.
    StartUnverified,
    /// Extensión grabada en otro volumen del conjunto: sus bytes no se leen.
    OtherVolume { volume: u16 },
}

impl LayoutIssue {
    pub fn code(&self) -> &'static str {
        match self {
            LayoutIssue::PartialExtent { .. } => "partial_extent",
            LayoutIssue::BeyondVolume { .. } => "extent_beyond_volume",
            LayoutIssue::BadInterleave => "bad_interleave",
            LayoutIssue::TooManySegments => "too_many_segments",
            LayoutIssue::MultiExtentIncomplete => "multi_extent_incomplete",
            LayoutIssue::StartUnverified => "start_unverified",
            LayoutIssue::OtherVolume { .. } => "other_volume",
        }
    }
}

impl fmt::Display for LayoutIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutIssue::PartialExtent { index } => {
                write!(
                    f,
                    "la extensión {index} no es la última y no ocupa bloques completos"
                )
            }
            LayoutIssue::BeyondVolume { block } => {
                write!(f, "la extensión del bloque {block} se sale del volumen")
            }
            LayoutIssue::BadInterleave => write!(f, "intercalado no válido: se lee contiguo"),
            LayoutIssue::TooManySegments => write!(f, "demasiados tramos: el resto no se lee"),
            LayoutIssue::MultiExtentIncomplete => {
                write!(
                    f,
                    "fichero multiextensión con registros perdidos: puede faltar contenido"
                )
            }
            LayoutIssue::StartUnverified => write!(
                f,
                "el registro anterior del directorio se ha perdido: puede faltar el principio"
            ),
            LayoutIssue::OtherVolume { volume } => {
                write!(f, "grabado en el volumen {volume} del conjunto: no se lee")
            }
        }
    }
}

/// Tramo del fichero en el disco.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub file_offset: u64,
    /// Byte del origen.
    pub disk_offset: u64,
    pub length: u64,
}

/// Disposición de un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLayout {
    pub size: u64,
    pub block_size: u32,
    pub segments: Vec<Segment>,
    pub issues: Vec<LayoutIssue>,
}

impl FileLayout {
    /// Bytes cubiertos por tramos.
    pub fn mapped(&self) -> u64 {
        self.segments.iter().map(|s| s.length).sum()
    }
}

/// Disposición de las extensiones de un fichero (en orden). `volume_blocks` es el tamaño del
/// volumen declarado; `complete` = falso si a la multiextensión le falta algún registro.
pub fn layout_of(
    extents: &[Extent],
    block_size: u32,
    volume_blocks: u32,
    complete: bool,
) -> FileLayout {
    let bs = u64::from(block_size);
    let mut l = FileLayout {
        size: extents.iter().map(|e| u64::from(e.size)).sum(),
        block_size,
        segments: Vec::new(),
        issues: Vec::new(),
    };
    if !complete {
        l.issues.push(LayoutIssue::MultiExtentIncomplete);
    }
    let mut file_pos = 0u64;
    'ext: for (i, e) in extents.iter().enumerate() {
        let size = u64::from(e.size);
        if i + 1 < extents.len() && size % bs != 0 {
            l.issues.push(LayoutIssue::PartialExtent { index: i });
        }
        if let (Some(volume), true) = (e.other_volume, size > 0) {
            let i = LayoutIssue::OtherVolume { volume };
            if !l.issues.contains(&i) {
                l.issues.push(i);
            }
            file_pos += size;
            continue;
        }
        let first = u64::from(e.block) + u64::from(e.ext_attr_len);
        let blocks = size.div_ceil(bs);
        let interleaved = e.unit_size != 0 && e.gap != 0;
        if (e.unit_size == 0) != (e.gap == 0) && !l.issues.contains(&LayoutIssue::BadInterleave) {
            l.issues.push(LayoutIssue::BadInterleave);
        }
        let span_blocks = if interleaved {
            let u = u64::from(e.unit_size);
            let units = blocks.div_ceil(u);
            units * u + units.saturating_sub(1) * u64::from(e.gap)
        } else {
            blocks
        };
        if size > 0 && first + span_blocks > u64::from(volume_blocks) {
            l.issues.push(LayoutIssue::BeyondVolume { block: e.block });
        }
        let mut left = size;
        let mut disk = first * bs;
        while left > 0 {
            let chunk = if interleaved {
                (u64::from(e.unit_size) * bs).min(left)
            } else {
                left
            };
            if l.segments.len() >= MAX_SEGMENTS {
                l.issues.push(LayoutIssue::TooManySegments);
                break 'ext;
            }
            l.segments.push(Segment {
                file_offset: file_pos,
                disk_offset: disk,
                length: chunk,
            });
            file_pos += chunk;
            left -= chunk;
            disk += chunk
                + if interleaved {
                    u64::from(e.gap) * bs
                } else {
                    0
                };
        }
    }
    l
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

    fn bytes(&mut self, b: &[u8]) {
        let at = self.pos();
        self.data.extend_from_slice(b);
        self.mark(at, b.len() as u64, RangeState::Data, None);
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
) -> Result<Chunk, IsoError> {
    if len > MAX_READ {
        return Err(IsoError::ReadTooLarge { len, max: MAX_READ });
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
    // Primer tramo que puede tocar `offset` (los tramos están ordenados por `file_offset`).
    let start = layout
        .segments
        .partition_point(|s| s.file_offset + s.length <= offset);
    for s in &layout.segments[start..] {
        if s.file_offset >= end {
            break;
        }
        let from = offset.max(s.file_offset);
        let to = end.min(s.file_offset + s.length);
        if from > b.pos() {
            b.pattern(from - b.pos(), RangeState::Unmapped, None);
        }
        let mut p = from;
        while p < to {
            let n = (to - p).min(4 << 20);
            read_disk(dev, s.disk_offset + (p - s.file_offset), n, &mut b, retries)?;
            p += n;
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
    b: &mut Builder,
    retries: u32,
) -> Result<(), IsoError> {
    let Some(_) = disk.checked_add(n) else {
        b.pattern(n, RangeState::OutsideSource, None);
        return Ok(());
    };
    let span = read_span(dev, disk, n as usize, retries)?;
    let ss = u64::from(dev.sector_size());
    let mut pos = 0usize;
    let mut bad = span.untrusted.clone();
    bad.sort_unstable_by_key(|&(_, a, _)| a);
    for (lba, a, z) in bad {
        let a = a.min(span.inside);
        if a > pos {
            b.bytes(&span.data[pos..a]);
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
        b.bytes(&span.data[pos..span.inside]);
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
    pub by_state: [u64; 4],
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

/// Patrón que se escribe en los tramos no fiables al copiar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyPolicy {
    pub fill: [u8; 4],
}

impl Default for CopyPolicy {
    fn default() -> Self {
        CopyPolicy { fill: DEFAULT_FILL }
    }
}

/// Error de una copia: del volumen o de la escritura.
#[derive(Debug)]
pub enum CopyError {
    Iso(IsoError),
    Write(std::io::Error),
}

impl From<IsoError> for CopyError {
    fn from(e: IsoError) -> Self {
        CopyError::Iso(e)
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
        let chunk = read_layout(dev, layout, off, n, policy.fill, retries)?;
        w.write_all(&chunk.data).map_err(CopyError::Write)?;
        for r in chunk.ranges {
            report.add(r);
        }
        off += n as u64;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_io::{FaultyDevice, MemDevice};

    fn ext(block: u32, size: u32) -> Extent {
        Extent {
            block,
            size,
            ext_attr_len: 0,
            unit_size: 0,
            gap: 0,
            other_volume: None,
        }
    }

    #[test]
    fn layouts_of_multi_extent_interleaved_and_attributes() {
        let l = layout_of(&[ext(10, 4096), ext(20, 100)], 2048, 100, true);
        assert_eq!(l.size, 4196);
        assert_eq!(
            l.segments,
            vec![
                Segment {
                    file_offset: 0,
                    disk_offset: 10 * 2048,
                    length: 4096
                },
                Segment {
                    file_offset: 4096,
                    disk_offset: 20 * 2048,
                    length: 100
                }
            ]
        );
        assert!(l.issues.is_empty());
        let l = layout_of(&[ext(10, 4000), ext(20, 100)], 2048, 100, false);
        assert_eq!(
            l.issues,
            vec![
                LayoutIssue::MultiExtentIncomplete,
                LayoutIssue::PartialExtent { index: 0 }
            ]
        );
        // Intercalado: unidades de 1 bloque con hueco de 2.
        let mut e = ext(10, 5000);
        e.unit_size = 1;
        e.gap = 2;
        e.ext_attr_len = 1;
        let l = layout_of(&[e], 2048, 100, true);
        let d: Vec<u64> = l.segments.iter().map(|s| s.disk_offset / 2048).collect();
        assert_eq!(d, vec![11, 14, 17]);
        assert_eq!(l.mapped(), 5000);
        let l = layout_of(&[ext(99, 4096)], 2048, 100, true);
        assert_eq!(l.issues, vec![LayoutIssue::BeyondVolume { block: 99 }]);
        e.gap = 0;
        assert!(layout_of(&[e], 2048, 100, true)
            .issues
            .contains(&LayoutIssue::BadInterleave));
    }

    #[test]
    fn reads_mark_unreadable_outside_and_unmapped_bytes() {
        let data: Vec<u8> = (0..16 * 512u32).map(|i| (i / 512) as u8 + 1).collect();
        let dev = FaultyDevice::new(MemDevice::new(data.clone(), 512).unwrap()).with_bad([5]);
        // Fichero de 3000 bytes desde el byte 1024 y luego 500 bytes más allá del final.
        let mut l = FileLayout {
            size: 4000,
            block_size: 2048,
            segments: vec![
                Segment {
                    file_offset: 0,
                    disk_offset: 1024,
                    length: 3000,
                },
                Segment {
                    file_offset: 3500,
                    disk_offset: 16 * 512 - 100,
                    length: 500,
                },
            ],
            issues: vec![],
        };
        let c = read_layout(&dev, &l, 0, 4000, DEFAULT_FILL, 0).unwrap();
        assert_eq!(c.data.len(), 4000);
        let st: Vec<(u64, u64, RangeState)> = c
            .ranges
            .iter()
            .map(|r| (r.offset, r.length, r.state))
            .collect();
        assert_eq!(
            st,
            vec![
                (0, 1536, RangeState::Data),
                (1536, 512, RangeState::Unreadable),
                (2048, 952, RangeState::Data),
                (3000, 500, RangeState::Unmapped),
                (3500, 100, RangeState::Data),
                (3600, 400, RangeState::OutsideSource),
            ]
        );
        assert_eq!(&c.data[..1536], &data[1024..2560]);
        assert_eq!(&c.data[1536..1540], b"BAD!");
        assert_eq!(c.ranges[1].lbas, Some((5, 1)));
        // Lectura parcial desde la mitad.
        let c = read_layout(&dev, &l, 2900, 200, DEFAULT_FILL, 0).unwrap();
        assert_eq!(c.ranges[0].state, RangeState::Data);
        assert_eq!(c.ranges[1].state, RangeState::Unmapped);
        assert!(read_layout(&dev, &l, 0, MAX_READ + 1, DEFAULT_FILL, 0).is_err());
        // Copia: recuentos por estado.
        let mut out = Vec::new();
        let r = copy_layout(&dev, &l, CopyPolicy::default(), 0, &mut out).unwrap();
        assert_eq!(r.bytes, 4000);
        assert_eq!(r.count(RangeState::Unreadable), 512);
        assert_eq!(r.untrusted_bytes(), 1412);
        assert_eq!(r.untrusted.len(), 3);
        l.segments.clear();
        let r = copy_layout(&dev, &l, CopyPolicy::default(), 0, &mut Vec::new()).unwrap();
        assert_eq!(r.count(RangeState::Unmapped), 4000);
    }
}
