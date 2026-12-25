//! `iso-info`, `iso-ls` e `iso-extract` (#94): volúmenes ISO9660 con `mr_fs_iso`.
//!
//! Las opciones propias se separan aquí antes de pasar el resto al analizador común (`--names`,
//! `--session`, `--iso-tolerant`); las opciones de origen son las de siempre.

use std::path::Path;
use std::sync::Arc;

use mr_api::mr_fs_iso::eltorito::{media_name, platform_name};
use mr_api::mr_fs_iso::{
    CopyPolicy, DirEntry, IsoVolume, Namespace, OpenOptions, PathTableCheck, RangeState, TableRead,
    TableWhich, TimeField, ValidationMode, WalkItem,
};
use mr_api::task::{TaskContext, TaskState};
use mr_api::{IsoApiError, IsoExtractRequest};

use crate::json_str;

pub const USAGE: &str = "\
VOLÚMENES ISO9660 (iso-info, iso-ls, iso-extract):
  memrescue-cli iso-info <imagen> [ORIGEN] [OPCIONES ISO] [--json]
  memrescue-cli iso-ls <imagen> [RUTA] [-r] [ORIGEN] [OPCIONES ISO] [--json]
  memrescue-cli iso-extract <imagen> --to DIR [RUTA...] [ORIGEN] [OPCIONES ISO]
  OPCIONES ISO:
  --names auto|rr|joliet|iso
                     árbol que se presenta: auto (por defecto: Rock Ridge si existe, si no
                     Joliet, si no ISO9660), Rock Ridge, Joliet (UCS-2) o ISO9660 (nombres
                     del primario sin «;1»)
  --session N        usar la sesión N (numeración de iso-info, desde 1); por defecto, la
                     secuencia de descriptores del sector 16
  --iso-tolerant     aceptar descriptores que no cumplen ECMA-119 (versión, mitades de ambos
                     órdenes distintas, raíz o tablas fuera del volumen...) e informarlo; sin
                     esta opción se rechazan
  iso-info: descriptores (primario, Joliet, El Torito, UDF, terminador), sesiones, Rock Ridge,
  catálogo de arranque, anomalías y contraste de cada tabla de rutas (copias L y M) con su
  árbol. Código 3 si algún descriptor o tabla de rutas es ilegible, si una tabla no coincide
  con el árbol o si el árbol no se pudo leer entero.
  iso-ls: entradas con atributos (d directorio, l enlace, h oculto, a asociado, m
  multiextensión), tamaño, fecha de modificación y extensión, y entre corchetes lo que impide
  dar la entrada por buena. Código 3 si hay algún problema en los directorios o en alguna
  entrada. Las anomalías del volumen (p. ej. udf_bridge) van a la salida de error.
  iso-extract: copia los ficheros de las RUTAS («/» por defecto) con su estructura a DIR, que se
  crea si no existe y nunca puede ser el origen ni estar dentro de él. Cada fichero se escribe
  con un temporal que se publica completo; nunca se sustituye uno existente (se añade « (2)»).
  Los bytes no fiables (ilegibles, sin extensión, fuera del origen) llevan el patrón BAD!. Los
  enlaces simbólicos se informan y no se crean. Un fichero asociado se escribe con el sufijo
  « (asociado)». Código 0 si todo es íntegro, 3 si algún fichero no lo es (o está comprimido con
  zisofs) o si algún directorio tiene problemas (pueden faltar ficheros), 1 si alguna entrada no
  se pudo escribir.
";

fn split_args(args: Vec<String>) -> Result<(OpenOptions, Vec<String>), String> {
    let mut opts = OpenOptions::default();
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--names" => {
                let v = it.next().ok_or("falta el valor de --names")?;
                opts.namespace = match v.to_ascii_lowercase().as_str() {
                    "auto" => Namespace::Auto,
                    "rr" | "rock-ridge" => Namespace::RockRidge,
                    "joliet" => Namespace::Joliet,
                    "iso" | "iso9660" => Namespace::Iso,
                    _ => return Err(format!("valor no válido para --names: {v}")),
                };
            }
            "--session" => {
                let v = it.next().ok_or("falta el valor de --session")?;
                match v.parse::<u32>() {
                    Ok(n) if n >= 1 => opts.session = Some(n),
                    _ => return Err(format!("valor no válido para --session: {v}")),
                }
            }
            "--iso-tolerant" => opts.mode = ValidationMode::Tolerant,
            _ => rest.push(a),
        }
    }
    Ok((opts, rest))
}

fn iso_err(e: IsoApiError) -> (u8, String) {
    (1, format!("{e} [{}]", e.code()))
}

/// Punto de entrada de los subcomandos `iso-*`.
pub fn run(cmd: &str, args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, format!("{m}\n\n{USAGE}"));
    if !matches!(cmd, "iso-info" | "iso-ls" | "iso-extract") {
        return Err(usage(&format!("comando desconocido: {cmd}")));
    }
    let (opts, rest) = split_args(args).map_err(|e| usage(&e))?;
    let a = crate::parse(rest.into_iter()).map_err(|e| usage(&e))?;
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
        || a.include_reallocated_bytes
        || a.journal.is_some()
        || a.bad_fill.is_some()
        || a.skip_fill.is_some()
        || a.lba.is_some()
        || a.deleted;
    if foreign {
        return Err(usage(&format!("opción no aplicable a {cmd}")));
    }
    if cmd != "iso-ls" && a.recursive {
        return Err(usage("-r solo se aplica a iso-ls"));
    }
    if cmd != "iso-extract" && a.to.is_some() {
        return Err(usage("--to solo se aplica a iso-extract"));
    }
    if cmd == "iso-extract" && a.json {
        return Err(usage("iso-extract no admite --json"));
    }
    let (image, paths) = match a.positional.split_first() {
        Some((i, p)) => (i.clone(), p.to_vec()),
        None => return Err(usage("falta la imagen")),
    };
    if cmd != "iso-extract" && paths.len() > 1 {
        return Err(usage("se esperaba como mucho una ruta"));
    }
    let src = crate::open_src(&a, &image).map_err(|e| (1, e.to_string()))?;
    let vol = Arc::new(mr_api::iso_open(&src, opts).map_err(iso_err)?);
    match cmd {
        "iso-info" => info(&vol, a.json),
        "iso-ls" => {
            let path = paths.first().map_or("/", String::as_str);
            ls(&vol, path, a.recursive, a.json)
        }
        _ => {
            let to =
                a.to.clone()
                    .ok_or_else(|| usage("iso-extract necesita --to DIR"))?;
            extract(
                src,
                vol,
                &to,
                IsoExtractRequest {
                    paths,
                    policy: CopyPolicy::default(),
                },
            )
        }
    }
}

fn time_text(t: TimeField) -> String {
    match t {
        TimeField::Valid(t) => t.to_string(),
        TimeField::Absent => "-".into(),
        TimeField::Invalid => "no válida".into(),
    }
}

fn time_json(t: TimeField) -> String {
    match t {
        TimeField::Valid(t) => json_str(&t.to_string()),
        _ => "null".into(),
    }
}

fn table_text(c: &PathTableCheck) -> String {
    let copy = |name: &str, t: &mr_api::mr_fs_iso::TableCopy| match &t.state {
        TableRead::Unreadable { lbas } => format!("{name} ilegible (LBA {lbas:?})"),
        s => format!("{name} {}", s.code()),
    };
    format!(
        "{} ({} B): {}, {}; copias iguales: {}; {} entradas y {} directorios en el árbol; \
         faltan en el árbol {}, faltan en la tabla {}, distintos {}{}",
        match c.which {
            TableWhich::Primary => "primario",
            TableWhich::Joliet => "Joliet",
        },
        c.size,
        copy("L", &c.l),
        copy("M", &c.m),
        c.copies_equal
            .map_or("-".into(), |b| if b { "sí" } else { "NO" }.to_string()),
        c.entries,
        c.tree_directories,
        c.missing_in_tree.len(),
        c.missing_in_table.len(),
        c.mismatched.len(),
        if c.tree_incomplete {
            " (árbol incompleto: sectores ilegibles, registros dañados, otro volumen o límite)"
        } else {
            ""
        }
    )
}

fn table_json(c: &PathTableCheck) -> String {
    let list = |v: &[(String, u32)]| {
        v.iter()
            .map(|(p, x)| format!("{{\"path\":{},\"block\":{x}}}", json_str(p)))
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "{{\"which\":\"{}\",\"size\":{},\"l\":{{\"location\":{},\"state\":\"{}\"}},\"m\":{{\"location\":{},\"state\":\"{}\"}},\"copies_equal\":{},\"used\":{},\"entries\":{},\"tree_directories\":{},\"consistent\":{},\"tree_incomplete\":{},\"missing_in_tree\":[{}],\"missing_in_table\":[{}],\"mismatched\":[{}]}}",
        match c.which {
            TableWhich::Primary => "primary",
            TableWhich::Joliet => "joliet",
        },
        c.size,
        c.l.location,
        c.l.state.code(),
        c.m.location,
        c.m.state.code(),
        c.copies_equal.map_or("null".into(), |b| b.to_string()),
        c.used.map_or("null".into(), |u| format!("\"{u}\"")),
        c.entries,
        c.tree_directories,
        c.consistent(),
        c.tree_incomplete,
        list(&c.missing_in_tree),
        list(&c.missing_in_table),
        list(&c.mismatched)
    )
}

fn info(vol: &IsoVolume, json: bool) -> Result<(), (u8, String)> {
    let i = vol.info();
    let d = i.descriptor();
    let checks = mr_api::iso_check_path_tables(vol, &TaskContext::detached()).map_err(iso_err)?;
    let unreadable_vd = i.descriptors.iter().any(|s| s.state.code() == "unreadable");
    let bad_tables = checks
        .iter()
        .any(|c| c.unreadable() || !c.consistent() || c.tree_incomplete);
    if json {
        let slots: Vec<String> = i
            .descriptors
            .iter()
            .map(|s| {
                format!(
                    "{{\"sector\":{},\"state\":\"{}\",\"text\":{}}}",
                    s.sector,
                    s.state.code(),
                    json_str(&s.state.to_string())
                )
            })
            .collect();
        let sessions: Vec<String> = i
            .sessions
            .iter()
            .map(|s| {
                format!(
                    "{{\"number\":{},\"start\":{},\"volume_space_size\":{},\"root_extent\":{},\"volume_id\":{},\"created\":{},\"at_sector_16\":{},\"size_is_relative\":{}}}",
                    s.number,
                    s.start,
                    s.volume_space_size,
                    s.root_extent,
                    json_str(&s.volume_id),
                    time_json(s.created),
                    s.at_sector_16,
                    s.size_is_relative
                        .map_or("null".into(), |r| r.to_string())
                )
            })
            .collect();
        let boot = i.boot.as_ref().map_or("null".into(), |c| {
            let e: Vec<String> = c
                .entries
                .iter()
                .map(|e| {
                    format!(
                        "{{\"platform\":\"{}\",\"bootable\":{},\"media\":\"{}\",\"load_rba\":{},\"sector_count\":{}}}",
                        platform_name(e.platform),
                        e.bootable,
                        media_name(e.media),
                        e.load_rba,
                        e.sector_count
                    )
                })
                .collect();
            format!(
                "{{\"catalog_block\":{},\"id\":{},\"entries\":[{}]}}",
                c.catalog_block,
                json_str(&c.id_string),
                e.join(",")
            )
        });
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
        let tables: Vec<String> = checks.iter().map(table_json).collect();
        println!(
            "{{\"namespace\":\"{}\",\"mode\":\"{}\",\"volume_id\":{},\"system_id\":{},\"publisher\":{},\"preparer\":{},\"application\":{},\"block_size\":{},\"volume_space_size\":{},\"volume_bytes\":{},\"created\":{},\"modified\":{},\"joliet_level\":{},\"rock_ridge\":{},\"session_in_use\":{},\"sessions\":[{}],\"descriptors\":[{}],\"boot\":{},\"path_tables\":[{}],\"anomalies\":[{}]}}",
            i.namespace.code(),
            i.options.mode.code(),
            json_str(&d.volume_id),
            json_str(&d.system_id),
            json_str(&d.publisher_id),
            json_str(&d.preparer_id),
            json_str(&d.application_id),
            d.block_size,
            d.volume_space_size,
            d.volume_bytes(),
            time_json(d.created),
            time_json(d.modified),
            i.joliet
                .as_ref()
                .and_then(|j| j.joliet_level)
                .map_or("null".into(), |l| l.to_string()),
            i.rock_ridge.as_ref().map_or("null".into(), |r| format!(
                "{{\"skip\":{},\"extensions\":[{}]}}",
                r.skip,
                r.extensions
                    .iter()
                    .map(|e| json_str(e))
                    .collect::<Vec<_>>()
                    .join(",")
            )),
            i.session_in_use.map_or("null".into(), |s| s.to_string()),
            sessions.join(","),
            slots.join(","),
            boot,
            tables.join(","),
            anomalies.join(",")
        );
    } else {
        println!(
            "ISO9660 «{}», {} bloques de {} B ({} B), árbol {}, modo {}",
            d.volume_id,
            d.volume_space_size,
            d.block_size,
            d.volume_bytes(),
            i.namespace.code(),
            i.options.mode.code()
        );
        println!(
            "Sistema «{}», editor «{}», preparador «{}», aplicación «{}»",
            d.system_id, d.publisher_id, d.preparer_id, d.application_id
        );
        println!(
            "Creado {}, modificado {}",
            time_text(d.created),
            time_text(d.modified)
        );
        println!(
            "Joliet: {}; Rock Ridge: {}",
            i.joliet
                .as_ref()
                .and_then(|j| j.joliet_level)
                .map_or("no".into(), |l| format!("nivel {l}")),
            i.rock_ridge.as_ref().map_or("no".into(), |r| format!(
                "sí ({})",
                if r.extensions.is_empty() {
                    "sin ER".to_string()
                } else {
                    r.extensions.join(", ")
                }
            ))
        );
        for s in &i.descriptors {
            println!("  sector {}: {}", s.sector, s.state);
        }
        for s in &i.sessions {
            println!(
                "Sesión {}: desde el sector {}, {} bloques, raíz en el bloque {}, «{}»{}{}",
                s.number,
                s.start,
                s.volume_space_size,
                s.root_extent,
                s.volume_id,
                if s.at_sector_16 { " (sector 16)" } else { "" },
                if i.session_in_use == Some(s.number) {
                    " [en uso]"
                } else {
                    ""
                }
            );
        }
        if let Some(c) = &i.boot {
            println!(
                "El Torito: catálogo en el bloque {}, «{}»",
                c.catalog_block, c.id_string
            );
            for e in &c.entries {
                println!(
                    "  {} {}, {}, imagen en el bloque {} ({} sectores de 512 B)",
                    platform_name(e.platform),
                    if e.bootable {
                        "arrancable"
                    } else {
                        "no arrancable"
                    },
                    media_name(e.media),
                    e.load_rba,
                    e.sector_count
                );
            }
        }
        for c in &checks {
            println!("Tabla de rutas {}", table_text(c));
            for (p, b) in c.missing_in_tree.iter().take(20) {
                println!("  solo en la tabla: {p} (bloque {b})");
            }
            for (p, b) in c.missing_in_table.iter().take(20) {
                println!("  solo en el árbol: {p} (bloque {b})");
            }
            for (p, b) in c.mismatched.iter().take(20) {
                println!("  distinto: {p} (bloque {b})");
            }
        }
        for a in &i.anomalies {
            println!("ANOMALÍA [{}] {:?}: {a}", a.code(), a.severity());
        }
        println!("Confianza: {:?}", i.confidence());
    }
    if unreadable_vd || bad_tables {
        return Err((
            3,
            "algún descriptor, tabla de rutas o directorio es ilegible o la tabla no coincide con \
             el árbol"
                .into(),
        ));
    }
    Ok(())
}

/// Lo que impide dar la entrada por buena (códigos de los problemas de disposición y listado).
fn entry_issues(e: &DirEntry) -> Vec<&'static str> {
    let mut v = Vec::new();
    if !e.complete {
        v.push("multi_extent_incomplete");
    }
    if !e.start_verified {
        v.push("start_unverified");
    }
    if e.other_volume().is_some() {
        v.push("other_volume");
    } else if e.is_unavailable_dir() {
        v.push("rr_relocation_target");
    }
    v
}

/// Anomalías del volumen a la salida de error, para que `iso-ls` e `iso-extract` no las callen.
fn print_anomalies(vol: &IsoVolume) {
    for a in &vol.info().anomalies {
        eprintln!("ANOMALÍA [{}]: {a}", a.code());
        if a.code() == "udf_bridge" {
            eprintln!(
                "  El contenido UDF no se lee: el árbol ISO9660 puede tener menos ficheros que el UDF."
            );
        }
    }
}

fn entry_json(path: &str, e: &DirEntry) -> String {
    let rr = e.rock.as_ref().map_or("null".into(), |r| {
        format!(
            "{{\"mode\":{},\"uid\":{},\"gid\":{},\"links\":{},\"symlink\":{},\"zisofs\":{}}}",
            r.mode.map_or("null".into(), |m| m.to_string()),
            r.uid.map_or("null".into(), |m| m.to_string()),
            r.gid.map_or("null".into(), |m| m.to_string()),
            r.links.map_or("null".into(), |m| m.to_string()),
            e.symlink_target().map_or("null".into(), |s| json_str(&s)),
            r.zisofs.is_some()
        )
    });
    let issues = entry_issues(e);
    let ext: Vec<String> = e
        .extents
        .iter()
        .map(|x| format!("{{\"block\":{},\"size\":{}}}", x.block, x.size))
        .collect();
    format!(
        "{{\"path\":{},\"name\":{},\"name_source\":\"{}\",\"version\":{},\"directory\":{},\"symlink\":{},\"hidden\":{},\"associated\":{},\"size\":{},\"complete\":{},\"issues\":[{}],\"other_volume\":{},\"relocated\":{},\"modified\":{},\"extents\":[{}],\"rock_ridge\":{}}}",
        json_str(path),
        json_str(&e.name),
        e.name_source.code(),
        e.version.map_or("null".into(), |v| v.to_string()),
        e.is_dir(),
        e.is_symlink(),
        e.is_hidden(),
        e.is_associated(),
        e.size,
        issues.is_empty(),
        issues
            .iter()
            .map(|i| json_str(i))
            .collect::<Vec<_>>()
            .join(","),
        e.other_volume().map_or("null".into(), |v| v.to_string()),
        e.relocated,
        time_json(e.modified()),
        ext.join(","),
        rr
    )
}

fn entry_line(path: &str, e: &DirEntry) -> String {
    let size = if e.is_dir() {
        "<DIR>".to_string()
    } else {
        e.size.to_string()
    };
    let target = e
        .symlink_target()
        .map_or(String::new(), |t| format!(" -> {t}"));
    let issues = entry_issues(e);
    let marks = if issues.is_empty() {
        String::new()
    } else {
        format!(" [{}]", issues.join("; "))
    };
    format!(
        "{} {:>12} {:<26} {:>9} {path}{target}{marks}",
        e.attr_string(),
        size,
        time_text(e.modified()),
        e.extents.first().map_or(0, |x| x.block)
    )
}

fn ls(vol: &IsoVolume, path: &str, recursive: bool, json: bool) -> Result<(), (u8, String)> {
    let r = mr_api::iso_resolve(vol, path).map_err(iso_err)?;
    let base = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    let mut lines = Vec::new();
    let mut unreadable = 0usize;
    let mut problems = Vec::new();
    let bad_entries = std::cell::Cell::new(0usize);
    let line = |p: &str, e: &DirEntry| {
        if !entry_issues(e).is_empty() {
            bad_entries.set(bad_entries.get() + 1);
        }
        if json {
            entry_json(p, e)
        } else {
            entry_line(p, e)
        }
    };
    match &r.entry {
        Some(e) if !e.is_dir() => {
            lines.push(line(&base, e));
            problems.extend(vol.layout(e).issues.iter().map(|i| format!("{base}: {i}")));
        }
        // Un directorio no legible se muestra como tal, no como vacío.
        Some(e) if e.is_unavailable_dir() => lines.push(line(&base, e)),
        _ => {
            let dir = match &r.entry {
                None => vol.root(),
                Some(e) => vol
                    .subdir(e)
                    .ok_or((1u8, format!("{path}: directorio no válido")))?,
            };
            if recursive {
                let mut visit = |it: &WalkItem| {
                    lines.push(line(&it.path, &it.entry));
                    true
                };
                let s = vol
                    .walk(dir, &base, &mut visit)
                    .map_err(|e| (1u8, e.to_string()))?
                    .ok_or((1u8, "cancelado".to_string()))?;
                unreadable = s.unreadable_sectors();
                for p in &s.problems {
                    for i in &p.issues {
                        problems.push(format!("{}: {i}", p.path));
                    }
                }
                if s.cycles > 0 {
                    problems.push(format!(
                        "{} directorios repetidos (ciclos) no seguidos",
                        s.cycles
                    ));
                }
                if s.depth_limited > 0 || s.truncated {
                    problems.push("el recorrido se detuvo en un límite".into());
                }
            } else {
                let l = mr_api::iso_list_dir(vol, dir).map_err(iso_err)?;
                unreadable = l.unreadable_sectors();
                for e in &l.entries {
                    lines.push(line(&format!("{base}/{}", e.name), e));
                }
                for i in &l.issues {
                    problems.push(i.to_string());
                }
            }
        }
    }
    if json {
        let pj: Vec<String> = problems.iter().map(|p| json_str(p)).collect();
        let anomalies: Vec<String> = vol
            .info()
            .anomalies
            .iter()
            .map(|a| json_str(a.code()))
            .collect();
        println!(
            "{{\"namespace\":\"{}\",\"anomalies\":[{}],\"entries\":[{}],\"problems\":[{}],\"unreadable_sectors\":{unreadable}}}",
            vol.info().namespace.code(),
            anomalies.join(","),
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
        print_anomalies(vol);
    }
    if unreadable > 0 {
        return Err((
            3,
            format!("{unreadable} sectores de directorio ilegibles (no interpretados)"),
        ));
    }
    let bad = bad_entries.get();
    if bad > 0 || !problems.is_empty() {
        return Err((
            3,
            format!(
                "{} problemas en los directorios y {bad} entradas no íntegras",
                problems.len()
            ),
        ));
    }
    Ok(())
}

fn extract(
    src: mr_api::Source,
    vol: Arc<IsoVolume>,
    to: &Path,
    req: IsoExtractRequest,
) -> Result<(), (u8, String)> {
    print_anomalies(&vol);
    let t = mr_api::start_iso_extract_task(src, vol, to.to_path_buf(), req)
        .map_err(|e| (1u8, e.to_string()))?;
    let s = t.wait().map_err(|e| (1u8, e.to_string()))?;
    if t.state() == TaskState::Cancelled {
        return Err((1, "cancelado".into()));
    }
    for f in &s.files {
        let mut flags: Vec<String> = f.issues.clone();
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
        for r in f.report.untrusted.iter().take(20) {
            eprintln!("  {}: {r}", f.source);
        }
    }
    for (p, e) in &s.skipped {
        eprintln!("OMITIDO: {p}: {e}");
    }
    for (p, e) in &s.directory_problems {
        eprintln!("PROBLEMA: {p}: {e}");
    }
    for (p, e) in &s.failed {
        eprintln!("NO ESCRITO: {p}: {e}");
    }
    eprintln!(
        "{} ficheros ({} no íntegros), {} directorios y {} omitidos en {}",
        s.files.len(),
        s.incomplete_files(),
        s.directories,
        s.skipped.len(),
        mr_api::mr_recover::dest::display_path(&s.root)
    );
    if !s.failed.is_empty() {
        return Err((
            1,
            format!("{} entradas no se pudieron escribir", s.failed.len()),
        ));
    }
    let bad = s.incomplete_files();
    if bad > 0 {
        return Err((3, format!("{bad} ficheros no son íntegros")));
    }
    if !s.is_complete() {
        return Err((
            3,
            format!(
                "{} problemas en los directorios: pueden faltar ficheros",
                s.directory_problems.len()
            ),
        ));
    }
    Ok(())
}
