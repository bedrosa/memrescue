//! Algoritmo del clonado (`docs/formatos/clonado.md`, ADR-040).
//!
//! Cada paso depende solo del registro (mapa, fase, pasada y posición), nunca del reloj ni de
//! lo que pasó antes de una interrupción: por eso una copia cortada en cualquier punto y
//! reanudada desde su registro termina con el mismo destino y el mismo mapa que una copia sin
//! cortes (para un origen determinista). Fases, en el sentido elegido salvo donde se indica:
//!
//! 1. **Copia** (`?`), pasada 1: bloques de `block_sectors` alineados a una rejilla absoluta; un
//!    bloque que falla queda **sin recortar** (`*`) con el relleno de saltados y, con
//!    `jump_sectors`, se saltan esos sectores (quedan no intentados). Pasada 2, en sentido
//!    contrario y con bloques 16 veces menores: lo que quedó sin intentar.
//! 2. **Recorte** (`*`): de cada bloque sin recortar se lee sector a sector el borde inicial (si
//!    no lo precede un ilegible) y luego el final (si no lo sigue uno) hasta el primer error; lo
//!    que queda entre dos ilegibles pasa a **sin raspar** (`/`).
//! 3. **Raspado** (`/`): cada sector sin raspar se lee una vez; los que fallan son **ilegibles**
//!    (`-`) y llevan el relleno de ilegibles.
//! 4. **Reintentos** (`-`): `retry_passes` pasadas de sentido alterno sobre los ilegibles.
//!
//! Las regiones dispersas del origen (`Allocation::Sparse`) se dan por copiadas sin leerlas ni
//! escribirlas (el destino es un fichero nuevo: ceros). Lo escrito se sincroniza antes de guardar
//! el registro, así que el registro nunca declara copiado algo que no está en el destino.

use std::io;
use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender};
use std::time::{Duration, Instant};

use mr_io::{Allocation, BlockDevice, MAX_READ_REQUEST};

use crate::log::{CloneLog, CloneOptions, Direction, Position};
use crate::map::Status;
use crate::mapfile::Phase;
use crate::{CloneError, CloneJob};

/// Destino del clonado (fichero, partes o memoria). Las escrituras son de posición absoluta en
/// la imagen; `finish` fija el tamaño final.
pub trait CloneTarget: Send {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Vacía y sincroniza con el disco todo lo escrito.
    fn sync(&mut self) -> io::Result<()>;
    /// Fija el tamaño final (`total` bytes del origen) y sincroniza.
    fn finish(&mut self, total: u64) -> io::Result<()>;
}

/// Dónde se guarda el registro (sustitución atómica de su contenido completo).
pub trait LogStore {
    fn save(&mut self, text: &str) -> io::Result<()>;
}

/// Progreso y cancelación.
pub trait CloneObserver {
    fn cancelled(&self) -> bool {
        false
    }
    fn progress(&self, _p: &CloneProgress) {}
}

/// Observador que nunca cancela y no informa.
pub struct NoObserver;
impl CloneObserver for NoObserver {}

/// Opciones de ejecución que no cambian el resultado (no se guardan en el registro).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    /// 1 = lectura y escritura en el mismo hilo; 2 = escritura en un hilo aparte con una cola de
    /// dos bloques (CL-03).
    pub threads: u8,
    /// Guardado del registro como mucho cada este tiempo (además de en cada cambio de fase, al
    /// cancelar y al terminar).
    pub checkpoint_interval: Duration,
    /// Si no es 0, guardar también cada este número de pasos (pruebas).
    pub checkpoint_steps: u64,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            threads: 1,
            checkpoint_interval: Duration::from_secs(5),
            checkpoint_steps: 0,
        }
    }
}

/// Progreso del clonado.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloneProgress {
    pub phase: Option<Phase>,
    pub pass: u32,
    /// Posición en curso (bytes).
    pub position: u64,
    pub total_bytes: u64,
    /// Bytes por estado, en el orden de [`Status::ALL`].
    pub bytes: [u64; 5],
    /// Lecturas hechas en esta ejecución y cuántas fallaron.
    pub reads: u64,
    pub read_errors: u64,
    /// Sectores copiados tras un fallo previo (recorte, raspado o reintento) en esta ejecución.
    pub recovered_sectors: u64,
    /// Pasos de esta ejecución.
    pub steps: u64,
}

impl CloneProgress {
    pub fn bytes_of(&self, s: Status) -> u64 {
        self.bytes[s as usize]
    }
}

/// Cómo terminó una ejecución.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// Todas las fases terminadas (puede haber ilegibles).
    Completed,
    /// Cancelada: el registro permite reanudar.
    Cancelled,
}

/// Resultado de una ejecución.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneSummary {
    pub status: RunStatus,
    pub progress: CloneProgress,
    /// Veces que se guardó el registro.
    pub checkpoints: u64,
}

impl CloneSummary {
    /// `true` si todo el origen está copiado (ningún sector ilegible, saltado ni sin intentar).
    pub fn complete(&self) -> bool {
        self.status == RunStatus::Completed
            && self.progress.bytes_of(Status::Finished) == self.progress.total_bytes
    }
}

/// Comprueba unas opciones para un tamaño de sector.
pub fn validate_options(o: &CloneOptions, sector_size: u32) -> Result<(), CloneError> {
    let max = (MAX_READ_REQUEST / sector_size.max(1) as usize) as u64;
    if o.block_sectors == 0 || u64::from(o.block_sectors) > max {
        return Err(CloneError::InvalidOptions(format!(
            "el bloque debe tener entre 1 y {max} sectores, no {}",
            o.block_sectors
        )));
    }
    if o.retry_passes > mr_io::resilient::MAX_RETRIES {
        return Err(CloneError::InvalidOptions(format!(
            "como mucho {} pasadas de reintento, no {}",
            mr_io::resilient::MAX_RETRIES,
            o.retry_passes
        )));
    }
    mr_io::resilient::validate_fill_patterns(o.bad_fill, o.skip_fill)
        .map_err(|e| CloneError::InvalidOptions(e.to_string()))
}

/// Posición inicial de una pasada en un sentido.
fn start_of(dir: Direction, units: u64) -> u64 {
    match dir {
        Direction::Forward => 0,
        Direction::Reverse => units,
    }
}

/// Trabajo de un paso.
#[derive(Debug, Clone, Copy)]
enum Work {
    /// Lectura por bloques de `[a, b)` en la fase de copia.
    Copy { a: u64, b: u64, failed_pos: u64 },
    /// Lectura de un único sector (recorte, raspado, reintento).
    One { u: u64 },
    /// Marcar `[a, b)` como sin raspar (recorte entre dos ilegibles).
    NonScraped { a: u64, b: u64 },
}

enum Next {
    Work(Work, u64),
    Moved(Position),
    Done,
}

enum Msg {
    Write(u64, Vec<u8>),
    Sync(Sender<io::Result<()>>),
    Finish(u64, Sender<io::Result<()>>),
}

enum Writer<'t> {
    Direct(&'t mut dyn CloneTarget),
    Threaded(SyncSender<Msg>),
}

fn writer_gone() -> CloneError {
    CloneError::Target(io::Error::other(
        "el hilo de escritura terminó inesperadamente",
    ))
}

impl Writer<'_> {
    fn write(&mut self, off: u64, data: &[u8]) -> Result<(), CloneError> {
        match self {
            Writer::Direct(t) => t.write_at(off, data).map_err(CloneError::Target),
            Writer::Threaded(tx) => tx
                .send(Msg::Write(off, data.to_vec()))
                .map_err(|_| writer_gone()),
        }
    }

    fn roundtrip(&mut self, f: impl FnOnce(Sender<io::Result<()>>) -> Msg) -> io::Result<()> {
        let Writer::Threaded(tx) = self else {
            unreachable!()
        };
        let (rtx, rrx) = std::sync::mpsc::channel();
        tx.send(f(rtx))
            .map_err(|_| io::Error::other("hilo de escritura terminado"))?;
        rrx.recv()
            .map_err(|_| io::Error::other("hilo de escritura terminado"))?
    }

    fn sync(&mut self) -> Result<(), CloneError> {
        match self {
            Writer::Direct(t) => t.sync(),
            Writer::Threaded(_) => self.roundtrip(Msg::Sync),
        }
        .map_err(CloneError::Target)
    }

    fn finish(&mut self, total: u64) -> Result<(), CloneError> {
        match self {
            Writer::Direct(t) => t.finish(total),
            Writer::Threaded(_) => self.roundtrip(|r| Msg::Finish(total, r)),
        }
        .map_err(CloneError::Target)
    }
}

/// Hilo de escritura: aplica las escrituras en orden; el primer error se guarda y se devuelve en
/// la siguiente sincronización (las escrituras posteriores se descartan).
fn writer_loop(target: &mut dyn CloneTarget, rx: Receiver<Msg>) {
    let mut failed: Option<io::Error> = None;
    for m in rx {
        match m {
            Msg::Write(off, data) => {
                if failed.is_none() {
                    if let Err(e) = target.write_at(off, &data) {
                        failed = Some(e);
                    }
                }
            }
            Msg::Sync(r) => {
                let res = match failed.take() {
                    Some(e) => Err(e),
                    None => target.sync(),
                };
                let _ = r.send(res);
            }
            Msg::Finish(total, r) => {
                let res = match failed.take() {
                    Some(e) => Err(e),
                    None => target.finish(total),
                };
                let _ = r.send(res);
            }
        }
    }
}

/// Subtramos `[x, y)` de `[a, b)` con datos (`true`) o dispersos (`false`). Si la consulta
/// falla o es incoherente, todo se trata como datos (nunca se supone disperso).
fn allocation(src: &dyn BlockDevice, a: u64, b: u64) -> Vec<(u64, u64, bool)> {
    let full = src.sector_count().min(b);
    let mut out = Vec::new();
    if a < full {
        let runs = src.allocation(a, full - a).ok().filter(|r| {
            let mut next = a;
            for &(s, c, _) in r {
                if s != next || c == 0 {
                    return false;
                }
                next = s.saturating_add(c);
            }
            next == full
        });
        match runs {
            Some(runs) => {
                for (s, c, kind) in runs {
                    out.push((s, s + c, kind == Allocation::Data));
                }
            }
            None => out.push((a, full, true)),
        }
    }
    if full.max(a) < b {
        out.push((full.max(a), b, true));
    }
    out
}

/// Sectores por consulta de asignación en [`min_written_len`] (memoria acotada).
const ALLOCATION_WINDOW: u64 = 1 << 16;

/// Ver [`crate::CloneJob::min_written_len`]. Recorre el mapa desde el final de `[start, end)`.
pub(crate) fn min_written_len(log: &CloneLog, src: &dyn BlockDevice, start: u64, end: u64) -> u64 {
    let g = log.geometry;
    let ss = u64::from(g.sector_size);
    let first = start / ss;
    let mut top = end.div_ceil(ss).min(g.units());
    while top > first {
        // Tramo escrito más alto por debajo de `top`.
        let Some((s, e)) = Status::ALL
            .into_iter()
            .filter(|&st| st != Status::NonTried)
            .filter_map(|st| log.map.next_backward(top, st))
            .max_by_key(|&(_, e)| e)
        else {
            return 0;
        };
        let e = e.min(top);
        let s = s.max(first).max(e.saturating_sub(ALLOCATION_WINDOW));
        if s >= e {
            return 0;
        }
        if let Some(&(_, y, _)) = allocation(src, s, e).iter().rev().find(|r| r.2) {
            return g.offset(y).min(end).saturating_sub(start);
        }
        top = s;
    }
    0
}

struct Engine<'a, 'w> {
    log: &'a mut CloneLog,
    src: &'a dyn BlockDevice,
    w: Writer<'w>,
    store: &'a mut dyn LogStore,
    obs: &'a dyn CloneObserver,
    opts: &'a RunOptions,
    buf: Vec<u8>,
    progress: CloneProgress,
    checkpoints: u64,
    since_save: u64,
    last_save: Instant,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl<'a, 'w> Engine<'a, 'w> {
    fn new(
        log: &'a mut CloneLog,
        src: &'a dyn BlockDevice,
        w: Writer<'w>,
        store: &'a mut dyn LogStore,
        obs: &'a dyn CloneObserver,
        opts: &'a RunOptions,
    ) -> Self {
        let mut e = Engine {
            log,
            src,
            w,
            store,
            obs,
            opts,
            buf: Vec::new(),
            progress: CloneProgress::default(),
            checkpoints: 0,
            since_save: 0,
            last_save: Instant::now(),
        };
        e.update_progress();
        e
    }

    fn units(&self) -> u64 {
        self.log.geometry.units()
    }

    fn update_progress(&mut self) {
        let g = self.log.geometry;
        let p = &mut self.progress;
        p.phase = Some(self.log.position.phase);
        p.pass = self.log.position.pass;
        p.position = g.offset(self.log.position.pos);
        p.total_bytes = g.size;
        for s in Status::ALL {
            p.bytes[s as usize] = g.bytes(&self.log.map, s);
        }
    }

    fn checkpoint(&mut self) -> Result<(), CloneError> {
        self.w.sync()?;
        let text = self.log.render(now_secs(), true);
        self.store.save(&text).map_err(CloneError::LogSave)?;
        self.checkpoints += 1;
        self.since_save = 0;
        self.last_save = Instant::now();
        Ok(())
    }

    fn maybe_checkpoint(&mut self) -> Result<(), CloneError> {
        let by_steps =
            self.opts.checkpoint_steps > 0 && self.since_save >= self.opts.checkpoint_steps;
        if by_steps || self.last_save.elapsed() >= self.opts.checkpoint_interval {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Decide el siguiente paso a partir del registro.
    fn next(&self) -> Next {
        let log = &*self.log;
        let p = log.position;
        let map = &log.map;
        let units = self.units();
        let dir = log.current_direction();
        let base = log.options.direction;
        let find = |st: Status| match dir {
            Direction::Forward => map.next_forward(p.pos, st),
            Direction::Reverse => map.next_backward(p.pos, st),
        };
        let moved = |phase: Phase, pass: u32, d: Direction| {
            Next::Moved(Position {
                phase,
                pass,
                pos: start_of(d, units),
            })
        };
        let finished = || {
            Next::Moved(Position {
                phase: Phase::Finished,
                pass: 1,
                pos: 0,
            })
        };
        let after_scrape = || {
            if log.options.retry_passes > 0 && map.count(Status::Bad) > 0 {
                moved(Phase::Retrying, 1, base)
            } else {
                finished()
            }
        };
        match p.phase {
            Phase::Copying => match find(Status::NonTried) {
                Some((s, e)) => {
                    let bs = u64::from(log.options.block_sectors);
                    let block = if p.pass <= 1 { bs } else { (bs / 16).max(1) };
                    let jump = if p.pass <= 1 {
                        log.options.jump_sectors
                    } else {
                        0
                    };
                    let (a, b, next, failed) = match dir {
                        Direction::Forward => {
                            let b = e.min((s / block).saturating_add(1).saturating_mul(block));
                            (s, b, b, b.saturating_add(jump).min(units))
                        }
                        Direction::Reverse => {
                            let a = s.max((e - 1) / block * block);
                            (a, e, a, a.saturating_sub(jump))
                        }
                    };
                    Next::Work(
                        Work::Copy {
                            a,
                            b,
                            failed_pos: failed,
                        },
                        next,
                    )
                }
                None if p.pass <= 1 => moved(Phase::Copying, 2, base.opposite()),
                None => moved(Phase::Trimming, 1, base),
            },
            Phase::Trimming => match find(Status::NonTrimmed) {
                Some((s, e)) => {
                    let keep = match dir {
                        Direction::Forward => s,
                        Direction::Reverse => e,
                    };
                    let work = if map.status_before(s) != Some(Status::Bad) {
                        Work::One { u: s }
                    } else if map.status_after(e) != Some(Status::Bad) {
                        Work::One { u: e - 1 }
                    } else {
                        Work::NonScraped { a: s, b: e }
                    };
                    Next::Work(work, keep)
                }
                None => moved(Phase::Scraping, 1, base),
            },
            Phase::Scraping | Phase::Retrying => {
                if p.phase == Phase::Retrying && p.pass > log.options.retry_passes {
                    return finished();
                }
                let st = if p.phase == Phase::Scraping {
                    Status::NonScraped
                } else {
                    Status::Bad
                };
                match find(st) {
                    Some((s, e)) => match dir {
                        Direction::Forward => Next::Work(Work::One { u: s }, s + 1),
                        Direction::Reverse => Next::Work(Work::One { u: e - 1 }, e - 1),
                    },
                    None if p.phase == Phase::Scraping => after_scrape(),
                    None if p.pass < log.options.retry_passes => {
                        let d = if (p.pass + 1).is_multiple_of(2) {
                            base.opposite()
                        } else {
                            base
                        };
                        moved(Phase::Retrying, p.pass + 1, d)
                    }
                    None => finished(),
                }
            }
            Phase::Finished => Next::Done,
            // El registro nunca contiene otras fases (se rechazan al leerlo).
            Phase::Sweeping | Phase::Filling | Phase::Generating => finished(),
        }
    }

    /// Lee `[a, b)` (unidades) en `self.buf`.
    fn read(&mut self, a: u64, b: u64) -> bool {
        let (off, len) = self.log.geometry.span(a, b);
        let len = len as usize;
        if self.buf.len() < len {
            self.buf.resize(len, 0);
        }
        self.progress.reads += 1;
        let ok = self.src.read_at(off, &mut self.buf[..len]).is_ok();
        if !ok {
            self.progress.read_errors += 1;
        }
        ok
    }

    fn write_data(&mut self, a: u64, b: u64) -> Result<(), CloneError> {
        let (off, len) = self.log.geometry.span(a, b);
        let data = std::mem::take(&mut self.buf);
        let r = self.w.write(off, &data[..len as usize]);
        self.buf = data;
        r
    }

    fn write_fill(&mut self, a: u64, b: u64, pattern: [u8; 4]) -> Result<(), CloneError> {
        let (off, len) = self.log.geometry.span(a, b);
        let fill: Vec<u8> = pattern.iter().copied().cycle().take(len as usize).collect();
        self.w.write(off, &fill)
    }

    fn execute(&mut self, w: Work) -> Result<Option<u64>, CloneError> {
        match w {
            Work::Copy { a, b, failed_pos } => {
                let mut failed = false;
                for (x, y, data) in allocation(self.src, a, b) {
                    if !data {
                        self.log.map.set(x, y, Status::Finished)?;
                    } else if self.read(x, y) {
                        self.write_data(x, y)?;
                        self.log.map.set(x, y, Status::Finished)?;
                    } else {
                        let fill = self.log.options.skip_fill;
                        self.write_fill(x, y, fill)?;
                        self.log.map.set(x, y, Status::NonTrimmed)?;
                        failed = true;
                    }
                }
                Ok(failed.then_some(failed_pos))
            }
            Work::One { u } => {
                if self.read(u, u + 1) {
                    self.write_data(u, u + 1)?;
                    self.log.map.set(u, u + 1, Status::Finished)?;
                    self.progress.recovered_sectors += 1;
                } else if self.log.map.status_at(u) != Some(Status::Bad) {
                    let fill = self.log.options.bad_fill;
                    self.write_fill(u, u + 1, fill)?;
                    self.log.map.set(u, u + 1, Status::Bad)?;
                }
                Ok(None)
            }
            Work::NonScraped { a, b } => {
                self.log.map.set(a, b, Status::NonScraped)?;
                Ok(None)
            }
        }
    }

    fn drive(&mut self) -> Result<RunStatus, CloneError> {
        loop {
            if self.obs.cancelled() {
                self.update_progress();
                self.w.finish(self.log.geometry.size)?;
                self.log.finalized = true;
                self.checkpoint()?;
                return Ok(RunStatus::Cancelled);
            }
            match self.next() {
                Next::Done => break,
                Next::Moved(p) => {
                    self.log.position = p;
                    self.checkpoint()?;
                }
                Next::Work(w, pos) => {
                    let jumped = self.execute(w)?;
                    self.log.position.pos = jumped.unwrap_or(pos);
                    self.progress.steps += 1;
                    self.since_save += 1;
                    self.update_progress();
                    self.obs.progress(&self.progress);
                    self.maybe_checkpoint()?;
                }
            }
        }
        self.w.finish(self.log.geometry.size)?;
        self.log.finalized = true;
        self.update_progress();
        self.checkpoint()?;
        self.obs.progress(&self.progress);
        Ok(RunStatus::Completed)
    }
}

/// Ejecuta (o reanuda) el clonado de `job` leyendo de `src` y escribiendo en `target`. El
/// registro se guarda en `store` periódicamente, en cada cambio de fase, al cancelar y al
/// terminar. Un error deja el último registro guardado como punto de reanudación.
pub fn run(
    job: &mut CloneJob,
    src: &dyn BlockDevice,
    target: &mut dyn CloneTarget,
    store: &mut dyn LogStore,
    obs: &dyn CloneObserver,
    opts: &RunOptions,
) -> Result<CloneSummary, CloneError> {
    let g = job.log.geometry;
    if src.size() != g.size || src.sector_size() != g.sector_size {
        return Err(CloneError::Mismatch(format!(
            "el origen tiene {} bytes y sectores de {} B; el registro espera {} bytes y sectores de \
             {} B",
            src.size(),
            src.sector_size(),
            g.size,
            g.sector_size
        )));
    }
    validate_options(&job.log.options, g.sector_size)?;
    if !(1..=2).contains(&opts.threads) {
        return Err(CloneError::InvalidOptions(format!(
            "hilos: 1 o 2, no {}",
            opts.threads
        )));
    }
    let summary = |e: &mut Engine, status: Result<RunStatus, CloneError>| {
        status.map(|st| CloneSummary {
            status: st,
            progress: e.progress.clone(),
            checkpoints: e.checkpoints,
        })
    };
    if opts.threads == 1 {
        let mut e = Engine::new(&mut job.log, src, Writer::Direct(target), store, obs, opts);
        let r = e.drive();
        return summary(&mut e, r);
    }
    std::thread::scope(|s| {
        let (tx, rx) = sync_channel::<Msg>(2);
        let h = s.spawn(move || writer_loop(target, rx));
        let mut e = Engine::new(&mut job.log, src, Writer::Threaded(tx), store, obs, opts);
        let r = e.drive();
        let r = summary(&mut e, r);
        drop(e);
        if h.join().is_err() {
            return Err(writer_gone());
        }
        r
    })
}
