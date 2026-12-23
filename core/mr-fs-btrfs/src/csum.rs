//! Checksums de Btrfs: el tipo lo da el superbloque (`csum_type`) y se aplica al superbloque
//! (bytes 0x20..0x1000), a cada nodo (bytes 0x20..nodesize) y a cada sector de datos (árbol de
//! checksums). El valor se guarda al principio de un campo de 32 bytes, en little-endian.
//!
//! - CRC-32C (tipo 0): el de `mr_image::crc32c` (RFC 3720, valor inicial y complemento final).
//! - xxHash64 (tipo 1, semilla 0): implementación propia a partir de la especificación pública
//!   del algoritmo (`xxhash_spec.md`, licencia BSD).
//! - SHA-256 (tipo 2): crate `sha2` del espacio de trabajo.
//! - BLAKE2b-256 (tipo 3): **pendiente**; los nodos no se pueden comprobar (ver ADR-039).

use sha2::{Digest, Sha256};

/// Tipo de checksum del volumen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CsumType {
    Crc32c,
    XxHash64,
    Sha256,
    Blake2b,
    Unknown(u16),
}

impl CsumType {
    pub fn from_raw(v: u16) -> Self {
        match v {
            0 => CsumType::Crc32c,
            1 => CsumType::XxHash64,
            2 => CsumType::Sha256,
            3 => CsumType::Blake2b,
            n => CsumType::Unknown(n),
        }
    }

    /// Bytes del valor (0 si el tipo es desconocido).
    pub fn size(self) -> usize {
        match self {
            CsumType::Crc32c => 4,
            CsumType::XxHash64 => 8,
            CsumType::Sha256 | CsumType::Blake2b => 32,
            CsumType::Unknown(_) => 0,
        }
    }

    /// `true` si este lector sabe calcularlo.
    pub fn supported(self) -> bool {
        matches!(
            self,
            CsumType::Crc32c | CsumType::XxHash64 | CsumType::Sha256
        )
    }

    pub fn code(self) -> &'static str {
        match self {
            CsumType::Crc32c => "crc32c",
            CsumType::XxHash64 => "xxhash64",
            CsumType::Sha256 => "sha256",
            CsumType::Blake2b => "blake2b",
            CsumType::Unknown(_) => "unknown",
        }
    }
}

/// Calcula el checksum de `data` (relleno con ceros hasta 32 bytes) o `None` si el tipo no está
/// soportado.
pub fn compute(t: CsumType, data: &[u8]) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    match t {
        CsumType::Crc32c => out[..4].copy_from_slice(&mr_image::crc32c::crc32c(data).to_le_bytes()),
        CsumType::XxHash64 => out[..8].copy_from_slice(&xxhash64(data, 0).to_le_bytes()),
        CsumType::Sha256 => out.copy_from_slice(&Sha256::digest(data)),
        CsumType::Blake2b | CsumType::Unknown(_) => return None,
    }
    Some(out)
}

/// `Some(true)` si `stored` (al menos `t.size()` bytes) es el checksum de `data`; `None` si el
/// tipo no está soportado o `stored` es corto.
pub fn verify(t: CsumType, data: &[u8], stored: &[u8]) -> Option<bool> {
    let n = t.size();
    if stored.len() < n {
        return None;
    }
    compute(t, data).map(|c| c[..n] == stored[..n])
}

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

fn round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(P2))
        .rotate_left(31)
        .wrapping_mul(P1)
}

fn merge(acc: u64, v: u64) -> u64 {
    (acc ^ round(0, v)).wrapping_mul(P1).wrapping_add(P4)
}

fn le64(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    u64::from_le_bytes(a)
}

/// xxHash64 de `data` con `seed`.
pub fn xxhash64(data: &[u8], seed: u64) -> u64 {
    let len = data.len() as u64;
    let mut rest = data;
    let mut acc = if data.len() >= 32 {
        let mut v = [
            seed.wrapping_add(P1).wrapping_add(P2),
            seed.wrapping_add(P2),
            seed,
            seed.wrapping_sub(P1),
        ];
        while rest.len() >= 32 {
            for (i, lane) in v.iter_mut().enumerate() {
                *lane = round(*lane, le64(&rest[i * 8..]));
            }
            rest = &rest[32..];
        }
        let mut acc = v[0]
            .rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        for lane in v {
            acc = merge(acc, lane);
        }
        acc
    } else {
        seed.wrapping_add(P5)
    };
    acc = acc.wrapping_add(len);
    while rest.len() >= 8 {
        acc ^= round(0, le64(rest));
        acc = acc.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        rest = &rest[8..];
    }
    if rest.len() >= 4 {
        let w = u64::from(u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]));
        acc ^= w.wrapping_mul(P1);
        acc = acc.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        rest = &rest[4..];
    }
    for &b in rest {
        acc ^= u64::from(b).wrapping_mul(P5);
        acc = acc.rotate_left(11).wrapping_mul(P1);
    }
    acc ^= acc >> 33;
    acc = acc.wrapping_mul(P2);
    acc ^= acc >> 29;
    acc = acc.wrapping_mul(P3);
    acc ^ (acc >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_vectors() {
        // Vectores publicados del algoritmo (semilla 0).
        assert_eq!(xxhash64(b"", 0), 0xEF46_DB37_51D8_E999);
        assert_eq!(xxhash64(b"abc", 0), 0x44BC_2CF5_AD77_0999);
        // CRC-32C de RFC 3720 (32 bytes a cero).
        let c = compute(CsumType::Crc32c, &[0u8; 32]).unwrap();
        assert_eq!(&c[..4], &0x8A91_36AAu32.to_le_bytes());
        assert_eq!(&c[4..], &[0u8; 28]);
        let s = compute(CsumType::Sha256, b"abc").unwrap();
        assert_eq!(s[0], 0xBA);
        assert!(compute(CsumType::Blake2b, b"").is_none());
        assert_eq!(verify(CsumType::Crc32c, &[0u8; 32], &c), Some(true));
        assert_eq!(verify(CsumType::Crc32c, &[1u8; 32], &c), Some(false));
        assert_eq!(verify(CsumType::Sha256, b"", &c[..4]), None);
        assert_eq!(CsumType::from_raw(9), CsumType::Unknown(9));
        // Rutas de 32 bytes o más y de restos de 8 y 4 bytes: consistente consigo mismo.
        let long: Vec<u8> = (0..77u8).collect();
        assert_ne!(xxhash64(&long, 0), xxhash64(&long[..76], 0));
        assert_ne!(xxhash64(&long, 0), xxhash64(&long, 1));
    }
}
