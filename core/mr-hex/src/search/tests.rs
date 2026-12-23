//! Búsqueda: cada tipo de patrón y de sector especial, límites de bloque, mapa de validez,
//! cancelación, límites y fuzzing contra una referencia ingenua.

use super::*;
use crate::special::SpecialSet;
use crate::template::tests::{exfat_sector, fat_sector, gpt_header, mbr_sector, rng};
use mr_fs_ntfs::testvol;
use mr_io::{FaultyDevice, MemDevice};

fn mem(data: Vec<u8>, ss: u32) -> MemDevice {
    MemDevice::new(data, ss).unwrap()
}

fn run(dev: &dyn BlockDevice, target: &SearchTarget, opts: &SearchOptions) -> SearchReport {
    search(dev, target, opts, |_, _| true).unwrap()
}

fn offsets(r: &SearchReport) -> Vec<u64> {
    r.matches.iter().map(|m| m.offset).collect()
}

fn pat(p: Pattern) -> SearchTarget {
    SearchTarget::Pattern(p)
}

#[test]
fn text_searches_ascii_utf16_and_hex() {
    let mut d = vec![0u8; 8192];
    d[100..105].copy_from_slice(b"Hola!");
    d[3000..3005].copy_from_slice(b"hOLA!");
    let u: Vec<u8> = "Año".encode_utf16().flat_map(u16::to_le_bytes).collect();
    d[5000..5006].copy_from_slice(&u);
    let dev = mem(d, 512);
    let o = SearchOptions::default();
    let hola = || pat(Pattern::ascii("hola", true).unwrap());
    let r = run(&dev, &hola(), &o);
    assert_eq!(offsets(&r), vec![100, 3000]);
    assert_eq!(r.status, SearchStatus::Complete);
    assert_eq!(r.bytes_scanned, 8192);
    let r = run(&dev, &pat(Pattern::ascii("Hola", false).unwrap()), &o);
    assert_eq!(offsets(&r), vec![100]);
    let r = run(&dev, &pat(Pattern::utf16("AÑO", true).unwrap()), &o);
    assert_eq!(offsets(&r), vec![5000]);
    assert_eq!(r.matches[0].len, 6);
    let r = run(&dev, &pat(Pattern::hex("48 ?? [6C-6D] 61").unwrap()), &o);
    assert_eq!(offsets(&r), vec![100]);
    let with = |start: u64, end: Option<u64>, align: u64| SearchOptions {
        start,
        end,
        align,
        ..SearchOptions::default()
    };
    assert_eq!(
        offsets(&run(&dev, &hola(), &with(101, None, 1))),
        vec![3000]
    );
    assert_eq!(
        offsets(&run(&dev, &hola(), &with(0, Some(3004), 1))),
        vec![100, 3000]
    );
    assert_eq!(
        offsets(&run(&dev, &hola(), &with(0, Some(3003), 1))),
        vec![100]
    );
    assert_eq!(
        offsets(&run(&dev, &hola(), &with(0, None, 100))),
        vec![100, 3000]
    );
    assert!(run(&dev, &hola(), &with(0, None, 512)).matches.is_empty());
}

#[test]
fn matches_across_read_chunks_are_found() {
    let chunk = CHUNK_BYTES;
    let mut d = vec![0u8; 3 * chunk];
    let needle = b"CRUZA-EL-LIMITE";
    let n = needle.len();
    for at in [chunk - 5, 2 * chunk - n + 1, 3 * chunk - n] {
        d[at..at + n].copy_from_slice(needle);
    }
    for ss in [512u32, 4096] {
        let dev = mem(d.clone(), ss);
        let r = run(
            &dev,
            &pat(Pattern::bytes(needle).unwrap()),
            &SearchOptions::default(),
        );
        let want = [chunk - 5, 2 * chunk - n + 1, 3 * chunk - n].map(|x| x as u64);
        assert_eq!(offsets(&r), want.to_vec(), "{ss}");
    }
}

#[test]
fn unreadable_sectors_never_match() {
    // «BAD!» en el origen (sector 2) y como relleno del lector (sector 5 ilegible).
    let mut d = vec![0u8; 16 * 512];
    d[2 * 512..2 * 512 + 4].copy_from_slice(b"BAD!");
    // Coincidencia que cruza al sector ilegible: se descarta.
    d[4 * 512 + 510..4 * 512 + 512].copy_from_slice(b"XY");
    let dev = FaultyDevice::new(mem(d, 512)).with_bad([5]);
    let r = run(
        &dev,
        &pat(Pattern::ascii("BAD!", false).unwrap()),
        &SearchOptions::default(),
    );
    assert_eq!(offsets(&r), vec![1024]);
    assert_eq!(r.untrusted_sectors, 1);
    assert_eq!(r.untrusted_runs, vec![(5, 1, SectorState::Unreadable)]);
    assert_eq!(r.rejected_untrusted, 128);
    let r = run(
        &dev,
        &pat(Pattern::hex("58 59 ?? ??").unwrap()),
        &SearchOptions::default(),
    );
    assert!(r.matches.is_empty());
    assert_eq!(r.rejected_untrusted, 1);
    // Sectores especiales: el relleno del lector nunca es «fill».
    let t = SearchTarget::Special {
        kinds: SpecialSet::parse_list("fill").unwrap(),
        fill: b"BAD!".to_vec(),
    };
    assert!(run(&dev, &t, &SearchOptions::default()).matches.is_empty());
}

#[test]
fn special_sectors_are_classified() {
    let ss = 512usize;
    let mut d = vec![0x11u8; 64 * ss];
    let put =
        |d: &mut Vec<u8>, lba: usize, s: &[u8]| d[lba * ss..lba * ss + s.len()].copy_from_slice(s);
    put(&mut d, 0, &mbr_sector());
    put(&mut d, 1, &gpt_header());
    put(
        &mut d,
        2,
        &testvol::boot_sector(512, 8, 1000, 4, 8, 0xF6, 1, 1),
    );
    put(&mut d, 3, &fat_sector(true));
    put(&mut d, 4, &fat_sector(false));
    put(&mut d, 5, &exfat_sector());
    put(&mut d, 8, &testvol::rich_record());
    let indx = testvol::indx_block(0, &[testvol::index_entry(0, None, None)], 4096, false);
    put(&mut d, 10, &indx);
    for l in 20..23 {
        put(&mut d, l, &[0; 512]);
    }
    for l in 30..32 {
        put(&mut d, l, &b"BAD!".repeat(128));
    }
    let dev = mem(d, 512);
    let t = SearchTarget::Special {
        kinds: SpecialSet::parse_list("all,fill").unwrap(),
        fill: b"BAD!".to_vec(),
    };
    let r = run(&dev, &t, &SearchOptions::default());
    let got: Vec<(u64, u64, &str)> = r
        .matches
        .iter()
        .map(|m| match m.kind {
            MatchKind::Special(k) => (m.offset / 512, m.len, k.code()),
            MatchKind::Pattern => unreachable!(),
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (0, 512, "mbr"),
            (1, 512, "gpt"),
            (2, 512, "ntfs_boot"),
            (3, 512, "fat32_boot"),
            (4, 512, "fat_boot"),
            (5, 512, "exfat_boot"),
            (8, 1024, "file"),
            (10, 4096, "indx"),
            (20, 1536, "zeros"),
            (30, 1024, "fill"),
        ]
    );
    // Registros en posiciones de 512 bytes dentro de sectores de 4096.
    let mut d4 = vec![0x11u8; 8 * 4096];
    d4[4096 + 1024..4096 + 2048].copy_from_slice(&testvol::rich_record());
    let dev4 = mem(d4, 4096);
    let t = SearchTarget::Special {
        kinds: SpecialSet::parse_list("file").unwrap(),
        fill: Vec::new(),
    };
    let r = run(&dev4, &t, &SearchOptions::default());
    assert_eq!(offsets(&r), vec![4096 + 1024]);
    // Los dispersos son ceros legítimos.
    let dev = FaultyDevice::new(mem(vec![0x11; 16 * 512], 512)).with_sparse(4, 3);
    let t = SearchTarget::Special {
        kinds: SpecialSet::parse_list("zeros").unwrap(),
        fill: Vec::new(),
    };
    let r = run(&dev, &t, &SearchOptions::default());
    assert_eq!(
        r.matches,
        vec![Match {
            offset: 2048,
            len: 1536,
            kind: MatchKind::Special(SpecialKind::Zeros)
        }]
    );
}

#[test]
fn limits_cancellation_and_arguments() {
    let dev = mem(vec![b'a'; 4 * CHUNK_BYTES], 512);
    let t = pat(Pattern::ascii("a", false).unwrap());
    let o = SearchOptions {
        max_matches: 1000,
        ..SearchOptions::default()
    };
    let r = run(&dev, &t, &o);
    assert_eq!(r.status, SearchStatus::LimitReached);
    assert_eq!(r.matches.len(), 1000);
    assert_eq!(r.matches[999].offset, 999);
    assert!(r.bytes_scanned <= CHUNK_BYTES as u64);
    // Cancelación a mitad: el informe parcial conserva lo entregado hasta entonces.
    let mut calls = 0;
    let sparse: Vec<u8> = (0..4 * CHUNK_BYTES)
        .map(|i| if i % 4096 == 0 { b'x' } else { 0 })
        .collect();
    let dev2 = mem(sparse, 512);
    let t = pat(Pattern::ascii("x", false).unwrap());
    let r = search(&dev2, &t, &SearchOptions::default(), |done, total| {
        calls += 1;
        assert_eq!(total, 4 * CHUNK_BYTES as u64);
        done < 2 * CHUNK_BYTES as u64
    })
    .unwrap();
    assert_eq!(r.status, SearchStatus::Cancelled);
    assert!(!r.matches.is_empty() && r.matches.len() < 1024);
    assert!(r
        .matches
        .iter()
        .enumerate()
        .all(|(i, m)| m.offset == i as u64 * 4096));
    assert!(r.bytes_scanned < 4 * CHUNK_BYTES as u64);
    assert!(calls >= 3);
    let bad = [
        SearchOptions {
            max_matches: 0,
            ..SearchOptions::default()
        },
        SearchOptions {
            align: 0,
            ..SearchOptions::default()
        },
        SearchOptions {
            start: 10,
            end: Some(10),
            ..SearchOptions::default()
        },
        SearchOptions {
            start: u64::MAX,
            ..SearchOptions::default()
        },
    ];
    for o in bad {
        assert!(matches!(
            search(&dev, &t, &o, |_, _| true),
            Err(SearchError::InvalidArgument(_))
        ));
    }
    let empty = SearchTarget::Special {
        kinds: SpecialSet::default(),
        fill: Vec::new(),
    };
    assert!(search(&dev, &empty, &SearchOptions::default(), |_, _| true).is_err());
    let nofill = SearchTarget::Special {
        kinds: SpecialSet::parse_list("fill").unwrap(),
        fill: Vec::new(),
    };
    assert!(search(&dev, &nofill, &SearchOptions::default(), |_, _| true).is_err());
}

#[test]
fn fuzz_agrees_with_naive_reference_and_validity() {
    let mut r = rng(0x5EA2_C400);
    for _ in 0..60 {
        let ss = [512u32, 1024, 4096][(r() % 3) as usize];
        let sectors = 1 + r() % 700;
        let data: Vec<u8> = (0..sectors * u64::from(ss))
            .map(|_| b"ab\0"[(r() % 3) as usize])
            .collect();
        let bad: Vec<u64> = (0..r() % 4).map(|_| r() % sectors).collect();
        let dev = FaultyDevice::new(mem(data.clone(), ss)).with_bad(bad.clone());
        let src: String = (0..1 + r() % 6)
            .map(|_| ["61 ", "62 ", "?? ", "00 "][(r() % 4) as usize])
            .collect();
        let Ok(p) = Pattern::hex(&src) else { continue };
        let start = r() % (data.len() as u64);
        let o = SearchOptions {
            start,
            max_matches: MAX_MATCHES,
            ..SearchOptions::default()
        };
        let rep = run(&dev, &pat(p.clone()), &o);
        let ssz = u64::from(ss);
        let trusted = |a: u64, n: u64| (a / ssz..(a + n).div_ceil(ssz)).all(|l| !bad.contains(&l));
        let expected: Vec<u64> = (start..data.len() as u64)
            .filter(|&a| p.matches(&data[a as usize..]) && trusted(a, p.len() as u64))
            .collect();
        assert_eq!(offsets(&rep), expected, "{src} ss={ss} start={start}");
    }
}
