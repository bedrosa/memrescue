//! Analizador léxico del lenguaje de plantillas (`docs/formatos/plantillas-hex.md`, «Léxico»).

use super::error::{ErrorKind, TemplateError};

/// Posición en el texto de la plantilla (línea y columna desde 1, columna en caracteres).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pos {
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tok {
    Ident(String),
    /// `$nombre`: variable integrada.
    Var(String),
    Num(u64),
    Str(String),
    /// Signo de puntuación u operador (`{`, `==`, `<<`...).
    Punct(&'static str),
    Eof,
}

impl Tok {
    /// Descripción para los mensajes de error.
    pub(crate) fn describe(&self) -> String {
        match self {
            Tok::Ident(s) => format!("«{s}»"),
            Tok::Var(s) => format!("«${s}»"),
            Tok::Num(n) => format!("el número {n}"),
            Tok::Str(_) => "una cadena".into(),
            Tok::Punct(p) => format!("«{p}»"),
            Tok::Eof => "el final del texto".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub tok: Tok,
    pub pos: Pos,
}

/// Operadores de dos caracteres, antes que los de uno.
const PUNCT2: [&str; 8] = ["==", "!=", "<=", ">=", "<<", ">>", "&&", "||"];
const PUNCT1: [&str; 22] = [
    "{", "}", "[", "]", "(", ")", ":", ",", ";", ".", "=", "<", ">", "+", "-", "*", "/", "%", "&",
    "|", "^", "!",
];

/// Longitud máxima de una cadena literal (caracteres).
pub const MAX_STRING_CHARS: usize = 4096;
/// Longitud máxima de un identificador.
pub const MAX_IDENT_CHARS: usize = 64;

struct Cursor<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    pos: Pos,
}

impl Cursor<'_> {
    fn peek(&mut self) -> Option<char> {
        self.chars.peek().copied()
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.chars.next()?;
        if c == '\n' {
            self.pos.line += 1;
            self.pos.column = 1;
        } else {
            self.pos.column += 1;
        }
        Some(c)
    }
}

fn err(pos: Pos, kind: ErrorKind) -> TemplateError {
    TemplateError {
        line: pos.line,
        column: pos.column,
        kind,
    }
}

/// Divide el texto en tokens. Los comentarios van de `#` al final de la línea.
pub(crate) fn tokenize(text: &str) -> Result<Vec<Token>, TemplateError> {
    let mut c = Cursor {
        chars: text.chars().peekable(),
        pos: Pos { line: 1, column: 1 },
    };
    let mut out = Vec::new();
    loop {
        // Espacios y comentarios.
        while let Some(ch) = c.peek() {
            if ch == '#' {
                while c.peek().is_some_and(|x| x != '\n') {
                    c.bump();
                }
            } else if ch.is_whitespace() {
                c.bump();
            } else {
                break;
            }
        }
        let pos = c.pos;
        let Some(ch) = c.peek() else {
            out.push(Token { tok: Tok::Eof, pos });
            return Ok(out);
        };
        let tok = if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' {
            let var = ch == '$';
            if var {
                c.bump();
            }
            let mut s = String::new();
            while let Some(x) = c.peek().filter(|x| x.is_ascii_alphanumeric() || *x == '_') {
                s.push(x);
                c.bump();
                if s.len() > MAX_IDENT_CHARS {
                    return Err(err(pos, ErrorKind::IdentifierTooLong));
                }
            }
            if var {
                if s.is_empty() || s.starts_with(|x: char| x.is_ascii_digit()) {
                    return Err(err(pos, ErrorKind::UnexpectedChar('$')));
                }
                Tok::Var(s)
            } else {
                Tok::Ident(s)
            }
        } else if ch.is_ascii_digit() {
            Tok::Num(number(&mut c, pos)?)
        } else if ch == '"' {
            Tok::Str(string(&mut c, pos)?)
        } else {
            c.bump();
            let two = c.peek().map(|n| {
                let mut s = String::from(ch);
                s.push(n);
                s
            });
            if let Some(p) = two.and_then(|t| PUNCT2.iter().find(|p| **p == t)) {
                c.bump();
                Tok::Punct(p)
            } else if let Some(p) = PUNCT1.iter().find(|p| p.starts_with(ch) && p.len() == 1) {
                Tok::Punct(p)
            } else if ch == '~' {
                Tok::Punct("~")
            } else {
                return Err(err(pos, ErrorKind::UnexpectedChar(ch)));
            }
        };
        out.push(Token { tok, pos });
    }
}

/// Número decimal, `0x` hexadecimal o `0b` binario, con `_` como separador.
fn number(c: &mut Cursor<'_>, pos: Pos) -> Result<u64, TemplateError> {
    let mut raw = String::new();
    while let Some(x) = c.peek().filter(|x| x.is_ascii_alphanumeric() || *x == '_') {
        raw.push(x);
        c.bump();
        if raw.len() > 80 {
            return Err(err(pos, ErrorKind::InvalidNumber(raw)));
        }
    }
    let clean: String = raw.chars().filter(|&x| x != '_').collect();
    let (digits, radix) = if let Some(h) = clean
        .strip_prefix("0x")
        .or_else(|| clean.strip_prefix("0X"))
    {
        (h, 16)
    } else if let Some(b) = clean
        .strip_prefix("0b")
        .or_else(|| clean.strip_prefix("0B"))
    {
        (b, 2)
    } else {
        (clean.as_str(), 10)
    };
    if digits.is_empty() || raw.ends_with('_') {
        return Err(err(pos, ErrorKind::InvalidNumber(raw)));
    }
    u64::from_str_radix(digits, radix).map_err(|_| err(pos, ErrorKind::InvalidNumber(raw)))
}

/// Cadena entre comillas dobles con los escapes `\"`, `\\`, `\n` y `\t`; no puede contener un
/// salto de línea.
fn string(c: &mut Cursor<'_>, pos: Pos) -> Result<String, TemplateError> {
    c.bump();
    let mut s = String::new();
    let mut n = 0usize;
    loop {
        let at = c.pos;
        match c.bump() {
            None | Some('\n') => return Err(err(pos, ErrorKind::UnterminatedString)),
            Some('"') => return Ok(s),
            Some('\\') => match c.bump() {
                Some('"') => s.push('"'),
                Some('\\') => s.push('\\'),
                Some('n') => s.push('\n'),
                Some('t') => s.push('\t'),
                Some(x) => return Err(err(at, ErrorKind::InvalidEscape(x))),
                None => return Err(err(pos, ErrorKind::UnterminatedString)),
            },
            Some(x) => s.push(x),
        }
        n += 1;
        if n > MAX_STRING_CHARS {
            return Err(err(pos, ErrorKind::StringTooLong));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Tok> {
        tokenize(s).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn tokens_and_positions() {
        let t = tokenize("a: u16 # c\n  @").unwrap_err();
        assert_eq!((t.line, t.column), (2, 3));
        assert_eq!(
            toks("x>=0x1F_00 && $pos<<2 \"a\\\"b\""),
            vec![
                Tok::Ident("x".into()),
                Tok::Punct(">="),
                Tok::Num(0x1F00),
                Tok::Punct("&&"),
                Tok::Var("pos".into()),
                Tok::Punct("<<"),
                Tok::Num(2),
                Tok::Str("a\"b".into()),
                Tok::Eof
            ]
        );
        assert_eq!(
            toks("0b101 ~"),
            vec![Tok::Num(5), Tok::Punct("~"), Tok::Eof]
        );
    }

    #[test]
    fn lexical_errors_carry_position() {
        for (src, line, col) in [
            ("\n  \"abc", 2, 3),
            ("x 0xZZ", 1, 3),
            ("99999999999999999999999", 1, 1),
            ("1_", 1, 1),
            ("\"\\q\"", 1, 2),
            ("$", 1, 1),
            ("$1", 1, 1),
        ] {
            let e = tokenize(src).unwrap_err();
            assert_eq!((e.line, e.column), (line, col), "{src}: {e}");
        }
        let long = "a".repeat(MAX_IDENT_CHARS + 1);
        assert!(matches!(
            tokenize(&long).unwrap_err().kind,
            ErrorKind::IdentifierTooLong
        ));
    }
}
