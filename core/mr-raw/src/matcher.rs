//! Emparejador de cabeceras (INV-02 §7.3).
//!
//! Las cabeceras activas de la biblioteca se compilan en grupos por «sonda»: el desplazamiento
//! (respecto al inicio candidato) de su primer byte totalmente fijo. Para cada inicio candidato
//! se consulta, por cada sonda distinta, una tabla de 256 entradas con el byte de esa posición;
//! solo las cabeceras de esa entrada se comparan enteras. Las cabeceras con desplazamiento
//! variable `[min, max]` se buscan en `[p + min, p + min + g − 1] ∩ [p + min, p + max]` (g =
//! granularidad): así cada aparición del patrón se atribuye a un solo inicio, el candidato más
//! cercano por delante (en modo byte, exactamente `p = aparición − min`).
//!
//! Un acierto cuyos bytes tocan un sector no fiable se descarta (§7.10): el relleno de un sector
//! ilegible nunca es una firma.

use crate::library::Library;
use crate::pattern::Pattern;

/// Acierto de cabecera en un inicio candidato.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    /// Desplazamiento absoluto del inicio del fichero.
    pub pos: u64,
    pub type_idx: usize,
    pub header_idx: usize,
    pub reliable: bool,
    /// Desplazamiento de la firma respecto a `pos` (bytes previos en los tipos que los admiten).
    pub header_off: u32,
}

struct Entry {
    type_idx: usize,
    header_idx: usize,
    pattern: Pattern,
    min_off: usize,
    max_off: usize,
    reliable: bool,
}

/// Cabeceras compiladas.
pub struct Matcher {
    entries: Vec<Entry>,
    /// Sondas: (desplazamiento, tabla byte → entradas de desplazamiento fijo).
    probes: Vec<(usize, Vec<Vec<u16>>)>,
    /// Entradas sin ancla o de desplazamiento variable (se comparan siempre).
    others: Vec<u16>,
    margin: usize,
}

/// Contadores del emparejador.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchStats {
    /// Inicios candidatos en sectores no fiables (no se intentan).
    pub unverifiable_starts: u64,
    /// Coincidencias descartadas porque tocan bytes no fiables.
    pub untrusted_matches: u64,
}

impl Matcher {
    pub fn new(lib: &Library) -> Matcher {
        let mut entries = Vec::new();
        for (ti, t) in lib.types.iter().enumerate() {
            for (hi, h) in t.headers.iter().enumerate().filter(|(_, h)| h.enabled) {
                entries.push(Entry {
                    type_idx: ti,
                    header_idx: hi,
                    pattern: h.pattern.clone(),
                    min_off: h.min_offset,
                    max_off: h.max_offset,
                    reliable: h.reliable,
                });
            }
        }
        let mut probes: Vec<(usize, Vec<Vec<u16>>)> = Vec::new();
        let mut others = Vec::new();
        let mut margin = 0;
        for (i, e) in entries.iter().enumerate() {
            margin = margin.max(e.max_off + e.pattern.max_len());
            match e.pattern.anchor() {
                Some((a, v)) if e.min_off == e.max_off => {
                    let probe = e.min_off + a;
                    let slot = match probes.iter().position(|(p, _)| *p == probe) {
                        Some(s) => s,
                        None => {
                            probes.push((probe, vec![Vec::new(); 256]));
                            probes.len() - 1
                        }
                    };
                    probes[slot].1[usize::from(v)].push(i as u16);
                }
                _ => others.push(i as u16),
            }
        }
        probes.sort_by_key(|(p, _)| *p);
        Matcher {
            entries,
            probes,
            others,
            margin,
        }
    }

    /// Bytes que necesita un inicio candidato por delante (máximo de desplazamiento + longitud).
    pub fn margin(&self) -> usize {
        self.margin
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Compara una entrada con su desplazamiento en `[lo, hi]` desde `rel`; devuelve el
    /// desplazamiento de la primera coincidencia fiable.
    fn try_entry(
        &self,
        e: &Entry,
        buf: &[u8],
        rel: usize,
        gran: usize,
        trusted: &dyn Fn(usize, usize) -> bool,
        stats: &mut MatchStats,
    ) -> Option<u32> {
        let hi = e.max_off.min(e.min_off + gran - 1);
        for o in e.min_off..=hi {
            let at = rel + o;
            if at >= buf.len() {
                return None;
            }
            if let Some(len) = e.pattern.match_at(&buf[at..]) {
                if trusted(at, at + len) {
                    return Some(o as u32);
                }
                stats.untrusted_matches += 1;
            }
        }
        None
    }

    /// Busca cabeceras en los inicios candidatos `starts` (relativos a `buf`, que incluye el
    /// margen) y añade los aciertos a `out` en orden de posición y, en la misma posición, de tipo.
    /// `trusted(a, b)` dice si los bytes `[a, b)` de `buf` son fiables. Un tipo da como mucho un
    /// acierto por posición.
    #[allow(clippy::too_many_arguments)]
    pub fn scan(
        &self,
        buf: &[u8],
        base: u64,
        starts: impl Iterator<Item = usize>,
        gran: usize,
        trusted: &dyn Fn(usize, usize) -> bool,
        out: &mut Vec<Hit>,
        stats: &mut MatchStats,
    ) {
        let mut here: Vec<(u16, u32)> = Vec::new();
        for rel in starts {
            if !trusted(rel, rel + 1) {
                stats.unverifiable_starts += 1;
                continue;
            }
            here.clear();
            for (probe, table) in &self.probes {
                let Some(&b) = buf.get(rel + probe) else {
                    break;
                };
                for &i in &table[usize::from(b)] {
                    let e = &self.entries[usize::from(i)];
                    if let Some(o) = self.try_entry(e, buf, rel, 1, trusted, stats) {
                        here.push((i, o));
                    }
                }
            }
            for &i in &self.others {
                let e = &self.entries[usize::from(i)];
                if let Some(o) = self.try_entry(e, buf, rel, gran, trusted, stats) {
                    here.push((i, o));
                }
            }
            if here.is_empty() {
                continue;
            }
            here.sort_by_key(|(i, _)| {
                let e = &self.entries[usize::from(*i)];
                (e.type_idx, e.header_idx)
            });
            let mut last_type = usize::MAX;
            for &(i, o) in &here {
                let e = &self.entries[usize::from(i)];
                if e.type_idx == last_type {
                    continue;
                }
                last_type = e.type_idx;
                out.push(Hit {
                    pos: base + rel as u64,
                    type_idx: e.type_idx,
                    header_idx: e.header_idx,
                    reliable: e.reliable,
                    header_off: o,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> Library {
        let (l, _) = Library::parse(
            r#"
[[tipo]]
id = "aa"
extensiones = ["aa"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = '"AAAA" 01'
[[tipo]]
id = "bb"
extensiones = ["bb"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = '"BBBX"'
  desplazamiento = [2, 40]
[[tipo]]
id = "cc"
extensiones = ["cc"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = '"CD" ?? "CE"'
  desplazamiento = 8
"#,
            "t",
        )
        .unwrap();
        l
    }

    fn all(_: usize, _: usize) -> bool {
        true
    }

    #[test]
    fn byte_mode_equals_naive_search() {
        let m = Matcher::new(&lib());
        assert_eq!(m.margin(), 44);
        let mut buf = vec![0u8; 3000];
        buf[100..105].copy_from_slice(b"AAAA\x01");
        buf[707..711].copy_from_slice(b"BBBX");
        buf[1508..1513].copy_from_slice(b"CDxCE");
        // Cerca del final (en el margen del bloque siguiente).
        buf[2990..2995].copy_from_slice(b"AAAA\x01");
        let mut out = Vec::new();
        let mut st = MatchStats::default();
        m.scan(&buf, 1000, 0..2995, 1, &all, &mut out, &mut st);
        let got: Vec<(u64, usize)> = out.iter().map(|h| (h.pos, h.type_idx)).collect();
        assert_eq!(got, vec![(1100, 0), (1705, 1), (2500, 2), (3990, 0)]);
    }

    #[test]
    fn variable_offset_is_attributed_to_the_nearest_start() {
        let m = Matcher::new(&lib());
        let mut buf = vec![0u8; 4096];
        buf[512 + 30..512 + 34].copy_from_slice(b"BBBX");
        let mut out = Vec::new();
        let mut st = MatchStats::default();
        m.scan(
            &buf,
            0,
            (0..4096).step_by(512),
            512,
            &all,
            &mut out,
            &mut st,
        );
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].pos, out[0].header_off), (512, 30));
        // Ningún inicio candidato lo tiene dentro de [min, max]: no hay acierto.
        let mut b2 = vec![0u8; 4096];
        b2[1024 + 1..1024 + 5].copy_from_slice(b"BBBX");
        let mut out = Vec::new();
        m.scan(&b2, 0, (0..4096).step_by(512), 512, &all, &mut out, &mut st);
        assert!(out.is_empty());
    }

    #[test]
    fn untrusted_bytes_never_match() {
        let m = Matcher::new(&lib());
        let mut buf = vec![0u8; 2048];
        buf[512..517].copy_from_slice(b"AAAA\x01");
        buf[1024..1029].copy_from_slice(b"AAAA\x01");
        // Sector 1 (512..1024) no fiable; el acierto de 1024 sí lo es.
        let t = |a: usize, b: usize| b <= 512 || a >= 1024;
        let mut out = Vec::new();
        let mut st = MatchStats::default();
        m.scan(&buf, 0, (0..2048).step_by(512), 512, &t, &mut out, &mut st);
        assert_eq!(out.iter().map(|h| h.pos).collect::<Vec<_>>(), vec![1024]);
        assert_eq!(st.unverifiable_starts, 1);
        // Un patrón que empieza en un sector fiable y entra en uno no fiable se descarta.
        let mut b2 = vec![0u8; 2048];
        b2[510..515].copy_from_slice(b"AAAA\x01");
        let mut out = Vec::new();
        m.scan(&b2, 0, 0..1024, 1, &t, &mut out, &mut st);
        assert!(out.is_empty());
        assert_eq!(st.untrusted_matches, 1);
    }
}
