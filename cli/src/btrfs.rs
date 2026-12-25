//! `btrfs-info`, `btrfs-subvols`, `btrfs-ls` y `btrfs-extract` (#95): volúmenes Btrfs de un
//! dispositivo con `mr_fs_btrfs`.
//!
//! Las opciones propias de Btrfs se separan aquí antes de pasar el resto al analizador común
//! (`--metadata-tolerant`, `--super`, `--generation`, `--subvol`,
//! `--include-mismatched-bytes`); las opciones de origen son las de siempre.

use std::path::Path;
use std::sync::Arc;

use mr_api::mr_fs_btrfs::items::uuid_string;
use mr_api::mr_fs_btrfs::{
    BtrfsVolume, Confidence, CopyPolicy, DirEntry, EntryIssue, EntryTarget, Mode, OpenOptions,
    RangeState, RootChoice, RootSource, SuperChoice, Timespec, DEFAULT_FILL,
};
use mr_api::task::TaskState;
use mr_api::{BtrfsApiError, BtrfsExtractRequest};

use crate::{confidence_name, json_str, severity_name};

pub const USAGE: &str = "\
VOLÚMENES BTRFS (btrfs-info, btrfs-subvols, btrfs-ls, btrfs-extract):
  memrescue-cli btrfs-info <imagen> [ORIGEN] [OPCIONES BTRFS] [--json]
  memrescue-cli btrfs-subvols <imagen> [ORIGEN] [OPCIONES BTRFS] [--json]
  memrescue-cli btrfs-ls <imagen> [RUTA] [-r] [--subvol ID] [ORIGEN] [OPCIONES BTRFS] [--json]
  memrescue-cli btrfs-extract <imagen> --to DIR [RUTA...] [--subvol ID]
                              [--include-reallocated-bytes] [--include-mismatched-bytes]
                              [ORIGEN] [OPCIONES BTRFS]
  OPCIONES BTRFS:
  --metadata-tolerant
                     aceptar, marcados como sospechosos, superbloques y nodos con checksum o
                     generación que no cuadran (nunca sectores ilegibles ni estructuras rotas);
                     sin esta opción esos nodos no se usan y el listado se informa incompleto
  --super auto|0|1|2 copia del superbloque (auto: la principal o, si no es utilizable, la copia
                     válida más reciente)
  --generation G     vista de una generación anterior (raíz de respaldo, ver btrfs-info); los
                     datos sin checksum que lo confirme quedan «posiblemente sobrescritos»
  --subvol ID        partir del subvolumen ID en lugar del de nivel superior (5)
  btrfs-info: superbloque usado y estado de sus copias, características, raíces de respaldo,
  chunks con su perfil, dispositivos y anomalías. Código 3 si la confianza es sospechosa.
  btrfs-subvols: subvolúmenes e instantáneas con su ruta, solo lectura y origen. Código 3 si el
  árbol de raíces no se pudo recorrer entero o la confianza es sospechosa.
  btrfs-ls: entradas con tipo, tamaño, fecha de modificación y problemas; los subvolúmenes se
  recorren como directorios. Código 3 si algún directorio está incompleto, si alguna entrada no
  es fiable o si la confianza del volumen es sospechosa.
  btrfs-extract: copia los ficheros de las RUTAS («/» por defecto) con su estructura a DIR, que se
  crea si no existe y nunca puede ser el origen ni estar dentro de él; nunca se sustituye un
  fichero existente (« (2)»). Los enlaces simbólicos y ficheros especiales se omiten y se
  informan. Los bytes sin datos (ilegibles, sin mapa, comprimidos dañados o no soportados) y,
  salvo las opciones, los posiblemente sobrescritos y los de checksum erróneo llevan el patrón
  BAD!. Los bytes cuyo checksum falta se escriben y se informan («no verificado»). Código 0 si
  todo es fiable, 3 si algún fichero o directorio no lo es o la confianza del volumen es
  sospechosa, 1 si alguno no se pudo escribir.
";

struct BtrfsArgs {
    opts: OpenOptions,
    subvol: Option<u64>,
    include_mismatched: bool,
    rest: Vec<String>,
}

fn split_args(args: Vec<String>) -> Result<BtrfsArgs, String> {
    let mut b = BtrfsArgs {
        opts: OpenOptions::default(),
        subvol: None,
        include_mismatched: false,
        rest: Vec::new(),
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--metadata-tolerant" => b.opts.mode = Mode::Tolerant,
            "--include-mismatched-bytes" => b.include_mismatched = true,
            "--super" => {
                let v = it.next().ok_or("falta el valor de --super")?;
                b.opts.superblock = match v.as_str() {
                    "auto" => SuperChoice::Auto,
                    "0" | "1" | "2" => SuperChoice::Copy(v.parse().unwrap_or(0)),
                    _ => return Err(format!("valor no válido para --super: {v}")),
                };
            }
            "--generation" => {
                let v = it.next().ok_or("falta el valor de --generation")?;
                b.opts.root = RootChoice::Generation(
                    v.parse()
                        .map_err(|_| format!("valor no válido para --generation: {v}"))?,
                );
            }
            "--subvol" => {
                let v = it.next().ok_or("falta el valor de --subvol")?;
                b.subvol = Some(
                    v.parse()
                        .map_err(|_| format!("valor no válido para --subvol: {v}"))?,
                );
            }
            _ => b.rest.push(a),
        }
    }
    Ok(b)
}

fn err(e: BtrfsApiError) -> (u8, String) {
    (1, format!("{e} [{}]", e.code()))
}

/// Punto de entrada de los subcomandos `btrfs-*`.
pub fn run(cmd: &str, args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, format!("{m}\n\n{USAGE}"));
    if !matches!(
        cmd,
        "btrfs-info" | "btrfs-subvols" | "btrfs-ls" | "btrfs-extract"
    ) {
        return Err(usage(&format!("comando desconocido: {cmd}")));
    }
    let ba = split_args(args).map_err(|e| usage(&e))?;
    let a = crate::parse(ba.rest.into_iter()).map_err(|e| usage(&e))?;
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
        || a.lba.is_some()
        || a.deleted;
    if foreign {
        return Err(usage(&format!("opción no aplicable a {cmd}")));
    }
    if cmd != "btrfs-ls" && a.recursive {
        return Err(usage("-r solo se aplica a btrfs-ls"));
    }
    let extract = cmd == "btrfs-extract";
    if !extract && (a.to.is_some() || a.include_reallocated_bytes || ba.include_mismatched) {
        return Err(usage(
            "--to, --include-reallocated-bytes e --include-mismatched-bytes solo se aplican a btrfs-extract",
        ));
    }
    if extract && a.json {
        return Err(usage("btrfs-extract no admite --json"));
    }
    if ba.subvol.is_some() && !matches!(cmd, "btrfs-ls" | "btrfs-extract") {
        return Err(usage("--subvol solo se aplica a btrfs-ls y btrfs-extract"));
    }
    let (image, paths) = match a.positional.split_first() {
        Some((i, p)) => (i.clone(), p.to_vec()),
        None => return Err(usage("falta la imagen")),
    };
    if !extract && paths.len() > usize::from(cmd == "btrfs-ls") {
        return Err(usage("demasiados argumentos"));
    }
    let src = crate::open_src(&a, &image).map_err(|e| (1, e.to_string()))?;
    let vol = Arc::new(mr_api::btrfs_open(&src, ba.opts).map_err(err)?);
    match cmd {
        "btrfs-info" => info(&vol, a.json),
        "btrfs-subvols" => subvols(&vol, a.json),
        "btrfs-ls" => {
            let path = paths.first().map_or("/", String::as_str);
            ls(&vol, ba.subvol, path, a.recursive, a.json)
        }
        _ => {
            let to =
                a.to.clone()
                    .ok_or_else(|| usage("btrfs-extract necesita --to DIR"))?;
            extract_cmd(
                src,
                vol,
                &to,
                BtrfsExtractRequest {
                    subvolume: ba.subvol,
                    paths,
                    policy: CopyPolicy {
                        fill: DEFAULT_FILL,
                        include_reallocated_bytes: a.include_reallocated_bytes,
                        include_mismatched_bytes: ba.include_mismatched,
                    },
                },
            )
        }
    }
}

fn hex16(u: &[u8; 16]) -> String {
    uuid_string(u)
}

fn anomalies_json(vol: &BtrfsVolume) -> String {
    let v: Vec<String> = vol
        .info()
        .anomalies
        .iter()
        .map(|a| {
            format!(
                "{{\"code\":\"{}\",\"severity\":\"{}\",\"text\":{}}}",
                a.code(),
                severity_name(a.severity()),
                json_str(&a.to_string())
            )
        })
        .collect();
    v.join(",")
}

/// Anomalías del volumen por la salida de errores (listados y extracción).
fn print_anomalies(vol: &BtrfsVolume) {
    for a in &vol.info().anomalies {
        eprintln!(
            "ANOMALÍA [{}] {}: {a}",
            a.code(),
            severity_name(a.severity())
        );
    }
}

/// Código 3 si la confianza del volumen es sospechosa.
fn check_confidence(vol: &BtrfsVolume) -> Result<(), (u8, String)> {
    match vol.info().confidence() {
        Confidence::Suspicious(_) | Confidence::Invalid(_) => {
            Err((3, "volumen con anomalías sospechosas".into()))
        }
        _ => Ok(()),
    }
}

fn info(vol: &BtrfsVolume, json: bool) -> Result<(), (u8, String)> {
    let i = vol.info();
    let sb = &i.superblock;
    let features = mr_api::mr_fs_btrfs::superblock::incompat::names(sb.incompat_flags);
    let source = match i.root_source {
        RootSource::Current => "current".to_string(),
        RootSource::Backup { slot, generation } => format!("backup_{slot}_gen_{generation}"),
    };
    let conf = i.confidence();
    if json {
        let probes: Vec<String> = i
            .probes
            .iter()
            .map(|p| {
                format!(
                    "{{\"index\":{},\"offset\":{},\"state\":\"{}\",\"generation\":{},\"text\":{}}}",
                    p.index,
                    p.offset,
                    p.state.code(),
                    p.state
                        .generation()
                        .map_or("null".into(), |g| g.to_string()),
                    json_str(&p.state.to_string())
                )
            })
            .collect();
        let backups: Vec<String> = sb
            .backup_roots
            .iter()
            .enumerate()
            .filter(|(_, b)| b.is_used())
            .map(|(s, b)| {
                format!(
                    "{{\"slot\":{s},\"generation\":{},\"tree_root\":{},\"fs_root\":{},\"csum_root\":{}}}",
                    b.tree_root_gen, b.tree_root, b.fs_root, b.csum_root
                )
            })
            .collect();
        let chunks: Vec<String> = i
            .chunks
            .iter()
            .map(|c| {
                let st: Vec<String> = c
                    .stripes
                    .iter()
                    .map(|s| format!("{{\"devid\":{},\"offset\":{}}}", s.devid, s.offset))
                    .collect();
                format!(
                    "{{\"logical\":{},\"length\":{},\"type\":\"{}\",\"profile\":\"{}\",\"stripes\":[{}]}}",
                    c.logical,
                    c.length,
                    c.kind(),
                    c.profile().code(),
                    st.join(",")
                )
            })
            .collect();
        let devices: Vec<String> = i
            .devices
            .iter()
            .map(|d| {
                format!(
                    "{{\"devid\":{},\"total_bytes\":{},\"uuid\":\"{}\"}}",
                    d.devid,
                    d.total_bytes,
                    hex16(&d.uuid)
                )
            })
            .collect();
        let feats: Vec<String> = features.iter().map(|f| json_str(f)).collect();
        println!(
            "{{\"label\":{},\"fsid\":\"{}\",\"mode\":\"{}\",\"super_used\":{},\"generation\":{},\"view_generation\":{},\"root_source\":\"{source}\",\"sectorsize\":{},\"nodesize\":{},\"csum_type\":\"{}\",\"total_bytes\":{},\"bytes_used\":{},\"num_devices\":{},\"devid\":{},\"incompat\":[{}],\"log_tree\":{},\"copies\":[{}],\"backup_roots\":[{}],\"chunks\":[{}],\"devices\":[{}],\"anomalies\":[{}],\"confidence\":\"{}\"}}",
            json_str(&sb.label),
            hex16(&sb.fsid),
            i.options.mode.code(),
            i.super_used,
            sb.generation,
            i.generation,
            sb.sectorsize,
            sb.nodesize,
            sb.csum_type.code(),
            sb.total_bytes,
            sb.bytes_used,
            sb.num_devices,
            sb.dev_item.devid,
            feats.join(","),
            sb.log_root != 0,
            probes.join(","),
            backups.join(","),
            chunks.join(","),
            devices.join(","),
            anomalies_json(vol),
            confidence_name(&conf)
        );
    } else {
        println!(
            "Btrfs «{}» fsid {}, generación {} (vista: {}, {source}), modo {}",
            sb.label,
            hex16(&sb.fsid),
            sb.generation,
            i.generation,
            i.options.mode.code()
        );
        println!(
            "Sector {} B, nodo {} B, checksum {}, {} de {} B usados, {} dispositivos (este: {})",
            sb.sectorsize,
            sb.nodesize,
            sb.csum_type.code(),
            sb.bytes_used,
            sb.total_bytes,
            sb.num_devices,
            sb.dev_item.devid
        );
        println!("Características: {}", features.join(", "));
        for p in &i.probes {
            let used = if p.index == i.super_used {
                " [en uso]"
            } else {
                ""
            };
            println!("Superbloque {p}{used}");
        }
        for (s, b) in sb
            .backup_roots
            .iter()
            .enumerate()
            .filter(|(_, b)| b.is_used())
        {
            println!(
                "Raíz de respaldo {s}: generación {} (árbol de raíces en {})",
                b.tree_root_gen, b.tree_root
            );
        }
        for c in &i.chunks {
            let st: Vec<String> = c
                .stripes
                .iter()
                .map(|s| format!("dev {} @ {}", s.devid, s.offset))
                .collect();
            println!(
                "Chunk {} +{} {} {}: {}",
                c.logical,
                c.length,
                c.kind(),
                c.profile().code(),
                st.join(", ")
            );
        }
        for a in &i.anomalies {
            println!(
                "ANOMALÍA [{}] {}: {a}",
                a.code(),
                severity_name(a.severity())
            );
        }
        println!("Confianza: {}", confidence_name(&conf));
    }
    check_confidence(vol)
}

fn time_text(t: Option<Timespec>) -> String {
    t.map_or("-".into(), |t| t.to_utc_string())
}

fn subvols(vol: &BtrfsVolume, json: bool) -> Result<(), (u8, String)> {
    let l = mr_api::btrfs_subvolumes(vol);
    if json {
        let v: Vec<String> = l
            .subvolumes
            .iter()
            .map(|s| {
                format!(
                    "{{\"id\":{},\"parent\":{},\"path\":{},\"generation\":{},\"readonly\":{},\"snapshot\":{},\"snapshot_of\":{},\"deleted\":{},\"uuid\":\"{}\",\"parent_uuid\":\"{}\",\"otime\":{},\"suspect\":{}}}",
                    s.id,
                    s.parent.map_or("null".into(), |p| p.to_string()),
                    s.path.as_deref().map_or("null".into(), json_str),
                    s.root.generation,
                    s.root.readonly(),
                    s.is_snapshot,
                    s.snapshot_of.map_or("null".into(), |p| p.to_string()),
                    s.deleted,
                    hex16(&s.root.uuid),
                    hex16(&s.root.parent_uuid),
                    s.root.otime.map_or("null".into(), |t| json_str(&t.to_utc_string())),
                    s.trust == mr_api::mr_fs_btrfs::Trust::Suspect
                )
            })
            .collect();
        println!(
            "{{\"default\":{},\"complete\":{},\"subvolumes\":[{}],\"anomalies\":[{}],\"confidence\":\"{}\"}}",
            l.default.map_or("null".into(), |d| d.to_string()),
            l.is_complete(),
            v.join(","),
            anomalies_json(vol),
            confidence_name(&vol.info().confidence())
        );
    } else {
        print_anomalies(vol);
        for s in &l.subvolumes {
            let mut flags = Vec::new();
            if s.root.readonly() {
                flags.push("solo lectura".to_string());
            }
            if s.is_snapshot {
                flags.push(match s.snapshot_of {
                    Some(o) => format!("instantánea de {o}"),
                    None => "instantánea".into(),
                });
            }
            if s.deleted {
                flags.push("borrado".into());
            }
            if l.default == Some(s.id) {
                flags.push("por defecto".into());
            }
            println!(
                "{:>6} gen {:>8} {:<19} {}{}",
                s.id,
                s.root.generation,
                time_text(s.root.otime),
                s.path.as_deref().unwrap_or("(ruta desconocida)"),
                if flags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", flags.join(", "))
                }
            );
        }
        for i in &l.outcome.issues {
            eprintln!("PROBLEMA: {i}");
        }
        if l.malformed_items > 0 {
            eprintln!(
                "PROBLEMA: {} elementos del árbol de raíces no interpretables",
                l.malformed_items
            );
        }
    }
    if !l.is_complete() {
        return Err((3, "árbol de raíces incompleto".into()));
    }
    check_confidence(vol)
}

fn entry_flags(e: &DirEntry) -> Vec<String> {
    let mut v: Vec<String> = e.issues.iter().map(|i| i.code().to_string()).collect();
    if let EntryTarget::Subvolume { id, .. } = e.target {
        v.insert(0, format!("subvol {id}"));
    }
    v
}

fn entry_json(path: &str, e: &DirEntry) -> String {
    let ino = e.inode.as_ref();
    let issues: Vec<String> = e
        .issues
        .iter()
        .map(|i| format!("\"{}\"", i.code()))
        .collect();
    format!(
        "{{\"path\":{},\"name_bytes\":\"{}\",\"type\":\"{}\",\"size\":{},\"tree\":{},\"inode\":{},\"subvolume\":{},\"nlink\":{},\"mode\":{},\"mtime\":{},\"issues\":[{}]}}",
        json_str(path),
        e.name.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        e.kind.code(),
        e.size(),
        e.id().map_or("null".into(), |i| i.tree.to_string()),
        e.id().map_or("null".into(), |i| i.ino.to_string()),
        match e.target {
            EntryTarget::Subvolume { id, .. } => id.to_string(),
            _ => "null".into(),
        },
        ino.map_or("null".into(), |i| i.item.nlink.to_string()),
        ino.map_or("null".into(), |i| i.item.mode.to_string()),
        ino.map_or("null".into(), |i| json_str(&i.item.mtime.to_utc_string())),
        issues.join(",")
    )
}

fn entry_line(path: &str, e: &DirEntry) -> String {
    let flags = entry_flags(e);
    format!(
        "{} {:>12} {:<19} {path}{}",
        e.kind.letter(),
        if e.is_dir() {
            "<DIR>".to_string()
        } else {
            e.size().to_string()
        },
        time_text(e.inode.as_ref().map(|i| i.item.mtime)),
        if flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", flags.join(", "))
        }
    )
}

fn ls(
    vol: &BtrfsVolume,
    subvol: Option<u64>,
    path: &str,
    recursive: bool,
    json: bool,
) -> Result<(), (u8, String)> {
    let start = mr_api::btrfs_start(vol, subvol).map_err(err)?;
    let r = mr_api::btrfs_resolve(vol, start, path).map_err(err)?;
    let base = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    let mut lines = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut incomplete = false;
    let line = |p: &str, e: &DirEntry| {
        if json {
            entry_json(p, e)
        } else {
            entry_line(p, e)
        }
    };
    // Una entrada sin su contenido o de un nodo sospechoso también hace el listado no fiable.
    let doubtful = |e: &DirEntry| {
        e.issues
            .iter()
            .any(|i| i.is_loss() || *i == EntryIssue::Suspect)
    };
    if let Some(e) = &r.entry {
        incomplete |= doubtful(e);
    }
    match (&r.entry, r.id) {
        (Some(e), _) if !e.is_dir() => lines.push(line(&base, e)),
        (_, None) => {}
        (_, Some(dir)) => {
            if recursive {
                let mut bad_entries = false;
                let s = vol
                    .walk(dir, &base, &mut |it| {
                        bad_entries |= doubtful(&it.entry);
                        lines.push(line(&it.path, &it.entry));
                        true
                    })
                    .map_err(|e| (1u8, e.to_string()))?
                    .ok_or((1u8, "cancelado".to_string()))?;
                incomplete |= bad_entries || !s.is_reliable();
                for p in &s.problems {
                    let text = p.messages().join("; ");
                    problems.push(format!("{}: {text}", p.path));
                }
                problems.extend(s.messages());
            } else {
                let l = mr_api::btrfs_list_dir(vol, dir).map_err(err)?;
                for e in &l.entries {
                    incomplete |= doubtful(e);
                    lines.push(line(&format!("{base}/{}", e.display_name()), e));
                }
                if let Some(p) = l.problem(&base) {
                    incomplete |= !p.is_reliable();
                    problems.extend(p.messages());
                }
            }
        }
    }
    if json {
        let pj: Vec<String> = problems.iter().map(|p| json_str(p)).collect();
        println!(
            "{{\"entries\":[{}],\"problems\":[{}],\"complete\":{},\"anomalies\":[{}],\"confidence\":\"{}\"}}",
            lines.join(","),
            pj.join(","),
            !incomplete,
            anomalies_json(vol),
            confidence_name(&vol.info().confidence())
        );
    } else {
        print_anomalies(vol);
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
            "algún directorio no se pudo leer entero o tiene entradas no fiables".into(),
        ));
    }
    check_confidence(vol)
}

fn extract_cmd(
    src: mr_api::Source,
    vol: Arc<BtrfsVolume>,
    to: &Path,
    req: BtrfsExtractRequest,
) -> Result<(), (u8, String)> {
    print_anomalies(&vol);
    let t = mr_api::start_btrfs_extract_task(src, vol, to.to_path_buf(), req)
        .map_err(|e| (1u8, e.to_string()))?;
    let s = t.wait().map_err(|e| (1u8, e.to_string()))?;
    if t.state() == TaskState::Cancelled {
        return Err((1, "cancelado".into()));
    }
    for f in &s.files {
        let mut flags = Vec::new();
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
            eprintln!(
                "  {}: extents con problemas: {}",
                f.source,
                f.issues.join(", ")
            );
        }
        for r in f.report.untrusted.iter().take(20) {
            eprintln!("  {}: {r}", f.source);
        }
    }
    for (p, k) in &s.skipped {
        eprintln!("OMITIDO ({k}): {p}");
    }
    for (p, e) in &s.directory_problems {
        eprintln!("PROBLEMA: {p}: {e}");
    }
    for (p, e) in &s.failed {
        eprintln!("NO ESCRITO: {p}: {e}");
    }
    eprintln!(
        "{} ficheros ({} no fiables), {} directorios y {} omitidos en {}",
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
    if s.incomplete_files() > 0 || !s.directory_problems.is_empty() {
        return Err((
            3,
            format!(
                "{} ficheros no fiables o directorios incompletos",
                s.incomplete_files()
            ),
        ));
    }
    if s.is_suspicious() {
        return Err((3, "volumen con anomalías sospechosas".into()));
    }
    Ok(())
}
