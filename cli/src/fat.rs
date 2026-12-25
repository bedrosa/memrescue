//! `fat-info`, `fat-ls` y `fat-extract` (#85): volúmenes FAT12/16/32 con `mr_fs_fat`.
//!
//! Las opciones propias de FAT se separan aquí antes de pasar el resto al analizador común
//! (`--fat`, `--boot-tolerant`, `--skip-allocated`); las opciones de origen son las de siempre.

use std::path::Path;
use std::sync::Arc;

use mr_api::mr_fs_fat::file::DEFAULT_FILL;
use mr_api::mr_fs_fat::{
    BackupState, BootMode, BootSource, CopyPolicy, DeletedStrategy, DirEntry, DirRef, FatSelection,
    FatVolume, FsInfoState, OpenOptions, RangeState, TimeField, WalkItem,
};
use mr_api::task::{TaskContext, TaskState};
use mr_api::{FatApiError, FatExtractRequest};

use crate::json_str;

pub const USAGE: &str = "\
VOLÚMENES FAT12/16/32 (fat-info, fat-ls, fat-extract):
  memrescue-cli fat-info <imagen> [ORIGEN] [OPCIONES FAT] [--json]
  memrescue-cli fat-ls <imagen> [RUTA] [-r] [--deleted] [ORIGEN] [OPCIONES FAT] [--json]
  memrescue-cli fat-extract <imagen> --to DIR [RUTA...] [--deleted] [--include-reallocated-bytes]
                            [ORIGEN] [OPCIONES FAT]
  OPCIONES FAT:
  --fat auto|1|2|none
                     tabla FAT que se usa: auto (por defecto: la preferida y, entrada a
                     entrada, otra copia legible si la elegida no lo es), una copia concreta o
                     ninguna (sin cadenas: todo se lee como contiguo y queda «posición supuesta»)
  --boot-tolerant    aceptar un arranque que no cumple la especificación (sin firma, sin salto,
                     byte de medio, más de 2 FAT, clúster de más de 32 KiB...) e informarlo; sin
                     esta opción se rechaza
  --skip-allocated   borrados: tomar los siguientes clústeres libres en lugar de los contiguos
  fat-info: arranque usado (principal o copia FAT32 del sector 6) y estado de la copia, FSInfo,
  geometría, tipo (por el número de clústeres), cabecera de cada FAT y comparación completa de
  las copias (entradas distintas, ilegibles, libres). Código 3 si alguna FAT tiene sectores
  ilegibles.
  fat-ls: entradas vivas (y borradas con --deleted) con atributos, tamaño, fecha de
  modificación, nombre largo o corto, clúster inicial y, en los borrados, recuperabilidad
  (full, likely: contigüidad supuesta, partial, none). Un borrado sin nombre largo muestra «_»
  como primer carácter; recuperabilidad unknown si no se sabe dónde empieza (sin FAT, o FAT32
  con la palabra alta del clúster a cero). Código 3 si puede faltar alguna entrada: ranuras
  ilegibles o no válidas, directorios con la cadena rota, sin inicio válido, repetidos o
  borrados que no se pueden verificar, o límite de recorrido alcanzado (con --json,
  complete = false).
  fat-extract: copia los ficheros de las RUTAS («/» por defecto) con su estructura a DIR, que se
  crea si no existe y nunca puede ser el origen ni estar dentro de él. Cada fichero se escribe
  con un temporal que se publica completo; nunca se sustituye uno existente (se añade « (2)» o
  « (borrado)»). Los bytes no fiables (ilegibles, sin cadena, fuera del origen y posiblemente
  sobrescritos) llevan el patrón BAD! salvo --include-reallocated-bytes para los posiblemente
  sobrescritos; los de posición supuesta son los del disco. Código 0 si todo es íntegro, 3 si
  algún fichero no lo es o es un borrado, o si puede faltar alguna entrada (como en fat-ls), 1 si
  alguno no se pudo escribir.
";

/// Opciones propias de FAT separadas de los argumentos.
struct FatArgs {
    opts: OpenOptions,
    rest: Vec<String>,
}

fn split_args(args: Vec<String>) -> Result<FatArgs, String> {
    let mut opts = OpenOptions::default();
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--fat" => {
                let v = it.next().ok_or("falta el valor de --fat")?;
                opts.fat = match v.to_ascii_lowercase().as_str() {
                    "auto" => FatSelection::Auto,
                    "none" => FatSelection::None,
                    n => match n.parse::<u32>() {
                        Ok(k) if (1..=255).contains(&k) => FatSelection::Copy(k - 1),
                        _ => return Err(format!("valor no válido para --fat: {v}")),
                    },
                };
            }
            "--boot-tolerant" => opts.mode = BootMode::Tolerant,
            "--skip-allocated" => opts.deleted = DeletedStrategy::SkipAllocated,
            _ => rest.push(a),
        }
    }
    Ok(FatArgs { opts, rest })
}

fn fat_err(e: FatApiError) -> (u8, String) {
    (1, format!("{e} [{}]", e.code()))
}

/// Punto de entrada de los subcomandos `fat-*`.
pub fn run(cmd: &str, args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, format!("{m}\n\n{USAGE}"));
    if !matches!(cmd, "fat-info" | "fat-ls" | "fat-extract") {
        return Err(usage(&format!("comando desconocido: {cmd}")));
    }
    let fa = split_args(args).map_err(|e| usage(&e))?;
    let a = crate::parse(fa.rest.into_iter()).map_err(|e| usage(&e))?;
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
    if cmd != "fat-ls" && a.recursive {
        return Err(usage("-r solo se aplica a fat-ls"));
    }
    if cmd == "fat-info" && a.deleted {
        return Err(usage("--deleted no se aplica a fat-info"));
    }
    if cmd != "fat-extract" && (a.to.is_some() || a.include_reallocated_bytes) {
        return Err(usage(
            "--to e --include-reallocated-bytes solo se aplican a fat-extract",
        ));
    }
    if cmd == "fat-extract" && a.json {
        return Err(usage("fat-extract no admite --json"));
    }
    let (image, paths) = match a.positional.split_first() {
        Some((i, p)) => (i.clone(), p.to_vec()),
        None => return Err(usage("falta la imagen")),
    };
    if cmd != "fat-extract" && paths.len() > 1 {
        return Err(usage("se esperaba como mucho una ruta"));
    }
    let src = crate::open_src(&a, &image).map_err(|e| (1, e.to_string()))?;
    let vol = Arc::new(mr_api::fat_open(&src, fa.opts).map_err(fat_err)?);
    match cmd {
        "fat-info" => info(&vol, a.json),
        "fat-ls" => {
            let path = paths.first().map_or("/", String::as_str);
            ls(&vol, path, a.recursive, a.deleted, a.json)
        }
        _ => {
            let to =
                a.to.clone()
                    .ok_or_else(|| usage("fat-extract necesita --to DIR"))?;
            extract(
                src,
                vol,
                &to,
                FatExtractRequest {
                    paths,
                    include_deleted: a.deleted,
                    policy: CopyPolicy {
                        fill: DEFAULT_FILL,
                        include_reallocated_bytes: a.include_reallocated_bytes,
                    },
                },
            )
        }
    }
}

fn opt_json<T: ToString>(v: Option<T>) -> String {
    v.map_or("null".into(), |x| x.to_string())
}

fn info(vol: &FatVolume, json: bool) -> Result<(), (u8, String)> {
    let i = vol.info();
    let b = &i.boot;
    let cmp = mr_api::fat_compare(vol, &TaskContext::detached()).map_err(fat_err)?;
    let boot_source = match i.boot_source {
        BootSource::Primary => "primary".to_string(),
        BootSource::Backup { sector } => format!("backup_sector_{sector}"),
    };
    let (free_fsinfo, fsinfo_code) = match &i.fsinfo {
        FsInfoState::Valid(f) => (f.free_count, i.fsinfo.code()),
        s => (None, s.code()),
    };
    let unreadable_fat = cmp.copies.iter().any(|c| c.unreadable_entries > 0);
    if json {
        let copies: Vec<String> = cmp
            .copies
            .iter()
            .map(|c| {
                format!(
                    "{{\"copy\":{},\"head\":\"{}\",\"unreadable_entries\":{},\"unreadable_lbas\":{:?},\"reserved_entries\":{},\"out_of_range_entries\":{},\"bad_clusters\":{},\"free_clusters\":{}}}",
                    c.copy + 1,
                    c.head.code(),
                    c.unreadable_entries,
                    c.unreadable_lbas,
                    c.reserved_entries,
                    c.out_of_range_entries,
                    c.bad_clusters,
                    c.free_clusters
                )
            })
            .collect();
        let diffs: Vec<String> = cmp
            .differences
            .iter()
            .take(100)
            .map(|d| {
                let v: Vec<String> = d.values.iter().map(|x| opt_json(*x)).collect();
                format!("{{\"cluster\":{},\"values\":[{}]}}", d.cluster, v.join(","))
            })
            .collect();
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
        println!(
            "{{\"fat_type\":\"{}\",\"boot_mode\":\"{}\",\"boot_source\":\"{boot_source}\",\"primary_boot\":\"{}\",\"backup_boot\":\"{}\",\"oem_name\":{},\"bytes_per_sector\":{},\"sectors_per_cluster\":{},\"cluster_size\":{},\"reserved_sectors\":{},\"fats\":{},\"fat_sectors\":{},\"root_entries\":{},\"root_cluster\":{},\"total_sectors\":{},\"clusters\":{},\"first_data_sector\":{},\"media\":{},\"volume_id\":{},\"label\":{},\"fsinfo\":\"{fsinfo_code}\",\"fsinfo_free\":{},\"selection\":\"{}\",\"preferred_fat\":{},\"comparison\":{{\"entries\":{},\"differing\":{},\"unreadable_in_some_copy\":{},\"free_clusters\":{},\"copies\":[{}],\"differences\":[{}]}},\"anomalies\":[{}]}}",
            b.fat_type.code(),
            b.mode.code(),
            i.primary_boot.code(),
            i.backup_boot.code(),
            json_str(&b.oem_name),
            b.bytes_per_sector,
            b.sectors_per_cluster,
            b.cluster_size,
            b.reserved_sectors,
            b.num_fats,
            b.fat_sectors,
            b.root_entries,
            b.root_cluster,
            b.total_sectors,
            b.cluster_count,
            b.first_data_sector,
            b.media,
            opt_json(b.volume_id),
            b.volume_label.as_deref().map_or("null".into(), json_str),
            opt_json(free_fsinfo),
            i.options.fat.code(),
            opt_json(cmp.preferred.map(|p| p + 1)),
            cmp.entries,
            cmp.differing_entries,
            cmp.entries_unreadable_in_some_copy,
            opt_json(cmp.free_clusters()),
            copies.join(","),
            diffs.join(","),
            anomalies.join(",")
        );
    } else {
        println!(
            "{} ({} clústeres de {} B), arranque {} ({}), modo {}",
            b.fat_type,
            b.cluster_count,
            b.cluster_size,
            match i.boot_source {
                BootSource::Primary => "principal".to_string(),
                BootSource::Backup { sector } => format!("copia del sector {sector}"),
            },
            i.primary_boot,
            b.mode.code()
        );
        let backup = match &i.backup_boot {
            BackupState::Invalid(e) => format!("no válida ({e})"),
            s => s.code().to_string(),
        };
        println!("Copia del arranque: {backup}");
        println!(
            "OEM «{}», serie {}, etiqueta {}",
            b.oem_name,
            b.volume_id.map_or("-".into(), |v| format!(
                "{:04X}-{:04X}",
                v >> 16,
                v & 0xFFFF
            )),
            b.volume_label.as_deref().unwrap_or("-")
        );
        println!(
            "Sectores de {} B, {} por clúster, {} reservados, {} FAT de {} sectores, raíz {}, {} sectores, datos desde el sector {}",
            b.bytes_per_sector,
            b.sectors_per_cluster,
            b.reserved_sectors,
            b.num_fats,
            b.fat_sectors,
            if b.root_cluster != 0 {
                format!("en el clúster {}", b.root_cluster)
            } else {
                format!("fija de {} entradas", b.root_entries)
            },
            b.total_sectors,
            b.first_data_sector
        );
        println!(
            "FSInfo: {fsinfo_code}{}",
            free_fsinfo.map_or(String::new(), |f| format!(" ({f} libres según FSInfo)"))
        );
        println!(
            "Tabla usada: {} ({})",
            cmp.preferred
                .map_or("ninguna".into(), |p| format!("FAT{}", p + 1)),
            i.options.fat.code()
        );
        for c in &cmp.copies {
            println!(
                "  FAT{}: cabecera {}, {} entradas ilegibles{}, {} reservadas, {} fuera del volumen, {} defectuosos, {} libres",
                c.copy + 1,
                c.head.code(),
                c.unreadable_entries,
                if c.unreadable_lbas.is_empty() {
                    String::new()
                } else {
                    format!(" (LBA {:?})", c.unreadable_lbas)
                },
                c.reserved_entries,
                c.out_of_range_entries,
                c.bad_clusters,
                c.free_clusters
            );
        }
        println!(
            "Comparación: {} entradas, {} distintas, {} ilegibles en alguna copia",
            cmp.entries, cmp.differing_entries, cmp.entries_unreadable_in_some_copy
        );
        for d in cmp.differences.iter().take(20) {
            let v: Vec<String> = d
                .values
                .iter()
                .map(|x| x.map_or("ilegible".into(), |v| format!("0x{v:X}")))
                .collect();
            println!("  clúster {}: {}", d.cluster, v.join(" / "));
        }
        if let (Some(f), Some(c)) = (free_fsinfo, cmp.free_clusters()) {
            if u64::from(f) != c {
                println!("AVISO: FSInfo dice {f} libres y la tabla usada tiene {c}");
            }
        }
        for a in &i.anomalies {
            println!("ANOMALÍA [{}] {:?}: {a}", a.code(), a.severity());
        }
        println!("Confianza: {:?}", i.confidence());
    }
    if unreadable_fat {
        return Err((3, "alguna tabla FAT tiene sectores ilegibles".into()));
    }
    Ok(())
}

fn time_text(t: TimeField) -> String {
    match t {
        TimeField::Valid(t) => t.to_string(),
        TimeField::Absent => "-".into(),
        TimeField::Invalid { .. } => "no válida".into(),
    }
}

fn time_json(t: TimeField) -> String {
    match t {
        TimeField::Valid(t) => json_str(&t.to_string()),
        _ => "null".into(),
    }
}

fn entry_json(vol: &FatVolume, path: &str, e: &DirEntry) -> String {
    let rec = if e.is_deleted() && !e.is_dir() {
        vol.layout(e)
            .ok()
            .and_then(|l| l.recoverability)
            .map_or("null".into(), |r| format!("\"{}\"", r.code()))
    } else {
        "null".into()
    };
    let units = e.long_name_units.as_ref().map_or("null".into(), |u| {
        format!(
            "[{}]",
            u.iter().map(u16::to_string).collect::<Vec<_>>().join(",")
        )
    });
    format!(
        "{{\"path\":{},\"name\":{},\"short_name\":{},\"long_name_utf16\":{},\"name_source\":\"{}\",\"directory\":{},\"deleted\":{},\"in_deleted_dir\":{},\"first_char_unknown\":{},\"first_char_recovered\":{},\"attributes\":{},\"size\":{},\"first_cluster\":{},\"created\":{},\"modified\":{},\"accessed\":{},\"recoverability\":{},\"lfn_issue\":{}}}",
        json_str(path),
        json_str(&e.name),
        json_str(&e.short_name),
        units,
        match e.name_source {
            mr_api::mr_fs_fat::NameSource::Long => "long",
            mr_api::mr_fs_fat::NameSource::Short => "short",
        },
        e.is_dir(),
        e.deleted,
        e.in_deleted_dir,
        e.first_char_unknown,
        e.first_char_recovered,
        e.attributes,
        e.size,
        e.first_cluster,
        time_json(e.created),
        time_json(e.modified),
        time_json(e.accessed),
        rec,
        e.lfn_issue.map_or("null".into(), |i| format!("\"{}\"", i.code()))
    )
}

fn entry_line(vol: &FatVolume, path: &str, e: &DirEntry) -> String {
    let state = if e.deleted {
        "BORRADO"
    } else if e.in_deleted_dir {
        "EN BORRADO"
    } else {
        "vivo"
    };
    let rec = if e.is_deleted() && !e.is_dir() {
        vol.layout(e)
            .ok()
            .and_then(|l| l.recoverability)
            .map_or(String::new(), |r| format!(" [{}]", r.code()))
    } else {
        String::new()
    };
    format!(
        "{:<10} {} {:>12} {:<22} {:>9} {path}{rec}",
        state,
        e.attr_string(),
        if e.is_dir() {
            "<DIR>".to_string()
        } else {
            e.size.to_string()
        },
        time_text(e.modified),
        e.first_cluster
    )
}

fn ls(
    vol: &FatVolume,
    path: &str,
    recursive: bool,
    deleted: bool,
    json: bool,
) -> Result<(), (u8, String)> {
    let r = mr_api::fat_resolve(vol, path).map_err(fat_err)?;
    let base = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    let mut lines = Vec::new();
    let mut unreadable = 0u64;
    let mut complete = true;
    let mut truncated = false;
    let mut omitted = 0u64;
    let mut problems = Vec::new();
    match &r.entry {
        Some(e) if !e.is_dir() => {
            lines.push(if json {
                entry_json(vol, &base, e)
            } else {
                entry_line(vol, &base, e)
            });
        }
        _ => {
            let dir = match &r.entry {
                None => DirRef::Root,
                Some(e) => vol
                    .subdir(e)
                    .ok_or((1u8, format!("{path}: directorio no válido")))?,
            };
            if recursive {
                let mut visit = |it: &WalkItem| {
                    lines.push(if json {
                        entry_json(vol, &it.path, &it.entry)
                    } else {
                        entry_line(vol, &it.path, &it.entry)
                    });
                    true
                };
                let s = vol
                    .walk(dir, &base, deleted, &mut visit)
                    .map_err(|e| (1u8, e.to_string()))?
                    .ok_or((1u8, "cancelado".to_string()))?;
                unreadable = s.unreadable_slots;
                complete = s.is_complete();
                truncated = s.truncated;
                omitted = s.problems_omitted;
                for p in s.problems {
                    for i in &p.issues {
                        problems.push(format!("{}: {i}", p.path));
                    }
                    for i in &p.slot_issues {
                        problems.push(format!("{}: {i}", p.path));
                    }
                }
                if s.cycles > 0 {
                    problems.push(format!(
                        "{} directorios repetidos (ciclos) no seguidos",
                        s.cycles
                    ));
                }
            } else {
                let l = mr_api::fat_list_dir(vol, dir).map_err(fat_err)?;
                unreadable = l.unreadable_slots();
                complete = l.is_complete();
                omitted = l.slot_counts.omitted;
                for e in l.entries.iter().filter(|e| deleted || !e.is_deleted()) {
                    let p = format!("{base}/{}", e.name);
                    lines.push(if json {
                        entry_json(vol, &p, e)
                    } else {
                        entry_line(vol, &p, e)
                    });
                }
                for i in &l.issues {
                    problems.push(i.to_string());
                }
                for i in &l.slot_issues {
                    problems.push(i.to_string());
                }
            }
        }
    }
    if omitted > 0 {
        problems.push(format!("{omitted} problemas más sin detallar"));
    }
    if truncated {
        problems.push("recorrido incompleto: se alcanzó un límite del árbol".into());
    }
    if json {
        let pj: Vec<String> = problems.iter().map(|p| json_str(p)).collect();
        println!(
            "{{\"entries\":[{}],\"problems\":[{}],\"problems_omitted\":{omitted},\"unreadable_slots\":{unreadable},\"truncated\":{truncated},\"complete\":{complete}}}",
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
    if unreadable > 0 {
        return Err((
            3,
            format!("{unreadable} ranuras de directorio ilegibles (no interpretadas)"),
        ));
    }
    if !complete {
        return Err((3, "listado incompleto: pueden faltar entradas".into()));
    }
    Ok(())
}

fn extract(
    src: mr_api::Source,
    vol: Arc<FatVolume>,
    to: &Path,
    req: FatExtractRequest,
) -> Result<(), (u8, String)> {
    let t = mr_api::start_fat_extract_task(src, vol, to.to_path_buf(), req)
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
        if !f.issues.is_empty() {
            eprintln!("  {}: {}", f.source, f.issues.join(", "));
        }
        for r in f.report.untrusted.iter().take(20) {
            eprintln!("  {}: {r}", f.source);
        }
    }
    for (p, e) in &s.directory_problems {
        eprintln!("PROBLEMA: {p}: {e}");
    }
    if s.directory_problems_omitted > 0 {
        eprintln!(
            "PROBLEMA: {} problemas más de directorios sin detallar",
            s.directory_problems_omitted
        );
    }
    if s.truncated {
        eprintln!("PROBLEMA: recorrido incompleto: se alcanzó un límite del árbol");
    }
    for (p, e) in &s.failed {
        eprintln!("NO ESCRITO: {p}: {e}");
    }
    eprintln!(
        "{} ficheros ({} no íntegros) y {} directorios en {}",
        s.files.len(),
        s.incomplete_files(),
        s.directories,
        mr_api::mr_recover::dest::display_path(&s.root)
    );
    if !s.failed.is_empty() {
        return Err((
            1,
            format!("{} entradas no se pudieron escribir", s.failed.len()),
        ));
    }
    // Un borrado nunca es íntegro verificable (su cadena es una hipótesis), como en `recover`.
    let unverified = s
        .files
        .iter()
        .filter(|f| f.deleted || !f.is_complete())
        .count();
    if unverified > 0 {
        return Err((
            3,
            format!("{unverified} ficheros no son íntegros o son borrados sin cadena verificable"),
        ));
    }
    if !s.tree_is_complete() {
        return Err((
            3,
            "algún directorio no se pudo leer entero: pueden faltar ficheros".into(),
        ));
    }
    Ok(())
}
