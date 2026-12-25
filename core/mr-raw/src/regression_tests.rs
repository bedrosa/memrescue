//! Regresiones de la revisión independiente de la búsqueda RAW: cada prueba reproduce un
//! escenario en el que un resultado se presentaba como mejor de lo que es, o se perdía.

use crate::calc::{jpeg, png, riff, zip};
use crate::library::Library;
use crate::result::{DataState, EndMark, Finding, SizeSource};
use crate::scan::{
    scan, Granularity, NoObserver, ScanObserver, ScanOptions, ScanProgress, ScanReport,
};
use mr_io::{FaultyDevice, MemDevice};
use std::cell::Cell;

const MODES: [Granularity; 2] = [Granularity::Sector, Granularity::Byte];

/// Imagen de `size` bytes a cero con `files` en las posiciones dadas.
fn image(size: usize, files: &[(usize, &[u8])]) -> Vec<u8> {
    let mut v = vec![0u8; size];
    for (off, f) in files {
        v[*off..*off + f.len()].copy_from_slice(f);
    }
    v
}

fn run(img: Vec<u8>, bad: &[u64], opts: &ScanOptions) -> ScanReport {
    let d = FaultyDevice::new(MemDevice::new(img, 512).unwrap()).with_bad(bad.iter().copied());
    scan(&d, &Library::builtin(), opts, &NoObserver).unwrap()
}

fn mode(granularity: Granularity) -> ScanOptions {
    ScanOptions {
        granularity,
        ..ScanOptions::default()
    }
}

fn at(r: &ScanReport, off: u64) -> &Finding {
    r.findings
        .iter()
        .find(|f| f.offset == off)
        .unwrap_or_else(|| panic!("falta un resultado en {off}: {:#?}", r.findings))
}

/// PDF con tabla de referencias cruzadas clásica y, si se da, un JPEG sin comprimir
/// (`DCTDecode`) que empieza en el byte 4096. `linear`: con diccionario de linealización, `%%EOF`
/// de la primera página cerca del inicio y `startxref` final que apunta a la primera sección
/// (ISO 32000-1 anexo F).
fn pdf(jpg: &[u8], linear: bool) -> Vec<u8> {
    let mut v = b"%PDF-1.4\n".to_vec();
    let mut first = 0;
    if linear {
        v.extend(b"1 0 obj\n<< /Linearized 1 /L 0000000000 /O 3 /N 1 >>\nendobj\n");
        first = v.len();
        v.extend(b"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 1 >>\nstartxref\n0\n%%EOF\n");
    }
    let head = b"5 0 obj\n<< /Subtype /Image /Filter /DCTDecode >>\nstream\n";
    v.extend(b"4 0 obj\n(");
    v.resize(4096 - head.len() - 9, b'r');
    v.extend(b")\nendobj\n");
    v.extend(head);
    assert_eq!(v.len(), 4096);
    v.extend(jpg);
    v.extend(b"\nendstream\nendobj\n6 0 obj\n(");
    v.resize(v.len() + 30_000, b't');
    v.extend(b")\nendobj\n");
    let x = v.len();
    v.extend(b"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 7 >>\n");
    let target = if linear { first } else { x };
    v.extend(format!("startxref\n{target}\n%%EOF\n").as_bytes());
    if linear {
        let l = format!("{:010}", v.len());
        let p = v.windows(4).position(|w| w == b"/L 0").unwrap() + 3;
        v[p..p + 10].copy_from_slice(l.as_bytes());
    }
    v
}

/// Añade una actualización incremental de `n` bytes de contenido.
fn update(v: &mut Vec<u8>, n: usize) {
    v.extend(b"9 0 obj\n(");
    v.resize(v.len() + n, b'u');
    v.extend(b")\nendobj\n");
    let x = v.len();
    v.extend(b"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 9 >>\n");
    v.extend(format!("startxref\n{x}\n%%EOF\n").as_bytes());
}

#[test]
fn a_pdf_is_not_cut_at_an_embedded_jpeg() {
    let j = jpeg::tests::jpeg(3000, false);
    for linear in [false, true] {
        let p = pdf(&j, linear);
        for m in MODES {
            let r = run(image(128 * 1024, &[(1024, &p)]), &[], &mode(m));
            assert_eq!(r.findings.len(), 1, "{linear} {m:?}: {:#?}", r.findings);
            let f = at(&r, 1024);
            assert_eq!(f.length, p.len() as u64, "{linear} {m:?}");
            assert_eq!(
                (f.size_source, f.mark),
                (SizeSource::Footer, EndMark::Verified)
            );
            assert_eq!(f.data_state, DataState::Integro);
        }
    }
}

#[test]
fn a_pdf_cut_after_an_early_eof_is_never_intact() {
    let j = jpeg::tests::jpeg(3000, false);
    // El final se perdió (sobrescrito con ceros): solo queda el %%EOF de la primera página.
    let p = pdf(&j, true);
    for m in MODES {
        let r = run(image(128 * 1024, &[(1024, &p[..20_000])]), &[], &mode(m));
        let f = at(&r, 1024);
        assert!(!f.end_verified, "{f:?}");
        assert_ne!(f.data_state, DataState::Integro);
        // La imagen incrustada no se pierde: el PDF sin final verificado no la oculta.
        assert_eq!(at(&r, 1024 + 4096).length, j.len() as u64);
    }
    // startxref que no lleva a una tabla de referencias.
    let mut p = pdf(&j, false);
    let x = p.windows(4).rposition(|w| w == b"xref").unwrap();
    let x = p[..x].windows(5).rposition(|w| w == b"xref\n").unwrap();
    p[x] = b'y';
    let r = run(
        image(128 * 1024, &[(1024, &p)]),
        &[],
        &mode(Granularity::Sector),
    );
    assert_eq!(at(&r, 1024).length, p.len() as u64);
    assert_eq!(at(&r, 1024).mark, EndMark::Estimated);
    // Una segunda copia idéntica detrás no convence al primero, ya truncado.
    let p = pdf(&j, false);
    let r = run(
        image(256 * 1024, &[(0, &p[..20_000]), (65536, &p)]),
        &[],
        &mode(Granularity::Sector),
    );
    assert!(!at(&r, 0).end_verified);
    assert_eq!(at(&r, 65536).data_state, DataState::Integro);
}

#[test]
fn an_unreadable_final_pdf_eof_is_not_an_intact_older_revision() {
    let mut p = pdf(&[], false);
    let old = p.len();
    update(&mut p, 3000);
    let r = run(
        image(128 * 1024, &[(0, &p)]),
        &[],
        &mode(Granularity::Sector),
    );
    assert_eq!(at(&r, 0).length, p.len() as u64);
    assert_eq!(at(&r, 0).data_state, DataState::Integro);
    let bad = (p.len() as u64 - 3) / 512;
    let r = run(
        image(128 * 1024, &[(0, &p)]),
        &[bad, bad - 1],
        &mode(Granularity::Sector),
    );
    let f = at(&r, 0);
    assert_eq!(f.length, old as u64);
    assert!(!f.end_verified, "{f:?}");
    assert_eq!(f.mark, EndMark::Estimated);
    assert_eq!(f.unreadable_at, Some((bad - 1) * 512));
    assert_eq!(f.data_state, DataState::IntegroNoVerificable);
    assert!(f.anomalies().contains(&"ilegible"));
}

#[test]
fn unreadable_sectors_skipped_by_a_user_footer_search_unverify_the_end() {
    for (rule, len) in [("ultimo", 105u64), ("primero", 4096 + 5)] {
        let mut lib = Library::default();
        let e = lib.add_user(
            &format!("[[tipo]]\nid = \"u\"\nextensiones = [\"u\"]\ncategoria = \"texto\"\ntamano_max = 8192\n[[tipo.cabecera]]\npatron = '\"<USR>\"'\n[tipo.pie]\npatron = '\"<END>\"'\nregla = \"{rule}\"\n"),
            "u.toml",
        );
        assert!(e.is_empty(), "{e:?}");
        let first = if rule == "ultimo" { 100 } else { 4096 };
        let img = image(
            32 * 1024,
            &[(0, b"<USR>"), (first, b"<END>"), (1030, b"<END>")],
        );
        let d = FaultyDevice::new(MemDevice::new(img, 512).unwrap()).with_bad([2]);
        let r = scan(&d, &lib, &ScanOptions::default(), &NoObserver).unwrap();
        let f = at(&r, 0);
        assert_eq!(f.length, len);
        assert!(!f.end_verified, "{rule}: {f:?}");
        assert_eq!(f.unreadable_at, Some(1024), "{rule}");
        assert_ne!(f.data_state, DataState::Integro);
    }
}

#[test]
fn a_pdf_with_bytes_before_the_header_is_found() {
    let body = pdf(&[], false);
    for pre in [&b"\xEF\xBB\xBF"[..], &[b'h'; 100][..], &b"\r\n"[..]] {
        let p = [pre, &body].concat();
        let r = run(
            image(128 * 1024, &[(2048, &p)]),
            &[],
            &mode(Granularity::Sector),
        );
        let f = at(&r, 2048);
        assert_eq!((f.type_id.as_str(), f.length), ("pdf", p.len() as u64));
        assert_eq!(f.data_state, DataState::Integro);
        let r = run(
            image(128 * 1024, &[(2048, &p)]),
            &[],
            &mode(Granularity::Byte),
        );
        assert_eq!(at(&r, 2048 + pre.len() as u64).length, body.len() as u64);
    }
}

#[test]
fn an_unverified_size_does_not_hide_later_files() {
    let j = jpeg::tests::jpeg(3000, false);
    let mut w = riff::tests::wav(500);
    w[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    let p = png::tests::png(3000);
    // MP4 cuya caja mdat declara 3 GB, con su zona reutilizada por otros ficheros.
    let mut m = b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2".to_vec();
    m.extend(3_000_000_000u32.to_be_bytes());
    m.extend(b"mdat");
    for (head, ty) in [(&w, "wav"), (&m, "mp4")] {
        for g in MODES {
            let r = run(
                image(256 * 1024, &[(0, head), (65536, &j), (131072, &p)]),
                &[],
                &mode(g),
            );
            assert_eq!(at(&r, 0).type_id, ty);
            assert_eq!(at(&r, 65536).data_state, DataState::Integro, "{ty} {g:?}");
            assert_eq!(at(&r, 131072).data_state, DataState::Integro, "{ty} {g:?}");
            assert_eq!(r.findings.len(), 3, "{ty} {g:?}: {:#?}", r.findings);
        }
    }
}

#[test]
fn boxes_of_an_open_mp4_do_not_cut_it() {
    // mdat de tamaño 0 (hasta el final): en modo byte, moov y mdat también son firmas.
    let mut m = b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2".to_vec();
    m.extend(b"\0\0\0\x40moov");
    m.resize(24 + 64, 1);
    m.extend(b"\0\0\0\0mdat");
    m.resize(9000, 2);
    let p = png::tests::png(300);
    let r = run(
        image(64 * 1024, &[(0, &m), (16384, &p)]),
        &[],
        &mode(Granularity::Byte),
    );
    assert_eq!(r.findings.len(), 2, "{:#?}", r.findings);
    assert_eq!(at(&r, 0).length, 16384);
    assert_eq!(at(&r, 0).size_source, SizeSource::NextSignature);
}

#[test]
fn an_embedded_box_size_near_the_maximum_does_not_overflow() {
    let mut m = b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2".to_vec();
    m.extend(b"\0\0\0\x01mdat");
    m.extend((u64::MAX - 24).to_be_bytes());
    let mut data = vec![0u8; 512 - 31];
    data.extend(&m);
    data.resize(4000, 0);
    let z = zip::tests::zip(&[("x", &data)], b"");
    let r = run(
        image(16 * 1024, &[(0, &z)]),
        &[],
        &ScanOptions {
            embedded: true,
            ..ScanOptions::default()
        },
    );
    assert_eq!(r.findings.len(), 1);
    assert_eq!(r.stats.inside_other, 1);
    // Y sin contenedor, se recorta al área.
    let r = run(image(16 * 1024, &[(512, &m)]), &[], &ScanOptions::default());
    assert_eq!(at(&r, 512).end(), 16 * 1024);
    assert!(!at(&r, 512).end_verified);
}

#[test]
fn validated_files_broken_in_the_first_block_are_reported() {
    let p = png::tests::png(20_000);
    let mut b = p.clone();
    b[9000] ^= 0xFF;
    let r = run(
        image(64 * 1024, &[(1024, &b)]),
        &[],
        &ScanOptions::default(),
    );
    let f = at(&r, 1024);
    assert!(f.probably_fragmented && !f.end_verified);
    assert_eq!(f.broken_at, Some(1024 + 33));
    // Hasta el final declarado del trozo IDAT que falla.
    assert_eq!(f.length, 33 + 12 + 20_000);
    assert_eq!(f.mark, EndMark::Estimated);
    // Otro fichero antes de ese final: llega hasta él.
    let q = png::tests::png(100);
    let r = run(
        image(64 * 1024, &[(1024, &p), (8192, &q)]),
        &[],
        &ScanOptions::default(),
    );
    assert_eq!(at(&r, 1024).end(), 8192);
    assert!(at(&r, 1024).probably_fragmented);
    assert_eq!(at(&r, 8192).data_state, DataState::Integro);
    // Truncado por el final del área dentro del primer IDAT.
    let r = run(p[..8192].to_vec(), &[], &ScanOptions::default());
    assert_eq!(at(&r, 0).length, 8192);
    assert!(at(&r, 0).probably_fragmented);
    // ZIP con la primera entrada almacenada dañada o cortada.
    let z = zip::tests::zip(&[("a.txt", &[7u8; 5000]), ("b.txt", &[8u8; 900])], b"");
    let mut b = z.clone();
    b[3000] ^= 1;
    let r = run(image(32 * 1024, &[(0, &b)]), &[], &ScanOptions::default());
    assert_eq!(at(&r, 0).length, 35 + 5000);
    assert!(at(&r, 0).probably_fragmented);
    let r = run(z[..4096].to_vec(), &[], &ScanOptions::default());
    assert_eq!(at(&r, 0).length, 4096);
    assert_ne!(at(&r, 0).data_state, DataState::Integro);
}

#[derive(Default)]
struct MaxPending(Cell<u64>);
impl ScanObserver for MaxPending {
    fn progress(&self, p: &ScanProgress) {
        self.0.set(self.0.get().max(p.pending));
    }
}

#[test]
fn rejected_hits_do_not_pile_up_behind_an_open_file() {
    let mut img = vec![0u8; 8 << 20];
    for s in img.chunks_mut(512) {
        s[..4].copy_from_slice(b"PK\x03\x04");
    }
    img[..24].copy_from_slice(b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2");
    img[24..32].copy_from_slice(b"\0\0\0\0mdat");
    let d = MemDevice::new(img, 512).unwrap();
    let obs = MaxPending::default();
    let r = scan(&d, &Library::builtin(), &ScanOptions::default(), &obs).unwrap();
    assert!(obs.0.get() <= 1, "{} pendientes", obs.0.get());
    assert_eq!(r.findings.len(), 1);
    assert_eq!(r.stats.rejected, (8 << 20) / 512 - 1);
}

/// Aciertos validados pero débiles (JPEG rotos) que se acumulan detrás de un fichero sin final.
#[test]
fn the_queue_cap_closes_the_waiting_file_without_verifying_it() {
    let mut img = vec![0u8; 4 << 20];
    let j = jpeg::tests::jpeg(40, false);
    for s in img.chunks_mut(512).skip(2) {
        s[..j.len() - 2].copy_from_slice(&j[..j.len() - 2]);
        s[j.len() - 2..j.len()].copy_from_slice(&[0xFF, 0x02]);
    }
    img[..24].copy_from_slice(b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2");
    img[24..32].copy_from_slice(b"\0\0\0\0mdat");
    let d = MemDevice::new(img, 512).unwrap();
    let obs = MaxPending::default();
    let opts = ScanOptions {
        max_pending: 100,
        ..ScanOptions::default()
    };
    let r = scan(&d, &Library::builtin(), &opts, &obs).unwrap();
    assert!(obs.0.get() <= 100, "{} pendientes", obs.0.get());
    assert_eq!(r.stats.forced, 1);
    let f = at(&r, 0);
    assert_eq!(f.length, 1 << 20);
    assert!(f.interrupted && !f.end_verified);
    // Los JPEG rotos que esperaban detrás no se pierden.
    assert_eq!(r.findings.len(), (4 << 20) / 512 - 1);
}

/// Cada sector inicia un recorrido que salta a la cabecera del siguiente por una cadena distinta
/// de la del primero: el presupuesto de pasos evita un trabajo cuadrático.
#[test]
fn overlapping_box_chains_do_bounded_work() {
    let n = 20_000usize;
    let mut img = vec![0u8; n * 512];
    for (i, s) in img.chunks_mut(512).enumerate() {
        // ftyp de 16 a 256 bytes según el sector y, tras él, una caja que llega al mismo punto del
        // siguiente; en los demás puntos posibles, cajas que continúan las otras cadenas.
        let k = 16 + 8 * (i % 30);
        s[..4].copy_from_slice(&(k as u32).to_be_bytes());
        s[4..12].copy_from_slice(b"ftypisom");
        for p in (16..256).step_by(8) {
            s[p..p + 4].copy_from_slice(&512u32.to_be_bytes());
            s[p + 4..p + 8].copy_from_slice(b"free");
        }
    }
    let d = MemDevice::new(img, 512).unwrap();
    let t = std::time::Instant::now();
    let r = scan(
        &d,
        &Library::builtin(),
        &ScanOptions::default(),
        &NoObserver,
    )
    .unwrap();
    assert_eq!(at(&r, 0).type_id, "mp4");
    // Sin límite serían 200 millones de cajas (minutos); el margen es amplio a propósito.
    assert!(t.elapsed().as_secs() < 90, "{:?}", t.elapsed());
}

/// Un `%PDF-` por sector sin ningún final: cada byte se recorre un número acotado de veces.
#[test]
fn many_pdf_headers_without_an_end_do_bounded_work() {
    let mut img = vec![b'x'; 8 << 20];
    for s in img.chunks_mut(512) {
        s[1..9].copy_from_slice(b"%PDF-1.4");
    }
    let r = run(img, &[], &ScanOptions::default());
    assert_eq!(r.findings.len(), (8 << 20) / 512);
    assert!(r
        .findings
        .iter()
        .all(|f| f.length == 512 && !f.end_verified));
}

#[test]
fn a_footer_just_before_an_unreadable_sector_is_found() {
    // Un PDF sin startxref coherente: el pie está en el mismo trozo de lectura que el sector malo.
    let mut p = b"%PDF-1.4\n".to_vec();
    p.resize(700, b'z');
    p.extend(b"\n%%EOF\n");
    let n = p.len() as u64;
    let r = run(image(64 * 1024, &[(0, &p)]), &[4], &ScanOptions::default());
    let f = at(&r, 0);
    assert_eq!((f.length, f.size_source), (n, SizeSource::Footer));
    assert_eq!((f.mark, f.unreadable_at), (EndMark::Estimated, Some(2048)));
}
