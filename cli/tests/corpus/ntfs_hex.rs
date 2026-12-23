//! Plantillas `ntfs_boot`, `ntfs_file` y `ntfs_indx` y la búsqueda de sectores especiales del
//! editor hexadecimal (#98) frente a `mr_fs_ntfs` sobre las imágenes del corpus NTFS que empiezan
//! por un arranque NTFS válido (las particionadas y la de arranque dañado se omiten).

use mr_api::mr_fs_ntfs::{index, parse_boot, FileRecord};
use mr_api::mr_hex::search::{search, SearchOptions, SearchTarget, MAX_MATCHES};
use mr_api::mr_hex::special::{SpecialKind, SpecialSet};
use mr_api::mr_hex::template::NodeKind;
use mr_api::mr_hex::{builtin, MatchKind};
use mr_io::{BlockDevice, MemDevice};

fn volumes() -> Vec<(String, MemDevice)> {
    let mut paths: Vec<_> = std::fs::read_dir(super::generated())
        .expect("corpus NTFS descargado (tools/fetch_ntfs_corpus.py)")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "img"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no hay imágenes NTFS");
    paths
        .into_iter()
        .filter_map(|p| {
            let data = std::fs::read(&p).unwrap();
            parse_boot(&data[..512]).ok()?;
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            Some((name, MemDevice::new(data, 512).unwrap()))
        })
        .collect()
}

fn read(dev: &MemDevice, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    dev.read_at(offset, &mut buf).unwrap();
    buf
}

#[test]
#[ignore = "requiere el corpus NTFS descargado"]
fn ntfs_templates_and_search_match_the_engine() {
    let (boot_t, file_t, indx_t) = (
        builtin("ntfs_boot").unwrap(),
        builtin("ntfs_file").unwrap(),
        builtin("ntfs_indx").unwrap(),
    );
    let (mut volumes_seen, mut records, mut nodes) = (0, 0, 0);
    for (name, dev) in volumes() {
        volumes_seen += 1;
        let b = parse_boot(&read(&dev, 0, 512)).unwrap();
        let d = mr_api::hex_decode(&dev, &boot_t, 0, None, 0)
            .unwrap()
            .decoded;
        assert_eq!(d.failed_checks(), 0, "{name}: {:?}", d.issues);
        assert_eq!(
            d.u64("cluster_size"),
            Some(u64::from(b.cluster_size)),
            "{name}"
        );
        assert_eq!(d.u64("mft_lcn"), Some(b.mft_lcn), "{name}");
        assert_eq!(
            d.u64("mft_record_size"),
            Some(u64::from(b.mft_record_size)),
            "{name}"
        );
        assert_eq!(
            d.u64("index_record_size"),
            Some(u64::from(b.index_record_size)),
            "{name}"
        );

        let opts = SearchOptions {
            max_matches: MAX_MATCHES,
            ..SearchOptions::default()
        };
        let target = SearchTarget::Special {
            kinds: SpecialSet::new([SpecialKind::FileRecord, SpecialKind::IndxBlock]),
            fill: b"BAD!".to_vec(),
        };
        let found = search(&dev, &target, &opts, |_, _| true).unwrap();
        let at = |off: u64, kind: SpecialKind| {
            found
                .matches
                .iter()
                .any(|m| m.offset == off && m.kind == MatchKind::Special(kind))
        };

        // Primeros registros de la MFT (contigua al principio en todas las imágenes del corpus).
        let rs = b.mft_record_size;
        let mft = b.mft_lcn * u64::from(b.cluster_size);
        for i in 0..32u64 {
            let off = mft + i * u64::from(rs);
            let raw = read(&dev, off, rs as usize);
            let Ok(rec) = FileRecord::parse(i, raw, rs) else {
                continue;
            };
            assert!(
                at(off, SpecialKind::FileRecord),
                "{name}: registro {i} no encontrado"
            );
            let r = mr_api::hex_decode(&dev, &file_t, off, Some(u64::from(rs)), 0).unwrap();
            let d = &r.decoded;
            assert!(d.complete, "{name}: registro {i}: {:?}", d.issues);
            let h = rec.header();
            assert_eq!(d.u64("sequence"), Some(u64::from(h.sequence)), "{name} {i}");
            assert_eq!(d.u64("flags"), Some(u64::from(h.flags)), "{name} {i}");
            assert_eq!(
                d.u64("bytes_in_use"),
                Some(u64::from(h.bytes_in_use)),
                "{name} {i}"
            );
            assert_eq!(
                d.u64("record_number"),
                h.record_number.map(u64::from),
                "{name} {i}"
            );
            let types: Vec<u64> = rec
                .attributes()
                .map_while(Result::ok)
                .map(|a| u64::from(a.type_code))
                .collect();
            for (k, t) in types.iter().enumerate() {
                assert_eq!(
                    d.u64(&format!("attributes[{k}].type")),
                    Some(*t),
                    "{name}: registro {i}, atributo {k}"
                );
            }
            records += 1;
        }

        // Cada nodo INDX encontrado se decodifica igual que con el analizador del motor.
        let is = b.index_record_size;
        for m in found
            .matches
            .iter()
            .filter(|m| m.kind == MatchKind::Special(SpecialKind::IndxBlock))
        {
            let r = mr_api::hex_decode(&dev, &indx_t, m.offset, Some(u64::from(is)), 0).unwrap();
            let d = &r.decoded;
            let vcn = d.u64("vcn").unwrap();
            let mut raw = r.data.clone();
            let Ok(node) = index::parse_block(&mut raw, vcn) else {
                continue;
            };
            let at_off = m.offset;
            assert!(d.complete, "{name}: INDX en {at_off}: {:?}", d.issues);
            assert_eq!(
                d.u64("node.index_length"),
                Some(u64::from(node.header.index_length)),
                "{name}: INDX en {at_off}"
            );
            assert_eq!(
                d.find("node.entries").unwrap().kind,
                NodeKind::Array(node.entries.len() as u64),
                "{name}: INDX en {at_off}"
            );
            nodes += 1;
        }
    }
    assert!(
        volumes_seen > 0 && records > 0 && nodes > 0,
        "{volumes_seen} {records} {nodes}"
    );
}
