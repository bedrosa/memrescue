//! Biblioteca de firmas (INV-02 §7.2, ADR-009): tipos de fichero declarados en ficheros propios
//! con el subconjunto de TOML de [`crate::config`], validados al cargarlos.
//!
//! La biblioteca integrada (`firmas/integradas.toml`) se escribió a partir de las
//! especificaciones públicas de cada formato (campo `fuente`). Las firmas de usuario usan el
//! mismo esquema; una firma de usuario inválida se descarta con su error y no impide cargar las
//! demás.

use crate::config::{self, Table, Value};
use crate::pattern::{Pattern, PatternError};
use std::fmt;
use thiserror::Error;

/// Límite de la posición de una firma de cabecera: debe caber en los primeros 4096 bytes del
/// fichero (paridad RW-02).
pub const HEADER_WINDOW: usize = 4096;

/// Texto de la biblioteca integrada.
pub const BUILTIN_TOML: &str = include_str!("../firmas/integradas.toml");

/// Categoría de un tipo (INV-02 §7.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    Imagen,
    Video,
    Audio,
    Documento,
    HojaCalculo,
    Presentacion,
    ArchivoComprimido,
    BaseDeDatos,
    Correo,
    Ejecutable,
    Texto,
    Otros,
}

impl Category {
    pub const ALL: [Category; 12] = [
        Category::Imagen,
        Category::Video,
        Category::Audio,
        Category::Documento,
        Category::HojaCalculo,
        Category::Presentacion,
        Category::ArchivoComprimido,
        Category::BaseDeDatos,
        Category::Correo,
        Category::Ejecutable,
        Category::Texto,
        Category::Otros,
    ];

    /// Nombre estable (ficheros de firmas, JSON, carpetas de exportación).
    pub fn name(self) -> &'static str {
        match self {
            Category::Imagen => "imagen",
            Category::Video => "video",
            Category::Audio => "audio",
            Category::Documento => "documento",
            Category::HojaCalculo => "hoja_calculo",
            Category::Presentacion => "presentacion",
            Category::ArchivoComprimido => "archivo_comprimido",
            Category::BaseDeDatos => "base_de_datos",
            Category::Correo => "correo",
            Category::Ejecutable => "ejecutable",
            Category::Texto => "texto",
            Category::Otros => "otros",
        }
    }

    pub fn parse(s: &str) -> Option<Category> {
        Category::ALL.into_iter().find(|c| c.name() == s)
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Calculador de tamaño integrado (código de MemRescue; el fichero de firmas solo lo nombra).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Calculator {
    Jpeg,
    Png,
    Gif,
    Pdf,
    Zip,
    Ole,
    Bmff,
    Riff,
}

impl Calculator {
    pub const ALL: [Calculator; 8] = [
        Calculator::Jpeg,
        Calculator::Png,
        Calculator::Gif,
        Calculator::Pdf,
        Calculator::Zip,
        Calculator::Ole,
        Calculator::Bmff,
        Calculator::Riff,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Calculator::Jpeg => "jpeg",
            Calculator::Png => "png",
            Calculator::Gif => "gif",
            Calculator::Pdf => "pdf",
            Calculator::Zip => "zip",
            Calculator::Ole => "ole",
            Calculator::Bmff => "bmff",
            Calculator::Riff => "riff",
        }
    }

    pub fn parse(s: &str) -> Option<Calculator> {
        Calculator::ALL.into_iter().find(|c| c.name() == s)
    }
}

/// Firma de cabecera: patrón y desplazamiento (fijo o intervalo) respecto al inicio del fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub pattern: Pattern,
    pub min_offset: usize,
    pub max_offset: usize,
    /// Fiable según INV-02 §7.6 (puede cerrar un fichero abierto).
    pub reliable: bool,
    /// `false` si es no fiable y el tipo no tiene validador (se carga desactivada).
    pub enabled: bool,
    pub line: usize,
}

/// Regla de elección del pie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FooterRule {
    /// El primer pie encontrado.
    First,
    /// El último pie antes del límite (PDF con actualizaciones incrementales).
    Last,
}

/// Firma de fin (pie).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footer {
    pub pattern: Pattern,
    pub rule: FooterRule,
    /// El pie forma parte del fichero.
    pub include: bool,
    /// Distancia máxima de búsqueda desde el inicio del fichero.
    pub max_search: u64,
}

/// Tamaño declarado en un campo de la cabecera: `valor × escala + ajuste`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeField {
    pub offset: usize,
    pub width: u8,
    pub big_endian: bool,
    pub scale: u64,
    pub adjust: i64,
}

impl SizeField {
    /// Tamaño a partir de los bytes del campo (`None` si desborda o es negativo).
    pub fn size_from(&self, bytes: &[u8]) -> Option<u64> {
        let w = usize::from(self.width);
        if bytes.len() < w {
            return None;
        }
        let mut v: u64 = 0;
        for i in 0..w {
            let b = if self.big_endian {
                bytes[i]
            } else {
                bytes[w - 1 - i]
            };
            v = v << 8 | u64::from(b);
        }
        let s = i128::from(v) * i128::from(self.scale) + i128::from(self.adjust);
        u64::try_from(s).ok()
    }
}

/// Tipo de fichero de la biblioteca.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileType {
    pub id: String,
    pub extensions: Vec<String>,
    pub category: Category,
    pub source: String,
    pub container: bool,
    pub min_size: u64,
    pub max_size: u64,
    pub calculator: Option<Calculator>,
    pub headers: Vec<Header>,
    pub footer: Option<Footer>,
    pub size_field: Option<SizeField>,
    /// Procede de un fichero de firmas de usuario.
    pub user: bool,
    pub line: usize,
}

impl FileType {
    /// Extensión principal (la primera declarada).
    pub fn extension(&self) -> &str {
        &self.extensions[0]
    }
}

/// Motivo de un error de carga.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LoadErrorKind {
    #[error("{0}")]
    Syntax(String),
    #[error("patrón no válido: {0}")]
    Pattern(PatternError),
    #[error("falta el campo obligatorio «{0}»")]
    Missing(&'static str),
    #[error("«{key}» debe ser {expected}, no {found}")]
    WrongType {
        key: String,
        expected: &'static str,
        found: &'static str,
    },
    #[error("clave desconocida «{0}»")]
    UnknownKey(String),
    #[error("tabla desconocida o fuera de lugar «[{0}]»")]
    UnknownTable(String),
    #[error("identificador no válido «{0}» (se espera [a-z0-9_]+)")]
    BadId(String),
    #[error("identificador repetido «{0}»")]
    DuplicateId(String),
    #[error("extensión no válida «{0}» (se espera [a-z0-9]{{1,16}})")]
    BadExtension(String),
    #[error("calculador desconocido «{0}»")]
    UnknownCalculator(String),
    #[error("categoría desconocida «{0}»")]
    UnknownCategory(String),
    #[error("tamaño no válido «{0}» (entero o «N B/KiB/MiB/GiB/TiB»)")]
    BadSize(String),
    #[error("tamano_min ({min}) es mayor que tamano_max ({max})")]
    MinAboveMax { min: u64, max: u64 },
    #[error("desplazamiento no válido: {0}")]
    BadOffset(String),
    #[error(
        "la firma debe caber en los primeros {HEADER_WINDOW} bytes (desplazamiento máximo {max_offset} + longitud {len})"
    )]
    OutsideWindow { max_offset: usize, len: usize },
    #[error("el tipo no tiene ninguna cabecera")]
    NoHeader,
    #[error("«{0}» no se combina con un calculador ni con la otra forma de tamaño")]
    Exclusive(&'static str),
    #[error("valor no válido para «{key}»: {detail}")]
    BadValue { key: String, detail: String },
    #[error("versión de esquema no admitida: {0} (se espera 1)")]
    Version(i128),
    /// Aviso (no impide cargar el tipo): cabecera no fiable sin validador, cargada desactivada.
    #[error(
        "cabecera no fiable ({bits} bits fijos) y el tipo no tiene calculador que la valide: se carga desactivada"
    )]
    DisabledHeader { bits: u32 },
}

/// Error (o aviso) de carga con su origen y línea.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{origin}:{line}: {kind}")]
pub struct LoadError {
    pub origin: String,
    pub line: usize,
    pub kind: LoadErrorKind,
}

impl LoadError {
    /// `true` si es solo un aviso (el tipo se cargó).
    pub fn is_warning(&self) -> bool {
        matches!(self.kind, LoadErrorKind::DisabledHeader { .. })
    }
}

/// Conjunto de tipos cargados.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Library {
    pub types: Vec<FileType>,
}

/// Interpreta un tamaño: entero o cadena «N unidad».
pub fn parse_size(v: &Value) -> Option<u64> {
    match v {
        Value::Int(n) => u64::try_from(*n).ok(),
        Value::Str(s) => {
            let s = s.trim();
            let (num, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
                Some(i) => (&s[..i], s[i..].trim()),
                None => (s, "B"),
            };
            let n: u64 = num.parse().ok()?;
            let m: u64 = match unit {
                "B" => 1,
                "KiB" => 1 << 10,
                "MiB" => 1 << 20,
                "GiB" => 1 << 30,
                "TiB" => 1 << 40,
                _ => return None,
            };
            n.checked_mul(m)
        }
        _ => None,
    }
}

struct Ctx<'a> {
    origin: &'a str,
    errors: Vec<LoadError>,
}

impl Ctx<'_> {
    fn err(&mut self, line: usize, kind: LoadErrorKind) {
        self.errors.push(LoadError {
            origin: self.origin.to_string(),
            line,
            kind,
        });
    }
}

/// Lector de los pares de una tabla con control de claves desconocidas.
struct Fields<'t> {
    t: &'t Table,
    used: Vec<bool>,
}

impl<'t> Fields<'t> {
    fn new(t: &'t Table) -> Self {
        Fields {
            t,
            used: vec![false; t.entries.len()],
        }
    }

    fn get(&mut self, key: &str) -> Option<(&'t Value, usize)> {
        let i = self.t.entries.iter().position(|(k, _, _)| k == key)?;
        self.used[i] = true;
        let (_, v, l) = &self.t.entries[i];
        Some((v, *l))
    }

    fn unknown(&self) -> Vec<(String, usize)> {
        self.t
            .entries
            .iter()
            .zip(&self.used)
            .filter(|(_, u)| !**u)
            .map(|((k, _, l), _)| (k.clone(), *l))
            .collect()
    }
}

fn wrong(key: &str, expected: &'static str, v: &Value) -> LoadErrorKind {
    LoadErrorKind::WrongType {
        key: key.to_string(),
        expected,
        found: v.kind(),
    }
}

fn get_str(
    f: &mut Fields<'_>,
    key: &str,
) -> Result<Option<(String, usize)>, (usize, LoadErrorKind)> {
    match f.get(key) {
        None => Ok(None),
        Some((Value::Str(s), l)) => Ok(Some((s.clone(), l))),
        Some((v, l)) => Err((l, wrong(key, "una cadena", v))),
    }
}

fn get_bool(f: &mut Fields<'_>, key: &str) -> Result<Option<bool>, (usize, LoadErrorKind)> {
    match f.get(key) {
        None => Ok(None),
        Some((Value::Bool(b), _)) => Ok(Some(*b)),
        Some((v, l)) => Err((l, wrong(key, "un booleano", v))),
    }
}

fn get_size(f: &mut Fields<'_>, key: &str) -> Result<Option<u64>, (usize, LoadErrorKind)> {
    match f.get(key) {
        None => Ok(None),
        Some((v, l)) => match parse_size(v) {
            Some(n) => Ok(Some(n)),
            None => Err((
                l,
                LoadErrorKind::BadSize(match v {
                    Value::Str(s) => s.clone(),
                    Value::Int(n) => n.to_string(),
                    other => other.kind().to_string(),
                }),
            )),
        },
    }
}

fn get_int(f: &mut Fields<'_>, key: &str) -> Result<Option<(i128, usize)>, (usize, LoadErrorKind)> {
    match f.get(key) {
        None => Ok(None),
        Some((Value::Int(n), l)) => Ok(Some((*n, l))),
        Some((v, l)) => Err((l, wrong(key, "un entero", v))),
    }
}

fn check_unknown(f: &Fields<'_>) -> Result<(), (usize, LoadErrorKind)> {
    match f.unknown().into_iter().next() {
        Some((k, l)) => Err((l, LoadErrorKind::UnknownKey(k))),
        None => Ok(()),
    }
}

fn pattern(f: &mut Fields<'_>, table_line: usize) -> Result<Pattern, (usize, LoadErrorKind)> {
    let (p, l) = get_str(f, "patron")?.ok_or((table_line, LoadErrorKind::Missing("patron")))?;
    Pattern::parse(&p).map_err(|e| (l, LoadErrorKind::Pattern(e)))
}

fn header(t: &Table) -> Result<Header, (usize, LoadErrorKind)> {
    let mut f = Fields::new(t);
    let pattern = pattern(&mut f, t.line)?;
    let (min_offset, max_offset) = match f.get("desplazamiento") {
        None => (0, 0),
        Some((Value::Int(n), l)) => {
            let o =
                usize::try_from(*n).map_err(|_| (l, LoadErrorKind::BadOffset(n.to_string())))?;
            (o, o)
        }
        Some((Value::Array(a), l)) => match a.as_slice() {
            [Value::Int(a), Value::Int(b)] => {
                let lo = usize::try_from(*a).ok();
                let hi = usize::try_from(*b).ok();
                match (lo, hi) {
                    (Some(lo), Some(hi)) if lo <= hi => (lo, hi),
                    _ => {
                        return Err((
                            l,
                            LoadErrorKind::BadOffset(format!("[{a}, {b}] (se espera [min, max])")),
                        ))
                    }
                }
            }
            _ => {
                return Err((
                    l,
                    LoadErrorKind::BadOffset("se espera un entero o [min, max]".into()),
                ))
            }
        },
        Some((v, l)) => return Err((l, wrong("desplazamiento", "un entero o [min, max]", v))),
    };
    check_unknown(&f)?;
    if max_offset.saturating_add(pattern.max_len()) > HEADER_WINDOW {
        return Err((
            t.line,
            LoadErrorKind::OutsideWindow {
                max_offset,
                len: pattern.max_len(),
            },
        ));
    }
    Ok(Header {
        reliable: pattern.is_reliable(),
        enabled: true,
        pattern,
        min_offset,
        max_offset,
        line: t.line,
    })
}

fn footer(t: &Table, default_search: u64) -> Result<Footer, (usize, LoadErrorKind)> {
    let mut f = Fields::new(t);
    let pattern = pattern(&mut f, t.line)?;
    let rule = match get_str(&mut f, "regla")? {
        None => FooterRule::First,
        Some((s, _)) if s == "primero" => FooterRule::First,
        Some((s, _)) if s == "ultimo" => FooterRule::Last,
        Some((s, l)) => {
            return Err((
                l,
                LoadErrorKind::BadValue {
                    key: "regla".into(),
                    detail: format!("«{s}» (se espera primero o ultimo)"),
                },
            ))
        }
    };
    let include = get_bool(&mut f, "incluir")?.unwrap_or(true);
    let max_search = get_size(&mut f, "busqueda_max")?.unwrap_or(default_search);
    check_unknown(&f)?;
    Ok(Footer {
        pattern,
        rule,
        include,
        max_search,
    })
}

fn size_field(t: &Table) -> Result<SizeField, (usize, LoadErrorKind)> {
    let mut f = Fields::new(t);
    let (offset, l) = get_int(&mut f, "desplazamiento")?
        .ok_or((t.line, LoadErrorKind::Missing("desplazamiento")))?;
    let offset =
        usize::try_from(offset).map_err(|_| (l, LoadErrorKind::BadOffset(offset.to_string())))?;
    let (width, wl) = get_int(&mut f, "ancho")?.ok_or((t.line, LoadErrorKind::Missing("ancho")))?;
    if ![1, 2, 4, 8].contains(&width) {
        return Err((
            wl,
            LoadErrorKind::BadValue {
                key: "ancho".into(),
                detail: format!("{width} (se espera 1, 2, 4 u 8)"),
            },
        ));
    }
    let big_endian = match get_str(&mut f, "orden")? {
        None => false,
        Some((s, _)) if s == "le" => false,
        Some((s, _)) if s == "be" => true,
        Some((s, l)) => {
            return Err((
                l,
                LoadErrorKind::BadValue {
                    key: "orden".into(),
                    detail: format!("«{s}» (se espera le o be)"),
                },
            ))
        }
    };
    let scale = match get_int(&mut f, "escala")? {
        None => 1,
        Some((n, l)) => u64::try_from(n).ok().filter(|n| *n >= 1).ok_or((
            l,
            LoadErrorKind::BadValue {
                key: "escala".into(),
                detail: format!("{n} (se espera ≥ 1)"),
            },
        ))?,
    };
    let adjust = match get_int(&mut f, "ajuste")? {
        None => 0,
        Some((n, l)) => i64::try_from(n).map_err(|_| {
            (
                l,
                LoadErrorKind::BadValue {
                    key: "ajuste".into(),
                    detail: n.to_string(),
                },
            )
        })?,
    };
    check_unknown(&f)?;
    let width = width as u8;
    if offset + usize::from(width) > HEADER_WINDOW {
        return Err((
            t.line,
            LoadErrorKind::OutsideWindow {
                max_offset: offset,
                len: usize::from(width),
            },
        ));
    }
    Ok(SizeField {
        offset,
        width,
        big_endian,
        scale,
        adjust,
    })
}

/// Tipo cargado con sus avisos (línea, aviso).
type Loaded = (FileType, Vec<(usize, LoadErrorKind)>);

/// Interpreta un `[[tipo]]` y sus subtablas.
fn file_type(t: &Table, subs: &[&Table], user: bool) -> Result<Loaded, (usize, LoadErrorKind)> {
    let mut f = Fields::new(t);
    let (id, idl) = get_str(&mut f, "id")?.ok_or((t.line, LoadErrorKind::Missing("id")))?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        return Err((idl, LoadErrorKind::BadId(id)));
    }
    let extensions = match f.get("extensiones") {
        None => return Err((t.line, LoadErrorKind::Missing("extensiones"))),
        Some((Value::Array(a), l)) if !a.is_empty() => {
            let mut out = Vec::new();
            for v in a {
                match v {
                    Value::Str(s)
                        if (1..=16).contains(&s.len())
                            && s.bytes()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) =>
                    {
                        out.push(s.clone())
                    }
                    Value::Str(s) => return Err((l, LoadErrorKind::BadExtension(s.clone()))),
                    other => return Err((l, wrong("extensiones", "una matriz de cadenas", other))),
                }
            }
            out
        }
        Some((v, l)) => return Err((l, wrong("extensiones", "una matriz de cadenas no vacía", v))),
    };
    let category = match get_str(&mut f, "categoria")? {
        None => return Err((t.line, LoadErrorKind::Missing("categoria"))),
        Some((s, l)) => Category::parse(&s).ok_or((l, LoadErrorKind::UnknownCategory(s)))?,
    };
    let source = get_str(&mut f, "fuente")?.map(|x| x.0).unwrap_or_default();
    let container = get_bool(&mut f, "contenedor")?.unwrap_or(false);
    let min_size = get_size(&mut f, "tamano_min")?.unwrap_or(1).max(1);
    let max_size = get_size(&mut f, "tamano_max")?.unwrap_or(1 << 30);
    if min_size > max_size {
        return Err((
            t.line,
            LoadErrorKind::MinAboveMax {
                min: min_size,
                max: max_size,
            },
        ));
    }
    let calculator = match get_str(&mut f, "calculador")? {
        None => None,
        Some((s, l)) => {
            Some(Calculator::parse(&s).ok_or((l, LoadErrorKind::UnknownCalculator(s)))?)
        }
    };
    check_unknown(&f)?;
    let mut headers = Vec::new();
    let mut footer_v = None;
    let mut field = None;
    for s in subs {
        match (s.path[1].as_str(), s.array, s.path.len()) {
            ("cabecera", true, 2) => headers.push(header(s)?),
            ("pie", false, 2) if footer_v.is_none() => footer_v = Some(footer(s, max_size)?),
            ("campo_tamano", false, 2) if field.is_none() => field = Some(size_field(s)?),
            _ => return Err((s.line, LoadErrorKind::UnknownTable(s.path.join(".")))),
        }
    }
    if headers.is_empty() {
        return Err((t.line, LoadErrorKind::NoHeader));
    }
    if footer_v.is_some() && (calculator.is_some() || field.is_some()) {
        return Err((t.line, LoadErrorKind::Exclusive("pie")));
    }
    if field.is_some() && calculator.is_some() {
        return Err((t.line, LoadErrorKind::Exclusive("campo_tamano")));
    }
    let mut warnings = Vec::new();
    if calculator.is_none() {
        for h in headers.iter_mut().filter(|h| !h.reliable) {
            h.enabled = false;
            warnings.push((
                h.line,
                LoadErrorKind::DisabledHeader {
                    bits: h.pattern.fixed_bits(),
                },
            ));
        }
    }
    Ok((
        FileType {
            id,
            extensions,
            category,
            source,
            container,
            min_size,
            max_size,
            calculator,
            headers,
            footer: footer_v,
            size_field: field,
            user,
            line: t.line,
        },
        warnings,
    ))
}

impl Library {
    /// Biblioteca integrada (validada por las pruebas; un error aquí es un fallo de compilación
    /// de la biblioteca, no de los datos del usuario).
    pub fn builtin() -> Library {
        let mut lib = Library::default();
        let errors = lib.add_source(BUILTIN_TOML, "integradas.toml", false);
        assert!(
            errors.iter().all(LoadError::is_warning),
            "biblioteca integrada no válida: {errors:?}"
        );
        lib
    }

    /// Carga un fichero de firmas estricto: cualquier error (no aviso) es fatal.
    pub fn parse(text: &str, origin: &str) -> Result<(Library, Vec<LoadError>), Vec<LoadError>> {
        let mut lib = Library::default();
        let errors = lib.add_source(text, origin, false);
        if errors.iter().any(|e| !e.is_warning()) {
            return Err(errors);
        }
        Ok((lib, errors))
    }

    /// Añade las firmas de usuario de `text`: los tipos válidos se cargan y los inválidos se
    /// descartan; devuelve los errores y avisos (con `origin` y línea).
    pub fn add_user(&mut self, text: &str, origin: &str) -> Vec<LoadError> {
        self.add_source(text, origin, true)
    }

    fn add_source(&mut self, text: &str, origin: &str, user: bool) -> Vec<LoadError> {
        let doc = config::parse(text);
        let mut ctx = Ctx {
            origin,
            errors: Vec::new(),
        };
        // Líneas con error de sintaxis: invalidan el tipo que las contiene.
        let bad_lines: Vec<usize> = doc.errors.iter().map(|e| e.line).collect();
        for e in doc.errors {
            ctx.err(e.line, LoadErrorKind::Syntax(e.msg));
        }
        // Tabla raíz: solo `version`.
        let root = &doc.tables[0];
        for (k, v, l) in &root.entries {
            match (k.as_str(), v) {
                ("version", Value::Int(1)) => {}
                ("version", Value::Int(n)) => ctx.err(*l, LoadErrorKind::Version(*n)),
                ("version", v) => ctx.err(*l, wrong("version", "un entero", v)),
                _ => ctx.err(*l, LoadErrorKind::UnknownKey(k.clone())),
            }
        }
        let mut i = 1;
        while i < doc.tables.len() {
            let t = &doc.tables[i];
            if !(t.array && t.path.len() == 1 && t.path[0] == "tipo") {
                ctx.err(t.line, LoadErrorKind::UnknownTable(t.path.join(".")));
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < doc.tables.len()
                && doc.tables[j].path.len() > 1
                && doc.tables[j].path[0] == "tipo"
            {
                j += 1;
            }
            let subs: Vec<&Table> = doc.tables[i + 1..j].iter().collect();
            let end_line = doc.tables.get(j).map_or(usize::MAX, |t| t.line);
            let syntax_inside = bad_lines.iter().any(|l| *l > t.line && *l < end_line);
            match file_type(t, &subs, user) {
                Ok((ft, warnings)) => {
                    if syntax_inside {
                        // El error ya está anotado; el tipo no se carga.
                    } else if self.types.iter().any(|x| x.id == ft.id) {
                        ctx.err(t.line, LoadErrorKind::DuplicateId(ft.id));
                    } else {
                        for (l, w) in warnings {
                            ctx.err(l, w);
                        }
                        self.types.push(ft);
                    }
                }
                Err((l, k)) => ctx.err(l, k),
            }
            i = j;
        }
        ctx.errors
    }

    /// Tipo por identificador.
    pub fn get(&self, id: &str) -> Option<&FileType> {
        self.types.iter().find(|t| t.id == id)
    }

    /// Subconjunto por identificadores y categorías (ambos opcionales; un tipo pasa si está en
    /// alguno de los dos). Un identificador desconocido es un error.
    pub fn select(&self, ids: &[String], categories: &[Category]) -> Result<Library, String> {
        for id in ids {
            if self.get(id).is_none() {
                return Err(format!("tipo desconocido «{id}»"));
            }
        }
        if ids.is_empty() && categories.is_empty() {
            return Ok(self.clone());
        }
        Ok(Library {
            types: self
                .types
                .iter()
                .filter(|t| ids.contains(&t.id) || categories.contains(&t.category))
                .cloned()
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_library_loads_cleanly_with_sources() {
        let (lib, warnings) = Library::parse(BUILTIN_TOML, "integradas.toml").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        for id in [
            "jpeg", "png", "gif", "pdf", "zip", "ole", "mp4", "mov", "avi", "wav", "webp",
        ] {
            let t = lib.get(id).unwrap_or_else(|| panic!("falta {id}"));
            assert!(!t.source.is_empty(), "{id} sin fuente");
            assert!(t.calculator.is_some(), "{id} sin calculador");
            assert!(t.headers.iter().all(|h| h.enabled));
        }
        // JPEG usa cabeceras con máscara (no fiables) validadas por su calculador.
        assert!(lib.get("jpeg").unwrap().headers.iter().any(|h| !h.reliable));
        assert!(lib.get("png").unwrap().headers[0].reliable);
        assert_eq!(Library::builtin(), lib);
    }

    #[test]
    fn load_errors_are_typed_with_line() {
        let text = r#"
[[tipo]]
id = "a"
extensiones = ["a"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = "41 42 43 44 45"
  desplazamiento = 4092

[[tipo]]
id = "b"
extensiones = ["b"]
categoria = "nada"
  [[tipo.cabecera]]
  patron = "41 42 43 44 45"

[[tipo]]
id = "c"
extensiones = ["c"]
categoria = "otros"
calculador = "magia"
  [[tipo.cabecera]]
  patron = "41 42 43 44 45"

[[tipo]]
id = "d"
extensiones = ["d"]
categoria = "otros"
tamano_min = "2 MiB"
tamano_max = "1 MiB"
  [[tipo.cabecera]]
  patron = "41 42 43 44 45"

[[tipo]]
id = "e"
extensiones = ["e"]
categoria = "otros"

[[tipo]]
id = "f"
extensiones = ["f"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = "41 4G"

[[tipo]]
id = "ok"
extensiones = ["ok"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = '"OKAY"'

[[tipo]]
id = "ok"
extensiones = ["ok"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = '"OKAY"'

[[tipo]]
id = "g"
extensiones = ["g"]
categoria = "otros"
desconocida = 1
  [[tipo.cabecera]]
  patron = '"GGGH"'

[[tipo]]
id = "h"
extensiones = ["h"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = '"HH"'
"#;
        let mut lib = Library::default();
        let errs = lib.add_user(text, "usuario.toml");
        let got: Vec<(usize, String)> = errs
            .iter()
            .map(|e| {
                let k = match &e.kind {
                    LoadErrorKind::OutsideWindow { .. } => "window",
                    LoadErrorKind::UnknownCategory(_) => "category",
                    LoadErrorKind::UnknownCalculator(_) => "calculator",
                    LoadErrorKind::MinAboveMax { .. } => "minmax",
                    LoadErrorKind::NoHeader => "noheader",
                    LoadErrorKind::Pattern(_) => "pattern",
                    LoadErrorKind::DuplicateId(_) => "duplicate",
                    LoadErrorKind::UnknownKey(_) => "unknownkey",
                    LoadErrorKind::DisabledHeader { .. } => "disabled",
                    other => panic!("inesperado {other:?}"),
                };
                (e.line, k.to_string())
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (6, "window".into()),
                (13, "category".into()),
                (21, "calculator".into()),
                (25, "minmax".into()),
                (34, "noheader".into()),
                (44, "pattern".into()),
                (53, "duplicate".into()),
                (64, "unknownkey".into()),
                (72, "disabled".into()),
            ]
        );
        // Los válidos se cargan aunque haya otros inválidos; «h» se carga desactivada.
        let ids: Vec<&str> = lib.types.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["ok", "h"]);
        assert!(!lib.get("h").unwrap().headers[0].enabled);
        assert!(errs[0].to_string().starts_with("usuario.toml:6: "));
    }

    #[test]
    fn syntax_error_discards_only_its_type() {
        let text = "[[tipo]]\nid = \"a\"\nextensiones = [\"a\"]\ncategoria = \"otros\"\nbasura\n  [[tipo.cabecera]]\n  patron = '\"AAAB\"'\n[[tipo]]\nid = \"b\"\nextensiones = [\"b\"]\ncategoria = \"otros\"\n  [[tipo.cabecera]]\n  patron = '\"BBBC\"'\n";
        let mut lib = Library::default();
        let errs = lib.add_user(text, "u.toml");
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].line, 5);
        assert_eq!(lib.types.len(), 1);
        assert_eq!(lib.types[0].id, "b");
        // Con la biblioteca integrada cargada, un id repetido de usuario se rechaza.
        let mut b = Library::builtin();
        let n = b.types.len();
        let e = b.add_user(
            "[[tipo]]\nid = \"png\"\nextensiones = [\"png\"]\ncategoria = \"imagen\"\n[[tipo.cabecera]]\npatron = '\"XPNG\"'\n",
            "u.toml",
        );
        assert!(matches!(e[0].kind, LoadErrorKind::DuplicateId(_)));
        assert_eq!(b.types.len(), n);
    }

    #[test]
    fn size_values_and_fields() {
        assert_eq!(parse_size(&Value::Str("256 MiB".into())), Some(256 << 20));
        assert_eq!(parse_size(&Value::Str("12".into())), Some(12));
        assert_eq!(parse_size(&Value::Int(7)), Some(7));
        assert_eq!(parse_size(&Value::Str("1 MB".into())), None);
        assert_eq!(parse_size(&Value::Int(-1)), None);
        let f = SizeField {
            offset: 4,
            width: 4,
            big_endian: false,
            scale: 1,
            adjust: 8,
        };
        assert_eq!(f.size_from(&[0x10, 0, 0, 0]), Some(0x18));
        let b = SizeField {
            big_endian: true,
            scale: 512,
            adjust: -1,
            ..f
        };
        assert_eq!(b.size_from(&[0, 0, 0, 2]), Some(1023));
        assert_eq!(
            SizeField { adjust: -10, ..f }.size_from(&[0, 0, 0, 0]),
            None
        );
    }

    #[test]
    fn select_by_type_and_category() {
        let lib = Library::builtin();
        let s = lib.select(&["png".into()], &[Category::Video]).unwrap();
        let ids: Vec<&str> = s.types.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["png", "mp4", "mov", "avi"]);
        assert!(lib.select(&["nada".into()], &[]).is_err());
    }
}
