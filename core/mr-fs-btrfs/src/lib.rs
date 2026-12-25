//! Lector Btrfs de un solo dispositivo (M8, issue #95): superbloque y copias, mapeo de chunks
//! (single y DUP; RAID1/1C3/1C4 por la copia local), árbol de raíces y raíces de respaldo, árboles
//! de ficheros, subvolúmenes e instantáneas, inodos, directorios, extents en línea, normales,
//! reservados y comprimidos con zlib, y checksums de nodos y datos (CRC-32C, xxHash64, SHA-256).
//!
//! Solo lectura y tolerante a daños, a partir de la documentación pública de Btrfs y de la
//! investigación `docs/investigacion/dmde-fase2/INV-04-btrfs.md`. Detalle, límites y tolerancias
//! en `docs/formatos/btrfs.md`.
//!
//! - [`superblock`]: superbloque, copias, raíces de respaldo y matriz de chunks del sistema.
//! - [`chunk`]: chunks, perfiles y mapeo lógico a físico.
//! - [`node`]: claves, cabeceras, hojas y nodos internos.
//! - [`tree`]: lectura comprobada de nodos (copias, caché, modo estricto o tolerante) y recorridos.
//! - [`items`]: inodos, referencias, entradas de directorio, extents, raíces.
//! - [`volume`]: [`BtrfsVolume::open`], subvolúmenes, listados, rutas y recorrido.
//! - [`file`]: disposición, lectura y copia con el estado de cada tramo.
//! - [`compress`], [`csum`]: descompresión y checksums.
//!
//! Contrato común con los demás lectores: toda lectura pasa por `mr_part::sector::read_trusted`
//! (un sector ilegible nunca se interpreta ni se entrega como dato), aritmética comprobada,
//! límites explícitos de memoria y profundidad, ningún pánico con datos del origen y anomalías
//! con código y gravedad.

pub mod chunk;
pub mod compress;
pub mod csum;
pub mod file;
pub mod items;
pub mod node;
mod read;
pub mod superblock;
pub mod tree;
pub mod volume;

#[cfg(any(test, feature = "test-support"))]
pub mod testvol;

#[cfg(test)]
mod tests;

pub use chunk::{Chunk, Profile};
pub use csum::CsumType;
pub use file::{
    Chunk as FileChunk, CopyError, CopyPolicy, CopyReport, Extent, FileLayout, FileRange,
    LayoutIssue, RangeState, DEFAULT_FILL,
};
pub use items::{Compression, FileType, InodeItem, RootItem, Timespec};
pub use mr_common::Confidence;
pub use mr_part::Severity;
pub use node::{Key, Trust};
pub use superblock::{BackupRoot, Superblock};
pub use tree::{Mode, NodeIssue, NodeProblem, TreeRoot, WalkOutcome};
pub use volume::{
    BtrfsAnomaly, BtrfsVolume, DirEntry, DirListing, DirProblem, EntryIssue, EntryTarget, Inode,
    InodeId, OpenOptions, Resolved, RootChoice, RootSource, Subvolume, SubvolumeList, SuperChoice,
    SuperProbe, SuperState, VolumeInfo, WalkItem, WalkLimits, WalkSummary,
};

use thiserror::Error;

/// Error al abrir el volumen o leer algo de él. Los daños de estructuras concretas no son
/// errores: se informan como anomalías, problemas de los recorridos o estado de los tramos.
#[derive(Debug, Error)]
pub enum BtrfsError {
    /// Fallo de E/S no recuperable (un sector ilegible no lo es: se informa en el resultado).
    #[error(transparent)]
    Io(#[from] mr_io::IoError),
    /// Ninguna copia del superbloque es utilizable en el modo pedido.
    #[error("no es un volumen Btrfs utilizable: {}", probes.iter().map(|p| p.to_string()).collect::<Vec<_>>().join("; "))]
    NotBtrfs { probes: Vec<SuperProbe> },
    #[error("la copia {index} del superbloque no es utilizable: {reason}")]
    SuperCopyUnusable { index: usize, reason: String },
    #[error("el árbol de raíces no se puede leer: {}", issues.iter().map(|i| i.to_string()).collect::<Vec<_>>().join("; "))]
    RootTreeUnreadable { issues: Vec<NodeIssue> },
    #[error("no hay raíz de respaldo de la generación {0}")]
    GenerationNotFound(u64),
    #[error("no existe el subvolumen {0} (o su raíz no se puede leer)")]
    SubvolumeNotFound(u64),
    #[error("el inodo {ino} del subvolumen {tree} no existe o no se puede leer")]
    InodeUnavailable { tree: u64, ino: u64 },
    #[error("no existe {path}: no se encuentra «{component}»")]
    NotFound { path: String, component: String },
    #[error("ruta no válida «{path}»: {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("{path}: un componente intermedio no es un directorio")]
    NotADirectory { path: String },
    #[error("lectura de {len} bytes (máximo {max} por petición)")]
    ReadTooLarge { len: usize, max: usize },
    /// Incoherencia interna (nunca debería ocurrir con datos del origen).
    #[error("error interno del lector Btrfs: {0}")]
    Internal(&'static str),
}

impl BtrfsError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            BtrfsError::Io(_) => "io",
            BtrfsError::NotBtrfs { .. } => "not_btrfs",
            BtrfsError::SuperCopyUnusable { .. } => "super_copy_unusable",
            BtrfsError::RootTreeUnreadable { .. } => "root_tree_unreadable",
            BtrfsError::GenerationNotFound(_) => "generation_not_found",
            BtrfsError::SubvolumeNotFound(_) => "subvolume_not_found",
            BtrfsError::InodeUnavailable { .. } => "inode_unavailable",
            BtrfsError::NotFound { .. } => "not_found",
            BtrfsError::InvalidPath { .. } => "invalid_path",
            BtrfsError::NotADirectory { .. } => "not_a_directory",
            BtrfsError::ReadTooLarge { .. } => "read_too_large",
            BtrfsError::Internal(_) => "internal",
        }
    }
}
