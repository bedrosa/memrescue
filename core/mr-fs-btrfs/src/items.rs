//! Contenido de los elementos de las hojas: inodos, referencias de inodo, entradas de directorio,
//! extents de fichero, raíces y referencias entre subvolúmenes. Cada intérprete comprueba los
//! límites y devuelve `None` (o un error de elemento) en lugar de leer fuera del elemento.

use std::fmt;

use crate::node::{le16, le32, le64, Key, KEY_SIZE};

/// Marca de tiempo de Btrfs: segundos con signo y nanosegundos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timespec {
    pub sec: i64,
    pub nsec: u32,
}

impl Timespec {
    fn parse(b: &[u8], at: usize) -> Timespec {
        Timespec {
            sec: le64(b, at) as i64,
            nsec: le32(b, at + 8),
        }
    }

    /// Fecha UTC `AAAA-MM-DD hh:mm:ss` (o los segundos si están fuera de rango).
    pub fn to_utc_string(self) -> String {
        let days = self.sec.div_euclid(86_400);
        let secs = self.sec.rem_euclid(86_400);
        if !(-719_468..=2_932_896).contains(&days) {
            return format!("@{}", self.sec);
        }
        // Algoritmo de días civiles (calendario gregoriano proléptico).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!(
            "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        )
    }
}

impl fmt::Display for Timespec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_utc_string())
    }
}

/// Indicadores de inodo usados por el lector.
pub mod inode_flags {
    pub const NODATASUM: u64 = 1;
    pub const NODATACOW: u64 = 2;
    pub const PREALLOC: u64 = 16;
    pub const COMPRESS: u64 = 1 << 11;
}

/// `btrfs_inode_item` (160 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InodeItem {
    pub generation: u64,
    pub transid: u64,
    pub size: u64,
    pub nbytes: u64,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub rdev: u64,
    pub flags: u64,
    pub atime: Timespec,
    pub ctime: Timespec,
    pub mtime: Timespec,
    pub otime: Timespec,
}

pub const INODE_ITEM_SIZE: usize = 160;

impl InodeItem {
    pub fn parse(b: &[u8]) -> Option<InodeItem> {
        if b.len() < INODE_ITEM_SIZE {
            return None;
        }
        Some(InodeItem {
            generation: le64(b, 0),
            transid: le64(b, 8),
            size: le64(b, 16),
            nbytes: le64(b, 24),
            nlink: le32(b, 40),
            uid: le32(b, 44),
            gid: le32(b, 48),
            mode: le32(b, 52),
            rdev: le64(b, 56),
            flags: le64(b, 64),
            atime: Timespec::parse(b, 112),
            ctime: Timespec::parse(b, 124),
            mtime: Timespec::parse(b, 136),
            otime: Timespec::parse(b, 148),
        })
    }

    pub fn file_type(&self) -> FileType {
        FileType::from_mode(self.mode)
    }
}

/// Tipo de fichero (de la entrada de directorio o del modo del inodo).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileType {
    Unknown,
    Regular,
    Directory,
    CharDevice,
    BlockDevice,
    Fifo,
    Socket,
    Symlink,
}

impl FileType {
    /// Tipo de una entrada de directorio (`BTRFS_FT_*`).
    pub fn from_dir_type(t: u8) -> FileType {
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

    /// Tipo del modo POSIX (`S_IFMT`).
    pub fn from_mode(mode: u32) -> FileType {
        match mode & 0o170000 {
            0o100000 => FileType::Regular,
            0o040000 => FileType::Directory,
            0o020000 => FileType::CharDevice,
            0o060000 => FileType::BlockDevice,
            0o010000 => FileType::Fifo,
            0o140000 => FileType::Socket,
            0o120000 => FileType::Symlink,
            _ => FileType::Unknown,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            FileType::Unknown => "unknown",
            FileType::Regular => "file",
            FileType::Directory => "dir",
            FileType::CharDevice => "chardev",
            FileType::BlockDevice => "blockdev",
            FileType::Fifo => "fifo",
            FileType::Socket => "socket",
            FileType::Symlink => "symlink",
        }
    }

    /// Letra de `ls -l`.
    pub fn letter(self) -> char {
        match self {
            FileType::Unknown => '?',
            FileType::Regular => '-',
            FileType::Directory => 'd',
            FileType::CharDevice => 'c',
            FileType::BlockDevice => 'b',
            FileType::Fifo => 'p',
            FileType::Socket => 's',
            FileType::Symlink => 'l',
        }
    }
}

/// Una entrada de `btrfs_dir_item` (un elemento DIR_ITEM puede contener varias).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirItem {
    pub location: Key,
    pub transid: u64,
    pub dir_type: u8,
    pub name: Vec<u8>,
}

/// Cabecera fija de una entrada de directorio.
pub const DIR_ITEM_HEADER: usize = KEY_SIZE + 8 + 2 + 2 + 1;
/// Longitud máxima de un nombre (`BTRFS_NAME_LEN`).
pub const NAME_MAX: usize = 255;

/// Interpreta todas las entradas de un elemento DIR_ITEM o DIR_INDEX. Devuelve las entradas
/// válidas y `true` si el elemento tenía bytes que no se pudieron interpretar.
pub fn parse_dir_items(b: &[u8]) -> (Vec<DirItem>, bool) {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < b.len() {
        if b.len() - at < DIR_ITEM_HEADER {
            return (out, true);
        }
        let h = &b[at..];
        let location = Key::parse(h);
        let transid = le64(h, 17);
        let data_len = le16(h, 25) as usize;
        let name_len = le16(h, 27) as usize;
        let dir_type = h[29];
        let total = DIR_ITEM_HEADER + name_len + data_len;
        if name_len == 0 || name_len > NAME_MAX || total > h.len() {
            return (out, true);
        }
        out.push(DirItem {
            location,
            transid,
            dir_type,
            name: h[DIR_ITEM_HEADER..DIR_ITEM_HEADER + name_len].to_vec(),
        });
        at += total;
    }
    (out, false)
}

/// Una referencia de inodo: nombre en un directorio padre.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InodeRef {
    pub parent: u64,
    pub index: u64,
    pub name: Vec<u8>,
}

/// INODE_REF (`clave.offset` = directorio padre): pares (índice, nombre).
pub fn parse_inode_refs(parent: u64, b: &[u8]) -> (Vec<InodeRef>, bool) {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < b.len() {
        if b.len() - at < 10 {
            return (out, true);
        }
        let index = le64(b, at);
        let n = le16(b, at + 8) as usize;
        if n == 0 || n > NAME_MAX || at + 10 + n > b.len() {
            return (out, true);
        }
        out.push(InodeRef {
            parent,
            index,
            name: b[at + 10..at + 10 + n].to_vec(),
        });
        at += 10 + n;
    }
    (out, false)
}

/// INODE_EXTREF: (padre, índice, nombre).
pub fn parse_inode_extrefs(b: &[u8]) -> (Vec<InodeRef>, bool) {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < b.len() {
        if b.len() - at < 18 {
            return (out, true);
        }
        let parent = le64(b, at);
        let index = le64(b, at + 8);
        let n = le16(b, at + 16) as usize;
        if n == 0 || n > NAME_MAX || at + 18 + n > b.len() {
            return (out, true);
        }
        out.push(InodeRef {
            parent,
            index,
            name: b[at + 18..at + 18 + n].to_vec(),
        });
        at += 18 + n;
    }
    (out, false)
}

/// Compresión de un extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Compression {
    None,
    Zlib,
    Lzo,
    Zstd,
    Unknown(u8),
}

impl Compression {
    pub fn from_raw(v: u8) -> Compression {
        match v {
            0 => Compression::None,
            1 => Compression::Zlib,
            2 => Compression::Lzo,
            3 => Compression::Zstd,
            n => Compression::Unknown(n),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Zlib => "zlib",
            Compression::Lzo => "lzo",
            Compression::Zstd => "zstd",
            Compression::Unknown(_) => "unknown",
        }
    }
}

/// Cuerpo de un extent de fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtentBody {
    /// Datos en el propio elemento (comprimidos si `compression` no es `None`).
    Inline(Vec<u8>),
    /// Extent en disco (`disk_bytenr` = 0: hueco).
    Regular {
        disk_bytenr: u64,
        disk_num_bytes: u64,
        offset: u64,
        num_bytes: u64,
    },
    /// Espacio reservado sin escribir: se lee como ceros.
    Prealloc {
        disk_bytenr: u64,
        disk_num_bytes: u64,
        offset: u64,
        num_bytes: u64,
    },
}

/// `btrfs_file_extent_item`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileExtent {
    pub generation: u64,
    pub ram_bytes: u64,
    pub compression: Compression,
    pub encryption: u8,
    pub other_encoding: u16,
    pub body: ExtentBody,
}

pub const FILE_EXTENT_HEADER: usize = 21;
pub const FILE_EXTENT_REG_SIZE: usize = 53;

/// Motivo por el que un extent no se puede interpretar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtentError {
    Short,
    UnknownType(u8),
}

impl FileExtent {
    pub fn parse(b: &[u8]) -> Result<FileExtent, ExtentError> {
        if b.len() < FILE_EXTENT_HEADER {
            return Err(ExtentError::Short);
        }
        let kind = b[20];
        let reg = |b: &[u8]| -> Result<(u64, u64, u64, u64), ExtentError> {
            if b.len() < FILE_EXTENT_REG_SIZE {
                return Err(ExtentError::Short);
            }
            Ok((le64(b, 21), le64(b, 29), le64(b, 37), le64(b, 45)))
        };
        let body = match kind {
            0 => ExtentBody::Inline(b[FILE_EXTENT_HEADER..].to_vec()),
            1 => {
                let (disk_bytenr, disk_num_bytes, offset, num_bytes) = reg(b)?;
                ExtentBody::Regular {
                    disk_bytenr,
                    disk_num_bytes,
                    offset,
                    num_bytes,
                }
            }
            2 => {
                let (disk_bytenr, disk_num_bytes, offset, num_bytes) = reg(b)?;
                ExtentBody::Prealloc {
                    disk_bytenr,
                    disk_num_bytes,
                    offset,
                    num_bytes,
                }
            }
            t => return Err(ExtentError::UnknownType(t)),
        };
        Ok(FileExtent {
            generation: le64(b, 0),
            ram_bytes: le64(b, 8),
            compression: Compression::from_raw(b[16]),
            encryption: b[17],
            other_encoding: le16(b, 18),
            body,
        })
    }
}

/// `btrfs_root_item` (los campos posteriores a `level` pueden faltar en volúmenes antiguos).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootItem {
    pub inode: Option<InodeItem>,
    pub generation: u64,
    pub root_dirid: u64,
    pub bytenr: u64,
    pub bytes_used: u64,
    pub last_snapshot: u64,
    pub flags: u64,
    pub refs: u32,
    pub level: u8,
    pub uuid: [u8; 16],
    pub parent_uuid: [u8; 16],
    pub received_uuid: [u8; 16],
    pub ctransid: u64,
    pub otransid: u64,
    pub ctime: Option<Timespec>,
    pub otime: Option<Timespec>,
}

/// Tamaño mínimo (hasta `level`) y completo de un `btrfs_root_item`.
pub const ROOT_ITEM_MIN: usize = 239;
pub const ROOT_ITEM_FULL: usize = 439;
/// Indicador de subvolumen de solo lectura.
pub const ROOT_SUBVOL_RDONLY: u64 = 1;

impl RootItem {
    pub fn parse(b: &[u8]) -> Option<RootItem> {
        if b.len() < ROOT_ITEM_MIN {
            return None;
        }
        let full = b.len() >= ROOT_ITEM_FULL;
        let uuid = |at: usize| -> [u8; 16] {
            let mut u = [0u8; 16];
            if full {
                u.copy_from_slice(&b[at..at + 16]);
            }
            u
        };
        Some(RootItem {
            inode: InodeItem::parse(b),
            generation: le64(b, 160),
            root_dirid: le64(b, 168),
            bytenr: le64(b, 176),
            bytes_used: le64(b, 192),
            last_snapshot: le64(b, 200),
            flags: le64(b, 208),
            refs: le32(b, 216),
            level: b[238],
            uuid: uuid(247),
            parent_uuid: uuid(263),
            received_uuid: uuid(279),
            ctransid: if full { le64(b, 295) } else { 0 },
            otransid: if full { le64(b, 303) } else { 0 },
            ctime: full.then(|| Timespec::parse(b, 327)),
            otime: full.then(|| Timespec::parse(b, 339)),
        })
    }

    pub fn readonly(&self) -> bool {
        self.flags & ROOT_SUBVOL_RDONLY != 0
    }
}

/// ROOT_REF / ROOT_BACKREF: directorio del árbol padre y nombre.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootRef {
    pub dirid: u64,
    pub sequence: u64,
    pub name: Vec<u8>,
}

impl RootRef {
    pub fn parse(b: &[u8]) -> Option<RootRef> {
        if b.len() < 18 {
            return None;
        }
        let n = le16(b, 16) as usize;
        if n == 0 || n > NAME_MAX || 18 + n > b.len() {
            return None;
        }
        Some(RootRef {
            dirid: le64(b, 0),
            sequence: le64(b, 8),
            name: b[18..18 + n].to_vec(),
        })
    }
}

/// UUID en su forma habitual (`8-4-4-4-12`).
pub fn uuid_string(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_items_with_bounds() {
        let mut d = Vec::new();
        for (name, t) in [(b"a".as_slice(), 1u8), (b"dir".as_slice(), 2)] {
            d.extend_from_slice(&Key::new(257, 1, 0).to_bytes());
            d.extend_from_slice(&5u64.to_le_bytes());
            d.extend_from_slice(&0u16.to_le_bytes());
            d.extend_from_slice(&(name.len() as u16).to_le_bytes());
            d.push(t);
            d.extend_from_slice(name);
        }
        let (items, bad) = parse_dir_items(&d);
        assert!(!bad);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].name, b"dir");
        assert_eq!(
            FileType::from_dir_type(items[1].dir_type),
            FileType::Directory
        );
        let (items, bad) = parse_dir_items(&d[..d.len() - 1]);
        assert!(bad);
        assert_eq!(items.len(), 1);
        let (r, bad) = parse_inode_refs(256, &[1, 0, 0, 0, 0, 0, 0, 0, 2, 0, b'h', b'i']);
        assert!(!bad);
        assert_eq!(r[0].name, b"hi");
        assert!(parse_inode_refs(256, &[1, 0, 0, 0, 0, 0, 0, 0, 9, 0, b'h']).1);
        assert!(FileExtent::parse(&[0; 20]).is_err());
        let mut e = vec![0u8; 53];
        e[20] = 1;
        e[16] = 1;
        assert!(matches!(
            FileExtent::parse(&e).unwrap(),
            FileExtent {
                compression: Compression::Zlib,
                body: ExtentBody::Regular { .. },
                ..
            }
        ));
        assert_eq!(FileExtent::parse(&e[..30]).unwrap_err(), ExtentError::Short);
        e[20] = 9;
        assert_eq!(
            FileExtent::parse(&e).unwrap_err(),
            ExtentError::UnknownType(9)
        );
        assert!(RootItem::parse(&[0; 200]).is_none());
        assert!(RootItem::parse(&[0; 239]).is_some());
        assert!(RootRef::parse(&[0; 18]).is_none());
        assert_eq!(
            Timespec { sec: 0, nsec: 0 }.to_utc_string(),
            "1970-01-01 00:00:00"
        );
        assert_eq!(
            Timespec {
                sec: 1_700_000_000,
                nsec: 0
            }
            .to_utc_string(),
            "2023-11-14 22:13:20"
        );
        assert_eq!(FileType::from_mode(0o120777), FileType::Symlink);
        assert_eq!(uuid_string(&[0xab; 16]).len(), 36);
    }
}
