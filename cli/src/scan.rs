//! `scan` y `scan-results`: escaneo completo (#83, `docs/formatos/escaneo.md`) con base de escaneo
//! persistente, pausa por número de tramos, continuación de un escaneo pausado o interrumpido y
//! lista de candidatos de volumen con indicadores, enlaces y confianza.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use mr_api::mr_part::search::Check;
use mr_api::mr_scan::{Candidate, CandidateOptions, Counters, ScanMode, ScanStatus};
use mr_api::task::TaskState;
use mr_api::{ScanRequest, Source};

/// Opciones propias de `scan` y `scan-results` (se extraen antes del análisis común).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanArgs {
    pub resume: Option<i64>,
    pub mode: Option<ScanMode>,
    pub chunk_kib: Option<u64>,
    pub pause_after: Option<u64>,
    pub max_links: Option<u64>,
    pub job: Option<i64>,
}

fn value<T: std::str::FromStr>(
    it: &mut std::vec::IntoIter<String>,
    name: &str,
) -> Result<T, String> {
    let v = it.next().ok_or(format!("falta el valor de {name}"))?;
    v.parse()
        .map_err(|_| format!("valor no válido para {name}: {v}"))
}

/// Separa las opciones de `scan`/`scan-results` del resto de argumentos.
pub fn take_args(cmd: &str, args: Vec<String>) -> Result<(Vec<String>, ScanArgs), String> {
    let mut rest = Vec::new();
    let mut s = ScanArgs::default();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--resume" => s.resume = Some(value(&mut it, "--resume")?),
            "--mode" => {
                let m: String = value(&mut it, "--mode")?;
                s.mode = Some(
                    ScanMode::from_code(&m)
                        .ok_or(format!("--mode debe ser jump o linear, no {m}"))?,
                );
            }
            "--chunk-kib" => s.chunk_kib = Some(value(&mut it, "--chunk-kib")?),
            "--pause-after" => s.pause_after = Some(value(&mut it, "--pause-after")?),
            "--max-links" => s.max_links = Some(value(&mut it, "--max-links")?),
            "--job" => s.job = Some(value(&mut it, "--job")?),
            _ => rest.push(a),
        }
    }
    let scan_only = s.resume.is_some()
        || s.mode.is_some()
        || s.chunk_kib.is_some()
        || s.pause_after.is_some()
        || s.max_links.is_some();
    if cmd == "scan-results" && scan_only {
        return Err(
            "--resume, --mode, --chunk-kib, --pause-after y --max-links solo se aplican a scan"
                .into(),
        );
    }
    if cmd == "scan" && s.job.is_some() {
        return Err("--job solo se aplica a scan-results (para continuar: --resume N)".into());
    }
    if s.resume.is_some() && (s.mode.is_some() || s.chunk_kib.is_some()) {
        return Err(
            "--mode y --chunk-kib no se aplican al continuar (se usan los del escaneo guardado)"
                .into(),
        );
    }
    if s.pause_after == Some(0) {
        return Err("--pause-after debe ser mayor que 0".into());
    }
    if s.max_links
        .is_some_and(|n| n == 0 || n > mr_api::mr_scan::candidates::LIMIT_MAX_LINKS)
    {
        return Err("--max-links debe estar entre 1 y 65536".into());
    }
    if s.chunk_kib.is_some_and(|k| k == 0 || k > 32 * 1024) {
        return Err("--chunk-kib debe estar entre 1 y 32768".into());
    }
    Ok((rest, s))
}

fn check_name(c: Check) -> &'static str {
    c.code()
}

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or("null".into(), |x| x.to_string())
}

fn candidate_json(c: &Candidate, ss: u32) -> String {
    let i = &c.indicators;
    let links: Vec<String> = c
        .links
        .iter()
        .map(|l| {
            format!(
                "{{\"kind\":{},\"correct\":{},\"checked\":{}}}",
                json_str(&l.kind),
                l.correct,
                l.checked
            )
        })
        .collect();
    let list = |v: Vec<String>| v.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",");
    format!(
        "{{\"ordinal\":{},\"fs\":{},\"confidence\":{},\"reasons\":[{}],\"serial\":{},\"start_byte\":{},\"start_lba\":{},\"size_bytes\":{},\"size_estimated\":{},\"sector_size\":{},\"cluster_size\":{},\"record_size\":{},\"mft_byte\":{},\"version_of\":{},\"score\":{},\"indicators\":{},\"checks\":{{\"primary\":\"{}\",\"backup\":\"{}\",\"mft\":\"{}\",\"mirror\":\"{}\",\"root\":\"{}\",\"geometry_without_boot\":\"{}\"}},\"links\":[{}],\"links_correct\":{},\"links_checked\":{},\"min_used_bytes\":{},\"coverage_ppm\":{},\"own_records\":{},\"damaged_records\":{},\"references\":[{}]}}",
        c.ordinal,
        json_str(&c.fs),
        json_str(if c.is_valid() { "valid" } else { "suspicious" }),
        list(c.reasons()),
        opt(c.serial.map(|s| format!("\"{s:016X}\""))),
        c.start_byte,
        c.start_byte.div_euclid(i64::from(ss)),
        c.size_bytes,
        c.size_estimated,
        c.sector_size,
        c.cluster_size,
        c.record_size,
        c.mft_anchor,
        opt(c.version_of),
        c.score,
        json_str(&i.text()),
        check_name(i.primary),
        check_name(i.backup),
        check_name(i.mft),
        check_name(i.mirror),
        check_name(i.root),
        check_name(i.geometry),
        links.join(","),
        c.links_correct(),
        c.links_checked(),
        c.min_used_bytes,
        c.coverage_ppm,
        c.own_records,
        c.damaged_records,
        list(c.references.clone()),
    )
}

fn counters_json(c: &Counters) -> String {
    format!(
        "{{\"chunks_done\":{},\"chunks_sparse\":{},\"chunks_unreliable\":{},\"bytes_read\":{},\"sectors_unreadable\":{},\"sectors_skipped\":{},\"file_records\":{},\"damaged_records\":{},\"boot_sectors\":{},\"indx_nodes\":{},\"unverifiable\":{},\"runs\":{},\"singletons\":{},\"limit_reached\":{}}}",
        c.chunks_done,
        c.chunks_sparse,
        c.chunks_unreliable,
        c.bytes_read,
        c.sectors_unreadable,
        c.sectors_skipped,
        c.hits_file,
        c.hits_file_bad,
        c.hits_boot,
        c.hits_indx,
        c.hits_unverifiable,
        c.rows_runs,
        c.rows_singletons,
        c.limit_reached
    )
}

fn state_label(s: &str) -> &'static str {
    match s {
        "completed" | "complete" => "completado",
        "paused" => "en pausa",
        "cancelled" => "cancelado",
        "interrupted" => "interrumpido",
        "running" => "en curso",
        "failed" => "fallido",
        _ => "pendiente",
    }
}

fn percent(ppm: u64) -> String {
    format!("{}.{}", ppm / 10_000, (ppm / 1_000) % 10)
}

struct View<'a> {
    job: i64,
    state: &'a str,
    area: &'a mr_api::mr_scan::Area,
    counters: &'a Counters,
    candidates: &'a [Candidate],
}

fn print(v: &View<'_>, json: bool) {
    let ss = v.area.sector_size;
    if json {
        let c: Vec<String> = v.candidates.iter().map(|c| candidate_json(c, ss)).collect();
        println!(
            "{{\"job\":{},\"state\":{},\"source\":{},\"area\":{{\"start_byte\":{},\"end_byte\":{},\"chunk_bytes\":{},\"chunks\":{},\"mode\":\"{}\",\"sector_size\":{}}},\"counters\":{},\"candidates\":[{}]}}",
            v.job,
            json_str(v.state),
            json_str(&v.area.source_path),
            v.area.start_byte,
            v.area.end_byte,
            v.area.chunk_bytes,
            v.area.chunk_count,
            v.area.mode.code(),
            ss,
            counters_json(v.counters),
            c.join(",")
        );
        return;
    }
    let k = v.counters;
    println!(
        "Escaneo #{} ({}): {}/{} tramos de {} bytes ({}), área {}..{} de {}",
        v.job,
        state_label(v.state),
        k.chunks_done,
        v.area.chunk_count,
        v.area.chunk_bytes,
        if v.area.mode == ScanMode::Jump {
            "a saltos"
        } else {
            "lineal"
        },
        v.area.start_byte,
        v.area.end_byte,
        v.area.source_path
    );
    println!(
        "Leídos {} bytes ({} tramos dispersos sin leer). Hallazgos: {} registros FILE, {} dañados, {} arranques NTFS, {} nodos INDX, {} no verificables (sector no fiable en la ventana); {} corridas y {} estructuras únicas guardadas{}",
        k.bytes_read,
        k.chunks_sparse,
        k.hits_file,
        k.hits_file_bad,
        k.hits_boot,
        k.hits_indx,
        k.hits_unverifiable,
        k.rows_runs,
        k.rows_singletons,
        if k.limit_reached {
            " (LÍMITE DE FILAS ALCANZADO: resultados incompletos)"
        } else {
            ""
        }
    );
    if k.sectors_unreadable + k.sectors_skipped > 0 {
        println!(
            "Sectores no fiables: {} ilegibles, {} saltados en {} tramos (nunca se interpretan)",
            k.sectors_unreadable, k.sectors_skipped, k.chunks_unreliable
        );
    }
    if v.candidates.is_empty() {
        println!("Sin candidatos de volumen.");
        return;
    }
    println!(
        "{:>3}  {:<10} {:>14} {:>12} {:>14} {:>7} {:>5} {:<16}  {:<17}  {:>15} {:>9} {:>12} {:>9}  Motivos",
        "#", "Confianza", "Inicio (byte)", "LBA", "Tamaño", "Clúster", "Reg.", "Serie", "Indicadores", "Enlaces", "Coherencia", "Ocupado mín.", "Cobertura"
    );
    for c in v.candidates {
        let mut reasons = c.reasons();
        if let Some(m) = c.version_of {
            reasons.push(format!("versión de #{m}"));
        }
        println!(
            "{:>3}  {:<10} {:>14} {:>12} {:>13}{} {:>7} {:>5} {:<16}  {:<17}  {:>15} {:>8}% {:>12} {:>8}%  {}",
            c.ordinal,
            if c.is_valid() { "válido" } else { "sospechoso" },
            c.start_byte,
            c.start_byte.div_euclid(i64::from(ss)),
            c.size_bytes,
            if c.size_estimated { "~" } else { " " },
            c.cluster_size,
            c.record_size,
            c.serial.map_or("-".into(), |s| format!("{s:016X}")),
            c.indicators.text(),
            format!("{}/{}", c.links_correct(), c.links_checked()),
            c.coherence_ppm().map_or("-".into(), percent),
            c.min_used_bytes,
            percent(u64::from(c.coverage_ppm)),
            reasons.join(", ")
        );
    }
    println!(
        "Indicadores: P arranque principal, C copia, M MFT, m $MFTMirr, R raíz, G geometría sin \
         arranque; + sí, x no, ? no verificable (sector no fiable o aún sin escanear), o fuera del \
         origen, - no aplica. ~ = tamaño estimado."
    );
}

fn unreliable_exit(c: &Counters) -> Result<(), (u8, String)> {
    if c.sectors_unreadable + c.sectors_skipped > 0 {
        Err((
            3,
            "hay sectores no fiables en el área escaneada (ver los recuentos); nunca se \
             interpretaron como datos"
                .into(),
        ))
    } else {
        Ok(())
    }
}

/// Ejecuta o continúa un escaneo.
pub fn run(src: &Source, db: PathBuf, a: &ScanArgs, json: bool) -> Result<(), (u8, String)> {
    let op = |e: &dyn std::fmt::Display| (1u8, e.to_string());
    let mut req = ScanRequest::new(&db);
    req.resume = a.resume;
    if let Some(m) = a.mode {
        req.options.mode = m;
    }
    if let Some(k) = a.chunk_kib {
        req.options.chunk_bytes = k * 1024;
    }
    if let Some(n) = a.max_links {
        req.candidates = CandidateOptions { max_links: n };
    }
    req.pause_after_chunks = a.pause_after;
    let task = mr_api::start_scan_task(Arc::clone(src), req).map_err(|e| op(&e))?;
    let mut last = String::new();
    while task.state() == TaskState::Running {
        if let (Some(p), false) = (task.progress(), json) {
            let line = format!(
                "\r{}/{} tramos, {} registros FILE, {} arranques, {} INDX, {} sectores no fiables",
                p.chunks_done, p.chunks_total, p.files, p.boots, p.indx, p.unreliable_sectors
            );
            if line != last {
                eprint!("{line}");
                last = line;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    if !last.is_empty() {
        eprintln!();
    }
    let r = task.wait().map_err(|e| op(&e))?;
    print(
        &View {
            job: r.job,
            state: r.status.code(),
            area: &r.area,
            counters: &r.counters,
            candidates: &r.candidates,
        },
        json,
    );
    if r.status == ScanStatus::Paused && !json {
        println!(
            "Escaneo en pausa: continúe con «scan <imagen> --db {} --resume {}».",
            db.display(),
            r.job
        );
    }
    unreliable_exit(&r.counters)
}

/// Muestra lo guardado de un escaneo sin leer el origen.
pub fn results(db: &Path, a: &ScanArgs, json: bool) -> Result<(), (u8, String)> {
    let s = mr_api::scan_summary(db, a.job).map_err(|e| (1u8, e.to_string()))?;
    print(
        &View {
            job: s.job,
            state: s.state.as_str(),
            area: &s.area,
            counters: &s.counters,
            candidates: &s.candidates,
        },
        json,
    );
    unreliable_exit(&s.counters)
}
