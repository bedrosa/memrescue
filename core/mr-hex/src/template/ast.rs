//! Árbol sintáctico de una plantilla ya resuelta (tipos y enumeraciones por índice).

use super::lexer::Pos;

/// Orden de bytes de un entero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endian {
    Little,
    Big,
}

/// Tipos primitivos de tamaño fijo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prim {
    /// Entero sin signo de `bytes` bytes (1, 2, 3, 4, 6 u 8).
    Uint(u8, Endian),
    /// Entero con signo de `bytes` bytes (1, 2, 4 u 8).
    Int(u8, Endian),
    /// GUID de 16 bytes (tres primeros campos little-endian).
    Guid,
    /// Fecha FILETIME de Windows (u64 LE, centenas de ns desde 1601).
    FileTime,
    /// Fecha FAT (u16 LE).
    FatDate,
    /// Hora FAT (u16 LE).
    FatTime,
}

impl Prim {
    pub(crate) fn size(self) -> u64 {
        match self {
            Prim::Uint(n, _) | Prim::Int(n, _) => u64::from(n),
            Prim::Guid => 16,
            Prim::FileTime => 8,
            Prim::FatDate | Prim::FatTime => 2,
        }
    }

    /// Tipo primitivo por su nombre en la plantilla.
    pub(crate) fn by_name(name: &str) -> Option<Prim> {
        use Endian::*;
        Some(match name {
            "u8" => Prim::Uint(1, Little),
            "u16" => Prim::Uint(2, Little),
            "u24" => Prim::Uint(3, Little),
            "u32" => Prim::Uint(4, Little),
            "u48" => Prim::Uint(6, Little),
            "u64" => Prim::Uint(8, Little),
            "u16be" => Prim::Uint(2, Big),
            "u24be" => Prim::Uint(3, Big),
            "u32be" => Prim::Uint(4, Big),
            "u48be" => Prim::Uint(6, Big),
            "u64be" => Prim::Uint(8, Big),
            "i8" => Prim::Int(1, Little),
            "i16" => Prim::Int(2, Little),
            "i32" => Prim::Int(4, Little),
            "i64" => Prim::Int(8, Little),
            "i16be" => Prim::Int(2, Big),
            "i32be" => Prim::Int(4, Big),
            "i64be" => Prim::Int(8, Big),
            "guid" => Prim::Guid,
            "filetime" => Prim::FileTime,
            "fatdate" => Prim::FatDate,
            "fattime" => Prim::FatTime,
            _ => return None,
        })
    }
}

/// Tipos de longitud variable: la expresión entre corchetes es su longitud.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sized {
    /// Bytes en hexadecimal (longitud en bytes).
    Bytes,
    /// Texto de un byte por carácter (longitud en bytes).
    Ascii,
    /// Texto UTF-16LE (longitud en unidades de 16 bits).
    Utf16,
}

#[derive(Debug, Clone)]
pub(crate) enum TypeRef {
    Prim(Prim),
    Sized(Sized, Expr),
    /// Estructura por índice en [`Ast::structs`].
    Struct(usize),
}

#[derive(Debug, Clone)]
pub(crate) enum Count {
    One,
    /// `[expr]`: número fijo de elementos.
    Fixed(Expr),
    /// `[*]`: elementos hasta el final de la estructura que lo contiene o del búfer.
    Fill,
    /// `[until expr]`: elementos hasta que la condición (evaluada con los campos del elemento
    /// recién leído) sea cierta, o hasta el final.
    Until(Expr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Display {
    Default,
    Hex,
    /// Enumeración (índice en [`Ast::enums`]).
    Enum(usize),
    /// Banderas (índice en [`Ast::enums`]).
    Flags(usize),
}

#[derive(Debug, Clone)]
pub(crate) enum Expect {
    Value(Expr),
    /// Bytes exactos (cadena literal comparada con los bytes del campo).
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone)]
pub(crate) struct Field {
    pub name: String,
    pub ty: TypeRef,
    pub count: Count,
    pub label: Option<String>,
    pub display: Display,
    pub expect: Option<Expect>,
    pub pos: Pos,
}

#[derive(Debug, Clone)]
pub(crate) enum Stmt {
    Field(Field),
    If {
        cond: Expr,
        then: Vec<Stmt>,
        els: Vec<Stmt>,
        pos: Pos,
    },
    /// Sitúa el cursor en `expr` bytes desde el inicio de la estructura.
    At(Expr, Pos),
    /// Extensión declarada de la estructura (bytes desde su inicio).
    Size(Expr, Pos),
    /// Comprobación de coherencia con su mensaje.
    Check(Expr, String, Pos),
    /// Valor calculado (nodo sin bytes propios).
    Let {
        name: String,
        expr: Expr,
        label: Option<String>,
        display: Display,
        pos: Pos,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct StructDef {
    pub name: String,
    pub label: Option<String>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub(crate) struct EnumDef {
    pub items: Vec<(u64, String)>,
}

/// Variables integradas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Var {
    /// Posición del cursor desde el inicio de la estructura actual.
    Pos,
    /// Inicio de la estructura actual desde el inicio del búfer.
    Start,
    /// Longitud del búfer.
    Len,
    /// Bytes que quedan desde el cursor hasta el final del búfer.
    Remaining,
    /// Índice del elemento actual en su matriz (0 si no es un elemento).
    Index,
}

impl Var {
    pub(crate) fn by_name(s: &str) -> Option<Var> {
        Some(match s {
            "pos" => Var::Pos,
            "start" => Var::Start,
            "len" => Var::Len,
            "remaining" => Var::Remaining,
            "index" => Var::Index,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnOp {
    Neg,
    Not,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinOp {
    Mul,
    Div,
    Rem,
    Add,
    Sub,
    Shl,
    Shr,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    BitAnd,
    BitXor,
    BitOr,
    And,
    Or,
}

#[derive(Debug, Clone)]
pub(crate) struct Seg {
    pub name: String,
    pub index: Option<Box<Expr>>,
}

#[derive(Debug, Clone)]
pub(crate) enum Expr {
    Num(i128),
    Path(Vec<Seg>, Pos),
    Var(Var),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>, Pos),
    /// `u8(d)`, `u16(d)`, `u32(d)`, `u64(d)`: entero little-endian de `bytes` bytes a `d` bytes del
    /// inicio de la estructura actual.
    Read(u8, Box<Expr>, Pos),
}

#[derive(Debug, Clone)]
pub(crate) enum Fixups {
    /// Secuencia de actualización de NTFS (registros FILE e INDX, tramos de 512 bytes).
    Ntfs,
}

#[derive(Debug, Clone)]
pub(crate) struct Ast {
    pub structs: Vec<StructDef>,
    pub enums: Vec<EnumDef>,
    pub root: usize,
    pub length: Option<u64>,
    pub fixups: Option<Fixups>,
}
