//! Pruebas del lector EWF con conjuntos sintéticos construidos aquí según la documentación pública
//! del formato (independientes del corpus de ewfacquire, que se prueba en `tests/ewf_corpus.rs`).

use super::parse::*;
use super::{AnomalyKind, EwfImage, HashOutcome, Severity};
use crate::tolerant::check::tolerant_read_matches;
use mr_io::{BlockDevice, IoError};
use std::path::PathBuf;

const SPC: u32 = 8; // sectores por trozo (4 KiB)
const BPS: u32 = 512;
const CHUNK: usize = (SPC * BPS) as usize;

/// Contenido determinista: zonas incompresibles, compresibles y a cero.
fn media(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|i| match (i / CHUNK) % 3 {
            0 => {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            }
            1 => (i % 7) as u8,
            _ => 0,
        })
        .collect()
}

fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn with_sum(mut b: Vec<u8>) -> Vec<u8> {
    let s = adler32(&b);
    put_u32(&mut b, s);
    b
}

/// Generador de conjuntos EWF-E01 al estilo de EnCase 6: header2, header, volume, sectors,
/// table, table2, data, error2, digest, hash y done (o next).
#[derive(Clone)]
struct Builder {
    media: Vec<u8>,
    chunks_per_segment: usize,
    /// Trozos que se guardan sin comprimir.
    raw: fn(usize) -> bool,
    mirror: bool,
    md5: bool,
    sha1: bool,
    error2: Vec<(u32, u32)>,
}

#[derive(Debug, Clone, Default)]
struct Layout {
    /// (segmento, desplazamiento de table, de table2).
    tables: Vec<(usize, u64, Option<u64>)>,
    /// (segmento, inicio, fin) de cada trozo.
    chunks: Vec<(usize, u64, u64)>,
    volume: u64,
}

impl Builder {
    fn new(len: usize) -> Self {
        Self {
            media: media(len, 7),
            chunks_per_segment: usize::MAX,
            raw: |k| k % 5 == 3,
            mirror: true,
            md5: true,
            sha1: true,
            error2: Vec::new(),
        }
    }

    fn chunk_count(&self) -> usize {
        self.media.len().div_ceil(CHUNK)
    }

    fn volume_data(&self) -> Vec<u8> {
        let mut v = vec![0u8; 1048];
        v[0] = 1;
        v[4..8].copy_from_slice(&(self.chunk_count() as u32).to_le_bytes());
        v[8..12].copy_from_slice(&SPC.to_le_bytes());
        v[12..16].copy_from_slice(&BPS.to_le_bytes());
        v[16..24].copy_from_slice(&(self.media.len() as u64 / u64::from(BPS)).to_le_bytes());
        v[36] = 3;
        v[52] = 1;
        v[64..80].copy_from_slice(&[0x11; 16]);
        with_sum(v)
    }

    fn section(f: &mut Vec<u8>, kind: &str, data: &[u8], last: bool) {
        let off = f.len() as u64;
        let (next, size) = if last {
            (off, 0)
        } else {
            (off + 76 + data.len() as u64, 76 + data.len() as u64)
        };
        let mut d = vec![0u8; 72];
        d[..kind.len()].copy_from_slice(kind.as_bytes());
        d[16..24].copy_from_slice(&next.to_le_bytes());
        d[24..32].copy_from_slice(&size.to_le_bytes());
        f.extend_from_slice(&with_sum(d));
        f.extend_from_slice(data);
    }

    fn header_text(utf16: bool) -> Vec<u8> {
        let text = "1\nmain\nc\tn\ta\te\tt\tav\tov\tm\tu\tp\nCaso 9\tPrueba 1\tDescripción\tExaminadora\tNotas\t1.0\tWindows\t1700000000\t1700000000\t0\n\n";
        let raw: Vec<u8> = if utf16 {
            let mut b = vec![0xFF, 0xFE];
            for u in text.encode_utf16() {
                b.extend_from_slice(&u.to_le_bytes());
            }
            b
        } else {
            text.chars().map(|c| c as u32 as u8).collect()
        };
        miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6)
    }

    fn build(&self) -> (Vec<Vec<u8>>, Layout) {
        let n = self.chunk_count();
        let per = self.chunks_per_segment.min(n).max(1);
        let segs = n.div_ceil(per);
        let mut out = Vec::new();
        let mut lay = Layout::default();
        for s in 0..segs {
            let mut f = Vec::new();
            f.extend_from_slice(&SIGNATURE_EVF);
            f.push(1);
            f.extend_from_slice(&(s as u16 + 1).to_le_bytes());
            f.extend_from_slice(&[0, 0]);
            if s == 0 {
                Self::section(&mut f, "header2", &Self::header_text(true), false);
                Self::section(&mut f, "header", &Self::header_text(false), false);
                lay.volume = f.len() as u64;
                Self::section(&mut f, "volume", &self.volume_data(), false);
            } else {
                Self::section(&mut f, "data", &self.volume_data(), false);
            }
            let sectors_at = f.len() as u64;
            let mut body = Vec::new();
            let mut entries = Vec::new();
            for k in s * per..((s + 1) * per).min(n) {
                let data = &self.media[k * CHUNK..((k + 1) * CHUNK).min(self.media.len())];
                let rel = (76 + body.len()) as u32;
                let start = sectors_at + 76 + body.len() as u64;
                if (self.raw)(k) {
                    body.extend_from_slice(data);
                    put_u32(&mut body, adler32(data));
                    entries.push(rel);
                } else {
                    body.extend_from_slice(&miniz_oxide::deflate::compress_to_vec_zlib(data, 6));
                    entries.push(rel | ENTRY_COMPRESSED);
                }
                lay.chunks
                    .push((s, start, sectors_at + 76 + body.len() as u64));
            }
            Self::section(&mut f, "sectors", &body, false);
            let mut t = Vec::new();
            put_u32(&mut t, entries.len() as u32);
            t.extend_from_slice(&[0; 4]);
            t.extend_from_slice(&sectors_at.to_le_bytes());
            t.extend_from_slice(&[0; 4]);
            let mut t = with_sum(t);
            let mut e = Vec::new();
            for x in &entries {
                put_u32(&mut e, *x);
            }
            t.extend_from_slice(&with_sum(e));
            let table_at = f.len() as u64;
            Self::section(&mut f, "table", &t, false);
            let mirror_at = self.mirror.then(|| {
                let at = f.len() as u64;
                Self::section(&mut f, "table2", &t, false);
                at
            });
            lay.tables.push((s, table_at, mirror_at));
            if s + 1 < segs {
                Self::section(&mut f, "next", &[], true);
            } else {
                if segs == 1 {
                    Self::section(&mut f, "data", &self.volume_data(), false);
                }
                if !self.error2.is_empty() {
                    let mut h = vec![0u8; 516];
                    h[..4].copy_from_slice(&(self.error2.len() as u32).to_le_bytes());
                    let mut d = with_sum(h);
                    let mut e = Vec::new();
                    for &(a, c) in &self.error2 {
                        put_u32(&mut e, a);
                        put_u32(&mut e, c);
                    }
                    d.extend_from_slice(&with_sum(e));
                    Self::section(&mut f, "error2", &d, false);
                }
                if self.sha1 {
                    let mut d = vec![0u8; 76];
                    d[..16].copy_from_slice(&digests::md5(&self.media));
                    d[16..36].copy_from_slice(&digests::sha1(&self.media));
                    Self::section(&mut f, "digest", &with_sum(d), false);
                }
                if self.md5 {
                    let mut d = vec![0u8; 32];
                    d[..16].copy_from_slice(&digests::md5(&self.media));
                    Self::section(&mut f, "hash", &with_sum(d), false);
                }
                Self::section(&mut f, "done", &[], true);
            }
            out.push(f);
        }
        (out, lay)
    }
}

/// MD5 y SHA-1 de las pruebas a través de `mr_common`.
mod digests {
    use mr_common::{HashAlgorithm, MultiHasher};

    fn digest(alg: HashAlgorithm, d: &[u8]) -> Vec<u8> {
        let mut h = MultiHasher::new(&[alg]);
        h.update(d);
        hex::decode(&h.finish()[0].1).unwrap()
    }

    pub(super) fn md5(d: &[u8]) -> Vec<u8> {
        digest(HashAlgorithm::Md5, d)
    }

    pub(super) fn sha1(d: &[u8]) -> Vec<u8> {
        digest(HashAlgorithm::Sha1, d)
    }
}

/// Escribe los segmentos en un directorio temporal como `img.E01`, `img.E02`…
fn write(segs: &[Vec<u8>]) -> (tempfile::TempDir, Vec<PathBuf>) {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = segs
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let ext = super::naming::segment_extension(i as u32 + 1, false).unwrap();
            let p = dir.path().join(format!("img.{ext}"));
            std::fs::write(&p, s).unwrap();
            p
        })
        .collect();
    (dir, paths)
}

fn open_set(segs: &[Vec<u8>], tolerant: bool) -> mr_io::Result<EwfImage> {
    let (_d, paths) = write(segs);
    EwfImage::open_set(&paths, tolerant)
}

fn read_all(img: &EwfImage) -> mr_io::Result<Vec<u8>> {
    let mut b = vec![0u8; img.size() as usize];
    img.read_at(0, &mut b)?;
    Ok(b)
}

fn flip(f: &mut [u8], at: u64) {
    f[at as usize] ^= 0x5A;
}

/// Sectores (de 512 B) de los trozos indicados, como tramos.
fn chunk_sectors(chunks: &[usize]) -> Vec<(u64, u64)> {
    chunks
        .iter()
        .map(|&k| ((k * CHUNK / 512) as u64, u64::from(SPC)))
        .collect()
}

fn has(img: &EwfImage, kind: AnomalyKind) -> bool {
    img.info().anomalies.iter().any(|a| a.kind == kind)
}

#[test]
fn adler32_matches_rfc1950() {
    assert_eq!(adler32(b""), 1);
    assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    let big = vec![0xFFu8; 100_000];
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &big {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    assert_eq!(adler32(&big), (b << 16) | a);
}

#[test]
fn single_segment_reads_back_with_metadata_and_hashes() {
    let b = Builder::new(37 * CHUNK + 1536);
    let (segs, _) = b.build();
    let img = open_set(&segs, false).unwrap();
    assert_eq!(img.size(), b.media.len() as u64);
    assert_eq!(img.sector_size(), 512);
    assert_eq!(read_all(&img).unwrap(), b.media);
    let i = img.info();
    assert_eq!(i.chunk_count, 38);
    assert_eq!(i.compressed_chunks, 38 - 7);
    assert_eq!(i.metadata_value("c"), Some("Caso 9"));
    assert_eq!(i.metadata_value("a"), Some("Descripción"));
    assert_eq!(i.metadata_value("e"), Some("Examinadora"));
    assert!(i.metadata_value("p").is_none());
    assert!(i.anomalies.is_empty(), "{:?}", i.anomalies);
    let d = img.describe();
    assert!(
        d.contains("caso «Caso 9»") && d.contains("MD5 almacenado"),
        "{d}"
    );
    let check = img.verify_stored_hashes(&mut |_, _| true).unwrap();
    assert!(check.verified(), "{check:?}");
    assert!(matches!(check.sha1, HashOutcome::Match { .. }));
    assert_eq!(check.bytes, b.media.len() as u64);
    assert!(matches!(
        img.verify_stored_hashes(&mut |_, _| false),
        Err(IoError::Cancelled)
    ));
    for (at, len) in [
        (0u64, 1usize),
        (4095, 2),
        (CHUNK as u64 * 37 - 3, 1536 + 3),
        (777, 20_000),
    ] {
        let mut buf = vec![0u8; len];
        img.read_at(at, &mut buf).unwrap();
        assert_eq!(buf, b.media[at as usize..at as usize + len]);
    }
    let mut buf = [0u8; 2];
    assert!(matches!(
        img.read_at(img.size() - 1, &mut buf),
        Err(IoError::OutOfBounds { .. })
    ));
}

#[test]
fn multi_segment_set_checks_order_and_completeness() {
    let mut b = Builder::new(40 * CHUNK);
    b.chunks_per_segment = 7;
    let (segs, _) = b.build();
    assert_eq!(segs.len(), 6);
    let img = open_set(&segs, false).unwrap();
    assert_eq!(read_all(&img).unwrap(), b.media);
    assert_eq!(img.info().segments, 6);

    // Un segmento suelto: ExternalReference con el siguiente.
    let (_d, paths) = write(&segs);
    let f = std::fs::File::open(&paths[0]).unwrap();
    match EwfImage::open(f, &paths[0], true) {
        Err(IoError::ExternalReference { reference, .. }) => assert_eq!(reference, "img.E02"),
        r => panic!("{:?}", r.map(|i| i.describe())),
    }
    let f = std::fs::File::open(&paths[1]).unwrap();
    assert!(matches!(
        EwfImage::open(f, &paths[1], false),
        Err(IoError::ExternalReference { .. })
    ));
    // Orden cambiado: ExternalMismatch en ambos modos.
    let mut swapped = segs.clone();
    swapped.swap(2, 3);
    for t in [false, true] {
        assert!(matches!(
            open_set(&swapped, t),
            Err(IoError::ExternalMismatch { .. })
        ));
    }
    // Ficheros de más tras el segmento final.
    let mut extra = segs.clone();
    extra.push(segs[1].clone());
    assert!(matches!(
        open_set(&extra, true),
        Err(IoError::ExternalMismatch { .. })
    ));
    // Segmento de otro conjunto (identificador distinto en su sección data, suma recalculada).
    let mut other = segs.clone();
    let v = 13 + 76;
    other[2][v + 64] ^= 1;
    let sum = adler32(&other[2][v..v + 1048]);
    other[2][v + 1048..v + 1052].copy_from_slice(&sum.to_le_bytes());
    assert!(matches!(
        open_set(&other, false),
        Err(IoError::ExternalMismatch { .. })
    ));

    // Faltan los dos últimos: estricto, ExternalReference; tolerante, ilegibles.
    let partial = &segs[..4];
    match open_set(partial, false) {
        Err(IoError::ExternalReference { reference, .. }) => assert_eq!(reference, "img.E05"),
        r => panic!("{:?}", r.map(|i| i.describe())),
    }
    let img = open_set(partial, true).unwrap();
    assert_eq!(img.discarded_blocks(), 40 - 28);
    assert!(has(&img, AnomalyKind::MissingSegments));
    let lost: Vec<usize> = (28..40).collect();
    tolerant_read_matches(&img, &b.media, &chunk_sectors(&lost), "segmentos ausentes");

    // Segmento intermedio truncado: estricto Corrupt; tolerante, ilegible desde ese segmento.
    let mut trunc = segs.clone();
    let half = trunc[2].len() / 2;
    trunc[2].truncate(half);
    assert!(matches!(
        open_set(&trunc, false),
        Err(IoError::Corrupt { .. })
    ));
    let img = open_set(&trunc, true).unwrap();
    assert!(has(&img, AnomalyKind::SectionChainBroken));
    assert!(has(&img, AnomalyKind::SegmentsIgnored));
    let lost: Vec<usize> = (14..40).collect();
    tolerant_read_matches(&img, &b.media, &chunk_sectors(&lost), "segmento truncado");
}

#[test]
fn damaged_chunks_are_unreadable_in_both_modes() {
    let b = Builder::new(20 * CHUNK);
    let (mut segs, lay) = b.build();
    // Trozo comprimido (2) y sin comprimir (3) alterados en su interior.
    for k in [2usize, 3] {
        let (_, s, e) = lay.chunks[k];
        flip(&mut segs[0], (s + e) / 2);
    }
    for t in [false, true] {
        let img = open_set(&segs, t).unwrap();
        tolerant_read_matches(&img, &b.media, &chunk_sectors(&[2, 3]), "trozos dañados");
        let c = img.verify_stored_hashes(&mut |_, _| true).unwrap();
        assert!(matches!(c.md5, HashOutcome::Unverifiable { .. }), "{c:?}");
        assert_eq!(c.first_unreadable_chunks, vec![2, 3]);
        assert!(!c.verified());
    }
}

#[test]
fn table_mirror_replaces_a_damaged_table_and_disagreement_is_ambiguous() {
    let b = Builder::new(12 * CHUNK);
    let (segs, lay) = b.build();
    let (_, t, m) = lay.tables[0];
    let entries = (t + 76 + 24) as usize;

    // Tabla dañada, table2 intacta: se usa la copia en ambos modos.
    let mut s1 = segs.clone();
    flip(&mut s1[0], entries as u64 + 5);
    for tol in [false, true] {
        let img = open_set(&s1, tol).unwrap();
        assert_eq!(read_all(&img).unwrap(), b.media);
        assert!(img
            .info()
            .anomalies
            .iter()
            .any(|a| a.kind == AnomalyKind::TableFromMirror
                && a.kind.severity() == Severity::Compensated));
    }
    // Cabecera de tabla dañada: igual.
    let mut s1h = segs.clone();
    flip(&mut s1h[0], t + 76 + 2);
    assert_eq!(read_all(&open_set(&s1h, false).unwrap()).unwrap(), b.media);

    // Ambas dañadas: estricto Corrupt; tolerante, todos sus trozos ilegibles.
    let mut s2 = s1.clone();
    flip(&mut s2[0], m.unwrap() + 76 + 24 + 9);
    assert!(matches!(open_set(&s2, false), Err(IoError::Corrupt { .. })));
    let img = open_set(&s2, true).unwrap();
    assert_eq!(img.discarded_blocks(), 12);
    let all: Vec<usize> = (0..12).collect();
    tolerant_read_matches(&img, &b.media, &chunk_sectors(&all), "tablas perdidas");

    // Ambas válidas pero distintas (entradas 4 y 5 intercambiadas en la tabla, suma
    // recalculada): estricto Corrupt; tolerante, los trozos afectados ilegibles.
    let mut s3 = segs.clone();
    let mut e = s3[0][entries..entries + 48].to_vec();
    let (four, five) = (e[16..20].to_vec(), e[20..24].to_vec());
    e[16..20].copy_from_slice(&five);
    e[20..24].copy_from_slice(&four);
    let sum = adler32(&e);
    s3[0][entries..entries + 48].copy_from_slice(&e);
    s3[0][entries + 48..entries + 52].copy_from_slice(&sum.to_le_bytes());
    assert!(matches!(open_set(&s3, false), Err(IoError::Corrupt { .. })));
    let img = open_set(&s3, true).unwrap();
    tolerant_read_matches(
        &img,
        &b.media,
        &chunk_sectors(&[3, 4, 5]),
        "copias distintas",
    );

    // Sin table2: se lee, con la anomalía informativa.
    let mut nb = b.clone();
    nb.mirror = false;
    let img = open_set(&nb.build().0, false).unwrap();
    assert_eq!(read_all(&img).unwrap(), b.media);
    assert!(has(&img, AnomalyKind::MirrorMissing));
}

#[test]
fn invalid_entries_are_rejected_or_discarded() {
    let mut b = Builder::new(10 * CHUNK);
    b.mirror = false;
    let (segs, lay) = b.build();
    let entries = (lay.tables[0].1 + 76 + 24) as usize;
    let rewrite = |f: &mut Vec<u8>, j: usize, v: u32| {
        f[entries + j * 4..entries + j * 4 + 4].copy_from_slice(&v.to_le_bytes());
        let sum = adler32(&f[entries..entries + 40]);
        f[entries + 40..entries + 44].copy_from_slice(&sum.to_le_bytes());
    };
    // Fuera de la sección sectors (el trozo anterior pierde su final): 3 y 4.
    let mut s = segs.clone();
    rewrite(&mut s[0], 4, 0x7FFF_0000);
    assert!(matches!(open_set(&s, false), Err(IoError::Corrupt { .. })));
    let img = open_set(&s, true).unwrap();
    tolerant_read_matches(&img, &b.media, &chunk_sectors(&[3, 4]), "fuera de zona");
    // Orden no creciente: la entrada 6 apunta al inicio del trozo 1.
    let mut s = segs.clone();
    let one = u32::from_le_bytes(s[0][entries + 4..entries + 8].try_into().unwrap());
    rewrite(&mut s[0], 6, one);
    assert!(matches!(open_set(&s, false), Err(IoError::Corrupt { .. })));
    let img = open_set(&s, true).unwrap();
    assert!(img.discarded_blocks() >= 2);
    // Lo que se lee sin error es siempre el contenido verdadero.
    for k in 0..10 {
        let mut c = vec![0u8; CHUNK];
        if img.read_at((k * CHUNK) as u64, &mut c).is_ok() {
            assert_eq!(c, b.media[k * CHUNK..(k + 1) * CHUNK], "trozo {k}");
        }
    }
}

#[test]
fn acquisition_errors_are_unreadable_but_hashes_cover_the_stored_fill() {
    let mut b = Builder::new(16 * CHUNK);
    // El adquirente rellenó con ceros los sectores 20..24 y 100.
    for s in (20..24).chain(100..101) {
        b.media[s * 512..(s + 1) * 512].fill(0);
    }
    b.error2 = vec![(20, 4), (100, 1), (5000, 3)];
    let (segs, _) = b.build();
    let img = open_set(&segs, false).unwrap();
    assert_eq!(img.info().acquisition_errors, vec![(20, 4), (100, 1)]);
    assert!(img
        .describe()
        .contains("5 sectores con error de adquisición"));
    tolerant_read_matches(&img, &b.media, &[(20, 4), (100, 1)], "error2");
    assert!(img
        .verify_stored_hashes(&mut |_, _| true)
        .unwrap()
        .verified());

    // error2 ilegible: estricto Corrupt; tolerante, anomalía.
    let mut s = segs.clone();
    let at = s[0].windows(6).position(|w| w == b"error2").unwrap() + 76 + 3;
    s[0][at] ^= 1;
    assert!(matches!(open_set(&s, false), Err(IoError::Corrupt { .. })));
    let img = open_set(&s, true).unwrap();
    assert!(has(&img, AnomalyKind::AcquisitionErrorsUnknown));
}

#[test]
fn stored_hash_mismatch_and_damaged_hash_sections() {
    let b = Builder::new(6 * CHUNK);
    let (segs, _) = b.build();
    // MD5 de hash y digest alterados con sus sumas recalculadas: no coinciden.
    let mut s = segs.clone();
    for (name, len) in [(&b"digest"[..], 76usize), (&b"hash"[..], 32)] {
        let at = s[0].windows(name.len()).rposition(|w| w == name).unwrap() + 76;
        s[0][at] ^= 0xFF;
        let sum = adler32(&s[0][at..at + len]);
        s[0][at + len..at + len + 4].copy_from_slice(&sum.to_le_bytes());
    }
    let c = open_set(&s, false)
        .unwrap()
        .verify_stored_hashes(&mut |_, _| true)
        .unwrap();
    assert!(matches!(c.md5, HashOutcome::Mismatch { .. }), "{c:?}");
    assert!(matches!(c.sha1, HashOutcome::Match { .. }));
    assert!(!c.verified());
    // Sección hash con suma incorrecta: no se informa su MD5 (queda el de digest).
    let mut s = segs.clone();
    let at = s[0].windows(4).rposition(|w| w == b"hash").unwrap() + 76;
    s[0][at] ^= 1;
    let img = open_set(&s, false).unwrap();
    assert!(has(&img, AnomalyKind::HashSectionDamaged));
    assert!(img
        .verify_stored_hashes(&mut |_, _| true)
        .unwrap()
        .verified());
    // Sin hashes: nada que verificar.
    let mut nb = b.clone();
    nb.md5 = false;
    nb.sha1 = false;
    let c = open_set(&nb.build().0, false)
        .unwrap()
        .verify_stored_hashes(&mut |_, _| true)
        .unwrap();
    assert_eq!((c.md5.code(), c.sha1.code()), ("not_stored", "not_stored"));
    assert!(!c.verified());
}

/// Alteración de un conjunto de segmentos.
type Edit = Box<dyn Fn(&mut Vec<Vec<u8>>)>;

#[test]
fn critical_structures_fail_in_both_modes() {
    let b = Builder::new(6 * CHUNK);
    let (segs, lay) = b.build();
    let vol = lay.volume;
    let edits: Vec<(&str, Edit)> = vec![
        ("volumen", Box::new(move |s| flip(&mut s[0], vol + 76 + 8))),
        ("firma", Box::new(|s| s[0][0] = b'X')),
        ("campos de cabecera", Box::new(|s| s[0][8] = 2)),
    ];
    for (what, edit) in &edits {
        let mut s = segs.clone();
        edit(&mut s);
        for t in [false, true] {
            assert!(
                matches!(open_set(&s, t), Err(IoError::Corrupt { .. })),
                "{what}"
            );
        }
    }
    // Volumen incoherente con su número de trozos (suma recalculada).
    let mut s = segs.clone();
    let v = (vol + 76) as usize;
    s[0][v + 4] += 1;
    let sum = adler32(&s[0][v..v + 1048]);
    s[0][v + 1048..v + 1052].copy_from_slice(&sum.to_le_bytes());
    assert!(matches!(open_set(&s, true), Err(IoError::Corrupt { .. })));
    // Tamaño declarado distinto de la distancia a la siguiente sección (imagen doble).
    let mut s = segs.clone();
    let d = vol as usize;
    s[0][d + 24] ^= 4;
    let sum = adler32(&s[0][d..d + 72]);
    s[0][d + 72..d + 76].copy_from_slice(&sum.to_le_bytes());
    assert!(matches!(open_set(&s, false), Err(IoError::Corrupt { .. })));
    // Variantes no soportadas.
    for sig in [SIGNATURE_LVF, SIGNATURE_EVF2] {
        let mut s = segs.clone();
        s[0][..8].copy_from_slice(&sig);
        assert!(matches!(
            open_set(&s, false),
            Err(IoError::UnsupportedFeature { .. })
        ));
    }
}

#[test]
fn shrunk_after_open_gives_errors_never_other_data() {
    let mut b = Builder::new(30 * CHUNK);
    b.chunks_per_segment = 10;
    let (segs, _) = b.build();
    let (_d, paths) = write(&segs);
    let img = EwfImage::open_set(&paths, false).unwrap();
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&paths[1])
        .unwrap();
    f.set_len(4000).unwrap();
    drop(f);
    for k in 0..30 {
        let mut c = vec![0u8; CHUNK];
        match img.read_at((k * CHUNK) as u64, &mut c) {
            Ok(()) => assert_eq!(c, b.media[k * CHUNK..(k + 1) * CHUNK], "trozo {k}"),
            Err(e) => {
                assert!((10..20).contains(&k), "trozo {k}: {e}");
                assert!(matches!(e, IoError::Read { .. }));
            }
        }
    }
}

#[test]
fn caches_stay_bounded_with_many_chunks() {
    let b = Builder::new(3000 * CHUNK);
    let (segs, _) = b.build();
    let img = open_set(&segs, false).unwrap();
    assert_eq!(read_all(&img).unwrap(), b.media);
    assert!(img.chunk_cache_len() <= 4 * 1024 * 1024 / CHUNK);
}

/// Generador pseudoaleatorio determinista (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

#[test]
fn section_parsers_never_panic_on_random_input() {
    let mut r = Rng(97);
    for _ in 0..20_000 {
        let len = (r.next() % 1200) as usize;
        let mut b: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
        if r.next().is_multiple_of(2) {
            // A veces con la suma correcta, para llegar más allá de la comprobación.
            if let Some(at) = [20usize, 32, 72, 76, 90, 516, 1048]
                .into_iter()
                .filter(|&a| a + 4 <= len)
                .nth((r.next() % 3) as usize)
            {
                let s = adler32(&b[..at]);
                b[at..at + 4].copy_from_slice(&s.to_le_bytes());
            }
        }
        let _ = parse_file_header(&b);
        let _ = parse_descriptor(&b);
        let _ = parse_volume(&b);
        let _ = parse_table_header(&b);
        let _ = parse_hash(&b);
        let _ = parse_digest(&b);
        let _ = parse_error2_header(&b);
        let _ = parse_error2_entries(&b, (r.next() % 300) as u32);
        let _ = parse_header_section(&b, r.next().is_multiple_of(2));
        let _ = parse_header_text(&String::from_utf8_lossy(&b));
    }
}

#[test]
fn random_damage_never_gives_wrong_data() {
    let mut b = Builder::new(24 * CHUNK + 512);
    b.chunks_per_segment = 9;
    b.error2 = vec![(3, 2)];
    let (segs, _) = b.build();
    let mut r = Rng(41);
    for round in 0..300 {
        let mut s = segs.clone();
        for _ in 0..1 + r.next() % 4 {
            let seg = (r.next() % s.len() as u64) as usize;
            let len = s[seg].len() as u64;
            // La mitad de las veces, en las estructuras del final de cada segmento.
            let at = if r.next().is_multiple_of(2) {
                len - 1 - r.next() % len.min(4000)
            } else {
                r.next() % len
            };
            flip(&mut s[seg], at);
        }
        for tol in [false, true] {
            let Ok(img) = open_set(&s, tol) else {
                continue;
            };
            // Los sectores que rellenó el adquirente: ilegibles, o aviso de que no se conocen.
            let mut one = [0u8; 512];
            assert!(
                img.info().acquisition_errors_unknown || img.read_at(3 * 512, &mut one).is_err(),
                "ronda {round}, {tol}: {:?}",
                img.info().anomalies
            );
            for k in 0..25usize {
                let at = k * CHUNK;
                let n = CHUNK.min(b.media.len() - at);
                let mut c = vec![0u8; n];
                if img.read_at(at as u64, &mut c).is_ok() {
                    assert_eq!(c, b.media[at..at + n], "ronda {round}, trozo {k}, {tol}");
                }
            }
            let _ = img.verify_stored_hashes(&mut |_, _| true);
            let _ = img.describe();
        }
    }
}

#[test]
fn unified_open_paths_detect_and_protect_the_set() {
    use crate::{open_image, open_split, OpenOptions};
    use mr_io::ImageFormat;
    let mut b = Builder::new(20 * CHUNK);
    b.chunks_per_segment = 8;
    let (segs, _) = b.build();
    let (_d, paths) = write(&segs);
    let o = open_split(&paths[0], OpenOptions::default()).unwrap();
    assert_eq!((o.format, o.detected), (ImageFormat::Ewf, ImageFormat::Ewf));
    assert_eq!(o.segments.len(), 3);
    assert!(
        o.description.starts_with("EWF-E01, 3 segmentos"),
        "{}",
        o.description
    );
    let mut all = vec![0u8; o.device.size() as usize];
    o.device.read_at(0, &mut all).unwrap();
    assert_eq!(all, b.media);
    // Vista con sectores de 4096 B: mismos bytes.
    let o4 = open_split(
        &paths[0],
        OpenOptions {
            sector_size: 4096,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert_eq!(o4.device.sector_size(), 4096);
    assert_eq!(o4.native_sector_size, 512);
    // Un segmento suelto pide el siguiente; forzado como RAW, es el fichero tal cual.
    assert!(matches!(
        open_image(&paths[0], OpenOptions::default()),
        Err(IoError::ExternalReference { .. })
    ));
    let raw = open_image(
        &paths[0],
        OpenOptions {
            force_raw: true,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert_eq!(raw.detected, ImageFormat::Ewf);
    assert_eq!(raw.device.size(), segs[0].len() as u64);
    assert_eq!(super::probe_variant(&paths[0]).unwrap(), Some(Variant::E01));
    let img = super::open_ewf(&paths[0], OpenOptions::default(), true).unwrap();
    assert_eq!(img.segment_paths().len(), 3);
    assert!(super::open_ewf(
        &paths[0],
        OpenOptions {
            force_raw: true,
            ..OpenOptions::default()
        },
        true
    )
    .is_err());
    // Un único segmento se abre directamente.
    let (one, _) = Builder::new(5 * CHUNK).build();
    let (_d1, p1) = write(&one);
    let o = open_image(&p1[0], OpenOptions::default()).unwrap();
    assert_eq!(o.format, ImageFormat::Ewf);
    assert_eq!(o.device.size(), 5 * CHUNK as u64);
}

/// Conjunto de 4 segmentos cuyo adquirente rellenó con ceros los sectores 20 a 23 (en el primero);
/// error2 va en el último.
fn set_with_error2_at_the_end() -> (Builder, Vec<Vec<u8>>) {
    let mut b = Builder::new(20 * CHUNK);
    b.chunks_per_segment = 5;
    b.media[20 * 512..24 * 512].fill(0);
    b.error2 = vec![(20, 4)];
    let segs = b.build().0;
    assert_eq!(segs.len(), 4);
    (b, segs)
}

#[test]
fn unreached_error2_is_reported_as_unknown_acquisition_errors() {
    let (_, segs) = set_with_error2_at_the_end();
    let unknown = |img: &EwfImage, what: &str| {
        let n = img
            .info()
            .anomalies
            .iter()
            .filter(|a| a.kind == AnomalyKind::AcquisitionErrorsUnknown)
            .count();
        assert_eq!(n, 1, "{what}: {:?}", img.info().anomalies);
        assert!(
            img.describe().contains(super::ACQUISITION_ERRORS_UNKNOWN),
            "{what}: {}",
            img.describe()
        );
        assert!(img.info().acquisition_errors_unknown, "{what}");
    };
    // Falta el último segmento.
    unknown(&open_set(&segs[..3], true).unwrap(), "falta el último");
    // El último está cortado antes de error2 (y no hay otro donde buscarla).
    let mut s = segs.clone();
    let at = s[3].windows(6).position(|w| w == b"error2").unwrap();
    s[3].truncate(at + 10);
    unknown(&open_set(&s, true).unwrap(), "último truncado");
    // Cadena rota en el segundo y el último ausente.
    let mut s = segs[..3].to_vec();
    s[1].truncate(300);
    unknown(&open_set(&s, true).unwrap(), "cadena rota y sin último");
    // error2 dañada en un segmento que no se usa.
    let mut s = segs.clone();
    s[1].truncate(300);
    flip(&mut s[3], at as u64 + 76 + 3);
    unknown(&open_set(&s, true).unwrap(), "error2 dañada sin usar");
    // Conjunto completo: se conocen.
    let img = open_set(&segs, true).unwrap();
    assert!(!img.info().acquisition_errors_unknown);
}

#[test]
fn error2_is_taken_from_segments_after_a_broken_chain() {
    let (b, segs) = set_with_error2_at_the_end();
    let mut s = segs.clone();
    s[1].truncate(300);
    let img = open_set(&s, true).unwrap();
    assert!(has(&img, AnomalyKind::SegmentsIgnored));
    assert_eq!(img.info().acquisition_errors, vec![(20, 4)]);
    assert!(!has(&img, AnomalyKind::AcquisitionErrorsUnknown));
    let mut bad = chunk_sectors(&(5..20).collect::<Vec<_>>());
    bad.push((20, 4));
    tolerant_read_matches(&img, &b.media, &bad, "error2 tras cadena rota");
    // El último segmento es de otro conjunto: su error2 no se usa.
    let mut other = s.clone();
    let v = 13 + 76;
    other[3][v + 64] ^= 1;
    let sum = adler32(&other[3][v..v + 1048]);
    other[3][v + 1048..v + 1052].copy_from_slice(&sum.to_le_bytes());
    let img = open_set(&other, true).unwrap();
    assert!(img.info().acquisition_errors.is_empty());
    assert!(has(&img, AnomalyKind::AcquisitionErrorsUnknown));
}

#[test]
fn offsets_past_31_bits_are_told_apart_from_disorder() {
    use super::image::overflows_31_bits;
    let end = 0x9000_0000u64;
    // Tras 0x7FFF0000 viene 0x80008000: 32 bits, no un trozo comprimido en 0x8000.
    assert!(overflows_31_bits(0x7FFF_0000, 0x8000_8000, 0, end));
    // La zona no llega a 2 GiB: es desorden.
    assert!(!overflows_31_bits(0x7FFF_0000, 0x8000_8000, 0, 0x7FFF_FFFF));
    // Orden creciente, o entrada menor sin el bit 31.
    assert!(!overflows_31_bits(0x1000, 0x8000_8000, 0, end));
    assert!(!overflows_31_bits(0x7FFF_0000, 0x0000_8000, 0, end));
    assert!(!overflows_31_bits(0x7FFF_0000, 0x8000_8000, u64::MAX, end));
}

/// Cambia el número de trozos y de sectores del volumen (suma recalculada).
fn set_volume_chunks(f: &mut [u8], volume: u64, chunks: u32) {
    let v = volume as usize + 76;
    f[v + 4..v + 8].copy_from_slice(&chunks.to_le_bytes());
    f[v + 16..v + 24].copy_from_slice(&(u64::from(chunks) * u64::from(SPC)).to_le_bytes());
    let sum = adler32(&f[v..v + 1048]);
    f[v + 1048..v + 1052].copy_from_slice(&sum.to_le_bytes());
}

#[test]
fn memory_follows_the_tables_read_not_the_declared_chunk_count() {
    let (mut segs, lay) = Builder::new(4 * CHUNK).build();
    // El volumen declara 2^32 - 1 trozos; las tablas describen 4 (la copia data no se compara: se
    // corta antes).
    set_volume_chunks(&mut segs[0], lay.volume, u32::MAX);
    let end = lay.tables[0].2.unwrap() + 76 + 24 + 4 * 4 + 4;
    segs[0].truncate(end as usize);
    let img = open_set(&segs, true).unwrap();
    assert_eq!(img.discarded_blocks(), u64::from(u32::MAX) - 4);
    assert_eq!(img.damage_words(), 1);
    // Los trozos sin tabla se cuentan sin recorrerlos.
    let mut calls = 0u64;
    let c = img
        .verify_stored_hashes(&mut |_, _| {
            calls += 1;
            true
        })
        .unwrap();
    assert!(!c.verified());
    assert!(calls < 100);
}

#[test]
fn table_cache_slots_are_capped_with_tiny_tables() {
    let img = open_set(&Builder::new(CHUNK).build().0, false).unwrap();
    assert!(
        img.table_cache_slots() <= 256,
        "{}",
        img.table_cache_slots()
    );
}

#[test]
fn surplus_table_entries_do_not_discard_the_last_valid_chunk() {
    let mut b = Builder::new(10 * CHUNK);
    // Sin comprimir: tres trozos sobrantes superan el tamaño almacenado máximo.
    b.raw = |_| true;
    let (segs, lay) = b.build();
    let mut s = segs.clone();
    set_volume_chunks(&mut s[0], lay.volume, 7);
    // La copia data también cambia (si no, sería otro volumen).
    let data = s[0].windows(5).rposition(|w| w == b"data\0").unwrap() as u64;
    set_volume_chunks(&mut s[0], data, 7);
    assert!(matches!(open_set(&s, false), Err(IoError::Corrupt { .. })));
    let img = open_set(&s, true).unwrap();
    assert!(has(&img, AnomalyKind::ExtraChunks));
    assert_eq!(img.discarded_blocks(), 0);
    assert_eq!(read_all(&img).unwrap(), b.media[..7 * CHUNK]);
    // Si la entrada que lo cierra no es válida, el final del último trozo no se conoce.
    let entries = (lay.tables[0].1 + 76 + 24) as usize;
    for at in [entries, (lay.tables[0].2.unwrap() + 76 + 24) as usize] {
        s[0][at + 7 * 4..at + 8 * 4].copy_from_slice(&0x7FFF_0000u32.to_le_bytes());
        let sum = adler32(&s[0][at..at + 40]);
        s[0][at + 40..at + 44].copy_from_slice(&sum.to_le_bytes());
    }
    let img = open_set(&s, true).unwrap();
    assert_eq!(img.discarded_blocks(), 1);
}
