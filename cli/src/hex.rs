//! `hex-template` y `hex-search` (#98): plantillas de estructura y búsqueda del editor hexadecimal
//! (`mr_hex`, `docs/formatos/plantillas-hex.md`). Las opciones propias se separan antes del
//! análisis común para que el origen se abra con las mismas opciones que el resto de comandos.

use std::path::PathBuf;

use mr_api::mr_hex::search::{SearchOptions, SearchTarget, MAX_MATCHES};
use mr_api::mr_hex::special::SpecialSet;
use mr_api::mr_hex::template::{Decoded, NodeKind, Value};
use mr_api::mr_hex::{MatchKind, Pattern, Template, BUILTINS};
use mr_api::task::TaskContext;

use crate::{json_str, open_src, state_name, Args};

/// Opciones propias de `hex-template` y `hex-search`.
#[derive(Default)]
pub struct HexOpts {
    list: bool,
    template: Option<String>,
    template_file: Option<PathBuf>,
    offset: Option<u64>,
    length: Option<u64>,
    text: Option<String>,
    utf16: Option<String>,
    hex: Option<String>,
    special: Option<String>,
    fill: Option<String>,
    ignore_case: bool,
    from: Option<u64>,
    to: Option<u64>,
    align: Option<u64>,
    max_matches: Option<usize>,
}

/// Número decimal o hexadecimal con `0x`.
fn number(name: &str, v: Option<String>) -> Result<u64, String> {
    let v = v.ok_or(format!("falta el valor de {name}"))?;
    let t = v.trim().replace('_', "");
    let n = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(h) => u64::from_str_radix(h, 16).ok(),
        None => t.parse().ok(),
    };
    n.ok_or(format!("valor no válido para {name}: {v}"))
}

/// Separa las opciones de los comandos `hex-*`; para los demás comandos no toca nada.
pub fn extract_options(
    cmd: &str,
    it: impl Iterator<Item = String>,
) -> Result<(Vec<String>, HexOpts), String> {
    let mut rest = Vec::new();
    let mut o = HexOpts::default();
    if cmd != "hex-template" && cmd != "hex-search" {
        return Ok((it.collect(), o));
    }
    let mut it = it;
    while let Some(s) = it.next() {
        let mut text = |name: &str| it.next().ok_or(format!("falta el valor de {name}"));
        match s.as_str() {
            "--list" => o.list = true,
            "--template" => o.template = Some(text("--template")?),
            "--template-file" => o.template_file = Some(text("--template-file")?.into()),
            "--text" => o.text = Some(text("--text")?),
            "--utf16" => o.utf16 = Some(text("--utf16")?),
            "--hex" => o.hex = Some(text("--hex")?),
            "--special" => o.special = Some(text("--special")?),
            "--fill" => o.fill = Some(text("--fill")?),
            "--ignore-case" | "-i" => o.ignore_case = true,
            "--offset" => o.offset = Some(number("--offset", it.next())?),
            "--length" => o.length = Some(number("--length", it.next())?),
            "--from" => o.from = Some(number("--from", it.next())?),
            "--to" => o.to = Some(number("--to", it.next())?),
            "--align" => o.align = Some(number("--align", it.next())?),
            "--max-matches" => {
                let n = number("--max-matches", it.next())?;
                if n == 0 || n > MAX_MATCHES as u64 {
                    return Err(format!("--max-matches debe estar entre 1 y {MAX_MATCHES}"));
                }
                o.max_matches = Some(n as usize);
            }
            _ => rest.push(s),
        }
    }
    let template_only = o.list || o.template.is_some() || o.template_file.is_some();
    let template_pos = o.offset.is_some() || o.length.is_some();
    let search_only = o.text.is_some()
        || o.utf16.is_some()
        || o.hex.is_some()
        || o.special.is_some()
        || o.fill.is_some()
        || o.ignore_case
        || o.from.is_some()
        || o.to.is_some()
        || o.align.is_some()
        || o.max_matches.is_some();
    if cmd == "hex-template" && search_only {
        return Err("las opciones de búsqueda solo se aplican a hex-search".into());
    }
    if cmd == "hex-search" && (template_only || template_pos) {
        return Err("--list, --template, --template-file, --offset y --length solo se aplican a hex-template".into());
    }
    Ok((rest, o))
}

fn value_json(v: &Option<Value>) -> String {
    match v {
        Some(Value::Unsigned(x)) | Some(Value::FileTime(x)) => x.to_string(),
        Some(Value::Signed(x)) => x.to_string(),
        Some(Value::FatDate(x)) | Some(Value::FatTime(x)) => x.to_string(),
        Some(Value::Text(t)) => json_str(t),
        _ => "null".into(),
    }
}

fn kind_code(k: &NodeKind) -> &'static str {
    match k {
        NodeKind::Struct(_) => "struct",
        NodeKind::Array(_) => "array",
        NodeKind::Field => "field",
        NodeKind::Computed => "computed",
    }
}

fn print_decoded(name: &str, base: u64, d: &Decoded, untrusted: &[(u64, u64)], json: bool) {
    if json {
        let nodes: Vec<String> = d
            .nodes
            .iter()
            .map(|n| {
                format!(
                    "{{\"depth\":{},\"name\":{},\"path\":{},\"label\":{},\"offset\":{},\"size\":{},\"kind\":\"{}\",\"value\":{},\"display\":{},\"trusted\":{},\"check\":{}}}",
                    n.depth,
                    json_str(&n.name),
                    json_str(&n.path),
                    n.label.as_deref().map_or("null".into(), json_str),
                    base + n.offset,
                    n.size,
                    kind_code(&n.kind),
                    if n.value == Some(Value::Untrusted) { "null".into() } else { value_json(&n.value) },
                    json_str(&n.display),
                    n.trusted,
                    n.check.map_or("null".into(), |c| c.to_string())
                )
            })
            .collect();
        let issues: Vec<String> = d
            .issues
            .iter()
            .map(|i| {
                format!(
                    "{{\"code\":\"{}\",\"message\":{},\"path\":{},\"offset\":{},\"line\":{},\"column\":{},\"fatal\":{}}}",
                    i.kind.code(),
                    json_str(&i.kind.message()),
                    json_str(&i.path),
                    base + i.offset,
                    i.line,
                    i.column,
                    i.fatal
                )
            })
            .collect();
        let ranges: Vec<String> = untrusted
            .iter()
            .map(|(s, e)| format!("[{},{}]", base + s, base + e))
            .collect();
        println!(
            "{{\"template\":{},\"offset\":{base},\"complete\":{},\"fixups\":{},\"untrusted_ranges\":[{}],\"nodes\":[{}],\"issues\":[{}]}}",
            json_str(name),
            d.complete,
            json_str(&format!("{:?}", d.fixups)),
            ranges.join(","),
            nodes.join(","),
            issues.join(",")
        );
        return;
    }
    for n in &d.nodes {
        let indent = "  ".repeat(usize::from(n.depth));
        let mut line = format!("{:012X}  {indent}{}", base + n.offset, n.name);
        if !n.display.is_empty() {
            line.push_str(&format!(" = {}", n.display));
        }
        if let Some(l) = n.label.as_ref().filter(|l| **l != n.display) {
            line.push_str(&format!("  # {l}"));
        }
        if n.check == Some(false) {
            line.push_str("  [NO COINCIDE]");
        }
        if !n.trusted && n.kind != NodeKind::Field {
            line.push_str("  [contiene bytes NO FIABLES]");
        }
        println!("{line}");
    }
    for i in &d.issues {
        let what = if i.fatal { "DETENIDO" } else { "AVISO" };
        let at = if i.line > 0 {
            format!(" (plantilla, línea {}, columna {})", i.line, i.column)
        } else {
            String::new()
        };
        let path = if i.path.is_empty() {
            String::new()
        } else {
            format!(" en {}", i.path)
        };
        println!(
            "{what}: {}{path}, desplazamiento 0x{:X}{at}",
            i.kind.message(),
            base + i.offset
        );
    }
}

/// `hex-template`: lista las plantillas o aplica una al origen.
pub fn template(a: &Args, o: &HexOpts) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, m.to_string());
    if o.list {
        if !a.positional.is_empty() || o.template.is_some() || o.template_file.is_some() {
            return Err(usage("--list no admite imagen ni plantilla"));
        }
        let mut items = Vec::new();
        for b in BUILTINS {
            let t = Template::parse(b.source).map_err(|e| (1, e.to_string()))?;
            let len = t.default_length().unwrap_or(0);
            if a.json {
                items.push(format!(
                    "{{\"id\":\"{}\",\"title\":{},\"description\":{},\"length\":{len}}}",
                    b.id,
                    json_str(t.title()),
                    json_str(b.description)
                ));
            } else {
                println!("{:<12} {:>6} bytes  {}", b.id, len, b.description);
            }
        }
        if a.json {
            println!("[{}]", items.join(","));
        }
        return Ok(());
    }
    let [p] = a.positional.as_slice() else {
        return Err(usage("hex-template necesita exactamente una imagen"));
    };
    let (name, t) = match (&o.template, &o.template_file) {
        (Some(id), None) => {
            let t = mr_api::mr_hex::builtin(id).ok_or_else(|| {
                usage(&format!(
                    "plantilla desconocida «{id}» (hex-template --list muestra las integradas)"
                ))
            })?;
            (id.clone(), t)
        }
        (None, Some(f)) => {
            let t = mr_api::hex_template_file(f).map_err(|e| (1u8, e.to_string()))?;
            (f.display().to_string(), t)
        }
        _ => return Err(usage("indique --template NOMBRE o --template-file F")),
    };
    if a.retries > 100 {
        return Err(usage("--retries debe estar entre 0 y 100"));
    }
    let src = open_src(a, p).map_err(|e| (1u8, e.to_string()))?;
    let offset = match (a.lba, o.offset) {
        (Some(_), Some(_)) => return Err(usage("--lba y --offset no se pueden combinar")),
        (Some(l), None) => l
            .checked_mul(u64::from(src.info().sector_size))
            .ok_or_else(|| usage("--lba fuera de rango"))?,
        (None, Some(x)) => x,
        (None, None) => 0,
    };
    let r = mr_api::hex_decode(src.as_ref(), &t, offset, o.length, a.retries)
        .map_err(|e| (1u8, e.to_string()))?;
    if !a.json {
        println!(
            "Plantilla {name}: {} en el desplazamiento {} (0x{:X}), {} bytes",
            t.title(),
            r.offset,
            r.offset,
            r.data.len()
        );
    }
    print_decoded(
        &name,
        r.offset,
        &r.decoded,
        r.validity.untrusted_ranges(),
        a.json,
    );
    if r.validity.any_untrusted() {
        return Err((
            3,
            "el rango tiene sectores no fiables: sus campos no tienen valor (nunca se interpreta el relleno)".into(),
        ));
    }
    Ok(())
}

/// Bytes de `--fill`: dígitos hexadecimales (pares, `0x` y espacios opcionales) o texto ASCII.
fn fill_bytes(v: &str) -> Result<Vec<u8>, String> {
    let t: String = v.chars().filter(|c| !c.is_whitespace()).collect();
    let h = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"));
    let digits = h.unwrap_or(&t);
    let is_hex = !digits.is_empty()
        && digits.len().is_multiple_of(2)
        && digits.chars().all(|c| c.is_ascii_hexdigit());
    if h.is_some() || is_hex {
        if !is_hex {
            return Err(format!("--fill: hexadecimal no válido: {v}"));
        }
        return (0..digits.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).map_err(|e| e.to_string()))
            .collect();
    }
    if !v.is_ascii() || v.is_empty() {
        return Err(format!(
            "--fill: use texto ASCII o dígitos hexadecimales, no {v}"
        ));
    }
    Ok(v.as_bytes().to_vec())
}

/// `hex-search`: busca un patrón o sectores especiales.
pub fn search(a: &Args, o: &HexOpts) -> Result<(), (u8, String)> {
    let usage = |m: &str| (2u8, m.to_string());
    let [p] = a.positional.as_slice() else {
        return Err(usage("hex-search necesita exactamente una imagen"));
    };
    let given = [&o.text, &o.utf16, &o.hex, &o.special]
        .iter()
        .filter(|x| x.is_some())
        .count();
    if given != 1 {
        return Err(usage(
            "indique exactamente una de --text, --utf16, --hex o --special",
        ));
    }
    if o.ignore_case && o.hex.is_some() {
        return Err(usage(
            "--ignore-case no se aplica a --hex (use i\"texto\" en el patrón)",
        ));
    }
    if o.fill.is_some() && o.special.is_none() {
        return Err(usage("--fill solo se aplica a --special fill"));
    }
    if a.retries > 100 {
        return Err(usage("--retries debe estar entre 0 y 100"));
    }
    let perr = |e: mr_api::mr_hex::PatternError| usage(&e.to_string());
    let target = if let Some(t) = &o.text {
        SearchTarget::Pattern(Pattern::ascii(t, o.ignore_case).map_err(perr)?)
    } else if let Some(t) = &o.utf16 {
        SearchTarget::Pattern(Pattern::utf16(t, o.ignore_case).map_err(perr)?)
    } else if let Some(h) = &o.hex {
        SearchTarget::Pattern(Pattern::hex(h).map_err(perr)?)
    } else {
        let kinds = SpecialSet::parse_list(o.special.as_deref().unwrap_or_default())
            .map_err(|e| usage(&e))?;
        if o.ignore_case {
            return Err(usage("--ignore-case no se aplica a --special"));
        }
        let fill = match &o.fill {
            Some(f) => fill_bytes(f).map_err(|e| usage(&e))?,
            None => mr_io::resilient::DEFAULT_BAD_FILL.to_vec(),
        };
        if o.fill.is_some() && !kinds.contains(mr_api::mr_hex::SpecialKind::Fill) {
            return Err(usage("--fill solo se aplica a --special fill"));
        }
        SearchTarget::Special { kinds, fill }
    };
    let src = open_src(a, p).map_err(|e| (1u8, e.to_string()))?;
    let opts = SearchOptions {
        start: o.from.unwrap_or(0),
        end: o.to,
        align: o.align.unwrap_or(1),
        max_matches: o
            .max_matches
            .unwrap_or(mr_api::mr_hex::search::DEFAULT_MAX_MATCHES),
        retries: a.retries,
    };
    let r = mr_api::hex_search(src.as_ref(), &target, &opts, &TaskContext::detached())
        .map_err(|e| (1u8, e.to_string()))?;
    let kind = |k: MatchKind| match k {
        MatchKind::Pattern => "pattern",
        MatchKind::Special(s) => s.code(),
    };
    if a.json {
        let m: Vec<String> = r
            .matches
            .iter()
            .map(|m| {
                format!(
                    "{{\"offset\":{},\"length\":{},\"kind\":\"{}\"}}",
                    m.offset,
                    m.len,
                    kind(m.kind)
                )
            })
            .collect();
        let runs: Vec<String> = r
            .untrusted_runs
            .iter()
            .map(|(l, c, s)| {
                format!(
                    "{{\"lba\":{l},\"count\":{c},\"state\":\"{}\"}}",
                    state_name(*s)
                )
            })
            .collect();
        println!(
            "{{\"status\":\"{}\",\"range\":[{},{}],\"bytes_scanned\":{},\"untrusted_sectors\":{},\"untrusted_runs\":[{}],\"untrusted_runs_truncated\":{},\"rejected_untrusted\":{},\"matches\":[{}]}}",
            r.status.code(),
            r.range.0,
            r.range.1,
            r.bytes_scanned,
            r.untrusted_sectors,
            runs.join(","),
            r.untrusted_runs_truncated,
            r.rejected_untrusted,
            m.join(",")
        );
    } else {
        for m in &r.matches {
            let what = match m.kind {
                MatchKind::Pattern => "coincidencia".to_string(),
                MatchKind::Special(s) => s.label().to_string(),
            };
            println!(
                "{:012X}  {:>14}  {:>8} bytes  {what}",
                m.offset, m.offset, m.len
            );
        }
        let state = match r.status {
            mr_api::mr_hex::SearchStatus::Complete => "completa",
            mr_api::mr_hex::SearchStatus::Cancelled => "cancelada",
            mr_api::mr_hex::SearchStatus::LimitReached => "detenida (límite de resultados)",
        };
        println!(
            "{} resultados; búsqueda {state}; {} bytes recorridos de [{}, {})",
            r.matches.len(),
            r.bytes_scanned,
            r.range.0,
            r.range.1
        );
        if r.rejected_untrusted > 0 {
            println!(
                "{} coincidencias descartadas por tocar sectores no fiables (su contenido es relleno)",
                r.rejected_untrusted
            );
        }
        for (l, c, s) in &r.untrusted_runs {
            println!("No fiables: LBA {l} (+{c}) {}", state_name(*s));
        }
    }
    if r.untrusted_sectors > 0 {
        return Err((
            3,
            format!(
                "{} sectores no fiables no se examinaron",
                r.untrusted_sectors
            ),
        ));
    }
    Ok(())
}
