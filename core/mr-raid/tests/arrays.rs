//! Matriz de disposiciones contra el generador independiente (`common`): contenido lógico
//! idéntico, miembros ausentes (uno; dos en RAID-6), lecturas no alineadas, delay, tablas
//! personalizadas, desplazamientos, tamaños distintos, fila parcial y RAID anidados.

mod common;

use common::{build, content, logical_len, Spec};
use mr_io::{BlockDevice, MemDevice};
use mr_raid::{Layout, Level, MemberSpec, QOrder, RaidConfig, RaidDevice};
use std::sync::Arc;

pub fn config(spec: &Spec, members: Vec<MemberSpec>) -> RaidConfig {
    let level = Level::parse(spec.level).unwrap();
    let mut c = RaidConfig::new(level, members);
    if matches!(level, Level::Raid4 | Level::Raid5 | Level::Raid6) {
        c.layout = Some(Layout::parse(spec.layout).unwrap());
    }
    c.chunk_bytes = Some(spec.chunk as u64);
    c.delay = spec.delay as u32;
    if spec.q_position {
        c.q_order = QOrder::Position;
    }
    c.custom_table = spec.custom.clone();
    c
}

fn mem(data: Vec<u8>) -> Arc<dyn BlockDevice> {
    Arc::new(MemDevice::new(data, 512).unwrap())
}

/// Abre el array con los miembros indicados (`None` = ausente).
fn open(spec: &Spec, members: &[Option<Vec<u8>>]) -> RaidDevice {
    let specs = members
        .iter()
        .enumerate()
        .map(|(i, m)| match m {
            Some(_) => MemberSpec::path(format!("m{i}")),
            None => MemberSpec::missing(),
        })
        .collect();
    let devs = members.iter().map(|m| m.clone().map(mem)).collect();
    RaidDevice::new(&config(spec, specs), devs).unwrap()
}

/// Lee todo el dispositivo con trozos de tamaños irregulares (no alineados).
fn read_all(dev: &dyn BlockDevice) -> Vec<u8> {
    let size = dev.size() as usize;
    let mut out = vec![0u8; size];
    let steps = [1usize, 511, 4096 + 3, 70_000, 513, 131_072];
    let mut pos = 0;
    let mut i = 0;
    while pos < size {
        let n = steps[i % steps.len()].min(size - pos);
        dev.read_at(pos as u64, &mut out[pos..pos + n]).unwrap();
        pos += n;
        i += 1;
    }
    out
}

/// Filas para cubrir dos periodos y medio de la rotación.
fn rows_for(spec: &Spec) -> usize {
    let period = match spec.level {
        "raid5" | "raid6" if !spec.layout.starts_with("parity") => spec.n * spec.delay,
        _ => 1,
    };
    period * 2 + period / 2 + 1
}

fn matrix() -> Vec<Spec> {
    let mut v = Vec::new();
    for n in 2..=5 {
        v.push(Spec::new("raid0", "", n, 4096));
    }
    for layout in ["parity-first", "parity-last"] {
        for n in [3, 5] {
            v.push(Spec::new("raid4", layout, n, 1024));
        }
    }
    for layout in [
        "left-asymmetric",
        "right-asymmetric",
        "left-symmetric",
        "right-symmetric",
        "parity-first",
        "parity-last",
    ] {
        for n in [3, 4, 6] {
            v.push(Spec::new("raid5", layout, n, 2048));
            if !layout.starts_with("parity") {
                v.push(Spec {
                    delay: 3,
                    ..Spec::new("raid5", layout, n, 512)
                });
            }
        }
        for n in [4, 5, 7] {
            v.push(Spec::new("raid6", layout, n, 1024));
            v.push(Spec {
                q_position: true,
                ..Spec::new("raid6", layout, n, 512)
            });
            if !layout.starts_with("parity") {
                v.push(Spec {
                    delay: 2,
                    ..Spec::new("raid6", layout, n, 512)
                });
            }
        }
    }
    v
}

#[test]
fn every_layout_reads_back_the_logical_image() {
    for (i, spec) in matrix().iter().enumerate() {
        let rows = rows_for(spec);
        let logical = content(logical_len(spec, rows), i as u64);
        let (members, _) = build(spec, &logical, rows);
        let dev = open(spec, &members.into_iter().map(Some).collect::<Vec<_>>());
        assert_eq!(dev.size() as usize, logical.len(), "{spec:?}");
        assert!(read_all(&dev) == logical, "{spec:?}");
        assert_eq!(dev.stats().reconstructed_sectors, 0);
    }
}

#[test]
fn one_missing_member_is_reconstructed_and_two_in_raid6() {
    for (i, spec) in matrix().iter().enumerate() {
        if spec.level == "raid0" {
            continue;
        }
        let rows = rows_for(spec);
        let logical = content(logical_len(spec, rows), 100 + i as u64);
        let (members, map) = build(spec, &logical, rows);
        let all: Vec<Option<Vec<u8>>> = members.iter().cloned().map(Some).collect();
        let mut sets: Vec<Vec<usize>> = (0..spec.n).map(|m| vec![m]).collect();
        if spec.level == "raid6" {
            for a in 0..spec.n {
                for b in a + 1..spec.n {
                    sets.push(vec![a, b]);
                }
            }
        }
        for gone in sets {
            let mut ms = all.clone();
            for &g in &gone {
                ms[g] = None;
            }
            let dev = open(spec, &ms);
            assert!(read_all(&dev) == logical, "{spec:?} sin {gone:?}");
            // Cada sector de datos de los ausentes se reconstruyó al menos una vez (las lecturas
            // irregulares pueden pedir un mismo sector dos veces).
            let lost_sectors =
                map.iter().filter(|(m, _)| gone.contains(m)).count() * spec.chunk / 512;
            let s = dev.stats();
            assert!(
                s.reconstructed_sectors >= lost_sectors as u64,
                "{spec:?} sin {gone:?}: {s:?}"
            );
            assert_eq!(s.unrecoverable_sectors, 0);
            assert!(dev.describe().contains("ausentes"));
        }
    }
}

#[test]
fn raid0_and_raid5_beyond_redundancy_fail_instead_of_inventing_data() {
    // RAID-0 sin un miembro: sus bloques fallan, los demás se leen.
    let spec = Spec::new("raid0", "", 3, 4096);
    let rows = 4;
    let logical = content(logical_len(&spec, rows), 7);
    let (members, map) = build(&spec, &logical, rows);
    let dev = open(
        &spec,
        &[Some(members[0].clone()), None, Some(members[2].clone())],
    );
    for (l, (m, _)) in map.iter().enumerate() {
        let mut b = vec![0u8; 4096];
        let r = dev.read_at((l * 4096) as u64, &mut b);
        if *m == 1 {
            assert!(matches!(r, Err(mr_io::IoError::Read { .. })), "bloque {l}");
        } else {
            r.unwrap();
            assert_eq!(b, logical[l * 4096..(l + 1) * 4096]);
        }
    }
    assert!(dev.stats().unrecoverable_sectors >= 4 * 8);
    // RAID-5 sin dos miembros: solo fallan los bloques de los ausentes.
    let spec = Spec::new("raid5", "left-symmetric", 4, 1024);
    let rows = 8;
    let logical = content(logical_len(&spec, rows), 8);
    let (members, map) = build(&spec, &logical, rows);
    let dev = open(
        &spec,
        &[
            Some(members[0].clone()),
            None,
            None,
            Some(members[3].clone()),
        ],
    );
    for (l, (m, _)) in map.iter().enumerate() {
        let mut b = vec![0u8; 1024];
        let r = dev.read_at((l * 1024) as u64, &mut b);
        if *m == 1 || *m == 2 {
            assert!(r.is_err(), "bloque {l}");
        } else {
            r.unwrap();
            assert_eq!(b, logical[l * 1024..(l + 1) * 1024]);
        }
    }
}

#[test]
fn custom_tables_including_unused_cells_and_q() {
    let tables = [
        // Al estilo del ejemplo del manual de DMDE (M8): Q como bloque sin uso.
        vec![
            vec![0, 1, -1, -2],
            vec![2, -1, -2, 3],
            vec![-1, -2, 4, 5],
            vec![-2, 6, 7, -1],
        ],
        // Irregular: filas sin paridad, con datos en otro orden y una fila RAID-6.
        vec![vec![1, 0, -2, -2], vec![-1, 2, 3, 4], vec![5, -3, -1, 6]],
    ];
    for (i, t) in tables.into_iter().enumerate() {
        let spec = Spec {
            custom: Some(t),
            ..Spec::new("custom", "", 4, 1024)
        };
        let rows = 11;
        let logical = content(logical_len(&spec, rows), 200 + i as u64);
        let (members, _) = build(&spec, &logical, rows);
        let all: Vec<_> = members.into_iter().map(Some).collect();
        let dev = open(&spec, &all);
        assert!(read_all(&dev) == logical);
        if i == 0 {
            // Cada fila tiene P: cualquier miembro ausente se reconstruye.
            for g in 0..4 {
                let mut ms = all.clone();
                ms[g] = None;
                assert!(read_all(&open(&spec, &ms)) == logical, "sin {g}");
            }
        }
    }
}

#[test]
fn offsets_sizes_and_partial_rows() {
    let spec = Spec::new("raid5", "left-symmetric", 3, 4096);
    let rows = 10;
    let logical = content(logical_len(&spec, rows), 9);
    let (members, _) = build(&spec, &logical, rows);
    // Cada miembro con un prefijo distinto de basura y colas distintas: la más corta deja
    // 9 filas completas y media.
    let offsets = [0u64, 7, 2048];
    let tails = [4096 + 2048, 0, 4096 * 3];
    let mut devs: Vec<Option<Arc<dyn BlockDevice>>> = Vec::new();
    let mut specs = Vec::new();
    for (m, data) in members.iter().enumerate() {
        let mut v = content(offsets[m] as usize * 512, 50 + m as u64);
        v.extend_from_slice(data);
        v.extend(std::iter::repeat_n(0xEEu8, tails[m]));
        devs.push(Some(mem(v)));
        specs.push(MemberSpec {
            path: Some(format!("m{m}")),
            offset_sectors: offsets[m],
            size_sectors: None,
        });
    }
    // Miembro 1 sin cola: limita a `rows` filas exactas.
    let dev = RaidDevice::new(&config(&spec, specs.clone()), devs.clone()).unwrap();
    assert_eq!(dev.rows(), Some(rows as u64));
    assert!(read_all(&dev) == logical);
    // Tamaño explícito menor: 9 filas y media → 9 filas (la parcial no se expone).
    specs[1].size_sectors = Some((9 * 4096 + 2048) / 512);
    let dev = RaidDevice::new(&config(&spec, specs.clone()), devs.clone()).unwrap();
    assert_eq!(dev.rows(), Some(9));
    assert_eq!(dev.size() as usize, logical_len(&spec, 9));
    assert!(read_all(&dev) == logical[..logical_len(&spec, 9)]);
    // Desplazamiento fuera de la imagen.
    specs[2].offset_sectors = 1 << 30;
    assert!(RaidDevice::new(&config(&spec, specs), devs).is_err());
}

#[test]
fn raid1_and_jbod() {
    let a = content(64 * 1024, 1);
    let mut b = a.clone();
    b.extend(content(8192, 2)); // copia más larga: el array mide lo de la más corta
    let mut cfg = RaidConfig::new(
        Level::Raid1,
        vec![
            MemberSpec::path("a"),
            MemberSpec::path("b"),
            MemberSpec::missing(),
        ],
    );
    let dev =
        RaidDevice::new(&cfg, vec![Some(mem(a.clone())), Some(mem(b.clone())), None]).unwrap();
    assert!(read_all(&dev) == a);
    assert_eq!(dev.stats().reconstructed_sectors, 0);
    // Primer miembro ausente: se lee del segundo.
    cfg.members.swap(0, 2);
    let dev =
        RaidDevice::new(&cfg, vec![None, Some(mem(b.clone())), Some(mem(a.clone()))]).unwrap();
    assert!(read_all(&dev) == a);

    let parts = [content(4096, 3), content(512 * 3, 4), content(8192, 5)];
    let mut cfg = RaidConfig::new(
        Level::Jbod,
        vec![
            MemberSpec::path("a"),
            MemberSpec {
                offset_sectors: 1,
                ..MemberSpec::path("b")
            },
            MemberSpec {
                size_sectors: Some(16),
                ..MemberSpec::missing()
            },
            MemberSpec::path("c"),
        ],
    );
    let mut b_with_prefix = vec![0xAAu8; 512];
    b_with_prefix.extend_from_slice(&parts[1]);
    let devs = vec![
        Some(mem(parts[0].clone())),
        Some(mem(b_with_prefix)),
        None,
        Some(mem(parts[2].clone())),
    ];
    let dev = RaidDevice::new(&cfg, devs.clone()).unwrap();
    assert_eq!(dev.size(), 4096 + 1536 + 8192 + 8192);
    let mut buf = vec![0u8; 4096 + 1536];
    dev.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf[..4096], &parts[0][..]);
    assert_eq!(&buf[4096..], &parts[1][..]);
    let mut tail = vec![0u8; 8192];
    dev.read_at(4096 + 1536 + 8192, &mut tail).unwrap();
    assert_eq!(tail, parts[2]);
    // El ausente no se presenta como datos.
    let mut x = vec![0u8; 512];
    assert!(dev.read_at(4096 + 1536, &mut x).is_err());
    // Un tramo que cruza del miembro presente al ausente falla entero.
    let mut cross = vec![0u8; 1024];
    assert!(dev.read_at(4096 + 1536 - 512, &mut cross).is_err());
    // JBOD: un ausente necesita su tamaño.
    cfg.members[2].size_sectors = None;
    assert!(RaidDevice::new(&cfg, devs).is_err());
}

#[test]
fn nested_arrays() {
    // RAID-10: RAID-0 de dos RAID-1.
    let spec0 = Spec::new("raid0", "", 2, 4096);
    let rows = 6;
    let logical = content(logical_len(&spec0, rows), 11);
    let (halves, _) = build(&spec0, &logical, rows);
    let mirror = |data: &Vec<u8>, drop_first: bool| -> Arc<dyn BlockDevice> {
        let cfg = RaidConfig::new(
            Level::Raid1,
            vec![
                if drop_first {
                    MemberSpec::missing()
                } else {
                    MemberSpec::path("x")
                },
                MemberSpec::path("y"),
            ],
        );
        let first = (!drop_first).then(|| mem(data.clone()));
        Arc::new(RaidDevice::new(&cfg, vec![first, Some(mem(data.clone()))]).unwrap())
    };
    let cfg = config(
        &spec0,
        vec![MemberSpec::path("r1a"), MemberSpec::path("r1b")],
    );
    let r10 = RaidDevice::new(
        &cfg,
        vec![
            Some(mirror(&halves[0], true)),
            Some(mirror(&halves[1], false)),
        ],
    )
    .unwrap();
    assert!(read_all(&r10) == logical);

    // RAID-0 de dos RAID-5, uno de ellos sin un miembro.
    let spec5 = Spec::new("raid5", "left-symmetric", 3, 1024);
    let rows5 = 12;
    let half_len = logical_len(&spec5, rows5);
    let spec0 = Spec::new("raid0", "", 2, 2048);
    let logical = content(half_len * 2, 12);
    let (halves, _) = build(&spec0, &logical, half_len / 2048);
    let r5 = |data: &[u8], drop: Option<usize>| -> Arc<dyn BlockDevice> {
        let (ms, _) = build(&spec5, data, rows5);
        let ms: Vec<Option<Vec<u8>>> = ms
            .into_iter()
            .enumerate()
            .map(|(i, m)| (Some(i) != drop).then_some(m))
            .collect();
        Arc::new(open(&spec5, &ms))
    };
    let cfg = config(&spec0, vec![MemberSpec::path("a"), MemberSpec::path("b")]);
    let r50 = RaidDevice::new(
        &cfg,
        vec![Some(r5(&halves[0], Some(1))), Some(r5(&halves[1], None))],
    )
    .unwrap();
    assert!(read_all(&r50) == logical);
}

#[test]
fn members_must_agree_with_the_configuration() {
    let spec = Spec::new("raid5", "left-symmetric", 3, 4096);
    let (members, _) = build(&spec, &content(logical_len(&spec, 2), 1), 2);
    let specs = vec![
        MemberSpec::path("a"),
        MemberSpec::path("b"),
        MemberSpec::path("c"),
    ];
    let cfg = config(&spec, specs);
    // Uno de menos, uno ausente que se ha abierto, sectores distintos, menos de un bloque.
    assert!(RaidDevice::new(&cfg, vec![Some(mem(members[0].clone())), None]).is_err());
    let mut c2 = cfg.clone();
    c2.members[1] = MemberSpec::missing();
    let all: Vec<Option<Arc<dyn BlockDevice>>> =
        members.iter().map(|m| Some(mem(m.clone()))).collect();
    assert!(RaidDevice::new(&c2, all.clone()).is_err());
    let mut mixed = all.clone();
    mixed[2] = Some(Arc::new(MemDevice::new(members[2].clone(), 4096).unwrap()));
    assert!(RaidDevice::new(&cfg, mixed).is_err());
    let tiny: Vec<Option<Arc<dyn BlockDevice>>> =
        (0..3).map(|_| Some(mem(vec![0u8; 2048]))).collect();
    assert!(RaidDevice::new(&cfg, tiny).is_err());
    let mut c3 = cfg.clone();
    c3.sector_size = Some(4096);
    assert!(RaidDevice::new(&c3, all).is_err());
}
