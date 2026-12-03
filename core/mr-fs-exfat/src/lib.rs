//! Lector exFAT de solo lectura (M8, issue #86, ADR-035) a partir de la especificación pública de
//! Microsoft (*exFAT file system specification*) y de la investigación INV-04
//! (`docs/investigacion/dmde-fase2/INV-04-exfat.md`). Detalle en `docs/formatos/exfat.md`.
//!
//! - [`boot`]: sector de arranque, sectores extendidos y suma de la región de arranque.
//! - [`volume`]: [`ExfatVolume::open`] en modo estricto o tolerante: región principal o copia,
//!   FAT activa, bitmap de asignación, tabla de mayúsculas, etiqueta y GUID, con anomalías tipadas.
//! - [`alloc`]: FAT y bitmap leídos por páginas (memoria acotada).
//! - [`layout`]: clústeres de un fichero (`NoFatChain` o cadena FAT con detección exacta de
//!   repeticiones; enlaces de borrados como no verificados).
//! - [`dir`]: conjuntos de entradas con `SetChecksum`, vivos y borrados (bit `InUse` a 0), rutas y
//!   árbol cancelable.
//! - [`data`]: lectura de ficheros con el estado de cada tramo (datos, más allá de
//!   `ValidDataLength`, no verificado, posiblemente sobrescrito, ilegible, sin mapa, fuera del
//!   origen) y recuperabilidad de los borrados sin leer datos.
//! - [`upcase`] y [`time`]: tabla de mayúsculas, `NameHash` y marcas de tiempo.
//!
//! Contrato común con `mr-fs-ntfs`: toda lectura pasa por `mr_part::sector::read_trusted` (un
//! sector ilegible nunca se interpreta), aritmética comprobada, límites explícitos, ningún pánico
//! con datos del origen y confianza (`mr_common::Confidence`) en lugar de aceptar o rechazar.

pub mod alloc;
pub mod boot;
pub mod data;
pub mod dir;
pub mod layout;
mod read;
pub mod time;
pub mod upcase;
pub mod volume;

#[cfg(any(test, feature = "test-support"))]
pub mod testimg;
#[cfg(test)]
mod tests;

pub use alloc::Alloc;
pub use boot::{BootError, BootNote, BootSector};
pub use data::{
    Assessment, ByteRange, Chunk, CopyError, CopyReport, FileContent, RangeState, Recoverability,
};
pub use dir::{
    DirAnomaly, DirEntry, DirListing, EntryIssue, SetChecksum, Target, Tree, TreeItem,
    TreeObserver, TreeOptions, TreeStatus,
};
pub use layout::{ChainIssue, Extent, ExtentKind, Layout};
pub use mr_common::Confidence;
pub use mr_part::Severity;
pub use time::Timestamp;
pub use volume::{
    BootSource, ExfatAnomaly, ExfatVolume, OpenMode, OpenOptions, RegionProbe, VolumeInfo,
};

use thiserror::Error;

/// Error al abrir un volumen o al leer una estructura. Los daños de estructuras concretas no son
/// errores: se informan como anomalías o como estado de cada tramo.
#[derive(Debug, Error)]
pub enum ExfatError {
    /// Fallo de E/S no recuperable (no un sector ilegible: esos se informan en el resultado).
    #[error(transparent)]
    Io(#[from] mr_io::IoError),
    /// Ni la región de arranque principal ni la copia son válidas.
    #[error("no es un volumen exFAT utilizable: región principal: {main}; copia: {backup}{}", if *.tolerant_possible { " (con el modo tolerante se puede abrir ignorando la suma de la región de arranque)" } else { "" })]
    NotExfat {
        main: RegionProbe,
        backup: RegionProbe,
        /// Alguna de las dos tiene un sector de arranque válido y solo falla la suma.
        tolerant_possible: bool,
    },
    /// Volumen TexFAT (dos FAT y dos bitmaps): detectado, no admitido.
    #[error("volumen TexFAT (NumberOfFats = {number_of_fats}, ActiveFat = {active_fat}): la segunda FAT y el segundo bitmap no se admiten")]
    TexFatUnsupported { number_of_fats: u8, active_fat: u8 },
    /// En modo estricto falta una estructura crítica del directorio raíz o no es válida.
    #[error("estructura crítica no utilizable en modo estricto: {0} (el modo tolerante abre el volumen sin ella y lo informa)")]
    CriticalStructure(ExfatAnomaly),
    /// Ruta no encontrada.
    #[error("no existe {path}: no se encuentra «{component}»")]
    NotFound { path: String, component: String },
    /// Ruta mal formada.
    #[error("ruta no válida «{path}»: {reason}")]
    InvalidPath { path: String, reason: String },
    /// Se esperaba un directorio.
    #[error("«{0}» no es un directorio")]
    NotADirectory(String),
    /// Tamaño imposible para el volumen: el contenido no se lee.
    #[error("tamaño declarado {data_length} mayor que el montículo de clústeres ({heap_bytes} bytes): el contenido no se lee")]
    ImplausibleSize { data_length: u64, heap_bytes: u64 },
    /// Lectura mayor que el máximo por petición.
    #[error("lectura de {len} bytes (máximo {max} por petición)")]
    ReadTooLarge { len: usize, max: usize },
}

impl ExfatError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            ExfatError::Io(_) => "io",
            ExfatError::NotExfat { .. } => "not_exfat",
            ExfatError::TexFatUnsupported { .. } => "texfat_unsupported",
            ExfatError::CriticalStructure(a) => a.code(),
            ExfatError::NotFound { .. } => "not_found",
            ExfatError::InvalidPath { .. } => "invalid_path",
            ExfatError::NotADirectory(_) => "not_a_directory",
            ExfatError::ImplausibleSize { .. } => "implausible_size",
            ExfatError::ReadTooLarge { .. } => "read_too_large",
        }
    }
}
