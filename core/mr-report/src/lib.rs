//! Informes de la recuperación (#27, M4; paridad RC-10 a RC-13). Diseño en
//! `docs/investigacion/dmde-fase2/INV-01-motor-de-recuperacion.md` §7.10, formatos y columnas en
//! `docs/formatos/informes.md`.
//!
//! El **diario** JSON Lines de la recuperación (`docs/formatos/diario-recuperacion.md`, escrito por
//! `mr-recover`) es la única fuente: todos los productos se derivan de él sin volver a leer el
//! origen. Por eso este crate solo depende de `mr-common` (no de NTFS ni del árbol virtual) y lee
//! el diario como entrada no confiable:
//!
//! - Lector estricto y en flujo ([`reader`]): cabecera primero, versión soportada, líneas con
//!   longitud máxima, campos y códigos de la versión, hashes coherentes con su ámbito y, al final,
//!   la línea `fin` con el número de líneas y el SHA-256 de lo anterior. Un diario truncado o
//!   retocado es un error ([`ReportError`]); uno sin `fin` (ejecución interrumpida) solo se acepta
//!   a petición ([`ReportOptions::allow_incomplete`]) y queda marcado como incompleto. Una
//!   recuperación cancelada o fallida da sus informes marcados como tales.
//! - Cada informe se genera en dos o tres pasadas sobre el diario (validación completa y resumen;
//!   después la lista): nunca sale nada de un diario que no se haya validado entero, y si el
//!   fichero cambia entre pasadas se detecta ([`ReportError::Changed`]).
//! - **Hashes con ámbito** (regla de #27): ningún hash calculado sobre relleno se presenta como el
//!   del contenido. Columnas y etiquetas separadas por ámbito (`contenido`,
//!   `escrito_con_relleno`) y `no_calculado` explícito.
//! - Memoria acotada: una línea cada vez; el índice por LBA y el mapa de dominio ordenan las
//!   extensiones con una ordenación externa ([`sort`]).
//! - Determinismo: el mismo diario da los mismos bytes en cada formato salvo la fecha de
//!   generación de TXT, HTML y el mapa de dominio, que se puede fijar
//!   ([`ReportOptions::generated_at`]).
//!
//! Formatos ([`ReportFormat`]): informe TXT, lista TXT de ancho fijo, lista CSV, informe HTML
//! autónomo, lista de sectores CSV (extensiones en disco de cada flujo), tramos no fiables CSV,
//! índice inverso por LBA CSV y mapa de dominio de ddrescue (clonado parcial). Consulta inversa
//! «qué fichero ocupa estos sectores» con [`lookup_lba`].

pub mod json;
pub mod model;
pub mod reader;
mod report;
pub mod sort;
pub mod synth;
pub mod text;

use std::io::Write;
use std::path::Path;

use thiserror::Error;

pub use model::{Entry, Header, Scope};
pub use reader::{Completion, Integrity, ReadOptions, Verdict};

/// Error de un informe.
#[derive(Debug, Error)]
pub enum ReportError {
    #[error("no se puede leer o escribir: {0}")]
    Io(#[source] std::io::Error),
    #[error("el diario está vacío")]
    Empty,
    #[error("la primera línea del diario no es la cabecera")]
    HeaderMissing,
    #[error("versión del diario no soportada: {0} (se lee la versión 1)")]
    Version(String),
    #[error("línea {line} del diario no válida: {reason}")]
    Malformed { line: u64, reason: String },
    #[error("la línea {line} del diario supera el máximo de {limit} bytes")]
    LineTooLong { line: u64, limit: usize },
    #[error("diario truncado: {0}")]
    Truncated(String),
    #[error(
        "el diario no está entero: la línea «fin» declara {declared} líneas y hay {actual} \
         (se quitaron o se añadieron líneas)"
    )]
    LineCount { declared: u64, actual: u64 },
    #[error("diario alterado: {0}")]
    Tampered(String),
    #[error("el diario cambió mientras se generaba el informe")]
    Changed,
    #[error("opciones del informe no válidas: {0}")]
    InvalidOptions(String),
}

impl ReportError {
    /// Código estable (API, CLI y ABI).
    pub fn code(&self) -> &'static str {
        match self {
            ReportError::Io(_) => "report_io",
            ReportError::Empty | ReportError::Truncated(_) => "report_journal_truncated",
            ReportError::HeaderMissing | ReportError::Malformed { .. } => {
                "report_journal_malformed"
            }
            ReportError::Version(_) => "report_journal_version",
            ReportError::LineTooLong { .. } => "report_journal_line_too_long",
            ReportError::LineCount { .. } | ReportError::Tampered(_) => "report_journal_tampered",
            ReportError::Changed => "report_journal_changed",
            ReportError::InvalidOptions(_) => "report_invalid_options",
        }
    }
}

/// Formato de salida (columnas y textos en `docs/formatos/informes.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReportFormat {
    /// Informe de texto (RC-10): cabecera, resumen, ficheros con hashes por ámbito, extensiones
    /// en disco y tramos no fiables.
    Txt,
    /// Lista de texto de ancho fijo (RC-11): una línea por flujo con estado, acción, tamaño,
    /// bytes no fiables, ámbito y SHA-256 del contenido (solo con ámbito `contenido`) y ruta.
    List,
    /// Lista CSV (RC-11, RFC 4180): una fila por flujo con columnas fijas.
    Csv,
    /// Informe HTML autónomo (RC-10, RC-12): lista de ficheros con el resumen.
    Html,
    /// Lista de sectores CSV (RC-13): extensiones en disco de cada flujo, en el orden del diario,
    /// con los bytes no fiables de cada una.
    Sectors,
    /// Tramos no fiables CSV: errores de lectura y bytes sospechosos por fichero con su LBA.
    Ranges,
    /// Índice inverso CSV (RC-13, «qué fichero ocupa cada sector»): las extensiones ordenadas
    /// por LBA del origen.
    LbaIndex,
    /// Mapa de dominio de ddrescue con los sectores de las extensiones (clonado parcial).
    Mapfile,
}

impl ReportFormat {
    pub const ALL: [ReportFormat; 8] = [
        ReportFormat::Txt,
        ReportFormat::List,
        ReportFormat::Csv,
        ReportFormat::Html,
        ReportFormat::Sectors,
        ReportFormat::Ranges,
        ReportFormat::LbaIndex,
        ReportFormat::Mapfile,
    ];

    /// Código de la CLI.
    pub fn code(self) -> &'static str {
        match self {
            ReportFormat::Txt => "txt",
            ReportFormat::List => "list",
            ReportFormat::Csv => "csv",
            ReportFormat::Html => "html",
            ReportFormat::Sectors => "sectors",
            ReportFormat::Ranges => "ranges",
            ReportFormat::LbaIndex => "lba-index",
            ReportFormat::Mapfile => "mapfile",
        }
    }

    pub fn from_code(s: &str) -> Option<ReportFormat> {
        ReportFormat::ALL.into_iter().find(|f| f.code() == s)
    }

    /// Sufijo del nombre por defecto (tras el nombre del diario sin `.jsonl`).
    pub fn suffix(self) -> &'static str {
        match self {
            ReportFormat::Txt => "-informe.txt",
            ReportFormat::List => "-lista.txt",
            ReportFormat::Csv => "-lista.csv",
            ReportFormat::Html => "-informe.html",
            ReportFormat::Sectors => "-sectores.csv",
            ReportFormat::Ranges => "-tramos.csv",
            ReportFormat::LbaIndex => "-indice-lba.csv",
            ReportFormat::Mapfile => "-dominio.map",
        }
    }
}

/// Nombre por defecto del informe `format` de un diario: el nombre del diario sin `.jsonl` más el
/// sufijo del formato (`recuperacion-...-informe.html`).
pub fn default_name(journal: &Path, format: ReportFormat) -> String {
    let name = journal
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "recuperacion".into());
    let stem = name
        .strip_suffix(".jsonl")
        .or_else(|| name.strip_suffix(".JSONL"))
        .unwrap_or(&name);
    format!("{stem}{}", format.suffix())
}

/// Opciones de los informes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportOptions {
    /// Marca BOM UTF-8 al principio de TXT y CSV (por defecto sí, para que Excel y el Bloc de
    /// notas los abran como UTF-8; adenda de #27 de ADR-029).
    pub bom: bool,
    /// Protección contra fórmulas en las columnas de texto del CSV (por defecto sí): un texto que
    /// empieza por `=`, `+`, `-`, `@`, tabulador o retorno lleva delante un apóstrofo.
    pub formula_guard: bool,
    /// Aceptar un diario sin línea `fin` (marcado como incompleto en cada informe).
    pub allow_incomplete: bool,
    /// Fecha de generación que se escribe en TXT, HTML y el mapa de dominio (`None` = ahora, en
    /// UTC). Fijarla da informes idénticos byte a byte.
    pub generated_at: Option<String>,
    /// Longitud máxima de una línea del diario.
    pub max_line: usize,
    /// Registros que la ordenación por LBA tiene en memoria antes de volcar a disco (44 bytes cada
    /// uno; por defecto 262 144, unos 11 MiB).
    pub sort_memory_records: usize,
}

impl Default for ReportOptions {
    fn default() -> Self {
        ReportOptions {
            bom: true,
            formula_guard: true,
            allow_incomplete: false,
            generated_at: None,
            max_line: reader::DEFAULT_MAX_LINE,
            sort_memory_records: 262_144,
        }
    }
}

impl ReportOptions {
    fn read(&self) -> ReadOptions {
        ReadOptions {
            max_line: self.max_line,
            allow_incomplete: self.allow_incomplete,
        }
    }

    fn validate(&self) -> Result<(), ReportError> {
        if self.max_line < 1024 {
            return Err(ReportError::InvalidOptions(
                "la longitud máxima de línea debe ser de al menos 1024 bytes".into(),
            ));
        }
        if let Some(g) = &self.generated_at {
            if g.is_empty() || g.len() > 64 || g.chars().any(text::is_hidden) {
                return Err(ReportError::InvalidOptions(
                    "fecha de generación no válida".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Recuentos del diario (calculados de las líneas, sin fiarse de los totales de `fin`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub files: u64,
    pub dirs: u64,
    /// Ficheros por estado final (orden de [`model::DATA_STATES`]).
    pub files_by_state: [u64; 7],
    /// Ficheros escritos (`escrito`, `escrito_sustituyendo`) por estado final.
    pub written_by_state: [u64; 7],
    /// Ficheros por acción (orden de [`model::FILE_ACTIONS`]).
    pub files_by_action: [u64; 9],
    /// Directorios por acción (orden de [`model::DIR_ACTIONS`]).
    pub dirs_by_action: [u64; 7],
    pub streams: u64,
    /// Flujos por ámbito de hash: contenido, escrito con relleno, no calculado.
    pub scopes: [u64; 3],
    pub bytes_written: u64,
    pub untrusted_bytes: u64,
    pub filled_bytes: u64,
    pub untrusted_ranges: u64,
    pub ranges_without_lba: u64,
    /// Flujos con la lista de tramos truncada (más de 10 000).
    pub truncated_lists: u64,
    /// Extensiones en disco listadas y sus sectores.
    pub extents: u64,
    pub extent_sectors: u64,
    /// Flujos con la lista de extensiones truncada (más de 10 000).
    pub truncated_extents: u64,
    /// Flujos sin el campo `extensiones` (diario anterior a #27).
    pub streams_without_extents: u64,
    /// Ficheros `integro_no_verificable` (hash de contenido, procedencia sin verificar).
    pub unverifiable: u64,
    /// Entradas con error (propio o de alguno de sus flujos).
    pub errors: u64,
    pub long_paths: u64,
    pub conflicts: u64,
    pub renamed: u64,
    pub names_changed: u64,
}

fn index_of(list: &[&str], s: &str) -> usize {
    list.iter().position(|x| *x == s).expect("código validado")
}

impl Summary {
    fn add(&mut self, e: &Entry) {
        use model::Kind;
        match e.kind {
            Kind::File => {
                self.files += 1;
                let st = index_of(&model::DATA_STATES, e.state.as_deref().unwrap_or("integro"));
                self.files_by_state[st] += 1;
                self.unverifiable += u64::from(st == 1);
                self.files_by_action[index_of(&model::FILE_ACTIONS, &e.action)] += 1;
                if matches!(e.action.as_str(), "escrito" | "escrito_sustituyendo") {
                    self.written_by_state[st] += 1;
                }
            }
            Kind::Dir => {
                self.dirs += 1;
                self.dirs_by_action[index_of(&model::DIR_ACTIONS, &e.action)] += 1;
            }
        }
        let mut err = e.error.is_some();
        for s in &e.streams {
            self.streams += 1;
            self.scopes[match s.hashes.scope {
                Scope::Content => 0,
                Scope::WrittenWithFill => 1,
                Scope::NotComputed => 2,
            }] += 1;
            self.bytes_written = self.bytes_written.saturating_add(s.written);
            self.untrusted_bytes = self.untrusted_bytes.saturating_add(s.untrusted);
            self.filled_bytes = self.filled_bytes.saturating_add(s.filled);
            self.untrusted_ranges += s.ranges.len() as u64;
            self.ranges_without_lba += s.ranges.iter().filter(|r| r.lba.is_none()).count() as u64;
            self.truncated_lists += u64::from(s.truncated);
            match &s.extents {
                Some(xs) => {
                    self.extents += xs.len() as u64;
                    self.extent_sectors = xs
                        .iter()
                        .fold(self.extent_sectors, |a, x| a.saturating_add(x.sectors));
                    self.truncated_extents += u64::from(s.extents_truncated);
                }
                None => self.streams_without_extents += 1,
            }
            err |= s.error.is_some();
        }
        self.errors += u64::from(err);
        self.long_paths += u64::from(e.long_path);
        if let Some(c) = &e.conflict {
            self.conflicts += 1;
            self.renamed += u64::from(c.decision == "renombrado");
        }
        self.names_changed += u64::from(e.name_changed || e.name_truncated);
    }
}

/// Resultado de la generación de un informe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportInfo {
    pub format: ReportFormat,
    pub verdict: Verdict,
    pub summary: Summary,
    /// Filas de datos escritas (entradas, flujos o tramos según el formato; en el mapa de
    /// dominio, bloques).
    pub rows: u64,
}

/// Una pasada completa por el diario: `f` recibe cada entrada con la posición de su línea.
/// Con `expect`, el fichero debe ser byte a byte el de la pasada anterior.
fn pass(
    journal: &Path,
    ropts: ReadOptions,
    expect: Option<&Verdict>,
    mut f: impl FnMut(&Header, Entry, reader::LinePos) -> Result<(), ReportError>,
) -> Result<(Header, Verdict), ReportError> {
    let mut r = reader::JournalReader::open(journal, ropts)?;
    let header = r.header().clone();
    while let Some((e, pos)) = r.next_entry()? {
        f(&header, e, pos)?;
    }
    let v = r.finish()?;
    if let Some(x) = expect {
        if x.journal_sha256 != v.journal_sha256 || x.lines != v.lines {
            return Err(ReportError::Changed);
        }
    }
    Ok((header, v))
}

/// Valida el diario entero y calcula el resumen (primera pasada de cada informe).
pub fn verify(
    journal: &Path,
    opts: &ReportOptions,
) -> Result<(Header, Verdict, Summary), ReportError> {
    opts.validate()?;
    let mut s = Summary::default();
    let (h, v) = pass(journal, opts.read(), None, |_, e, _| {
        s.add(&e);
        Ok(())
    })?;
    Ok((h, v, s))
}

/// Genera el informe `format` del diario `journal` en `out`. `spill_dir`: carpeta para las tandas
/// temporales de la ordenación por LBA (la de la salida; solo se usa si el índice no cabe en
/// memoria). Nada se escribe en `out` hasta haber validado el diario entero.
pub fn generate(
    journal: &Path,
    format: ReportFormat,
    out: &mut dyn Write,
    opts: &ReportOptions,
    spill_dir: &Path,
) -> Result<ReportInfo, ReportError> {
    let (header, verdict, summary) = verify(journal, opts)?;
    let generated = opts.generated_at.clone().unwrap_or_else(|| {
        text::iso_utc(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        )
    });
    let ctx = report::Ctx {
        journal,
        journal_name: journal
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        header: &header,
        verdict: &verdict,
        summary: &summary,
        generated,
        opts,
        spill_dir,
    };
    let rows = report::write(&ctx, format, out)?;
    Ok(ReportInfo {
        format,
        verdict,
        summary,
        rows,
    })
}

/// Fichero que ocupa un sector consultado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LbaHit {
    /// Línea del diario.
    pub line: u64,
    pub virtual_path: String,
    pub dest: Option<String>,
    /// Flujo (`""` = principal).
    pub stream: String,
    /// Extensión en disco que contiene los sectores: desplazamiento y longitud en el flujo, LBA
    /// del volumen y del origen y número de sectores.
    pub offset: u64,
    pub length: u64,
    pub lba_volume: u64,
    pub lba_source: u64,
    pub sectors: u64,
    /// Estado del tramo no fiable que ocupa alguno de los sectores consultados (`None`: ninguno
    /// de los tramos listados, los bytes de esos sectores son fiables).
    pub untrusted_state: Option<String>,
    /// Ese tramo se escribió con el patrón de relleno.
    pub filled: bool,
    /// La lista de extensiones o de tramos de ese flujo estaba truncada en el diario.
    pub list_truncated: bool,
}

/// Resultado de [`lookup_lba`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LbaLookup {
    pub hits: Vec<LbaHit>,
    pub verdict: Verdict,
    /// Algún flujo del diario tiene la lista de extensiones truncada o no tiene extensiones
    /// (diario anterior a #27): un sector puede pertenecer a un fichero que no aparece.
    pub incomplete_lists: bool,
}

/// Consulta inversa (RC-13, «ficheros en estos sectores»): extensiones en disco del diario que se
/// solapan con los sectores `[first, first + count)` del origen, en el orden del diario, con el
/// tramo no fiable que ocupe esos sectores. Valida el diario entero (una sola pasada: el
/// resultado solo se devuelve si es válido). Más de `max_hits` coincidencias es un error de
/// opciones (acote el rango).
pub fn lookup_lba(
    journal: &Path,
    first: u64,
    count: u64,
    max_hits: usize,
    opts: &ReportOptions,
) -> Result<LbaLookup, ReportError> {
    opts.validate()?;
    if count == 0 {
        return Err(ReportError::InvalidOptions(
            "el número de sectores debe ser al menos 1".into(),
        ));
    }
    let end = first.saturating_add(count);
    let overlaps = |a: u64, n: u64| a < end && first < a.saturating_add(n);
    let mut hits = Vec::new();
    let mut incomplete = false;
    let (_, verdict) = pass(journal, opts.read(), None, |_, e, _| {
        for s in &e.streams {
            let Some(xs) = &s.extents else {
                incomplete = true;
                continue;
            };
            incomplete |= s.extents_truncated;
            for x in xs.iter().filter(|x| overlaps(x.lba_source, x.sectors)) {
                if hits.len() >= max_hits {
                    return Err(ReportError::InvalidOptions(format!(
                        "más de {max_hits} extensiones en ese rango: acótelo"
                    )));
                }
                let bad = s.ranges.iter().find(|r| match (r.lba_source, r.sectors) {
                    (Some(a), Some(n)) => overlaps(a, n),
                    _ => false,
                });
                hits.push(LbaHit {
                    line: e.line,
                    virtual_path: e.virtual_path.clone(),
                    dest: s.dest.clone().or_else(|| e.dest.clone()),
                    stream: s.name.clone(),
                    offset: x.offset,
                    length: x.length,
                    lba_volume: x.lba,
                    lba_source: x.lba_source,
                    sectors: x.sectors,
                    untrusted_state: bad.map(|r| r.state.clone()),
                    filled: bad.is_some_and(|r| r.filled),
                    list_truncated: s.extents_truncated || s.truncated,
                });
            }
        }
        Ok(())
    })?;
    Ok(LbaLookup {
        hits,
        verdict,
        incomplete_lists: incomplete,
    })
}
