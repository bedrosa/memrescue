//! Patrones de búsqueda de longitud fija: cada posición acepta un conjunto de bytes.
//!
//! Tres formas de construirlos (`docs/formatos/plantillas-hex.md`, «Búsqueda»):
//! - [`Pattern::ascii`]: texto ASCII, opcionalmente sin distinguir mayúsculas.
//! - [`Pattern::utf16`]: texto en UTF-16LE, opcionalmente sin distinguir mayúsculas (solo en las
//!   letras cuya mayúscula y minúscula comparten el byte alto, como ASCII y Latin-1).
//! - [`Pattern::hex`]: hexadecimal con comodines, con la misma sintaxis que los patrones de las
//!   firmas RAW (`4B`, `??`, `02/03`, `[30-39]`, `{n}`, `"texto"`, `i"texto"`) salvo los saltos
//!   variables `{n,m}`, que aquí no existen: la búsqueda informa de coincidencias de longitud fija.

use std::fmt;

/// Longitud máxima de un patrón (bytes).
pub const MAX_PATTERN_LEN: usize = 4096;

/// Conjunto de valores de byte aceptados en una posición.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSet([u64; 4]);

impl ByteSet {
    pub const ANY: ByteSet = ByteSet([u64::MAX; 4]);

    pub fn single(b: u8) -> Self {
        let mut s = ByteSet([0; 4]);
        s.insert(b);
        s
    }

    fn insert(&mut self, b: u8) {
        self.0[usize::from(b >> 6)] |= 1 << (b & 63);
    }

    pub fn contains(&self, b: u8) -> bool {
        self.0[usize::from(b >> 6)] & (1 << (b & 63)) != 0
    }

    pub fn len(&self) -> u32 {
        self.0.iter().map(|w| w.count_ones()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn from_fn(f: impl Fn(u8) -> bool) -> Self {
        let mut s = ByteSet([0; 4]);
        for b in 0..=255u8 {
            if f(b) {
                s.insert(b);
            }
        }
        s
    }

    fn only(&self) -> Option<u8> {
        (self.len() == 1).then(|| (0..=255u8).find(|b| self.contains(*b)).unwrap_or(0))
    }
}

/// Error al construir un patrón: columna (desde 1, en caracteres) y motivo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternError {
    pub column: usize,
    pub kind: PatternErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternErrorKind {
    Empty,
    TooLong(usize),
    /// Todas las posiciones aceptan cualquier byte.
    NoFixedBits,
    /// Se esperaban dos dígitos hexadecimales.
    InvalidHex,
    /// El valor tiene bits fuera de la máscara (`03/02`).
    InvalidMask,
    /// Intervalo con el inicio mayor que el final o mal formado.
    InvalidRange,
    /// `{n}` con `n` fuera de 1 a 4096 o mal formado.
    InvalidSkip,
    /// `{n,m}`: los saltos variables solo existen en las firmas RAW.
    VariableSkip,
    UnterminatedText,
    /// Carácter que no se puede buscar en esta codificación.
    InvalidChar(char),
    InvalidEscape(char),
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = match &self.kind {
            PatternErrorKind::Empty => "patrón vacío".to_string(),
            PatternErrorKind::TooLong(n) => {
                format!("patrón de {n} bytes (máximo {MAX_PATTERN_LEN})")
            }
            PatternErrorKind::NoFixedBits => {
                "el patrón debe fijar algún bit (no puede ser solo comodines)".into()
            }
            PatternErrorKind::InvalidHex => "se esperaban dos dígitos hexadecimales".into(),
            PatternErrorKind::InvalidMask => "el valor tiene bits fuera de la máscara".into(),
            PatternErrorKind::InvalidRange => "intervalo no válido (use [HH-HH])".into(),
            PatternErrorKind::InvalidSkip => "salto no válido (use {n} con n de 1 a 4096)".into(),
            PatternErrorKind::VariableSkip => {
                "los saltos variables {n,m} no se admiten en la búsqueda (solo en firmas RAW)"
                    .into()
            }
            PatternErrorKind::UnterminatedText => "texto sin cerrar".into(),
            PatternErrorKind::InvalidChar(c) => format!("carácter no admitido {c:?}"),
            PatternErrorKind::InvalidEscape(c) => format!("escape no válido \\{c}"),
        };
        write!(f, "patrón, columna {}: {m}", self.column)
    }
}

impl std::error::Error for PatternError {}

fn perr(column: usize, kind: PatternErrorKind) -> PatternError {
    PatternError { column, kind }
}

/// Patrón compilado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    elems: Vec<ByteSet>,
    /// Posición más selectiva (la que se busca primero).
    anchor: usize,
    text: String,
}

impl Pattern {
    fn build(elems: Vec<ByteSet>, text: String) -> Result<Self, PatternError> {
        if elems.is_empty() {
            return Err(perr(1, PatternErrorKind::Empty));
        }
        if elems.len() > MAX_PATTERN_LEN {
            return Err(perr(1, PatternErrorKind::TooLong(elems.len())));
        }
        if elems.iter().all(|e| *e == ByteSet::ANY) {
            return Err(perr(1, PatternErrorKind::NoFixedBits));
        }
        let anchor = (0..elems.len())
            .min_by_key(|&i| elems[i].len())
            .unwrap_or(0);
        Ok(Self {
            elems,
            anchor,
            text,
        })
    }

    /// Bytes exactos.
    pub fn bytes(b: &[u8]) -> Result<Self, PatternError> {
        let hex: Vec<String> = b.iter().map(|x| format!("{x:02X}")).collect();
        Self::build(
            b.iter().map(|&x| ByteSet::single(x)).collect(),
            hex.join(" "),
        )
    }

    /// Texto ASCII (caracteres 0x00 a 0x7F).
    pub fn ascii(text: &str, ignore_case: bool) -> Result<Self, PatternError> {
        let mut elems = Vec::new();
        for (i, c) in text.chars().enumerate() {
            if !c.is_ascii() {
                return Err(perr(i + 1, PatternErrorKind::InvalidChar(c)));
            }
            let b = c as u8;
            elems.push(if ignore_case && b.is_ascii_alphabetic() {
                let (l, u) = (b.to_ascii_lowercase(), b.to_ascii_uppercase());
                ByteSet::from_fn(|x| x == l || x == u)
            } else {
                ByteSet::single(b)
            });
        }
        Self::build(elems, format!("ascii {text:?}"))
    }

    /// Texto en UTF-16LE. Sin distinguir mayúsculas, solo se pliegan las letras cuya mayúscula y
    /// minúscula son una sola unidad con el mismo byte alto (ASCII, Latin-1 y similares); el resto
    /// se busca tal cual.
    pub fn utf16(text: &str, ignore_case: bool) -> Result<Self, PatternError> {
        let mut elems = Vec::new();
        for c in text.chars() {
            let mut buf = [0u16; 2];
            let units = c.encode_utf16(&mut buf);
            let fold =
                |f: fn(char) -> Option<char>| f(c).and_then(|x| u16::try_from(x as u32).ok());
            let alt = if ignore_case && units.len() == 1 {
                let lower = fold(|c| single(c.to_lowercase()));
                let upper = fold(|c| single(c.to_uppercase()));
                [lower, upper]
                    .into_iter()
                    .flatten()
                    .filter(|u| u >> 8 == units[0] >> 8)
                    .collect::<Vec<u16>>()
            } else {
                Vec::new()
            };
            for (k, u) in units.iter().enumerate() {
                let [lo, hi] = u.to_le_bytes();
                if k == 0 && !alt.is_empty() {
                    let mut set = ByteSet::single(lo);
                    for a in &alt {
                        set.insert(a.to_le_bytes()[0]);
                    }
                    elems.push(set);
                } else {
                    elems.push(ByteSet::single(lo));
                }
                elems.push(ByteSet::single(hi));
            }
        }
        Self::build(elems, format!("utf16 {text:?}"))
    }

    /// Hexadecimal con comodines (sintaxis de las firmas RAW sin saltos variables).
    pub fn hex(text: &str) -> Result<Self, PatternError> {
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0usize;
        let mut elems = Vec::new();
        let hexval = |s: &[char]| -> Option<u8> {
            if s.len() == 2 && s.iter().all(|c| c.is_ascii_hexdigit()) {
                u8::from_str_radix(&s.iter().collect::<String>(), 16).ok()
            } else {
                None
            }
        };
        while i < chars.len() {
            let col = i + 1;
            let c = chars[i];
            if c.is_whitespace() {
                i += 1;
                continue;
            }
            if elems.len() > MAX_PATTERN_LEN {
                return Err(perr(col, PatternErrorKind::TooLong(elems.len())));
            }
            if c == '?' {
                if chars.get(i + 1) != Some(&'?') {
                    return Err(perr(col, PatternErrorKind::InvalidHex));
                }
                elems.push(ByteSet::ANY);
                i += 2;
            } else if c == '[' {
                let close = chars[i..].iter().position(|&x| x == ']').map(|p| p + i);
                let Some(close) = close else {
                    return Err(perr(col, PatternErrorKind::InvalidRange));
                };
                let inner: Vec<char> = chars[i + 1..close]
                    .iter()
                    .copied()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                let r = (inner.len() == 5 && inner[2] == '-')
                    .then(|| (hexval(&inner[0..2]), hexval(&inner[3..5])));
                match r {
                    Some((Some(lo), Some(hi))) if lo <= hi => {
                        elems.push(ByteSet::from_fn(|x| (lo..=hi).contains(&x)))
                    }
                    _ => return Err(perr(col, PatternErrorKind::InvalidRange)),
                }
                i = close + 1;
            } else if c == '{' {
                let close = chars[i..].iter().position(|&x| x == '}').map(|p| p + i);
                let Some(close) = close else {
                    return Err(perr(col, PatternErrorKind::InvalidSkip));
                };
                let inner: String = chars[i + 1..close].iter().collect();
                if inner.contains(',') {
                    return Err(perr(col, PatternErrorKind::VariableSkip));
                }
                match inner.trim().parse::<usize>() {
                    Ok(n) if (1..=MAX_PATTERN_LEN).contains(&n) => {
                        if elems.len() + n > MAX_PATTERN_LEN {
                            return Err(perr(col, PatternErrorKind::TooLong(elems.len() + n)));
                        }
                        elems.extend(std::iter::repeat_n(ByteSet::ANY, n));
                    }
                    _ => return Err(perr(col, PatternErrorKind::InvalidSkip)),
                }
                i = close + 1;
            } else if c == '"' || (c == 'i' && chars.get(i + 1) == Some(&'"')) {
                let fold = c == 'i';
                i += if fold { 2 } else { 1 };
                loop {
                    let Some(&ch) = chars.get(i) else {
                        return Err(perr(col, PatternErrorKind::UnterminatedText));
                    };
                    let at = i + 1;
                    i += 1;
                    let b = match ch {
                        '"' => break,
                        '\\' => match chars.get(i) {
                            Some('"') => b'"',
                            Some('\\') => b'\\',
                            Some(&x) => return Err(perr(at, PatternErrorKind::InvalidEscape(x))),
                            None => return Err(perr(col, PatternErrorKind::UnterminatedText)),
                        },
                        x if (' '..='~').contains(&x) => x as u8,
                        x => return Err(perr(at, PatternErrorKind::InvalidChar(x))),
                    };
                    if ch == '\\' {
                        i += 1;
                    }
                    elems.push(if fold && b.is_ascii_alphabetic() {
                        let (l, u) = (b.to_ascii_lowercase(), b.to_ascii_uppercase());
                        ByteSet::from_fn(|x| x == l || x == u)
                    } else {
                        ByteSet::single(b)
                    });
                }
            } else {
                let Some(v) = chars.get(i..i + 2).and_then(hexval) else {
                    return Err(perr(col, PatternErrorKind::InvalidHex));
                };
                i += 2;
                if chars.get(i) == Some(&'/') {
                    let Some(m) = chars.get(i + 1..i + 3).and_then(hexval) else {
                        return Err(perr(i + 2, PatternErrorKind::InvalidHex));
                    };
                    if v & !m != 0 {
                        return Err(perr(col, PatternErrorKind::InvalidMask));
                    }
                    elems.push(ByteSet::from_fn(|x| x & m == v));
                    i += 3;
                } else {
                    elems.push(ByteSet::single(v));
                }
            }
        }
        Self::build(elems, format!("hex {}", text.trim()))
    }

    /// Longitud en bytes.
    pub fn len(&self) -> usize {
        self.elems.len()
    }

    /// Siempre `false` (un patrón nunca está vacío).
    pub fn is_empty(&self) -> bool {
        self.elems.is_empty()
    }

    /// Descripción para informes (`ascii "texto"`, `hex 4B ??`...).
    pub fn describe(&self) -> &str {
        &self.text
    }

    /// `true` si `data` empieza por una coincidencia.
    pub fn matches(&self, data: &[u8]) -> bool {
        data.len() >= self.elems.len() && self.elems.iter().zip(data).all(|(s, &b)| s.contains(b))
    }

    /// Llama a `f(p)` por cada posición `p` de `hay` donde empieza una coincidencia completa, en
    /// orden creciente (también solapadas). Si `f` devuelve `false`, se detiene.
    pub fn for_each_match(&self, hay: &[u8], mut f: impl FnMut(usize) -> bool) {
        let m = self.elems.len();
        if hay.len() < m {
            return;
        }
        let a = self.anchor;
        let set = self.elems[a];
        let last = hay.len() - m + a;
        let only = set.only();
        let mut i = a;
        while i <= last {
            let window = &hay[i..=last];
            let found = match only {
                Some(b) => window.iter().position(|&x| x == b),
                None => window.iter().position(|&x| set.contains(x)),
            };
            let Some(k) = found else { return };
            let j = i + k;
            let p = j - a;
            if self.matches(&hay[p..]) && !f(p) {
                return;
            }
            i = j + 1;
        }
    }
}

fn single(mut it: impl Iterator<Item = char>) -> Option<char> {
    let c = it.next()?;
    it.next().is_none().then_some(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(p: &Pattern, hay: &[u8]) -> Vec<usize> {
        let mut v = Vec::new();
        p.for_each_match(hay, |x| {
            v.push(x);
            true
        });
        v
    }

    /// Referencia ingenua.
    fn naive(p: &Pattern, hay: &[u8]) -> Vec<usize> {
        (0..hay.len()).filter(|&i| p.matches(&hay[i..])).collect()
    }

    #[test]
    fn hex_syntax() {
        let p = Pattern::hex("4B ?? 02/03 [30-39] {2} \"ab\" i\"Cd\"").unwrap();
        assert_eq!(p.len(), 10);
        assert!(p.matches(b"\x4B\xFF\x06\x35XYabcD"));
        assert!(p.matches(b"\x4B\x00\x02\x30\x00\x00abCd"));
        assert!(!p.matches(b"\x4B\x00\x01\x30\x00\x00abcd"));
        assert!(!p.matches(b"\x4B\x00\x02\x3A\x00\x00abcd"));
        assert!(!p.matches(b"\x4B\x00\x02\x30\x00\x00ABcd"));
        assert_eq!(Pattern::hex("eb5290").unwrap().len(), 3);
    }

    #[test]
    fn hex_errors_carry_columns() {
        for (src, col, kind) in [
            ("", 1, PatternErrorKind::Empty),
            ("?? ??", 1, PatternErrorKind::NoFixedBits),
            ("4B 4", 4, PatternErrorKind::InvalidHex),
            ("4B ?", 4, PatternErrorKind::InvalidHex),
            ("03/02", 1, PatternErrorKind::InvalidMask),
            ("4B [39-30]", 4, PatternErrorKind::InvalidRange),
            ("4B {0}", 4, PatternErrorKind::InvalidSkip),
            ("4B {1,4} 4B", 4, PatternErrorKind::VariableSkip),
            ("\"ab", 1, PatternErrorKind::UnterminatedText),
            ("\"a\\x\"", 3, PatternErrorKind::InvalidEscape('x')),
            ("\"ñ\"", 2, PatternErrorKind::InvalidChar('ñ')),
            ("4B {4096}", 4, PatternErrorKind::TooLong(4097)),
            ("ZZ", 1, PatternErrorKind::InvalidHex),
        ] {
            let e = Pattern::hex(src).unwrap_err();
            assert_eq!((e.column, &e.kind), (col, &kind), "{src}");
        }
        assert!(Pattern::ascii("año", false).is_err());
    }

    #[test]
    fn text_encodings_and_case() {
        let a = Pattern::ascii("NTFS", true).unwrap();
        assert!(a.matches(b"ntFs"));
        assert!(!Pattern::ascii("NTFS", false).unwrap().matches(b"ntFs"));
        let u = Pattern::utf16("Año", true).unwrap();
        let enc = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        assert!(u.matches(&enc("aÑO")));
        assert!(!u.matches(&enc("ano")));
        assert!(Pattern::utf16("Año", false).unwrap().matches(&enc("Año")));
        assert!(!Pattern::utf16("Año", false).unwrap().matches(&enc("AÑO")));
        // Fuera del plano básico: tal cual.
        assert!(Pattern::utf16("x\u{1F600}", true)
            .unwrap()
            .matches(&enc("X\u{1F600}")));
    }

    #[test]
    fn matcher_agrees_with_naive_reference() {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..400 {
            let hay: Vec<u8> = (0..(rnd() % 300) as usize)
                .map(|_| b"ab\x00\xFF"[(rnd() % 4) as usize])
                .collect();
            let n = 1 + (rnd() % 5) as usize;
            let mut src = String::new();
            for _ in 0..n {
                src.push_str(match rnd() % 5 {
                    0 => "61 ",
                    1 => "62 ",
                    2 => "?? ",
                    3 => "[00-61] ",
                    _ => "FE/FE ",
                });
            }
            let Ok(p) = Pattern::hex(&src) else { continue };
            assert_eq!(all(&p, &hay), naive(&p, &hay), "{src}");
        }
        let p = Pattern::hex("61 61").unwrap();
        assert_eq!(all(&p, b"aaaa"), vec![0, 1, 2]);
        let mut first = Vec::new();
        p.for_each_match(b"aaaa", |x| {
            first.push(x);
            false
        });
        assert_eq!(first, vec![0]);
    }
}
