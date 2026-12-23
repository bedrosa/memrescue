//! Superbloque de Btrfs y sus copias.
//!
//! Formato público (documentación de Btrfs, *On-disk format*, «Superblock»): 4096 bytes en el
//! desplazamiento físico 64 KiB con copias en 64 MiB y 256 GiB (si caben en el dispositivo); el
//! checksum cubre los bytes `0x20..0x1000`. Contiene, entre otros, la raíz del árbol de raíces, la
//! del árbol de chunks, la matriz de chunks del sistema (arranque del mapeo) y cuatro raíces de
//! respaldo de las últimas transacciones.
//!
//! [`parse`] separa lo que impide interpretar el superbloque ([`SuperError`], siempre un error) de
//! lo que solo el modo estricto rechaza ([`SuperNote`]: checksum, dirección, alineación,
//! características incompatibles no soportadas...).

use std::fmt;

use crate::chunk::{parse_sys_array, Chunk, ChunkError};
use crate::csum::{self, CsumType};
use crate::node::{le16, le32, le64, MAX_LEVEL};

/// Desplazamientos físicos del superbloque principal y sus dos copias.
pub const SUPER_OFFSETS: [u64; 3] = [0x1_0000, 0x400_0000, 0x40_0000_0000];
pub const SUPER_SIZE: usize = 4096;
pub const MAGIC: &[u8; 8] = b"_BHRfS_M";
pub const SYS_CHUNK_ARRAY_MAX: usize = 2048;
const SYS_ARRAY_AT: usize = 0x32B;
const BACKUPS_AT: usize = 0xB2B;
const BACKUP_SIZE: usize = 168;

/// Características incompatibles (`incompat_flags`).
pub mod incompat {
    pub const MIXED_BACKREF: u64 = 1;
    pub const DEFAULT_SUBVOL: u64 = 1 << 1;
    pub const MIXED_GROUPS: u64 = 1 << 2;
    pub const COMPRESS_LZO: u64 = 1 << 3;
    pub const COMPRESS_ZSTD: u64 = 1 << 4;
    pub const BIG_METADATA: u64 = 1 << 5;
    pub const EXTENDED_IREF: u64 = 1 << 6;
    pub const RAID56: u64 = 1 << 7;
    pub const SKINNY_METADATA: u64 = 1 << 8;
    pub const NO_HOLES: u64 = 1 << 9;
    pub const METADATA_UUID: u64 = 1 << 10;
    pub const RAID1C34: u64 = 1 << 11;
    pub const ZONED: u64 = 1 << 12;
    pub const EXTENT_TREE_V2: u64 = 1 << 13;
    pub const RAID_STRIPE_TREE: u64 = 1 << 14;
    pub const SIMPLE_QUOTA: u64 = 1 << 16;
    /// Las que este lector sabe leer.
    pub const READABLE: u64 = MIXED_BACKREF
        | DEFAULT_SUBVOL
        | MIXED_GROUPS
        | COMPRESS_LZO
        | COMPRESS_ZSTD
        | BIG_METADATA
        | EXTENDED_IREF
        | RAID56
        | SKINNY_METADATA
        | NO_HOLES
        | METADATA_UUID
        | RAID1C34
        | SIMPLE_QUOTA;

    /// Nombres de los bits activos de `flags`.
    pub fn names(flags: u64) -> Vec<String> {
        const N: [(u64, &str); 16] = [
            (MIXED_BACKREF, "mixed_backref"),
            (DEFAULT_SUBVOL, "default_subvol"),
            (MIXED_GROUPS, "mixed_groups"),
            (COMPRESS_LZO, "compress_lzo"),
            (COMPRESS_ZSTD, "compress_zstd"),
            (BIG_METADATA, "big_metadata"),
            (EXTENDED_IREF, "extended_iref"),
            (RAID56, "raid56"),
            (SKINNY_METADATA, "skinny_metadata"),
            (NO_HOLES, "no_holes"),
            (METADATA_UUID, "metadata_uuid"),
            (RAID1C34, "raid1c34"),
            (ZONED, "zoned"),
            (EXTENT_TREE_V2, "extent_tree_v2"),
            (RAID_STRIPE_TREE, "raid_stripe_tree"),
            (SIMPLE_QUOTA, "simple_quota"),
        ];
        let mut v: Vec<String> = N
            .iter()
            .filter(|(b, _)| flags & b != 0)
            .map(|(_, n)| (*n).to_string())
            .collect();
        let known = N.iter().fold(0u64, |a, (b, _)| a | b);
        if flags & !known != 0 {
            v.push(format!("unknown_0x{:x}", flags & !known));
        }
        v
    }
}

/// `btrfs_dev_item` del dispositivo del superbloque.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DevItem {
    pub devid: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
    pub sector_size: u32,
    pub generation: u64,
    pub uuid: [u8; 16],
    pub fsid: [u8; 16],
}

impl DevItem {
    pub const SIZE: usize = 98;

    pub fn parse(b: &[u8]) -> DevItem {
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[66..82]);
        let mut fsid = [0u8; 16];
        fsid.copy_from_slice(&b[82..98]);
        DevItem {
            devid: le64(b, 0),
            total_bytes: le64(b, 8),
            bytes_used: le64(b, 16),
            sector_size: le32(b, 32),
            generation: le64(b, 44),
            uuid,
            fsid,
        }
    }
}

/// Una de las cuatro raíces de respaldo (`btrfs_root_backup`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BackupRoot {
    pub tree_root: u64,
    pub tree_root_gen: u64,
    pub chunk_root: u64,
    pub chunk_root_gen: u64,
    pub extent_root: u64,
    pub extent_root_gen: u64,
    pub fs_root: u64,
    pub fs_root_gen: u64,
    pub dev_root: u64,
    pub dev_root_gen: u64,
    pub csum_root: u64,
    pub csum_root_gen: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
    pub num_devices: u64,
    pub tree_root_level: u8,
    pub chunk_root_level: u8,
    pub extent_root_level: u8,
    pub fs_root_level: u8,
    pub dev_root_level: u8,
    pub csum_root_level: u8,
}

impl BackupRoot {
    fn parse(b: &[u8]) -> BackupRoot {
        let q = |i: usize| le64(b, i * 8);
        BackupRoot {
            tree_root: q(0),
            tree_root_gen: q(1),
            chunk_root: q(2),
            chunk_root_gen: q(3),
            extent_root: q(4),
            extent_root_gen: q(5),
            fs_root: q(6),
            fs_root_gen: q(7),
            dev_root: q(8),
            dev_root_gen: q(9),
            csum_root: q(10),
            csum_root_gen: q(11),
            total_bytes: q(12),
            bytes_used: q(13),
            num_devices: q(14),
            tree_root_level: b[152],
            chunk_root_level: b[153],
            extent_root_level: b[154],
            fs_root_level: b[155],
            dev_root_level: b[156],
            csum_root_level: b[157],
        }
    }

    /// `true` si la ranura tiene una raíz (no está a cero).
    pub fn is_used(&self) -> bool {
        self.tree_root != 0 && self.tree_root_gen != 0
    }
}

/// Superbloque interpretado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub csum: [u8; 32],
    pub fsid: [u8; 16],
    pub bytenr: u64,
    pub flags: u64,
    pub generation: u64,
    pub root: u64,
    pub chunk_root: u64,
    pub log_root: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
    pub root_dir_objectid: u64,
    pub num_devices: u64,
    pub sectorsize: u32,
    pub nodesize: u32,
    pub stripesize: u32,
    pub chunk_root_generation: u64,
    pub compat_flags: u64,
    pub compat_ro_flags: u64,
    pub incompat_flags: u64,
    pub csum_type: CsumType,
    pub root_level: u8,
    pub chunk_root_level: u8,
    pub log_root_level: u8,
    pub dev_item: DevItem,
    /// Etiqueta (bytes hasta el primer cero; UTF-8 con sustitución).
    pub label: String,
    pub cache_generation: u64,
    pub uuid_tree_generation: u64,
    pub metadata_uuid: [u8; 16],
    pub sys_chunks: Vec<Chunk>,
    pub backup_roots: Vec<BackupRoot>,
    /// `Some(true)` si el checksum coincide; `None` si el tipo no se puede calcular.
    pub checksum_ok: Option<bool>,
}

impl Superblock {
    /// fsid que deben llevar los nodos (el `metadata_uuid` si la característica está activa).
    pub fn node_fsid(&self) -> [u8; 16] {
        if self.incompat_flags & incompat::METADATA_UUID != 0 {
            self.metadata_uuid
        } else {
            self.fsid
        }
    }

    /// `true` si los huecos de los ficheros no tienen extent explícito.
    pub fn no_holes(&self) -> bool {
        self.incompat_flags & incompat::NO_HOLES != 0
    }
}

/// Lo que impide interpretar un superbloque (en cualquier modo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuperError {
    NoMagic,
    SectorSize(u32),
    NodeSize(u32),
    UnknownCsum(u16),
    SysArray(String),
    Level,
    ZeroRoot,
}

impl SuperError {
    pub fn code(&self) -> &'static str {
        match self {
            SuperError::NoMagic => "super_no_magic",
            SuperError::SectorSize(_) => "super_sector_size",
            SuperError::NodeSize(_) => "super_node_size",
            SuperError::UnknownCsum(_) => "super_unknown_csum",
            SuperError::SysArray(_) => "super_sys_chunk_array",
            SuperError::Level => "super_level",
            SuperError::ZeroRoot => "super_zero_root",
        }
    }
}

impl fmt::Display for SuperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SuperError::NoMagic => write!(f, "sin la firma _BHRfS_M"),
            SuperError::SectorSize(s) => write!(f, "tamaño de sector no válido ({s})"),
            SuperError::NodeSize(s) => write!(f, "tamaño de nodo no válido ({s})"),
            SuperError::UnknownCsum(t) => write!(f, "tipo de checksum desconocido ({t})"),
            SuperError::SysArray(e) => write!(f, "matriz de chunks del sistema no válida: {e}"),
            SuperError::Level => write!(f, "nivel de raíz fuera de rango"),
            SuperError::ZeroRoot => write!(f, "raíz del árbol de raíces o de chunks a cero"),
        }
    }
}

/// Lo que solo el modo estricto rechaza.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuperNote {
    ChecksumMismatch,
    ChecksumUnsupported(CsumType),
    BytenrMismatch { found: u64, expected: u64 },
    Unaligned,
    NoDevices,
    UnsupportedIncompat(u64),
}

impl SuperNote {
    pub fn code(&self) -> &'static str {
        match self {
            SuperNote::ChecksumMismatch => "super_checksum_mismatch",
            SuperNote::ChecksumUnsupported(_) => "super_checksum_unsupported",
            SuperNote::BytenrMismatch { .. } => "super_bytenr_mismatch",
            SuperNote::Unaligned => "super_unaligned_root",
            SuperNote::NoDevices => "super_no_devices",
            SuperNote::UnsupportedIncompat(_) => "super_unsupported_incompat",
        }
    }
}

impl fmt::Display for SuperNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SuperNote::ChecksumMismatch => write!(f, "el checksum no coincide"),
            SuperNote::ChecksumUnsupported(t) => {
                write!(
                    f,
                    "checksum {} no soportado: no se puede comprobar",
                    t.code()
                )
            }
            SuperNote::BytenrMismatch { found, expected } => {
                write!(f, "dice estar en {found} y se leyó en {expected}")
            }
            SuperNote::Unaligned => write!(f, "raíces no alineadas al sector"),
            SuperNote::NoDevices => write!(f, "número de dispositivos 0"),
            SuperNote::UnsupportedIncompat(b) => write!(
                f,
                "características incompatibles no soportadas: {}",
                incompat::names(*b).join(", ")
            ),
        }
    }
}

/// Interpreta los 4096 bytes del superbloque leído en el desplazamiento físico `at`.
pub fn parse(b: &[u8], at: u64) -> Result<(Superblock, Vec<SuperNote>), SuperError> {
    if b.len() < SUPER_SIZE || &b[0x40..0x48] != MAGIC {
        return Err(SuperError::NoMagic);
    }
    let sectorsize = le32(b, 0x90);
    if !sectorsize.is_power_of_two() || !(4096..=65536).contains(&sectorsize) {
        return Err(SuperError::SectorSize(sectorsize));
    }
    let nodesize = le32(b, 0x94);
    if !nodesize.is_power_of_two() || nodesize < sectorsize || nodesize > 65536 {
        return Err(SuperError::NodeSize(nodesize));
    }
    let csum_type = CsumType::from_raw(le16(b, 0xC4));
    if let CsumType::Unknown(t) = csum_type {
        return Err(SuperError::UnknownCsum(t));
    }
    let root_level = b[0xC6];
    let chunk_root_level = b[0xC7];
    if root_level >= MAX_LEVEL || chunk_root_level >= MAX_LEVEL {
        return Err(SuperError::Level);
    }
    let root = le64(b, 0x50);
    let chunk_root = le64(b, 0x58);
    if root == 0 || chunk_root == 0 {
        return Err(SuperError::ZeroRoot);
    }
    let sys_size = le32(b, 0xA0) as usize;
    if sys_size == 0 || sys_size > SYS_CHUNK_ARRAY_MAX {
        return Err(SuperError::SysArray(format!("tamaño {sys_size}")));
    }
    let sys_chunks = parse_sys_array(&b[SYS_ARRAY_AT..SYS_ARRAY_AT + sys_size])
        .map_err(|e: ChunkError| SuperError::SysArray(e.to_string()))?;
    let mut fsid = [0u8; 16];
    fsid.copy_from_slice(&b[0x20..0x30]);
    let mut metadata_uuid = [0u8; 16];
    metadata_uuid.copy_from_slice(&b[0x23B..0x24B]);
    let mut stored = [0u8; 32];
    stored.copy_from_slice(&b[..32]);
    let label_raw = &b[0x12B..0x22B];
    let label_end = label_raw.iter().position(|&c| c == 0).unwrap_or(256);
    let backup_roots = (0..4)
        .map(|i| BackupRoot::parse(&b[BACKUPS_AT + i * BACKUP_SIZE..]))
        .collect();
    let checksum_ok = csum::verify(csum_type, &b[0x20..SUPER_SIZE], &stored);
    let sb = Superblock {
        csum: stored,
        fsid,
        bytenr: le64(b, 0x30),
        flags: le64(b, 0x38),
        generation: le64(b, 0x48),
        root,
        chunk_root,
        log_root: le64(b, 0x60),
        total_bytes: le64(b, 0x70),
        bytes_used: le64(b, 0x78),
        root_dir_objectid: le64(b, 0x80),
        num_devices: le64(b, 0x88),
        sectorsize,
        nodesize,
        stripesize: le32(b, 0x9C),
        chunk_root_generation: le64(b, 0xA4),
        compat_flags: le64(b, 0xAC),
        compat_ro_flags: le64(b, 0xB4),
        incompat_flags: le64(b, 0xBC),
        csum_type,
        root_level,
        chunk_root_level,
        log_root_level: b[0xC8],
        dev_item: DevItem::parse(&b[0xC9..0xC9 + DevItem::SIZE]),
        label: String::from_utf8_lossy(&label_raw[..label_end]).into_owned(),
        cache_generation: le64(b, 0x22B),
        uuid_tree_generation: le64(b, 0x233),
        metadata_uuid,
        sys_chunks,
        backup_roots,
        checksum_ok,
    };
    let mut notes = Vec::new();
    match checksum_ok {
        Some(true) => {}
        Some(false) => notes.push(SuperNote::ChecksumMismatch),
        None => notes.push(SuperNote::ChecksumUnsupported(csum_type)),
    }
    if sb.bytenr != at {
        notes.push(SuperNote::BytenrMismatch {
            found: sb.bytenr,
            expected: at,
        });
    }
    let ss = u64::from(sectorsize);
    if !root.is_multiple_of(ss) || !chunk_root.is_multiple_of(ss) {
        notes.push(SuperNote::Unaligned);
    }
    if sb.num_devices == 0 {
        notes.push(SuperNote::NoDevices);
    }
    let unsupported = sb.incompat_flags & !incompat::READABLE;
    if unsupported != 0 {
        notes.push(SuperNote::UnsupportedIncompat(unsupported));
    }
    Ok((sb, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_garbage_and_reports_notes() {
        let mut b = vec![0u8; SUPER_SIZE];
        assert_eq!(parse(&b, 0x10000).unwrap_err(), SuperError::NoMagic);
        b[0x40..0x48].copy_from_slice(MAGIC);
        b[0x90..0x94].copy_from_slice(&4096u32.to_le_bytes());
        b[0x94..0x98].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(parse(&b, 0x10000).unwrap_err(), SuperError::NodeSize(1000));
        b[0x94..0x98].copy_from_slice(&16384u32.to_le_bytes());
        b[0xC4] = 7;
        assert_eq!(parse(&b, 0x10000).unwrap_err(), SuperError::UnknownCsum(7));
        b[0xC4] = 0;
        assert_eq!(parse(&b, 0x10000).unwrap_err(), SuperError::ZeroRoot);
        b[0x50] = 1;
        b[0x58] = 1;
        assert!(matches!(
            parse(&b, 0x10000).unwrap_err(),
            SuperError::SysArray(_)
        ));
        assert_eq!(incompat::names(1 | (1 << 40)).len(), 2);
    }
}
