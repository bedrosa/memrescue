//! `raw-scan`: búsqueda RAW por firmas (#84, `docs/formatos/raw.md`) que lista lo encontrado y,
//! con `--export DIR`, lo exporta a una carpeta validada (nunca el origen ni algo dentro de él).
//!
//! Las opciones propias se separan aquí y el resto (imagen y ORIGEN) pasa por el analizador común
//! de `main.rs`, de modo que `--partition`, `--range`, `--found`, `--split`... funcionan igual que
//! en los demás comandos.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use mr_api::mr_raw::{Category, Finding, Granularity, ScanOptions, ScanReport, ScanStatus};
use mr_api::task::TaskState;
use mr_api::{RawExportOptions, RawExportStatus, RawExportSummary};

const HELP: &str = "\
memrescue-cli raw-scan <imagen> [--mode sector|byte|cluster:TAMAÑO[:ORIGEN]] [--types LISTA]
                       [--categories LISTA] [--signatures F]... [--embedded] [--keep-invalid]
                       [--max-results N] [--retries N] [--export DIR] [--json] [ORIGEN]";

struct RawArgs {
    mode: Granularity,
    types: Vec<String>,
    categories: Vec<Category>,
    signatures: Vec<PathBuf>,
    embedded: bool,
    keep_invalid: bool,
    max_results: Option<usize>,
    retries: Option<u32>,
    export: Option<PathBuf>,
    json: bool,
}

fn parse_mode(v: &str) -> Result<Granularity, String> {
    match v {
        "sector" => Ok(Granularity::Sector),
        "byte" => Ok(Granularity::Byte),
        _ => {
            let rest = v.strip_prefix("cluster:").ok_or_else(|| {
                format!("--mode debe ser sector, byte o cluster:TAMAÑO[:ORIGEN], no {v}")
            })?;
            let mut it = rest.split(':');
            let num = |x: Option<&str>| -> Result<u64, String> {
                x.unwrap_or("0")
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| format!("valor no válido en --mode {v}"))
            };
            let size = num(it.next())?;
            let origin = num(it.next())?;
            if it.next().is_some() || size == 0 {
                return Err(format!("--mode cluster:TAMAÑO[:ORIGEN] no válido: {v}"));
            }
            Ok(Granularity::Cluster { size, origin })
        }
    }
}

/// Separa las opciones de `raw-scan` del resto.
fn split_args(args: Vec<String>) -> Result<(RawArgs, Vec<String>), String> {
    let mut a = RawArgs {
        mode: Granularity::Sector,
        types: Vec::new(),
        categories: Vec::new(),
        signatures: Vec::new(),
        embedded: false,
        keep_invalid: false,
        max_results: None,
        retries: None,
        export: None,
        json: false,
    };
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(s) = it.next() {
        let mut val = |name: &str| it.next().ok_or(format!("falta el valor de {name}"));
        match s.as_str() {
            "--mode" => a.mode = parse_mode(&val("--mode")?)?,
            "--types" => {
                a.types = val("--types")?
                    .split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            }
            "--categories" => {
                for c in val("--categories")?
                    .split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                {
                    a.categories.push(Category::parse(c).ok_or_else(|| {
                        let all: Vec<&str> = Category::ALL.iter().map(|c| c.name()).collect();
                        format!("categoría desconocida {c} (se admiten {})", all.join(", "))
                    })?);
                }
            }
            "--signatures" => a.signatures.push(val("--signatures")?.into()),
            "--embedded" => a.embedded = true,
            "--keep-invalid" => a.keep_invalid = true,
            "--max-results" => {
                let n: usize = val("--max-results")?
                    .parse()
                    .map_err(|_| "valor no válido para --max-results".to_string())?;
                if n == 0 {
                    return Err("--max-results debe ser mayor que 0".into());
                }
                a.max_results = Some(n);
            }
            "--retries" => {
                let n: u32 = val("--retries")?
                    .parse()
                    .map_err(|_| "valor no válido para --retries".to_string())?;
                if n > mr_io::resilient::MAX_RETRIES {
                    return Err(format!(
                        "--retries debe estar entre 0 y {}",
                        mr_io::resilient::MAX_RETRIES
                    ));
                }
                a.retries = Some(n);
            }
            "--export" => a.export = Some(val("--export")?.into()),
            "--json" => a.json = true,
            _ => rest.push(s),
        }
    }
    Ok((a, rest))
}

fn finding_json(f: &Finding) -> String {
    let opt = |v: Option<u64>| v.map_or("null".to_string(), |x| x.to_string());
    let anomalies: Vec<String> = f.anomalies().iter().map(|x| crate::json_str(x)).collect();
    format!(
        "{{\"offset\":{},\"length\":{},\"type\":{},\"extension\":{},\"category\":{},\"reliable\":{},\"size_source\":{},\"end_verified\":{},\"mark\":{},\"probably_fragmented\":{},\"broken_at\":{},\"broken_reason\":{},\"unreadable_at\":{},\"untrusted_bytes\":{},\"data_state\":{},\"parent\":{},\"anomalies\":[{}],\"name\":{}}}",
        f.offset,
        f.length,
        crate::json_str(&f.type_id),
        crate::json_str(&f.extension),
        crate::json_str(f.category.name()),
        f.reliable,
        crate::json_str(f.size_source.name()),
        f.end_verified,
        crate::json_str(f.mark.name()),
        f.probably_fragmented,
        opt(f.broken_at),
        f.broken_reason
            .as_deref()
            .map_or("null".to_string(), crate::json_str),
        opt(f.unreadable_at),
        f.untrusted_bytes,
        crate::json_str(f.data_state.name()),
        opt(f.parent),
        anomalies.join(","),
        crate::json_str(&f.name),
    )
}

fn export_json(s: &RawExportSummary) -> String {
    let files: Vec<String> = s
        .files
        .iter()
        .map(|f| {
            let (status, error) = match &f.status {
                RawExportStatus::Written => ("written", "null".to_string()),
                RawExportStatus::Exists => ("exists", "null".to_string()),
                RawExportStatus::Error(e) => ("error", crate::json_str(e)),
            };
            format!(
                "{{\"offset\":{},\"path\":{},\"status\":{},\"error\":{},\"bytes\":{},\"untrusted_bytes\":{},\"sha256\":{},\"hash_scope\":{}}}",
                f.offset,
                crate::json_str(&f.path.display().to_string()),
                crate::json_str(status),
                error,
                f.bytes,
                f.untrusted_bytes,
                crate::json_str(&f.sha256),
                crate::json_str(f.hash_scope)
            )
        })
        .collect();
    format!(
        "{{\"destination\":{},\"cancelled\":{},\"files\":[{}]}}",
        crate::json_str(&s.destination),
        s.cancelled,
        files.join(",")
    )
}

fn print_text(r: &ScanReport) {
    let st = &r.stats;
    println!(
        "Barrido: {} ({} de {} bytes, granularidad {})",
        r.status.name(),
        st.bytes_scanned,
        st.area_bytes,
        r.granularity.name()
    );
    println!(
        "Aciertos: {} ({} rechazados por el validador, {} dentro de otro resultado, {} sin confirmar por sectores ilegibles); inicios no verificables: {}; sectores no fiables: {}",
        st.hits,
        st.rejected,
        st.inside_other,
        st.unverifiable_hits,
        st.unverifiable_starts,
        st.untrusted_sectors
    );
    if r.findings.is_empty() {
        println!("(ningún fichero encontrado)");
        return;
    }
    println!(
        "{:>4}  {:>14}  {:>12}  {:<6} {:<18} {:<16} {:<15} {:<22} Nombre / anomalías",
        "N", "Desplazamiento", "Longitud", "Ext", "Categoría", "Marca", "Tamaño por", "Datos"
    );
    for (i, f) in r.findings.iter().enumerate() {
        let an = f.anomalies();
        println!(
            "{:>4}  {:>14}  {:>12}  {:<6} {:<18} {:<16} {:<15} {:<22} {}{}",
            i + 1,
            f.offset,
            f.length,
            f.extension,
            f.category.name(),
            f.mark.name(),
            f.size_source.name(),
            f.data_state.name(),
            f.name,
            if an.is_empty() {
                String::new()
            } else {
                format!(" [{}]", an.join(", "))
            }
        );
    }
}

/// Ejecuta `raw-scan`. Errores: (2, uso) o (1, operación); código 3 si hay sectores no fiables o
/// algún resultado no es íntegro, si la exportación escribió relleno o si el barrido se detuvo en el
/// máximo de resultados.
pub fn run(args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: String| (2u8, format!("{m}\n\n{HELP}"));
    let op = |e: &dyn std::fmt::Display| (1u8, e.to_string());
    let (ra, rest) = split_args(args).map_err(usage)?;
    let a = crate::parse(rest.into_iter()).map_err(usage)?;
    let [p] = a.positional.as_slice() else {
        return Err(usage("raw-scan necesita exactamente la imagen".into()));
    };
    if a.partition.is_some() && a.range.is_some() {
        return Err(usage("--partition y --range no se pueden combinar".into()));
    }
    if a.found.is_some() && (a.partition.is_some() || a.range.is_some()) {
        return Err(usage(
            "--found no se puede combinar con --partition ni con --range".into(),
        ));
    }
    let (lib, notes) = mr_api::raw_library(&ra.signatures).map_err(|e| op(&e))?;
    for n in &notes {
        eprintln!(
            "{}: {n}",
            if n.is_warning() {
                "AVISO"
            } else {
                "FIRMA DESCARTADA"
            }
        );
    }
    let lib = lib.select(&ra.types, &ra.categories).map_err(usage)?;
    let src = crate::open_src(&a, p).map_err(|e| op(&e))?;
    let mut opts = ScanOptions {
        granularity: ra.mode,
        embedded: ra.embedded,
        keep_invalid: ra.keep_invalid,
        ..ScanOptions::default()
    };
    if let Some(n) = ra.max_results {
        opts.max_findings = n;
    }
    if let Some(n) = ra.retries {
        opts.read_policy.retries = n;
    }
    let task = mr_api::start_raw_scan_task(Arc::clone(&src), lib, opts).map_err(|e| op(&e))?;
    while task.state() == TaskState::Running {
        let (d, t) = task.progress();
        if t > 0 && !ra.json {
            eprint!("\r{d}/{t} bytes");
        }
        thread::sleep(Duration::from_millis(100));
    }
    if !ra.json {
        eprintln!();
    }
    let r = task.wait().map_err(|e| op(&e))?;
    let export = match &ra.export {
        None => None,
        Some(dir) => {
            let t = mr_api::start_raw_export_task(
                Arc::clone(&src),
                r.findings.clone(),
                RawExportOptions::new(dir),
            )
            .map_err(|e| op(&e))?;
            Some(t.wait().map_err(|e| op(&e))?)
        }
    };
    if ra.json {
        let st = &r.stats;
        let findings: Vec<String> = r.findings.iter().map(finding_json).collect();
        println!(
            "{{\"status\":{},\"granularity\":{},\"stats\":{{\"area_bytes\":{},\"bytes_scanned\":{},\"hits\":{},\"rejected\":{},\"inside_other\":{},\"unverifiable_hits\":{},\"not_sized\":{},\"unverifiable_starts\":{},\"untrusted_matches\":{},\"untrusted_sectors\":{},\"untrusted_map_truncated\":{},\"forced\":{}}},\"findings\":[{}],\"export\":{}}}",
            crate::json_str(r.status.name()),
            crate::json_str(r.granularity.name()),
            st.area_bytes,
            st.bytes_scanned,
            st.hits,
            st.rejected,
            st.inside_other,
            st.unverifiable_hits,
            st.not_sized,
            st.unverifiable_starts,
            st.untrusted_matches,
            st.untrusted_sectors,
            st.untrusted_map_truncated,
            st.forced,
            findings.join(","),
            export.as_ref().map_or("null".to_string(), export_json)
        );
    } else {
        print_text(&r);
        if let Some(s) = &export {
            println!(
                "Exportación a {}: {} escritos, {} ya existían (no se sustituyen), {} errores{}",
                s.destination,
                s.count(&RawExportStatus::Written),
                s.count(&RawExportStatus::Exists),
                s.errors(),
                if s.cancelled { " (cancelada)" } else { "" }
            );
            for f in &s.files {
                match &f.status {
                    RawExportStatus::Written if f.untrusted_bytes > 0 => println!(
                        "  {}: {} bytes no fiables escritos con relleno (ver .mrbad)",
                        f.path.display(),
                        f.untrusted_bytes
                    ),
                    RawExportStatus::Error(e) => println!("  ERROR {}: {e}", f.path.display()),
                    _ => {}
                }
            }
        }
    }
    if let Some(s) = &export {
        if s.errors() > 0 {
            return Err((1, format!("{} errores al exportar", s.errors())));
        }
    }
    match r.status {
        ScanStatus::Cancelled => return Err((1, "barrido cancelado".into())),
        ScanStatus::LimitReached => eprintln!(
            "AVISO: se alcanzó el máximo de resultados; el barrido se detuvo (use --max-results)"
        ),
        ScanStatus::Complete => {}
    }
    match doubtful(&r, export.as_ref()) {
        Some(m) => Err((3, m)),
        None => Ok(()),
    }
}

/// Motivo del código de salida 3, si lo hay.
fn doubtful(r: &ScanReport, export: Option<&RawExportSummary>) -> Option<String> {
    let not_integro = r
        .findings
        .iter()
        .any(|f| f.data_state != mr_api::mr_raw::DataState::Integro);
    if r.stats.untrusted_sectors > 0 || not_integro {
        return Some(
            "hay sectores no fiables o resultados que no son íntegros (ver la columna Datos)"
                .into(),
        );
    }
    if let Some(n) = export
        .map(RawExportSummary::with_untrusted)
        .filter(|n| *n > 0)
    {
        return Some(format!(
            "{n} ficheros exportados llevan relleno: hay sectores que no se pudieron leer al exportar (ver los .mrbad)"
        ));
    }
    if r.status == ScanStatus::LimitReached {
        return Some("el barrido se detuvo en el máximo de resultados: origen sin terminar".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_api::RawExported;

    #[test]
    fn fill_written_only_by_the_export_and_a_partial_scan_are_doubtful() {
        let mut r = ScanReport {
            status: ScanStatus::Complete,
            granularity: Granularity::Sector,
            findings: Vec::new(),
            stats: Default::default(),
        };
        let mut s = RawExportSummary {
            destination: "d".into(),
            files: vec![RawExported {
                offset: 0,
                path: "f".into(),
                status: RawExportStatus::Written,
                bytes: 1024,
                untrusted_bytes: 0,
                sha256: String::new(),
                hash_scope: "contenido",
            }],
            cancelled: false,
        };
        assert_eq!(doubtful(&r, None), None);
        assert_eq!(doubtful(&r, Some(&s)), None);
        // El barrido leyó todo; un sector falló solo al releerlo para exportar.
        s.files[0].untrusted_bytes = 512;
        assert!(doubtful(&r, Some(&s)).is_some());
        // Barrido detenido en el máximo de resultados: no se vio todo el origen.
        r.status = ScanStatus::LimitReached;
        assert!(doubtful(&r, None).is_some());
    }
}
