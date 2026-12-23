//! `clone` (copia de sectores a un fichero de imagen con registro, reanudación y mapfile de GNU
//! ddrescue, #96) y `clone-map` (importación de un mapfile o registro: resumen y rangos, sin
//! escribir nada). Formato y comportamiento en `docs/formatos/clonado.md`.

use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use mr_api::mr_clone::{Direction, Mapfile, Status};
use mr_api::task::TaskState;
use mr_api::CloneRequest;
use mr_io::resilient::{parse_fill_pattern, validate_fill_patterns};

pub const USAGE: &str = "\
COPIA DE SECTORES (clone, clone-map):
  clone copia el origen (imagen, contenedor, --partition, --range...) sector a sector en un
  fichero de imagen NUEVO y nunca escribe en el origen. Fases: copia por bloques (pasada 1 en el
  sentido elegido; pasada 2, en sentido contrario y con bloques 16 veces menores, para lo que se
  saltó), recorte de los bordes de los bloques fallidos sector a sector, raspado del interior y
  reintentos de los ilegibles. Los ilegibles llevan el relleno BAD! y los saltados SKIP: nunca
  son datos. Detalle en docs/formatos/clonado.md.
  --to F             imagen de destino (no puede existir; con --part-size, base de las partes)
  --log F            registro (por defecto F.mrclone): mapfile de GNU ddrescue con los metadatos
                     de MemRescue; se guarda cada pocos segundos, en cada cambio de fase y al final
  --resume           reanudar el clonado del registro (mismo origen y destino); solo se abren
                     los ficheros que nombra el registro, sin truncarlos
  --retry-passes N   pasadas de reintento de los ilegibles (por defecto 1); con --resume sobre
                     un clonado terminado, vuelve a intentar los ilegibles del registro
  --reverse          copia inversa (del final al principio)
  --block N          sectores por lectura en la pasada 1 (por defecto 1 MiB)
  --jump N           sectores que se saltan tras un bloque fallido en la pasada 1 (por defecto 0)
  --part-size N      dividir el destino en partes de N bytes (sufijos K, M, G): F.001, F.002...
  --threads 1|2      2 = escritura en un hilo aparte (por defecto 1)
  --mapfile F        exportar al final un mapfile limpio de GNU ddrescue
  --bad-ranges F     exportar al final la lista de rangos no copiados (CSV con «;»)
  --bad-fill P, --skip-fill P
                     rellenos de ilegibles y saltados (como en sectors)
  --json             resumen en JSON
  Código de salida 0 si todo se copió; 3 si quedan sectores ilegibles, saltados o sin intentar.
  clone-map <mapfile> [--sector-size N] [--list TIPOS] [--json]
                     lee un mapfile de GNU ddrescue o un registro de MemRescue y muestra la fase,
                     los bytes por estado y los rangos no copiados en sectores (por defecto de
                     512 B); --list ?*/-+ imprime solo los números de sector de esos tipos, uno
                     por línea, como ddrescuelog --list-blocks. Nunca escribe nada.
";

fn usage(m: impl Into<String>) -> (u8, String) {
    (2, format!("{}\n\n{USAGE}", m.into()))
}

fn number(v: Option<String>, name: &str) -> Result<u64, (u8, String)> {
    let v = v.ok_or_else(|| usage(format!("falta el valor de {name}")))?;
    let (digits, mul) = match v.chars().last() {
        Some('K' | 'k') => (&v[..v.len() - 1], 1u64 << 10),
        Some('M' | 'm') => (&v[..v.len() - 1], 1 << 20),
        Some('G' | 'g') => (&v[..v.len() - 1], 1 << 30),
        _ => (v.as_str(), 1),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mul))
        .ok_or_else(|| usage(format!("valor no válido para {name}: {v}")))
}

/// Ejecuta `clone` o `clone-map`.
pub fn run(cmd: &str, args: Vec<String>) -> Result<(), (u8, String)> {
    if cmd == "clone-map" {
        return clone_map(args);
    }
    let mut to: Option<PathBuf> = None;
    let mut log: Option<PathBuf> = None;
    let mut resume = false;
    let mut reverse = false;
    let mut block: Option<u64> = None;
    let mut jump: Option<u64> = None;
    let mut retry: Option<u64> = None;
    let mut part_size = 0;
    let mut threads = 1;
    let mut mapfile: Option<PathBuf> = None;
    let mut bad_ranges: Option<PathBuf> = None;
    let mut bad_fill: Option<[u8; 4]> = None;
    let mut skip_fill: Option<[u8; 4]> = None;
    let mut json = false;
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(s) = it.next() {
        let mut path = |name: &str| -> Result<PathBuf, (u8, String)> {
            it.next()
                .map(PathBuf::from)
                .ok_or_else(|| usage(format!("falta el valor de {name}")))
        };
        match s.as_str() {
            "--to" => to = Some(path("--to")?),
            "--log" => log = Some(path("--log")?),
            "--mapfile" => mapfile = Some(path("--mapfile")?),
            "--bad-ranges" => bad_ranges = Some(path("--bad-ranges")?),
            "--resume" => resume = true,
            "--reverse" => reverse = true,
            "--json" => json = true,
            "--block" => block = Some(number(it.next(), "--block")?),
            "--jump" => jump = Some(number(it.next(), "--jump")?),
            "--retry-passes" => retry = Some(number(it.next(), "--retry-passes")?),
            "--part-size" => part_size = number(it.next(), "--part-size")?,
            "--threads" => threads = number(it.next(), "--threads")?,
            "--bad-fill" | "--skip-fill" => {
                let v = it
                    .next()
                    .ok_or_else(|| usage(format!("falta el valor de {s}")))?;
                let p = parse_fill_pattern(&v).map_err(usage)?;
                if s == "--bad-fill" {
                    bad_fill = Some(p);
                } else {
                    skip_fill = Some(p);
                }
            }
            _ => rest.push(s),
        }
    }
    let a = crate::parse(rest.into_iter()).map_err(usage)?;
    let image = match a.positional.as_slice() {
        [p] => p.clone(),
        _ => return Err(usage("clone necesita exactamente una imagen de origen")),
    };
    if a.json || a.output.is_some() || a.to.is_some() || a.overwrite {
        return Err(usage("opción no admitida en clone"));
    }
    let dest = to.ok_or_else(|| usage("clone necesita --to DESTINO"))?;
    if resume && (reverse || block.is_some() || jump.is_some() || part_size > 0) {
        return Err(usage(
            "con --resume, el sentido, el bloque, el salto y las partes se toman del registro",
        ));
    }
    if resume && (bad_fill.is_some() || skip_fill.is_some()) {
        return Err(usage("con --resume, los rellenos se toman del registro"));
    }
    if !(1..=2).contains(&threads) {
        return Err(usage("--threads debe ser 1 o 2"));
    }
    let src = crate::open_src(&a, &image).map_err(|e| (1u8, e.to_string()))?;
    let mut req = CloneRequest::new(&dest, src.info().sector_size);
    req.log = log;
    req.resume = resume;
    req.part_size = part_size;
    req.mapfile = mapfile;
    req.bad_ranges = bad_ranges;
    req.run.threads = threads as u8;
    let o = &mut req.options;
    if reverse {
        o.direction = Direction::Reverse;
    }
    if let Some(b) = block {
        o.block_sectors =
            u32::try_from(b).map_err(|_| usage(format!("--block demasiado grande: {b}")))?;
    }
    if let Some(j) = jump {
        o.jump_sectors = j;
    }
    if let Some(p) = bad_fill {
        o.bad_fill = p;
    }
    if let Some(p) = skip_fill {
        o.skip_fill = p;
    }
    validate_fill_patterns(o.bad_fill, o.skip_fill).map_err(|e| usage(e.to_string()))?;
    if let Some(r) = retry {
        let r = u32::try_from(r).map_err(|_| usage("--retry-passes demasiado grande"))?;
        if resume {
            req.retry_passes = Some(r);
        } else {
            req.options.retry_passes = r;
        }
    }
    let task = mr_api::start_clone_task(src, req).map_err(|e| (1u8, e.to_string()))?;
    let mut last = Instant::now();
    while task.state() == TaskState::Running {
        thread::sleep(Duration::from_millis(100));
        if last.elapsed() >= Duration::from_secs(2) {
            last = Instant::now();
            let p = task.progress();
            if let Some(phase) = p.phase {
                let done = p.bytes_of(Status::Finished) + p.bytes_of(Status::Bad);
                eprintln!(
                    "{} (pasada {}): {:.1} % resuelto, {} B ilegibles, {} errores de lectura",
                    phase.code(),
                    p.pass,
                    done as f64 * 100.0 / p.total_bytes.max(1) as f64,
                    p.bytes_of(Status::Bad),
                    p.read_errors
                );
            }
        }
    }
    let r = task.wait().map_err(|e| (1u8, e.to_string()))?;
    let g = r.log.geometry;
    let bytes = |s: Status| g.bytes(&r.log.map, s);
    let paths = |v: &[PathBuf]| {
        v.iter()
            .map(|p| crate::json_str(&p.display().to_string()))
            .collect::<Vec<_>>()
            .join(",")
    };
    let opt = |p: &Option<PathBuf>| {
        p.as_ref()
            .map_or("null".into(), |p| crate::json_str(&p.display().to_string()))
    };
    let status = match r.summary.status {
        mr_api::mr_clone::RunStatus::Completed => "completo",
        mr_api::mr_clone::RunStatus::Cancelled => "cancelado",
    };
    if json {
        println!(
            "{{\"estado\":\"{status}\",\"completo\":{},\"fase\":\"{}\",\"tamano\":{},\
             \"copiado\":{},\"ilegible\":{},\"sin_recortar\":{},\"sin_raspar\":{},\
             \"no_intentado\":{},\"lecturas\":{},\"errores_lectura\":{},\"recuperados\":{},\
             \"registro\":{},\"destino\":[{}],\"mapfile\":{},\"rangos\":{}}}",
            r.summary.complete(),
            r.log.position.phase.code(),
            g.size,
            bytes(Status::Finished),
            bytes(Status::Bad),
            bytes(Status::NonTrimmed),
            bytes(Status::NonScraped),
            bytes(Status::NonTried),
            r.summary.progress.reads,
            r.summary.progress.read_errors,
            r.summary.progress.recovered_sectors,
            crate::json_str(&r.log_path.display().to_string()),
            paths(&r.parts),
            opt(&r.mapfile),
            opt(&r.bad_ranges)
        );
    } else {
        println!("Clonado {status}: {} bytes del origen", g.size);
        for s in Status::ALL {
            println!("  {:<13} {} bytes", s.code(), bytes(s));
        }
        println!(
            "  lecturas {}, fallidas {}, sectores recuperados tras un error {}",
            r.summary.progress.reads,
            r.summary.progress.read_errors,
            r.summary.progress.recovered_sectors
        );
        for p in &r.parts {
            println!("Destino: {}", p.display());
        }
        println!("Registro: {}", r.log_path.display());
        if let Some(p) = &r.mapfile {
            println!("Mapfile: {}", p.display());
        }
        if let Some(p) = &r.bad_ranges {
            println!("Rangos no copiados: {}", p.display());
        }
    }
    if r.summary.status != mr_api::mr_clone::RunStatus::Completed {
        return Err((1, "clonado cancelado: reanúdelo con --resume".into()));
    }
    if !r.summary.complete() {
        return Err((
            3,
            format!(
                "{} bytes no copiados (ilegibles, saltados o sin intentar): su contenido en el \
                 destino es un patrón de relleno o ceros, nunca datos; ver el registro",
                r.bytes_not_copied()
            ),
        ));
    }
    Ok(())
}

fn clone_map(args: Vec<String>) -> Result<(), (u8, String)> {
    let mut sector = 512u64;
    let mut list: Option<Vec<Status>> = None;
    let mut json = false;
    let mut files = Vec::new();
    let mut it = args.into_iter();
    while let Some(s) = it.next() {
        match s.as_str() {
            "--sector-size" => {
                sector = number(it.next(), "--sector-size")?;
                if sector == 0 {
                    return Err(usage("--sector-size debe ser mayor que 0"));
                }
            }
            "--json" => json = true,
            "--list" => {
                let v = it.next().ok_or_else(|| usage("falta el valor de --list"))?;
                let types: Option<Vec<Status>> = v.chars().map(Status::from_char).collect();
                list = Some(types.ok_or_else(|| usage(format!("tipos no válidos: {v}")))?);
            }
            x if x.starts_with("--") => return Err(usage(format!("opción desconocida: {x}"))),
            _ => files.push(s),
        }
    }
    let [path] = files.as_slice() else {
        return Err(usage("clone-map necesita exactamente un mapfile"));
    };
    let m: Mapfile = mr_api::read_mapfile(path).map_err(|e| (1u8, e.to_string()))?;
    if let Some(types) = list {
        for (first, n) in m.sector_runs(&types, sector) {
            for s in first..first + n {
                println!("{s}");
            }
        }
        return Ok(());
    }
    let pending = [
        Status::Bad,
        Status::NonTrimmed,
        Status::NonScraped,
        Status::NonTried,
    ];
    let rows: Vec<(u64, u64, u64, u64, Status)> = m
        .blocks
        .iter()
        .filter(|b| pending.contains(&b.status))
        .map(|b| {
            let first = b.pos / sector;
            let last = (b.end() - 1) / sector;
            (b.pos, b.size, first, last - first + 1, b.status)
        })
        .collect();
    if json {
        let bytes: Vec<String> = Status::ALL
            .iter()
            .map(|s| format!("\"{}\":{}", s.code(), m.bytes(*s)))
            .collect();
        let rows: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    "{{\"posicion\":{},\"bytes\":{},\"sector\":{},\"sectores\":{},\"estado\":\"{}\"}}",
                    r.0,
                    r.1,
                    r.2,
                    r.3,
                    r.4.code()
                )
            })
            .collect();
        println!(
            "{{\"fase\":\"{}\",\"pasada\":{},\"posicion\":{},\"tamano\":{},\"bytes\":{{{}}},\
             \"tamano_sector\":{sector},\"no_copiados\":[{}]}}",
            m.current_phase.code(),
            m.current_pass,
            m.current_pos,
            m.end(),
            bytes.join(","),
            rows.join(",")
        );
        return Ok(());
    }
    println!(
        "Fase: {} ({}), pasada {}, posición 0x{:X}",
        m.current_phase.code(),
        m.current_phase.as_char(),
        m.current_pass,
        m.current_pos
    );
    println!("Descrito: {} bytes en {} bloques", m.end(), m.blocks.len());
    for s in Status::ALL {
        println!("  {} {:<13} {} bytes", s.as_char(), s.code(), m.bytes(s));
    }
    println!("No copiados (sectores de {sector} B):");
    println!(
        "  {:>14} {:>12} {:>14} {:>10}  estado",
        "posición", "bytes", "sector", "sectores"
    );
    for r in &rows {
        println!(
            "  {:>14} {:>12} {:>14} {:>10}  {}",
            r.0,
            r.1,
            r.2,
            r.3,
            r.4.code()
        );
    }
    Ok(())
}
