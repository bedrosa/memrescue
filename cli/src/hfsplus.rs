//! `hfsplus-info`, `hfsplus-ls` y `hfsplus-extract` (#93): volúmenes HFS+ y HFSX con
//! `mr_fs_hfsplus`.
//!
//! Las opciones propias se separan aquí antes de pasar el resto al analizador común (`--header`,
//! `--tolerant-hfs`, `--no-rsrc`); las opciones de origen son las de siempre.

use std::path::Path;
use std::sync::Arc;

use mr_api::mr_fs_hfsplus::fork::DEFAULT_FILL;
use mr_api::mr_fs_hfsplus::{
    AlternateState, CatalogEntry, CopyPolicy, ForkKind, HeaderChoice, HfsVolume, LinkKind, Mode,
    OpenOptions, RangeState, WalkItem, ROOT_ID,
};
use mr_api::task::{TaskContext, TaskState};
use mr_api::{HfsApiError, HfsExtractRequest};

use crate::json_str;

pub const USAGE: &str = "\
VOLÚMENES HFS+ Y HFSX (hfsplus-info, hfsplus-ls, hfsplus-extract):
  memrescue-cli hfsplus-info <imagen> [ORIGEN] [OPCIONES HFS+] [--deleted] [--json]
  memrescue-cli hfsplus-ls <imagen> [RUTA] [-r] [--deleted] [ORIGEN] [OPCIONES HFS+] [--json]
  memrescue-cli hfsplus-extract <imagen> --to DIR [RUTA...] [--deleted] [--no-rsrc]
                                [--include-reallocated-bytes] [ORIGEN] [OPCIONES HFS+]
  OPCIONES HFS+:
  --header auto|primary|alternate
                     cabecera del volumen: auto (por defecto: la principal y, si no es
                     utilizable, la alternativa del final del volumen) o una concreta
  --tolerant-hfs     aceptar una cabecera o un árbol B que no cumplen TN1150 (versión, nodos del
                     catálogo de menos de 4 KiB, atributos del árbol...) e informarlo; sin esta
                     opción se rechazan
  hfsplus-info: cabecera usada y estado de la otra, variante (HFS+, HFSX y si distingue
  mayúsculas), envoltorio HFS, bloques, ficheros especiales, cabecera de cada árbol B, carpetas
  privadas de los enlaces duros, bloques defectuosos y anomalías; con --deleted, además, la
  búsqueda de registros borrados (nodos recorridos, libres, ilegibles, copias viejas
  descartadas).
  hfsplus-ls: entradas vivas (y borradas con --deleted) con tipo, tamaño (descomprimido si es
  decmpfs), fecha de modificación, CNID, enlaces y, en los borrados, de dónde sale el registro
  (free_node, node_slack, damaged_node) y la recuperabilidad (full, likely, partial, none).
  Una entrada RESCATADO es viva: su registro sale de una hoja dañada del catálogo y su hilo la
  confirma. Código 3 si pueden faltar entradas (nodos o registros del catálogo que no se
  pudieron usar) o si no se conoce el contenido de alguna viva.
  hfsplus-extract: copia los ficheros de las RUTAS («/» por defecto) con su estructura a DIR, que
  se crea si no existe y nunca puede ser el origen ni estar dentro de él. El fork de recursos va
  a «nombre.rsrc» (salvo --no-rsrc) y los comprimidos con decmpfs se escriben descomprimidos (si
  no se puede del todo, además va su fork de recursos en crudo a «nombre.rsrc»);
  los enlaces simbólicos no se crean (se listan con su destino). Nunca se sustituye un fichero
  existente (se añade « (2)» o « (borrado)»). Los bytes no fiables (ilegibles, sin tramo, fuera
  del origen, no descomprimibles y posiblemente sobrescritos) llevan el patrón BAD! salvo
  --include-reallocated-bytes para los posiblemente sobrescritos. Código 0 si todo es íntegro, 3
  si algún fichero no lo es o es un borrado, si pueden faltar entradas (problemas del catálogo)
  o si no se pudo leer el destino de un enlace simbólico, y 1 si alguna entrada no se pudo
  escribir o no se conoce su contenido (enlace duro sin nodo, comprimido sin atributo legible).
";

struct HfsArgs {
    opts: OpenOptions,
    no_rsrc: bool,
    rest: Vec<String>,
}

fn split_args(args: Vec<String>) -> Result<HfsArgs, String> {
    let mut opts = OpenOptions::default();
    let mut no_rsrc = false;
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--header" => {
                let v = it.next().ok_or("falta el valor de --header")?;
                opts.header = match v.to_ascii_lowercase().as_str() {
                    "auto" => HeaderChoice::Auto,
                    "primary" => HeaderChoice::Primary,
                    "alternate" => HeaderChoice::Alternate,
                    _ => return Err(format!("valor no válido para --header: {v}")),
                };
            }
            "--tolerant-hfs" => opts.mode = Mode::Tolerant,
            "--no-rsrc" => no_rsrc = true,
            _ => rest.push(a),
        }
    }
    Ok(HfsArgs {
        opts,
        no_rsrc,
        rest,
    })
}

fn hfs_err(e: HfsApiError) -> (u8, String) {
    (1, format!("{e} [{}]", e.code()))
}

/// Punto de entrada de los subcomandos `hfsplus-*`.
pub fn run(cmd: &str, args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, format!("{m}\n\n{USAGE}"));
    if !matches!(cmd, "hfsplus-info" | "hfsplus-ls" | "hfsplus-extract") {
        return Err(usage(&format!("comando desconocido: {cmd}")));
    }
    let ha = split_args(args).map_err(|e| usage(&e))?;
    let a = crate::parse(ha.rest.into_iter()).map_err(|e| usage(&e))?;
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
    if cmd != "hfsplus-ls" && a.recursive {
        return Err(usage("-r solo se aplica a hfsplus-ls"));
    }
    if cmd != "hfsplus-extract" && (a.to.is_some() || a.include_reallocated_bytes || ha.no_rsrc) {
        return Err(usage(
            "--to, --no-rsrc e --include-reallocated-bytes solo se aplican a hfsplus-extract",
        ));
    }
    if cmd == "hfsplus-extract" && a.json {
        return Err(usage("hfsplus-extract no admite --json"));
    }
    let (image, paths) = match a.positional.split_first() {
        Some((i, p)) => (i.clone(), p.to_vec()),
        None => return Err(usage("falta la imagen")),
    };
    if cmd != "hfsplus-extract" && paths.len() > (cmd == "hfsplus-ls") as usize {
        return Err(usage("demasiados argumentos"));
    }
    let src = crate::open_src(&a, &image).map_err(|e| (1, e.to_string()))?;
    let vol = Arc::new(mr_api::hfs_open(&src, ha.opts).map_err(hfs_err)?);
    match cmd {
        "hfsplus-info" => info(&vol, a.deleted, a.json),
        "hfsplus-ls" => {
            let path = paths.first().map_or("/", String::as_str);
            ls(&vol, path, a.recursive, a.deleted, a.json)
        }
        _ => {
            let to =
                a.to.clone()
                    .ok_or_else(|| usage("hfsplus-extract necesita --to DIR"))?;
            extract(
                src,
                vol,
                &to,
                HfsExtractRequest {
                    paths,
                    include_deleted: a.deleted,
                    resource_forks: !ha.no_rsrc,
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

fn info(vol: &HfsVolume, deleted: bool, json: bool) -> Result<(), (u8, String)> {
    let i = vol.info();
    let h = &i.header;
    let scan = if deleted {
        Some(mr_api::hfs_deleted(vol, &TaskContext::detached()).map_err(hfs_err)?)
    } else {
        None
    };
    let alt = match &i.alternate {
        AlternateState::Differs(d) => format!("differs ({})", d.join(", ")),
        s => s.code().to_string(),
    };
    let trees = [
        ("catalog", Some(i.catalog)),
        ("extents", i.extents),
        ("attributes", i.attributes),
    ];
    if json {
        let tj: Vec<String> = trees
            .iter()
            .map(|(n, t)| match t {
                None => format!("\"{n}\":null"),
                Some(t) => format!(
                    "\"{n}\":{{\"depth\":{},\"root\":{},\"leaf_records\":{},\"node_size\":{},\"total_nodes\":{},\"free_nodes\":{},\"key_compare_type\":{}}}",
                    t.depth, t.root, t.leaf_records, t.node_size, t.total_nodes, t.free_nodes, t.key_compare_type
                ),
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
        let sj = scan.as_ref().map_or("null".into(), |s| {
            format!(
                "{{\"entries\":{},\"nodes_scanned\":{},\"free_nodes\":{},\"unreadable_nodes\":{:?},\"unreadable_count\":{},\"unreachable_nodes\":{},\"incomplete\":{},\"stale_live_copies\":{},\"duplicates\":{},\"truncated\":{}}}",
                s.entries.len(),
                s.nodes_scanned,
                s.free_nodes,
                s.unreadable_nodes,
                s.unreadable_count,
                s.unreachable_nodes,
                s.incomplete().map_or("null".into(), |e| json_str(&e)),
                s.stale_live_copies,
                s.duplicates,
                s.truncated
            )
        });
        println!(
            "{{\"flavor\":\"{}\",\"version\":{},\"case_sensitive\":{},\"mode\":\"{}\",\"header_source\":\"{}\",\"primary_header\":\"{}\",\"alternate_header\":{},\"wrapper_offset\":{},\"block_size\":{},\"total_blocks\":{},\"free_blocks\":{},\"file_count\":{},\"folder_count\":{},\"next_catalog_id\":{},\"attributes\":{},\"last_mounted_version\":{},\"journaled\":{},\"created\":{},\"modified\":{},\"private_data_dir\":{},\"private_dir_dir\":{},\"bad_block_extents\":{},\"trees\":{{{}}},\"deleted\":{sj},\"anomalies\":[{}]}}",
            h.flavor.code(),
            h.version,
            i.case_sensitive,
            h.mode.code(),
            i.source.code(),
            i.primary.code(),
            json_str(&alt),
            opt_json(i.wrapper.map(|w| w.offset)),
            h.block_size,
            h.total_blocks,
            h.free_blocks,
            h.file_count,
            h.folder_count,
            h.next_catalog_id,
            h.attributes,
            json_str(&h.last_mounted_text()),
            h.has(mr_api::mr_fs_hfsplus::header::attr::JOURNALED),
            json_str(&h.create_date.to_string()),
            json_str(&h.modify_date.to_string()),
            opt_json(i.private_data_dir),
            opt_json(i.private_dir_dir),
            i.bad_blocks.len(),
            tj.join(","),
            anomalies.join(",")
        );
    } else {
        println!(
            "{} versión {} ({}), cabecera {} (principal: {}; alternativa: {alt}), modo {}",
            h.flavor,
            h.version,
            if i.case_sensitive {
                "distingue mayúsculas"
            } else {
                "no distingue mayúsculas"
            },
            i.source.code(),
            i.primary,
            h.mode.code()
        );
        if let Some(w) = i.wrapper {
            println!(
                "Dentro de un envoltorio HFS: volumen desde el byte {}",
                w.offset
            );
        }
        println!(
            "Bloques de {} B: {} en total, {} libres; {} ficheros y {} carpetas; siguiente CNID {}",
            h.block_size,
            h.total_blocks,
            h.free_blocks,
            h.file_count,
            h.folder_count,
            h.next_catalog_id
        );
        println!(
            "Último montaje «{}», atributos 0x{:08X}, creado {} (hora local), modificado {}",
            h.last_mounted_text(),
            h.attributes,
            h.create_date,
            h.modify_date
        );
        for (n, t) in trees {
            match t {
                None => println!("Árbol {n}: no hay"),
                Some(t) => println!(
                    "Árbol {n}: profundidad {}, raíz {}, {} registros hoja, nodos de {} B, {} nodos ({} libres)",
                    t.depth, t.root, t.leaf_records, t.node_size, t.total_nodes, t.free_nodes
                ),
            }
        }
        println!(
            "Carpetas privadas de enlaces duros: ficheros {}, directorios {}",
            opt_json(i.private_data_dir),
            opt_json(i.private_dir_dir)
        );
        if !i.bad_blocks.is_empty() {
            println!("Tramos de bloques defectuosos: {}", i.bad_blocks.len());
        }
        if let Some(s) = &scan {
            println!(
                "Borrados: {} registros ({} nodos recorridos, {} libres, {} ilegibles, {} copias viejas de vivos y {} duplicados descartados{})",
                s.entries.len(),
                s.nodes_scanned,
                s.free_nodes,
                s.unreadable_count,
                s.stale_live_copies,
                s.duplicates,
                if s.truncated { ", lista cortada" } else { "" }
            );
        }
        for a in &i.anomalies {
            println!("ANOMALÍA [{}] {:?}: {a}", a.code(), a.severity());
        }
        println!("Confianza: {:?}", i.confidence());
    }
    if let Some(e) = scan.and_then(|s| s.incomplete()) {
        return Err((3, format!("búsqueda de borrados incompleta: {e}")));
    }
    Ok(())
}

struct Row {
    size: u64,
    rec: Option<&'static str>,
    method: Option<String>,
    issues: Vec<&'static str>,
    /// El contenido de una entrada viva no se conoce (el tamaño 0 no es real).
    unavailable: bool,
}

fn row(vol: &HfsVolume, e: &CatalogEntry) -> Row {
    if e.is_dir() || e.is_synthetic() {
        return Row {
            size: 0,
            rec: None,
            method: None,
            issues: Vec::new(),
            unavailable: false,
        };
    }
    match vol.content(e, ForkKind::Data) {
        Ok(c) => Row {
            size: c.size(),
            rec: c.recoverability().map(|r| r.code()),
            method: c.method().map(|m| m.code()),
            issues: c.issue_codes(),
            unavailable: e.is_allocated() && c.unavailable().is_some(),
        },
        Err(err) => Row {
            size: e.data_size(),
            rec: None,
            method: None,
            issues: vec![err.code()],
            unavailable: e.is_allocated(),
        },
    }
}

fn kind_code(e: &CatalogEntry) -> &'static str {
    match e.link {
        LinkKind::Symbolic => "symlink",
        LinkKind::Hard { .. } => "hard_link",
        LinkKind::Directory { .. } => "dir_link",
        LinkKind::None if e.is_dir() => "dir",
        LinkKind::None => "file",
    }
}

fn entry_json(path: &str, e: &CatalogEntry, r: Row) -> String {
    let d = e.deleted;
    format!(
        "{{\"path\":{},\"name\":{},\"name_utf16\":[{}],\"kind\":\"{}\",\"deleted\":{},\"cnid\":{},\"parent_id\":{},\"size\":{},\"rsrc_size\":{},\"compressed\":{},\"method\":{},\"modified\":{},\"created\":{},\"mode\":{},\"link_target\":{},\"origin\":{},\"live_thread\":{},\"parent_state\":{},\"recoverability\":{},\"issues\":[{}]}}",
        json_str(path),
        json_str(&e.name),
        e.name_units.iter().map(u16::to_string).collect::<Vec<_>>().join(","),
        kind_code(e),
        e.is_deleted(),
        e.cnid,
        e.parent_id,
        r.size,
        e.resource_fork.logical_size,
        e.is_compressed(),
        r.method.map_or("null".into(), |m| json_str(&m)),
        json_str(&e.content_mod_date.to_string()),
        json_str(&e.create_date.to_string()),
        e.bsd.file_mode,
        opt_json(e.link_target),
        d.map_or("null".into(), |d| format!("\"{}\"", d.origin.code())),
        opt_json(d.map(|d| d.live_thread)),
        d.map_or("null".into(), |d| format!("\"{}\"", d.parent.code())),
        r.rec.map_or("null".into(), |x| format!("\"{x}\"")),
        r.issues.iter().map(|i| format!("\"{i}\"")).collect::<Vec<_>>().join(",")
    )
}

fn entry_line(vol: &HfsVolume, path: &str, e: &CatalogEntry, r: Row) -> String {
    let state = match e.deleted {
        Some(d) if d.live_thread => format!("RESCATADO:{}", d.origin.code()),
        Some(d) => format!("BORRADO:{}", d.origin.code()),
        None => "vivo".into(),
    };
    let mut extra = Vec::new();
    if let Some(m) = &r.method {
        extra.push(format!("decmpfs {m}"));
    }
    if e.resource_fork.logical_size > 0 {
        extra.push(format!("recursos {} B", e.resource_fork.logical_size));
    }
    if let Some(x) = r.rec {
        extra.push(x.to_string());
    }
    if e.is_symlink() {
        if let Ok(Some(t)) = vol.symlink_target(e) {
            extra.push(format!("-> {t}"));
        }
    }
    extra.extend(r.issues.iter().map(|i| i.to_string()));
    format!(
        "{:<22} {:<9} {:>12} {:<19} {:>8} {path}{}",
        state,
        kind_code(e),
        if e.is_dir() {
            "<DIR>".to_string()
        } else {
            r.size.to_string()
        },
        e.content_mod_date.to_string(),
        e.cnid,
        if extra.is_empty() {
            String::new()
        } else {
            format!(" [{}]", extra.join("; "))
        }
    )
}

fn ls(
    vol: &HfsVolume,
    path: &str,
    recursive: bool,
    deleted: bool,
    json: bool,
) -> Result<(), (u8, String)> {
    let r = mr_api::hfs_resolve(vol, path).map_err(hfs_err)?;
    let base = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    let mut lines = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut tree_damage = 0usize;
    let mut unavailable = 0usize;
    let mut line = |p: &str, e: &CatalogEntry| {
        let r = row(vol, e);
        unavailable += usize::from(r.unavailable);
        if json {
            entry_json(p, e, r)
        } else {
            entry_line(vol, p, e, r)
        }
    };
    match &r.entry {
        Some(e) if !e.is_dir() => lines.push(line(&base, e)),
        _ => {
            let dir = match &r.entry {
                None => ROOT_ID,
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
                    .walk(dir, &base, deleted, &mut visit)
                    .map_err(|e| (1u8, e.to_string()))?
                    .ok_or((1u8, "cancelado".to_string()))?;
                for (p, i) in s.problems {
                    tree_damage += 1;
                    problems.push(format!("{p}: {i}"));
                }
                for (p, first) in s.not_followed {
                    problems.push(format!("{p}: misma carpeta que {first} (no se repite)"));
                }
            } else {
                let l = mr_api::hfs_list_dir(vol, dir, deleted).map_err(hfs_err)?;
                for e in l.entries.iter().filter(|e| !vol.is_private(e)) {
                    lines.push(line(&format!("{base}/{}", e.name), e));
                }
                tree_damage = l.issues.len();
                problems.extend(l.issues.iter().map(|i| i.to_string()));
            }
        }
    }
    if json {
        let pj: Vec<String> = problems.iter().map(|p| json_str(p)).collect();
        println!(
            "{{\"entries\":[{}],\"problems\":[{}]}}",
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
    let mut why = Vec::new();
    if tree_damage > 0 {
        why.push(format!(
            "{tree_damage} problemas del árbol del catálogo (listado posiblemente incompleto)"
        ));
    }
    if unavailable > 0 {
        why.push(format!(
            "{unavailable} entradas vivas sin contenido conocido"
        ));
    }
    if !why.is_empty() {
        return Err((3, why.join("; ")));
    }
    Ok(())
}

fn extract(
    src: mr_api::Source,
    vol: Arc<HfsVolume>,
    to: &Path,
    req: HfsExtractRequest,
) -> Result<(), (u8, String)> {
    let t = mr_api::start_hfs_extract_task(src, vol, to.to_path_buf(), req)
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
        if f.compressed {
            flags.push("decmpfs".into());
        }
        if f.fork == ForkKind::Resource {
            flags.push("fork de recursos".into());
        }
        for st in RangeState::ALL {
            let n = f.report.count(st);
            if n > 0 && !st.is_trustworthy() {
                flags.push(format!("{n} B {}", st.label()));
            }
        }
        flags.extend(f.issues.iter().cloned());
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
    for (p, target) in &s.symlinks {
        println!(
            "ENLACE SIMBÓLICO no creado: {p} -> {}",
            target.as_deref().unwrap_or("(destino ilegible)")
        );
    }
    for (p, e) in &s.directory_problems {
        eprintln!("PROBLEMA: {p}: {e}");
    }
    for (p, first) in &s.not_followed {
        eprintln!("AVISO: {p}: misma carpeta que {first}; su contenido está allí");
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
    // Un borrado nunca es íntegro verificable (su registro es viejo), como en `recover`.
    let unverified = s
        .files
        .iter()
        .filter(|f| f.deleted || !f.is_complete())
        .count();
    let mut why = Vec::new();
    if unverified > 0 {
        why.push(format!(
            "{unverified} ficheros no son íntegros o son borrados sin verificación posible"
        ));
    }
    if !s.directory_problems.is_empty() {
        why.push(format!(
            "{} problemas del catálogo: pueden faltar entradas",
            s.directory_problems.len()
        ));
    }
    if s.unreadable_symlinks() > 0 {
        why.push(format!(
            "{} enlaces simbólicos con el destino ilegible",
            s.unreadable_symlinks()
        ));
    }
    if !why.is_empty() {
        return Err((3, why.join("; ")));
    }
    Ok(())
}
