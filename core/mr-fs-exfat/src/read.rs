//! Lectura de tramos de bytes del volumen con el mapa de validez (ADR-019).
//!
//! Las estructuras exFAT se direccionan en bytes (sectores del volumen de 2^n bytes, clústeres,
//! entradas de 32 bytes) y el origen en sectores del dispositivo. Toda lectura pasa por
//! `mr_part::sector::read_trusted`: un sector ilegible o saltado nunca se entrega como dato; aquí se
//! traduce a los bytes del tramo que cubre y a su LBA.
//!
//! Copia local del ayudante equivalente de `mr-fs-ntfs` (sin abstracción compartida entre sistemas
//! de archivos por ahora; ver ADR-035, «Refactorización pendiente»).

use mr_io::{BlockDevice, IoError};
use mr_part::sector::{read_trusted, MAX_TRUSTED_SECTORS};

/// Tramo leído: bytes y sectores no fiables que lo tocan.
#[derive(Debug, Clone)]
pub(crate) struct Span {
    pub data: Vec<u8>,
    /// `(lba, desde, hasta)`: sector no fiable y los bytes del tramo que cubre.
    pub untrusted: Vec<(u64, usize, usize)>,
}

/// Bytes completos del origen.
pub(crate) fn source_bytes(dev: &(impl BlockDevice + ?Sized)) -> u64 {
    dev.sector_count() * u64::from(dev.sector_size())
}

/// Lee `len` bytes desde el byte `offset` del origen. Error si el tramo se sale del origen.
pub(crate) fn read_span(
    dev: &(impl BlockDevice + ?Sized),
    offset: u64,
    len: usize,
    retries: u32,
) -> Result<Span, IoError> {
    let size = source_bytes(dev);
    let end = offset
        .checked_add(len as u64)
        .filter(|&e| e <= size && len > 0)
        .ok_or(IoError::OutOfBounds { offset, len, size })?;
    let ss = u64::from(dev.sector_size());
    let first = offset / ss;
    let last = (end - 1) / ss;
    let mut data = Vec::with_capacity(len);
    let mut untrusted = Vec::new();
    let mut lba = first;
    while lba <= last {
        let count = (last - lba + 1).min(MAX_TRUSTED_SECTORS);
        let t = read_trusted(dev, lba, count, retries)?;
        for l in lba..lba + count {
            let s_start = l * ss;
            let from = s_start.max(offset);
            let to = (s_start + ss).min(end);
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
    Ok(Span { data, untrusted })
}

pub(crate) fn le16(s: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([s[o], s[o + 1]])
}

pub(crate) fn le32(s: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([s[o], s[o + 1], s[o + 2], s[o + 3]])
}

pub(crate) fn le64(s: &[u8], o: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&s[o..o + 8]);
    u64::from_le_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_io::{FaultyDevice, MemDevice};

    #[test]
    fn spans_report_untrusted_bytes_and_never_return_fill() {
        let data: Vec<u8> = (0..8 * 512u64).map(|i| (i / 512) as u8 + 1).collect();
        let dev = FaultyDevice::new(MemDevice::new(data.clone(), 512).unwrap()).with_bad([2]);
        let s = read_span(&dev, 100, 300, 0).unwrap();
        assert_eq!(s.data, &data[100..400]);
        assert!(s.untrusted.is_empty());
        let s = read_span(&dev, 512 + 256, 1024, 0).unwrap();
        assert_eq!(s.untrusted, vec![(2, 256, 768)]);
        assert!(s.data[256..768].iter().all(|&b| b == 0));
        assert!(read_span(&dev, 8 * 512 - 10, 11, 0).is_err());
        assert!(read_span(&dev, u64::MAX, 1, 0).is_err());
        assert!(read_span(&dev, 0, 0, 0).is_err());
    }
}
