//! Intérprete: aplica una plantilla a un búfer y produce la lista de nodos (recorrido en
//! preorden con profundidad), con un estado de fiabilidad por nodo y los problemas encontrados.
//!
//! Reglas (detalle en `docs/formatos/plantillas-hex.md`, «Decodificación»):
//! - Un campo que toca un byte no fiable no tiene valor ([`Value::Untrusted`]); si una expresión
//!   lo necesita (tamaño, condición, posición), la decodificación se detiene con
//!   [`IssueKind::UntrustedDependency`]: nunca se deduce nada del relleno.
//! - Un campo que no cabe en el búfer detiene la decodificación ([`IssueKind::OutOfBuffer`]).
//! - Profundidad, elementos por matriz y nodos totales están acotados ([`Limits`]).
//! - Aritmética entera de 128 bits comprobada: desbordamiento, división por cero o desplazamiento
//!   fuera de rango son errores de evaluación con la línea y la columna de la plantilla.

use super::ast::*;
use super::lexer::Pos;
use crate::validity::Validity;

/// Límites de la decodificación.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Anidamiento máximo de estructuras y matrices durante la decodificación.
    pub max_depth: usize,
    /// Elementos máximos de una matriz.
    pub max_array: u64,
    /// Nodos máximos del resultado.
    pub max_nodes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 32,
            max_array: 65_536,
            max_nodes: 200_000,
        }
    }
}

/// Bytes que se muestran de un campo `bytes` antes de abreviar.
pub const DISPLAY_BYTES: usize = 32;
/// Caracteres que se muestran de un texto antes de abreviar.
pub const DISPLAY_CHARS: usize = 256;

/// Valor de un campo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Unsigned(u64),
    Signed(i64),
    /// Bytes en bruto (el nodo indica dónde están).
    Bytes,
    /// Texto decodificado (`ascii`: bytes no imprimibles escapados; `utf16`: sustitutos sueltos
    /// como U+FFFD).
    Text(String),
    Guid([u8; 16]),
    FileTime(u64),
    FatDate(u16),
    FatTime(u16),
    /// El campo toca bytes no fiables: no hay valor (nunca se interpreta el relleno).
    Untrusted,
}

impl Value {
    /// Valor entero, si lo es.
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Value::Unsigned(v) | Value::FileTime(v) => Some(v),
            Value::Signed(v) => u64::try_from(v).ok(),
            Value::FatDate(v) | Value::FatTime(v) => Some(u64::from(v)),
            _ => None,
        }
    }
}

/// Clase de nodo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    /// Instancia de una estructura (nombre del tipo).
    Struct(String),
    /// Matriz con su número de elementos.
    Array(u64),
    /// Campo con valor.
    Field,
    /// Valor calculado con `let` (sin bytes propios: `size` es 0).
    Computed,
}

/// Un nodo del resultado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Profundidad (0 = estructura principal).
    pub depth: u16,
    /// Nombre del campo o `[i]` para un elemento.
    pub name: String,
    /// Ruta completa (`entries[2].type`).
    pub path: String,
    /// Descripción de la plantilla.
    pub label: Option<String>,
    /// Desplazamiento desde el inicio del búfer.
    pub offset: u64,
    /// Bytes que abarca (estructuras: extensión declarada con `size` o hasta el último campo).
    pub size: u64,
    pub kind: NodeKind,
    pub value: Option<Value>,
    /// Texto para mostrar (vacío en matrices).
    pub display: String,
    /// `false` si algún byte del nodo es no fiable.
    pub trusted: bool,
    /// Resultado de `expect` (`None` sin `expect` o sin valor fiable).
    pub check: Option<bool>,
}

/// Motivo de un problema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueKind {
    /// El campo no cabe en el búfer.
    OutOfBuffer { need: u64, available: u64 },
    /// Una expresión necesita un campo no fiable.
    UntrustedDependency(String),
    /// Error de evaluación (nombre desconocido, desbordamiento, división por cero...).
    Eval(String),
    /// Se superó un límite ([`Limits`]).
    Limit(&'static str),
    /// Un elemento de una matriz `[*]` o `[until]` no avanza.
    ZeroSizeElement,
    /// Una matriz `[until]` terminó sin cumplir la condición.
    UntilNotMet,
    /// Un `check` no se cumple (mensaje de la plantilla).
    CheckFailed(String),
    /// Un `expect` no se cumple (valor esperado).
    ExpectFailed(String),
    /// La secuencia de actualización (`fixups ntfs`) no se aplicó.
    Fixups(String),
}

impl IssueKind {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            IssueKind::OutOfBuffer { .. } => "out_of_buffer",
            IssueKind::UntrustedDependency(_) => "untrusted_dependency",
            IssueKind::Eval(_) => "eval",
            IssueKind::Limit(_) => "limit",
            IssueKind::ZeroSizeElement => "zero_size_element",
            IssueKind::UntilNotMet => "until_not_met",
            IssueKind::CheckFailed(_) => "check_failed",
            IssueKind::ExpectFailed(_) => "expect_failed",
            IssueKind::Fixups(_) => "fixups",
        }
    }

    /// Mensaje en español.
    pub fn message(&self) -> String {
        match self {
            IssueKind::OutOfBuffer { need, available } => format!(
                "el campo no cabe en el búfer (necesita hasta el byte {need}, hay {available})"
            ),
            IssueKind::UntrustedDependency(n) => format!(
                "la expresión necesita «{n}», que está en un sector no fiable: no se interpreta el relleno"
            ),
            IssueKind::Eval(m) => m.clone(),
            IssueKind::Limit(w) => format!("límite superado: {w}"),
            IssueKind::ZeroSizeElement => "un elemento de la matriz no avanza (tamaño 0)".into(),
            IssueKind::UntilNotMet => {
                "la matriz llegó al final sin cumplir la condición «until»".into()
            }
            IssueKind::CheckFailed(m) => format!("comprobación no superada: {m}"),
            IssueKind::ExpectFailed(m) => format!("valor inesperado (se esperaba {m})"),
            IssueKind::Fixups(m) => format!("secuencia de actualización no aplicada: {m}"),
        }
    }
}

/// Problema encontrado al decodificar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub kind: IssueKind,
    /// Ruta del nodo en curso.
    pub path: String,
    /// Desplazamiento en el búfer.
    pub offset: u64,
    /// Posición en la plantilla de la sentencia o expresión.
    pub line: u32,
    pub column: u32,
    /// `true` si detuvo la decodificación.
    pub fatal: bool,
}

/// Estado de la secuencia de actualización (`fixups ntfs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixupStatus {
    /// La plantilla no la pide.
    NotRequested,
    /// Aplicada en estos tramos de 512 bytes.
    Applied { strides: u32 },
    /// No aplicada (los valores son los del disco, sin corregir): motivo.
    NotApplied(String),
}

/// Resultado de aplicar una plantilla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    pub nodes: Vec<Node>,
    pub issues: Vec<Issue>,
    /// `false` si un problema detuvo la decodificación (los nodos son los decodificados hasta él).
    pub complete: bool,
    pub fixups: FixupStatus,
}

impl Decoded {
    /// Primer nodo con esta ruta.
    pub fn find(&self, path: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.path == path)
    }

    /// Valor entero del nodo con esta ruta.
    pub fn u64(&self, path: &str) -> Option<u64> {
        self.find(path)?.value.as_ref()?.as_u64()
    }

    /// Número de `expect` y `check` no superados.
    pub fn failed_checks(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| {
                matches!(
                    i.kind,
                    IssueKind::CheckFailed(_) | IssueKind::ExpectFailed(_)
                )
            })
            .count()
    }
}

// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Sym {
    Num(i128),
    Untrusted,
    /// Bytes, texto o GUID: no se usan en expresiones.
    Other,
    Struct(usize),
    Array(Vec<Sym>),
}

#[derive(Default)]
struct Scope {
    vars: Vec<(String, Sym)>,
}

struct Frame {
    scope: usize,
    start: u64,
    pos: u64,
    high: u64,
    declared: Option<u64>,
    index: u64,
    path: String,
    depth: usize,
}

struct Stop(Issue);

struct Dec<'a> {
    ast: &'a Ast,
    buf: &'a [u8],
    trust: &'a Validity,
    limits: Limits,
    nodes: Vec<Node>,
    issues: Vec<Issue>,
    scopes: Vec<Scope>,
    stack: Vec<Frame>,
    at: Pos,
}

type R<T> = Result<T, Stop>;

pub(crate) fn decode(ast: &Ast, buf: &[u8], trust: &Validity, limits: Limits) -> Decoded {
    let mut fixed = None;
    let fixups = match ast.fixups {
        None => FixupStatus::NotRequested,
        Some(Fixups::Ntfs) => {
            let mut copy = buf.to_vec();
            let st = ntfs_fixups(&mut copy, trust);
            if matches!(st, FixupStatus::Applied { .. }) {
                fixed = Some(copy);
            }
            st
        }
    };
    let data = fixed.as_deref().unwrap_or(buf);
    let mut d = Dec {
        ast,
        buf: data,
        trust,
        limits,
        nodes: Vec::new(),
        issues: Vec::new(),
        scopes: Vec::new(),
        stack: Vec::new(),
        at: Pos::default(),
    };
    if let FixupStatus::NotApplied(m) = &fixups {
        d.issues.push(Issue {
            kind: IssueKind::Fixups(m.clone()),
            path: String::new(),
            offset: 0,
            line: 0,
            column: 0,
            fatal: false,
        });
    }
    let root = &ast.structs[ast.root];
    let r = if buf.len() > super::MAX_DECODE_BYTES {
        Err(d.stop(IssueKind::Limit("tamaño del búfer"), 0))
    } else {
        d.structure(
            ast.root,
            0,
            root.name.clone(),
            String::new(),
            root.label.clone(),
            0,
            0,
        )
        .map(|_| ())
    };
    let complete = match r {
        Ok(()) => true,
        Err(Stop(i)) => {
            d.issues.push(i);
            false
        }
    };
    Decoded {
        nodes: d.nodes,
        issues: d.issues,
        complete,
        fixups,
    }
}

/// Aplica la secuencia de actualización de NTFS (tramos de 512 bytes) sobre `buf`. Estricta: si
/// algún tramo fiable no termina con el número de secuencia, no se aplica ninguno.
fn ntfs_fixups(buf: &mut [u8], trust: &Validity) -> FixupStatus {
    const STRIDE: usize = 512;
    if buf.len() < STRIDE {
        return FixupStatus::NotApplied("el búfer mide menos de 512 bytes".into());
    }
    let off = usize::from(u16::from_le_bytes([buf[4], buf[5]]));
    let count = usize::from(u16::from_le_bytes([buf[6], buf[7]]));
    if !trust.is_trusted(0, STRIDE as u64) {
        return FixupStatus::NotApplied("la cabecera está en un sector no fiable".into());
    }
    if count < 2 || off < 8 || off + 2 * count > STRIDE {
        return FixupStatus::NotApplied(format!(
            "matriz de secuencia no válida (desplazamiento {off}, {count} valores)"
        ));
    }
    let strides = count - 1;
    if strides * STRIDE > buf.len() {
        return FixupStatus::NotApplied(format!(
            "el registro ocupa {} bytes y el búfer solo {}",
            strides * STRIDE,
            buf.len()
        ));
    }
    let usn = [buf[off], buf[off + 1]];
    for i in 1..=strides {
        let end = i * STRIDE - 2;
        if trust.is_trusted(end as u64, 2) && buf[end..end + 2] != usn {
            return FixupStatus::NotApplied(format!(
                "el tramo {i} no termina con el número de secuencia"
            ));
        }
    }
    for i in 1..=strides {
        let end = i * STRIDE - 2;
        if trust.is_trusted(end as u64, 2) {
            let v = [buf[off + 2 * i], buf[off + 2 * i + 1]];
            buf[end..end + 2].copy_from_slice(&v);
        }
    }
    FixupStatus::Applied {
        strides: strides as u32,
    }
}

impl Dec<'_> {
    fn frame(&self) -> &Frame {
        self.stack.last().expect("marco activo")
    }

    fn frame_mut(&mut self) -> &mut Frame {
        self.stack.last_mut().expect("marco activo")
    }

    fn stop(&self, kind: IssueKind, offset: u64) -> Stop {
        Stop(self.issue(kind, offset, true))
    }

    fn issue(&self, kind: IssueKind, offset: u64, fatal: bool) -> Issue {
        Issue {
            kind,
            path: self
                .stack
                .last()
                .map(|f| f.path.clone())
                .unwrap_or_default(),
            offset,
            line: self.at.line,
            column: self.at.column,
            fatal,
        }
    }

    fn eval_err(&self, m: impl Into<String>) -> Stop {
        let off = self.stack.last().map_or(0, |f| f.start + f.pos);
        self.stop(IssueKind::Eval(m.into()), off)
    }

    fn push_node(&mut self, n: Node) -> R<usize> {
        if self.nodes.len() >= self.limits.max_nodes {
            return Err(self.stop(IssueKind::Limit("número de nodos"), n.offset));
        }
        self.nodes.push(n);
        Ok(self.nodes.len() - 1)
    }

    fn bind(&mut self, name: &str, sym: Sym) {
        let s = self.frame().scope;
        self.scopes[s].vars.push((name.to_string(), sym));
    }

    /// Decodifica una instancia de la estructura `ty` en `at`; devuelve su extensión y su ámbito.
    #[allow(clippy::too_many_arguments)]
    fn structure(
        &mut self,
        ty: usize,
        at: u64,
        name: String,
        path: String,
        label: Option<String>,
        index: u64,
        depth: usize,
    ) -> R<(u64, usize)> {
        if depth > self.limits.max_depth {
            return Err(self.stop(IssueKind::Limit("profundidad de estructuras"), at));
        }
        let ast = self.ast;
        let def = &ast.structs[ty];
        let ni = self.push_node(Node {
            depth: depth as u16,
            name,
            path: path.clone(),
            label,
            offset: at,
            size: 0,
            kind: NodeKind::Struct(def.name.clone()),
            value: None,
            display: def.label.clone().unwrap_or_else(|| def.name.clone()),
            trusted: true,
            check: None,
        })?;
        self.scopes.push(Scope::default());
        let scope = self.scopes.len() - 1;
        self.stack.push(Frame {
            scope,
            start: at,
            pos: 0,
            high: 0,
            declared: None,
            index,
            path,
            depth,
        });
        let r = self.block(&def.body);
        let f = self.stack.pop().expect("marco propio");
        let span = f.declared.unwrap_or(f.high);
        let n = &mut self.nodes[ni];
        n.size = span;
        let avail = (self.buf.len() as u64).saturating_sub(at);
        n.trusted = self.trust.is_trusted(at, span.min(avail));
        r.map(|_| (span, scope))
    }

    fn block(&mut self, body: &[Stmt]) -> R<()> {
        for s in body {
            self.stmt(s)?;
        }
        Ok(())
    }

    fn stmt(&mut self, s: &Stmt) -> R<()> {
        match s {
            Stmt::Field(f) => {
                self.at = f.pos;
                self.field(f)
            }
            Stmt::If {
                cond,
                then,
                els,
                pos,
            } => {
                self.at = *pos;
                if self.eval(cond)? != 0 {
                    self.block(then)
                } else {
                    self.block(els)
                }
            }
            Stmt::At(e, pos) => {
                self.at = *pos;
                let v = self.eval_u64(e)?;
                let f = self.frame();
                let avail = (self.buf.len() as u64).saturating_sub(f.start);
                if v > avail {
                    return Err(self.stop(
                        IssueKind::OutOfBuffer {
                            need: f.start.saturating_add(v),
                            available: self.buf.len() as u64,
                        },
                        f.start,
                    ));
                }
                self.frame_mut().pos = v;
                Ok(())
            }
            Stmt::Size(e, pos) => {
                self.at = *pos;
                let v = self.eval_u64(e)?;
                self.frame_mut().declared = Some(v);
                Ok(())
            }
            Stmt::Let {
                name,
                expr,
                label,
                display,
                pos,
            } => {
                self.at = *pos;
                let v = self.eval(expr)?;
                let value = if let Ok(u) = u64::try_from(v) {
                    Value::Unsigned(u)
                } else if let Ok(i) = i64::try_from(v) {
                    Value::Signed(i)
                } else {
                    return Err(self.eval_err(format!("valor fuera de 64 bits: {v}")));
                };
                let disp = display_value(self.ast, &value, *display, 8);
                let fr = self.frame();
                let node = Node {
                    depth: (fr.depth + 1) as u16,
                    name: name.clone(),
                    path: self.child_path(name),
                    label: label.clone(),
                    offset: fr.start + fr.pos,
                    size: 0,
                    kind: NodeKind::Computed,
                    value: Some(value),
                    display: disp,
                    trusted: true,
                    check: None,
                };
                self.push_node(node)?;
                self.bind(name, Sym::Num(v));
                Ok(())
            }
            Stmt::Check(e, msg, pos) => {
                self.at = *pos;
                if self.eval(e)? == 0 {
                    let off = self.frame().start + self.frame().pos;
                    let i = self.issue(IssueKind::CheckFailed(msg.clone()), off, false);
                    self.issues.push(i);
                }
                Ok(())
            }
        }
    }

    fn child_path(&self, name: &str) -> String {
        let p = &self.frame().path;
        if p.is_empty() {
            name.to_string()
        } else {
            format!("{p}.{name}")
        }
    }

    fn field(&mut self, f: &Field) -> R<()> {
        let fr = self.frame();
        let at = fr.start + fr.pos;
        let depth = fr.depth + 1;
        let path = self.child_path(&f.name);
        let (span, sym) = match &f.count {
            Count::One => self.one(f, at, f.name.clone(), path, 0, depth)?,
            count => self.array(f, count, at, path, depth)?,
        };
        let fr = self.frame_mut();
        fr.pos = fr.pos.saturating_add(span);
        fr.high = fr.high.max(fr.pos);
        self.bind(&f.name, sym);
        Ok(())
    }

    fn array(
        &mut self,
        f: &Field,
        count: &Count,
        at: u64,
        path: String,
        depth: usize,
    ) -> R<(u64, Sym)> {
        if depth > self.limits.max_depth {
            return Err(self.stop(IssueKind::Limit("profundidad de estructuras"), at));
        }
        let fixed = match count {
            Count::Fixed(e) => {
                let n = self.eval_u64(e)?;
                if n > self.limits.max_array {
                    return Err(self.stop(IssueKind::Limit("elementos de una matriz"), at));
                }
                Some(n)
            }
            _ => None,
        };
        let fr = self.frame();
        let bound = match fr.declared {
            Some(d) => fr.start.saturating_add(d).min(self.buf.len() as u64),
            None => self.buf.len() as u64,
        };
        let ni = self.push_node(Node {
            depth: depth as u16,
            name: f.name.clone(),
            path: path.clone(),
            label: f.label.clone(),
            offset: at,
            size: 0,
            kind: NodeKind::Array(0),
            value: None,
            display: String::new(),
            trusted: true,
            check: None,
        })?;
        let mut elems = Vec::new();
        let mut cur = at;
        let mut i = 0u64;
        let result = loop {
            match fixed {
                Some(n) if i >= n => break Ok(()),
                None if cur >= bound => {
                    if matches!(count, Count::Until(_)) {
                        let iss = self.issue(IssueKind::UntilNotMet, cur, false);
                        self.issues.push(iss);
                    }
                    break Ok(());
                }
                None if i >= self.limits.max_array => {
                    break Err(self.stop(IssueKind::Limit("elementos de una matriz"), cur))
                }
                _ => {}
            }
            let r = self.one(
                f,
                cur,
                format!("[{i}]"),
                format!("{path}[{i}]"),
                i,
                depth + 1,
            );
            let (span, sym) = match r {
                Ok(x) => x,
                Err(e) => break Err(e),
            };
            if span == 0 && fixed.is_none() {
                break Err(self.stop(IssueKind::ZeroSizeElement, cur));
            }
            cur = cur.saturating_add(span);
            i += 1;
            let done = if let Count::Until(cond) = count {
                // La condición ve los campos del elemento recién leído.
                let (scope, start) = match &sym {
                    Sym::Struct(s) => (*s, cur - span),
                    other => {
                        self.scopes.push(Scope {
                            vars: vec![(f.name.clone(), other.clone())],
                        });
                        (self.scopes.len() - 1, cur - span)
                    }
                };
                self.stack.push(Frame {
                    scope,
                    start,
                    pos: span,
                    high: span,
                    declared: None,
                    index: i - 1,
                    path: format!("{path}[{}]", i - 1),
                    depth: depth + 1,
                });
                let v = self.eval(cond);
                self.stack.pop();
                match v {
                    Ok(v) => v != 0,
                    Err(e) => break Err(e),
                }
            } else {
                false
            };
            elems.push(sym);
            if done {
                break Ok(());
            }
        };
        let n = &mut self.nodes[ni];
        n.size = cur - at;
        n.kind = NodeKind::Array(i);
        n.display = format!("{i} elementos");
        let avail = (self.buf.len() as u64).saturating_sub(at);
        n.trusted = self.trust.is_trusted(at, (cur - at).min(avail));
        result.map(|_| (cur - at, Sym::Array(elems)))
    }

    /// Un valor (o una estructura) del tipo del campo en `at`.
    fn one(
        &mut self,
        f: &Field,
        at: u64,
        name: String,
        path: String,
        index: u64,
        depth: usize,
    ) -> R<(u64, Sym)> {
        let label = if index == 0 && name == f.name {
            f.label.clone()
        } else {
            None
        };
        let (size, kind) = match &f.ty {
            TypeRef::Struct(t) => {
                let (span, scope) = self.structure(*t, at, name, path, label, index, depth)?;
                return Ok((span, Sym::Struct(scope)));
            }
            TypeRef::Prim(p) => (p.size(), None),
            TypeRef::Sized(k, e) => {
                let n = self.eval_u64(e)?;
                let bytes = if *k == Sized::Utf16 {
                    n.checked_mul(2)
                } else {
                    Some(n)
                };
                (bytes.unwrap_or(u64::MAX), Some(*k))
            }
        };
        let len = self.buf.len() as u64;
        let end = at.checked_add(size).filter(|e| *e <= len);
        let Some(end) = end else {
            return Err(self.stop(
                IssueKind::OutOfBuffer {
                    need: at.saturating_add(size),
                    available: len,
                },
                at,
            ));
        };
        let raw = &self.buf[at as usize..end as usize];
        let trusted = self.trust.is_trusted(at, size);
        let (value, display, sym) = if !trusted {
            (
                Value::Untrusted,
                "(no fiable: sector ilegible, el contenido es relleno)".to_string(),
                Sym::Untrusted,
            )
        } else {
            match (&f.ty, kind) {
                (TypeRef::Prim(p), _) => {
                    let (v, num) = read_prim(*p, raw);
                    let disp = display_value(self.ast, &v, f.display, p.size());
                    (v, disp, num.map_or(Sym::Other, Sym::Num))
                }
                (_, Some(Sized::Bytes)) => (Value::Bytes, show_bytes(raw), Sym::Other),
                (_, Some(Sized::Ascii)) => {
                    let t = ascii(raw);
                    let d = quote(&t);
                    (Value::Text(t), d, Sym::Other)
                }
                (_, Some(Sized::Utf16)) => {
                    let t = utf16(raw);
                    let d = quote(&t);
                    (Value::Text(t), d, Sym::Other)
                }
                _ => unreachable!("las estructuras vuelven antes"),
            }
        };
        let mut check = None;
        if let (Some(exp), true) = (&f.expect, trusted) {
            let (ok, want) = match exp {
                Expect::Bytes(b) => (raw == b.as_slice(), quote(&ascii(b))),
                Expect::Value(e) => {
                    let w = self.eval(e)?;
                    let got = match &sym {
                        Sym::Num(v) => Some(*v),
                        _ => None,
                    };
                    let shown = if f.display == Display::Hex {
                        format!("0x{w:X}")
                    } else {
                        w.to_string()
                    };
                    (got == Some(w), shown)
                }
            };
            check = Some(ok);
            if !ok {
                let saved = self.at;
                self.at = f.pos;
                let iss = self.issue(IssueKind::ExpectFailed(want), at, false);
                self.at = saved;
                let mut iss = iss;
                iss.path = path.clone();
                self.issues.push(iss);
            }
        }
        self.push_node(Node {
            depth: depth as u16,
            name,
            path,
            label,
            offset: at,
            size,
            kind: NodeKind::Field,
            value: Some(value),
            display,
            trusted,
            check,
        })?;
        Ok((size, sym))
    }

    // ---- Expresiones ----

    fn eval_u64(&mut self, e: &Expr) -> R<u64> {
        let v = self.eval(e)?;
        u64::try_from(v)
            .map_err(|_| self.eval_err(format!("valor negativo o demasiado grande: {v}")))
    }

    fn eval(&mut self, e: &Expr) -> R<i128> {
        Ok(match e {
            Expr::Num(n) => *n,
            Expr::Var(v) => {
                let f = self.frame();
                let len = self.buf.len() as u64;
                i128::from(match v {
                    Var::Pos => f.pos,
                    Var::Start => f.start,
                    Var::Len => len,
                    Var::Remaining => len.saturating_sub(f.start.saturating_add(f.pos)),
                    Var::Index => f.index,
                })
            }
            Expr::Unary(op, x) => {
                let v = self.eval(x)?;
                match op {
                    UnOp::Neg => v
                        .checked_neg()
                        .ok_or_else(|| self.eval_err("desbordamiento"))?,
                    UnOp::Not => i128::from(v == 0),
                    UnOp::BitNot => !v,
                }
            }
            Expr::Binary(op, a, b, pos) => {
                let saved = self.at;
                let l = self.eval(a)?;
                // Cortocircuito.
                match op {
                    BinOp::And if l == 0 => return Ok(0),
                    BinOp::Or if l != 0 => return Ok(1),
                    _ => {}
                }
                let r = self.eval(b)?;
                self.at = *pos;
                let over = || "desbordamiento aritmético".to_string();
                let v = match op {
                    BinOp::Add => l.checked_add(r).ok_or_else(over),
                    BinOp::Sub => l.checked_sub(r).ok_or_else(over),
                    BinOp::Mul => l.checked_mul(r).ok_or_else(over),
                    BinOp::Div | BinOp::Rem if r == 0 => Err("división por cero".to_string()),
                    BinOp::Div => l.checked_div(r).ok_or_else(over),
                    BinOp::Rem => l.checked_rem(r).ok_or_else(over),
                    BinOp::Shl | BinOp::Shr if !(0..128).contains(&r) => {
                        Err(format!("desplazamiento fuera de rango: {r}"))
                    }
                    BinOp::Shl => {
                        let s = l << r;
                        if s >> r == l {
                            Ok(s)
                        } else {
                            Err(over())
                        }
                    }
                    BinOp::Shr => Ok(l >> r),
                    BinOp::Lt => Ok(i128::from(l < r)),
                    BinOp::Le => Ok(i128::from(l <= r)),
                    BinOp::Gt => Ok(i128::from(l > r)),
                    BinOp::Ge => Ok(i128::from(l >= r)),
                    BinOp::Eq => Ok(i128::from(l == r)),
                    BinOp::Ne => Ok(i128::from(l != r)),
                    BinOp::BitAnd => Ok(l & r),
                    BinOp::BitOr => Ok(l | r),
                    BinOp::BitXor => Ok(l ^ r),
                    BinOp::And | BinOp::Or => Ok(i128::from(r != 0)),
                };
                let v = v.map_err(|m| self.eval_err(m))?;
                self.at = saved;
                v
            }
            Expr::Read(bytes, off, pos) => {
                let saved = self.at;
                let o = self.eval_u64(off)?;
                self.at = *pos;
                let start = self.frame().start;
                let n = u64::from(*bytes);
                let len = self.buf.len() as u64;
                let abs = start
                    .checked_add(o)
                    .filter(|a| a.checked_add(n).is_some_and(|e| e <= len));
                let Some(abs) = abs else {
                    return Err(self.stop(
                        IssueKind::OutOfBuffer {
                            need: start.saturating_add(o).saturating_add(n),
                            available: len,
                        },
                        start,
                    ));
                };
                if !self.trust.is_trusted(abs, n) {
                    return Err(self.stop(
                        IssueKind::UntrustedDependency(format!("u{}({o})", n * 8)),
                        abs,
                    ));
                }
                let mut v = 0u64;
                for k in (0..n).rev() {
                    v = (v << 8) | u64::from(self.buf[(abs + k) as usize]);
                }
                self.at = saved;
                i128::from(v)
            }
            Expr::Path(segs, pos) => {
                let saved = self.at;
                self.at = *pos;
                let v = self.path(segs)?;
                self.at = saved;
                v
            }
        })
    }

    fn path(&mut self, segs: &[Seg]) -> R<i128> {
        let full: Vec<&str> = segs.iter().map(|s| s.name.as_str()).collect();
        let full = full.join(".");
        let first = &segs[0].name;
        let mut sym = None;
        for f in self.stack.iter().rev() {
            if let Some((_, s)) = self.scopes[f.scope]
                .vars
                .iter()
                .rev()
                .find(|v| v.0 == *first)
            {
                sym = Some(s.clone());
                break;
            }
        }
        let Some(mut sym) = sym else {
            return Err(self.eval_err(format!("nombre desconocido «{first}»")));
        };
        for (k, seg) in segs.iter().enumerate() {
            if k > 0 {
                let Sym::Struct(sc) = sym else {
                    return Err(self.eval_err(format!("«{full}»: no es una estructura")));
                };
                let found = self.scopes[sc]
                    .vars
                    .iter()
                    .rev()
                    .find(|v| v.0 == seg.name)
                    .map(|v| v.1.clone());
                sym = found.ok_or_else(|| {
                    self.eval_err(format!("«{full}»: no existe el campo «{}»", seg.name))
                })?;
            }
            if let Some(ix) = &seg.index {
                let i = self.eval(ix)?;
                let Sym::Array(items) = sym else {
                    return Err(self.eval_err(format!("«{full}»: no es una matriz")));
                };
                let item = usize::try_from(i).ok().and_then(|i| items.get(i)).cloned();
                sym = item.ok_or_else(|| {
                    self.eval_err(format!("«{full}»: índice {i} fuera de la matriz"))
                })?;
            }
        }
        match sym {
            Sym::Num(v) => Ok(v),
            Sym::Untrusted => {
                let off = self.frame().start + self.frame().pos;
                Err(self.stop(IssueKind::UntrustedDependency(full), off))
            }
            _ => Err(self.eval_err(format!("«{full}» no es un valor numérico"))),
        }
    }
}

// ---- Lectura y presentación de valores ----

fn read_prim(p: Prim, raw: &[u8]) -> (Value, Option<i128>) {
    let uint = |n: usize, e: Endian| -> u64 {
        let mut v = 0u64;
        for k in 0..n {
            let b = match e {
                Endian::Little => raw[n - 1 - k],
                Endian::Big => raw[k],
            };
            v = (v << 8) | u64::from(b);
        }
        v
    };
    match p {
        Prim::Uint(n, e) => {
            let v = uint(usize::from(n), e);
            (Value::Unsigned(v), Some(i128::from(v)))
        }
        Prim::Int(n, e) => {
            let v = uint(usize::from(n), e);
            let bits = u32::from(n) * 8;
            let s = ((v << (64 - bits)) as i64) >> (64 - bits);
            (Value::Signed(s), Some(i128::from(s)))
        }
        Prim::Guid => {
            let mut g = [0u8; 16];
            g.copy_from_slice(raw);
            (Value::Guid(g), None)
        }
        Prim::FileTime => {
            let v = uint(8, Endian::Little);
            (Value::FileTime(v), Some(i128::from(v)))
        }
        Prim::FatDate => {
            let v = uint(2, Endian::Little) as u16;
            (Value::FatDate(v), Some(i128::from(v)))
        }
        Prim::FatTime => {
            let v = uint(2, Endian::Little) as u16;
            (Value::FatTime(v), Some(i128::from(v)))
        }
    }
}

fn display_value(ast: &Ast, v: &Value, disp: Display, size: u64) -> String {
    let hex = |x: u64| format!("0x{:0w$X}", x, w = (size * 2) as usize);
    match *v {
        Value::Unsigned(x) => match disp {
            Display::Default => x.to_string(),
            Display::Hex => hex(x),
            Display::Enum(i) => {
                let e = &ast.enums[i];
                match e.items.iter().find(|(k, _)| *k == x) {
                    Some((_, t)) => format!("{} ({t})", hex(x)),
                    None => format!("{} (desconocido)", hex(x)),
                }
            }
            Display::Flags(i) => {
                let e = &ast.enums[i];
                let mut names = Vec::new();
                let mut rest = x;
                for (k, t) in &e.items {
                    if *k != 0 && x & k == *k {
                        names.push(t.clone());
                        rest &= !k;
                    }
                }
                if rest != 0 {
                    names.push(format!("otros 0x{rest:X}"));
                }
                if names.is_empty() {
                    hex(x)
                } else {
                    format!("{} [{}]", hex(x), names.join(", "))
                }
            }
        },
        Value::Signed(x) => match disp {
            Display::Default => x.to_string(),
            _ => {
                let bits = size * 8;
                let mask = if bits >= 64 {
                    u64::MAX
                } else {
                    (1u64 << bits) - 1
                };
                let as_u = (x as u64) & mask;
                display_value(ast, &Value::Unsigned(as_u), disp, size)
            }
        },
        Value::Guid(g) => format_guid(&g),
        Value::FileTime(t) => filetime(t),
        Value::FatDate(d) => fat_date(d),
        Value::FatTime(t) => fat_time(t),
        Value::Bytes | Value::Text(_) | Value::Untrusted => String::new(),
    }
}

/// GUID con los tres primeros campos en little-endian (orden de UEFI y de Windows).
pub fn format_guid(g: &[u8; 16]) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u32::from_le_bytes([g[0], g[1], g[2], g[3]]),
        u16::from_le_bytes([g[4], g[5]]),
        u16::from_le_bytes([g[6], g[7]]),
        g[8],
        g[9],
        g[10],
        g[11],
        g[12],
        g[13],
        g[14],
        g[15]
    )
}

/// Días desde 1970-01-01 → (año, mes, día) del calendario gregoriano proléptico.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// FILETIME (centenas de ns desde 1601-01-01 UTC) en ISO 8601.
pub fn filetime(t: u64) -> String {
    if t == 0 {
        return "0 (sin fecha)".into();
    }
    let secs = (t / 10_000_000) as i64 - 11_644_473_600;
    let frac = t % 10_000_000;
    let (y, mo, d) = civil(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02}.{frac:07} UTC",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// Fecha FAT: año desde 1980 (bits 9-15), mes (5-8) y día (0-4).
pub fn fat_date(v: u16) -> String {
    let (y, m, d) = (1980 + (v >> 9), (v >> 5) & 0xF, v & 0x1F);
    if (1..=12).contains(&m) && d >= 1 {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        format!("0x{v:04X} (fecha no válida)")
    }
}

/// Hora FAT: horas (bits 11-15), minutos (5-10) y segundos / 2 (0-4).
pub fn fat_time(v: u16) -> String {
    let (h, m, s) = (v >> 11, (v >> 5) & 0x3F, (v & 0x1F) * 2);
    if h < 24 && m < 60 && s < 60 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("0x{v:04X} (hora no válida)")
    }
}

fn show_bytes(raw: &[u8]) -> String {
    let shown: Vec<String> = raw
        .iter()
        .take(DISPLAY_BYTES)
        .map(|b| format!("{b:02X}"))
        .collect();
    let mut s = shown.join(" ");
    if raw.len() > DISPLAY_BYTES {
        s.push_str(&format!(" ... ({} bytes)", raw.len()));
    }
    s
}

/// Texto de un byte por carácter: imprimibles ASCII tal cual, el resto como `\xHH`.
fn ascii(raw: &[u8]) -> String {
    let mut s = String::with_capacity(raw.len());
    for &b in raw {
        match b {
            b'\\' => s.push_str("\\\\"),
            0x20..=0x7E => s.push(b as char),
            _ => s.push_str(&format!("\\x{b:02X}")),
        }
    }
    s
}

fn utf16(raw: &[u8]) -> String {
    let units = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn quote(t: &str) -> String {
    let mut s = String::from("\"");
    for (i, c) in t.chars().enumerate() {
        if i == DISPLAY_CHARS {
            s.push_str("\" ...");
            return s;
        }
        match c {
            '"' => s.push_str("\\\""),
            c if c.is_control() => s.push_str(&format!("\\u{{{:X}}}", c as u32)),
            c => s.push(c),
        }
    }
    s.push('"');
    s
}
