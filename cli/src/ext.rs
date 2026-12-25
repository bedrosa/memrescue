//! `ext-info`, `ext-ls` y `ext-extract` (#92): volúmenes Ext2/3/4 con `mr_fs_ext`.
//!
//! Las opciones propias de Ext se separan aquí antes de pasar el resto al analizador común
//! (`--super-tolerant`, `--orphans`); las opciones de origen son las de siempre.

use std::path::Path;
use std::sync::Arc;

use mr_api::mr_fs_ext::file::DEFAULT_FILL;
use mr_api::mr_fs_ext::{
    BackupState, CopyPolicy, DirEntry, EntryStatus, ExtVolume, JournalState, OpenOptions,
    RangeState, SuperMode, SuperSource, WalkItem,
};
use mr_api::task::{TaskContext, TaskState};
use mr_api::{ExtApiError, ExtExtractRequest};

use crate::json_str;

pub const USAGE: &str = "\
VOLÚMENES EXT2/3/4 (ext-info, ext-ls, ext-extract):
  memrescue-cli ext-info <imagen> [ORIGEN] [--super-tolerant] [--json]
  memrescue-cli ext-ls <imagen> [RUTA] [-r] [--deleted] [--orphans] [ORIGEN] [--super-tolerant]
                       [--json]
  memrescue-cli ext-extract <imagen> --to DIR [RUTA...] [--deleted] [--orphans]
                            [--include-reallocated-bytes] [ORIGEN] [--super-tolerant]
  --super-tolerant   aceptar un superbloque que no cumple la especificación (revisión 0 con
                     campos raros, suma incorrecta, funciones incompatibles desconocidas...) e
                     informarlo; sin esta opción se rechaza
  --orphans          ext-ls: listar los inodos borrados de las tablas de inodos (con o sin
                     nombre); ext-extract: copiar además los inodos borrados que ninguna entrada
                     borrada nombra a «[Inodos borrados sin nombre]/inodo_N»
  ext-info: superbloque usado (principal o copia del grupo 1) y estado de la copia, tipo
  (ext2/ext3/ext4), funciones, geometría, descriptores de grupo (válidos, tomados de la copia,
  inutilizables), diario y anomalías. Código 3 si algún grupo es inutilizable.
  ext-ls: entradas vivas (y borradas con --deleted) con tipo, permisos, tamaño, fecha de
  modificación, inodo y, en los borrados, estado del inodo (deleted: conserva el borrado,
  reused: reutilizado, erased: mapa borrado) y recuperabilidad (full, partial, none,
  unknown). «unavailable» = inodo ilegible (sin tamaño ni datos). Código 3 si algún inodo o
  directorio no se pudo leer o no cuadra con su suma, o si el listado está truncado.
  ext-extract: copia los ficheros de las RUTAS («/» por defecto) con su estructura a DIR, que se
  crea si no existe y nunca puede ser el origen ni estar dentro de él. Cada fichero se escribe
  con un temporal que se publica completo; nunca se sustituye uno existente. Los bytes no
  fiables (ilegibles, sin mapa, fuera del origen y posiblemente sobrescritos) llevan el patrón
  BAD! salvo --include-reallocated-bytes para los posiblemente sobrescritos; los huecos y los
  tramos no escritos son ceros. Los enlaces simbólicos y los ficheros especiales no se copian.
  Las entradas cuyo inodo no se pudo leer no se copian (NO LEÍDO). Código 0 si todo es íntegro,
  3 si algún fichero no lo es o es un borrado, o si pudo quedar algo sin leer (inodos,
  directorios, recorrido truncado), 1 si alguno no se pudo escribir.
";

/// Opciones propias de Ext separadas de los argumentos.
struct ExtArgs {
    opts: OpenOptions,
    orphans: bool,
    rest: Vec<String>,
}

fn split_args(args: Vec<String>) -> ExtArgs {
    let mut opts = OpenOptions::default();
    let mut orphans = false;
    let mut rest = Vec::new();
    for a in args {
        match a.as_str() {
            "--super-tolerant" => opts.mode = SuperMode::Tolerant,
            "--orphans" => orphans = true,
            _ => rest.push(a),
        }
    }
    ExtArgs {
        opts,
        orphans,
        rest,
    }
}

fn ext_err(e: ExtApiError) -> (u8, String) {
    (1, format!("{e} [{}]", e.code()))
}

/// Punto de entrada de los subcomandos `ext-*`.
pub fn run(cmd: &str, args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, format!("{m}\n\n{USAGE}"));
    if !matches!(cmd, "ext-info" | "ext-ls" | "ext-extract") {
        return Err(usage(&format!("comando desconocido: {cmd}")));
    }
    let ea = split_args(args);
    let a = crate::parse(ea.rest.into_iter()).map_err(|e| usage(&e))?;
    if a.partition.is_some() && a.range.is_some() {
        return Err(usage("--partition y --range no se pueden combinar"));
    }
    if a.found.is_some() && (a.partition.is_some() || a.range.is_some()) {
        return Err(usage(
            "--found no se puede combinar con --partition ni con --range",
        ));
    }
    let foreign = a.record.is_some()
        || a.stream.is_some()
        || a.output.is_some()
        || a.overwrite
        || a.save_backup.is_some()
        || a.filter.is_some()
        || a.category.is_some()
        || a.state.is_some()
        || a.conflict.is_some()
        || a.confirm_overwrite
        || a.include_overwritten
        || a.journal.is_some()
        || a.bad_fill.is_some()
        || a.skip_fill.is_some()
        || a.lba.is_some();
    if foreign {
        return Err(usage(&format!("opción no aplicable a {cmd}")));
    }
    if cmd != "ext-ls" && a.recursive {
        return Err(usage("-r solo se aplica a ext-ls"));
    }
    if cmd == "ext-info" && (a.deleted || ea.orphans) {
        return Err(usage("--deleted y --orphans no se aplican a ext-info"));
    }
    if cmd != "ext-extract" && (a.to.is_some() || a.include_reallocated_bytes) {
        return Err(usage(
            "--to e --include-reallocated-bytes solo se aplican a ext-extract",
        ));
    }
    if cmd == "ext-extract" && a.json {
        return Err(usage("ext-extract no admite --json"));
    }
    let (image, paths) = match a.positional.split_first() {
        Some((i, p)) => (i.clone(), p.to_vec()),
        None => return Err(usage("falta la imagen")),
    };
    if cmd != "ext-extract" && paths.len() > 1 {
        return Err(usage("se esperaba como mucho una ruta"));
    }
    let mut opts = ea.opts;
    opts.retries = a.retries;
    let src = crate::open_src(&a, &image).map_err(|e| (1, e.to_string()))?;
    let vol = Arc::new(mr_api::ext_open(&src, opts).map_err(ext_err)?);
    match cmd {
        "ext-info" => info(&vol, a.json),
        "ext-ls" if ea.orphans => orphans(&vol, a.json),
        "ext-ls" => {
            let path = paths.first().map_or("/", String::as_str);
            ls(&vol, path, a.recursive, a.deleted, a.json)
        }
        _ => {
            let to =
                a.to.clone()
                    .ok_or_else(|| usage("ext-extract necesita --to DIR"))?;
            extract(
                src,
                vol,
                &to,
                ExtExtractRequest {
                    paths,
                    include_deleted: a.deleted,
                    orphans: ea.orphans,
                    policy: CopyPolicy {
                        fill: DEFAULT_FILL,
                        include_reallocated_bytes: a.include_reallocated_bytes,
                    },
                },
            )
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn info(vol: &ExtVolume, json: bool) -> Result<(), (u8, String)> {
    let i = vol.info();
    let sb = &i.sb;
    let source = match i.source {
        SuperSource::Primary => "primary".to_string(),
        SuperSource::Backup { group, .. } => format!("backup_group_{group}"),
    };
    let backup_detail = match &i.backup {
        BackupState::Differs { fields } => fields.join(","),
        BackupState::Invalid(e) => e.to_string(),
        BackupState::Unreadable { lbas } => format!("{lbas:?}"),
        _ => String::new(),
    };
    let journal = match &i.journal {
        JournalState::Internal(j) => format!(
            "interno (inodo {}, {} B, bloques de {} B, secuencia {}, {})",
            j.inode,
            j.size,
            j.block_size,
            j.sequence,
            if j.start != 0 {
                "con transacciones pendientes"
            } else {
                "limpio"
            }
        ),
        JournalState::External { device, .. } => format!("externo (dispositivo {device})"),
        JournalState::None => "sin diario".into(),
        s => s.code().to_string(),
    };
    let features = sb.feature_names();
    let csum = match sb.checksum_ok {
        Some(true) => "ok",
        Some(false) => "bad",
        None => "none",
    };
    if json {
        let anomalies: Vec<String> = i
            .anomalies
            .iter()
            .map(|a| {
                format!(
                    "{{\"code\":\"{}\",\"severity\":\"{:?}\",\"text\":{}}}",
                    a.code(),
                    a.severity(),
                    json_str(&a.to_string())
                )
            })
            .collect();
        let feats: Vec<String> = features.iter().map(|f| json_str(f)).collect();
        println!(
            "{{\"kind\":\"{}\",\"mode\":\"{:?}\",\"superblock_source\":\"{source}\",\"primary_superblock\":\"{}\",\"backup_superblock\":\"{}\",\"backup_detail\":{},\"checksum\":\"{csum}\",\"uuid\":\"{}\",\"label\":{},\"last_mounted\":{},\"block_size\":{},\"cluster_size\":{},\"blocks\":{},\"free_blocks\":{},\"inodes\":{},\"free_inodes\":{},\"inode_size\":{},\"blocks_per_group\":{},\"inodes_per_group\":{},\"groups\":{},\"groups_ok\":{},\"groups_from_backup\":{},\"groups_unusable\":{},\"first_data_block\":{},\"rev_level\":{},\"state\":{},\"features\":[{}],\"journal\":\"{}\",\"journal_text\":{},\"write_time\":{},\"confidence\":\"{:?}\",\"anomalies\":[{}]}}",
            sb.kind(),
            sb.mode,
            i.primary.code(),
            i.backup.code(),
            json_str(&backup_detail),
            hex(&sb.uuid),
            json_str(&String::from_utf8_lossy(&sb.volume_name)),
            json_str(&String::from_utf8_lossy(&sb.last_mounted)),
            sb.block_size,
            sb.block_size * sb.cluster_ratio.max(1),
            sb.blocks_count,
            sb.free_blocks_count,
            sb.inodes_count,
            sb.free_inodes_count,
            sb.inode_size,
            sb.blocks_per_group,
            sb.inodes_per_group,
            sb.group_count,
            i.groups_ok,
            i.groups_from_backup,
            i.groups_unusable,
            sb.first_data_block,
            sb.rev_level,
            sb.state,
            feats.join(","),
            i.journal.code(),
            json_str(&journal),
            sb.write_time,
            i.confidence(),
            anomalies.join(",")
        );
    } else {
        println!(
            "{} ({} bloques de {} B, {} grupos), superbloque {} ({}), modo {:?}",
            sb.kind(),
            sb.blocks_count,
            sb.block_size,
            sb.group_count,
            source,
            i.primary.code(),
            sb.mode
        );
        println!(
            "  UUID {}  etiqueta {:?}  último montaje {:?}",
            hex(&sb.uuid),
            String::from_utf8_lossy(&sb.volume_name),
            String::from_utf8_lossy(&sb.last_mounted)
        );
        println!(
            "  inodos {} ({} libres, {} B), bloques libres {}, primer bloque de datos {}",
            sb.inodes_count,
            sb.free_inodes_count,
            sb.inode_size,
            sb.free_blocks_count,
            sb.first_data_block
        );
        println!(
            "  por grupo: {} bloques, {} inodos; descriptores: {} válidos, {} de la copia, {} inutilizables",
            sb.blocks_per_group,
            sb.inodes_per_group,
            i.groups_ok,
            i.groups_from_backup,
            i.groups_unusable
        );
        println!("  funciones: {}", features.join(" "));
        println!(
            "  suma del superbloque: {csum}; copia: {}{}",
            i.backup.code(),
            if backup_detail.is_empty() {
                String::new()
            } else {
                format!(" ({backup_detail})")
            }
        );
        println!("  diario: {journal}");
        println!("  confianza: {:?}", i.confidence());
        for a in &i.anomalies {
            println!("  [{:?}] {} ({})", a.severity(), a, a.code());
        }
    }
    if i.groups_unusable > 0 {
        return Err((
            3,
            format!(
                "{} grupos con descriptor inutilizable (sus inodos no se leen)",
                i.groups_unusable
            ),
        ));
    }
    Ok(())
}

fn status_code(s: &EntryStatus) -> &'static str {
    s.code()
}

fn recoverability(vol: &ExtVolume, e: &DirEntry) -> Option<&'static str> {
    if !e.is_deleted() || e.is_dir() || e.is_unreadable() {
        return None;
    }
    vol.entry_layout(e)
        .ok()
        .and_then(|l| l.recoverability)
        .map(|r| r.code())
}

fn bad_checksum(e: &DirEntry) -> bool {
    e.info
        .as_ref()
        .is_some_and(|i| i.checksum_ok == Some(false))
}

fn entry_json(vol: &ExtVolume, path: &str, e: &DirEntry) -> String {
    let i = e.info.as_ref();
    let time = |t: Option<String>| t.map_or("null".into(), |s| json_str(&s));
    format!(
        "{{\"path\":{},\"name\":{},\"name_hex\":\"{}\",\"inode\":{},\"type\":\"{}\",\"directory\":{},\"deleted\":{},\"in_deleted_dir\":{},\"status\":\"{}\",\"mode\":{},\"size\":{},\"links\":{},\"modified\":{},\"changed\":{},\"created\":{},\"deleted_time\":{},\"inode_checksum_ok\":{},\"recoverability\":{}}}",
        json_str(path),
        json_str(&e.display_name()),
        hex(&e.name),
        e.inode,
        e.file_type().code(),
        e.is_dir(),
        e.deleted,
        e.in_deleted_dir,
        status_code(&e.status),
        i.map_or("null".into(), |i| json_str(&i.mode_string())),
        i.map_or("null".into(), |i| i.size.to_string()),
        i.map_or("null".into(), |i| i.links_count.to_string()),
        time(i.map(|i| i.mtime.to_string())),
        time(i.map(|i| i.ctime.to_string())),
        time(i.and_then(|i| i.crtime.map(|t| t.to_string()))),
        i.map_or("null".into(), |i| i.dtime.to_string()),
        i.and_then(|i| i.checksum_ok)
            .map_or("null".into(), |ok| ok.to_string()),
        recoverability(vol, e).map_or("null".into(), |r| format!("\"{r}\""))
    )
}

fn entry_line(vol: &ExtVolume, path: &str, e: &DirEntry) -> String {
    let state = if e.deleted {
        "BORRADO"
    } else if e.in_deleted_dir {
        "EN BORRADO"
    } else {
        "vivo"
    };
    let mut extra = Vec::new();
    if e.is_deleted() || e.is_unreadable() {
        extra.push(status_code(&e.status).to_string());
    }
    if bad_checksum(e) {
        extra.push("inode_checksum".into());
    }
    if let Some(r) = recoverability(vol, e) {
        extra.push(r.to_string());
    }
    let i = e.info.as_ref();
    format!(
        "{:<10} {} {:>12} {:<20} {:>9} {path}{}",
        state,
        i.map_or_else(
            || format!("{}?????????", e.file_type().letter()),
            |i| i.mode_string()
        ),
        if e.is_dir() {
            "<DIR>".to_string()
        } else {
            i.map_or("?".into(), |i| i.size.to_string())
        },
        i.map_or("-".into(), |i| i.mtime.to_string()),
        e.inode,
        if extra.is_empty() {
            String::new()
        } else {
            format!(" [{}]", extra.join(", "))
        }
    )
}

fn ls(
    vol: &ExtVolume,
    path: &str,
    recursive: bool,
    deleted: bool,
    json: bool,
) -> Result<(), (u8, String)> {
    let r = mr_api::ext_resolve(vol, path).map_err(ext_err)?;
    let base = path.trim_end_matches('/').to_string();
    let mut lines = Vec::new();
    let mut unreadable = 0usize;
    let mut problems = Vec::new();
    let mut incomplete = false;
    let bad_entries = std::cell::Cell::new(0usize);
    let line = |p: &str, e: &DirEntry| {
        if e.is_unreadable() || bad_checksum(e) {
            bad_entries.set(bad_entries.get() + 1);
        }
        if json {
            entry_json(vol, p, e)
        } else {
            entry_line(vol, p, e)
        }
    };
    match &r.entry {
        Some(e) if !e.is_dir() => lines.push(line(&base, e)),
        _ => {
            let start_deleted = r.entry.as_ref().is_some_and(DirEntry::is_deleted);
            if recursive {
                let mut visit = |it: &WalkItem| {
                    lines.push(line(&it.path, &it.entry));
                    true
                };
                let s = vol
                    .walk_from(r.ino, start_deleted, &base, deleted, &mut visit)
                    .map_err(|e| (1u8, e.to_string()))?
                    .ok_or((1u8, "cancelado".to_string()))?;
                incomplete |= s.is_incomplete();
                for p in s.problems {
                    for i in &p.issues {
                        if i.is_unreadable() {
                            unreadable += 1;
                        }
                        problems.push(format!("{}: {i}", p.path));
                    }
                }
                if s.cycles > 0 {
                    problems.push(format!(
                        "{} directorios repetidos (ciclos) no seguidos",
                        s.cycles
                    ));
                }
                if s.truncated {
                    problems.push(
                        "recorrido truncado por el límite de entradas o de profundidad".into(),
                    );
                }
            } else {
                let l = vol
                    .list_dir_ext(r.ino, start_deleted)
                    .map_err(|e| (1u8, e.to_string()))?;
                for e in l.entries.iter().filter(|e| deleted || !e.is_deleted()) {
                    let p = format!("{base}/{}", e.display_name());
                    lines.push(line(&p, e));
                }
                incomplete |= l.is_incomplete();
                for i in &l.issues {
                    if i.is_unreadable() {
                        unreadable += 1;
                    }
                    problems.push(i.to_string());
                }
            }
        }
    }
    let bad_entries = bad_entries.get();
    incomplete |= bad_entries > 0;
    if json {
        let pj: Vec<String> = problems.iter().map(|p| json_str(p)).collect();
        println!(
            "{{\"entries\":[{}],\"problems\":[{}],\"unreadable_blocks\":{unreadable},\"unreliable_entries\":{bad_entries},\"incomplete\":{incomplete}}}",
            lines.join(","),
            pj.join(",")
        );
    } else {
        for l in &lines {
            println!("{l}");
        }
        for p in &problems {
            eprintln!("PROBLEMA: {p}");
        }
    }
    if incomplete {
        return Err((
            3,
            format!(
                "listado incompleto o no fiable: {unreadable} bloques de directorio ilegibles, {bad_entries} entradas con el inodo ilegible o dañado, {} problemas",
                problems.len()
            ),
        ));
    }
    Ok(())
}

fn orphans(vol: &ExtVolume, json: bool) -> Result<(), (u8, String)> {
    let s = mr_api::ext_deleted_inodes(vol, &TaskContext::detached()).map_err(ext_err)?;
    let mut lines = Vec::new();
    for d in &s.inodes {
        let i = &d.inode;
        let rec = vol
            .layout(i, true)
            .ok()
            .and_then(|l| l.recoverability)
            .map_or("unknown", |r| r.code());
        lines.push(if json {
            format!(
                "{{\"inode\":{},\"type\":\"{}\",\"mode\":{},\"size\":{},\"modified\":{},\"deleted_time\":{},\"recoverability\":\"{rec}\"}}",
                d.ino,
                i.file_type().code(),
                json_str(&i.mode_string()),
                i.size,
                json_str(&i.mtime.to_string()),
                i.dtime
            )
        } else {
            format!(
                "inodo {:>9} {} {:>12} {:<20} [{rec}]",
                d.ino,
                i.mode_string(),
                i.size,
                i.mtime.to_string()
            )
        });
    }
    if json {
        let ug: Vec<String> = s.unusable_groups.iter().map(u32::to_string).collect();
        println!(
            "{{\"inodes\":[{}],\"truncated\":{},\"unusable_groups\":[{}],\"unreadable_inodes\":{},\"uninit_groups\":{}}}",
            lines.join(","),
            s.truncated,
            ug.join(","),
            s.unreadable_inodes,
            s.uninit_groups
        );
    } else {
        for l in &lines {
            println!("{l}");
        }
        eprintln!(
            "{} inodos borrados{}; {} inodos ilegibles, {} grupos inutilizables, {} grupos sin inicializar",
            s.inodes.len(),
            if s.truncated { " (lista truncada)" } else { "" },
            s.unreadable_inodes,
            s.unusable_groups.len(),
            s.uninit_groups
        );
    }
    if s.is_incomplete() {
        return Err((
            3,
            "lista incompleta: tablas de inodos que no se pudieron leer o límite de inodos".into(),
        ));
    }
    Ok(())
}

fn extract(
    src: mr_api::Source,
    vol: Arc<ExtVolume>,
    to: &Path,
    req: ExtExtractRequest,
) -> Result<(), (u8, String)> {
    let t = mr_api::start_ext_extract_task(src, vol, to.to_path_buf(), req)
        .map_err(|e| (1u8, e.to_string()))?;
    let s = t.wait().map_err(|e| (1u8, e.to_string()))?;
    if t.state() == TaskState::Cancelled {
        return Err((1, "cancelado".into()));
    }
    for f in &s.files {
        let mut flags = Vec::new();
        if f.deleted {
            flags.push(format!(
                "borrado{}",
                f.recoverability
                    .map_or(String::new(), |r| format!(", {}", r.code()))
            ));
        }
        for st in RangeState::ALL {
            let n = f.report.count(st);
            if n > 0 && !st.is_trustworthy() {
                flags.push(format!("{n} B {}", st.label()));
            }
        }
        if !f.layout_complete {
            flags.push(format!("NO ÍNTEGRO: {}", f.issues.join(", ")));
        }
        println!(
            "{} -> {} ({} B){}",
            f.source,
            mr_api::mr_recover::dest::display_path(&f.dest),
            f.size,
            if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join("; "))
            }
        );
        for r in f.report.untrusted.iter().take(20) {
            eprintln!("  {}: {r}", f.source);
        }
        for i in &f.issues {
            eprintln!("  {}: {i}", f.source);
        }
    }
    for (p, e) in &s.skipped {
        eprintln!("OMITIDO: {p}: {e}");
    }
    for (p, e) in &s.directory_problems {
        eprintln!("PROBLEMA: {p}: {e}");
    }
    for (p, e) in &s.unreadable {
        eprintln!("NO LEÍDO: {p}: {e}");
    }
    if s.cycles > 0 {
        eprintln!(
            "PROBLEMA: {} directorios repetidos (ciclos) no seguidos",
            s.cycles
        );
    }
    if s.truncated {
        eprintln!("PROBLEMA: recorrido truncado por el límite de entradas o de profundidad");
    }
    if s.orphans_truncated {
        eprintln!("PROBLEMA: búsqueda de inodos borrados truncada por su límite");
    }
    if s.unreadable_inodes > 0 || !s.unusable_groups.is_empty() {
        eprintln!(
            "PROBLEMA: búsqueda de inodos borrados incompleta: {} inodos ilegibles y {} grupos inutilizables",
            s.unreadable_inodes,
            s.unusable_groups.len()
        );
    }
    for (p, e) in &s.failed {
        eprintln!("NO ESCRITO: {p}: {e}");
    }
    eprintln!(
        "{} ficheros ({} no íntegros), {} entradas ilegibles y {} directorios ({} incompletos) en {}",
        s.files.len(),
        s.incomplete_files(),
        s.unreadable.len(),
        s.directories,
        s.incomplete_directories,
        mr_api::mr_recover::dest::display_path(&s.root)
    );
    if !s.failed.is_empty() {
        return Err((
            1,
            format!("{} entradas no se pudieron escribir", s.failed.len()),
        ));
    }
    // Un borrado nunca es íntegro verificable (su mapa puede estar reutilizado), como en `recover`.
    let unverified = s
        .files
        .iter()
        .filter(|f| f.deleted || !f.is_complete())
        .count();
    if unverified > 0 {
        return Err((
            3,
            format!("{unverified} ficheros no son íntegros o son borrados"),
        ));
    }
    if s.is_incomplete() {
        return Err((
            3,
            "extracción incompleta: hay entradas, directorios o inodos que no se pudieron leer"
                .into(),
        ));
    }
    Ok(())
}
