//! FAT (§4.1) y bitmap de asignación (§7.1.5) leídos por páginas con el mapa de validez.
//!
//! Las dos tablas pueden ser grandes (la FAT de un volumen de 2^32 clústeres ocupa 16 GiB), así que
//! se leen por páginas de [`PAGE_BYTES`] y se guardan como mucho [`DEFAULT_CACHE_PAGES`] páginas
//! (memoria acotada: unos 4 MiB por tabla). Un valor que toca un sector no fiable o que queda fuera
//! del origen nunca se interpreta: es [`FatEntry::Unreadable`] o [`Alloc::Unknown`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mr_io::{BlockDevice, IoError};

use crate::read::{read_span, source_bytes};

/// Bytes por página de tabla.
pub const PAGE_BYTES: usize = 64 * 1024;
/// Páginas en memoria por tabla.
pub const DEFAULT_CACHE_PAGES: usize = 64;

/// Página leída: bytes y tramos `[desde, hasta)` no fiables (ilegibles o fuera del origen).
struct Page {
    data: Vec<u8>,
    untrusted: Vec<(usize, usize)>,
}

impl Page {
    fn trusted(&self, from: usize, to: usize) -> bool {
        to <= self.data.len() && !self.untrusted.iter().any(|&(a, b)| a < to && from < b)
    }
}

/// Tramo de una tabla: `len` bytes que empiezan en el byte `at` de la tabla y en el byte `abs` del
/// origen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Segment {
    pub at: u64,
    pub abs: u64,
    pub len: u64,
}

/// Tabla de `len` bytes repartida en tramos del origen, leída por páginas. Los bytes que ningún
/// tramo describe no son fiables.
pub(crate) struct PagedTable {
    dev: Arc<dyn BlockDevice>,
    segments: Vec<Segment>,
    len: u64,
    retries: u32,
    cache: Mutex<HashMap<u64, Arc<Page>>>,
    max_pages: usize,
}

impl PagedTable {
    pub fn new(dev: Arc<dyn BlockDevice>, segments: Vec<Segment>, len: u64, retries: u32) -> Self {
        PagedTable {
            dev,
            segments,
            len,
            retries,
            cache: Mutex::new(HashMap::new()),
            max_pages: DEFAULT_CACHE_PAGES,
        }
    }

    /// Tabla contigua de `len` bytes desde el byte `base` del origen.
    pub fn contiguous(dev: Arc<dyn BlockDevice>, base: u64, len: u64, retries: u32) -> Self {
        let seg = Segment {
            at: 0,
            abs: base,
            len,
        };
        Self::new(dev, vec![seg], len, retries)
    }

    fn page(&self, index: u64) -> Result<Arc<Page>, IoError> {
        if let Some(p) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&index)
        {
            return Ok(Arc::clone(p));
        }
        let start = index * PAGE_BYTES as u64;
        let len = (self.len - start).min(PAGE_BYTES as u64) as usize;
        let end = start + len as u64;
        let mut data = vec![0u8; len];
        // Todo empieza como no fiable y cada tramo leído lo va cubriendo.
        let mut covered: Vec<(usize, usize)> = Vec::new();
        let mut untrusted = Vec::new();
        let src = source_bytes(&*self.dev);
        for seg in &self.segments {
            let a = seg.at.max(start);
            let b = (seg.at + seg.len).min(end);
            if a >= b {
                continue;
            }
            let abs = seg.abs + (a - seg.at);
            let avail = src.saturating_sub(abs).min(b - a);
            let pa = (a - start) as usize;
            if avail > 0 {
                let s = read_span(&*self.dev, abs, avail as usize, self.retries)?;
                data[pa..pa + avail as usize].copy_from_slice(&s.data);
                untrusted.extend(s.untrusted.iter().map(|&(_, x, y)| (pa + x, pa + y)));
                covered.push((pa, pa + avail as usize));
            }
        }
        covered.sort_unstable();
        let mut pos = 0usize;
        for (a, b) in covered {
            if a > pos {
                untrusted.push((pos, a));
            }
            pos = pos.max(b);
        }
        if pos < len {
            untrusted.push((pos, len));
        }
        let page = Arc::new(Page { data, untrusted });
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= self.max_pages {
            cache.clear();
        }
        cache.insert(index, Arc::clone(&page));
        Ok(page)
    }

    /// `n` bytes (que no cruzan una página) desde `offset`; `None` si no son fiables o se salen
    /// de la tabla.
    fn bytes<const N: usize>(&self, offset: u64) -> Result<Option<[u8; N]>, IoError> {
        if offset.checked_add(N as u64).is_none_or(|e| e > self.len) {
            return Ok(None);
        }
        let index = offset / PAGE_BYTES as u64;
        let at = (offset % PAGE_BYTES as u64) as usize;
        let p = self.page(index)?;
        if !p.trusted(at, at + N) {
            return Ok(None);
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&p.data[at..at + N]);
        Ok(Some(out))
    }
}

/// Valor de una entrada de la FAT (§4.1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatEntry {
    /// Siguiente clúster de la cadena (2 ..= `ClusterCount` + 1).
    Next(u32),
    /// `FFFFFFFFh`: fin de cadena.
    EndOfChain,
    /// `FFFFFFF7h`: clúster defectuoso.
    Bad,
    /// 0: sin valor (en exFAT la asignación está en el bitmap; una FAT a 0 dentro de una cadena
    /// la rompe).
    Zero,
    /// Cualquier otro valor (1, fuera del montículo o reservado).
    Invalid(u32),
    /// Sector ilegible o fuera del origen: el valor no se conoce.
    Unreadable,
}

/// FAT activa del volumen.
pub(crate) struct Fat {
    table: PagedTable,
    cluster_count: u32,
}

impl Fat {
    pub fn new(table: PagedTable, cluster_count: u32) -> Self {
        Fat {
            table,
            cluster_count,
        }
    }

    /// Entrada del clúster `c`.
    pub fn entry(&self, c: u32) -> Result<FatEntry, IoError> {
        let Some(b) = self.table.bytes::<4>(u64::from(c) * 4)? else {
            return Ok(FatEntry::Unreadable);
        };
        let v = u32::from_le_bytes(b);
        Ok(match v {
            0xFFFF_FFFF => FatEntry::EndOfChain,
            0xFFFF_FFF7 => FatEntry::Bad,
            0 => FatEntry::Zero,
            v if v >= 2 && u64::from(v) <= u64::from(self.cluster_count) + 1 => FatEntry::Next(v),
            v => FatEntry::Invalid(v),
        })
    }
}

/// Estado de asignación de un clúster según el bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Alloc {
    Allocated,
    Free,
    /// Bit ilegible, fuera del bitmap o bitmap inutilizable.
    Unknown,
}

impl Alloc {
    pub fn code(self) -> &'static str {
        match self {
            Alloc::Allocated => "allocated",
            Alloc::Free => "free",
            Alloc::Unknown => "unknown",
        }
    }
}

/// Bitmap de asignación (bit `c - 2` = clúster `c`).
pub(crate) struct Bitmap {
    table: Option<PagedTable>,
    cluster_count: u32,
}

impl Bitmap {
    pub fn new(table: Option<PagedTable>, cluster_count: u32) -> Self {
        Bitmap {
            table,
            cluster_count,
        }
    }

    pub fn is_known(&self) -> bool {
        self.table.is_some()
    }

    pub fn state(&self, c: u32) -> Result<Alloc, IoError> {
        let Some(t) = &self.table else {
            return Ok(Alloc::Unknown);
        };
        if c < 2 || u64::from(c) > u64::from(self.cluster_count) + 1 {
            return Ok(Alloc::Unknown);
        }
        let bit = u64::from(c - 2);
        Ok(match t.bytes::<1>(bit / 8)? {
            None => Alloc::Unknown,
            Some([b]) if b & (1 << (bit % 8)) != 0 => Alloc::Allocated,
            Some(_) => Alloc::Free,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_io::{FaultyDevice, MemDevice};

    #[test]
    fn fat_entries_are_classified_and_unreadable_is_never_a_value() {
        let mut data = vec![0u8; 4096];
        let vals: [u32; 7] = [0xFFFF_FFF8, 0xFFFF_FFFF, 3, 0xFFFF_FFFF, 0, 0xFFFF_FFF7, 1];
        for (i, v) in vals.iter().enumerate() {
            data[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        data[512..516].copy_from_slice(&5u32.to_le_bytes());
        let dev = FaultyDevice::new(MemDevice::new(data, 512).unwrap()).with_bad([1]);
        let fat = Fat::new(PagedTable::contiguous(Arc::new(dev), 0, 4096, 0), 100);
        assert_eq!(fat.entry(2).unwrap(), FatEntry::Next(3));
        assert_eq!(fat.entry(3).unwrap(), FatEntry::EndOfChain);
        assert_eq!(fat.entry(4).unwrap(), FatEntry::Zero);
        assert_eq!(fat.entry(5).unwrap(), FatEntry::Bad);
        assert_eq!(fat.entry(6).unwrap(), FatEntry::Invalid(1));
        assert_eq!(fat.entry(0).unwrap(), FatEntry::Invalid(0xFFFF_FFF8));
        // Entrada 128 en el sector 1, ilegible.
        assert_eq!(fat.entry(128).unwrap(), FatEntry::Unreadable);
        // Fuera de la tabla.
        assert_eq!(fat.entry(5000).unwrap(), FatEntry::Unreadable);
    }

    #[test]
    fn table_beyond_the_source_is_unknown() {
        let mut data = vec![0u8; 1024];
        data[0] = 0b0000_0101;
        let dev = Arc::new(MemDevice::new(data, 512).unwrap());
        // Bitmap de 2048 bytes que empieza en 0: la mitad cae fuera del origen.
        let bm = Bitmap::new(Some(PagedTable::contiguous(dev, 0, 2048, 0)), 16000);
        assert_eq!(bm.state(2).unwrap(), Alloc::Allocated);
        assert_eq!(bm.state(3).unwrap(), Alloc::Free);
        assert_eq!(bm.state(4).unwrap(), Alloc::Allocated);
        assert_eq!(bm.state(2 + 1024 * 8).unwrap(), Alloc::Unknown);
        assert_eq!(bm.state(1).unwrap(), Alloc::Unknown);
        assert_eq!(bm.state(16002).unwrap(), Alloc::Unknown);
        // Bitmap en dos tramos con un hueco entre ellos: el hueco no es fiable.
        let mut data = vec![0u8; 2048];
        data[0] = 0xFF;
        data[1024] = 0x01;
        let dev = Arc::new(MemDevice::new(data, 512).unwrap());
        let segs = vec![
            Segment {
                at: 0,
                abs: 0,
                len: 4,
            },
            Segment {
                at: 8,
                abs: 1024,
                len: 4,
            },
        ];
        let bm = Bitmap::new(Some(PagedTable::new(dev, segs, 12, 0)), 90);
        assert_eq!(bm.state(9).unwrap(), Alloc::Allocated);
        assert_eq!(bm.state(2 + 4 * 8).unwrap(), Alloc::Unknown);
        assert_eq!(bm.state(2 + 8 * 8).unwrap(), Alloc::Allocated);
        assert_eq!(bm.state(3 + 8 * 8).unwrap(), Alloc::Free);
        let none = Bitmap::new(None, 10);
        assert_eq!(none.state(2).unwrap(), Alloc::Unknown);
        assert!(!none.is_known());
    }
}
