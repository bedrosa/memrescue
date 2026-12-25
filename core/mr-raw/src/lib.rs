//! Búsqueda RAW por firmas de MemRescue (issue #84, INV-02 §7, ADR-009 y ADR-033).
//!
//! - [`pattern`]: sintaxis propia de patrones (bytes, máscaras `valor/máscara`, comodines `??`,
//!   saltos `{n,m}`, texto con o sin mayúsculas, rangos `[aa-bb]`) con errores tipados y la
//!   fuerza de cada firma en bits fijos (§7.6).
//! - [`library`]: biblioteca de tipos declarada en ficheros propios (subconjunto de TOML,
//!   [`config`]); la integrada (`firmas/integradas.toml`) sale de especificaciones públicas.
//! - [`matcher`]: emparejador con tabla por sonda, desplazamiento variable y descarte de
//!   aciertos sobre bytes no fiables.
//! - [`scan`]: barrido con granularidad (sector, clúster, byte), memoria acotada, progreso,
//!   cancelación y decisión del tamaño (estructura, campo, pie, siguiente firma, máximo).
//! - Calculadores (`calc`): JPEG, PNG, GIF, PDF, ZIP (OOXML y ODF), OLE/CFB, ISO BMFF
//!   (MP4/MOV) y RIFF (AVI, WAV, WebP).
//!
//! Detalle del formato de las firmas y de los resultados: `docs/formatos/raw.md`.

mod calc;
pub mod config;
pub mod library;
pub mod matcher;
pub mod pages;
pub mod pattern;
#[cfg(test)]
mod regression_tests;
pub mod result;
pub mod scan;
#[cfg(test)]
mod scan_tests;

pub use library::{Calculator, Category, FileType, Library, LoadError, LoadErrorKind};
pub use pattern::{Pattern, PatternError};
pub use result::{finding_name, DataState, EndMark, Finding, SizeSource};
pub use scan::{
    scan, Granularity, NoObserver, ScanError, ScanObserver, ScanOptions, ScanProgress, ScanReport,
    ScanStats, ScanStatus,
};
