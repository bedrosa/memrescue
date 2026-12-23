//! Búsqueda en un origen (HX-06): patrones (texto ASCII, UTF-16LE, hexadecimal con comodines) y
//! sectores especiales.
//!
//! - Lee con el lector tolerante (`mr_io::resilient::read_range`, política `FillAndContinue`): un
//!   sector ilegible o saltado no aborta la búsqueda, pero **nunca** produce una coincidencia. Una
//!   coincidencia de patrón que toca un byte no fiable se descarta y se cuenta
//!   (`rejected_untrusted`); un sector no fiable no se examina como sector especial. Así el relleno
//!   (`BAD!`, `SKIP`) nunca aparece como hallazgo, ni siquiera buscando ese mismo texto.
//! - Memoria acotada: un bloque de lectura (1 MiB) más los últimos `longitud - 1` bytes del bloque
//!   anterior, para encontrar las coincidencias que cruzan el límite entre bloques; resultados
//!   limitados por `max_matches` y tramos no fiables por [`MAX_UNTRUSTED_RUNS`].
//! - Progreso en bytes y cancelación entre bloques (`progress` devuelve `false`): el informe
//!   parcial conserva lo encontrado.

use crate::pattern::Pattern;
use crate::special::{classify_record, classify_sector, uniform, SpecialKind, SpecialSet};
use crate::validity::Validity;
use mr_io::resilient::{read_range, OnError, ReadPolicy};
use mr_io::{BlockDevice, IoError, SectorState};
use std::fmt;

/// Resultados por defecto.
pub const DEFAULT_MAX_MATCHES: usize = 10_000;
/// Máximo de resultados admitido.
pub const MAX_MATCHES: usize = 1_000_000;
/// Tramos de sectores no fiables que se guardan en el informe (el recuento es siempre exacto).
pub const MAX_UNTRUSTED_RUNS: usize = 10_000;
/// Bytes por bloque de lectura.
pub const CHUNK_BYTES: usize = 1024 * 1024;
/// Longitud máxima de un patrón de relleno buscado.
pub const MAX_FILL_LEN: usize = 64;

/// Qué se busca.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchTarget {
    Pattern(Pattern),
    /// Sectores especiales; `fill` es el patrón de la clase `fill` (1 a 64 bytes).
    Special {
        kinds: SpecialSet,
        fill: Vec<u8>,
    },
}

/// Opciones de la búsqueda (desplazamientos en bytes desde el inicio del origen).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOptions {
    /// Primer byte en que puede empezar una coincidencia.
    pub start: u64,
    /// Fin exclusivo (`None` = último sector completo del origen); una coincidencia debe acabar
    /// antes.
    pub end: Option<u64>,
    /// Solo coincidencias cuyo desplazamiento es múltiplo de este valor (1 = cualquiera).
    pub align: u64,
    /// Máximo de resultados (1 a [`MAX_MATCHES`]).
    pub max_matches: usize,
    /// Reintentos por sector ilegible.
    pub retries: u32,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            start: 0,
            end: None,
            align: 1,
            max_matches: DEFAULT_MAX_MATCHES,
            retries: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    Pattern,
    Special(SpecialKind),
}

/// Un resultado: desplazamiento absoluto en el origen y longitud (la del patrón, la del registro
/// FILE/INDX, un sector, o el tramo de sectores consecutivos en `zeros` y `fill`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    pub offset: u64,
    pub len: u64,
    pub kind: MatchKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchStatus {
    Complete,
    Cancelled,
    /// Se alcanzó `max_matches`.
    LimitReached,
}

impl SearchStatus {
    pub fn code(self) -> &'static str {
        match self {
            SearchStatus::Complete => "complete",
            SearchStatus::Cancelled => "cancelled",
            SearchStatus::LimitReached => "limit_reached",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchReport {
    pub matches: Vec<Match>,
    pub status: SearchStatus,
    /// Primer y último byte (exclusivo) del área de búsqueda.
    pub range: (u64, u64),
    /// Bytes recorridos desde el inicio del área.
    pub bytes_scanned: u64,
    /// Sectores no fiables (ilegibles o saltados) recorridos: no se examinan.
    pub untrusted_sectors: u64,
    /// Tramos `(lba, sectores, estado)` no fiables (como mucho [`MAX_UNTRUSTED_RUNS`]).
    pub untrusted_runs: Vec<(u64, u64, SectorState)>,
    pub untrusted_runs_truncated: bool,
    /// Coincidencias de patrón descartadas por tocar bytes no fiables.
    pub rejected_untrusted: u64,
}

/// Error de la búsqueda.
#[derive(Debug)]
pub enum SearchError {
    InvalidArgument(String),
    Io(IoError),
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SearchError::InvalidArgument(m) => write!(f, "argumento no válido: {m}"),
            SearchError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SearchError {}

struct State<'a> {
    target: &'a SearchTarget,
    opts: &'a SearchOptions,
    ss: u64,
    start: u64,
    end: u64,
    report: SearchReport,
    limit: bool,
    /// Patrón: bytes finales del bloque anterior, su posición y sus tramos no fiables (absolutos).
    carry: Vec<u8>,
    carry_at: u64,
    carry_untrusted: Vec<(u64, u64)>,
    /// Tramo abierto de `zeros` o `fill`.
    run: Option<Match>,
}

impl State<'_> {
    fn push(&mut self, m: Match) -> bool {
        if self.report.matches.len() >= self.opts.max_matches {
            self.limit = true;
            return false;
        }
        self.report.matches.push(m);
        if self.report.matches.len() >= self.opts.max_matches {
            self.limit = true;
        }
        true
    }

    fn close_run(&mut self) -> bool {
        match self.run.take() {
            Some(r) => self.push(r),
            None => true,
        }
    }

    fn note_states(&mut self, lba: u64, states: &[SectorState]) {
        for (i, s) in states.iter().enumerate() {
            if s.is_trustworthy() {
                continue;
            }
            self.report.untrusted_sectors += 1;
            let l = lba + i as u64;
            let runs = &mut self.report.untrusted_runs;
            let full = runs.len() >= MAX_UNTRUSTED_RUNS;
            match runs.last_mut() {
                Some(r) if r.0 + r.1 == l && r.2 == *s => r.1 += 1,
                _ if full => self.report.untrusted_runs_truncated = true,
                _ => runs.push((l, 1, *s)),
            }
        }
    }

    fn chunk(&mut self, lba: u64, data: &[u8], states: &[SectorState]) -> bool {
        self.note_states(lba, states);
        let at = lba * self.ss;
        let ok = match self.target {
            SearchTarget::Pattern(p) => self.pattern(p, at, data, states),
            SearchTarget::Special { kinds, fill } => self.special(*kinds, fill, at, data, states),
        };
        self.report.bytes_scanned =
            (at + data.len() as u64).min(self.end) - self.start.min(self.end);
        ok
    }

    fn pattern(&mut self, p: &Pattern, at: u64, data: &[u8], states: &[SectorState]) -> bool {
        let m = p.len();
        let ss = self.ss as usize;
        let (win_at, mut window) = if self.carry.is_empty() {
            (at, Vec::new())
        } else {
            (self.carry_at, std::mem::take(&mut self.carry))
        };
        let base = window.len() as u64;
        window.extend_from_slice(data);
        let untrusted: Vec<(u64, u64)> = self
            .carry_untrusted
            .iter()
            .map(|&(s, l)| (s - win_at, l))
            .chain(
                states
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.is_trustworthy())
                    .map(|(i, _)| (base + (i * ss) as u64, self.ss)),
            )
            .collect();
        let validity = Validity::from_ranges(untrusted);
        let (start, end, align) = (self.start, self.end, self.opts.align.max(1));
        let mut found = Vec::new();
        let mut rejected = 0u64;
        let room = self.opts.max_matches - self.report.matches.len();
        p.for_each_match(&window, |pos| {
            let abs = win_at + pos as u64;
            if abs < start || abs + m as u64 > end || !abs.is_multiple_of(align) {
                return true;
            }
            if !validity.is_trusted(pos as u64, m as u64) {
                rejected += 1;
                return true;
            }
            found.push(abs);
            found.len() < room
        });
        self.report.rejected_untrusted += rejected;
        for abs in found {
            if !self.push(Match {
                offset: abs,
                len: m as u64,
                kind: MatchKind::Pattern,
            }) {
                break;
            }
        }
        // Bytes que pueden empezar una coincidencia que acaba en el bloque siguiente.
        let keep = (m - 1).min(window.len());
        let cut = window.len() - keep;
        self.carry_at = win_at + cut as u64;
        self.carry_untrusted = validity
            .untrusted_ranges()
            .iter()
            .filter(|r| r.1 > cut as u64)
            .map(|&(s, e)| {
                let s = s.max(cut as u64);
                (win_at + s, e - s)
            })
            .collect();
        window.drain(..cut);
        self.carry = window;
        !self.limit
    }

    fn special(
        &mut self,
        kinds: SpecialSet,
        fill: &[u8],
        at: u64,
        data: &[u8],
        states: &[SectorState],
    ) -> bool {
        let ss = self.ss as usize;
        let align = self.opts.align.max(1);
        let inside =
            |abs: u64, s: &State<'_>| abs >= s.start && abs < s.end && abs.is_multiple_of(align);
        for (i, sector) in data.chunks_exact(ss).enumerate() {
            let abs = at + (i * ss) as u64;
            if !states[i].is_trustworthy() {
                if !self.close_run() {
                    return false;
                }
                continue;
            }
            let mut found = Vec::new();
            let mut run_kind = None;
            if inside(abs, self) {
                if let Some(k) = classify_sector(sector).filter(|k| kinds.contains(*k)) {
                    found.push(Match {
                        offset: abs,
                        len: self.ss,
                        kind: MatchKind::Special(k),
                    });
                } else if kinds.contains(SpecialKind::Zeros) && uniform(sector, &[0]) {
                    run_kind = Some(SpecialKind::Zeros);
                } else if kinds.contains(SpecialKind::Fill) && uniform(sector, fill) {
                    run_kind = Some(SpecialKind::Fill);
                }
            }
            if kinds.contains(SpecialKind::FileRecord) || kinds.contains(SpecialKind::IndxBlock) {
                for k in (0..ss).step_by(512) {
                    let pos = abs + k as u64;
                    if !inside(pos, self) {
                        continue;
                    }
                    if let Some((kind, len)) =
                        classify_record(&sector[k..]).filter(|r| kinds.contains(r.0))
                    {
                        found.push(Match {
                            offset: pos,
                            len: u64::from(len),
                            kind: MatchKind::Special(kind),
                        });
                    }
                }
            }
            // Un tramo de ceros o de relleno se alarga mientras sigan sectores de la misma clase.
            let extends = matches!((&self.run, run_kind), (Some(r), Some(k))
                if r.kind == MatchKind::Special(k) && r.offset + r.len == abs);
            if extends {
                if let Some(r) = self.run.as_mut() {
                    r.len += self.ss;
                }
            } else {
                if !self.close_run() {
                    return false;
                }
                self.run = run_kind.map(|k| Match {
                    offset: abs,
                    len: self.ss,
                    kind: MatchKind::Special(k),
                });
            }
            for m in found {
                if !self.push(m) {
                    return false;
                }
            }
            if self.limit {
                return false;
            }
        }
        true
    }
}

/// Busca `target` en `dev` con las opciones dadas. `progress(hechos, total)` en bytes; si devuelve
/// `false`, la búsqueda se cancela y el informe parcial tiene estado
/// [`SearchStatus::Cancelled`]. Solo se examinan sectores completos (los bytes finales que no
/// completan un sector no se buscan).
pub fn search(
    dev: &(impl BlockDevice + ?Sized),
    target: &SearchTarget,
    opts: &SearchOptions,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> Result<SearchReport, SearchError> {
    let bad = |m: String| Err(SearchError::InvalidArgument(m));
    if opts.max_matches == 0 || opts.max_matches > MAX_MATCHES {
        return bad(format!(
            "el máximo de resultados debe estar entre 1 y {MAX_MATCHES}"
        ));
    }
    if opts.align == 0 {
        return bad("la alineación debe ser al menos 1".into());
    }
    if let SearchTarget::Special { kinds, fill } = target {
        if kinds.is_empty() {
            return bad("no se indicó ninguna clase de sector".into());
        }
        if kinds.contains(SpecialKind::Fill) && !(1..=MAX_FILL_LEN).contains(&fill.len()) {
            return bad(format!(
                "el patrón de relleno debe medir de 1 a {MAX_FILL_LEN} bytes"
            ));
        }
    }
    let ss = u64::from(dev.sector_size());
    let limit = dev.sector_count() * ss;
    let end = opts.end.unwrap_or(limit).min(limit);
    if opts.start >= end {
        return bad(format!(
            "área de búsqueda vacía: inicio {} y fin {end} (el origen tiene {limit} bytes en sectores completos)",
            opts.start
        ));
    }
    let lba0 = opts.start / ss;
    let lba1 = end.div_ceil(ss);
    let count = lba1 - lba0;
    let policy = ReadPolicy {
        chunk_sectors: (CHUNK_BYTES as u64 / ss).max(1) as u32,
        retries: opts.retries,
        on_error: OnError::FillAndContinue,
        ..ReadPolicy::default()
    };
    let mut st = State {
        target,
        opts,
        ss,
        start: opts.start,
        end,
        report: SearchReport {
            matches: Vec::new(),
            status: SearchStatus::Complete,
            range: (opts.start, end),
            bytes_scanned: 0,
            untrusted_sectors: 0,
            untrusted_runs: Vec::new(),
            untrusted_runs_truncated: false,
            rejected_untrusted: 0,
        },
        limit: false,
        carry: Vec::new(),
        carry_at: 0,
        carry_untrusted: Vec::new(),
        run: None,
    };
    let total = end - opts.start;
    let r = read_range(
        dev,
        lba0,
        count,
        &policy,
        |lba, data, states| {
            if st.chunk(lba, data, states) {
                Ok(())
            } else {
                Err(IoError::Cancelled)
            }
        },
        |done, _| progress((done * ss).min(total), total),
    );
    let cancelled = match r {
        Ok(_) => false,
        Err(IoError::Cancelled) => !st.limit,
        Err(e) => return Err(SearchError::Io(e)),
    };
    st.close_run();
    st.report.status = if st.limit {
        SearchStatus::LimitReached
    } else if cancelled {
        SearchStatus::Cancelled
    } else {
        SearchStatus::Complete
    };
    Ok(st.report)
}

#[cfg(test)]
mod tests;
