//! Cabecera del volumen HFS+/HFSX (TN1150, «Volume Header») y envoltorio HFS («HFS Wrapper»).
//!
//! La cabecera ocupa 512 bytes a partir del byte 1024 del volumen; la copia alternativa, los 512
//! bytes que empiezan 1024 bytes antes del final. Todo es big-endian.
//!
//! **Validación** (como ADR-020): lo que hace falta para interpretar el volumen se exige siempre
//! ([`HeaderError`]); lo que la especificación pide pero no impide leer se rechaza en modo estricto
//! y en modo tolerante se acepta como [`HeaderNote`] (anomalía sospechosa).

use std::fmt;

use crate::read::{be16, be32, be64};
use crate::time::HfsTime;

/// Firma «H+».
pub const SIG_HFSPLUS: u16 = 0x482B;
/// Firma «HX».
pub const SIG_HFSX: u16 = 0x4858;
/// Firma «BD» del bloque maestro de HFS (envoltorio).
pub const SIG_HFS: u16 = 0x4244;
/// Desplazamiento de la cabecera dentro del volumen.
pub const HEADER_OFFSET: u64 = 1024;
/// Tamaño de la cabecera.
pub const HEADER_SIZE: usize = 512;
/// Mayor tamaño de bloque que se acepta en algún modo (en estricto, 64 KiB).
pub const MAX_BLOCK_SIZE: u32 = 1 << 26;

/// Bits de `attributes` (TN1150, «Volume Attributes»).
pub mod attr {
    pub const HARDWARE_LOCK: u32 = 1 << 7;
    pub const UNMOUNTED: u32 = 1 << 8;
    pub const SPARED_BLOCKS: u32 = 1 << 9;
    pub const NO_CACHE_REQUIRED: u32 = 1 << 10;
    pub const BOOT_VOLUME_INCONSISTENT: u32 = 1 << 11;
    pub const CATALOG_NODE_IDS_REUSED: u32 = 1 << 12;
    pub const JOURNALED: u32 = 1 << 13;
    pub const SOFTWARE_LOCK: u32 = 1 << 15;
}

/// Modo de validación de la cabecera y de los árboles B.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Se rechaza lo que no cumple la especificación (por defecto).
    #[default]
    Strict,
    /// Se acepta y se informa como anomalía lo que no impide leer.
    Tolerant,
}

impl Mode {
    pub fn code(self) -> &'static str {
        match self {
            Mode::Strict => "strict",
            Mode::Tolerant => "tolerant",
        }
    }
}

/// Variante del volumen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    HfsPlus,
    Hfsx,
}

impl Flavor {
    pub fn code(self) -> &'static str {
        match self {
            Flavor::HfsPlus => "hfsplus",
            Flavor::Hfsx => "hfsx",
        }
    }
}

impl fmt::Display for Flavor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Flavor::HfsPlus => "HFS+",
            Flavor::Hfsx => "HFSX",
        })
    }
}

/// Tramo de bloques de asignación (`HFSPlusExtentDescriptor`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct ExtentDescriptor {
    pub start_block: u32,
    pub block_count: u32,
}

/// Descripción de un fork (`HFSPlusForkData`, 80 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct ForkData {
    pub logical_size: u64,
    pub clump_size: u32,
    pub total_blocks: u32,
    pub extents: [ExtentDescriptor; 8],
}

impl ForkData {
    /// Tamaño en disco.
    pub const SIZE: usize = 80;

    /// Lee los 80 bytes de `b[at..]` (el llamador comprueba la longitud).
    pub fn parse(b: &[u8], at: usize) -> ForkData {
        let mut extents = [ExtentDescriptor::default(); 8];
        for (i, e) in extents.iter_mut().enumerate() {
            let p = at + 16 + i * 8;
            *e = ExtentDescriptor {
                start_block: be32(b, p),
                block_count: be32(b, p + 4),
            };
        }
        ForkData {
            logical_size: be64(b, at),
            clump_size: be32(b, at + 8),
            total_blocks: be32(b, at + 12),
            extents,
        }
    }

    /// Bloques que describen los 8 tramos del registro (hasta el primero vacío).
    pub fn record_blocks(&self) -> u64 {
        self.extents
            .iter()
            .take_while(|e| e.block_count != 0)
            .map(|e| u64::from(e.block_count))
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.logical_size == 0 && self.total_blocks == 0
    }
}

/// Fichero especial que describe la cabecera.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpecialFile {
    Allocation,
    Extents,
    Catalog,
    Attributes,
    Startup,
}

impl SpecialFile {
    pub const ALL: [SpecialFile; 5] = [
        SpecialFile::Allocation,
        SpecialFile::Extents,
        SpecialFile::Catalog,
        SpecialFile::Attributes,
        SpecialFile::Startup,
    ];

    /// Identificador de catálogo (CNID) reservado.
    pub fn cnid(self) -> u32 {
        match self {
            SpecialFile::Extents => 3,
            SpecialFile::Catalog => 4,
            SpecialFile::Allocation => 6,
            SpecialFile::Startup => 7,
            SpecialFile::Attributes => 8,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            SpecialFile::Allocation => "allocation",
            SpecialFile::Extents => "extents",
            SpecialFile::Catalog => "catalog",
            SpecialFile::Attributes => "attributes",
            SpecialFile::Startup => "startup",
        }
    }

    fn offset(self) -> usize {
        match self {
            SpecialFile::Allocation => 112,
            SpecialFile::Extents => 192,
            SpecialFile::Catalog => 272,
            SpecialFile::Attributes => 352,
            SpecialFile::Startup => 432,
        }
    }
}

/// Lo que impide interpretar una cabecera (en cualquier modo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderError {
    /// Ni «H+» ni «HX».
    Signature(u16),
    /// Tamaño de bloque que no es potencia de 2 entre 512 y 64 MiB.
    BlockSize(u32),
    TotalBlocksZero,
    /// El fichero de catálogo o el de extents no tienen ni tamaño ni primer tramo.
    MissingSpecialFile(SpecialFile),
    /// El primer tramo de un fichero especial se sale del volumen.
    SpecialFileOutside(SpecialFile),
    /// Una nota que el modo estricto no acepta.
    Strict(HeaderNote),
}

impl HeaderError {
    pub fn code(&self) -> &'static str {
        match self {
            HeaderError::Signature(_) => "header_signature",
            HeaderError::BlockSize(_) => "header_block_size",
            HeaderError::TotalBlocksZero => "header_total_blocks",
            HeaderError::MissingSpecialFile(_) => "header_special_file_missing",
            HeaderError::SpecialFileOutside(_) => "header_special_file_outside",
            HeaderError::Strict(n) => n.code(),
        }
    }
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderError::Signature(s) => write!(f, "firma 0x{s:04X} (ni H+ ni HX)"),
            HeaderError::BlockSize(b) => write!(f, "tamaño de bloque no válido ({b})"),
            HeaderError::TotalBlocksZero => write!(f, "el volumen no tiene bloques"),
            HeaderError::MissingSpecialFile(s) => {
                write!(f, "falta el fichero especial {}", s.code())
            }
            HeaderError::SpecialFileOutside(s) => write!(
                f,
                "el primer tramo del fichero especial {} se sale del volumen",
                s.code()
            ),
            HeaderError::Strict(n) => write!(f, "{n} (rechazado en modo estricto)"),
        }
    }
}

impl std::error::Error for HeaderError {}

/// Incumplimiento de la especificación que no impide leer (en tolerante, anomalía sospechosa).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderNote {
    /// Versión distinta de 4 («H+») o 5 («HX»).
    Version { flavor: Flavor, version: u16 },
    /// Bloque de más de 64 KiB.
    LargeBlock(u32),
    /// Más bloques libres que bloques.
    FreeBlocks { free: u32, total: u32 },
    /// Un tramo de un fichero especial se sale del volumen (no el primero).
    SpecialExtentOutside(SpecialFile),
    /// El tamaño lógico de un fichero especial supera sus bloques.
    SpecialSizeAboveBlocks(SpecialFile),
    /// Un fichero especial declara más bloques que el volumen.
    SpecialBlocksAboveVolume(SpecialFile),
    /// El fichero de asignación no tiene un bit por bloque.
    AllocationTooSmall { bytes: u64, needed: u64 },
}

impl HeaderNote {
    pub fn code(&self) -> &'static str {
        match self {
            HeaderNote::Version { .. } => "header_version",
            HeaderNote::LargeBlock(_) => "header_large_block",
            HeaderNote::FreeBlocks { .. } => "header_free_blocks",
            HeaderNote::SpecialExtentOutside(_) => "header_special_extent_outside",
            HeaderNote::SpecialSizeAboveBlocks(_) => "header_special_size",
            HeaderNote::SpecialBlocksAboveVolume(_) => "header_special_blocks",
            HeaderNote::AllocationTooSmall { .. } => "header_allocation_small",
        }
    }
}

impl fmt::Display for HeaderNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderNote::Version { flavor, version } => {
                write!(f, "versión {version} en un volumen {flavor}")
            }
            HeaderNote::LargeBlock(b) => write!(f, "bloque de {b} B (más de 64 KiB)"),
            HeaderNote::FreeBlocks { free, total } => {
                write!(f, "{free} bloques libres de {total}")
            }
            HeaderNote::SpecialExtentOutside(s) => {
                write!(f, "un tramo del fichero {} se sale del volumen", s.code())
            }
            HeaderNote::SpecialSizeAboveBlocks(s) => {
                write!(f, "el tamaño del fichero {} supera sus bloques", s.code())
            }
            HeaderNote::SpecialBlocksAboveVolume(s) => {
                write!(
                    f,
                    "el fichero {} declara más bloques que el volumen",
                    s.code()
                )
            }
            HeaderNote::AllocationTooSmall { bytes, needed } => write!(
                f,
                "el fichero de asignación tiene {bytes} B y necesita {needed}"
            ),
        }
    }
}

/// Cabecera interpretada (`HFSPlusVolumeHeader`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeHeader {
    pub flavor: Flavor,
    pub version: u16,
    pub attributes: u32,
    pub last_mounted_version: u32,
    pub journal_info_block: u32,
    /// Hora local (TN1150).
    pub create_date: HfsTime,
    pub modify_date: HfsTime,
    pub backup_date: HfsTime,
    pub checked_date: HfsTime,
    pub file_count: u32,
    pub folder_count: u32,
    pub block_size: u32,
    pub total_blocks: u32,
    pub free_blocks: u32,
    pub next_allocation: u32,
    pub next_catalog_id: u32,
    pub write_count: u32,
    pub encodings_bitmap: u64,
    pub finder_info: [u32; 8],
    pub allocation_file: ForkData,
    pub extents_file: ForkData,
    pub catalog_file: ForkData,
    pub attributes_file: ForkData,
    pub startup_file: ForkData,
    pub mode: Mode,
    /// Lo que el modo tolerante aceptó.
    pub notes: Vec<HeaderNote>,
}

impl VolumeHeader {
    /// Interpreta 512 bytes. Modo estricto: cualquier [`HeaderNote`] es un error.
    pub fn parse(b: &[u8], mode: Mode) -> Result<VolumeHeader, HeaderError> {
        if b.len() < HEADER_SIZE {
            return Err(HeaderError::Signature(0));
        }
        let sig = be16(b, 0);
        let flavor = match sig {
            SIG_HFSPLUS => Flavor::HfsPlus,
            SIG_HFSX => Flavor::Hfsx,
            s => return Err(HeaderError::Signature(s)),
        };
        let block_size = be32(b, 40);
        if !block_size.is_power_of_two() || !(512..=MAX_BLOCK_SIZE).contains(&block_size) {
            return Err(HeaderError::BlockSize(block_size));
        }
        let total_blocks = be32(b, 44);
        if total_blocks == 0 {
            return Err(HeaderError::TotalBlocksZero);
        }
        let mut finder_info = [0u32; 8];
        for (i, v) in finder_info.iter_mut().enumerate() {
            *v = be32(b, 80 + i * 4);
        }
        let fork = |s: SpecialFile| ForkData::parse(b, s.offset());
        let h = VolumeHeader {
            flavor,
            version: be16(b, 2),
            attributes: be32(b, 4),
            last_mounted_version: be32(b, 8),
            journal_info_block: be32(b, 12),
            create_date: HfsTime(be32(b, 16)),
            modify_date: HfsTime(be32(b, 20)),
            backup_date: HfsTime(be32(b, 24)),
            checked_date: HfsTime(be32(b, 28)),
            file_count: be32(b, 32),
            folder_count: be32(b, 36),
            block_size,
            total_blocks,
            free_blocks: be32(b, 48),
            next_allocation: be32(b, 52),
            next_catalog_id: be32(b, 64),
            write_count: be32(b, 68),
            encodings_bitmap: be64(b, 72),
            finder_info,
            allocation_file: fork(SpecialFile::Allocation),
            extents_file: fork(SpecialFile::Extents),
            catalog_file: fork(SpecialFile::Catalog),
            attributes_file: fork(SpecialFile::Attributes),
            startup_file: fork(SpecialFile::Startup),
            mode,
            notes: Vec::new(),
        };
        let mut notes = Vec::new();
        let expected = match flavor {
            Flavor::HfsPlus => 4,
            Flavor::Hfsx => 5,
        };
        if h.version != expected {
            notes.push(HeaderNote::Version {
                flavor,
                version: h.version,
            });
        }
        if block_size > 1 << 16 {
            notes.push(HeaderNote::LargeBlock(block_size));
        }
        if h.free_blocks > total_blocks {
            notes.push(HeaderNote::FreeBlocks {
                free: h.free_blocks,
                total: total_blocks,
            });
        }
        for s in SpecialFile::ALL {
            let f = h.fork(s);
            let required = matches!(
                s,
                SpecialFile::Catalog | SpecialFile::Extents | SpecialFile::Allocation
            );
            if required && (f.logical_size == 0 || f.extents[0].block_count == 0) {
                return Err(HeaderError::MissingSpecialFile(s));
            }
            for (i, e) in f.extents.iter().enumerate() {
                if e.block_count == 0 {
                    continue;
                }
                let end = u64::from(e.start_block) + u64::from(e.block_count);
                if end > u64::from(total_blocks) {
                    if i == 0 && required {
                        return Err(HeaderError::SpecialFileOutside(s));
                    }
                    notes.push(HeaderNote::SpecialExtentOutside(s));
                    break;
                }
            }
            if f.total_blocks > total_blocks {
                notes.push(HeaderNote::SpecialBlocksAboveVolume(s));
            }
            if f.logical_size > u64::from(f.total_blocks) * u64::from(block_size) {
                notes.push(HeaderNote::SpecialSizeAboveBlocks(s));
            }
        }
        let needed = u64::from(total_blocks).div_ceil(8);
        if h.allocation_file.logical_size < needed {
            notes.push(HeaderNote::AllocationTooSmall {
                bytes: h.allocation_file.logical_size,
                needed,
            });
        }
        if mode == Mode::Strict {
            if let Some(n) = notes.into_iter().next() {
                return Err(HeaderError::Strict(n));
            }
            return Ok(h);
        }
        Ok(VolumeHeader { notes, ..h })
    }

    pub fn fork(&self, s: SpecialFile) -> &ForkData {
        match s {
            SpecialFile::Allocation => &self.allocation_file,
            SpecialFile::Extents => &self.extents_file,
            SpecialFile::Catalog => &self.catalog_file,
            SpecialFile::Attributes => &self.attributes_file,
            SpecialFile::Startup => &self.startup_file,
        }
    }

    /// Bytes que ocupan los bloques del volumen.
    pub fn volume_bytes(&self) -> u64 {
        u64::from(self.total_blocks) * u64::from(self.block_size)
    }

    pub fn has(&self, bit: u32) -> bool {
        self.attributes & bit != 0
    }

    /// `lastMountedVersion` como texto de cuatro caracteres («10.0», «HFSJ», «H+Lx»...).
    pub fn last_mounted_text(&self) -> String {
        self.last_mounted_version
            .to_be_bytes()
            .iter()
            .map(|&c| {
                if c.is_ascii_graphic() || c == b' ' {
                    c as char
                } else {
                    '.'
                }
            })
            .collect()
    }

    /// Campos que difieren entre dos cabeceras (para comparar con la copia alternativa). Solo los
    /// que describen la geometría y los ficheros especiales: los contadores y las fechas cambian
    /// legítimamente entre escrituras.
    pub fn differing_fields(&self, other: &VolumeHeader) -> Vec<&'static str> {
        let mut d = Vec::new();
        if self.flavor != other.flavor {
            d.push("signature");
        }
        if self.block_size != other.block_size {
            d.push("block_size");
        }
        if self.total_blocks != other.total_blocks {
            d.push("total_blocks");
        }
        for s in SpecialFile::ALL {
            let (a, b) = (self.fork(s), other.fork(s));
            if a.extents != b.extents || a.total_blocks != b.total_blocks {
                d.push(match s {
                    SpecialFile::Allocation => "allocation_file",
                    SpecialFile::Extents => "extents_file",
                    SpecialFile::Catalog => "catalog_file",
                    SpecialFile::Attributes => "attributes_file",
                    SpecialFile::Startup => "startup_file",
                });
            }
        }
        d
    }
}

/// Volumen HFS+ dentro de un envoltorio HFS (TN1150, «HFS Wrapper»).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wrapper {
    /// Byte del origen donde empieza el volumen HFS+.
    pub offset: u64,
    /// Bytes del volumen HFS+ (tramo incrustado).
    pub length: u64,
    pub hfs_block_size: u32,
}

/// Si `mdb` (512 bytes en el byte 1024 del origen) es un bloque maestro HFS con un volumen HFS+
/// incrustado, su posición. `None` si no lo es o si los campos no son coherentes.
pub fn parse_wrapper(mdb: &[u8]) -> Option<Wrapper> {
    if mdb.len() < 130 || be16(mdb, 0) != SIG_HFS || be16(mdb, 124) != SIG_HFSPLUS {
        return None;
    }
    let block = be32(mdb, 20);
    if block == 0 || !block.is_multiple_of(512) {
        return None;
    }
    let first_sector = u64::from(be16(mdb, 28));
    let start = u64::from(be16(mdb, 126));
    let count = u64::from(be16(mdb, 128));
    if count == 0 {
        return None;
    }
    Some(Wrapper {
        offset: first_sector * 512 + start * u64::from(block),
        length: count * u64::from(block),
        hfs_block_size: block,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Vec<u8> {
        let mut b = vec![0u8; 512];
        b[0..2].copy_from_slice(&SIG_HFSPLUS.to_be_bytes());
        b[2..4].copy_from_slice(&4u16.to_be_bytes());
        b[40..44].copy_from_slice(&4096u32.to_be_bytes());
        b[44..48].copy_from_slice(&1000u32.to_be_bytes());
        b[48..52].copy_from_slice(&10u32.to_be_bytes());
        for (s, start) in [
            (SpecialFile::Allocation, 1u32),
            (SpecialFile::Extents, 2),
            (SpecialFile::Catalog, 3),
        ] {
            let o = s.offset();
            b[o..o + 8].copy_from_slice(&4096u64.to_be_bytes());
            b[o + 12..o + 16].copy_from_slice(&1u32.to_be_bytes());
            b[o + 16..o + 20].copy_from_slice(&start.to_be_bytes());
            b[o + 20..o + 24].copy_from_slice(&1u32.to_be_bytes());
        }
        b
    }

    #[test]
    fn strict_and_tolerant_validation() {
        let b = header();
        let h = VolumeHeader::parse(&b, Mode::Strict).unwrap();
        assert_eq!(h.flavor, Flavor::HfsPlus);
        assert_eq!(h.volume_bytes(), 4096 * 1000);
        assert!(h.differing_fields(&h).is_empty());
        let mut v = b.clone();
        v[2..4].copy_from_slice(&5u16.to_be_bytes());
        let e = VolumeHeader::parse(&v, Mode::Strict).unwrap_err();
        assert_eq!(e.code(), "header_version");
        let t = VolumeHeader::parse(&v, Mode::Tolerant).unwrap();
        assert_eq!(t.notes.len(), 1);
        let mut v = b.clone();
        v[40..44].copy_from_slice(&3000u32.to_be_bytes());
        assert_eq!(
            VolumeHeader::parse(&v, Mode::Tolerant).unwrap_err(),
            HeaderError::BlockSize(3000)
        );
        let mut v = b.clone();
        v[0] = b'X';
        assert_eq!(
            VolumeHeader::parse(&v, Mode::Tolerant).unwrap_err().code(),
            "header_signature"
        );
        // Catálogo fuera del volumen: error en cualquier modo.
        let mut v = b.clone();
        let o = SpecialFile::Catalog.offset();
        v[o + 16..o + 20].copy_from_slice(&5000u32.to_be_bytes());
        assert_eq!(
            VolumeHeader::parse(&v, Mode::Tolerant).unwrap_err(),
            HeaderError::SpecialFileOutside(SpecialFile::Catalog)
        );
        // Libres por encima del total: solo tolerante.
        let mut v = b;
        v[48..52].copy_from_slice(&2000u32.to_be_bytes());
        assert!(VolumeHeader::parse(&v, Mode::Strict).is_err());
        assert_eq!(
            VolumeHeader::parse(&v, Mode::Tolerant).unwrap().notes[0].code(),
            "header_free_blocks"
        );
    }

    #[test]
    fn wrapper() {
        let mut m = vec![0u8; 512];
        m[0..2].copy_from_slice(&SIG_HFS.to_be_bytes());
        m[20..24].copy_from_slice(&1024u32.to_be_bytes());
        m[28..30].copy_from_slice(&16u16.to_be_bytes());
        m[124..126].copy_from_slice(&SIG_HFSPLUS.to_be_bytes());
        m[126..128].copy_from_slice(&3u16.to_be_bytes());
        m[128..130].copy_from_slice(&100u16.to_be_bytes());
        let w = parse_wrapper(&m).unwrap();
        assert_eq!(w.offset, 16 * 512 + 3 * 1024);
        assert_eq!(w.length, 100 * 1024);
        m[128..130].copy_from_slice(&0u16.to_be_bytes());
        assert!(parse_wrapper(&m).is_none());
        assert!(parse_wrapper(&m[..10]).is_none());
    }
}
