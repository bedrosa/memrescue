//! Escaneo completo (#83, ADR-032) sobre `mr_scan`: tarea con progreso en tramos, pausa y
//! cancelación cooperativas, base de escaneo persistente (la base de trabajo de `mr-store`) y
//! continuación de un escaneo pausado o interrumpido.
//!
//! [`scan`] es síncrona (CLI); [`start_scan_task`] la lanza en segundo plano con
//! [`ScanTask::pause`] (confirma el lote, deja el trabajo en `paused` y la tarea termina con el
//! resultado parcial) y [`ScanTask::cancel`] (confirma, `cancelled`, resultado parcial: la tarea
//! termina en `Cancelled` con resultado). Los errores de `mr_scan` se convierten a los de la API sin
//! variantes nuevas (`Store`, `Io` o `InvalidArgument`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mr_scan::{
    CandidateOptions, ScanError, ScanObserver, ScanOptions, ScanProgress, ScanReport, ScanStatus,
    ScanSummary, Stop,
};
use mr_store::Store;

use crate::task::{Task, TaskContext, TaskState};
use crate::{ApiError, Result, Source};

impl From<ScanError> for ApiError {
    fn from(e: ScanError) -> Self {
        match e {
            ScanError::Store(s) => ApiError::Store(s),
            ScanError::Sql(s) => ApiError::Store(mr_store::StoreError::Sql(s)),
            ScanError::Io(io) => ApiError::Io(io),
            other => ApiError::InvalidArgument(other.to_string()),
        }
    }
}

/// Petición de escaneo: base de trabajo, escaneo nuevo u otro que se continúa, y opciones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRequest {
    /// Base de trabajo (se crea si no existe); es el registro del escaneo.
    pub db: PathBuf,
    /// Trabajo que se continúa (pausado o interrumpido); `None` = escaneo nuevo con `options`.
    pub resume: Option<i64>,
    pub options: ScanOptions,
    pub candidates: CandidateOptions,
    /// Pausar tras procesar este número de tramos en esta ejecución.
    pub pause_after_chunks: Option<u64>,
}

impl ScanRequest {
    pub fn new(db: impl Into<PathBuf>) -> Self {
        ScanRequest {
            db: db.into(),
            resume: None,
            options: ScanOptions::default(),
            candidates: CandidateOptions::default(),
            pause_after_chunks: None,
        }
    }
}

#[derive(Default)]
struct Control {
    pause: AtomicBool,
    progress: Mutex<Option<ScanProgress>>,
}

struct Observer<'a> {
    ctx: &'a TaskContext,
    control: Option<&'a Control>,
    pause_after: Option<u64>,
    seen: std::cell::Cell<u64>,
}

impl ScanObserver for Observer<'_> {
    fn stop(&self) -> Option<Stop> {
        if self.ctx.is_cancelled() {
            return Some(Stop::Cancel);
        }
        let asked = self
            .control
            .is_some_and(|c| c.pause.load(Ordering::Relaxed));
        let reached = self.pause_after.is_some_and(|n| self.seen.get() >= n);
        (asked || reached).then_some(Stop::Pause)
    }

    fn progress(&self, p: &ScanProgress) {
        self.seen.set(p.chunks_this_run);
        self.ctx.set_total(p.chunks_total);
        self.ctx.set_done(p.chunks_done);
        if let Some(c) = self.control {
            *c.progress.lock().unwrap_or_else(|e| e.into_inner()) = Some(*p);
        }
    }
}

fn source_path(src: &Source) -> String {
    let i = src.info();
    match i.range {
        Some((a, n)) => format!("{} [LBA {a} + {n}]", i.path.display()),
        None => i.path.display().to_string(),
    }
}

fn run_scan(
    src: &Source,
    req: &ScanRequest,
    ctx: &TaskContext,
    control: Option<&Control>,
) -> Result<ScanReport> {
    let mut store = Store::open(&req.db)?;
    let job = match req.resume {
        Some(j) => j,
        None => mr_scan::create_job(&mut store, src.as_ref(), &source_path(src), &req.options)?,
    };
    let obs = Observer {
        ctx,
        control,
        pause_after: req.pause_after_chunks,
        seen: std::cell::Cell::new(0),
    };
    let r = mr_scan::run(&mut store, job, src.as_ref(), &obs, &req.candidates)?;
    if r.status == ScanStatus::Cancelled {
        ctx.finish_cancelled_with_result();
    }
    Ok(r)
}

/// Escaneo síncrono (o continuación de uno pausado o interrumpido).
pub fn scan(src: &Source, req: &ScanRequest, ctx: &TaskContext) -> Result<ScanReport> {
    run_scan(src, req, ctx, None)
}

/// Escaneo en segundo plano.
pub struct ScanTask {
    task: Arc<Task<ScanReport>>,
    control: Arc<Control>,
}

impl ScanTask {
    pub fn task(&self) -> &Arc<Task<ScanReport>> {
        &self.task
    }

    pub fn state(&self) -> TaskState {
        self.task.state()
    }

    /// Último progreso recibido (tramos cubiertos, hallazgos, sectores no fiables).
    pub fn progress(&self) -> Option<ScanProgress> {
        *self
            .control
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Pide la pausa: se confirma el lote en curso y el trabajo queda en `paused`.
    pub fn pause(&self) {
        self.control.pause.store(true, Ordering::Relaxed);
    }

    /// Pide la cancelación: se confirma el lote en curso y el trabajo queda en `cancelled`.
    pub fn cancel(&self) {
        self.task.cancel();
    }

    pub fn wait(&self) -> Result<ScanReport> {
        self.task.wait()
    }
}

/// Lanza el escaneo. Las opciones de un escaneo nuevo se comprueban antes de lanzarlo.
pub fn start_scan_task(src: Source, req: ScanRequest) -> Result<ScanTask> {
    if req.resume.is_none() {
        req.options.area(src.as_ref(), "")?;
    }
    let control = Arc::new(Control::default());
    let c = Arc::clone(&control);
    let task = Task::spawn(move |ctx| run_scan(&src, &req, ctx, Some(&c)))?;
    Ok(ScanTask { task, control })
}

/// Estado guardado de un escaneo de la base `db` (el último si `job` es `None`), sin leer el
/// origen.
pub fn scan_summary(db: &Path, job: Option<i64>) -> Result<ScanSummary> {
    let store = Store::open(db)?;
    let job = match job {
        Some(j) => j,
        None => *mr_scan::scan_jobs(&store)?
            .last()
            .ok_or_else(|| ApiError::InvalidArgument("la base no tiene escaneos".into()))?,
    };
    Ok(mr_scan::summary(&store, job)?)
}

/// Recalcula los candidatos de un escaneo con lo ya confirmado (sin escanear de nuevo).
pub fn scan_recompute(
    src: &Source,
    db: &Path,
    job: i64,
    opts: &CandidateOptions,
) -> Result<Vec<mr_scan::Candidate>> {
    let mut store = Store::open(db)?;
    Ok(mr_scan::recompute_candidates(
        &mut store,
        job,
        src.as_ref(),
        opts,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ntfs_image(dir: &Path) -> PathBuf {
        // Volumen sintético de `mr-fs-ntfs` (1 MiB) a 3 MiB + 5 sectores de una imagen de 8 MiB.
        let v = mr_fs_ntfs::testvol::Synth::new(8);
        let mut img = vec![0u8; 8 << 20];
        let at = (3 << 20) + 5 * 512;
        img[at..at + v.image.len()].copy_from_slice(&v.image);
        let p = dir.join("disco.img");
        std::fs::write(&p, img).unwrap();
        p
    }

    #[test]
    fn scan_pause_resume_and_summary() {
        let dir = tempfile::tempdir().unwrap();
        let src = crate::open_source(ntfs_image(dir.path()), 0).unwrap();
        let db = dir.path().join("escaneo.mrdb");
        let mut req = ScanRequest::new(&db);
        req.pause_after_chunks = Some(3);
        let r = scan(&src, &req, &TaskContext::detached()).unwrap();
        assert_eq!(r.status, ScanStatus::Paused);
        let s = scan_summary(&db, None).unwrap();
        assert_eq!(s.state, mr_store::JobState::Paused);
        assert_eq!(s.counters.chunks_done, 3);
        req.resume = Some(r.job);
        req.pause_after_chunks = None;
        let task = start_scan_task(Arc::clone(&src), req).unwrap();
        let done = task.wait().unwrap();
        assert_eq!(done.status, ScanStatus::Complete);
        assert_eq!(task.state(), TaskState::Completed);
        assert_eq!(task.progress().unwrap().chunks_done, 8);
        // El volumen sintético tiene arranque, copia y MFT en dos fragmentos.
        let c = done
            .candidates
            .iter()
            .find(|c| c.start_byte == (3 << 20) + 5 * 512)
            .expect("candidato del volumen");
        assert_eq!(c.cluster_size, 4096);
        assert_eq!(c.indicators.primary, mr_part::search::Check::Yes);
        let again = scan_recompute(&src, &db, r.job, &CandidateOptions::default()).unwrap();
        assert_eq!(again, done.candidates);
    }

    #[test]
    fn cancel_task_keeps_partial_result() {
        let dir = tempfile::tempdir().unwrap();
        let src = crate::open_source(ntfs_image(dir.path()), 0).unwrap();
        let db = dir.path().join("c.mrdb");
        let mut req = ScanRequest::new(&db);
        req.options.chunk_bytes = 4096;
        req.options.commit_chunks = 1;
        let task = start_scan_task(src, req).unwrap();
        task.cancel();
        let r = task.wait().unwrap();
        assert_eq!(r.status, ScanStatus::Cancelled);
        assert_eq!(task.state(), TaskState::Cancelled);
        assert_eq!(
            scan_summary(&db, Some(r.job)).unwrap().state,
            mr_store::JobState::Cancelled
        );
    }

    #[test]
    fn errors_map_to_api_errors() {
        let dir = tempfile::tempdir().unwrap();
        let src = crate::open_source(ntfs_image(dir.path()), 0).unwrap();
        let mut req = ScanRequest::new(dir.path().join("e.mrdb"));
        req.options.chunk_bytes = 1000;
        assert!(matches!(
            start_scan_task(Arc::clone(&src), req.clone()),
            Err(ApiError::InvalidArgument(_))
        ));
        req.options = ScanOptions::default();
        req.resume = Some(42);
        assert!(matches!(
            scan(&src, &req, &TaskContext::detached()),
            Err(ApiError::InvalidArgument(_))
        ));
    }
}
