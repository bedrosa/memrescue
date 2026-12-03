//! Oráculo independiente: arrays creados por Linux md (`mdadm`) en un ejecutor desechable de
//! GitHub Actions (workflow `raid-md-oracle.yml`, script `tests/generators/raid/make_md_arrays.sh`).
//! md escribe la imagen lógica a través de `/dev/mdX` y registra su SHA-256 leído de vuelta; la
//! configuración de cada array (`raid.toml`) sale de lo que md publica en sysfs (nivel,
//! disposición, bloque, orden de los miembros, `data_offset` y tamaño usado).
//!
//! Para cada array: (1) `mr-raid` lee exactamente la imagen de md; (2) con cada miembro ausente
//! (y cada par en RAID-6) reconstruye la misma imagen; (3) la verificación de paridad no encuentra
//! ninguna fila incoherente (P, Q y el orden de los coeficientes de Q de md); (4) el generador
//! independiente de las pruebas (`common`) produce byte a byte los miembros de md.
//!
//! Solo se ejecuta con `MR_RAID_MD_DIR` apuntando al directorio generado:
//! `cargo test -p mr-raid --release --test md_oracle -- --ignored`.

mod common;

use mr_io::{BlockDevice, ImageFile};
use mr_raid::{verify_parity, Level, MemberSpec, ParityOptions, RaidConfig, RaidDevice};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;

fn sha256_of(dev: &dyn BlockDevice) -> (String, Vec<u8>) {
    let mut data = vec![0u8; dev.size() as usize];
    for (i, c) in data.chunks_mut(1 << 20).enumerate() {
        dev.read_at((i << 20) as u64, c).unwrap();
    }
    (hex(&Sha256::digest(&data)), data)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn open(cfg: &RaidConfig, dir: &Path) -> RaidDevice {
    let devs = cfg
        .members
        .iter()
        .map(|m| {
            m.path.as_ref().map(|p| {
                Arc::new(ImageFile::open_as_raw(dir.join(p), 512).unwrap()) as Arc<dyn BlockDevice>
            })
        })
        .collect();
    RaidDevice::new(cfg, devs).unwrap()
}

fn without(cfg: &RaidConfig, gone: &[usize]) -> RaidConfig {
    let mut c = cfg.clone();
    for &g in gone {
        c.members[g] = MemberSpec {
            path: None,
            ..c.members[g].clone()
        };
    }
    c
}

#[test]
#[ignore = "necesita los arrays de md (MR_RAID_MD_DIR, workflow raid-md-oracle.yml)"]
fn md_arrays_match_mr_raid() {
    let root = std::env::var("MR_RAID_MD_DIR").expect("MR_RAID_MD_DIR");
    let mut dirs: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("raid.toml").is_file())
        .collect();
    dirs.sort();
    assert!(dirs.len() >= 40, "solo {} arrays de md", dirs.len());
    let mut checked = 0;
    for dir in &dirs {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let cfg = RaidConfig::from_toml(&std::fs::read_to_string(dir.join("raid.toml")).unwrap())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let expect = std::fs::read_to_string(dir.join("expect.txt")).unwrap();
        let field = |k: &str| {
            expect
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")))
                .unwrap_or_else(|| panic!("{name}: falta {k}"))
                .trim()
                .to_string()
        };
        let size: u64 = field("size").parse().unwrap();
        let sha = field("sha256");
        let dev = open(&cfg, dir);
        assert_eq!(dev.size(), size, "{name}: tamaño");
        let (got, logical) = sha256_of(&dev);
        assert_eq!(got, sha, "{name}: contenido");

        let n = cfg.members.len();
        let mut sets: Vec<Vec<usize>> = Vec::new();
        match cfg.level {
            Level::Raid1 | Level::Raid4 | Level::Raid5 => sets.extend((0..n).map(|m| vec![m])),
            Level::Raid6 => {
                sets.extend((0..n).map(|m| vec![m]));
                for a in 0..n {
                    for b in a + 1..n {
                        sets.push(vec![a, b]);
                    }
                }
            }
            _ => {}
        }
        for gone in sets {
            let d = open(&without(&cfg, &gone), dir);
            assert_eq!(sha256_of(&d).0, sha, "{name}: sin {gone:?}");
            // Si algún ausente guarda datos, se ha reconstruido algo (sin solo los miembros de
            // paridad fija o en RAID-1 no hace falta reconstruir nada).
            let holds_data = d.table().is_some_and(|t| {
                (0..t.rows()).any(|r| {
                    gone.iter()
                        .any(|&m| matches!(t.cell(r, m), mr_raid::Cell::Data(_)))
                })
            });
            assert_eq!(
                d.stats().reconstructed_sectors > 0,
                holds_data,
                "{name}: sin {gone:?}"
            );
        }

        if !matches!(cfg.level, Level::Raid0 | Level::Jbod) {
            let rep = verify_parity(&dev, &ParityOptions::default(), |_, _| true).unwrap();
            assert_eq!(
                rep.rows_consistent, rep.rows_total,
                "{name}: paridad {rep:?}"
            );
        }

        // El generador independiente reproduce los miembros de md.
        if let (Some(rows), Some(chunk)) = (dev.rows(), dev.chunk_bytes()) {
            let spec = common::Spec {
                level: match cfg.level {
                    Level::Raid0 => "raid0",
                    Level::Raid4 => "raid4",
                    Level::Raid5 => "raid5",
                    Level::Raid6 => "raid6",
                    other => panic!("{other:?}"),
                },
                layout: cfg.layout.map_or("", |l| l.name()),
                n,
                chunk: chunk as usize,
                delay: 1,
                q_position: false,
                custom: None,
            };
            let (members, _) = common::build(&spec, &logical, rows as usize);
            for (m, spec_m) in cfg.members.iter().enumerate() {
                let f =
                    ImageFile::open_as_raw(dir.join(spec_m.path.as_ref().unwrap()), 512).unwrap();
                let mut b = vec![0u8; members[m].len()];
                f.read_at(spec_m.offset_sectors * 512, &mut b).unwrap();
                assert!(
                    b == members[m],
                    "{name}: miembro {m} distinto del generador"
                );
            }
        }
        checked += 1;
        eprintln!("{name}: correcto");
    }
    eprintln!("{checked} arrays de md comprobados");
}
