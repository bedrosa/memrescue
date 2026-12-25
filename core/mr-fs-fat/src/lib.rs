//! Lector FAT12/16/32 (M8, issue #85): arranque y copia, FSInfo, tablas FAT con selección y
//! comparación, directorios, nombres largos con su suma, entradas borradas con reconstrucción
//! heurística de la cadena y lectura de ficheros con el estado de cada tramo.
//!
//! Solo lectura y tolerante a daños, a partir de la especificación pública de Microsoft (fatgen103)
//! y de la investigación `docs/investigacion/dmde-fase2/INV-04-fat.md`. Detalle, límites y
//! tolerancias en `docs/formatos/fat.md`.
//!
//! - [`boot`]: arranque con validación estricta (por defecto) o tolerante (por petición) y FSInfo.
//! - [`table`]: entradas de la FAT con el mapa de validez, selección de copia y comparación.
//! - [`names`]: nombres cortos (página de código 850), suma de los nombres largos, fechas.
//! - [`dir`]: ranuras de directorio, nombres largos, borrados.
//! - [`file`]: cadenas, reconstrucción de borrados, lectura y copia con estado por tramo.
//! - [`volume`]: [`FatVolume::open`], listado, rutas, recorrido del árbol.
//!
//! Contrato común con `mr-part` y `mr-fs-ntfs`: toda lectura pasa por
//! `mr_part::sector::read_trusted` (un sector ilegible nunca se interpreta), aritmética comprobada,
//! límites explícitos, ningún pánico con datos del origen y anomalías con código y gravedad.

pub mod boot;
pub mod dir;
pub mod file;
pub mod names;
mod read;
pub mod table;
pub mod volume;

#[cfg(any(test, feature = "test-support"))]
pub mod testvol;

#[cfg(test)]
mod volume_tests;

pub use boot::{BootMode, BootNote, BootSector, FatType};
pub use dir::{DirEntry, LfnIssue, NameSource, SlotCounts, SlotIssue};
pub use file::{
    ChainIssue, Chunk, CopyError, CopyPolicy, CopyReport, DeletedStrategy, Extent, FileLayout,
    FileRange, RangeState, Recoverability,
};
pub use mr_common::Confidence;
pub use mr_part::Severity;
pub use names::{FatTime, OemCodePage, TimeField};
pub use table::{FatComparison, FatEntry, FatSelection, HeadState};
pub use volume::{
    BackupState, BootProbe, BootSource, DirListing, DirProblem, DirRef, FatAnomaly, FatVolume,
    FsInfoState, ListingIssue, OpenOptions, Resolved, VolumeInfo, WalkItem, WalkSummary,
};

use thiserror::Error;

/// Error al abrir el volumen o leer algo de él. Los daños de estructuras concretas no son
/// errores: se informan como anomalías, problemas del listado o estado de los tramos.
#[derive(Debug, Error)]
pub enum FatError {
    /// Fallo de E/S no recuperable (un sector ilegible no lo es: se informa en el resultado).
    #[error(transparent)]
    Io(#[from] mr_io::IoError),
    /// Ni el arranque principal ni su copia FAT32 son un arranque FAT utilizable.
    #[error("no es un volumen FAT: arranque principal: {primary}{}", backup.as_ref().map(|b| format!("; copia (sector 6): {b}")).unwrap_or_default())]
    NotFat {
        primary: BootProbe,
        backup: Option<BootProbe>,
    },
    /// Se pidió una copia de la FAT que no existe.
    #[error("se pidió FAT{} y el volumen tiene {count}", copy + 1)]
    FatCopyOutOfRange { copy: u32, count: u32 },
    #[error("no existe {path}: no se encuentra «{component}»")]
    NotFound { path: String, component: String },
    #[error("ruta no válida «{path}»: {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("{path}: un componente intermedio no es un directorio")]
    NotADirectory { path: String },
    #[error("lectura de {len} bytes (máximo {max} por petición)")]
    ReadTooLarge { len: usize, max: usize },
    /// Incoherencia interna (nunca debería ocurrir con datos del origen).
    #[error("error interno del lector FAT: {0}")]
    Internal(&'static str),
}

impl FatError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            FatError::Io(_) => "io",
            FatError::NotFat { .. } => "not_fat",
            FatError::FatCopyOutOfRange { .. } => "fat_copy_out_of_range",
            FatError::NotFound { .. } => "not_found",
            FatError::InvalidPath { .. } => "invalid_path",
            FatError::NotADirectory { .. } => "not_a_directory",
            FatError::ReadTooLarge { .. } => "read_too_large",
            FatError::Internal(_) => "internal",
        }
    }
}
