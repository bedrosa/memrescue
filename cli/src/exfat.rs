//! `exfat-info`, `exfat-ls` y `exfat-extract` (#86, ADR-035): volumen exFAT de solo lectura con
//! vivos y borrados y extracción a una carpeta validada.
//!
//! Las opciones de origen son las comunes (`--partition N`, `--found N`, `--range`...). Propias:
//! `--exfat-tolerant` (modo tolerante del volumen: región de arranque con la suma incorrecta,
//! bitmap o tabla de mayúsculas ausentes; siempre con aviso), `--exfat-outside-source` (extraer
//! también lo que está casi todo fuera del origen), `--deleted`, `-r`, `--to DIR` y `--json`.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use mr_api::mr_fs_exfat::{
    DirAnomaly, DirEntry, ExfatAnomaly, ExfatVolume, OpenMode, RangeState, Severity, Target,
    TreeOptions, TreeStatus,
};
use mr_api::task::TaskState;
use mr_api::{ExfatExtractRequest, Source};

use crate::json_str;

const USAGE_HINT: &str = "ver «memrescue-cli help»";

/// Opción propia que el analizador común no conoce.
const TOLERANT_FLAG: &str = "--exfat-tolerant";
/// Opción propia de `exfat-extract`.
const OUTSIDE_FLAG: &str = "--exfat-outside-source";
/// Anomalías que se detallan en el texto de `exfat-extract`.
const MAX_TEXT_ANOMALIES: usize = 50;

/// Ejecuta un comando `exfat-*`. Errores: (2, uso), (1, operación), (3, datos no fiables).
pub fn run(cmd: &str, args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, format!("{m} ({USAGE_HINT})"));
    let tolerant = args.iter().any(|a| a == TOLERANT_FLAG);
    let outside = args.iter().any(|a| a == OUTSIDE_FLAG);
    let rest: Vec<String> = args
        .into_iter()
        .filter(|a| a != TOLERANT_FLAG && a != OUTSIDE_FLAG)
        .collect();
    let a = crate::parse(rest.into_iter()).map_err(|e| usage(&e))?;
    if a.record.is_some()
        || a.stream.is_some()
        || a.output.is_some()
        || a.save_backup.is_some()
        || a.filter.is_some()
        || a.category.is_some()
        || a.state.is_some()
        || a.conflict.is_some()
        || a.journal.is_some()
        || a.confirm_overwrite
        || a.include_overwritten
        || a.include_reallocated_bytes
        || a.overwrite
        || a.bad_fill.is_some()
        || a.skip_fill.is_some()
    {
        return Err(usage(&format!("opción no admitida por {cmd}")));
    }
    if a.partition.is_some() && a.range.is_some() {
        return Err(usage("--partition y --range no se pueden combinar"));
    }
    if a.found.is_some() && (a.partition.is_some() || a.range.is_some()) {
        return Err(usage(
            "--found no se puede combinar con --partition ni con --range",
        ));
    }
    if cmd != "exfat-extract" && a.to.is_some() {
        return Err(usage("--to solo se aplica a exfat-extract"));
    }
    if cmd != "exfat-extract" && outside {
        return Err(usage(&format!(
            "{OUTSIDE_FLAG} solo se aplica a exfat-extract"
        )));
    }
    if cmd != "exfat-ls" && a.recursive {
        return Err(usage("-r solo se aplica a exfat-ls"));
    }
    if cmd == "exfat-info" && a.deleted {
        return Err(usage("--deleted no se aplica a exfat-info"));
    }
    let mode = if tolerant {
        OpenMode::Tolerant
    } else {
        OpenMode::Strict
    };
    let op = |e: &dyn std::fmt::Display| (1u8, e.to_string());
    let Some((image, rest)) = a.positional.split_first() else {
        return Err(usage(&format!("{cmd} necesita la imagen")));
    };
    let open = |src: &Source| -> Result<ExfatVolume, (u8, String)> {
        let v = mr_api::exfat_open(src, mode).map_err(|e| {
            let hint = if a.partition.is_none() && a.found.is_none() && a.range.is_none() {
                " (si el origen es un disco con particiones, use --partition N)"
            } else {
                ""
            };
            (1u8, format!("{e}{hint}"))
        })?;
        if tolerant {
            eprintln!(
                "AVISO: volumen exFAT abierto en modo tolerante: las estructuras dañadas que se \
                 aceptan se informan como anomalías y la confianza del volumen baja."
            );
        }
        Ok(v)
    };
    match cmd {
        "exfat-info" => {
            if !rest.is_empty() {
                return Err(usage("exfat-info espera solo la imagen"));
            }
            let src = crate::open_src(&a, image).map_err(|e| op(&e))?;
            let v = open(&src)?;
            print_info(&v, a.json);
            Ok(())
        }
        "exfat-ls" => {
            let path = match rest {
                [] => "/".to_string(),
                [p] => p.clone(),
                _ => {
                    return Err(usage(
                        "exfat-ls espera la imagen y, opcionalmente, una ruta",
                    ))
                }
            };
            let src = crate::open_src(&a, image).map_err(|e| op(&e))?;
            let v = Arc::new(open(&src)?);
            ls(&v, &path, a.recursive, a.deleted, a.json)
        }
        "exfat-extract" => {
            let Some(dest) = a.to.clone() else {
                return Err(usage("exfat-extract necesita --to DIR"));
            };
            let src = crate::open_src(&a, image).map_err(|e| op(&e))?;
            let v = Arc::new(open(&src)?);
            let req = ExfatExtractRequest {
                paths: if rest.is_empty() {
                    vec!["/".into()]
                } else {
                    rest.to_vec()
                },
                destination: dest,
                include_deleted: a.deleted,
                include_outside_source: outside,
            };
            extract(v, &src, req, a.json)
        }
        _ => Err(usage(&format!("comando desconocido: {cmd}"))),
    }
}

fn severity(s: Severity) -> &'static str {
    match s {
        Severity::Notice => "notice",
        Severity::Compensated => "compensated",
        Severity::Suspicious => "suspicious",
        Severity::Invalid => "invalid",
    }
}

fn anomaly_json(a: &ExfatAnomaly) -> String {
    format!(
        "{{\"code\":{},\"severity\":{},\"message\":{}}}",
        json_str(a.code()),
        json_str(severity(a.severity())),
        json_str(&a.to_string())
    )
}

fn confidence_text(c: &mr_api::mr_fs_exfat::Confidence) -> (&'static str, String) {
    use mr_api::mr_fs_exfat::Confidence as C;
    match c {
        C::Valid => ("valid", "válido".into()),
        C::ValidWithFixes(v) => (
            "valid_with_fixes",
            format!("válido con correcciones: {}", v.join("; ")),
        ),
        C::Suspicious(v) => ("suspicious", format!("sospechoso: {}", v.join("; "))),
        C::Invalid(m) => ("invalid", format!("no válido: {m}")),
    }
}

fn print_info(v: &ExfatVolume, json: bool) {
    let i = v.info();
    let b = &i.boot;
    let (conf_code, conf_text) = confidence_text(&i.confidence());
    if json {
        let anomalies: Vec<String> = i.anomalies.iter().map(anomaly_json).collect();
        println!(
            "{{\"mode\":{},\"boot_source\":{},\"main_region\":{},\"backup_region\":{},\
             \"boot_checksum\":{},\"bytes_per_sector\":{},\"cluster_size\":{},\
             \"volume_length\":{},\"partition_offset\":{},\"fat_offset\":{},\"fat_length\":{},\
             \"cluster_heap_offset\":{},\"cluster_count\":{},\"root_cluster\":{},\
             \"serial\":\"{:08X}\",\"revision\":\"{}.{:02}\",\"volume_flags\":{},\
             \"number_of_fats\":{},\"percent_in_use\":{},\"label\":{},\"guid\":{},\
             \"bitmap\":{},\"upcase_from_volume\":{},\"confidence\":{},\"anomalies\":[{}]}}",
            json_str(i.mode.code()),
            json_str(i.boot_source.code()),
            json_str(i.main_region.code()),
            json_str(i.backup_region.code()),
            i.boot_checksum
                .map_or("null".into(), |c| json_str(&format!("{c:08X}"))),
            b.sector_size(),
            b.cluster_size(),
            b.volume_length,
            b.partition_offset,
            b.fat_offset,
            b.fat_length,
            b.cluster_heap_offset,
            b.cluster_count,
            b.root_cluster,
            b.serial,
            b.revision.0,
            b.revision.1,
            b.volume_flags,
            b.number_of_fats,
            b.percent_in_use,
            i.label.as_deref().map_or("null".into(), json_str),
            i.guid_string().map_or("null".into(), |g| json_str(&g)),
            i.bitmap.as_ref().map_or("null".into(), |m| format!(
                "{{\"first_cluster\":{},\"data_length\":{}}}",
                m.first_cluster, m.data_length
            )),
            i.upcase_from_volume,
            json_str(conf_code),
            anomalies.join(",")
        );
        return;
    }
    println!("Volumen exFAT (modo {})", i.mode.code());
    println!(
        "Región de arranque usada: {} (principal: {}; copia: {})",
        match i.boot_source {
            mr_api::mr_fs_exfat::BootSource::Main => "principal",
            mr_api::mr_fs_exfat::BootSource::Backup => "COPIA",
        },
        i.main_region,
        i.backup_region
    );
    if let Some(c) = i.boot_checksum {
        println!("Suma de la región: {c:08X}");
    }
    println!(
        "Sector {} B, clúster {} B, {} clústeres, volumen de {} sectores (desplazamiento declarado {})",
        b.sector_size(),
        b.cluster_size(),
        b.cluster_count,
        b.volume_length,
        b.partition_offset
    );
    println!(
        "FAT en el sector {} ({} sectores, {} FAT), montículo en el sector {}, raíz en el clúster {}",
        b.fat_offset, b.fat_length, b.number_of_fats, b.cluster_heap_offset, b.root_cluster
    );
    println!(
        "Serie {:08X}, revisión {}.{:02}, VolumeFlags {:#06X}, uso {}",
        b.serial,
        b.revision.0,
        b.revision.1,
        b.volume_flags,
        if b.percent_in_use == 0xFF {
            "desconocido".to_string()
        } else {
            format!("{} %", b.percent_in_use)
        }
    );
    println!(
        "Etiqueta: {}; GUID: {}",
        i.label.as_deref().unwrap_or("(sin etiqueta)"),
        i.guid_string().as_deref().unwrap_or("(sin GUID)")
    );
    match &i.bitmap {
        Some(m) => println!(
            "Bitmap de asignación: clúster {}, {} bytes",
            m.first_cluster, m.data_length
        ),
        None => println!("Bitmap de asignación: NO UTILIZABLE (asignación desconocida)"),
    }
    println!(
        "Tabla de mayúsculas: {}",
        if i.upcase_from_volume {
            "la del volumen (suma correcta)"
        } else {
            "PLEGADO DE RESERVA (la del volumen no es utilizable)"
        }
    );
    println!("Confianza: {conf_text}");
    for a in &i.anomalies {
        println!("  [{}] {}: {a}", severity(a.severity()), a.code());
    }
}

fn flags(e: &DirEntry) -> String {
    let mut s = String::new();
    s.push(if e.is_dir() { 'd' } else { '-' });
    s.push(if e.deleted {
        'x'
    } else if e.in_deleted_dir {
        'p'
    } else {
        '-'
    });
    s.push(if e.no_fat_chain { 'c' } else { 'f' });
    s.push(if e.checksum.is_ok() { '-' } else { '!' });
    s
}

fn entry_json(v: &ExfatVolume, path: &str, e: &DirEntry) -> String {
    // Solo un borrado tiene recuperabilidad (calcularla recorre todos sus clústeres).
    let rec = e
        .deleted_context()
        .then(|| v.assess(e).ok())
        .flatten()
        .and_then(|a| a.recoverability)
        .map_or("null".into(), |r| json_str(r.code()));
    let issues: Vec<String> = e.issues.iter().map(|i| json_str(i.code())).collect();
    let t = |ts: &mr_api::mr_fs_exfat::Timestamp| ts.iso().map_or("null".into(), |s| json_str(&s));
    format!(
        "{{\"path\":{},\"name\":{},\"directory\":{},\"deleted\":{},\"in_deleted_directory\":{},\
         \"attributes\":{},\"data_length\":{},\"valid_data_length\":{},\"first_cluster\":{},\
         \"no_fat_chain\":{},\"set_checksum\":{},\"created\":{},\"modified\":{},\"accessed\":{},\
         \"recoverability\":{},\"offset\":{},\"issues\":[{}]}}",
        json_str(path),
        json_str(&e.name),
        e.is_dir(),
        e.deleted,
        e.in_deleted_dir,
        e.attributes,
        e.data_length,
        e.valid_data_length,
        e.first_cluster,
        e.no_fat_chain,
        json_str(e.checksum.code()),
        t(&e.created),
        t(&e.modified),
        t(&e.accessed),
        rec,
        e.offset,
        issues.join(",")
    )
}

fn entry_text(v: &ExfatVolume, path: &str, e: &DirEntry) -> String {
    let mut extra = String::new();
    if e.deleted_context() {
        if let Ok(a) = v.assess(e) {
            if let Some(r) = a.recoverability {
                extra.push_str(&format!(" [borrado, recuperabilidad {}]", r.code()));
            }
        }
    }
    if e.valid_data_length < e.data_length {
        extra.push_str(&format!(" [ValidDataLength {}]", e.valid_data_length));
    }
    for i in &e.issues {
        extra.push_str(&format!(" [{}: {i}]", i.code()));
    }
    format!(
        "{} {:>14} {:<28} {}{extra}",
        flags(e),
        e.data_length,
        e.modified.iso().unwrap_or_else(|| "-".into()),
        path
    )
}

fn dir_anomalies_json(list: &[(String, DirAnomaly)]) -> String {
    let v: Vec<String> = list
        .iter()
        .map(|(p, a)| {
            format!(
                "{{\"directory\":{},\"code\":{},\"message\":{}}}",
                json_str(p),
                json_str(a.code()),
                json_str(&a.to_string())
            )
        })
        .collect();
    v.join(",")
}

fn dir_anomaly_text(path: &str, a: &DirAnomaly) -> String {
    format!("  {path}: {}: {a}", a.code())
}

fn ls(
    v: &Arc<ExfatVolume>,
    path: &str,
    recursive: bool,
    deleted: bool,
    json: bool,
) -> Result<(), (u8, String)> {
    let op = |e: &dyn std::fmt::Display| (1u8, e.to_string());
    let mut items: Vec<(String, DirEntry)> = Vec::new();
    let mut anomalies: Vec<(String, DirAnomaly)> = Vec::new();
    let mut status = TreeStatus::Complete;
    let target = v.resolve(path, deleted).map_err(|e| op(&e))?;
    if recursive {
        let opts = TreeOptions {
            include_deleted: deleted,
            ..TreeOptions::default()
        };
        let task = mr_api::start_exfat_tree_task(Arc::clone(v), path.to_string(), opts)
            .map_err(|e| op(&e))?;
        while task.state() == TaskState::Running {
            thread::sleep(Duration::from_millis(50));
        }
        let t = task.wait().map_err(|e| op(&e))?.map_err(|e| op(&e))?;
        status = t.status;
        anomalies = t.anomalies;
        items = t.items.into_iter().map(|i| (i.path, i.entry)).collect();
    } else {
        match &target {
            Target::Entry(e) if !e.is_dir() => items.push((path.to_string(), e.clone())),
            t => {
                let l = v.list(t).map_err(|e| op(&e))?;
                let base = if path.ends_with('/') {
                    path.to_string()
                } else {
                    format!("{path}/")
                };
                for e in l.entries {
                    if e.deleted && !deleted {
                        continue;
                    }
                    items.push((format!("{base}{}", e.name), e));
                }
                anomalies = l
                    .anomalies
                    .into_iter()
                    .map(|a| (path.to_string(), a))
                    .collect();
            }
        }
    }
    let losses = anomalies.iter().filter(|(_, a)| a.is_loss()).count();
    let damaged = items
        .iter()
        .filter(|(_, e)| !e.deleted_context() && e.is_damaged())
        .count();
    if json {
        let it: Vec<String> = items.iter().map(|(p, e)| entry_json(v, p, e)).collect();
        println!(
            "{{\"status\":{},\"entries\":[{}],\"anomalies\":[{}]}}",
            json_str(status.code()),
            it.join(","),
            dir_anomalies_json(&anomalies)
        );
    } else {
        for (p, e) in &items {
            println!("{}", entry_text(v, p, e));
        }
        eprintln!(
            "{} entradas{} (marcas: d directorio, x borrado, p en un directorio borrado, \
             c contiguo NoFatChain / f cadena FAT, ! suma del conjunto incorrecta)",
            items.len(),
            match status {
                TreeStatus::Complete => "",
                TreeStatus::Truncated => ", RECORTADO por los límites",
                TreeStatus::Cancelled => ", cancelado",
            }
        );
        for (p, a) in &anomalies {
            eprintln!("{}", dir_anomaly_text(p, a));
        }
    }
    if losses > 0 || damaged > 0 || status == TreeStatus::Truncated {
        return Err((
            3,
            format!(
                "listado no íntegro: {losses} anomalías por las que pueden faltar entradas, \
                 {damaged} entradas vivas dañadas{}",
                if status == TreeStatus::Truncated {
                    ", recortado por los límites"
                } else {
                    ""
                }
            ),
        ));
    }
    Ok(())
}

/// Problemas de la entrada y de la cadena de un fichero extraído: (código, texto).
fn file_issues(f: &mr_api::ExtractedFile) -> Vec<(&'static str, String)> {
    let mut v: Vec<_> = f.issues.iter().map(|i| (i.code(), i.to_string())).collect();
    v.extend(f.chain.iter().map(|c| (c.code(), c.to_string())));
    v
}

fn extract(
    v: Arc<ExfatVolume>,
    src: &Source,
    req: ExfatExtractRequest,
    json: bool,
) -> Result<(), (u8, String)> {
    let op = |e: &dyn std::fmt::Display| (1u8, e.to_string());
    let task = mr_api::start_exfat_extract_task(v, Arc::clone(src), req).map_err(|e| op(&e))?;
    while task.state() == TaskState::Running {
        if !json {
            let (d, t) = task.progress();
            if d > 0 {
                eprint!("\r{d} de {t} bytes encontrados");
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    if !json {
        eprintln!();
    }
    let r = task.wait().map_err(|e| op(&e))?;
    let intact = r.files.iter().filter(|f| f.is_intact()).count();
    let deleted = r
        .files
        .iter()
        .filter(|f| f.deleted && f.error.is_none())
        .count();
    if json {
        let files: Vec<String> = r
            .files
            .iter()
            .map(|f| {
                let rep = f.report.as_ref();
                let counts: Vec<String> = RangeState::ALL
                    .iter()
                    .map(|s| format!("{}:{}", json_str(s.code()), rep.map_or(0, |r| r.count(*s))))
                    .collect();
                format!(
                    "{{\"path\":{},\"output\":{},\"deleted\":{},\"recoverability\":{},\
                     \"intact\":{},\"bytes\":{{{}}},\"issues\":[{}],\"error\":{}}}",
                    json_str(&f.source_path),
                    f.output.as_ref().map_or("null".into(), |p| json_str(
                        &mr_api::mr_recover::dest::display_path(p)
                    )),
                    f.deleted,
                    f.recoverability
                        .map_or("null".into(), |x| json_str(x.code())),
                    f.is_intact(),
                    counts.join(","),
                    file_issues(f)
                        .iter()
                        .map(|(c, _)| json_str(c))
                        .collect::<Vec<_>>()
                        .join(","),
                    f.error.as_deref().map_or("null".into(), json_str)
                )
            })
            .collect();
        println!(
            "{{\"destination\":{},\"files\":[{}],\"directories\":{},\"bytes\":{},\
             \"untrusted_bytes\":{},\"beyond_valid_data_bytes\":{},\"failed\":{},\"cancelled\":{},\
             \"truncated\":{},\"complete\":{},\"losses\":{},\"anomalies_total\":{},\
             \"anomalies\":[{}]}}",
            json_str(&mr_api::mr_recover::dest::display_path(&r.destination)),
            files.join(","),
            r.directories,
            r.bytes,
            r.untrusted_bytes,
            r.beyond_valid_bytes,
            r.failed,
            r.cancelled,
            r.truncated,
            r.is_complete(),
            r.losses,
            r.anomalies_total,
            dir_anomalies_json(&r.anomalies)
        );
    } else {
        println!(
            "Destino: {}",
            mr_api::mr_recover::dest::display_path(&r.destination)
        );
        for f in &r.files {
            let state = match (&f.error, &f.report) {
                (Some(e), _) => format!("ERROR: {e}"),
                (None, Some(rep)) => {
                    let mut s = format!("{} bytes", rep.bytes);
                    if rep.untrusted_bytes() > 0 {
                        s.push_str(&format!(", {} NO FIABLES", rep.untrusted_bytes()));
                    }
                    if rep.beyond_valid_bytes() > 0 {
                        s.push_str(&format!(
                            ", {} ceros tras ValidDataLength (no son datos recuperados)",
                            rep.beyond_valid_bytes()
                        ));
                    }
                    if let Some(x) = f.recoverability {
                        s.push_str(&format!(", borrado (recuperabilidad {})", x.code()));
                    }
                    s
                }
                (None, None) => "sin contenido".into(),
            };
            println!("  {}: {state}", f.source_path);
            for (code, text) in file_issues(f) {
                println!("      {code}: {text}");
            }
            if let Some(rep) = &f.report {
                for u in rep.untrusted.iter().take(10) {
                    println!("      {u}");
                }
            }
        }
        println!(
            "{} ficheros ({} íntegros, {} borrados de procedencia no verificable), {} directorios, \
             {} bytes escritos, {} no fiables, {} ceros tras ValidDataLength, {} errores",
            r.files.len(),
            intact,
            deleted,
            r.directories,
            r.bytes,
            r.untrusted_bytes,
            r.beyond_valid_bytes,
            r.failed
        );
        // Primero las que implican pérdida: el recorte nunca las tapa con avisos menores.
        let shown = r.anomalies.iter().filter(|(_, a)| a.is_loss());
        let shown = shown.chain(r.anomalies.iter().filter(|(_, a)| !a.is_loss()));
        for (p, a) in shown.take(MAX_TEXT_ANOMALIES) {
            eprintln!("{}", dir_anomaly_text(p, a));
        }
        let omitted = r.anomalies_total.saturating_sub(MAX_TEXT_ANOMALIES as u64);
        if omitted > 0 {
            eprintln!("  y {omitted} anomalías más (use --json para verlas)");
        }
        if r.truncated {
            eprintln!("  RECORTADO por los límites de elementos o profundidad");
        }
    }
    if r.cancelled {
        return Err((1, "extracción cancelada".into()));
    }
    if r.failed > 0 {
        return Err((1, format!("{} ficheros con errores", r.failed)));
    }
    if !r.is_complete() {
        return Err((
            3,
            format!(
                "extracción no íntegra: {} ficheros no íntegros (borrados, dañados o con tramos no \
                 fiables), {} anomalías de directorio por las que pueden faltar ficheros{}",
                r.files.len() - intact,
                r.losses,
                if r.truncated {
                    ", recortada por los límites"
                } else {
                    ""
                }
            ),
        ));
    }
    Ok(())
}
