//! Analizador sintáctico: tokens → [`Ast`] con tipos y enumeraciones resueltos.
//!
//! Gramática en `docs/formatos/plantillas-hex.md`. Descenso recursivo con límites explícitos de
//! anidamiento (bloques y expresiones) y de número de declaraciones, para que ningún texto pueda
//! agotar la pila ni la memoria.

use super::ast::*;
use super::error::{ErrorKind, TemplateError};
use super::lexer::{Pos, Tok, Token};

/// Anidamiento máximo de bloques (`struct`, `if`, `else`).
pub const MAX_BLOCK_DEPTH: usize = 32;
/// Anidamiento máximo de una expresión.
pub const MAX_EXPR_DEPTH: usize = 64;
/// Máximo de estructuras más enumeraciones declaradas.
pub const MAX_DECLARATIONS: usize = 1024;
/// Máximo de valores de una enumeración o de unas banderas.
pub const MAX_ENUM_ITEMS: usize = 4096;
/// Máximo de sentencias en toda la plantilla.
pub const MAX_STATEMENTS: usize = 100_000;

struct Parser {
    toks: Vec<Token>,
    i: usize,
    structs: Vec<String>,
    enums: Vec<(String, bool)>,
    statements: usize,
}

fn err(pos: Pos, kind: ErrorKind) -> TemplateError {
    TemplateError {
        line: pos.line,
        column: pos.column,
        kind,
    }
}

/// Modificadores de un campo.
const MODIFIERS: [&str; 4] = ["hex", "enum", "flags", "expect"];

pub(crate) fn parse(toks: Vec<Token>) -> Result<Ast, TemplateError> {
    let mut p = Parser {
        toks,
        i: 0,
        structs: Vec::new(),
        enums: Vec::new(),
        statements: 0,
    };
    p.collect_names()?;
    let mut structs: Vec<Option<StructDef>> = vec![None; p.structs.len()];
    let mut enums: Vec<Option<EnumDef>> = vec![None; p.enums.len()];
    let mut root = None;
    let mut length = None;
    let mut fixups = None;
    loop {
        let t = p.peek().clone();
        match &t.tok {
            Tok::Eof => break,
            Tok::Punct(";") => {
                p.i += 1;
            }
            Tok::Ident(k) if k == "root" || k == "struct" => {
                let is_root = k == "root";
                p.i += 1;
                if is_root {
                    p.expect_word("struct")?;
                }
                let (name, _) = p.ident()?;
                let idx = p.structs.iter().position(|s| *s == name).unwrap_or(0);
                let label = p.opt_string();
                let body = p.block(1)?;
                structs[idx] = Some(StructDef { name, label, body });
                if is_root {
                    if root.is_some() {
                        return Err(err(
                            t.pos,
                            ErrorKind::Root("solo puede haber una estructura root"),
                        ));
                    }
                    root = Some(idx);
                }
            }
            Tok::Ident(k) if k == "enum" || k == "flags" => {
                p.i += 1;
                let (name, _) = p.ident()?;
                let idx = p.enums.iter().position(|e| e.0 == name).unwrap_or(0);
                p.punct("{")?;
                let mut items = Vec::new();
                loop {
                    match p.peek().tok.clone() {
                        Tok::Punct("}") => {
                            p.i += 1;
                            break;
                        }
                        Tok::Punct(",") | Tok::Punct(";") => p.i += 1,
                        Tok::Num(v) => {
                            p.i += 1;
                            p.punct("=")?;
                            let at = p.peek().pos;
                            let Some(text) = p.opt_string() else {
                                return Err(p.unexpected("una cadena"));
                            };
                            if items.len() >= MAX_ENUM_ITEMS {
                                return Err(err(
                                    at,
                                    ErrorKind::TooMany("valores de la enumeración"),
                                ));
                            }
                            if items.iter().any(|(x, _)| *x == v) {
                                return Err(err(at, ErrorKind::Duplicate(format!("el valor {v}"))));
                            }
                            items.push((v, text));
                        }
                        _ => return Err(p.unexpected("un valor numérico o «}»")),
                    }
                }
                enums[idx] = Some(EnumDef { items });
            }
            Tok::Ident(k) if k == "length" => {
                p.i += 1;
                if length.is_some() {
                    return Err(err(t.pos, ErrorKind::Duplicate("length".into())));
                }
                match p.next().tok {
                    Tok::Num(n) if (1..=super::MAX_DECODE_BYTES as u64).contains(&n) => {
                        length = Some(n)
                    }
                    _ => {
                        return Err(err(
                            t.pos,
                            ErrorKind::Invalid(format!(
                                "length debe ser un número entre 1 y {}",
                                super::MAX_DECODE_BYTES
                            )),
                        ))
                    }
                }
            }
            Tok::Ident(k) if k == "fixups" => {
                p.i += 1;
                if fixups.is_some() {
                    return Err(err(t.pos, ErrorKind::Duplicate("fixups".into())));
                }
                p.expect_word("ntfs")?;
                fixups = Some(Fixups::Ntfs);
            }
            _ => return Err(p.unexpected("«struct», «root», «enum», «flags», «length» o «fixups»")),
        }
    }
    let root = root.ok_or_else(|| {
        err(
            Pos { line: 1, column: 1 },
            ErrorKind::Root("falta la estructura principal («root struct»)"),
        )
    })?;
    let undefined = || {
        err(
            Pos { line: 1, column: 1 },
            ErrorKind::Invalid("declaración incompleta".into()),
        )
    };
    Ok(Ast {
        structs: structs
            .into_iter()
            .map(|s| s.ok_or_else(undefined))
            .collect::<Result<_, _>>()?,
        enums: enums
            .into_iter()
            .map(|e| e.ok_or_else(undefined))
            .collect::<Result<_, _>>()?,
        root,
        length,
        fixups,
    })
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.toks[self.i.min(self.toks.len() - 1)]
    }

    fn peek_at(&self, k: usize) -> &Tok {
        &self.toks[(self.i + k).min(self.toks.len() - 1)].tok
    }

    fn next(&mut self) -> Token {
        let t = self.peek().clone();
        if self.i < self.toks.len() - 1 {
            self.i += 1;
        }
        t
    }

    fn unexpected(&self, expected: &str) -> TemplateError {
        let t = self.peek();
        err(
            t.pos,
            ErrorKind::Unexpected {
                expected: expected.into(),
                found: t.tok.describe(),
            },
        )
    }

    fn punct(&mut self, p: &'static str) -> Result<(), TemplateError> {
        if self.peek().tok == Tok::Punct(p) {
            self.i += 1;
            Ok(())
        } else {
            Err(self.unexpected(&format!("«{p}»")))
        }
    }

    fn is_punct(&self, p: &str) -> bool {
        matches!(&self.peek().tok, Tok::Punct(x) if *x == p)
    }

    fn is_word(&self, w: &str) -> bool {
        matches!(&self.peek().tok, Tok::Ident(x) if x == w)
    }

    fn expect_word(&mut self, w: &str) -> Result<(), TemplateError> {
        if self.is_word(w) {
            self.i += 1;
            Ok(())
        } else {
            Err(self.unexpected(&format!("«{w}»")))
        }
    }

    fn ident(&mut self) -> Result<(String, Pos), TemplateError> {
        match self.peek().tok.clone() {
            Tok::Ident(s) => {
                let pos = self.peek().pos;
                self.i += 1;
                Ok((s, pos))
            }
            _ => Err(self.unexpected("un nombre")),
        }
    }

    fn opt_string(&mut self) -> Option<String> {
        if let Tok::Str(s) = self.peek().tok.clone() {
            self.i += 1;
            Some(s)
        } else {
            None
        }
    }

    /// Primera pasada: nombres de estructuras y enumeraciones de nivel superior (se pueden usar
    /// antes de declararlas).
    fn collect_names(&mut self) -> Result<(), TemplateError> {
        let mut depth = 0usize;
        for k in 0..self.toks.len() {
            match &self.toks[k].tok {
                Tok::Punct("{") => depth += 1,
                Tok::Punct("}") => depth = depth.saturating_sub(1),
                Tok::Ident(w) if depth == 0 && (w == "struct" || w == "enum" || w == "flags") => {
                    let Some(Token {
                        tok: Tok::Ident(name),
                        pos,
                    }) = self.toks.get(k + 1)
                    else {
                        continue;
                    };
                    let taken = self.structs.contains(name)
                        || self.enums.iter().any(|e| e.0 == *name)
                        || Prim::by_name(name).is_some()
                        || matches!(name.as_str(), "bytes" | "ascii" | "utf16");
                    if taken {
                        return Err(err(*pos, ErrorKind::Duplicate(name.clone())));
                    }
                    if self.structs.len() + self.enums.len() >= MAX_DECLARATIONS {
                        return Err(err(*pos, ErrorKind::TooMany("declaraciones")));
                    }
                    if w == "struct" {
                        self.structs.push(name.clone());
                    } else {
                        self.enums.push((name.clone(), w == "flags"));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn block(&mut self, depth: usize) -> Result<Vec<Stmt>, TemplateError> {
        if depth > MAX_BLOCK_DEPTH {
            return Err(err(self.peek().pos, ErrorKind::TooDeep));
        }
        self.punct("{")?;
        let mut out = Vec::new();
        loop {
            if self.is_punct("}") {
                self.i += 1;
                return Ok(out);
            }
            if self.is_punct(";") {
                self.i += 1;
                continue;
            }
            self.statements += 1;
            if self.statements > MAX_STATEMENTS {
                return Err(err(self.peek().pos, ErrorKind::TooMany("sentencias")));
            }
            out.push(self.stmt(depth)?);
        }
    }

    fn stmt(&mut self, depth: usize) -> Result<Stmt, TemplateError> {
        let t = self.peek().clone();
        let Tok::Ident(word) = &t.tok else {
            return Err(self.unexpected("un campo o una sentencia"));
        };
        if *self.peek_at(1) == Tok::Punct(":") {
            return self.field().map(Stmt::Field);
        }
        self.i += 1;
        match word.as_str() {
            "if" => {
                let cond = self.expr(0)?;
                let then = self.block(depth + 1)?;
                let els = if self.is_word("else") {
                    self.i += 1;
                    if self.is_word("if") {
                        if depth + 1 > MAX_BLOCK_DEPTH {
                            return Err(err(self.peek().pos, ErrorKind::TooDeep));
                        }
                        vec![self.stmt(depth + 1)?]
                    } else {
                        self.block(depth + 1)?
                    }
                } else {
                    Vec::new()
                };
                Ok(Stmt::If {
                    cond,
                    then,
                    els,
                    pos: t.pos,
                })
            }
            "at" => Ok(Stmt::At(self.expr(0)?, t.pos)),
            "let" => {
                let (name, _) = self.ident()?;
                self.punct("=")?;
                let expr = self.expr(0)?;
                let mut label = None;
                let mut display = Display::Default;
                loop {
                    let at = self.peek().pos;
                    if *self.peek_at(1) == Tok::Punct(":") {
                        break;
                    }
                    match self.peek().tok.clone() {
                        Tok::Str(s) if label.is_none() => {
                            self.i += 1;
                            label = Some(s);
                        }
                        Tok::Ident(w) if matches!(w.as_str(), "hex" | "enum" | "flags") => {
                            self.i += 1;
                            if display != Display::Default {
                                return Err(err(at, ErrorKind::Duplicate("el formato".into())));
                            }
                            display = self.display_of(&w)?;
                        }
                        _ => break,
                    }
                }
                Ok(Stmt::Let {
                    name,
                    expr,
                    label,
                    display,
                    pos: t.pos,
                })
            }
            "size" => Ok(Stmt::Size(self.expr(0)?, t.pos)),
            "check" => {
                let e = self.expr(0)?;
                let Some(msg) = self.opt_string() else {
                    return Err(self.unexpected("el mensaje de la comprobación (cadena)"));
                };
                Ok(Stmt::Check(e, msg, t.pos))
            }
            _ => {
                self.i -= 1;
                Err(self.unexpected("«:» tras el nombre del campo, o «if», «at», «size», «check»"))
            }
        }
    }

    fn field(&mut self) -> Result<Field, TemplateError> {
        let (name, pos) = self.ident()?;
        self.punct(":")?;
        let (tname, tpos) = self.ident()?;
        let sized = match tname.as_str() {
            "bytes" => Some(Sized::Bytes),
            "ascii" => Some(Sized::Ascii),
            "utf16" => Some(Sized::Utf16),
            _ => None,
        };
        let ty = if let Some(s) = sized {
            if !self.is_punct("[") {
                return Err(self.unexpected(&format!("«[» con la longitud de {tname}")));
            }
            self.i += 1;
            let e = self.expr(0)?;
            self.punct("]")?;
            TypeRef::Sized(s, e)
        } else if let Some(p) = Prim::by_name(&tname) {
            TypeRef::Prim(p)
        } else if let Some(i) = self.structs.iter().position(|s| *s == tname) {
            TypeRef::Struct(i)
        } else {
            return Err(err(tpos, ErrorKind::UnknownType(tname)));
        };
        let mut count = Count::One;
        if self.is_punct("[") {
            if sized.is_some() {
                return Err(err(
                    self.peek().pos,
                    ErrorKind::Invalid(format!(
                        "{tname} no admite matrices: use una estructura que lo contenga"
                    )),
                ));
            }
            self.i += 1;
            count = if self.is_punct("*") {
                self.i += 1;
                Count::Fill
            } else if self.is_word("until") {
                self.i += 1;
                Count::Until(self.expr(0)?)
            } else {
                Count::Fixed(self.expr(0)?)
            };
            self.punct("]")?;
        }
        let integer = matches!(ty, TypeRef::Prim(Prim::Uint(..) | Prim::Int(..)));
        let mut f = Field {
            name,
            ty,
            count,
            label: None,
            display: Display::Default,
            expect: None,
            pos,
        };
        loop {
            let at = self.peek().pos;
            if *self.peek_at(1) == Tok::Punct(":") {
                break;
            }
            match self.peek().tok.clone() {
                Tok::Str(s) => {
                    if f.label.is_some() {
                        return Err(err(at, ErrorKind::Duplicate("la descripción".into())));
                    }
                    self.i += 1;
                    f.label = Some(s);
                }
                Tok::Ident(w) if MODIFIERS.contains(&w.as_str()) => {
                    self.i += 1;
                    if w == "expect" {
                        if f.expect.is_some() {
                            return Err(err(at, ErrorKind::Duplicate("expect".into())));
                        }
                        if !matches!(f.count, Count::One) {
                            return Err(err(
                                at,
                                ErrorKind::Invalid("expect no se aplica a matrices".into()),
                            ));
                        }
                        f.expect = Some(match (&f.ty, self.peek().tok.clone()) {
                            (TypeRef::Sized(k, _), Tok::Str(s)) => {
                                self.i += 1;
                                Expect::Bytes(match k {
                                    Sized::Utf16 => {
                                        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
                                    }
                                    _ => s.into_bytes(),
                                })
                            }
                            (TypeRef::Prim(Prim::Uint(..) | Prim::Int(..)), t)
                                if !matches!(t, Tok::Str(_)) =>
                            {
                                Expect::Value(self.expr(0)?)
                            }
                            _ => {
                                return Err(err(
                                    at,
                                    ErrorKind::Invalid(
                                        "expect necesita un entero (con una expresión) o \
                                         bytes, ascii o utf16 (con una cadena)"
                                            .into(),
                                    ),
                                ))
                            }
                        });
                        continue;
                    }
                    if !integer {
                        return Err(err(
                            at,
                            ErrorKind::Invalid(format!("{w} solo se aplica a enteros")),
                        ));
                    }
                    if f.display != Display::Default {
                        return Err(err(at, ErrorKind::Duplicate("el formato".into())));
                    }
                    f.display = self.display_of(&w)?;
                }
                _ => break,
            }
        }
        Ok(f)
    }

    /// Formato tras la palabra `hex`, `enum` o `flags` (ya consumida).
    fn display_of(&mut self, w: &str) -> Result<Display, TemplateError> {
        if w == "hex" {
            return Ok(Display::Hex);
        }
        let (en, epos) = self.ident()?;
        let flags = w == "flags";
        match self.enums.iter().position(|e| e.0 == en && e.1 == flags) {
            Some(i) if flags => Ok(Display::Flags(i)),
            Some(i) => Ok(Display::Enum(i)),
            None => Err(err(epos, ErrorKind::UnknownEnum(en))),
        }
    }

    // ---- Expresiones ----

    fn expr(&mut self, depth: usize) -> Result<Expr, TemplateError> {
        self.binary(0, depth)
    }

    fn binary(&mut self, level: usize, depth: usize) -> Result<Expr, TemplateError> {
        const LEVELS: [&[(&str, BinOp)]; 10] = [
            &[("||", BinOp::Or)],
            &[("&&", BinOp::And)],
            &[("|", BinOp::BitOr)],
            &[("^", BinOp::BitXor)],
            &[("&", BinOp::BitAnd)],
            &[("==", BinOp::Eq), ("!=", BinOp::Ne)],
            &[
                ("<", BinOp::Lt),
                ("<=", BinOp::Le),
                (">", BinOp::Gt),
                (">=", BinOp::Ge),
            ],
            &[("<<", BinOp::Shl), (">>", BinOp::Shr)],
            &[("+", BinOp::Add), ("-", BinOp::Sub)],
            &[("*", BinOp::Mul), ("/", BinOp::Div), ("%", BinOp::Rem)],
        ];
        if depth > MAX_EXPR_DEPTH {
            return Err(err(self.peek().pos, ErrorKind::TooDeep));
        }
        if level == LEVELS.len() {
            return self.unary(depth + 1);
        }
        let mut lhs = self.binary(level + 1, depth + 1)?;
        loop {
            let t = self.peek().clone();
            let op = match &t.tok {
                Tok::Punct(p) => LEVELS[level].iter().find(|(s, _)| s == p).map(|x| x.1),
                _ => None,
            };
            let Some(op) = op else { return Ok(lhs) };
            self.i += 1;
            let rhs = self.binary(level + 1, depth + 1)?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs), t.pos);
        }
    }

    fn unary(&mut self, depth: usize) -> Result<Expr, TemplateError> {
        if depth > MAX_EXPR_DEPTH {
            return Err(err(self.peek().pos, ErrorKind::TooDeep));
        }
        let t = self.next();
        match t.tok {
            Tok::Punct("-") => Ok(Expr::Unary(UnOp::Neg, Box::new(self.unary(depth + 1)?))),
            Tok::Punct("!") => Ok(Expr::Unary(UnOp::Not, Box::new(self.unary(depth + 1)?))),
            Tok::Punct("~") => Ok(Expr::Unary(UnOp::BitNot, Box::new(self.unary(depth + 1)?))),
            Tok::Punct("(") => {
                let e = self.expr(depth + 1)?;
                self.punct(")")?;
                Ok(e)
            }
            Tok::Num(n) => Ok(Expr::Num(i128::from(n))),
            Tok::Var(v) => Var::by_name(&v)
                .map(Expr::Var)
                .ok_or_else(|| err(t.pos, ErrorKind::UnknownVariable(v))),
            Tok::Ident(name)
                if self.is_punct("(") && matches!(name.as_str(), "u8" | "u16" | "u32" | "u64") =>
            {
                self.i += 1;
                let e = self.expr(depth + 1)?;
                self.punct(")")?;
                let bytes = match name.as_str() {
                    "u8" => 1,
                    "u16" => 2,
                    "u32" => 4,
                    _ => 8,
                };
                Ok(Expr::Read(bytes, Box::new(e), t.pos))
            }
            Tok::Ident(name) => {
                let mut segs = vec![Seg { name, index: None }];
                loop {
                    if self.is_punct("[") {
                        self.i += 1;
                        let e = self.expr(depth + 1)?;
                        self.punct("]")?;
                        let last = segs.last_mut().expect("al menos un segmento");
                        if last.index.is_some() {
                            return Err(err(
                                t.pos,
                                ErrorKind::Invalid("solo se admite un índice por nombre".into()),
                            ));
                        }
                        last.index = Some(Box::new(e));
                    } else if self.is_punct(".") {
                        self.i += 1;
                        let (n, _) = self.ident()?;
                        segs.push(Seg {
                            name: n,
                            index: None,
                        });
                        if segs.len() > MAX_EXPR_DEPTH {
                            return Err(err(t.pos, ErrorKind::TooDeep));
                        }
                    } else {
                        return Ok(Expr::Path(segs, t.pos));
                    }
                }
            }
            Tok::Eof => Err(self.unexpected("una expresión")),
            _ => {
                self.i -= 1;
                Err(self.unexpected("una expresión"))
            }
        }
    }
}
