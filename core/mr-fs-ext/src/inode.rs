//! Inodos (documentación del núcleo Linux, *Index Nodes* y *Extended Attributes*;
//! `INV-04-ext.md` §3.3 y §8.4): campos, tipo de fichero, tiempos con su ampliación de 34 bits y
//! nanosegundos, suma de comprobación (`metadata_csum`) y atributos extendidos dentro del inodo
//! (solo para encontrar los datos en línea, `system.data`).

use std::fmt;

use crate::crc::crc32c_raw;
use crate::read::{le16, le32};
use crate::superblock::Superblock;

/// Inodo raíz.
pub const ROOT_INO: u32 = 2;
/// Tamaño del inodo clásico (sin campos ampliados).
pub const GOOD_OLD_INODE_SIZE: usize = 128;

/// Banderas de inodo (`i_flags`) que usa el lector.
pub mod flags {
    pub const COMPR: u32 = 0x4;
    pub const ENCRYPT: u32 = 0x800;
    pub const INDEX: u32 = 0x1000;
    pub const HUGE_FILE: u32 = 0x40000;
    pub const EXTENTS: u32 = 0x80000;
    pub const VERITY: u32 = 0x100000;
    pub const EA_INODE: u32 = 0x200000;
    pub const INLINE_DATA: u32 = 0x1000_0000;
    pub const CASEFOLD: u32 = 0x4000_0000;
}

/// Tipo de fichero (`i_mode & 0xF000`, y el byte de tipo de las entradas de directorio).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileType {
    Regular,
    Directory,
    Symlink,
    CharDevice,
    BlockDevice,
    Fifo,
    Socket,
    Unknown,
}

impl FileType {
    pub fn from_mode(mode: u16) -> FileType {
        match mode & 0xF000 {
            0x8000 => FileType::Regular,
            0x4000 => FileType::Directory,
            0xA000 => FileType::Symlink,
            0x2000 => FileType::CharDevice,
            0x6000 => FileType::BlockDevice,
            0x1000 => FileType::Fifo,
            0xC000 => FileType::Socket,
            _ => FileType::Unknown,
        }
    }

    /// Byte de tipo de una entrada de directorio (`filetype`).
    pub fn from_dirent(t: u8) -> FileType {
        match t {
            1 => FileType::Regular,
            2 => FileType::Directory,
            3 => FileType::CharDevice,
            4 => FileType::BlockDevice,
            5 => FileType::Fifo,
            6 => FileType::Socket,
            7 => FileType::Symlink,
            _ => FileType::Unknown,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            FileType::Regular => "file",
            FileType::Directory => "dir",
            FileType::Symlink => "symlink",
            FileType::CharDevice => "chardev",
            FileType::BlockDevice => "blockdev",
            FileType::Fifo => "fifo",
            FileType::Socket => "socket",
            FileType::Unknown => "unknown",
        }
    }

    /// Letra al estilo de `ls -l`.
    pub fn letter(self) -> char {
        match self {
            FileType::Regular => '-',
            FileType::Directory => 'd',
            FileType::Symlink => 'l',
            FileType::CharDevice => 'c',
            FileType::BlockDevice => 'b',
            FileType::Fifo => 'p',
            FileType::Socket => 's',
            FileType::Unknown => '?',
        }
    }
}

/// Instante: segundos desde 1970 (con la ampliación de época de los campos `*_extra`) y
/// nanosegundos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtTime {
    pub secs: i64,
    pub nanos: u32,
}

fn civil(days: i64) -> (i64, u32, u32) {
    // Días desde 1970-01-01 → fecha gregoriana proléptica (algoritmo público de H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

impl fmt::Display for ExtTime {
    /// UTC, `AAAA-MM-DD HH:MM:SS`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days = self.secs.div_euclid(86_400);
        let rem = self.secs.rem_euclid(86_400);
        let (y, m, d) = civil(days);
        write!(
            f,
            "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
            rem / 3600,
            rem / 60 % 60,
            rem % 60
        )
    }
}

/// Inodo interpretado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    pub ino: u32,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: ExtTime,
    pub ctime: ExtTime,
    pub mtime: ExtTime,
    /// Creación (solo con inodos grandes).
    pub crtime: Option<ExtTime>,
    /// Borrado (0 = nunca).
    pub dtime: u32,
    pub links_count: u16,
    /// Bloques de 512 bytes (o de bloque con `HUGE_FILE`).
    pub blocks: u64,
    pub flags: u32,
    /// `i_block`: 60 bytes (mapa, raíz del árbol de extents, enlace rápido o datos en línea).
    pub block: [u8; 60],
    pub generation: u32,
    pub file_acl: u64,
    pub extra_isize: u16,
    /// `Some(ok)` con `metadata_csum`.
    pub checksum_ok: Option<bool>,
    /// Bytes del inodo (tamaño de inodo del volumen), para los atributos en línea.
    pub raw: Vec<u8>,
}

impl Inode {
    pub fn file_type(&self) -> FileType {
        FileType::from_mode(self.mode)
    }

    pub fn is_dir(&self) -> bool {
        self.file_type() == FileType::Directory
    }

    pub fn has_flag(&self, f: u32) -> bool {
        self.flags & f != 0
    }

    /// Permisos al estilo de `ls -l` (`drwxr-xr-x`).
    pub fn mode_string(&self) -> String {
        let mut s = String::with_capacity(10);
        s.push(self.file_type().letter());
        for shift in [6u16, 3, 0] {
            let p = (self.mode >> shift) & 7;
            s.push(if p & 4 != 0 { 'r' } else { '-' });
            s.push(if p & 2 != 0 { 'w' } else { '-' });
            s.push(if p & 1 != 0 { 'x' } else { '-' });
        }
        s
    }

    /// `true` si todos los bytes del inodo son cero (nunca usado o borrado a fondo).
    pub fn is_zeroed(&self) -> bool {
        self.raw.iter().all(|&b| b == 0)
    }

    /// Semilla de las sumas por inodo (bloques de extents, directorios).
    pub fn csum_seed(&self, sb: &Superblock) -> u32 {
        let c = crc32c_raw(sb.csum_seed, &self.ino.to_le_bytes());
        crc32c_raw(c, &self.generation.to_le_bytes())
    }

    /// Valor del atributo extendido en línea `system.data` (datos en línea), si existe y cabe en
    /// el inodo.
    pub fn inline_xattr_data(&self) -> Option<&[u8]> {
        let start = GOOD_OLD_INODE_SIZE + usize::from(self.extra_isize);
        let raw = &self.raw;
        if start + 4 > raw.len() || le32(raw, start) != 0xEA02_0000 {
            return None;
        }
        let base = start + 4;
        let mut p = base;
        // Entradas: name_len, name_index, value_offs(2), value_inum(4), value_size(4), hash(4).
        while p + 16 <= raw.len() {
            let name_len = usize::from(raw[p]);
            let index = raw[p + 1];
            if name_len == 0 && index == 0 && le16(raw, p + 2) == 0 && le32(raw, p + 4) == 0 {
                break;
            }
            let voff = usize::from(le16(raw, p + 2));
            let vinum = le32(raw, p + 4);
            let vsize = le32(raw, p + 8) as usize;
            let name = raw.get(p + 16..p + 16 + name_len)?;
            if index == 7 && name == b"data" && vinum == 0 {
                let a = base.checked_add(voff)?;
                return raw.get(a..a.checked_add(vsize)?);
            }
            p += (16 + name_len).div_ceil(4) * 4;
        }
        None
    }
}

/// Interpreta el inodo `ino` a partir de sus bytes (`raw` = tamaño de inodo del volumen).
pub fn parse_inode(sb: &Superblock, ino: u32, raw: &[u8]) -> Inode {
    let isz = raw.len();
    let large = isz > GOOD_OLD_INODE_SIZE;
    let extra_isize = if large { le16(raw, 0x80) } else { 0 };
    // Un campo ampliado existe si cabe dentro de `128 + extra_isize` y del inodo.
    let fits = |off: usize, len: usize| {
        large
            && off + len <= GOOD_OLD_INODE_SIZE + usize::from(extra_isize)
            && off + len <= isz
    };
    let time = |lo: usize, extra: usize| {
        let base = i64::from(le32(raw, lo) as i32);
        if fits(extra, 4) {
            let x = le32(raw, extra);
            ExtTime {
                secs: base + (i64::from(x & 3) << 32),
                nanos: (x >> 2).min(999_999_999),
            }
        } else {
            ExtTime {
                secs: base,
                nanos: 0,
            }
        }
    };
    let mode = le16(raw, 0x00);
    let ftype = FileType::from_mode(mode);
    let size_lo = u64::from(le32(raw, 0x04));
    let size_hi = u64::from(le32(raw, 0x6C));
    let size = if ftype == FileType::Directory
        && !sb.has_incompat(crate::superblock::incompat::LARGEDIR)
    {
        size_lo
    } else {
        size_lo | (size_hi << 32)
    };
    let flags_v = le32(raw, 0x20);
    let blocks_lo = u64::from(le32(raw, 0x1C));
    let blocks_hi = if sb.has_ro_compat(crate::superblock::ro_compat::HUGE_FILE) {
        u64::from(le16(raw, 0x74))
    } else {
        0
    };
    let mut blocks = blocks_lo | (blocks_hi << 32);
    if flags_v & flags::HUGE_FILE != 0 {
        blocks = blocks.saturating_mul(u64::from(sb.block_size / 512));
    }
    let generation = le32(raw, 0x64);
    let mut checksum_ok = None;
    if sb.metadata_csum() && isz >= GOOD_OLD_INODE_SIZE {
        let hi_fits = fits(0x82, 2);
        let mut buf = raw.to_vec();
        buf[0x7C] = 0;
        buf[0x7D] = 0;
        if hi_fits {
            buf[0x82] = 0;
            buf[0x83] = 0;
        }
        let mut c = crc32c_raw(sb.csum_seed, &ino.to_le_bytes());
        c = crc32c_raw(c, &generation.to_le_bytes());
        c = crc32c_raw(c, &buf);
        let lo_ok = u32::from(le16(raw, 0x7C)) == c & 0xFFFF;
        let hi_ok = !hi_fits || u32::from(le16(raw, 0x82)) == c >> 16;
        checksum_ok = Some(lo_ok && hi_ok);
    }
    let mut block = [0u8; 60];
    block.copy_from_slice(&raw[0x28..0x64]);
    Inode {
        ino,
        mode,
        uid: u32::from(le16(raw, 0x02)) | (u32::from(le16(raw, 0x78)) << 16),
        gid: u32::from(le16(raw, 0x18)) | (u32::from(le16(raw, 0x7A)) << 16),
        size,
        atime: time(0x08, 0x8C),
        ctime: time(0x0C, 0x84),
        mtime: time(0x10, 0x88),
        crtime: fits(0x90, 4).then(|| time(0x90, 0x94)),
        dtime: le32(raw, 0x14),
        links_count: le16(raw, 0x1A),
        blocks,
        flags: flags_v,
        block,
        generation,
        file_acl: u64::from(le32(raw, 0x68)) | (u64::from(le16(raw, 0x76)) << 32),
        extra_isize,
        checksum_ok,
        raw: raw.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_names() {
        assert_eq!(
            ExtTime { secs: 0, nanos: 0 }.to_string(),
            "1970-01-01 00:00:00"
        );
        assert_eq!(
            ExtTime {
                secs: 1_700_000_000,
                nanos: 0
            }
            .to_string(),
            "2023-11-14 22:13:20"
        );
        assert_eq!(
            ExtTime {
                secs: -1,
                nanos: 0
            }
            .to_string(),
            "1969-12-31 23:59:59"
        );
        // Ampliación de época: 2^32 s después de 1970 = 2106-02-07 06:28:16.
        assert_eq!(
            ExtTime {
                secs: 1 << 32,
                nanos: 0
            }
            .to_string(),
            "2106-02-07 06:28:16"
        );
        assert_eq!(FileType::from_mode(0o100644), FileType::Regular);
        assert_eq!(FileType::from_dirent(7), FileType::Symlink);
    }
}
