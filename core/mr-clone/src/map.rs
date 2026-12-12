//! Mapa del clonado: estado de cada unidad (sector) del origen, en tramos contiguos.
//!
//! Los estados son los de un mapfile de GNU ddrescue (`docs/formatos/clonado.md`): no intentado,
//! sin recortar, sin raspar, ilegible y copiado. El mapa cubre siempre `[0, unidades)` sin huecos
//! ni solapes, dos tramos contiguos nunca tienen el mismo estado y los recuentos por estado son
//! exactos. La memoria está acotada por [`MAX_RUNS`]: un cambio que lo superaría se rechaza con
//! [`MapError::TooFragmented`] antes de aplicarse (el mapa no cambia).

use std::collections::BTreeMap;

use mr_io::resilient::ValidityMap;
use mr_io::SectorState;
use thiserror::Error;

/// Máximo de tramos del mapa (memoria acotada: unos 48 MiB en el peor caso).
pub const MAX_RUNS: usize = 1_000_000;

/// Estado de un tramo del mapa (los cinco tipos de bloque de un mapfile de GNU ddrescue).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Status {
    /// `?`: todavía no se ha intentado leer.
    NonTried,
    /// `*`: falló una lectura por bloques; falta recortar sus bordes sector a sector.
    NonTrimmed,
    /// `/`: falló y ya se recortó; falta leer su interior sector a sector.
    NonScraped,
    /// `-`: sector ilegible tras leerlo individualmente.
    Bad,
    /// `+`: copiado (leído o disperso en el origen).
    Finished,
}

impl Status {
    pub const ALL: [Status; 5] = [
        Status::NonTried,
        Status::NonTrimmed,
        Status::NonScraped,
        Status::Bad,
        Status::Finished,
    ];

    /// Carácter del mapfile de GNU ddrescue.
    pub fn as_char(self) -> char {
        match self {
            Status::NonTried => '?',
            Status::NonTrimmed => '*',
            Status::NonScraped => '/',
            Status::Bad => '-',
            Status::Finished => '+',
        }
    }

    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => Status::NonTried,
            '*' => Status::NonTrimmed,
            '/' => Status::NonScraped,
            '-' => Status::Bad,
            '+' => Status::Finished,
            _ => return None,
        })
    }

    /// Código estable (listas de rangos, JSON).
    pub fn code(self) -> &'static str {
        match self {
            Status::NonTried => "no_intentado",
            Status::NonTrimmed => "sin_recortar",
            Status::NonScraped => "sin_raspar",
            Status::Bad => "ilegible",
            Status::Finished => "copiado",
        }
    }

    /// Estado de validez equivalente (ADR-019): copiado = leído; ilegible = ilegible; sin
    /// recortar y sin raspar = saltado (en el destino llevan el relleno de saltados). Los no
    /// intentados no tienen equivalente: no se escribieron.
    pub fn sector_state(self) -> Option<SectorState> {
        match self {
            Status::Finished => Some(SectorState::Read),
            Status::Bad => Some(SectorState::Unreadable),
            Status::NonTrimmed | Status::NonScraped => Some(SectorState::Skipped),
            Status::NonTried => None,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MapError {
    #[error("el mapa del clonado tendría más de {max} tramos (origen demasiado fragmentado por errores)")]
    TooFragmented { max: usize },
    #[error("tramo no válido del mapa: unidades {start}..{end} (el origen tiene {units})")]
    InvalidRange { start: u64, end: u64, units: u64 },
    #[error("los tramos del mapa no cubren exactamente el origen: {0}")]
    Coverage(String),
}

/// Mapa del clonado en unidades (sectores; la última puede ser parcial, ver
/// [`crate::Geometry`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneMap {
    /// inicio → (fin exclusivo, estado).
    runs: BTreeMap<u64, (u64, Status)>,
    units: u64,
    counts: [u64; 5],
}

impl CloneMap {
    /// Mapa de `units` unidades, todas no intentadas (`units` > 0).
    pub fn new(units: u64) -> Self {
        let mut runs = BTreeMap::new();
        let mut counts = [0; 5];
        if units > 0 {
            runs.insert(0, (units, Status::NonTried));
            counts[Status::NonTried.index()] = units;
        }
        Self {
            runs,
            units,
            counts,
        }
    }

    /// Mapa a partir de tramos `(inicio, fin, estado)` ordenados que cubren exactamente
    /// `[0, units)`. Los tramos contiguos del mismo estado se fusionan.
    pub fn from_runs(
        units: u64,
        runs: impl IntoIterator<Item = (u64, u64, Status)>,
    ) -> Result<Self, MapError> {
        let mut map = Self {
            runs: BTreeMap::new(),
            units,
            counts: [0; 5],
        };
        let mut next = 0u64;
        let mut last: Option<(u64, u64, Status)> = None;
        for (s, e, st) in runs {
            if s != next || e <= s || e > units {
                return Err(MapError::Coverage(format!(
                    "tramo {s}..{e} después de {next} (total {units})"
                )));
            }
            next = e;
            last = match last {
                Some((ls, _, lst)) if lst == st => Some((ls, e, st)),
                Some((ls, le, lst)) => {
                    map.insert_run(ls, le, lst)?;
                    Some((s, e, st))
                }
                None => Some((s, e, st)),
            };
        }
        if let Some((ls, le, lst)) = last {
            map.insert_run(ls, le, lst)?;
        }
        if next != units {
            return Err(MapError::Coverage(format!(
                "los tramos terminan en {next}, el origen tiene {units}"
            )));
        }
        Ok(map)
    }

    fn insert_run(&mut self, s: u64, e: u64, st: Status) -> Result<(), MapError> {
        if self.runs.len() >= MAX_RUNS {
            return Err(MapError::TooFragmented { max: MAX_RUNS });
        }
        self.runs.insert(s, (e, st));
        self.counts[st.index()] += e - s;
        Ok(())
    }

    pub fn units(&self) -> u64 {
        self.units
    }

    /// Número exacto de unidades con `status`.
    pub fn count(&self, status: Status) -> u64 {
        self.counts[status.index()]
    }

    /// Número de tramos.
    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    /// Tramos `(inicio, fin, estado)` en orden.
    pub fn runs(&self) -> impl Iterator<Item = (u64, u64, Status)> + '_ {
        self.runs.iter().map(|(&s, &(e, st))| (s, e, st))
    }

    /// Tramo que contiene la unidad `u` (`u < units`).
    fn run_at(&self, u: u64) -> Option<(u64, u64, Status)> {
        self.runs
            .range(..=u)
            .next_back()
            .map(|(&s, &(e, st))| (s, e, st))
            .filter(|&(_, e, _)| e > u)
    }

    /// Estado de la unidad `u`.
    pub fn status_at(&self, u: u64) -> Option<Status> {
        self.run_at(u).map(|r| r.2)
    }

    /// Divide el tramo que contiene `p` para que empiece uno en `p` (sin cambiar estados).
    fn split_at(&mut self, p: u64) {
        if p == 0 || p >= self.units {
            return;
        }
        if let Some((s, e, st)) = self.run_at(p) {
            if s < p {
                self.runs.insert(s, (p, st));
                self.runs.insert(p, (e, st));
            }
        }
    }

    /// Marca `[start, end)` con `status`. Falla sin cambiar nada si el rango no es válido o si el
    /// mapa superaría [`MAX_RUNS`].
    pub fn set(&mut self, start: u64, end: u64, status: Status) -> Result<(), MapError> {
        if start >= end || end > self.units {
            return Err(MapError::InvalidRange {
                start,
                end,
                units: self.units,
            });
        }
        if self.runs.len() + 2 > MAX_RUNS {
            return Err(MapError::TooFragmented { max: MAX_RUNS });
        }
        self.split_at(start);
        self.split_at(end);
        let keys: Vec<u64> = self.runs.range(start..end).map(|(&k, _)| k).collect();
        for k in keys {
            if let Some((e, st)) = self.runs.remove(&k) {
                self.counts[st.index()] -= e - k;
            }
        }
        let (mut s, mut e) = (start, end);
        // Fusión con el anterior y el siguiente si tienen el mismo estado.
        if let Some((&ps, &(pe, pst))) = self.runs.range(..s).next_back() {
            if pe == s && pst == status {
                self.runs.remove(&ps);
                self.counts[status.index()] -= pe - ps;
                s = ps;
            }
        }
        if let Some(&(ne, nst)) = self.runs.get(&e) {
            if nst == status {
                self.runs.remove(&e);
                self.counts[status.index()] -= ne - e;
                e = ne;
            }
        }
        self.runs.insert(s, (e, status));
        self.counts[status.index()] += e - s;
        Ok(())
    }

    /// Primer tramo con `status` que termina después de `pos`, recortado para empezar en `pos`
    /// como pronto: `(inicio, fin)`.
    pub fn next_forward(&self, pos: u64, status: Status) -> Option<(u64, u64)> {
        let first = self.run_at(pos).map(|r| r.0).unwrap_or(pos);
        self.runs
            .range(first..)
            .find(|(_, &(e, st))| st == status && e > pos)
            .map(|(&s, &(e, _))| (s.max(pos), e))
    }

    /// Último tramo con `status` que empieza antes de `pos`, recortado para terminar en `pos`
    /// como tarde: `(inicio, fin)`.
    pub fn next_backward(&self, pos: u64, status: Status) -> Option<(u64, u64)> {
        self.runs
            .range(..pos)
            .rev()
            .find(|(_, &(_, st))| st == status)
            .map(|(&s, &(e, _))| (s, e.min(pos)))
    }

    /// Estado del tramo que termina justo en `start` (`None` al principio).
    pub fn status_before(&self, start: u64) -> Option<Status> {
        start.checked_sub(1).and_then(|u| self.status_at(u))
    }

    /// Estado del tramo que empieza justo en `end` (`None` al final).
    pub fn status_after(&self, end: u64) -> Option<Status> {
        self.status_at(end)
    }

    /// Mapa de validez equivalente (ADR-019), en unidades: los no intentados quedan como huecos.
    pub fn validity_map(&self) -> ValidityMap {
        let mut v = ValidityMap::new();
        for (s, e, st) in self.runs() {
            if let Some(state) = st.sector_state() {
                v.push(s, e - s, state);
            }
        }
        v
    }

    /// Comprobación interna de las invariantes (pruebas).
    #[cfg(test)]
    pub(crate) fn check(&self) {
        let mut next = 0;
        let mut prev: Option<Status> = None;
        let mut counts = [0u64; 5];
        for (s, e, st) in self.runs() {
            assert_eq!(s, next, "hueco o solape en {s}");
            assert!(e > s);
            assert_ne!(prev, Some(st), "tramos contiguos del mismo estado en {s}");
            counts[st.index()] += e - s;
            prev = Some(st);
            next = e;
        }
        assert_eq!(next, self.units);
        assert_eq!(counts, self.counts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Status::*;

    /// Modelo trivial: un estado por unidad.
    fn model_runs(v: &[Status]) -> Vec<(u64, u64, Status)> {
        let mut out: Vec<(u64, u64, Status)> = Vec::new();
        for (i, &st) in v.iter().enumerate() {
            let i = i as u64;
            match out.last_mut() {
                Some(l) if l.2 == st => l.1 = i + 1,
                _ => out.push((i, i + 1, st)),
            }
        }
        out
    }

    #[test]
    fn set_against_a_per_unit_model() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for units in [1u64, 2, 7, 64, 300] {
            let mut map = CloneMap::new(units);
            let mut model = vec![NonTried; units as usize];
            for _ in 0..400 {
                let a = rnd(units);
                let b = a + 1 + rnd(units - a);
                let st = Status::ALL[rnd(5) as usize];
                map.set(a, b, st).unwrap();
                for m in &mut model[a as usize..b as usize] {
                    *m = st;
                }
                map.check();
                assert_eq!(map.runs().collect::<Vec<_>>(), model_runs(&model));
                for st in Status::ALL {
                    let n = model.iter().filter(|&&m| m == st).count() as u64;
                    assert_eq!(map.count(st), n);
                }
                let pos = rnd(units + 1);
                let fwd = model
                    .iter()
                    .enumerate()
                    .skip(pos as usize)
                    .find(|(_, &m)| m == Bad)
                    .map(|(i, _)| i as u64);
                assert_eq!(map.next_forward(pos, Bad).map(|r| r.0), fwd);
                let bwd = model[..pos as usize]
                    .iter()
                    .rposition(|&m| m == Bad)
                    .map(|i| i as u64 + 1);
                assert_eq!(map.next_backward(pos, Bad).map(|r| r.1), bwd);
            }
            let again = CloneMap::from_runs(units, map.runs()).unwrap();
            assert_eq!(again, map);
        }
    }

    #[test]
    fn invalid_ranges_and_coverage_are_typed_errors() {
        let mut m = CloneMap::new(10);
        assert!(matches!(
            m.set(5, 5, Bad),
            Err(MapError::InvalidRange { .. })
        ));
        assert!(matches!(
            m.set(5, 11, Bad),
            Err(MapError::InvalidRange { .. })
        ));
        assert!(CloneMap::from_runs(10, [(0, 5, Bad)]).is_err());
        assert!(CloneMap::from_runs(10, [(0, 5, Bad), (6, 10, Bad)]).is_err());
        assert!(CloneMap::from_runs(10, [(0, 5, Bad), (4, 10, Bad)]).is_err());
        let m = CloneMap::from_runs(10, [(0, 5, Bad), (5, 10, Bad)]).unwrap();
        assert_eq!(m.run_count(), 1);
    }

    #[test]
    fn validity_map_keeps_unreadable_and_skipped_apart() {
        let m = CloneMap::from_runs(
            10,
            [
                (0, 2, Finished),
                (2, 3, Bad),
                (3, 5, NonScraped),
                (5, 6, NonTrimmed),
                (6, 10, NonTried),
            ],
        )
        .unwrap();
        let v = m.validity_map();
        assert_eq!(v.count(SectorState::Read), 2);
        assert_eq!(v.count(SectorState::Unreadable), 1);
        assert_eq!(v.count(SectorState::Skipped), 3);
        assert_eq!(v.total(), 6);
        assert!(!v.all_trustworthy());
    }
}
