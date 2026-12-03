//! Utilidades de las pruebas de los informes: recuperaciones reales sobre árboles sintéticos
//! (con las utilidades de las pruebas de `mr-recover`), generación en memoria, un analizador CSV
//! RFC 4180 propio e independiente del escritor y lectura del diario con el lector estricto.

#![allow(dead_code)]

#[path = "../../../mr-recover/tests/common/mod.rs"]
pub mod rc;

use std::path::{Path, PathBuf};

use mr_api::mr_recover::mem::{MemContent, MemStream};
use mr_api::mr_recover::source::RangeState;
use mr_api::mr_recover::{RecoverObserver, RecoverSummary, DEFAULT_FILL};
use mr_api::mr_vfs::{Category, DataState, NodeKind};
use mr_report::reader::{JournalReader, ReadOptions};
use mr_report::{Entry, ReportFormat, ReportOptions};

/// Nombres hostiles: marcado HTML, comillas, `&`, marcas bidireccionales, fórmulas de hoja de
/// cálculo, comas y saltos de línea.
pub const HOSTILE: [&str; 9] = [
    "<script>alert(1)</script>.txt",
    "a\"b'c&d<e>.txt",
    "factura\u{202E}fdp.exe",
    "=HYPERLINK(\"http://x\",\"y\").txt",
    "-2+3.txt",
    "@SUM(A1).txt",
    "coma, y \"comillas\".txt",
    "dos\nlineas.txt",
    "\u{2066}iso\u{2069}\u{200F}.txt",
];

/// Opciones de informe deterministas.
pub fn fixed() -> ReportOptions {
    ReportOptions {
        generated_at: Some("2026-01-01T00:00:00Z".into()),
        ..ReportOptions::default()
    }
}

/// Recuperación de un árbol sintético con nombres hostiles, un fichero con dos tramos ilegibles
/// (LBA del volumen 5000, 16 sectores), uno con un tramo posiblemente sobrescrito sin LBA (sin
/// situar en disco), uno sobrescrito omitido y un flujo alternativo. Los nombres hostiles están en
/// las LBA del volumen `100 + 2 i` y el fichero con flujo, en 7000 (principal) y 7100 (flujo); el
/// volumen empieza en la LBA 2048 del origen. Devuelve el destino (temporal) y el resumen.
pub fn hostile_recovery(obs: Option<&dyn RecoverObserver>) -> (tempfile::TempDir, RecoverSummary) {
    let mut t = rc::Tree::new();
    let mut c = MemContent::new(DEFAULT_FILL);
    let dir = t.dir(mr_api::mr_vfs::NodeId::ROOT, "Carpeta <b>");
    for (i, n) in HOSTILE.iter().enumerate() {
        let (_, r) = t.file(dir, n, 64 + i as u64);
        c.put(
            r,
            "",
            MemStream {
                data: vec![b'a' + i as u8; 64 + i],
                ranges: vec![],
            },
        );
        c.place(r, "", 100 + 2 * i as u64);
    }
    let (_, bad) = t.node(
        dir,
        &rc::units("ilegible.bin"),
        NodeKind::File,
        Category::Live,
        Some(DataState::Integro),
        8192,
        0,
    );
    c.put(
        bad,
        "",
        MemStream {
            data: vec![0x11; 8192],
            ranges: vec![
                (1024, 1024, RangeState::Unreadable, Some(5002)),
                (4096, 512, RangeState::Unreadable, Some(5008)),
            ],
        },
    );
    c.place(bad, "", 5000);
    let (_, ow) = t.node(
        dir,
        &rc::units("borrado.bin"),
        NodeKind::File,
        Category::Deleted,
        Some(DataState::Parcial),
        4096,
        mr_api::mr_vfs::flags::DELETED,
    );
    c.put(
        ow,
        "",
        MemStream {
            data: vec![0x22; 4096],
            ranges: vec![(0, 2048, RangeState::PossiblyOverwritten, None)],
        },
    );
    let (_, gone) = t.node(
        dir,
        &rc::units("sobrescrito.bin"),
        NodeKind::File,
        Category::Deleted,
        Some(DataState::Sobrescrito),
        4096,
        mr_api::mr_vfs::flags::DELETED,
    );
    let _ = gone;
    let (_, ads) = t.file(dir, "con flujo.txt", 9);
    c.put(
        ads,
        "",
        MemStream {
            data: b"principal".to_vec(),
            ranges: vec![],
        },
    );
    c.put(
        ads,
        "<Zone>",
        MemStream {
            data: b"[ZoneTransfer]".to_vec(),
            ranges: vec![],
        },
    );
    c.place(ads, "", 7000);
    c.place(ads, "<Zone>", 7100);
    let vfs = t.finish();
    let dest = tempfile::tempdir().unwrap();
    let opts = rc::opts(dest.path());
    let sel = rc::all(&vfs);
    let s = run(
        &vfs,
        &c,
        sel,
        &opts,
        obs.unwrap_or(&mr_api::mr_recover::NoObserver),
    );
    (dest, s)
}

/// Recuperación con un origen descrito como uno real (sectores de 512 bytes, 16 MiB, volumen en
/// la LBA 2048), para que el diario tenga LBA del origen distintas de las del volumen.
pub fn run(
    vfs: &mr_api::mr_vfs::Vfs,
    content: &dyn mr_api::mr_recover::source::ContentSource,
    sel: mr_api::mr_recover::Selection,
    opts: &mr_api::mr_recover::RecoverOptions,
    obs: &dyn RecoverObserver,
) -> RecoverSummary {
    let src = rc::dummy_source();
    let sink = mr_api::ApiSink::new(&src);
    let info = mr_api::mr_recover::SourceInfo {
        path: String::new(),
        description: "origen sintético".into(),
        size: 16 << 20,
        sector_size: 512,
        volume_start_lba: Some(2048),
    };
    mr_api::mr_recover::recover(vfs, content, &sink, &info, &sel, opts, obs).expect("recuperación")
}

/// Informe en memoria (carpeta de tandas temporal).
pub fn gen(journal: &Path, f: ReportFormat, o: &ReportOptions) -> Vec<u8> {
    try_gen(journal, f, o).unwrap_or_else(|e| panic!("{f:?}: {e}"))
}

pub fn try_gen(
    journal: &Path,
    f: ReportFormat,
    o: &ReportOptions,
) -> Result<Vec<u8>, mr_report::ReportError> {
    let spill = tempfile::tempdir().unwrap();
    let mut v = Vec::new();
    mr_report::generate(journal, f, &mut v, o, spill.path())?;
    assert_eq!(
        std::fs::read_dir(spill.path()).unwrap().count(),
        0,
        "tandas temporales sin borrar"
    );
    Ok(v)
}

/// Entradas del diario (lector estricto).
pub fn entries(journal: &Path) -> Vec<Entry> {
    let mut r = JournalReader::open(journal, ReadOptions::default()).unwrap();
    let mut v = Vec::new();
    while let Some((e, _)) = r.next_entry().unwrap() {
        v.push(e);
    }
    r.finish().unwrap();
    v
}

/// Analizador CSV RFC 4180 (comillas, comillas duplicadas, CR LF dentro de un campo) que exige
/// CRLF como fin de registro. Quita una marca BOM inicial.
pub fn parse_csv(bytes: &[u8]) -> Vec<Vec<String>> {
    let text = std::str::from_utf8(bytes).expect("CSV en UTF-8");
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut quoted = false;
    let mut at_start = true;
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if at_start => {
                quoted = true;
                at_start = false;
            }
            '"' => panic!("comilla en medio de un campo sin comillas: {field:?}"),
            ',' => {
                row.push(std::mem::take(&mut field));
                at_start = true;
            }
            '\r' => {
                assert_eq!(chars.next(), Some('\n'), "CR sin LF fuera de comillas");
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                at_start = true;
            }
            '\n' => panic!("LF sin CR fuera de comillas"),
            c => {
                field.push(c);
                at_start = false;
            }
        }
    }
    assert!(!quoted, "comillas sin cerrar");
    assert!(
        field.is_empty() && row.is_empty(),
        "último registro sin CRLF"
    );
    rows
}

/// Filas como mapas columna → valor.
pub fn csv_maps(bytes: &[u8]) -> Vec<std::collections::BTreeMap<String, String>> {
    let rows = parse_csv(bytes);
    let head = rows[0].clone();
    rows[1..]
        .iter()
        .map(|r| {
            assert_eq!(r.len(), head.len(), "fila con otro número de columnas");
            head.iter().cloned().zip(r.iter().cloned()).collect()
        })
        .collect()
}

/// Deshace la protección contra fórmulas de un texto del CSV.
pub fn unguard(s: &str) -> String {
    match s.strip_prefix('\'') {
        Some(rest) if mr_report::text::starts_like_formula(rest) => rest.to_string(),
        _ => s.to_string(),
    }
}

/// Copia del diario en otra ruta (para retocarlo).
pub fn copy_journal(journal: &Path, dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::copy(journal, &p).unwrap();
    p
}
