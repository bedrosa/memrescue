//! Apertura de un volumen exFAT.
//!
//! 1. **Región de arranque** (§3). Se examina la principal (sectores 0 a 11) y la copia (12 a 23):
//!    sector de arranque válido ([`crate::boot::parse_boot`]) y suma del sector 11. Se usa la
//!    principal si es válida; si no, la copia si es válida (corrección informada,
//!    `ValidWithFixes`). Con la principal válida, la copia se compara y su estado se informa.
//! 2. **Modo** ([`OpenMode`]). En modo **estricto** (por defecto) la región usada debe tener la suma
//!    correcta y el directorio raíz debe tener un bitmap de asignación y una tabla de mayúsculas
//!    utilizables. En modo **tolerante** (petición explícita) se acepta un sector de arranque válido
//!    con la suma incorrecta o ilegible, y la falta del bitmap o de la tabla de mayúsculas: el
//!    volumen se abre con la confianza rebajada (`Suspicious`) y cada anomalía se informa. Sin
//!    bitmap, la asignación de todos los clústeres es desconocida (ningún dato de un borrado se da
//!    por original); sin tabla, los nombres se comparan con el plegado de reserva.
//! 3. **TexFAT** (`NumberOfFats` = 2): detectado y no admitido en ninguno de los dos modos.
//! 4. **Directorio raíz**: cadena FAT desde `FirstClusterOfRootDirectory`; sus entradas primarias
//!    críticas (bitmap, mayúsculas, etiqueta) y benignas (GUID) se interpretan aquí.

use std::fmt;
use std::sync::Arc;

use mr_common::Confidence;
use mr_io::BlockDevice;
use mr_part::Severity;

use crate::alloc::{Bitmap, Fat, PagedTable, Segment};
use crate::boot::{
    bad_extended_signatures, check_region_checksum, parse_boot, BootError, BootNote, BootSector,
    ChecksumCheck, REGION_SECTORS,
};
use crate::dir::{self, RawItem};
use crate::layout::{resolve, ChainIssue, Layout};
use crate::read::{le16, le32, le64, read_span, source_bytes};
use crate::upcase::{table_checksum, Upcase, MAX_TABLE_BYTES};
use crate::ExfatError;

/// Reintentos por sector en las lecturas del lector exFAT.
pub const DEFAULT_RETRIES: u32 = 1;
/// Tamaño máximo de un directorio (§9.5: 256 MiB).
pub const MAX_DIRECTORY_BYTES: u64 = 256 << 20;

/// Modo de apertura (ver el módulo).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenMode {
    #[default]
    Strict,
    Tolerant,
}

impl OpenMode {
    pub fn code(self) -> &'static str {
        match self {
            OpenMode::Strict => "strict",
            OpenMode::Tolerant => "tolerant",
        }
    }
}

/// Opciones de apertura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    pub mode: OpenMode,
    pub retries: u32,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            mode: OpenMode::Strict,
            retries: DEFAULT_RETRIES,
        }
    }
}

/// Resultado de examinar una región de arranque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionProbe {
    /// Sector de arranque válido y suma correcta.
    Valid,
    /// Sector de arranque válido, pero la suma no coincide.
    ChecksumMismatch {
        computed: u32,
        stored: u32,
    },
    /// Sector de arranque válido, pero algún sector de la región no es fiable o falta.
    ChecksumUnverifiable {
        lbas: Vec<u64>,
    },
    Invalid(BootError),
    /// El sector de arranque no es fiable: no se interpreta.
    Unreadable {
        lbas: Vec<u64>,
    },
    OutsideSource,
}

impl RegionProbe {
    pub fn code(&self) -> &'static str {
        match self {
            RegionProbe::Valid => "valid",
            RegionProbe::ChecksumMismatch { .. } => "checksum_mismatch",
            RegionProbe::ChecksumUnverifiable { .. } => "checksum_unverifiable",
            RegionProbe::Invalid(_) => "invalid",
            RegionProbe::Unreadable { .. } => "unreadable",
            RegionProbe::OutsideSource => "outside_source",
        }
    }

    /// El sector de arranque es válido aunque la suma falle.
    pub fn has_valid_boot(&self) -> bool {
        matches!(
            self,
            RegionProbe::Valid
                | RegionProbe::ChecksumMismatch { .. }
                | RegionProbe::ChecksumUnverifiable { .. }
        )
    }
}

impl fmt::Display for RegionProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegionProbe::Valid => write!(f, "válida"),
            RegionProbe::ChecksumMismatch { computed, stored } => write!(
                f,
                "suma incorrecta (calculada {computed:#010X}, guardada {stored:#010X})"
            ),
            RegionProbe::ChecksumUnverifiable { lbas } => {
                write!(f, "suma no comprobable (LBA no fiables {lbas:?})")
            }
            RegionProbe::Invalid(e) => write!(f, "{e}"),
            RegionProbe::Unreadable { lbas } => write!(f, "ilegible (LBA {lbas:?})"),
            RegionProbe::OutsideSource => write!(f, "fuera del origen"),
        }
    }
}

/// Región de arranque usada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootSource {
    Main,
    Backup,
}

impl BootSource {
    pub fn code(self) -> &'static str {
        match self {
            BootSource::Main => "main",
            BootSource::Backup => "backup",
        }
    }
}

/// Anomalía del volumen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExfatAnomaly {
    /// La región principal no es válida: se usa la copia.
    MainRegionUnusable(RegionProbe),
    /// La copia no es válida (con la principal en uso).
    BackupRegionUnusable(RegionProbe),
    /// La copia es válida pero describe otro volumen (otra suma).
    BackupRegionDiffers,
    /// Modo tolerante: se usa una región con la suma incorrecta o no comprobable.
    ChecksumIgnored {
        source: BootSource,
        probe: RegionProbe,
    },
    /// Sectores de arranque extendidos sin la firma `AA550000h`.
    ExtendedSignature {
        source: BootSource,
        sectors: Vec<u8>,
    },
    BootNote(BootNote),
    /// Bytes por sector del arranque distintos del sector del origen.
    SectorSizeMismatch {
        boot: u32,
        device: u32,
    },
    /// El volumen declara más bytes de los que tiene el origen.
    VolumeTruncated {
        volume_bytes: u64,
        source_bytes: u64,
    },
    /// La cadena del directorio raíz está rota (lo que queda se lee).
    RootChain(ChainIssue),
    /// Parte del directorio raíz no se pudo interpretar.
    RootDamaged {
        detail: String,
    },
    /// Sin entrada de bitmap de asignación en la raíz.
    BitmapMissing,
    /// Entrada de bitmap no utilizable.
    BitmapInvalid {
        reason: String,
    },
    /// Más de una entrada para el primer bitmap, o entrada del segundo bitmap sin TexFAT.
    BitmapExtra {
        offset: u64,
    },
    /// Sin tabla de mayúsculas.
    UpcaseMissing,
    /// Tabla de mayúsculas no utilizable (ilegible, tamaño, suma o contenido).
    UpcaseInvalid {
        reason: String,
    },
    /// Más de una tabla de mayúsculas.
    UpcaseExtra {
        offset: u64,
    },
    /// Etiqueta con más de 11 caracteres o varias etiquetas.
    LabelInvalid {
        reason: String,
    },
    /// GUID con la suma del conjunto incorrecta.
    GuidChecksum {
        offset: u64,
    },
    /// Entrada primaria crítica desconocida en la raíz.
    UnknownCritical {
        offset: u64,
        entry_type: u8,
    },
}

impl ExfatAnomaly {
    pub fn code(&self) -> &'static str {
        match self {
            ExfatAnomaly::MainRegionUnusable(_) => "main_boot_region_unusable",
            ExfatAnomaly::BackupRegionUnusable(_) => "backup_boot_region_unusable",
            ExfatAnomaly::BackupRegionDiffers => "backup_boot_region_differs",
            ExfatAnomaly::ChecksumIgnored { .. } => "boot_checksum_ignored",
            ExfatAnomaly::ExtendedSignature { .. } => "extended_boot_signature",
            ExfatAnomaly::BootNote(n) => n.code(),
            ExfatAnomaly::SectorSizeMismatch { .. } => "sector_size_mismatch",
            ExfatAnomaly::VolumeTruncated { .. } => "volume_truncated",
            ExfatAnomaly::RootChain(_) => "root_chain",
            ExfatAnomaly::RootDamaged { .. } => "root_damaged",
            ExfatAnomaly::BitmapMissing => "bitmap_missing",
            ExfatAnomaly::BitmapInvalid { .. } => "bitmap_invalid",
            ExfatAnomaly::BitmapExtra { .. } => "bitmap_extra",
            ExfatAnomaly::UpcaseMissing => "upcase_missing",
            ExfatAnomaly::UpcaseInvalid { .. } => "upcase_invalid",
            ExfatAnomaly::UpcaseExtra { .. } => "upcase_extra",
            ExfatAnomaly::LabelInvalid { .. } => "label_invalid",
            ExfatAnomaly::GuidChecksum { .. } => "guid_checksum",
            ExfatAnomaly::UnknownCritical { .. } => "unknown_critical_entry",
        }
    }

    /// Gravedad (escala de ADR-022).
    pub fn severity(&self) -> Severity {
        match self {
            ExfatAnomaly::MainRegionUnusable(_)
            | ExfatAnomaly::BackupRegionUnusable(_)
            | ExfatAnomaly::BackupRegionDiffers => Severity::Compensated,
            ExfatAnomaly::ChecksumIgnored { .. }
            | ExfatAnomaly::VolumeTruncated { .. }
            | ExfatAnomaly::RootChain(_)
            | ExfatAnomaly::RootDamaged { .. }
            | ExfatAnomaly::BitmapMissing
            | ExfatAnomaly::BitmapInvalid { .. }
            | ExfatAnomaly::BitmapExtra { .. }
            | ExfatAnomaly::UpcaseMissing
            | ExfatAnomaly::UpcaseInvalid { .. }
            | ExfatAnomaly::UpcaseExtra { .. }
            | ExfatAnomaly::UnknownCritical { .. } => Severity::Suspicious,
            ExfatAnomaly::ExtendedSignature { .. }
            | ExfatAnomaly::BootNote(_)
            | ExfatAnomaly::SectorSizeMismatch { .. }
            | ExfatAnomaly::LabelInvalid { .. }
            | ExfatAnomaly::GuidChecksum { .. } => Severity::Notice,
        }
    }
}

impl fmt::Display for ExfatAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExfatAnomaly::MainRegionUnusable(p) => write!(
                f,
                "la región de arranque principal no es utilizable ({p}): se usa la copia"
            ),
            ExfatAnomaly::BackupRegionUnusable(p) => {
                write!(f, "la copia de la región de arranque no es utilizable ({p})")
            }
            ExfatAnomaly::BackupRegionDiffers => write!(
                f,
                "la copia de la región de arranque es válida pero no coincide con la principal"
            ),
            ExfatAnomaly::ChecksumIgnored { source, probe } => write!(
                f,
                "modo tolerante: se usa la región de arranque {} con {probe}",
                match source {
                    BootSource::Main => "principal",
                    BootSource::Backup => "de copia",
                }
            ),
            ExfatAnomaly::ExtendedSignature { source, sectors } => write!(
                f,
                "sectores de arranque extendidos {sectors:?} de la región {} sin la firma AA550000h",
                source.code()
            ),
            ExfatAnomaly::BootNote(n) => n.fmt(f),
            ExfatAnomaly::SectorSizeMismatch { boot, device } => write!(
                f,
                "el arranque declara sectores de {boot} B y el origen tiene {device} B"
            ),
            ExfatAnomaly::VolumeTruncated {
                volume_bytes,
                source_bytes,
            } => write!(
                f,
                "el volumen declara {volume_bytes} bytes y el origen tiene {source_bytes}: lo que falta no se lee"
            ),
            ExfatAnomaly::RootChain(c) => write!(f, "directorio raíz: {c}"),
            ExfatAnomaly::RootDamaged { detail } => write!(f, "directorio raíz dañado: {detail}"),
            ExfatAnomaly::BitmapMissing => write!(
                f,
                "sin bitmap de asignación: la asignación de los clústeres es desconocida"
            ),
            ExfatAnomaly::BitmapInvalid { reason } => write!(
                f,
                "bitmap de asignación no utilizable ({reason}): la asignación es desconocida"
            ),
            ExfatAnomaly::BitmapExtra { offset } => write!(
                f,
                "entrada de bitmap de asignación de más en el byte {offset} de la raíz (se ignora)"
            ),
            ExfatAnomaly::UpcaseMissing => write!(
                f,
                "sin tabla de mayúsculas: los nombres se comparan con el plegado de reserva"
            ),
            ExfatAnomaly::UpcaseInvalid { reason } => write!(
                f,
                "tabla de mayúsculas no utilizable ({reason}): se usa el plegado de reserva"
            ),
            ExfatAnomaly::UpcaseExtra { offset } => write!(
                f,
                "tabla de mayúsculas de más en el byte {offset} de la raíz (se ignora)"
            ),
            ExfatAnomaly::LabelInvalid { reason } => write!(f, "etiqueta no válida: {reason}"),
            ExfatAnomaly::GuidChecksum { offset } => write!(
                f,
                "la entrada de GUID del byte {offset} de la raíz tiene la suma incorrecta (se ignora)"
            ),
            ExfatAnomaly::UnknownCritical { offset, entry_type } => write!(
                f,
                "entrada primaria crítica desconocida {entry_type:#04X} en el byte {offset} de la raíz"
            ),
        }
    }
}

/// Entrada del bitmap de asignación usada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmapInfo {
    pub first_cluster: u32,
    pub data_length: u64,
}

/// Tabla de mayúsculas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpcaseInfo {
    pub first_cluster: u32,
    pub data_length: u64,
    pub stored_checksum: u32,
    /// Suma calculada (si la tabla se pudo leer entera).
    pub computed_checksum: Option<u32>,
}

/// Lo que se sabe del volumen al abrirlo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub mode: OpenMode,
    pub boot: BootSector,
    pub boot_source: BootSource,
    pub main_region: RegionProbe,
    pub backup_region: RegionProbe,
    /// Suma de la región usada (calculada).
    pub boot_checksum: Option<u32>,
    pub device_sector_size: u32,
    pub source_bytes: u64,
    pub root_layout: Layout,
    pub bitmap: Option<BitmapInfo>,
    pub upcase: Option<UpcaseInfo>,
    /// `true` si la tabla de mayúsculas usada es la del volumen.
    pub upcase_from_volume: bool,
    pub label: Option<String>,
    pub guid: Option<[u8; 16]>,
    pub anomalies: Vec<ExfatAnomaly>,
}

impl VolumeInfo {
    /// Confianza del volumen: la peor gravedad de sus anomalías.
    pub fn confidence(&self) -> Confidence {
        let mut fixes = Vec::new();
        let mut suspicious = Vec::new();
        let mut invalid = Vec::new();
        for a in &self.anomalies {
            match a.severity() {
                Severity::Notice => {}
                Severity::Compensated => fixes.push(a.to_string()),
                Severity::Suspicious => suspicious.push(a.to_string()),
                Severity::Invalid => invalid.push(a.to_string()),
            }
        }
        if !invalid.is_empty() {
            Confidence::Invalid(invalid.join("; "))
        } else if !suspicious.is_empty() {
            Confidence::Suspicious(suspicious)
        } else if !fixes.is_empty() {
            Confidence::ValidWithFixes(fixes)
        } else {
            Confidence::Valid
        }
    }

    /// GUID en la forma textual habitual (campos little-endian de 4, 2 y 2 bytes).
    pub fn guid_string(&self) -> Option<String> {
        let g = self.guid?;
        Some(format!(
            "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            le32(&g, 0),
            le16(&g, 4),
            le16(&g, 6),
            g[8],
            g[9],
            g[10],
            g[11],
            g[12],
            g[13],
            g[14],
            g[15]
        ))
    }
}

/// Volumen exFAT abierto (solo lectura).
pub struct ExfatVolume {
    pub(crate) dev: Arc<dyn BlockDevice>,
    pub(crate) info: VolumeInfo,
    pub(crate) retries: u32,
    pub(crate) fat: Fat,
    pub(crate) bitmap: Bitmap,
    pub(crate) upcase: Upcase,
}

impl fmt::Debug for ExfatVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExfatVolume")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

/// Examen de una región: resultado y, si el arranque es válido, el arranque y la suma calculada.
type Probe = (RegionProbe, Option<(BootSector, Option<u32>)>);

/// Examina la región de arranque que empieza en `base`. `expect_shift`: el desplazamiento de
/// sector que debe declarar (la copia de un volumen cuyo principal es válido).
fn probe_region(
    dev: &dyn BlockDevice,
    base: u64,
    expect_shift: Option<u8>,
    retries: u32,
) -> Result<Probe, ExfatError> {
    let src = source_bytes(dev);
    if base.checked_add(512).is_none_or(|e| e > src) {
        return Ok((RegionProbe::OutsideSource, None));
    }
    let s = read_span(dev, base, 512, retries)?;
    if !s.untrusted.is_empty() {
        let lbas = s.untrusted.iter().map(|&(l, _, _)| l).collect();
        return Ok((RegionProbe::Unreadable { lbas }, None));
    }
    let boot = match parse_boot(&s.data) {
        Ok(b) => b,
        Err(e) => return Ok((RegionProbe::Invalid(e), None)),
    };
    if expect_shift.is_some_and(|x| x != boot.bytes_per_sector_shift) {
        return Ok((
            RegionProbe::Invalid(BootError::BytesPerSectorShift(boot.bytes_per_sector_shift)),
            None,
        ));
    }
    let ss = boot.sector_size() as usize;
    let len = REGION_SECTORS as usize * ss;
    let avail = src.saturating_sub(base).min(len as u64) as usize;
    let r = read_span(dev, base, avail, retries)?;
    let missing_from = base + avail as u64;
    if avail < len || !r.untrusted.is_empty() {
        let mut lbas: Vec<u64> = r.untrusted.iter().map(|&(l, _, _)| l).collect();
        if avail < len {
            lbas.push(missing_from / u64::from(dev.sector_size()));
        }
        return Ok((
            RegionProbe::ChecksumUnverifiable { lbas },
            Some((boot, None)),
        ));
    }
    Ok(match check_region_checksum(&r.data, ss) {
        ChecksumCheck::Ok(c) => (RegionProbe::Valid, Some((boot, Some(c)))),
        ChecksumCheck::Mismatch { computed, stored } => (
            RegionProbe::ChecksumMismatch { computed, stored },
            Some((boot, Some(computed))),
        ),
    })
}

/// Sectores extendidos sin firma de la región en `base` (ya validada).
fn extended_signatures(
    dev: &dyn BlockDevice,
    base: u64,
    ss: usize,
    retries: u32,
) -> Result<Vec<u8>, ExfatError> {
    let r = read_span(dev, base, 9 * ss, retries)?;
    if !r.untrusted.is_empty() {
        return Ok(Vec::new());
    }
    let mut padded = r.data;
    padded.resize(12 * ss, 0);
    Ok(bad_extended_signatures(&padded, ss))
}

impl ExfatVolume {
    /// Abre el volumen que empieza en el byte 0 de `dev`.
    pub fn open(dev: Arc<dyn BlockDevice>, opts: OpenOptions) -> Result<Self, ExfatError> {
        let retries = opts.retries;
        let d = &*dev;
        let (main, main_boot) = probe_region(d, 0, None, retries)?;
        // Copia: en el sector 12 del tamaño que declara la principal; si la principal no dice nada,
        // se prueban los cuatro tamaños de sector posibles.
        let (backup, backup_boot) = match &main_boot {
            Some((b, _)) => probe_region(
                d,
                12u64 << b.bytes_per_sector_shift,
                Some(b.bytes_per_sector_shift),
                retries,
            )?,
            None => {
                let mut first = None;
                let mut found = None;
                for shift in 9u8..=12 {
                    let p = probe_region(d, 12u64 << shift, Some(shift), retries)?;
                    if p.1.is_some() {
                        found = Some(p);
                        break;
                    }
                    if first.is_none() || shift == 9 {
                        first = Some(p);
                    }
                }
                found
                    .or(first)
                    .unwrap_or((RegionProbe::OutsideSource, None))
            }
        };
        let mut anomalies = Vec::new();
        let tolerant = opts.mode == OpenMode::Tolerant;
        let (boot, source, checksum) = match (&main, &backup) {
            (RegionProbe::Valid, _) => {
                let (b, c) = main_boot.clone().expect("principal válida");
                match &backup {
                    RegionProbe::Valid => {
                        let bc = backup_boot.as_ref().and_then(|(_, c)| *c);
                        if bc != c {
                            anomalies.push(ExfatAnomaly::BackupRegionDiffers);
                        }
                    }
                    other => anomalies.push(ExfatAnomaly::BackupRegionUnusable(other.clone())),
                }
                (b, BootSource::Main, c)
            }
            (_, RegionProbe::Valid) => {
                anomalies.push(ExfatAnomaly::MainRegionUnusable(main.clone()));
                let (b, c) = backup_boot.clone().expect("copia válida");
                (b, BootSource::Backup, c)
            }
            _ if tolerant && main.has_valid_boot() => {
                anomalies.push(ExfatAnomaly::ChecksumIgnored {
                    source: BootSource::Main,
                    probe: main.clone(),
                });
                if !backup.has_valid_boot() {
                    anomalies.push(ExfatAnomaly::BackupRegionUnusable(backup.clone()));
                }
                let (b, c) = main_boot.clone().expect("arranque principal válido");
                (b, BootSource::Main, c)
            }
            _ if tolerant && backup.has_valid_boot() => {
                anomalies.push(ExfatAnomaly::MainRegionUnusable(main.clone()));
                anomalies.push(ExfatAnomaly::ChecksumIgnored {
                    source: BootSource::Backup,
                    probe: backup.clone(),
                });
                let (b, c) = backup_boot.clone().expect("arranque de copia válido");
                (b, BootSource::Backup, c)
            }
            _ => {
                return Err(ExfatError::NotExfat {
                    tolerant_possible: !tolerant
                        && (main.has_valid_boot() || backup.has_valid_boot()),
                    main,
                    backup,
                })
            }
        };
        if boot.number_of_fats != 1 {
            return Err(ExfatError::TexFatUnsupported {
                number_of_fats: boot.number_of_fats,
                active_fat: boot.active_fat(),
            });
        }
        let region_base = match source {
            BootSource::Main => 0,
            BootSource::Backup => 12u64 << boot.bytes_per_sector_shift,
        };
        let ext = extended_signatures(d, region_base, boot.sector_size() as usize, retries)?;
        if !ext.is_empty() {
            anomalies.push(ExfatAnomaly::ExtendedSignature {
                source,
                sectors: ext,
            });
        }
        anomalies.extend(boot.notes.iter().map(|&n| ExfatAnomaly::BootNote(n)));
        if boot.sector_size() != dev.sector_size() {
            anomalies.push(ExfatAnomaly::SectorSizeMismatch {
                boot: boot.sector_size(),
                device: dev.sector_size(),
            });
        }
        let src = source_bytes(d);
        if boot.volume_bytes() > src {
            anomalies.push(ExfatAnomaly::VolumeTruncated {
                volume_bytes: boot.volume_bytes(),
                source_bytes: src,
            });
        }
        let fat_table = PagedTable::contiguous(
            Arc::clone(&dev),
            boot.fat_byte_offset(0),
            (u64::from(boot.cluster_count) + 2) * 4,
            retries,
        );
        let fat = Fat::new(fat_table, boot.cluster_count);
        let max_root = (MAX_DIRECTORY_BYTES / boot.cluster_size()).max(1);
        let root_layout = resolve(&boot, &fat, boot.root_cluster, None, max_root, false, false)?;
        if let Some(issue) = root_layout.issue {
            anomalies.push(ExfatAnomaly::RootChain(issue));
        }
        let info = VolumeInfo {
            mode: opts.mode,
            boot_source: source,
            main_region: main,
            backup_region: backup,
            boot_checksum: checksum,
            device_sector_size: dev.sector_size(),
            source_bytes: src,
            root_layout,
            bitmap: None,
            upcase: None,
            upcase_from_volume: false,
            label: None,
            guid: None,
            anomalies,
            boot,
        };
        let cluster_count = info.boot.cluster_count;
        let mut vol = ExfatVolume {
            dev,
            info,
            retries,
            fat,
            bitmap: Bitmap::new(None, cluster_count),
            upcase: Upcase::fallback(),
        };
        vol.load_root_metadata()?;
        let strict = opts.mode == OpenMode::Strict;
        if strict {
            if let Some(a) = vol.info.anomalies.iter().find(|a| {
                matches!(
                    a,
                    ExfatAnomaly::BitmapMissing
                        | ExfatAnomaly::BitmapInvalid { .. }
                        | ExfatAnomaly::UpcaseMissing
                        | ExfatAnomaly::UpcaseInvalid { .. }
                )
            }) {
                return Err(ExfatError::CriticalStructure(a.clone()));
            }
        }
        Ok(vol)
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    pub fn boot(&self) -> &BootSector {
        &self.info.boot
    }

    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }

    pub(crate) fn upcase(&self) -> &Upcase {
        &self.upcase
    }

    /// Estado de asignación del clúster `c` según el bitmap.
    pub fn allocation(&self, c: u32) -> Result<crate::Alloc, ExfatError> {
        Ok(self.bitmap.state(c)?)
    }

    /// `true` si el volumen tiene un bitmap utilizable.
    pub fn has_bitmap(&self) -> bool {
        self.bitmap.is_known()
    }

    /// Tramos del origen (byte, longitud) de los primeros `len` bytes de una disposición.
    fn segments(&self, layout: &Layout, len: u64) -> Vec<Segment> {
        let cs = self.info.boot.cluster_size();
        let mut out = Vec::new();
        for e in &layout.extents {
            let at = e.vcn * cs;
            if at >= len {
                break;
            }
            let seg_len = (e.count * cs).min(len - at);
            out.push(Segment {
                at,
                abs: self.info.boot.cluster_byte_offset(e.cluster),
                len: seg_len,
            });
        }
        out
    }

    /// Lee las entradas críticas de la raíz: bitmap, mayúsculas, etiqueta y GUID.
    fn load_root_metadata(&mut self) -> Result<(), ExfatError> {
        let boot = self.info.boot.clone();
        let root = self.info.root_layout.clone();
        let len = root.mapped_clusters() * boot.cluster_size();
        let items = dir::scan_layout(self, &root, len, false)?;
        let mut anomalies = Vec::new();
        let mut bitmap: Option<(u64, [u8; 32])> = None;
        let mut upcase: Option<(u64, [u8; 32])> = None;
        let mut label: Option<String> = None;
        let mut guid = None;
        let mut damaged = 0usize;
        for item in &items {
            match item {
                RawItem::Primary { offset, entry } => match entry[0] {
                    0x81 => {
                        if entry[1] & 1 != 0 || bitmap.is_some() {
                            anomalies.push(ExfatAnomaly::BitmapExtra { offset: *offset });
                        } else {
                            bitmap = Some((*offset, *entry));
                        }
                    }
                    0x82 => {
                        if upcase.is_some() {
                            anomalies.push(ExfatAnomaly::UpcaseExtra { offset: *offset });
                        } else {
                            upcase = Some((*offset, *entry));
                        }
                    }
                    0x83 => {
                        let n = usize::from(entry[1]);
                        if label.is_some() {
                            anomalies.push(ExfatAnomaly::LabelInvalid {
                                reason: format!("etiqueta repetida en el byte {offset}"),
                            });
                        } else if n > 11 {
                            anomalies.push(ExfatAnomaly::LabelInvalid {
                                reason: format!("{n} caracteres (máximo 11)"),
                            });
                        } else {
                            let units: Vec<u16> = (0..n).map(|i| le16(entry, 2 + 2 * i)).collect();
                            label = Some(String::from_utf16_lossy(&units));
                        }
                    }
                    0xA0 => {
                        if dir::set_checksum(&[*entry]) != le16(entry, 2) {
                            anomalies.push(ExfatAnomaly::GuidChecksum { offset: *offset });
                        } else if guid.is_none() {
                            let mut g = [0u8; 16];
                            g.copy_from_slice(&entry[6..22]);
                            guid = Some(g);
                        }
                    }
                    t if t & 0x20 == 0 && t != 0x85 => {
                        anomalies.push(ExfatAnomaly::UnknownCritical {
                            offset: *offset,
                            entry_type: t,
                        });
                    }
                    _ => {}
                },
                RawItem::Untrusted { .. } | RawItem::Broken { .. } => damaged += 1,
                _ => {}
            }
        }
        if damaged > 0 {
            anomalies.push(ExfatAnomaly::RootDamaged {
                detail: format!("{damaged} zonas de entradas ilegibles o mal formadas"),
            });
        }
        // Bitmap de asignación (§7.1).
        match bitmap {
            None => anomalies.push(ExfatAnomaly::BitmapMissing),
            Some((_, e)) => {
                let first = le32(&e, 20);
                let data_length = le64(&e, 24);
                let needed = u64::from(boot.cluster_count).div_ceil(8);
                let reason = if !boot.is_valid_cluster(first) {
                    Some(format!("primer clúster {first} fuera del montículo"))
                } else if data_length < needed {
                    Some(format!(
                        "{data_length} bytes para {} clústeres (hacen falta {needed})",
                        boot.cluster_count
                    ))
                } else {
                    None
                };
                match reason {
                    Some(reason) => anomalies.push(ExfatAnomaly::BitmapInvalid { reason }),
                    None => {
                        let clusters = needed.div_ceil(boot.cluster_size());
                        let l = resolve(
                            &boot,
                            &self.fat,
                            first,
                            Some(clusters),
                            clusters,
                            false,
                            false,
                        )?;
                        if let Some(issue) = l.issue {
                            // Lo que la cadena no cubre queda como asignación desconocida.
                            anomalies.push(ExfatAnomaly::BitmapInvalid {
                                reason: format!("cadena incompleta: {issue}"),
                            });
                        }
                        let segs = self.segments(&l, needed);
                        if !segs.is_empty() {
                            self.bitmap = Bitmap::new(
                                Some(PagedTable::new(
                                    Arc::clone(&self.dev),
                                    segs,
                                    needed,
                                    self.retries,
                                )),
                                boot.cluster_count,
                            );
                            self.info.bitmap = Some(BitmapInfo {
                                first_cluster: first,
                                data_length,
                            });
                        }
                    }
                }
            }
        }
        // Tabla de mayúsculas (§7.2).
        match upcase {
            None => anomalies.push(ExfatAnomaly::UpcaseMissing),
            Some((_, e)) => {
                let stored = le32(&e, 4);
                let first = le32(&e, 20);
                let data_length = le64(&e, 24);
                let mut info = UpcaseInfo {
                    first_cluster: first,
                    data_length,
                    stored_checksum: stored,
                    computed_checksum: None,
                };
                let result = self.load_upcase(first, data_length, stored, &mut info);
                self.info.upcase = Some(info);
                match result {
                    Ok(t) => {
                        self.upcase = t;
                        self.info.upcase_from_volume = true;
                    }
                    Err(reason) => anomalies.push(ExfatAnomaly::UpcaseInvalid { reason }),
                }
            }
        }
        self.info.label = label;
        self.info.guid = guid;
        self.info.anomalies.extend(anomalies);
        Ok(())
    }

    fn load_upcase(
        &self,
        first: u32,
        data_length: u64,
        stored: u32,
        info: &mut UpcaseInfo,
    ) -> Result<Upcase, String> {
        let boot = &self.info.boot;
        if !boot.is_valid_cluster(first) {
            return Err(format!("primer clúster {first} fuera del montículo"));
        }
        if data_length == 0 || data_length > MAX_TABLE_BYTES {
            return Err(format!(
                "tamaño {data_length} fuera de 1..={MAX_TABLE_BYTES}"
            ));
        }
        let clusters = data_length.div_ceil(boot.cluster_size());
        let l = resolve(
            boot,
            &self.fat,
            first,
            Some(clusters),
            clusters,
            false,
            false,
        )
        .map_err(|e| e.to_string())?;
        if let Some(issue) = l.issue {
            return Err(format!("cadena incompleta: {issue}"));
        }
        let mut bytes = Vec::with_capacity(data_length as usize);
        for seg in self.segments(&l, data_length) {
            let s = read_span(&*self.dev, seg.abs, seg.len as usize, self.retries)
                .map_err(|e| e.to_string())?;
            if !s.untrusted.is_empty() {
                return Err(format!(
                    "sectores ilegibles {:?}",
                    s.untrusted.iter().map(|u| u.0).collect::<Vec<_>>()
                ));
            }
            bytes.extend_from_slice(&s.data);
        }
        let computed = table_checksum(&bytes);
        info.computed_checksum = Some(computed);
        if computed != stored {
            return Err(format!(
                "suma {computed:#010X} distinta de la guardada {stored:#010X}"
            ));
        }
        Upcase::from_table(&bytes)
    }
}
