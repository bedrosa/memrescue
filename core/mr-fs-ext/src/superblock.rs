//! Superbloque Ext2/3/4 (documentación del núcleo Linux, `Documentation/filesystems/ext4`,
//! apartado *Super Block*; `INV-04-ext.md` §3.1 y §8.2).
//!
//! El superbloque mide 1024 bytes y empieza en el byte 1024 del volumen (las copias, en el primer
//! bloque de algunos grupos). [`parse_superblock`] tiene dos niveles de exigencia, como el arranque
//! FAT (ADR-020):
//!
//! - **Siempre** ([`SuperError`]): lo necesario para una geometría interpretable (firma 0xEF53,
//!   tamaño de bloque de 1 a 64 KiB, bloques e inodos por grupo dentro del mapa de bits de un
//!   bloque, tamaño de inodo potencia de 2 entre 128 y el bloque, primer bloque de datos 0 o 1,
//!   número de grupos acotado, descriptores de 64 bits coherentes) y que no sea un diario externo.
//! - **Solo en modo estricto** ([`SuperNote`] con [`SuperNote::rejected_in_strict`]): revisión
//!   desconocida, recuento de inodos incoherente, primer bloque de datos inesperado,
//!   características incompatibles desconocidas o no soportadas y suma de comprobación
//!   (`metadata_csum`) incorrecta. En modo tolerante son anomalías sospechosas.
//! - **Informativo**: estado no limpio, errores registrados, diario por reproducir, huérfanos,
//!   características de solo lectura desconocidas, cifrado, nombres sin distinguir mayúsculas.

use std::fmt;

use crate::crc::crc32c_raw;
use crate::read::{le16, le32};

/// Tamaño del superbloque.
pub const SUPERBLOCK_SIZE: usize = 1024;
/// Desplazamiento del superbloque principal.
pub const SUPERBLOCK_OFFSET: u64 = 1024;
/// Firma `s_magic`.
pub const EXT_MAGIC: u16 = 0xEF53;
/// Máximo de grupos que se cargan (límite de memoria: 128 TiB con bloques de 4 KiB).
pub const MAX_GROUPS: u64 = 1 << 20;

/// Características compatibles (`s_feature_compat`).
pub mod compat {
    pub const DIR_PREALLOC: u32 = 0x1;
    pub const IMAGIC_INODES: u32 = 0x2;
    pub const HAS_JOURNAL: u32 = 0x4;
    pub const EXT_ATTR: u32 = 0x8;
    pub const RESIZE_INODE: u32 = 0x10;
    pub const DIR_INDEX: u32 = 0x20;
    pub const LAZY_BG: u32 = 0x40;
    pub const EXCLUDE_BITMAP: u32 = 0x100;
    pub const SPARSE_SUPER2: u32 = 0x200;
    pub const FAST_COMMIT: u32 = 0x400;
    pub const STABLE_INODES: u32 = 0x800;
    pub const ORPHAN_FILE: u32 = 0x1000;
}

/// Características incompatibles (`s_feature_incompat`).
pub mod incompat {
    pub const COMPRESSION: u32 = 0x1;
    pub const FILETYPE: u32 = 0x2;
    pub const RECOVER: u32 = 0x4;
    pub const JOURNAL_DEV: u32 = 0x8;
    pub const META_BG: u32 = 0x10;
    pub const EXTENTS: u32 = 0x40;
    pub const BIT64: u32 = 0x80;
    pub const MMP: u32 = 0x100;
    pub const FLEX_BG: u32 = 0x200;
    pub const EA_INODE: u32 = 0x400;
    pub const DIRDATA: u32 = 0x1000;
    pub const CSUM_SEED: u32 = 0x2000;
    pub const LARGEDIR: u32 = 0x4000;
    pub const INLINE_DATA: u32 = 0x8000;
    pub const ENCRYPT: u32 = 0x10000;
    pub const CASEFOLD: u32 = 0x20000;
    /// Las que este lector entiende (las demás se rechazan en modo estricto).
    pub const KNOWN: u32 = FILETYPE
        | RECOVER
        | META_BG
        | EXTENTS
        | BIT64
        | MMP
        | FLEX_BG
        | EA_INODE
        | CSUM_SEED
        | LARGEDIR
        | INLINE_DATA
        | ENCRYPT
        | CASEFOLD;
}

/// Características de solo lectura (`s_feature_ro_compat`).
pub mod ro_compat {
    pub const SPARSE_SUPER: u32 = 0x1;
    pub const LARGE_FILE: u32 = 0x2;
    pub const BTREE_DIR: u32 = 0x4;
    pub const HUGE_FILE: u32 = 0x8;
    pub const GDT_CSUM: u32 = 0x10;
    pub const DIR_NLINK: u32 = 0x20;
    pub const EXTRA_ISIZE: u32 = 0x40;
    pub const HAS_SNAPSHOT: u32 = 0x80;
    pub const QUOTA: u32 = 0x100;
    pub const BIGALLOC: u32 = 0x200;
    pub const METADATA_CSUM: u32 = 0x400;
    pub const REPLICA: u32 = 0x800;
    pub const READONLY: u32 = 0x1000;
    pub const PROJECT: u32 = 0x2000;
    pub const SHARED_BLOCKS: u32 = 0x4000;
    pub const VERITY: u32 = 0x8000;
    pub const ORPHAN_PRESENT: u32 = 0x10000;
    pub const KNOWN: u32 = 0x1FFFF;
}

const COMPAT_NAMES: &[(u32, &str)] = &[
    (compat::DIR_PREALLOC, "dir_prealloc"),
    (compat::IMAGIC_INODES, "imagic_inodes"),
    (compat::HAS_JOURNAL, "has_journal"),
    (compat::EXT_ATTR, "ext_attr"),
    (compat::RESIZE_INODE, "resize_inode"),
    (compat::DIR_INDEX, "dir_index"),
    (compat::LAZY_BG, "lazy_bg"),
    (compat::EXCLUDE_BITMAP, "exclude_bitmap"),
    (compat::SPARSE_SUPER2, "sparse_super2"),
    (compat::FAST_COMMIT, "fast_commit"),
    (compat::STABLE_INODES, "stable_inodes"),
    (compat::ORPHAN_FILE, "orphan_file"),
];

const INCOMPAT_NAMES: &[(u32, &str)] = &[
    (incompat::COMPRESSION, "compression"),
    (incompat::FILETYPE, "filetype"),
    (incompat::RECOVER, "needs_recovery"),
    (incompat::JOURNAL_DEV, "journal_dev"),
    (incompat::META_BG, "meta_bg"),
    (incompat::EXTENTS, "extent"),
    (incompat::BIT64, "64bit"),
    (incompat::MMP, "mmp"),
    (incompat::FLEX_BG, "flex_bg"),
    (incompat::EA_INODE, "ea_inode"),
    (incompat::DIRDATA, "dirdata"),
    (incompat::CSUM_SEED, "metadata_csum_seed"),
    (incompat::LARGEDIR, "large_dir"),
    (incompat::INLINE_DATA, "inline_data"),
    (incompat::ENCRYPT, "encrypt"),
    (incompat::CASEFOLD, "casefold"),
];

const RO_COMPAT_NAMES: &[(u32, &str)] = &[
    (ro_compat::SPARSE_SUPER, "sparse_super"),
    (ro_compat::LARGE_FILE, "large_file"),
    (ro_compat::BTREE_DIR, "btree_dir"),
    (ro_compat::HUGE_FILE, "huge_file"),
    (ro_compat::GDT_CSUM, "uninit_bg"),
    (ro_compat::DIR_NLINK, "dir_nlink"),
    (ro_compat::EXTRA_ISIZE, "extra_isize"),
    (ro_compat::HAS_SNAPSHOT, "snapshot"),
    (ro_compat::QUOTA, "quota"),
    (ro_compat::BIGALLOC, "bigalloc"),
    (ro_compat::METADATA_CSUM, "metadata_csum"),
    (ro_compat::REPLICA, "replica"),
    (ro_compat::READONLY, "read-only"),
    (ro_compat::PROJECT, "project"),
    (ro_compat::SHARED_BLOCKS, "shared_blocks"),
    (ro_compat::VERITY, "verity"),
    (ro_compat::ORPHAN_PRESENT, "orphan_present"),
];

fn names(bits: u32, table: &[(u32, &'static str)], out: &mut Vec<String>) {
    let mut rest = bits;
    for &(b, n) in table {
        if bits & b != 0 {
            out.push(n.to_string());
            rest &= !b;
        }
    }
    for k in 0..32 {
        if rest & (1 << k) != 0 {
            out.push(format!("0x{:X}", 1u32 << k));
        }
    }
}

/// Modo de validación.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SuperMode {
    #[default]
    Strict,
    Tolerant,
}

impl SuperMode {
    pub fn code(self) -> &'static str {
        match self {
            SuperMode::Strict => "strict",
            SuperMode::Tolerant => "tolerant",
        }
    }
}

/// Defecto que impide interpretar el superbloque (en cualquier modo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuperError {
    Magic {
        found: u16,
    },
    BlockSize {
        log: u32,
    },
    ClusterSize {
        log_block: u32,
        log_cluster: u32,
    },
    BlocksPerGroup {
        value: u32,
        max: u32,
    },
    InodesPerGroup {
        value: u32,
        max: u32,
    },
    InodeSize {
        value: u16,
    },
    FirstDataBlock {
        value: u32,
    },
    NoBlocks {
        blocks: u64,
        first_data_block: u32,
    },
    TooManyGroups {
        groups: u64,
    },
    DescSize {
        value: u16,
    },
    FirstInode {
        value: u32,
    },
    /// Es un diario externo (`journal_dev`), no un sistema de archivos.
    JournalDevice,
    /// Rechazo del modo estricto.
    Strict(SuperNote),
}

impl SuperError {
    pub fn code(&self) -> &'static str {
        match self {
            SuperError::Magic { .. } => "sb_magic",
            SuperError::BlockSize { .. } => "sb_block_size",
            SuperError::ClusterSize { .. } => "sb_cluster_size",
            SuperError::BlocksPerGroup { .. } => "sb_blocks_per_group",
            SuperError::InodesPerGroup { .. } => "sb_inodes_per_group",
            SuperError::InodeSize { .. } => "sb_inode_size",
            SuperError::FirstDataBlock { .. } => "sb_first_data_block",
            SuperError::NoBlocks { .. } => "sb_no_blocks",
            SuperError::TooManyGroups { .. } => "sb_too_many_groups",
            SuperError::DescSize { .. } => "sb_desc_size",
            SuperError::FirstInode { .. } => "sb_first_inode",
            SuperError::JournalDevice => "sb_journal_device",
            SuperError::Strict(n) => n.code(),
        }
    }
}

impl fmt::Display for SuperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SuperError::Magic { found } => write!(f, "firma 0x{found:04X} (se espera 0xEF53)"),
            SuperError::BlockSize { log } => {
                write!(f, "tamaño de bloque 1024 << {log} fuera de 1 a 64 KiB")
            }
            SuperError::ClusterSize {
                log_block,
                log_cluster,
            } => write!(
                f,
                "clúster (1024 << {log_cluster}) menor que el bloque (1024 << {log_block}) o mayor que 2^30"
            ),
            SuperError::BlocksPerGroup { value, max } => {
                write!(f, "{value} bloques por grupo (de 1 a {max})")
            }
            SuperError::InodesPerGroup { value, max } => {
                write!(f, "{value} inodos por grupo (de 1 a {max})")
            }
            SuperError::InodeSize { value } => write!(
                f,
                "tamaño de inodo {value} (potencia de 2 desde 128 hasta el tamaño de bloque)"
            ),
            SuperError::FirstDataBlock { value } => {
                write!(f, "primer bloque de datos {value} (0 o 1)")
            }
            SuperError::NoBlocks {
                blocks,
                first_data_block,
            } => write!(
                f,
                "{blocks} bloques con el primer bloque de datos en {first_data_block}: no hay grupos"
            ),
            SuperError::TooManyGroups { groups } => {
                write!(f, "{groups} grupos (máximo {MAX_GROUPS})")
            }
            SuperError::DescSize { value } => write!(
                f,
                "descriptores de grupo de {value} bytes con 64bit (potencia de 2 entre 64 y 1024)"
            ),
            SuperError::FirstInode { value } => {
                write!(f, "primer inodo no reservado {value} (al menos 11 en la revisión 1)")
            }
            SuperError::JournalDevice => write!(
                f,
                "es un dispositivo de diario externo (journal_dev), no un sistema de archivos"
            ),
            SuperError::Strict(n) => write!(f, "{n} (rechazado en modo estricto)"),
        }
    }
}

/// Observación sobre el superbloque. Las que [`SuperNote::rejected_in_strict`] rechazan el
/// superbloque en modo estricto; en tolerante son anomalías sospechosas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuperNote {
    RevLevel {
        value: u32,
    },
    InodesCount {
        declared: u32,
        expected: u64,
    },
    FirstDataBlockUnexpected {
        value: u32,
        expected: u32,
    },
    UnknownIncompat {
        bits: u32,
    },
    /// `compression` o `dirdata`: los datos o los directorios no se interpretan bien.
    UnsupportedIncompat {
        name: &'static str,
    },
    Checksum {
        stored: u32,
        computed: u32,
    },
    ChecksumType {
        value: u8,
    },
    // Informativas.
    NotClean {
        state: u16,
    },
    ErrorsRecorded {
        count: u32,
    },
    NeedsRecovery,
    OrphansPending,
    UnknownRoCompat {
        bits: u32,
    },
    Encrypted,
    Casefold,
    Mmp,
}

impl SuperNote {
    pub fn code(&self) -> &'static str {
        match self {
            SuperNote::RevLevel { .. } => "sb_rev_level",
            SuperNote::InodesCount { .. } => "sb_inodes_count",
            SuperNote::FirstDataBlockUnexpected { .. } => "sb_first_data_block_unexpected",
            SuperNote::UnknownIncompat { .. } => "sb_unknown_incompat",
            SuperNote::UnsupportedIncompat { .. } => "sb_unsupported_incompat",
            SuperNote::Checksum { .. } => "sb_checksum",
            SuperNote::ChecksumType { .. } => "sb_checksum_type",
            SuperNote::NotClean { .. } => "sb_not_clean",
            SuperNote::ErrorsRecorded { .. } => "sb_errors_recorded",
            SuperNote::NeedsRecovery => "journal_needs_recovery",
            SuperNote::OrphansPending => "sb_orphans_pending",
            SuperNote::UnknownRoCompat { .. } => "sb_unknown_ro_compat",
            SuperNote::Encrypted => "sb_encrypt",
            SuperNote::Casefold => "sb_casefold",
            SuperNote::Mmp => "sb_mmp",
        }
    }

    /// `true` si el modo estricto rechaza el superbloque por esta observación.
    pub fn rejected_in_strict(&self) -> bool {
        matches!(
            self,
            SuperNote::RevLevel { .. }
                | SuperNote::InodesCount { .. }
                | SuperNote::FirstDataBlockUnexpected { .. }
                | SuperNote::UnknownIncompat { .. }
                | SuperNote::UnsupportedIncompat { .. }
                | SuperNote::Checksum { .. }
                | SuperNote::ChecksumType { .. }
        )
    }
}

impl fmt::Display for SuperNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SuperNote::RevLevel { value } => write!(f, "revisión {value} desconocida (0 o 1)"),
            SuperNote::InodesCount { declared, expected } => write!(
                f,
                "el superbloque declara {declared} inodos y los grupos dan {expected}"
            ),
            SuperNote::FirstDataBlockUnexpected { value, expected } => write!(
                f,
                "primer bloque de datos {value} y por el tamaño de bloque se espera {expected}"
            ),
            SuperNote::UnknownIncompat { bits } => write!(
                f,
                "características incompatibles desconocidas 0x{bits:X}: la lectura puede ser errónea"
            ),
            SuperNote::UnsupportedIncompat { name } => write!(
                f,
                "característica incompatible no soportada «{name}»: la lectura puede ser errónea"
            ),
            SuperNote::Checksum { stored, computed } => write!(
                f,
                "suma del superbloque 0x{stored:08X} y la calculada es 0x{computed:08X}"
            ),
            SuperNote::ChecksumType { value } => {
                write!(f, "tipo de suma de comprobación {value} (se espera 1, crc32c)")
            }
            SuperNote::NotClean { state } => write!(
                f,
                "el volumen no se desmontó limpio (estado 0x{state:X})"
            ),
            SuperNote::ErrorsRecorded { count } => write!(
                f,
                "el núcleo registró errores en el volumen ({count} según el superbloque)"
            ),
            SuperNote::NeedsRecovery => write!(
                f,
                "el diario tiene transacciones sin reproducir: los metadatos pueden estar desfasados (no se reproduce)"
            ),
            SuperNote::OrphansPending => write!(
                f,
                "hay inodos huérfanos pendientes de liberar"
            ),
            SuperNote::UnknownRoCompat { bits } => write!(
                f,
                "características de solo lectura desconocidas 0x{bits:X} (no impiden leer)"
            ),
            SuperNote::Encrypted => write!(
                f,
                "el volumen admite cifrado: los nombres y datos de los directorios cifrados no se descifran"
            ),
            SuperNote::Casefold => write!(
                f,
                "el volumen admite directorios sin distinguir mayúsculas (casefold)"
            ),
            SuperNote::Mmp => write!(f, "protección de montaje múltiple (mmp) activada"),
        }
    }
}

/// Superbloque interpretado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub r_blocks_count: u64,
    pub free_blocks_count: u64,
    pub free_inodes_count: u32,
    pub first_data_block: u32,
    pub log_block_size: u32,
    pub block_size: u32,
    /// Bloques por clúster (1 sin `bigalloc`).
    pub cluster_ratio: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub mount_time: i64,
    pub write_time: i64,
    pub mkfs_time: i64,
    pub last_check: i64,
    pub mount_count: u16,
    pub state: u16,
    pub errors_behaviour: u16,
    pub rev_level: u32,
    pub minor_rev_level: u16,
    pub creator_os: u32,
    pub first_ino: u32,
    pub inode_size: u16,
    pub block_group_nr: u16,
    pub feature_compat: u32,
    pub feature_incompat: u32,
    pub feature_ro_compat: u32,
    pub uuid: [u8; 16],
    /// Etiqueta (bytes hasta el primer cero).
    pub volume_name: Vec<u8>,
    pub last_mounted: Vec<u8>,
    pub reserved_gdt_blocks: u16,
    pub journal_inum: u32,
    pub journal_dev: u32,
    pub journal_uuid: [u8; 16],
    pub last_orphan: u32,
    pub hash_seed: [u32; 4],
    pub def_hash_version: u8,
    /// Tamaño efectivo de un descriptor de grupo (32 sin `64bit`).
    pub desc_size: u16,
    pub first_meta_bg: u32,
    pub min_extra_isize: u16,
    pub want_extra_isize: u16,
    pub flags: u32,
    pub log_groups_per_flex: u8,
    pub checksum_type: u8,
    pub backup_bgs: [u32; 2],
    pub checksum_seed_field: u32,
    pub encoding: u16,
    pub error_count: u32,
    pub checksum: u32,
    /// `Some(ok)` con `metadata_csum`.
    pub checksum_ok: Option<bool>,
    /// Semilla de las sumas de comprobación de metadatos (con `metadata_csum`).
    pub csum_seed: u32,
    pub group_count: u32,
    pub mode: SuperMode,
    pub notes: Vec<SuperNote>,
}

fn time32(lo: u32, hi: u8) -> i64 {
    i64::from(lo) | (i64::from(hi) << 32)
}

/// Interpreta el superbloque `raw` (1024 bytes) con el modo pedido.
pub fn parse_superblock(raw: &[u8], mode: SuperMode) -> Result<Superblock, SuperError> {
    if raw.len() < SUPERBLOCK_SIZE {
        return Err(SuperError::Magic { found: 0 });
    }
    let magic = le16(raw, 0x38);
    if magic != EXT_MAGIC {
        return Err(SuperError::Magic { found: magic });
    }
    let fi = le32(raw, 0x60);
    if fi & incompat::JOURNAL_DEV != 0 {
        return Err(SuperError::JournalDevice);
    }
    let fc = le32(raw, 0x5C);
    let fro = le32(raw, 0x64);
    let log_block_size = le32(raw, 0x18);
    if log_block_size > 6 {
        return Err(SuperError::BlockSize {
            log: log_block_size,
        });
    }
    let block_size = 1024u32 << log_block_size;
    let bigalloc = fro & ro_compat::BIGALLOC != 0;
    let log_cluster = le32(raw, 0x1C);
    let cluster_ratio = if bigalloc {
        if log_cluster < log_block_size || log_cluster > 20 {
            return Err(SuperError::ClusterSize {
                log_block: log_block_size,
                log_cluster,
            });
        }
        1u32 << (log_cluster - log_block_size)
    } else {
        1
    };
    let bits = 8 * block_size;
    let blocks_per_group = le32(raw, 0x20);
    let max_bpg = bits.saturating_mul(cluster_ratio);
    if blocks_per_group == 0 || blocks_per_group > max_bpg {
        return Err(SuperError::BlocksPerGroup {
            value: blocks_per_group,
            max: max_bpg,
        });
    }
    let inodes_per_group = le32(raw, 0x28);
    if inodes_per_group == 0 || inodes_per_group > bits {
        return Err(SuperError::InodesPerGroup {
            value: inodes_per_group,
            max: bits,
        });
    }
    let rev_level = le32(raw, 0x4C);
    let (inode_size, first_ino) = if rev_level == 0 {
        (128u16, 11u32)
    } else {
        (le16(raw, 0x58), le32(raw, 0x54))
    };
    if inode_size < 128 || !inode_size.is_power_of_two() || u32::from(inode_size) > block_size {
        return Err(SuperError::InodeSize { value: inode_size });
    }
    if first_ino < 11 || first_ino > le32(raw, 0x0).max(11) {
        return Err(SuperError::FirstInode { value: first_ino });
    }
    let first_data_block = le32(raw, 0x14);
    if first_data_block > 1 {
        return Err(SuperError::FirstDataBlock {
            value: first_data_block,
        });
    }
    let bit64 = fi & incompat::BIT64 != 0;
    let blocks_count = u64::from(le32(raw, 0x04))
        | if bit64 {
            u64::from(le32(raw, 0x150)) << 32
        } else {
            0
        };
    if blocks_count <= u64::from(first_data_block) {
        return Err(SuperError::NoBlocks {
            blocks: blocks_count,
            first_data_block,
        });
    }
    let groups = (blocks_count - u64::from(first_data_block)).div_ceil(u64::from(blocks_per_group));
    if groups > MAX_GROUPS {
        return Err(SuperError::TooManyGroups { groups });
    }
    let desc_size = if bit64 {
        let d = le16(raw, 0xFE);
        if !(64..=1024).contains(&d) || !d.is_power_of_two() {
            return Err(SuperError::DescSize { value: d });
        }
        d
    } else {
        32
    };
    let mut notes = Vec::new();
    if rev_level > 1 {
        notes.push(SuperNote::RevLevel { value: rev_level });
    }
    let inodes_count = le32(raw, 0x00);
    let expected_inodes = groups * u64::from(inodes_per_group);
    if u64::from(inodes_count) != expected_inodes {
        notes.push(SuperNote::InodesCount {
            declared: inodes_count,
            expected: expected_inodes,
        });
    }
    let expected_fdb = u32::from(block_size == 1024 && !bigalloc);
    if first_data_block != expected_fdb {
        notes.push(SuperNote::FirstDataBlockUnexpected {
            value: first_data_block,
            expected: expected_fdb,
        });
    }
    let unknown = fi & !incompat::KNOWN & !incompat::COMPRESSION & !incompat::DIRDATA;
    if unknown != 0 {
        notes.push(SuperNote::UnknownIncompat { bits: unknown });
    }
    if fi & incompat::COMPRESSION != 0 {
        notes.push(SuperNote::UnsupportedIncompat {
            name: "compression",
        });
    }
    if fi & incompat::DIRDATA != 0 {
        notes.push(SuperNote::UnsupportedIncompat { name: "dirdata" });
    }
    let metadata_csum = fro & ro_compat::METADATA_CSUM != 0;
    let checksum = le32(raw, 0x3FC);
    let checksum_type = raw[0x175];
    let mut checksum_ok = None;
    let uuid: [u8; 16] = raw[0x68..0x78].try_into().expect("16 bytes");
    let checksum_seed_field = le32(raw, 0x270);
    let mut csum_seed = 0;
    if metadata_csum {
        if checksum_type != 1 {
            notes.push(SuperNote::ChecksumType {
                value: checksum_type,
            });
        }
        let computed = crc32c_raw(!0, &raw[..0x3FC]);
        checksum_ok = Some(computed == checksum);
        if computed != checksum {
            notes.push(SuperNote::Checksum {
                stored: checksum,
                computed,
            });
        }
        csum_seed = if fi & incompat::CSUM_SEED != 0 {
            checksum_seed_field
        } else {
            crc32c_raw(!0, &uuid)
        };
    }
    let state = le16(raw, 0x3A);
    if state & 1 == 0 || state & 2 != 0 {
        notes.push(SuperNote::NotClean { state });
    }
    let error_count = le32(raw, 0x194);
    if error_count > 0 {
        notes.push(SuperNote::ErrorsRecorded { count: error_count });
    }
    if fi & incompat::RECOVER != 0 {
        notes.push(SuperNote::NeedsRecovery);
    }
    if le32(raw, 0xE8) != 0 || fro & ro_compat::ORPHAN_PRESENT != 0 {
        notes.push(SuperNote::OrphansPending);
    }
    let unknown_ro = fro & !ro_compat::KNOWN;
    if unknown_ro != 0 {
        notes.push(SuperNote::UnknownRoCompat { bits: unknown_ro });
    }
    if fi & incompat::ENCRYPT != 0 {
        notes.push(SuperNote::Encrypted);
    }
    if fi & incompat::CASEFOLD != 0 {
        notes.push(SuperNote::Casefold);
    }
    if fi & incompat::MMP != 0 {
        notes.push(SuperNote::Mmp);
    }
    if mode == SuperMode::Strict {
        if let Some(n) = notes.iter().find(|n| n.rejected_in_strict()) {
            return Err(SuperError::Strict(n.clone()));
        }
    }
    let cstr = |b: &[u8]| b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())].to_vec();
    Ok(Superblock {
        inodes_count,
        blocks_count,
        r_blocks_count: u64::from(le32(raw, 0x08))
            | if bit64 {
                u64::from(le32(raw, 0x154)) << 32
            } else {
                0
            },
        free_blocks_count: u64::from(le32(raw, 0x0C))
            | if bit64 {
                u64::from(le32(raw, 0x158)) << 32
            } else {
                0
            },
        free_inodes_count: le32(raw, 0x10),
        first_data_block,
        log_block_size,
        block_size,
        cluster_ratio,
        blocks_per_group,
        inodes_per_group,
        mount_time: time32(le32(raw, 0x2C), raw[0x275]),
        write_time: time32(le32(raw, 0x30), raw[0x274]),
        mkfs_time: time32(le32(raw, 0x108), raw[0x276]),
        last_check: time32(le32(raw, 0x40), raw[0x277]),
        mount_count: le16(raw, 0x34),
        state,
        errors_behaviour: le16(raw, 0x3C),
        rev_level,
        minor_rev_level: le16(raw, 0x3E),
        creator_os: le32(raw, 0x48),
        first_ino,
        inode_size,
        block_group_nr: le16(raw, 0x5A),
        feature_compat: fc,
        feature_incompat: fi,
        feature_ro_compat: fro,
        uuid,
        volume_name: cstr(&raw[0x78..0x88]),
        last_mounted: cstr(&raw[0x88..0xC8]),
        reserved_gdt_blocks: le16(raw, 0xCE),
        journal_uuid: raw[0xD0..0xE0].try_into().expect("16 bytes"),
        journal_inum: le32(raw, 0xE0),
        journal_dev: le32(raw, 0xE4),
        last_orphan: le32(raw, 0xE8),
        hash_seed: [
            le32(raw, 0xEC),
            le32(raw, 0xF0),
            le32(raw, 0xF4),
            le32(raw, 0xF8),
        ],
        def_hash_version: raw[0xFC],
        desc_size,
        first_meta_bg: le32(raw, 0x104),
        min_extra_isize: le16(raw, 0x15C),
        want_extra_isize: le16(raw, 0x15E),
        flags: le32(raw, 0x160),
        log_groups_per_flex: raw[0x174],
        checksum_type,
        backup_bgs: [le32(raw, 0x24C), le32(raw, 0x250)],
        checksum_seed_field,
        encoding: le16(raw, 0x27C),
        error_count,
        checksum,
        checksum_ok,
        csum_seed,
        group_count: groups as u32,
        mode,
        notes,
    })
}

impl Superblock {
    pub fn has_compat(&self, f: u32) -> bool {
        self.feature_compat & f != 0
    }
    pub fn has_incompat(&self, f: u32) -> bool {
        self.feature_incompat & f != 0
    }
    pub fn has_ro_compat(&self, f: u32) -> bool {
        self.feature_ro_compat & f != 0
    }
    pub fn is_64bit(&self) -> bool {
        self.has_incompat(incompat::BIT64)
    }
    pub fn metadata_csum(&self) -> bool {
        self.has_ro_compat(ro_compat::METADATA_CSUM)
    }
    /// Descriptores con suma (crc16 de `uninit_bg` o crc32c de `metadata_csum`): habilitan
    /// `INODE_UNINIT`, `BLOCK_UNINIT` e `itable_unused`.
    pub fn group_csum(&self) -> bool {
        self.metadata_csum() || self.has_ro_compat(ro_compat::GDT_CSUM)
    }
    pub fn filetype(&self) -> bool {
        self.has_incompat(incompat::FILETYPE)
    }

    /// Nombre habitual de la variante según sus características (solo informativo).
    pub fn kind(&self) -> &'static str {
        let ext4_incompat = incompat::EXTENTS
            | incompat::BIT64
            | incompat::FLEX_BG
            | incompat::INLINE_DATA
            | incompat::META_BG
            | incompat::MMP
            | incompat::CSUM_SEED
            | incompat::LARGEDIR
            | incompat::ENCRYPT
            | incompat::CASEFOLD
            | incompat::EA_INODE;
        let ext4_ro = ro_compat::HUGE_FILE
            | ro_compat::GDT_CSUM
            | ro_compat::DIR_NLINK
            | ro_compat::EXTRA_ISIZE
            | ro_compat::BIGALLOC
            | ro_compat::METADATA_CSUM
            | ro_compat::QUOTA
            | ro_compat::PROJECT;
        if self.feature_incompat & ext4_incompat != 0 || self.feature_ro_compat & ext4_ro != 0 {
            "ext4"
        } else if self.has_compat(compat::HAS_JOURNAL) {
            "ext3"
        } else {
            "ext2"
        }
    }

    /// Nombres de las características activas (compatibles, incompatibles y de solo lectura).
    pub fn feature_names(&self) -> Vec<String> {
        let mut v = Vec::new();
        names(self.feature_compat, COMPAT_NAMES, &mut v);
        names(self.feature_incompat, INCOMPAT_NAMES, &mut v);
        names(self.feature_ro_compat, RO_COMPAT_NAMES, &mut v);
        v
    }

    /// Primer bloque del grupo `g`.
    pub fn group_first_block(&self, g: u32) -> u64 {
        u64::from(self.first_data_block) + u64::from(g) * u64::from(self.blocks_per_group)
    }

    /// Bloques del grupo `g` (el último puede ser más corto).
    pub fn blocks_in_group(&self, g: u32) -> u64 {
        let start = self.group_first_block(g);
        (self.blocks_count - start.min(self.blocks_count)).min(u64::from(self.blocks_per_group))
    }

    /// `true` si el grupo `g` lleva copia del superbloque.
    pub fn group_has_super(&self, g: u32) -> bool {
        if g == 0 {
            return true;
        }
        if self.has_compat(compat::SPARSE_SUPER2) {
            return g == self.backup_bgs[0] || g == self.backup_bgs[1];
        }
        if g <= 1 || !self.has_ro_compat(ro_compat::SPARSE_SUPER) {
            return true;
        }
        for base in [3u32, 5, 7] {
            let mut p = base;
            while p < g {
                match p.checked_mul(base) {
                    Some(n) => p = n,
                    None => break,
                }
            }
            if p == g {
                return true;
            }
        }
        false
    }

    /// Bloque del superbloque principal (byte 1024): el 1 con bloques de 1 KiB, aunque el primer
    /// bloque de datos sea el 0 (`bigalloc`), y el 0 con los demás tamaños.
    fn super_block(&self) -> u64 {
        SUPERBLOCK_OFFSET / u64::from(self.block_size)
    }

    /// Primer grupo, aparte del 0, con copia del superbloque y de los descriptores.
    fn first_backup_group(&self) -> Option<u32> {
        let g = if self.has_compat(compat::SPARSE_SUPER2) {
            self.backup_bgs.into_iter().filter(|&g| g != 0).min()?
        } else {
            1
        };
        (g < self.group_count).then_some(g)
    }

    /// Descriptores por bloque.
    pub fn descs_per_block(&self) -> u32 {
        self.block_size / u32::from(self.desc_size)
    }

    /// Bloques que ocupa la tabla de inodos de un grupo.
    pub fn inode_table_blocks(&self) -> u64 {
        (u64::from(self.inodes_per_group) * u64::from(self.inode_size))
            .div_ceil(u64::from(self.block_size))
    }

    /// Byte del volumen donde está el descriptor del grupo `g` (copia principal o la de reserva
    /// `backup` = `true`, la del primer grupo con copia del superbloque o, con `meta_bg`, la del
    /// segundo grupo del metagrupo). `None` si no hay copia o cae fuera del volumen.
    pub fn desc_offset(&self, g: u32, backup: bool) -> Option<u64> {
        let dpb = self.descs_per_block();
        let bs = u64::from(self.block_size);
        let in_block = u64::from(g % dpb) * u64::from(self.desc_size);
        let meta = g / dpb;
        let block = if self.has_incompat(incompat::META_BG) && meta >= self.first_meta_bg {
            let first = meta.checked_mul(dpb)?;
            let grp = if backup { first.checked_add(1)? } else { first };
            if grp >= self.group_count {
                return None;
            }
            let start = if grp == 0 {
                self.super_block()
            } else {
                self.group_first_block(grp)
            };
            start + u64::from(self.group_has_super(grp))
        } else {
            let base = if backup {
                self.group_first_block(self.first_backup_group()?)
            } else {
                self.super_block()
            };
            base + 1 + u64::from(meta)
        };
        if block >= self.blocks_count {
            return None;
        }
        Some(block * bs + in_block)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Superbloque mínimo válido (bloques de 1 KiB, 1 grupo).
    pub fn minimal() -> Vec<u8> {
        let mut b = vec![0u8; 1024];
        let put32 =
            |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        put32(&mut b, 0x00, 128); // inodos
        put32(&mut b, 0x04, 4096); // bloques
        put32(&mut b, 0x14, 1);
        put32(&mut b, 0x20, 8192);
        put32(&mut b, 0x24, 8192);
        put32(&mut b, 0x28, 128);
        b[0x38..0x3A].copy_from_slice(&EXT_MAGIC.to_le_bytes());
        b[0x3A] = 1;
        put32(&mut b, 0x4C, 1);
        put32(&mut b, 0x54, 11);
        b[0x58..0x5A].copy_from_slice(&256u16.to_le_bytes());
        b
    }

    #[test]
    fn strict_and_tolerant_validation() {
        let s = parse_superblock(&minimal(), SuperMode::Strict).unwrap();
        assert_eq!(s.block_size, 1024);
        assert_eq!(s.group_count, 1);
        assert_eq!(s.kind(), "ext2");
        assert!(s.notes.is_empty());
        let mut b = minimal();
        b[0x38] = 0;
        assert_eq!(
            parse_superblock(&b, SuperMode::Tolerant)
                .unwrap_err()
                .code(),
            "sb_magic"
        );
        // Recuento de inodos incoherente: estricto lo rechaza, tolerante lo informa.
        let mut b = minimal();
        b[0] = 129;
        let e = parse_superblock(&b, SuperMode::Strict).unwrap_err();
        assert_eq!(e.code(), "sb_inodes_count");
        let s = parse_superblock(&b, SuperMode::Tolerant).unwrap();
        assert_eq!(s.notes[0].code(), "sb_inodes_count");
        // Característica incompatible desconocida.
        let mut b = minimal();
        b[0x63] = 0x80;
        assert_eq!(
            parse_superblock(&b, SuperMode::Strict).unwrap_err().code(),
            "sb_unknown_incompat"
        );
        // Suma de comprobación con metadata_csum.
        let mut b = minimal();
        b[0x65] |= 0x04;
        b[0x175] = 1;
        let c = crc32c_raw(!0, &b[..0x3FC]);
        b[0x3FC..].copy_from_slice(&c.to_le_bytes());
        let s = parse_superblock(&b, SuperMode::Strict).unwrap();
        assert_eq!(s.checksum_ok, Some(true));
        assert_eq!(s.kind(), "ext4");
        b[0x78] = b'x';
        assert_eq!(
            parse_superblock(&b, SuperMode::Strict).unwrap_err().code(),
            "sb_checksum"
        );
        // Geometrías imposibles en cualquier modo.
        for (o, v) in [(0x18usize, 7u8), (0x58, 100), (0x14, 5)] {
            let mut b = minimal();
            b[o] = v;
            assert!(parse_superblock(&b, SuperMode::Tolerant).is_err(), "{o:#x}");
        }
        let mut b = minimal();
        b[0x60] = 0x08;
        assert_eq!(
            parse_superblock(&b, SuperMode::Tolerant).unwrap_err(),
            SuperError::JournalDevice
        );
    }

    #[test]
    fn backups_follow_sparse_super() {
        let mut b = minimal();
        b[0x64] = 1; // sparse_super
        b[0x04..0x08].copy_from_slice(&(8192u32 * 59 + 1).to_le_bytes());
        b[0x00..0x04].copy_from_slice(&(128u32 * 59).to_le_bytes());
        let s = parse_superblock(&b, SuperMode::Strict).unwrap();
        assert_eq!(s.group_count, 59);
        let with: Vec<u32> = (0..59).filter(|&g| s.group_has_super(g)).collect();
        assert_eq!(with, vec![0, 1, 3, 5, 7, 9, 25, 27, 49]);
        assert_eq!(s.desc_offset(0, false), Some(2048));
        assert_eq!(s.desc_offset(33, false), Some(3 * 1024 + 32));
        assert_eq!(s.desc_offset(0, true), Some((8193 + 1) * 1024));
    }

    /// `bigalloc` con bloques de 1 KiB: el primer bloque de datos es 0 y el superbloque está en el 1.
    #[test]
    fn descriptors_follow_the_superblock_with_bigalloc_and_1k_blocks() {
        let mut b = minimal();
        b[0x14] = 0;
        b[0x1C] = 4;
        b[0x65] |= 0x02;
        let s = parse_superblock(&b, SuperMode::Strict).unwrap();
        assert_eq!(s.desc_offset(0, false), Some(2048));
        b[0x60] |= 0x10; // meta_bg desde el metagrupo 0
        let s = parse_superblock(&b, SuperMode::Strict).unwrap();
        assert_eq!(s.desc_offset(0, false), Some(2048));
    }

    /// `sparse_super2`: la copia es la del primer grupo que la lleva, o ninguna.
    #[test]
    fn backup_descriptors_come_from_a_group_that_has_them() {
        let mut b = minimal();
        b[0x5D] |= 0x02;
        b[0x04..0x08].copy_from_slice(&(8192u32 * 5 + 1).to_le_bytes());
        b[0x00..0x04].copy_from_slice(&(128u32 * 5).to_le_bytes());
        let s = parse_superblock(&b, SuperMode::Strict).unwrap();
        assert_eq!(s.desc_offset(0, true), None);
        b[0x250] = 4;
        let s = parse_superblock(&b, SuperMode::Strict).unwrap();
        assert_eq!(s.desc_offset(0, true), Some((4 * 8192 + 1 + 1) * 1024));
    }

    #[test]
    fn fuzzed_superblocks_never_panic() {
        let base = minimal();
        let mut x: u64 = 0x1234_5678;
        for _ in 0..20_000 {
            let mut b = base.clone();
            for _ in 0..8 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let o = (x % 1024) as usize;
                b[o] = (x >> 32) as u8;
            }
            for m in [SuperMode::Strict, SuperMode::Tolerant] {
                if let Ok(s) = parse_superblock(&b, m) {
                    let _ = s.feature_names();
                    for g in 0..s.group_count.min(64) {
                        let _ = s.desc_offset(g, true);
                        let _ = s.group_has_super(g);
                    }
                }
            }
        }
    }
}
