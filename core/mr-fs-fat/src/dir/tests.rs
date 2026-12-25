//! Pruebas de las ranuras de directorio con entradas escritas a mano.

use super::*;
use crate::names::lfn_checksum;

fn short(name: &[u8; 11], attr: u8, cluster: u16, size: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(name);
    e[11] = attr;
    e[26..28].copy_from_slice(&cluster.to_le_bytes());
    e[28..32].copy_from_slice(&size.to_le_bytes());
    e
}

/// Entradas largas (orden de disco) de `name` para el nombre corto `sn`.
fn longs(name: &str, sn: &[u8; 11]) -> Vec<[u8; 32]> {
    let u: Vec<u16> = name.encode_utf16().collect();
    let n = u.len().div_ceil(13);
    let pos = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    (1..=n)
        .rev()
        .map(|k| {
            let mut e = [0u8; 32];
            e[0] = k as u8 | if k == n { 0x40 } else { 0 };
            e[11] = 0x0F;
            e[13] = lfn_checksum(sn);
            for (i, &p) in pos.iter().enumerate() {
                let j = (k - 1) * 13 + i;
                let v = if j < u.len() {
                    u[j]
                } else if j == u.len() {
                    0
                } else {
                    0xFFFF
                };
                e[p..p + 2].copy_from_slice(&v.to_le_bytes());
            }
            e
        })
        .collect()
}

fn slots(entries: &[[u8; 32]]) -> Vec<Slot> {
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| Slot {
            offset: i as u64 * 32,
            bytes: Some(*e),
            lba: None,
        })
        .collect()
}

#[test]
fn live_and_deleted_long_names() {
    let sn = *b"LARGON~1TXT";
    let mut v = longs("un nombre largo.txt", &sn);
    v.push(short(&sn, 0x20, 5, 10));
    // El mismo, borrado.
    let mut d: Vec<[u8; 32]> = v.clone();
    for e in &mut d {
        e[0] = 0xE5;
    }
    v.extend(d);
    v.push([0u8; 32]);
    v.push(short(b"NOSEVE  TXT", 0x20, 9, 1));
    let p = parse_slots(&slots(&v), OemCodePage::Cp850, false, false);
    assert!(p.end_seen);
    assert!(p.issues.is_empty(), "{:?}", p.issues);
    assert_eq!(p.entries.len(), 2);
    assert_eq!(p.entries[0].name, "un nombre largo.txt");
    assert!(!p.entries[0].deleted);
    let del = &p.entries[1];
    assert!(del.deleted && del.first_char_recovered);
    assert_eq!(del.name, "un nombre largo.txt");
    assert_eq!(del.short_name, "LARGON~1.TXT");
    assert_eq!(del.slot, 5);
}

#[test]
fn unreadable_slots_cut_long_names_and_are_reported() {
    let sn = *b"LARGON~1TXT";
    let mut v = longs("un nombre largo que ocupa dos.txt", &sn);
    v.push(short(&sn, 0x20, 5, 10));
    let mut s = slots(&v);
    s[1].bytes = None;
    s[1].lba = Some(77);
    let p = parse_slots(&s, OemCodePage::Cp850, false, false);
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.entries[0].name, "LARGON~1.TXT");
    assert!(p.issues.contains(&SlotIssue::Unreadable {
        slot: 1,
        count: 1,
        lba: Some(77)
    }));
    assert!(p.issues.iter().any(|i| i.code() == "lfn_interrupted"));
}

#[test]
fn invalid_entries_labels_and_dots() {
    let v = [
        short(b".          ", 0x10, 7, 0),
        short(b"..         ", 0x10, 0, 0),
        short(b"MI DISCO   ", 0x08, 0, 0),
        short(b"BAD*NAMETXT", 0x20, 3, 1),
        short(b"RESERV  BIN", 0xC0, 3, 1),
        short(b"DIR        ", 0x10, 3, 512),
    ];
    let p = parse_slots(&slots(&v), OemCodePage::Cp850, true, false);
    assert_eq!(p.dots.len(), 2);
    assert_eq!(p.label.as_deref(), Some("MI DISCO"));
    assert_eq!(p.entries.len(), 1);
    assert!(p.entries[0].is_dir());
    let codes: Vec<&str> = p.issues.iter().map(|i| i.code()).collect();
    assert_eq!(
        codes,
        ["invalid_entry", "invalid_entry", "directory_with_size"]
    );
    // Malformada: tipo distinto de 0.
    let sn = *b"FOO     TXT";
    let mut v = longs("foo largo.txt", &sn);
    v[0][12] = 1;
    v.push(short(&sn, 0x20, 2, 1));
    let p = parse_slots(&slots(&v), OemCodePage::Cp850, false, false);
    assert_eq!(p.entries[0].lfn_issue, Some(LfnIssue::Malformed));
    assert!(plausible_slot(&v[1]));
    assert!(!plausible_slot(&short(b"BAD*NAMETXT", 0x20, 3, 1)));
}

#[test]
fn short_names_with_embedded_spaces_are_listed() {
    let mut del = short(b"XP ROOT  SF", 0x20, 4, 1);
    del[0] = 0xE5;
    let v = [short(b"EA DATA  SF", 0x26, 3, 1), del];
    let p = parse_slots(&slots(&v), OemCodePage::Cp850, true, false);
    let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["EA DATA. SF", "_P ROOT. SF"]);
    assert!(p.issues.is_empty(), "{:?}", p.issues);
}
