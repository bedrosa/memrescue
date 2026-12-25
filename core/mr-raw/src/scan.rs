//! Barrido RAW (INV-02 §7.4, §7.5, §7.6, §7.10, §7.11 y §7.12).
//!
//! Un solo barrido secuencial por páginas ([`crate::pages`]) alimenta el emparejador; los
//! aciertos pasan a una cola y se resuelven **en orden** en cuanto se puede decidir su tamaño:
//!
//! 1. Un acierto que empieza dentro de un resultado de final verificado, o de la parte coherente y
//!    contigua de otro, no genera un resultado independiente (§7.6); con la opción `embedded` se
//!    registra como hijo si su propio calculador lo mide entero dentro del padre. Un tamaño sin
//!    verificar (campo, cajas saltadas, recorte, siguiente firma) no oculta nada: lo validado
//!    dentro de él se registra igualmente.
//! 2. El calculador del tipo valida y mide (§7.5). Rechazado → descartado (o `invalido` con
//!    `keep_invalid`).
//! 3. Si el tamaño depende de lo que viene detrás (pie, siguiente firma, máximo, estructura rota
//!    o ilegible), se espera a que el barrido encuentre el **límite**: el siguiente acierto
//!    validado que sea fiable o cuyo final esté verificado (§7.6: una firma no fiable sin
//!    confirmar nunca cierra un fichero), o a que el barrido pase el horizonte del tipo. Un JPEG
//!    no cierra un PDF (sus imágenes lo son) ni una caja ISO BMFF cierra el fichero al que
//!    pertenece.
//!
//! La memoria queda acotada: páginas en caché (32 MiB por defecto), aciertos validados que esperan
//! detrás de un límite (los rechazados se descartan al examinarlos; al llegar a `max_pending` el
//! que espera se cierra sin verificar) y resultados (con un máximo configurable).

use crate::calc::{self, Calc, Halt, Win};
use crate::library::{Calculator, Category, FileType, FooterRule, Library};
use crate::matcher::{Hit, MatchStats, Matcher};
use crate::pages::{Pages, Stop, DEFAULT_CACHE_PAGES, DEFAULT_PAGE_BYTES};
use crate::pattern::Pattern;
use crate::result::{finding_name, DataState, EndMark, Finding, SizeSource};
use mr_io::resilient::ReadPolicy;
use mr_io::{BlockDevice, IoError};
use std::collections::VecDeque;
use thiserror::Error;

/// Dónde puede empezar un fichero (§7.4). Calculadores y pies trabajan siempre a nivel de byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Granularity {
    /// Cada sector del origen (por defecto).
    Sector,
    /// Cada clúster: `size` bytes desde `origin` (desplazamiento del clúster 0 en el origen).
    Cluster { size: u64, origin: u64 },
    /// Cada byte (ficheros incrustados o no alineados; más lento y con más aciertos falsos).
    Byte,
}

impl Granularity {
    pub fn name(self) -> &'static str {
        match self {
            Granularity::Sector => "sector",
            Granularity::Cluster { .. } => "cluster",
            Granularity::Byte => "byte",
        }
    }
}

/// Opciones del barrido.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub granularity: Granularity,
    /// Política de lectura (reintentos, salto, rellenos); se fuerza `FillAndContinue`.
    pub read_policy: ReadPolicy,
    /// Registrar también los aciertos que el validador rechaza (marcados `invalido`; no cierran
    /// ni contienen otros resultados).
    pub keep_invalid: bool,
    /// Registrar como hijos los aciertos validados dentro de otro resultado (§7.7).
    pub embedded: bool,
    /// Máximo de resultados (al alcanzarlo el barrido se detiene: estado `LimitReached`).
    pub max_findings: usize,
    /// Máximo de aciertos en espera de un límite: al superarlo, el primero se cierra donde llegó
    /// el barrido (sin verificar, `interrumpido`).
    pub max_pending: usize,
    pub page_bytes: usize,
    pub cache_pages: usize,
}

impl Default for ScanOptions {
    fn default() -> Self {
        ScanOptions {
            granularity: Granularity::Sector,
            read_policy: ReadPolicy::default(),
            keep_invalid: false,
            embedded: false,
            max_findings: 1_000_000,
            max_pending: 1 << 18,
            page_bytes: DEFAULT_PAGE_BYTES,
            cache_pages: DEFAULT_CACHE_PAGES,
        }
    }
}

/// Progreso del barrido.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanProgress {
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub hits: u64,
    pub findings: u64,
    pub pending: u64,
    pub unverifiable_starts: u64,
}

/// Cancelación y progreso del barrido.
pub trait ScanObserver {
    fn cancelled(&self) -> bool {
        false
    }
    fn progress(&self, _p: &ScanProgress) {}
}

/// Observador nulo.
pub struct NoObserver;
impl ScanObserver for NoObserver {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanStatus {
    Complete,
    Cancelled,
    /// Se alcanzó `max_findings`.
    LimitReached,
}

impl ScanStatus {
    pub fn name(self) -> &'static str {
        match self {
            ScanStatus::Complete => "completo",
            ScanStatus::Cancelled => "cancelado",
            ScanStatus::LimitReached => "limite_de_resultados",
        }
    }
}

/// Estadísticas del barrido.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub area_bytes: u64,
    /// Bytes barridos (inicio del área hasta donde llegó el barrido).
    pub bytes_scanned: u64,
    pub hits: u64,
    /// Aciertos rechazados por el validador del tipo o por `tamano_min`.
    pub rejected: u64,
    /// Aciertos dentro de otro resultado (no independientes).
    pub inside_other: u64,
    /// Aciertos no fiables cuyo primer bloque no se pudo leer (no se pueden confirmar).
    pub unverifiable_hits: u64,
    /// Aciertos sin decidir al cancelar.
    pub not_sized: u64,
    /// Resultados cerrados sin buscar más su límite por llenarse la cola (`max_pending`).
    pub forced: u64,
    /// Inicios candidatos en sectores no fiables.
    pub unverifiable_starts: u64,
    /// Coincidencias de cabecera descartadas por tocar bytes no fiables.
    pub untrusted_matches: u64,
    /// Sectores no fiables vistos.
    pub untrusted_sectors: u64,
    /// El registro de sectores no fiables se desbordó (estados `no_determinado`).
    pub untrusted_map_truncated: bool,
    /// Páginas leídas del origen (incluye relecturas tras expulsarlas de la caché).
    pub page_loads: u64,
}

/// Resultado del barrido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanReport {
    pub status: ScanStatus,
    pub granularity: Granularity,
    pub findings: Vec<Finding>,
    pub stats: ScanStats,
}

#[derive(Debug, Error)]
pub enum ScanError {
    #[error(transparent)]
    Io(#[from] IoError),
    #[error("opciones no válidas: {0}")]
    Options(String),
}

/// Análisis de un acierto (calculador, campo de tamaño o nada).
#[derive(Debug, Clone)]
struct Analysis {
    calc: Calc,
    class: Option<(&'static str, Category)>,
    /// Bytes desde el inicio recorridos sin saltos: lo que hay dentro pertenece al fichero aunque
    /// su final no se verifique (0 en los formatos cuyo recorrido salta contenido sin mirarlo).
    coherent: u64,
    /// Final declarado (relativo) del elemento en el que se rompió la estructura.
    declared: Option<u64>,
    /// Byte no fiable (absoluto) que impide verificar el final.
    unreadable: Option<u64>,
}

impl Analysis {
    fn of(calc: Calc) -> Self {
        Analysis {
            calc,
            class: None,
            coherent: 0,
            declared: None,
            unreadable: None,
        }
    }
}

/// Acierto ya analizado que espera a decidirse.
struct Pending {
    hit: Hit,
    analysis: Analysis,
}

/// Búsqueda del límite del primer acierto en espera; se reanuda donde quedó al llegar más páginas.
struct Search {
    head: (u64, usize),
    /// Siguiente elemento de `strong` por mirar.
    next: usize,
    /// Cajas del propio fichero, si es ISO BMFF.
    chain: Option<Chain>,
}

/// Recorrido de las cajas de nivel superior de un ISO BMFF ya encontrado. Los tipos de caja son
/// también firmas: las que forman parte de la cadena no son otro fichero.
#[derive(Clone, Copy)]
struct Chain {
    /// Desplazamiento absoluto de la siguiente caja (`None` si la cadena terminó).
    next: Option<u64>,
}

/// Resultado de tamaño no verificado: lo que empieza dentro se examina.
struct Soft {
    offset: u64,
    end: u64,
    chain: Option<Chain>,
}

/// Pie de PDF (ISO 32000-1 §7.5.5).
const PDF_EOF: &str = r#""%%EOF""#;

/// Pasos que puede dar un recorrido de cabeceras cuando el barrido agotó su presupuesto (ver
/// [`Ctx::max_steps`]).
const MIN_STEPS: u64 = 256;

struct Ctx<'a, 'd> {
    lib: &'a Library,
    opts: &'a ScanOptions,
    pages: Pages<'d>,
    pdf_footer: Pattern,
    /// Aciertos sin examinar.
    fresh: VecDeque<Hit>,
    /// Aciertos examinados y no descartados, en orden; el primero espera a su límite.
    ready: VecDeque<Pending>,
    /// Aciertos de `ready` que pueden cerrar un fichero anterior, en orden.
    strong: VecDeque<Boundary>,
    search: Option<Search>,
    findings: Vec<Finding>,
    claimed_end: u64,
    claimer: u64,
    soft: Vec<Soft>,
    stats: ScanStats,
    area_end: u64,
    steps: u64,
}

/// Acierto que puede cerrar un fichero anterior.
#[derive(Debug, Clone, Copy)]
struct Boundary {
    pos: u64,
    calculator: Option<Calculator>,
    reliable: bool,
}

fn needs_boundary(c: &Calc) -> bool {
    matches!(
        c,
        Calc::Broken { .. }
            | Calc::Unreadable { .. }
            | Calc::Unverifiable(_)
            | Calc::Open
            | Calc::NeedsFooter
            | Calc::Reject(_)
    )
}

/// `true` si el validador del tipo descarta el acierto.
fn is_rejected(h: &Hit, c: &Calc) -> bool {
    match c {
        Calc::Reject(_) => true,
        Calc::Unverifiable(_) => !h.reliable,
        _ => false,
    }
}

impl<'d> Ctx<'_, 'd> {
    fn ty(&self, h: &Hit) -> &FileType {
        &self.lib.types[h.type_idx]
    }

    /// Máximo de pasos del siguiente recorrido que salta de cabecera en cabecera. Los ficheros
    /// reales gastan muy poco del presupuesto (proporcional al área); una imagen construida para
    /// que cada sector inicie un recorrido largo lo agota y el resto se mide con [`MIN_STEPS`].
    fn max_steps(&self) -> u64 {
        let budget = self.area_end / 64 + 1_000_000;
        budget.saturating_sub(self.steps).max(MIN_STEPS)
    }

    /// Analiza un acierto (sin decidir aún su tamaño final).
    fn analyze(&mut self, h: Hit) -> Result<Analysis, Halt> {
        let t = &self.lib.types[h.type_idx];
        let limit = self.area_end - h.pos;
        let max = t.max_size;
        if let Some(c) = t.calculator {
            let steps = self.max_steps();
            let mut w =
                Win::new(&mut self.pages, h.pos, limit, max).with(u64::from(h.header_off), steps);
            let r = calc::run(c, &mut w);
            let used = w.steps();
            let a = r.map(|(calc, class)| Analysis {
                calc,
                class,
                coherent: match c {
                    Calculator::Bmff | Calculator::Riff => 0,
                    _ => w.coherent(),
                },
                declared: w.declared_end(),
                unreadable: w.unreadable_at(),
            });
            self.steps += used;
            return a;
        }
        if let Some(f) = t.size_field {
            let mut b = vec![0u8; usize::from(f.width)];
            let calc = match self.pages.read(h.pos + f.offset as u64, &mut b) {
                Ok(()) => match f.size_from(&b) {
                    Some(n) => Calc::Sized {
                        len: n,
                        source: SizeSource::Field,
                        end_verified: false,
                    },
                    None => Calc::Reject("campo de tamaño no válido"),
                },
                Err(Stop::Untrusted(at)) => Calc::Unverifiable(at),
                Err(Stop::End) => Calc::Reject("campo de tamaño fuera del área"),
                Err(Stop::Io(e)) => return Err(Halt::Io(e)),
                Err(Stop::Cancelled) => return Err(Halt::Cancelled),
            };
            return Ok(Analysis::of(calc));
        }
        Ok(Analysis::of(if t.footer.is_some() {
            Calc::NeedsFooter
        } else {
            Calc::Open
        }))
    }

    /// Examina el primer acierto nuevo: lo descarta (y lo cuenta) o lo pasa a `ready`.
    fn examine(&mut self) -> Result<(), Halt> {
        let Some(&hit) = self.fresh.front() else {
            return Ok(());
        };
        let analysis = self.analyze(hit)?;
        self.fresh.pop_front();
        let rejected = is_rejected(&hit, &analysis.calc);
        if rejected && !self.opts.keep_invalid {
            if matches!(analysis.calc, Calc::Unverifiable(_)) {
                self.stats.unverifiable_hits += 1;
            } else {
                self.stats.rejected += 1;
            }
            return Ok(());
        }
        let verified = matches!(
            analysis.calc,
            Calc::Sized {
                end_verified: true,
                ..
            }
        );
        if !rejected && (hit.reliable || verified) {
            self.strong.push_back(Boundary {
                pos: hit.pos,
                calculator: self.ty(&hit).calculator,
                reliable: hit.reliable,
            });
        }
        self.ready.push_back(Pending { hit, analysis });
        Ok(())
    }

    /// `true` si en `pos` empieza una caja de la cadena (avanza `chain` hasta `pos`).
    fn on_chain(&mut self, chain: &mut Chain, pos: u64, interrupted: bool) -> Result<bool, Halt> {
        while let Some(at) = chain.next.filter(|n| *n < pos) {
            if interrupted {
                // Sin leer más no se puede saber: no se presenta como otro fichero.
                return Ok(true);
            }
            let mut w = Win::new(&mut self.pages, at, self.area_end - at, u64::MAX);
            chain.next = match calc::bmff::next_box(&mut w, 0) {
                Ok(n) => n
                    .and_then(|n| at.checked_add(n))
                    .filter(|n| *n < self.area_end),
                Err(e @ (Halt::Io(_) | Halt::Cancelled)) => return Err(e),
                Err(_) => None,
            };
        }
        Ok(chain.next == Some(pos))
    }

    fn chain_of(&self, h: &Hit) -> Option<Chain> {
        (self.ty(h).calculator == Some(Calculator::Bmff)).then_some(Chain { next: Some(h.pos) })
    }

    /// Horizonte: más allá de él ningún límite cambia el tamaño del acierto.
    fn horizon(&self, h: &Hit, a: &Analysis) -> u64 {
        let t = self.ty(h);
        let reach = match &a.calc {
            Calc::Broken { len, .. } => broken_reach(*len, a.declared, t.min_size),
            Calc::NeedsFooter => t
                .footer
                .as_ref()
                .map_or(t.max_size, |f| f.max_search)
                .max(t.max_size),
            _ => t.max_size,
        };
        h.pos.saturating_add(reach)
    }

    /// Límite del acierto `h` (el primero de `ready`): el siguiente que puede cerrarlo antes de
    /// `horizon`, de los barridos hasta ahora.
    fn boundary(
        &mut self,
        h: &Hit,
        horizon: u64,
        interrupted: bool,
    ) -> Result<Option<Boundary>, Halt> {
        let head = (h.pos, h.type_idx);
        let calculator = self.ty(h).calculator;
        let mut s = match self.search.take() {
            Some(s) if s.head == head => s,
            _ => Search {
                head,
                next: 0,
                chain: self.chain_of(h),
            },
        };
        let found = loop {
            if let Some(b) = self.strong.get(s.next).copied() {
                if b.pos >= horizon {
                    break None;
                }
                s.next += 1;
                let own = match (calculator, b.calculator) {
                    // Las imágenes DCTDecode de un PDF son ficheros JPEG completos.
                    (Some(Calculator::Pdf), Some(Calculator::Jpeg)) => true,
                    (_, Some(Calculator::Bmff)) => match s.chain.as_mut() {
                        Some(c) => self.on_chain(c, b.pos, interrupted)?,
                        None => false,
                    },
                    _ => false,
                };
                if b.pos > h.pos && !own {
                    break Some(b);
                }
                continue;
            }
            match self.fresh.front().copied() {
                Some(f) if f.pos < horizon && !interrupted => {
                    // Una caja propia no se analiza: es el mismo recorrido visto desde dentro.
                    if self.ty(&f).calculator == Some(Calculator::Bmff) {
                        if let Some(c) = s.chain.as_mut() {
                            if self.on_chain(c, f.pos, false)? {
                                self.fresh.pop_front();
                                self.stats.inside_other += 1;
                                continue;
                            }
                        }
                    }
                    self.examine()?;
                }
                _ => break None,
            }
        };
        if found.is_none() {
            self.search = Some(s);
        }
        Ok(found)
    }

    /// `true` si el acierto es una caja del resultado sin verificar que lo contiene, o empieza en
    /// el mismo punto que él. Deja en la cima de `soft` el contenedor vigente.
    fn part_of_soft(&mut self, h: &Hit, interrupted: bool) -> Result<bool, Halt> {
        while self.soft.last().is_some_and(|s| s.end <= h.pos) {
            self.soft.pop();
        }
        let Some(top) = self.soft.last() else {
            return Ok(false);
        };
        if top.offset == h.pos {
            return Ok(true);
        }
        let Some(mut chain) = top
            .chain
            .filter(|_| self.ty(h).calculator == Some(Calculator::Bmff))
        else {
            return Ok(false);
        };
        let r = self.on_chain(&mut chain, h.pos, interrupted)?;
        if let Some(top) = self.soft.last_mut() {
            top.chain = Some(chain);
        }
        Ok(r)
    }

    /// Con `embedded`, registra como hijo de `parent` un acierto medido entero antes de `end`.
    fn child(&mut self, p: &Pending, parent: u64, end: u64) -> bool {
        let Calc::Sized {
            len,
            source,
            end_verified,
        } = p.analysis.calc
        else {
            return false;
        };
        let t = self.ty(&p.hit);
        if len > end - p.hit.pos || len < t.min_size || len > t.max_size {
            return false;
        }
        let mut f = self.make(p.hit, &p.analysis, len, source, end_verified, Some(parent));
        f.unreadable_at = p.analysis.unreadable;
        if !end_verified {
            f.mark = EndMark::Estimated;
        }
        self.findings.push(f);
        true
    }

    /// Resuelve los primeros aciertos que ya se pueden decidir. `swept_to` es hasta dónde llegó el
    /// barrido; con `final_pass` no se esperará a más aciertos.
    fn process(&mut self, swept_to: u64, final_pass: bool, interrupted: bool) -> Result<(), Halt> {
        let embedded = self.opts.embedded && !interrupted;
        while self.findings.len() < self.opts.max_findings {
            let Some(head) = self.ready.front() else {
                let Some(&h) = self.fresh.front() else {
                    return Ok(());
                };
                if (h.pos < self.claimed_end && !embedded) || self.part_of_soft(&h, interrupted)? {
                    self.stats.inside_other += 1;
                    self.fresh.pop_front();
                } else if interrupted {
                    self.stats.not_sized += 1;
                    self.fresh.pop_front();
                } else {
                    self.examine()?;
                }
                continue;
            };
            let h = head.hit;
            // Un límite está siempre detrás del primero (repetirlo mientras espera no quita nada).
            while self.strong.front().is_some_and(|b| b.pos <= h.pos) {
                self.strong.pop_front();
            }
            if h.pos < self.claimed_end {
                let p = self.ready.pop_front().expect("hay un primero");
                if !embedded || !self.child(&p, self.claimer, self.claimed_end) {
                    self.stats.inside_other += 1;
                }
                continue;
            }
            if self.part_of_soft(&h, interrupted)? {
                self.stats.inside_other += 1;
                self.ready.pop_front();
                continue;
            }
            if let (true, Some((parent, end))) =
                (embedded, self.soft.last().map(|s| (s.offset, s.end)))
            {
                let p = self.ready.pop_front().expect("hay un primero");
                if self.child(&p, parent, end) {
                    continue;
                }
                self.ready.push_front(p);
            }
            if self.is_failed_entry(&h) {
                self.stats.inside_other += 1;
                self.ready.pop_front();
                continue;
            }
            let a = self.ready[0].analysis.clone();
            let rejected = is_rejected(&h, &a.calc);
            // Límite (siguiente acierto que cierra).
            let mut boundary = None;
            let mut forced = false;
            if needs_boundary(&a.calc) {
                let horizon = self.horizon(&h, &a);
                boundary = self.boundary(&h, horizon, interrupted)?;
                if boundary.is_none() && !final_pass && swept_to < horizon.min(self.area_end) {
                    if self.ready.len() <= self.opts.max_pending {
                        return Ok(()); // Esperar a que el barrido avance.
                    }
                    forced = true;
                }
            }
            self.search = None;
            self.ready.pop_front();
            let limit_end = if interrupted || forced {
                swept_to
            } else {
                self.area_end
            };
            let Some(mut f) = self.finalize(h, &a, boundary, limit_end, rejected, interrupted)?
            else {
                self.stats.rejected += 1;
                continue;
            };
            if forced {
                self.stats.forced += 1;
                f.interrupted = true;
                f.end_verified = false;
                if f.mark == EndMark::Verified {
                    f.mark = EndMark::Estimated;
                }
            }
            if !f.invalid {
                // Lo verificado, o recorrido sin saltos, contiene lo que empieza dentro.
                let hard = if f.mark == EndMark::Verified {
                    f.end()
                } else {
                    f.end().min(h.pos.saturating_add(a.coherent))
                };
                if hard > self.claimed_end {
                    self.claimed_end = hard;
                    self.claimer = f.offset;
                }
                if f.end() > hard {
                    let chain = self.chain_of(&h);
                    self.soft.push(Soft {
                        offset: f.offset,
                        end: f.end(),
                        chain,
                    });
                }
            }
            self.findings.push(f);
        }
        Ok(())
    }

    /// `true` si el primero de `ready` es el elemento en el que se rompió el resultado anterior (la
    /// entrada cortada de un ZIP empieza con la misma firma que el fichero) y no aporta nada
    /// coherente propio. Otro fichero que empiece ahí sí se registra.
    fn is_failed_entry(&self, h: &Hit) -> bool {
        self.findings.last().is_some_and(|f| {
            f.broken_at == Some(h.pos)
                && !f.invalid
                && f.offset < h.pos
                && f.type_id == self.ty(h).id
                && matches!(self.ready[0].analysis.calc, Calc::Broken { len: 0, .. })
        })
    }

    fn waiting(&self) -> u64 {
        (self.ready.len() + self.fresh.len()) as u64
    }

    fn make(
        &self,
        h: Hit,
        a: &Analysis,
        len: u64,
        source: SizeSource,
        end_verified: bool,
        parent: Option<u64>,
    ) -> Finding {
        let t = self.ty(&h);
        let (ext, cat) = match a.class {
            Some((e, c)) => (e.to_string(), c),
            None => (t.extension().to_string(), t.category),
        };
        Finding {
            offset: h.pos,
            length: len,
            type_id: t.id.clone(),
            name: finding_name(h.pos, &ext, parent),
            extension: ext,
            category: cat,
            reliable: h.reliable,
            size_source: source,
            end_verified,
            mark: EndMark::Verified,
            probably_fragmented: false,
            broken_at: None,
            broken_reason: None,
            unreadable_at: None,
            exceeds_max: false,
            invalid: false,
            interrupted: false,
            parent,
            untrusted_bytes: 0,
            data_state: DataState::NoDeterminado,
        }
    }

    /// Tamaño por siguiente firma o máximo.
    fn open_end(&self, h: &Hit, boundary: Option<Boundary>, limit_end: u64) -> (u64, SizeSource) {
        let t = self.ty(h);
        let cap = h.pos.saturating_add(t.max_size).min(limit_end);
        match boundary {
            Some(b) if b.pos <= cap => (b.pos - h.pos, SizeSource::NextSignature),
            _ => (cap.saturating_sub(h.pos).max(1), SizeSource::Maximum),
        }
    }

    /// Decide el tamaño final de un acierto (`None` si queda por debajo de `tamano_min`, salvo una
    /// estructura validada y rota después).
    fn finalize(
        &mut self,
        h: Hit,
        a: &Analysis,
        boundary: Option<Boundary>,
        limit_end: u64,
        invalid: bool,
        interrupted: bool,
    ) -> Result<Option<Finding>, Halt> {
        let t = self.ty(&h).clone();
        let mut f = self.make(h, a, 0, SizeSource::Maximum, false, None);
        f.invalid = invalid;
        f.interrupted = interrupted;
        f.unreadable_at = a.unreadable;
        let avail = self.area_end - h.pos;
        match &a.calc {
            Calc::Sized {
                len,
                source,
                end_verified,
            } => {
                f.length = *len;
                f.size_source = *source;
                f.end_verified = *end_verified;
            }
            Calc::Broken { len, reason } => {
                // El primer bloque es válido: aunque se rompa en el primer elemento, el fichero se
                // registra (hasta el final declarado de ese elemento si lo coherente no llega al
                // mínimo del tipo).
                let mut l = broken_reach(*len, a.declared, t.min_size);
                f.size_source = SizeSource::Structure;
                if let Some(b) = boundary.filter(|b| b.pos - h.pos < l) {
                    l = b.pos - h.pos;
                    if l > *len {
                        f.size_source = SizeSource::NextSignature;
                    }
                }
                f.length = l.min(limit_end.saturating_sub(h.pos)).max(1);
                f.probably_fragmented = true;
                f.broken_at = Some(h.pos.saturating_add(*len));
                f.broken_reason = Some((*reason).to_string());
            }
            Calc::NeedsFooter if !interrupted => {
                let found = self.footer_end(&h, &t, boundary, limit_end)?;
                match found.len {
                    Some(len) => {
                        f.length = len;
                        f.size_source = SizeSource::Footer;
                        f.end_verified = found.verified;
                    }
                    None => {
                        let (l, s) = self.open_end(&h, boundary, limit_end);
                        f.length = l;
                        f.size_source = s;
                    }
                }
                f.unreadable_at = f.unreadable_at.or(found.unread);
            }
            Calc::Unreadable { at, .. } | Calc::Unverifiable(at) => {
                f.unreadable_at = Some(*at);
                let (l, s) = self.open_end(&h, boundary, limit_end);
                f.length = l;
                f.size_source = s;
            }
            Calc::Open | Calc::NeedsFooter | Calc::Reject(_) => {
                let (l, s) = self.open_end(&h, boundary, limit_end);
                f.length = l;
                f.size_source = s;
            }
        }
        if f.length > avail {
            f.length = avail;
            f.end_verified = false;
            f.probably_fragmented = true;
            f.broken_at.get_or_insert(self.area_end);
            f.broken_reason
                .get_or_insert_with(|| "truncado (pasa del final del área)".into());
        }
        if f.length > t.max_size {
            f.length = t.max_size;
            f.end_verified = false;
            f.exceeds_max = true;
        }
        if f.length < t.min_size && !matches!(a.calc, Calc::Broken { .. }) {
            if invalid {
                f.length = f.length.max(1).min(avail);
            } else {
                return Ok(None);
            }
        }
        f.mark = match f.size_source {
            SizeSource::NextSignature | SizeSource::Maximum => EndMark::NotFound,
            _ if f.end_verified && !f.probably_fragmented => EndMark::Verified,
            _ => EndMark::Estimated,
        };
        if f.mark != EndMark::Verified {
            f.end_verified = false;
        }
        Ok(Some(f))
    }

    /// Búsqueda del pie (tipos con `[tipo.pie]`, y PDF sin ningún final coherente).
    fn footer_end(
        &mut self,
        h: &Hit,
        t: &FileType,
        boundary: Option<Boundary>,
        limit_end: u64,
    ) -> Result<FooterEnd, Halt> {
        let pdf = t.calculator == Some(Calculator::Pdf);
        let (pat, rule, include, max_search) = match &t.footer {
            Some(f) => (f.pattern.clone(), f.rule, f.include, f.max_search),
            None if pdf => (self.pdf_footer.clone(), FooterRule::Last, true, t.max_size),
            None => return Ok(FooterEnd::default()),
        };
        let mut to = h.pos.saturating_add(max_search).min(limit_end);
        if let Some(b) = boundary {
            to = to.min(b.pos);
        }
        let from = h.pos + u64::from(h.header_off) + 1;
        let (found, unread) = find_footer(&mut self.pages, &pat, rule, from, to)?;
        let Some((s, e)) = found else {
            return Ok(FooterEnd {
                unread,
                ..FooterEnd::default()
            });
        };
        let mut end = if include { e } else { s };
        if pdf {
            let mut b = [0u8; 2];
            let n = (to - end).min(2) as usize;
            if n > 0 && self.pages.read(end, &mut b[..n]).is_ok() {
                if b[0] == b'\r' && n == 2 && b[1] == b'\n' {
                    end += 2;
                } else if b[0] == b'\r' || b[0] == b'\n' {
                    end += 1;
                }
            }
        }
        // El último pie solo lo es si nada dudoso cortó la búsqueda: ni un sector sin leer ni una
        // firma no fiable (que puede ser contenido del propio fichero). El `%%EOF` de un PDF que
        // llega aquí ya no superó su validación.
        let cut = rule == FooterRule::Last && boundary.is_some_and(|b| !b.reliable);
        Ok(FooterEnd {
            len: Some(end - h.pos),
            verified: !pdf && !cut && unread.is_none(),
            unread,
        })
    }
}

/// Resultado de la búsqueda del pie.
#[derive(Default)]
struct FooterEnd {
    len: Option<u64>,
    verified: bool,
    /// Primer sector no fiable saltado que pudo contener el pie verdadero.
    unread: Option<u64>,
}

/// Extensión de una estructura validada y rota tras `len` bytes: si no llega al mínimo del tipo,
/// hasta el final declarado del elemento en el que se rompió.
fn broken_reach(len: u64, declared: Option<u64>, min_size: u64) -> u64 {
    match declared {
        Some(d) if len < min_size => d.max(len),
        _ => len,
    }
}

/// Coincidencia (inicio y fin absolutos) y primer byte no fiable saltado.
type FooterMatch = (Option<(u64, u64)>, Option<u64>);

/// Busca `pat` en `[from, to)` (la coincidencia debe terminar antes de `to`) saltando los
/// sectores no fiables. Devuelve inicio y fin absolutos de la primera o la última coincidencia y
/// el primer byte no fiable saltado que pudo ocultar la verdadera: antes de la primera o después de
/// la última.
fn find_footer(
    pages: &mut Pages<'_>,
    pat: &Pattern,
    rule: FooterRule,
    from: u64,
    to: u64,
) -> Result<FooterMatch, Halt> {
    const STEP: u64 = 64 * 1024;
    let keep = pat.max_len().saturating_sub(1);
    let ss = pages.sector_size();
    let anchor = pat.anchor();
    let mut found = None;
    let mut unread = None;
    let mut window: Vec<u8> = Vec::new();
    let mut wstart = from;
    let mut pos = from;
    while pos < to {
        let n = (to - pos).min(STEP) as usize;
        let mut buf = vec![0u8; n];
        let mut resume = None;
        match pages.read(pos, &mut buf) {
            Ok(()) => {}
            Err(Stop::Untrusted(at)) => {
                buf.truncate((at - pos) as usize);
                // Una lectura fallida no entrega nada: los bytes fiables anteriores se releen.
                match pages.read(pos, &mut buf) {
                    Ok(()) => {}
                    Err(Stop::Io(e)) => return Err(Halt::Io(e)),
                    Err(Stop::Cancelled) => return Err(Halt::Cancelled),
                    Err(Stop::Untrusted(_) | Stop::End) => buf.clear(),
                }
                resume = Some((at, ((at / ss) + 1) * ss));
            }
            Err(Stop::End) => break,
            Err(Stop::Io(e)) => return Err(Halt::Io(e)),
            Err(Stop::Cancelled) => return Err(Halt::Cancelled),
        }
        window.extend_from_slice(&buf);
        let mut i = 0usize;
        while i < window.len() {
            if let Some((a, v)) = anchor {
                match window.get(i + a) {
                    Some(b) if *b == v => {}
                    Some(_) => {
                        i += 1;
                        continue;
                    }
                    None => break,
                }
            }
            if let Some(l) = pat.match_at(&window[i..]) {
                let s = wstart + i as u64;
                let e = s + l as u64;
                if e <= to {
                    if rule == FooterRule::First {
                        return Ok((Some((s, e)), unread));
                    }
                    found = Some((s, e));
                    unread = None;
                }
            }
            i += 1;
        }
        match resume {
            Some((at, r)) => {
                unread.get_or_insert(at);
                window.clear();
                wstart = r;
                pos = r;
            }
            None => {
                pos += n as u64;
                let drop = window.len().saturating_sub(keep);
                window.drain(..drop);
                wstart += drop as u64;
            }
        }
    }
    Ok((found, unread))
}

/// Primer inicio candidato `≥ base` de una rejilla `origin + k × step`.
fn first_start(base: u64, origin: u64, step: u64) -> u64 {
    if base <= origin {
        origin
    } else {
        origin + (base - origin).div_ceil(step) * step
    }
}

/// Barre el dispositivo entero con la biblioteca y las opciones dadas.
pub fn scan(
    dev: &dyn BlockDevice,
    lib: &Library,
    opts: &ScanOptions,
    obs: &dyn ScanObserver,
) -> Result<ScanReport, ScanError> {
    let (step, origin) = match opts.granularity {
        Granularity::Sector => (u64::from(dev.sector_size()), 0),
        Granularity::Byte => (1, 0),
        Granularity::Cluster { size, origin } => {
            if size == 0 || size % u64::from(dev.sector_size()) != 0 {
                return Err(ScanError::Options(format!(
                    "tamaño de clúster {size} no válido (múltiplo del sector, {})",
                    dev.sector_size()
                )));
            }
            (size, origin)
        }
    };
    if opts.max_findings == 0 {
        return Err(ScanError::Options(
            "max_findings debe ser mayor que 0".into(),
        ));
    }
    let matcher = Matcher::new(lib);
    let cancel = || obs.cancelled();
    let pages = Pages::new(
        dev,
        opts.read_policy.clone(),
        opts.page_bytes,
        opts.cache_pages,
        &cancel,
    );
    let area_end = pages.end();
    let mut ctx = Ctx {
        lib,
        opts,
        pdf_footer: Pattern::parse(PDF_EOF).expect("patrón del pie de PDF"),
        pages,
        fresh: VecDeque::new(),
        ready: VecDeque::new(),
        strong: VecDeque::new(),
        search: None,
        findings: Vec::new(),
        claimed_end: 0,
        claimer: 0,
        soft: Vec::new(),
        steps: 0,
        stats: ScanStats {
            area_bytes: area_end,
            ..ScanStats::default()
        },
        area_end,
    };
    let page = ctx.pages.page_bytes();
    let ss = ctx.pages.sector_size() as usize;
    let npages = area_end.div_ceil(page);
    let margin = matcher.margin();
    let (mut data, mut trusted) = (Vec::new(), Vec::new());
    let (mut ndata, mut ntrusted) = (Vec::new(), Vec::new());
    let mut hits = Vec::new();
    let mut ms = MatchStats::default();
    let mut status = ScanStatus::Complete;
    let mut swept_to = 0u64;
    let halt = |e: Halt| -> Result<bool, ScanError> {
        match e {
            Halt::Io(e) => Err(ScanError::Io(e)),
            Halt::Cancelled => Ok(true),
            _ => Ok(false),
        }
    };
    let mut cancelled = false;
    'pages: for k in 0..npages {
        if obs.cancelled() {
            cancelled = true;
            break;
        }
        if ctx.findings.len() >= opts.max_findings {
            status = ScanStatus::LimitReached;
            break;
        }
        let base = k * page;
        let loaded = ctx
            .pages
            .page_into(k, &mut data, &mut trusted)
            .and_then(|_| {
                if k + 1 < npages && !matcher.is_empty() {
                    ctx.pages.page_into(k + 1, &mut ndata, &mut ntrusted)
                } else {
                    ndata.clear();
                    ntrusted.clear();
                    Ok(())
                }
            });
        match loaded {
            Ok(()) => {}
            Err(Stop::Cancelled) => {
                cancelled = true;
                break;
            }
            Err(Stop::Io(e)) => return Err(ScanError::Io(e)),
            Err(Stop::Untrusted(_) | Stop::End) => break,
        }
        let page_len = data.len();
        let extra = margin.min(ndata.len()).div_ceil(ss) * ss;
        let extra = extra.min(ndata.len());
        data.extend_from_slice(&ndata[..extra]);
        trusted.extend_from_slice(&ntrusted[..extra / ss]);
        if !matcher.is_empty() {
            let tr = |a: usize, b: usize| {
                if b <= a {
                    return true;
                }
                let last = (b - 1) / ss;
                last < trusted.len() && trusted[a / ss..=last].iter().all(|t| *t)
            };
            let first = first_start(base, origin, step);
            let starts = (first..base + page_len as u64)
                .step_by(step as usize)
                .map(|p| (p - base) as usize);
            hits.clear();
            matcher.scan(
                &data,
                base,
                starts,
                step.min(usize::MAX as u64) as usize,
                &tr,
                &mut hits,
                &mut ms,
            );
            ctx.stats.hits += hits.len() as u64;
            ctx.fresh.extend(hits.drain(..));
        }
        swept_to = base + page_len as u64;
        if let Err(e) = ctx.process(swept_to, false, false) {
            if halt(e)? {
                cancelled = true;
                break 'pages;
            }
        }
        obs.progress(&ScanProgress {
            bytes_done: swept_to,
            bytes_total: area_end,
            hits: ctx.stats.hits,
            findings: ctx.findings.len() as u64,
            pending: ctx.waiting(),
            unverifiable_starts: ms.unverifiable_starts,
        });
    }
    if cancelled {
        status = ScanStatus::Cancelled;
        // Lo pendiente se cierra con lo que se sabe, sin leer más (§7.12).
        if let Err(e) = ctx.process(swept_to, true, true) {
            halt(e)?;
        }
        ctx.stats.not_sized += ctx.waiting();
    } else if status == ScanStatus::Complete {
        if let Err(e) = ctx.process(area_end, true, false) {
            if halt(e)? {
                status = ScanStatus::Cancelled;
                ctx.stats.not_sized += ctx.waiting();
            }
        }
        if ctx.findings.len() >= opts.max_findings && ctx.waiting() > 0 {
            status = ScanStatus::LimitReached;
        }
    }
    // Fiabilidad de los datos de cada resultado (§7.10).
    let truncated = ctx.pages.bad_truncated();
    for f in &mut ctx.findings {
        let end = f.end();
        f.untrusted_bytes = ctx.pages.untrusted_bytes_in(f.offset, end);
        if f.unreadable_at.is_none() {
            f.unreadable_at = ctx.pages.first_untrusted_in(f.offset, end);
        }
        let known = end <= swept_to && !truncated;
        f.data_state = if f.untrusted_bytes > 0 {
            DataState::Parcial
        } else if !known {
            DataState::NoDeterminado
        } else if f.mark == EndMark::Verified && !f.invalid && !f.exceeds_max {
            DataState::Integro
        } else {
            DataState::IntegroNoVerificable
        };
    }
    ctx.stats.bytes_scanned = swept_to;
    ctx.stats.unverifiable_starts = ms.unverifiable_starts;
    ctx.stats.untrusted_matches = ms.untrusted_matches;
    ctx.stats.untrusted_sectors = ctx.pages.bad_sectors();
    ctx.stats.untrusted_map_truncated = truncated;
    ctx.stats.page_loads = ctx.pages.loads;
    let mut findings = ctx.findings;
    findings.sort_by_key(|f| (f.offset, f.parent.is_some(), f.type_id.clone()));
    obs.progress(&ScanProgress {
        bytes_done: swept_to,
        bytes_total: area_end,
        hits: ctx.stats.hits,
        findings: findings.len() as u64,
        pending: 0,
        unverifiable_starts: ms.unverifiable_starts,
    });
    Ok(ScanReport {
        status,
        granularity: opts.granularity,
        findings,
        stats: ctx.stats,
    })
}
