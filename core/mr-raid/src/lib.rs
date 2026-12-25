//! RAID virtual de **solo lectura** (M5, issue #82): un [`RaidDevice`] compone miembros ya abiertos
//! (`mr_io::BlockDevice`: imágenes RAW, contenedores de `mr-image`, rangos u otros RAID) en un
//! dispositivo de bloques que se abre como cualquier origen (particiones, NTFS, visor, hashes).
//!
//! Diseño en `docs/investigacion/dmde-fase2/INV-03b-raid.md` §6 y §7, formato del fichero de
//! configuración en `docs/formatos/raid.md` y decisiones en ADR-031.
//!
//! - Niveles: RAID-0, RAID-1, RAID-4, RAID-5 (cuatro rotaciones, `parity-first`/`parity-last` y
//!   paridad retrasada «delay»), RAID-6 (P + Q en GF(2^8), convención de Q de md o posicional de
//!   DDF), JBOD y rotación personalizada (tabla con datos, P, Q y celdas sin uso).
//! - Mapeo por tabla de rotación compilada ([`table::RotationTable`]): lógico → (miembro, bloque).
//! - Por miembro: desplazamiento y tamaño en sectores (vista `RangeView`), miembro ausente (NULL) y
//!   miembro truncado (lo que falta son borrados, nunca ceros).
//! - Reconstrucción en lectura ([`RaidDevice`]): un sector de un miembro ausente, ilegible o
//!   truncado se reconstruye con XOR (P) o con P y Q (hasta dos borrados por fila en RAID-6) solo si
//!   todas las entradas son fiables; si no, la lectura falla con `IoError::Read` y el lector
//!   tolerante lo marca `Unreadable` con el patrón de relleno: lo no reconstruible nunca es dato.
//! - Verificación de paridad como diagnóstico ([`verify::verify_parity`]): filas incoherentes y,
//!   en RAID-6, el miembro discrepante (Anvin §4). Nunca corrige nada.
//! - Configuración guardada y cargada en TOML versionado con validación ([`RaidConfig`]).
//!
//! Todo es de solo lectura: ningún miembro se escribe nunca.

pub mod config;
mod device;
pub mod gf;
pub mod table;
pub mod toml;
pub mod verify;

pub use config::{MemberSpec, RaidConfig, CONFIG_FORMAT, CONFIG_VERSION};
pub use device::{RaidDevice, RaidStats, MAX_SEGMENT_BYTES, MAX_WORKING_BYTES};
pub use table::{Cell, RotationTable};
pub use verify::{verify_parity, ParityOptions, ParityReport, RowIssue, Suspect};

use thiserror::Error;

/// Error de configuración o de E/S al construir el RAID.
#[derive(Debug, Error)]
pub enum RaidError {
    /// Parámetros incoherentes o fichero de configuración no válido.
    #[error("configuración de RAID no válida: {0}")]
    Config(String),
    #[error(transparent)]
    Io(#[from] mr_io::IoError),
}

/// Nivel del array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    Raid0,
    Raid1,
    Raid4,
    Raid5,
    Raid6,
    /// Concatenación de los miembros en orden (JBOD/Spanned).
    Jbod,
    /// Rotación personalizada (tabla de `RaidConfig::custom_table`).
    Custom,
}

impl Level {
    pub const ALL: [Level; 7] = [
        Level::Raid0,
        Level::Raid1,
        Level::Raid4,
        Level::Raid5,
        Level::Raid6,
        Level::Jbod,
        Level::Custom,
    ];

    /// Nombre estable (fichero de configuración, CLI, JSON).
    pub fn name(self) -> &'static str {
        match self {
            Level::Raid0 => "raid0",
            Level::Raid1 => "raid1",
            Level::Raid4 => "raid4",
            Level::Raid5 => "raid5",
            Level::Raid6 => "raid6",
            Level::Jbod => "jbod",
            Level::Custom => "custom",
        }
    }

    /// Nombre legible.
    pub fn label(self) -> &'static str {
        match self {
            Level::Raid0 => "RAID-0",
            Level::Raid1 => "RAID-1",
            Level::Raid4 => "RAID-4",
            Level::Raid5 => "RAID-5",
            Level::Raid6 => "RAID-6",
            Level::Jbod => "JBOD",
            Level::Custom => "RAID con rotación personalizada",
        }
    }

    pub fn parse(s: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|l| l.name() == s)
    }
}

/// Disposición de la paridad en RAID-4/5/6 (nombres de md; equivalencias con los de otras
/// herramientas en `docs/formatos/raid.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Layout {
    /// «backward»: paridad desde el último miembro hacia atrás; datos desde el miembro 0.
    LeftAsymmetric,
    /// «forward»: paridad desde el miembro 0 hacia delante; datos desde el miembro 0.
    RightAsymmetric,
    /// «backward dynamic»: paridad hacia atrás; datos desde el miembro siguiente a la paridad
    /// (la habitual del RAID-5 software de Linux y de Windows).
    LeftSymmetric,
    /// «forward dynamic»: paridad hacia delante; datos desde el miembro siguiente a la paridad.
    RightSymmetric,
    /// Paridad fija en el primer miembro (P y Q en los dos primeros en RAID-6).
    ParityFirst,
    /// Paridad fija en el último miembro (RAID-4 clásico; P y Q en los dos últimos en RAID-6).
    ParityLast,
}

impl Layout {
    pub const ALL: [Layout; 6] = [
        Layout::LeftAsymmetric,
        Layout::RightAsymmetric,
        Layout::LeftSymmetric,
        Layout::RightSymmetric,
        Layout::ParityFirst,
        Layout::ParityLast,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Layout::LeftAsymmetric => "left-asymmetric",
            Layout::RightAsymmetric => "right-asymmetric",
            Layout::LeftSymmetric => "left-symmetric",
            Layout::RightSymmetric => "right-symmetric",
            Layout::ParityFirst => "parity-first",
            Layout::ParityLast => "parity-last",
        }
    }

    pub fn parse(s: &str) -> Option<Layout> {
        Layout::ALL.into_iter().find(|l| l.name() == s)
    }
}

/// Convención de los coeficientes de Q.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QOrder {
    /// md: `g^i` con `i` = orden del dato recorriendo los miembros desde el siguiente a Q.
    Md,
    /// DDF: `g^m` con `m` = posición física del miembro.
    Position,
}

impl QOrder {
    pub fn name(self) -> &'static str {
        match self {
            QOrder::Md => "md",
            QOrder::Position => "position",
        }
    }

    pub fn parse(s: &str) -> Option<QOrder> {
        [QOrder::Md, QOrder::Position]
            .into_iter()
            .find(|q| q.name() == s)
    }
}
