//! `report`: informes de una recuperación derivados de su diario JSON Lines (#27,
//! `docs/formatos/informes.md`), y la generación de todos los formatos al terminar `recover`
//! (`--report-dir`).

use std::path::{Path, PathBuf};

use mr_api::mr_report::{Completion, Integrity, ReportFormat, ReportInfo, ReportOptions};
use mr_api::Source;

/// Opciones de `report`.
pub struct ReportArgs<'a> {
    pub journal: PathBuf,
    pub format: Option<&'a str>,
    pub output: Option<PathBuf>,
    pub report_dir: Option<PathBuf>,
    pub lookup: Option<&'a str>,
    pub overwrite: bool,
    pub json: bool,
    pub options: ReportOptions,
}

/// Formato de `--format`.
pub fn parse_format(s: &str) -> Result<ReportFormat, String> {
    ReportFormat::from_code(s).ok_or_else(|| {
        format!(
            "--format debe ser txt, list, csv, html, sectors, ranges, lba-index o mapfile, no {s}"
        )
    })
}

/// `--lookup LBA` o `LBA+N` (N sectores, 1 por defecto).
pub fn parse_lookup(s: &str) -> Result<(u64, u64), String> {
    let bad = || format!("--lookup debe ser LBA o LBA+N, no {s}");
    let (a, n) = match s.split_once('+') {
        Some((a, n)) => (a, n.trim().parse::<u64>().map_err(|_| bad())?),
        None => (s, 1),
    };
    let a = a.trim().parse::<u64>().map_err(|_| bad())?;
    if n == 0 {
        return Err(bad());
    }
    Ok((a, n))
}

/// `--generated-at`: fecha fija para informes reproducibles.
pub fn check_generated_at(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 64 || s.chars().any(char::is_control) {
        return Err("--generated-at no válido".into());
    }
    Ok(())
}

/// Aviso según el estado del diario: `true` si el código de salida debe ser 3.
fn warn(info: &ReportInfo) -> bool {
    let v = &info.verdict;
    match v.completion {
        Completion::Complete => {}
        Completion::Cancelled => eprintln!("AVISO: la recuperación se canceló; el informe lo indica."),
        Completion::Failed => eprintln!("AVISO: la recuperación falló; el informe lo indica."),
        Completion::Incomplete => eprintln!(
            "AVISO: diario sin línea «fin» (ejecución interrumpida): informe marcado como INCOMPLETO."
        ),
    }
    if v.integrity == Integrity::LinesOnly {
        eprintln!(
            "AVISO: el diario no tiene «resumen_sha256» (anterior a esta versión): solo se \
             comprobó el número de líneas."
        );
    }
    v.completion != Completion::Complete || v.integrity != Integrity::Verified
}

fn describe(path: &Path, info: &ReportInfo) {
    println!(
        "{} ({}): {} filas; recuperación {}; integridad del diario {}",
        path.display(),
        info.format.code(),
        info.rows,
        info.verdict.completion.code(),
        info.verdict.integrity.code()
    );
}

/// Genera todos los formatos en `dir` (al final de `recover` o con `report --report-dir`).
pub fn emit_all(
    journal: &Path,
    dir: &Path,
    overwrite: bool,
    opts: &ReportOptions,
    src: Option<&Source>,
) -> Result<bool, (u8, String)> {
    let all = mr_api::report_generate_all(journal, dir, overwrite, opts, src).map_err(|e| {
        let code = if matches!(e, mr_api::ApiError::OutputExists(_)) {
            2
        } else {
            1
        };
        (code, format!("informes: {e}"))
    })?;
    let mut w = false;
    for (p, info) in &all {
        describe(p, info);
        w |= info.verdict.completion != Completion::Complete
            || info.verdict.integrity != Integrity::Verified;
    }
    if let Some((_, i)) = all.first() {
        warn(i);
    }
    Ok(w)
}

/// Ejecuta `report`. Códigos: 0 correcto; 3 si la recuperación no terminó completa o el diario no
/// se pudo verificar entero; 1 si el diario no es válido (truncado, retocado, otra versión); 2 uso.
pub fn run(a: &ReportArgs<'_>) -> Result<(), (u8, String)> {
    let op = |e: &dyn std::fmt::Display| (1u8, e.to_string());
    let usage = |m: &str| (2u8, m.to_string());
    if let Some(l) = a.lookup {
        if a.format.is_some() || a.output.is_some() || a.report_dir.is_some() || a.overwrite {
            return Err(usage(
                "--lookup no se combina con --format, -o, --report-dir ni --overwrite",
            ));
        }
        let (first, count) = parse_lookup(l).map_err(|e| usage(&e))?;
        let r = mr_api::report_lookup_lba(&a.journal, first, count, 1 << 20, &a.options)
            .map_err(|e| op(&e))?;
        if a.json {
            print!("[");
            for (i, h) in r.hits.iter().enumerate() {
                print!(
                    "{}{{\"linea\":{},\"ruta_virtual\":{},\"destino\":{},\"flujo\":{},\
                     \"desplazamiento\":{},\"longitud\":{},\"lba_volumen\":{},\"lba_origen\":{},\
                     \"sectores\":{},\"tramo_no_fiable\":{},\"relleno\":{},\
                     \"lista_truncada\":{}}}",
                    if i > 0 { "," } else { "" },
                    h.line,
                    crate::json_str(&h.virtual_path),
                    h.dest
                        .as_deref()
                        .map_or_else(|| "null".into(), crate::json_str),
                    crate::json_str(&h.stream),
                    h.offset,
                    h.length,
                    h.lba_volume,
                    h.lba_source,
                    h.sectors,
                    h.untrusted_state
                        .as_deref()
                        .map_or_else(|| "null".into(), crate::json_str),
                    h.filled,
                    h.list_truncated
                );
            }
            println!("]");
        } else {
            for h in &r.hits {
                println!(
                    "LBA {}..{} ({} sectores; {}{}): {}{} [línea {}, desplazamiento {}, {} bytes]",
                    h.lba_source,
                    h.lba_source + h.sectors - 1,
                    h.sectors,
                    h.untrusted_state.as_deref().map_or_else(
                        || "datos fiables".to_string(),
                        |st| format!("tramo no fiable {st}")
                    ),
                    if h.filled { ", con relleno" } else { "" },
                    mr_api::mr_report::text::visible(&h.virtual_path),
                    if h.stream.is_empty() {
                        String::new()
                    } else {
                        format!(" (flujo {})", mr_api::mr_report::text::visible(&h.stream))
                    },
                    h.line,
                    h.offset,
                    h.length
                );
            }
            eprintln!(
                "{} extensiones de ficheros en LBA {}..{}",
                r.hits.len(),
                first,
                first.saturating_add(count) - 1
            );
        }
        if r.incomplete_lists {
            eprintln!(
                "AVISO: el diario tiene flujos con la lista de extensiones truncada o sin \
                 extensiones (diario anterior): un sector puede pertenecer a un fichero que no \
                 aparece."
            );
        }
        return Ok(());
    }
    if a.json {
        return Err(usage("report solo admite --json con --lookup"));
    }
    let warn3 = match (&a.report_dir, a.format, &a.output) {
        (Some(dir), None, None) => emit_all(&a.journal, dir, a.overwrite, &a.options, None)?,
        (None, Some(f), Some(out)) => {
            let fmt = parse_format(f).map_err(|e| usage(&e))?;
            let info = mr_api::report_generate(&a.journal, fmt, out, a.overwrite, &a.options, None)
                .map_err(|e| {
                    let code = if matches!(e, mr_api::ApiError::OutputExists(_)) {
                        2
                    } else {
                        1
                    };
                    (code, e.to_string())
                })?;
            describe(out, &info);
            warn(&info)
        }
        _ => {
            return Err(usage(
                "report necesita --format F -o SALIDA, --report-dir DIR o --lookup LBA[+N]",
            ))
        }
    };
    if warn3 {
        return Err((
            3,
            "informe generado, pero la recuperación no terminó completa o el diario no se pudo \
             verificar entero (ver el informe)"
                .into(),
        ));
    }
    Ok(())
}
