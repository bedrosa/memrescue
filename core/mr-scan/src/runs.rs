//! Corridas (INV-03 §8.5): compactación de registros `FILE` con el mismo anclaje.
//!
//! Una corrida agrupa registros con la misma clave `(clase, tamaño de registro, anclaje)`, donde el
//! anclaje es `posición − número × tamaño`: en un tramo contiguo de la MFT es constante. Dos
//! registros (o corridas) de la misma clave se funden si entre sus números quedan como mucho
//! [`GAP`] huecos (registros vacíos, dañados o aún no escaneados). Una corrida guarda el primer y el
//! último número y recuentos aditivos (válidos, en uso, directorios) y el rango de LSN, así que la
//! fusión es asociativa y conmutativa: el resultado final no depende del orden de los tramos
//! (lineal o a saltos, con o sin interrupciones). Los huecos se deducen: `último − primero + 1 −
//! válidos`.

use std::collections::BTreeMap;

/// Huecos máximos entre registros de la misma corrida.
pub const GAP: u64 = 16;

/// Clase de corrida.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RunKind {
    /// Registros `FILE` válidos.
    File,
    /// Registros con firma y número legibles pero dañados (fixups, `BAAD`, cabecera).
    FileBad,
}

impl RunKind {
    pub fn code(self) -> &'static str {
        match self {
            RunKind::File => "file",
            RunKind::FileBad => "file_bad",
        }
    }
}

/// Corrida de registros.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Run {
    pub kind: RunKind,
    pub record_size: u32,
    pub anchor: i64,
    pub first: u64,
    pub last: u64,
    pub valid: u64,
    pub in_use: u64,
    pub dirs: u64,
    pub lsn_min: u64,
    pub lsn_max: u64,
}

impl Run {
    /// Corrida de un solo registro.
    pub fn single(kind: RunKind, record_size: u32, anchor: i64, number: u64) -> Self {
        Run {
            kind,
            record_size,
            anchor,
            first: number,
            last: number,
            valid: 1,
            in_use: 0,
            dirs: 0,
            lsn_min: 0,
            lsn_max: 0,
        }
    }

    /// `true` si `other` (misma clave) está a distancia de fusión.
    pub fn touches(&self, other: &Run) -> bool {
        self.key() == other.key()
            && other.first <= self.last.saturating_add(GAP + 1)
            && self.first <= other.last.saturating_add(GAP + 1)
    }

    pub fn key(&self) -> (RunKind, u32, i64) {
        (self.kind, self.record_size, self.anchor)
    }

    /// Une dos corridas de la misma clave (sin solape de registros: sumas exactas).
    pub fn merge(&self, o: &Run) -> Run {
        let lsn = |a: &Run| (a.lsn_min, a.lsn_max, a.kind == RunKind::File);
        let (lsn_min, lsn_max) = match (lsn(self), lsn(o)) {
            ((a0, a1, true), (b0, b1, true)) => (a0.min(b0), a1.max(b1)),
            _ => (0, 0),
        };
        Run {
            first: self.first.min(o.first),
            last: self.last.max(o.last),
            valid: self.valid + o.valid,
            in_use: self.in_use + o.in_use,
            dirs: self.dirs + o.dirs,
            lsn_min,
            lsn_max,
            ..*self
        }
    }

    /// Posición del primer registro.
    pub fn pos_first(&self) -> i64 {
        self.anchor + self.first as i64 * i64::from(self.record_size)
    }

    /// Posición siguiente al último registro.
    pub fn pos_end(&self) -> i64 {
        self.anchor + (self.last as i64 + 1) * i64::from(self.record_size)
    }
}

/// Agregador en memoria de los hallazgos de un lote (memoria acotada por el lote).
#[derive(Debug, Default)]
pub struct Aggregator {
    map: BTreeMap<(RunKind, u32, i64), Vec<Run>>,
    runs: usize,
}

impl Aggregator {
    /// Añade una corrida fundiéndola con las que toca (hasta un punto fijo).
    pub fn add(&mut self, r: Run) {
        let v = self.map.entry(r.key()).or_default();
        let mut cur = r;
        while let Some(i) = v.iter().position(|x| x.touches(&cur)) {
            cur = v.swap_remove(i).merge(&cur);
            self.runs -= 1;
        }
        v.push(cur);
        self.runs += 1;
    }

    /// Corridas abiertas.
    pub fn len(&self) -> usize {
        self.runs
    }

    pub fn is_empty(&self) -> bool {
        self.runs == 0
    }

    /// Vacía el agregador en orden determinista.
    pub fn drain(&mut self) -> Vec<Run> {
        let mut out: Vec<Run> = std::mem::take(&mut self.map)
            .into_values()
            .flatten()
            .collect();
        out.sort_unstable();
        self.runs = 0;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(anchor: i64, n: u64) -> Run {
        let mut r = Run::single(RunKind::File, 1024, anchor, n);
        r.in_use = 1;
        r.lsn_min = n;
        r.lsn_max = n;
        r
    }

    /// Mismo resultado sea cual sea el orden de llegada.
    #[test]
    fn merging_is_order_independent() {
        let nums: Vec<u64> = (0..40).chain(50..60).chain(100..105).collect();
        let mut expected = None;
        let mut rng = mr_fs_ntfs::testvol::xorshift(3);
        for _ in 0..50 {
            let mut v = nums.clone();
            for i in (1..v.len()).rev() {
                v.swap(i, (rng() % (i as u64 + 1)) as usize);
            }
            let mut a = Aggregator::default();
            for n in v {
                a.add(file(4096, n));
            }
            let got = a.drain();
            match &expected {
                None => expected = Some(got),
                Some(e) => assert_eq!(&got, e),
            }
        }
        let e = expected.unwrap();
        // 0..40 y 50..60 se funden (9 huecos); 100..105 queda aparte (40 huecos).
        assert_eq!(e.len(), 2);
        assert_eq!((e[0].first, e[0].last, e[0].valid), (0, 59, 50));
        assert_eq!((e[0].lsn_min, e[0].lsn_max), (0, 59));
        assert_eq!((e[1].first, e[1].last, e[1].valid), (100, 104, 5));
    }

    /// Claves distintas (anclaje, tamaño o clase) nunca se funden.
    #[test]
    fn different_keys_stay_apart() {
        let mut a = Aggregator::default();
        a.add(file(0, 1));
        a.add(file(1024, 2));
        a.add(Run::single(RunKind::FileBad, 1024, 0, 2));
        a.add(Run::single(RunKind::File, 4096, 0, 2));
        assert_eq!(a.len(), 4);
        assert_eq!(a.drain().len(), 4);
        assert!(a.is_empty());
    }

    #[test]
    fn positions() {
        let r = file(-2048, 5).merge(&file(-2048, 7));
        assert_eq!(r.pos_first(), 3 * 1024);
        assert_eq!(r.pos_end(), 6 * 1024);
    }
}
