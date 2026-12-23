//! Errores tipados del analizador de plantillas, siempre con línea y columna.

use std::fmt;

/// Error de carga de una plantilla: posición (línea y columna desde 1, columna en caracteres) y
/// motivo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateError {
    pub line: u32,
    pub column: u32,
    pub kind: ErrorKind,
}

/// Motivo de un [`TemplateError`]. El código estable de cada variante está en
/// [`ErrorKind::code`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    /// El texto supera [`super::MAX_TEMPLATE_BYTES`].
    TooLarge(usize),
    UnexpectedChar(char),
    UnterminatedString,
    InvalidEscape(char),
    StringTooLong,
    IdentifierTooLong,
    InvalidNumber(String),
    /// Se esperaba `expected` y se encontró `found`.
    Unexpected {
        expected: String,
        found: String,
    },
    /// Nombre de tipo que no es primitivo ni una estructura declarada.
    UnknownType(String),
    /// Enumeración o banderas no declaradas.
    UnknownEnum(String),
    /// Variable integrada desconocida (`$algo`).
    UnknownVariable(String),
    /// Estructura, enumeración o directiva repetida.
    Duplicate(String),
    /// Ninguna estructura `root` o más de una.
    Root(&'static str),
    /// Anidamiento de bloques o de expresiones por encima del límite.
    TooDeep,
    /// Demasiadas declaraciones, valores o sentencias.
    TooMany(&'static str),
    /// Construcción válida sintácticamente pero no admitida en ese contexto.
    Invalid(String),
}

impl ErrorKind {
    /// Código estable (JSON, pruebas).
    pub fn code(&self) -> &'static str {
        match self {
            ErrorKind::TooLarge(_) => "too_large",
            ErrorKind::UnexpectedChar(_) => "unexpected_char",
            ErrorKind::UnterminatedString => "unterminated_string",
            ErrorKind::InvalidEscape(_) => "invalid_escape",
            ErrorKind::StringTooLong => "string_too_long",
            ErrorKind::IdentifierTooLong => "identifier_too_long",
            ErrorKind::InvalidNumber(_) => "invalid_number",
            ErrorKind::Unexpected { .. } => "unexpected_token",
            ErrorKind::UnknownType(_) => "unknown_type",
            ErrorKind::UnknownEnum(_) => "unknown_enum",
            ErrorKind::UnknownVariable(_) => "unknown_variable",
            ErrorKind::Duplicate(_) => "duplicate",
            ErrorKind::Root(_) => "root",
            ErrorKind::TooDeep => "too_deep",
            ErrorKind::TooMany(_) => "too_many",
            ErrorKind::Invalid(_) => "invalid",
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorKind::TooLarge(n) => write!(
                f,
                "plantilla demasiado grande: {n} bytes (máximo {})",
                super::MAX_TEMPLATE_BYTES
            ),
            ErrorKind::UnexpectedChar(c) => write!(f, "carácter no válido {c:?}"),
            ErrorKind::UnterminatedString => write!(f, "cadena sin cerrar"),
            ErrorKind::InvalidEscape(c) => write!(f, "secuencia de escape no válida \\{c}"),
            ErrorKind::StringTooLong => write!(f, "cadena demasiado larga"),
            ErrorKind::IdentifierTooLong => write!(f, "identificador demasiado largo"),
            ErrorKind::InvalidNumber(s) => write!(f, "número no válido «{s}»"),
            ErrorKind::Unexpected { expected, found } => {
                write!(f, "se esperaba {expected} y se encontró {found}")
            }
            ErrorKind::UnknownType(s) => write!(f, "tipo desconocido «{s}»"),
            ErrorKind::UnknownEnum(s) => write!(f, "enumeración o banderas desconocidas «{s}»"),
            ErrorKind::UnknownVariable(s) => write!(f, "variable desconocida «${s}»"),
            ErrorKind::Duplicate(s) => write!(f, "«{s}» está repetido"),
            ErrorKind::Root(s) => write!(f, "{s}"),
            ErrorKind::TooDeep => write!(f, "anidamiento demasiado profundo"),
            ErrorKind::TooMany(s) => write!(f, "demasiados elementos: {s}"),
            ErrorKind::Invalid(s) => write!(f, "{s}"),
        }
    }
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "plantilla, línea {}, columna {}: {}",
            self.line, self.column, self.kind
        )
    }
}

impl std::error::Error for TemplateError {}
