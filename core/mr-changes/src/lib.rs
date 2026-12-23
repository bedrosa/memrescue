//! Capa de cambios diferidos (IM-07) y modo global de solo lectura (IM-08), ADR-045.
//!
//! [`ChangeLayer`] superpone sectores modificados a un [`BlockDevice`] de origen **sin escribir
//! nunca en él**:
//! - Lectura combinada exacta byte a byte ([`BlockDevice::read_at`] del propio `ChangeLayer`) y con
//!   estado por sector ([`ChangeLayer::read_mapped`], [`CombinedState`]): el mapa de validez del
//!   origen se conserva y los sectores modificados se distinguen.
//! - Historial lineal con deshacer y rehacer, puntos de restauración, consolidación del historial
//!   y descarte completo.
//! - Comparación de cambios: tramos modificados respecto al origen y diferencias entre dos
//!   posiciones del historial.
//! - Memoria acotada: los datos de los sectores modificados se guardan en memoria hasta un
//!   presupuesto y después en un fichero de desbordamiento en una carpeta indicada; tras guardar o
//!   cargar, se leen del propio fichero de cambios.
//! - Fichero de cambios propio, versionado y con sumas de verificación ([`format`],
//!   `docs/formatos/cambios.md`) y exportación a una imagen nueva ([`ChangeLayer::export`]).
//!
//! El modo global de solo lectura ([`mode`]) es el único interruptor que autoriza las operaciones
//! de este crate que modifican el conjunto de cambios o escriben un fichero. Está **activado por
//! defecto** (ADR-006).

mod export;
pub mod format;
mod layer;
pub mod mode;
mod store;

#[cfg(test)]
mod layer_tests;

pub use export::{ExportOptions, ExportReport};
pub use format::FileError;
pub use layer::{
    ChangeLayer, CombinedState, RestorePoint, RunComparison, SaveReport, StepInfo, Summary,
};
pub use mode::{ensure_writable, is_read_only, set_read_only, WriteOp};

use std::path::PathBuf;

use mr_io::IoError;
use thiserror::Error;

/// Tamaño máximo de una escritura (igual que el de una lectura síncrona).
pub const MAX_WRITE_BYTES: usize = mr_io::MAX_READ_REQUEST;
/// Longitud máxima, en bytes UTF-8, de la etiqueta de un paso del historial.
pub const MAX_LABEL_BYTES: usize = 256;
/// Longitud máxima, en bytes UTF-8, del nombre de un punto de restauración.
pub const MAX_POINT_NAME_BYTES: usize = 128;
/// Número máximo de puntos de restauración.
pub const MAX_RESTORE_POINTS: usize = 1024;
/// Longitud máxima, en bytes UTF-8, de la descripción del origen que guarda el fichero.
pub const MAX_DESCRIPTION_BYTES: usize = 4096;
/// Máximo absoluto de versiones de sector (los identificadores internos son de 32 bits).
pub const MAX_VERSIONS_HARD: usize = 1 << 28;

/// Límites de memoria e historial de una capa de cambios.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Bytes de datos de sectores que se guardan en memoria. Superado el presupuesto, las
    /// versiones nuevas van al fichero de desbordamiento de `spill_dir`; sin carpeta, la
    /// operación falla con [`ChangeError::MemoryBudgetExceeded`] y no cambia nada.
    pub mem_budget: usize,
    /// Versiones de sector vivas (en el estado actual o en el historial). Cada una ocupa unos
    /// 80 bytes de índice en memoria además de sus datos.
    pub max_versions: usize,
    /// Pasos del historial.
    pub max_steps: usize,
    /// Carpeta del fichero de desbordamiento (temporal, se borra al cerrar la capa). `None` =
    /// sin desbordamiento.
    pub spill_dir: Option<PathBuf>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            mem_budget: 64 * 1024 * 1024,
            max_versions: 1 << 20,
            max_steps: 100_000,
            spill_dir: None,
        }
    }
}

impl Limits {
    pub(crate) fn effective_max_versions(&self) -> usize {
        self.max_versions.min(MAX_VERSIONS_HARD)
    }
}

#[derive(Debug, Error)]
pub enum ChangeError {
    /// El modo global de solo lectura está activado: la operación no se ejecuta.
    #[error("modo de solo lectura activado: {0} no está permitido")]
    ReadOnly(WriteOp),
    #[error(transparent)]
    Io(#[from] IoError),
    #[error("argumento no válido: {0}")]
    InvalidArgument(String),
    #[error("límite superado: {what} (máximo {limit})")]
    LimitExceeded { what: &'static str, limit: u64 },
    #[error(
        "presupuesto de memoria de los cambios agotado ({budget} bytes) y sin carpeta de \
         desbordamiento: guarde el conjunto de cambios o indique una carpeta de trabajo"
    )]
    MemoryBudgetExceeded { budget: usize },
    #[error("fichero de cambios no válido: {0}")]
    File(#[from] FileError),
    /// El fichero de cambios se creó para otro origen (tamaño, sector o huella distintos).
    #[error("el conjunto de cambios no corresponde a este origen: {0}")]
    SourceMismatch(String),
    #[error("operación cancelada")]
    Cancelled,
}

impl From<std::io::Error> for ChangeError {
    fn from(e: std::io::Error) -> Self {
        ChangeError::Io(IoError::Io(e))
    }
}

pub type Result<T> = std::result::Result<T, ChangeError>;
