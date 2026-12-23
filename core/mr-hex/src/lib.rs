//! Núcleo de solo lectura del editor hexadecimal (M11, issue #98, ADR-042).
//!
//! - [`template`]: lenguaje propio de plantillas de estructura (`docs/formatos/plantillas-hex.md`),
//!   plantillas integradas (MBR, EBR, cabecera y entradas GPT, arranque NTFS/FAT/exFAT, registro
//!   FILE, nodo INDX, entradas de directorio FAT) e intérprete con campos tipados, errores con
//!   línea y columna y límites explícitos.
//! - [`pattern`]: patrones de búsqueda (texto ASCII, UTF-16LE y hexadecimal con comodines, con la
//!   sintaxis de las firmas RAW).
//! - [`special`]: reconocimiento de sectores especiales (arranque, tablas, FILE, INDX, ceros y
//!   patrón de relleno).
//! - [`search`]: búsqueda en un origen con memoria acotada, progreso, cancelación, coincidencias
//!   que cruzan los límites de lectura y respeto del mapa de validez.
//!
//! Nada aquí escribe: las plantillas y la búsqueda solo leen búferes o el origen a través del
//! lector tolerante de `mr-io`. Un byte de un sector ilegible o saltado nunca se presenta como dato
//! ([`Validity`]).

pub mod pattern;
pub mod search;
pub mod special;
pub mod template;
mod validity;

pub use pattern::{Pattern, PatternError};
pub use search::{
    search, Match, MatchKind, SearchOptions, SearchReport, SearchStatus, SearchTarget,
};
pub use special::SpecialKind;
pub use template::{builtin, Builtin, Decoded, Template, TemplateError, BUILTINS};
pub use validity::Validity;
