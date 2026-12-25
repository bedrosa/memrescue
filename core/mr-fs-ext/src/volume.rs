//! Apertura de un volumen Ext2/3/4 y acceso a inodos, directorios y ficheros.
//!
//! 1. **Superbloque** ([`crate::superblock::parse_superblock`], estricto por defecto) en el byte
//!    1024. Si no es utilizable se prueba **solo la copia del grupo 1** con cada tamaño de bloque
//!    (como `e2fsck -b`), y se acepta si se sitúa a sí misma (`s_block_group_nr` = 1, bloques por
//!    grupo por defecto). Con el principal válido, la copia del grupo 1 se compara.
//! 2. **Descriptores de grupo**: copia principal; si es ilegible o su suma no cuadra, la copia de
//!    reserva del grupo 1 (o del metagrupo), cuyas banderas `*_UNINIT` no se usan.
//! 3. **Diario** (jbd2): solo se detecta y se describe; nunca se reproduce.
//! 4. **Inodos, directorios y ficheros**: [`ExtVolume::inode`], [`ExtVolume::list_dir`],
//!    [`ExtVolume::layout`], [`ExtVolume::read`], [`ExtVolume::copy`], [`ExtVolume::walk`] y
//!    [`ExtVolume::deleted_inodes`].

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use mr_common::Confidence;
use mr_io::BlockDevice;
use mr_part::Severity;

use crate::dir::{parse_block, parse_dx_node, parse_dx_root, BlockIssue, BlockOptions, DxRoot};
use crate::file::{
    copy_layout, read_layout, Chunk, CopyError, CopyPolicy, CopyReport, Extent, FileLayout,
    LayoutIssue, RangeState, Recoverability,
};
use crate::group::{check_locations, parse_desc, GroupDesc, GroupProblem, GroupState};
use crate::inode::{flags, parse_inode, FileType, Inode, ROOT_INO};
use crate::map::{
    map_extents, map_indirect, max_blocks, Alloc, BlockData, BlockSource, MapParams, RunKind,
    MAX_MAP_BLOCKS, MAX_RUNS,
};
use crate::read::{read_span, Span};
use crate::superblock::{
    compat, incompat, parse_superblock, SuperError, SuperMode, SuperNote, Superblock,
    SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE,
};
use crate::ExtError;

/// Reintentos por sector.
pub const DEFAULT_RETRIES: u32 = 1;
/// Profundidad máxima del árbol.
pub const MAX_DEPTH: usize = 256;
/// Entradas máximas de un recorrido del árbol.
pub const MAX_TREE_ENTRIES: usize = 1 << 22;
/// Entradas máximas de un directorio.
pub const MAX_DIR_ENTRIES: usize = 1 << 21;
/// Bloques máximos que se leen de un directorio.
pub const MAX_DIR_BLOCKS: u64 = 1 << 20;
/// Problemas de un directorio que se guardan uno a uno (el resto se cuenta).
pub const MAX_DIR_ISSUES: usize = 10_000;
/// Inodos borrados máximos de una búsqueda.
pub const MAX_DELETED_INODES: usize = 1 << 20;
/// Anomalías de grupo que se guardan una a una (el resto se cuenta).
pub const MAX_GROUP_ANOMALIES: usize = 1000;
/// Mapas de bits en caché.
const BITMAP_CACHE: usize = 256;
/// Tamaño máximo de un destino de enlace simbólico que se lee.
pub const MAX_SYMLINK: u64 = 65536;

/// Opciones de apertura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    pub mode: SuperMode,
    pub retries: u32,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            mode: SuperMode::Strict,
            retries: DEFAULT_RETRIES,
        }
    }
}

/// Resultado de examinar una posición de superbloque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SbProbe {
    Valid,
    Invalid(SuperError),
    Unreadable { lbas: Vec<u64> },
    OutsideSource,
}

impl SbProbe {
    pub fn code(&self) -> &'static str {
        match self {
            SbProbe::Valid => "valid",
            SbProbe::Invalid(_) => "invalid",
            SbProbe::Unreadable { .. } => "unreadable",
            SbProbe::OutsideSource => "outside_source",
        }
    }
}

impl fmt::Display for SbProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SbProbe::Valid => write!(f, "válido"),
            SbProbe::Invalid(e) => write!(f, "{e}"),
            SbProbe::Unreadable { lbas } => write!(f, "ilegible (LBA {lbas:?})"),
            SbProbe::OutsideSource => write!(f, "fuera del origen"),
        }
    }
}

/// Superbloque que se usa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuperSource {
    Primary,
    /// Copia del grupo `group` (en el byte `offset`).
    Backup {
        group: u32,
        offset: u64,
    },
}

/// Estado de la copia del superbloque del grupo 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupState {
    /// Un solo grupo o sin copia en el grupo 1.
    Absent,
    Matches,
    /// Describe otro volumen (campos distintos).
    Differs {
        fields: Vec<&'static str>,
    },
    Invalid(SuperError),
    Unreadable {
        lbas: Vec<u64>,
    },
    OutsideSource,
    /// Es la que se usa.
    InUse,
}

impl BackupState {
    pub fn code(&self) -> &'static str {
        match self {
            BackupState::Absent => "absent",
            BackupState::Matches => "matches",
            BackupState::Differs { .. } => "differs",
            BackupState::Invalid(_) => "invalid",
            BackupState::Unreadable { .. } => "unreadable",
            BackupState::OutsideSource => "outside_source",
            BackupState::InUse => "in_use",
        }
    }
}

/// Superbloque del diario jbd2 (solo se describe).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalInfo {
    pub inode: u32,
    /// Tipo de bloque del superbloque (3 = v1, 4 = v2).
    pub version: u32,
    pub block_size: u32,
    pub max_len: u32,
    pub first: u32,
    pub sequence: u32,
    /// Primer bloque de la parte activa (0 = diario vacío, nada por reproducir).
    pub start: u32,
    pub errno: i32,
    pub feature_compat: u32,
    pub feature_incompat: u32,
    pub feature_ro_compat: u32,
    /// Tamaño del inodo del diario.
    pub size: u64,
}

impl JournalInfo {
    /// `true` si el diario tiene transacciones sin reproducir.
    pub fn has_pending(&self) -> bool {
        self.start != 0
    }
}

/// Estado del diario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalState {
    /// Sin `has_journal`.
    None,
    /// Diario en otro dispositivo.
    External {
        device: u32,
        uuid: [u8; 16],
    },
    Internal(JournalInfo),
    Invalid {
        inode: u32,
        reason: String,
    },
    Unreadable {
        inode: u32,
    },
}

impl JournalState {
    pub fn code(&self) -> &'static str {
        match self {
            JournalState::None => "none",
            JournalState::External { .. } => "external",
            JournalState::Internal(_) => "internal",
            JournalState::Invalid { .. } => "invalid",
            JournalState::Unreadable { .. } => "unreadable",
        }
    }
}

/// Anomalía del volumen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtAnomaly {
    SuperPrimaryInvalid(SuperError),
    SuperPrimaryUnreadable {
        lbas: Vec<u64>,
    },
    SuperPrimaryOutsideSource,
    SuperBackupInvalid(SuperError),
    SuperBackupUnreadable {
        lbas: Vec<u64>,
    },
    SuperBackupDiffers {
        fields: Vec<&'static str>,
    },
    Super(SuperNote),
    VolumeTruncated {
        volume_bytes: u64,
        source_bytes: u64,
    },
    /// Descriptor principal ilegible o con suma incorrecta: se usa la copia de reserva.
    GroupDescFromBackup {
        group: u32,
    },
    /// Descriptor con suma incorrecta y sin copia útil: se usa con cautela.
    GroupDescChecksum {
        group: u32,
    },
    GroupDescUnreadable {
        group: u32,
        lbas: Vec<u64>,
    },
    GroupDescInvalid {
        group: u32,
        problem: GroupProblem,
    },
    /// Más anomalías de grupo de las que se guardan.
    GroupAnomaliesTruncated {
        more: u64,
    },
    JournalExternal,
    JournalInvalid {
        reason: String,
    },
    JournalUnreadable,
    JournalPending {
        start: u32,
        sequence: u32,
    },
}

impl ExtAnomaly {
    pub fn code(&self) -> &'static str {
        match self {
            ExtAnomaly::SuperPrimaryInvalid(_) => "sb_primary_invalid",
            ExtAnomaly::SuperPrimaryUnreadable { .. } => "sb_primary_unreadable",
            ExtAnomaly::SuperPrimaryOutsideSource => "sb_primary_outside_source",
            ExtAnomaly::SuperBackupInvalid(_) => "sb_backup_invalid",
            ExtAnomaly::SuperBackupUnreadable { .. } => "sb_backup_unreadable",
            ExtAnomaly::SuperBackupDiffers { .. } => "sb_backup_differs",
            ExtAnomaly::Super(n) => n.code(),
            ExtAnomaly::VolumeTruncated { .. } => "volume_truncated",
            ExtAnomaly::GroupDescFromBackup { .. } => "group_desc_from_backup",
            ExtAnomaly::GroupDescChecksum { .. } => "group_desc_checksum",
            ExtAnomaly::GroupDescUnreadable { .. } => "group_desc_unreadable",
            ExtAnomaly::GroupDescInvalid { .. } => "group_desc_invalid",
            ExtAnomaly::GroupAnomaliesTruncated { .. } => "group_anomalies_truncated",
            ExtAnomaly::JournalExternal => "journal_external",
            ExtAnomaly::JournalInvalid { .. } => "journal_invalid",
            ExtAnomaly::JournalUnreadable => "journal_unreadable",
            ExtAnomaly::JournalPending { .. } => "journal_pending",
        }
    }

    /// Gravedad (escala de ADR-022).
    pub fn severity(&self) -> Severity {
        match self {
            ExtAnomaly::SuperPrimaryInvalid(_)
            | ExtAnomaly::SuperPrimaryUnreadable { .. }
            | ExtAnomaly::SuperPrimaryOutsideSource
            | ExtAnomaly::GroupDescFromBackup { .. } => Severity::Compensated,
            ExtAnomaly::VolumeTruncated { .. }
            | ExtAnomaly::GroupDescChecksum { .. }
            | ExtAnomaly::GroupDescUnreadable { .. }
            | ExtAnomaly::GroupDescInvalid { .. }
            | ExtAnomaly::GroupAnomaliesTruncated { .. }
            | ExtAnomaly::JournalPending { .. } => Severity::Suspicious,
            ExtAnomaly::Super(n) if n.rejected_in_strict() => Severity::Suspicious,
            ExtAnomaly::Super(SuperNote::NeedsRecovery | SuperNote::ErrorsRecorded { .. }) => {
                Severity::Suspicious
            }
            _ => Severity::Notice,
        }
    }
}

impl fmt::Display for ExtAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtAnomaly::SuperPrimaryInvalid(e) => {
                write!(f, "el superbloque principal no es válido ({e}): se usa la copia")
            }
            ExtAnomaly::SuperPrimaryUnreadable { lbas } => write!(
                f,
                "el superbloque principal no se pudo leer (LBA {lbas:?}): se usa la copia"
            ),
            ExtAnomaly::SuperPrimaryOutsideSource => {
                write!(f, "el superbloque principal queda fuera del origen: se usa la copia")
            }
            ExtAnomaly::SuperBackupInvalid(e) => {
                write!(f, "la copia del superbloque del grupo 1 no es válida: {e}")
            }
            ExtAnomaly::SuperBackupUnreadable { lbas } => write!(
                f,
                "la copia del superbloque del grupo 1 no se pudo leer (LBA {lbas:?})"
            ),
            ExtAnomaly::SuperBackupDiffers { fields } => write!(
                f,
                "la copia del superbloque del grupo 1 difiere en {}",
                fields.join(", ")
            ),
            ExtAnomaly::Super(n) => n.fmt(f),
            ExtAnomaly::VolumeTruncated {
                volume_bytes,
                source_bytes,
            } => write!(
                f,
                "el volumen declara {volume_bytes} bytes y el origen tiene {source_bytes}: lo que falta no se lee"
            ),
            ExtAnomaly::GroupDescFromBackup { group } => write!(
                f,
                "el descriptor del grupo {group} se lee de la copia de reserva (sin sus banderas)"
            ),
            ExtAnomaly::GroupDescChecksum { group } => write!(
                f,
                "suma del descriptor del grupo {group} incorrecta y sin copia útil: se usa con cautela"
            ),
            ExtAnomaly::GroupDescUnreadable { group, lbas } => write!(
                f,
                "el descriptor del grupo {group} es ilegible en ambas copias (LBA {lbas:?}): sus inodos no se leen"
            ),
            ExtAnomaly::GroupDescInvalid { group, problem } => {
                write!(f, "descriptor del grupo {group} no utilizable: {problem}")
            }
            ExtAnomaly::GroupAnomaliesTruncated { more } => {
                write!(f, "{more} anomalías de grupo más (no se detallan)")
            }
            ExtAnomaly::JournalExternal => write!(f, "el diario está en otro dispositivo"),
            ExtAnomaly::JournalInvalid { reason } => {
                write!(f, "el diario no es válido: {reason}")
            }
            ExtAnomaly::JournalUnreadable => write!(f, "el superbloque del diario no se pudo leer"),
            ExtAnomaly::JournalPending { start, sequence } => write!(
                f,
                "el diario tiene transacciones sin reproducir (desde el bloque {start}, secuencia {sequence}): no se reproducen"
            ),
        }
    }
}

/// Lo que se sabe del volumen al abrirlo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub sb: Superblock,
    pub source: SuperSource,
    pub primary: SbProbe,
    pub backup: BackupState,
    pub journal: JournalState,
    pub groups_ok: u32,
    pub groups_from_backup: u32,
    pub groups_unusable: u32,
    pub device_sector_size: u32,
    pub source_bytes: u64,
    pub anomalies: Vec<ExtAnomaly>,
    pub options: OpenOptions,
}

impl VolumeInfo {
    /// Confianza del volumen según la anomalía más grave.
    pub fn confidence(&self) -> Confidence {
        let worst = self.anomalies.iter().map(ExtAnomaly::severity).max();
        let texts = |min: Severity| {
            self.anomalies
                .iter()
                .filter(|a| a.severity() >= min)
                .map(|a| a.to_string())
                .collect::<Vec<_>>()
        };
        match worst {
            None | Some(Severity::Notice) => Confidence::Valid,
            Some(Severity::Compensated) => Confidence::ValidWithFixes(texts(Severity::Compensated)),
            Some(_) => Confidence::Suspicious(texts(Severity::Suspicious)),
        }
    }
}

/// Resultado de leer un inodo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InodeRead {
    Ok(Inode),
    Unreadable {
        lbas: Vec<u64>,
    },
    OutsideSource,
    /// El descriptor de su grupo no es utilizable.
    NoGroup,
    /// Grupo con `INODE_UNINIT` o más allá de `itable_unused`: nunca se usó.
    Uninit,
}

impl InodeRead {
    pub fn inode(&self) -> Option<&Inode> {
        match self {
            InodeRead::Ok(i) => Some(i),
            _ => None,
        }
    }
}

/// Situación de una entrada de directorio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryStatus {
    /// Entrada viva.
    Live,
    /// Entrada borrada cuyo inodo está libre y es coherente: sus datos son los que queden.
    Deleted,
    /// Entrada borrada cuyo inodo está hoy en uso o es de otro tipo.
    Reused,
    /// Entrada borrada sin número de inodo.
    NoInode,
    /// Entrada borrada cuyo inodo está a cero.
    Erased,
    /// Inodo ilegible, sin grupo utilizable o nunca usado.
    Unavailable,
}

impl EntryStatus {
    pub fn code(self) -> &'static str {
        match self {
            EntryStatus::Live => "live",
            EntryStatus::Deleted => "deleted",
            EntryStatus::Reused => "reused",
            EntryStatus::NoInode => "no_inode",
            EntryStatus::Erased => "erased",
            EntryStatus::Unavailable => "unavailable",
        }
    }
}

/// Entrada de directorio con su inodo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Nombre en bytes (normalmente UTF-8).
    pub name: Vec<u8>,
    pub inode: u32,
    /// Tipo según la entrada (`Unknown` sin `filetype`).
    pub dirent_type: FileType,
    /// La entrada estaba en el espacio sobrante (borrada).
    pub deleted: bool,
    /// Listada dentro de un directorio borrado.
    pub in_deleted_dir: bool,
    pub status: EntryStatus,
    /// Inodo (en `Live` y `Deleted`).
    pub info: Option<Inode>,
}

impl DirEntry {
    /// `true` si la entrada es borrada o está en un directorio borrado.
    pub fn is_deleted(&self) -> bool {
        self.deleted || self.in_deleted_dir
    }

    pub fn file_type(&self) -> FileType {
        match &self.info {
            Some(i) => i.file_type(),
            None => self.dirent_type,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.file_type() == FileType::Directory
    }

    /// Entrada (viva o borrada) cuyo inodo no se pudo leer, o viva con un inodo sin tipo válido:
    /// no se sabe qué contiene.
    pub fn is_unreadable(&self) -> bool {
        self.status == EntryStatus::Unavailable
            || (self.status == EntryStatus::Live && self.file_type() == FileType::Unknown)
    }

    pub fn size(&self) -> u64 {
        self.info.as_ref().map_or(0, |i| i.size)
    }

    /// Nombre visible (UTF-8 con U+FFFD en los bytes no válidos).
    pub fn display_name(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }

    /// Nombre en UTF-16 sin pérdida: UTF-8 válido tal cual y cada byte no válido `b` como la
    /// unidad suelta `0xDC00 + b` (se escapa al escribir).
    pub fn name_units(&self) -> Vec<u16> {
        name_units(&self.name)
    }
}

/// Nombre en bytes → UTF-16 sin pérdida (ver [`DirEntry::name_units`]).
pub fn name_units(name: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(name.len());
    let mut rest = name;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.extend(s.encode_utf16());
                break;
            }
            Err(e) => {
                let (ok, bad) = rest.split_at(e.valid_up_to());
                out.extend(std::str::from_utf8(ok).unwrap_or_default().encode_utf16());
                let n = e.error_len().unwrap_or(bad.len()).max(1);
                for &b in &bad[..n] {
                    out.push(0xDC00 + u16::from(b));
                }
                rest = &bad[n..];
            }
        }
    }
    out
}

/// Problema del listado de un directorio (no de una entrada).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingIssue {
    NotADirectory,
    InodeUnavailable,
    Layout(LayoutIssue),
    Block {
        logical: u64,
        issue: BlockIssue,
    },
    BlockUnreadable {
        logical: u64,
        lbas: Vec<u64>,
    },
    BlockOutside {
        logical: u64,
    },
    BlockUnmapped {
        logical: u64,
        blocks: u64,
    },
    /// Directorio borrado: bloque asignado hoy a otro fichero (no se interpreta).
    BlockReused {
        logical: u64,
    },
    HtreeInvalid {
        reason: &'static str,
    },
    TooManyEntries,
    /// Más bloques de los que se leen de un directorio ([`MAX_DIR_BLOCKS`]).
    TooManyBlocks,
    /// Más problemas de los que se guardan; `incomplete` = alguno puede esconder entradas.
    MoreIssues {
        count: u64,
        incomplete: bool,
    },
    /// Entrada viva cuyo inodo está libre según su mapa de bits.
    LiveEntryFreeInode {
        name: Vec<u8>,
        inode: u32,
    },
}

impl ListingIssue {
    pub fn code(&self) -> &'static str {
        match self {
            ListingIssue::NotADirectory => "not_a_directory",
            ListingIssue::InodeUnavailable => "inode_unavailable",
            ListingIssue::Layout(l) => l.code(),
            ListingIssue::Block { issue, .. } => issue.code(),
            ListingIssue::BlockUnreadable { .. } => "dir_block_unreadable",
            ListingIssue::BlockOutside { .. } => "dir_block_outside_source",
            ListingIssue::BlockUnmapped { .. } => "dir_block_unmapped",
            ListingIssue::BlockReused { .. } => "dir_block_reused",
            ListingIssue::HtreeInvalid { .. } => "htree_invalid",
            ListingIssue::TooManyEntries => "too_many_entries",
            ListingIssue::TooManyBlocks => "too_many_dir_blocks",
            ListingIssue::MoreIssues { .. } => "more_dir_issues",
            ListingIssue::LiveEntryFreeInode { .. } => "live_entry_free_inode",
        }
    }

    /// `true` si es un bloque de directorio que no se pudo leer (sus entradas no se conocen).
    pub fn is_unreadable(&self) -> bool {
        matches!(
            self,
            ListingIssue::BlockUnreadable { .. } | ListingIssue::BlockOutside { .. }
        )
    }

    /// `true` si por este problema el listado puede no ser completo o correcto (bloques ilegibles,
    /// sin mapa o dañados, sumas incorrectas, límites, inodo no disponible, entrada viva de un
    /// inodo libre). No lo son un índice hash no válido (el directorio se lee entero de forma
    /// lineal) ni lo normal en un directorio borrado: mapa borrado o bloques ya reutilizados.
    pub fn is_incomplete(&self) -> bool {
        match self {
            ListingIssue::HtreeInvalid { .. }
            | ListingIssue::BlockReused { .. }
            | ListingIssue::Layout(
                LayoutIssue::MapErased
                | LayoutIssue::BlocksAllocated { .. }
                | LayoutIssue::Encrypted,
            ) => false,
            ListingIssue::MoreIssues { incomplete, .. } => *incomplete,
            _ => true,
        }
    }
}

impl fmt::Display for ListingIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListingIssue::NotADirectory => write!(f, "no es un directorio"),
            ListingIssue::InodeUnavailable => write!(f, "el inodo del directorio no se pudo leer"),
            ListingIssue::Layout(l) => l.fmt(f),
            ListingIssue::Block { logical, issue } => write!(f, "bloque {logical}: {issue}"),
            ListingIssue::BlockUnreadable { logical, lbas } => write!(
                f,
                "bloque {logical} del directorio ilegible (LBA {lbas:?}): sus entradas no se interpretan"
            ),
            ListingIssue::BlockOutside { logical } => {
                write!(f, "bloque {logical} del directorio fuera del origen")
            }
            ListingIssue::BlockUnmapped { logical, blocks } => write!(
                f,
                "{blocks} bloques del directorio sin mapa desde el bloque {logical}"
            ),
            ListingIssue::BlockReused { logical } => write!(
                f,
                "bloque {logical} del directorio borrado asignado hoy a otro fichero: no se interpreta"
            ),
            ListingIssue::HtreeInvalid { reason } => write!(
                f,
                "índice hash no válido ({reason}): el directorio se lee de forma lineal"
            ),
            ListingIssue::TooManyEntries => write!(f, "demasiadas entradas: el resto no se lee"),
            ListingIssue::TooManyBlocks => {
                write!(f, "demasiados bloques de directorio: el resto no se lee")
            }
            ListingIssue::MoreIssues { count, .. } => {
                write!(f, "{count} problemas más del directorio (no se detallan)")
            }
            ListingIssue::LiveEntryFreeInode { name, inode } => write!(
                f,
                "la entrada viva «{}» apunta al inodo {inode}, libre en su mapa de bits",
                String::from_utf8_lossy(name)
            ),
        }
    }
}

/// Listado de un directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    pub ino: u32,
    /// Entradas sin `.` ni `..`.
    pub entries: Vec<DirEntry>,
    /// Inodo de `..`.
    pub parent: Option<u32>,
    pub htree: Option<DxRoot>,
    pub inline: bool,
    pub issues: Vec<ListingIssue>,
    pub blocks_read: u64,
}

impl DirListing {
    /// Bloques ilegibles (entradas no interpretadas).
    pub fn unreadable_blocks(&self) -> usize {
        self.issues.iter().filter(|i| i.is_unreadable()).count()
    }

    /// `true` si pueden faltar entradas o no ser correctas.
    pub fn is_incomplete(&self) -> bool {
        self.issues.iter().any(ListingIssue::is_incomplete)
    }

    /// Anota un problema: los primeros [`MAX_DIR_ISSUES`] y el recuento del resto.
    fn note(&mut self, i: ListingIssue) {
        if self.issues.len() < MAX_DIR_ISSUES {
            self.issues.push(i);
            return;
        }
        let inc = i.is_incomplete();
        match self.issues.last_mut() {
            Some(ListingIssue::MoreIssues { count, incomplete }) => {
                *count += 1;
                *incomplete |= inc;
            }
            _ => self.issues.push(ListingIssue::MoreIssues {
                count: 1,
                incomplete: inc,
            }),
        }
    }

    /// Entradas vivas.
    pub fn live(&self) -> impl Iterator<Item = &DirEntry> {
        self.entries.iter().filter(|e| !e.is_deleted())
    }
}

/// Ruta resuelta: inodo y entrada (`None` en la raíz).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub ino: u32,
    pub entry: Option<DirEntry>,
}

/// Elemento de un recorrido del árbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkItem {
    pub path: String,
    pub entry: DirEntry,
    /// Índice (en orden de visita) del directorio padre dentro del recorrido; `None` en el nivel
    /// inicial.
    pub parent_index: Option<usize>,
    pub depth: usize,
}

/// Problemas de un directorio recorrido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirProblem {
    pub path: String,
    pub issues: Vec<ListingIssue>,
}

impl DirProblem {
    /// `true` si el listado del directorio puede no ser completo o correcto.
    pub fn is_incomplete(&self) -> bool {
        self.issues.iter().any(ListingIssue::is_incomplete)
    }
}

/// Resumen de un recorrido.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WalkSummary {
    pub entries: usize,
    pub problems: Vec<DirProblem>,
    /// Directorios ya visitados que se vuelven a encontrar (no se siguen).
    pub cycles: usize,
    /// No se recorrió todo: límite de entradas ([`MAX_TREE_ENTRIES`]) o de profundidad
    /// ([`MAX_DEPTH`]).
    pub truncated: bool,
}

impl WalkSummary {
    /// `true` si pueden faltar entradas en el recorrido.
    pub fn is_incomplete(&self) -> bool {
        self.truncated || self.cycles > 0 || self.problems.iter().any(DirProblem::is_incomplete)
    }
}

/// Observador de operaciones largas.
pub trait Observer {
    fn cancelled(&self) -> bool {
        false
    }
    fn progress(&self, _done: u64, _total: u64) {}
}

/// Observador nulo.
pub struct NoObserver;
impl Observer for NoObserver {}

/// Inodo borrado encontrado en las tablas de inodos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedInode {
    pub ino: u32,
    pub inode: Inode,
}

/// Resultado de buscar inodos borrados.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeletedScan {
    pub inodes: Vec<DeletedInode>,
    pub truncated: bool,
    /// Grupos sin descriptor utilizable.
    pub unusable_groups: Vec<u32>,
    /// Inodos de tablas ilegibles (no examinados).
    pub unreadable_inodes: u64,
    /// Grupos nunca inicializados (sin examinar).
    pub uninit_groups: u32,
}

impl DeletedScan {
    /// `true` si pueden faltar inodos borrados.
    pub fn is_incomplete(&self) -> bool {
        self.truncated || self.unreadable_inodes > 0 || !self.unusable_groups.is_empty()
    }
}

#[derive(Debug)]
enum Bitmap {
    Loaded(Vec<u8>),
    AllFree,
    Unknown,
}

/// Volumen Ext abierto.
pub struct ExtVolume {
    dev: Arc<dyn BlockDevice>,
    info: VolumeInfo,
    groups: Vec<GroupState>,
    bitmaps: Mutex<HashMap<(bool, u32), Arc<Bitmap>>>,
}

impl fmt::Debug for ExtVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtVolume")
            .field("info", &self.info)
            .finish()
    }
}

fn probe(
    dev: &dyn BlockDevice,
    offset: u64,
    retries: u32,
) -> Result<Result<Span, SbProbe>, ExtError> {
    let span = read_span(dev, offset, SUPERBLOCK_SIZE, retries)?;
    if span.inside < SUPERBLOCK_SIZE {
        return Ok(Err(SbProbe::OutsideSource));
    }
    if !span.untrusted.is_empty() {
        return Ok(Err(SbProbe::Unreadable {
            lbas: span.untrusted_in(0, SUPERBLOCK_SIZE),
        }));
    }
    Ok(Ok(span))
}

fn parse_probe(p: Result<Span, SbProbe>, mode: SuperMode) -> Result<Superblock, SbProbe> {
    match p {
        Ok(s) => parse_superblock(&s.data, mode).map_err(SbProbe::Invalid),
        Err(e) => Err(e),
    }
}

/// Campos que deben coincidir entre el superbloque y su copia.
fn backup_differences(a: &Superblock, b: &Superblock) -> Vec<&'static str> {
    let mut v = Vec::new();
    let checks: [(&'static str, bool); 9] = [
        ("inodes_count", a.inodes_count == b.inodes_count),
        ("blocks_count", a.blocks_count == b.blocks_count),
        ("block_size", a.block_size == b.block_size),
        ("blocks_per_group", a.blocks_per_group == b.blocks_per_group),
        ("inodes_per_group", a.inodes_per_group == b.inodes_per_group),
        ("first_data_block", a.first_data_block == b.first_data_block),
        ("inode_size", a.inode_size == b.inode_size),
        ("uuid", a.uuid == b.uuid),
        (
            "feature_incompat",
            a.feature_incompat & !incompat::RECOVER == b.feature_incompat & !incompat::RECOVER,
        ),
    ];
    for (n, ok) in checks {
        if !ok {
            v.push(n);
        }
    }
    v
}

impl ExtVolume {
    /// Abre el volumen Ext que empieza en el primer byte de `dev`.
    pub fn open(dev: Arc<dyn BlockDevice>, opts: OpenOptions) -> Result<ExtVolume, ExtError> {
        let r = opts.retries;
        let mut anomalies = Vec::new();
        let primary = parse_probe(probe(&*dev, SUPERBLOCK_OFFSET, r)?, opts.mode);
        let (sb, source, primary_probe, backup) = match primary {
            Ok(sb) => {
                let backup = if sb.group_count > 1 && sb.group_has_super(1) {
                    let off = sb.group_first_block(1) * u64::from(sb.block_size);
                    match parse_probe(probe(&*dev, off, r)?, SuperMode::Tolerant) {
                        Ok(b) => {
                            let d = backup_differences(&sb, &b);
                            if d.is_empty() {
                                BackupState::Matches
                            } else {
                                anomalies
                                    .push(ExtAnomaly::SuperBackupDiffers { fields: d.clone() });
                                BackupState::Differs { fields: d }
                            }
                        }
                        Err(SbProbe::Invalid(e)) => {
                            anomalies.push(ExtAnomaly::SuperBackupInvalid(e.clone()));
                            BackupState::Invalid(e)
                        }
                        Err(SbProbe::Unreadable { lbas }) => {
                            anomalies
                                .push(ExtAnomaly::SuperBackupUnreadable { lbas: lbas.clone() });
                            BackupState::Unreadable { lbas }
                        }
                        Err(_) => BackupState::OutsideSource,
                    }
                } else {
                    BackupState::Absent
                };
                (sb, SuperSource::Primary, SbProbe::Valid, backup)
            }
            Err(p) => {
                let mut found = None;
                let mut backup_probe: Option<SbProbe> = None;
                for log in 0..=6u32 {
                    let bs = 1024u64 << log;
                    let fdb = u64::from(bs == 1024);
                    let off = (fdb + 8 * bs) * bs;
                    let pr = probe(&*dev, off, r)?;
                    match parse_probe(pr, opts.mode) {
                        Ok(b)
                            if u64::from(b.block_size) == bs
                                && b.block_group_nr == 1
                                && u64::from(b.blocks_per_group) == 8 * bs
                                && u64::from(b.first_data_block) == fdb =>
                        {
                            found = Some((b, off));
                            break;
                        }
                        Ok(_) => {}
                        Err(SbProbe::OutsideSource) => {}
                        Err(SbProbe::Invalid(SuperError::Magic { .. })) => {}
                        Err(e) => {
                            if backup_probe.is_none() {
                                backup_probe = Some(e);
                            }
                        }
                    }
                }
                let Some((sb, off)) = found else {
                    return Err(ExtError::NotExt {
                        primary: p,
                        backup: backup_probe,
                    });
                };
                anomalies.push(match &p {
                    SbProbe::Invalid(e) => ExtAnomaly::SuperPrimaryInvalid(e.clone()),
                    SbProbe::Unreadable { lbas } => {
                        ExtAnomaly::SuperPrimaryUnreadable { lbas: lbas.clone() }
                    }
                    _ => ExtAnomaly::SuperPrimaryOutsideSource,
                });
                (
                    sb,
                    SuperSource::Backup {
                        group: 1,
                        offset: off,
                    },
                    p,
                    BackupState::InUse,
                )
            }
        };
        for n in &sb.notes {
            anomalies.push(ExtAnomaly::Super(n.clone()));
        }
        let source_bytes = dev.sector_count() * u64::from(dev.sector_size());
        let volume_bytes = sb.blocks_count.saturating_mul(u64::from(sb.block_size));
        if volume_bytes > source_bytes {
            anomalies.push(ExtAnomaly::VolumeTruncated {
                volume_bytes,
                source_bytes,
            });
        }
        let mut vol = ExtVolume {
            dev,
            info: VolumeInfo {
                sb,
                source,
                primary: primary_probe,
                backup,
                journal: JournalState::None,
                groups_ok: 0,
                groups_from_backup: 0,
                groups_unusable: 0,
                device_sector_size: 0,
                source_bytes,
                anomalies,
                options: opts,
            },
            groups: Vec::new(),
            bitmaps: Mutex::new(HashMap::new()),
        };
        vol.info.device_sector_size = vol.dev.sector_size();
        vol.load_groups()?;
        vol.info.journal = vol.load_journal()?;
        Ok(vol)
    }

    fn load_groups(&mut self) -> Result<(), ExtError> {
        let sb = self.info.sb.clone();
        let ds = usize::from(sb.desc_size);
        let bs = u64::from(sb.block_size);
        let r = self.info.options.retries;
        let mut cache: Option<(u64, Span)> = None;
        let mut group_anomalies: Vec<ExtAnomaly> = Vec::new();
        let mut more = 0u64;
        let mut note = |a: ExtAnomaly, v: &mut Vec<ExtAnomaly>| {
            if v.len() < MAX_GROUP_ANOMALIES {
                v.push(a);
            } else {
                more += 1;
            }
        };
        let mut groups = Vec::with_capacity(sb.group_count as usize);
        for g in 0..sb.group_count {
            let primary = match sb.desc_offset(g, false) {
                Some(off) => {
                    let blk = off / bs;
                    if cache.as_ref().is_none_or(|(b, _)| *b != blk) {
                        cache = Some((blk, read_span(&*self.dev, blk * bs, bs as usize, r)?));
                    }
                    let (_, span) = cache.as_ref().expect("cargado");
                    let a = (off - blk * bs) as usize;
                    if span.trusted(a, a + ds) {
                        Ok(parse_desc(&sb, g, &span.data[a..a + ds], false))
                    } else {
                        Err(span.untrusted_in(a, a + ds))
                    }
                }
                None => Err(Vec::new()),
            };
            let need_backup = match &primary {
                Ok(d) => d.checksum_ok == Some(false),
                Err(_) => true,
            };
            let mut chosen = primary.clone().ok();
            if need_backup {
                let backup = match sb.desc_offset(g, true) {
                    Some(off) => {
                        let span = read_span(&*self.dev, off, ds, r)?;
                        span.all_trusted()
                            .then(|| parse_desc(&sb, g, &span.data, true))
                            .filter(|d| d.checksum_ok != Some(false))
                    }
                    None => None,
                };
                match (backup, &primary) {
                    (Some(d), _) => {
                        note(
                            ExtAnomaly::GroupDescFromBackup { group: g },
                            &mut group_anomalies,
                        );
                        self.info.groups_from_backup += 1;
                        chosen = Some(d);
                    }
                    (None, Ok(_)) => {
                        note(
                            ExtAnomaly::GroupDescChecksum { group: g },
                            &mut group_anomalies,
                        );
                    }
                    (None, Err(lbas)) => {
                        note(
                            ExtAnomaly::GroupDescUnreadable {
                                group: g,
                                lbas: lbas.clone(),
                            },
                            &mut group_anomalies,
                        );
                    }
                }
            }
            let state = match chosen {
                None => GroupState::Unreadable {
                    lbas: primary.err().unwrap_or_default(),
                },
                Some(d) => match check_locations(&sb, &d) {
                    Some(problem) => {
                        note(
                            ExtAnomaly::GroupDescInvalid { group: g, problem },
                            &mut group_anomalies,
                        );
                        GroupState::Invalid {
                            desc: d,
                            reason: problem,
                        }
                    }
                    None => GroupState::Ok(d),
                },
            };
            match &state {
                GroupState::Ok(_) => self.info.groups_ok += 1,
                _ => self.info.groups_unusable += 1,
            }
            groups.push(state);
        }
        if more > 0 {
            group_anomalies.push(ExtAnomaly::GroupAnomaliesTruncated { more });
        }
        self.info.anomalies.extend(group_anomalies);
        self.groups = groups;
        Ok(())
    }

    fn load_journal(&mut self) -> Result<JournalState, ExtError> {
        let sb = &self.info.sb;
        if !sb.has_compat(compat::HAS_JOURNAL) {
            return Ok(JournalState::None);
        }
        if sb.journal_inum == 0 || sb.journal_dev != 0 {
            self.info.anomalies.push(ExtAnomaly::JournalExternal);
            return Ok(JournalState::External {
                device: sb.journal_dev,
                uuid: sb.journal_uuid,
            });
        }
        let ino = sb.journal_inum;
        let invalid = |this: &mut Self, reason: String| {
            this.info.anomalies.push(ExtAnomaly::JournalInvalid {
                reason: reason.clone(),
            });
            Ok(JournalState::Invalid { inode: ino, reason })
        };
        let inode = match self.inode(ino) {
            Ok(InodeRead::Ok(i)) => i,
            Ok(InodeRead::Unreadable { .. }) | Ok(InodeRead::OutsideSource) => {
                self.info.anomalies.push(ExtAnomaly::JournalUnreadable);
                return Ok(JournalState::Unreadable { inode: ino });
            }
            Ok(_) | Err(ExtError::InodeOutOfRange { .. }) => {
                return invalid(self, format!("el inodo {ino} no está disponible"));
            }
            Err(e) => return Err(e),
        };
        if inode.size < 1024 {
            return invalid(self, format!("el inodo {ino} mide {} bytes", inode.size));
        }
        let layout = self.layout(&inode, false)?;
        let chunk = self.read(&layout, 0, 1024)?;
        if !chunk.all_trustworthy() {
            self.info.anomalies.push(ExtAnomaly::JournalUnreadable);
            return Ok(JournalState::Unreadable { inode: ino });
        }
        let d = &chunk.data;
        let be = |o: usize| u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
        if be(0) != 0xC03B_3998 {
            return invalid(
                self,
                format!("firma 0x{:08X} (se espera 0xC03B3998)", be(0)),
            );
        }
        let version = be(4);
        if version != 3 && version != 4 {
            return invalid(self, format!("tipo de superbloque {version} (3 o 4)"));
        }
        let info = JournalInfo {
            inode: ino,
            version,
            block_size: be(0x0C),
            max_len: be(0x10),
            first: be(0x14),
            sequence: be(0x18),
            start: be(0x1C),
            errno: be(0x20) as i32,
            feature_compat: if version == 4 { be(0x24) } else { 0 },
            feature_incompat: if version == 4 { be(0x28) } else { 0 },
            feature_ro_compat: if version == 4 { be(0x2C) } else { 0 },
            size: inode.size,
        };
        if info.has_pending() {
            self.info.anomalies.push(ExtAnomaly::JournalPending {
                start: info.start,
                sequence: info.sequence,
            });
        }
        Ok(JournalState::Internal(info))
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    pub fn superblock(&self) -> &Superblock {
        &self.info.sb
    }

    pub fn groups(&self) -> &[GroupState] {
        &self.groups
    }

    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }

    fn retries(&self) -> u32 {
        self.info.options.retries
    }

    fn bitmap(&self, inode_map: bool, g: u32) -> Result<Arc<Bitmap>, ExtError> {
        if let Some(b) = self
            .bitmaps
            .lock()
            .map_err(|_| ExtError::Internal("caché envenenada"))?
            .get(&(inode_map, g))
        {
            return Ok(Arc::clone(b));
        }
        let bm = match self.groups.get(g as usize).and_then(GroupState::desc) {
            None => Bitmap::Unknown,
            Some(d) if inode_map && d.inode_uninit() => Bitmap::AllFree,
            Some(d) if !inode_map && d.block_uninit() => Bitmap::AllFree,
            Some(d) => {
                let blk = if inode_map {
                    d.inode_bitmap
                } else {
                    d.block_bitmap
                };
                let bs = self.info.sb.block_size as usize;
                let span = read_span(
                    &*self.dev,
                    blk * self.info.sb.block_size as u64,
                    bs,
                    self.retries(),
                )?;
                if span.all_trusted() {
                    Bitmap::Loaded(span.data)
                } else {
                    Bitmap::Unknown
                }
            }
        };
        let bm = Arc::new(bm);
        let mut c = self
            .bitmaps
            .lock()
            .map_err(|_| ExtError::Internal("caché envenenada"))?;
        if c.len() >= BITMAP_CACHE {
            c.clear();
        }
        c.insert((inode_map, g), Arc::clone(&bm));
        Ok(bm)
    }

    fn bit(bm: &Bitmap, i: u64) -> Alloc {
        match bm {
            Bitmap::AllFree => Alloc::Free,
            Bitmap::Unknown => Alloc::Unknown,
            Bitmap::Loaded(v) => match v.get((i / 8) as usize) {
                Some(b) if b & (1 << (i % 8)) != 0 => Alloc::Used,
                Some(_) => Alloc::Free,
                None => Alloc::Unknown,
            },
        }
    }

    /// Asignación de un bloque según su mapa de bits.
    pub fn block_allocation(&self, b: u64) -> Result<Alloc, ExtError> {
        let sb = &self.info.sb;
        let fdb = u64::from(sb.first_data_block);
        if b < fdb || b >= sb.blocks_count {
            return Ok(Alloc::Used);
        }
        let g = (b - fdb) / u64::from(sb.blocks_per_group);
        let i = (b - fdb) % u64::from(sb.blocks_per_group) / u64::from(sb.cluster_ratio);
        let bm = self.bitmap(false, g as u32)?;
        Ok(Self::bit(&bm, i))
    }

    /// Asignación de un inodo según su mapa de bits.
    pub fn inode_allocation(&self, ino: u32) -> Result<Alloc, ExtError> {
        let sb = &self.info.sb;
        if ino == 0 || ino > sb.inodes_count {
            return Ok(Alloc::Unknown);
        }
        let g = (ino - 1) / sb.inodes_per_group;
        let i = (ino - 1) % sb.inodes_per_group;
        let bm = self.bitmap(true, g)?;
        Ok(Self::bit(&bm, u64::from(i)))
    }

    /// Lee el inodo `ino`.
    pub fn inode(&self, ino: u32) -> Result<InodeRead, ExtError> {
        let sb = &self.info.sb;
        if ino == 0 || ino > sb.inodes_count {
            return Err(ExtError::InodeOutOfRange {
                ino,
                max: sb.inodes_count,
            });
        }
        let g = (ino - 1) / sb.inodes_per_group;
        let i = (ino - 1) % sb.inodes_per_group;
        let Some(d) = self.groups.get(g as usize).and_then(GroupState::desc) else {
            return Ok(InodeRead::NoGroup);
        };
        if d.inode_uninit()
            || (d.flags_trusted()
                && sb.group_csum()
                && i >= sb.inodes_per_group.saturating_sub(d.itable_unused))
        {
            return Ok(InodeRead::Uninit);
        }
        let isz = usize::from(sb.inode_size);
        let off = d.inode_table * u64::from(sb.block_size) + u64::from(i) * isz as u64;
        let span = read_span(&*self.dev, off, isz, self.retries())?;
        if span.inside < isz {
            return Ok(InodeRead::OutsideSource);
        }
        if !span.untrusted.is_empty() {
            return Ok(InodeRead::Unreadable {
                lbas: span.untrusted_in(0, isz),
            });
        }
        Ok(InodeRead::Ok(parse_inode(sb, ino, &span.data)))
    }

    fn read_block(&self, b: u64) -> Result<BlockData, ExtError> {
        let bs = self.info.sb.block_size as usize;
        let span = read_span(
            &*self.dev,
            b.checked_mul(bs as u64)
                .ok_or(ExtError::Internal("bloque fuera de rango"))?,
            bs,
            self.retries(),
        )?;
        if !span.untrusted.is_empty() {
            return Ok(BlockData::Unreadable(span.untrusted_in(0, bs)));
        }
        if span.inside < bs {
            return Ok(BlockData::Outside);
        }
        Ok(BlockData::Ok(span.data))
    }

    /// `true` si el inodo es un enlace simbólico rápido (destino dentro de `i_block`).
    pub fn is_fast_symlink(&self, i: &Inode) -> bool {
        let bs_sectors = u64::from(self.info.sb.block_size / 512);
        i.file_type() == FileType::Symlink
            && !i.has_flag(flags::INLINE_DATA)
            && !i.has_flag(flags::EXTENTS)
            && i.size < 60
            && (i.blocks == 0 || (i.file_acl != 0 && i.blocks == bs_sectors))
    }

    /// Disposición de los datos del inodo `i`; `deleted` = inodo libre (se comprueba la
    /// asignación de cada bloque y los huecos no se presentan como ceros).
    pub fn layout(&self, i: &Inode, deleted: bool) -> Result<FileLayout, ExtError> {
        self.layout_with(i, deleted, &NoObserver)
    }

    /// Como [`ExtVolume::layout`], cancelable ([`ExtError::Cancelled`]).
    pub fn layout_with(
        &self,
        i: &Inode,
        deleted: bool,
        obs: &dyn Observer,
    ) -> Result<FileLayout, ExtError> {
        let sb = &self.info.sb;
        let bs = sb.block_size;
        let mut issues = Vec::new();
        if i.checksum_ok == Some(false) {
            issues.push(LayoutIssue::InodeChecksum);
        }
        if i.has_flag(flags::ENCRYPT) {
            issues.push(LayoutIssue::Encrypted);
        }
        if i.has_flag(flags::COMPR) && sb.has_incompat(incompat::COMPRESSION) {
            issues.push(LayoutIssue::Compressed);
        }
        let mut layout = FileLayout {
            ino: i.ino,
            size: i.size,
            block_size: bs,
            extents: Vec::new(),
            inline: None,
            issues,
            recoverability: None,
        };
        let inline = if i.has_flag(flags::INLINE_DATA) {
            let mut d = i.block.to_vec();
            if let Some(x) = i.inline_xattr_data() {
                d.extend_from_slice(x);
            }
            Some(d)
        } else if self.is_fast_symlink(i) {
            Some(i.block.to_vec())
        } else {
            None
        };
        if let Some(mut d) = inline {
            if (d.len() as u64) < i.size {
                layout.issues.push(LayoutIssue::InlineIncomplete);
            }
            d.truncate(i.size.min(d.len() as u64) as usize);
            let complete = d.len() as u64 == i.size && i.checksum_ok != Some(false);
            // Los datos en línea caben en el inodo: un tamaño mayor que un bloque es imposible.
            if i.size > u64::from(bs) {
                layout.issues.push(LayoutIssue::SizeImpossible {
                    declared: i.size,
                    max: u64::from(bs),
                });
                layout.size = d.len() as u64;
            }
            layout.inline = Some(d);
            if deleted {
                layout.recoverability = Some(if i.size == 0 {
                    layout.issues.push(LayoutIssue::MapErased);
                    Recoverability::None
                } else if complete {
                    Recoverability::Full
                } else {
                    Recoverability::Partial
                });
            }
            return Ok(layout);
        }
        let extents = i.has_flag(flags::EXTENTS);
        let max = max_blocks(sb, extents);
        let declared = i.size.div_ceil(u64::from(bs));
        let blocks = declared.min(max);
        let seed = sb.metadata_csum().then(|| i.csum_seed(sb));
        let p = MapParams {
            sb,
            blocks,
            deleted,
            csum_seed: seed,
            unverified: i.checksum_ok == Some(false),
            max_map_blocks: MAX_MAP_BLOCKS,
            cancelled: &|| obs.cancelled(),
        };
        let mut map = if extents {
            map_extents(self, &i.block, &p)?
        } else {
            map_indirect(self, &i.block, &p)?
        };
        layout
            .issues
            .extend(map.issues.iter().cloned().map(LayoutIssue::Map));
        if declared > max {
            layout.issues.push(LayoutIssue::SizeImpossible {
                declared: i.size,
                max: max * u64::from(bs),
            });
            while map
                .runs
                .last()
                .is_some_and(|r| !matches!(r.kind, RunKind::Mapped { .. }))
            {
                map.runs.pop();
            }
            let end = map.runs.last().map_or(0, |r| r.logical + r.len);
            layout.size = end * u64::from(bs);
        }
        let (mut free, mut used, mut unknown, mut needed, mut mapped) =
            (0u64, 0u64, 0u64, 0u64, 0u64);
        let mut too_many = false;
        for r in &map.runs {
            match r.kind {
                RunKind::Hole => layout.extents.push(Extent {
                    logical: r.logical,
                    len: r.len,
                    physical: None,
                    state: RangeState::Sparse,
                }),
                RunKind::Unmapped => {
                    needed += r.len;
                    layout.extents.push(Extent {
                        logical: r.logical,
                        len: r.len,
                        physical: None,
                        state: RangeState::Unmapped,
                    })
                }
                RunKind::Mapped {
                    unwritten: true, ..
                } => {
                    mapped += r.len;
                    layout.extents.push(Extent {
                        logical: r.logical,
                        len: r.len,
                        physical: None,
                        state: RangeState::Unwritten,
                    })
                }
                RunKind::Mapped {
                    physical, suspect, ..
                } => {
                    mapped += r.len;
                    needed += r.len;
                    if !deleted {
                        layout.extents.push(Extent {
                            logical: r.logical,
                            len: r.len,
                            physical: Some(physical),
                            state: RangeState::Data,
                        });
                        continue;
                    }
                    for k in 0..r.len {
                        if k % 4096 == 0 && obs.cancelled() {
                            return Err(ExtError::Cancelled);
                        }
                        if layout.extents.len() >= MAX_RUNS {
                            // Los bloques que no se examinan cuentan como necesarios y no libres.
                            too_many = true;
                            layout.extents.push(Extent {
                                logical: r.logical + k,
                                len: r.len - k,
                                physical: None,
                                state: RangeState::Unmapped,
                            });
                            break;
                        }
                        let a = if suspect {
                            Alloc::Used
                        } else {
                            self.block_allocation(physical + k)?
                        };
                        let state = match a {
                            Alloc::Free => {
                                free += 1;
                                RangeState::Data
                            }
                            Alloc::Used => {
                                used += 1;
                                RangeState::PossiblyOverwritten
                            }
                            Alloc::Unknown => {
                                unknown += 1;
                                RangeState::PossiblyOverwritten
                            }
                        };
                        push_extent(&mut layout.extents, r.logical + k, physical + k, state);
                    }
                }
            }
        }
        if too_many {
            layout.issues.push(LayoutIssue::TooManyExtents);
        }
        if used > 0 {
            layout
                .issues
                .push(LayoutIssue::BlocksAllocated { blocks: used });
        }
        if unknown > 0 {
            layout
                .issues
                .push(LayoutIssue::AllocationUnknown { blocks: unknown });
        }
        if deleted {
            layout.recoverability = Some(if i.size == 0 || mapped == 0 {
                layout.issues.push(LayoutIssue::MapErased);
                Recoverability::None
            } else if free == needed
                && layout
                    .issues
                    .iter()
                    .all(|i| matches!(i, LayoutIssue::Encrypted | LayoutIssue::Compressed))
            {
                Recoverability::Full
            } else if free > 0 {
                Recoverability::Partial
            } else if unknown > 0 {
                Recoverability::Unknown
            } else {
                Recoverability::None
            });
        }
        Ok(layout)
    }

    /// Disposición de los datos de una entrada (vivos, borrados con su inodo libre, y sin datos
    /// en los demás casos).
    pub fn entry_layout(&self, e: &DirEntry) -> Result<FileLayout, ExtError> {
        self.entry_layout_with(e, &NoObserver)
    }

    /// Como [`ExtVolume::entry_layout`], cancelable ([`ExtError::Cancelled`]).
    pub fn entry_layout_with(
        &self,
        e: &DirEntry,
        obs: &dyn Observer,
    ) -> Result<FileLayout, ExtError> {
        match (&e.status, &e.info) {
            (EntryStatus::Live, Some(i)) => self.layout_with(i, false, obs),
            (EntryStatus::Deleted, Some(i)) => self.layout_with(i, true, obs),
            (s, _) => Ok(FileLayout {
                ino: e.inode,
                size: 0,
                block_size: self.info.sb.block_size,
                extents: Vec::new(),
                inline: None,
                issues: vec![match s {
                    EntryStatus::Reused => LayoutIssue::InodeReused,
                    EntryStatus::NoInode => LayoutIssue::NoInode,
                    EntryStatus::Erased => LayoutIssue::MapErased,
                    _ => LayoutIssue::InodeUnavailable,
                }],
                recoverability: e.is_deleted().then_some(Recoverability::None),
            }),
        }
    }

    /// Lee `len` bytes desde `offset` del fichero.
    pub fn read(&self, layout: &FileLayout, offset: u64, len: usize) -> Result<Chunk, ExtError> {
        read_layout(
            &*self.dev,
            layout,
            offset,
            len,
            crate::file::DEFAULT_FILL,
            self.retries(),
        )
    }

    /// Copia el fichero a `w` con la política dada.
    pub fn copy(
        &self,
        layout: &FileLayout,
        policy: CopyPolicy,
        w: &mut dyn std::io::Write,
    ) -> Result<CopyReport, CopyError> {
        copy_layout(&*self.dev, layout, policy, self.retries(), w)
    }

    /// Destino de un enlace simbólico (`None` si no es un enlace o no es fiable entero).
    pub fn symlink_target(&self, e: &DirEntry) -> Result<Option<Vec<u8>>, ExtError> {
        if e.file_type() != FileType::Symlink {
            return Ok(None);
        }
        let l = self.entry_layout(e)?;
        if l.size == 0 || l.size > MAX_SYMLINK {
            return Ok(None);
        }
        let c = self.read(&l, 0, l.size as usize)?;
        Ok(c.all_trustworthy().then_some(c.data))
    }

    fn classify(
        &self,
        raw: &crate::dir::RawEntry,
        in_deleted_dir: bool,
    ) -> Result<DirEntry, ExtError> {
        let dirent_type = if self.info.sb.filetype() {
            FileType::from_dirent(raw.file_type)
        } else {
            FileType::Unknown
        };
        let deleted = raw.deleted || in_deleted_dir;
        let mut e = DirEntry {
            name: raw.name.clone(),
            inode: raw.inode,
            dirent_type,
            deleted: raw.deleted,
            in_deleted_dir,
            status: EntryStatus::Live,
            info: None,
        };
        if raw.inode == 0 {
            e.status = EntryStatus::NoInode;
            return Ok(e);
        }
        let read = match self.inode(raw.inode) {
            Ok(r) => r,
            Err(ExtError::InodeOutOfRange { .. }) => {
                e.status = EntryStatus::Unavailable;
                return Ok(e);
            }
            Err(err) => return Err(err),
        };
        let InodeRead::Ok(inode) = read else {
            e.status = if deleted && matches!(read, InodeRead::Uninit) {
                EntryStatus::Erased
            } else {
                EntryStatus::Unavailable
            };
            return Ok(e);
        };
        if !deleted {
            e.info = Some(inode);
            return Ok(e);
        }
        let alloc = self.inode_allocation(raw.inode)?;
        let type_ok = dirent_type == FileType::Unknown || inode.file_type() == dirent_type;
        e.status = if alloc == Alloc::Used || (inode.mode != 0 && !type_ok) {
            EntryStatus::Reused
        } else if inode.mode == 0 || inode.is_zeroed() {
            EntryStatus::Erased
        } else {
            EntryStatus::Deleted
        };
        if e.status == EntryStatus::Deleted {
            e.info = Some(inode);
        }
        Ok(e)
    }

    /// Lista el directorio del inodo `ino` (`in_deleted` = el directorio está borrado: se leen solo
    /// sus bloques libres y todas sus entradas se tratan como borradas).
    pub fn list_dir_ext(&self, ino: u32, in_deleted: bool) -> Result<DirListing, ExtError> {
        let mut l = DirListing {
            ino,
            entries: Vec::new(),
            parent: None,
            htree: None,
            inline: false,
            issues: Vec::new(),
            blocks_read: 0,
        };
        let inode = match self.inode(ino)? {
            InodeRead::Ok(i) => i,
            _ => {
                l.note(ListingIssue::InodeUnavailable);
                return Ok(l);
            }
        };
        if !inode.is_dir() {
            l.note(ListingIssue::NotADirectory);
            return Ok(l);
        }
        let sb = &self.info.sb;
        let seed = sb.metadata_csum().then(|| inode.csum_seed(sb));
        let opts = BlockOptions {
            filetype: sb.filetype(),
            inodes_count: sb.inodes_count,
            block_size: sb.block_size,
            dx_root: false,
            csum_seed: seed,
        };
        let mut raws: Vec<crate::dir::RawEntry> = Vec::new();
        if inode.has_flag(flags::INLINE_DATA) {
            l.inline = true;
            let parent = crate::read::le32(&inode.block, 0);
            l.parent = (parent != 0).then_some(parent);
            let o = BlockOptions {
                csum_seed: None,
                block_size: 60,
                ..opts
            };
            let p = parse_block(&inode.block[4..], &o);
            raws.extend(p.entries);
            for i in p.issues {
                l.note(ListingIssue::Block {
                    logical: 0,
                    issue: i,
                });
            }
            if let Some(x) = inode.inline_xattr_data() {
                if !x.is_empty() {
                    let p = parse_block(x, &o);
                    raws.extend(p.entries);
                    for i in p.issues {
                        l.note(ListingIssue::Block {
                            logical: 1,
                            issue: i,
                        });
                    }
                }
            }
        } else {
            let layout = self.layout(&inode, in_deleted)?;
            for i in &layout.issues {
                if !matches!(i, LayoutIssue::BlocksAllocated { .. }) {
                    l.note(ListingIssue::Layout(i.clone()));
                }
            }
            let indexed = inode.has_flag(flags::INDEX);
            let bs = u64::from(sb.block_size);
            let mut visited = 0u64;
            'ext: for e in &layout.extents {
                match (e.state, e.physical) {
                    (RangeState::Data, Some(phys)) => {
                        for k in 0..e.len {
                            let logical = e.logical + k;
                            if logical * bs >= inode.size.max(bs) {
                                break 'ext;
                            }
                            if visited >= MAX_DIR_BLOCKS {
                                l.note(ListingIssue::TooManyBlocks);
                                break 'ext;
                            }
                            visited += 1;
                            let data = match self.read_block(phys + k)? {
                                BlockData::Ok(d) => d,
                                BlockData::Unreadable(lbas) => {
                                    l.note(ListingIssue::BlockUnreadable { logical, lbas });
                                    continue;
                                }
                                BlockData::Outside => {
                                    l.note(ListingIssue::BlockOutside { logical });
                                    continue;
                                }
                            };
                            l.blocks_read += 1;
                            let mut o = opts;
                            if indexed && logical == 0 {
                                o.dx_root = true;
                                match parse_dx_root(&data, sb.block_size) {
                                    Ok(r) => l.htree = Some(r),
                                    Err(reason) => l.note(ListingIssue::HtreeInvalid { reason }),
                                }
                            } else if indexed && parse_dx_node(&data, sb.block_size).is_some() {
                                continue;
                            }
                            let p = parse_block(&data, &o);
                            for i in p.issues {
                                l.note(ListingIssue::Block { logical, issue: i });
                            }
                            for r in p.entries {
                                if r.name == b"." {
                                    continue;
                                }
                                if r.name == b".." {
                                    if !r.deleted && l.parent.is_none() {
                                        l.parent = Some(r.inode);
                                    }
                                    continue;
                                }
                                raws.push(r);
                            }
                            if raws.len() > MAX_DIR_ENTRIES {
                                l.note(ListingIssue::TooManyEntries);
                                break 'ext;
                            }
                        }
                    }
                    (RangeState::PossiblyOverwritten, _) => {
                        for k in 0..e.len.min(MAX_DIR_BLOCKS) {
                            l.note(ListingIssue::BlockReused {
                                logical: e.logical + k,
                            });
                        }
                    }
                    (RangeState::Unmapped, _) => l.note(ListingIssue::BlockUnmapped {
                        logical: e.logical,
                        blocks: e.len,
                    }),
                    _ => {}
                }
            }
        }
        for r in raws {
            if r.name == b"." || r.name == b".." {
                continue;
            }
            let e = self.classify(&r, in_deleted)?;
            if e.status == EntryStatus::Live && self.inode_allocation(e.inode)? == Alloc::Free {
                l.note(ListingIssue::LiveEntryFreeInode {
                    name: e.name.clone(),
                    inode: e.inode,
                });
            }
            l.entries.push(e);
        }
        Ok(l)
    }

    /// Lista un directorio vivo.
    pub fn list_dir(&self, ino: u32) -> Result<DirListing, ExtError> {
        self.list_dir_ext(ino, false)
    }

    /// Resuelve una ruta absoluta (`/` separa componentes; nombres exactos en bytes) entre las
    /// entradas vivas.
    pub fn resolve(&self, path: &str) -> Result<Resolved, ExtError> {
        if !path.starts_with('/') {
            return Err(ExtError::InvalidPath {
                path: path.to_string(),
                reason: "debe empezar por /".into(),
            });
        }
        let mut ino = ROOT_INO;
        let mut entry = None;
        let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        for (k, c) in comps.iter().enumerate() {
            let l = self.list_dir(ino)?;
            if l.issues.contains(&ListingIssue::NotADirectory) {
                return Err(ExtError::NotADirectory {
                    path: path.to_string(),
                });
            }
            let Some(e) = l
                .entries
                .into_iter()
                .find(|e| !e.is_deleted() && e.name == c.as_bytes())
            else {
                return Err(ExtError::NotFound {
                    path: path.to_string(),
                    component: (*c).to_string(),
                });
            };
            if k + 1 < comps.len() && !e.is_dir() {
                return Err(ExtError::NotADirectory {
                    path: path.to_string(),
                });
            }
            ino = e.inode;
            entry = Some(e);
        }
        Ok(Resolved { ino, entry })
    }

    /// Recorre el árbol desde el directorio `start` (vivo, o borrado con `start_deleted`) con
    /// `base` como prefijo de las rutas. Con `include_deleted` también las entradas borradas y el
    /// contenido de los directorios borrados cuyo inodo sigue libre. `visit` devuelve `false`
    /// para cancelar (resultado `None`).
    pub fn walk(
        &self,
        start: u32,
        base: &str,
        include_deleted: bool,
        visit: &mut dyn FnMut(&WalkItem) -> bool,
    ) -> Result<Option<WalkSummary>, ExtError> {
        self.walk_from(start, false, base, include_deleted, visit)
    }

    /// Como [`ExtVolume::walk`], indicando si el directorio inicial está borrado.
    pub fn walk_from(
        &self,
        start: u32,
        start_deleted: bool,
        base: &str,
        include_deleted: bool,
        visit: &mut dyn FnMut(&WalkItem) -> bool,
    ) -> Result<Option<WalkSummary>, ExtError> {
        let mut s = WalkSummary::default();
        let mut seen: HashSet<(u32, bool)> = HashSet::new();
        seen.insert((start, start_deleted));
        // Pila: (inodo, borrado, ruta, índice del padre, profundidad).
        let mut stack: Vec<(u32, bool, String, Option<usize>, usize)> = vec![(
            start,
            start_deleted,
            base.trim_end_matches('/').to_string(),
            None,
            0,
        )];
        let mut index = 0usize;
        while let Some((ino, del, path, parent, depth)) = stack.pop() {
            let l = self.list_dir_ext(ino, del)?;
            if !l.issues.is_empty() {
                s.problems.push(DirProblem {
                    path: if path.is_empty() {
                        "/".into()
                    } else {
                        path.clone()
                    },
                    issues: l.issues.clone(),
                });
            }
            let mut subdirs = Vec::new();
            for e in l.entries {
                if e.is_deleted() && !include_deleted {
                    continue;
                }
                if s.entries >= MAX_TREE_ENTRIES {
                    s.truncated = true;
                    return Ok(Some(s));
                }
                let p = format!("{path}/{}", e.display_name());
                let item = WalkItem {
                    path: p.clone(),
                    entry: e,
                    parent_index: parent,
                    depth,
                };
                if !visit(&item) {
                    return Ok(None);
                }
                s.entries += 1;
                let my_index = index;
                index += 1;
                let e = item.entry;
                let descend =
                    e.is_dir() && matches!(e.status, EntryStatus::Live | EntryStatus::Deleted);
                if descend && depth + 1 >= MAX_DEPTH {
                    s.truncated = true;
                } else if descend {
                    let d = e.status == EntryStatus::Deleted;
                    if seen.insert((e.inode, d)) {
                        subdirs.push((e.inode, d, p, Some(my_index), depth + 1));
                    } else {
                        s.cycles += 1;
                    }
                }
            }
            // Orden de visita: el de la lista (la pila se recorre al revés).
            stack.extend(subdirs.into_iter().rev());
        }
        Ok(Some(s))
    }

    /// Busca inodos borrados en las tablas de inodos: libres en su mapa de bits (o con el mapa
    /// ilegible y fecha de borrado), no reservados, con tipo y con fecha de borrado o sin enlaces.
    /// Progreso por grupos; `None` si se cancela.
    pub fn deleted_inodes(&self, obs: &dyn Observer) -> Result<Option<DeletedScan>, ExtError> {
        let sb = &self.info.sb;
        let mut out = DeletedScan::default();
        let isz = usize::from(sb.inode_size);
        let per_read = ((1usize << 20) / isz).max(1) as u32;
        let total = u64::from(sb.group_count);
        for g in 0..sb.group_count {
            if obs.cancelled() {
                return Ok(None);
            }
            obs.progress(u64::from(g), total);
            let Some(d) = self.groups[g as usize].desc() else {
                out.unusable_groups.push(g);
                continue;
            };
            if d.inode_uninit() {
                out.uninit_groups += 1;
                continue;
            }
            let used = if d.flags_trusted() && sb.group_csum() {
                sb.inodes_per_group.saturating_sub(d.itable_unused)
            } else {
                sb.inodes_per_group
            };
            let bm = self.bitmap(true, g)?;
            let mut k = 0u32;
            while k < used {
                let n = per_read.min(used - k);
                let off = d.inode_table * u64::from(sb.block_size) + u64::from(k) * isz as u64;
                let span = read_span(&*self.dev, off, n as usize * isz, self.retries())?;
                for j in 0..n {
                    let a = j as usize * isz;
                    let ino = g * sb.inodes_per_group + k + j + 1;
                    if ino < sb.first_ino {
                        continue;
                    }
                    if !span.trusted(a, a + isz) {
                        out.unreadable_inodes += 1;
                        continue;
                    }
                    let alloc = Self::bit(&bm, u64::from(k + j));
                    if alloc == Alloc::Used {
                        continue;
                    }
                    let raw = &span.data[a..a + isz];
                    if crate::read::le16(raw, 0) == 0 {
                        continue;
                    }
                    let inode = parse_inode(sb, ino, raw);
                    let candidate = if alloc == Alloc::Unknown {
                        inode.dtime != 0
                    } else {
                        inode.dtime != 0 || inode.links_count == 0
                    };
                    if !candidate || inode.file_type() == FileType::Unknown {
                        continue;
                    }
                    if out.inodes.len() >= MAX_DELETED_INODES {
                        out.truncated = true;
                        obs.progress(total, total);
                        return Ok(Some(out));
                    }
                    out.inodes.push(DeletedInode { ino, inode });
                }
                k += n;
            }
        }
        obs.progress(total, total);
        Ok(Some(out))
    }
}

fn push_extent(v: &mut Vec<Extent>, logical: u64, physical: u64, state: RangeState) {
    if let Some(last) = v.last_mut() {
        if last.state == state
            && last.logical + last.len == logical
            && last.physical.map(|p| p + last.len) == Some(physical)
        {
            last.len += 1;
            return;
        }
    }
    v.push(Extent {
        logical,
        len: 1,
        physical: Some(physical),
        state,
    });
}

impl BlockSource for ExtVolume {
    fn block(&self, b: u64) -> Result<BlockData, ExtError> {
        self.read_block(b)
    }
    fn block_alloc(&self, b: u64) -> Result<Alloc, ExtError> {
        self.block_allocation(b)
    }
}

/// Descriptor de un grupo (para la CLI).
pub fn group_desc(vol: &ExtVolume, g: u32) -> Option<&GroupDesc> {
    vol.groups.get(g as usize).and_then(GroupState::desc)
}
