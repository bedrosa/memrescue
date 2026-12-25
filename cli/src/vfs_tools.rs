//! `vfs-find` (búsqueda por nombre en el árbol virtual) y `cluster-map` (mapa de clústeres NTFS),
//! issue #100. Formatos en `docs/formatos/vfs.md` y `docs/formatos/mapa-clusteres.md`.
//!
//! Estas órdenes analizan sus propias opciones y pasan las de ORIGEN al analizador común.

use std::io::Write;

use mr_api::mr_fs_ntfs::NtfsVolume;
use mr_api::mr_vfs::clusters::{
    csv_row, write_summary, ClaimKind, ClusterExtent, ClusterMapOptions, ClusterQuery,
    ClusterSummary, OwnerIndex, CSV_HEADER, DEFAULT_MAX_EXTENTS, MAX_CLAIMS,
};
use mr_api::mr_vfs::filter::{parse_categories, parse_data_states, Filter};
use mr_api::mr_vfs::search::{DEFAULT_MAX_RESULTS, MAX_RESULTS_LIMIT};
use mr_api::mr_vfs::{
    flags, CaseMode, NamePattern, NodeId, NodeKind, NtfsBuildOptions, SearchQuery, Vfs,
};
use mr_api::task::TaskContext;
use mr_api::ClusterTarget;

use crate::json_str;

type CliResult = Result<(), (u8, String)>;

fn usage(m: impl std::fmt::Display) -> (u8, String) {
    (2, format!("{m}\n\n{}", crate::USAGE))
}

fn op(e: impl std::fmt::Display) -> (u8, String) {
    (1, e.to_string())
}

/// Opciones de ORIGEN con valor y sin valor (se pasan al analizador común).
const ORIGIN_WITH_VALUE: [&str; 7] = [
    "--sector-size",
    "--extent",
    "--parent",
    "--range",
    "--partition",
    "--found",
    "--max-reads",
];
const ORIGIN_FLAGS: [&str; 5] = [
    "--force-raw",
    "--tolerant",
    "--split",
    "--ignore-parent-mismatch",
    "--apply-shift",
];

/// Opciones propias de `vfs-find` y `cluster-map`.
#[derive(Default)]
struct Opts {
    positional: Vec<String>,
    origin: Vec<String>,
    json: bool,
    // vfs-find
    direct: bool,
    files_only: bool,
    dirs_only: bool,
    deleted: bool,
    category: Option<String>,
    state: Option<String>,
    case: Option<String>,
    max: Option<usize>,
    after: Option<u32>,
    // cluster-map
    cluster: Option<u64>,
    count: Option<u64>,
    node: Option<String>,
    csv: bool,
    list: bool,
    from: Option<u64>,
    max_extents: Option<usize>,
    max_claims: Option<usize>,
}

fn value<T: std::str::FromStr>(
    it: &mut impl Iterator<Item = String>,
    name: &str,
) -> Result<T, String> {
    let v = it.next().ok_or(format!("falta el valor de {name}"))?;
    v.parse()
        .map_err(|_| format!("valor no válido para {name}: {v}"))
}

fn parse(cmd: &str, args: Vec<String>) -> Result<Opts, String> {
    let find = cmd == "vfs-find";
    let mut o = Opts::default();
    let mut it = args.into_iter();
    while let Some(s) = it.next() {
        let only = |ok: bool| {
            if ok {
                Ok(())
            } else {
                Err(format!("{s} no se aplica a {cmd}"))
            }
        };
        match s.as_str() {
            x if ORIGIN_WITH_VALUE.contains(&x) => {
                let v = it.next().ok_or(format!("falta el valor de {x}"))?;
                o.origin.push(s);
                o.origin.push(v);
            }
            x if ORIGIN_FLAGS.contains(&x) => o.origin.push(s),
            "--json" => o.json = true,
            "--direct" => {
                only(find)?;
                o.direct = true;
            }
            "--files" => {
                only(find)?;
                o.files_only = true;
            }
            "--dirs" => {
                only(find)?;
                o.dirs_only = true;
            }
            "--deleted" => {
                only(find)?;
                o.deleted = true;
            }
            "--category" => {
                only(find)?;
                o.category = Some(value(&mut it, &s)?);
            }
            "--state" => {
                only(find)?;
                o.state = Some(value(&mut it, &s)?);
            }
            "--case" => {
                only(find)?;
                o.case = Some(value(&mut it, &s)?);
            }
            "--max" => {
                only(find)?;
                o.max = Some(value(&mut it, &s)?);
            }
            "--after" => {
                only(find)?;
                o.after = Some(value(&mut it, &s)?);
            }
            "--cluster" => {
                only(!find)?;
                o.cluster = Some(value(&mut it, &s)?);
            }
            "--count" => {
                only(!find)?;
                o.count = Some(value(&mut it, &s)?);
            }
            "--node" => {
                only(!find)?;
                o.node = Some(value(&mut it, &s)?);
            }
            "--csv" => {
                only(!find)?;
                o.csv = true;
            }
            "--list" => {
                only(!find)?;
                o.list = true;
            }
            "--from" => {
                only(!find)?;
                o.from = Some(value(&mut it, &s)?);
            }
            "--max-extents" => {
                only(!find)?;
                o.max_extents = Some(value(&mut it, &s)?);
            }
            "--max-claims" => {
                only(!find)?;
                o.max_claims = Some(value(&mut it, &s)?);
            }
            x if x.starts_with('-') && x.len() > 1 => {
                return Err(format!("opción desconocida o no válida para {cmd}: {x}"))
            }
            _ => o.positional.push(s),
        }
    }
    Ok(o)
}

/// Abre el volumen NTFS de la imagen con las opciones de ORIGEN.
fn open_volume(image: &str, origin: &[String]) -> Result<NtfsVolume, (u8, String)> {
    let a = crate::parse(origin.iter().cloned()).map_err(usage)?;
    if a.partition.is_some() && a.range.is_some() {
        return Err(usage("--partition y --range no se pueden combinar"));
    }
    if a.found.is_some() && (a.partition.is_some() || a.range.is_some()) {
        return Err(usage(
            "--found no se puede combinar con --partition ni con --range",
        ));
    }
    let src = crate::open_src(&a, image).map_err(op)?;
    mr_api::ntfs_open(&src).map_err(|e| {
        let hint = if a.partition.is_none() && a.found.is_none() && a.range.is_none() {
            " (si el origen es un disco con particiones, use --partition N)"
        } else {
            ""
        };
        (1u8, format!("{e}{hint}"))
    })
}

fn build_tree(vol: &NtfsVolume) -> Result<std::sync::Arc<Vfs>, (u8, String)> {
    mr_api::vfs_build_ntfs(vol, &NtfsBuildOptions::default(), &TaskContext::detached()).map_err(op)
}

/// Punto de entrada de `vfs-find` y `cluster-map` (`args[0]` es la orden).
pub fn run(args: Vec<String>) -> CliResult {
    let mut it = args.into_iter();
    let cmd = it.next().unwrap_or_default();
    let o = parse(&cmd, it.collect()).map_err(usage)?;
    if cmd == "vfs-find" {
        find(&o)
    } else {
        cluster_map(&o)
    }
}

// ---------- vfs-find ----------

fn find(o: &Opts) -> CliResult {
    let (image, pattern, path) = match o.positional.as_slice() {
        [i, p] => (i, p, "/"),
        [i, p, r] => (i, p, r.as_str()),
        _ => {
            return Err(usage(
                "vfs-find necesita la imagen, el patrón y, opcionalmente, una ruta",
            ))
        }
    };
    if o.files_only && o.dirs_only {
        return Err(usage("--files y --dirs no se pueden combinar"));
    }
    let mut filter = Filter {
        deleted_only: o.deleted,
        ..Filter::default()
    };
    if let Some(c) = &o.category {
        filter.categories = parse_categories(c).map_err(usage)?;
    }
    if let Some(s) = &o.state {
        filter.data_states = parse_data_states(s).map_err(usage)?;
    }
    let case = match &o.case {
        None => CaseMode::Source,
        Some(c) => CaseMode::from_code(c)
            .ok_or_else(|| usage(format!("--case debe ser origen, simple o exacta, no {c}")))?,
    };
    let max = o.max.unwrap_or(DEFAULT_MAX_RESULTS);
    if max == 0 || max > MAX_RESULTS_LIMIT {
        return Err(usage(format!(
            "--max debe estar entre 1 y {MAX_RESULTS_LIMIT}"
        )));
    }
    let pattern_rules = NamePattern::parse(pattern).map_err(usage)?;
    let vol = open_volume(image, &o.origin)?;
    let v = build_tree(&vol)?;
    let scope = v
        .find(path)
        .ok_or_else(|| op(format!("no existe {path} en el árbol virtual")))?;
    if v.kind(scope) == Some(NodeKind::File) {
        return Err(usage(format!("{path} es un fichero: indique una carpeta")));
    }
    let q = SearchQuery {
        pattern: pattern_rules,
        scope,
        recursive: !o.direct,
        files: !o.dirs_only,
        directories: !o.files_only,
        filter,
        case,
        max_results: max,
        start_after: o.after.map(NodeId),
    };
    let r = mr_api::vfs_find(&v, &q, &TaskContext::detached()).map_err(|e| match e {
        mr_api::ApiError::Vfs(e) => usage(e),
        e => op(e),
    })?;
    if o.json {
        let hits: Vec<String> = r
            .hits
            .iter()
            .filter_map(|id| v.node(*id))
            .map(|n| {
                format!(
                    "{{\"id\":{},\"path\":{},\"kind\":\"{}\",\"category\":\"{}\",\"data\":{},\"size\":{},\"record\":{},\"deleted\":{}}}",
                    n.id.0,
                    json_str(&v.path(n.id)),
                    n.kind.code(),
                    n.category.code(),
                    n.data.map_or_else(|| "null".into(), |d| format!("\"{}\"", d.code())),
                    n.size,
                    n.origin.map_or_else(|| "null".into(), |o| o.record.to_string()),
                    n.flags & flags::DELETED != 0
                )
            })
            .collect();
        println!(
            "{{\"pattern\":{},\"scope\":{},\"recursive\":{},\"case\":\"{}\",\"case_source\":{},\"hits\":[{}],\"truncated\":{},\"next\":{},\"visited\":{},\"partial_tree\":{}}}",
            json_str(pattern),
            json_str(&v.path(scope)),
            q.recursive,
            case.code(),
            json_str(&r.case_source),
            hits.join(","),
            r.truncated,
            r.next.map_or_else(|| "null".into(), |n| n.0.to_string()),
            r.visited,
            v.is_partial()
        );
    } else {
        println!(
            "{:>9} {:<10} {:<23} {:>14}  RUTA",
            "NODO", "CATEGORÍA", "DATOS", "TAMAÑO"
        );
        for n in r.hits.iter().filter_map(|id| v.node(*id)) {
            let (size, data) = if n.kind == NodeKind::File {
                (n.size.to_string(), n.data.map_or("-", |d| d.code()))
            } else {
                ("-".to_string(), "-")
            };
            let suffix = if n.kind.is_container() { "/" } else { "" };
            println!(
                "{:>9} {:<10} {:<23} {:>14}  {}{suffix}",
                n.id.0,
                n.category.code(),
                data,
                size,
                v.path(n.id)
            );
        }
        eprintln!(
            "{} resultados en {} (mayúsculas: {}; {} nodos visitados)",
            r.hits.len(),
            v.path(scope),
            r.case_source,
            r.visited
        );
        if let Some(n) = r.next {
            eprintln!("hay más resultados: continúe con --after {}", n.0);
        }
    }
    if v.is_partial() {
        return Err((
            3,
            "el árbol virtual no es completo: la búsqueda puede no encontrarlo todo".into(),
        ));
    }
    Ok(())
}

// ---------- cluster-map ----------

/// Ruta del dueño de un tramo (en uso o, si no hay, el borrado).
fn extent_path(v: &Vfs, idx: &OwnerIndex, e: &ClusterExtent) -> Option<String> {
    let n = match (e.owner, e.deleted) {
        (Some(o), _) => idx.node(o, ClaimKind::Live),
        (None, Some(d)) => idx.node(d, ClaimKind::Deleted),
        _ => None,
    }?;
    Some(v.path(n))
}

fn extent_json(v: &Vfs, idx: &OwnerIndex, e: &ClusterExtent) -> String {
    let opt = |x: Option<u64>| x.map_or_else(|| "null".into(), |x| x.to_string());
    format!(
        "{{\"lcn\":{},\"clusters\":{},\"class\":\"{}\",\"allocation\":\"{}\",\"owner\":{},\"owners\":{},\"deleted\":{},\"deleted_claims\":{},\"path\":{}}}",
        e.lcn,
        e.count,
        e.class.code(),
        e.allocation.code(),
        opt(e.owner),
        e.owners,
        opt(e.deleted),
        e.deleted_claims,
        extent_path(v, idx, e).map_or_else(|| "null".into(), |p| json_str(&p))
    )
}

fn summary_json(s: &ClusterSummary) -> String {
    let classes: Vec<String> = mr_api::mr_vfs::clusters::ClusterClass::ALL
        .iter()
        .map(|c| format!("\"{}\":{}", c.code(), s.clusters(*c)))
        .collect();
    let issues: Vec<String> = s
        .issues
        .iter()
        .map(|i| {
            format!(
                "{{\"code\":{},\"count\":{},\"text\":{}}}",
                json_str(i.code),
                i.count,
                json_str(&i.text)
            )
        })
        .collect();
    format!(
        "{{\"total_clusters\":{},\"cluster_size\":{},\"covered\":{},\"classes\":{{{}}},\"conflicts\":{},\"extents\":{},\"passes\":{},\"peak_claims\":{},\"issues\":[{}]}}",
        s.total_clusters,
        s.cluster_size,
        s.covered,
        classes.join(","),
        s.conflicts(),
        s.extents,
        s.passes,
        s.peak_claims,
        issues.join(",")
    )
}

fn print_extent(v: &Vfs, idx: &OwnerIndex, e: &ClusterExtent) {
    let who = match (e.owner, e.deleted) {
        (Some(o), _) if e.owners > 1 => format!("{o} (+{} más)", e.owners - 1),
        (Some(o), _) => o.to_string(),
        (None, Some(d)) if e.deleted_claims > 1 => {
            format!("borrado {d} (+{} más)", e.deleted_claims - 1)
        }
        (None, Some(d)) => format!("borrado {d}"),
        _ => "-".into(),
    };
    println!(
        "{:>12} {:>10} {:<26} {:<11} {:<20} {}",
        e.lcn,
        e.count,
        e.class.code(),
        e.allocation.code(),
        who,
        extent_path(v, idx, e).unwrap_or_default()
    );
}

fn extent_header() {
    println!(
        "{:>12} {:>10} {:<26} {:<11} {:<20} RUTA",
        "LCN", "CLÚSTERES", "CLASE", "ASIGNACIÓN", "DUEÑO"
    );
}

/// Código de salida 3 si el mapa no es completamente fiable (conflictos o avisos).
fn reliability(s: &ClusterSummary) -> CliResult {
    if s.conflicts() > 0 || !s.issues.is_empty() {
        return Err((
            3,
            format!(
                "el mapa tiene {} clústeres en conflicto y {} avisos: revise el informe",
                s.conflicts(),
                s.issues.len()
            ),
        ));
    }
    Ok(())
}

fn cluster_map(o: &Opts) -> CliResult {
    let [image] = o.positional.as_slice() else {
        return Err(usage("cluster-map necesita exactamente la imagen"));
    };
    let query = o.cluster.is_some() || o.node.is_some();
    if o.cluster.is_some() && o.node.is_some() {
        return Err(usage("--cluster y --node no se pueden combinar"));
    }
    if o.count.is_some() && o.cluster.is_none() {
        return Err(usage("--count requiere --cluster"));
    }
    if o.csv && (query || o.list || o.json || o.from.is_some()) {
        return Err(usage(
            "--csv escribe el mapa completo: no se combina con --cluster, --node, --list, --from ni --json",
        ));
    }
    if query && (o.list || o.from.is_some()) {
        return Err(usage(
            "--list y --from no se aplican a --cluster ni a --node",
        ));
    }
    let max_extents = o.max_extents.unwrap_or(DEFAULT_MAX_EXTENTS);
    if max_extents == 0 {
        return Err(usage("--max-extents debe ser al menos 1"));
    }
    let opts = ClusterMapOptions {
        max_claims: o.max_claims.unwrap_or(MAX_CLAIMS),
        ..ClusterMapOptions::default()
    };
    if opts.max_claims == 0 {
        return Err(usage("--max-claims debe ser al menos 1"));
    }
    let vol = open_volume(image, &o.origin)?;
    let v = build_tree(&vol)?;
    let idx = OwnerIndex::new(&v);
    let ctx = TaskContext::detached();
    if query {
        let target = match (&o.node, o.cluster) {
            (Some(p), _) => ClusterTarget::Node(
                v.find(p)
                    .ok_or_else(|| op(format!("no existe {p} en el árbol virtual")))?,
            ),
            (None, Some(c)) => ClusterTarget::Clusters(vec![(c, o.count.unwrap_or(1))]),
            _ => unreachable!("comprobado arriba"),
        };
        let q = mr_api::cluster_query_ntfs(&vol, Some(&v), &target, max_extents, &opts, &ctx)
            .map_err(|e| match e {
                mr_api::ApiError::Vfs(e @ mr_api::mr_vfs::VfsError::InvalidFilter(_)) => usage(e),
                e => op(e),
            })?;
        print_query(&v, &idx, &q, o.json);
        reliability(&q.summary)?;
        if q.claims_truncated {
            return Err((
                3,
                "la lista de dueños es incompleta: aumente --max-claims".into(),
            ));
        }
        return Ok(());
    }
    if o.csv {
        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());
        let mut failed = None;
        writeln!(out, "{CSV_HEADER}").map_err(op)?;
        let s = mr_api::cluster_map_ntfs_scan(
            &vol,
            &opts,
            &mut |e| {
                let p = extent_path(&v, &idx, e);
                match writeln!(out, "{}", csv_row(e, p.as_deref())) {
                    Ok(()) => true,
                    Err(err) => {
                        failed = Some(err);
                        false
                    }
                }
            },
            &ctx,
        )
        .map_err(op)?;
        out.flush().map_err(op)?;
        if let Some(e) = failed {
            return Err(op(e));
        }
        let mut err = std::io::stderr();
        write_summary(&mut err, &s).map_err(op)?;
        return reliability(&s);
    }
    let p = mr_api::cluster_map_ntfs(&vol, o.from.unwrap_or(0), max_extents, &opts, &ctx)
        .map_err(op)?;
    if o.json {
        let ext: Vec<String> = if o.list {
            p.extents.iter().map(|e| extent_json(&v, &idx, e)).collect()
        } else {
            Vec::new()
        };
        println!(
            "{{\"summary\":{},\"extents\":[{}],\"next\":{}}}",
            summary_json(&p.summary),
            ext.join(","),
            if o.list {
                p.next.map_or_else(|| "null".into(), |n| n.to_string())
            } else {
                "null".into()
            }
        );
    } else {
        let mut out = std::io::stdout();
        write_summary(&mut out, &p.summary).map_err(op)?;
        if o.list {
            extent_header();
            for e in &p.extents {
                print_extent(&v, &idx, e);
            }
            if let Some(n) = p.next {
                eprintln!("hay más tramos: continúe con --from {n}");
            }
        }
    }
    reliability(&p.summary)
}

fn print_query(v: &Vfs, idx: &OwnerIndex, q: &ClusterQuery, json: bool) {
    let owner_path = |o: u64, k: ClaimKind| idx.node(o, k).map(|n| v.path(n));
    if json {
        let ranges: Vec<String> = q.ranges.iter().map(|(l, n)| format!("[{l},{n}]")).collect();
        let ext: Vec<String> = q.extents.iter().map(|e| extent_json(v, idx, e)).collect();
        let owners: Vec<String> = q
            .owners()
            .iter()
            .map(|(o, k)| {
                format!(
                    "{{\"owner\":{o},\"kind\":\"{}\",\"path\":{}}}",
                    k.code(),
                    owner_path(*o, *k).map_or_else(|| "null".into(), |p| json_str(&p))
                )
            })
            .collect();
        let claims: Vec<String> = q
            .claims
            .iter()
            .map(|c| {
                format!(
                    "{{\"lcn\":{},\"clusters\":{},\"owner\":{},\"kind\":\"{}\"}}",
                    c.start,
                    c.end - c.start,
                    c.owner,
                    c.kind.code()
                )
            })
            .collect();
        println!(
            "{{\"ranges\":[{}],\"extents\":[{}],\"extents_truncated\":{},\"owners\":[{}],\"claims\":[{}],\"claims_truncated\":{},\"summary\":{}}}",
            ranges.join(","),
            ext.join(","),
            q.extents_truncated,
            owners.join(","),
            claims.join(","),
            q.claims_truncated,
            summary_json(&q.summary)
        );
        return;
    }
    if q.ranges.is_empty() {
        if q.object_issues.is_empty() {
            println!(
                "El objeto no ocupa clústeres (residente, vacío o sin atributos no residentes)."
            );
        } else {
            println!("No se sabe qué clústeres ocupa el objeto.");
        }
        print_issues(&q.summary);
        return;
    }
    extent_header();
    for e in &q.extents {
        print_extent(v, idx, e);
    }
    if q.extents_truncated {
        eprintln!("(más tramos: aumente --max-extents)");
    }
    println!("Reclaman estos clústeres:");
    for (o, k) in q.owners() {
        println!(
            "  {:<10} {:>10}  {}",
            k.code(),
            o,
            owner_path(o, k).unwrap_or_else(|| "(sin nodo en el árbol virtual)".into())
        );
    }
    if q.claims_truncated {
        eprintln!("(lista de dueños incompleta: aumente --max-claims)");
    }
    print_issues(&q.summary);
}

fn print_issues(s: &ClusterSummary) {
    for i in &s.issues {
        eprintln!("aviso: {} ({}): {}", i.code, i.count, i.text);
    }
}
