//! Pruebas del lenguaje, del intérprete y de las plantillas integradas (comparadas con los
//! analizadores reales de `mr-part` y `mr-fs-ntfs` sobre las mismas estructuras).

use super::*;
use crate::validity::Validity;
use mr_fs_ntfs::testvol;

fn parse(src: &str) -> Template {
    Template::parse(src).unwrap_or_else(|e| panic!("{e}\n{src}"))
}

fn dec(src: &str, buf: &[u8]) -> Decoded {
    parse(src).decode(buf, &Validity::trusted())
}

fn err(src: &str) -> TemplateError {
    Template::parse(src).expect_err(src)
}

fn bi(id: &str) -> Template {
    builtin(id).unwrap_or_else(|| panic!("{id}"))
}

#[test]
fn every_builtin_parses_and_has_a_title() {
    for b in BUILTINS {
        let t = Template::parse(b.source).unwrap_or_else(|e| panic!("{}: {e}", b.id));
        assert!(!t.title().is_empty());
        assert!(t.default_length().is_some(), "{}", b.id);
        assert!(!b.description.is_empty());
    }
    assert!(builtin("nada").is_none());
}

#[test]
fn syntax_errors_carry_line_and_column() {
    let cases: [(&str, u32, u32, &str); 16] = [
        ("root struct a { x: u8 ", 1, 23, "unexpected_token"),
        ("root struct a {\n  x: u9\n}", 2, 6, "unknown_type"),
        (
            "struct a {}\nstruct a {}\nroot struct b {}",
            2,
            8,
            "duplicate",
        ),
        ("struct a { x: u8 }", 1, 1, "root"),
        ("root struct a {}\nroot struct b {}", 2, 1, "root"),
        ("root struct a { x: u8 enum e }", 1, 28, "unknown_enum"),
        ("root struct a { x: u8 hex hex }", 1, 27, "duplicate"),
        ("root struct a { x: bytes }", 1, 26, "unexpected_token"),
        ("root struct a { x: ascii[2] [3] }", 1, 29, "invalid"),
        ("root struct a { x: guid hex }", 1, 25, "invalid"),
        ("root struct a { x: u8 expect \"a\" }", 1, 23, "invalid"),
        ("root struct a { at $foo }", 1, 20, "unknown_variable"),
        ("root struct a { size (1 + }", 1, 27, "unexpected_token"),
        (
            "enum e { 1 = \"a\" 1 = \"b\" }\nroot struct a {}",
            1,
            22,
            "duplicate",
        ),
        ("length 0\nroot struct a {}", 1, 1, "invalid"),
        ("root struct a { x: u8 }\n§", 2, 1, "unexpected_char"),
    ];
    for (src, line, col, code) in cases {
        let e = err(src);
        assert_eq!(
            (e.line, e.column, e.kind.code()),
            (line, col, code),
            "{src}: {e}"
        );
        assert!(e
            .to_string()
            .contains(&format!("línea {line}, columna {col}")));
    }
}

#[test]
fn nesting_and_size_limits_are_errors_not_crashes() {
    let deep_if = format!(
        "root struct a {{ {} }}",
        "if 1 { ".repeat(MAX_BLOCK_DEPTH + 1) + &"} ".repeat(MAX_BLOCK_DEPTH + 1)
    );
    assert_eq!(err(&deep_if).kind, ErrorKind::TooDeep);
    let deep_expr = format!(
        "root struct a {{ size {}1{} }}",
        "(".repeat(10_000),
        ")".repeat(10_000)
    );
    assert_eq!(err(&deep_expr).kind, ErrorKind::TooDeep);
    let neg = format!("root struct a {{ size {}1 }}", "-".repeat(10_000));
    assert_eq!(err(&neg).kind, ErrorKind::TooDeep);
    let big = "#".repeat(MAX_TEMPLATE_BYTES + 1);
    assert!(matches!(err(&big).kind, ErrorKind::TooLarge(_)));
    let mut many = String::new();
    for i in 0..=MAX_DECLARATIONS {
        many.push_str(&format!("struct s{i} {{}}\n"));
    }
    assert!(matches!(err(&many).kind, ErrorKind::TooMany(_)));
}

#[test]
fn primitive_types_endianness_and_display() {
    let src = r#"
        enum colour { 1 = "rojo" 2 = "verde" }
        flags bits { 0x1 = "a" 0x4 = "c" }
        root struct t "Prueba" {
            a: u16 "Un entero"
            b: u16be hex
            c: i8
            d: u24
            e: u48be
            f: u8 enum colour
            g: u8 enum colour
            h: u8 flags bits
            i: i16be
            j: ascii[3]
            k: utf16[2]
            l: guid
            m: fatdate
            n: fattime
            o: filetime
            p: bytes[2]
        }"#;
    let mut buf = vec![
        0x34, 0x12, 0x12, 0x34, 0xFE, 1, 2, 3, 0, 0, 0, 0, 1, 2, 2, 9, 0x07, 0xFF, 0xFE, b'a',
        0x01, b'"', b'h', 0, 0xF1, 0,
    ];
    buf.extend_from_slice(&[
        0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9,
        0x3b,
    ]);
    buf.extend_from_slice(&0x5A41u16.to_le_bytes());
    buf.extend_from_slice(&0x6A2Fu16.to_le_bytes());
    buf.extend_from_slice(&116_444_736_000_000_000u64.to_le_bytes());
    buf.extend_from_slice(&[0xAB, 0xCD]);
    let d = dec(src, &buf);
    assert!(d.complete, "{:?}", d.issues);
    let disp = |p: &str| d.find(p).unwrap().display.clone();
    assert_eq!(d.u64("a"), Some(0x1234));
    assert_eq!(d.find("a").unwrap().label.as_deref(), Some("Un entero"));
    assert_eq!(disp("b"), "0x1234");
    assert_eq!(d.find("c").unwrap().value, Some(Value::Signed(-2)));
    assert_eq!(d.u64("d"), Some(0x030201));
    assert_eq!(d.u64("e"), Some(0x0102));
    assert_eq!(disp("f"), "0x02 (verde)");
    assert_eq!(disp("g"), "0x09 (desconocido)");
    assert_eq!(disp("h"), "0x07 [a, c, otros 0x2]");
    assert_eq!(d.find("i").unwrap().value, Some(Value::Signed(-2)));
    assert_eq!(disp("j"), "\"a\\x01\\\"\"");
    assert_eq!(d.find("k").unwrap().value, Some(Value::Text("hñ".into())));
    assert_eq!(disp("l"), "c12a7328-f81f-11d2-ba4b-00a0c93ec93b");
    assert_eq!(disp("m"), "2025-02-01");
    assert_eq!(disp("n"), "13:17:30");
    assert_eq!(disp("o"), "1970-01-01 00:00:00.0000000 UTC");
    assert_eq!(disp("p"), "AB CD");
    assert_eq!(d.nodes[0].display, "Prueba");
    assert_eq!(d.nodes[0].size, buf.len() as u64);
    assert_eq!(d.find("p").unwrap().offset, buf.len() as u64 - 2);
}

#[test]
fn arrays_conditions_positions_and_paths() {
    let src = r#"
        struct item { kind: u8  len: u8  if kind == 1 { v: u16 } size len }
        struct pair { x: u8 y: u8 }
        root struct t {
            n: u8
            fixed: u8[n] hex
            items: item[until kind == 0]
            at 0x10
            pairs: pair[2]
            let sum = pairs[0].x + pairs[1].y + fixed[1] "suma"
            let neg = -5
            let peek = u16(0x10) hex
            let idx = $index + $pos + $start
            check sum == 99 "la suma no es 99"
            tail: u8[*]
        }"#;
    let mut b = vec![2, 0xAA, 7, 1, 4, 0x34, 0x12, 2, 3, 9, 0, 2, 0, 0, 0, 0];
    b.extend_from_slice(&[10, 20, 30, 40, 5, 6]);
    let d = dec(src, &b);
    assert!(d.complete, "{:?}", d.issues);
    assert_eq!(d.find("fixed").unwrap().kind, NodeKind::Array(2));
    assert_eq!(d.find("fixed[1]").unwrap().display, "0x07");
    assert_eq!(d.find("items").unwrap().kind, NodeKind::Array(3));
    assert_eq!(d.u64("items[0].v"), Some(0x1234));
    assert!(d.find("items[1].v").is_none());
    assert_eq!(d.find("items[1]").unwrap().size, 3);
    assert_eq!(d.find("items[2]").unwrap().offset, 10);
    assert_eq!(d.u64("sum"), Some(10 + 40 + 7));
    assert_eq!(d.find("neg").unwrap().value, Some(Value::Signed(-5)));
    assert_eq!(d.find("peek").unwrap().display, "0x000000000000140A");
    assert_eq!(d.u64("idx"), Some(0x14));
    assert_eq!(d.find("tail").unwrap().kind, NodeKind::Array(2));
    assert_eq!(d.failed_checks(), 1);
    let i = d
        .issues
        .iter()
        .find(|i| i.kind.code() == "check_failed")
        .unwrap();
    assert_eq!((i.line, i.fatal), (14, false));
    assert_eq!(d.nodes[0].depth, 0);
    assert_eq!(d.find("items[0].kind").unwrap().depth, 3);
}

#[test]
fn expect_marks_the_node_and_reports() {
    let d = dec(
        r#"root struct t { s: ascii[2] expect "OK" v: u16 hex expect 0xAA55 u: utf16[1] expect "x" }"#,
        b"OX\x55\xAAx\0",
    );
    assert_eq!(d.find("s").unwrap().check, Some(false));
    assert_eq!(d.find("v").unwrap().check, Some(true));
    assert_eq!(d.find("u").unwrap().check, Some(true));
    assert_eq!(d.failed_checks(), 1);
    assert!(d.complete);
}

#[test]
fn runtime_problems_stop_with_position() {
    let d = dec("root struct t { a: u8\n b: u32 }", &[1, 2]);
    assert!(!d.complete);
    let i = d.issues.last().unwrap();
    assert_eq!(
        (i.kind.clone(), i.line, i.column, i.offset, i.fatal),
        (
            IssueKind::OutOfBuffer {
                need: 5,
                available: 2
            },
            2,
            2,
            1,
            true
        )
    );
    assert_eq!(d.nodes.len(), 2);
    for (src, code) in [
        ("root struct t { a: u8 size 4 / a }", "eval"),
        ("root struct t { size nada }", "eval"),
        ("root struct t { s: ascii[1] size s }", "eval"),
        ("root struct t { a: u8[1] size a[3] }", "eval"),
        ("root struct t { size 1 << 200 }", "eval"),
        ("root struct t { size 0 - 1 }", "eval"),
        ("root struct t { at 100 }", "out_of_buffer"),
        ("root struct t { let x = u32(0) }", "out_of_buffer"),
        (
            "struct z { size 0 } root struct t { z: z[*] }",
            "zero_size_element",
        ),
        ("root struct t { a: u8[100000] }", "limit"),
        ("struct r { x: r } root struct t { r: r }", "limit"),
    ] {
        let d = dec(src, &[0, 0]);
        assert!(!d.complete, "{src}");
        assert_eq!(d.issues.last().unwrap().kind.code(), code, "{src}");
    }
    let t = parse("root struct t { a: u8[*] }");
    let d = t.decode_with(
        &[0; 100],
        &Validity::trusted(),
        Limits {
            max_nodes: 10,
            ..Limits::default()
        },
    );
    assert_eq!(d.nodes.len(), 10);
    assert_eq!(d.issues[0].kind, IssueKind::Limit("número de nodos"));
    let d = dec("root struct t { a: u8[until a == 9] }", &[1, 2]);
    assert!(d.complete);
    assert_eq!(d.issues[0].kind, IssueKind::UntilNotMet);
}

#[test]
fn untrusted_bytes_are_never_values() {
    let src = "root struct t { a: u8 n: u8 s: ascii[2] if n > 0 { b: u8 } c: u8 }";
    let buf = [1, 5, b'B', b'A', 7, 8];
    let d = parse(src).decode(&buf, &Validity::from_ranges([(1, 1)]));
    let n = d.find("n").unwrap();
    assert_eq!(
        (n.value.clone(), n.trusted),
        (Some(Value::Untrusted), false)
    );
    assert!(n.display.contains("no fiable"));
    assert!(d.find("s").unwrap().trusted);
    assert!(!d.complete);
    assert_eq!(
        d.issues.last().unwrap().kind,
        IssueKind::UntrustedDependency("n".into())
    );
    assert!(!d.nodes[0].trusted);
    let d = parse(src).decode(&buf, &Validity::from_ranges([(3, 1)]));
    assert!(d.complete);
    assert_eq!(d.find("s").unwrap().value, Some(Value::Untrusted));
    assert_eq!(d.u64("b"), Some(7));
    let d = parse("root struct t { let x = u8(2) }").decode(&buf, &Validity::from_ranges([(2, 1)]));
    assert_eq!(d.issues[0].kind.code(), "untrusted_dependency");
    let d =
        parse("root struct t { a: u8 expect 1 }").decode(&buf, &Validity::from_ranges([(0, 1)]));
    assert_eq!(d.find("a").unwrap().check, None);
    assert_eq!(d.failed_checks(), 0);
}

#[test]
fn ntfs_fixups_are_strict() {
    let t = bi("ntfs_file");
    let rec = testvol::rich_record();
    let d = t.decode(&rec, &Validity::trusted());
    assert_eq!(d.fixups, FixupStatus::Applied { strides: 2 });
    let mut bad = rec.clone();
    bad[1022] ^= 0xFF;
    let d = t.decode(&bad, &Validity::trusted());
    assert!(matches!(d.fixups, FixupStatus::NotApplied(_)));
    assert!(d.issues.iter().any(|i| i.kind.code() == "fixups"));
    let d = t.decode(&bad, &Validity::from_ranges([(512, 512)]));
    assert_eq!(d.fixups, FixupStatus::Applied { strides: 2 });
    let d = t.decode(&rec[..512], &Validity::trusted());
    assert!(matches!(d.fixups, FixupStatus::NotApplied(_)));
}

// ---- Plantillas integradas frente a los analizadores del motor ----

pub(crate) fn mbr_sector() -> Vec<u8> {
    let mut s = vec![0u8; 512];
    s[0x1B8..0x1BC].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    let entries: [(u8, u8, u32, u32); 4] = [
        (0x80, 0x07, 2048, 204_800),
        (0x00, 0x0F, 206_848, 1_000_000),
        (0x00, 0x42, 3, 4),
        (0x00, 0x00, 0, 0),
    ];
    for (i, (b, k, st, n)) in entries.iter().enumerate() {
        let e = 0x1BE + 16 * i;
        s[e] = *b;
        s[e + 1..e + 4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        s[e + 4] = *k;
        s[e + 8..e + 12].copy_from_slice(&st.to_le_bytes());
        s[e + 12..e + 16].copy_from_slice(&n.to_le_bytes());
    }
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

#[test]
fn mbr_and_ebr_match_mr_part() {
    let s = mbr_sector();
    let raw = mr_part::mbr::parse_raw(&s).unwrap();
    let d = bi("mbr").decode(&s, &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    assert_eq!(d.u64("disk_signature"), Some(0xDEAD_BEEF));
    for (i, e) in raw.entries.iter().enumerate() {
        let p = |f: &str| d.u64(&format!("partitions[{i}].{f}"));
        assert_eq!(p("status"), Some(u64::from(e.boot)));
        assert_eq!(p("type"), Some(u64::from(e.kind)));
        assert_eq!(p("lba_start"), Some(u64::from(e.start)));
        assert_eq!(p("sectors"), Some(u64::from(e.sectors)));
    }
    assert_eq!(d.u64("partitions[0].chs_first.cylinder_full"), Some(1023));
    assert_eq!(d.u64("partitions[0].chs_first.sector_number"), Some(63));
    assert_eq!(d.find("signature").unwrap().check, Some(true));
    let d = bi("ebr").decode(&s, &Validity::trusted());
    assert_eq!(d.u64("logical.lba_start"), Some(2048));
    assert_eq!(d.u64("next.type"), Some(0x0F));
    let t = bi("mbr");
    for k in 0..=255u8 {
        let mut s2 = s.clone();
        s2[0x1BE + 4] = k;
        let d = t.decode(&s2, &Validity::trusted());
        let shown = d.find("partitions[0].type").unwrap().display.clone();
        match mr_part::mbr::type_name(k) {
            Some(n) => assert_eq!(shown, format!("0x{k:02X} ({n})")),
            None if k == 0 => assert_eq!(shown, "0x00 (vacía)"),
            None => assert_eq!(shown, format!("0x{k:02X} (desconocido)")),
        }
    }
}

/// Cabecera GPT sintética con su CRC (UEFI).
pub(crate) fn gpt_header() -> Vec<u8> {
    let mut s = vec![0u8; 512];
    s[..8].copy_from_slice(b"EFI PART");
    s[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    s[12..16].copy_from_slice(&92u32.to_le_bytes());
    s[24..32].copy_from_slice(&1u64.to_le_bytes());
    s[32..40].copy_from_slice(&2047u64.to_le_bytes());
    s[40..48].copy_from_slice(&34u64.to_le_bytes());
    s[48..56].copy_from_slice(&2014u64.to_le_bytes());
    for (i, b) in s[56..72].iter_mut().enumerate() {
        *b = 0x10 + i as u8;
    }
    s[72..80].copy_from_slice(&2u64.to_le_bytes());
    s[80..84].copy_from_slice(&128u32.to_le_bytes());
    s[84..88].copy_from_slice(&128u32.to_le_bytes());
    s[88..92].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    let crc = crc32fast::hash(&s[..92]);
    s[16..20].copy_from_slice(&crc.to_le_bytes());
    s
}

#[test]
fn gpt_header_and_entries_match_mr_part() {
    let s = gpt_header();
    let h = mr_part::gpt::GptHeader::parse(&s).unwrap();
    let d = bi("gpt_header").decode(&s, &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    assert_eq!(d.u64("header_size"), Some(u64::from(h.header_size)));
    assert_eq!(d.u64("header_crc32"), Some(u64::from(h.header_crc32)));
    assert_eq!(d.u64("my_lba"), Some(h.my_lba));
    assert_eq!(d.u64("alternate_lba"), Some(h.alternate_lba));
    assert_eq!(d.u64("first_usable_lba"), Some(h.first_usable_lba));
    assert_eq!(d.u64("last_usable_lba"), Some(h.last_usable_lba));
    assert_eq!(
        d.find("disk_guid").unwrap().display,
        mr_part::gpt::format_guid(&h.disk_guid)
    );
    assert_eq!(d.u64("entries_lba"), Some(h.entries_lba));
    assert_eq!(d.u64("entry_count"), Some(u64::from(h.entry_count)));
    assert_eq!(d.u64("entries_crc32"), Some(u64::from(h.entries_crc32)));
    assert_eq!(d.u64("entries_bytes"), Some(h.array_bytes()));

    let mut e = vec![0u8; 512];
    e[..16].copy_from_slice(&[
        0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99,
        0xC7,
    ]);
    e[32..40].copy_from_slice(&2048u64.to_le_bytes());
    e[40..48].copy_from_slice(&4095u64.to_le_bytes());
    e[48..56].copy_from_slice(&0x8000_0000_0000_0001u64.to_le_bytes());
    let name: Vec<u8> = "Datos ñ"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    e[56..56 + name.len()].copy_from_slice(&name);
    let d = bi("gpt_entries").decode(&e, &Validity::trusted());
    assert!(d.complete, "{:?}", d.issues);
    assert_eq!(d.find("entries").unwrap().kind, NodeKind::Array(4));
    let (n, _) = mr_part::gpt::decode_name(&e[56..128]);
    let shown = d.find("entries[0].name").unwrap().value.clone();
    assert_eq!(
        shown,
        Some(Value::Text(format!("{n}{}", "\0".repeat(36 - 7))))
    );
    assert_eq!(
        d.find("entries[0].type_guid").unwrap().display,
        "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7"
    );
    assert_eq!(d.u64("entries[0].last_lba"), Some(4095));
    assert_eq!(d.u64("entries[0].used"), Some(1));
    assert_eq!(d.u64("entries[1].used"), Some(0));
    assert!(d
        .find("entries[0].attributes")
        .unwrap()
        .display
        .contains("necesaria"));
}

#[test]
fn ntfs_boot_matches_mr_fs_ntfs() {
    for (bps, spc, mft_raw, idx_raw) in [
        (512u16, 8u8, 0xF6u8, 1u8),
        (4096, 1, 1, 1),
        (512, 0xF8, 0xF6, 0xF4),
    ] {
        let s = testvol::boot_sector(
            bps,
            spc,
            1_000_000,
            4,
            8,
            mft_raw,
            idx_raw,
            0x1122_3344_5566_7788,
        );
        let b = mr_fs_ntfs::parse_boot(&s).unwrap();
        let d = bi("ntfs_boot").decode(&s, &Validity::trusted());
        assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
        assert_eq!(
            d.u64("bytes_per_sector"),
            Some(u64::from(b.bytes_per_sector))
        );
        assert_eq!(
            d.u64("sectors_per_cluster"),
            Some(u64::from(b.sectors_per_cluster))
        );
        assert_eq!(d.u64("cluster_size"), Some(u64::from(b.cluster_size)));
        assert_eq!(d.u64("total_sectors"), Some(b.total_sectors));
        assert_eq!(d.u64("mft_lcn"), Some(b.mft_lcn));
        assert_eq!(d.u64("mftmirr_lcn"), Some(b.mftmirr_lcn));
        assert_eq!(d.u64("mft_record_size"), Some(u64::from(b.mft_record_size)));
        assert_eq!(
            d.u64("index_record_size"),
            Some(u64::from(b.index_record_size))
        );
        assert_eq!(d.u64("serial"), Some(b.serial));
    }
}

#[test]
fn ntfs_file_record_matches_mr_fs_ntfs() {
    let raw = testvol::rich_record();
    let rec = mr_fs_ntfs::FileRecord::parse(9, raw.clone(), 1024).unwrap();
    let h = rec.header();
    let d = bi("ntfs_file").decode(&raw, &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    assert_eq!(d.u64("sequence"), Some(u64::from(h.sequence)));
    assert_eq!(d.u64("flags"), Some(u64::from(h.flags)));
    assert_eq!(d.u64("attrs_offset"), Some(u64::from(h.attrs_offset)));
    assert_eq!(d.u64("bytes_in_use"), Some(u64::from(h.bytes_in_use)));
    assert_eq!(d.u64("bytes_allocated"), Some(u64::from(h.bytes_allocated)));
    assert_eq!(d.u64("record_number"), h.record_number.map(u64::from));
    assert_eq!(
        d.u64("update_sequence[0]"),
        Some(u64::from(h.update_sequence))
    );
    assert_eq!(d.u64("base_record.record"), Some(h.base_record.record));
    // Tipos y nombres de los atributos, más el marcador de fin.
    let expected: [(u64, &str); 4] = [(0x10, ""), (0x30, ""), (0x80, "ads"), (0x80, "")];
    assert_eq!(
        d.find("attributes").unwrap().kind,
        NodeKind::Array(expected.len() as u64 + 1)
    );
    for (i, (code, name)) in expected.iter().enumerate() {
        assert_eq!(d.u64(&format!("attributes[{i}].type")), Some(*code));
        let shown = d
            .find(&format!("attributes[{i}].name"))
            .and_then(|n| n.value.clone());
        assert_eq!(
            shown,
            (!name.is_empty()).then(|| Value::Text(name.to_string()))
        );
    }
    assert_eq!(d.u64("attributes[4].type"), Some(0xFFFF_FFFF));
    assert_eq!(d.u64("attributes[3].real_size"), Some(10000));
    assert_eq!(d.u64("attributes[3].initialized_size"), Some(9000));
    assert!(d.find("attributes[3].runs").is_some());

    let value = testvol::file_name(testvol::fref(5, 5), "informe ñ.txt", 1, 0x20, 1234);
    let raw = testvol::record(30, 2, 1, &[testvol::resident(0x30, "", &value)], 1024);
    let f = mr_fs_ntfs::values::FileName::parse(&value).unwrap();
    let d = bi("ntfs_file").decode(&raw, &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    let v = "attributes[0].value";
    assert_eq!(d.u64(&format!("{v}.parent.record")), Some(f.parent.record));
    assert_eq!(
        d.u64(&format!("{v}.parent.sequence")),
        Some(u64::from(f.parent.sequence))
    );
    assert_eq!(d.u64(&format!("{v}.real_size")), Some(f.data_size));
    assert_eq!(d.u64(&format!("{v}.created")), Some(f.times.created));
    assert_eq!(
        d.find(&format!("{v}.name")).unwrap().value,
        Some(Value::Text(f.name.clone()))
    );
    assert!(d
        .find(&format!("{v}.namespace"))
        .unwrap()
        .display
        .contains("Win32"));
}

#[test]
fn indx_block_matches_mr_fs_ntfs() {
    let entries = vec![
        testvol::named_entry(
            testvol::fref(40, 1),
            testvol::fref(5, 5),
            "alfa.txt",
            1,
            Some(3),
        ),
        testvol::named_entry(testvol::fref(41, 2), testvol::fref(5, 5), "beta", 3, None),
        testvol::index_entry(0, None, Some(7)),
    ];
    let mut raw = testvol::indx_block(12, &entries, 4096, true);
    let node = mr_fs_ntfs::index::parse_block(&mut raw.clone(), 12).unwrap();
    let d = bi("ntfs_indx").decode(&raw, &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    assert_eq!(d.fixups, FixupStatus::Applied { strides: 8 });
    assert_eq!(d.u64("vcn"), Some(12));
    assert_eq!(
        d.u64("node.entries_offset"),
        Some(u64::from(node.header.entries_offset))
    );
    assert_eq!(
        d.u64("node.index_length"),
        Some(u64::from(node.header.index_length))
    );
    assert_eq!(
        d.u64("node.allocated"),
        Some(u64::from(node.header.allocated))
    );
    assert_eq!(d.u64("node.flags"), Some(u64::from(node.header.flags)));
    assert_eq!(
        d.find("node.entries").unwrap().kind,
        NodeKind::Array(node.entries.len() as u64)
    );
    for (i, e) in node.entries.iter().enumerate() {
        let p = format!("node.entries[{i}]");
        assert_eq!(d.u64(&format!("{p}.file.record")), Some(e.reference.record));
        assert_eq!(d.u64(&format!("{p}.flags")), Some(u64::from(e.flags)));
        assert_eq!(d.u64(&format!("{p}.subnode_vcn")), e.subnode);
        let name = d
            .find(&format!("{p}.key.name"))
            .and_then(|n| n.value.clone());
        assert_eq!(
            name,
            e.key
                .as_ref()
                .map(|k| Value::Text(k.file_name.name.clone()))
        );
    }
    // Un sector ilegible a mitad del nodo no impide leer las entradas del primero.
    raw[0] = b'I';
    let d = bi("ntfs_indx").decode(&raw, &Validity::from_ranges([(1024, 512)]));
    assert_eq!(d.fixups, FixupStatus::Applied { strides: 8 });
    assert!(d.find("node.entries[0].key.name").is_some());
}

/// Sector de arranque FAT según fatgen103.
pub(crate) fn fat_sector(fat32: bool) -> Vec<u8> {
    let mut s = vec![0u8; 512];
    s[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    s[3..11].copy_from_slice(b"MSWIN4.1");
    s[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
    s[0x0D] = if fat32 { 8 } else { 4 };
    s[0x0E..0x10].copy_from_slice(&(if fat32 { 32u16 } else { 1 }).to_le_bytes());
    s[0x10] = 2;
    s[0x15] = 0xF8;
    s[0x1C..0x20].copy_from_slice(&2048u32.to_le_bytes());
    if fat32 {
        s[0x20..0x24].copy_from_slice(&1_048_576u32.to_le_bytes());
        s[0x24..0x28].copy_from_slice(&1021u32.to_le_bytes());
        s[0x2C..0x30].copy_from_slice(&2u32.to_le_bytes());
        s[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        s[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
        s[0x42] = 0x29;
        s[0x43..0x47].copy_from_slice(&0xCAFE_F00Du32.to_le_bytes());
        s[0x47..0x52].copy_from_slice(b"VOLUMEN    ");
        s[0x52..0x5A].copy_from_slice(b"FAT32   ");
    } else {
        s[0x11..0x13].copy_from_slice(&512u16.to_le_bytes());
        s[0x13..0x15].copy_from_slice(&40_000u16.to_le_bytes());
        s[0x16..0x18].copy_from_slice(&40u16.to_le_bytes());
        s[0x26] = 0x29;
        s[0x27..0x2B].copy_from_slice(&0x1234_ABCDu32.to_le_bytes());
        s[0x2B..0x36].copy_from_slice(b"NO NAME    ");
        s[0x36..0x3E].copy_from_slice(b"FAT16   ");
    }
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

#[test]
fn fat_boot_sectors_follow_fatgen103() {
    let d = bi("fat_boot").decode(&fat_sector(true), &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    assert_eq!(d.u64("sectors_per_fat32"), Some(1021));
    assert_eq!(d.u64("root_cluster"), Some(2));
    assert_eq!(d.u64("backup_boot_sector"), Some(6));
    assert_eq!(d.u64("volume_id"), Some(0xCAFE_F00D));
    assert_eq!(d.find("fs_type").unwrap().display, "\"FAT32   \"");
    assert_eq!(d.u64("hidden_sectors"), Some(2048));
    assert_eq!(d.u64("total_sectors"), Some(1_048_576));
    assert_eq!(d.u64("fat_bits"), Some(32));
    assert_eq!(d.u64("cluster_count"), Some((1_048_576 - 32 - 2042) / 8));
    let d = bi("fat_boot").decode(&fat_sector(false), &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    assert!(d.find("sectors_per_fat32").is_none());
    assert_eq!(d.u64("volume_id"), Some(0x1234_ABCD));
    assert_eq!(d.u64("root_dir_sectors"), Some(32));
    assert_eq!(d.u64("fat_bits"), Some(16));
    assert_eq!(d.find("drive_number").unwrap().offset, 0x24);
    assert_eq!(
        crate::special::classify_sector(&fat_sector(true)),
        Some(crate::SpecialKind::Fat32Boot)
    );
    assert_eq!(
        crate::special::classify_sector(&fat_sector(false)),
        Some(crate::SpecialKind::FatBoot)
    );
}

/// Sector de arranque exFAT (especificación de Microsoft, §3.1).
pub(crate) fn exfat_sector() -> Vec<u8> {
    let mut s = vec![0u8; 512];
    s[..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
    s[3..11].copy_from_slice(b"EXFAT   ");
    s[64..72].copy_from_slice(&2048u64.to_le_bytes());
    s[72..80].copy_from_slice(&204_800u64.to_le_bytes());
    s[80..84].copy_from_slice(&128u32.to_le_bytes());
    s[84..88].copy_from_slice(&64u32.to_le_bytes());
    s[88..92].copy_from_slice(&256u32.to_le_bytes());
    s[92..96].copy_from_slice(&3000u32.to_le_bytes());
    s[96..100].copy_from_slice(&4u32.to_le_bytes());
    s[100..104].copy_from_slice(&0x0BAD_CAFEu32.to_le_bytes());
    s[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
    s[106..108].copy_from_slice(&2u16.to_le_bytes());
    s[108] = 9;
    s[109] = 6;
    s[110] = 1;
    s[111] = 0x80;
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

#[test]
fn exfat_boot_follows_the_specification() {
    let d = bi("exfat_boot").decode(&exfat_sector(), &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    assert_eq!(d.u64("partition_offset"), Some(2048));
    assert_eq!(d.u64("volume_length"), Some(204_800));
    assert_eq!(d.u64("cluster_count"), Some(3000));
    assert_eq!(d.u64("root_directory_cluster"), Some(4));
    assert_eq!(d.u64("bytes_per_sector"), Some(512));
    assert_eq!(d.u64("sectors_per_cluster"), Some(64));
    assert!(d.find("volume_flags").unwrap().display.contains("sucio"));
    let mut bad = exfat_sector();
    bad[108] = 20;
    let d = bi("exfat_boot").decode(&bad, &Validity::trusted());
    assert!(d.complete);
    assert_eq!(d.failed_checks(), 2);
    assert!(d.find("bytes_per_sector").is_none());
}

#[test]
fn fat_directory_entries() {
    let mut b = vec![0u8; 128];
    let units: Vec<u16> = "Informe.txt".encode_utf16().chain([0, 0xFFFF]).collect();
    b[0] = 0x41;
    let slots = (1..11)
        .step_by(2)
        .chain((14..26).step_by(2))
        .chain((28..32).step_by(2));
    for (k, pos) in slots.enumerate() {
        b[pos..pos + 2].copy_from_slice(&units[k].to_le_bytes());
    }
    b[11] = 0x0F;
    b[13] = 0x5C;
    b[32..43].copy_from_slice(b"INFORME TXT");
    b[43] = 0x20;
    b[32 + 20..32 + 22].copy_from_slice(&1u16.to_le_bytes());
    b[32 + 22..32 + 24].copy_from_slice(&0x6A2Fu16.to_le_bytes());
    b[32 + 24..32 + 26].copy_from_slice(&0x5A41u16.to_le_bytes());
    b[32 + 26..32 + 28].copy_from_slice(&5u16.to_le_bytes());
    b[32 + 28..32 + 32].copy_from_slice(&4321u32.to_le_bytes());
    b[64..75].copy_from_slice(b"\xE5LD     TXT");
    let d = bi("fat_dir").decode(&b, &Validity::trusted());
    assert!(d.complete, "{:?}", d.issues);
    assert_eq!(d.find("entries").unwrap().kind, NodeKind::Array(4));
    assert_eq!(
        d.find("entries[0].name1").unwrap().value,
        Some(Value::Text("Infor".into()))
    );
    assert_eq!(
        d.find("entries[0].name2").unwrap().value,
        Some(Value::Text("me.txt".into()))
    );
    assert!(d
        .find("entries[0].order")
        .unwrap()
        .display
        .contains("última"));
    assert_eq!(d.find("entries[1].name").unwrap().display, "\"INFORME \"");
    assert_eq!(d.u64("entries[1].first_cluster"), Some(0x1_0005));
    assert_eq!(d.u64("entries[1].file_size"), Some(4321));
    assert_eq!(
        d.find("entries[1].modified_date").unwrap().display,
        "2025-02-01"
    );
    assert_eq!(d.u64("entries[2].deleted"), Some(1));
    assert_eq!(d.u64("entries[3].free"), Some(1));
}

// ---- Fuzzing determinista ----

pub(crate) fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut s = seed;
    move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    }
}

const TOKENS: [&str; 40] = [
    "root", "struct", "enum", "flags", "if", "else", "at", "size", "check", "let", "expect", "hex",
    "until", "length", "fixups", "ntfs", "{", "}", "[", "]", "(", ")", ":", "=", "==", "*", "-",
    "<<", "&&", ".", "\"t\"", "0x10", "7", "u8", "u32", "bytes", "utf16", "a", "$pos", "#c\n",
];

#[test]
fn parser_fuzz_never_panics() {
    let mut r = rng(0x5EED_0001);
    let sources: Vec<&str> = BUILTINS.iter().map(|b| b.source).collect();
    let mut parsed = 0;
    for it in 0..6000u32 {
        let text: String = if it.is_multiple_of(3) {
            (0..(r() % 200))
                .map(|_| TOKENS[(r() % TOKENS.len() as u64) as usize])
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            let mut b: Vec<char> = sources[(r() % sources.len() as u64) as usize]
                .chars()
                .collect();
            for _ in 0..1 + r() % 6 {
                if b.is_empty() {
                    break;
                }
                let p = (r() % b.len() as u64) as usize;
                match r() % 4 {
                    0 => {
                        b.remove(p);
                    }
                    1 => b.insert(p, char::from(b"{}[]():=*#\"x1-"[(r() % 14) as usize])),
                    2 => b[p] = char::from(b"{}[]():=*#\"0x1"[(r() % 14) as usize]),
                    _ => {
                        let q = (p + (r() % 50) as usize).min(b.len());
                        b.drain(p..q);
                    }
                }
            }
            b.into_iter().collect()
        };
        match Template::parse(&text) {
            Ok(t) => {
                parsed += 1;
                let buf: Vec<u8> = (0..(r() % 2048)).map(|_| r() as u8).collect();
                let d = t.decode(&buf, &Validity::from_ranges([(r() % 2048, r() % 600)]));
                assert!(d.nodes.len() <= Limits::default().max_nodes);
            }
            Err(e) => assert!(e.line >= 1 && e.column >= 1),
        }
    }
    assert!(parsed > 100, "{parsed}");
}

#[test]
fn decode_fuzz_on_builtins_is_bounded() {
    let mut r = rng(0xDEC0_DE00);
    let templates: Vec<Template> = BUILTINS.iter().map(|b| bi(b.id)).collect();
    let seeds = [
        mbr_sector(),
        gpt_header(),
        exfat_sector(),
        fat_sector(true),
        testvol::rich_record(),
        testvol::indx_block(1, &[testvol::index_entry(0, None, None)], 4096, false),
    ];
    for _ in 0..4000 {
        let mut buf = seeds[(r() % seeds.len() as u64) as usize].clone();
        for _ in 0..r() % 16 {
            let p = (r() % buf.len() as u64) as usize;
            buf[p] = r() as u8;
        }
        if r().is_multiple_of(4) {
            buf.truncate((r() % buf.len() as u64) as usize);
        }
        let trust = if r().is_multiple_of(3) {
            Validity::from_ranges([(r() % 1024, r() % 1024)])
        } else {
            Validity::trusted()
        };
        let t = &templates[(r() % templates.len() as u64) as usize];
        let d = t.decode(&buf, &trust);
        assert!(d.nodes.len() <= Limits::default().max_nodes);
        for n in &d.nodes {
            if n.value == Some(Value::Untrusted) {
                assert!(!n.trusted);
            }
            if n.kind == NodeKind::Field {
                assert!(n.offset + n.size <= buf.len() as u64);
                assert_eq!(n.trusted, trust.is_trusted(n.offset, n.size));
            }
        }
    }
}

#[test]
fn documented_example_parses_and_decodes() {
    let doc = include_str!("../../../../docs/formatos/plantillas-hex.md");
    let start = doc.find("### Ejemplo").unwrap();
    let block = &doc[start..];
    let code = block.split("```").nth(1).unwrap();
    let t = Template::parse(code).unwrap();
    assert_eq!(t.default_length(), Some(512));
    let mut s = vec![0u8; 512];
    s[0x1BE] = 0x80;
    s[0x1BE + 4] = 0x07;
    s[0x1BE + 8..0x1BE + 12].copy_from_slice(&2048u32.to_le_bytes());
    s[0x1BE + 12..0x1BE + 16].copy_from_slice(&100u32.to_le_bytes());
    s[510] = 0x55;
    s[511] = 0xAA;
    let d = t.decode(&s, &Validity::trusted());
    assert!(d.complete && d.failed_checks() == 0, "{:?}", d.issues);
    assert_eq!(d.u64("partitions[0].lba_start"), Some(2048));
    assert_eq!(d.u64("usadas"), Some(1));
    assert!(d
        .find("partitions[0].type")
        .unwrap()
        .display
        .contains("NTFS"));
}
