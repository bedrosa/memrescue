//! Búsqueda por nombre en el árbol virtual (#100): comodines, reglas de mayúsculas del sistema de
//! archivos de origen, ámbito (una carpeta o todo el árbol), filtros por estado y categoría,
//! resultados acotados, cancelación y orden determinista. Capa pura sobre un [`Vfs`] terminado:
//! no lee el origen. Formato y ejemplos en `docs/formatos/vfs.md` («Búsqueda por nombre»).
//!
//! **Patrón** ([`NamePattern`]): lista de reglas separadas por `;`; gana la primera que coincide y
//! `!` al principio de una regla la hace de exclusión; si ninguna coincide, el nombre pasa solo
//! cuando todas las reglas son de exclusión (las mismas reglas que [`crate::filter::NameRules`]).
//! Comodines: `*` (cualquier secuencia, también vacía) y `?` (exactamente un carácter). `\` hace
//! literal el carácter siguiente (`\*`, `\?`, `\;`, `\!`, `\\`), para los nombres POSIX que los
//! contienen. Los espacios alrededor de cada regla se ignoran. Un patrón vacío lo deja pasar todo.
//! El patrón se compara con el **nombre** del nodo (no con la ruta), carácter a carácter: un par
//! sustituto es un carácter y una unidad UTF-16 suelta también.
//!
//! **Mayúsculas** ([`CaseMode`], [`CaseTable`]): por defecto las del sistema de archivos de origen
//! (NTFS: la tabla `$UpCase` del volumen, que el árbol guarda al construirse, o el plegado simple
//! documentado si el volumen no tiene una tabla válida); también el plegado simple de Unicode
//! unidad a unidad o la comparación exacta. La tabla se aplica unidad a unidad al nombre y al patrón.
//!
//! **Orden y memoria.** Los resultados salen en el orden del recorrido en profundidad del árbol
//! (cada directorio antes que su contenido, los hijos en su orden determinista), así que dos
//! búsquedas iguales dan la misma lista. El recorrido usa una pila de (nodo, hijo siguiente): la
//! memoria es la profundidad más los resultados, acotados por [`SearchQuery::max_results`]. Al
//! llegar al máximo la búsqueda se detiene con `truncated` y [`SearchResult::next`] permite
//! continuar (`start_after`).

use std::fmt;
use std::sync::{Arc, OnceLock};

use crate::arena::Vfs;
use crate::filter::{Filter, MAX_RULES, MAX_RULE_CHARS};
use crate::ntfs::BuildObserver;
use crate::{NodeId, NodeKind, Result, VfsError};

/// Resultados por defecto de una búsqueda.
pub const DEFAULT_MAX_RESULTS: usize = 10_000;
/// Máximo de resultados que se pueden pedir en una búsqueda.
pub const MAX_RESULTS_LIMIT: usize = 1_000_000;
/// Nodos visitados entre dos comprobaciones de cancelación y progreso.
const CHECK_EVERY: u64 = 4096;

/// Tabla de mayúsculas de un sistema de archivos: la mayúscula de cada unidad UTF-16 (65 536
/// entradas), el plegado simple o ninguna (sistemas que distinguen mayúsculas).
#[derive(Clone, PartialEq, Eq)]
pub struct CaseTable {
    table: Option<Box<[u16]>>,
    sensitive: bool,
    source: String,
}

impl fmt::Debug for CaseTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaseTable")
            .field("table", &self.table.is_some())
            .field("sensitive", &self.sensitive)
            .field("source", &self.source)
            .finish()
    }
}

impl CaseTable {
    /// Plegado simple de Unicode unidad a unidad ([`crate::name::fold_unit`]).
    pub fn simple() -> Self {
        CaseTable {
            table: None,
            sensitive: false,
            source: "plegado simple".into(),
        }
    }

    /// Sin plegado: distingue mayúsculas.
    pub fn sensitive() -> Self {
        CaseTable {
            table: None,
            sensitive: true,
            source: "exacta".into(),
        }
    }

    /// Tabla de 65 536 entradas a partir de una función (p. ej. `$UpCase` de NTFS).
    pub fn from_fn(source: impl Into<String>, up: impl Fn(u16) -> u16) -> Self {
        let table: Box<[u16]> = (0..=u16::MAX).map(up).collect();
        CaseTable {
            table: Some(table),
            sensitive: false,
            source: source.into(),
        }
    }

    /// Mayúscula de una unidad según la tabla.
    pub fn up(&self, u: u16) -> u16 {
        match &self.table {
            Some(t) => t[usize::from(u)],
            None if self.sensitive => u,
            None => crate::name::fold_unit(u),
        }
    }

    /// `true` si la tabla distingue mayúsculas.
    pub fn is_case_sensitive(&self) -> bool {
        self.sensitive
    }

    /// Origen de la tabla («$UpCase del volumen», «plegado simple», «exacta»...).
    pub fn source(&self) -> &str {
        &self.source
    }
}

fn simple_table() -> Arc<CaseTable> {
    static T: OnceLock<Arc<CaseTable>> = OnceLock::new();
    Arc::clone(T.get_or_init(|| Arc::new(CaseTable::simple())))
}

/// Reglas de mayúsculas de una búsqueda.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaseMode {
    /// Las del sistema de archivos de origen ([`Vfs::case_table`]); plegado simple si el árbol no
    /// tiene tabla.
    #[default]
    Source,
    /// Plegado simple de Unicode unidad a unidad.
    Simple,
    /// Distinguir mayúsculas.
    Sensitive,
}

impl CaseMode {
    /// Código estable (CLI y JSON).
    pub fn code(self) -> &'static str {
        match self {
            CaseMode::Source => "origen",
            CaseMode::Simple => "simple",
            CaseMode::Sensitive => "exacta",
        }
    }

    pub fn from_code(s: &str) -> Option<CaseMode> {
        [CaseMode::Source, CaseMode::Simple, CaseMode::Sensitive]
            .into_iter()
            .find(|m| m.code() == s)
    }
}

/// Elemento de un patrón.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    /// Carácter literal (ver [`elements`]).
    Lit(u32),
    /// `?`
    One,
    /// `*`
    Star,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    include: bool,
    toks: Vec<Tok>,
}

/// Patrón de búsqueda por nombre (ver el módulo).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamePattern {
    rules: Vec<Rule>,
}

/// Divide por `;` sin escapar, conservando los escapes.
fn split_rules(s: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let last = out.last_mut().expect("siempre hay una regla");
                last.push('\\');
                if let Some(n) = chars.next() {
                    last.push(n);
                }
            }
            ';' => out.push(String::new()),
            c => out.last_mut().expect("siempre hay una regla").push(c),
        }
    }
    out
}

/// Elemento de un carácter: su valor escalar (fuera del plano básico) o su unidad UTF-16.
fn char_element(c: char) -> u32 {
    c as u32
}

impl NamePattern {
    /// Patrón de una lista `regla;regla;!exclusión` (ver el módulo).
    pub fn parse(s: &str) -> Result<Self> {
        let mut rules = Vec::new();
        for raw in split_rules(s) {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let (include, pat) = match raw.strip_prefix('!') {
                Some(p) => (false, p.trim_start()),
                None => (true, raw),
            };
            if pat.is_empty() {
                return Err(VfsError::InvalidFilter(format!("regla vacía: «{raw}»")));
            }
            if pat.chars().count() > MAX_RULE_CHARS {
                return Err(VfsError::InvalidFilter(format!(
                    "regla de más de {MAX_RULE_CHARS} caracteres"
                )));
            }
            let mut toks = Vec::new();
            let mut chars = pat.chars();
            while let Some(c) = chars.next() {
                let t = match c {
                    '\\' => match chars.next() {
                        Some(n) => Tok::Lit(char_element(n)),
                        None => {
                            return Err(VfsError::InvalidFilter(format!(
                                "«\\» al final de la regla «{raw}»"
                            )))
                        }
                    },
                    '*' => Tok::Star,
                    '?' => Tok::One,
                    c => Tok::Lit(char_element(c)),
                };
                if t == Tok::Star && toks.last() == Some(&Tok::Star) {
                    continue;
                }
                toks.push(t);
            }
            rules.push(Rule { include, toks });
            if rules.len() > MAX_RULES {
                return Err(VfsError::InvalidFilter(format!(
                    "más de {MAX_RULES} reglas"
                )));
            }
        }
        Ok(NamePattern { rules })
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// ¿Pasa un nombre (unidades UTF-16 originales) con las mayúsculas de `case`?
    pub fn matches(&self, name: &[u16], case: &CaseTable) -> bool {
        self.compile(case).matches(name, case)
    }

    fn compile(&self, case: &CaseTable) -> Compiled {
        let fold = |t: Tok| match t {
            Tok::Lit(v) => Tok::Lit(fold_element(v, case)),
            t => t,
        };
        Compiled {
            rules: self
                .rules
                .iter()
                .map(|r| Rule {
                    include: r.include,
                    toks: r.toks.iter().copied().map(fold).collect(),
                })
                .collect(),
            all_exclusions: self.rules.iter().all(|r| !r.include),
        }
    }
}

/// Pliega un elemento: las unidades del plano básico con la tabla; el resto, igual.
fn fold_element(v: u32, case: &CaseTable) -> u32 {
    match u16::try_from(v) {
        Ok(u) => u32::from(case.up(u)),
        Err(_) => v,
    }
}

/// Elementos plegados de un nombre: un carácter por elemento (pares sustitutos unidos; cada
/// unidad suelta es un elemento sin plegar).
fn elements(name: &[u16], case: &CaseTable, out: &mut Vec<u32>) {
    out.clear();
    for r in char::decode_utf16(name.iter().copied()) {
        out.push(match r {
            Ok(c) => fold_element(char_element(c), case),
            Err(e) => u32::from(e.unpaired_surrogate()),
        });
    }
}

/// Comodines con retroceso lineal (`*` recuerda su posición).
fn glob(p: &[Tok], s: &[u32]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        match p.get(pi) {
            Some(Tok::One) => {
                pi += 1;
                si += 1;
            }
            Some(Tok::Lit(v)) if *v == s[si] => {
                pi += 1;
                si += 1;
            }
            Some(Tok::Star) => {
                star = Some((pi, si));
                pi += 1;
            }
            _ => match star {
                Some((sp, ss)) => {
                    pi = sp + 1;
                    si = ss + 1;
                    star = Some((sp, ss + 1));
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|t| *t == Tok::Star)
}

/// Patrón con los literales ya plegados.
struct Compiled {
    rules: Vec<Rule>,
    all_exclusions: bool,
}

impl Compiled {
    fn matches_elements(&self, e: &[u32]) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        for r in &self.rules {
            if glob(&r.toks, e) {
                return r.include;
            }
        }
        self.all_exclusions
    }

    fn matches(&self, name: &[u16], case: &CaseTable) -> bool {
        let mut e = Vec::with_capacity(name.len());
        elements(name, case, &mut e);
        self.matches_elements(&e)
    }
}

/// Búsqueda (ver el módulo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    pub pattern: NamePattern,
    /// Carpeta donde se busca (no se incluye a sí misma).
    pub scope: NodeId,
    /// Todo el subárbol; si no, solo los hijos directos de `scope`.
    pub recursive: bool,
    /// Incluir ficheros.
    pub files: bool,
    /// Incluir directorios y carpetas sintéticas.
    pub directories: bool,
    /// Categorías, estados, borrados, tamaño y fecha (ver [`Filter::matches_self`]: los criterios
    /// de fichero excluyen los directorios).
    pub filter: Filter,
    pub case: CaseMode,
    /// Máximo de resultados (1 a [`MAX_RESULTS_LIMIT`]).
    pub max_results: usize,
    /// Continuar después de este nodo (el [`SearchResult::next`] de una búsqueda anterior).
    pub start_after: Option<NodeId>,
}

impl Default for SearchQuery {
    fn default() -> Self {
        SearchQuery {
            pattern: NamePattern::default(),
            scope: NodeId::ROOT,
            recursive: true,
            files: true,
            directories: true,
            filter: Filter::default(),
            case: CaseMode::Source,
            max_results: DEFAULT_MAX_RESULTS,
            start_after: None,
        }
    }
}

/// Resultado de una búsqueda.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    /// Nodos encontrados en el orden del recorrido.
    pub hits: Vec<NodeId>,
    /// Hay más resultados que `max_results`.
    pub truncated: bool,
    /// Con `truncated`, el último resultado: se continúa con `start_after = next`.
    pub next: Option<NodeId>,
    /// Nodos visitados.
    pub visited: u64,
    /// Origen de las reglas de mayúsculas usadas.
    pub case_source: String,
}

impl SearchQuery {
    /// Comprueba la coherencia de la búsqueda con el árbol.
    pub fn validate(&self, vfs: &Vfs) -> Result<()> {
        self.filter.validate()?;
        if !vfs.contains(self.scope) {
            return Err(VfsError::NoSuchNode(self.scope.0));
        }
        if self.max_results == 0 || self.max_results > MAX_RESULTS_LIMIT {
            return Err(VfsError::InvalidFilter(format!(
                "el máximo de resultados debe estar entre 1 y {MAX_RESULTS_LIMIT}"
            )));
        }
        if !self.files && !self.directories {
            return Err(VfsError::InvalidFilter(
                "la búsqueda debe incluir ficheros, directorios o ambos".into(),
            ));
        }
        if let Some(a) = self.start_after {
            if !vfs.contains(a) {
                return Err(VfsError::NoSuchNode(a.0));
            }
            let inside = a != self.scope
                && if self.recursive {
                    vfs.relative_path(self.scope, a).is_some()
                } else {
                    vfs.parent(a) == Some(self.scope)
                };
            if !inside {
                return Err(VfsError::InvalidFilter(format!(
                    "el nodo {} no está en el ámbito de la búsqueda",
                    a.0
                )));
            }
        }
        Ok(())
    }

    /// Tabla de mayúsculas que usará la búsqueda en `vfs`.
    pub fn case_table(&self, vfs: &Vfs) -> Arc<CaseTable> {
        match self.case {
            CaseMode::Source => vfs.case_table().cloned().unwrap_or_else(simple_table),
            CaseMode::Simple => simple_table(),
            CaseMode::Sensitive => Arc::new(CaseTable::sensitive()),
        }
    }
}

/// Busca en el árbol (ver el módulo). `Ok(None)` si se canceló. Progreso: nodos visitados sobre
/// el total del árbol.
pub fn search(vfs: &Vfs, q: &SearchQuery, obs: &dyn BuildObserver) -> Result<Option<SearchResult>> {
    q.validate(vfs)?;
    let case = q.case_table(vfs);
    let pat = q.pattern.compile(&case);
    let total = vfs.len() as u64;
    let paths = q.filter.names.uses_paths();
    let mut out = SearchResult {
        hits: Vec::new(),
        truncated: false,
        next: None,
        visited: 0,
        case_source: case.source().to_string(),
    };
    let mut started = q.start_after.is_none();
    let mut buf = Vec::new();
    // Pila de (contenedor, siguiente hijo).
    let mut stack: Vec<(NodeId, usize)> = vec![(q.scope, 0)];
    while let Some(top) = stack.last_mut() {
        let kids = vfs.children(top.0);
        let Some(&id) = kids.get(top.1) else {
            stack.pop();
            continue;
        };
        top.1 += 1;
        out.visited += 1;
        if out.visited.is_multiple_of(CHECK_EVERY) {
            if obs.cancelled() {
                return Ok(None);
            }
            obs.progress(out.visited.min(total), total);
        }
        let kind = vfs.kind(id).unwrap_or(NodeKind::File);
        if q.recursive && kind.is_container() && !vfs.children(id).is_empty() {
            stack.push((id, 0));
        }
        if !started {
            started = Some(id) == q.start_after;
            continue;
        }
        let kind_ok = if kind == NodeKind::File {
            q.files
        } else {
            q.directories
        };
        if !kind_ok {
            continue;
        }
        elements(vfs.name_units(id), &case, &mut buf);
        if !pat.matches_elements(&buf) {
            continue;
        }
        let rel = if paths {
            vfs.relative_path(q.scope, id).unwrap_or_default()
        } else {
            String::new()
        };
        if !q.filter.matches_self(vfs, id, &rel) {
            continue;
        }
        if out.hits.len() >= q.max_results {
            out.truncated = true;
            out.next = out.hits.last().copied();
            break;
        }
        out.hits.push(id);
    }
    if obs.cancelled() {
        return Ok(None);
    }
    obs.progress(total, total);
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::name::units;

    fn m(p: &str, name: &str, case: &CaseTable) -> bool {
        NamePattern::parse(p).unwrap().matches(&units(name), case)
    }

    #[test]
    fn wildcards_escapes_and_rules() {
        let c = CaseTable::simple();
        assert!(m("*.TXT", "nota.txt", &c));
        assert!(m("n?ta.*", "NOTA.bin", &c));
        assert!(!m("n?ta.*", "nta.bin", &c));
        assert!(m("", "lo que sea", &c));
        assert!(m("**a**", "xay", &c));
        assert!(m("a\\*b", "A*B", &c));
        assert!(!m("a\\*b", "axb", &c));
        assert!(m("x\\;y;z", "x;y", &c));
        assert!(m("\\!uno", "!uno", &c));
        assert!(m("!*.tmp", "a.bin", &c));
        assert!(!m("!*.tmp", "a.TMP", &c));
        assert!(!m("!tmp*;*.txt", "tmp.txt", &c));
        assert!(m("!tmp*;*.txt", "a.txt", &c));
        assert!(!m("*.txt", "a.bin", &c));
        // Un carácter fuera del plano básico es un solo `?`.
        assert!(m("?.png", "😀.png", &c));
        assert!(!m("??.png", "😀.png", &c));
        // Una unidad suelta es un carácter y no casa con su U+FFFD visible.
        let lossy = [0x78u16, 0xDC00];
        assert!(NamePattern::parse("x?").unwrap().matches(&lossy, &c));
        assert!(!NamePattern::parse("x\u{FFFD}").unwrap().matches(&lossy, &c));
        assert!(NamePattern::parse("!").is_err());
        assert!(NamePattern::parse("a\\").is_err());
        assert!(NamePattern::parse(&"a;".repeat(MAX_RULES + 1)).is_err());
        assert!(NamePattern::parse(&"a".repeat(MAX_RULE_CHARS + 1)).is_err());
    }

    #[test]
    fn case_tables() {
        let simple = CaseTable::simple();
        let exact = CaseTable::sensitive();
        assert!(m("ÁRBOL*", "árbol.txt", &simple));
        assert!(!m("ÁRBOL*", "árbol.txt", &exact));
        assert!(m("árbol*", "árbol.txt", &exact));
        // Tabla propia: solo ASCII (como un `$UpCase` antiguo): «á» no se pliega.
        let ascii = CaseTable::from_fn("prueba", |u| {
            if (0x61..=0x7A).contains(&u) {
                u - 0x20
            } else {
                u
            }
        });
        assert!(m("ARBOL", "arbol", &ascii));
        assert!(!m("ÁRBOL", "árbol", &ascii));
        assert_eq!(ascii.source(), "prueba");
        assert_eq!(CaseMode::from_code("exacta"), Some(CaseMode::Sensitive));
        assert_eq!(CaseMode::from_code("otra"), None);
        assert!(format!("{ascii:?}").len() < 200);
    }
}
