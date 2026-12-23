//! Descriptores de grupo de bloques, de 32 y de 64 bytes (documentación del núcleo Linux,
//! *Block Group Descriptors*; `INV-04-ext.md` §3.2 y §8.3).

use std::fmt;

use crate::crc::{crc16_raw, crc32c_raw};
use crate::read::{le16, le32};
use crate::superblock::Superblock;

/// `bg_flags`: la tabla de inodos y su mapa de bits no están inicializados.
pub const BG_INODE_UNINIT: u16 = 0x1;
/// `bg_flags`: el mapa de bits de bloques no está inicializado.
pub const BG_BLOCK_UNINIT: u16 = 0x2;
/// `bg_flags`: la tabla de inodos está a cero.
pub const BG_INODE_ZEROED: u16 = 0x4;

/// Descriptor de un grupo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupDesc {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub free_blocks: u32,
    pub free_inodes: u32,
    pub used_dirs: u32,
    pub flags: u16,
    pub itable_unused: u32,
    pub checksum: u16,
    /// `Some(ok)` si el volumen tiene sumas de descriptores.
    pub checksum_ok: Option<bool>,
    /// Leído de la copia de reserva (la principal era ilegible o no cuadraba).
    pub from_backup: bool,
}

impl GroupDesc {
    /// `true` si las banderas `*_UNINIT` y `itable_unused` son de fiar (volumen con sumas, suma
    /// correcta y descriptor principal: las copias de reserva no se actualizan).
    pub fn flags_trusted(&self) -> bool {
        self.checksum_ok == Some(true) && !self.from_backup
    }

    pub fn inode_uninit(&self) -> bool {
        self.flags_trusted() && self.flags & BG_INODE_UNINIT != 0
    }

    pub fn block_uninit(&self) -> bool {
        self.flags_trusted() && self.flags & BG_BLOCK_UNINIT != 0
    }
}

/// Suma del descriptor `raw` del grupo `g` según las características del volumen.
pub fn desc_checksum(sb: &Superblock, g: u32, raw: &[u8]) -> Option<u16> {
    let size = usize::from(sb.desc_size).min(raw.len());
    let gle = g.to_le_bytes();
    if sb.metadata_csum() {
        let mut c = crc32c_raw(sb.csum_seed, &gle);
        c = crc32c_raw(c, &raw[..0x1E]);
        c = crc32c_raw(c, &[0, 0]);
        if size > 0x20 {
            c = crc32c_raw(c, &raw[0x20..size]);
        }
        Some((c & 0xFFFF) as u16)
    } else if sb.group_csum() {
        let mut c = crc16_raw(0xFFFF, &sb.uuid);
        c = crc16_raw(c, &gle);
        c = crc16_raw(c, &raw[..0x1E]);
        if sb.is_64bit() && size > 0x20 {
            c = crc16_raw(c, &raw[0x20..size]);
        }
        Some(c)
    } else {
        None
    }
}

/// Interpreta el descriptor del grupo `g`.
pub fn parse_desc(sb: &Superblock, g: u32, raw: &[u8], from_backup: bool) -> GroupDesc {
    let wide = sb.is_64bit() && raw.len() >= 64;
    let hi32 = |o: usize| {
        if wide {
            u64::from(le32(raw, o)) << 32
        } else {
            0
        }
    };
    let hi16 = |o: usize| {
        if wide {
            u32::from(le16(raw, o)) << 16
        } else {
            0
        }
    };
    let checksum = le16(raw, 0x1E);
    let checksum_ok = desc_checksum(sb, g, raw).map(|c| c == checksum);
    GroupDesc {
        block_bitmap: u64::from(le32(raw, 0x00)) | hi32(0x20),
        inode_bitmap: u64::from(le32(raw, 0x04)) | hi32(0x24),
        inode_table: u64::from(le32(raw, 0x08)) | hi32(0x28),
        free_blocks: u32::from(le16(raw, 0x0C)) | hi16(0x2C),
        free_inodes: u32::from(le16(raw, 0x0E)) | hi16(0x2E),
        used_dirs: u32::from(le16(raw, 0x10)) | hi16(0x30),
        flags: le16(raw, 0x12),
        itable_unused: u32::from(le16(raw, 0x1C)) | hi16(0x32),
        checksum,
        checksum_ok,
        from_backup,
    }
}

/// Estado de un grupo tras cargar su descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupState {
    Ok(GroupDesc),
    /// Ni la copia principal ni la de reserva se pudieron leer.
    Unreadable {
        lbas: Vec<u64>,
    },
    /// Ubicaciones fuera del volumen (descriptor dañado).
    Invalid {
        desc: GroupDesc,
        reason: GroupProblem,
    },
}

impl GroupState {
    pub fn desc(&self) -> Option<&GroupDesc> {
        match self {
            GroupState::Ok(d) => Some(d),
            _ => None,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            GroupState::Ok(_) => "ok",
            GroupState::Unreadable { .. } => "unreadable",
            GroupState::Invalid { .. } => "invalid",
        }
    }
}

/// Motivo por el que un descriptor no se usa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupProblem {
    BlockBitmapOutside,
    InodeBitmapOutside,
    InodeTableOutside,
}

impl fmt::Display for GroupProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GroupProblem::BlockBitmapOutside => {
                "el mapa de bits de bloques queda fuera del volumen"
            }
            GroupProblem::InodeBitmapOutside => "el mapa de bits de inodos queda fuera del volumen",
            GroupProblem::InodeTableOutside => "la tabla de inodos queda fuera del volumen",
        })
    }
}

/// Comprueba que las ubicaciones del descriptor caben en el volumen.
pub fn check_locations(sb: &Superblock, d: &GroupDesc) -> Option<GroupProblem> {
    let n = sb.blocks_count;
    if d.block_bitmap == 0 || d.block_bitmap >= n {
        return Some(GroupProblem::BlockBitmapOutside);
    }
    if d.inode_bitmap == 0 || d.inode_bitmap >= n {
        return Some(GroupProblem::InodeBitmapOutside);
    }
    let end = d.inode_table.checked_add(sb.inode_table_blocks());
    if d.inode_table == 0 || end.is_none_or(|e| e > n) {
        return Some(GroupProblem::InodeTableOutside);
    }
    None
}
