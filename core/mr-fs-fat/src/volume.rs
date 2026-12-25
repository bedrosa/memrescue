//! Apertura de un volumen FAT12/16/32 y acceso a directorios y ficheros.
//!
//! 1. **Arranque** ([`crate::boot::parse_boot`], modo estricto por defecto): el sector 0. En FAT32,
//!    con el principal válido se comprueba la copia de `BkBootSec`; con el principal no válido o
//!    ilegible se prueba **solo el sector 6** (fatgen103) y se acepta si es un arranque FAT32 válido
//!    cuyo propio `BkBootSec` es 6 (se sitúa a sí mismo). Usarla es una corrección informada.
//! 2. **FSInfo** (FAT32): firmas comprobadas; sus contadores son solo informativos.
//! 3. **Tablas FAT** ([`crate::table`]): copia preferida según la selección y la cabecera de cada
//!    copia.
//! 4. **Directorios** ([`FatVolume::list_dir`]): la raíz fija (FAT12/16), una cadena de la FAT o,
//!    para directorios borrados y sin FAT, clústeres contiguos mientras sean directorio plausible.
//! 5. **Ficheros** ([`FatVolume::layout`], [`FatVolume::read`], [`FatVolume::copy`]): cadena para los
//!    vivos, reconstrucción heurística para los borrados, estado por tramo.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use mr_common::Confidence;
use mr_io::BlockDevice;
use mr_part::Severity;

use crate::boot::{
    parse_boot, parse_fsinfo, same_bpb, BootError, BootMode, BootNote, BootSector, FatType, FsInfo,
    FsInfoError, BOOT_SIZE,
};
use crate::dir::{
    first_cluster, parse_slots, plausible_slot, DirEntry, DotEntry, Parsed, Slot, SlotCounts,
    SlotIssue,
};
use crate::dir::{ENTRY_SIZE, MAX_DIR_ENTRIES};
use crate::file::{
    assumed_layout, chain_layout, copy_layout, read_layout, ChainIssue, Chunk, CopyError,
    CopyPolicy, CopyReport, DeletedStrategy, Extent, FileLayout,
};
use crate::names::{fold, OemCodePage};
use crate::read::{read_span, Span};
use crate::table::{CompareObserver, FatComparison, FatEntry, FatSelection, FatTable, HeadState};
use crate::FatError;

/// Reintentos por sector.
pub const DEFAULT_RETRIES: u32 = 1;
/// Tamaño máximo de un directorio (fatgen103: 65 536 entradas).
pub const MAX_DIR_BYTES: u64 = (MAX_DIR_ENTRIES * ENTRY_SIZE) as u64;
/// Profundidad máxima del árbol.
pub const MAX_DEPTH: usize = 256;
/// Entradas máximas de un recorrido del árbol.
pub const MAX_TREE_ENTRIES: usize = 1 << 22;
/// Bytes de rutas que entrega un recorrido del árbol como mucho (rutas largas repetidas en millones
/// de entradas agotarían la memoria de quien las guarda).
pub const MAX_TREE_PATH_BYTES: u64 = 512 << 20;
/// Bytes de directorio que lee un recorrido como mucho (directorios que comparten una cadena larga
/// se leerían una vez cada uno).
pub const MAX_TREE_DIR_BYTES: u64 = 4 << 30;
/// Problemas que guarda un recorrido como mucho (los recuentos son exactos).
pub const MAX_WALK_PROBLEMS: usize = 10_000;
/// Bytes de rutas de esos problemas como mucho (contando la ruta una vez por problema).
pub const MAX_WALK_PROBLEM_BYTES: usize = 64 << 20;
/// Sector estándar de la copia del arranque FAT32.
pub const BACKUP_BOOT_SECTOR: u16 = 6;

/// Opciones de apertura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    pub mode: BootMode,
    pub fat: FatSelection,
    pub deleted: DeletedStrategy,
    pub codepage: OemCodePage,
    pub retries: u32,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            mode: BootMode::Strict,
            fat: FatSelection::Auto,
            deleted: DeletedStrategy::Contiguous,
            codepage: OemCodePage::Cp850,
            retries: DEFAULT_RETRIES,
        }
    }
}

/// Resultado de examinar una posición de sector de arranque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootProbe {
    Valid,
    Invalid(BootError),
    Unreadable { lbas: Vec<u64> },
    OutsideSource,
}

impl BootProbe {
    pub fn code(&self) -> &'static str {
        match self {
            BootProbe::Valid => "valid",
            BootProbe::Invalid(_) => "invalid",
            BootProbe::Unreadable { .. } => "unreadable",
            BootProbe::OutsideSource => "outside_source",
        }
    }
}

impl fmt::Display for BootProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootProbe::Valid => write!(f, "válido"),
            BootProbe::Invalid(e) => write!(f, "{e}"),
            BootProbe::Unreadable { lbas } => write!(f, "ilegible (LBA {lbas:?})"),
            BootProbe::OutsideSource => write!(f, "fuera del origen"),
        }
    }
}

/// Qué arranque se usa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootSource {
    Primary,
    /// La copia FAT32 de este sector.
    Backup {
        sector: u16,
    },
}

/// Estado de la copia del arranque (FAT32).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupState {
    /// FAT12/16: no hay copia.
    NotApplicable,
    /// `BkBootSec` 0 o fuera de la región reservada.
    Absent,
    Matches,
    Differs,
    Invalid(BootError),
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
            BackupState::NotApplicable => "not_applicable",
            BackupState::Absent => "absent",
            BackupState::Matches => "matches",
            BackupState::Differs => "differs",
            BackupState::Invalid(_) => "invalid",
            BackupState::Unreadable { .. } => "unreadable",
            BackupState::OutsideSource => "outside_source",
            BackupState::InUse => "in_use",
        }
    }
}

/// Estado de FSInfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsInfoState {
    NotApplicable,
    Absent,
    Valid(FsInfo),
    Invalid(FsInfoError),
    Unreadable,
}

impl FsInfoState {
    pub fn code(&self) -> &'static str {
        match self {
            FsInfoState::NotApplicable => "not_applicable",
            FsInfoState::Absent => "absent",
            FsInfoState::Valid(_) => "valid",
            FsInfoState::Invalid(_) => "invalid",
            FsInfoState::Unreadable => "unreadable",
        }
    }
}

/// Anomalía del volumen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FatAnomaly {
    BootPrimaryInvalid(BootError),
    BootPrimaryUnreadable {
        lbas: Vec<u64>,
    },
    BootBackupInvalid {
        sector: u16,
        error: BootError,
    },
    BootBackupUnreadable {
        sector: u16,
        lbas: Vec<u64>,
    },
    BootBackupDiffers {
        sector: u16,
    },
    BootBackupOutsideSource {
        sector: u16,
    },
    BootBackupAbsent,
    /// `BkBootSec` distinto del 6 recomendado.
    BootBackupNonStandard {
        sector: u16,
    },
    BootNote(BootNote),
    SectorSizeMismatch {
        boot: u32,
        device: u32,
    },
    VolumeTruncated {
        volume_bytes: u64,
        source_bytes: u64,
    },
    FsInfoInvalid(FsInfoError),
    FsInfoUnreadable,
    /// Cabecera de una copia de la FAT ilegible o incoherente.
    FatHead {
        copy: u32,
        state: HeadState,
    },
    /// La copia preferida no es FAT1.
    FatPreferred {
        copy: u32,
        reason: &'static str,
    },
    /// Sin FAT por petición: cadenas supuestas.
    NoFatSelected,
}

impl FatAnomaly {
    pub fn code(&self) -> &'static str {
        match self {
            FatAnomaly::BootPrimaryInvalid(_) => "boot_primary_invalid",
            FatAnomaly::BootPrimaryUnreadable { .. } => "boot_primary_unreadable",
            FatAnomaly::BootBackupInvalid { .. } => "boot_backup_invalid",
            FatAnomaly::BootBackupUnreadable { .. } => "boot_backup_unreadable",
            FatAnomaly::BootBackupDiffers { .. } => "boot_backup_differs",
            FatAnomaly::BootBackupOutsideSource { .. } => "boot_backup_outside_source",
            FatAnomaly::BootBackupAbsent => "boot_backup_absent",
            FatAnomaly::BootBackupNonStandard { .. } => "boot_backup_non_standard",
            FatAnomaly::BootNote(n) => n.code(),
            FatAnomaly::SectorSizeMismatch { .. } => "sector_size_mismatch",
            FatAnomaly::VolumeTruncated { .. } => "volume_truncated",
            FatAnomaly::FsInfoInvalid(_) => "fsinfo_invalid",
            FatAnomaly::FsInfoUnreadable => "fsinfo_unreadable",
            FatAnomaly::FatHead { .. } => "fat_head",
            FatAnomaly::FatPreferred { .. } => "fat_preferred",
            FatAnomaly::NoFatSelected => "no_fat_selected",
        }
    }

    /// Gravedad (escala de ADR-022).
    pub fn severity(&self) -> Severity {
        match self {
            FatAnomaly::BootPrimaryInvalid(_)
            | FatAnomaly::BootPrimaryUnreadable { .. }
            | FatAnomaly::BootBackupInvalid { .. }
            | FatAnomaly::BootBackupUnreadable { .. }
            | FatAnomaly::BootBackupDiffers { .. }
            | FatAnomaly::FatPreferred { .. } => Severity::Compensated,
            FatAnomaly::VolumeTruncated { .. } | FatAnomaly::NoFatSelected => Severity::Suspicious,
            FatAnomaly::BootNote(n) if n.rejected_in_strict() => Severity::Suspicious,
            FatAnomaly::FatHead { .. } => Severity::Compensated,
            _ => Severity::Notice,
        }
    }
}

impl fmt::Display for FatAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FatAnomaly::BootPrimaryInvalid(e) => {
                write!(f, "el arranque principal no es válido ({e}): se usa la copia")
            }
            FatAnomaly::BootPrimaryUnreadable { lbas } => write!(
                f,
                "el arranque principal no se pudo leer (LBA {lbas:?}): se usa la copia"
            ),
            FatAnomaly::BootBackupInvalid { sector, error } => {
                write!(f, "la copia del arranque (sector {sector}) no es válida: {error}")
            }
            FatAnomaly::BootBackupUnreadable { sector, lbas } => write!(
                f,
                "la copia del arranque (sector {sector}) no se pudo leer (LBA {lbas:?})"
            ),
            FatAnomaly::BootBackupDiffers { sector } => {
                write!(f, "la copia del arranque (sector {sector}) describe otro volumen")
            }
            FatAnomaly::BootBackupOutsideSource { sector } => {
                write!(f, "la copia del arranque (sector {sector}) queda fuera del origen")
            }
            FatAnomaly::BootBackupAbsent => write!(f, "el volumen FAT32 no declara copia del arranque"),
            FatAnomaly::BootBackupNonStandard { sector } => write!(
                f,
                "la copia del arranque está en el sector {sector} (se recomienda el 6)"
            ),
            FatAnomaly::BootNote(n) => n.fmt(f),
            FatAnomaly::SectorSizeMismatch { boot, device } => write!(
                f,
                "el arranque declara sectores de {boot} B y el origen tiene {device} B"
            ),
            FatAnomaly::VolumeTruncated {
                volume_bytes,
                source_bytes,
            } => write!(
                f,
                "el volumen declara {volume_bytes} bytes y el origen tiene {source_bytes}: lo que falta no se lee"
            ),
            FatAnomaly::FsInfoInvalid(e) => write!(f, "FSInfo no es válido ({e})"),
            FatAnomaly::FsInfoUnreadable => write!(f, "FSInfo no se pudo leer"),
            FatAnomaly::FatHead { copy, state } => match state {
                HeadState::Unreadable => {
                    write!(f, "la cabecera de FAT{} es ilegible", copy + 1)
                }
                HeadState::Mismatch { fat0, fat1 } => write!(
                    f,
                    "la cabecera de FAT{} es incoherente (FAT[0] = 0x{fat0:X}, FAT[1] = 0x{fat1:X})",
                    copy + 1
                ),
                HeadState::Ok => write!(f, "cabecera de FAT{} correcta", copy + 1),
            },
            FatAnomaly::FatPreferred { copy, reason } => {
                write!(f, "se usa FAT{} ({reason})", copy + 1)
            }
            FatAnomaly::NoFatSelected => write!(
                f,
                "sin tabla FAT (por petición): todos los ficheros se leen como contiguos y su posición es supuesta"
            ),
        }
    }
}

/// Lo que se sabe del volumen al abrirlo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub boot: BootSector,
    pub boot_source: BootSource,
    pub primary_boot: BootProbe,
    pub backup_boot: BackupState,
    pub fsinfo: FsInfoState,
    pub heads: Vec<HeadState>,
    pub device_sector_size: u32,
    pub source_bytes: u64,
    pub anomalies: Vec<FatAnomaly>,
    pub options: OpenOptions,
}

impl VolumeInfo {
    /// Confianza del volumen según la anomalía más grave.
    pub fn confidence(&self) -> Confidence {
        let worst = self.anomalies.iter().map(FatAnomaly::severity).max();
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

/// Directorio que se lista.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirRef {
    Root,
    Cluster { first: u32, deleted: bool },
}

/// Problema del listado de un directorio (no de una ranura).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingIssue {
    Chain(ChainIssue),
    /// Directorio borrado o sin FAT cuyo primer clúster no empieza por `.` y `..` (no se lista).
    NoDotEntries,
    /// Directorio borrado cuyo primer clúster está asignado (su contenido es de otro: no se lista).
    FirstClusterAllocated,
    /// Directorio borrado cuyo primer clúster tiene la entrada de la FAT ilegible.
    FirstClusterUnknown,
    /// El directorio ocupa más de 2 MiB: el resto no se lee.
    TooLarge,
    /// `.` no apunta al propio directorio.
    DotMismatch {
        found: u32,
    },
    /// Sin cadena: no se encontró la entrada de fin antes de un clúster que ya no parece del
    /// directorio. Puede tener más entradas.
    EndNotFound,
    /// Recorrido: ya se listó un directorio con el mismo clúster inicial (ciclo o entrada repetida).
    AlreadyListed {
        cluster: u32,
    },
}

impl ListingIssue {
    /// `true` si por este problema faltan entradas o no se sabe si son de este directorio.
    pub fn loses_entries(&self) -> bool {
        !matches!(self, ListingIssue::Chain(ChainIssue::FallbackCopy { .. }))
    }

    pub fn code(&self) -> &'static str {
        match self {
            ListingIssue::Chain(c) => c.code(),
            ListingIssue::NoDotEntries => "no_dot_entries",
            ListingIssue::FirstClusterAllocated => "first_cluster_allocated",
            ListingIssue::FirstClusterUnknown => "first_cluster_unknown",
            ListingIssue::TooLarge => "directory_too_large",
            ListingIssue::DotMismatch { .. } => "dot_mismatch",
            ListingIssue::EndNotFound => "directory_end_not_found",
            ListingIssue::AlreadyListed { .. } => "directory_already_listed",
        }
    }
}

impl fmt::Display for ListingIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListingIssue::Chain(c) => c.fmt(f),
            ListingIssue::NoDotEntries => write!(
                f,
                "el primer clúster no empieza por las entradas «.» y «..»: no se interpreta como directorio"
            ),
            ListingIssue::FirstClusterAllocated => write!(
                f,
                "el primer clúster del directorio borrado está asignado (a otro fichero o al mismo directorio renombrado o movido): no se lista"
            ),
            ListingIssue::FirstClusterUnknown => write!(
                f,
                "no se sabe si el primer clúster del directorio borrado está libre (FAT ilegible): no se lista"
            ),
            ListingIssue::TooLarge => write!(f, "el directorio supera 2 MiB: el resto no se lee"),
            ListingIssue::DotMismatch { found } => {
                write!(f, "la entrada «.» apunta al clúster {found}")
            }
            ListingIssue::EndNotFound => write!(
                f,
                "sin cadena y sin entrada de fin: el directorio puede tener más entradas"
            ),
            ListingIssue::AlreadyListed { cluster } => write!(
                f,
                "ya se recorrió un directorio que empieza en el clúster {cluster}: no se repite"
            ),
        }
    }
}

/// Listado de un directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    pub dir: DirRef,
    pub entries: Vec<DirEntry>,
    pub dots: Vec<DotEntry>,
    pub label: Option<String>,
    /// Como mucho [`crate::dir::MAX_SLOT_ISSUES`]; los recuentos exactos están en `slot_counts`.
    pub slot_issues: Vec<SlotIssue>,
    pub slot_counts: SlotCounts,
    pub issues: Vec<ListingIssue>,
    /// Clústeres leídos (0 en la raíz fija).
    pub clusters: Vec<u32>,
    /// Leído por contigüidad (borrado o sin FAT), no por una cadena.
    pub heuristic: bool,
    pub end_seen: bool,
}

impl DirListing {
    /// Ranuras ilegibles (no interpretadas).
    pub fn unreadable_slots(&self) -> u64 {
        self.slot_counts.unreadable
    }

    /// `false` si puede faltar alguna entrada o no se sabe si son de este directorio.
    pub fn is_complete(&self) -> bool {
        self.slot_counts.lost() == 0 && !self.issues.iter().any(ListingIssue::loses_entries)
    }

    /// Entradas vivas.
    pub fn live(&self) -> impl Iterator<Item = &DirEntry> {
        self.entries.iter().filter(|e| !e.is_deleted())
    }
}

/// Volumen FAT abierto.
pub struct FatVolume {
    dev: Arc<dyn BlockDevice>,
    info: VolumeInfo,
    table: FatTable,
}

impl fmt::Debug for FatVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FatVolume")
            .field("info", &self.info)
            .finish()
    }
}

fn probe_at(
    dev: &dyn BlockDevice,
    offset: u64,
    retries: u32,
) -> Result<Result<Span, BootProbe>, FatError> {
    let span = read_span(dev, offset, BOOT_SIZE, retries)?;
    if span.inside < BOOT_SIZE {
        return Ok(Err(BootProbe::OutsideSource));
    }
    if !span.untrusted.is_empty() {
        let mut lbas: Vec<u64> = span.untrusted.iter().map(|u| u.0).collect();
        lbas.dedup();
        return Ok(Err(BootProbe::Unreadable { lbas }));
    }
    Ok(Ok(span))
}

impl FatVolume {
    /// Abre el volumen FAT que empieza en el primer byte de `dev`.
    pub fn open(dev: Arc<dyn BlockDevice>, opts: OpenOptions) -> Result<FatVolume, FatError> {
        let r = opts.retries;
        let mut anomalies = Vec::new();
        let primary_span = probe_at(&*dev, 0, r)?;
        let primary = match &primary_span {
            Ok(s) => parse_boot(&s.data, opts.mode).map_err(BootProbe::Invalid),
            Err(p) => Err(p.clone()),
        };
        let (boot, boot_source, primary_probe, backup_state) = match primary {
            Ok(boot) => {
                let raw = primary_span
                    .as_ref()
                    .map(|s| s.data.clone())
                    .unwrap_or_default();
                let backup = check_backup(&*dev, &boot, &raw, opts, &mut anomalies)?;
                (boot, BootSource::Primary, BootProbe::Valid, backup)
            }
            Err(probe) => {
                // Copia FAT32 en el sector 6, con cada tamaño de sector posible (el del origen
                // primero).
                let mut sizes = vec![dev.sector_size()];
                for s in [512u32, 1024, 2048, 4096] {
                    if !sizes.contains(&s) {
                        sizes.push(s);
                    }
                }
                let mut found = None;
                let mut backup_probe = None;
                for bps in sizes {
                    let off = u64::from(BACKUP_BOOT_SECTOR) * u64::from(bps);
                    match probe_at(&*dev, off, r)? {
                        Ok(s) => match parse_boot(&s.data, opts.mode) {
                            Ok(b)
                                if b.bytes_per_sector == bps
                                    && b.fat_type == FatType::Fat32
                                    && b.backup_boot_sector == BACKUP_BOOT_SECTOR =>
                            {
                                found = Some(b);
                                break;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                if bps == dev.sector_size() {
                                    backup_probe = Some(BootProbe::Invalid(e));
                                }
                            }
                        },
                        Err(p) => {
                            if bps == dev.sector_size() {
                                backup_probe = Some(p);
                            }
                        }
                    }
                }
                let Some(boot) = found else {
                    return Err(FatError::NotFat {
                        primary: probe,
                        backup: backup_probe,
                    });
                };
                anomalies.push(match &probe {
                    BootProbe::Invalid(e) => FatAnomaly::BootPrimaryInvalid(e.clone()),
                    BootProbe::Unreadable { lbas } => {
                        FatAnomaly::BootPrimaryUnreadable { lbas: lbas.clone() }
                    }
                    _ => FatAnomaly::BootPrimaryUnreadable { lbas: vec![] },
                });
                (
                    boot,
                    BootSource::Backup {
                        sector: BACKUP_BOOT_SECTOR,
                    },
                    probe,
                    BackupState::InUse,
                )
            }
        };
        for n in &boot.notes {
            anomalies.push(FatAnomaly::BootNote(n.clone()));
        }
        if boot.bytes_per_sector != dev.sector_size() {
            anomalies.push(FatAnomaly::SectorSizeMismatch {
                boot: boot.bytes_per_sector,
                device: dev.sector_size(),
            });
        }
        let source_bytes = dev.sector_count() * u64::from(dev.sector_size());
        if boot.volume_bytes() > source_bytes {
            anomalies.push(FatAnomaly::VolumeTruncated {
                volume_bytes: boot.volume_bytes(),
                source_bytes,
            });
        }
        let fsinfo = read_fsinfo(&*dev, &boot, r)?;
        match &fsinfo {
            FsInfoState::Invalid(e) => anomalies.push(FatAnomaly::FsInfoInvalid(*e)),
            FsInfoState::Unreadable => anomalies.push(FatAnomaly::FsInfoUnreadable),
            _ => {}
        }
        if let FatSelection::Copy(k) = opts.fat {
            if k >= boot.num_fats {
                return Err(FatError::FatCopyOutOfRange {
                    copy: k,
                    count: boot.num_fats,
                });
            }
        }
        let mut table = FatTable::new(Arc::clone(&dev), boot.clone(), r, opts.fat);
        let heads: Vec<HeadState> = (0..boot.num_fats)
            .map(|k| table.head(k))
            .collect::<Result<_, _>>()?;
        for (k, h) in heads.iter().enumerate() {
            if *h != HeadState::Ok {
                anomalies.push(FatAnomaly::FatHead {
                    copy: k as u32,
                    state: *h,
                });
            }
        }
        let preferred = match opts.fat {
            FatSelection::None => {
                anomalies.push(FatAnomaly::NoFatSelected);
                None
            }
            FatSelection::Copy(k) => Some(k),
            FatSelection::Auto => {
                let active = boot.active_fat().filter(|&a| a < boot.num_fats);
                let p = match active {
                    Some(a) => {
                        if a != 0 {
                            anomalies.push(FatAnomaly::FatPreferred {
                                copy: a,
                                reason: "FAT activa con el reflejo desactivado",
                            });
                        }
                        a
                    }
                    None if heads[0] == HeadState::Ok => 0,
                    None => match heads.iter().position(|h| *h == HeadState::Ok) {
                        Some(k) => {
                            anomalies.push(FatAnomaly::FatPreferred {
                                copy: k as u32,
                                reason: "la cabecera de FAT1 no es válida",
                            });
                            k as u32
                        }
                        None => 0,
                    },
                };
                Some(p)
            }
        };
        table.set_preferred(preferred, &heads);
        Ok(FatVolume {
            info: VolumeInfo {
                boot,
                boot_source,
                primary_boot: primary_probe,
                backup_boot: backup_state,
                fsinfo,
                heads,
                device_sector_size: dev.sector_size(),
                source_bytes,
                anomalies,
                options: opts,
            },
            dev,
            table,
        })
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    pub fn boot(&self) -> &BootSector {
        &self.info.boot
    }

    pub fn table(&self) -> &FatTable {
        &self.table
    }

    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }

    /// Compara las copias de la FAT (ver [`FatTable::compare`]). `None` si se cancela.
    pub fn compare_fats(
        &self,
        obs: &dyn CompareObserver,
    ) -> Result<Option<FatComparison>, FatError> {
        Ok(self.table.compare(obs)?)
    }

    fn dir_limit(&self) -> u64 {
        (MAX_DIR_BYTES / u64::from(self.info.boot.cluster_size)).max(1)
    }

    fn slots_of(&self, span: &Span, base: u64, out: &mut Vec<Slot>) {
        let n = span.data.len() / ENTRY_SIZE;
        for i in 0..n {
            let a = i * ENTRY_SIZE;
            let z = a + ENTRY_SIZE;
            if span.trusted(a, z) {
                let mut b = [0u8; ENTRY_SIZE];
                b.copy_from_slice(&span.data[a..z]);
                out.push(Slot {
                    offset: base + a as u64,
                    bytes: Some(b),
                    lba: None,
                });
            } else {
                out.push(Slot {
                    offset: base + a as u64,
                    bytes: None,
                    lba: span.untrusted_in(a, z).first().copied(),
                });
            }
        }
    }

    fn read_cluster(&self, c: u32) -> Result<(Span, u64), FatError> {
        let off = self
            .info
            .boot
            .cluster_offset(c)
            .ok_or(FatError::Internal("clúster fuera del volumen"))?;
        let span = read_span(
            &*self.dev,
            off,
            self.info.boot.cluster_size as usize,
            self.info.options.retries,
        )?;
        Ok((span, off))
    }

    /// Lista un directorio.
    pub fn list_dir(&self, dir: DirRef) -> Result<DirListing, FatError> {
        let b = &self.info.boot;
        let mut slots = Vec::new();
        let mut issues = Vec::new();
        let mut clusters = Vec::new();
        let mut heuristic = false;
        let (is_root, deleted) = match dir {
            DirRef::Root => (true, false),
            DirRef::Cluster { deleted, .. } => (false, deleted),
        };
        let no_fat = self.table.selection() == FatSelection::None;
        let fixed_root = is_root && b.fat_type != FatType::Fat32;
        if fixed_root {
            let len = (b.root_dir_sectors * u64::from(b.bytes_per_sector)) as usize;
            let span = read_span(&*self.dev, b.root_offset(), len, self.info.options.retries)?;
            self.slots_of(&span, b.root_offset(), &mut slots);
        } else {
            let first = match dir {
                DirRef::Root => b.root_cluster,
                DirRef::Cluster { first, .. } => first,
            };
            if deleted || no_fat {
                heuristic = true;
                self.heuristic_dir(
                    first,
                    !is_root,
                    deleted,
                    &mut slots,
                    &mut issues,
                    &mut clusters,
                )?;
            } else {
                let l = chain_layout(b, &self.table, first, None, self.dir_limit())?;
                let total: u64 = l.extents.iter().map(Extent::clusters).sum();
                for i in l.issues.clone() {
                    issues.push(ListingIssue::Chain(i));
                }
                if total >= self.dir_limit()
                    && matches!(
                        self.table.lookup(l.clusters().last().unwrap_or(0))?.entry,
                        Some(FatEntry::Next(_))
                    )
                {
                    issues.push(ListingIssue::TooLarge);
                }
                for c in l.clusters() {
                    let (span, off) = self.read_cluster(c)?;
                    self.slots_of(&span, off, &mut slots);
                    clusters.push(c);
                }
            }
        }
        let parsed: Parsed = parse_slots(
            &slots,
            self.info.options.codepage,
            is_root,
            b.fat_type == FatType::Fat32,
        );
        if let (DirRef::Cluster { first, .. }, Some(d)) =
            (dir, parsed.dots.iter().find(|d| !d.dotdot))
        {
            if d.first_cluster != first {
                issues.push(ListingIssue::DotMismatch {
                    found: d.first_cluster,
                });
            }
        }
        let mut entries = parsed.entries;
        if deleted {
            for e in &mut entries {
                e.in_deleted_dir = true;
            }
        }
        Ok(DirListing {
            dir,
            entries,
            dots: parsed.dots,
            label: parsed.label,
            slot_issues: parsed.issues,
            slot_counts: parsed.counts,
            issues,
            clusters,
            heuristic,
            end_seen: parsed.end_seen,
        })
    }

    /// Directorio sin cadena: clústeres consecutivos desde `first` mientras sean directorio
    /// plausible (y libres en la FAT si el directorio está borrado).
    fn heuristic_dir(
        &self,
        first: u32,
        require_dots: bool,
        deleted: bool,
        slots: &mut Vec<Slot>,
        issues: &mut Vec<ListingIssue>,
        clusters: &mut Vec<u32>,
    ) -> Result<(), FatError> {
        let b = &self.info.boot;
        if first < 2 || first > b.max_cluster() {
            issues.push(ListingIssue::Chain(ChainIssue::StartInvalid {
                cluster: first,
            }));
            return Ok(());
        }
        if deleted && b.start_high_word_doubtful(first) {
            issues.push(ListingIssue::Chain(ChainIssue::StartHighWordMissing {
                cluster: first,
            }));
        }
        let check_free = deleted && self.table.selection() != FatSelection::None;
        let limit = self.dir_limit();
        for i in 0..limit {
            let Some(c) = first
                .checked_add(i as u32)
                .filter(|&c| c <= b.max_cluster())
            else {
                issues.push(ListingIssue::EndNotFound);
                return Ok(());
            };
            if check_free {
                match self.table.lookup(c)?.entry {
                    Some(FatEntry::Free) => {}
                    Some(_) if i == 0 => {
                        issues.push(ListingIssue::FirstClusterAllocated);
                        return Ok(());
                    }
                    None if i == 0 => {
                        issues.push(ListingIssue::FirstClusterUnknown);
                        return Ok(());
                    }
                    _ => {
                        issues.push(ListingIssue::EndNotFound);
                        return Ok(());
                    }
                }
            }
            let (span, off) = self.read_cluster(c)?;
            let mut these = Vec::new();
            self.slots_of(&span, off, &mut these);
            if i == 0 && require_dots {
                let dot_ok = |s: &Slot, name: &[u8; 11]| {
                    s.bytes
                        .is_some_and(|x| &x[..11] == name && x[11] & 0x10 != 0)
                };
                let ok = these.len() >= 2
                    && dot_ok(&these[0], b".          ")
                    && dot_ok(&these[1], b"..         ")
                    && these[0]
                        .bytes
                        .is_some_and(|x| first_cluster(&x, b.fat_type == FatType::Fat32) == c);
                if !ok {
                    issues.push(ListingIssue::NoDotEntries);
                    return Ok(());
                }
            } else if i > 0
                && !these
                    .iter()
                    .all(|s| s.bytes.as_ref().is_none_or(plausible_slot))
            {
                issues.push(ListingIssue::EndNotFound);
                return Ok(());
            }
            let ended = these.iter().any(|s| s.bytes.is_some_and(|x| x[0] == 0x00));
            slots.append(&mut these);
            clusters.push(c);
            if ended {
                return Ok(());
            }
        }
        issues.push(ListingIssue::TooLarge);
        Ok(())
    }

    /// Directorio al que lleva una entrada de directorio (`None` si no es un directorio o su
    /// clúster no es válido).
    pub fn subdir(&self, e: &DirEntry) -> Option<DirRef> {
        if !e.is_dir() {
            return None;
        }
        let b = &self.info.boot;
        if e.first_cluster < 2 || e.first_cluster > b.max_cluster() {
            return None;
        }
        Some(DirRef::Cluster {
            first: e.first_cluster,
            deleted: e.is_deleted(),
        })
    }

    /// Disposición del contenido de un fichero (no de un directorio).
    pub fn layout(&self, e: &DirEntry) -> Result<FileLayout, FatError> {
        let b = &self.info.boot;
        let size = u64::from(e.size);
        if e.is_deleted() || self.table.selection() == FatSelection::None {
            assumed_layout(
                b,
                &self.table,
                e.first_cluster,
                size,
                self.info.options.deleted,
                !e.is_deleted(),
                // Una entrada sin 0xE5 (dentro de un directorio borrado) conserva su palabra alta.
                e.deleted && b.start_high_word_doubtful(e.first_cluster),
            )
        } else {
            chain_layout(b, &self.table, e.first_cluster, Some(size), u64::MAX)
        }
    }

    /// Lee `len` bytes (como mucho [`crate::file::MAX_READ`]) desde `offset`.
    pub fn read(
        &self,
        layout: &FileLayout,
        offset: u64,
        len: usize,
        fill: [u8; 4],
    ) -> Result<Chunk, FatError> {
        read_layout(
            &*self.dev,
            &self.info.boot,
            layout,
            offset,
            len,
            fill,
            self.info.options.retries,
        )
    }

    /// Copia el fichero a `w` con memoria acotada.
    pub fn copy(
        &self,
        layout: &FileLayout,
        policy: CopyPolicy,
        w: &mut dyn std::io::Write,
    ) -> Result<CopyReport, CopyError> {
        copy_layout(
            &*self.dev,
            &self.info.boot,
            layout,
            policy,
            self.info.options.retries,
            w,
        )
    }

    /// Resuelve una ruta absoluta (`/a/b`, también con `\`) entre las entradas **vivas**, sin
    /// distinguir mayúsculas, por nombre largo o corto. `None` en `entry` = la raíz.
    pub fn resolve(&self, path: &str) -> Result<Resolved, FatError> {
        let norm = path.replace('\\', "/");
        if !norm.starts_with('/') {
            return Err(FatError::InvalidPath {
                path: path.into(),
                reason: "debe empezar por /".into(),
            });
        }
        let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() > MAX_DEPTH {
            return Err(FatError::InvalidPath {
                path: path.into(),
                reason: "demasiados componentes".into(),
            });
        }
        let mut dir = DirRef::Root;
        let mut entry: Option<DirEntry> = None;
        for (i, part) in parts.iter().enumerate() {
            if *part == "." || *part == ".." {
                return Err(FatError::InvalidPath {
                    path: path.into(),
                    reason: "no se admiten «.» ni «..»".into(),
                });
            }
            let listing = self.list_dir(dir)?;
            let want = fold(part);
            let found = listing
                .live()
                .find(|e| fold(&e.name) == want || fold(&e.short_name) == want)
                .cloned()
                .ok_or_else(|| FatError::NotFound {
                    path: path.into(),
                    component: (*part).into(),
                })?;
            if i + 1 < parts.len() {
                dir = self
                    .subdir(&found)
                    .ok_or_else(|| FatError::NotADirectory { path: path.into() })?;
            }
            entry = Some(found);
        }
        Ok(Resolved { parent: dir, entry })
    }

    /// Recorre el árbol desde `start` en profundidad. `visit` recibe cada entrada con su ruta y su
    /// profundidad; devolver `false` cancela (resultado `None`).
    ///
    /// Los directorios vivos se recorren antes que los borrados: una entrada borrada que comparte
    /// clúster con un directorio vivo (renombrado, movido) nunca impide listar el vivo. Un
    /// directorio que no se puede listar siempre queda en los problemas del resumen.
    pub fn walk(
        &self,
        start: DirRef,
        start_path: &str,
        include_deleted: bool,
        visit: &mut dyn FnMut(&WalkItem) -> bool,
    ) -> Result<Option<WalkSummary>, FatError> {
        let mut summary = WalkSummary::default();
        let mut seen: HashSet<DirRef> = HashSet::new();
        let mut path_bytes = 0u64;
        let mut dir_bytes = 0u64;
        // Pendientes vivos y borrados; los borrados esperan a que no queden vivos.
        type Pending = (DirRef, String, usize, Option<usize>);
        let mut live: Vec<Pending> = Vec::new();
        let mut deleted: Vec<Pending> = vec![(
            start,
            start_path.trim_end_matches('/').to_string(),
            0usize,
            None,
        )];
        while let Some((dir, path, depth, parent_index)) = live.pop().or_else(|| deleted.pop()) {
            let shown = if path.is_empty() { "/" } else { &path };
            // La raíz FAT32 es también un clúster al que se puede volver a llegar.
            let key = match dir {
                DirRef::Root if self.info.boot.fat_type == FatType::Fat32 => DirRef::Cluster {
                    first: self.info.boot.root_cluster,
                    deleted: false,
                },
                d => d,
            };
            if let DirRef::Cluster { first, deleted } = key {
                if deleted
                    && seen.contains(&DirRef::Cluster {
                        first,
                        deleted: false,
                    })
                {
                    summary.add_problem(shown, vec![ListingIssue::FirstClusterAllocated]);
                    continue;
                }
                if !seen.insert(key) {
                    summary.cycles += 1;
                    summary
                        .add_problem(shown, vec![ListingIssue::AlreadyListed { cluster: first }]);
                    continue;
                }
            }
            if dir_bytes >= MAX_TREE_DIR_BYTES {
                summary.truncated = true;
                return Ok(Some(summary));
            }
            let listing = self.list_dir(dir)?;
            dir_bytes += listing.clusters.len() as u64 * u64::from(self.info.boot.cluster_size);
            summary.directories += 1;
            summary.add_listing(
                shown,
                listing.issues,
                listing.slot_issues,
                listing.slot_counts,
            );
            let (mut live_subs, mut deleted_subs) = (Vec::new(), Vec::new());
            for e in &listing.entries {
                if e.is_deleted() && !include_deleted {
                    continue;
                }
                let item_path = format!("{path}/{}", e.name);
                path_bytes += item_path.len() as u64;
                if summary.entries >= MAX_TREE_ENTRIES || path_bytes > MAX_TREE_PATH_BYTES {
                    summary.truncated = true;
                    return Ok(Some(summary));
                }
                let index = summary.entries;
                summary.entries += 1;
                let item = WalkItem {
                    path: item_path,
                    depth,
                    index,
                    parent_index,
                    entry: e.clone(),
                };
                if !visit(&item) {
                    return Ok(None);
                }
                if !e.is_dir() {
                    continue;
                }
                let Some(sub) = self.subdir(e) else {
                    summary.add_problem(
                        &item.path,
                        vec![ListingIssue::Chain(ChainIssue::StartInvalid {
                            cluster: e.first_cluster,
                        })],
                    );
                    continue;
                };
                if depth + 1 >= MAX_DEPTH {
                    summary.truncated = true;
                    continue;
                }
                let next = (sub, item.path, depth + 1, Some(index));
                if e.is_deleted() {
                    deleted_subs.push(next);
                } else {
                    live_subs.push(next);
                }
            }
            // Orden de recorrido: el del directorio.
            live.extend(live_subs.into_iter().rev());
            deleted.extend(deleted_subs.into_iter().rev());
        }
        Ok(Some(summary))
    }
}

fn check_backup(
    dev: &dyn BlockDevice,
    boot: &BootSector,
    raw: &[u8],
    opts: OpenOptions,
    anomalies: &mut Vec<FatAnomaly>,
) -> Result<BackupState, FatError> {
    if boot.fat_type != FatType::Fat32 {
        return Ok(BackupState::NotApplicable);
    }
    let bk = boot.backup_boot_sector;
    if bk == 0 || bk == 0xFFFF || u32::from(bk) >= boot.reserved_sectors {
        anomalies.push(FatAnomaly::BootBackupAbsent);
        return Ok(BackupState::Absent);
    }
    if bk != BACKUP_BOOT_SECTOR {
        anomalies.push(FatAnomaly::BootBackupNonStandard { sector: bk });
    }
    let off = u64::from(bk) * u64::from(boot.bytes_per_sector);
    Ok(match probe_at(dev, off, opts.retries)? {
        Err(BootProbe::OutsideSource) => {
            anomalies.push(FatAnomaly::BootBackupOutsideSource { sector: bk });
            BackupState::OutsideSource
        }
        Err(BootProbe::Unreadable { lbas }) => {
            anomalies.push(FatAnomaly::BootBackupUnreadable {
                sector: bk,
                lbas: lbas.clone(),
            });
            BackupState::Unreadable { lbas }
        }
        Err(_) => BackupState::OutsideSource,
        Ok(s) => match parse_boot(&s.data, BootMode::Tolerant) {
            Err(e) => {
                anomalies.push(FatAnomaly::BootBackupInvalid {
                    sector: bk,
                    error: e.clone(),
                });
                BackupState::Invalid(e)
            }
            Ok(_) if same_bpb(raw, &s.data) => BackupState::Matches,
            Ok(_) => {
                anomalies.push(FatAnomaly::BootBackupDiffers { sector: bk });
                BackupState::Differs
            }
        },
    })
}

fn read_fsinfo(
    dev: &dyn BlockDevice,
    boot: &BootSector,
    retries: u32,
) -> Result<FsInfoState, FatError> {
    if boot.fat_type != FatType::Fat32 {
        return Ok(FsInfoState::NotApplicable);
    }
    let s = boot.fsinfo_sector;
    if s == 0 || s == 0xFFFF || u32::from(s) >= boot.reserved_sectors {
        return Ok(FsInfoState::Absent);
    }
    let off = u64::from(s) * u64::from(boot.bytes_per_sector);
    Ok(match probe_at(dev, off, retries)? {
        Err(_) => FsInfoState::Unreadable,
        Ok(span) => match parse_fsinfo(&span.data) {
            Ok(i) => FsInfoState::Valid(i),
            Err(e) => FsInfoState::Invalid(e),
        },
    })
}

/// Resultado de resolver una ruta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// Directorio que contiene la entrada (la raíz si la ruta es «/»).
    pub parent: DirRef,
    /// `None` = la raíz.
    pub entry: Option<DirEntry>,
}

/// Entrada visitada en un recorrido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkItem {
    pub path: String,
    pub depth: usize,
    /// Orden de visita (desde 0).
    pub index: usize,
    /// `index` del directorio que la contiene (`None` si es el directorio de partida).
    pub parent_index: Option<usize>,
    pub entry: DirEntry,
}

/// Problemas de un directorio del recorrido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirProblem {
    pub path: String,
    pub issues: Vec<ListingIssue>,
    pub slot_issues: Vec<SlotIssue>,
}

/// Resumen de un recorrido.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkSummary {
    pub directories: u64,
    pub entries: usize,
    /// Como mucho [`MAX_WALK_PROBLEMS`] problemas en total y [`MAX_WALK_PROBLEM_BYTES`] de rutas.
    pub problems: Vec<DirProblem>,
    /// Problemas que no se guardaron por los límites.
    pub problems_omitted: u64,
    /// Problemas por los que faltan entradas (recuento exacto, también de los no guardados): los de
    /// directorio y cada ranura ilegible o no válida.
    pub lost: u64,
    /// Ranuras ilegibles (recuento exacto).
    pub unreadable_slots: u64,
    /// Directorios a los que se volvió a llegar (no se siguen).
    pub cycles: u64,
    /// Límite de entradas, de profundidad, de bytes de rutas o de directorio alcanzado.
    pub truncated: bool,
    stored: usize,
    stored_bytes: usize,
}

impl WalkSummary {
    /// `false` si puede faltar alguna entrada del árbol.
    pub fn is_complete(&self) -> bool {
        self.lost == 0 && self.cycles == 0 && !self.truncated
    }

    fn add_problem(&mut self, path: &str, issues: Vec<ListingIssue>) {
        self.add_listing(path, issues, Vec::new(), SlotCounts::default());
    }

    fn add_listing(
        &mut self,
        path: &str,
        mut issues: Vec<ListingIssue>,
        mut slot_issues: Vec<SlotIssue>,
        counts: SlotCounts,
    ) {
        self.lost += counts.lost() + issues.iter().filter(|i| i.loses_entries()).count() as u64;
        self.unreadable_slots += counts.unreadable;
        self.problems_omitted += counts.omitted;
        let total = issues.len() + slot_issues.len();
        if total == 0 {
            return;
        }
        let by_bytes = (MAX_WALK_PROBLEM_BYTES - self.stored_bytes) / path.len().max(1);
        let room = (MAX_WALK_PROBLEMS - self.stored).min(by_bytes);
        issues.truncate(room);
        slot_issues.truncate(room - issues.len());
        let kept = issues.len() + slot_issues.len();
        self.problems_omitted += (total - kept) as u64;
        if kept == 0 {
            return;
        }
        self.stored += kept;
        self.stored_bytes += kept * path.len();
        self.problems.push(DirProblem {
            path: path.into(),
            issues,
            slot_issues,
        });
    }
}
