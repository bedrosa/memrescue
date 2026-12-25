//! Generadores de cada formato (columnas y textos documentados en `docs/formatos/informes.md`).
//! Todos escriben en flujo: el resumen sale de la primera pasada ([`crate::verify`]) y las listas
//! de pasadas posteriores sobre el mismo diario, comprobando que no cambió.

use std::io::Write;
use std::path::Path;

use crate::model::{
    Entry, Extent, Header, Kind, Range, Scope, Stream, DATA_STATES, DIR_ACTIONS, FILE_ACTIONS,
    HASH_LABELS, RANGE_STATES,
};
use crate::reader::{self, Completion, Integrity, Verdict};
use crate::sort::{Rec, Sorter};
use crate::text::{csv_text, html, visible};
use crate::{pass, ReportError, ReportFormat, ReportOptions, Summary};

/// Datos comunes de un informe.
pub(crate) struct Ctx<'a> {
    pub journal: &'a Path,
    pub journal_name: String,
    pub header: &'a Header,
    pub verdict: &'a Verdict,
    pub summary: &'a Summary,
    pub generated: String,
    pub opts: &'a ReportOptions,
    pub spill_dir: &'a Path,
}

type Res<T> = Result<T, ReportError>;

fn io(e: std::io::Error) -> ReportError {
    ReportError::Io(e)
}

/// Escritor con el fin de línea del formato.
struct Out<'w> {
    w: &'w mut dyn Write,
    eol: &'static str,
}

impl Out<'_> {
    fn line(&mut self, s: &str) -> Res<()> {
        self.w.write_all(s.as_bytes()).map_err(io)?;
        self.w.write_all(self.eol.as_bytes()).map_err(io)
    }

    fn raw(&mut self, s: &str) -> Res<()> {
        self.w.write_all(s.as_bytes()).map_err(io)
    }
}

pub(crate) fn write(c: &Ctx<'_>, format: ReportFormat, w: &mut dyn Write) -> Res<u64> {
    let rows = match format {
        ReportFormat::Txt => txt(c, w)?,
        ReportFormat::List => list(c, w)?,
        ReportFormat::Csv => csv(c, w)?,
        ReportFormat::Html => html_report(c, w)?,
        ReportFormat::Sectors => sectors(c, w)?,
        ReportFormat::Ranges => ranges(c, w)?,
        ReportFormat::LbaIndex => lba_index(c, w)?,
        ReportFormat::Mapfile => mapfile(c, w)?,
    };
    w.flush().map_err(io)?;
    Ok(rows)
}

/// Otra pasada por el diario que debe ser idéntico al de la primera.
fn again(c: &Ctx<'_>, f: impl FnMut(&Header, Entry, reader::LinePos) -> Res<()>) -> Res<()> {
    pass(c.journal, c.opts.read(), Some(c.verdict), f).map(|_| ())
}

// ------------------------------------------------------------------ textos comunes

/// El patrón de relleno (8 dígitos hexadecimales) como texto ASCII si es imprimible.
fn fill_ascii(hex: &str) -> Option<String> {
    if hex.len() != 8 {
        return None;
    }
    let mut s = String::new();
    for i in 0..4 {
        let b = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
        if !(0x21..0x7F).contains(&b) {
            return None;
        }
        s.push(b as char);
    }
    Some(s)
}

fn yes(b: bool) -> &'static str {
    if b {
        "sí"
    } else {
        "no"
    }
}

fn stream_label(s: &Stream) -> String {
    if s.name.is_empty() {
        "principal".into()
    } else {
        format!("«{}»", s.name)
    }
}

fn completion_text(c: &Ctx<'_>) -> String {
    let v = c.verdict;
    match v.completion {
        Completion::Complete => "COMPLETA".into(),
        Completion::Cancelled => {
            "CANCELADA: el informe recoge solo lo procesado hasta la cancelación".into()
        }
        Completion::Failed => format!(
            "FALLIDA ({}): el informe recoge lo procesado hasta que se detuvo",
            v.end
                .as_ref()
                .and_then(|e| e.reason.clone())
                .unwrap_or_else(|| "sin motivo".into())
        ),
        Completion::Incomplete => {
            format!(
            "INCOMPLETA: el diario no tiene la línea «fin» (la ejecución se interrumpió{}); el \
             informe recoge las líneas completas y no hay totales del motor",
            if v.discarded_bytes > 0 {
                format!("; se descartaron {} bytes de una línea cortada", v.discarded_bytes)
            } else {
                String::new()
            }
        )
        }
    }
}

fn integrity_text(v: &Verdict) -> String {
    match v.integrity {
        Integrity::Verified => format!(
            "verificada ({} líneas y SHA-256 de las líneas anteriores a «fin»)",
            v.lines
        ),
        Integrity::LinesOnly => format!(
            "solo el número de líneas ({}): diario sin «resumen_sha256» (anterior a esta \
             versión), una línea editada no se detectaría",
            v.lines
        ),
        Integrity::Unverified => "SIN VERIFICAR (no hay línea «fin»)".into(),
    }
}

const HASH_NOTE: &str = "Ámbito de los hashes: «contenido» = hash del contenido del fichero \
     (ningún tramo no fiable). «escrito_con_relleno» = hash de lo ESCRITO, que tiene tramos no \
     fiables (con el patrón de relleno o, si se pidió, con los bytes actuales del disco): \
     identifica el fichero recuperado y NO es el hash del fichero original. «no_calculado» = sin \
     hash (omitido, cancelado o con error).";

fn header_rows(c: &Ctx<'_>) -> Vec<(&'static str, String)> {
    let h = c.header;
    let v = c.verdict;
    let mut rows = vec![
        ("Recuperación", completion_text(c)),
        (
            "Diario",
            format!("{} (SHA-256 {})", c.journal_name, v.journal_sha256),
        ),
        ("Integridad del diario", integrity_text(v)),
        ("Motor", h.engine.clone()),
        ("Ejecución", h.id.clone()),
        ("Inicio", h.started.clone()),
        (
            "Fin",
            v.end
                .as_ref()
                .map_or_else(|| "(sin línea «fin»)".into(), |e| e.finished.clone()),
        ),
        ("Origen", h.source_path.clone()),
        ("Descripción del origen", h.source_description.clone()),
        (
            "Tamaño del origen",
            if h.sector_size == 0 {
                format!("{} bytes (tamaño de sector desconocido)", h.source_size)
            } else {
                format!(
                    "{} bytes en sectores de {} bytes",
                    h.source_size, h.sector_size
                )
            },
        ),
        (
            "Volumen",
            format!(
                "{}, clústeres de {} bytes, empieza en la LBA {} del origen",
                h.filesystem.to_uppercase(),
                h.cluster_size,
                h.volume_lba.unwrap_or(0)
            ),
        ),
        ("Destino", h.dest_root.clone()),
        (
            "Capacidades del destino",
            format!(
                "flujos con nombre: {}; distingue mayúsculas: {}; tamaño máximo de fichero: {}",
                yes(h.named_streams),
                yes(h.case_sensitive),
                h.max_file_size
                    .map_or_else(|| "sin límite conocido".into(), |m| format!("{m} bytes"))
            ),
        ),
        ("Conflictos de nombre", h.conflicts.clone()),
        ("Estados que se escriben", h.write_states.join(", ")),
        (
            "Relleno de los tramos no fiables",
            format!(
                "{}{} (bytes posiblemente sobrescritos: {})",
                h.fill,
                fill_ascii(&h.fill).map_or_else(String::new, |a| format!(" («{a}»)")),
                if h.include_reallocated {
                    "bytes actuales del disco"
                } else {
                    "relleno"
                }
            ),
        ),
        (
            "Opciones",
            format!(
                "flujos alternativos: {}; fechas: {}; atributos: {}; marcar incompletos: {}; \
                 división: {}; límite de renombrados: {}",
                yes(h.alternate_streams),
                yes(h.times),
                yes(h.attributes),
                yes(h.mark_incomplete),
                h.split,
                h.rename_limit
            ),
        ),
        (
            "Selección",
            h.selection
                .iter()
                .map(|(_, p)| p.as_str())
                .collect::<Vec<_>>()
                .join("; "),
        ),
        (
            "Filtro",
            format!(
                "categorías: {}; estados: {}; solo borrados: {}; reglas: {}",
                if h.filter_categories.is_empty() {
                    "todas".into()
                } else {
                    h.filter_categories.join(", ")
                },
                if h.filter_states.is_empty() {
                    "todos".into()
                } else {
                    h.filter_states.join(", ")
                },
                yes(h.filter_deleted_only),
                if h.filter_rules.is_empty() {
                    "(ninguna)"
                } else {
                    &h.filter_rules
                }
            ),
        ),
        (
            "Plan",
            format!(
                "{} ficheros, {} directorios, {} bytes",
                h.plan_files, h.plan_dirs, h.plan_bytes
            ),
        ),
    ];
    rows.push(("Generado", c.generated.clone()));
    rows
}

/// Resumen en secciones `(título, filas)`.
fn summary_sections(c: &Ctx<'_>) -> Vec<(&'static str, Vec<(String, String)>)> {
    let s = c.summary;
    let n = |x: u64| x.to_string();
    let mut out = vec![
        (
            "Ficheros por estado final",
            DATA_STATES
                .iter()
                .enumerate()
                .map(|(i, k)| {
                    (
                        (*k).to_string(),
                        format!(
                            "{} ({} escritos)",
                            s.files_by_state[i], s.written_by_state[i]
                        ),
                    )
                })
                .chain(std::iter::once(("total".to_string(), n(s.files))))
                .collect(),
        ),
        (
            "Ficheros por acción",
            FILE_ACTIONS
                .iter()
                .enumerate()
                .map(|(i, k)| ((*k).to_string(), n(s.files_by_action[i])))
                .collect(),
        ),
        (
            "Directorios por acción",
            DIR_ACTIONS
                .iter()
                .enumerate()
                .map(|(i, k)| ((*k).to_string(), n(s.dirs_by_action[i])))
                .chain(std::iter::once(("total".to_string(), n(s.dirs))))
                .collect(),
        ),
        (
            "Flujos por ámbito de hash",
            vec![
                ("contenido".into(), n(s.scopes[0])),
                ("escrito_con_relleno".into(), n(s.scopes[1])),
                ("no_calculado".into(), n(s.scopes[2])),
                ("total".into(), n(s.streams)),
            ],
        ),
        (
            "Bytes, tramos y extensiones",
            vec![
                ("bytes escritos".into(), n(s.bytes_written)),
                ("bytes no fiables".into(), n(s.untrusted_bytes)),
                ("bytes con el patrón de relleno".into(), n(s.filled_bytes)),
                ("tramos no fiables listados".into(), n(s.untrusted_ranges)),
                (
                    "tramos sin LBA (no están en disco)".into(),
                    n(s.ranges_without_lba),
                ),
                (
                    "flujos con la lista de tramos truncada".into(),
                    n(s.truncated_lists),
                ),
                ("extensiones en disco".into(), n(s.extents)),
                ("sectores en disco".into(), n(s.extent_sectors)),
                (
                    "flujos con la lista de extensiones truncada".into(),
                    n(s.truncated_extents),
                ),
                (
                    "flujos sin extensiones en el diario".into(),
                    n(s.streams_without_extents),
                ),
            ],
        ),
        (
            "Incidencias",
            vec![
                ("entradas con error".into(), n(s.errors)),
                ("conflictos de nombre".into(), n(s.conflicts)),
                ("renombrados por conflicto".into(), n(s.renamed)),
                ("nombres cambiados o recortados".into(), n(s.names_changed)),
                ("rutas de más de 259 caracteres".into(), n(s.long_paths)),
            ],
        ),
    ];
    if let Some(e) = &c.verdict.end {
        let mut t: Vec<(String, String)> =
            e.totals.iter().map(|(k, v)| (k.clone(), n(*v))).collect();
        t.extend(
            e.written_by_state
                .iter()
                .map(|(k, v)| (format!("escritos_por_estado.{k}"), n(*v))),
        );
        out.push(("Totales del motor (línea «fin»)", t));
    }
    out
}

fn notes(c: &Ctx<'_>) -> Vec<String> {
    let s = c.summary;
    let mut v = vec![HASH_NOTE.to_string()];
    if s.long_paths > 0 {
        v.push(format!(
            "{} rutas de destino superan 259 caracteres: algunos programas (el explorador de \
             Windows entre ellos) pueden no abrirlas.",
            s.long_paths
        ));
    }
    if s.unverifiable > 0 {
        v.push(format!(
            "{} ficheros son «integro_no_verificable» (borrados sin tramos no fiables cuya \
             procedencia no se puede comprobar): su hash de «contenido» es el de los bytes leídos, \
             que pueden no ser los del fichero original si sus clústeres se reutilizaron.",
            s.unverifiable
        ));
    }
    if s.streams_without_extents > 0 {
        v.push(format!(
            "{} flujos no tienen extensiones en el diario (diario anterior a esta versión): la \
             lista de sectores, el índice por LBA y el mapa de dominio no los incluyen.",
            s.streams_without_extents
        ));
    }
    if s.truncated_extents > 0 {
        v.push(format!(
            "{} flujos tienen más extensiones de las listadas en el diario (máximo 10 000 por \
             flujo): la lista de sectores, el índice por LBA y el mapa de dominio no están \
             completos para ellos.",
            s.truncated_extents
        ));
    }
    if s.truncated_lists > 0 {
        v.push(format!(
            "{} flujos tienen más tramos no fiables de los listados en el diario (máximo 10 000 \
             por flujo): los recuentos de bytes son exactos, pero la lista de sectores y el \
             índice por LBA no están completos para ellos.",
            s.truncated_lists
        ));
    }
    v
}

fn hash_values(s: &Stream) -> Vec<(String, String)> {
    match &s.hashes.values {
        None => Vec::new(),
        Some(v) => HASH_LABELS
            .iter()
            .zip(v.iter())
            .map(|(l, x)| ((*l).to_string(), x.clone()))
            .collect(),
    }
}

fn error_text(e: &crate::model::ErrorInfo) -> String {
    format!("{} / {}: {}", e.class, e.code, e.message)
}

fn conflict_text(e: &Entry) -> Option<String> {
    e.conflict.as_ref().map(|c| {
        format!(
            "{} ({}; política {}; nombre pedido {}; {} intentos)",
            c.decision, c.reason, c.policy, c.requested, c.attempts
        )
    })
}

fn by_state_text(s: &Stream) -> String {
    let v: Vec<String> = RANGE_STATES
        .iter()
        .zip(s.by_state.iter())
        .filter(|(_, n)| **n > 0)
        .map(|(k, n)| format!("{k} {n}"))
        .collect();
    if v.is_empty() {
        "(ninguno)".into()
    } else {
        v.join(", ")
    }
}

fn extents_text(s: &Stream) -> String {
    match &s.extents {
        None => "sin datos en el diario".into(),
        Some(v) if v.is_empty() => "ninguna (residente, disperso, comprimido o no leído)".into(),
        Some(v) => {
            let first = v.iter().map(|x| x.lba_source).min().unwrap_or(0);
            let last = v
                .iter()
                .map(|x| x.lba_source + x.sectors - 1)
                .max()
                .unwrap_or(first);
            format!(
                "{} ({} sectores; LBA del origen entre {first} y {last}){}",
                v.len(),
                v.iter().fold(0u64, |a, x| a.saturating_add(x.sectors)),
                if s.extents_truncated {
                    "; LISTA TRUNCADA"
                } else {
                    ""
                }
            )
        }
    }
}

fn kind_text(e: &Entry) -> &'static str {
    match e.kind {
        Kind::File => "fichero",
        Kind::Dir => "directorio",
    }
}

fn range_lba_text(r: &Range) -> String {
    match (r.lba, r.lba_source, r.sectors) {
        (Some(l), Some(s), Some(n)) => format!(
            "LBA del volumen {l}, LBA del origen {s} a {} ({n} sectores)",
            s + n - 1
        ),
        _ => "sin LBA (el tramo no está en disco)".into(),
    }
}

// ------------------------------------------------------------------ TXT

fn txt(c: &Ctx<'_>, w: &mut dyn Write) -> Res<u64> {
    let mut o = Out { w, eol: "\r\n" };
    if c.opts.bom {
        o.raw("\u{FEFF}")?;
    }
    o.line("MemRescue: informe de la recuperación")?;
    o.line(&"=".repeat(37))?;
    for (k, v) in header_rows(c) {
        o.line(&format!("{k}: {}", visible(&v)))?;
    }
    o.line("")?;
    o.line("RESUMEN")?;
    o.line("-------")?;
    for (title, rows) in summary_sections(c) {
        o.line(&format!("{title}:"))?;
        for (k, v) in rows {
            o.line(&format!("  {k}: {v}"))?;
        }
    }
    o.line("")?;
    o.line("NOTAS")?;
    o.line("-----")?;
    for n in notes(c) {
        o.line(&format!("* {n}"))?;
    }
    o.line("")?;
    o.line("FICHEROS Y DIRECTORIOS (orden de la recuperación)")?;
    o.line("--------------------------------------------------")?;
    let mut rows = 0u64;
    again(c, |_, e, _| {
        rows += 1;
        o.line(&format!(
            "[línea {}] {} {}",
            e.line,
            kind_text(&e).to_uppercase(),
            visible(&e.virtual_path)
        ))?;
        if e.name_changed || e.name_truncated || e.name_utf16.is_some() {
            o.line(&format!(
                "  Nombre original: {}{}",
                visible(&e.name),
                e.name_utf16
                    .as_ref()
                    .map_or_else(String::new, |u| format!(" (UTF-16 {u})"))
            ))?;
        }
        o.line(&format!(
            "  Destino: {}",
            e.dest
                .as_deref()
                .map_or_else(|| "(no escrito)".into(), |d| visible(d).into_owned())
        ))?;
        let mut st = format!("  Categoría: {}", e.category);
        if let (Some(s), Some(i)) = (&e.state, &e.initial_state) {
            st.push_str(&format!("; estado: {s} (inicial: {i})"));
        }
        st.push_str(&format!("; acción: {}; tamaño: {} bytes", e.action, e.size));
        if let Some(r) = e.record {
            st.push_str(&format!(
                "; registro MFT {r}, secuencia {}",
                e.sequence.unwrap_or(0)
            ));
        }
        o.line(&st)?;
        if let Some(t) = conflict_text(&e) {
            o.line(&format!("  Conflicto: {}", visible(&t)))?;
        }
        if let Some(m) = &e.mark {
            o.line(&format!("  Marca de incompleto: {}", visible(m)))?;
        }
        if e.long_path {
            o.line("  Ruta de destino de más de 259 caracteres")?;
        }
        if let Some(er) = &e.error {
            o.line(&format!("  ERROR: {}", visible(&error_text(er))))?;
        }
        for s in &e.streams {
            o.line(&format!(
                "  Flujo {}: {} bytes; escritos {}; no fiables {}; con relleno {}{}",
                visible(&stream_label(s)),
                s.size,
                s.written,
                s.untrusted,
                s.filled,
                s.dest
                    .as_deref()
                    .map_or_else(String::new, |d| format!("; destino {}", visible(d)))
            ))?;
            o.line(&format!("    Bytes por estado: {}", by_state_text(s)))?;
            o.line(&format!("    Extensiones en disco: {}", extents_text(s)))?;
            match s.hashes.scope {
                Scope::Content => {
                    o.line("    Hashes del CONTENIDO (ámbito contenido):")?;
                }
                Scope::WrittenWithFill => {
                    o.line(
                        "    Hashes de lo ESCRITO CON RELLENO (ámbito escrito_con_relleno; NO \
                         son los del fichero original):",
                    )?;
                }
                Scope::NotComputed => {
                    o.line("    Hashes: no_calculado")?;
                }
            }
            for (k, v) in hash_values(s) {
                o.line(&format!("      {k:<8} {v}"))?;
            }
            for p in &s.parts {
                o.line(&format!(
                    "    Parte {}: desplazamiento {}, {} bytes, ámbito {}",
                    visible(&p.dest),
                    p.offset,
                    p.length,
                    p.hashes.scope.code()
                ))?;
                if let Some(v) = &p.hashes.values {
                    for (k, x) in HASH_LABELS.iter().zip(v.iter()) {
                        o.line(&format!("      {k:<8} {x}"))?;
                    }
                }
            }
            if !s.ranges.is_empty() {
                o.line(&format!(
                    "    Tramos no fiables: {}{} (detalle abajo)",
                    s.ranges.len(),
                    if s.truncated { " (lista truncada)" } else { "" }
                ))?;
            }
            if let Some(er) = &s.error {
                o.line(&format!(
                    "    ERROR del flujo: {}",
                    visible(&error_text(er))
                ))?;
            }
        }
        Ok(())
    })?;
    o.line("")?;
    o.line("TRAMOS NO FIABLES")?;
    o.line("-----------------")?;
    let mut any = false;
    again(c, |_, e, _| {
        for s in &e.streams {
            if s.ranges.is_empty() {
                continue;
            }
            any = true;
            o.line(&format!(
                "[línea {}] {} (flujo {}){}",
                e.line,
                visible(&e.virtual_path),
                visible(&stream_label(s)),
                if s.truncated {
                    ": LISTA TRUNCADA, hay más tramos"
                } else {
                    ""
                }
            ))?;
            for r in &s.ranges {
                o.line(&format!(
                    "  desplazamiento {}, {} bytes, {}, relleno: {}; {}",
                    r.offset,
                    r.length,
                    r.state,
                    yes(r.filled),
                    range_lba_text(r)
                ))?;
            }
        }
        Ok(())
    })?;
    if !any {
        o.line("(ninguno)")?;
    }
    o.line("")?;
    o.line(&format!("Fin del informe ({rows} entradas)."))?;
    Ok(rows)
}

// ------------------------------------------------------------------ CSV

/// Columnas de la lista CSV (`docs/formatos/informes.md`).
pub const CSV_COLUMNS: [&str; 53] = [
    "linea",
    "tipo",
    "ruta_virtual",
    "nombre",
    "nombre_utf16",
    "nombre_cambiado",
    "flujo",
    "forma",
    "destino",
    "categoria",
    "borrado",
    "registro",
    "secuencia",
    "estado_inicial",
    "estado",
    "accion",
    "tamano",
    "bytes_escritos",
    "bytes_data",
    "bytes_sparse",
    "bytes_uninitialized",
    "bytes_unreadable",
    "bytes_unmapped",
    "bytes_outside_source",
    "bytes_corrupt",
    "bytes_possibly_overwritten",
    "bytes_no_fiables",
    "bytes_relleno",
    "tramos_no_fiables",
    "tramos_truncados",
    "partes",
    "extensiones",
    "sectores_en_disco",
    "extensiones_truncadas",
    "ambito_hash",
    "crc32_contenido",
    "md5_contenido",
    "sha1_contenido",
    "sha256_contenido",
    "crc32_escrito_con_relleno",
    "md5_escrito_con_relleno",
    "sha1_escrito_con_relleno",
    "sha256_escrito_con_relleno",
    "conflicto_decision",
    "conflicto_motivo",
    "conflicto_nombre_pedido",
    "marca_incompleto",
    "ruta_larga",
    "modificacion",
    "error",
    "error_flujo",
    "recuperacion",
    "integridad_diario",
];

fn bool_csv(b: bool) -> String {
    if b {
        "true".into()
    } else {
        "false".into()
    }
}

fn csv_line(o: &mut Out<'_>, fields: &[String]) -> Res<()> {
    o.line(&fields.join(","))
}

fn csv(c: &Ctx<'_>, w: &mut dyn Write) -> Res<u64> {
    let mut o = Out { w, eol: "\r\n" };
    if c.opts.bom {
        o.raw("\u{FEFF}")?;
    }
    let g = c.opts.formula_guard;
    let t = |s: &str| csv_text(s, g).into_owned();
    csv_line(
        &mut o,
        &CSV_COLUMNS
            .iter()
            .map(|x| (*x).to_string())
            .collect::<Vec<_>>(),
    )?;
    let run = c.verdict.completion.code().to_string();
    let integ = c.verdict.integrity.code().to_string();
    let mut rows = 0u64;
    again(c, |_, e, _| {
        let opt = |x: Option<u64>| x.map_or_else(String::new, |n| n.to_string());
        let common = |s: Option<&Stream>| -> Vec<String> {
            let mut f = vec![
                e.line.to_string(),
                kind_text(&e).to_string(),
                t(&e.virtual_path),
                t(&e.name),
                t(e.name_utf16.as_deref().unwrap_or("")),
                bool_csv(e.name_changed || e.name_truncated),
                t(s.map_or("", |s| s.name.as_str())),
                t(s.map_or("", |s| s.form.as_str())),
                t(s.and_then(|s| s.dest.as_deref())
                    .or(e.dest.as_deref())
                    .unwrap_or("")),
                e.category.clone(),
                bool_csv(e.deleted),
                opt(e.record),
                opt(e.sequence),
                e.initial_state.clone().unwrap_or_default(),
                e.state.clone().unwrap_or_default(),
                e.action.clone(),
                s.map_or(e.size, |s| s.size).to_string(),
            ];
            match s {
                Some(s) => {
                    f.push(s.written.to_string());
                    f.extend(s.by_state.iter().map(|n| n.to_string()));
                    f.push(s.untrusted.to_string());
                    f.push(s.filled.to_string());
                    f.push(s.ranges.len().to_string());
                    f.push(bool_csv(s.truncated));
                    f.push(s.parts.len().to_string());
                    match &s.extents {
                        Some(v) => {
                            f.push(v.len().to_string());
                            f.push(
                                v.iter()
                                    .fold(0u64, |a, x| a.saturating_add(x.sectors))
                                    .to_string(),
                            );
                        }
                        None => f.extend([String::new(), String::new()]),
                    }
                    f.push(bool_csv(s.extents_truncated));
                    f.push(s.hashes.scope.code().to_string());
                    let vals = s.hashes.values.clone();
                    for scope in [Scope::Content, Scope::WrittenWithFill] {
                        for i in 0..4 {
                            f.push(match &vals {
                                Some(v) if s.hashes.scope == scope => v[i].clone(),
                                _ => String::new(),
                            });
                        }
                    }
                }
                None => {
                    f.extend(std::iter::repeat_n(String::new(), 17));
                    f.push("no_calculado".into());
                    f.extend(std::iter::repeat_n(String::new(), 8));
                }
            }
            let cf = e.conflict.as_ref();
            f.push(cf.map_or_else(String::new, |c| c.decision.clone()));
            f.push(cf.map_or_else(String::new, |c| c.reason.clone()));
            f.push(t(cf.map_or("", |c| c.requested.as_str())));
            f.push(t(e.mark.as_deref().unwrap_or("")));
            f.push(bool_csv(e.long_path));
            f.push(e.modified.clone().unwrap_or_default());
            f.push(t(&e.error.as_ref().map(error_text).unwrap_or_default()));
            f.push(t(&s
                .and_then(|s| s.error.as_ref())
                .map(error_text)
                .unwrap_or_default()));
            f.push(run.clone());
            f.push(integ.clone());
            debug_assert_eq!(f.len(), CSV_COLUMNS.len());
            f
        };
        if e.streams.is_empty() {
            rows += 1;
            csv_line(&mut o, &common(None))?;
        }
        for s in &e.streams {
            rows += 1;
            csv_line(&mut o, &common(Some(s)))?;
        }
        Ok(())
    })?;
    Ok(rows)
}

// ------------------------------------------------------------------ HTML

const CSS: &str = "body{font-family:Segoe UI,Arial,sans-serif;font-size:14px;margin:16px;color:#111;background:#fff}\
h1{font-size:20px}h2{font-size:17px;margin-top:24px}\
table{border-collapse:collapse;margin:6px 0}th,td{border:1px solid #bbb;padding:2px 6px;vertical-align:top;text-align:left}\
th{background:#eee}td.n{text-align:right}code,.h{font-family:Consolas,monospace;font-size:12px;word-break:break-all}\
.banner{padding:8px;border:2px solid #555;margin:8px 0;font-weight:bold}\
.ok{border-color:#2a7a2a}.warn{border-color:#b36b00;background:#fff4e0}.bad{border-color:#b00020;background:#fde8eb}\
.st{font-weight:bold}.st-integro{color:#1b5e20}.st-parcial,.st-sobrescrito{color:#b00020}\
.fill{color:#b00020;font-weight:bold}.note{margin:4px 0}";

fn html_report(c: &Ctx<'_>, w: &mut dyn Write) -> Res<u64> {
    let mut o = Out { w, eol: "\n" };
    o.line("<!DOCTYPE html>")?;
    o.line("<html lang=\"es\">")?;
    o.line("<head>")?;
    o.line("<meta charset=\"utf-8\">")?;
    o.line(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         style-src 'unsafe-inline'\">",
    )?;
    o.line("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">")?;
    o.line("<title>Informe de la recuperación de MemRescue</title>")?;
    o.line(&format!("<style>{CSS}</style>"))?;
    o.line("</head>")?;
    o.line("<body>")?;
    o.line("<h1>Informe de la recuperación de MemRescue</h1>")?;
    let class = match (c.verdict.completion, c.verdict.integrity) {
        (Completion::Complete, Integrity::Verified) => "ok",
        (Completion::Complete, _) => "warn",
        (Completion::Cancelled, _) => "warn",
        _ => "bad",
    };
    o.line(&format!(
        "<p class=\"banner {class}\" id=\"estado\">Recuperación: {}. Integridad del diario: {}.</p>",
        html(&completion_text(c)),
        html(&integrity_text(c.verdict))
    ))?;
    o.line("<h2>Datos de la recuperación</h2>")?;
    o.line("<table id=\"cabecera\">")?;
    for (k, v) in header_rows(c) {
        o.line(&format!(
            "<tr><th>{}</th><td>{}</td></tr>",
            html(k),
            html(&v)
        ))?;
    }
    o.line("</table>")?;
    o.line("<h2>Resumen</h2>")?;
    for (title, rows) in summary_sections(c) {
        o.line(&format!(
            "<table class=\"resumen\"><caption>{}</caption>",
            html(title)
        ))?;
        for (k, v) in rows {
            o.line(&format!(
                "<tr><th>{}</th><td class=\"n\">{}</td></tr>",
                html(&k),
                html(&v)
            ))?;
        }
        o.line("</table>")?;
    }
    o.line("<h2>Notas</h2>")?;
    for n in notes(c) {
        o.line(&format!("<p class=\"note\">{}</p>", html(&n)))?;
    }
    o.line("<h2>Ficheros y directorios</h2>")?;
    o.line("<p>Orden de la recuperación. Una fila por flujo; los hashes están en columnas separadas por ámbito.</p>")?;
    o.line("<table id=\"ficheros\">")?;
    o.line(
        "<tr><th>Línea</th><th>Tipo</th><th>Ruta virtual</th><th>Flujo</th><th>Destino</th>\
         <th>Categoría</th><th>Estado</th><th>Acción</th><th>Tamaño</th><th>Bytes no fiables</th>\
         <th>Extensiones en disco</th><th>Ámbito del hash</th><th>Hashes del contenido</th>\
         <th>Hashes de lo escrito con relleno (NO son del original)</th><th>Conflicto</th>\
         <th>Error</th></tr>",
    )?;
    let mut rows = 0u64;
    again(c, |_, e, _| {
        let hashes_cell = |s: Option<&Stream>, scope: Scope| -> String {
            match s {
                Some(s) if s.hashes.scope == scope => hash_values(s)
                    .iter()
                    .map(|(k, v)| format!("{}: <span class=\"h\">{}</span>", html(k), html(v)))
                    .collect::<Vec<_>>()
                    .join("<br>"),
                _ => String::new(),
            }
        };
        // Ruta virtual y, si el nombre de destino cambió, el nombre original (INV-01 §7.6).
        let mut path_cell = html(&e.virtual_path);
        if e.name_changed || e.name_truncated || e.name_utf16.is_some() {
            path_cell.push_str(&format!("<br>nombre original: {}", html(&e.name)));
            if let Some(u) = &e.name_utf16 {
                path_cell.push_str(&format!(" (UTF-16 {})", html(u)));
            }
        }
        let row = |s: Option<&Stream>| -> String {
            let state = e.state.as_deref().unwrap_or("");
            let mut err = e.error.as_ref().map(error_text).unwrap_or_default();
            if let Some(se) = s.and_then(|s| s.error.as_ref()) {
                if !err.is_empty() {
                    err.push_str("; ");
                }
                err.push_str(&error_text(se));
            }
            format!(
                "<tr><td class=\"n\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>\
                 <td class=\"st st-{}\">{}</td><td>{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td>\
                 <td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                e.line,
                kind_text(&e),
                path_cell,
                html(&s.map(stream_label).unwrap_or_default()),
                html(
                    s.and_then(|s| s.dest.as_deref())
                        .or(e.dest.as_deref())
                        .unwrap_or("")
                ),
                html(&e.category),
                html(state),
                html(state),
                html(&e.action),
                s.map_or(e.size, |s| s.size),
                s.map_or(0, |s| s.untrusted),
                html(&s.map(extents_text).unwrap_or_default()),
                html(s.map_or("no_calculado", |s| s.hashes.scope.code())),
                hashes_cell(s, Scope::Content),
                hashes_cell(s, Scope::WrittenWithFill),
                html(&conflict_text(&e).unwrap_or_default()),
                html(&err),
            )
        };
        if e.streams.is_empty() {
            rows += 1;
            o.line(&row(None))?;
        }
        for s in &e.streams {
            rows += 1;
            o.line(&row(Some(s)))?;
        }
        Ok(())
    })?;
    o.line("</table>")?;
    o.line("<h2>Tramos no fiables</h2>")?;
    o.line("<p>Bytes que no son datos fiables del origen: con relleno, el fichero escrito lleva el patrón en esos bytes. LBA del volumen y del origen en sectores del origen.</p>")?;
    o.line("<table id=\"tramos\">")?;
    o.line(
        "<tr><th>Línea</th><th>Ruta virtual</th><th>Flujo</th><th>Desplazamiento</th>\
         <th>Longitud</th><th>Estado</th><th>Relleno</th><th>LBA del volumen</th>\
         <th>LBA del origen</th><th>Sectores</th></tr>",
    )?;
    again(c, |_, e, _| {
        for s in &e.streams {
            for r in &s.ranges {
                let opt = |x: Option<u64>| x.map_or_else(|| "-".into(), |n| n.to_string());
                o.line(&format!(
                    "<tr><td class=\"n\">{}</td><td>{}</td><td>{}</td><td class=\"n\">{}</td>\
                     <td class=\"n\">{}</td><td>{}</td><td{}>{}</td><td class=\"n\">{}</td>\
                     <td class=\"n\">{}</td><td class=\"n\">{}</td></tr>",
                    e.line,
                    html(&e.virtual_path),
                    html(&stream_label(s)),
                    r.offset,
                    r.length,
                    html(&r.state),
                    if r.filled { " class=\"fill\"" } else { "" },
                    yes(r.filled),
                    opt(r.lba),
                    opt(r.lba_source),
                    opt(r.sectors),
                ))?;
            }
            if s.truncated {
                o.line(&format!(
                    "<tr><td class=\"n\">{}</td><td colspan=\"9\">{}: lista truncada, hay más tramos (los recuentos de bytes son exactos)</td></tr>",
                    e.line,
                    html(&e.virtual_path)
                ))?;
            }
        }
        Ok(())
    })?;
    o.line("</table>")?;
    o.line(&format!(
        "<p>Fin del informe ({rows} filas). Generado por MemRescue {}.</p>",
        html(env!("CARGO_PKG_VERSION"))
    ))?;
    o.line("</body>")?;
    o.line("</html>")?;
    Ok(rows)
}

// ------------------------------------------------------------------ lista de texto

fn pad(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n >= w {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(w - n))
    }
}

fn rpad(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n >= w {
        s.to_string()
    } else {
        format!("{}{s}", " ".repeat(w - n))
    }
}

/// Ruta de una fila: la ruta virtual y, en un flujo alternativo, `:flujo`.
fn row_path(e: &Entry, s: Option<&Stream>) -> String {
    match s {
        Some(s) if !s.name.is_empty() => format!("{}:{}", e.virtual_path, s.name),
        _ => e.virtual_path.clone(),
    }
}

fn list(c: &Ctx<'_>, w: &mut dyn Write) -> Res<u64> {
    let mut o = Out { w, eol: "\r\n" };
    if c.opts.bom {
        o.raw("\u{FEFF}")?;
    }
    o.line("MemRescue: lista de ficheros de la recuperación")?;
    o.line(&format!(
        "Diario: {} (SHA-256 {})",
        visible(&c.journal_name),
        c.verdict.journal_sha256
    ))?;
    o.line(&format!(
        "Recuperación: {}; integridad del diario: {}",
        c.verdict.completion.code(),
        c.verdict.integrity.code()
    ))?;
    o.line(&format!("Generado: {}", visible(&c.generated)))?;
    o.line(
        "SHA-256 solo con ámbito «contenido». Con tramos no fiables (ámbito escrito_con_relleno) el \
         hash de lo escrito está en el informe y en la lista CSV y NO es el del fichero original.",
    )?;
    o.line("")?;
    let head = format!(
        "{} {} {} {} {} {} {} {} {}",
        rpad("Línea", 8),
        pad("Tipo", 4),
        pad("Estado", 22),
        pad("Acción", 20),
        rpad("Tamaño", 15),
        rpad("No fiables", 15),
        pad("Ámbito", 19),
        pad("SHA-256 del contenido", 64),
        "Ruta"
    );
    o.line(&head)?;
    o.line(&"-".repeat(head.chars().count()))?;
    let mut rows = 0u64;
    again(c, |_, e, _| {
        let row = |s: Option<&Stream>| -> String {
            let sha = match s {
                Some(s) if s.hashes.scope == Scope::Content => s
                    .hashes
                    .values
                    .as_ref()
                    .map_or_else(|| "-".into(), |v| v[3].clone()),
                _ => "-".into(),
            };
            format!(
                "{} {} {} {} {} {} {} {} {}",
                rpad(&e.line.to_string(), 8),
                pad(if e.kind == Kind::File { "fich" } else { "dir" }, 4),
                pad(e.state.as_deref().unwrap_or("-"), 22),
                pad(&e.action, 20),
                rpad(&s.map_or(e.size, |s| s.size).to_string(), 15),
                rpad(&s.map_or(0, |s| s.untrusted).to_string(), 15),
                pad(s.map_or("no_calculado", |s| s.hashes.scope.code()), 19),
                pad(&sha, 64),
                visible(&row_path(&e, s))
            )
        };
        if e.streams.is_empty() {
            rows += 1;
            o.line(&row(None))?;
        }
        for s in &e.streams {
            rows += 1;
            o.line(&row(Some(s)))?;
        }
        Ok(())
    })?;
    o.line("")?;
    o.line(&format!("{rows} filas."))?;
    Ok(rows)
}

// ------------------------------------------------------------------ sectores

/// Columnas de la lista de sectores (extensiones en disco).
pub const SECTOR_COLUMNS: [&str; 20] = [
    "linea",
    "ruta_virtual",
    "flujo",
    "destino",
    "desplazamiento",
    "longitud",
    "lba_volumen",
    "lba_origen",
    "lba_origen_fin",
    "sectores",
    "byte_origen",
    "tamano_sector",
    "bytes_no_fiables",
    "estados_no_fiables",
    "extensiones_truncadas",
    "tramos_truncados",
    "estado_fichero",
    "accion",
    "recuperacion",
    "integridad_diario",
];

/// Columnas de los tramos no fiables.
pub const RANGE_COLUMNS: [&str; 18] = [
    "linea",
    "ruta_virtual",
    "flujo",
    "destino",
    "desplazamiento",
    "longitud",
    "estado",
    "relleno",
    "lba_volumen",
    "lba_origen",
    "lba_origen_fin",
    "sectores",
    "byte_origen",
    "tamano_sector",
    "tramos_truncados",
    "estado_fichero",
    "recuperacion",
    "integridad_diario",
];

/// Columnas del índice por LBA (las de la lista de sectores en otro orden).
pub const LBA_INDEX_COLUMNS: [&str; 20] = [
    "lba_origen",
    "lba_origen_fin",
    "sectores",
    "byte_origen",
    "tamano_sector",
    "lba_volumen",
    "ruta_virtual",
    "flujo",
    "destino",
    "desplazamiento",
    "longitud",
    "bytes_no_fiables",
    "estados_no_fiables",
    "linea",
    "extensiones_truncadas",
    "tramos_truncados",
    "estado_fichero",
    "accion",
    "recuperacion",
    "integridad_diario",
];

fn header_line(o: &mut Out<'_>, cols: &[&str]) -> Res<()> {
    csv_line(
        o,
        &cols.iter().map(|x| (*x).to_string()).collect::<Vec<_>>(),
    )
}

/// Último sector y desplazamiento en bytes del origen de `sectors` sectores desde `lba` (vacío
/// con tamaño de sector desconocido).
fn lba_end_and_byte(c: &Ctx<'_>, line: u64, lba: u64, sectors: u64) -> Res<(String, String)> {
    let ss = c.header.sector_size;
    let byte = if ss == 0 {
        String::new()
    } else {
        lba.checked_mul(ss)
            .ok_or_else(|| ReportError::Malformed {
                line,
                reason: "LBA del origen fuera de rango".into(),
            })?
            .to_string()
    };
    Ok(((lba + sectors - 1).to_string(), byte))
}

/// Campos de una extensión por nombre de columna.
fn extent_fields(
    c: &Ctx<'_>,
    e: &Entry,
    s: &Stream,
    x: &Extent,
    cols: &[&str],
) -> Res<Vec<String>> {
    let g = c.opts.formula_guard;
    let (last, byte) = lba_end_and_byte(c, e.line, x.lba_source, x.sectors)?;
    let (bad, states) = s.untrusted_in(x.offset, x.length);
    cols.iter()
        .map(|col| {
            Ok(match *col {
                "linea" => e.line.to_string(),
                "ruta_virtual" => csv_text(&e.virtual_path, g).into_owned(),
                "flujo" => csv_text(&s.name, g).into_owned(),
                "destino" => {
                    csv_text(s.dest.as_deref().or(e.dest.as_deref()).unwrap_or(""), g).into_owned()
                }
                "desplazamiento" => x.offset.to_string(),
                "longitud" => x.length.to_string(),
                "lba_volumen" => x.lba.to_string(),
                "lba_origen" => x.lba_source.to_string(),
                "lba_origen_fin" => last.clone(),
                "sectores" => x.sectors.to_string(),
                "byte_origen" => byte.clone(),
                "tamano_sector" => c.header.sector_size.to_string(),
                "bytes_no_fiables" => bad.to_string(),
                "estados_no_fiables" => states.join(";"),
                "extensiones_truncadas" => bool_csv(s.extents_truncated),
                "tramos_truncados" => bool_csv(s.truncated),
                "estado_fichero" => e.state.clone().unwrap_or_default(),
                "accion" => e.action.clone(),
                "recuperacion" => c.verdict.completion.code().to_string(),
                "integridad_diario" => c.verdict.integrity.code().to_string(),
                other => unreachable!("columna {other}"),
            })
        })
        .collect()
}

fn sectors(c: &Ctx<'_>, w: &mut dyn Write) -> Res<u64> {
    let mut o = Out { w, eol: "\r\n" };
    if c.opts.bom {
        o.raw("\u{FEFF}")?;
    }
    header_line(&mut o, &SECTOR_COLUMNS)?;
    let mut rows = 0u64;
    again(c, |_, e, _| {
        for s in &e.streams {
            for x in s.extents.iter().flatten() {
                rows += 1;
                csv_line(&mut o, &extent_fields(c, &e, s, x, &SECTOR_COLUMNS)?)?;
            }
        }
        Ok(())
    })?;
    Ok(rows)
}

fn ranges(c: &Ctx<'_>, w: &mut dyn Write) -> Res<u64> {
    let mut o = Out { w, eol: "\r\n" };
    if c.opts.bom {
        o.raw("\u{FEFF}")?;
    }
    let g = c.opts.formula_guard;
    header_line(&mut o, &RANGE_COLUMNS)?;
    let mut rows = 0u64;
    again(c, |_, e, _| {
        let opt = |x: Option<u64>| x.map_or_else(String::new, |n| n.to_string());
        for s in &e.streams {
            for r in &s.ranges {
                let (last, byte) = match (r.lba_source, r.sectors) {
                    (Some(l), Some(n)) => lba_end_and_byte(c, e.line, l, n)?,
                    _ => (String::new(), String::new()),
                };
                let f = vec![
                    e.line.to_string(),
                    csv_text(&e.virtual_path, g).into_owned(),
                    csv_text(&s.name, g).into_owned(),
                    csv_text(s.dest.as_deref().or(e.dest.as_deref()).unwrap_or(""), g).into_owned(),
                    r.offset.to_string(),
                    r.length.to_string(),
                    r.state.clone(),
                    bool_csv(r.filled),
                    opt(r.lba),
                    opt(r.lba_source),
                    last,
                    opt(r.sectors),
                    byte,
                    c.header.sector_size.to_string(),
                    bool_csv(s.truncated),
                    e.state.clone().unwrap_or_default(),
                    c.verdict.completion.code().to_string(),
                    c.verdict.integrity.code().to_string(),
                ];
                debug_assert_eq!(f.len(), RANGE_COLUMNS.len());
                rows += 1;
                csv_line(&mut o, &f)?;
            }
        }
        Ok(())
    })?;
    Ok(rows)
}

/// Extensiones ordenadas por LBA del origen.
fn sorted_extents(c: &Ctx<'_>) -> Res<crate::sort::Sorted> {
    let mut sorter = Sorter::new(c.opts.sort_memory_records, c.spill_dir);
    again(c, |_, e, pos| {
        for (si, s) in e.streams.iter().enumerate() {
            for (xi, x) in s.extents.iter().flatten().enumerate() {
                sorter
                    .push(Rec {
                        lba: x.lba_source,
                        line: e.line,
                        stream: si as u32,
                        item: xi as u32,
                        sectors: x.sectors,
                        offset: pos.offset,
                        crc: pos.crc32,
                    })
                    .map_err(io)?;
            }
        }
        Ok(())
    })?;
    sorter.into_sorted().map_err(io)
}

fn lba_index(c: &Ctx<'_>, w: &mut dyn Write) -> Res<u64> {
    let sorted = sorted_extents(c)?;
    let mut o = Out { w, eol: "\r\n" };
    if c.opts.bom {
        o.raw("\u{FEFF}")?;
    }
    header_line(&mut o, &LBA_INDEX_COLUMNS)?;
    let mut f = std::fs::File::open(c.journal).map_err(io)?;
    let mut buf = Vec::new();
    let mut cache: Option<(u64, Entry)> = None;
    let mut rows = 0u64;
    for rec in sorted {
        let rec = rec.map_err(io)?;
        if cache.as_ref().map(|(o, _)| *o) != Some(rec.offset) {
            reader::read_line_at(&mut f, rec.offset, c.opts.max_line, &mut buf)?;
            if mr_common::hash::crc32(&buf) != rec.crc {
                return Err(ReportError::Changed);
            }
            let e = reader::parse_entry(&buf, rec.line, c.header.volume_lba)?;
            cache = Some((rec.offset, e));
        }
        let e = &cache.as_ref().expect("entrada en caché").1;
        let s = e
            .streams
            .get(rec.stream as usize)
            .ok_or(ReportError::Changed)?;
        let x = s
            .extents
            .as_ref()
            .and_then(|v| v.get(rec.item as usize))
            .ok_or(ReportError::Changed)?;
        rows += 1;
        csv_line(&mut o, &extent_fields(c, e, s, x, &LBA_INDEX_COLUMNS)?)?;
    }
    Ok(rows)
}

// ------------------------------------------------------------------ mapa de dominio

fn mapfile(c: &Ctx<'_>, w: &mut dyn Write) -> Res<u64> {
    let ss = c.header.sector_size;
    if ss == 0 {
        return Err(ReportError::InvalidOptions(
            "el diario no da el tamaño de sector del origen: sin él no hay posiciones en bytes \
             para el mapa de dominio"
                .into(),
        ));
    }
    let sorted = sorted_extents(c)?;
    let bytes = |lba: u64, line: u64| {
        lba.checked_mul(ss).ok_or_else(|| ReportError::Malformed {
            line,
            reason: "LBA del origen fuera de rango".into(),
        })
    };
    let mut o = Out { w, eol: "\n" };
    o.line(&format!(
        "# Mapa de dominio de ddrescue generado por MemRescue {}",
        env!("CARGO_PKG_VERSION")
    ))?;
    o.line(&format!(
        "# Diario: {} (SHA-256 {})",
        visible(&c.journal_name),
        c.verdict.journal_sha256
    ))?;
    o.line(&format!(
        "# Recuperación: {}; integridad del diario: {}",
        c.verdict.completion.code(),
        c.verdict.integrity.code()
    ))?;
    o.line(&format!("# Origen: {}", visible(&c.header.source_path)))?;
    o.line(&format!("# Generado: {}", visible(&c.generated)))?;
    o.line(
        "# '+' = sectores de los ficheros recuperados (sus extensiones en disco); '?' = resto del \
         origen.",
    )?;
    o.line(
        "# Uso: ddrescue --domain-mapfile=este_fichero origen copia copia.map (solo se leen los \
         bloques '+').",
    )?;
    o.line("# current_pos  current_status  current_pass")?;
    o.line("0x00000000     +               1")?;
    o.line("#      pos        size  status")?;
    let mut rows = 0u64;
    let mut emit = |o: &mut Out<'_>, p: u64, n: u64, st: char| -> Res<()> {
        rows += 1;
        o.line(&format!("0x{p:08X}  0x{n:08X}  {st}"))
    };
    // Bloques fusionados (solapados o contiguos), escritos en cuanto se cierran.
    let mut pos = 0u64;
    let mut cur: Option<(u64, u64)> = None;
    for rec in sorted {
        let rec = rec.map_err(io)?;
        let a = bytes(rec.lba, rec.line)?;
        let b = bytes(rec.lba + rec.sectors, rec.line)?;
        cur = match cur {
            Some((x, y)) if a <= y => Some((x, y.max(b))),
            Some((x, y)) => {
                if x > pos {
                    emit(&mut o, pos, x - pos, '?')?;
                }
                emit(&mut o, x, y - x, '+')?;
                pos = y;
                Some((a, b))
            }
            None => Some((a, b)),
        };
    }
    if let Some((x, y)) = cur {
        if x > pos {
            emit(&mut o, pos, x - pos, '?')?;
        }
        emit(&mut o, x, y - x, '+')?;
        pos = y;
    }
    let total = c.header.source_size.max(pos);
    if total > pos {
        emit(&mut o, pos, total - pos, '?')?;
    }
    Ok(rows)
}
