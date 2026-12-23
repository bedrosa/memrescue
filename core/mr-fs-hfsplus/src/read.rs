//! Lectura de tramos de bytes del origen con el mapa de validez (ADR-019).
//!
//! Las estructuras HFS+ se direccionan en bytes (cabecera, nodos de los árboles B, bloques de
//! asignación) y el origen en sectores. Toda lectura pasa por `mr_part::sector::read_trusted`: un
//! sector ilegible o saltado nunca se entrega como dato; aquí se traduce a los bytes del tramo que
//! cubre y a su LBA. Los bytes más allá del final del origen (volumen truncado) no se leen y se
//! informan aparte.
//!
//! Copia local del mismo ayudante de `mr-fs-ntfs` y del lector FAT (sin abstracción común por
//! ahora: ver `docs/formatos/hfsplus.md`, «Pendiente»).

use mr_io::{BlockDevice, IoError};
use mr_part::sector::{read_trusted, MAX_TRUSTED_SECTORS};

/// Tramo leído: bytes, sectores no fiables que lo tocan y bytes que quedan fuera del origen.
#[derive(Debug, Clone)]
pub(crate) struct Span {
    pub data: Vec<u8>,
    /// `(lba, desde, hasta)`: sector no fiable y los bytes del tramo que cubre (a cero en `data`).
    pub untrusted: Vec<(u64, usize, usize)>,
    /// Bytes del tramo dentro del origen: `[inside, data.len())` está fuera (a cero en `data`).
    pub inside: usize,
}

impl Span {
    /// `true` si todos los bytes de `[from, to)` son fiables y están dentro del origen.
    pub fn trusted(&self, from: usize, to: usize) -> bool {
        to <= self.inside && !self.untrusted.iter().any(|&(_, a, b)| a < to && from < b)
    }

    /// LBA de los sectores no fiables que tocan `[from, to)`.
    pub fn untrusted_in(&self, from: usize, to: usize) -> Vec<u64> {
        self.untrusted
            .iter()
            .filter(|&&(_, a, b)| a < to && from < b)
            .map(|&(lba, _, _)| lba)
            .collect()
    }
}

/// Lee `len` bytes desde el byte `offset` del origen. Lo que queda más allá del final del origen
/// no es un error: se entrega a cero y `inside` dice dónde empieza. `len` = 0 o desbordamiento →
/// error.
pub(crate) fn read_span(
    dev: &(impl BlockDevice + ?Sized),
    offset: u64,
    len: usize,
    retries: u32,
) -> Result<Span, IoError> {
    let ss = u64::from(dev.sector_size());
    let size = dev.sector_count() * ss;
    let end = offset
        .checked_add(len as u64)
        .filter(|_| len > 0)
        .ok_or(IoError::OutOfBounds { offset, len, size })?;
    let mut data = Vec::new();
    data.try_reserve_exact(len)
        .map_err(|_| IoError::RequestTooLarge {
            requested: len as u128,
            max: usize::MAX,
        })?;
    let mut untrusted = Vec::new();
    let in_end = end.min(size);
    if offset < in_end {
        let first = offset / ss;
        let last = (in_end - 1) / ss;
        let mut lba = first;
        while lba <= last {
            let count = (last - lba + 1).min(MAX_TRUSTED_SECTORS);
            let t = read_trusted(dev, lba, count, retries)?;
            for l in lba..lba + count {
                let s_start = l * ss;
                let from = s_start.max(offset);
                let to = (s_start + ss).min(in_end);
                let a = (from - offset) as usize;
                let b = (to - offset) as usize;
                match t.sector(l) {
                    Some(bytes) => {
                        let lo = (from - s_start) as usize;
                        let hi = (to - s_start) as usize;
                        data.extend_from_slice(&bytes[lo..hi]);
                    }
                    None => {
                        data.resize(data.len() + (b - a), 0);
                        untrusted.push((l, a, b));
                    }
                }
            }
            lba += count;
        }
    }
    let inside = data.len();
    data.resize(len, 0);
    Ok(Span {
        data,
        untrusted,
        inside,
    })
}

/// Lectores big-endian sobre un trozo ya comprobado (todos los formatos de HFS+ son big-endian).
pub(crate) fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

pub(crate) fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn be64(b: &[u8], at: usize) -> u64 {
    (u64::from(be32(b, at)) << 32) | u64::from(be32(b, at + 4))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_io::{FaultyDevice, MemDevice};

    #[test]
    fn spans_report_untrusted_and_outside_bytes() {
        let data: Vec<u8> = (0..8 * 512u64).map(|i| (i / 512) as u8 + 1).collect();
        let dev = FaultyDevice::new(MemDevice::new(data.clone(), 512).unwrap()).with_bad([2]);
        let s = read_span(&dev, 100, 300, 0).unwrap();
        assert_eq!(s.data, &data[100..400]);
        assert!(s.trusted(0, 300));
        let s = read_span(&dev, 1000, 600, 0).unwrap();
        assert_eq!(s.untrusted, vec![(2, 24, 536)]);
        assert!(s.data[24..536].iter().all(|&b| b == 0));
        assert!(!s.trusted(0, 30));
        assert!(s.trusted(0, 24));
        assert_eq!(s.untrusted_in(500, 600), vec![2]);
        let s = read_span(&dev, 8 * 512 - 10, 30, 0).unwrap();
        assert_eq!(s.inside, 10);
        assert!(!s.trusted(5, 11));
        assert_eq!(read_span(&dev, 1 << 40, 4, 0).unwrap().inside, 0);
        assert!(read_span(&dev, u64::MAX, 2, 0).is_err());
        assert!(read_span(&dev, 0, 0, 0).is_err());
        assert_eq!(be16(&[1, 2], 0), 0x0102);
        assert_eq!(be64(&[0, 0, 0, 1, 0, 0, 0, 2], 0), (1 << 32) | 2);
    }
}
