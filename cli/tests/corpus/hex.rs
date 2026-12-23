//! Plantillas y búsqueda del editor hexadecimal (#98) sobre el corpus de particiones: lo que
//! muestran las plantillas `mbr`, `ebr`, `gpt_header` y `gpt_entries` debe coincidir con lo que
//! leen los analizadores del motor (`mr_part`), y la búsqueda de sectores especiales debe encontrar
//! los sectores de arranque que reconoce `mr_part::mbr::volume_boot_kind`.

use mr_api::mr_hex::search::{search, SearchOptions, SearchTarget};
use mr_api::mr_hex::special::{SpecialKind, SpecialSet};
use mr_api::mr_hex::{builtin, MatchKind, Template};
use mr_api::mr_part::{gpt, mbr};
use mr_io::{BlockDevice, FaultyDevice, MemDevice};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("tests")
        .join("corpus")
}

/// Imágenes del corpus con su tamaño de sector (claves de nivel superior del manifiesto).
fn images() -> Vec<(String, MemDevice)> {
    let paths = manifest_paths();
    assert!(!paths.is_empty());
    paths
        .iter()
        .map(|p| {
            let text = std::fs::read_to_string(p).unwrap();
            let file = field(&text, "file").unwrap();
            let path = corpus().join("generated").join(&file);
            assert!(
                path.exists(),
                "falta {}: ejecute scripts/test.ps1 o el generador",
                path.display()
            );
            let ss: u32 = field(&text, "sector_size").unwrap().parse().unwrap();
            (
                file,
                MemDevice::new(std::fs::read(&path).unwrap(), ss).unwrap(),
            )
        })
        .collect()
}

fn decode(
    dev: &dyn BlockDevice,
    t: &Template,
    offset: u64,
    len: Option<u64>,
) -> mr_api::HexDecodeResult {
    mr_api::hex_decode(dev, t, offset, len, 0).unwrap()
}

fn check_entry(d: &mr_api::mr_hex::Decoded, prefix: &str, raw: &mbr::RawEntry, name: &str) {
    assert_eq!(
        d.u64(&format!("{prefix}.status")),
        Some(u64::from(raw.boot)),
        "{name} {prefix}"
    );
    assert_eq!(
        d.u64(&format!("{prefix}.type")),
        Some(u64::from(raw.kind)),
        "{name} {prefix}"
    );
    assert_eq!(
        d.u64(&format!("{prefix}.lba_start")),
        Some(u64::from(raw.start)),
        "{name} {prefix}"
    );
    assert_eq!(
        d.u64(&format!("{prefix}.sectors")),
        Some(u64::from(raw.sectors)),
        "{name} {prefix}"
    );
}

#[test]
#[ignore = "requiere el corpus generado"]
fn mbr_and_ebr_templates_match_the_engine() {
    let (mbr_t, ebr_t) = (builtin("mbr").unwrap(), builtin("ebr").unwrap());
    let (mut tables, mut ebrs) = (0, 0);
    for (name, dev) in images() {
        let ss = u64::from(dev.sector_size());
        let scan = mbr::read_mbr(&dev).unwrap();
        let r = decode(&dev, &mbr_t, 0, None);
        assert!(r.decoded.complete, "{name}: decodificación completa");
        let Some(raw) = mbr::parse_raw(&r.data) else {
            continue;
        };
        tables += 1;
        for (i, e) in raw.entries.iter().enumerate() {
            check_entry(&r.decoded, &format!("partitions[{i}]"), e, &name);
        }
        let sig_ok = r.decoded.failed_checks() == 0 || !raw.signature;
        assert!(
            sig_ok || r.decoded.find("signature").unwrap().check != Some(false),
            "{name}: firma"
        );
        assert_eq!(
            r.decoded.find("signature").unwrap().check,
            Some(raw.signature),
            "{name}: firma"
        );
        for &lba in &scan.ebr_lbas {
            let r = decode(&dev, &ebr_t, lba * ss, None);
            let raw = mbr::parse_raw(&r.data).unwrap();
            check_entry(&r.decoded, "logical", &raw.entries[0], &name);
            check_entry(&r.decoded, "next", &raw.entries[1], &name);
            ebrs += 1;
        }
    }
    assert!(
        tables > 0 && ebrs > 0,
        "el corpus debe tener MBR ({tables}) y EBR ({ebrs})"
    );
}

#[test]
#[ignore = "requiere el corpus generado"]
fn gpt_templates_match_the_engine() {
    let (head_t, ent_t) = (
        builtin("gpt_header").unwrap(),
        builtin("gpt_entries").unwrap(),
    );
    let mut checked = 0;
    for (name, dev) in images() {
        let Ok(read) = gpt::read_gpt(&dev) else {
            continue;
        };
        if read.sector_size != dev.sector_size() || read.shift != 0 {
            continue;
        }
        let ss = u64::from(read.sector_size);
        for copy in [&read.primary, &read.backup] {
            let (Some(h), Some(lba)) = (&copy.fields, copy.image_lba) else {
                continue;
            };
            let r = decode(&dev, &head_t, lba * ss, Some(ss));
            let d = &r.decoded;
            assert_eq!(d.u64("my_lba"), Some(h.my_lba), "{name}");
            assert_eq!(d.u64("alternate_lba"), Some(h.alternate_lba), "{name}");
            assert_eq!(
                d.u64("first_usable_lba"),
                Some(h.first_usable_lba),
                "{name}"
            );
            assert_eq!(d.u64("last_usable_lba"), Some(h.last_usable_lba), "{name}");
            assert_eq!(d.u64("entries_lba"), Some(h.entries_lba), "{name}");
            assert_eq!(
                d.u64("entry_count"),
                Some(u64::from(h.entry_count)),
                "{name}"
            );
            assert_eq!(d.u64("entry_size"), Some(u64::from(h.entry_size)), "{name}");
            assert_eq!(
                d.u64("entries_crc32"),
                Some(u64::from(h.entries_crc32)),
                "{name}"
            );
            assert_eq!(
                d.find("disk_guid").unwrap().display,
                gpt::format_guid(&h.disk_guid),
                "{name}"
            );
            checked += 1;
        }
        if let (Some(_), Some(h)) = (read.selected, read.primary.fields.as_ref()) {
            if !read.primary.usable() || h.entry_size != 128 {
                continue;
            }
            let len = u64::from(h.entry_count) * 128;
            let r = decode(&dev, &ent_t, h.entries_lba * ss, Some(len));
            for p in &read.partitions {
                let mr_api::mr_part::Origin::Gpt { index } = p.partition.origin else {
                    panic!("{name}: origen GPT esperado");
                };
                let e = format!("entries[{index}]");
                let d = &r.decoded;
                assert_eq!(
                    d.u64(&format!("{e}.first_lba")),
                    Some(p.partition.start_lba),
                    "{name} {e}"
                );
                assert_eq!(
                    d.u64(&format!("{e}.last_lba")),
                    Some(p.partition.start_lba + p.partition.sector_count - 1),
                    "{name} {e}"
                );
                assert_eq!(
                    d.u64(&format!("{e}.attributes")),
                    Some(p.attributes),
                    "{name} {e}"
                );
                assert_eq!(
                    d.find(&format!("{e}.unique_guid")).unwrap().display,
                    gpt::format_guid(&p.unique_guid),
                    "{name} {e}"
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 0, "el corpus debe tener GPT legibles");
}

#[test]
#[ignore = "requiere el corpus generado"]
fn special_search_finds_the_manifest_boot_sectors() {
    let (mut valid, mut damaged) = (0, 0);
    for p in manifest_paths() {
        let text = std::fs::read_to_string(&p).unwrap();
        let file = field(&text, "file").unwrap();
        let ss: u64 = field(&text, "sector_size").unwrap().parse().unwrap();
        let dev = MemDevice::new(
            std::fs::read(corpus().join("generated").join(&file)).unwrap(),
            ss as u32,
        )
        .unwrap();
        let target = SearchTarget::Special {
            kinds: SpecialSet::new([
                SpecialKind::NtfsBoot,
                SpecialKind::FatBoot,
                SpecialKind::Fat32Boot,
                SpecialKind::ExfatBoot,
            ]),
            fill: b"BAD!".to_vec(),
        };
        let r = search(&dev, &target, &SearchOptions::default(), |_, _| true).unwrap();
        let got: HashMap<u64, MatchKind> = r.matches.iter().map(|m| (m.offset, m.kind)).collect();
        for vol in text.split("[[found_volumes]]").skip(1) {
            let vol = vol.split("[[").next().unwrap();
            let kind = match field(vol, "fs").unwrap().as_str() {
                "ntfs" => SpecialKind::NtfsBoot,
                "fat32" => SpecialKind::Fat32Boot,
                "exfat" => SpecialKind::ExfatBoot,
                _ => SpecialKind::FatBoot,
            };
            for (lba_key, state_key) in [
                ("boot_lba", "primary_boot"),
                ("backup_boot_lba", "backup_boot"),
            ] {
                let (Some(lba), Some(state)) = (field(vol, lba_key), field(vol, state_key)) else {
                    continue;
                };
                // Fuera de la imagen (`outside_image`) la LBA es negativa: no hay sector que buscar.
                let Ok(lba) = lba.parse::<u64>() else {
                    continue;
                };
                let off = lba * ss;
                match state.as_str() {
                    "valid" => {
                        assert_eq!(
                            got.get(&off),
                            Some(&MatchKind::Special(kind)),
                            "{file}: {lba_key}"
                        );
                        // La plantilla del tipo encontrado lo decodifica sin comprobaciones fallidas.
                        let t = builtin(kind.template_id().unwrap()).unwrap();
                        let d = decode(&dev, &t, off, Some(ss)).decoded;
                        assert!(d.complete, "{file}: {lba_key} decodificado entero");
                        assert_eq!(d.failed_checks(), 0, "{file}: {lba_key}: {:?}", d.issues);
                        valid += 1;
                    }
                    "damaged" => {
                        assert!(
                            !got.contains_key(&off),
                            "{file}: {lba_key} dañado no es un arranque"
                        );
                        damaged += 1;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(
        valid > 0 && damaged > 0,
        "el corpus debe tener arranques válidos ({valid}) y dañados ({damaged})"
    );
}

fn manifest_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(corpus().join("manifests"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".manifest.toml"))
        .collect();
    paths.sort();
    paths
}

/// Valor de la primera clave `key = valor` del fragmento de manifiesto.
fn field(text: &str, key: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| l.split_once(" = "))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().trim_matches('"').to_string())
}

#[test]
#[ignore = "requiere el corpus generado"]
fn unreadable_table_sectors_are_never_decoded() {
    let t = builtin("mbr").unwrap();
    let (name, dev) = images().into_iter().next().unwrap();
    let ss = dev.sector_size();
    let mut data = vec![0u8; dev.size() as usize];
    dev.read_at(0, &mut data).unwrap();
    let mem = MemDevice::new(data, ss).unwrap();
    let bad: Arc<dyn BlockDevice> = Arc::new(FaultyDevice::new(mem).with_bad([0]));
    let r = mr_api::hex_decode(bad.as_ref(), &t, 0, None, 0).unwrap();
    assert!(r.validity.any_untrusted(), "{name}");
    assert!(
        r.decoded.nodes.iter().all(|n| !n.trusted || n.size == 0),
        "{name}: ningún campo del sector ilegible es fiable"
    );
    let r = search(
        bad.as_ref(),
        &SearchTarget::Special {
            kinds: SpecialSet::new([SpecialKind::Mbr]),
            fill: b"BAD!".to_vec(),
        },
        &SearchOptions::default(),
        |_, _| true,
    )
    .unwrap();
    assert!(r.matches.iter().all(|m| m.offset != 0), "{name}");
    assert!(r
        .matches
        .iter()
        .all(|m| matches!(m.kind, MatchKind::Special(_))));
}
