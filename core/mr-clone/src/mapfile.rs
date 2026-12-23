//! Mapfile de GNU ddrescue: lectura (importación) y escritura (exportación).
//!
//! Formato descrito en el capítulo «Mapfile structure» del manual público de GNU ddrescue y
//! resumido en `docs/formatos/clonado.md`: comentarios (`#` al principio de línea o tras un
//! espacio), una línea de estado (`posición carácter [pasada]`) y la lista de bloques
//! (`posición tamaño carácter`), contiguos y sin solapes. Los números admiten la sintaxis de los
//! enteros de C++ (decimal, `0x` hexadecimal y `0` octal), salvo la pasada, que es decimal. La
//! implementación es propia (ADR-001, ADR-040): GNU ddrescue y ddrescuelog solo se usan como
//! oráculos en un ejecutor desechable.

use thiserror::Error;

use crate::map::{Status, MAX_RUNS};

/// Fase en curso de la línea de estado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// `?`: copia de los bloques no intentados.
    Copying,
    /// `*`: recorte de los bloques sin recortar.
    Trimming,
    /// `%`: barrido de los no intentados (GNU ddrescue; MemRescue no lo usa).
    Sweeping,
    /// `/`: raspado de los bloques sin raspar.
    Scraping,
    /// `-`: reintento de los sectores ilegibles.
    Retrying,
    /// `F`: relleno (GNU ddrescue; MemRescue no lo usa).
    Filling,
    /// `G`: generación de un mapfile aproximado (GNU ddrescue; MemRescue no lo usa).
    Generating,
    /// `+`: terminado.
    Finished,
}

impl Phase {
    pub fn as_char(self) -> char {
        match self {
            Phase::Copying => '?',
            Phase::Trimming => '*',
            Phase::Sweeping => '%',
            Phase::Scraping => '/',
            Phase::Retrying => '-',
            Phase::Filling => 'F',
            Phase::Generating => 'G',
            Phase::Finished => '+',
        }
    }

    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => Phase::Copying,
            '*' => Phase::Trimming,
            '%' => Phase::Sweeping,
            '/' => Phase::Scraping,
            '-' => Phase::Retrying,
            'F' => Phase::Filling,
            'G' => Phase::Generating,
            '+' => Phase::Finished,
            _ => return None,
        })
    }

    /// Código estable (JSON, registro).
    pub fn code(self) -> &'static str {
        match self {
            Phase::Copying => "copia",
            Phase::Trimming => "recorte",
            Phase::Sweeping => "barrido",
            Phase::Scraping => "raspado",
            Phase::Retrying => "reintento",
            Phase::Filling => "relleno",
            Phase::Generating => "generacion",
            Phase::Finished => "terminado",
        }
    }
}

/// Bloque de la lista: `[pos, pos + size)` en bytes con su estado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub pos: u64,
    pub size: u64,
    pub status: Status,
}

impl Block {
    pub fn end(&self) -> u64 {
        self.pos + self.size
    }
}

/// Mapfile interpretado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapfile {
    /// Posición en curso (bytes): inicio del bloque en una pasada hacia delante, fin en una hacia
    /// atrás.
    pub current_pos: u64,
    pub current_phase: Phase,
    /// Pasada de la fase en curso (1 si el mapfile no la indica, versiones antiguas).
    pub current_pass: u32,
    pub blocks: Vec<Block>,
}

impl Mapfile {
    /// Fin del último bloque (0 si no hay bloques).
    pub fn end(&self) -> u64 {
        self.blocks.last().map_or(0, Block::end)
    }

    /// Bytes con `status`.
    pub fn bytes(&self, status: Status) -> u64 {
        self.blocks
            .iter()
            .filter(|b| b.status == status)
            .map(|b| b.size)
            .sum()
    }

    /// Sectores de `sector_size` bytes que tocan algún bloque con uno de `statuses` (como
    /// `ddrescuelog --list-blocks`: un sector cuenta aunque el bloque lo cubra solo en parte), en
    /// orden y sin repetir, como tramos `(primer sector, nº de sectores)`.
    pub fn sector_runs(&self, statuses: &[Status], sector_size: u64) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for b in self.blocks.iter().filter(|b| statuses.contains(&b.status)) {
            let first = b.pos / sector_size;
            let last = (b.end() - 1) / sector_size;
            match out.last_mut() {
                Some((s, n)) if *s + *n >= first => {
                    let end = (last + 1).max(*s + *n);
                    *n = end - *s;
                }
                _ => out.push((first, last - first + 1)),
            }
        }
        out
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MapfileError {
    #[error("mapfile, línea {line}: {detail}")]
    Syntax { line: usize, detail: String },
    #[error("mapfile sin línea de estado")]
    MissingStatus,
    #[error("mapfile, línea {line}: el bloque empieza en {pos} pero el anterior termina en {expected} (los bloques deben ser contiguos y sin solapes)")]
    NotContiguous {
        line: usize,
        pos: u64,
        expected: u64,
    },
    #[error("mapfile con más de {max} bloques")]
    TooManyBlocks { max: usize },
}

/// Analiza un entero con la sintaxis de C++: `0x`/`0X` hexadecimal, `0` inicial octal, si no
/// decimal. Sin signo.
pub fn parse_number(s: &str) -> Option<u64> {
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if h.is_empty() || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return u64::from_str_radix(h, 16).ok();
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) || s.is_empty() {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return u64::from_str_radix(&s[1..], 8).ok();
    }
    s.parse().ok()
}

/// Quita el comentario de una línea: `#` al principio o tras un espacio en blanco.
fn strip_comment(line: &str) -> &str {
    let b = line.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'#' && (i == 0 || b[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
    }
    line
}

/// Analiza un mapfile. Estricto: línea de estado obligatoria, bloques de tamaño positivo,
/// contiguos y sin solapes, como mucho [`MAX_RUNS`] bloques.
pub fn parse(text: &str) -> Result<Mapfile, MapfileError> {
    let mut status: Option<(u64, Phase, u32)> = None;
    let mut blocks: Vec<Block> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let syntax = |detail: String| MapfileError::Syntax { line, detail };
        let content = strip_comment(raw).trim();
        if content.is_empty() {
            continue;
        }
        let fields: Vec<&str> = content.split_ascii_whitespace().collect();
        if status.is_none() {
            if !(2..=3).contains(&fields.len()) {
                return Err(syntax(format!(
                    "línea de estado con {} campos (se esperaban 2 o 3)",
                    fields.len()
                )));
            }
            let pos = parse_number(fields[0])
                .ok_or_else(|| syntax(format!("posición no válida: {}", fields[0])))?;
            let phase = single_char(fields[1])
                .and_then(Phase::from_char)
                .ok_or_else(|| syntax(format!("estado en curso no válido: {}", fields[1])))?;
            let pass = match fields.get(2) {
                Some(p) => p
                    .parse::<u32>()
                    .ok()
                    .filter(|&n| n > 0 && p.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or_else(|| syntax(format!("pasada no válida: {p}")))?,
                None => 1,
            };
            status = Some((pos, phase, pass));
            continue;
        }
        if fields.len() != 3 {
            return Err(syntax(format!(
                "bloque con {} campos (se esperaban 3)",
                fields.len()
            )));
        }
        let pos = parse_number(fields[0])
            .ok_or_else(|| syntax(format!("posición no válida: {}", fields[0])))?;
        let size = parse_number(fields[1])
            .filter(|&s| s > 0)
            .ok_or_else(|| syntax(format!("tamaño no válido: {}", fields[1])))?;
        let st = single_char(fields[2])
            .and_then(Status::from_char)
            .ok_or_else(|| syntax(format!("estado de bloque no válido: {}", fields[2])))?;
        pos.checked_add(size)
            .ok_or_else(|| syntax("el bloque desborda 64 bits".into()))?;
        if let Some(prev) = blocks.last() {
            if prev.end() != pos {
                return Err(MapfileError::NotContiguous {
                    line,
                    pos,
                    expected: prev.end(),
                });
            }
        }
        if blocks.len() >= MAX_RUNS {
            return Err(MapfileError::TooManyBlocks { max: MAX_RUNS });
        }
        blocks.push(Block {
            pos,
            size,
            status: st,
        });
    }
    let (current_pos, current_phase, current_pass) = status.ok_or(MapfileError::MissingStatus)?;
    Ok(Mapfile {
        current_pos,
        current_phase,
        current_pass,
        blocks,
    })
}

fn single_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    let c = it.next()?;
    it.next().is_none().then_some(c)
}

/// Texto del mensaje de estado que GNU ddrescue pone en la cabecera (informativo).
pub fn phase_message(phase: Phase, pass: u32, forward: bool) -> String {
    let dir = if forward { "forwards" } else { "backwards" };
    match phase {
        Phase::Copying => format!("Copying non-tried blocks... Pass {pass} ({dir})"),
        Phase::Trimming => format!("Trimming failed blocks... ({dir})"),
        Phase::Sweeping => format!("Sweeping skipped blocks... ({dir})"),
        Phase::Scraping => format!("Scraping failed blocks... ({dir})"),
        Phase::Retrying => format!("Retrying bad sectors... Retry {pass} ({dir})"),
        Phase::Filling => "Filling specified blocks...".into(),
        Phase::Generating => "Generating approximate mapfile...".into(),
        Phase::Finished => "Finished".into(),
    }
}

/// Escribe la línea de estado y la lista de bloques (sin comentarios de cabecera), con números
/// hexadecimales como GNU ddrescue.
pub fn write_body(
    out: &mut String,
    pos: u64,
    phase: Phase,
    pass: u32,
    blocks: impl Iterator<Item = Block>,
) {
    use std::fmt::Write;
    out.push_str("# current_pos  current_status  current_pass\n");
    let _ = writeln!(
        out,
        "0x{pos:08X}     {}               {pass}",
        phase.as_char()
    );
    out.push_str("#      pos        size  status\n");
    for b in blocks {
        let _ = writeln!(
            out,
            "0x{:08X}  0x{:08X}  {}",
            b.pos,
            b.size,
            b.status.as_char()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANUAL_EXAMPLE: &str = "\
# Mapfile. Created by GNU ddrescue version 1.30
# Command line: ddrescue -d -c18 /dev/fd0 fdimage mapfile
# Start time:   2015-07-21 09:37:44
# Current time: 2015-07-21 09:38:19
# Copying non-tried blocks... Pass 1 (forwards)
# current_pos  current_status  current_pass
0x00120000     ?               1
#      pos        size  status
0x00000000  0x00117000  +
0x00117000  0x00000200  -
0x00117200  0x00001000  /
0x00118200  0x00007E00  *
0x00120000  0x00048000  ?
";

    #[test]
    fn parses_the_example_of_the_public_manual() {
        let m = parse(MANUAL_EXAMPLE).unwrap();
        assert_eq!(m.current_pos, 0x120000);
        assert_eq!(m.current_phase, Phase::Copying);
        assert_eq!(m.current_pass, 1);
        assert_eq!(m.blocks.len(), 5);
        assert_eq!(m.end(), 0x168000);
        assert_eq!(m.bytes(Status::Bad), 0x200);
        assert_eq!(m.bytes(Status::NonTrimmed), 0x7E00);
        // Sectores de 512 B que tocan bloques ilegibles o sin raspar.
        assert_eq!(
            m.sector_runs(&[Status::Bad, Status::NonScraped], 512),
            vec![(0x117000 / 512, 9)]
        );
        // Escritura y relectura sin pérdidas.
        let mut s = String::new();
        write_body(
            &mut s,
            m.current_pos,
            m.current_phase,
            m.current_pass,
            m.blocks.iter().copied(),
        );
        assert_eq!(parse(&s).unwrap(), m);
    }

    #[test]
    fn numbers_follow_cpp_integer_syntax() {
        assert_eq!(parse_number("0"), Some(0));
        assert_eq!(parse_number("123"), Some(123));
        assert_eq!(parse_number("0x1F"), Some(31));
        assert_eq!(parse_number("0X1f"), Some(31));
        assert_eq!(parse_number("017"), Some(15));
        assert_eq!(parse_number("08"), None);
        assert_eq!(parse_number("0x"), None);
        assert_eq!(parse_number("-1"), None);
        assert_eq!(parse_number("1e3"), None);
        assert_eq!(parse_number("0x1FFFFFFFFFFFFFFFF"), None);
    }

    #[test]
    fn old_two_field_status_lines_and_inline_comments_are_accepted() {
        let m = parse("0 + # terminado\n0 512 + #x\n512 0x200 -\n").unwrap();
        assert_eq!(m.current_pass, 1);
        assert_eq!(m.current_phase, Phase::Finished);
        assert_eq!(m.blocks.len(), 2);
        // `#` pegado a un número no es un comentario: el número no es válido.
        assert!(parse("0 +\n0 512#x +\n").is_err());
    }

    #[test]
    fn malformed_mapfiles_are_typed_errors() {
        let bad = [
            ("", "sin estado"),
            ("# solo comentarios\n", "sin estado"),
            ("0 ? 1 9\n", "campos"),
            ("0 X 1\n", "estado"),
            ("0 ? 0\n", "pasada 0"),
            ("0 ? 0x1\n", "pasada no decimal"),
            ("0 ?\n0 0 +\n", "tamaño 0"),
            ("0 ?\n0 10 +\n11 10 -\n", "hueco"),
            ("0 ?\n0 10 +\n5 10 -\n", "solape"),
            ("0 ?\n0 10 x\n", "estado de bloque"),
            ("0 ?\n0 10\n", "campos del bloque"),
            ("0 ?\n0xFFFFFFFFFFFFFFFF 2 +\n", "desborda"),
        ];
        for (t, why) in bad {
            assert!(parse(t).is_err(), "{why}: {t:?}");
        }
        assert!(matches!(parse(""), Err(MapfileError::MissingStatus)));
        assert!(matches!(
            parse("0 ?\n0 10 +\n11 10 -\n"),
            Err(MapfileError::NotContiguous {
                line: 3,
                pos: 11,
                expected: 10
            })
        ));
    }

    #[test]
    fn every_phase_character_round_trips() {
        for c in ['?', '*', '%', '/', '-', 'F', 'G', '+'] {
            let p = Phase::from_char(c).unwrap();
            assert_eq!(p.as_char(), c);
            let m = parse(&format!("0x10 {c} 3\n")).unwrap();
            assert_eq!(m.current_phase, p);
            assert_eq!(m.current_pass, 3);
        }
        for st in Status::ALL {
            assert_eq!(Status::from_char(st.as_char()), Some(st));
        }
    }
}
