//! Patrones de firma (INV-02 §7.2): sintaxis propia, compilación y comparación.
//!
//! Gramática (los espacios separan elementos y se ignoran):
//!
//! ```text
//! patron   = elemento { elemento } ;
//! elemento = byte | mascara | comodin | salto | texto | rango ;
//! byte     = HEX HEX ;                       4B
//! mascara  = HEX HEX "/" HEX HEX ;           valor/máscara: 02/03 fija los dos bits bajos
//! comodin  = "??" ;                          un byte cualquiera
//! salto    = "{" NUM [ "," NUM ] "}" ;       de n a m bytes cualesquiera (total ≤ 64)
//! texto    = [ "i" ] '"' { CARACTER } '"' ;  ASCII imprimible; con i, sin distinguir mayúsculas
//! rango    = "[" HEX HEX "-" HEX HEX "]" ;   un byte dentro del intervalo
//! ```
//!
//! Dentro de un texto, `\"` y `\\` representan las comillas y la barra. Una letra sin distinguir
//! mayúsculas se compila como máscara de 7 bits (`41/DF` para `a`/`A`).

use thiserror::Error;

/// Suma máxima de los saltos de un patrón (el máximo de cada salto).
pub const MAX_TOTAL_SKIP: usize = 64;
/// Longitud máxima de un patrón (bytes que puede abarcar).
pub const MAX_PATTERN_LEN: usize = 4096;

/// Error de sintaxis de un patrón, con la columna (desde 1) del elemento que falla.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PatternError {
    #[error("patrón vacío")]
    Empty,
    #[error("columna {col}: elemento no reconocido «{text}»")]
    Unknown { col: usize, text: String },
    #[error("columna {col}: dígito hexadecimal no válido en «{text}»")]
    BadHex { col: usize, text: String },
    #[error("columna {col}: máscara sin bits fijados")]
    EmptyMask { col: usize },
    #[error("columna {col}: el valor {value:02X} tiene bits fuera de la máscara {mask:02X}")]
    ValueOutsideMask { col: usize, value: u8, mask: u8 },
    #[error("columna {col}: salto no válido «{text}» (se espera {{n}} o {{n,m}} con n ≤ m)")]
    BadSkip { col: usize, text: String },
    #[error("los saltos suman {total} bytes como máximo (límite {MAX_TOTAL_SKIP})")]
    SkipTooLong { total: usize },
    #[error("columna {col}: texto sin cerrar")]
    UnterminatedText { col: usize },
    #[error("columna {col}: texto vacío")]
    EmptyText { col: usize },
    #[error("columna {col}: carácter no ASCII imprimible en un texto")]
    NonAsciiText { col: usize },
    #[error("columna {col}: rango no válido «{text}» (se espera [AA-BB] con AA ≤ BB)")]
    BadRange { col: usize, text: String },
    #[error("el patrón no fija ningún byte (solo comodines, rangos o saltos)")]
    NothingFixed,
    #[error("el patrón no puede empezar ni terminar con un salto")]
    EdgeSkip,
    #[error("el patrón abarca hasta {len} bytes (límite {MAX_PATTERN_LEN})")]
    TooLong { len: usize },
}

/// Un byte del patrón.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elem {
    /// `(b & mask) == value`. `mask == 0xFF` es un byte exacto; `mask == 0` es un comodín.
    Masked { value: u8, mask: u8 },
    /// `lo <= b <= hi`.
    Range { lo: u8, hi: u8 },
}

impl Elem {
    #[inline]
    pub fn matches(self, b: u8) -> bool {
        match self {
            Elem::Masked { value, mask } => b & mask == value,
            Elem::Range { lo, hi } => (lo..=hi).contains(&b),
        }
    }

    /// Bits fijados por el elemento (los rangos y comodines no fijan ninguno).
    pub fn fixed_bits(self) -> u32 {
        match self {
            Elem::Masked { mask, .. } => mask.count_ones(),
            Elem::Range { .. } => 0,
        }
    }
}

/// Tramo de bytes consecutivos precedido de un salto de `skip_min..=skip_max` bytes (el primero
/// siempre tiene salto 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub skip_min: usize,
    pub skip_max: usize,
    pub elems: Vec<Elem>,
}

/// Patrón compilado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    /// Texto original (normalizado: tal como se escribió).
    pub source: String,
    pub segments: Vec<Segment>,
    min_len: usize,
    max_len: usize,
}

fn hexval(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn hex_byte(s: &[u8], col: usize) -> Result<u8, PatternError> {
    if s.len() != 2 {
        return Err(PatternError::BadHex {
            col,
            text: String::from_utf8_lossy(s).into_owned(),
        });
    }
    match (hexval(s[0]), hexval(s[1])) {
        (Some(h), Some(l)) => Ok(h << 4 | l),
        _ => Err(PatternError::BadHex {
            col,
            text: String::from_utf8_lossy(s).into_owned(),
        }),
    }
}

/// Pieza intermedia de la compilación.
enum Piece {
    Elem(Elem),
    Skip(usize, usize),
}

impl Pattern {
    /// Compila un patrón (ver la gramática del módulo).
    pub fn parse(text: &str) -> Result<Pattern, PatternError> {
        let b = text.as_bytes();
        let mut i = 0usize;
        let mut pieces: Vec<Piece> = Vec::new();
        while i < b.len() {
            let c = b[i];
            let col = i + 1;
            if c.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            // Texto (con prefijo i opcional).
            if c == b'"' || (c == b'i' && b.get(i + 1) == Some(&b'"')) {
                let ci = c == b'i';
                i += if ci { 2 } else { 1 };
                let mut chars = Vec::new();
                loop {
                    let Some(&ch) = b.get(i) else {
                        return Err(PatternError::UnterminatedText { col });
                    };
                    match ch {
                        b'"' => {
                            i += 1;
                            break;
                        }
                        b'\\' => {
                            match b.get(i + 1) {
                                Some(&e @ (b'"' | b'\\')) => chars.push(e),
                                _ => return Err(PatternError::UnterminatedText { col }),
                            }
                            i += 2;
                        }
                        0x20..=0x7E => {
                            chars.push(ch);
                            i += 1;
                        }
                        _ => return Err(PatternError::NonAsciiText { col }),
                    }
                }
                if chars.is_empty() {
                    return Err(PatternError::EmptyText { col });
                }
                for ch in chars {
                    let e = if ci && ch.is_ascii_alphabetic() {
                        Elem::Masked {
                            value: ch & 0xDF,
                            mask: 0xDF,
                        }
                    } else {
                        Elem::Masked {
                            value: ch,
                            mask: 0xFF,
                        }
                    };
                    pieces.push(Piece::Elem(e));
                }
                continue;
            }
            // Resto de elementos: hasta el siguiente espacio.
            let start = i;
            while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'"' {
                i += 1;
            }
            let tok = &b[start..i];
            let text_of = || String::from_utf8_lossy(tok).into_owned();
            if tok == b"??" {
                pieces.push(Piece::Elem(Elem::Masked { value: 0, mask: 0 }));
            } else if tok.first() == Some(&b'{') {
                let inner = tok
                    .strip_prefix(b"{")
                    .and_then(|t| t.strip_suffix(b"}"))
                    .ok_or_else(|| PatternError::BadSkip {
                        col,
                        text: text_of(),
                    })?;
                let inner = std::str::from_utf8(inner).map_err(|_| PatternError::BadSkip {
                    col,
                    text: text_of(),
                })?;
                let num = |s: &str| {
                    s.trim().parse::<usize>().ok().filter(|_| {
                        !s.trim().is_empty() && s.trim().bytes().all(|d| d.is_ascii_digit())
                    })
                };
                let (lo, hi) = match inner.split_once(',') {
                    Some((a, z)) => (num(a), num(z)),
                    None => (num(inner), num(inner)),
                };
                match (lo, hi) {
                    (Some(lo), Some(hi)) if lo <= hi && hi > 0 && hi <= MAX_TOTAL_SKIP => {
                        pieces.push(Piece::Skip(lo, hi))
                    }
                    (Some(_), Some(hi)) if hi > MAX_TOTAL_SKIP => {
                        return Err(PatternError::SkipTooLong { total: hi })
                    }
                    _ => {
                        return Err(PatternError::BadSkip {
                            col,
                            text: text_of(),
                        })
                    }
                }
            } else if tok.first() == Some(&b'[') {
                let ok = tok.len() == 7 && tok[3] == b'-' && tok[6] == b']';
                if !ok {
                    return Err(PatternError::BadRange {
                        col,
                        text: text_of(),
                    });
                }
                let lo = hex_byte(&tok[1..3], col)?;
                let hi = hex_byte(&tok[4..6], col)?;
                if lo > hi {
                    return Err(PatternError::BadRange {
                        col,
                        text: text_of(),
                    });
                }
                pieces.push(Piece::Elem(Elem::Range { lo, hi }));
            } else if tok.len() == 5 && tok[2] == b'/' {
                let value = hex_byte(&tok[0..2], col)?;
                let mask = hex_byte(&tok[3..5], col)?;
                if mask == 0 {
                    return Err(PatternError::EmptyMask { col });
                }
                if value & !mask != 0 {
                    return Err(PatternError::ValueOutsideMask { col, value, mask });
                }
                pieces.push(Piece::Elem(Elem::Masked { value, mask }));
            } else if tok.len() == 2 && tok.iter().all(|c| hexval(*c).is_some()) {
                let value = hex_byte(tok, col)?;
                pieces.push(Piece::Elem(Elem::Masked { value, mask: 0xFF }));
            } else if tok.len() == 2 {
                return Err(PatternError::BadHex {
                    col,
                    text: text_of(),
                });
            } else {
                return Err(PatternError::Unknown {
                    col,
                    text: text_of(),
                });
            }
        }
        if pieces.is_empty() {
            return Err(PatternError::Empty);
        }
        if matches!(pieces.first(), Some(Piece::Skip(..)))
            || matches!(pieces.last(), Some(Piece::Skip(..)))
        {
            return Err(PatternError::EdgeSkip);
        }
        // Agrupa en segmentos; los saltos consecutivos se suman.
        let mut segments: Vec<Segment> = vec![Segment {
            skip_min: 0,
            skip_max: 0,
            elems: Vec::new(),
        }];
        let mut total_skip = 0usize;
        for p in pieces {
            match p {
                Piece::Elem(e) => segments.last_mut().expect("segmento").elems.push(e),
                Piece::Skip(lo, hi) => {
                    total_skip += hi;
                    let last = segments.last_mut().expect("segmento");
                    if last.elems.is_empty() {
                        last.skip_min += lo;
                        last.skip_max += hi;
                    } else {
                        segments.push(Segment {
                            skip_min: lo,
                            skip_max: hi,
                            elems: Vec::new(),
                        });
                    }
                }
            }
        }
        if total_skip > MAX_TOTAL_SKIP {
            return Err(PatternError::SkipTooLong { total: total_skip });
        }
        let min_len = segments.iter().map(|s| s.skip_min + s.elems.len()).sum();
        let max_len: usize = segments.iter().map(|s| s.skip_max + s.elems.len()).sum();
        if max_len > MAX_PATTERN_LEN {
            return Err(PatternError::TooLong { len: max_len });
        }
        let p = Pattern {
            source: text.trim().to_string(),
            segments,
            min_len,
            max_len,
        };
        if p.fixed_bits() == 0 {
            return Err(PatternError::NothingFixed);
        }
        Ok(p)
    }

    /// Bytes mínimos que abarca el patrón.
    pub fn min_len(&self) -> usize {
        self.min_len
    }

    /// Bytes máximos que abarca el patrón.
    pub fn max_len(&self) -> usize {
        self.max_len
    }

    /// Elementos en posición fija respecto al inicio del patrón: los de los segmentos anteriores al
    /// primer salto variable (`n < m`), con su desplazamiento.
    fn fixed_position_elems(&self) -> Vec<(usize, Elem)> {
        let mut out = Vec::new();
        let mut off = 0usize;
        for s in &self.segments {
            if s.skip_min != s.skip_max {
                break;
            }
            off += s.skip_min;
            for e in &s.elems {
                out.push((off, *e));
                off += 1;
            }
        }
        out
    }

    /// Bits fijados en posición fija (INV-02 §7.6): la máscara cuenta sus bits; comodines, saltos y
    /// rangos no cuentan.
    pub fn fixed_bits(&self) -> u32 {
        self.fixed_position_elems()
            .iter()
            .map(|(_, e)| e.fixed_bits())
            .sum()
    }

    /// Firma **fiable** (INV-02 §7.6): al menos 32 bits fijos y no todos los bytes fijados iguales.
    pub fn is_reliable(&self) -> bool {
        let vals: Vec<u8> = self
            .fixed_position_elems()
            .iter()
            .filter_map(|(_, e)| match e {
                Elem::Masked { value, mask } if *mask != 0 => Some(*value),
                _ => None,
            })
            .collect();
        let all_equal = vals.windows(2).all(|w| w[0] == w[1]);
        self.fixed_bits() >= 32 && !all_equal
    }

    /// Ancla del prefiltro: desplazamiento y valor del primer byte totalmente fijo en posición fija.
    pub fn anchor(&self) -> Option<(usize, u8)> {
        self.fixed_position_elems()
            .into_iter()
            .find_map(|(o, e)| match e {
                Elem::Masked { value, mask: 0xFF } => Some((o, value)),
                _ => None,
            })
    }

    /// Compara el patrón con `data` a partir de su inicio. Devuelve el número de bytes que abarca
    /// la coincidencia (el menor posible), o `None`. Los bytes que faltan al final de `data`
    /// nunca coinciden.
    pub fn match_at(&self, data: &[u8]) -> Option<usize> {
        fn rec(segs: &[Segment], data: &[u8], pos: usize) -> Option<usize> {
            let Some((s, rest)) = segs.split_first() else {
                return Some(pos);
            };
            for skip in s.skip_min..=s.skip_max {
                let at = pos + skip;
                let end = at + s.elems.len();
                if end > data.len() {
                    return None;
                }
                if s.elems
                    .iter()
                    .zip(&data[at..end])
                    .all(|(e, b)| e.matches(*b))
                {
                    if let Some(r) = rec(rest, data, end) {
                        return Some(r);
                    }
                }
            }
            None
        }
        rec(&self.segments, data, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_element_of_the_grammar() {
        let p = Pattern::parse(r#"89 "PNG" 0D 0A 1A 0A"#).unwrap();
        assert_eq!(p.min_len(), 8);
        assert_eq!(p.fixed_bits(), 64);
        assert!(p.is_reliable());
        assert_eq!(p.match_at(b"\x89PNG\r\n\x1a\nxx"), Some(8));
        assert_eq!(p.match_at(b"\x89PNG\r\n\x1a"), None);

        let m = Pattern::parse("FF D8 FF E0/F0").unwrap();
        assert_eq!(m.fixed_bits(), 28);
        assert!(!m.is_reliable());
        assert!(m.match_at(&[0xFF, 0xD8, 0xFF, 0xE1]).is_some());
        assert!(m.match_at(&[0xFF, 0xD8, 0xFF, 0xDB]).is_none());

        let w = Pattern::parse(r#""RIFF" ?? ?? ?? ?? "WAVE""#).unwrap();
        assert_eq!(w.fixed_bits(), 64);
        assert!(w.match_at(b"RIFF\x01\x02\x03\x04WAVE").is_some());

        let s = Pattern::parse(r#""ab" {1,3} "cd""#).unwrap();
        assert_eq!((s.min_len(), s.max_len()), (5, 7));
        // Tras un salto variable los bytes no están en posición fija.
        assert_eq!(s.fixed_bits(), 16);
        assert_eq!(s.match_at(b"abXcd"), Some(5));
        assert_eq!(s.match_at(b"abXXXcd"), Some(7));
        assert_eq!(s.match_at(b"abcd"), None);
        assert_eq!(s.match_at(b"abXXXXcd"), None);

        let f = Pattern::parse(r#""ab" {2} "cd""#).unwrap();
        assert_eq!(f.fixed_bits(), 32);

        let ci = Pattern::parse(r#"i"html""#).unwrap();
        assert_eq!(ci.fixed_bits(), 28);
        assert!(ci.match_at(b"HtMl").is_some());
        assert!(ci.match_at(b"htm!").is_none());

        let r = Pattern::parse("[30-39] 2E [30-39] 41").unwrap();
        assert_eq!(r.fixed_bits(), 16);
        assert!(r.match_at(b"1.7A").is_some());
        assert!(r.match_at(b"x.7A").is_none());

        let q = Pattern::parse(r#""a\"b\\""#).unwrap();
        assert!(q.match_at(b"a\"b\\").is_some());
        assert_eq!(q.anchor(), Some((0, b'a')));
    }

    #[test]
    fn syntax_errors_are_typed_with_column() {
        use PatternError::*;
        assert_eq!(Pattern::parse("  "), Err(Empty));
        assert!(matches!(Pattern::parse("4G"), Err(BadHex { col: 1, .. })));
        assert!(matches!(
            Pattern::parse("41 zz9"),
            Err(Unknown { col: 4, .. })
        ));
        assert!(matches!(
            Pattern::parse("41 02/00"),
            Err(EmptyMask { col: 4 })
        ));
        assert!(matches!(
            Pattern::parse("41 07/03"),
            Err(ValueOutsideMask { col: 4, .. })
        ));
        assert!(matches!(Pattern::parse("41 {3,1} 42"), Err(BadSkip { .. })));
        assert!(matches!(Pattern::parse("41 {x} 42"), Err(BadSkip { .. })));
        assert!(matches!(
            Pattern::parse("41 {65} 42"),
            Err(SkipTooLong { .. })
        ));
        assert!(matches!(
            Pattern::parse("41 {40} 42 {40} 43"),
            Err(SkipTooLong { total: 80 })
        ));
        assert!(matches!(
            Pattern::parse(r#"41 "abc"#),
            Err(UnterminatedText { col: 4 })
        ));
        assert!(matches!(
            Pattern::parse(r#"41 """#),
            Err(EmptyText { col: 4 })
        ));
        assert!(matches!(Pattern::parse("41 [39-30]"), Err(BadRange { .. })));
        assert!(matches!(Pattern::parse("?? [00-10]"), Err(NothingFixed)));
        assert!(matches!(Pattern::parse("{2} 41"), Err(EdgeSkip)));
        assert!(matches!(Pattern::parse("41 {2}"), Err(EdgeSkip)));
        assert!(matches!(Pattern::parse("\"ñ\""), Err(NonAsciiText { .. })));
        let long = "41 ".repeat(MAX_PATTERN_LEN + 1);
        assert!(matches!(Pattern::parse(&long), Err(TooLong { .. })));
    }

    #[test]
    fn reliability_needs_32_bits_and_distinct_bytes() {
        assert!(!Pattern::parse("00 00 00 00 00 00").unwrap().is_reliable());
        assert!(!Pattern::parse(r#""BM""#).unwrap().is_reliable());
        assert!(Pattern::parse(r#""%PDF-""#).unwrap().is_reliable());
        assert!(Pattern::parse(r#"i"abcde""#).unwrap().is_reliable());
    }

    /// Prueba de propiedad: la comparación coincide con una comparación ingenua byte a byte sobre
    /// datos pseudoaleatorios (patrones sin saltos variables).
    #[test]
    fn match_equals_naive_comparison_on_random_data() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let data: Vec<u8> = (0..20_000).map(|_| (next() % 4) as u8).collect();
        let p = Pattern::parse("01 ?? 02/03 [00-01] {1} 03").unwrap();
        for i in 0..data.len() {
            let w = &data[i..];
            let naive = w.len() >= 6 && w[0] == 1 && (w[2] & 3) == 2 && w[3] <= 1 && w[5] == 3;
            assert_eq!(p.match_at(w).is_some(), naive, "posición {i}");
        }
    }
}
