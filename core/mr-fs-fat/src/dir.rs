//! Entradas de directorio: nombres cortos, conjuntos de nombre largo (LFN) con su suma, borrados y
//! marcas de tiempo (fatgen103, *FAT Directory Structure* y *FAT Long Directory Entries*; reglas en
//! `INV-04-fat.md` §8.7).
//!
//! El contenido de un directorio llega como una secuencia de **ranuras** de 32 bytes, cada una con
//! su posición en el volumen y si es fiable. Una ranura no fiable (sector ilegible, saltado o fuera
//! del origen) **nunca** se interpreta: corta el conjunto de nombre largo en curso y se informa.
//!
//! - Vivas: una entrada corta válida; si la preceden entradas largas completas (ordinales
//!   N | 0x40, N − 1, ..., 1, misma suma, tipo 0, clúster 0) cuya suma coincide con el nombre corto,
//!   el nombre largo es suyo; si no, se informa el problema y se usa el nombre corto.
//! - Borradas (0xE5): las entradas largas borradas inmediatamente anteriores con la misma suma se
//!   toman en orden inverso (los ordinales se perdieron); el primer byte del nombre corto se recupera
//!   con la suma si es un carácter válido. Sin nombre largo, el primer carácter se presenta como `_`
//!   y se marca como desconocido.
//! - 0x00 termina el directorio (lo que sigue no se interpreta).

use std::fmt;

use crate::names::{
    lfn_checksum, recover_first_byte, short_char_ok, short_display, short_name_listable,
    short_name_ok, OemCodePage, TimeField,
};

/// Bytes de una entrada.
pub const ENTRY_SIZE: usize = 32;
/// Máximo de entradas de un directorio (fatgen103: 65 536 entradas, 2 MiB).
pub const MAX_DIR_ENTRIES: usize = 65536;
/// Máximo de entradas de un nombre largo (255 caracteres).
pub const MAX_LFN_ENTRIES: usize = 20;
/// Máximo de problemas de ranura que guarda un listado (los recuentos de [`SlotCounts`] son exactos).
pub const MAX_SLOT_ISSUES: usize = 1000;
/// Carácter con que se presenta el primer carácter desconocido de un nombre corto borrado.
pub const UNKNOWN_FIRST_CHAR: char = '_';

pub const ATTR_READ_ONLY: u8 = 0x01;
pub const ATTR_HIDDEN: u8 = 0x02;
pub const ATTR_SYSTEM: u8 = 0x04;
pub const ATTR_VOLUME_ID: u8 = 0x08;
pub const ATTR_DIRECTORY: u8 = 0x10;
pub const ATTR_ARCHIVE: u8 = 0x20;
pub const ATTR_LONG_NAME: u8 = 0x0F;

/// Una ranura de 32 bytes con su posición en el volumen.
#[derive(Debug, Clone)]
pub struct Slot {
    /// Desplazamiento en bytes desde el inicio del volumen.
    pub offset: u64,
    /// `None` si la ranura no es fiable (no se interpreta).
    pub bytes: Option<[u8; ENTRY_SIZE]>,
    /// LBA del primer sector no fiable que la toca (si no es fiable y está dentro del origen).
    pub lba: Option<u64>,
}

/// Problema con un nombre largo (el fichero se lista con su nombre corto).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfnIssue {
    /// Suma distinta del nombre corto que sigue.
    Checksum,
    /// Ordinales fuera de orden o incompletos.
    Order,
    /// Tipo, clúster, terminador o relleno incorrectos.
    Malformed,
    /// Entradas largas sin entrada corta detrás.
    Orphan,
    /// Una ranura no fiable cortó el conjunto.
    Interrupted,
}

impl LfnIssue {
    pub fn code(self) -> &'static str {
        match self {
            LfnIssue::Checksum => "lfn_checksum",
            LfnIssue::Order => "lfn_order",
            LfnIssue::Malformed => "lfn_malformed",
            LfnIssue::Orphan => "lfn_orphan",
            LfnIssue::Interrupted => "lfn_interrupted",
        }
    }
}

impl fmt::Display for LfnIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LfnIssue::Checksum => "la suma del nombre largo no coincide con el nombre corto",
            LfnIssue::Order => "entradas de nombre largo fuera de orden o incompletas",
            LfnIssue::Malformed => "entrada de nombre largo mal formada",
            LfnIssue::Orphan => "entradas de nombre largo sin entrada corta",
            LfnIssue::Interrupted => "nombre largo interrumpido por una ranura ilegible",
        })
    }
}

/// De dónde sale el nombre presentado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameSource {
    Long,
    Short,
}

/// Entrada de directorio interpretada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Nombre presentado: el largo si es válido, si no el corto.
    pub name: String,
    pub name_source: NameSource,
    /// Nombre corto (`NOMBRE.EXT`) con las marcas de minúsculas aplicadas.
    pub short_name: String,
    /// Nombre largo en UTF-16 tal como está (sin el terminador), si es válido.
    pub long_name_units: Option<Vec<u16>>,
    /// Los 11 bytes del nombre corto tal como están (borrados: con 0xE5 en el primero).
    pub short_raw: [u8; 11],
    /// Borrada: primer carácter recuperado con la suma del nombre largo.
    pub first_char_recovered: bool,
    /// Borrada sin nombre largo: el primer carácter es desconocido (se presenta como `_`).
    pub first_char_unknown: bool,
    pub attributes: u8,
    pub nt_flags: u8,
    pub first_cluster: u32,
    pub size: u32,
    pub created: TimeField,
    pub modified: TimeField,
    /// Solo fecha.
    pub accessed: TimeField,
    pub deleted: bool,
    /// Byte del volumen de la entrada corta.
    pub offset: u64,
    /// Ranura (índice) de la entrada corta dentro del directorio.
    pub slot: u32,
    /// Problema con el nombre largo, si lo hubo.
    pub lfn_issue: Option<LfnIssue>,
    /// Está dentro de un directorio borrado (aunque su entrada no lleve 0xE5, su cadena se liberó
    /// con la del directorio: se trata como borrada al leerla).
    pub in_deleted_dir: bool,
}

impl DirEntry {
    pub fn is_dir(&self) -> bool {
        self.attributes & ATTR_DIRECTORY != 0
    }

    /// Borrada o dentro de un directorio borrado: su cadena ya no está en la FAT.
    pub fn is_deleted(&self) -> bool {
        self.deleted || self.in_deleted_dir
    }

    /// Letras de atributos `RHSA` y `D` (guion si no está).
    pub fn attr_string(&self) -> String {
        let a = self.attributes;
        [
            (ATTR_DIRECTORY, 'D'),
            (ATTR_READ_ONLY, 'R'),
            (ATTR_HIDDEN, 'H'),
            (ATTR_SYSTEM, 'S'),
            (ATTR_ARCHIVE, 'A'),
        ]
        .iter()
        .map(|&(bit, c)| if a & bit != 0 { c } else { '-' })
        .collect()
    }
}

/// Entrada `.` o `..`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DotEntry {
    pub slot: u32,
    pub dotdot: bool,
    pub first_cluster: u32,
    pub is_dir: bool,
}

/// Problema de una ranura concreta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotIssue {
    /// `count` ranuras seguidas no fiables del mismo sector (no se interpretan).
    Unreadable {
        slot: u32,
        count: u32,
        lba: Option<u64>,
    },
    /// `count` entradas vivas seguidas no válidas por lo mismo (nombre o atributos imposibles): no se
    /// listan.
    InvalidEntry {
        slot: u32,
        count: u32,
        reason: &'static str,
    },
    /// Problema con un nombre largo.
    Lfn { slot: u32, issue: LfnIssue },
    /// Directorio con tamaño distinto de cero (fatgen103 exige 0): se lista igualmente.
    DirectoryWithSize { slot: u32, size: u32 },
    /// Fecha u hora fuera de rango: se presenta sin ella.
    InvalidTime { slot: u32 },
}

impl SlotIssue {
    /// `true` si por este problema faltan entradas en el listado.
    pub fn loses_entries(&self) -> bool {
        matches!(
            self,
            SlotIssue::Unreadable { .. } | SlotIssue::InvalidEntry { .. }
        )
    }

    pub fn code(&self) -> &'static str {
        match self {
            SlotIssue::Unreadable { .. } => "slot_unreadable",
            SlotIssue::InvalidEntry { .. } => "invalid_entry",
            SlotIssue::Lfn { issue, .. } => issue.code(),
            SlotIssue::DirectoryWithSize { .. } => "directory_with_size",
            SlotIssue::InvalidTime { .. } => "invalid_time",
        }
    }
}

impl fmt::Display for SlotIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlotIssue::Unreadable { slot, count, lba } => {
                write_slots(f, *slot, *count)?;
                match lba {
                    Some(l) => write!(f, ": ilegible (LBA {l}): no se interpreta"),
                    None => write!(f, ": fuera del origen: no se interpreta"),
                }
            }
            SlotIssue::InvalidEntry {
                slot,
                count,
                reason,
            } => {
                write_slots(f, *slot, *count)?;
                write!(f, ": entrada no válida ({reason}): no se lista")
            }
            SlotIssue::Lfn { slot, issue } => write!(f, "ranura {slot}: {issue}"),
            SlotIssue::DirectoryWithSize { slot, size } => {
                write!(f, "ranura {slot}: directorio con tamaño {size}")
            }
            SlotIssue::InvalidTime { slot } => {
                write!(f, "ranura {slot}: fecha u hora fuera de rango")
            }
        }
    }
}

fn write_slots(f: &mut fmt::Formatter<'_>, slot: u32, count: u32) -> fmt::Result {
    if count > 1 {
        write!(f, "ranuras {slot} a {}", slot + count - 1)
    } else {
        write!(f, "ranura {slot}")
    }
}

/// Recuentos exactos de los problemas de ranura de un listado.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SlotCounts {
    /// Ranuras no fiables.
    pub unreadable: u64,
    /// Entradas vivas no válidas (no listadas).
    pub invalid: u64,
    /// Problemas que no se guardaron por el límite [`MAX_SLOT_ISSUES`].
    pub omitted: u64,
}

impl SlotCounts {
    /// Ranuras cuyo contenido no se listó.
    pub fn lost(&self) -> u64 {
        self.unreadable + self.invalid
    }
}

/// Resultado de interpretar las ranuras de un directorio.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub entries: Vec<DirEntry>,
    /// Etiqueta de volumen (entrada con el atributo 0x08 en la raíz).
    pub label: Option<String>,
    pub dots: Vec<DotEntry>,
    /// Como mucho [`MAX_SLOT_ISSUES`]; los iguales y seguidos van agrupados.
    pub issues: Vec<SlotIssue>,
    pub counts: SlotCounts,
    /// Se encontró la entrada 0x00 de fin de directorio.
    pub end_seen: bool,
    /// Ranuras interpretadas (hasta el fin o el final de los datos).
    pub slots_used: u32,
}

impl Parsed {
    /// Guarda un problema agrupándolo con el anterior si es el mismo en la ranura siguiente.
    fn issue(&mut self, new: SlotIssue) {
        match new {
            SlotIssue::Unreadable { .. } => self.counts.unreadable += 1,
            SlotIssue::InvalidEntry { .. } => self.counts.invalid += 1,
            _ => {}
        }
        match (self.issues.last_mut(), &new) {
            (
                Some(SlotIssue::Unreadable { slot, count, lba }),
                SlotIssue::Unreadable {
                    slot: s, lba: l, ..
                },
            ) if *slot + *count == *s && lba == l => {
                *count += 1;
                return;
            }
            (
                Some(SlotIssue::InvalidEntry {
                    slot,
                    count,
                    reason,
                }),
                SlotIssue::InvalidEntry {
                    slot: s, reason: r, ..
                },
            ) if *slot + *count == *s && reason == r => {
                *count += 1;
                return;
            }
            _ => {}
        }
        if self.issues.len() < MAX_SLOT_ISSUES {
            self.issues.push(new);
        } else {
            self.counts.omitted += 1;
        }
    }
}

/// Entrada larga pendiente.
#[derive(Debug, Clone, Copy)]
struct LongPart {
    slot: u32,
    ord: u8,
    checksum: u8,
    chars: [u16; 13],
    malformed: bool,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn long_part(slot: u32, b: &[u8; ENTRY_SIZE]) -> LongPart {
    let mut chars = [0u16; 13];
    let positions = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    for (i, &p) in positions.iter().enumerate() {
        chars[i] = le16(b, p);
    }
    LongPart {
        slot,
        ord: b[0],
        checksum: b[13],
        chars,
        malformed: b[12] != 0 || le16(b, 26) != 0,
    }
}

/// Une los caracteres de las partes (en orden lógico 1..N) y comprueba terminador y relleno.
fn join_long(parts: &[LongPart]) -> Option<Vec<u16>> {
    let mut all: Vec<u16> = Vec::with_capacity(parts.len() * 13);
    for p in parts {
        all.extend_from_slice(&p.chars);
    }
    let len = all.len();
    let end = all.iter().position(|&u| u == 0).unwrap_or(len);
    if end == 0 {
        return None;
    }
    // El terminador solo puede estar en la última parte, seguido solo de relleno 0xFFFF. Sin
    // terminador, el nombre llena exactamente las partes.
    if end < len && (end + 13 < len || !all[end + 1..].iter().all(|&u| u == 0xFFFF)) {
        return None;
    }
    let name = all[..end].to_vec();
    if name.contains(&0xFFFF) {
        return None;
    }
    Some(name)
}

/// Estado del conjunto de nombre largo en curso.
#[derive(Debug, Default)]
struct Pending {
    parts: Vec<LongPart>,
    deleted: bool,
    /// Un problema ya detectado (se informa al cerrar el conjunto).
    broken: Option<LfnIssue>,
}

impl Pending {
    fn clear(&mut self) {
        self.parts.clear();
        self.deleted = false;
        self.broken = None;
    }
}

/// Interpreta las ranuras de un directorio. `fat32` dice si las entradas tienen palabra alta del
/// clúster (ver [`first_cluster`]).
pub fn parse_slots(slots: &[Slot], cp: OemCodePage, is_root: bool, fat32: bool) -> Parsed {
    let mut out = Parsed::default();
    let mut pending = Pending::default();
    for (i, slot) in slots.iter().enumerate().take(MAX_DIR_ENTRIES) {
        let idx = i as u32;
        out.slots_used = idx + 1;
        let Some(b) = slot.bytes else {
            if !pending.parts.is_empty() && !pending.deleted {
                out.issue(SlotIssue::Lfn {
                    slot: pending.parts[0].slot,
                    issue: LfnIssue::Interrupted,
                });
            }
            pending.clear();
            out.issue(SlotIssue::Unreadable {
                slot: idx,
                count: 1,
                lba: slot.lba,
            });
            continue;
        };
        if b[0] == 0x00 {
            out.end_seen = true;
            break;
        }
        let deleted = b[0] == 0xE5;
        if b[11] & 0x3F == ATTR_LONG_NAME {
            let part = long_part(idx, &b);
            if deleted {
                if !pending.deleted
                    || pending
                        .parts
                        .last()
                        .is_some_and(|p| p.checksum != part.checksum)
                {
                    report_orphan(&mut out, &pending);
                    pending.clear();
                    pending.deleted = true;
                }
                if pending.parts.len() >= MAX_LFN_ENTRIES {
                    pending.broken = Some(LfnIssue::Order);
                }
                pending.parts.push(part);
                continue;
            }
            if part.ord & 0x40 != 0 {
                report_orphan(&mut out, &pending);
                pending.clear();
                let n = part.ord & 0x3F;
                if n == 0 || usize::from(n) > MAX_LFN_ENTRIES {
                    pending.broken = Some(LfnIssue::Order);
                }
                pending.parts.push(part);
                continue;
            }
            // Continuación de un conjunto vivo.
            match pending.parts.last() {
                Some(last)
                    if !pending.deleted
                        && last.checksum == part.checksum
                        && (last.ord & 0x3F) == part.ord + 1 =>
                {
                    pending.parts.push(part);
                }
                _ => {
                    report_orphan(&mut out, &pending);
                    pending.clear();
                    out.issue(SlotIssue::Lfn {
                        slot: idx,
                        issue: LfnIssue::Order,
                    });
                }
            }
            continue;
        }
        // Entrada corta.
        let mut raw = [0u8; 11];
        raw.copy_from_slice(&b[..11]);
        let attr = b[11];
        if !deleted && (raw == *b".          " || raw == *b"..         ") {
            out.dots.push(DotEntry {
                slot: idx,
                dotdot: raw[1] == b'.',
                first_cluster: first_cluster(&b, fat32),
                is_dir: attr & ATTR_DIRECTORY != 0,
            });
            report_orphan(&mut out, &pending);
            pending.clear();
            continue;
        }
        if attr & ATTR_VOLUME_ID != 0 && attr & 0xC0 == 0 {
            if !deleted && is_root && out.label.is_none() && raw.iter().all(|&b| short_char_ok(b)) {
                let text: String = raw.iter().map(|&b| cp.decode_byte(b)).collect();
                out.label = Some(text.trim_end().to_string());
            }
            report_orphan(&mut out, &pending);
            pending.clear();
            continue;
        }
        if attr & 0xC0 != 0 || !short_name_listable(&raw, deleted) {
            if !deleted {
                out.issue(SlotIssue::InvalidEntry {
                    slot: idx,
                    count: 1,
                    reason: if attr & 0xC0 != 0 {
                        "atributos reservados"
                    } else {
                        "nombre corto no válido"
                    },
                });
            }
            report_orphan(&mut out, &pending);
            pending.clear();
            continue;
        }
        let entry = build_entry(
            idx,
            slot.offset,
            &b,
            raw,
            deleted,
            &pending,
            cp,
            fat32,
            &mut out,
        );
        pending.clear();
        out.entries.push(entry);
    }
    report_orphan(&mut out, &pending);
    out
}

fn report_orphan(out: &mut Parsed, pending: &Pending) {
    // Los restos de nombres largos borrados son habituales: no se informan.
    if let (Some(first), false) = (pending.parts.first(), pending.deleted) {
        out.issue(SlotIssue::Lfn {
            slot: first.slot,
            issue: pending.broken.unwrap_or(LfnIssue::Orphan),
        });
    }
}

/// Clúster inicial de una entrada corta. La palabra alta (byte 20) solo existe en FAT32: en FAT12/16
/// esos bytes tienen otros usos (OS/2 y Windows NT guardan ahí el identificador de los atributos
/// extendidos) y no se miran.
pub(crate) fn first_cluster(b: &[u8; ENTRY_SIZE], fat32: bool) -> u32 {
    let high = if fat32 { u32::from(le16(b, 20)) } else { 0 };
    (high << 16) | u32::from(le16(b, 26))
}

#[allow(clippy::too_many_arguments)]
fn build_entry(
    idx: u32,
    offset: u64,
    b: &[u8; ENTRY_SIZE],
    raw: [u8; 11],
    deleted: bool,
    pending: &Pending,
    cp: OemCodePage,
    fat32: bool,
    out: &mut Parsed,
) -> DirEntry {
    let mut long = None;
    let mut lfn_issue = None;
    let mut first_char_recovered = false;
    let mut first_char_unknown = false;
    let mut first: Option<char> = None;
    if !pending.parts.is_empty() && pending.deleted == deleted {
        let checksum = pending.parts[0].checksum;
        let consistent = pending.parts.iter().all(|p| p.checksum == checksum);
        let malformed = pending.parts.iter().any(|p| p.malformed);
        // Orden lógico 1..N: las partes están guardadas al revés.
        let logical: Vec<LongPart> = pending.parts.iter().rev().copied().collect();
        if deleted {
            let b0 = recover_first_byte(&raw, checksum);
            let byte_ok = short_char_ok(b0) && b0 != b' ' && b0 != 0xE5;
            if consistent && !malformed && byte_ok && pending.broken.is_none() {
                if let Some(units) = join_long(&logical) {
                    long = Some(units);
                    first_char_recovered = true;
                    first = Some(if b0 == 0x05 {
                        cp.decode_byte(0xE5)
                    } else {
                        cp.decode_byte(b0)
                    });
                }
            }
        } else {
            let n = pending.parts[0].ord & 0x3F;
            let complete = pending.parts.len() == usize::from(n)
                && logical.first().is_some_and(|p| p.ord & 0x3F == 1);
            let issue = if let Some(i) = pending.broken {
                Some(i)
            } else if malformed {
                Some(LfnIssue::Malformed)
            } else if !complete {
                Some(LfnIssue::Order)
            } else if !consistent || checksum != lfn_checksum(&raw) {
                Some(LfnIssue::Checksum)
            } else {
                None
            };
            match issue {
                None => match join_long(&logical) {
                    Some(units) => long = Some(units),
                    None => lfn_issue = Some(LfnIssue::Malformed),
                },
                Some(i) => lfn_issue = Some(i),
            }
            if let Some(i) = lfn_issue {
                out.issue(SlotIssue::Lfn {
                    slot: pending.parts[0].slot,
                    issue: i,
                });
            }
        }
    } else if !pending.parts.is_empty() && !pending.deleted {
        // Conjunto vivo seguido de una entrada borrada: huérfano.
        out.issue(SlotIssue::Lfn {
            slot: pending.parts[0].slot,
            issue: LfnIssue::Orphan,
        });
    }
    if deleted && first.is_none() {
        first_char_unknown = true;
        first = Some(UNKNOWN_FIRST_CHAR);
    }
    let nt_flags = b[12];
    let short_name = short_display(&raw, nt_flags, cp, first);
    let attributes = b[11];
    let size = u32::from_le_bytes([b[28], b[29], b[30], b[31]]);
    if attributes & ATTR_DIRECTORY != 0 && size != 0 && !deleted {
        out.issue(SlotIssue::DirectoryWithSize { slot: idx, size });
    }
    let created = TimeField::decode(le16(b, 16), le16(b, 14), b[13]);
    let modified = TimeField::decode(le16(b, 24), le16(b, 22), 0);
    let accessed = TimeField::decode(le16(b, 18), 0, 0);
    if !deleted
        && [created, modified, accessed]
            .iter()
            .any(|t| matches!(t, TimeField::Invalid { .. }))
    {
        out.issue(SlotIssue::InvalidTime { slot: idx });
    }
    let (name, name_source) = match &long {
        Some(u) => (String::from_utf16_lossy(u), NameSource::Long),
        None => (short_name.clone(), NameSource::Short),
    };
    DirEntry {
        name,
        name_source,
        short_name,
        long_name_units: long,
        short_raw: raw,
        first_char_recovered,
        first_char_unknown,
        attributes,
        nt_flags,
        first_cluster: first_cluster(b, fat32),
        size,
        created,
        modified,
        accessed,
        deleted,
        offset,
        slot: idx,
        lfn_issue,
        in_deleted_dir: false,
    }
}

/// `true` si una ranura parece una entrada de directorio (para seguir directorios sin cadena: no
/// valida nombres largos completos, solo la forma).
pub fn plausible_slot(b: &[u8; ENTRY_SIZE]) -> bool {
    if b[0] == 0x00 {
        return true;
    }
    if b[11] & 0x3F == ATTR_LONG_NAME {
        return b[12] == 0 && le16(b, 26) == 0;
    }
    let mut raw = [0u8; 11];
    raw.copy_from_slice(&b[..11]);
    if raw == *b".          " || raw == *b"..         " {
        return true;
    }
    b[11] & 0xC0 == 0 && short_name_ok(&raw, b[0] == 0xE5)
}

#[cfg(test)]
mod tests;
