//! Motor del escaneo (INV-03 §8.3, §8.6, §8.10 y §8.11): recorre los tramos que entrega el
//! planificador, los lee con la lectura tolerante (mapa de validez), los clasifica, compacta los
//! hallazgos en corridas y confirma cada lote en la base junto con su punto de control.
//!
//! - **Transacción por lote**: hallazgos, sectores no fiables, cobertura, cola de expansión,
//!   contadores y punto de control se confirman juntos; la base nunca dice «cubierto» sin sus
//!   hallazgos ni al revés. Tras un cierre abrupto se repite como mucho el lote en curso.
//! - **Pausa y cancelación**: el observador se consulta antes de cada lectura; al pararse se confirma
//!   el lote y el trabajo pasa a `paused` (se puede continuar) o `cancelled` (definitivo). En los dos
//!   casos los candidatos se calculan con lo cubierto y son presentables.
//! - **Memoria acotada**: un búfer de `tramo + solape`, el mapa de bits de cobertura, la cola de
//!   expansión (≤ 4096) y los hallazgos de un lote, nada que crezca con el origen.

use mr_io::resilient::{read_range, OnError, ReadPolicy, MAX_RETRIES};
use mr_io::{Allocation, BlockDevice, SectorState, MAX_READ_REQUEST};
use mr_store::{checkpoint_in, JobState, Store};

use crate::candidates::{self, Candidate, CandidateOptions};
use crate::db::{self, Area, Counters};
use crate::ntfs::{classify, Hits, Window, OVERLAP};
use crate::plan::{Origin, Planner, ScanMode, MAX_BITMAP_BYTES};
use crate::runs::{Aggregator, Run, RunKind};
use crate::{Result, ScanError};

/// Tipo de trabajo de `mr-store`.
pub const JOB_KIND: &str = "full_scan";
/// Tamaño de tramo por defecto (unidad de cobertura).
pub const DEFAULT_CHUNK_BYTES: u64 = 1 << 20;
/// Tramo máximo (el búfer de lectura es tramo + solape y no supera `MAX_READ_REQUEST`).
pub const MAX_CHUNK_BYTES: u64 = 32 << 20;
/// Tramos por transacción por defecto.
pub const DEFAULT_COMMIT_CHUNKS: u32 = 32;
pub const MAX_COMMIT_CHUNKS: u32 = 4096;
/// Límites de filas por defecto (INV-03 §8.5).
pub const DEFAULT_MAX_RUNS: u64 = 10_000_000;
pub const DEFAULT_MAX_SINGLETONS: u64 = 1_000_000;
/// Corridas abiertas en memoria por lote: al superarlas se confirma el lote antes de tiempo.
pub const MAX_OPEN_RUNS: usize = 4096;

/// Opciones de un escaneo nuevo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanOptions {
    /// Primer byte del área (múltiplo del sector del origen).
    pub start_byte: u64,
    /// Bytes del área (`None` = hasta el último sector completo).
    pub length: Option<u64>,
    /// Tamaño de tramo (múltiplo del sector y de 512; crece si el mapa de bits superase 16 MiB).
    pub chunk_bytes: u64,
    pub mode: ScanMode,
    /// Reintentos por sector de la lectura tolerante.
    pub retries: u32,
    /// Tramos por transacción.
    pub commit_chunks: u32,
    pub max_runs: u64,
    pub max_singletons: u64,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            start_byte: 0,
            length: None,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
            mode: ScanMode::Jump,
            retries: 1,
            commit_chunks: DEFAULT_COMMIT_CHUNKS,
            max_runs: DEFAULT_MAX_RUNS,
            max_singletons: DEFAULT_MAX_SINGLETONS,
        }
    }
}

impl ScanOptions {
    /// Comprueba las opciones contra el origen y calcula el área.
    pub fn area(&self, dev: &dyn BlockDevice, source_path: &str) -> Result<Area> {
        let bad = |m: &str| Err(ScanError::InvalidOptions(m.to_string()));
        let ss = u64::from(dev.sector_size());
        let dev_end = dev.sector_count() * ss;
        if self.chunk_bytes < ss.max(512)
            || !self.chunk_bytes.is_multiple_of(ss)
            || !self.chunk_bytes.is_multiple_of(512)
            || self.chunk_bytes > MAX_CHUNK_BYTES
        {
            return bad("el tramo debe ser múltiplo del sector (y de 512) y no superar 32 MiB");
        }
        if !self.start_byte.is_multiple_of(ss) || self.start_byte >= dev_end {
            return bad(
                "el inicio del área debe ser múltiplo del sector y estar dentro del origen",
            );
        }
        let end =
            match self.length {
                None => dev_end,
                Some(l) => match self.start_byte.checked_add(l) {
                    Some(e) if l > 0 && e <= dev_end && e.is_multiple_of(ss) => e,
                    _ => return bad(
                        "la longitud del área debe ser un múltiplo del sector dentro del origen",
                    ),
                },
            };
        if self.retries > MAX_RETRIES {
            return bad("los reintentos no pueden superar 100");
        }
        if !(1..=MAX_COMMIT_CHUNKS).contains(&self.commit_chunks) {
            return bad("los tramos por lote deben estar entre 1 y 4096");
        }
        if self.max_runs == 0 || self.max_singletons == 0 {
            return bad("los límites de filas deben ser mayores que 0");
        }
        let mut chunk = self.chunk_bytes;
        while (end - self.start_byte).div_ceil(chunk).div_ceil(8) > MAX_BITMAP_BYTES {
            chunk *= 2;
        }
        Ok(Area {
            start_byte: self.start_byte,
            end_byte: end,
            chunk_bytes: chunk,
            chunk_count: (end - self.start_byte).div_ceil(chunk),
            mode: self.mode,
            families: "ntfs".into(),
            retries: self.retries,
            commit_chunks: self.commit_chunks,
            max_runs: self.max_runs,
            max_singletons: self.max_singletons,
            source_path: source_path.to_string(),
            source_size: dev.size(),
            sector_size: dev.sector_size(),
        })
    }
}

/// Parada pedida por el observador.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Confirmar y dejar el trabajo en pausa (se puede continuar).
    Pause,
    /// Confirmar y cancelar (definitivo; los resultados parciales siguen siendo válidos).
    Cancel,
}

/// Progreso tras cada tramo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanProgress {
    pub chunks_done: u64,
    pub chunks_total: u64,
    /// Tramos procesados en esta ejecución (sin los ya cubiertos al reanudar).
    pub chunks_this_run: u64,
    pub bytes_read: u64,
    pub files: u64,
    pub boots: u64,
    pub indx: u64,
    pub unreliable_sectors: u64,
}

/// Observador: parada (consultada antes de cada lectura) y progreso.
pub trait ScanObserver {
    fn stop(&self) -> Option<Stop> {
        None
    }
    fn progress(&self, _p: &ScanProgress) {}
}

/// Observador que no para ni informa.
pub struct NoObserver;

impl ScanObserver for NoObserver {}

/// Estado final de una ejecución.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanStatus {
    Complete,
    Paused,
    Cancelled,
}

impl ScanStatus {
    pub fn code(self) -> &'static str {
        match self {
            ScanStatus::Complete => "complete",
            ScanStatus::Paused => "paused",
            ScanStatus::Cancelled => "cancelled",
        }
    }
}

/// Resultado de una ejecución.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanReport {
    pub job: i64,
    pub status: ScanStatus,
    pub area: Area,
    pub counters: Counters,
    pub candidates: Vec<Candidate>,
}

/// Crea un trabajo de escaneo (estado `pending`) con su área y la huella del origen.
pub fn create_job(
    store: &mut Store,
    dev: &dyn BlockDevice,
    source_path: &str,
    opts: &ScanOptions,
) -> Result<i64> {
    let area = opts.area(dev, source_path)?;
    let params = format!(
        "{{\"start_byte\":{},\"end_byte\":{},\"chunk_bytes\":{},\"mode\":\"{}\",\"families\":\"ntfs\",\"retries\":{},\"commit_chunks\":{}}}",
        area.start_byte,
        area.end_byte,
        area.chunk_bytes,
        area.mode.code(),
        area.retries,
        area.commit_chunks
    );
    let tx = store.immediate()?;
    tx.execute(
        "INSERT INTO sources (kind, path, size_bytes, sector_size) VALUES ('image', ?1, ?2, ?3)",
        mr_store::rusqlite::params![
            source_path,
            mr_store::to_i64(dev.size())?,
            dev.sector_size()
        ],
    )?;
    let src = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO jobs (kind, source_id, state, params_json, progress_total)
         VALUES (?1, ?2, 'pending', ?3, ?4)",
        mr_store::rusqlite::params![JOB_KIND, src, params, mr_store::to_i64(area.chunk_count)?],
    )?;
    let job = tx.last_insert_rowid();
    db::insert_area(&tx, job, &area)?;
    tx.commit()?;
    Ok(job)
}

/// Lote pendiente de confirmar.
#[derive(Default)]
struct Batch {
    agg: Aggregator,
    hits: Hits,
    unreliable: Vec<(u64, u64, SectorState)>,
    expanded: Vec<u64>,
    chunks: u32,
    /// Registros válidos y dañados del lote (van a corridas, no se guardan uno a uno).
    files: u64,
    bad: u64,
}

/// Resultado de leer y clasificar un tramo.
struct ChunkOutcome {
    sparse: bool,
    bytes_read: u64,
    untrusted: bool,
    touches_start: bool,
    touches_end: bool,
}

/// Ejecuta (o continúa) el escaneo `job` sobre `dev` hasta terminar o hasta que el observador lo
/// pare. El origen debe tener el mismo tamaño y sector que al crear el trabajo.
pub fn run(
    store: &mut Store,
    job: i64,
    dev: &dyn BlockDevice,
    observer: &dyn ScanObserver,
    cand: &CandidateOptions,
) -> Result<ScanReport> {
    let area = db::load_area(store.connection(), job)?;
    if dev.size() != area.source_size || dev.sector_size() != area.sector_size {
        return Err(ScanError::SourceMismatch {
            expected_size: area.source_size,
            expected_sector: area.sector_size,
            found_size: dev.size(),
            found_sector: dev.sector_size(),
        });
    }
    let state = store.job(job)?.state;
    match state {
        JobState::Pending | JobState::Paused | JobState::Interrupted => {
            store.set_state(job, JobState::Running, None)?
        }
        other => return Err(ScanError::NotResumable(other)),
    }
    let r = run_loop(store, job, dev, observer, cand, &area);
    if r.is_err() {
        // Se puede continuar desde el último punto de control.
        let _ = store.set_state(job, JobState::Interrupted, None);
    }
    r
}

fn run_loop(
    store: &mut Store,
    job: i64,
    dev: &dyn BlockDevice,
    observer: &dyn ScanObserver,
    cand: &CandidateOptions,
    area: &Area,
) -> Result<ScanReport> {
    let conn = store.connection();
    let pos = store.last_checkpoint(job)?.map_or(0, |c| c.position);
    let mut planner = Planner::restore(
        area.mode,
        area.chunk_count,
        pos,
        db::queue(conn, job)?,
        db::coverage(conn, job)?,
    );
    let mut counters = db::load_counters(conn, job)?;
    let ss = dev.sector_size() as usize;
    let cap = area.chunk_bytes as usize + OVERLAP as usize;
    debug_assert!(cap <= MAX_READ_REQUEST);
    let mut buf = vec![0u8; cap];
    let mut states: Vec<SectorState> = Vec::with_capacity(cap / ss);
    let mut batch = Batch::default();
    let mut this_run = 0u64;
    let status = loop {
        if let Some(stop) = observer.stop() {
            commit(store, job, area, &planner, &mut batch, &mut counters)?;
            break match stop {
                Stop::Pause => ScanStatus::Paused,
                Stop::Cancel => ScanStatus::Cancelled,
            };
        }
        let Some((chunk, origin)) = planner.next() else {
            commit(store, job, area, &planner, &mut batch, &mut counters)?;
            break ScanStatus::Complete;
        };
        let out = scan_chunk(dev, area, chunk, &mut buf, &mut states, &mut batch)?;
        planner.mark(chunk);
        if origin == Origin::Expansion {
            batch.expanded.push(chunk);
        }
        if area.mode == ScanMode::Jump {
            if out.touches_start && chunk > 0 {
                planner.enqueue(chunk - 1);
            }
            if out.touches_end {
                planner.enqueue(chunk + 1);
            }
        }
        counters.chunks_sparse += u64::from(out.sparse);
        counters.chunks_unreliable += u64::from(out.untrusted);
        counters.bytes_read += out.bytes_read;
        batch.chunks += 1;
        this_run += 1;
        observer.progress(&ScanProgress {
            chunks_done: planner.covered().count(),
            chunks_total: area.chunk_count,
            chunks_this_run: this_run,
            bytes_read: counters.bytes_read,
            files: counters.hits_file + batch.files,
            boots: counters.hits_boot + batch.hits.boots.len() as u64,
            indx: counters.hits_indx + batch.hits.indx.len() as u64,
            unreliable_sectors: counters.sectors_unreadable + counters.sectors_skipped,
        });
        if batch.chunks >= area.commit_chunks || batch.agg.len() > MAX_OPEN_RUNS {
            commit(store, job, area, &planner, &mut batch, &mut counters)?;
        }
    };
    let candidates = candidates::compute(store, job, dev, area, planner.covered(), cand)?;
    let valid = candidates.iter().filter(|c| c.is_valid()).count();
    let result = format!(
        "{{\"status\":\"{}\",\"chunks_done\":{},\"chunks_total\":{},\"candidates\":{},\"valid\":{},\"limit_reached\":{}}}",
        status.code(),
        planner.covered().count(),
        area.chunk_count,
        candidates.len(),
        valid,
        counters.limit_reached
    );
    match status {
        ScanStatus::Complete => store.complete(job, &result)?,
        ScanStatus::Paused => store.set_state(job, JobState::Paused, None)?,
        ScanStatus::Cancelled => {
            store.connection().execute(
                "UPDATE jobs SET result_json = ?2 WHERE id = ?1",
                mr_store::rusqlite::params![job, result],
            )?;
            store.set_state(job, JobState::Cancelled, None)?
        }
    }
    Ok(ScanReport {
        job,
        status,
        area: area.clone(),
        counters,
        candidates,
    })
}

/// Lee y clasifica el tramo `chunk`, acumulando en el lote.
fn scan_chunk(
    dev: &dyn BlockDevice,
    area: &Area,
    chunk: u64,
    buf: &mut [u8],
    states: &mut Vec<SectorState>,
    batch: &mut Batch,
) -> Result<ChunkOutcome> {
    let ss = u64::from(dev.sector_size());
    let start = area.start_byte + chunk * area.chunk_bytes;
    let own = area.chunk_bytes.min(area.end_byte - start);
    let lba = start / ss;
    let own_sectors = own / ss;
    let total = dev.sector_count();
    let overlap_sectors = (OVERLAP / ss).min(total - (lba + own_sectors));
    let count = own_sectors + overlap_sectors;
    let mut out = ChunkOutcome {
        sparse: false,
        bytes_read: 0,
        untrusted: false,
        touches_start: false,
        touches_end: false,
    };
    // Un tramo entero disperso se da por cubierto sin leerlo (ceros legítimos, sin estructuras).
    if let Ok(runs) = dev.allocation(lba, own_sectors) {
        if runs.iter().all(|r| r.2 == Allocation::Sparse) {
            out.sparse = true;
            return Ok(out);
        }
    }
    states.clear();
    let mut filled = 0usize;
    let policy = ReadPolicy {
        chunk_sectors: u32::try_from(count).unwrap_or(u32::MAX),
        retries: area.retries,
        on_error: OnError::FillAndContinue,
        ..ReadPolicy::default()
    };
    read_range(
        dev,
        lba,
        count,
        &policy,
        |_, d, s| {
            buf[filled..filled + d.len()].copy_from_slice(d);
            filled += d.len();
            states.extend_from_slice(s);
            Ok(())
        },
        |_, _| true,
    )?;
    // Sectores no fiables propios del tramo (el solape pertenece al tramo siguiente).
    let mut i = 0usize;
    let own_n = own_sectors as usize;
    while i < own_n {
        let st = states[i];
        let mut j = i + 1;
        while j < own_n && states[j] == st {
            j += 1;
        }
        if !st.is_trustworthy() {
            batch.unreliable.push((lba + i as u64, (j - i) as u64, st));
            out.untrusted = true;
        }
        if st != SectorState::Sparse {
            out.bytes_read += (j - i) as u64 * ss;
        }
        i = j;
    }
    let mut hits = Hits::default();
    classify(
        &Window {
            buf: &buf[..filled],
            states,
            sector_size: ss as usize,
            base: start,
            own: own as usize,
        },
        &mut hits,
    );
    let end = start + own;
    for f in &hits.files {
        let rs = u64::from(f.record_size);
        out.touches_start |= f.pos < start + rs;
        out.touches_end |= f.pos + 2 * rs > end;
        let mut r = Run::single(RunKind::File, f.record_size, f.anchor(), f.number);
        r.in_use = u64::from(f.in_use);
        r.dirs = u64::from(f.dir);
        r.lsn_min = f.lsn;
        r.lsn_max = f.lsn;
        batch.agg.add(r);
    }
    for b in &hits.bad {
        batch.agg.add(Run::single(
            RunKind::FileBad,
            b.record_size,
            b.anchor(),
            b.number,
        ));
    }
    batch.files += hits.files.len() as u64;
    batch.bad += hits.bad.len() as u64;
    let h = &mut batch.hits;
    h.unverifiable += hits.unverifiable;
    h.boots.extend(hits.boots);
    h.meta.extend(hits.meta);
    h.indx.extend(hits.indx);
    Ok(out)
}

/// Confirma el lote con su punto de control en una sola transacción.
fn commit(
    store: &mut Store,
    job: i64,
    area: &Area,
    planner: &Planner,
    batch: &mut Batch,
    c: &mut Counters,
) -> Result<()> {
    let tx = store.immediate()?;
    for r in batch.agg.drain() {
        db::merge_run(&tx, job, &r, c, area.max_runs)?;
    }
    let h = std::mem::take(&mut batch.hits);
    c.hits_file += batch.files;
    c.hits_file_bad += batch.bad;
    c.hits_boot += h.boots.len() as u64;
    c.hits_indx += h.indx.len() as u64;
    c.hits_unverifiable += h.unverifiable;
    for b in &h.boots {
        db::insert_boot(&tx, job, b, c, area.max_singletons)?;
    }
    for m in &h.meta {
        db::insert_meta(&tx, job, m, c, area.max_singletons)?;
    }
    for x in &h.indx {
        db::insert_indx(&tx, job, x, c, area.max_singletons)?;
    }
    for &(lba, n, st) in &batch.unreliable {
        let code = match st {
            SectorState::Skipped => {
                c.sectors_skipped += n;
                "skipped"
            }
            _ => {
                c.sectors_unreadable += n;
                "unreadable"
            }
        };
        db::add_unreliable(&tx, job, lba, n, code)?;
    }
    batch.expanded.sort_unstable();
    let mut k = 0;
    while k < batch.expanded.len() {
        let a = batch.expanded[k];
        let mut b = a + 1;
        k += 1;
        while k < batch.expanded.len() && batch.expanded[k] == b {
            b += 1;
            k += 1;
        }
        db::add_coverage(&tx, job, a, b)?;
    }
    db::replace_queue(&tx, job, planner.queue())?;
    c.chunks_done = planner.covered().count();
    db::store_counters(&tx, job, c)?;
    let state = format!(
        "{{\"queue\":{},\"chunks_done\":{}}}",
        planner.queue().count(),
        c.chunks_done
    );
    checkpoint_in(&tx, job, planner.position(), c.chunks_done, &state)?;
    tx.commit()?;
    *batch = Batch::default();
    Ok(())
}
