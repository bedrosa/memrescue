//! Lector HFS+ y HFSX (M8, issue #93): cabecera del volumen y copia alternativa, envoltorio HFS,
//! árboles B comprobados nodo a nodo (catálogo, extents de desbordamiento y atributos), fichero
//! de asignación, nombres Unicode con la descomposición de Apple, enlaces duros y simbólicos,
//! forks de datos y de recursos, compresión decmpfs (zlib) y búsqueda de registros borrados del
//! catálogo con su fiabilidad.
//!
//! Solo lectura y tolerante a daños, a partir de la nota técnica pública de Apple TN1150 y de la
//! investigación `docs/investigacion/dmde-fase2/INV-04-hfsplus.md`. Detalle, límites y
//! tolerancias en `docs/formatos/hfsplus.md`.
//!
//! - [`header`]: cabecera con validación estricta (por defecto) o tolerante y envoltorio HFS.
//! - [`btree`]: nodos comprobados, descenso, cadena de hojas con detección de bucles, mapa.
//! - [`catalog`]: claves, carpetas, ficheros, hilos, enlaces y tallado de registros.
//! - [`fork`]: disposición de los forks, lectura y copia con el estado de cada tramo.
//! - [`decmpfs`]: atributos extendidos y compresión decmpfs.
//! - [`unicode`]: descomposición, comparación de nombres y forma visible.
//! - [`volume`]: [`HfsVolume::open`], listado, rutas, recorrido, contenido y borrados.
//!
//! Contrato común con los demás lectores: toda lectura pasa por `mr_part::sector::read_trusted`
//! (un sector ilegible nunca se interpreta), aritmética comprobada, límites explícitos, ningún
//! pánico con datos del origen y anomalías con código y gravedad.

pub mod btree;
pub mod catalog;
pub mod decmpfs;
mod decomp_table;
pub mod fork;
pub mod header;
mod read;
pub mod time;
pub mod unicode;
pub mod volume;

#[cfg(any(test, feature = "test-support"))]
pub mod testvol;

#[cfg(test)]
mod volume_tests;

pub use btree::{TreeError, TreeIssue, TreeKind};
pub use catalog::{
    CatalogEntry, DeletedInfo, EntryKind, LinkKind, ParentState, RecordOrigin, ROOT_ID,
};
pub use decmpfs::{CompressionIssue, Method};
pub use fork::{
    Chunk, CopyError, CopyPolicy, CopyReport, FileRange, ForkIssue, ForkKind, ForkLayout,
    RangeState, Recoverability,
};
pub use header::{Flavor, HeaderError, Mode, VolumeHeader};
pub use mr_common::Confidence;
pub use mr_part::Severity;
pub use time::HfsTime;
pub use volume::{
    AlternateState, Content, DeletedScan, DirListing, HeaderChoice, HeaderProbe, HeaderSource,
    HfsAnomaly, HfsVolume, ListingIssue, NoObserver, OpenOptions, Resolved, ScanObserver,
    VolumeInfo, WalkItem, WalkSummary, ORPHANS_FOLDER,
};

use thiserror::Error;

/// Error al abrir el volumen o leer algo de él. Los daños de estructuras concretas no son
/// errores: se informan como anomalías, problemas del listado o estado de los tramos.
#[derive(Debug, Error)]
pub enum HfsError {
    /// Fallo de E/S no recuperable (un sector ilegible no lo es: se informa en el resultado).
    #[error(transparent)]
    Io(#[from] mr_io::IoError),
    /// Ni la cabecera principal ni la alternativa son utilizables.
    #[error("no es un volumen HFS+/HFSX: cabecera principal {primary}; alternativa {alternate}")]
    NotHfsPlus {
        primary: HeaderProbe,
        alternate: HeaderProbe,
    },
    /// Un árbol B imprescindible no se puede usar.
    #[error("árbol {}: {error}", tree.code())]
    Tree { tree: TreeKind, error: TreeError },
    #[error("no existe {path}: no se encuentra «{component}»")]
    NotFound { path: String, component: String },
    #[error("ruta no válida «{path}»: {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("{path}: un componente intermedio no es un directorio")]
    NotADirectory { path: String },
    /// Enlace duro cuyo nodo indirecto no se encuentra: no tiene contenido conocido.
    #[error("no se encuentra el nodo indirecto {inode} del enlace duro")]
    HardLinkUnresolved { inode: u32 },
    #[error("lectura de {len} bytes (máximo {max} por petición)")]
    ReadTooLarge { len: usize, max: usize },
    /// Incoherencia interna (nunca debería ocurrir con datos del origen).
    #[error("error interno del lector HFS+: {0}")]
    Internal(&'static str),
}

impl HfsError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            HfsError::Io(_) => "io",
            HfsError::NotHfsPlus { .. } => "not_hfsplus",
            HfsError::Tree { .. } => "tree_unusable",
            HfsError::NotFound { .. } => "not_found",
            HfsError::InvalidPath { .. } => "invalid_path",
            HfsError::NotADirectory { .. } => "not_a_directory",
            HfsError::HardLinkUnresolved { .. } => "hard_link_unresolved",
            HfsError::ReadTooLarge { .. } => "read_too_large",
            HfsError::Internal(_) => "internal",
        }
    }
}
