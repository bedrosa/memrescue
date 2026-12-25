//! Lector Ext2/3/4 (M8, issue #92): superbloque y su copia, descriptores de grupo de 32 y 64 bits,
//! inodos, árbol de extents y punteros directos e indirectos, directorios lineales y con índice
//! hash (htree), datos en línea, enlaces simbólicos, tiempos ampliados, diario jbd2 (solo se
//! detecta), entradas e inodos borrados con su recuperabilidad y lectura de ficheros con el estado
//! de cada tramo.
//!
//! Solo lectura y tolerante a daños, a partir de la documentación pública del núcleo Linux
//! (`Documentation/filesystems/ext4`) y de e2fsprogs, y de la investigación
//! `docs/investigacion/dmde-fase2/INV-04-ext.md`. Detalle, límites y tolerancias en
//! `docs/formatos/ext.md`.
//!
//! - [`superblock`]: validación estricta (por defecto) o tolerante (por petición), características.
//! - [`group`]: descriptores de grupo con su suma (crc16 o crc32c).
//! - [`inode`]: inodos, tiempos, suma y atributos en línea.
//! - [`map`]: árbol de extents y punteros indirectos.
//! - [`dir`]: entradas vivas y borradas, índice hash.
//! - [`file`]: estado por tramo, lectura y copia.
//! - [`volume`]: [`ExtVolume::open`], listado, rutas, recorrido, inodos borrados.
//!
//! Contrato común con los demás lectores: toda lectura pasa por `mr_part::sector::read_trusted`
//! (un sector ilegible nunca se interpreta), aritmética comprobada, límites explícitos, ningún
//! pánico con datos del origen y anomalías con código y gravedad.

pub mod crc;
pub mod dir;
pub mod file;
pub mod group;
pub mod inode;
pub mod map;
mod read;
pub mod superblock;
pub mod volume;

#[cfg(any(test, feature = "test-support"))]
pub mod testvol;

#[cfg(test)]
mod tests;

pub use file::{
    Chunk, CopyError, CopyPolicy, CopyReport, Extent, FileLayout, FileRange, LayoutIssue,
    RangeState, Recoverability,
};
pub use group::{GroupDesc, GroupState};
pub use inode::{ExtTime, FileType, Inode, ROOT_INO};
pub use map::{Alloc, MapIssue};
pub use mr_common::Confidence;
pub use mr_part::Severity;
pub use superblock::{SuperError, SuperMode, SuperNote, Superblock};
pub use volume::{
    name_units, BackupState, DeletedInode, DeletedScan, DirEntry, DirListing, DirProblem,
    EntryStatus, ExtAnomaly, ExtVolume, InodeRead, JournalInfo, JournalState, ListingIssue,
    NoObserver, Observer, OpenOptions, Resolved, SbProbe, SuperSource, VolumeInfo, WalkItem,
    WalkSummary,
};

use thiserror::Error;

/// Error al abrir el volumen o leer algo de él. Los daños de estructuras concretas no son
/// errores: se informan como anomalías, problemas del listado o estado de los tramos.
#[derive(Debug, Error)]
pub enum ExtError {
    /// Fallo de E/S no recuperable (un sector ilegible no lo es: se informa en el resultado).
    #[error(transparent)]
    Io(#[from] mr_io::IoError),
    /// Ni el superbloque principal ni la copia del grupo 1 son utilizables.
    #[error("no es un volumen Ext: superbloque principal: {primary}{}", backup.as_ref().map(|b| format!("; copia del grupo 1: {b}")).unwrap_or_default())]
    NotExt {
        primary: SbProbe,
        backup: Option<SbProbe>,
    },
    #[error("inodo {ino} fuera del volumen (1 a {max})")]
    InodeOutOfRange { ino: u32, max: u32 },
    #[error("no existe {path}: no se encuentra «{component}»")]
    NotFound { path: String, component: String },
    #[error("ruta no válida «{path}»: {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("{path}: un componente no es un directorio")]
    NotADirectory { path: String },
    #[error("lectura de {len} bytes (máximo {max} por petición)")]
    ReadTooLarge { len: usize, max: usize },
    /// Cancelado por el observador.
    #[error("operación cancelada")]
    Cancelled,
    /// Incoherencia interna (nunca debería ocurrir con datos del origen).
    #[error("error interno del lector Ext: {0}")]
    Internal(&'static str),
}

impl ExtError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            ExtError::Io(_) => "io",
            ExtError::NotExt { .. } => "not_ext",
            ExtError::InodeOutOfRange { .. } => "inode_out_of_range",
            ExtError::NotFound { .. } => "not_found",
            ExtError::InvalidPath { .. } => "invalid_path",
            ExtError::NotADirectory { .. } => "not_a_directory",
            ExtError::ReadTooLarge { .. } => "read_too_large",
            ExtError::Cancelled => "cancelled",
            ExtError::Internal(_) => "internal",
        }
    }
}
