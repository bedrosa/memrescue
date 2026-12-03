//! Informes (#27) a partir de diarios de recuperaciones reales sobre árboles sintéticos: escape de
//! nombres hostiles en HTML y TXT, CSV que se vuelve a leer con las mismas filas, hashes separados
//! por ámbito, lista de sectores, índice por LBA (también con tandas en disco), consulta inversa,
//! mapa de dominio, diarios retocados, cancelados e incompletos, determinismo y política de salida.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use common::*;
use mr_api::mr_recover::{Progress, RecoverObserver, RunStatus};
use mr_report::{Completion, Integrity, ReportError, ReportFormat, ReportOptions, Scope};

fn journal_of(s: &mr_api::mr_recover::RecoverSummary) -> std::path::PathBuf {
    s.journal.clone()
}

fn text(v: &[u8]) -> String {
    String::from_utf8(v.to_vec()).unwrap()
}

/// Etiquetas HTML permitidas en el informe (ni scripts, ni enlaces, ni recursos externos).
const TAGS: [&str; 17] = [
    "!DOCTYPE", "html", "head", "meta", "title", "style", "body", "h1", "h2", "p", "table",
    "caption", "tr", "th", "td", "span", "br",
];

#[test]
fn html_escapes_every_hostile_name_and_loads_nothing() {
    let (_d, s) = hostile_recovery(None);
    let j = journal_of(&s);
    let html = text(&gen(&j, ReportFormat::Html, &fixed()));
    // Los nombres con marcado o caracteres ocultos nunca aparecen tal cual.
    for n in HOSTILE.iter().filter(|n| {
        n.contains(['<', '>', '&', '"', '\'']) || n.chars().any(mr_report::text::is_hidden)
    }) {
        assert!(!html.contains(n), "nombre sin escapar: {n:?}");
    }
    for bad in ["<script", "\u{202E}", "\u{2066}", "\u{200F}", "\n<e>"] {
        assert!(!html.contains(bad), "{bad:?}");
    }
    // La barra del nombre va escapada en la ruta virtual (`vfs.md`).
    assert!(html.contains("&lt;script&gt;alert(1)&lt;%2Fscript&gt;.txt"));
    assert!(html.contains("a&quot;b&#39;c&amp;d&lt;e&gt;.txt"));
    assert!(html.contains("factura[U+202E]fdp.exe"));
    assert!(html.contains("dos[U+000A]lineas.txt"));
    // Solo etiquetas conocidas, sin atributos de carga.
    for (i, _) in html.match_indices('<') {
        let rest = &html[i + 1..];
        let name: String = rest
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '!')
            .collect();
        assert!(TAGS.contains(&name.as_str()), "etiqueta inesperada <{name}");
    }
    for attr in ["src=", "href=", "url(", "@import", "javascript:", "on"] {
        if attr == "on" {
            assert!(!html.contains(" onload") && !html.contains(" onerror"));
        } else {
            assert!(!html.contains(attr), "{attr}");
        }
    }
    assert!(html.contains("default-src 'none'"));
    // TXT: ningún carácter oculto y una línea por campo.
    let txt = text(&gen(&j, ReportFormat::Txt, &fixed()));
    assert!(!txt.contains('\u{202E}') && !txt.contains("dos\nlineas"));
    assert!(txt.contains("factura[U+202E]fdp.exe"));
    for l in txt.split("\r\n") {
        assert!(!l.contains('\n') && !l.contains('\r'), "{l:?}");
    }
}

#[test]
fn csv_parses_back_with_the_same_rows_and_scoped_hashes() {
    let (_d, s) = hostile_recovery(None);
    let j = journal_of(&s);
    let es = entries(&j);
    for guard in [true, false] {
        let o = ReportOptions {
            formula_guard: guard,
            ..fixed()
        };
        let bytes = gen(&j, ReportFormat::Csv, &o);
        assert!(bytes.starts_with(&[0xEF, 0xBB, 0xBF]), "BOM por defecto");
        let rows = csv_maps(&bytes);
        let want: usize = es.iter().map(|e| e.streams.len().max(1)).sum();
        assert_eq!(rows.len(), want);
        let mut it = rows.iter();
        for e in &es {
            let n = e.streams.len().max(1);
            for k in 0..n {
                let r = it.next().unwrap();
                let get = |c: &str| {
                    let v = r[c].clone();
                    if guard {
                        unguard(&v)
                    } else {
                        v
                    }
                };
                assert_eq!(r["linea"], e.line.to_string());
                assert_eq!(get("ruta_virtual"), e.virtual_path);
                assert_eq!(get("nombre"), e.name);
                assert_eq!(r["accion"], e.action);
                assert_eq!(r["recuperacion"], "completa");
                assert_eq!(r["integridad_diario"], "verificada");
                let Some(st) = e.streams.get(k) else {
                    assert_eq!(r["ambito_hash"], "no_calculado");
                    continue;
                };
                assert_eq!(get("flujo"), st.name);
                assert_eq!(r["ambito_hash"], st.hashes.scope.code());
                assert_eq!(r["bytes_no_fiables"], st.untrusted.to_string());
                let (c, w) = (&r["sha256_contenido"], &r["sha256_escrito_con_relleno"]);
                match st.hashes.scope {
                    Scope::Content => {
                        assert_eq!(c, &st.hashes.values.as_ref().unwrap()[3]);
                        assert!(w.is_empty());
                    }
                    Scope::WrittenWithFill => {
                        assert!(
                            c.is_empty(),
                            "hash sobre relleno en la columna de contenido"
                        );
                        assert_eq!(w, &st.hashes.values.as_ref().unwrap()[3]);
                        assert!(st.untrusted > 0);
                    }
                    Scope::NotComputed => assert!(c.is_empty() && w.is_empty()),
                }
            }
        }
        // Protección contra fórmulas: ninguna celda de texto empieza por =, +, - o @.
        if guard {
            for r in &rows {
                for col in ["ruta_virtual", "nombre", "destino"] {
                    assert!(
                        !mr_report::text::starts_like_formula(&r[col]),
                        "{col}: {}",
                        r[col]
                    );
                }
            }
        }
    }
    let no_bom = ReportOptions {
        bom: false,
        ..fixed()
    };
    assert!(gen(&j, ReportFormat::Csv, &no_bom).starts_with(b"linea,"));
    // El fichero ilegible: ámbito escrito_con_relleno, nunca contenido; el omitido: no_calculado.
    let by_path: BTreeMap<String, &Entry> =
        es.iter().map(|e| (e.virtual_path.clone(), e)).collect();
    let bad = by_path["/Carpeta <b>/ilegible.bin"];
    assert_eq!(bad.state.as_deref(), Some("parcial"));
    assert_eq!(bad.streams[0].hashes.scope, Scope::WrittenWithFill);
    let gone = by_path["/Carpeta <b>/sobrescrito.bin"];
    assert_eq!(gone.action, "omitido_estado");
}

use mr_report::Entry;

#[test]
fn sector_list_lba_index_lookup_and_mapfile_agree() {
    let (_d, s) = hostile_recovery(None);
    let j = journal_of(&s);
    let es = entries(&j);
    // Tramos no fiables: todos, uno sin LBA (no situado en disco) y dos con la LBA exacta.
    let ranges = csv_maps(&gen(&j, ReportFormat::Ranges, &fixed()));
    let all_ranges: usize = es
        .iter()
        .flat_map(|e| e.streams.iter())
        .map(|s| s.ranges.len())
        .sum();
    assert_eq!(ranges.len(), all_ranges);
    assert!(
        ranges.iter().any(|r| r["lba_origen"].is_empty()),
        "tramo sin LBA"
    );
    let mut bad: Vec<(String, String, String)> = ranges
        .iter()
        .filter(|r| !r["lba_origen"].is_empty())
        .map(|r| {
            (
                r["lba_origen"].clone(),
                r["sectores"].clone(),
                r["byte_origen"].clone(),
            )
        })
        .collect();
    bad.sort();
    assert_eq!(
        bad,
        [
            ("7050".into(), "2".into(), (7050 * 512).to_string()),
            ("7056".into(), "1".into(), (7056 * 512).to_string())
        ]
    );
    // Lista de sectores: una fila por extensión, con los bytes no fiables que contiene.
    let sectors = csv_maps(&gen(&j, ReportFormat::Sectors, &fixed()));
    let extents: usize = es
        .iter()
        .flat_map(|e| e.streams.iter())
        .map(|s| s.extents.as_ref().map_or(0, Vec::len))
        .sum();
    assert_eq!(sectors.len(), extents);
    assert_eq!(
        extents,
        HOSTILE.len() + 3,
        "hostiles, ilegible.bin y los dos flujos"
    );
    let ile: Vec<_> = sectors
        .iter()
        .filter(|r| r["ruta_virtual"] == "/Carpeta <b>/ilegible.bin")
        .collect();
    assert_eq!(ile.len(), 1, "una extensión contigua");
    assert_eq!(ile[0]["lba_volumen"], "5000");
    assert_eq!(ile[0]["lba_origen"], "7048");
    assert_eq!(ile[0]["lba_origen_fin"], "7063");
    assert_eq!(ile[0]["sectores"], "16");
    assert_eq!(ile[0]["longitud"], "8192");
    assert_eq!(ile[0]["bytes_no_fiables"], "1536");
    assert_eq!(ile[0]["estados_no_fiables"], "unreadable");
    let zone: Vec<_> = sectors.iter().filter(|r| r["flujo"] == "<Zone>").collect();
    assert_eq!(zone.len(), 1);
    assert_eq!(zone[0]["lba_origen"], "9148");
    assert!(
        !sectors
            .iter()
            .any(|r| r["ruta_virtual"].contains("borrado.bin")),
        "sin situar en disco: sin extensiones"
    );
    // Índice por LBA: las mismas filas, ordenadas; igual con tandas en disco.
    let idx = gen(&j, ReportFormat::LbaIndex, &fixed());
    let spilled = gen(
        &j,
        ReportFormat::LbaIndex,
        &ReportOptions {
            sort_memory_records: 1,
            ..fixed()
        },
    );
    assert_eq!(idx, spilled);
    let rows = csv_maps(&idx);
    assert_eq!(rows.len(), sectors.len());
    let lbas: Vec<u64> = rows
        .iter()
        .map(|r| r["lba_origen"].parse().unwrap())
        .collect();
    let mut sorted = lbas.clone();
    sorted.sort();
    assert_eq!(lbas, sorted);
    let mut a: Vec<_> = sectors
        .iter()
        .map(|r| (r["lba_origen"].clone(), r["ruta_virtual"].clone()))
        .collect();
    a.sort();
    let b: Vec<_> = rows
        .iter()
        .map(|r| (r["lba_origen"].clone(), r["ruta_virtual"].clone()))
        .collect();
    assert_eq!(a, b);
    // Consulta inversa: cada sector de cada extensión da su fichero, con el tramo ilegible si lo
    // hay; los sectores vecinos libres, nada.
    for r in &rows {
        let first: u64 = r["lba_origen"].parse().unwrap();
        let n: u64 = r["sectores"].parse().unwrap();
        for lba in first..first + n {
            let l = mr_report::lookup_lba(&j, lba, 1, 10, &fixed()).unwrap();
            assert_eq!(l.hits.len(), 1, "LBA {lba}");
            let h = &l.hits[0];
            assert_eq!(h.virtual_path, unguard(&r["ruta_virtual"]));
            assert_eq!(h.offset.to_string(), r["desplazamiento"]);
            let want_bad = matches!(lba, 7050 | 7051 | 7056);
            assert_eq!(h.untrusted_state.is_some(), want_bad, "LBA {lba}");
            if want_bad {
                assert_eq!(h.untrusted_state.as_deref(), Some("unreadable"));
                assert!(h.filled);
            }
        }
        if first + n < 7048 || first + n > 7063 {
            assert!(
                mr_report::lookup_lba(&j, first + n, 1, 10, &fixed())
                    .unwrap()
                    .hits
                    .is_empty(),
                "LBA {}",
                first + n
            );
        }
    }
    let wide = mr_report::lookup_lba(&j, 0, u64::MAX, 100, &fixed()).unwrap();
    assert_eq!(wide.hits.len(), rows.len());
    assert!(!wide.incomplete_lists);
    assert!(matches!(
        mr_report::lookup_lba(&j, 0, u64::MAX, 1, &fixed()),
        Err(ReportError::InvalidOptions(_))
    ));
    // Mapa de dominio: bloques contiguos desde 0 hasta el tamaño del origen; los '+' son las
    // extensiones fusionadas.
    let map = text(&gen(&j, ReportFormat::Mapfile, &fixed()));
    let mut pos = 0u64;
    let mut plus = Vec::new();
    for l in map.lines().filter(|l| !l.starts_with('#')).skip(1) {
        let f: Vec<&str> = l.split_whitespace().collect();
        let p = u64::from_str_radix(f[0].trim_start_matches("0x"), 16).unwrap();
        let n = u64::from_str_radix(f[1].trim_start_matches("0x"), 16).unwrap();
        assert_eq!(p, pos, "bloques contiguos");
        pos = p + n;
        if f[2] == "+" {
            plus.push((p / 512, n / 512));
        } else {
            assert_eq!(f[2], "?");
        }
    }
    assert_eq!(pos, 16 << 20, "hasta el final del origen");
    let mut want: Vec<(u64, u64)> = Vec::new();
    for r in &rows {
        let (a, n): (u64, u64) = (
            r["lba_origen"].parse().unwrap(),
            r["sectores"].parse().unwrap(),
        );
        match want.last_mut() {
            Some((x, m)) if *x + *m >= a => *m = (*m).max(a + n - *x),
            _ => want.push((a, n)),
        }
    }
    assert_eq!(plus, want);
}

#[test]
fn every_format_is_deterministic_and_only_the_generation_date_changes() {
    let (_d, s) = hostile_recovery(None);
    let j = journal_of(&s);
    let other = ReportOptions {
        generated_at: Some("2030-12-31T23:59:59Z".into()),
        ..fixed()
    };
    for f in ReportFormat::ALL {
        let a = gen(&j, f, &fixed());
        let b = gen(&j, f, &fixed());
        assert_eq!(a, b, "{f:?}");
        let c = gen(&j, f, &other);
        let (ta, tc) = (text(&a), text(&c));
        let diff: Vec<(&str, &str)> = ta.lines().zip(tc.lines()).filter(|(x, y)| x != y).collect();
        match f {
            ReportFormat::Txt | ReportFormat::List | ReportFormat::Html | ReportFormat::Mapfile => {
                assert_eq!(diff.len(), 1, "{f:?}: {diff:?}");
                assert!(diff[0].0.contains("2026-01-01T00:00:00Z"));
                assert!(diff[0].1.contains("2030-12-31T23:59:59Z"));
            }
            _ => assert!(diff.is_empty(), "{f:?}"),
        }
    }
}

/// Observador que cancela al terminar el primer fichero.
struct CancelAfterFirst(AtomicBool);

impl RecoverObserver for CancelAfterFirst {
    fn cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    fn progress(&self, p: &Progress) {
        if p.files_done >= 1 {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

#[test]
fn cancelled_and_incomplete_runs_are_reported_as_such() {
    let obs = CancelAfterFirst(AtomicBool::new(false));
    let (_d, s) = hostile_recovery(Some(&obs));
    assert_eq!(s.status, RunStatus::Cancelled);
    let j = journal_of(&s);
    let txt = text(&gen(&j, ReportFormat::Txt, &fixed()));
    assert!(txt.contains("Recuperación: CANCELADA"), "{txt}");
    let html = text(&gen(&j, ReportFormat::Html, &fixed()));
    assert!(html.contains("Recuperación: CANCELADA"));
    assert!(html.contains("class=\"banner warn\""));
    for r in csv_maps(&gen(&j, ReportFormat::Csv, &fixed())) {
        assert_eq!(r["recuperacion"], "cancelada");
    }
    assert!(text(&gen(&j, ReportFormat::Mapfile, &fixed())).contains("Recuperación: cancelada"));
    // Sin la línea «fin» (ejecución interrumpida): error salvo a petición, y entonces INCOMPLETA.
    let dir = tempfile::tempdir().unwrap();
    let raw = std::fs::read_to_string(&j).unwrap();
    let mut lines: Vec<&str> = raw.lines().collect();
    lines.pop();
    let cut = dir.path().join("cortado.jsonl");
    std::fs::write(&cut, format!("{}\n{{\"tipo\":\"fich", lines.join("\n"))).unwrap();
    assert!(matches!(
        try_gen(&cut, ReportFormat::Txt, &fixed()),
        Err(ReportError::Truncated(_))
    ));
    let allow = ReportOptions {
        allow_incomplete: true,
        ..fixed()
    };
    let txt = text(&gen(&cut, ReportFormat::Txt, &allow));
    assert!(txt.contains("Recuperación: INCOMPLETA"), "{txt}");
    assert!(txt.contains("se descartaron 13 bytes"));
    assert!(txt.contains("Integridad del diario: SIN VERIFICAR"));
    for r in csv_maps(&gen(&cut, ReportFormat::Csv, &allow)) {
        assert_eq!(r["recuperacion"], "incompleta");
        assert_eq!(r["integridad_diario"], "sin_verificar");
    }
}

/// Sustituye la primera aparición de `from` en la línea `n` (desde 0).
fn edit_line(raw: &str, n: usize, from: &str, to: &str) -> String {
    let mut lines: Vec<String> = raw.lines().map(String::from).collect();
    assert!(lines[n].contains(from), "{from} no está en la línea {n}");
    lines[n] = lines[n].replacen(from, to, 1);
    lines.join("\n") + "\n"
}

/// Error esperado de un diario retocado.
type Check = fn(&ReportError) -> bool;

#[test]
fn tampered_journals_are_rejected_and_leave_no_output() {
    let (_d, s) = hostile_recovery(None);
    let j = journal_of(&s);
    let raw = std::fs::read_to_string(&j).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    let n = lines.len();
    // Línea de un fichero con hash (para editar un valor sin romper el JSON).
    let fi = lines
        .iter()
        .position(|l| l.contains("\"ambito\":\"contenido\""))
        .unwrap();
    let sha_pos = lines[fi].find("\"sha256\":\"").unwrap() + 10;
    let old_sha = &lines[fi][sha_pos..sha_pos + 64];
    let first = if old_sha.starts_with('0') { '1' } else { '0' };
    let new_sha = format!("{first}{}", &old_sha[1..]);
    let dir = tempfile::tempdir().unwrap();
    let removed = {
        let mut v = lines.clone();
        v.remove(fi);
        v.join("\n") + "\n"
    };
    let pc = lines
        .iter()
        .position(|l| l.contains("\"ambito\":\"escrito_con_relleno\""))
        .unwrap();
    let cases: Vec<(&str, String, Check)> = vec![
        (
            "hash editado",
            edit_line(&raw, fi, old_sha, &new_sha),
            |e| matches!(e, ReportError::Tampered(_)),
        ),
        ("línea quitada", removed, |e| {
            matches!(e, ReportError::LineCount { .. })
        }),
        (
            "número de líneas cambiado",
            edit_line(
                &raw,
                n - 1,
                &format!("\"lineas\":{n}"),
                &format!("\"lineas\":{}", n + 1),
            ),
            |e| matches!(e, ReportError::LineCount { .. }),
        ),
        (
            "versión",
            edit_line(&raw, 0, "\"version\":1", "\"version\":2"),
            |e| matches!(e, ReportError::Version(_)),
        ),
        (
            "línea después de fin",
            format!("{raw}{}\n", lines[fi]),
            |e| matches!(e, ReportError::Tampered(_)),
        ),
        (
            "ámbito subido a contenido",
            edit_line(&raw, pc, "escrito_con_relleno", "contenido"),
            |e| matches!(e, ReportError::Malformed { .. }),
        ),
        (
            "clave repetida",
            edit_line(&raw, fi, "{\"tipo\"", "{\"tipo\":\"fichero\",\"tipo\""),
            |e| matches!(e, ReportError::Malformed { .. }),
        ),
        ("sin cabecera", lines[1..].join("\n") + "\n", |e| {
            matches!(e, ReportError::HeaderMissing)
        }),
        ("BOM", format!("\u{FEFF}{raw}"), |e| {
            matches!(e, ReportError::Malformed { .. })
        }),
        ("cortado", raw[..raw.len() - 5].to_string(), |e| {
            matches!(e, ReportError::Truncated(_))
        }),
        ("vacío", String::new(), |e| matches!(e, ReportError::Empty)),
        ("segunda cabecera", format!("{}\n{}", lines[0], raw), |e| {
            matches!(e, ReportError::Tampered(_))
        }),
        (
            "extensión desplazada",
            edit_line(
                &raw,
                lines
                    .iter()
                    .position(|l| l.contains("ilegible.bin"))
                    .unwrap(),
                "\"lba\":5000,\"lba_origen\":7048",
                "\"lba\":5000,\"lba_origen\":7049",
            ),
            |e| matches!(e, ReportError::Malformed { .. }),
        ),
    ];
    for (i, (what, content, ok)) in cases.iter().enumerate() {
        let p = dir.path().join(format!("retocado{i}.jsonl"));
        std::fs::write(&p, content).unwrap();
        for f in ReportFormat::ALL {
            match try_gen(&p, f, &fixed()) {
                Err(e) => assert!(ok(&e), "{what} ({f:?}): {e}"),
                Ok(_) => panic!("{what} ({f:?}): aceptado"),
            }
        }
        assert!(
            mr_report::lookup_lba(&p, 0, 1, 10, &fixed()).is_err(),
            "{what}"
        );
        // Por la API: ningún fichero de salida.
        let out = dir.path().join(format!("salida{i}.html"));
        assert!(
            mr_api::report_generate(&p, ReportFormat::Html, &out, false, &fixed(), None).is_err()
        );
        assert!(!out.exists(), "{what}: quedó una salida");
    }
    assert!(
        std::fs::read_dir(dir.path()).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".mrtmp")),
        "temporales sin borrar"
    );
    // Diario anterior a #27 (sin «resumen_sha256» ni «extensiones»): se acepta con integridad
    // «solo_lineas» y sin lista de sectores, y los informes lo dicen.
    let last = lines[n - 1];
    let k = last.find(",\"resumen_sha256\"").unwrap();
    let body: Vec<String> = lines[..n - 1].iter().map(|l| strip_extents(l)).collect();
    let old = format!("{}\n{}}}\n", body.join("\n"), &last[..k]);
    assert!(!old.contains("extensiones"));
    let p = dir.path().join("antiguo.jsonl");
    std::fs::write(&p, old).unwrap();
    let txt = text(&gen(&p, ReportFormat::Txt, &fixed()));
    assert!(txt.contains("Integridad del diario: solo el número de líneas"));
    assert!(
        txt.contains("flujos no tienen extensiones en el diario"),
        "{txt}"
    );
    let (_, v, sum) = mr_report::verify(&p, &fixed()).unwrap();
    assert_eq!(v.integrity, Integrity::LinesOnly);
    assert_eq!(v.completion, Completion::Complete);
    assert_eq!(sum.streams_without_extents, sum.streams);
    assert_eq!(csv_maps(&gen(&p, ReportFormat::Sectors, &fixed())).len(), 0);
    assert!(
        mr_report::lookup_lba(&p, 7048, 1, 10, &fixed())
            .unwrap()
            .incomplete_lists
    );
}

/// Quita `extensiones` y `extensiones_truncadas` de cada flujo de una línea (como en un diario
/// escrito antes de #27).
fn strip_extents(line: &str) -> String {
    let mut s = line.to_string();
    while let Some(a) = s.find(",\"extensiones\":") {
        let tail = "\"extensiones_truncadas\":";
        let b = a + s[a..].find(tail).unwrap() + tail.len();
        let b = b + if s[b..].starts_with("true") { 4 } else { 5 };
        s.replace_range(a..b, "");
    }
    s
}

#[test]
fn reports_never_replace_the_journal_or_the_source_and_are_atomic() {
    use mr_api::mr_fs_ntfs::testvol::tree_volume;
    use mr_api::mr_recover::{RecoverOptions, Selection};
    use mr_api::mr_vfs::{NodeId, NtfsBuildOptions};
    use mr_api::task::TaskContext;
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("arbol.img");
    std::fs::write(&img, tree_volume(true).image).unwrap();
    let before = std::fs::read(&img).unwrap();
    let src = mr_api::open_source(&img, 0).unwrap();
    let vol = mr_api::ntfs_open(&src).unwrap();
    let vfs = mr_api::vfs_build_ntfs(&vol, &NtfsBuildOptions::default(), &TaskContext::detached())
        .unwrap();
    let req = mr_api::RecoverRequest {
        selection: Selection {
            nodes: vec![NodeId::ROOT],
            ..Selection::default()
        },
        options: RecoverOptions::new(dir.path().join("rec")),
    };
    let s = mr_api::recover(&src, &vol, &vfs, &req, &TaskContext::detached()).unwrap();
    let j = s.journal.clone();
    let jbytes = std::fs::read(&j).unwrap();
    // El origen citado en el diario y el propio diario están protegidos (sin y con --overwrite).
    for overwrite in [false, true] {
        for out in [img.clone(), j.clone()] {
            let e = mr_api::report_generate(&j, ReportFormat::Txt, &out, overwrite, &fixed(), None)
                .unwrap_err();
            assert!(
                matches!(
                    e,
                    mr_api::ApiError::InvalidArgument(_) | mr_api::ApiError::OutputExists(_)
                ),
                "{e}"
            );
        }
    }
    assert_eq!(std::fs::read(&img).unwrap(), before, "origen intacto");
    assert_eq!(std::fs::read(&j).unwrap(), jbytes, "diario intacto");
    // Una salida existente no se sustituye sin la petición explícita.
    let out = dir.path().join("informe.txt");
    std::fs::write(&out, b"previo").unwrap();
    assert!(matches!(
        mr_api::report_generate(&j, ReportFormat::Txt, &out, false, &fixed(), None),
        Err(mr_api::ApiError::OutputExists(_))
    ));
    assert_eq!(std::fs::read(&out).unwrap(), b"previo");
    let info = mr_api::report_generate(&j, ReportFormat::Txt, &out, true, &fixed(), None).unwrap();
    assert_eq!(info.verdict.completion, Completion::Complete);
    assert_eq!(
        std::fs::read(&out).unwrap(),
        gen(&j, ReportFormat::Txt, &fixed())
    );
    // Todos los formatos con sus nombres; una segunda vez sin sustituir no escribe ninguno.
    let rep = dir.path().join("informes");
    let all = mr_api::report_generate_all(&j, &rep, false, &fixed(), Some(&src)).unwrap();
    assert_eq!(all.len(), ReportFormat::ALL.len());
    for (f, (p, _)) in ReportFormat::ALL.iter().zip(&all) {
        assert_eq!(
            p.file_name().unwrap().to_string_lossy(),
            mr_report::default_name(&j, *f)
        );
        assert_eq!(std::fs::read(p).unwrap(), gen(&j, *f, &fixed()), "{f:?}");
    }
    assert!(matches!(
        mr_api::report_generate_all(&j, &rep, false, &fixed(), Some(&src)),
        Err(mr_api::ApiError::OutputExists(_))
    ));
    mr_api::report_generate_all(&j, &rep, true, &fixed(), Some(&src)).unwrap();
    assert_eq!(
        std::fs::read_dir(&rep).unwrap().count(),
        ReportFormat::ALL.len()
    );
    assert!(
        mr_report::default_name(Path::new("x/recuperacion-1.jsonl"), ReportFormat::Html)
            .ends_with("recuperacion-1-informe.html")
    );
}

#[test]
fn synthetic_journal_reads_and_lists_every_range() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("sintetico.jsonl");
    let mut f = std::io::BufWriter::new(std::fs::File::create(&p).unwrap());
    let lines = mr_report::synth::write_journal(&mut f, 2000, 3, "completa").unwrap();
    drop(f);
    let (_, v, sum) = mr_report::verify(&p, &fixed()).unwrap();
    assert_eq!(v.lines, lines);
    assert_eq!(v.integrity, Integrity::Verified);
    assert_eq!(sum.files, 2000);
    assert_eq!(sum.untrusted_ranges, 6000);
    assert_eq!(sum.extents, 2000);
    assert_eq!(sum.extent_sectors, 16_000);
    assert_eq!(
        csv_maps(&gen(&p, ReportFormat::Ranges, &fixed())).len(),
        6000
    );
    // Los ficheros están en disco en orden inverso: el índice (con tandas en disco) los invierte.
    let rows = csv_maps(&gen(
        &p,
        ReportFormat::LbaIndex,
        &ReportOptions {
            sort_memory_records: 100,
            ..fixed()
        },
    ));
    assert_eq!(rows.len(), 2000);
    for (n, r) in rows.iter().enumerate() {
        let i = 1999 - n as u64;
        assert_eq!(r["lba_origen"], (2048 + 8 * n as u64).to_string());
        assert_eq!(r["ruta_virtual"], format!("/d{}/f{i}.bin", i / 1000));
        assert_eq!(r["bytes_no_fiables"], "1536");
        assert_eq!(r["estados_no_fiables"], "unreadable");
    }
}

#[test]
fn text_list_shows_only_content_hashes_and_one_row_per_stream() {
    let (_d, s) = hostile_recovery(None);
    let j = journal_of(&s);
    let es = entries(&j);
    let list = text(&gen(&j, ReportFormat::List, &fixed()));
    assert!(list.starts_with('\u{FEFF}'));
    let rows: Vec<&str> = list
        .split("\r\n")
        .skip_while(|l| !l.starts_with("-----"))
        .skip(1)
        .take_while(|l| !l.is_empty())
        .collect();
    let want: usize = es.iter().map(|e| e.streams.len().max(1)).sum();
    assert_eq!(rows.len(), want);
    let mut it = rows.iter();
    for e in &es {
        for k in 0..e.streams.len().max(1) {
            let r = it.next().unwrap();
            assert!(r.trim_start().starts_with(&format!("{} ", e.line)), "{r}");
            let Some(st) = e.streams.get(k) else {
                assert!(r.contains(" no_calculado "));
                continue;
            };
            assert!(r.contains(&format!(" {} ", st.hashes.scope.code())), "{r}");
            match (&st.hashes.values, st.hashes.scope) {
                (Some(v), Scope::Content) => assert!(r.contains(&v[3]), "{r}"),
                // Un hash sobre relleno nunca aparece en la lista.
                (Some(v), _) => assert!(!list.contains(&v[3]), "{r}"),
                (None, _) => {}
            }
            if !st.name.is_empty() {
                assert!(r.ends_with(&format!(":{}", st.name)), "{r}");
            }
        }
    }
    // Una línea por fila: los caracteres ocultos de los nombres van escapados.
    assert!(list.contains("factura[U+202E]fdp.exe"));
    assert!(!list.contains('\u{202E}'));
}
