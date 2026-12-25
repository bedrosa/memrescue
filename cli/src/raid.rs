//! `raid`: RAID virtual de solo lectura (#82). Subórdenes `create` (configuración TOML), `info`,
//! `partitions`, `export` (rango con mapa de validez) y `verify` (paridad, diagnóstico). Formato
//! del fichero en `docs/formatos/raid.md`.

use crate::{json_str, print_partitions, state_label};
use mr_api::mr_raid::{Layout, Level, MemberSpec, ParityOptions, QOrder, RaidConfig, Suspect};
use mr_api::task::{TaskContext, TaskState};
use mr_api::{OpenedRaid, RaidOpenOptions};
use mr_io::SectorState;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

pub const USAGE: &str = "\
RAID VIRTUAL (raid), de solo lectura; los miembros nunca se escriben:
  memrescue-cli raid create -o CONFIG.toml --level NIVEL --member RUTA|null ... [--layout D]
                            [--chunk N] [--delay N] [--q-order md|position] [--table FILAS]
                            [--offset I=SECTORES] [--size I=SECTORES] [--sector-size N]
                            [--overwrite]
  memrescue-cli raid info CONFIG.toml [--sector-size N] [--json]
  memrescue-cli raid partitions CONFIG.toml [--sector-size N] [--json]
  memrescue-cli raid export CONFIG.toml --lba N --count M -o SALIDA [--overwrite]
                            [--sector-size N]
  memrescue-cli raid verify CONFIG.toml [--start-row N] [--rows M] [--sector-size N] [--json]
  NIVEL: raid0, raid1, raid4, raid5, raid6, jbod o custom. --member en el orden de los discos;
  «null» = miembro ausente (sus bloques se reconstruyen con la paridad si la hay; si no, son
  ilegibles, nunca ceros). Rutas relativas al directorio de CONFIG.toml.
  --layout D         raid4/5/6: left-asymmetric, right-asymmetric, left-symmetric (por defecto en
                     raid5/6), right-symmetric, parity-first o parity-last (por defecto en raid4)
  --chunk N          tamaño de bloque en bytes (sufijos K y M; por defecto 64K)
  --delay N          filas que comparten la rotación de la paridad (raid5/6; 1 = md)
  --q-order          coeficientes de Q de raid6: md (por defecto) o position (DDF)
  --table FILAS      custom: filas separadas por «;» y celdas por «,»: dato ≥ 0, -1 P, -2 sin
                     uso, -3 Q (p. ej. \"0,1,-1;2,-1,3;-1,4,5\")
  --offset I=S       el miembro I (desde 1) empieza en el sector S de su imagen
  --size I=S         el miembro I tiene S sectores (si su imagen tiene menos, se trata como
                     truncado: lo que falta son sectores ilegibles; obligatorio para null en jbod)
  export: lectura tolerante; lo irrecuperable se escribe con el patrón BAD! y se lista; código 3
  si hay sectores no fiables. verify: código 4 si alguna fila es incoherente, 3 si alguna no se
  pudo verificar (miembro ausente o ilegible).
";

struct Opts {
    positional: Vec<String>,
    output: Option<PathBuf>,
    overwrite: bool,
    json: bool,
    sector_size: u32,
    level: Option<String>,
    layout: Option<String>,
    chunk: Option<u64>,
    delay: Option<u32>,
    q_order: Option<String>,
    table: Option<String>,
    members: Vec<String>,
    offsets: Vec<(usize, u64)>,
    sizes: Vec<(usize, u64)>,
    lba: Option<u64>,
    count: Option<u64>,
    start_row: u64,
    rows: Option<u64>,
}

fn value(it: &mut impl Iterator<Item = String>, name: &str) -> Result<String, String> {
    it.next().ok_or(format!("falta el valor de {name}"))
}

fn number<T: std::str::FromStr>(v: &str, name: &str) -> Result<T, String> {
    v.trim()
        .parse()
        .map_err(|_| format!("valor no válido para {name}: {v}"))
}

/// Tamaño con sufijo opcional K o M (potencias de 1024).
fn size_value(v: &str) -> Result<u64, String> {
    let t = v.trim();
    let (n, mul) = match t.chars().last() {
        Some('K' | 'k') => (&t[..t.len() - 1], 1024),
        Some('M' | 'm') => (&t[..t.len() - 1], 1024 * 1024),
        _ => (t, 1),
    };
    number::<u64>(n, "--chunk")?
        .checked_mul(mul)
        .ok_or(format!("--chunk demasiado grande: {v}"))
}

fn member_value(v: &str, name: &str) -> Result<(usize, u64), String> {
    let (i, s) = v
        .split_once('=')
        .ok_or(format!("{name} debe ser I=SECTORES, no {v}"))?;
    let i: usize = number(i, name)?;
    if i == 0 {
        return Err(format!("{name}: los miembros se numeran desde 1"));
    }
    Ok((i, number(s, name)?))
}

fn parse(args: Vec<String>) -> Result<Opts, String> {
    let mut o = Opts {
        positional: Vec::new(),
        output: None,
        overwrite: false,
        json: false,
        sector_size: 0,
        level: None,
        layout: None,
        chunk: None,
        delay: None,
        q_order: None,
        table: None,
        members: Vec::new(),
        offsets: Vec::new(),
        sizes: Vec::new(),
        lba: None,
        count: None,
        start_row: 0,
        rows: None,
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-o" | "--output" => o.output = Some(value(&mut it, "-o")?.into()),
            "--overwrite" => o.overwrite = true,
            "--json" => o.json = true,
            "--sector-size" => o.sector_size = number(&value(&mut it, &a)?, &a)?,
            "--level" => o.level = Some(value(&mut it, &a)?),
            "--layout" => o.layout = Some(value(&mut it, &a)?),
            "--chunk" => o.chunk = Some(size_value(&value(&mut it, &a)?)?),
            "--delay" => o.delay = Some(number(&value(&mut it, &a)?, &a)?),
            "--q-order" => o.q_order = Some(value(&mut it, &a)?),
            "--table" => o.table = Some(value(&mut it, &a)?),
            "--member" => o.members.push(value(&mut it, &a)?),
            "--offset" => o.offsets.push(member_value(&value(&mut it, &a)?, &a)?),
            "--size" => o.sizes.push(member_value(&value(&mut it, &a)?, &a)?),
            "--lba" => o.lba = Some(number(&value(&mut it, &a)?, &a)?),
            "--count" => o.count = Some(number(&value(&mut it, &a)?, &a)?),
            "--start-row" => o.start_row = number(&value(&mut it, &a)?, &a)?,
            "--rows" => o.rows = Some(number(&value(&mut it, &a)?, &a)?),
            x if x.starts_with('-') && x.len() > 1 => {
                return Err(format!("opción desconocida para raid: {x}"))
            }
            _ => o.positional.push(a),
        }
    }
    Ok(o)
}

/// Configuración a partir de las opciones de `raid create`.
fn build_config(o: &Opts) -> Result<RaidConfig, String> {
    let level_s = o.level.as_deref().ok_or("raid create necesita --level")?;
    let level = Level::parse(level_s).ok_or(format!(
        "nivel desconocido: {level_s} (raid0, raid1, raid4, raid5, raid6, jbod, custom)"
    ))?;
    if o.members.is_empty() {
        return Err("raid create necesita los miembros (--member RUTA|null)".into());
    }
    let mut members: Vec<MemberSpec> = o
        .members
        .iter()
        .map(|m| {
            if m.eq_ignore_ascii_case("null") {
                MemberSpec::missing()
            } else {
                MemberSpec::path(m.clone())
            }
        })
        .collect();
    for &(i, s) in &o.offsets {
        members
            .get_mut(i - 1)
            .ok_or(format!("--offset: no existe el miembro {i}"))?
            .offset_sectors = s;
    }
    for &(i, s) in &o.sizes {
        members
            .get_mut(i - 1)
            .ok_or(format!("--size: no existe el miembro {i}"))?
            .size_sectors = Some(s);
    }
    let mut c = RaidConfig::new(level, members);
    let uses_layout = matches!(level, Level::Raid4 | Level::Raid5 | Level::Raid6);
    c.layout = match (&o.layout, uses_layout) {
        (Some(l), _) => Some(Layout::parse(l).ok_or(format!("disposición desconocida: {l}"))?),
        (None, true) if level == Level::Raid4 => Some(Layout::ParityLast),
        (None, true) => Some(Layout::LeftSymmetric),
        (None, false) => None,
    };
    if !matches!(level, Level::Raid1 | Level::Jbod) {
        c.chunk_bytes = Some(o.chunk.unwrap_or(64 * 1024));
    } else if o.chunk.is_some() {
        return Err(format!("{level_s} no usa --chunk"));
    }
    c.delay = o.delay.unwrap_or(1);
    if let Some(q) = &o.q_order {
        c.q_order = QOrder::parse(q).ok_or(format!("--q-order debe ser md o position, no {q}"))?;
    }
    if o.sector_size != 0 {
        c.sector_size = Some(o.sector_size);
    }
    if let Some(t) = &o.table {
        let rows: Result<Vec<Vec<i64>>, String> = t
            .split(';')
            .filter(|r| !r.trim().is_empty())
            .map(|r| r.split(',').map(|x| number::<i64>(x, "--table")).collect())
            .collect();
        c.custom_table = Some(rows?);
    }
    c.validate().map_err(|e| e.to_string())?;
    Ok(c)
}

fn open(o: &Opts) -> Result<(String, OpenedRaid), (u8, String)> {
    let [p] = o.positional.as_slice() else {
        return Err((
            2,
            "se esperaba exactamente un fichero de configuración".into(),
        ));
    };
    let r = mr_api::raid_open_file(
        p,
        RaidOpenOptions {
            sector_size: o.sector_size,
        },
    )
    .map_err(|e| (1u8, e.to_string()))?;
    Ok((p.clone(), r))
}

fn suspect_text(s: Option<Suspect>) -> String {
    match s {
        None => "-".into(),
        Some(Suspect::Member(m)) => format!("miembro {}", m + 1),
        Some(Suspect::Inconclusive) => "no localizable".into(),
    }
}

/// Ejecuta `raid <subcomando> ...`. Errores: (2, uso), (1, operación), 3 sectores o filas no
/// fiables, 4 paridad incoherente.
pub fn run(args: Vec<String>) -> Result<(), (u8, String)> {
    let usage = |m: String| (2u8, format!("{m}\n\n{USAGE}"));
    let mut it = args.into_iter();
    let sub = it
        .next()
        .ok_or_else(|| usage("falta el subcomando de raid".into()))?;
    if matches!(sub.as_str(), "help" | "--help" | "-h") {
        print!("{USAGE}");
        return Ok(());
    }
    let o = parse(it.collect()).map_err(usage)?;
    let create_only = o.level.is_some()
        || o.layout.is_some()
        || o.chunk.is_some()
        || o.delay.is_some()
        || o.q_order.is_some()
        || o.table.is_some()
        || !o.members.is_empty()
        || !o.offsets.is_empty()
        || !o.sizes.is_empty();
    if sub != "create" && create_only {
        return Err(usage(
            "--level, --layout, --chunk, --delay, --q-order, --table, --member, --offset y \
             --size solo se aplican a raid create"
                .into(),
        ));
    }
    if sub != "export" && (o.lba.is_some() || o.count.is_some()) {
        return Err(usage(
            "--lba y --count solo se aplican a raid export".into(),
        ));
    }
    if sub != "export" && sub != "create" && (o.output.is_some() || o.overwrite) {
        return Err(usage(
            "-o y --overwrite solo se aplican a raid create y raid export".into(),
        ));
    }
    if sub != "verify" && (o.start_row != 0 || o.rows.is_some()) {
        return Err(usage(
            "--start-row y --rows solo se aplican a raid verify".into(),
        ));
    }
    match sub.as_str() {
        "create" => {
            if !o.positional.is_empty() {
                return Err(usage("raid create no admite argumentos sueltos".into()));
            }
            let out = o
                .output
                .clone()
                .ok_or_else(|| usage("raid create necesita -o".into()))?;
            let cfg = build_config(&o).map_err(usage)?;
            let p = mr_api::raid_save_config(&cfg, &out, o.overwrite).map_err(|e| match e {
                mr_api::ApiError::OutputExists(_) => {
                    (2u8, format!("{e} (use --overwrite para sustituirla)"))
                }
                other => (1u8, other.to_string()),
            })?;
            println!("Configuración guardada en {}", p.display());
        }
        "info" => {
            if o.output.is_some() {
                return Err(usage("raid info no admite -o".into()));
            }
            let (_, r) = open(&o)?;
            let info = r.source.info();
            let cfg = r.raid.config();
            if o.json {
                let members: Vec<String> = cfg
                    .members
                    .iter()
                    .zip(&r.member_paths)
                    .enumerate()
                    .map(|(i, (m, p))| {
                        format!(
                            "{{\"index\":{},\"path\":{},\"missing\":{},\"offset_sectors\":{},\"size_sectors\":{},\"truncated_sectors\":{}}}",
                            i + 1,
                            p.as_ref()
                                .map_or("null".into(), |p| json_str(&p.to_string_lossy())),
                            m.is_missing(),
                            m.offset_sectors,
                            m.size_sectors.map_or("null".into(), |s| s.to_string()),
                            r.raid.member_missing_sectors(i)
                        )
                    })
                    .collect();
                println!(
                    "{{\"level\":{},\"layout\":{},\"chunk_bytes\":{},\"delay\":{},\"q_order\":{},\"size_bytes\":{},\"sector_size\":{},\"sector_count\":{},\"rows\":{},\"description\":{},\"members\":[{}]}}",
                    json_str(cfg.level.name()),
                    cfg.layout.map_or("null".into(), |l| json_str(l.name())),
                    cfg.chunk_bytes.map_or("null".into(), |c| c.to_string()),
                    cfg.delay,
                    json_str(cfg.q_order.name()),
                    info.size_bytes,
                    info.sector_size,
                    info.sector_count,
                    r.raid.rows().map_or("null".into(), |x| x.to_string()),
                    json_str(&info.description),
                    members.join(",")
                );
            } else {
                println!("{}", info.description);
                println!(
                    "Tamaño: {} bytes ({} sectores de {} bytes)",
                    info.size_bytes, info.sector_count, info.sector_size
                );
                if let Some(rows) = r.raid.rows() {
                    println!("Filas: {rows}");
                }
                for (i, p) in r.member_paths.iter().enumerate() {
                    let m = &cfg.members[i];
                    match p {
                        Some(p) => println!(
                            "Miembro {}: {} (desde el sector {}{})",
                            i + 1,
                            p.display(),
                            m.offset_sectors,
                            match r.raid.member_missing_sectors(i) {
                                0 => String::new(),
                                t => format!(", TRUNCADO: faltan {t} sectores"),
                            }
                        ),
                        None => println!("Miembro {}: AUSENTE (null)", i + 1),
                    }
                }
            }
        }
        "partitions" => {
            if o.output.is_some() {
                return Err(usage("raid partitions no admite -o".into()));
            }
            let (_, r) = open(&o)?;
            let t = mr_api::partitions(r.source.as_ref()).map_err(|e| (1u8, e.to_string()))?;
            if !o.json {
                eprintln!("{}", r.source.info().description);
            }
            print_partitions(&t, o.json);
        }
        "export" => {
            let out = o
                .output
                .clone()
                .ok_or_else(|| usage("raid export necesita -o SALIDA".into()))?;
            let lba = o
                .lba
                .ok_or_else(|| usage("raid export necesita --lba".into()))?;
            let count = o
                .count
                .ok_or_else(|| usage("raid export necesita --count".into()))?;
            if o.json {
                return Err(usage("raid export no admite --json".into()));
            }
            let (_, r) = open(&o)?;
            let task =
                mr_api::start_raid_export_task(r.source.clone(), lba, count, out, o.overwrite)
                    .map_err(|e| match e {
                        mr_api::ApiError::OutputExists(_) => {
                            (2u8, format!("{e} (use --overwrite para sustituirla)"))
                        }
                        other => (1u8, other.to_string()),
                    })?;
            while task.state() == TaskState::Running {
                thread::sleep(Duration::from_millis(50));
            }
            let ex = task.wait().map_err(|e| (1u8, e.to_string()))?;
            println!("Exportados {} bytes en {}", ex.bytes, ex.path.display());
            for s in SectorState::ALL {
                let c = ex.report.map.count(s);
                if c > 0 {
                    println!("  {c} sectores {}", state_label(s));
                }
            }
            let st = r.raid.stats();
            if st.reconstructed_sectors > 0 {
                println!(
                    "  {} sectores reconstruidos con la redundancia del RAID",
                    st.reconstructed_sectors
                );
            }
            match &ex.sha256 {
                Some(h) => println!("SHA-256: {h}"),
                None => {
                    for (l, n, s) in ex.report.map.untrusted_runs() {
                        eprintln!(
                            "NO FIABLE: LBA {}..{} ({n} sectores, {}): patrón de relleno, no datos",
                            l,
                            l + n - 1,
                            state_label(s)
                        );
                    }
                    let bad = ex.report.map.count(SectorState::Unreadable)
                        + ex.report.map.count(SectorState::Skipped);
                    return Err((
                        3,
                        format!("{bad} sectores no fiables (escritos con el patrón de relleno)"),
                    ));
                }
            }
        }
        "verify" => {
            if o.output.is_some() {
                return Err(usage("raid verify no admite -o".into()));
            }
            let (_, r) = open(&o)?;
            let opts = ParityOptions {
                start_row: o.start_row,
                rows: o.rows,
                ..ParityOptions::default()
            };
            let rep = mr_api::raid_verify_parity(&r.raid, &opts, &TaskContext::detached())
                .map_err(|e| (1u8, e.to_string()))?;
            if o.json {
                let issues: Vec<String> = rep
                    .issues
                    .iter()
                    .map(|i| {
                        format!(
                            "{{\"row\":{},\"first_sector\":{},\"mismatched_sectors\":{},\"p_mismatch\":{},\"q_mismatch\":{},\"suspect_member\":{},\"suspect_inconclusive\":{}}}",
                            i.row,
                            i.first_sector,
                            i.mismatched_sectors,
                            i.p_mismatch,
                            i.q_mismatch,
                            match i.suspect {
                                Some(Suspect::Member(m)) => (m + 1).to_string(),
                                _ => "null".into(),
                            },
                            i.suspect == Some(Suspect::Inconclusive)
                        )
                    })
                    .collect();
                println!(
                    "{{\"rows_total\":{},\"rows_consistent\":{},\"rows_inconsistent\":{},\"rows_unverifiable\":{},\"rows_without_redundancy\":{},\"mismatched_sectors\":{},\"issues_truncated\":{},\"issues\":[{}]}}",
                    rep.rows_total,
                    rep.rows_consistent,
                    rep.rows_inconsistent,
                    rep.rows_unverifiable,
                    rep.rows_without_redundancy,
                    rep.mismatched_sectors,
                    rep.issues_truncated,
                    issues.join(",")
                );
            } else {
                println!(
                    "Filas: {} comprobadas; {} coherentes, {} INCOHERENTES, {} sin verificar \
                     (miembro ausente o ilegible), {} sin paridad",
                    rep.rows_total,
                    rep.rows_consistent,
                    rep.rows_inconsistent,
                    rep.rows_unverifiable,
                    rep.rows_without_redundancy
                );
                for i in &rep.issues {
                    println!(
                        "  fila {}: {} sectores desde el {} de la fila; P {}, Q {}; sospechoso: {}",
                        i.row,
                        i.mismatched_sectors,
                        i.first_sector,
                        if i.p_mismatch {
                            "NO coincide"
                        } else {
                            "coincide"
                        },
                        if i.q_mismatch {
                            "NO coincide"
                        } else {
                            "coincide/no aplica"
                        },
                        suspect_text(i.suspect)
                    );
                }
                if rep.issues_truncated {
                    println!("  (lista truncada; los recuentos son exactos)");
                }
                println!(
                    "La verificación es un diagnóstico: no corrige nada y la lectura normal no cambia."
                );
            }
            if rep.rows_inconsistent > 0 {
                return Err((
                    4,
                    format!("{} filas con la paridad incoherente", rep.rows_inconsistent),
                ));
            }
            if rep.rows_unverifiable > 0 {
                return Err((3, format!("{} filas sin verificar", rep.rows_unverifiable)));
            }
        }
        other => return Err(usage(format!("subcomando de raid desconocido: {other}"))),
    }
    Ok(())
}
