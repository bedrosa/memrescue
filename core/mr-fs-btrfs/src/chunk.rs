//! Chunks: mapeo de direcciones lógicas a físicas.
//!
//! Cada chunk cubre `[logical, logical + length)` y tiene una o varias bandas (`stripes`) en
//! dispositivos. Este lector es de un solo dispositivo: solo usa las bandas del dispositivo abierto
//! (`devid` del superbloque) y solo en los perfiles en los que cada banda es una copia completa
//! (single, DUP, RAID1, RAID1C3, RAID1C4). RAID0/10/5/6 y los chunks cuyas bandas están en otros
//! dispositivos se detectan y se informan; sus direcciones quedan sin mapear.

use std::collections::BTreeMap;
use std::fmt;

use crate::node::{le16, le32, le64, Key, KEY_SIZE};

pub const CHUNK_HEADER: usize = 48;
pub const STRIPE_SIZE: usize = 32;
/// Máximo de bandas por chunk que se aceptan (límite de memoria).
pub const MAX_STRIPES: usize = 256;

pub mod group {
    pub const DATA: u64 = 1;
    pub const SYSTEM: u64 = 2;
    pub const METADATA: u64 = 4;
    pub const RAID0: u64 = 8;
    pub const RAID1: u64 = 16;
    pub const DUP: u64 = 32;
    pub const RAID10: u64 = 64;
    pub const RAID5: u64 = 128;
    pub const RAID6: u64 = 256;
    pub const RAID1C3: u64 = 512;
    pub const RAID1C4: u64 = 1024;
}

/// Perfil de redundancia de un chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Profile {
    Single,
    Dup,
    Raid0,
    Raid1,
    Raid10,
    Raid5,
    Raid6,
    Raid1C3,
    Raid1C4,
    /// Varios bits de perfil a la vez.
    Invalid,
}

impl Profile {
    pub fn from_flags(flags: u64) -> Profile {
        use group::*;
        let p = flags & (RAID0 | RAID1 | DUP | RAID10 | RAID5 | RAID6 | RAID1C3 | RAID1C4);
        match p {
            0 => Profile::Single,
            DUP => Profile::Dup,
            RAID0 => Profile::Raid0,
            RAID1 => Profile::Raid1,
            RAID10 => Profile::Raid10,
            RAID5 => Profile::Raid5,
            RAID6 => Profile::Raid6,
            RAID1C3 => Profile::Raid1C3,
            RAID1C4 => Profile::Raid1C4,
            _ => Profile::Invalid,
        }
    }

    /// `true` si cada banda es una copia completa del chunk.
    pub fn is_mirrored(self) -> bool {
        matches!(
            self,
            Profile::Single | Profile::Dup | Profile::Raid1 | Profile::Raid1C3 | Profile::Raid1C4
        )
    }

    pub fn code(self) -> &'static str {
        match self {
            Profile::Single => "single",
            Profile::Dup => "dup",
            Profile::Raid0 => "raid0",
            Profile::Raid1 => "raid1",
            Profile::Raid10 => "raid10",
            Profile::Raid5 => "raid5",
            Profile::Raid6 => "raid6",
            Profile::Raid1C3 => "raid1c3",
            Profile::Raid1C4 => "raid1c4",
            Profile::Invalid => "invalid",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stripe {
    pub devid: u64,
    pub offset: u64,
    pub dev_uuid: [u8; 16],
}

/// `btrfs_chunk` con su dirección lógica (desplazamiento de la clave).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub logical: u64,
    pub length: u64,
    pub owner: u64,
    pub stripe_len: u64,
    pub flags: u64,
    pub sector_size: u32,
    pub sub_stripes: u16,
    pub stripes: Vec<Stripe>,
}

/// Motivo por el que un chunk no se acepta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkError {
    Short,
    NoStripes,
    TooManyStripes,
    ZeroLength,
    Overflow,
    Overlap,
}

impl ChunkError {
    pub fn code(self) -> &'static str {
        match self {
            ChunkError::Short => "chunk_short",
            ChunkError::NoStripes => "chunk_no_stripes",
            ChunkError::TooManyStripes => "chunk_too_many_stripes",
            ChunkError::ZeroLength => "chunk_zero_length",
            ChunkError::Overflow => "chunk_overflow",
            ChunkError::Overlap => "chunk_overlap",
        }
    }
}

impl fmt::Display for ChunkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ChunkError::Short => "elemento de chunk truncado",
            ChunkError::NoStripes => "chunk sin bandas",
            ChunkError::TooManyStripes => "demasiadas bandas",
            ChunkError::ZeroLength => "chunk de longitud 0",
            ChunkError::Overflow => "el chunk se sale del espacio de direcciones",
            ChunkError::Overlap => "el chunk se solapa con otro distinto",
        })
    }
}

impl Chunk {
    /// Interpreta un `btrfs_chunk`; devuelve el chunk y los bytes que ocupa.
    pub fn parse(logical: u64, b: &[u8]) -> Result<(Chunk, usize), ChunkError> {
        if b.len() < CHUNK_HEADER {
            return Err(ChunkError::Short);
        }
        let n = le16(b, 44) as usize;
        if n == 0 {
            return Err(ChunkError::NoStripes);
        }
        if n > MAX_STRIPES {
            return Err(ChunkError::TooManyStripes);
        }
        let size = CHUNK_HEADER + n * STRIPE_SIZE;
        if b.len() < size {
            return Err(ChunkError::Short);
        }
        let length = le64(b, 0);
        if length == 0 {
            return Err(ChunkError::ZeroLength);
        }
        if logical.checked_add(length).is_none() {
            return Err(ChunkError::Overflow);
        }
        let stripes = (0..n)
            .map(|i| {
                let at = CHUNK_HEADER + i * STRIPE_SIZE;
                let mut u = [0u8; 16];
                u.copy_from_slice(&b[at + 16..at + 32]);
                Stripe {
                    devid: le64(b, at),
                    offset: le64(b, at + 8),
                    dev_uuid: u,
                }
            })
            .collect();
        Ok((
            Chunk {
                logical,
                length,
                owner: le64(b, 8),
                stripe_len: le64(b, 16),
                flags: le64(b, 24),
                sector_size: le32(b, 40),
                sub_stripes: le16(b, 46),
                stripes,
            },
            size,
        ))
    }

    pub fn profile(&self) -> Profile {
        // RAID0 con una sola banda equivale a single.
        match Profile::from_flags(self.flags) {
            Profile::Raid0 if self.stripes.len() == 1 => Profile::Single,
            p => p,
        }
    }

    /// Tipo de bloque (`data`, `metadata`, `system`, combinaciones).
    pub fn kind(&self) -> String {
        let mut v = Vec::new();
        if self.flags & group::DATA != 0 {
            v.push("data");
        }
        if self.flags & group::METADATA != 0 {
            v.push("metadata");
        }
        if self.flags & group::SYSTEM != 0 {
            v.push("system");
        }
        if v.is_empty() {
            "none".into()
        } else {
            v.join("+")
        }
    }

    pub fn end(&self) -> u64 {
        self.logical + self.length
    }
}

/// Interpreta `sys_chunk_array` del superbloque: pares (clave, chunk).
pub fn parse_sys_array(b: &[u8]) -> Result<Vec<Chunk>, ChunkError> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < b.len() {
        if b.len() - at < KEY_SIZE {
            return Err(ChunkError::Short);
        }
        let key = Key::parse(&b[at..]);
        at += KEY_SIZE;
        let (c, used) = Chunk::parse(key.offset, &b[at..])?;
        out.push(c);
        at += used;
    }
    Ok(out)
}

/// Resultado de mapear un tramo lógico.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mapping {
    /// Direcciones físicas de cada copia en el dispositivo abierto (al menos una).
    Mirrors(Vec<u64>),
    /// Ningún chunk cubre la dirección.
    Unmapped,
    /// El tramo cruza el final de su chunk.
    CrossesChunk,
    /// Perfil sin copias completas (RAID0/10/5/6) o no válido.
    Unsupported(Profile),
    /// Las copias están en otros dispositivos.
    MissingDevice,
}

/// Mapa de chunks del volumen.
#[derive(Debug, Clone, Default)]
pub struct ChunkMap {
    chunks: BTreeMap<u64, Chunk>,
    devid: u64,
}

impl ChunkMap {
    pub fn new(devid: u64) -> Self {
        ChunkMap {
            chunks: BTreeMap::new(),
            devid,
        }
    }

    /// Añade un chunk; uno idéntico ya presente no es un error. Uno que se solapa con otro
    /// distinto se rechaza.
    pub fn insert(&mut self, c: Chunk) -> Result<(), ChunkError> {
        if let Some(old) = self.chunks.get(&c.logical) {
            if *old == c {
                return Ok(());
            }
            // El del árbol de chunks sustituye al del superbloque si coincide en extensión.
            if old.length == c.length {
                self.chunks.insert(c.logical, c);
                return Ok(());
            }
            return Err(ChunkError::Overlap);
        }
        let prev_overlaps = self
            .chunks
            .range(..c.logical)
            .next_back()
            .is_some_and(|(_, p)| p.end() > c.logical);
        let next_overlaps = self
            .chunks
            .range(c.logical..)
            .next()
            .is_some_and(|(&s, _)| s < c.end());
        if prev_overlaps || next_overlaps {
            return Err(ChunkError::Overlap);
        }
        self.chunks.insert(c.logical, c);
        Ok(())
    }

    pub fn lookup(&self, logical: u64) -> Option<&Chunk> {
        self.chunks
            .range(..=logical)
            .next_back()
            .map(|(_, c)| c)
            .filter(|c| logical < c.end())
    }

    pub fn chunks(&self) -> impl Iterator<Item = &Chunk> {
        self.chunks.values()
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Mapea `[logical, logical + len)`.
    pub fn map(&self, logical: u64, len: u64) -> Mapping {
        let Some(c) = self.lookup(logical) else {
            return Mapping::Unmapped;
        };
        if logical.checked_add(len).is_none_or(|e| e > c.end()) {
            return Mapping::CrossesChunk;
        }
        let p = c.profile();
        if !p.is_mirrored() {
            return Mapping::Unsupported(p);
        }
        let rel = logical - c.logical;
        let v: Vec<u64> = c
            .stripes
            .iter()
            .filter(|s| s.devid == self.devid)
            .filter_map(|s| s.offset.checked_add(rel))
            .collect();
        if v.is_empty() {
            Mapping::MissingDevice
        } else {
            Mapping::Mirrors(v)
        }
    }

    /// Bytes que quedan en el chunk desde `logical` (0 si no está mapeada).
    pub fn remaining(&self, logical: u64) -> u64 {
        self.lookup(logical).map_or(0, |c| c.end() - logical)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn chunk_bytes(length: u64, flags: u64, stripes: &[(u64, u64)]) -> Vec<u8> {
        let mut b = vec![0u8; CHUNK_HEADER];
        b[0..8].copy_from_slice(&length.to_le_bytes());
        b[8..16].copy_from_slice(&2u64.to_le_bytes());
        b[16..24].copy_from_slice(&65536u64.to_le_bytes());
        b[24..32].copy_from_slice(&flags.to_le_bytes());
        b[40..44].copy_from_slice(&4096u32.to_le_bytes());
        b[44..46].copy_from_slice(&(stripes.len() as u16).to_le_bytes());
        for &(dev, off) in stripes {
            b.extend_from_slice(&dev.to_le_bytes());
            b.extend_from_slice(&off.to_le_bytes());
            b.extend_from_slice(&[0u8; 16]);
        }
        b
    }

    #[test]
    fn maps_single_dup_and_rejects_striped_profiles() {
        let mut m = ChunkMap::new(1);
        let (c, n) = Chunk::parse(
            1 << 20,
            &chunk_bytes(1 << 20, group::SYSTEM, &[(1, 4 << 20)]),
        )
        .unwrap();
        assert_eq!(n, 80);
        m.insert(c.clone()).unwrap();
        m.insert(c).unwrap();
        let (d, _) = Chunk::parse(
            8 << 20,
            &chunk_bytes(
                1 << 20,
                group::METADATA | group::DUP,
                &[(1, 10 << 20), (1, 20 << 20)],
            ),
        )
        .unwrap();
        assert_eq!(d.profile(), Profile::Dup);
        m.insert(d).unwrap();
        assert_eq!(
            m.map((1 << 20) + 5, 10),
            Mapping::Mirrors(vec![(4 << 20) + 5])
        );
        assert_eq!(
            m.map(8 << 20, 4096),
            Mapping::Mirrors(vec![10 << 20, 20 << 20])
        );
        assert_eq!(m.map(0, 1), Mapping::Unmapped);
        assert_eq!(m.map((2 << 20) - 1, 2), Mapping::CrossesChunk);
        assert_eq!(m.remaining((1 << 20) + 10), (1 << 20) - 10);
        let (r, _) = Chunk::parse(
            32 << 20,
            &chunk_bytes(1 << 20, group::DATA | group::RAID0, &[(1, 0), (2, 0)]),
        )
        .unwrap();
        m.insert(r).unwrap();
        assert_eq!(m.map(32 << 20, 1), Mapping::Unsupported(Profile::Raid0));
        let (o, _) = Chunk::parse(40 << 20, &chunk_bytes(1 << 20, group::DATA, &[(2, 0)])).unwrap();
        m.insert(o).unwrap();
        assert_eq!(m.map(40 << 20, 1), Mapping::MissingDevice);
        // Solape.
        let (x, _) = Chunk::parse(
            (8 << 20) + 4096,
            &chunk_bytes(1 << 20, group::DATA, &[(1, 0)]),
        )
        .unwrap();
        assert_eq!(m.insert(x).unwrap_err(), ChunkError::Overlap);
        // Matriz del superbloque.
        let mut arr = Key::new(256, 228, 1 << 20).to_bytes().to_vec();
        arr.extend(chunk_bytes(1 << 20, group::SYSTEM, &[(1, 0)]));
        assert_eq!(parse_sys_array(&arr).unwrap().len(), 1);
        assert!(parse_sys_array(&arr[..arr.len() - 1]).is_err());
        assert_eq!(
            Chunk::parse(0, &chunk_bytes(0, 0, &[(1, 0)])).unwrap_err(),
            ChunkError::ZeroLength
        );
        assert_eq!(
            Chunk::parse(0, &chunk_bytes(1, 0, &[])).unwrap_err(),
            ChunkError::NoStripes
        );
    }
}
