//! Escaneo completo de MemRescue (M6, issue #83; diseño en INV-03 §8, ADR-032, detalle en
//! `docs/formatos/escaneo.md`).
//!
//! Recorre un área del origen (por defecto entero) en tramos, en orden lineal o a saltos
//! ([`plan`]), con la lectura tolerante de `mr-io` (un sector no fiable nunca es evidencia),
//! clasifica sectores de arranque, registros `FILE` e índices `INDX` de NTFS ([`ntfs`], con las
//! reglas de `mr-fs-ntfs`), compacta los registros en corridas ([`runs`]) y guarda todo en la base de
//! trabajo (`mr-store`, esquema v2) por lotes atómicos con su punto de control ([`engine`]), de modo
//! que un escaneo pausado, cancelado o interrumpido se puede consultar y (salvo cancelado) continuar
//! sin repetir trabajo confirmado. Con lo encontrado calcula candidatos de volumen agrupados por
//! geometría, con enlaces comprobados, indicadores, confianza por reglas y puntuación
//! ([`candidates`]).
//!
//! Solo lectura: nada se escribe en el origen. La reconstrucción de un volumen desde lo encontrado
//! (INV-03 §8.9) y los clasificadores de otros sistemas de archivos quedan para issues posteriores.

pub mod candidates;
pub mod db;
pub mod engine;
pub mod ntfs;
pub mod plan;
pub mod runs;

pub use candidates::{Candidate, CandidateOptions, Indicators, LinkCount};
pub use db::{Area, Counters};
pub use engine::{
    create_job, run, NoObserver, ScanObserver, ScanOptions, ScanProgress, ScanReport, ScanStatus,
    Stop, JOB_KIND,
};
pub use plan::ScanMode;

use mr_io::BlockDevice;
use mr_store::{JobState, Store};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScanError {
    #[error(transparent)]
    Store(#[from] mr_store::StoreError),
    #[error("SQLite: {0}")]
    Sql(#[from] mr_store::rusqlite::Error),
    #[error(transparent)]
    Io(#[from] mr_io::IoError),
    #[error("opciones de escaneo no válidas: {0}")]
    InvalidOptions(String),
    #[error("el trabajo {0} no es un escaneo completo")]
    NotAScan(i64),
    #[error("el trabajo está en estado {0} y no se puede continuar")]
    NotResumable(JobState),
    #[error(
        "el origen no corresponde al del escaneo: se esperaban {expected_size} bytes con sectores \
         de {expected_sector} y tiene {found_size} bytes con sectores de {found_sector}"
    )]
    SourceMismatch {
        expected_size: u64,
        expected_sector: u32,
        found_size: u64,
        found_sector: u32,
    },
    #[error("base de escaneo incoherente: {0}")]
    Corrupt(String),
}

impl ScanError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            ScanError::Store(_) | ScanError::Sql(_) => "store",
            ScanError::Io(_) => "io",
            ScanError::InvalidOptions(_) => "invalid_options",
            ScanError::NotAScan(_) => "not_a_scan",
            ScanError::NotResumable(_) => "not_resumable",
            ScanError::SourceMismatch { .. } => "source_mismatch",
            ScanError::Corrupt(_) => "corrupt",
        }
    }
}

pub type Result<T> = std::result::Result<T, ScanError>;

/// Estado guardado de un escaneo (sin leer el origen): trabajo, área, contadores y candidatos.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanSummary {
    pub job: i64,
    pub state: JobState,
    pub area: Area,
    pub counters: Counters,
    pub candidates: Vec<Candidate>,
}

/// Lee el estado guardado de un escaneo.
pub fn summary(store: &Store, job: i64) -> Result<ScanSummary> {
    let j = store.job(job)?;
    if j.kind != JOB_KIND {
        return Err(ScanError::NotAScan(job));
    }
    let conn = store.connection();
    Ok(ScanSummary {
        job,
        state: j.state,
        area: db::load_area(conn, job)?,
        counters: db::load_counters(conn, job)?,
        candidates: candidates::load(conn, job)?,
    })
}

/// Escaneos completos de la base, del más antiguo al más reciente.
pub fn scan_jobs(store: &Store) -> Result<Vec<i64>> {
    Ok(store
        .jobs()?
        .into_iter()
        .filter(|j| j.kind == JOB_KIND)
        .map(|j| j.id)
        .collect())
}

/// Recalcula los candidatos de un escaneo (p. ej. tras una pausa o con otro máximo de enlaces) con
/// lo ya confirmado, sin escanear de nuevo.
pub fn recompute_candidates(
    store: &mut Store,
    job: i64,
    dev: &dyn BlockDevice,
    opts: &CandidateOptions,
) -> Result<Vec<Candidate>> {
    let conn = store.connection();
    let area = db::load_area(conn, job)?;
    if dev.size() != area.source_size || dev.sector_size() != area.sector_size {
        return Err(ScanError::SourceMismatch {
            expected_size: area.source_size,
            expected_sector: area.sector_size,
            found_size: dev.size(),
            found_sector: dev.sector_size(),
        });
    }
    let pos = store.last_checkpoint(job)?.map_or(0, |c| c.position);
    let planner = plan::Planner::restore(
        area.mode,
        area.chunk_count,
        pos,
        db::queue(conn, job)?,
        db::coverage(conn, job)?,
    );
    candidates::compute(store, job, dev, &area, planner.covered(), opts)
}
