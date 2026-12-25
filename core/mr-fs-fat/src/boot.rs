//! Sector de arranque FAT12/16/32 (BPB): interpretación y validación estricta o tolerante.
//!
//! Fuente: Microsoft, *FAT32 File System Specification* 1.03 (fatgen103), *Boot Sector and BPB*,
//! *FAT Type Determination*, *FAT Data Structure* y *FAT32 FSInfo Sector Structure*. Reglas y
//! modos en `docs/investigacion/dmde-fase2/INV-04-fat.md` §8.2:
//!
//! - **Siempre exigido**: lo que hace falta para tener una geometría interpretable (tamaños,
//!   regiones, tipo por número de clústeres con la disposición coherente, FAT con sitio para
//!   todos los clústeres, raíz FAT32 dentro de los clústeres).
//! - **Exigido solo en modo estricto** (en tolerante queda como [`BootNote`]): salto x86, firma,
//!   byte de medio, como mucho 2 FAT, clúster de 32 KiB como máximo, totales sin conflicto,
//!   versión FAT32 0, raíz FAT12/16 alineada a sectores, `TotSec16` = 0 en FAT32.
//! - **Informativo**: etiqueta de tipo (`BS_FilSysType`) distinta del tipo calculado.

use std::fmt;

/// Bytes de un sector de arranque.
pub const BOOT_SIZE: usize = 512;
/// Clúster máximo conforme a la especificación (32 KiB).
pub const MAX_SPEC_CLUSTER: u32 = 32 * 1024;
/// Clúster máximo que se admite en modo tolerante (256 KiB: 128 sectores de 2048 B).
pub const MAX_TOLERANT_CLUSTER: u32 = 256 * 1024;
/// Número máximo de clústeres de FAT32 (los números de clúster deben quedar por debajo del valor
/// de clúster defectuoso 0x0FFFFFF7).
pub const MAX_FAT32_CLUSTERS: u32 = 0x0FFF_FFF5;
/// Límite de clústeres de FAT12 y de FAT16 (fatgen103).
pub const FAT12_LIMIT: u32 = 4085;
pub const FAT16_LIMIT: u32 = 65525;

/// Tipo de FAT (por el número de clústeres, nunca por la etiqueta).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FatType {
    Fat12,
    Fat16,
    Fat32,
}

impl FatType {
    pub fn code(self) -> &'static str {
        match self {
            FatType::Fat12 => "fat12",
            FatType::Fat16 => "fat16",
            FatType::Fat32 => "fat32",
        }
    }

    /// Bits por entrada de la FAT.
    pub fn entry_bits(self) -> u64 {
        match self {
            FatType::Fat12 => 12,
            FatType::Fat16 => 16,
            FatType::Fat32 => 32,
        }
    }

    /// Tipo que corresponde a un número de clústeres.
    pub fn from_clusters(clusters: u32) -> FatType {
        if clusters < FAT12_LIMIT {
            FatType::Fat12
        } else if clusters < FAT16_LIMIT {
            FatType::Fat16
        } else {
            FatType::Fat32
        }
    }
}

impl fmt::Display for FatType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FatType::Fat12 => "FAT12",
            FatType::Fat16 => "FAT16",
            FatType::Fat32 => "FAT32",
        })
    }
}

/// Modo de validación del arranque.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BootMode {
    /// Por defecto: solo arranques conformes a la especificación.
    #[default]
    Strict,
    /// Por petición explícita: acepta las desviaciones de [`BootNote`] y las informa.
    Tolerant,
}

impl BootMode {
    pub fn code(self) -> &'static str {
        match self {
            BootMode::Strict => "strict",
            BootMode::Tolerant => "tolerant",
        }
    }
}

/// Desviación de la especificación que el modo tolerante acepta (y el estricto rechaza), o
/// particularidad informativa que ningún modo rechaza.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootNote {
    NoJump,
    NoSignature,
    Media(u8),
    ManyFats(u32),
    LargeCluster(u32),
    /// `TotSec16` y `TotSec32` distintos de cero y distintos: se usa `TotSec16` (fatgen103).
    TotalSectorsConflict {
        tot16: u32,
        tot32: u32,
    },
    Fat32Version(u16),
    /// `RootEntCnt × 32` no es múltiplo de los bytes por sector.
    RootEntriesUnaligned(u32),
    /// FAT32 con `TotSec16` distinto de cero (y `TotSec32` a cero).
    Fat32TotSec16,
    /// Informativo: `BS_FilSysType` no coincide con el tipo calculado.
    TypeLabelMismatch {
        label: String,
    },
}

impl BootNote {
    pub fn code(&self) -> &'static str {
        match self {
            BootNote::NoJump => "boot_no_jump",
            BootNote::NoSignature => "boot_no_signature",
            BootNote::Media(_) => "boot_media",
            BootNote::ManyFats(_) => "boot_many_fats",
            BootNote::LargeCluster(_) => "boot_large_cluster",
            BootNote::TotalSectorsConflict { .. } => "boot_total_sectors_conflict",
            BootNote::Fat32Version(_) => "boot_fat32_version",
            BootNote::RootEntriesUnaligned(_) => "boot_root_entries_unaligned",
            BootNote::Fat32TotSec16 => "boot_fat32_totsec16",
            BootNote::TypeLabelMismatch { .. } => "boot_type_label_mismatch",
        }
    }

    /// `true` si el modo estricto rechaza el arranque por esta desviación.
    pub fn rejected_in_strict(&self) -> bool {
        !matches!(self, BootNote::TypeLabelMismatch { .. })
    }
}

impl fmt::Display for BootNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootNote::NoJump => write!(f, "el arranque no empieza por un salto x86"),
            BootNote::NoSignature => write!(f, "el arranque no tiene la firma 55 AA"),
            BootNote::Media(m) => write!(f, "byte de medio no válido: 0x{m:02X}"),
            BootNote::ManyFats(n) => write!(f, "{n} tablas FAT (la especificación admite 1 o 2)"),
            BootNote::LargeCluster(c) => {
                write!(f, "clúster de {c} bytes (la especificación admite hasta 32 KiB)")
            }
            BootNote::TotalSectorsConflict { tot16, tot32 } => write!(
                f,
                "total de sectores en conflicto (16 bits: {tot16}, 32 bits: {tot32}): se usa el de 16 bits"
            ),
            BootNote::Fat32Version(v) => write!(f, "versión FAT32 0x{v:04X} (se esperaba 0)"),
            BootNote::RootEntriesUnaligned(n) => write!(
                f,
                "{n} entradas de raíz no ocupan sectores completos"
            ),
            BootNote::Fat32TotSec16 => write!(f, "FAT32 con total de sectores de 16 bits"),
            BootNote::TypeLabelMismatch { label } => write!(
                f,
                "la etiqueta de tipo «{label}» no coincide con el tipo calculado por el número de clústeres"
            ),
        }
    }
}

/// Motivo por el que un sector no es un arranque FAT utilizable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootError {
    TooShort(usize),
    BytesPerSector(u16),
    SectorsPerCluster(u8),
    /// Clúster mayor de lo admitido incluso en modo tolerante.
    ClusterTooLarge(u32),
    ReservedZero,
    NoFats,
    FatSizeZero,
    TotalSectorsZero,
    /// Las regiones de sistema no dejan sitio para datos.
    NoDataRegion {
        first_data_sector: u64,
        total_sectors: u64,
    },
    NoClusters,
    TooManyClusters(u64),
    /// La disposición del BPB no corresponde al tipo calculado por el número de clústeres.
    LayoutMismatch {
        fat_type: FatType,
        detail: &'static str,
    },
    /// La FAT no tiene sitio para todos los clústeres.
    FatTooSmall {
        needed_entries: u64,
        capacity: u64,
    },
    /// `RootClus` de FAT32 fuera de los clústeres del volumen.
    RootCluster(u32),
    /// Desviación que el modo estricto no acepta.
    Strict(BootNote),
}

impl BootError {
    pub fn code(&self) -> &'static str {
        match self {
            BootError::TooShort(_) => "too_short",
            BootError::BytesPerSector(_) => "bytes_per_sector",
            BootError::SectorsPerCluster(_) => "sectors_per_cluster",
            BootError::ClusterTooLarge(_) => "cluster_too_large",
            BootError::ReservedZero => "reserved_zero",
            BootError::NoFats => "no_fats",
            BootError::FatSizeZero => "fat_size_zero",
            BootError::TotalSectorsZero => "total_sectors_zero",
            BootError::NoDataRegion { .. } => "no_data_region",
            BootError::NoClusters => "no_clusters",
            BootError::TooManyClusters(_) => "too_many_clusters",
            BootError::LayoutMismatch { .. } => "layout_mismatch",
            BootError::FatTooSmall { .. } => "fat_too_small",
            BootError::RootCluster(_) => "root_cluster",
            BootError::Strict(n) => n.code(),
        }
    }
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootError::TooShort(n) => write!(f, "sector de {n} bytes (se necesitan 512)"),
            BootError::BytesPerSector(b) => write!(f, "bytes por sector no válidos: {b}"),
            BootError::SectorsPerCluster(s) => write!(f, "sectores por clúster no válidos: {s}"),
            BootError::ClusterTooLarge(c) => write!(f, "clúster de {c} bytes: demasiado grande"),
            BootError::ReservedZero => write!(f, "sin sectores reservados"),
            BootError::NoFats => write!(f, "sin tablas FAT"),
            BootError::FatSizeZero => write!(f, "tamaño de FAT 0"),
            BootError::TotalSectorsZero => write!(f, "total de sectores 0"),
            BootError::NoDataRegion {
                first_data_sector,
                total_sectors,
            } => write!(
                f,
                "la región de datos empezaría en el sector {first_data_sector} de {total_sectors}"
            ),
            BootError::NoClusters => write!(f, "el volumen no tiene ningún clúster"),
            BootError::TooManyClusters(n) => {
                write!(f, "{n} clústeres: más de los que admite FAT32")
            }
            BootError::LayoutMismatch { fat_type, detail } => {
                write!(f, "disposición incoherente con {fat_type}: {detail}")
            }
            BootError::FatTooSmall {
                needed_entries,
                capacity,
            } => write!(
                f,
                "la FAT tiene sitio para {capacity} entradas y hacen falta {needed_entries}"
            ),
            BootError::RootCluster(c) => write!(f, "clúster de la raíz FAT32 no válido: {c}"),
            BootError::Strict(n) => write!(f, "{n} (no se admite en modo estricto)"),
        }
    }
}

/// Campos del arranque ya validados.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSector {
    pub oem_name: String,
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub cluster_size: u32,
    pub reserved_sectors: u32,
    pub num_fats: u32,
    pub root_entries: u32,
    pub total_sectors: u64,
    pub media: u8,
    /// Sectores de cada FAT.
    pub fat_sectors: u64,
    pub hidden_sectors: u32,
    pub fat_type: FatType,
    /// Clústeres de datos (`CountofClusters`): los números válidos van de 2 a `cluster_count + 1`.
    pub cluster_count: u32,
    pub root_dir_sectors: u64,
    pub first_data_sector: u64,
    /// FAT32: clúster inicial de la raíz (0 en FAT12/16).
    pub root_cluster: u32,
    /// FAT32: `BPB_ExtFlags` (bits 0-3 FAT activa, bit 7 reflejo desactivado).
    pub ext_flags: u16,
    pub fs_version: u16,
    pub fsinfo_sector: u16,
    pub backup_boot_sector: u16,
    /// Número de serie (si la firma extendida 0x29 está presente).
    pub volume_id: Option<u32>,
    /// Etiqueta del BPB (sin espacios finales) si la firma extendida está presente.
    pub volume_label: Option<String>,
    pub type_label: Option<String>,
    pub mode: BootMode,
    pub notes: Vec<BootNote>,
}

impl BootSector {
    /// Número de clúster válido más alto.
    pub fn max_cluster(&self) -> u32 {
        self.cluster_count + 1
    }

    /// Bytes del volumen según el arranque.
    pub fn volume_bytes(&self) -> u64 {
        self.total_sectors * u64::from(self.bytes_per_sector)
    }

    /// Desplazamiento en bytes de la copia `k` de la FAT.
    pub fn fat_offset(&self, k: u32) -> u64 {
        (u64::from(self.reserved_sectors) + u64::from(k) * self.fat_sectors)
            * u64::from(self.bytes_per_sector)
    }

    /// Bytes de cada FAT.
    pub fn fat_bytes(&self) -> u64 {
        self.fat_sectors * u64::from(self.bytes_per_sector)
    }

    /// Desplazamiento en bytes del directorio raíz fijo (FAT12/16).
    pub fn root_offset(&self) -> u64 {
        self.fat_offset(self.num_fats)
    }

    /// Desplazamiento en bytes de la región de datos (clúster 2).
    pub fn data_offset(&self) -> u64 {
        self.first_data_sector * u64::from(self.bytes_per_sector)
    }

    /// Desplazamiento en bytes del clúster `c` (2..=máximo).
    pub fn cluster_offset(&self, c: u32) -> Option<u64> {
        if c < 2 || c > self.max_cluster() {
            return None;
        }
        Some(self.data_offset() + u64::from(c - 2) * u64::from(self.cluster_size))
    }

    /// `true` si `first`, leído de una entrada borrada, puede haber perdido su palabra alta: solo
    /// en FAT32 con clústeres por encima de 0xFFFF. Algunos sistemas la ponen a cero al borrar, así
    /// que el clúster que queda es válido pero puede ser de otro fichero.
    pub fn start_high_word_doubtful(&self, first: u32) -> bool {
        self.fat_type == FatType::Fat32 && self.max_cluster() > 0xFFFF && first <= 0xFFFF
    }

    /// FAT32 con el reflejo desactivado: la FAT activa.
    pub fn active_fat(&self) -> Option<u32> {
        (self.fat_type == FatType::Fat32 && self.ext_flags & 0x80 != 0)
            .then_some(u32::from(self.ext_flags & 0x0F))
    }
}

fn le16(s: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([s[at], s[at + 1]])
}

fn le32(s: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([s[at], s[at + 1], s[at + 2], s[at + 3]])
}

fn text(bytes: &[u8]) -> String {
    let s: String = bytes
        .iter()
        .map(|&b| {
            if (0x20..0x7F).contains(&b) {
                char::from(b)
            } else {
                '?'
            }
        })
        .collect();
    s.trim_end().to_string()
}

/// Interpreta y valida un sector de arranque en el modo pedido.
pub fn parse_boot(s: &[u8], mode: BootMode) -> Result<BootSector, BootError> {
    if s.len() < BOOT_SIZE {
        return Err(BootError::TooShort(s.len()));
    }
    let mut notes = Vec::new();
    if !(s[0] == 0xEB && s[2] == 0x90 || s[0] == 0xE9) {
        notes.push(BootNote::NoJump);
    }
    if s[510] != 0x55 || s[511] != 0xAA {
        notes.push(BootNote::NoSignature);
    }
    let bps = le16(s, 0x0B);
    if !matches!(bps, 512 | 1024 | 2048 | 4096) {
        return Err(BootError::BytesPerSector(bps));
    }
    let spc_raw = s[0x0D];
    if spc_raw == 0 || !spc_raw.is_power_of_two() {
        return Err(BootError::SectorsPerCluster(spc_raw));
    }
    let bps = u32::from(bps);
    let spc = u32::from(spc_raw);
    let cluster_size = bps * spc;
    if cluster_size > MAX_TOLERANT_CLUSTER {
        return Err(BootError::ClusterTooLarge(cluster_size));
    }
    if cluster_size > MAX_SPEC_CLUSTER {
        notes.push(BootNote::LargeCluster(cluster_size));
    }
    let rsvd = u32::from(le16(s, 0x0E));
    if rsvd == 0 {
        return Err(BootError::ReservedZero);
    }
    let nfats = u32::from(s[0x10]);
    if nfats == 0 {
        return Err(BootError::NoFats);
    }
    if nfats > 2 {
        notes.push(BootNote::ManyFats(nfats));
    }
    let root_entries = u32::from(le16(s, 0x11));
    let tot16 = u32::from(le16(s, 0x13));
    let media = s[0x15];
    if !(media == 0xF0 || media >= 0xF8) {
        notes.push(BootNote::Media(media));
    }
    let fatsz16 = u64::from(le16(s, 0x16));
    let hidden = le32(s, 0x1C);
    let tot32 = le32(s, 0x20);
    let fatsz = if fatsz16 != 0 {
        fatsz16
    } else {
        u64::from(le32(s, 0x24))
    };
    if fatsz == 0 {
        return Err(BootError::FatSizeZero);
    }
    let total = if tot16 != 0 {
        if tot32 != 0 && tot32 != tot16 {
            notes.push(BootNote::TotalSectorsConflict { tot16, tot32 });
        }
        u64::from(tot16)
    } else {
        u64::from(tot32)
    };
    if total == 0 {
        return Err(BootError::TotalSectorsZero);
    }
    let root_bytes = u64::from(root_entries) * 32;
    let root_dir_sectors = root_bytes.div_ceil(u64::from(bps));
    if root_bytes % u64::from(bps) != 0 {
        notes.push(BootNote::RootEntriesUnaligned(root_entries));
    }
    // Todo cabe holgadamente en u64 (campos de 16 y 32 bits).
    let first_data_sector = u64::from(rsvd) + u64::from(nfats) * fatsz + root_dir_sectors;
    if first_data_sector >= total {
        return Err(BootError::NoDataRegion {
            first_data_sector,
            total_sectors: total,
        });
    }
    let clusters = (total - first_data_sector) / u64::from(spc);
    if clusters == 0 {
        return Err(BootError::NoClusters);
    }
    if clusters > u64::from(MAX_FAT32_CLUSTERS) {
        return Err(BootError::TooManyClusters(clusters));
    }
    let clusters = clusters as u32;
    let fat_type = FatType::from_clusters(clusters);
    // Disposición coherente con el tipo.
    let mismatch = |detail| BootError::LayoutMismatch { fat_type, detail };
    let mut root_cluster = 0;
    let mut ext_flags = 0;
    let mut fs_version = 0;
    let mut fsinfo_sector = 0;
    let mut backup_boot_sector = 0;
    let (sig_at, id_at, label_at, type_at) = if fat_type == FatType::Fat32 {
        if root_entries != 0 {
            return Err(mismatch("FAT32 con entradas de raíz fija"));
        }
        if fatsz16 != 0 {
            return Err(mismatch("FAT32 con tamaño de FAT de 16 bits"));
        }
        if tot16 != 0 {
            notes.push(BootNote::Fat32TotSec16);
        }
        ext_flags = le16(s, 0x28);
        fs_version = le16(s, 0x2A);
        if fs_version != 0 {
            notes.push(BootNote::Fat32Version(fs_version));
        }
        root_cluster = le32(s, 0x2C);
        if root_cluster < 2 || root_cluster > clusters + 1 {
            return Err(BootError::RootCluster(root_cluster));
        }
        fsinfo_sector = le16(s, 0x30);
        backup_boot_sector = le16(s, 0x32);
        (0x42, 0x43, 0x47, 0x52)
    } else {
        if root_entries == 0 {
            return Err(mismatch("FAT12/16 sin entradas de raíz"));
        }
        if fatsz16 == 0 {
            return Err(mismatch("FAT12/16 sin tamaño de FAT de 16 bits"));
        }
        (0x26, 0x27, 0x2B, 0x36)
    };
    let needed = (u64::from(clusters) + 2) * fat_type.entry_bits();
    let capacity_bits = fatsz * u64::from(bps) * 8;
    if capacity_bits < needed {
        return Err(BootError::FatTooSmall {
            needed_entries: u64::from(clusters) + 2,
            capacity: capacity_bits / fat_type.entry_bits(),
        });
    }
    let extended = s[sig_at] == 0x29;
    let (volume_id, volume_label, type_label) = if extended {
        (
            Some(le32(s, id_at)),
            Some(text(&s[label_at..label_at + 11])),
            Some(text(&s[type_at..type_at + 8])),
        )
    } else {
        (None, None, None)
    };
    if let Some(l) = &type_label {
        let expected = fat_type.to_string();
        let generic = l == "FAT";
        if l.starts_with("FAT") && !generic && *l != expected {
            notes.push(BootNote::TypeLabelMismatch { label: l.clone() });
        }
    }
    if mode == BootMode::Strict {
        if let Some(n) = notes.iter().find(|n| n.rejected_in_strict()) {
            return Err(BootError::Strict(n.clone()));
        }
    }
    Ok(BootSector {
        oem_name: text(&s[3..11]),
        bytes_per_sector: bps,
        sectors_per_cluster: spc,
        cluster_size,
        reserved_sectors: rsvd,
        num_fats: nfats,
        root_entries,
        total_sectors: total,
        media,
        fat_sectors: fatsz,
        hidden_sectors: hidden,
        fat_type,
        cluster_count: clusters,
        root_dir_sectors,
        first_data_sector,
        root_cluster,
        ext_flags,
        fs_version,
        fsinfo_sector,
        backup_boot_sector,
        volume_id,
        volume_label,
        type_label,
        mode,
        notes,
    })
}

/// `true` si los BPB de dos arranques describen el mismo volumen (bytes 0x0B..0x5A en FAT32).
pub fn same_bpb(a: &[u8], b: &[u8]) -> bool {
    a.len() >= 0x5A && b.len() >= 0x5A && a[0x0B..0x5A] == b[0x0B..0x5A]
}

/// Sector FSInfo de FAT32.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsInfo {
    /// Clústeres libres según FSInfo (`None` si vale 0xFFFFFFFF: desconocido).
    pub free_count: Option<u32>,
    /// Indicación de siguiente libre (`None` si 0xFFFFFFFF).
    pub next_free: Option<u32>,
}

/// Motivo por el que FSInfo no es válido.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsInfoError {
    LeadSignature(u32),
    StructSignature(u32),
    TrailSignature(u32),
}

impl fmt::Display for FsInfoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FsInfoError::LeadSignature(v) => write!(f, "firma inicial 0x{v:08X}"),
            FsInfoError::StructSignature(v) => write!(f, "firma de estructura 0x{v:08X}"),
            FsInfoError::TrailSignature(v) => write!(f, "firma final 0x{v:08X}"),
        }
    }
}

/// Interpreta un sector FSInfo (al menos 512 bytes).
pub fn parse_fsinfo(s: &[u8]) -> Result<FsInfo, FsInfoError> {
    let lead = le32(s, 0);
    if lead != 0x4161_5252 {
        return Err(FsInfoError::LeadSignature(lead));
    }
    let st = le32(s, 484);
    if st != 0x6141_7272 {
        return Err(FsInfoError::StructSignature(st));
    }
    let trail = le32(s, 508);
    if trail != 0xAA55_0000 {
        return Err(FsInfoError::TrailSignature(trail));
    }
    let opt = |v: u32| (v != 0xFFFF_FFFF).then_some(v);
    Ok(FsInfo {
        free_count: opt(le32(s, 488)),
        next_free: opt(le32(s, 492)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BPB FAT16 de 32 MiB (65536 sectores, 4 por clúster).
    fn fat16() -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        s[3..11].copy_from_slice(b"mkfs.fat");
        s[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        s[0x0D] = 4;
        s[0x0E..0x10].copy_from_slice(&4u16.to_le_bytes());
        s[0x10] = 2;
        s[0x11..0x13].copy_from_slice(&512u16.to_le_bytes());
        s[0x15] = 0xF8;
        s[0x16..0x18].copy_from_slice(&64u16.to_le_bytes());
        s[0x20..0x24].copy_from_slice(&65536u32.to_le_bytes());
        s[0x26] = 0x29;
        s[0x27..0x2B].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        s[0x2B..0x36].copy_from_slice(b"ETIQUETA   ");
        s[0x36..0x3E].copy_from_slice(b"FAT16   ");
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    #[test]
    fn a_conforming_fat16_boot_is_accepted_in_both_modes() {
        let b = parse_boot(&fat16(), BootMode::Strict).unwrap();
        assert_eq!(b.fat_type, FatType::Fat16);
        assert_eq!(b.root_dir_sectors, 32);
        assert_eq!(b.first_data_sector, 4 + 128 + 32);
        assert_eq!(b.cluster_count, ((65536 - 164) / 4) as u32);
        assert_eq!(b.volume_id, Some(0x1234_5678));
        assert_eq!(b.volume_label.as_deref(), Some("ETIQUETA"));
        assert!(b.notes.is_empty());
        assert_eq!(b.cluster_offset(2), Some(164 * 512));
        assert_eq!(b.cluster_offset(1), None);
        assert_eq!(b.cluster_offset(b.max_cluster() + 1), None);
        assert_eq!(parse_boot(&fat16(), BootMode::Tolerant).unwrap(), {
            let mut t = b.clone();
            t.mode = BootMode::Tolerant;
            t
        });
    }

    #[test]
    fn tolerant_mode_accepts_and_reports_what_strict_rejects() {
        type Mutation = fn(&mut Vec<u8>);
        let cases: [(Mutation, &str); 5] = [
            (|s| s[0] = 0, "boot_no_jump"),
            (|s| s[511] = 0, "boot_no_signature"),
            (|s| s[0x15] = 0x12, "boot_media"),
            (|s| s[0x10] = 3, "boot_many_fats"),
            (
                |s| s[0x13..0x15].copy_from_slice(&1000u16.to_le_bytes()),
                "boot_total_sectors_conflict",
            ),
        ];
        for (mutate, code) in cases {
            let mut s = fat16();
            mutate(&mut s);
            let e = parse_boot(&s, BootMode::Strict).unwrap_err();
            assert_eq!(e.code(), code);
            let b = parse_boot(&s, BootMode::Tolerant);
            // Con 3 FAT o 1000 sectores la geometría cambia, pero sigue siendo interpretable o
            // falla por un motivo estructural, nunca por la nota.
            match b {
                Ok(b) => assert!(b.notes.iter().any(|n| n.code() == code), "{code}"),
                Err(e) => assert!(!matches!(e, BootError::Strict(_)), "{code}: {e}"),
            }
        }
    }

    #[test]
    fn structural_errors_are_rejected_in_both_modes() {
        type Mutation = fn(&mut Vec<u8>);
        let cases: [(Mutation, &str); 7] = [
            (|s| s[0x0B] = 0x01, "bytes_per_sector"),
            (|s| s[0x0D] = 3, "sectors_per_cluster"),
            (|s| s[0x0E..0x10].fill(0), "reserved_zero"),
            (|s| s[0x10] = 0, "no_fats"),
            (
                |s| {
                    s[0x16..0x18].fill(0);
                    s[0x24..0x28].fill(0);
                },
                "fat_size_zero",
            ),
            (|s| s[0x20..0x24].fill(0), "total_sectors_zero"),
            (
                |s| s[0x16..0x18].copy_from_slice(&8u16.to_le_bytes()),
                "fat_too_small",
            ),
        ];
        for (mutate, code) in cases {
            let mut s = fat16();
            mutate(&mut s);
            for mode in [BootMode::Strict, BootMode::Tolerant] {
                assert_eq!(parse_boot(&s, mode).unwrap_err().code(), code);
            }
        }
        assert_eq!(
            parse_boot(&[0u8; 100], BootMode::Tolerant).unwrap_err(),
            BootError::TooShort(100)
        );
    }

    #[test]
    fn type_comes_from_the_cluster_count_not_the_label() {
        // Con 64 sectores por clúster el mismo BPB tiene menos de 4085 clústeres: FAT12.
        let mut s = fat16();
        s[0x0D] = 64;
        let b = parse_boot(&s, BootMode::Strict).unwrap();
        assert_eq!(b.fat_type, FatType::Fat12);
        assert_eq!(
            b.notes,
            vec![BootNote::TypeLabelMismatch {
                label: "FAT16".into()
            }]
        );
        assert_eq!(FatType::from_clusters(4084), FatType::Fat12);
        assert_eq!(FatType::from_clusters(4085), FatType::Fat16);
        assert_eq!(FatType::from_clusters(65524), FatType::Fat16);
        assert_eq!(FatType::from_clusters(65525), FatType::Fat32);
    }

    #[test]
    fn fsinfo_signatures_are_checked_and_unknown_counts_are_none() {
        let mut s = vec![0u8; 512];
        s[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
        s[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
        s[488..492].copy_from_slice(&100u32.to_le_bytes());
        s[492..496].copy_from_slice(&u32::MAX.to_le_bytes());
        s[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
        let i = parse_fsinfo(&s).unwrap();
        assert_eq!((i.free_count, i.next_free), (Some(100), None));
        s[510] = 0;
        assert!(matches!(
            parse_fsinfo(&s),
            Err(FsInfoError::TrailSignature(_))
        ));
    }
}
