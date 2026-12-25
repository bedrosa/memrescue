//! `changes`: cambios diferidos sobre una imagen (#101, ADR-045, `docs/formatos/cambios.md`).
//!
//! Cada orden carga el fichero de cambios indicado con `--changes` (o lo crea, en `write`),
//! aplica la operación y, si la operación modifica el conjunto de cambios, lo vuelve a guardar en
//! el mismo fichero. La imagen nunca se escribe. Las órdenes que modifican algo o escriben un
//! fichero necesitan `--allow-changes`, que desactiva el modo de solo lectura solo para esa
//! orden.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use mr_api::mr_changes::{CombinedState, ExportOptions, Limits, MAX_WRITE_BYTES};
use mr_api::task::TaskState;
use mr_api::ChangeSession;
use mr_io::resilient::{OnError, ReadPolicy};
use mr_io::SectorState;

use super::{hexdump, json_str, open_src, parse, Args, USAGE};

#[derive(Default)]
struct Own {
    changes: Option<PathBuf>,
    allow: bool,
    offset: Option<u64>,
    hex: Option<String>,
    data: Option<PathBuf>,
    label: Option<String>,
    name: Option<String>,
    steps: Option<usize>,
    from: Option<usize>,
    to: Option<usize>,
    spill_dir: Option<PathBuf>,
}

const SUBCOMMANDS: [&str; 11] = [
    "show", "read", "diff", "write", "undo", "redo", "point", "restore", "flatten", "discard",
    "export",
];

fn label(s: CombinedState) -> &'static str {
    match s {
        CombinedState::Modified => "MODIFICADO",
        CombinedState::ModifiedOverFill(_) => "MODIFICADO EN PARTE SOBRE SECTOR NO FIABLE",
        CombinedState::Source(SectorState::Read) => "sin cambios, leído",
        CombinedState::Source(SectorState::Recovered) => "sin cambios, recuperado tras reintentos",
        CombinedState::Source(SectorState::Unreadable) => "sin cambios, ILEGIBLE",
        CombinedState::Source(SectorState::Skipped) => "sin cambios, SALTADO",
        CombinedState::Source(SectorState::Sparse) => "sin cambios, disperso",
    }
}

fn parse_hex(s: &str) -> Result<Vec<u8>, String> {
    let t: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    if t.is_empty() || !t.len().is_multiple_of(2) || !t.iter().all(u8::is_ascii_hexdigit) {
        return Err("--hex necesita un número par de dígitos hexadecimales".into());
    }
    Ok(t.chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap_or("00"), 16).unwrap_or(0))
        .collect())
}

/// Ejecuta `changes <orden> ...`. Errores: (2, uso), (1, operación); 3 si lo leído o exportado
/// contiene sectores no fiables.
pub fn run(args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, format!("{m}\n\n{USAGE}"));
    let op = |e: &dyn std::fmt::Display| (1u8, e.to_string());
    let mut it = args.into_iter();
    let sub = it
        .next()
        .ok_or_else(|| usage("changes necesita una orden"))?;
    if !SUBCOMMANDS.contains(&sub.as_str()) {
        return Err(usage(&format!("orden de changes desconocida: {sub}")));
    }
    let mut own = Own::default();
    let mut rest = Vec::new();
    while let Some(s) = it.next() {
        let mut val = |name: &str| {
            it.next()
                .ok_or_else(|| usage(&format!("falta el valor de {name}")))
        };
        let num = |v: String, name: &str| {
            v.parse::<u64>()
                .map_err(|_| usage(&format!("valor no válido para {name}: {v}")))
        };
        match s.as_str() {
            "--changes" => own.changes = Some(val("--changes")?.into()),
            "--allow-changes" => own.allow = true,
            "--offset" => own.offset = Some(num(val("--offset")?, "--offset")?),
            "--hex" => own.hex = Some(val("--hex")?),
            "--data" => own.data = Some(val("--data")?.into()),
            "--label" => own.label = Some(val("--label")?),
            "--name" => own.name = Some(val("--name")?),
            "--steps" => own.steps = Some(num(val("--steps")?, "--steps")? as usize),
            "--from-step" => own.from = Some(num(val("--from-step")?, "--from-step")? as usize),
            "--to-step" => own.to = Some(num(val("--to-step")?, "--to-step")? as usize),
            "--spill-dir" => own.spill_dir = Some(val("--spill-dir")?.into()),
            _ => rest.push(s),
        }
    }
    let a = parse(rest.into_iter()).map_err(|e| usage(&e))?;
    let image = match a.positional.as_slice() {
        [p] => p.clone(),
        _ => return Err(usage("changes necesita exactamente una imagen")),
    };
    let cs = own
        .changes
        .clone()
        .ok_or_else(|| usage("falta --changes FICHERO"))?;
    let s = sub.as_str();
    let modifies = !matches!(s, "show" | "read" | "diff");
    if modifies && !own.allow {
        return Err(usage(&format!(
            "changes {s} modifica el conjunto de cambios o escribe un fichero y el modo de solo \
             lectura está activado: confírmelo con --allow-changes"
        )));
    }
    if !modifies && own.allow {
        return Err(usage(&format!(
            "changes {s} no admite --allow-changes (solo lee)"
        )));
    }
    if (a.lba.is_some() || a.count != 1) && !matches!(s, "read" | "write") {
        return Err(usage("--lba y --count solo se aplican a read y write"));
    }
    if (own.offset.is_some() || own.hex.is_some() || own.data.is_some()) && s != "write" {
        return Err(usage("--offset, --hex y --data solo se aplican a write"));
    }
    if own.name.is_some() && !matches!(s, "point" | "restore") {
        return Err(usage("--name solo se aplica a point y restore"));
    }
    if own.label.is_some() && !matches!(s, "write" | "flatten") {
        return Err(usage("--label solo se aplica a write y flatten"));
    }
    if own.steps.is_some() && !matches!(s, "undo" | "redo") {
        return Err(usage("--steps solo se aplica a undo y redo"));
    }
    if (own.from.is_some() || own.to.is_some()) && s != "diff" {
        return Err(usage("--from-step y --to-step solo se aplican a diff"));
    }
    if own.from.is_some() != own.to.is_some() {
        return Err(usage("--from-step y --to-step van juntos"));
    }
    if a.output.is_some() != (s == "export") {
        return Err(usage(
            "changes export necesita -o SALIDA (y solo export lo admite)",
        ));
    }
    if a.overwrite || a.stream.is_some() || a.record.is_some() || a.save_backup.is_some() {
        return Err(usage("opción no admitida por changes"));
    }
    if a.json && !matches!(s, "show" | "diff") {
        return Err(usage("--json solo se aplica a changes show y diff"));
    }
    if has_read_options(&a) && !matches!(s, "read" | "diff" | "export") {
        return Err(usage(
            "las opciones de lectura del origen solo se aplican a read, diff y export",
        ));
    }
    if a.retries > 100 {
        return Err(usage("--retries debe estar entre 0 y 100"));
    }
    if a.read_back && a.jump == 0 {
        return Err(usage("--read-back requiere --jump N (N > 0)"));
    }
    // Datos de write, antes de abrir nada.
    let payload = if s == "write" {
        let d = match (&own.hex, &own.data) {
            (Some(h), None) => parse_hex(h).map_err(|e| usage(&e))?,
            (None, Some(p)) => {
                let len = std::fs::metadata(p).map_err(|e| op(&e))?.len();
                if len == 0 || len > MAX_WRITE_BYTES as u64 {
                    return Err(usage(&format!(
                        "--data debe tener entre 1 y {MAX_WRITE_BYTES} bytes"
                    )));
                }
                std::fs::read(p).map_err(|e| op(&e))?
            }
            _ => {
                return Err(usage(
                    "write necesita --hex BYTES o --data FICHERO (uno de los dos)",
                ))
            }
        };
        if own.offset.is_some() == a.lba.is_some() {
            return Err(usage(
                "write necesita --offset N o --lba N (uno de los dos)",
            ));
        }
        Some(d)
    } else {
        None
    };
    if matches!(s, "point" | "restore") && own.name.is_none() {
        return Err(usage(&format!("changes {s} necesita --name NOMBRE")));
    }
    if own.allow {
        mr_api::set_read_only_mode(false);
    }
    let src = open_src(&a, &image).map_err(|e| op(&e))?;
    let limits = Limits {
        spill_dir: own.spill_dir.clone(),
        ..Limits::default()
    };
    let session: Arc<ChangeSession> = if cs.exists() {
        mr_api::changes_load(&src, &cs, limits).map_err(|e| op(&e))?
    } else if s == "write" {
        mr_api::changes_new(&src, limits).map_err(|e| op(&e))?
    } else {
        return Err((
            1,
            format!("no existe el fichero de cambios {}", cs.display()),
        ));
    };
    let policy = read_policy(&a);
    mr_io::resilient::validate_fill_patterns(policy.bad_fill, policy.skip_fill)
        .map_err(|e| usage(&e.to_string()))?;
    let ss = u64::from(src.info().sector_size);
    match s {
        "show" => show(&session, a.json),
        "read" => {
            let lba = a.lba.ok_or_else(|| usage("falta --lba"))?;
            if a.count == 0 || a.count > 256 {
                return Err(usage("--count debe estar entre 1 y 256"));
            }
            let (data, states) = session
                .layer()
                .read_mapped(lba, a.count, &policy)
                .map_err(|e| op(&e))?;
            let mut untrusted = 0u64;
            for (i, (sector, st)) in data.chunks(ss as usize).zip(&states).enumerate() {
                let l = lba + i as u64;
                println!("== LBA {l} (desplazamiento {}) [{}]", l * ss, label(*st));
                if !st.is_trustworthy() {
                    untrusted += 1;
                    println!("!! NO FIABLE: contiene un patrón de relleno, NO datos del origen");
                }
                hexdump(l * ss, sector);
            }
            if untrusted > 0 {
                return Err((3, format!("{untrusted} sectores no fiables")));
            }
        }
        "diff" => diff(&session, &own, &policy, a.json).map_err(|e| op(&e))?,
        _ => {
            mutate(&session, s, &own, &a, payload, ss).map_err(|e| op(&e))?;
            if s == "export" {
                let out = a.output.clone().unwrap_or_default();
                return export(&session, out, policy);
            }
            let rep = mr_api::changes_save(&session, &cs, true).map_err(|e| op(&e))?;
            let sum = session.layer().summary();
            println!(
                "Guardado {} ({} bytes): {} sectores modificados, posición {} de {}",
                rep.path.display(),
                rep.bytes,
                sum.modified_sectors,
                sum.position,
                sum.steps
            );
        }
    }
    Ok(())
}

/// `true` si se dio alguna opción de lectura del origen (distinta de su valor por defecto).
fn has_read_options(a: &Args) -> bool {
    a.retries != ReadPolicy::default().retries
        || a.jump != 0
        || a.read_back
        || a.bad_fill.is_some()
        || a.skip_fill.is_some()
        || !a.skip_codes.is_empty()
        || a.ignore_errors
}

/// Política de lectura del origen con las opciones comunes de la línea de órdenes.
fn read_policy(a: &Args) -> ReadPolicy {
    let d = ReadPolicy::default();
    ReadPolicy {
        retries: a.retries,
        on_error: OnError::FillAndContinue,
        bad_fill: a.bad_fill.unwrap_or(d.bad_fill),
        skip_fill: a.skip_fill.unwrap_or(d.skip_fill),
        jump_sectors: a.jump,
        read_back: a.read_back,
        skip_error_codes: a.skip_codes.clone(),
        ignore_all_errors: a.ignore_errors,
        ..d
    }
}

fn mutate(
    session: &ChangeSession,
    s: &str,
    own: &Own,
    a: &Args,
    payload: Option<Vec<u8>>,
    ss: u64,
) -> Result<(), String> {
    let mut l = session.layer_mut();
    let e = |e: mr_api::mr_changes::ChangeError| e.to_string();
    match s {
        "write" => {
            let off = match (own.offset, a.lba) {
                (Some(o), _) => o,
                (None, Some(lba)) => lba.checked_mul(ss).ok_or("LBA fuera del origen")?,
                _ => unreachable!("validado"),
            };
            let label = own.label.clone().unwrap_or_else(|| "cli".into());
            l.write(off, &payload.unwrap_or_default(), &label)
                .map_err(e)?;
        }
        "undo" | "redo" => {
            let n = own.steps.unwrap_or(1);
            let mut done = 0;
            for _ in 0..n {
                let did = if s == "undo" { l.undo() } else { l.redo() }.map_err(e)?;
                if !did {
                    break;
                }
                done += 1;
            }
            println!("{done} pasos ({s})");
        }
        "point" => l
            .create_restore_point(own.name.as_deref().unwrap_or_default())
            .map_err(e)?,
        "restore" => l
            .restore(own.name.as_deref().unwrap_or_default())
            .map_err(e)?,
        "flatten" => l
            .flatten(own.label.as_deref().unwrap_or("consolidado"))
            .map_err(e)?,
        "discard" => l.discard().map_err(e)?,
        _ => {}
    }
    Ok(())
}

fn show(session: &ChangeSession, json: bool) {
    let l = session.layer();
    let sum = l.summary();
    let hist = l.history();
    let runs = l.modified_runs();
    if json {
        let steps: Vec<String> = hist
            .iter()
            .map(|h| {
                format!(
                    r#"{{"label":{},"sectors":{},"first_lba":{},"last_lba":{},"applied":{}}}"#,
                    json_str(&h.label),
                    h.sectors,
                    h.first_lba,
                    h.last_lba,
                    h.applied
                )
            })
            .collect();
        let points: Vec<String> = l
            .restore_points()
            .iter()
            .map(|p| {
                format!(
                    r#"{{"name":{},"position":{}}}"#,
                    json_str(&p.name),
                    p.position
                )
            })
            .collect();
        let r: Vec<String> = runs.iter().map(|(s, n)| format!("[{s},{n}]")).collect();
        println!(
            r#"{{"read_only":{},"modified_sectors":{},"partial_sectors":{},"position":{},"steps":[{}],"restore_points":[{}],"modified_runs":[{}]}}"#,
            mr_api::read_only_mode(),
            sum.modified_sectors,
            sum.partial_sectors,
            sum.position,
            steps.join(","),
            points.join(","),
            r.join(",")
        );
        return;
    }
    println!(
        "Modo de solo lectura: {}",
        if mr_api::read_only_mode() {
            "activado"
        } else {
            "desactivado"
        }
    );
    println!(
        "Sectores modificados: {} ({} escritos en parte); posición {} de {} pasos",
        sum.modified_sectors, sum.partial_sectors, sum.position, sum.steps
    );
    for (i, h) in hist.iter().enumerate() {
        println!(
            "  {} {:>4}  {}  {} sectores (LBA {}..={})",
            if h.applied { "*" } else { " " },
            i + 1,
            h.label,
            h.sectors,
            h.first_lba,
            h.last_lba
        );
    }
    for p in l.restore_points() {
        println!(
            "Punto de restauración «{}» en la posición {}",
            p.name, p.position
        );
    }
    for (s, n) in runs {
        println!("Modificado: LBA {s} ({n} sectores)");
    }
}

fn diff(
    session: &ChangeSession,
    own: &Own,
    policy: &ReadPolicy,
    json: bool,
) -> Result<(), mr_api::mr_changes::ChangeError> {
    let l = session.layer();
    if let (Some(f), Some(t)) = (own.from, own.to) {
        let runs = l.diff(f, t)?;
        if json {
            let r: Vec<String> = runs.iter().map(|(s, n)| format!("[{s},{n}]")).collect();
            println!(r#"{{"from":{f},"to":{t},"runs":[{}]}}"#, r.join(","));
        } else {
            for (s, n) in runs {
                println!("Distinto entre {f} y {t}: LBA {s} ({n} sectores)");
            }
        }
        return Ok(());
    }
    let c = l.compare_with_source(policy)?;
    if json {
        let r: Vec<String> = c
            .iter()
            .map(|r| {
                format!(
                    r#"{{"lba":{},"count":{},"bytes_written":{},"bytes_changed":{},"partial_sectors":{},"untrusted_source_sectors":{}}}"#,
                    r.lba, r.count, r.bytes_written, r.bytes_changed, r.partial_sectors,
                    r.untrusted_source_sectors
                )
            })
            .collect();
        println!("[{}]", r.join(","));
    } else {
        for r in c {
            println!(
                "LBA {} ({} sectores): {} bytes escritos, {} distintos del origen{}",
                r.lba,
                r.count,
                r.bytes_written,
                r.bytes_changed,
                if r.untrusted_source_sectors > 0 {
                    format!(
                        "; {} sectores con el original no fiable (no comparables)",
                        r.untrusted_source_sectors
                    )
                } else {
                    String::new()
                }
            );
        }
    }
    Ok(())
}

fn export(
    session: &Arc<ChangeSession>,
    out: PathBuf,
    policy: ReadPolicy,
) -> Result<(), (u8, String)> {
    let t = mr_api::start_changes_export_task(
        Arc::clone(session),
        out.clone(),
        ExportOptions { policy },
    )
    .map_err(|e| (1u8, e.to_string()))?;
    while t.state() == TaskState::Running {
        thread::sleep(Duration::from_millis(50));
    }
    let r = t.wait().map_err(|e| (1u8, e.to_string()))?;
    println!(
        "Exportada {} ({} bytes, SHA-256 {}): {} sectores modificados",
        out.display(),
        r.bytes,
        r.sha256,
        r.modified
    );
    if r.all_trustworthy() {
        return Ok(());
    }
    for (s, n, st) in &r.untrusted_runs {
        eprintln!("NO FIABLE: LBA {s} ({n} sectores): {}", label(*st));
    }
    if r.trailing_untrusted {
        eprintln!("NO FIABLE: bytes finales que no completan un sector");
    }
    Err((
        3,
        format!(
            "{} sectores no fiables en la imagen exportada (patrón de relleno)",
            r.modified_over_fill + r.source_untrusted
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_options_reach_the_source_policy() {
        let args = |v: &[&str]| {
            parse(
                v.iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .into_iter(),
            )
        };
        let none = args(&["x.img"]).unwrap();
        assert!(!has_read_options(&none));
        let a = args(&[
            "x.img",
            "--retries",
            "5",
            "--jump",
            "8",
            "--read-back",
            "--bad-fill",
            "DEADBEEF",
            "--skip-codes",
            "23",
        ])
        .unwrap();
        assert!(has_read_options(&a));
        let p = read_policy(&a);
        assert_eq!((p.retries, p.jump_sectors, p.read_back), (5, 8, true));
        assert_eq!(Some(p.bad_fill), a.bad_fill);
        assert_eq!(p.skip_error_codes, vec![23]);
        assert_eq!(p.on_error, OnError::FillAndContinue);
    }
}
