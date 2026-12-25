//! Pruebas del barrido con muestras construidas en Rust (el corpus del generador independiente
//! está en `tests/corpus.rs`).

use crate::calc::{gif, jpeg, png, riff, zip};
use crate::library::Library;
use crate::result::{DataState, EndMark, SizeSource};
use crate::scan::{
    scan, Granularity, NoObserver, ScanObserver, ScanOptions, ScanProgress, ScanStatus,
};
use mr_io::resilient::ReadPolicy;
use mr_io::{FaultyDevice, MemDevice};
use std::cell::Cell;

fn rand_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Imagen con `files` en las posiciones dadas sobre un fondo de ceros.
fn image(size: usize, files: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let mut v = vec![0u8; size];
    for (off, f) in files {
        v[*off..*off + f.len()].copy_from_slice(f);
    }
    v
}

fn dev(v: Vec<u8>) -> FaultyDevice<MemDevice> {
    FaultyDevice::new(MemDevice::new(v, 512).unwrap())
}

#[test]
fn cluster_granularity_only_sees_cluster_starts() {
    let p = png::tests::png(500);
    let img = image(64 * 1024, &[(4096, p.clone()), (4096 * 3 + 512, p.clone())]);
    let d = dev(img);
    let lib = Library::builtin();
    let opts = |g| ScanOptions {
        granularity: g,
        ..ScanOptions::default()
    };
    let s = scan(&d, &lib, &opts(Granularity::Sector), &NoObserver).unwrap();
    assert_eq!(
        s.findings.iter().map(|f| f.offset).collect::<Vec<_>>(),
        vec![4096, 12800]
    );
    let c = scan(
        &d,
        &lib,
        &opts(Granularity::Cluster {
            size: 4096,
            origin: 0,
        }),
        &NoObserver,
    )
    .unwrap();
    assert_eq!(
        c.findings.iter().map(|f| f.offset).collect::<Vec<_>>(),
        vec![4096]
    );
    // Origen de los clústeres desplazado: ahora solo el segundo.
    let o = scan(
        &d,
        &lib,
        &opts(Granularity::Cluster {
            size: 4096,
            origin: 512,
        }),
        &NoObserver,
    )
    .unwrap();
    assert_eq!(
        o.findings.iter().map(|f| f.offset).collect::<Vec<_>>(),
        vec![12800]
    );
    assert!(scan(
        &d,
        &lib,
        &opts(Granularity::Cluster {
            size: 1000,
            origin: 0
        }),
        &NoObserver
    )
    .is_err());
}

struct CancelAfter {
    pages: Cell<u32>,
    limit: u32,
    seen: Cell<u64>,
}

impl ScanObserver for CancelAfter {
    fn cancelled(&self) -> bool {
        self.pages.get() >= self.limit
    }
    fn progress(&self, p: &ScanProgress) {
        self.pages.set(self.pages.get() + 1);
        self.seen.set(p.bytes_done);
    }
}

#[test]
fn cancellation_returns_a_partial_result() {
    let p = png::tests::png(500);
    let w = riff::tests::wav(100);
    let img = image(
        8 << 20,
        &[(0, p.clone()), (2 << 20, w.clone()), (6 << 20, p.clone())],
    );
    let d = dev(img);
    let obs = CancelAfter {
        pages: Cell::new(0),
        limit: 3,
        seen: Cell::new(0),
    };
    let r = scan(&d, &Library::builtin(), &ScanOptions::default(), &obs).unwrap();
    assert_eq!(r.status, ScanStatus::Cancelled);
    assert_eq!(r.stats.bytes_scanned, 3 << 20);
    let offs: Vec<u64> = r.findings.iter().map(|f| f.offset).collect();
    assert_eq!(offs, vec![0, 2 << 20]);
    assert!(obs.seen.get() <= 3 << 20);
}

#[test]
fn user_signatures_footer_field_and_next_signature() {
    let mut lib = Library::builtin();
    let errs = lib.add_user(
        r#"
[[tipo]]
id = "pie_primero"
extensiones = ["pp"]
categoria = "texto"
tamano_max = "64 KiB"
  [[tipo.cabecera]]
  patron = '"<PP1>"'
  [tipo.pie]
  patron = '"</PP>"'
  regla = "primero"

[[tipo]]
id = "pie_ultimo"
extensiones = ["pu"]
categoria = "texto"
tamano_max = "64 KiB"
  [[tipo.cabecera]]
  patron = '"<PU1>"'
  [tipo.pie]
  patron = '"</PU>"'
  regla = "ultimo"
  incluir = false

[[tipo]]
id = "campo"
extensiones = ["cmp"]
categoria = "otros"
  [[tipo.cabecera]]
  patron = '"CMP!" ?? ?? "ok"'
  [tipo.campo_tamano]
  desplazamiento = 4
  ancho = 2
  orden = "be"
  escala = 2
  ajuste = 6

[[tipo]]
id = "abierto"
extensiones = ["ab"]
categoria = "otros"
tamano_max = "8 KiB"
  [[tipo.cabecera]]
  patron = '"OPEN-FILE"'

[[tipo]]
id = "debil"
extensiones = ["db"]
categoria = "otros"
calculador = "riff"
  [[tipo.cabecera]]
  patron = '"WK"'
"#,
        "u.toml",
    );
    assert!(errs.is_empty(), "{errs:?}");
    let mut pp = b"<PP1> uno </PP> dos </PP>".to_vec();
    pp.resize(100, b' ');
    let pu = b"<PU1> uno </PU> dos </PU> tres".to_vec();
    let mut cmp = b"CMP!\x00\x05ok".to_vec();
    cmp.resize(16, 0xEE);
    let img = image(
        64 * 1024,
        &[
            (0, pp),
            (1024, pu),
            (2048, cmp),
            (4096, b"OPEN-FILE".to_vec()),
            // Firma débil a mitad del abierto: no lo cierra (y sin validar no es resultado).
            (5120, b"WK".to_vec()),
            (10240, png::tests::png(100)),
            (20480, b"OPEN-FILE".to_vec()),
        ],
    );
    let r = scan(&dev(img), &lib, &ScanOptions::default(), &NoObserver).unwrap();
    let by = |o: u64| r.findings.iter().find(|f| f.offset == o).unwrap();
    let f = by(0);
    assert_eq!(
        (f.length, f.size_source, f.mark),
        (15, SizeSource::Footer, EndMark::Verified)
    );
    let f = by(1024);
    assert_eq!((f.length, f.size_source), (20, SizeSource::Footer));
    let f = by(2048);
    assert_eq!(
        (f.length, f.size_source, f.mark),
        (16, SizeSource::Field, EndMark::Estimated)
    );
    assert_eq!(f.data_state, DataState::IntegroNoVerificable);
    let f = by(4096);
    assert_eq!(
        (f.length, f.size_source, f.mark),
        (6144, SizeSource::NextSignature, EndMark::NotFound)
    );
    assert_eq!(f.category.name(), "otros");
    // El último llega a su máximo (8 KiB).
    let f = by(20480);
    assert_eq!((f.length, f.size_source), (8192, SizeSource::Maximum));
    assert!(r.findings.iter().all(|f| f.offset != 5120));
    assert_eq!(r.findings.len(), 6);
}

#[test]
fn the_fill_pattern_is_never_a_signature() {
    let mut lib = Library::default();
    assert!(lib
        .add_user(
            "[[tipo]]\nid = \"relleno\"\nextensiones = [\"r\"]\ncategoria = \"otros\"\ntamano_max = 4096\n[[tipo.cabecera]]\npatron = '\"BAD!BAD!\"'\n",
            "u.toml",
        )
        .is_empty());
    let mut img = vec![0u8; 32 * 1024];
    img[8192..8200].copy_from_slice(b"BAD!BAD!");
    // Sectores 2 y 3 ilegibles: el lector los entrega con el relleno BAD!.
    let d = dev(img).with_bad([2, 3]);
    let r = scan(
        &d,
        &lib,
        &ScanOptions {
            granularity: Granularity::Byte,
            read_policy: ReadPolicy::default(),
            ..ScanOptions::default()
        },
        &NoObserver,
    )
    .unwrap();
    assert_eq!(
        r.findings.iter().map(|f| f.offset).collect::<Vec<_>>(),
        vec![8192]
    );
    assert_eq!(r.stats.unverifiable_starts, 1024);
    assert_eq!(r.stats.untrusted_sectors, 2);
}

#[test]
fn random_data_gives_no_false_positives() {
    let d = dev(rand_bytes(4 << 20, 0x1234_5678));
    for g in [Granularity::Sector, Granularity::Byte] {
        let r = scan(
            &d,
            &Library::builtin(),
            &ScanOptions {
                granularity: g,
                ..ScanOptions::default()
            },
            &NoObserver,
        )
        .unwrap();
        assert!(r.findings.is_empty(), "{:?}: {:?}", g, r.findings);
    }
}

#[test]
fn contained_files_and_limits() {
    // Un ZIP almacenado con un GIF y un JPEG dentro alineados a sector: el ZIP los contiene.
    let g = gif::tests::gif(2);
    let j = jpeg::tests::jpeg(800, false);
    // Datos de la única entrada (desde el byte 31) con el GIF en 512 y el JPEG en 1024.
    let mut pad = vec![0u8; 512 - 31];
    pad.extend(&g);
    pad.resize(1024 - 31, 0);
    pad.extend(&j);
    let zz = zip::tests::zip(&[("x", &pad)], b"comentario");
    assert_eq!(&zz[512..518], b"GIF89a");
    let img = image(16 * 1024, &[(0, zz.clone())]);
    let r = scan(
        &dev(img.clone()),
        &Library::builtin(),
        &ScanOptions::default(),
        &NoObserver,
    )
    .unwrap();
    assert_eq!(r.findings.len(), 1);
    assert_eq!(r.findings[0].length, zz.len() as u64);
    assert_eq!(r.stats.inside_other, 2);
    // Límite de resultados.
    let p = png::tests::png(10);
    let many: Vec<(usize, Vec<u8>)> = (0..8).map(|i| (i * 1024, p.clone())).collect();
    let r = scan(
        &dev(image(16 * 1024, &many)),
        &Library::builtin(),
        &ScanOptions {
            max_findings: 3,
            ..ScanOptions::default()
        },
        &NoObserver,
    )
    .unwrap();
    assert_eq!(r.status, ScanStatus::LimitReached);
    assert_eq!(r.findings.len(), 3);
}
