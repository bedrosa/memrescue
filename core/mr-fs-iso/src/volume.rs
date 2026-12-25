//! Apertura de un volumen ISO9660 y acceso a directorios y ficheros.
//!
//! 1. **Sesiones** ([`detect_sessions`]): la secuencia de descriptores del sector 16 y, encadenadas
//!    por el tamaño de volumen de cada una, las de las sesiones siguientes (también el esquema de
//!    libisoburn en ficheros: copia de la última sesión al principio y primera sesión en el bloque
//!    32). Se usa la del sector 16 salvo que se pida otra.
//! 2. **Descriptores** (`descriptor`, estricto por defecto): primario, suplementarios (Joliet si
//!    declara la secuencia de escape), registro de arranque El Torito, puente UDF (solo se
//!    informa) y terminador, como mucho 64.
//! 3. **Espacio de nombres** ([`Namespace`]): Rock Ridge sobre el primario si el `.` de la raíz
//!    empieza por `SP`; si no, Joliet; si no, ISO9660. Sin primario utilizable se usa Joliet
//!    (corrección informada).
//! 4. **Directorios** ([`IsoVolume::list_dir`]): sector a sector; un sector ilegible no se
//!    interpreta y el resto del directorio sí (los registros no cruzan sectores).
//! 5. **Ficheros** ([`IsoVolume::layout`], [`IsoVolume::read`], [`IsoVolume::copy`]):
//!    extensiones con estado por tramo.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;

use mr_common::Confidence;
use mr_io::{BlockDevice, IoError};
use mr_part::Severity;

use crate::descriptor::{
    acceptable, el_torito_catalog, is_udf_marker, parse_volume_descriptor, DescriptorType,
    ValidationMode, VdError, VdNote, VolumeDescriptor, FIRST_DESCRIPTOR, MAX_DESCRIPTORS,
    SECTOR_SIZE, STANDARD_ID,
};
use crate::dir::{flags, parse_record, RawRecord, RecordError};
use crate::eltorito::{parse_catalog, BootCatalog, CatalogIssue, MAX_CATALOG_BLOCKS};
use crate::file::{
    copy_layout, layout_of, read_layout, Chunk, CopyError, CopyPolicy, CopyReport, Extent,
    FileLayout, LayoutIssue,
};
use crate::names::{iso_name, joliet_name, text16, text8, ucs2_units};
use crate::pathtable::{parse_path_table, PathTableEntry, PathTableIssue, MAX_PATH_TABLE};
use crate::read::read_span;
use crate::susp::{parse_system_use, CeFetch, ContinuationSource, RockRidge, SuspIssue};
use crate::time::TimeField;
use crate::IsoError;

/// Reintentos por sector.
pub const DEFAULT_RETRIES: u32 = 1;
/// Tamaño máximo de un directorio que se lee.
pub const MAX_DIR_BYTES: u32 = 16 << 20;
/// Profundidad máxima del árbol (ECMA-119 limita a 8 niveles; Rock Ridge y otros escritores no).
pub const MAX_DEPTH: usize = 256;
/// Entradas máximas de un recorrido del árbol.
pub const MAX_TREE_ENTRIES: usize = 1 << 22;
/// Sesiones como mucho (límite de un CD).
pub const MAX_SESSIONS: usize = 99;
/// Registros de un fichero multiextensión como mucho.
pub const MAX_EXTENTS_PER_FILE: usize = 4096;
/// Elementos que se guardan de cada lista del contraste de la tabla de rutas.
pub const MAX_REPORTED: usize = 1000;
/// Bytes de áreas de continuación SUSP que se leen por directorio: muchos registros pueden
/// compartir un área. Un directorio de 16 MiB con nombres largos legítimos no llega.
pub const MAX_LISTING_CONTINUATION_BYTES: usize = 64 << 20;
/// Problemas que se guardan por directorio, sin contar los de sus sectores.
pub const MAX_LISTING_ISSUES: usize = 10_000;
/// Problemas que se guardan por recorrido; después solo los de sectores no leídos.
pub const MAX_WALK_ISSUES: usize = 200_000;
/// Bytes de rutas que se entregan en un recorrido (nombres largos a mucha profundidad).
pub const MAX_WALK_PATH_BYTES: usize = 512 << 20;
/// Bytes de directorios y de sus áreas de continuación que se leen en un recorrido (los
/// directorios de una imagen hostil se pueden solapar).
pub const MAX_WALK_DIR_BYTES: u64 = 2 << 30;
/// Sectores tras el terminador en los que se busca la secuencia de ECMA-167.
pub const MAX_UDF_SECTORS: u64 = 16;

/// Espacio de nombres del árbol que se presenta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Namespace {
    /// Rock Ridge si existe; si no, Joliet; si no, ISO9660.
    #[default]
    Auto,
    /// Árbol del primario con los identificadores ISO9660 (sin versión).
    Iso,
    /// Árbol del primario con los nombres y atributos de Rock Ridge.
    RockRidge,
    /// Árbol del suplementario Joliet (UCS-2).
    Joliet,
}

impl Namespace {
    pub fn code(self) -> &'static str {
        match self {
            Namespace::Auto => "auto",
            Namespace::Iso => "iso9660",
            Namespace::RockRidge => "rock_ridge",
            Namespace::Joliet => "joliet",
        }
    }
}

/// Opciones de apertura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    pub mode: ValidationMode,
    pub namespace: Namespace,
    /// Sesión (desde 1, en el orden de [`VolumeInfo::sessions`]); `None` = la del sector 16.
    pub session: Option<u32>,
    pub retries: u32,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            mode: ValidationMode::Strict,
            namespace: Namespace::Auto,
            session: None,
            retries: DEFAULT_RETRIES,
        }
    }
}

/// Estado de una posición de la secuencia de descriptores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotState {
    Primary,
    Supplementary {
        joliet_level: Option<u8>,
    },
    BootRecord {
        el_torito: bool,
    },
    Partition,
    Terminator,
    Reserved(u8),
    /// Primario o suplementario que no se puede usar en ningún modo.
    Invalid {
        kind: DescriptorType,
        error: VdError,
    },
    /// Primario o suplementario que el modo estricto rechaza.
    Rejected {
        kind: DescriptorType,
        note: VdNote,
    },
    Unreadable {
        lbas: Vec<u64>,
    },
    OutsideSource,
    /// Identificador de la secuencia de ECMA-167 (puente UDF).
    Udf(String),
    /// No es un descriptor: fin de la secuencia sin terminador.
    Foreign,
}

impl SlotState {
    pub fn code(&self) -> &'static str {
        match self {
            SlotState::Primary => "primary",
            SlotState::Supplementary {
                joliet_level: Some(_),
            } => "joliet",
            SlotState::Supplementary { .. } => "supplementary",
            SlotState::BootRecord { el_torito: true } => "el_torito",
            SlotState::BootRecord { .. } => "boot_record",
            SlotState::Partition => "partition",
            SlotState::Terminator => "terminator",
            SlotState::Reserved(_) => "reserved",
            SlotState::Invalid { .. } => "invalid",
            SlotState::Rejected { .. } => "rejected",
            SlotState::Unreadable { .. } => "unreadable",
            SlotState::OutsideSource => "outside_source",
            SlotState::Udf(_) => "udf",
            SlotState::Foreign => "foreign",
        }
    }
}

impl fmt::Display for SlotState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlotState::Supplementary {
                joliet_level: Some(l),
            } => write!(f, "suplementario Joliet nivel {l}"),
            SlotState::Supplementary { .. } => write!(f, "suplementario (no Joliet)"),
            SlotState::Invalid { kind, error } => write!(f, "{} no válido: {error}", kind.code()),
            SlotState::Rejected { kind, note } => {
                write!(f, "{} rechazado en modo estricto: {note}", kind.code())
            }
            SlotState::Unreadable { lbas } => write!(f, "ilegible (LBA {lbas:?})"),
            SlotState::Udf(id) => write!(f, "UDF ({id})"),
            s => write!(f, "{}", s.code()),
        }
    }
}

/// Posición de la secuencia de descriptores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptorSlot {
    /// Sector lógico de 2048 bytes.
    pub sector: u64,
    pub state: SlotState,
}

/// Sesión detectada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Número (desde 1, por posición).
    pub number: u32,
    /// Sector lógico (2048 bytes) donde empieza (sus descriptores están 16 sectores después).
    pub start: u64,
    pub volume_space_size: u32,
    pub block_size: u16,
    pub root_extent: u32,
    pub volume_id: String,
    pub created: TimeField,
    /// Es la que describe la secuencia del sector 16.
    pub at_sector_16: bool,
    /// Si `volume_space_size` es relativo a `start` (libisoburn) o absoluto; `None` = no hay
    /// indicios para decidirlo (se toma el límite más amplio, `start` más el tamaño).
    pub size_is_relative: Option<bool>,
}

/// Rock Ridge en el volumen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RockRidgeInfo {
    /// Bytes que se saltan al principio de cada área (`LEN_SKP`).
    pub skip: u8,
    /// Identificadores `ER`.
    pub extensions: Vec<String>,
}

/// Anomalía del volumen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsoAnomaly {
    DescriptorUnreadable {
        sector: u64,
        lbas: Vec<u64>,
    },
    PrimaryInvalid(VdError),
    PrimaryRejected(VdNote),
    PrimaryMissing,
    JolietInvalid(VdError),
    JolietRejected(VdNote),
    /// Desviación del descriptor en uso (aceptada en tolerante o informativa).
    DescriptorNote {
        kind: DescriptorType,
        note: VdNote,
    },
    NoTerminator,
    VolumeTruncated {
        volume_bytes: u64,
        source_bytes: u64,
    },
    /// El primario y el Joliet declaran tamaños de volumen distintos.
    VolumeSizeDiffers {
        primary: u32,
        joliet: u32,
    },
    /// Volumen de un conjunto de varios: lo que esté en otros volúmenes no se lee.
    VolumeSet {
        size: u16,
        sequence: u16,
    },
    UdfBridge,
    /// Entradas Rock Ridge sin `ER` que lo declare.
    RockRidgeUndeclared,
    BootCatalog(CatalogIssue),
    /// Hay una sesión posterior a la que se usa.
    NewerSession {
        newest: u32,
        in_use: u32,
    },
}

impl IsoAnomaly {
    pub fn code(&self) -> &'static str {
        match self {
            IsoAnomaly::DescriptorUnreadable { .. } => "descriptor_unreadable",
            IsoAnomaly::PrimaryInvalid(_) => "primary_invalid",
            IsoAnomaly::PrimaryRejected(_) => "primary_rejected",
            IsoAnomaly::PrimaryMissing => "primary_missing",
            IsoAnomaly::JolietInvalid(_) => "joliet_invalid",
            IsoAnomaly::JolietRejected(_) => "joliet_rejected",
            IsoAnomaly::DescriptorNote { note, .. } => note.code(),
            IsoAnomaly::NoTerminator => "no_terminator",
            IsoAnomaly::VolumeTruncated { .. } => "volume_truncated",
            IsoAnomaly::VolumeSizeDiffers { .. } => "volume_size_differs",
            IsoAnomaly::VolumeSet { .. } => "volume_set",
            IsoAnomaly::UdfBridge => "udf_bridge",
            IsoAnomaly::RockRidgeUndeclared => "rock_ridge_undeclared",
            IsoAnomaly::BootCatalog(c) => c.code(),
            IsoAnomaly::NewerSession { .. } => "newer_session",
        }
    }

    /// Gravedad (escala de ADR-022).
    pub fn severity(&self) -> Severity {
        match self {
            IsoAnomaly::DescriptorUnreadable { .. }
            | IsoAnomaly::PrimaryInvalid(_)
            | IsoAnomaly::PrimaryRejected(_) => Severity::Compensated,
            IsoAnomaly::PrimaryMissing
            | IsoAnomaly::NoTerminator
            | IsoAnomaly::VolumeTruncated { .. }
            | IsoAnomaly::VolumeSizeDiffers { .. } => Severity::Suspicious,
            IsoAnomaly::DescriptorNote { note, .. } if note.rejected_in_strict() => {
                Severity::Suspicious
            }
            _ => Severity::Notice,
        }
    }
}

impl fmt::Display for IsoAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IsoAnomaly::DescriptorUnreadable { sector, lbas } => {
                write!(f, "el descriptor del sector {sector} es ilegible (LBA {lbas:?})")
            }
            IsoAnomaly::PrimaryInvalid(e) => {
                write!(f, "el descriptor primario no es válido ({e}): se usa Joliet")
            }
            IsoAnomaly::PrimaryRejected(n) => write!(
                f,
                "el descriptor primario no cumple la norma ({n}): se usa Joliet (o --iso-tolerant)"
            ),
            IsoAnomaly::PrimaryMissing => write!(f, "no hay descriptor primario legible"),
            IsoAnomaly::JolietInvalid(e) => write!(f, "el descriptor Joliet no es válido ({e})"),
            IsoAnomaly::JolietRejected(n) => {
                write!(f, "el descriptor Joliet no cumple la norma ({n})")
            }
            IsoAnomaly::DescriptorNote { kind, note } => write!(f, "{}: {note}", kind.code()),
            IsoAnomaly::NoTerminator => {
                write!(f, "la secuencia de descriptores no tiene terminador")
            }
            IsoAnomaly::VolumeTruncated {
                volume_bytes,
                source_bytes,
            } => write!(
                f,
                "el volumen declara {volume_bytes} bytes y el origen tiene {source_bytes}: lo que falta no se lee"
            ),
            IsoAnomaly::VolumeSizeDiffers { primary, joliet } => write!(
                f,
                "el primario declara {primary} bloques y el Joliet {joliet}"
            ),
            IsoAnomaly::VolumeSet { size, sequence } => write!(
                f,
                "volumen {sequence} de un conjunto de {size}: los ficheros de otros volúmenes no se leen"
            ),
            IsoAnomaly::UdfBridge => {
                write!(f, "hay descriptores UDF (puente): UDF no se interpreta")
            }
            IsoAnomaly::RockRidgeUndeclared => {
                write!(f, "entradas Rock Ridge sin ER que las declare")
            }
            IsoAnomaly::BootCatalog(c) => write!(f, "El Torito: {c}"),
            IsoAnomaly::NewerSession { newest, in_use } => write!(
                f,
                "se usa la sesión {in_use} y hay una posterior ({newest}): --session {newest}"
            ),
        }
    }
}

/// Lo que se sabe del volumen al abrirlo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub descriptors: Vec<DescriptorSlot>,
    pub primary: Option<VolumeDescriptor>,
    pub joliet: Option<VolumeDescriptor>,
    pub rock_ridge: Option<RockRidgeInfo>,
    pub boot: Option<BootCatalog>,
    pub sessions: Vec<Session>,
    /// Sesión en uso (número) si se identificó.
    pub session_in_use: Option<u32>,
    /// Sector donde empieza la sesión en uso (0 = secuencia del sector 16).
    pub session_start: u64,
    /// Espacio de nombres en uso (nunca `Auto`).
    pub namespace: Namespace,
    pub anomalies: Vec<IsoAnomaly>,
    pub options: OpenOptions,
    pub source_bytes: u64,
    pub device_sector_size: u32,
}

impl VolumeInfo {
    /// Confianza del volumen según la anomalía más grave.
    pub fn confidence(&self) -> Confidence {
        let worst = self.anomalies.iter().map(IsoAnomaly::severity).max();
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

    /// Descriptor del árbol en uso.
    pub fn descriptor(&self) -> &VolumeDescriptor {
        match self.namespace {
            Namespace::Joliet => self.joliet.as_ref(),
            _ => self.primary.as_ref(),
        }
        .expect("el descriptor en uso existe")
    }
}

/// Directorio: bloque de su extensión y tamaño.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DirRef {
    pub extent: u32,
    pub size: u32,
    pub ext_attr_len: u8,
}

impl DirRef {
    fn of(r: &RawRecord) -> DirRef {
        DirRef {
            extent: r.extent,
            size: r.size,
            ext_attr_len: r.ext_attr_len,
        }
    }
}

/// Origen del nombre presentado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameSource {
    Iso,
    Joliet,
    RockRidge,
}

impl NameSource {
    pub fn code(self) -> &'static str {
        match self {
            NameSource::Iso => "iso9660",
            NameSource::Joliet => "joliet",
            NameSource::RockRidge => "rock_ridge",
        }
    }
}

/// Entrada de un directorio (un fichero multiextensión es una sola entrada).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    /// Nombre en UTF-16 (para escapar nombres no válidos al extraer).
    pub units: Vec<u16>,
    pub name_source: NameSource,
    /// Identificador del registro tal como está.
    pub ident: Vec<u8>,
    pub version: Option<u16>,
    pub flags: u8,
    pub extents: Vec<Extent>,
    pub size: u64,
    /// `false` si es multiextensión y falta algún registro.
    pub complete: bool,
    /// `false` si es el primer registro tras una zona perdida del directorio: puede ser la
    /// continuación de un fichero multiextensión cuyo principio se ha perdido.
    pub start_verified: bool,
    pub recorded: TimeField,
    pub rock: Option<RockRidge>,
    /// Byte del origen del (primer) registro.
    pub record_offset: u64,
    /// Directorio reubicado por Rock Ridge (`CL`): la extensión es la del directorio real, o
    /// ninguna si no es legible.
    pub relocated: bool,
}

impl DirEntry {
    pub fn is_dir(&self) -> bool {
        self.flags & flags::DIRECTORY != 0
    }

    /// Directorio que no se puede leer desde este origen: reubicación rota o grabado en otro
    /// volumen del conjunto.
    pub fn is_unavailable_dir(&self) -> bool {
        self.is_dir()
            && self
                .extents
                .first()
                .is_none_or(|x| x.other_volume.is_some())
    }

    /// Volumen del conjunto donde está (alguna de sus extensiones), si no es el abierto.
    pub fn other_volume(&self) -> Option<u16> {
        self.extents.iter().find_map(|x| x.other_volume)
    }

    pub fn is_hidden(&self) -> bool {
        self.flags & flags::HIDDEN != 0
    }

    pub fn is_associated(&self) -> bool {
        self.flags & flags::ASSOCIATED != 0
    }

    pub fn is_symlink(&self) -> bool {
        self.rock.as_ref().is_some_and(RockRidge::is_symlink)
    }

    /// Destino del enlace simbólico (Rock Ridge).
    pub fn symlink_target(&self) -> Option<String> {
        self.rock
            .as_ref()
            .and_then(|r| r.symlink.as_ref())
            .map(|s| String::from_utf8_lossy(s).into_owned())
    }

    /// Fecha de modificación: la de Rock Ridge si existe, si no la del registro.
    pub fn modified(&self) -> TimeField {
        self.rock
            .as_ref()
            .and_then(|r| r.modified)
            .unwrap_or(self.recorded)
    }

    /// Atributos para mostrar: `d` directorio, `l` enlace, `h` oculto, `a` asociado, `m`
    /// multiextensión.
    pub fn attr_string(&self) -> String {
        let f = |c: bool, ch: char| if c { ch } else { '-' };
        [
            f(self.is_dir(), 'd'),
            f(self.is_symlink(), 'l'),
            f(self.is_hidden(), 'h'),
            f(self.is_associated(), 'a'),
            f(self.extents.len() > 1, 'm'),
        ]
        .iter()
        .collect()
    }
}

/// Problema del listado de un directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingIssue {
    /// Sector del directorio ilegible: sus registros no se interpretan.
    SectorUnreadable {
        offset: u64,
        lbas: Vec<u64>,
    },
    /// El directorio sigue más allá del final del origen (desde este byte).
    SectorOutsideSource {
        offset: u64,
    },
    Record {
        offset: u64,
        error: RecordError,
    },
    /// El directorio supera el límite: el resto no se lee.
    TooLarge {
        size: u32,
    },
    /// Sin registro `.` al principio.
    NoDot,
    /// `.` apunta a otro bloque.
    DotMismatch {
        found: u32,
    },
    /// Multiextensión a la que le falta algún registro.
    MultiExtentBroken {
        name: String,
    },
    Susp {
        name: String,
        issue: SuspIssue,
    },
    EndianMismatch {
        name: String,
        fields: Vec<&'static str>,
    },
    /// Directorio reubicado (`CL`) cuyo destino no es un directorio legible.
    RelocationTarget {
        name: String,
        block: u32,
    },
    /// Identificador Joliet de longitud impar.
    JolietOddName {
        name: String,
    },
    /// Directorio grabado en otro volumen del conjunto: no se recorre.
    OtherVolume {
        name: String,
        volume: u16,
    },
    /// Primer fichero tras una zona perdida: puede faltar su principio.
    StartUnverified {
        name: String,
    },
    /// Los registros piden más de [`MAX_LISTING_CONTINUATION_BYTES`] de áreas de continuación:
    /// el resto del directorio no se lista.
    ContinuationLimit {
        entries: usize,
    },
    /// Más de [`MAX_LISTING_ISSUES`] (o [`MAX_WALK_ISSUES`]) problemas: el resto no se guarda.
    TooManyIssues,
}

impl ListingIssue {
    pub fn code(&self) -> &'static str {
        match self {
            ListingIssue::SectorUnreadable { .. } => "dir_sector_unreadable",
            ListingIssue::SectorOutsideSource { .. } => "dir_sector_outside_source",
            ListingIssue::Record { error, .. } => error.code(),
            ListingIssue::TooLarge { .. } => "directory_too_large",
            ListingIssue::NoDot => "no_dot_entry",
            ListingIssue::DotMismatch { .. } => "dot_mismatch",
            ListingIssue::MultiExtentBroken { .. } => "multi_extent_incomplete",
            ListingIssue::Susp { issue, .. } => issue.code(),
            ListingIssue::EndianMismatch { .. } => "record_both_endian_mismatch",
            ListingIssue::RelocationTarget { .. } => "rr_relocation_target",
            ListingIssue::JolietOddName { .. } => "joliet_odd_name",
            ListingIssue::OtherVolume { .. } => "other_volume",
            ListingIssue::StartUnverified { .. } => "start_unverified",
            ListingIssue::ContinuationLimit { .. } => "listing_continuations_limit",
            ListingIssue::TooManyIssues => "listing_issues_limit",
        }
    }

    /// `true` si hay bytes del directorio que no se pudieron leer.
    pub fn is_unreadable(&self) -> bool {
        matches!(
            self,
            ListingIssue::SectorUnreadable { .. } | ListingIssue::SectorOutsideSource { .. }
        )
    }
}

impl fmt::Display for ListingIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListingIssue::SectorUnreadable { offset, lbas } => write!(
                f,
                "sector del directorio ilegible (byte {offset}, LBA {lbas:?}): sus registros no se interpretan"
            ),
            ListingIssue::SectorOutsideSource { offset } => {
                write!(f, "el directorio sigue fuera del origen (desde el byte {offset})")
            }
            ListingIssue::Record { offset, error } => {
                write!(f, "registro del byte {offset}: {error}: el resto del sector no se lee")
            }
            ListingIssue::TooLarge { size } => write!(
                f,
                "el directorio declara {size} bytes: solo se leen {MAX_DIR_BYTES}"
            ),
            ListingIssue::NoDot => write!(f, "el directorio no empieza por «.»"),
            ListingIssue::DotMismatch { found } => {
                write!(f, "la entrada «.» apunta al bloque {found}")
            }
            ListingIssue::MultiExtentBroken { name } => {
                write!(f, "{name}: multiextensión con registros perdidos")
            }
            ListingIssue::Susp { name, issue } => write!(f, "{name}: {issue}"),
            ListingIssue::EndianMismatch { name, fields } => write!(
                f,
                "{name}: mitades de ambos órdenes distintas en {fields:?} (se usa la little endian)"
            ),
            ListingIssue::RelocationTarget { name, block } => write!(
                f,
                "{name}: el directorio reubicado (bloque {block}) no es legible"
            ),
            ListingIssue::JolietOddName { name } => {
                write!(f, "{name}: identificador Joliet de longitud impar")
            }
            ListingIssue::OtherVolume { name, volume } => write!(
                f,
                "{name}: directorio grabado en el volumen {volume} del conjunto: no se lee"
            ),
            ListingIssue::StartUnverified { name } => write!(
                f,
                "{name}: el registro anterior se ha perdido: puede faltar el principio"
            ),
            ListingIssue::ContinuationLimit { entries } => write!(
                f,
                "las áreas de continuación suman más de {MAX_LISTING_CONTINUATION_BYTES} bytes: \
                 solo se listan {entries} entradas"
            ),
            ListingIssue::TooManyIssues => {
                write!(f, "demasiados problemas: el resto no se detalla")
            }
        }
    }
}

/// Listado de un directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    pub dir: DirRef,
    pub entries: Vec<DirEntry>,
    pub issues: Vec<ListingIssue>,
    /// Entradas reubicadas (`RE`) ocultas en Rock Ridge.
    pub relocated_hidden: usize,
    /// Bytes de áreas de continuación SUSP que han pedido sus registros.
    pub continuation_bytes: usize,
}

impl DirListing {
    /// Sectores del directorio que no se pudieron leer.
    pub fn unreadable_sectors(&self) -> usize {
        self.issues.iter().filter(|i| i.is_unreadable()).count()
    }
}

/// Ruta resuelta: `entry` = `None` para la raíz.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub entry: Option<DirEntry>,
    pub parent: DirRef,
}

/// Elemento de un recorrido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkItem {
    pub path: String,
    pub entry: DirEntry,
    pub depth: usize,
    /// Índice (en el orden de visita) del elemento de su directorio; `None` = el de partida.
    pub parent_index: Option<usize>,
}

/// Problemas de un directorio recorrido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirProblem {
    pub path: String,
    pub issues: Vec<ListingIssue>,
}

/// Resumen de un recorrido.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkSummary {
    pub directories: u64,
    pub files: u64,
    pub problems: Vec<DirProblem>,
    /// Directorios a los que se vuelve a llegar (ciclos): no se siguen.
    pub cycles: u64,
    /// Directorios no seguidos por superar [`MAX_DEPTH`].
    pub depth_limited: u64,
    /// Se alcanzó [`MAX_TREE_ENTRIES`], [`MAX_WALK_PATH_BYTES`] o [`MAX_WALK_DIR_BYTES`].
    pub truncated: bool,
}

impl WalkSummary {
    pub fn unreadable_sectors(&self) -> usize {
        self.problems
            .iter()
            .flat_map(|p| &p.issues)
            .filter(|i| i.is_unreadable())
            .count()
    }
}

/// Progreso y cancelación de las operaciones largas.
pub trait IsoObserver {
    fn cancelled(&self) -> bool;
    fn progress(&self, done: u64, total: u64);
}

/// Sin progreso ni cancelación.
pub struct NoObserver;

impl IsoObserver for NoObserver {
    fn cancelled(&self) -> bool {
        false
    }
    fn progress(&self, _: u64, _: u64) {}
}

/// Tabla de rutas que se contrasta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableWhich {
    Primary,
    Joliet,
}

/// Lectura de una copia de la tabla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableRead {
    Read {
        entries: usize,
        issues: Vec<PathTableIssue>,
    },
    Unreadable {
        lbas: Vec<u64>,
    },
    OutsideSource,
    /// Ubicación 0 (copia opcional ausente o no declarada).
    Absent,
    TooLarge,
}

impl TableRead {
    pub fn code(&self) -> &'static str {
        match self {
            TableRead::Read { issues, .. } if issues.is_empty() => "ok",
            TableRead::Read { .. } => "issues",
            TableRead::Unreadable { .. } => "unreadable",
            TableRead::OutsideSource => "outside_source",
            TableRead::Absent => "absent",
            TableRead::TooLarge => "too_large",
        }
    }
}

/// Una copia (L o M) de la tabla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCopy {
    pub location: u32,
    pub state: TableRead,
}

/// Contraste de la tabla de rutas con el árbol de directorios.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathTableCheck {
    pub which: TableWhich,
    pub size: u32,
    pub l: TableCopy,
    pub m: TableCopy,
    /// `Some(true)` si las dos copias legibles dicen lo mismo.
    pub copies_equal: Option<bool>,
    /// Copia contrastada (`'L'` o `'M'`), si alguna se pudo leer.
    pub used: Option<char>,
    pub entries: usize,
    pub tree_directories: usize,
    /// Directorios de la tabla que el árbol no alcanza: ruta según la tabla y bloque.
    pub missing_in_tree: Vec<(String, u32)>,
    /// Directorios del árbol que la tabla no tiene.
    pub missing_in_table: Vec<(String, u32)>,
    /// Mismo bloque con otro nombre o padre.
    pub mismatched: Vec<(String, u32)>,
    /// El recorrido del árbol se detuvo en un límite, tiene sectores ilegibles o registros mal
    /// formados, o hay directorios en otro volumen del conjunto.
    pub tree_incomplete: bool,
}

impl PathTableCheck {
    /// `true` si la tabla y el árbol coinciden.
    pub fn consistent(&self) -> bool {
        self.used.is_some()
            && self.missing_in_tree.is_empty()
            && self.missing_in_table.is_empty()
            && self.mismatched.is_empty()
            && self.copies_equal != Some(false)
    }

    /// `true` si alguna copia tiene sectores ilegibles.
    pub fn unreadable(&self) -> bool {
        matches!(self.l.state, TableRead::Unreadable { .. })
            || matches!(self.m.state, TableRead::Unreadable { .. })
    }
}

/// Lectura de áreas de continuación SUSP del volumen.
struct CeReader<'a> {
    dev: &'a dyn BlockDevice,
    block_size: u32,
    retries: u32,
}

impl ContinuationSource for CeReader<'_> {
    fn fetch(&self, block: u32, offset: u32, len: u32) -> Result<CeFetch, IoError> {
        let at = u64::from(block) * u64::from(self.block_size) + u64::from(offset);
        let s = read_span(self.dev, at, len as usize, self.retries)?;
        if !s.untrusted.is_empty() {
            let mut l: Vec<u64> = s.untrusted.iter().map(|u| u.0).collect();
            l.dedup();
            return Ok(CeFetch::Unreadable(l));
        }
        if s.inside < len as usize {
            return Ok(CeFetch::OutsideSource);
        }
        Ok(CeFetch::Data(s.data))
    }
}

/// Lee un sector lógico de 2048 bytes: `Ok(Err(estado))` si no es fiable o está fuera.
fn read_sector(
    dev: &dyn BlockDevice,
    sector: u64,
    retries: u32,
) -> Result<Result<Vec<u8>, SlotState>, IsoError> {
    let Some(at) = sector.checked_mul(SECTOR_SIZE as u64) else {
        return Ok(Err(SlotState::OutsideSource));
    };
    let s = read_span(dev, at, SECTOR_SIZE, retries)?;
    if s.inside < SECTOR_SIZE {
        return Ok(Err(SlotState::OutsideSource));
    }
    if !s.untrusted.is_empty() {
        let mut lbas: Vec<u64> = s.untrusted.iter().map(|u| u.0).collect();
        lbas.dedup();
        return Ok(Err(SlotState::Unreadable { lbas }));
    }
    Ok(Ok(s.data))
}

/// Secuencia de descriptores de la sesión que empieza en `start`.
struct Sequence {
    slots: Vec<DescriptorSlot>,
    primary: Option<Result<VolumeDescriptor, SlotState>>,
    joliet: Option<Result<VolumeDescriptor, SlotState>>,
    catalog: Option<u32>,
    terminated: bool,
    udf: bool,
}

fn read_sequence(
    dev: &dyn BlockDevice,
    start: u64,
    mode: ValidationMode,
    retries: u32,
) -> Result<Sequence, IsoError> {
    let mut seq = Sequence {
        slots: Vec::new(),
        primary: None,
        joliet: None,
        catalog: None,
        terminated: false,
        udf: false,
    };
    for i in 0..MAX_DESCRIPTORS as u64 {
        let sector = start + FIRST_DESCRIPTOR + i;
        let b = match read_sector(dev, sector, retries)? {
            Ok(b) => b,
            Err(state) => {
                let stop = state == SlotState::OutsideSource;
                seq.slots.push(DescriptorSlot { sector, state });
                if stop {
                    break;
                }
                continue;
            }
        };
        if is_udf_marker(&b) {
            seq.udf |= is_nsr(&b);
            seq.slots.push(DescriptorSlot {
                sector,
                state: SlotState::Udf(String::from_utf8_lossy(&b[1..6]).into_owned()),
            });
            continue;
        }
        if &b[1..6] != STANDARD_ID {
            seq.slots.push(DescriptorSlot {
                sector,
                state: SlotState::Foreign,
            });
            break;
        }
        let kind = DescriptorType::from_byte(b[0]);
        let state = match kind {
            DescriptorType::Primary | DescriptorType::Supplementary => {
                let parsed = parse_volume_descriptor(sector, &b, mode);
                let st = match &parsed {
                    Err(error) => SlotState::Invalid {
                        kind,
                        error: *error,
                    },
                    Ok(vd) => match acceptable(vd, mode) {
                        Err(note) => SlotState::Rejected { kind, note },
                        Ok(()) if kind == DescriptorType::Primary => SlotState::Primary,
                        Ok(()) => SlotState::Supplementary {
                            joliet_level: vd.joliet_level,
                        },
                    },
                };
                let usable = matches!(st, SlotState::Primary | SlotState::Supplementary { .. });
                let value = match parsed {
                    Ok(vd) if usable => Ok(vd),
                    _ => Err(st.clone()),
                };
                if kind == DescriptorType::Primary {
                    if !matches!(seq.primary, Some(Ok(_))) {
                        seq.primary = Some(value);
                    }
                } else {
                    let joliet = match &value {
                        Ok(vd) => vd.is_joliet(),
                        // Uno que no se pudo usar cuenta como Joliet si declara la escape.
                        Err(_) => b[88..120].windows(3).any(|w| w[..2] == [0x25, 0x2F]),
                    };
                    if joliet && !matches!(seq.joliet, Some(Ok(_))) {
                        seq.joliet = Some(value);
                    }
                }
                st
            }
            DescriptorType::BootRecord => {
                let c = el_torito_catalog(&b);
                if seq.catalog.is_none() {
                    seq.catalog = c;
                }
                SlotState::BootRecord {
                    el_torito: c.is_some(),
                }
            }
            DescriptorType::Partition => SlotState::Partition,
            DescriptorType::Terminator => SlotState::Terminator,
            DescriptorType::Reserved(x) => SlotState::Reserved(x),
        };
        let end = state == SlotState::Terminator;
        seq.slots.push(DescriptorSlot { sector, state });
        if end {
            seq.terminated = true;
            find_udf(dev, sector + 1, retries, &mut seq)?;
            break;
        }
    }
    Ok(seq)
}

/// `true` si es el descriptor `NSR02` o `NSR03`, el que declara un sistema ECMA-167 (UDF).
fn is_nsr(b: &[u8]) -> bool {
    matches!(&b[1..6], b"NSR02" | b"NSR03")
}

/// Busca la secuencia de reconocimiento de ECMA-167 desde `first`: en un disco puente se graba
/// tras el terminador de ISO9660. Termina en `TEA01` o en el primer sector que no es de la
/// secuencia; uno ilegible ahí no es un descriptor ISO9660 y no se informa como tal.
fn find_udf(
    dev: &dyn BlockDevice,
    first: u64,
    retries: u32,
    seq: &mut Sequence,
) -> Result<(), IsoError> {
    for sector in first..first + MAX_UDF_SECTORS {
        let Ok(b) = read_sector(dev, sector, retries)? else {
            break;
        };
        if !is_udf_marker(&b) {
            break;
        }
        seq.udf |= is_nsr(&b);
        seq.slots.push(DescriptorSlot {
            sector,
            state: SlotState::Udf(String::from_utf8_lossy(&b[1..6]).into_owned()),
        });
        if &b[1..6] == b"TEA01" {
            break;
        }
    }
    Ok(())
}

/// Primario de la sesión que empieza en `start` (tolerante, sin los demás descriptores).
fn probe_session(
    dev: &dyn BlockDevice,
    start: u64,
    retries: u32,
) -> Result<Option<VolumeDescriptor>, IsoError> {
    for i in 0..8u64 {
        let sector = start + FIRST_DESCRIPTOR + i;
        let b = match read_sector(dev, sector, retries)? {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };
        if &b[1..6] != STANDARD_ID || b[0] == 255 {
            return Ok(None);
        }
        if b[0] == 1 {
            return Ok(parse_volume_descriptor(sector, &b, ValidationMode::Tolerant).ok());
        }
    }
    Ok(None)
}

fn sectors_of(blocks: u32, block_size: u16) -> u64 {
    (u64::from(blocks) * u64::from(block_size)).div_ceil(SECTOR_SIZE as u64)
}

/// Dos primarios describen la misma sesión si comparten la raíz (dirección absoluta) y el bloque.
fn same_session(a: &VolumeDescriptor, b: &VolumeDescriptor) -> bool {
    a.root.extent == b.root.extent && a.block_size == b.block_size && a.volume_id == b.volume_id
}

/// Inicios posibles de la sesión que sigue a una que termina en el sector `end`: ahí mismo,
/// alineado a 16 o 32 sectores, o tras los huecos entre sesiones de un CD.
fn next_starts(end: u64) -> [u64; 5] {
    [
        end,
        end.next_multiple_of(16),
        end.next_multiple_of(32),
        end + 6900,
        end + 11_400,
    ]
}

/// Decide si el tamaño de la sesión que empieza en `p` es relativo a su inicio; `next` es el
/// inicio de la sesión siguiente.
fn size_is_relative(p: u64, vd: &VolumeDescriptor, next: Option<u64>) -> Option<bool> {
    if p == 0 {
        return Some(false);
    }
    let size = sectors_of(vd.volume_space_size, vd.block_size);
    // Con un tamaño absoluto, la raíz y las tablas quedarían fuera del volumen.
    if size <= p + FIRST_DESCRIPTOR
        || [vd.root.extent, vd.l_path_table, vd.m_path_table]
            .iter()
            .any(|&b| b >= vd.volume_space_size)
    {
        return Some(true);
    }
    let q = next?;
    if q < p + size {
        return Some(false);
    }
    match (
        next_starts(p + size).contains(&q),
        next_starts(size).contains(&q),
    ) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

/// Detecta las sesiones: la del sector 16 y las encadenadas por el tamaño de volumen.
///
/// El tamaño de una sesión en `p > 0` puede ser absoluto o relativo a su inicio (libisoburn): se
/// prueban las dos lecturas. Las sesiones se numeran por la posición de su raíz, que siempre es
/// absoluta: así la copia de la última sesión que libisoburn deja en el sector 16 no pasa por la
/// más antigua aunque la original no se encuentre.
///
/// Una sesión en `p > 0` solo se acepta si su primario usa direcciones absolutas coherentes con
/// esa posición (raíz y final más allá de `p + 16`): así una imagen ISO guardada como fichero
/// dentro de otra no se toma por una sesión.
pub fn detect_sessions(dev: &dyn BlockDevice, retries: u32) -> Result<Vec<Session>, IsoError> {
    let source_sectors = dev.size() / SECTOR_SIZE as u64;
    let mut found: Vec<(u64, VolumeDescriptor)> = Vec::new();
    let mut queue: VecDeque<u64> = VecDeque::from([0u64, 32]);
    let mut tried = HashSet::new();
    while let Some(p) = queue.pop_front() {
        if found.len() >= MAX_SESSIONS || tried.len() > 10 * MAX_SESSIONS {
            break;
        }
        if !tried.insert(p) || p + FIRST_DESCRIPTOR >= source_sectors {
            continue;
        }
        let Some(vd) = probe_session(dev, p, retries)? else {
            continue;
        };
        let size = sectors_of(vd.volume_space_size, vd.block_size);
        let root = sectors_of(vd.root.extent, vd.block_size);
        if p > 0 && root <= p + FIRST_DESCRIPTOR {
            continue;
        }
        let mut ends = vec![size];
        if p > 0 {
            ends.push(p + size);
        }
        queue.extend(ends.into_iter().flat_map(next_starts).filter(|&c| c > p));
        found.push((p, vd));
    }
    found.sort_by_key(|(p, _)| *p);
    // En libisoburn el principio es una copia de la última sesión: no es una sesión propia.
    let copy_of_later = found.len() > 1
        && found[0].0 == 0
        && found[1..].iter().any(|(_, v)| same_session(v, &found[0].1));
    let at16 = found
        .first()
        .filter(|(p, _)| *p == 0)
        .map(|(_, v)| v.clone());
    let starts: Vec<u64> = found.iter().map(|(p, _)| *p).collect();
    let mut kept: Vec<(u64, VolumeDescriptor)> =
        found.into_iter().skip(usize::from(copy_of_later)).collect();
    kept.sort_by_key(|(p, vd)| (sectors_of(vd.root.extent, vd.block_size), *p));
    let mut out = Vec::new();
    for (p, vd) in kept {
        let next = starts.iter().copied().find(|&q| q > p);
        let size_is_relative = size_is_relative(p, &vd, next);
        let at_sector_16 = at16.as_ref().is_some_and(|z| same_session(z, &vd));
        out.push(Session {
            number: out.len() as u32 + 1,
            start: p,
            volume_space_size: vd.volume_space_size,
            block_size: vd.block_size,
            root_extent: vd.root.extent,
            volume_id: vd.volume_id,
            created: vd.created,
            at_sector_16,
            size_is_relative,
        });
    }
    Ok(out)
}

/// Registro de un directorio con su posición.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirRecord {
    /// Byte del origen.
    pub offset: u64,
    pub record: RawRecord,
    /// Entre el registro anterior y este se ha perdido una parte del directorio (sector no leído o
    /// registro mal formado): puede haber registros que no se ven.
    pub gap_before: bool,
}

/// Registros de un directorio y problemas de su lectura.
pub type RawDir = (Vec<DirRecord>, Vec<ListingIssue>);

/// Volumen ISO9660 abierto.
pub struct IsoVolume {
    dev: Arc<dyn BlockDevice>,
    info: VolumeInfo,
    block_size: u32,
    /// `LEN_SKP` de Rock Ridge cuando el espacio de nombres es Rock Ridge.
    rr_skip: Option<usize>,
}

impl fmt::Debug for IsoVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IsoVolume")
            .field("info", &self.info)
            .finish()
    }
}

fn slot_anomaly(state: &SlotState, joliet: bool) -> Option<IsoAnomaly> {
    match (state, joliet) {
        (SlotState::Invalid { error, .. }, false) => Some(IsoAnomaly::PrimaryInvalid(*error)),
        (SlotState::Rejected { note, .. }, false) => Some(IsoAnomaly::PrimaryRejected(*note)),
        (SlotState::Invalid { error, .. }, true) => Some(IsoAnomaly::JolietInvalid(*error)),
        (SlotState::Rejected { note, .. }, true) => Some(IsoAnomaly::JolietRejected(*note)),
        _ => None,
    }
}

impl IsoVolume {
    /// Abre el volumen ISO9660 que empieza en el primer byte de `dev`.
    pub fn open(dev: Arc<dyn BlockDevice>, opts: OpenOptions) -> Result<IsoVolume, IsoError> {
        let r = opts.retries;
        let sessions = detect_sessions(&*dev, r)?;
        let start = match opts.session {
            None => 0,
            Some(n) => match sessions.get((n as usize).wrapping_sub(1)) {
                Some(s) if n > 0 => s.start,
                _ => {
                    return Err(IsoError::SessionOutOfRange {
                        requested: n,
                        count: sessions.len() as u32,
                    })
                }
            },
        };
        let seq = read_sequence(&*dev, start, opts.mode, r)?;
        let mut anomalies = Vec::new();
        for s in &seq.slots {
            if let SlotState::Unreadable { lbas } = &s.state {
                anomalies.push(IsoAnomaly::DescriptorUnreadable {
                    sector: s.sector,
                    lbas: lbas.clone(),
                });
            }
        }
        let primary = match seq.primary {
            Some(Ok(vd)) => Some(vd),
            Some(Err(st)) => {
                anomalies.extend(slot_anomaly(&st, false));
                None
            }
            None => {
                anomalies.push(IsoAnomaly::PrimaryMissing);
                None
            }
        };
        let joliet = match seq.joliet {
            Some(Ok(vd)) => Some(vd),
            Some(Err(st)) => {
                anomalies.extend(slot_anomaly(&st, true));
                None
            }
            None => None,
        };
        if primary.is_none() && joliet.is_none() {
            let detail = seq
                .slots
                .iter()
                .map(|s| format!("sector {}: {}", s.sector, s.state))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(IsoError::NotIso {
                detail: if detail.is_empty() {
                    "el origen no llega al sector 16".into()
                } else {
                    detail
                },
            });
        }
        if !seq.terminated {
            anomalies.push(IsoAnomaly::NoTerminator);
        }
        if seq.udf {
            anomalies.push(IsoAnomaly::UdfBridge);
        }
        // Rock Ridge: `SP` al principio del `.` de la raíz del primario.
        let mut rock_ridge = None;
        if let Some(p) = &primary {
            let bs = u32::from(p.block_size);
            let at = u64::from(p.root.extent) * u64::from(bs);
            let s = read_span(&*dev, at, SECTOR_SIZE, r)?;
            if s.trusted(0, SECTOR_SIZE) {
                if let Ok(dot) = parse_record(&s.data) {
                    let ce = CeReader {
                        dev: &*dev,
                        block_size: bs,
                        retries: r,
                    };
                    let su = parse_system_use(&dot.system_use, 0, &ce)?;
                    if let Some(skip) = su.sp_skip {
                        if su.declares_rock_ridge() || su.rock_ridge_entries {
                            if !su.declares_rock_ridge() {
                                anomalies.push(IsoAnomaly::RockRidgeUndeclared);
                            }
                            rock_ridge = Some(RockRidgeInfo {
                                skip,
                                extensions: su.extensions.clone(),
                            });
                        }
                    }
                }
            }
        }
        let namespace = match opts.namespace {
            Namespace::Auto => {
                if primary.is_some() && rock_ridge.is_some() {
                    Namespace::RockRidge
                } else if joliet.is_some() {
                    Namespace::Joliet
                } else {
                    Namespace::Iso
                }
            }
            n => n,
        };
        let unavailable = |requested, reason| IsoError::NamespaceUnavailable { requested, reason };
        match namespace {
            Namespace::Iso if primary.is_none() => {
                return Err(unavailable(
                    "ISO9660",
                    "el descriptor primario no es utilizable",
                ))
            }
            Namespace::RockRidge if primary.is_none() => {
                return Err(unavailable(
                    "Rock Ridge",
                    "el descriptor primario no es utilizable",
                ))
            }
            Namespace::RockRidge if rock_ridge.is_none() => {
                return Err(unavailable(
                    "Rock Ridge",
                    "la raíz no tiene SP ni entradas RRIP",
                ))
            }
            Namespace::Joliet if joliet.is_none() => {
                return Err(unavailable(
                    "Joliet",
                    "no hay descriptor suplementario Joliet utilizable",
                ))
            }
            _ => {}
        }
        let used = match namespace {
            Namespace::Joliet => joliet.as_ref(),
            _ => primary.as_ref(),
        }
        .ok_or(IsoError::Internal("descriptor en uso"))?;
        for n in &used.notes {
            anomalies.push(IsoAnomaly::DescriptorNote {
                kind: used.kind,
                note: *n,
            });
        }
        if let (Some(p), Some(j)) = (&primary, &joliet) {
            if p.volume_space_size != j.volume_space_size {
                anomalies.push(IsoAnomaly::VolumeSizeDiffers {
                    primary: p.volume_space_size,
                    joliet: j.volume_space_size,
                });
            }
        }
        if used.volume_set_size > 1 {
            anomalies.push(IsoAnomaly::VolumeSet {
                size: used.volume_set_size,
                sequence: used.volume_seq,
            });
        }
        let source_bytes = dev.size();
        // Con un tamaño relativo, el volumen llega hasta el inicio de la sesión más el tamaño.
        let relative = sessions
            .iter()
            .any(|s| s.start == start && s.size_is_relative == Some(true));
        let volume_bytes = used.volume_bytes()
            + if relative {
                start * SECTOR_SIZE as u64
            } else {
                0
            };
        if volume_bytes > source_bytes {
            anomalies.push(IsoAnomaly::VolumeTruncated {
                volume_bytes,
                source_bytes,
            });
        }
        let block_size = u32::from(used.block_size);
        // El Torito.
        let boot = match seq.catalog {
            None => None,
            Some(block) => {
                let at = u64::from(block) * u64::from(block_size);
                let len = MAX_CATALOG_BLOCKS * SECTOR_SIZE;
                let s = read_span(&*dev, at, len, r)?;
                // Se interpreta el principio fiable y dentro del origen.
                let good = s
                    .untrusted
                    .iter()
                    .map(|u| u.1)
                    .min()
                    .unwrap_or(len)
                    .min(s.inside);
                let mut c = parse_catalog(block, &s.data[..good]);
                if good < 64 {
                    c.issues.clear();
                    c.entries.clear();
                    c.issues.push(if s.untrusted.is_empty() {
                        CatalogIssue::OutsideSource
                    } else {
                        let mut l: Vec<u64> = s.untrusted.iter().map(|u| u.0).collect();
                        l.dedup();
                        CatalogIssue::Unreadable { lbas: l }
                    });
                }
                for i in &c.issues {
                    anomalies.push(IsoAnomaly::BootCatalog(i.clone()));
                }
                Some(c)
            }
        };
        let session_in_use = if start == 0 {
            sessions.iter().find(|s| s.at_sector_16).map(|s| s.number)
        } else {
            opts.session
        };
        if let (Some(u), Some(last)) = (session_in_use, sessions.last()) {
            if last.number > u {
                anomalies.push(IsoAnomaly::NewerSession {
                    newest: last.number,
                    in_use: u,
                });
            }
        }
        let rr_skip = match namespace {
            Namespace::RockRidge => rock_ridge.as_ref().map(|r| usize::from(r.skip)),
            _ => None,
        };
        Ok(IsoVolume {
            info: VolumeInfo {
                descriptors: seq.slots,
                primary,
                joliet,
                rock_ridge,
                boot,
                sessions,
                session_in_use,
                session_start: start,
                namespace,
                anomalies,
                options: opts,
                source_bytes,
                device_sector_size: dev.sector_size(),
            },
            dev,
            block_size,
            rr_skip,
        })
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    /// Raíz del árbol en uso.
    pub fn root(&self) -> DirRef {
        DirRef::of(&self.info.descriptor().root)
    }

    fn ce(&self) -> CeReader<'_> {
        CeReader {
            dev: &*self.dev,
            block_size: self.block_size,
            retries: self.info.options.retries,
        }
    }

    /// Volumen del conjunto donde está grabado lo que describe `r`, si no es el abierto. Con un
    /// conjunto de un solo volumen el número se ignora: un disco suelto mal masterizado se lee.
    fn other_volume(vd: &VolumeDescriptor, r: &RawRecord) -> Option<u16> {
        (vd.volume_set_size > 1 && r.volume_seq != vd.volume_seq).then_some(r.volume_seq)
    }

    /// Registros de un directorio tal como están (sin interpretar nombres).
    pub fn read_dir_raw(&self, d: DirRef) -> Result<RawDir, IsoError> {
        let mut issues = Vec::new();
        let mut size = d.size;
        if size > MAX_DIR_BYTES {
            issues.push(ListingIssue::TooLarge { size });
            size = MAX_DIR_BYTES;
        }
        let total = (size as usize).div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        let start = (u64::from(d.extent) + u64::from(d.ext_attr_len)) * u64::from(self.block_size);
        let mut records = Vec::new();
        let chunk = 1 << 20;
        let mut done = 0usize;
        let mut gap = false;
        'dir: while done < total {
            let n = (total - done).min(chunk);
            let base = start + done as u64;
            let s = read_span(&*self.dev, base, n, self.info.options.retries)?;
            for a in (0..n).step_by(SECTOR_SIZE) {
                let z = a + SECTOR_SIZE;
                let offset = base + a as u64;
                if !s.trusted(a, z) {
                    let lbas = s.untrusted_in(a, z);
                    if lbas.is_empty() {
                        // A partir de aquí no queda nada que leer: un solo problema.
                        issues.push(ListingIssue::SectorOutsideSource { offset });
                        break 'dir;
                    }
                    issues.push(ListingIssue::SectorUnreadable { offset, lbas });
                    gap = true;
                    continue;
                }
                let sec = &s.data[a..z];
                let mut pos = 0usize;
                while pos < SECTOR_SIZE {
                    // Longitud 0 y todo a cero: relleno del final del sector (ECMA-119 6.8.1.1).
                    // Si detrás hay bytes, es un registro dañado, no relleno.
                    if sec[pos] == 0 && sec[pos..].iter().all(|&x| x == 0) {
                        break;
                    }
                    match parse_record(&sec[pos..]) {
                        Ok(record) => {
                            let at = offset + pos as u64;
                            pos += usize::from(record.len);
                            records.push(DirRecord {
                                offset: at,
                                record,
                                gap_before: std::mem::take(&mut gap),
                            });
                        }
                        Err(error) => {
                            issues.push(ListingIssue::Record {
                                offset: offset + pos as u64,
                                error,
                            });
                            gap = true;
                            break;
                        }
                    }
                }
            }
            done += n;
        }
        match records.first().map(|x| &x.record) {
            Some(r) if r.is_self() => {
                if r.extent != d.extent {
                    issues.push(ListingIssue::DotMismatch { found: r.extent });
                }
            }
            _ if issues.iter().any(ListingIssue::is_unreadable) => {}
            _ => issues.push(ListingIssue::NoDot),
        }
        Ok((records, issues))
    }

    /// Tamaño de un directorio reubicado: el de su `.`.
    fn relocated_dir(&self, block: u32) -> Result<Option<DirRef>, IsoError> {
        let at = u64::from(block) * u64::from(self.block_size);
        let s = read_span(&*self.dev, at, SECTOR_SIZE, self.info.options.retries)?;
        if !s.trusted(0, SECTOR_SIZE) {
            return Ok(None);
        }
        Ok(match parse_record(&s.data) {
            Ok(r) if r.is_self() && r.is_dir() && r.extent == block => Some(DirRef::of(&r)),
            _ => None,
        })
    }

    /// Lista un directorio en el espacio de nombres en uso.
    pub fn list_dir(&self, d: DirRef) -> Result<DirListing, IsoError> {
        let (records, mut issues) = self.read_dir_raw(d)?;
        // Los problemas de los sectores (acotados por el tamaño del directorio) no cuentan.
        let max_issues = issues.len() + MAX_LISTING_ISSUES;
        let mut entries: Vec<DirEntry> = Vec::new();
        let mut continuation_bytes = 0usize;
        let mut gap = false;
        // Fichero multiextensión cerrado sin terminar: los registros siguientes con su mismo
        // identificador son su continuación, nunca un fichero completo.
        let mut broken: Option<(Vec<u8>, bool)> = None;
        let vd = self.info.descriptor();
        let mut relocated_hidden = 0usize;
        let mut pending: Option<DirEntry> = None;
        let mut limit = false;
        let ns = self.info.namespace;
        for DirRecord {
            offset,
            record: r,
            gap_before,
        } in records
        {
            gap |= gap_before;
            if r.is_self() || r.is_parent() {
                continue;
            }
            if issues.len() > max_issues {
                issues.truncate(max_issues);
                issues.push(ListingIssue::TooManyIssues);
            }
            let after_gap = std::mem::take(&mut gap);
            let su = match self.rr_skip {
                Some(skip) => Some(parse_system_use(&r.system_use, skip, &self.ce())?),
                None => None,
            };
            continuation_bytes += su.as_ref().map_or(0, |s| s.continuation_bytes);
            if continuation_bytes > MAX_LISTING_CONTINUATION_BYTES {
                limit = true;
                break;
            }
            let associated = r.flags & flags::ASSOCIATED != 0;
            if let Some(p) = pending.take() {
                if !after_gap
                    && p.ident == r.ident
                    && p.is_associated() == associated
                    && p.extents.len() < MAX_EXTENTS_PER_FILE
                {
                    pending = Some(p);
                } else {
                    issues.push(ListingIssue::MultiExtentBroken {
                        name: p.name.clone(),
                    });
                    broken = Some((p.ident.clone(), p.is_associated()));
                    entries.push(DirEntry {
                        complete: false,
                        ..p
                    });
                }
            }
            let ext = Extent {
                block: r.extent,
                size: r.size,
                ext_attr_len: r.ext_attr_len,
                unit_size: r.unit_size,
                gap: r.gap,
                other_volume: Self::other_volume(vd, &r),
            };
            if let Some(p) = pending.as_mut() {
                // Siguiente registro del mismo fichero multiextensión.
                p.extents.push(ext);
                p.size += u64::from(r.size);
                if r.flags & flags::MULTI_EXTENT == 0 {
                    entries.push(pending.take().expect("hay uno pendiente"));
                }
                continue;
            }
            let (name, units, version, source) = match ns {
                Namespace::Joliet => {
                    let (u, odd) = ucs2_units(&r.ident);
                    let (n, v) = joliet_name(&u);
                    let name = String::from_utf16_lossy(&n);
                    if odd {
                        issues.push(ListingIssue::JolietOddName { name: name.clone() });
                    }
                    (name, n, v, NameSource::Joliet)
                }
                _ => {
                    let rr_name = su.as_ref().and_then(|s| s.rock.name.clone());
                    match rr_name {
                        Some(n) if !n.is_empty() => {
                            let s = String::from_utf8_lossy(&n).into_owned();
                            let u = s.encode_utf16().collect();
                            (s, u, None, NameSource::RockRidge)
                        }
                        _ => {
                            let (s, v) = iso_name(&r.ident);
                            let u = s.encode_utf16().collect();
                            (s, u, v, NameSource::Iso)
                        }
                    }
                }
            };
            if !r.endian_mismatch.is_empty() {
                issues.push(ListingIssue::EndianMismatch {
                    name: name.clone(),
                    fields: r.endian_mismatch.clone(),
                });
            }
            if let Some(s) = &su {
                for i in &s.issues {
                    issues.push(ListingIssue::Susp {
                        name: name.clone(),
                        issue: i.clone(),
                    });
                }
                if s.rock.relocated {
                    relocated_hidden += 1;
                    continue;
                }
            }
            let continues = broken
                .as_ref()
                .is_some_and(|(i, a)| *i == r.ident && *a == associated);
            if !continues {
                broken = None;
            }
            // Tras una zona perdida no se sabe si este registro empieza su fichero.
            let start_verified = !after_gap || continues || r.is_dir() || r.size == 0;
            if !start_verified {
                issues.push(ListingIssue::StartUnverified { name: name.clone() });
            }
            let mut e = DirEntry {
                name,
                units,
                name_source: source,
                ident: r.ident.clone(),
                version,
                flags: r.flags,
                extents: vec![ext],
                size: u64::from(r.size),
                complete: !continues,
                start_verified,
                recorded: r.recorded,
                rock: su.map(|s| s.rock),
                record_offset: offset,
                relocated: false,
            };
            if let Some(cl) = e.rock.as_ref().and_then(|x| x.child_link) {
                // Con `CL` la entrada es siempre un directorio, se pueda leer o no.
                let target = match ext.other_volume {
                    Some(_) => None,
                    None => self.relocated_dir(cl)?,
                };
                match target {
                    Some(t) => {
                        e.flags |= flags::DIRECTORY;
                        e.relocated = true;
                        e.extents = vec![Extent {
                            block: t.extent,
                            size: t.size,
                            ext_attr_len: t.ext_attr_len,
                            unit_size: 0,
                            gap: 0,
                            other_volume: None,
                        }];
                        e.size = u64::from(t.size);
                    }
                    None => {
                        e.flags |= flags::DIRECTORY;
                        e.relocated = true;
                        e.extents = Vec::new();
                        e.size = 0;
                        issues.push(ListingIssue::RelocationTarget {
                            name: e.name.clone(),
                            block: cl,
                        });
                    }
                }
            } else if let (true, Some(volume)) = (e.is_dir(), ext.other_volume) {
                issues.push(ListingIssue::OtherVolume {
                    name: e.name.clone(),
                    volume,
                });
            }
            if r.flags & flags::MULTI_EXTENT != 0 && !e.is_dir() {
                pending = Some(e);
            } else {
                entries.push(e);
            }
        }
        if let Some(p) = pending {
            issues.push(ListingIssue::MultiExtentBroken {
                name: p.name.clone(),
            });
            entries.push(DirEntry {
                complete: false,
                ..p
            });
        }
        if issues.len() > max_issues {
            issues.truncate(max_issues);
            issues.push(ListingIssue::TooManyIssues);
        }
        if limit {
            issues.push(ListingIssue::ContinuationLimit {
                entries: entries.len(),
            });
        }
        Ok(DirListing {
            dir: d,
            entries,
            issues,
            relocated_hidden,
            continuation_bytes,
        })
    }

    /// Directorio de una entrada; `None` si no lo es o no se puede leer desde este origen
    /// ([`DirEntry::is_unavailable_dir`]).
    pub fn subdir(&self, e: &DirEntry) -> Option<DirRef> {
        if !e.is_dir() || e.is_unavailable_dir() {
            return None;
        }
        e.extents.first().map(|x| DirRef {
            extent: x.block,
            size: x.size,
            ext_attr_len: x.ext_attr_len,
        })
    }

    /// Resuelve una ruta absoluta (`/` o `\`). Se prefiere la coincidencia exacta; si no, sin
    /// distinguir mayúsculas. Un fichero asociado tiene el mismo identificador que el principal y
    /// va antes: solo se elige si no hay otro.
    pub fn resolve(&self, path: &str) -> Result<Resolved, IsoError> {
        let invalid = |reason: &str| IsoError::InvalidPath {
            path: path.to_string(),
            reason: reason.to_string(),
        };
        if !path.starts_with(['/', '\\']) {
            return Err(invalid("debe empezar por /"));
        }
        let parts: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
        if parts.iter().any(|p| *p == "." || *p == "..") {
            return Err(invalid("«.» y «..» no se admiten"));
        }
        let mut dir = self.root();
        let mut entry: Option<DirEntry> = None;
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                let cur = entry.as_ref().expect("componente anterior");
                dir = self.subdir(cur).ok_or_else(|| {
                    if cur.is_unavailable_dir() {
                        IsoError::DirectoryUnavailable {
                            path: path.to_string(),
                            component: cur.name.clone(),
                        }
                    } else {
                        IsoError::NotADirectory {
                            path: path.to_string(),
                        }
                    }
                })?;
            }
            let l = self.list_dir(dir)?;
            let pick = |same: &dyn Fn(&DirEntry) -> bool| {
                let mut all = l.entries.iter().filter(|e| same(e));
                let first = all.next()?;
                if !first.is_associated() {
                    return Some(first);
                }
                Some(all.find(|e| !e.is_associated()).unwrap_or(first))
            };
            let low = part.to_lowercase();
            let found = pick(&|e| e.name == *part)
                .or_else(|| pick(&|e| e.name.to_lowercase() == low))
                .cloned();
            match found {
                Some(e) => entry = Some(e),
                None => {
                    return Err(IsoError::NotFound {
                        path: path.to_string(),
                        component: part.to_string(),
                    })
                }
            }
        }
        Ok(Resolved { entry, parent: dir })
    }

    /// Recorre el árbol desde `start` por niveles. `visit` devuelve `false` para cancelar
    /// (resultado `None`). Los directorios ya visitados (ciclos) no se siguen.
    pub fn walk(
        &self,
        start: DirRef,
        base: &str,
        visit: &mut dyn FnMut(&WalkItem) -> bool,
    ) -> Result<Option<WalkSummary>, IsoError> {
        let mut s = WalkSummary::default();
        let mut seen: HashSet<u32> = HashSet::from([start.extent]);
        let mut queue: VecDeque<(DirRef, String, usize, Option<usize>)> =
            VecDeque::from([(start, base.trim_end_matches('/').to_string(), 0, None)]);
        let mut count = 0usize;
        let mut path_bytes = 0usize;
        let mut dir_bytes = 0u64;
        let mut issue_count = 0usize;
        while let Some((d, path, depth, parent)) = queue.pop_front() {
            dir_bytes += self.dir_cost(d);
            if dir_bytes > MAX_WALK_DIR_BYTES {
                s.truncated = true;
                return Ok(Some(s));
            }
            let mut l = self.list_dir(d)?;
            dir_bytes += l.continuation_bytes as u64;
            if issue_count + l.issues.len() > MAX_WALK_ISSUES {
                let before = l.issues.len();
                l.issues.retain(ListingIssue::is_unreadable);
                if l.issues.len() < before {
                    l.issues.push(ListingIssue::TooManyIssues);
                }
            }
            issue_count += l.issues.len();
            if !l.issues.is_empty() {
                s.problems.push(DirProblem {
                    path: if path.is_empty() {
                        "/".into()
                    } else {
                        path.clone()
                    },
                    issues: l.issues,
                });
            }
            for e in l.entries {
                if count >= MAX_TREE_ENTRIES {
                    s.truncated = true;
                    return Ok(Some(s));
                }
                path_bytes += path.len() + 1 + e.name.len();
                if path_bytes > MAX_WALK_PATH_BYTES {
                    s.truncated = true;
                    return Ok(Some(s));
                }
                let p = format!("{path}/{}", e.name);
                let item = WalkItem {
                    path: p.clone(),
                    entry: e,
                    depth: depth + 1,
                    parent_index: parent,
                };
                if !visit(&item) {
                    return Ok(None);
                }
                let idx = count;
                count += 1;
                if item.entry.is_dir() {
                    s.directories += 1;
                    if let Some(sub) = self.subdir(&item.entry) {
                        if !seen.insert(sub.extent) {
                            s.cycles += 1;
                        } else if depth + 1 >= MAX_DEPTH {
                            s.depth_limited += 1;
                        } else {
                            queue.push_back((sub, p, depth + 1, Some(idx)));
                        }
                    }
                } else {
                    s.files += 1;
                }
            }
        }
        Ok(Some(s))
    }

    /// Bytes del origen que se leen al listar `d`.
    fn dir_cost(&self, d: DirRef) -> u64 {
        let start = u64::from(d.extent) * u64::from(self.block_size);
        let left = self.info.source_bytes.saturating_sub(start);
        u64::from(d.size.min(MAX_DIR_BYTES)).min(left)
    }

    /// Disposición de un fichero.
    pub fn layout(&self, e: &DirEntry) -> FileLayout {
        let mut l = layout_of(&e.extents, self.block_size, self.volume_end(), e.complete);
        if !e.start_verified {
            l.issues.push(LayoutIssue::StartUnverified);
        }
        l
    }

    /// Final del volumen en bloques: el tamaño declarado, o el inicio de la sesión más el tamaño
    /// si la sesión lo da relativo a su inicio. Si no se puede decidir se toma este último sin
    /// pasar del origen, para no marcar como fuera del volumen ficheros que no lo están.
    fn volume_end(&self) -> u32 {
        let vd = self.info.descriptor();
        let size = u64::from(vd.volume_space_size);
        let bs = u64::from(self.block_size);
        // La sesión del inicio: la copia del sector 16 tiene su propio tamaño, que es absoluto.
        let start = self.info.session_start * SECTOR_SIZE as u64 / bs;
        let relative = self
            .info
            .sessions
            .iter()
            .find(|s| s.start == self.info.session_start)
            .map_or(Some(false), |s| s.size_is_relative);
        let end = match relative {
            Some(false) => size,
            Some(true) => start + size,
            None => (start + size).min(self.info.source_bytes / bs).max(size),
        };
        u32::try_from(end).unwrap_or(u32::MAX)
    }

    /// Lee `len` bytes desde `offset`.
    pub fn read(&self, l: &FileLayout, offset: u64, len: usize) -> Result<Chunk, IsoError> {
        read_layout(
            &*self.dev,
            l,
            offset,
            len,
            crate::file::DEFAULT_FILL,
            self.info.options.retries,
        )
    }

    /// Copia un fichero a `w` con el patrón en los tramos no fiables.
    pub fn copy(
        &self,
        l: &FileLayout,
        policy: CopyPolicy,
        w: &mut dyn std::io::Write,
    ) -> Result<CopyReport, CopyError> {
        copy_layout(&*self.dev, l, policy, self.info.options.retries, w)
    }

    fn read_table(
        &self,
        location: u32,
        size: u32,
        be: bool,
    ) -> Result<(TableCopy, Option<Vec<PathTableEntry>>), IsoError> {
        let copy = |state| TableCopy { location, state };
        if location == 0 {
            return Ok((copy(TableRead::Absent), None));
        }
        if size > MAX_PATH_TABLE {
            return Ok((copy(TableRead::TooLarge), None));
        }
        if size == 0 {
            return Ok((
                copy(TableRead::Read {
                    entries: 0,
                    issues: vec![],
                }),
                Some(vec![]),
            ));
        }
        let at = u64::from(location) * u64::from(self.block_size);
        let s = read_span(&*self.dev, at, size as usize, self.info.options.retries)?;
        if !s.untrusted.is_empty() {
            let mut lbas: Vec<u64> = s.untrusted.iter().map(|u| u.0).collect();
            lbas.dedup();
            return Ok((copy(TableRead::Unreadable { lbas }), None));
        }
        if s.inside < size as usize {
            return Ok((copy(TableRead::OutsideSource), None));
        }
        let (entries, issues) = parse_path_table(&s.data, be);
        Ok((
            copy(TableRead::Read {
                entries: entries.len(),
                issues,
            }),
            Some(entries),
        ))
    }

    /// Contrasta la tabla de rutas (L y M) del descriptor `which` con su árbol de directorios
    /// (identificadores tal como están, sin Rock Ridge). `None` si se cancela.
    pub fn check_path_tables(
        &self,
        which: TableWhich,
        obs: &dyn IsoObserver,
    ) -> Result<Option<PathTableCheck>, IsoError> {
        let vd = match which {
            TableWhich::Primary => self.info.primary.as_ref(),
            TableWhich::Joliet => self.info.joliet.as_ref(),
        }
        .ok_or(IsoError::NamespaceUnavailable {
            requested: match which {
                TableWhich::Primary => "ISO9660",
                TableWhich::Joliet => "Joliet",
            },
            reason: "el descriptor no es utilizable",
        })?;
        let joliet = which == TableWhich::Joliet;
        let decode = |b: &[u8]| if joliet { text16(b) } else { text8(b) };
        let (l, le) = self.read_table(vd.l_path_table, vd.path_table_size, false)?;
        let (m, me) = self.read_table(vd.m_path_table, vd.path_table_size, true)?;
        let copies_equal = match (&le, &me) {
            (Some(a), Some(b)) => Some(a == b),
            _ => None,
        };
        let (used, table) = match (le, me) {
            (Some(a), _) => (Some('L'), a),
            (None, Some(b)) => (Some('M'), b),
            (None, None) => (None, Vec::new()),
        };
        // Árbol: bloque → (identificador, bloque del padre). Las rutas no se guardan (en un árbol
        // hostil suman mucho más que la imagen): se reconstruyen solo las que se informan.
        let mut tree: HashMap<u32, (Vec<u8>, u32)> = HashMap::new();
        let root = DirRef::of(&vd.root);
        tree.insert(root.extent, (vec![0], root.extent));
        let mut queue = VecDeque::from([(root, 0usize)]);
        let mut incomplete = false;
        let mut dir_bytes = 0u64;
        // Directorios grabados en otro volumen del conjunto: no se recorren ni se dan por ausentes.
        let mut elsewhere: HashSet<u32> = HashSet::new();
        let total = table.len().max(1) as u64;
        while let Some((d, depth)) = queue.pop_front() {
            if obs.cancelled() {
                return Ok(None);
            }
            obs.progress((tree.len() as u64).min(total), total);
            dir_bytes += self.dir_cost(d);
            if dir_bytes > MAX_WALK_DIR_BYTES {
                incomplete = true;
                break;
            }
            let (records, issues) = self.read_dir_raw(d)?;
            if issues.iter().any(|i| {
                i.is_unreadable()
                    || matches!(
                        i,
                        ListingIssue::TooLarge { .. } | ListingIssue::Record { .. }
                    )
            }) {
                incomplete = true;
            }
            for r in records.into_iter().map(|x| x.record) {
                if !r.is_dir() || r.is_self() || r.is_parent() {
                    continue;
                }
                if Self::other_volume(vd, &r).is_some() {
                    incomplete = true;
                    elsewhere.insert(r.extent);
                    continue;
                }
                if tree.contains_key(&r.extent) {
                    continue;
                }
                if tree.len() >= MAX_TREE_ENTRIES || depth + 1 >= MAX_DEPTH {
                    incomplete = true;
                    continue;
                }
                queue.push_back((DirRef::of(&r), depth + 1));
                tree.insert(r.extent, (r.ident, d.extent));
            }
        }
        obs.progress(total, total);
        // Une los identificadores recogidos de abajo arriba.
        let join = |prefix: &str, parts: Vec<&[u8]>| {
            let names: Vec<String> = parts.iter().rev().map(|b| decode(b)).collect();
            format!("{prefix}/{}", names.join("/"))
        };
        // Ruta de la entrada `i` de la tabla: `?/` si la cadena de padres no es válida y `.../` si
        // pasa de MAX_DEPTH. Cada padre debe tener un número menor, así que no hay ciclos.
        let table_path = |mut i: usize| {
            let mut parts: Vec<&[u8]> = Vec::new();
            loop {
                if i == 0 {
                    return join("", parts);
                }
                if parts.len() >= MAX_DEPTH {
                    return join("...", parts);
                }
                parts.push(&table[i].ident);
                match usize::from(table[i].parent) {
                    p if p >= 1 && p <= i => i = p - 1,
                    _ => return join("?", parts),
                }
            }
        };
        let tree_path = |mut block: u32| {
            let mut parts: Vec<&[u8]> = Vec::new();
            while block != root.extent && parts.len() < MAX_DEPTH {
                let Some((ident, parent)) = tree.get(&block) else {
                    return join("?", parts);
                };
                parts.push(ident);
                block = *parent;
            }
            join("", parts)
        };
        let mut check = PathTableCheck {
            which,
            size: vd.path_table_size,
            l,
            m,
            copies_equal,
            used,
            entries: table.len(),
            tree_directories: tree.len(),
            missing_in_tree: Vec::new(),
            missing_in_table: Vec::new(),
            mismatched: Vec::new(),
            tree_incomplete: incomplete,
        };
        if used.is_none() {
            return Ok(Some(check));
        }
        let push = |v: &mut Vec<(String, u32)>, i: usize, block: u32| {
            if v.len() < MAX_REPORTED {
                v.push((table_path(i), block));
            }
        };
        let mut in_table = HashSet::new();
        for (i, e) in table.iter().enumerate() {
            if i % 4096 == 0 && obs.cancelled() {
                return Ok(None);
            }
            in_table.insert(e.extent);
            let parent_extent = if i == 0 {
                e.extent
            } else {
                match table.get(usize::from(e.parent).wrapping_sub(1)) {
                    Some(p) => p.extent,
                    None => u32::MAX,
                }
            };
            match tree.get(&e.extent) {
                None if elsewhere.contains(&e.extent) => {}
                None => push(&mut check.missing_in_tree, i, e.extent),
                Some((ident, pe)) => {
                    let same = if i == 0 {
                        e.extent == root.extent
                    } else {
                        *ident == e.ident && *pe == parent_extent
                    };
                    if !same {
                        push(&mut check.mismatched, i, e.extent);
                    }
                }
            }
        }
        let mut extra: Vec<u32> = tree
            .keys()
            .copied()
            .filter(|x| !in_table.contains(x))
            .collect();
        extra.sort_unstable();
        extra.truncate(MAX_REPORTED);
        check.missing_in_table = extra.into_iter().map(|x| (tree_path(x), x)).collect();
        check.missing_in_table.sort();
        Ok(Some(check))
    }
}
