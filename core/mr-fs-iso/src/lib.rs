//! Lector ISO9660 (M8, issue #94): descriptores de volumen (primario, suplementario Joliet,
//! terminador y registro de arranque El Torito), tabla de rutas contrastada con el árbol,
//! ficheros multiextensión, nombres Joliet (UCS-2), Rock Ridge básico (NM, PX, SL, TF y la
//! reubicación CL/RE), sesiones múltiples y lectura de ficheros con el estado de cada tramo.
//!
//! Solo lectura y tolerante a daños, a partir de fuentes públicas (ECMA-119, especificación
//! Joliet, SUSP y RRIP, El Torito) y de la investigación
//! `docs/investigacion/dmde-fase2/INV-04-iso9660.md`. Detalle, límites y tolerancias en
//! `docs/formatos/iso9660.md`. UDF queda fuera (se detecta el puente y se informa).
//!
//! - [`descriptor`]: descriptores con validación estricta (por defecto) o tolerante.
//! - [`dir`]: registros de directorio.
//! - [`susp`]: área de uso del sistema (SUSP y Rock Ridge) con continuaciones acotadas.
//! - [`pathtable`]: tablas de rutas L y M.
//! - [`eltorito`]: catálogo de arranque (solo se informa).
//! - [`file`]: disposición de un fichero, lectura y copia con estado por tramo.
//! - [`volume`]: [`IsoVolume::open`], sesiones, listado, rutas, recorrido y contraste de la tabla
//!   de rutas.
//!
//! Contrato común con `mr-fs-ntfs` y `mr-fs-fat`: toda lectura pasa por
//! `mr_part::sector::read_trusted` (un sector ilegible nunca se interpreta), aritmética
//! comprobada, límites explícitos, ningún pánico con datos del origen y anomalías con código y
//! gravedad.

pub mod descriptor;
pub mod dir;
pub mod eltorito;
pub mod file;
pub mod names;
pub mod pathtable;
mod read;
pub mod susp;
pub mod time;
pub mod volume;

#[cfg(any(test, feature = "test-support"))]
pub mod testiso;

#[cfg(test)]
mod damage_tests;
#[cfg(test)]
mod volume_tests;

pub use descriptor::{DescriptorType, ValidationMode, VdError, VdNote, VolumeDescriptor};
pub use eltorito::{BootCatalog, BootEntry, CatalogIssue};
pub use file::{
    Chunk, CopyError, CopyPolicy, CopyReport, Extent, FileLayout, FileRange, LayoutIssue,
    RangeState,
};
pub use mr_common::Confidence;
pub use mr_part::Severity;
pub use susp::{RockRidge, SuspIssue};
pub use time::{IsoTime, TimeField};
pub use volume::{
    DescriptorSlot, DirEntry, DirListing, DirProblem, DirRef, IsoAnomaly, IsoObserver, IsoVolume,
    ListingIssue, NameSource, Namespace, NoObserver, OpenOptions, PathTableCheck, Resolved,
    RockRidgeInfo, Session, SlotState, TableCopy, TableRead, TableWhich, VolumeInfo, WalkItem,
    WalkSummary,
};

use thiserror::Error;

/// Error al abrir el volumen o leer algo de él. Los daños de estructuras concretas no son
/// errores: se informan como anomalías, problemas del listado o estado de los tramos.
#[derive(Debug, Error)]
pub enum IsoError {
    /// Fallo de E/S no recuperable (un sector ilegible no lo es: se informa en el resultado).
    #[error(transparent)]
    Io(#[from] mr_io::IoError),
    /// Ningún descriptor primario ni suplementario utilizable.
    #[error("no es un volumen ISO9660 utilizable: {detail}")]
    NotIso { detail: String },
    /// El espacio de nombres pedido no existe en el volumen.
    #[error("el volumen no tiene {requested}: {reason}")]
    NamespaceUnavailable {
        requested: &'static str,
        reason: &'static str,
    },
    #[error("se pidió la sesión {requested} y se detectaron {count}")]
    SessionOutOfRange { requested: u32, count: u32 },
    #[error("no existe {path}: no se encuentra «{component}»")]
    NotFound { path: String, component: String },
    #[error("ruta no válida «{path}»: {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("{path}: un componente intermedio no es un directorio")]
    NotADirectory { path: String },
    /// Un componente intermedio es un directorio que no se puede leer desde este origen.
    #[error("{path}: el directorio «{component}» no es legible (reubicación rota o grabado en otro volumen del conjunto)")]
    DirectoryUnavailable { path: String, component: String },
    #[error("lectura de {len} bytes (máximo {max} por petición)")]
    ReadTooLarge { len: usize, max: usize },
    /// Incoherencia interna (nunca debería ocurrir con datos del origen).
    #[error("error interno del lector ISO9660: {0}")]
    Internal(&'static str),
}

impl IsoError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            IsoError::Io(_) => "io",
            IsoError::NotIso { .. } => "not_iso",
            IsoError::NamespaceUnavailable { .. } => "namespace_unavailable",
            IsoError::SessionOutOfRange { .. } => "session_out_of_range",
            IsoError::NotFound { .. } => "not_found",
            IsoError::InvalidPath { .. } => "invalid_path",
            IsoError::NotADirectory { .. } => "not_a_directory",
            IsoError::DirectoryUnavailable { .. } => "directory_unavailable",
            IsoError::ReadTooLarge { .. } => "read_too_large",
            IsoError::Internal(_) => "internal",
        }
    }
}
