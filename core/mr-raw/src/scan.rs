//! Barrido RAW (INV-02 §7.4, §7.5, §7.6, §7.10, §7.11 y §7.12).
//!
//! Un solo barrido secuencial por páginas ([`crate::pages`]) alimenta el emparejador; los
//! aciertos pasan a una cola y se resuelven **en orden** en cuanto se puede decidir su tamaño:
//!
//! 1. Un acierto que empieza dentro de un resultado ya decidido (contenedor o tamaño exacto) no
//!    genera un resultado independiente (§7.6); con la opción `embedded` se registra como hijo
//!    si su propio calculador lo confirma entero dentro del padre.
//! 2. El calculador del tipo valida y mide (§7.5). Rechazado → descartado (o `invalido` con
//!    `keep_invalid`).
//! 3. Si el tamaño depende de lo que viene detrás (pie, siguiente firma, máximo, estructura rota
//!    o ilegible), se espera a que el barrido encuentre el **límite**: el siguiente acierto
//!    validado que sea fiable o cuyo final esté verificado (§7.6: una firma no fiable sin
//!    confirmar nunca cierra un fichero), o a que el barrido pase el horizonte del tipo.
//!
//! La memoria queda acotada: páginas en caché (32 MiB por defecto), cola de aciertos pendientes
//! (solo los que esperan un límite) y resultados (con un máximo configurable).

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
}

struct Pending {
    hit: Hit,
    analysis: Option<Analysis>,
}

/// Pie de PDF (ISO 32000-1 §7.5.5).
const PDF_EOF: &str = r#""%%EOF""#;

struct Ctx<'a, 'd> {
    lib: &'a Library,
    opts: &'a ScanOptions,
    pages: Pages<'d>,
    pdf_footer: Pattern,
    pending: VecDeque<Pending>,
    findings: Vec<Finding>,
    claimed_end: u64,
    claimer: u64,
    stats: ScanStats,
    area_end: u64,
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

impl<'d> Ctx<'_, 'd> {
    fn ty(&self, h: &Hit) -> &FileType {
        &self.lib.types[h.type_idx]
    }

    /// Analiza un acierto (sin decidir aún su tamaño final).
    fn analyze(&mut self, h: Hit) -> Result<Analysis, Halt> {
        let t = &self.lib.types[h.type_idx];
        let limit = self.area_end - h.pos;
        let max = t.max_size;
        if let Some(c) = t.calculator {
            let mut w = Win::new(&mut self.pages, h.pos, limit, max);
            let (calc, class) = calc::run(c, &mut w)?;
            return Ok(Analysis { calc, class });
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
            return Ok(Analysis { calc, class: None });
        }
        let calc = if t.footer.is_some() {
            Calc::NeedsFooter
        } else {
            Calc::Open
        };
        Ok(Analysis { calc, class: None })
    }

    fn ensure(&mut self, i: usize) -> Result<(), Halt> {
        if self.pending[i].analysis.is_none() {
            let h = self.pending[i].hit;
            let a = self.analyze(h)?;
            self.pending[i].analysis = Some(a);
        }
        Ok(())
    }

    /// `true` si el acierto `i` de la cola puede cerrar un fichero anterior.
    fn is_boundary(&mut self, i: usize) -> Result<bool, Halt> {
        self.ensure(i)?;
        let p = &self.pending[i];
        let a = p.analysis.as_ref().expect("analizado");
        let valid = !matches!(a.calc, Calc::Reject(_))
            && !(matches!(a.calc, Calc::Unverifiable(_)) && !p.hit.reliable);
        let strong = p.hit.reliable
            || matches!(
                a.calc,
                Calc::Sized {
                    end_verified: true,
                    ..
                }
            );
        Ok(valid && strong)
    }

    /// Horizonte: más allá de él ningún límite cambia el tamaño del acierto.
    fn horizon(&self, h: &Hit, c: &Calc) -> u64 {
        let t = self.ty(h);
        let reach = match c {
            Calc::Broken { len, .. } => *len,
            Calc::NeedsFooter => t
                .footer
                .as_ref()
                .map_or(t.max_size, |f| f.max_search)
                .max(t.max_size),
            _ => t.max_size,
        };
        h.pos.saturating_add(reach)
    }

    /// Resuelve los aciertos de la cabeza de la cola que ya se pueden decidir. `swept_to` es
    /// hasta dónde llegó el barrido; con `final_pass` no se esperará a más aciertos.
    fn process(&mut self, swept_to: u64, final_pass: bool, interrupted: bool) -> Result<(), Halt> {
        while !self.pending.is_empty() {
            if self.findings.len() >= self.opts.max_findings {
                return Ok(());
            }
            let h = self.pending[0].hit;
            if h.pos < self.claimed_end {
                if self.opts.embedded && !interrupted {
                    self.ensure(0)?;
                    let a = self.pending[0].analysis.clone().expect("analizado");
                    if let Calc::Sized {
                        len,
                        source,
                        end_verified,
                    } = a.calc
                    {
                        let t = self.ty(&h);
                        if h.pos + len <= self.claimed_end && len >= t.min_size && len <= t.max_size
                        {
                            let f = self.make(h, &a, len, source, end_verified, Some(self.claimer));
                            self.findings.push(f);
                            self.pending.pop_front();
                            continue;
                        }
                    }
                }
                self.stats.inside_other += 1;
                self.pending.pop_front();
                continue;
            }
            if interrupted && self.pending[0].analysis.is_none() {
                self.stats.not_sized += 1;
                self.pending.pop_front();
                continue;
            }
            self.ensure(0)?;
            let a = self.pending[0].analysis.clone().expect("analizado");
            let rejected = match &a.calc {
                Calc::Reject(_) => true,
                Calc::Unverifiable(_) => !h.reliable,
                _ => false,
            };
            if rejected && !self.opts.keep_invalid {
                if matches!(a.calc, Calc::Unverifiable(_)) {
                    self.stats.unverifiable_hits += 1;
                } else {
                    self.stats.rejected += 1;
                }
                self.pending.pop_front();
                continue;
            }
            // Límite (siguiente acierto que cierra).
            let mut boundary = None;
            if needs_boundary(&a.calc) {
                let horizon = self.horizon(&h, &a.calc);
                let mut j = 1;
                while j < self.pending.len() {
                    let pj = self.pending[j].hit.pos;
                    if pj >= horizon {
                        break;
                    }
                    if pj > h.pos && self.is_boundary(j)? {
                        boundary = Some(pj);
                        break;
                    }
                    j += 1;
                }
                if boundary.is_none() && !final_pass && swept_to < horizon.min(self.area_end) {
                    return Ok(()); // Esperar a que el barrido avance.
                }
            }
            self.pending.pop_front();
            let limit_end = if interrupted { swept_to } else { self.area_end };
            if let Some(f) = self.finalize(h, &a, boundary, limit_end, rejected, interrupted)? {
                if f.parent.is_none() && !f.invalid {
                    self.claimed_end = self.claimed_end.max(f.end());
                    self.claimer = f.offset;
                }
                self.findings.push(f);
            } else {
                self.stats.rejected += 1;
            }
        }
        Ok(())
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
    fn open_end(&self, h: &Hit, boundary: Option<u64>, limit_end: u64) -> (u64, SizeSource) {
        let t = self.ty(h);
        let cap = h.pos.saturating_add(t.max_size).min(limit_end);
        match boundary {
            Some(b) if b <= cap => (b - h.pos, SizeSource::NextSignature),
            _ => (cap - h.pos, SizeSource::Maximum),
        }
    }

    /// Decide el tamaño final de un acierto (`None` si queda por debajo de `tamano_min`).
    fn finalize(
        &mut self,
        h: Hit,
        a: &Analysis,
        boundary: Option<u64>,
        limit_end: u64,
        invalid: bool,
        interrupted: bool,
    ) -> Result<Option<Finding>, Halt> {
        let t = self.ty(&h).clone();
        let mut f = self.make(h, a, 0, SizeSource::Maximum, false, None);
        f.invalid = invalid;
        f.interrupted = interrupted;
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
                let mut l = *len;
                if let Some(b) = boundary {
                    l = l.min(b - h.pos);
                }
                f.length = l;
                f.size_source = SizeSource::Structure;
                f.probably_fragmented = true;
                f.broken_at = Some(h.pos + *len);
                f.broken_reason = Some((*reason).to_string());
            }
            Calc::NeedsFooter if !interrupted => {
                let (len, found) = self.footer_end(&h, &t, boundary)?;
                match found {
                    true => {
                        f.length = len;
                        f.size_source = SizeSource::Footer;
                        f.end_verified = true;
                    }
                    false => {
                        let (l, s) = self.open_end(&h, boundary, limit_end);
                        f.length = l;
                        f.size_source = s;
                    }
                }
            }
            Calc::Unreadable { at, .. } | Calc::Unverifiable(at) => {
                f.unreadable_at = Some(*at);
                let mut done = false;
                if t.footer.is_some() && !interrupted {
                    let (len, found) = self.footer_end(&h, &t, boundary)?;
                    if found {
                        f.length = len;
                        f.size_source = SizeSource::Footer;
                        done = true;
                    }
                }
                if !done {
                    let (l, s) = self.open_end(&h, boundary, limit_end);
                    f.length = l;
                    f.size_source = s;
                }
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
        if f.length < t.min_size {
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

    /// Búsqueda del pie (tipos con `[tipo.pie]` y PDF). Devuelve el tamaño y si se encontró.
    fn footer_end(
        &mut self,
        h: &Hit,
        t: &FileType,
        boundary: Option<u64>,
    ) -> Result<(u64, bool), Halt> {
        let (pat, rule, include, max_search, eol) = match (&t.footer, t.calculator) {
            (Some(f), _) => (f.pattern.clone(), f.rule, f.include, f.max_search, false),
            (None, Some(Calculator::Pdf)) => (
                self.pdf_footer.clone(),
                FooterRule::Last,
                true,
                t.max_size,
                true,
            ),
            _ => return Ok((0, false)),
        };
        let mut to = h.pos.saturating_add(max_search).min(self.area_end);
        if let Some(b) = boundary {
            to = to.min(b);
        }
        let from = h.pos + 1;
        match find_footer(&mut self.pages, &pat, rule, from, to)? {
            None => Ok((0, false)),
            Some((s, e)) => {
                let mut end = if include { e } else { s };
                if eol && include {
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
                Ok((end - h.pos, true))
            }
        }
    }
}

/// Busca `pat` en `[from, to)` (la coincidencia debe terminar antes de `to`) saltando los
/// sectores no fiables. Devuelve inicio y fin absolutos de la primera o la última coincidencia.
fn find_footer(
    pages: &mut Pages<'_>,
    pat: &Pattern,
    rule: FooterRule,
    from: u64,
    to: u64,
) -> Result<Option<(u64, u64)>, Halt> {
    const STEP: u64 = 64 * 1024;
    let keep = pat.max_len().saturating_sub(1);
    let ss = pages.sector_size();
    let anchor = pat.anchor();
    let mut found = None;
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
                resume = Some(((at / ss) + 1) * ss);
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
                        return Ok(Some((s, e)));
                    }
                    found = Some((s, e));
                }
            }
            i += 1;
        }
        match resume {
            Some(r) => {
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
    Ok(found)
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
        pending: VecDeque::new(),
        findings: Vec::new(),
        claimed_end: 0,
        claimer: 0,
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
            ctx.pending.extend(hits.drain(..).map(|hit| Pending {
                hit,
                analysis: None,
            }));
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
            pending: ctx.pending.len() as u64,
            unverifiable_starts: ms.unverifiable_starts,
        });
    }
    if cancelled {
        status = ScanStatus::Cancelled;
        // Lo pendiente se cierra con lo que se sabe, sin leer más (§7.12).
        if let Err(e) = ctx.process(swept_to, true, true) {
            halt(e)?;
        }
        ctx.stats.not_sized += ctx.pending.len() as u64;
    } else if status == ScanStatus::Complete {
        if let Err(e) = ctx.process(area_end, true, false) {
            if halt(e)? {
                status = ScanStatus::Cancelled;
                ctx.stats.not_sized += ctx.pending.len() as u64;
            }
        }
        if ctx.findings.len() >= opts.max_findings && !ctx.pending.is_empty() {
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
