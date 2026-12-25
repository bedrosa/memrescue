//! Ficheros: disposición (extents en línea, normales, reservados, huecos y comprimidos), lectura
//! con el estado de cada tramo y copia por trozos con memoria acotada.
//!
//! Estados (`RangeState`): solo `verified` (coincide con su checksum o está dentro de un nodo
//! comprobado), `data` (leído sin checksum que comprobar) y `sparse` (hueco o reservado: ceros)
//! son fiables. `data` y `sparse` exigen además metadatos comprobados: un fichero sin `NODATASUM`
//! cuyo checksum no se encuentra (nodo dañado, elemento ausente, sin árbol de checksums) es
//! `unverified`, y los ceros que salen de un nodo sospechoso son `suspect`.
//!
//! `suspect` (extent o hueco de un nodo aceptado en modo tolerante), `unverified`,
//! `possibly_overwritten`
//! (vista de una generación anterior sin checksum que lo confirme) y `checksum_mismatch` tienen
//! bytes del disco que no se garantizan; `unreadable`, `unmapped`, `outside_source`, `damaged` y
//! `unsupported` no tienen datos y se rellenan con el patrón.

use std::fmt;

use crate::compress::{decompress, DecompressError, MAX_COMPRESSED};
use crate::items::{inode_flags, Compression, ExtentBody, FileExtent, FileType};
use crate::node::{key_type, objectid, Key, Trust};
use crate::tree::{SectorStatus, WalkOutcome};
use crate::volume::{BtrfsVolume, InodeId};
use crate::BtrfsError;

/// Máximo de bytes por lectura.
pub const MAX_READ: usize = 16 << 20;
/// Trozo de copia.
pub const COPY_CHUNK: usize = 1 << 20;
/// Máximo de extents por fichero (límite de memoria).
pub const MAX_EXTENTS: usize = 1 << 20;
/// Patrón de relleno por defecto (el de los sectores ilegibles).
pub const DEFAULT_FILL: [u8; 4] = mr_io::resilient::DEFAULT_BAD_FILL;
/// Máximo de tramos no fiables en el informe de una copia (los recuentos son exactos).
pub const MAX_REPORTED_RANGES: usize = 10_000;

/// Estado de un tramo de bytes del fichero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RangeState {
    Verified,
    Data,
    Sparse,
    Suspect,
    /// Leído, pero falta el checksum que debería tener.
    Unverified,
    PossiblyOverwritten,
    ChecksumMismatch,
    Unreadable,
    Unmapped,
    OutsideSource,
    Damaged,
    Unsupported,
}

impl RangeState {
    pub const ALL: [RangeState; 12] = [
        RangeState::Verified,
        RangeState::Data,
        RangeState::Sparse,
        RangeState::Suspect,
        RangeState::Unverified,
        RangeState::PossiblyOverwritten,
        RangeState::ChecksumMismatch,
        RangeState::Unreadable,
        RangeState::Unmapped,
        RangeState::OutsideSource,
        RangeState::Damaged,
        RangeState::Unsupported,
    ];

    pub fn is_trustworthy(self) -> bool {
        matches!(
            self,
            RangeState::Verified | RangeState::Data | RangeState::Sparse
        )
    }

    /// `true` si los bytes son el patrón de relleno (no hay nada del disco).
    pub fn is_filled(self) -> bool {
        matches!(
            self,
            RangeState::Unreadable
                | RangeState::Unmapped
                | RangeState::OutsideSource
                | RangeState::Damaged
                | RangeState::Unsupported
        )
    }

    pub fn code(self) -> &'static str {
        match self {
            RangeState::Verified => "verified",
            RangeState::Data => "data",
            RangeState::Sparse => "sparse",
            RangeState::Suspect => "suspect",
            RangeState::Unverified => "unverified",
            RangeState::PossiblyOverwritten => "possibly_overwritten",
            RangeState::ChecksumMismatch => "checksum_mismatch",
            RangeState::Unreadable => "unreadable",
            RangeState::Unmapped => "unmapped",
            RangeState::OutsideSource => "outside_source",
            RangeState::Damaged => "damaged",
            RangeState::Unsupported => "unsupported",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RangeState::Verified => "verificado",
            RangeState::Data => "datos sin checksum",
            RangeState::Sparse => "hueco",
            RangeState::Suspect => "METADATOS SOSPECHOSOS",
            RangeState::Unverified => "NO VERIFICADO (falta su checksum)",
            RangeState::PossiblyOverwritten => "POSIBLEMENTE SOBRESCRITO",
            RangeState::ChecksumMismatch => "CHECKSUM ERRÓNEO",
            RangeState::Unreadable => "ILEGIBLE",
            RangeState::Unmapped => "SIN MAPA",
            RangeState::OutsideSource => "FUERA DEL ORIGEN",
            RangeState::Damaged => "COMPRIMIDO DAÑADO",
            RangeState::Unsupported => "NO SOPORTADO",
        }
    }
}

/// Un extent de la disposición: `[file_offset, file_offset + len)` del fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extent {
    pub file_offset: u64,
    pub len: u64,
    pub item: FileExtent,
    pub trust: Trust,
}

impl Extent {
    pub fn end(&self) -> u64 {
        self.file_offset.saturating_add(self.len)
    }
}

/// Problema de la disposición de un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutIssue {
    /// Elemento de extent no interpretable.
    BadExtentItem { file_offset: u64 },
    /// Extents solapados: el posterior se recorta.
    Overlap { file_offset: u64 },
    /// Demasiados extents: el resto queda sin mapa.
    TooManyExtents,
    /// Los extents no se pudieron leer enteros: lo no cubierto queda sin mapa.
    Incomplete,
    /// Algún nodo recorrido (inodo o extents) es sospechoso.
    Suspect,
}

impl LayoutIssue {
    pub fn code(&self) -> &'static str {
        match self {
            LayoutIssue::BadExtentItem { .. } => "bad_extent_item",
            LayoutIssue::Overlap { .. } => "extent_overlap",
            LayoutIssue::TooManyExtents => "too_many_extents",
            LayoutIssue::Incomplete => "extents_incomplete",
            LayoutIssue::Suspect => "extents_suspect",
        }
    }
}

impl fmt::Display for LayoutIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutIssue::BadExtentItem { file_offset } => {
                write!(f, "extent en {file_offset} no interpretable")
            }
            LayoutIssue::Overlap { file_offset } => {
                write!(f, "extent en {file_offset} solapado con el anterior")
            }
            LayoutIssue::TooManyExtents => write!(f, "demasiados extents"),
            LayoutIssue::Incomplete => write!(f, "lista de extents incompleta (nodos dañados)"),
            LayoutIssue::Suspect => write!(f, "extents de nodos sospechosos"),
        }
    }
}

/// Disposición de un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLayout {
    pub id: InodeId,
    pub size: u64,
    pub kind: FileType,
    pub nodatasum: bool,
    /// Fiabilidad del nodo del inodo (tamaño, `nodatasum`).
    pub inode_trust: Trust,
    pub extents: Vec<Extent>,
    pub issues: Vec<LayoutIssue>,
    /// Los tramos sin extent se leen como huecos (ceros), como hace Linux, solo si la lista de
    /// extents está completa; si no, quedan sin mapa.
    pub implicit_holes: bool,
    /// Lista completa (sin nodos dañados ni elementos no interpretables en el rango del inodo).
    pub complete: bool,
    /// Vista de una generación anterior.
    pub older_generation: bool,
    pub outcome: WalkOutcome,
}

/// Tramo `[offset, offset + length)` del fichero con su estado; `lbas` = primer LBA ilegible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileRange {
    pub offset: u64,
    pub length: u64,
    pub state: RangeState,
    pub lba: Option<u64>,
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
        if let Some(l) = self.lba {
            write!(f, " (LBA {l})")?;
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

    fn mark(&mut self, at: u64, len: u64, state: RangeState, lba: Option<u64>) {
        if len == 0 {
            return;
        }
        if let Some(last) = self.ranges.last_mut() {
            if last.state == state
                && last.offset + last.length == at
                && (lba.is_none() || last.lba.is_some())
            {
                last.length += len;
                return;
            }
        }
        self.ranges.push(FileRange {
            offset: at,
            length: len,
            state,
            lba,
        });
    }

    fn bytes(&mut self, b: &[u8], state: RangeState) {
        let at = self.pos();
        self.data.extend_from_slice(b);
        self.mark(at, b.len() as u64, state, None);
    }

    /// Ceros de un hueco o reservado: solo son fiables si lo son los metadatos que lo dicen.
    fn zeros(&mut self, n: u64, suspect: bool) {
        let at = self.pos();
        self.data.resize(self.data.len() + n as usize, 0);
        let state = if suspect {
            RangeState::Suspect
        } else {
            RangeState::Sparse
        };
        self.mark(at, n, state, None);
    }

    fn pattern(&mut self, n: u64, state: RangeState, lba: Option<u64>) {
        let at = self.pos();
        for i in 0..n {
            self.data.push(self.fill[((at + i) % 4) as usize]);
        }
        self.mark(at, n, state, lba);
    }
}

/// Último extent comprimido descomprimido (para no repetirlo en lecturas contiguas).
type Decoded = (usize, Result<Vec<u8>, RangeState>, RangeState);

impl BtrfsVolume {
    /// Disposición del fichero `id` (inodo y extents).
    pub fn layout(&self, id: InodeId) -> Result<FileLayout, BtrfsError> {
        let (inode, mut outcome) = self.inode(id);
        let inode = inode.ok_or(BtrfsError::InodeUnavailable {
            tree: id.tree,
            ino: id.ino,
        })?;
        let t = self
            .fs_tree(id.tree)
            .ok_or(BtrfsError::SubvolumeNotFound(id.tree))?;
        let mut extents: Vec<Extent> = Vec::new();
        let mut issues = Vec::new();
        let mut too_many = false;
        let mut bad_item = false;
        let sector = u64::from(self.r.sectorsize);
        let o = self.r.walk(
            &t,
            Key::new(id.ino, key_type::EXTENT_DATA, 0),
            Key::new(id.ino, key_type::EXTENT_DATA, u64::MAX),
            &mut |k, d, trust| {
                if extents.len() >= MAX_EXTENTS {
                    too_many = true;
                    return false;
                }
                let parsed = FileExtent::parse(d).ok().and_then(|item| {
                    let len = match &item.body {
                        // Lo declarado que falte en el elemento es un daño, no un hueco (un
                        // extent en línea no pasa de un sector).
                        ExtentBody::Inline(raw) if item.compression == Compression::None => {
                            (raw.len() as u64).max(item.ram_bytes.min(sector))
                        }
                        ExtentBody::Inline(_) => item.ram_bytes,
                        ExtentBody::Regular { num_bytes, .. }
                        | ExtentBody::Prealloc { num_bytes, .. } => *num_bytes,
                    };
                    (len > 0 && k.offset.checked_add(len).is_some()).then_some((item, len))
                });
                match parsed {
                    Some((item, len)) => extents.push(Extent {
                        file_offset: k.offset,
                        len,
                        item,
                        trust,
                    }),
                    None => {
                        bad_item = true;
                        issues.push(LayoutIssue::BadExtentItem {
                            file_offset: k.offset,
                        });
                    }
                }
                true
            },
        );
        // Un elemento no interpretable deja un tramo desconocido: no puede leerse como hueco.
        let complete = o.complete && !too_many && !bad_item;
        outcome.merge(o);
        if too_many {
            issues.push(LayoutIssue::TooManyExtents);
        }
        if !complete {
            issues.push(LayoutIssue::Incomplete);
        }
        if outcome.suspect || inode.trust == Trust::Suspect {
            issues.push(LayoutIssue::Suspect);
        }
        // Solapes: el posterior se recorta por delante.
        let mut clean: Vec<Extent> = Vec::with_capacity(extents.len());
        for mut e in extents {
            if let Some(prev) = clean.last() {
                let pe = prev.end();
                if e.file_offset < pe {
                    issues.push(LayoutIssue::Overlap {
                        file_offset: e.file_offset,
                    });
                    let cut = pe - e.file_offset;
                    if cut >= e.len {
                        continue;
                    }
                    // Se desplaza el comienzo dentro del extent.
                    match &mut e.item.body {
                        ExtentBody::Regular { offset, .. }
                        | ExtentBody::Prealloc { offset, .. } => {
                            *offset = offset.saturating_add(cut);
                            e.file_offset = pe;
                            e.len -= cut;
                        }
                        ExtentBody::Inline(_) => continue,
                    }
                }
            }
            clean.push(e);
        }
        Ok(FileLayout {
            id,
            size: inode.item.size,
            kind: inode.item.file_type(),
            nodatasum: inode.item.flags & inode_flags::NODATASUM != 0,
            inode_trust: inode.trust,
            extents: clean,
            issues,
            implicit_holes: complete,
            complete,
            older_generation: self.info().is_older_generation(),
            outcome,
        })
    }

    /// Checksums de los sectores `[start, start + n × sectorsize)` (solo de nodos comprobados).
    fn data_csums(&self, start: u64, n: usize) -> Vec<Option<[u8; 32]>> {
        let mut out = vec![None; n];
        let Some(t) = self.csum_tree else {
            return out;
        };
        let cs = self.r.csum.size();
        let ss = u64::from(self.r.sectorsize);
        if cs == 0 || n == 0 {
            return out;
        }
        let span = (u64::from(self.r.nodesize) / cs as u64) * ss;
        let end = start + n as u64 * ss;
        self.r.walk(
            &t,
            Key::new(
                objectid::EXTENT_CSUM,
                key_type::EXTENT_CSUM,
                start.saturating_sub(span),
            ),
            Key::new(objectid::EXTENT_CSUM, key_type::EXTENT_CSUM, end - 1),
            &mut |k, d, trust| {
                if trust != Trust::Verified {
                    return true;
                }
                for (j, c) in d.chunks_exact(cs).enumerate() {
                    let Some(addr) = k.offset.checked_add(j as u64 * ss) else {
                        break;
                    };
                    if addr >= end {
                        break;
                    }
                    if addr >= start && (addr - start).is_multiple_of(ss) {
                        let mut v = [0u8; 32];
                        v[..cs].copy_from_slice(c);
                        out[((addr - start) / ss) as usize] = Some(v);
                    }
                }
                true
            },
        );
        out
    }

    /// Lee `[logical, logical + len)` de datos (alineado por dentro a sectores) con el estado de
    /// cada sector: bytes y tramos `(desde, hasta, estado, lba)` relativos a `logical`.
    fn read_logical(
        &self,
        logical: u64,
        len: u64,
        use_csums: bool,
    ) -> (Vec<u8>, Vec<(u64, u64, SectorStatus)>) {
        let ss = u64::from(self.r.sectorsize);
        let a = logical - logical % ss;
        let Some(e) = logical
            .checked_add(len)
            .and_then(|end| end.checked_next_multiple_of(ss))
        else {
            // Se sale del espacio de direcciones: ningún chunk puede cubrirlo.
            return (
                vec![0; len as usize],
                vec![(0, len, SectorStatus::Unmapped)],
            );
        };
        let n = ((e - a) / ss) as usize;
        let csums = if use_csums {
            self.data_csums(a, n)
        } else {
            vec![None; n]
        };
        let (data, st) = self.r.read_data(a, &csums);
        let skip = (logical - a) as usize;
        let out = data[skip..skip + len as usize].to_vec();
        let mut ranges: Vec<(u64, u64, SectorStatus)> = Vec::new();
        for (i, s) in st.into_iter().enumerate() {
            let lo = (a + i as u64 * ss).max(logical) - logical;
            let hi = (a + (i as u64 + 1) * ss).min(logical + len) - logical;
            if let Some(last) = ranges.last_mut() {
                if last.2 == s && last.1 == lo {
                    last.1 = hi;
                    continue;
                }
            }
            ranges.push((lo, hi, s));
        }
        (out, ranges)
    }

    fn sector_state(
        &self,
        s: SectorStatus,
        l: &FileLayout,
        trust: Trust,
    ) -> (RangeState, Option<u64>) {
        let st = match s {
            SectorStatus::Verified => RangeState::Verified,
            SectorStatus::NoCsum if l.older_generation => RangeState::PossiblyOverwritten,
            // Solo un fichero NODATASUM puede no tener checksum; en los demás falta (nodo de
            // checksums dañado o sospechoso, elemento ausente, árbol no legible).
            SectorStatus::NoCsum if !l.nodatasum => RangeState::Unverified,
            SectorStatus::NoCsum if l.inode_trust == Trust::Suspect => RangeState::Suspect,
            SectorStatus::NoCsum => RangeState::Data,
            SectorStatus::Mismatch => RangeState::ChecksumMismatch,
            SectorStatus::Unreadable(lba) => return (RangeState::Unreadable, Some(lba)),
            SectorStatus::Unmapped => RangeState::Unmapped,
            SectorStatus::OutsideSource => RangeState::OutsideSource,
        };
        if trust == Trust::Suspect && st.is_trustworthy() {
            return (RangeState::Suspect, None);
        }
        (st, None)
    }

    /// Descomprime el extent comprimido `e` entero: bytes o el estado que lo impide, y el estado
    /// de los bytes resultantes.
    fn decode_compressed(
        &self,
        l: &FileLayout,
        e: &Extent,
    ) -> (Result<Vec<u8>, RangeState>, RangeState) {
        let (raw, trust_state) = match &e.item.body {
            ExtentBody::Inline(raw) => (
                raw.clone(),
                if e.trust == Trust::Verified {
                    RangeState::Verified
                } else {
                    RangeState::Suspect
                },
            ),
            ExtentBody::Regular {
                disk_bytenr,
                disk_num_bytes,
                ..
            } => {
                if *disk_num_bytes == 0 || *disk_num_bytes > MAX_COMPRESSED {
                    return (Err(RangeState::Damaged), RangeState::Damaged);
                }
                let (bytes, ranges) = self.read_logical(*disk_bytenr, *disk_num_bytes, true);
                let mut worst = RangeState::Verified;
                for (_, _, s) in ranges {
                    let (st, _) = self.sector_state(s, l, e.trust);
                    if st.is_filled() {
                        return (Err(st), st);
                    }
                    if st > worst {
                        worst = st;
                    }
                }
                (bytes, worst)
            }
            ExtentBody::Prealloc { .. } => return (Ok(Vec::new()), RangeState::Sparse),
        };
        if e.item.encryption != 0 || e.item.other_encoding != 0 {
            return (Err(RangeState::Unsupported), RangeState::Unsupported);
        }
        match decompress(e.item.compression, &raw, e.item.ram_bytes) {
            Ok(v) => (Ok(v), trust_state),
            Err(DecompressError::Unsupported) => {
                (Err(RangeState::Unsupported), RangeState::Unsupported)
            }
            Err(_) => (Err(RangeState::Damaged), RangeState::Damaged),
        }
    }

    /// Lee `len` bytes desde `offset` del fichero (recortado al tamaño).
    pub fn read(
        &self,
        l: &FileLayout,
        offset: u64,
        len: usize,
        fill: [u8; 4],
    ) -> Result<Chunk, BtrfsError> {
        let mut last = None;
        self.read_with(l, offset, len, fill, &mut last)
    }

    fn read_with(
        &self,
        l: &FileLayout,
        offset: u64,
        len: usize,
        fill: [u8; 4],
        last: &mut Option<Decoded>,
    ) -> Result<Chunk, BtrfsError> {
        if len > MAX_READ {
            return Err(BtrfsError::ReadTooLarge { len, max: MAX_READ });
        }
        let end = offset.saturating_add(len as u64).min(l.size);
        let mut b = Builder {
            offset,
            data: Vec::with_capacity(end.saturating_sub(offset) as usize),
            ranges: Vec::new(),
            fill,
        };
        while b.pos() < end {
            let pos = b.pos();
            let i = l.extents.partition_point(|e| e.file_offset <= pos);
            let cur = i.checked_sub(1).filter(|&k| l.extents[k].end() > pos);
            let Some(k) = cur else {
                let next = l.extents.get(i).map_or(end, |e| e.file_offset).min(end);
                let n = next - pos;
                if l.implicit_holes {
                    b.zeros(n, l.outcome.suspect);
                } else {
                    b.pattern(n, RangeState::Unmapped, None);
                }
                continue;
            };
            let e = &l.extents[k];
            let n = e.end().min(end) - pos;
            let rel = pos - e.file_offset;
            let compressed = e.item.compression != Compression::None
                || e.item.encryption != 0
                || e.item.other_encoding != 0;
            match &e.item.body {
                ExtentBody::Prealloc { .. } | ExtentBody::Regular { disk_bytenr: 0, .. } => {
                    b.zeros(n, e.trust == Trust::Suspect)
                }
                ExtentBody::Inline(raw) if !compressed => {
                    let st = if e.trust == Trust::Verified {
                        RangeState::Verified
                    } else {
                        RangeState::Suspect
                    };
                    let a = rel as usize;
                    let take = (n as usize).min(raw.len().saturating_sub(a));
                    b.bytes(&raw[a..a + take], st);
                    if (take as u64) < n {
                        b.pattern(n - take as u64, RangeState::Damaged, None);
                    }
                }
                ExtentBody::Regular {
                    disk_bytenr,
                    offset: eo,
                    ..
                } if !compressed => {
                    let Some(logical) = disk_bytenr
                        .checked_add(*eo)
                        .and_then(|x| x.checked_add(rel))
                    else {
                        b.pattern(n, RangeState::Unmapped, None);
                        continue;
                    };
                    let (bytes, ranges) = self.read_logical(logical, n, !l.nodatasum);
                    for (lo, hi, s) in ranges {
                        let (st, lba) = self.sector_state(s, l, e.trust);
                        if st.is_filled() {
                            b.pattern(hi - lo, st, lba);
                        } else {
                            b.bytes(&bytes[lo as usize..hi as usize], st);
                        }
                    }
                }
                _ => {
                    // Comprimido (en línea o en disco): se descomprime el extent entero.
                    if last.as_ref().is_none_or(|(idx, _, _)| *idx != k) {
                        let (r, st) = self.decode_compressed(l, e);
                        *last = Some((k, r, st));
                    }
                    let (_, r, st) = last.as_ref().ok_or(BtrfsError::Internal("extent"))?;
                    let skip = match &e.item.body {
                        ExtentBody::Regular { offset: eo, .. } => *eo,
                        _ => 0,
                    };
                    match r {
                        Ok(v) => {
                            let a = skip.saturating_add(rel);
                            let avail = (v.len() as u64).saturating_sub(a).min(n);
                            if avail > 0 {
                                b.bytes(&v[a as usize..(a + avail) as usize], *st);
                            }
                            if avail < n {
                                b.pattern(n - avail, RangeState::Damaged, None);
                            }
                        }
                        Err(s) => b.pattern(n, *s, None),
                    }
                }
            }
        }
        Ok(Chunk {
            offset,
            data: b.data,
            ranges: b.ranges,
        })
    }

    /// Copia el fichero a `w` por trozos de [`COPY_CHUNK`] bytes.
    pub fn copy(
        &self,
        l: &FileLayout,
        policy: CopyPolicy,
        w: &mut dyn std::io::Write,
    ) -> Result<CopyReport, CopyError> {
        let mut report = CopyReport::default();
        let mut last = None;
        let mut off = 0u64;
        while off < l.size {
            let n = (l.size - off).min(COPY_CHUNK as u64) as usize;
            let mut chunk = self.read_with(l, off, n, policy.fill, &mut last)?;
            for r in &chunk.ranges {
                let hide = match r.state {
                    RangeState::PossiblyOverwritten => !policy.include_reallocated_bytes,
                    RangeState::ChecksumMismatch => !policy.include_mismatched_bytes,
                    _ => false,
                };
                if hide {
                    let a = (r.offset - off) as usize;
                    for i in 0..r.length as usize {
                        chunk.data[a + i] = policy.fill[((r.offset + i as u64) % 4) as usize];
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

    /// Destino de un enlace simbólico (su contenido).
    pub fn symlink_target(&self, id: InodeId) -> Result<(Vec<u8>, bool), BtrfsError> {
        let l = self.layout(id)?;
        let n = (l.size as usize).min(4096);
        let c = self.read(&l, 0, n, DEFAULT_FILL)?;
        let ok = c.all_trustworthy() && l.issues.is_empty() && l.size <= 4096;
        Ok((c.data, ok))
    }
}

/// Informe de una copia.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyReport {
    pub bytes: u64,
    /// Bytes por estado (en el orden de [`RangeState::ALL`]).
    pub by_state: [u64; RangeState::ALL.len()],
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
        self.bytes
            - self.count(RangeState::Verified)
            - self.count(RangeState::Data)
            - self.count(RangeState::Sparse)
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

/// Qué se escribe en los tramos con bytes del disco no garantizados.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyPolicy {
    pub fill: [u8; 4],
    /// Bytes del disco en los tramos `possibly_overwritten` (por defecto, el patrón).
    pub include_reallocated_bytes: bool,
    /// Bytes del disco en los tramos `checksum_mismatch` (por defecto, el patrón).
    pub include_mismatched_bytes: bool,
}

impl Default for CopyPolicy {
    fn default() -> Self {
        CopyPolicy {
            fill: DEFAULT_FILL,
            include_reallocated_bytes: false,
            include_mismatched_bytes: false,
        }
    }
}

/// Error de una copia: del volumen o de la escritura.
#[derive(Debug)]
pub enum CopyError {
    Btrfs(BtrfsError),
    Write(std::io::Error),
}

impl From<BtrfsError> for CopyError {
    fn from(e: BtrfsError) -> Self {
        CopyError::Btrfs(e)
    }
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CopyError::Btrfs(e) => e.fmt(f),
            CopyError::Write(e) => write!(f, "escritura: {e}"),
        }
    }
}
