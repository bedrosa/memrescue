//! Planificador de tramos (INV-03 §8.3, SC-02): orden lineal o a saltos por inversión de bits, cola
//! de expansión local acotada y mapa de bits de cobertura.
//!
//! El área se divide en `n` tramos de tamaño fijo. La **secuencia** recorre los índices `0..límite`
//! y asigna a cada uno un tramo: en modo lineal el propio índice; a saltos, el índice con sus
//! `⌈log2 n⌉` bits invertidos (secuencia de van der Corput), descartando los tramos `≥ n`. Cada
//! prefijo de la secuencia a saltos cubre el área de forma uniforme con densidad creciente y la
//! secuencia completa visita cada tramo exactamente una vez.
//!
//! **Expansión local**: cuando un tramo produce registros que llegan a su borde, el motor encola los
//! tramos vecinos; la cola (como mucho [`MAX_QUEUE`] tramos, orden por posición) tiene prioridad sobre
//! la secuencia. Un tramo ya cubierto nunca se vuelve a leer.
//!
//! **Reanudación**: el estado se reconstruye solo con la posición de la secuencia, la cola y los
//! tramos cubiertos por expansión ([`Planner::restore`]); los tramos de la secuencia anteriores a la
//! posición están cubiertos por definición. Determinista: el mismo estado produce el mismo orden.

use std::collections::BTreeSet;

/// Máximo de tramos en la cola de expansión.
pub const MAX_QUEUE: usize = 4096;
/// Tamaño máximo del mapa de bits de cobertura (el tramo crece para no superarlo).
pub const MAX_BITMAP_BYTES: u64 = 16 << 20;

/// Orden del recorrido.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    /// Tramos en orden ascendente (mejor para discos mecánicos).
    Linear,
    /// Inversión de bits del índice: cobertura uniforme creciente (resultados antes).
    Jump,
}

impl ScanMode {
    pub fn code(self) -> &'static str {
        match self {
            ScanMode::Linear => "linear",
            ScanMode::Jump => "jump",
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        match s {
            "linear" => Some(ScanMode::Linear),
            "jump" => Some(ScanMode::Jump),
            _ => None,
        }
    }
}

/// Mapa de bits de tramos cubiertos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Coverage {
    words: Vec<u64>,
    count: u64,
}

impl Coverage {
    pub(crate) fn new(n: u64) -> Self {
        Coverage {
            words: vec![0; n.div_ceil(64) as usize],
            count: 0,
        }
    }

    /// Marca el tramo; `true` si no estaba marcado.
    pub(crate) fn set(&mut self, c: u64) -> bool {
        let (w, b) = ((c / 64) as usize, c % 64);
        let fresh = self.words[w] & (1 << b) == 0;
        if fresh {
            self.words[w] |= 1 << b;
            self.count += 1;
        }
        fresh
    }

    pub(crate) fn get(&self, c: u64) -> bool {
        self.words
            .get((c / 64) as usize)
            .is_some_and(|w| w & (1 << (c % 64)) != 0)
    }

    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    /// Tramos cubiertos en `[first, end)`.
    pub(crate) fn count_in(&self, first: u64, end: u64) -> u64 {
        (first..end).filter(|&c| self.get(c)).count() as u64
    }
}

/// Bits del índice de la secuencia a saltos para `n` tramos (`2^bits ≥ n`).
pub(crate) fn jump_bits(n: u64) -> u32 {
    if n <= 1 {
        0
    } else {
        64 - (n - 1).leading_zeros()
    }
}

/// Tramo que corresponde al índice `j` de la secuencia a saltos.
pub(crate) fn reverse(j: u64, bits: u32) -> u64 {
    if bits == 0 {
        0
    } else {
        j.reverse_bits() >> (64 - bits)
    }
}

/// Origen de un tramo entregado por el planificador.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Sequence,
    Expansion,
}

#[derive(Debug, Clone)]
pub(crate) struct Planner {
    mode: ScanMode,
    n: u64,
    bits: u32,
    /// Longitud de la secuencia (`n` en lineal, `2^bits` a saltos).
    limit: u64,
    /// Siguiente índice de la secuencia.
    pos: u64,
    queue: BTreeSet<u64>,
    covered: Coverage,
}

impl Planner {
    pub(crate) fn new(mode: ScanMode, n: u64) -> Self {
        let bits = jump_bits(n);
        let limit = match mode {
            ScanMode::Linear => n,
            ScanMode::Jump => 1u64 << bits,
        };
        Planner {
            mode,
            n,
            bits,
            limit,
            pos: 0,
            queue: BTreeSet::new(),
            covered: Coverage::new(n),
        }
    }

    /// Reconstruye el estado de un punto de control: posición de la secuencia, cola pendiente y
    /// tramos cubiertos por expansión `[first, end)`.
    pub(crate) fn restore(
        mode: ScanMode,
        n: u64,
        pos: u64,
        queue: impl IntoIterator<Item = u64>,
        expanded: impl IntoIterator<Item = (u64, u64)>,
    ) -> Self {
        let mut p = Planner::new(mode, n);
        p.pos = pos.min(p.limit);
        for j in 0..p.pos {
            let c = p.chunk_of(j);
            if c < n {
                p.covered.set(c);
            }
        }
        for (a, b) in expanded {
            for c in a..b.min(n) {
                p.covered.set(c);
            }
        }
        for c in queue {
            p.enqueue(c);
        }
        p
    }

    fn chunk_of(&self, j: u64) -> u64 {
        match self.mode {
            ScanMode::Linear => j,
            ScanMode::Jump => reverse(j, self.bits),
        }
    }

    /// Siguiente tramo por cubrir: primero la cola de expansión (por posición), después la
    /// secuencia. `None` cuando todo está cubierto.
    pub(crate) fn next(&mut self) -> Option<(u64, Origin)> {
        while let Some(c) = self.queue.pop_first() {
            if !self.covered.get(c) {
                return Some((c, Origin::Expansion));
            }
        }
        while self.pos < self.limit {
            let c = self.chunk_of(self.pos);
            self.pos += 1;
            if c < self.n && !self.covered.get(c) {
                return Some((c, Origin::Sequence));
            }
        }
        None
    }

    /// Encola un vecino (si existe, no está cubierto y cabe en la cola).
    pub(crate) fn enqueue(&mut self, c: u64) {
        if c < self.n && !self.covered.get(c) && self.queue.len() < MAX_QUEUE {
            self.queue.insert(c);
        }
    }

    pub(crate) fn mark(&mut self, c: u64) {
        self.covered.set(c);
    }

    pub(crate) fn position(&self) -> u64 {
        self.pos
    }

    pub(crate) fn queue(&self) -> impl Iterator<Item = u64> + '_ {
        self.queue.iter().copied()
    }

    pub(crate) fn covered(&self) -> &Coverage {
        &self.covered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(mode: ScanMode, n: u64) -> Vec<u64> {
        let mut p = Planner::new(mode, n);
        let mut v = Vec::new();
        while let Some((c, o)) = p.next() {
            assert_eq!(o, Origin::Sequence);
            p.mark(c);
            v.push(c);
        }
        v
    }

    /// El orden a saltos es una permutación exacta de `0..n` para cualquier `n`, y determinista.
    #[test]
    fn jump_order_is_an_exact_permutation() {
        for n in (1..=300).chain([1023, 1024, 1025, 4097]) {
            let v = order(ScanMode::Jump, n);
            let mut s = v.clone();
            s.sort_unstable();
            assert_eq!(s, (0..n).collect::<Vec<_>>(), "n = {n}");
            assert_eq!(v, order(ScanMode::Jump, n));
        }
        assert_eq!(order(ScanMode::Linear, 5), vec![0, 1, 2, 3, 4]);
    }

    /// Cada prefijo a saltos reparte los tramos: los 4 primeros de 16 caen en cada cuarto.
    #[test]
    fn jump_prefix_is_spread_out() {
        assert_eq!(&order(ScanMode::Jump, 16)[..4], &[0, 8, 4, 12]);
        let v = order(ScanMode::Jump, 1000);
        let mut quarters = [0; 4];
        for &c in &v[..64] {
            quarters[(c * 4 / 1000) as usize] += 1;
        }
        assert!(
            quarters.iter().all(|&q| (12..=20).contains(&q)),
            "{quarters:?}"
        );
    }

    /// La cola de expansión tiene prioridad, no repite tramos y está acotada.
    #[test]
    fn expansion_queue_has_priority_and_bounds() {
        let mut p = Planner::new(ScanMode::Jump, 16);
        let (c, _) = p.next().unwrap();
        assert_eq!(c, 0);
        p.mark(0);
        p.enqueue(1);
        p.enqueue(0); // cubierto: no entra
        p.enqueue(99); // fuera: no entra
        assert_eq!(p.next(), Some((1, Origin::Expansion)));
        p.mark(1);
        let mut seen = vec![0, 1];
        while let Some((c, _)) = p.next() {
            p.mark(c);
            seen.push(c);
        }
        seen.sort_unstable();
        assert_eq!(seen, (0..16).collect::<Vec<_>>());
        let mut big = Planner::new(ScanMode::Linear, 10_000);
        for c in 0..10_000 {
            big.enqueue(c);
        }
        assert_eq!(big.queue().count(), MAX_QUEUE);
    }

    /// Restaurar un punto de control continúa exactamente igual que sin interrupción.
    #[test]
    fn restore_continues_identically() {
        for mode in [ScanMode::Linear, ScanMode::Jump] {
            let mut a = Planner::new(mode, 100);
            let mut full = Vec::new();
            let mut cut = None;
            while let Some((c, _)) = a.next() {
                a.mark(c);
                full.push(c);
                if full.len() == 37 {
                    cut = Some((a.position(), a.queue().collect::<Vec<_>>()));
                }
            }
            let (pos, q) = cut.unwrap();
            let mut b = Planner::restore(mode, 100, pos, q, []);
            let mut rest = Vec::new();
            while let Some((c, _)) = b.next() {
                b.mark(c);
                rest.push(c);
            }
            assert_eq!(rest, full[37..].to_vec(), "{mode:?}");
            assert_eq!(b.covered().count(), 100);
        }
    }
}
