//! Informes de la recuperación (#27, ampliación compatible de la ABI 3): generación de cada formato
//! desde un diario a un fichero de salida (síncrona: el llamador la lanza en segundo plano si
//! quiere), nombre por defecto y consulta inversa por LBA como handle de resultado. Opciones y
//! resultados en estructuras versionadas por `struct_size`.

use std::path::{Path, PathBuf};

use mr_api::mr_report::{
    text::iso_utc, Completion, Integrity, LbaHit, ReportError, ReportFormat, ReportOptions,
};

use super::{
    api_fail, check_struct_size, fail, guard, index_error, insert, read_utf8, with_entry,
    write_out, write_str, Entry, MR_ERR_INVALID_ARGUMENT, MR_ERR_INVALID_HANDLE,
};

pub const MR_REPORT_FORMAT_TXT: u32 = 1;
pub const MR_REPORT_FORMAT_CSV: u32 = 2;
pub const MR_REPORT_FORMAT_HTML: u32 = 3;
pub const MR_REPORT_FORMAT_SECTORS: u32 = 4;
pub const MR_REPORT_FORMAT_LBA_INDEX: u32 = 5;
pub const MR_REPORT_FORMAT_MAPFILE: u32 = 6;
pub const MR_REPORT_FORMAT_LIST: u32 = 7;
pub const MR_REPORT_FORMAT_RANGES: u32 = 8;

/// Sustituir la salida si ya existe.
pub const MR_REPORT_OVERWRITE: u32 = 1;
/// Sin marca BOM en TXT y CSV.
pub const MR_REPORT_NO_BOM: u32 = 2;
/// Aceptar un diario sin línea `fin` (marcado como incompleto).
pub const MR_REPORT_ALLOW_INCOMPLETE: u32 = 4;
/// Sin la protección contra fórmulas del CSV.
pub const MR_REPORT_NO_FORMULA_GUARD: u32 = 8;

pub const MR_REPORT_RUN_COMPLETE: u32 = 1;
pub const MR_REPORT_RUN_CANCELLED: u32 = 2;
pub const MR_REPORT_RUN_FAILED: u32 = 3;
pub const MR_REPORT_RUN_INCOMPLETE: u32 = 4;

pub const MR_REPORT_INTEGRITY_VERIFIED: u32 = 1;
pub const MR_REPORT_INTEGRITY_LINES_ONLY: u32 = 2;
pub const MR_REPORT_INTEGRITY_UNVERIFIED: u32 = 3;

pub const MR_REPORT_HIT_FILLED: u32 = 1;
pub const MR_REPORT_HIT_LIST_TRUNCATED: u32 = 2;
/// Alguno de los sectores consultados es de un tramo no fiable (`MR_REPORT_HIT_TEXT_STATE`).
pub const MR_REPORT_HIT_UNTRUSTED: u32 = 4;

pub const MR_REPORT_HIT_TEXT_PATH: u32 = 0;
pub const MR_REPORT_HIT_TEXT_DESTINATION: u32 = 1;
pub const MR_REPORT_HIT_TEXT_STREAM: u32 = 2;
pub const MR_REPORT_HIT_TEXT_STATE: u32 = 3;

/// Coincidencias máximas de una consulta por LBA.
pub const MR_REPORT_MAX_HITS: usize = 1 << 20;

/// Opciones (24 bytes). Con `options` nulo: con BOM, con protección contra fórmulas, diario
/// completo exigido, fecha de generación actual y sin sustituir.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MrReportOptions {
    pub struct_size: u32,
    /// `MR_REPORT_*` (indicadores).
    pub flags: u32,
    /// Fecha de generación en segundos desde 1970 (UTC); 0 = ahora.
    pub generated_at: u64,
    pub reserved: u64,
}

/// Resultado de una generación (72 bytes).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MrReportResult {
    pub struct_size: u32,
    /// `MR_REPORT_RUN_*`.
    pub run_status: u32,
    /// `MR_REPORT_INTEGRITY_*`.
    pub integrity: u32,
    pub reserved: u32,
    pub lines: u64,
    pub files: u64,
    pub directories: u64,
    /// Filas de datos escritas.
    pub rows: u64,
    pub untrusted_ranges: u64,
    pub ranges_without_lba: u64,
    pub truncated_lists: u64,
}

/// Coincidencia de una consulta por LBA (56 bytes).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MrReportHit {
    pub struct_size: u32,
    /// `MR_REPORT_HIT_*`.
    pub flags: u32,
    /// Línea del diario.
    pub line: u64,
    /// Extensión en disco que contiene los sectores: desplazamiento y longitud en el flujo.
    pub offset: u64,
    pub length: u64,
    pub lba_volume: u64,
    pub lba_source: u64,
    pub sectors: u64,
}

fn format_of(f: u32) -> Result<ReportFormat, i32> {
    Ok(match f {
        MR_REPORT_FORMAT_TXT => ReportFormat::Txt,
        MR_REPORT_FORMAT_CSV => ReportFormat::Csv,
        MR_REPORT_FORMAT_HTML => ReportFormat::Html,
        MR_REPORT_FORMAT_SECTORS => ReportFormat::Sectors,
        MR_REPORT_FORMAT_LBA_INDEX => ReportFormat::LbaIndex,
        MR_REPORT_FORMAT_MAPFILE => ReportFormat::Mapfile,
        MR_REPORT_FORMAT_LIST => ReportFormat::List,
        MR_REPORT_FORMAT_RANGES => ReportFormat::Ranges,
        _ => {
            return Err(fail(
                MR_ERR_INVALID_ARGUMENT,
                format!("formato de informe no válido: {f}"),
            ))
        }
    })
}

/// Lee las opciones (o las de por defecto con un puntero nulo).
///
/// # Safety
/// `options` nulo o con `struct_size` escrito.
unsafe fn options_of(options: *const MrReportOptions) -> Result<(ReportOptions, bool), i32> {
    let o = if options.is_null() {
        MrReportOptions::default()
    } else {
        // SAFETY: no nulo; se lee primero solo `struct_size`.
        let size = unsafe { options.cast::<u32>().read_unaligned() };
        let expected = std::mem::size_of::<MrReportOptions>();
        if size as usize != expected {
            return Err(fail(
                MR_ERR_INVALID_ARGUMENT,
                format!("tamaño de mr_report_options no válido: {size} (se esperaba {expected})"),
            ));
        }
        // SAFETY: el tamaño declarado coincide con el de la estructura.
        unsafe { options.read_unaligned() }
    };
    let known = MR_REPORT_OVERWRITE
        | MR_REPORT_NO_BOM
        | MR_REPORT_ALLOW_INCOMPLETE
        | MR_REPORT_NO_FORMULA_GUARD;
    if o.flags & !known != 0 || o.reserved != 0 {
        return Err(fail(
            MR_ERR_INVALID_ARGUMENT,
            "opciones de informe no válidas (indicadores desconocidos o reservado no nulo)",
        ));
    }
    let r = ReportOptions {
        bom: o.flags & MR_REPORT_NO_BOM == 0,
        formula_guard: o.flags & MR_REPORT_NO_FORMULA_GUARD == 0,
        allow_incomplete: o.flags & MR_REPORT_ALLOW_INCOMPLETE != 0,
        generated_at: (o.generated_at != 0).then(|| iso_utc(o.generated_at)),
        ..ReportOptions::default()
    };
    Ok((r, o.flags & MR_REPORT_OVERWRITE != 0))
}

pub(crate) fn report_error_code(e: &ReportError) -> i32 {
    match e {
        ReportError::Io(_) => super::MR_ERR_IO,
        ReportError::Version(_) => super::MR_ERR_UNSUPPORTED_FORMAT,
        ReportError::InvalidOptions(_) => MR_ERR_INVALID_ARGUMENT,
        _ => super::MR_ERR_CORRUPT,
    }
}

/// # Safety
/// `ptr` con `len` bytes (o nulo con 0).
unsafe fn path_arg(ptr: *const u8, len: usize, what: &str) -> Result<PathBuf, i32> {
    // SAFETY: contrato del llamador.
    let s = unsafe { read_utf8(ptr, len) }?;
    if s.is_empty() {
        return Err(fail(MR_ERR_INVALID_ARGUMENT, format!("{what} vacío")));
    }
    Ok(PathBuf::from(s))
}

/// Genera el informe `format` (`MR_REPORT_FORMAT_*`) del diario `journal` en `output` con la
/// política de salida común (nunca el diario ni el origen que cita, ni un dispositivo; atómica; sin
/// `MR_REPORT_OVERWRITE`, una salida existente es `MR_ERR_ALREADY_EXISTS`). Un diario truncado,
/// retocado o no válido es `MR_ERR_CORRUPT`; de otra versión, `MR_ERR_UNSUPPORTED_FORMAT`; en
/// ambos casos no queda ningún fichero. `out_result` puede ser nulo.
///
/// # Safety
/// Cadenas con su longitud; `options` nulo o con `struct_size` escrito; `out_result` nulo o con
/// `struct_size` escrito.
#[no_mangle]
pub unsafe extern "C" fn mr_report_generate(
    journal: *const u8,
    journal_len: usize,
    format: u32,
    output: *const u8,
    output_len: usize,
    options: *const MrReportOptions,
    out_result: *mut MrReportResult,
) -> i32 {
    guard(|| {
        if !out_result.is_null() {
            // SAFETY: contrato del llamador.
            if let Err(c) = unsafe { check_struct_size(out_result, "mr_report_result") } {
                return c;
            }
        }
        let fmt = match format_of(format) {
            Ok(f) => f,
            Err(c) => return c,
        };
        // SAFETY: contrato del llamador.
        let (j, o) = match unsafe {
            (
                path_arg(journal, journal_len, "diario"),
                path_arg(output, output_len, "salida"),
            )
        } {
            (Ok(j), Ok(o)) => (j, o),
            (Err(c), _) | (_, Err(c)) => return c,
        };
        // SAFETY: contrato del llamador.
        let (opts, overwrite) = match unsafe { options_of(options) } {
            Ok(x) => x,
            Err(c) => return c,
        };
        let info = match mr_api::report_generate(&j, fmt, &o, overwrite, &opts, None) {
            Ok(i) => i,
            Err(e) => return api_fail(&e),
        };
        if out_result.is_null() {
            return super::MR_OK;
        }
        let v = &info.verdict;
        let s = &info.summary;
        let r = MrReportResult {
            struct_size: std::mem::size_of::<MrReportResult>() as u32,
            run_status: match v.completion {
                Completion::Complete => MR_REPORT_RUN_COMPLETE,
                Completion::Cancelled => MR_REPORT_RUN_CANCELLED,
                Completion::Failed => MR_REPORT_RUN_FAILED,
                Completion::Incomplete => MR_REPORT_RUN_INCOMPLETE,
            },
            integrity: match v.integrity {
                Integrity::Verified => MR_REPORT_INTEGRITY_VERIFIED,
                Integrity::LinesOnly => MR_REPORT_INTEGRITY_LINES_ONLY,
                Integrity::Unverified => MR_REPORT_INTEGRITY_UNVERIFIED,
            },
            reserved: 0,
            lines: v.lines,
            files: s.files,
            directories: s.dirs,
            rows: info.rows,
            untrusted_ranges: s.untrusted_ranges,
            ranges_without_lba: s.ranges_without_lba,
            truncated_lists: s.truncated_lists,
        };
        // SAFETY: comprobado arriba.
        unsafe { write_out(out_result, r) }
    })
}

/// Nombre de fichero por defecto del informe `format` del diario (sin carpeta; UTF-8).
///
/// # Safety
/// Ver contrato de cadenas de entrada y de salida.
#[no_mangle]
pub unsafe extern "C" fn mr_report_default_name(
    journal: *const u8,
    journal_len: usize,
    format: u32,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    guard(|| {
        let fmt = match format_of(format) {
            Ok(f) => f,
            Err(c) => return c,
        };
        // SAFETY: contrato del llamador.
        let j = match unsafe { path_arg(journal, journal_len, "diario") } {
            Ok(j) => j,
            Err(c) => return c,
        };
        let name = mr_api::report_default_name(Path::new(&j), fmt);
        // SAFETY: contrato del llamador.
        unsafe { write_str(&name, buf, cap, out_len) }
    })
}

/// Consulta inversa: extensiones en disco de los ficheros del diario en los sectores
/// `[lba, lba + count)` del origen (LBA del origen), con el tramo no fiable que los ocupe.
/// Valida el diario entero. Devuelve un handle de resultado
/// (`mr_report_hits_count`, `mr_report_hit_get`, `mr_report_hit_text`, `mr_report_hits_free`).
/// Más de 1 048 576 coincidencias: `MR_ERR_INVALID_ARGUMENT` (acote el rango).
///
/// # Safety
/// Cadena con su longitud; `options` nulo o con `struct_size` escrito; `out_hits` válido.
#[no_mangle]
pub unsafe extern "C" fn mr_report_lba_lookup(
    journal: *const u8,
    journal_len: usize,
    lba: u64,
    count: u64,
    options: *const MrReportOptions,
    out_hits: *mut u64,
) -> i32 {
    guard(|| {
        if out_hits.is_null() {
            return fail(MR_ERR_INVALID_ARGUMENT, "puntero de salida nulo");
        }
        // SAFETY: contrato del llamador.
        let j = match unsafe { path_arg(journal, journal_len, "diario") } {
            Ok(j) => j,
            Err(c) => return c,
        };
        // SAFETY: contrato del llamador.
        let (opts, _) = match unsafe { options_of(options) } {
            Ok(x) => x,
            Err(c) => return c,
        };
        match mr_api::report_lookup_lba(&j, lba, count, MR_REPORT_MAX_HITS, &opts) {
            // SAFETY: `out_hits` no es nulo.
            Ok(r) => unsafe { write_out(out_hits, insert(Entry::ReportHits(r.hits))) },
            Err(e) => api_fail(&e),
        }
    })
}

fn with_hits<R>(h: u64, f: impl FnOnce(&[LbaHit]) -> R) -> Result<R, i32> {
    match with_entry(h, |e| match e {
        Entry::ReportHits(v) => Some(f(v)),
        _ => None,
    }) {
        Some(Some(r)) => Ok(r),
        _ => Err(fail(
            MR_ERR_INVALID_HANDLE,
            format!("handle de consulta por LBA no válido: {h}"),
        )),
    }
}

/// Número de coincidencias.
///
/// # Safety
/// `out_count` válido.
#[no_mangle]
pub unsafe extern "C" fn mr_report_hits_count(hits: u64, out_count: *mut u64) -> i32 {
    guard(|| {
        if out_count.is_null() {
            return fail(MR_ERR_INVALID_ARGUMENT, "puntero de salida nulo");
        }
        match with_hits(hits, |v| v.len() as u64) {
            // SAFETY: no nulo.
            Ok(n) => unsafe { write_out(out_count, n) },
            Err(c) => c,
        }
    })
}

/// Coincidencia `index`.
///
/// # Safety
/// `out` con `struct_size` escrito.
#[no_mangle]
pub unsafe extern "C" fn mr_report_hit_get(hits: u64, index: u64, out: *mut MrReportHit) -> i32 {
    guard(|| {
        // SAFETY: contrato del llamador.
        if let Err(c) = unsafe { check_struct_size(out, "mr_report_hit") } {
            return c;
        }
        match with_hits(hits, |v| {
            v.get(index as usize).map(|h| MrReportHit {
                struct_size: std::mem::size_of::<MrReportHit>() as u32,
                flags: if h.untrusted_state.is_some() {
                    MR_REPORT_HIT_UNTRUSTED
                } else {
                    0
                } | if h.filled { MR_REPORT_HIT_FILLED } else { 0 }
                    | if h.list_truncated {
                        MR_REPORT_HIT_LIST_TRUNCATED
                    } else {
                        0
                    },
                line: h.line,
                offset: h.offset,
                length: h.length,
                lba_volume: h.lba_volume,
                lba_source: h.lba_source,
                sectors: h.sectors,
            })
        }) {
            // SAFETY: comprobado.
            Ok(Some(h)) => unsafe { write_out(out, h) },
            Ok(None) => index_error("coincidencia", index),
            Err(c) => c,
        }
    })
}

/// Texto de la coincidencia `index`: `MR_REPORT_HIT_TEXT_PATH` (ruta virtual), `_DESTINATION`
/// (ruta relativa escrita; vacía si no se escribió), `_STREAM` (vacío = principal) o `_STATE`
/// (estado del tramo no fiable que ocupa los sectores consultados; vacío si son fiables).
///
/// # Safety
/// Ver contrato de cadenas de salida.
#[no_mangle]
pub unsafe extern "C" fn mr_report_hit_text(
    hits: u64,
    index: u64,
    which: u32,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    guard(|| {
        let t = match with_hits(hits, |v| {
            v.get(index as usize).map(|h| match which {
                MR_REPORT_HIT_TEXT_PATH => Some(h.virtual_path.clone()),
                MR_REPORT_HIT_TEXT_DESTINATION => Some(h.dest.clone().unwrap_or_default()),
                MR_REPORT_HIT_TEXT_STREAM => Some(h.stream.clone()),
                MR_REPORT_HIT_TEXT_STATE => Some(h.untrusted_state.clone().unwrap_or_default()),
                _ => None,
            })
        }) {
            Ok(Some(Some(t))) => t,
            Ok(Some(None)) => return fail(MR_ERR_INVALID_ARGUMENT, "texto no válido"),
            Ok(None) => return index_error("coincidencia", index),
            Err(c) => return c,
        };
        // SAFETY: contrato del llamador.
        unsafe { write_str(&t, buf, cap, out_len) }
    })
}

#[no_mangle]
pub extern "C" fn mr_report_hits_free(hits: u64) -> i32 {
    super::ntfs::free_kind(hits, "consulta por LBA", |e| {
        matches!(e, Entry::ReportHits(_))
    })
}
