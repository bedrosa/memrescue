//! Sectores ilegibles simulados, miembros truncados, ausente frente a cero, asignación y
//! verificación de paridad. Lo no reconstruible sale `Unreadable` con el patrón de relleno en el
//! lector tolerante (`mr_io::resilient`), nunca como datos.

mod common;

use common::{build, content, logical_len, roles, Role, Spec};
use mr_io::resilient::{read_range, OnError, ReadPolicy};
use mr_io::{Allocation, BlockDevice, FaultyDevice, IoError, MemDevice, NullDevice, SectorState};
use mr_raid::{
    verify_parity, Layout, Level, MemberSpec, ParityOptions, QOrder, RaidConfig, RaidDevice,
    Suspect,
};
use std::collections::BTreeSet;
use std::sync::Arc;

fn config(spec: &Spec, n: usize) -> RaidConfig {
    let level = Level::parse(spec.level).unwrap();
    let mut c = RaidConfig::new(
        level,
        (0..n).map(|i| MemberSpec::path(format!("m{i}"))).collect(),
    );
    if matches!(level, Level::Raid4 | Level::Raid5 | Level::Raid6) {
        c.layout = Some(Layout::parse(spec.layout).unwrap());
    }
    c.chunk_bytes = Some(spec.chunk as u64);
    c.delay = spec.delay as u32;
    if spec.q_position {
        c.q_order = QOrder::Position;
    }
    c
}

fn mem(data: Vec<u8>) -> MemDevice {
    MemDevice::new(data, 512).unwrap()
}

/// Lectura tolerante completa: datos y estado de cada sector.
fn tolerant(dev: &dyn BlockDevice) -> (Vec<u8>, Vec<SectorState>) {
    let mut data = Vec::new();
    let mut states = Vec::new();
    let policy = ReadPolicy {
        on_error: OnError::FillAndContinue,
        chunk_sectors: 64,
        ..ReadPolicy::default()
    };
    read_range(
        dev,
        0,
        dev.sector_count(),
        &policy,
        |_, d, s| {
            data.extend_from_slice(d);
            states.extend_from_slice(s);
            Ok(())
        },
        |_, _| true,
    )
    .unwrap();
    (data, states)
}

/// Sector lógico del sector físico `p` del miembro `m` (si es de datos).
fn logical_sector(spec: &Spec, m: usize, p: usize) -> Option<usize> {
    let per = spec.chunk / 512;
    let s = p / per;
    let k = |row: usize| {
        roles(spec, row)
            .iter()
            .filter(|r| matches!(r, Role::Data(_)))
            .count()
    };
    let before: usize = (0..s).map(k).sum();
    match roles(spec, s)[m] {
        Role::Data(d) => Some((before + d) * per + p % per),
        _ => None,
    }
}

/// Comprueba la lectura tolerante con sectores ilegibles en varios miembros: solo son
/// `Unreadable` los sectores de datos cuyo sector físico es ilegible en más miembros de los que
/// la fila puede reconstruir; el resto coincide byte a byte con el contenido lógico.
fn check_bad_sectors(spec: &Spec, rows: usize, bad: &[Vec<u64>], tolerance: usize) {
    let logical = content(logical_len(spec, rows), 77);
    let (members, _) = build(spec, &logical, rows);
    let devs: Vec<Option<Arc<dyn BlockDevice>>> = members
        .into_iter()
        .zip(bad)
        .map(|(m, b)| {
            Some(
                Arc::new(FaultyDevice::new(mem(m)).with_bad(b.iter().copied()))
                    as Arc<dyn BlockDevice>,
            )
        })
        .collect();
    let dev = RaidDevice::new(&config(spec, spec.n), devs).unwrap();
    let (data, states) = tolerant(&dev);
    let mut expected = BTreeSet::new();
    let all_bad: BTreeSet<u64> = bad.iter().flatten().copied().collect();
    for &p in &all_bad {
        let holders: Vec<usize> = (0..spec.n).filter(|&m| bad[m].contains(&p)).collect();
        if holders.len() > tolerance {
            for &m in &holders {
                if let Some(l) = logical_sector(spec, m, p as usize) {
                    assert!(l < logical.len() / 512, "sector {p} fuera del array");
                    expected.insert(l);
                }
            }
        }
    }
    let got: BTreeSet<usize> = states
        .iter()
        .enumerate()
        .filter(|(_, s)| **s == SectorState::Unreadable)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(got, expected, "{spec:?}");
    assert!(
        !expected.is_empty(),
        "el caso debe tener sectores irrecuperables"
    );
    for (i, s) in states.iter().enumerate() {
        let sec = &data[i * 512..(i + 1) * 512];
        if *s == SectorState::Unreadable {
            assert!(sec.chunks(4).all(|c| c == b"BAD!"), "sector {i}");
        } else {
            assert_eq!(*s, SectorState::Read);
            assert_eq!(sec, &logical[i * 512..(i + 1) * 512], "sector {i}");
        }
    }
    let st = dev.stats();
    assert!(st.unrecoverable_sectors > 0);
    assert_eq!(st.reconstructed_sectors > 0, tolerance > 0, "{st:?}");
    assert!(dev.describe().contains("irrecuperables"));
}

#[test]
fn unreadable_sectors_are_reconstructed_only_with_enough_redundancy() {
    // RAID-5: un ilegible por fila se reconstruye; dos en el mismo sector físico, no.
    check_bad_sectors(
        &Spec::new("raid5", "left-symmetric", 4, 4096),
        12,
        &[
            vec![3, 17, 40, 41, 42, 43],
            vec![],
            vec![17, 50],
            vec![41, 90],
        ],
        1,
    );
    // RAID-4 con la paridad ilegible y un dato ilegible en el mismo sector.
    check_bad_sectors(
        &Spec::new("raid4", "parity-last", 3, 1024),
        20,
        &[vec![5, 9], vec![30], vec![9, 31]],
        1,
    );
    // RAID-6: dos ilegibles por sector físico se reconstruyen; tres, no.
    for q_position in [false, true] {
        check_bad_sectors(
            &Spec {
                q_position,
                ..Spec::new("raid6", "left-asymmetric", 5, 2048)
            },
            15,
            &[
                vec![1, 6, 33],
                vec![6, 33, 50],
                vec![6, 51],
                vec![33, 50],
                vec![50, 51],
            ],
            2,
        );
    }
    // RAID-0: ningún ilegible se reconstruye.
    check_bad_sectors(
        &Spec::new("raid0", "", 3, 2048),
        6,
        &[vec![2], vec![], vec![9, 10]],
        0,
    );
}

#[test]
fn truncated_members_are_erasures_never_zeros() {
    let spec = Spec::new("raid5", "right-symmetric", 3, 2048);
    let rows = 16;
    let logical = content(logical_len(&spec, rows), 5);
    let (members, _) = build(&spec, &logical, rows);
    let full = (rows * 2048 / 512) as u64;
    // El miembro 1 se copió solo hasta la mitad; su tamaño completo se declara.
    let mut cfg = config(&spec, 3);
    cfg.members[1].size_sectors = Some(full);
    let half = members[1][..rows * 2048 / 2].to_vec();
    let devs: Vec<Option<Arc<dyn BlockDevice>>> = vec![
        Some(Arc::new(mem(members[0].clone()))),
        Some(Arc::new(mem(half.clone()))),
        Some(Arc::new(mem(members[2].clone()))),
    ];
    let dev = RaidDevice::new(&cfg, devs).unwrap();
    assert_eq!(dev.size() as usize, logical.len());
    assert_eq!(dev.member_missing_sectors(1), full / 2);
    assert!(dev.describe().contains("miembro 2 truncado"));
    let (data, states) = tolerant(&dev);
    assert!(states.iter().all(|s| *s == SectorState::Read));
    assert!(data == logical);
    // Sin el tamaño declarado, el array se acorta (nunca se inventa la parte que falta).
    let devs: Vec<Option<Arc<dyn BlockDevice>>> = vec![
        Some(Arc::new(mem(members[0].clone()))),
        Some(Arc::new(mem(half))),
        Some(Arc::new(mem(members[2].clone()))),
    ];
    let short = RaidDevice::new(&config(&spec, 3), devs).unwrap();
    assert_eq!(short.size() as usize, logical_len(&spec, rows / 2));
    // RAID-0 truncado: la parte que falta es ilegible.
    let spec0 = Spec::new("raid0", "", 2, 1024);
    let logical = content(logical_len(&spec0, 8), 6);
    let (members, map) = build(&spec0, &logical, 8);
    let mut cfg = config(&spec0, 2);
    cfg.members[0].size_sectors = Some(16);
    let devs: Vec<Option<Arc<dyn BlockDevice>>> = vec![
        Some(Arc::new(mem(members[0][..4096].to_vec()))),
        Some(Arc::new(mem(members[1].clone()))),
    ];
    let dev = RaidDevice::new(&cfg, devs).unwrap();
    let (data, states) = tolerant(&dev);
    for (l, (m, row)) in map.iter().enumerate() {
        for k in 0..2 {
            let i = l * 2 + k;
            if *m == 0 && *row >= 4 {
                assert_eq!(states[i], SectorState::Unreadable, "sector {i}");
            } else {
                assert_eq!(states[i], SectorState::Read, "sector {i}");
                assert_eq!(
                    data[i * 512..(i + 1) * 512],
                    logical[i * 512..(i + 1) * 512]
                );
            }
        }
    }
    // Y la asignación nunca lo declara disperso.
    assert!(dev
        .allocation(0, dev.sector_count())
        .unwrap()
        .iter()
        .all(|r| r.2 == Allocation::Data));
}

#[test]
fn missing_member_is_never_sparse_unlike_a_real_zero_device() {
    let spec = Spec::new("raid0", "", 2, 1024);
    let logical = content(logical_len(&spec, 4), 3);
    let (members, _) = build(&spec, &logical, 4);
    // Miembro 1 = dispositivo de ceros real (disperso).
    let zeros: Arc<dyn BlockDevice> = Arc::new(NullDevice::new(4096, 512).unwrap());
    let dev = RaidDevice::new(
        &config(&spec, 2),
        vec![Some(Arc::new(mem(members[0].clone()))), Some(zeros)],
    )
    .unwrap();
    let (_, states) = tolerant(&dev);
    let sparse = states.iter().filter(|s| **s == SectorState::Sparse).count();
    assert_eq!(sparse, 8);
    assert_eq!(
        dev.allocation(0, 8).unwrap(),
        vec![
            (0, 2, Allocation::Data),
            (2, 2, Allocation::Sparse),
            (4, 2, Allocation::Data),
            (6, 2, Allocation::Sparse)
        ]
    );
    // Miembro 1 ausente: los mismos sectores son ilegibles, nunca dispersos.
    let mut cfg = config(&spec, 2);
    cfg.members[1] = MemberSpec::missing();
    let dev = RaidDevice::new(&cfg, vec![Some(Arc::new(mem(members[0].clone()))), None]).unwrap();
    let (data, states) = tolerant(&dev);
    assert_eq!(
        states
            .iter()
            .filter(|s| **s == SectorState::Unreadable)
            .count(),
        8
    );
    assert!(!states.contains(&SectorState::Sparse));
    assert!(!data
        .chunks(512)
        .zip(&states)
        .any(|(d, s)| *s == SectorState::Unreadable && d.iter().all(|&b| b == 0)));
    assert_eq!(
        dev.allocation(0, 16).unwrap(),
        vec![(0, 16, Allocation::Data)]
    );
}

#[test]
fn allocation_follows_the_member_that_holds_each_block() {
    // RAID-5 con una región dispersa en el miembro 0 (filas 0 a 3): solo los bloques de datos
    // de ese miembro en esas filas son dispersos; su paridad no cuenta.
    let spec = Spec::new("raid5", "left-symmetric", 3, 1024);
    let rows = 6;
    let logical = content(logical_len(&spec, rows), 4);
    let (members, map) = build(&spec, &logical, rows);
    let devs: Vec<Option<Arc<dyn BlockDevice>>> = members
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            let f = FaultyDevice::new(mem(m));
            let f = if i == 0 { f.with_sparse(0, 8) } else { f };
            Some(Arc::new(f) as Arc<dyn BlockDevice>)
        })
        .collect();
    let dev = RaidDevice::new(&config(&spec, 3), devs).unwrap();
    let runs = dev.allocation(0, dev.sector_count()).unwrap();
    let mut expected = Vec::new();
    for (m, row) in &map {
        expected.push(if *m == 0 && *row < 4 {
            Allocation::Sparse
        } else {
            Allocation::Data
        });
    }
    let mut got = Vec::new();
    for (lba, count, a) in runs {
        assert_eq!(lba as usize, got.len() * 2);
        assert_eq!(count % 2, 0);
        got.extend(std::iter::repeat_n(a, count as usize / 2));
    }
    assert_eq!(got, expected);
    assert!(dev.allocation(0, 0).is_err());
    assert!(dev.allocation(dev.sector_count(), 1).is_err());
}

#[test]
fn parity_verification_reports_and_locates_without_changing_reads() {
    // RAID-6: dato, P y Q alterados en filas distintas.
    for q_position in [false, true] {
        let spec = Spec {
            q_position,
            ..Spec::new("raid6", "left-symmetric", 5, 1024)
        };
        let rows = 10;
        let logical = content(logical_len(&spec, rows), 21);
        let (mut members, map) = build(&spec, &logical, rows);
        let r4 = roles(&spec, 4);
        let data_m = r4.iter().position(|r| *r == Role::Data(1)).unwrap();
        let p6 = roles(&spec, 6).iter().position(|r| *r == Role::P).unwrap();
        let q7 = roles(&spec, 7).iter().position(|r| *r == Role::Q).unwrap();
        members[data_m][4 * 1024 + 300] ^= 0x01;
        members[data_m][4 * 1024 + 700] ^= 0x5A;
        members[p6][6 * 1024 + 3] ^= 0xFF;
        members[q7][7 * 1024 + 512] ^= 0x10;
        let r8 = roles(&spec, 8);
        members[0][8 * 1024 + 10] ^= 1;
        members[1][8 * 1024 + 10] ^= 2;
        let devs: Vec<Option<Arc<dyn BlockDevice>>> = members
            .iter()
            .map(|m| Some(Arc::new(mem(m.clone())) as Arc<dyn BlockDevice>))
            .collect();
        let dev = RaidDevice::new(&config(&spec, 5), devs).unwrap();
        let rep = verify_parity(&dev, &ParityOptions::default(), |_, _| true).unwrap();
        assert_eq!(rep.rows_total, rows as u64);
        assert_eq!(rep.rows_inconsistent, 4, "{rep:?}");
        assert_eq!(rep.rows_consistent, 6);
        assert_eq!(rep.mismatched_sectors, 5);
        let by_row = |r: u64| rep.issues.iter().find(|i| i.row == r).unwrap();
        let i4 = by_row(4);
        assert_eq!((i4.first_sector, i4.mismatched_sectors), (0, 2));
        assert_eq!(i4.suspect, Some(Suspect::Member(data_m)));
        assert!(i4.p_mismatch && i4.q_mismatch);
        let i6 = by_row(6);
        assert_eq!(i6.suspect, Some(Suspect::Member(p6)));
        assert!(i6.p_mismatch && !i6.q_mismatch);
        let i7 = by_row(7);
        assert_eq!(i7.suspect, Some(Suspect::Member(q7)));
        assert!(!i7.p_mismatch && i7.q_mismatch);
        // Dos miembros alterados en el mismo byte: no se puede atribuir a uno.
        let i8 = by_row(8);
        if matches!(r8[0], Role::Data(_)) && matches!(r8[1], Role::Data(_)) {
            assert_eq!(i8.suspect, Some(Suspect::Inconclusive));
        }
        // La lectura normal no corrige nada en silencio.
        let l = map
            .iter()
            .position(|&(m, r)| m == data_m && r == 4)
            .unwrap();
        let mut b = vec![0u8; 1024];
        dev.read_at((l * 1024) as u64, &mut b).unwrap();
        assert_eq!(b[700], logical[l * 1024 + 700] ^ 0x5A);
        // Rango parcial y truncado de incidencias.
        let rep = verify_parity(
            &dev,
            &ParityOptions {
                start_row: 5,
                rows: Some(3),
                max_issues: 1,
            },
            |_, _| true,
        )
        .unwrap();
        assert_eq!((rep.rows_total, rep.rows_inconsistent), (3, 2));
        assert_eq!(rep.issues.len(), 1);
        assert!(rep.issues_truncated);
    }
}

#[test]
fn parity_verification_of_raid5_raid1_and_unverifiable_rows() {
    let spec = Spec::new("raid5", "left-asymmetric", 4, 2048);
    let rows = 8;
    let logical = content(logical_len(&spec, rows), 31);
    let (mut members, _) = build(&spec, &logical, rows);
    members[2][3 * 2048 + 100] ^= 0x80;
    let devs = |ms: &[Vec<u8>], bad: Option<(usize, u64)>| -> Vec<Option<Arc<dyn BlockDevice>>> {
        ms.iter()
            .enumerate()
            .map(|(i, m)| {
                let f = FaultyDevice::new(mem(m.clone()));
                let f = match bad {
                    Some((bm, lba)) if bm == i => f.with_bad([lba]),
                    _ => f,
                };
                Some(Arc::new(f) as Arc<dyn BlockDevice>)
            })
            .collect()
    };
    let dev = RaidDevice::new(&config(&spec, 4), devs(&members, None)).unwrap();
    let rep = verify_parity(&dev, &ParityOptions::default(), |_, _| true).unwrap();
    assert_eq!((rep.rows_inconsistent, rep.rows_consistent), (1, 7));
    assert_eq!(rep.issues[0].row, 3);
    assert_eq!(rep.issues[0].suspect, None);
    // Un sector ilegible deja su fila sin verificar (no es evidencia).
    let dev = RaidDevice::new(&config(&spec, 4), devs(&members, Some((1, 5 * 4)))).unwrap();
    let rep = verify_parity(&dev, &ParityOptions::default(), |_, _| true).unwrap();
    assert_eq!(
        (
            rep.rows_unverifiable,
            rep.rows_inconsistent,
            rep.rows_consistent
        ),
        (1, 1, 6)
    );
    // Con un ausente ninguna fila se puede verificar.
    let mut cfg = config(&spec, 4);
    cfg.members[0] = MemberSpec::missing();
    let mut ds = devs(&members, None);
    ds[0] = None;
    let dev = RaidDevice::new(&cfg, ds).unwrap();
    let rep = verify_parity(&dev, &ParityOptions::default(), |_, _| true).unwrap();
    assert_eq!(rep.rows_unverifiable, rows as u64);
    // Cancelación.
    let r = verify_parity(&dev, &ParityOptions::default(), |done, _| done < 2);
    assert!(matches!(r, Err(mr_raid::RaidError::Io(IoError::Cancelled))));
    // Fila inicial fuera del array.
    assert!(verify_parity(
        &dev,
        &ParityOptions {
            start_row: rows as u64,
            ..ParityOptions::default()
        },
        |_, _| true
    )
    .is_err());

    // RAID-1: copias que difieren en la segunda ventana de 64 KiB.
    let a = content(200 * 1024, 1);
    let mut b = a.clone();
    b[70_000] ^= 1;
    let cfg = RaidConfig::new(
        Level::Raid1,
        vec![MemberSpec::path("a"), MemberSpec::path("b")],
    );
    let dev = RaidDevice::new(&cfg, vec![Some(Arc::new(mem(a))), Some(Arc::new(mem(b)))]).unwrap();
    let rep = verify_parity(&dev, &ParityOptions::default(), |_, _| true).unwrap();
    assert_eq!(rep.rows_total, 4);
    assert_eq!((rep.rows_inconsistent, rep.rows_consistent), (1, 3));
    assert_eq!(rep.issues[0].row, 1);
    assert_eq!(rep.issues[0].first_sector, (70_000 - 65_536) / 512);

    // RAID-0 no tiene nada que verificar.
    let spec0 = Spec::new("raid0", "", 2, 1024);
    let (ms, _) = build(&spec0, &content(4096, 1), 2);
    let dev = RaidDevice::new(
        &config(&spec0, 2),
        ms.into_iter()
            .map(|m| Some(Arc::new(mem(m)) as Arc<dyn BlockDevice>))
            .collect(),
    )
    .unwrap();
    assert!(verify_parity(&dev, &ParityOptions::default(), |_, _| true).is_err());
}

#[test]
fn reads_are_bounded_and_strict_at_the_edges() {
    let spec = Spec::new("raid5", "left-symmetric", 3, 4096);
    let (members, _) = build(&spec, &content(logical_len(&spec, 4), 2), 4);
    let dev = RaidDevice::new(
        &config(&spec, 3),
        members
            .into_iter()
            .map(|m| Some(Arc::new(mem(m)) as Arc<dyn BlockDevice>))
            .collect(),
    )
    .unwrap();
    let size = dev.size();
    let mut b = [0u8; 2];
    assert!(dev.read_at(size - 1, &mut b).is_err());
    assert!(dev.read_at(u64::MAX, &mut b).is_err());
    dev.read_at(size - 2, &mut b).unwrap();
    dev.read_at(size, &mut []).unwrap();
}
