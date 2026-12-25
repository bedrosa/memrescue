//! Nombres cortos (8.3 en la página de código OEM), suma de los nombres largos y marcas de tiempo.
//!
//! - Nombres cortos: 11 bytes (8 + 3, rellenos con espacios) en la página de código OEM. Por
//!   defecto se decodifican con la **850** (la de `mkfs.fat` y mtools; Europa occidental); elegir
//!   otra es FS-15 (aparte). Un 0x05 inicial significa 0xE5 (fatgen103, *FAT Directory Structure*).
//!   Las marcas de minúsculas de `DIR_NTRes` (bit 3 nombre, bit 4 extensión) se aplican al
//!   presentarlo.
//! - Suma del nombre largo (fatgen103, *FAT Long Directory Entries*) y recuperación del primer byte
//!   de un nombre corto borrado: la suma es una biyección del primer byte (INV-04 §3.6).
//! - Fechas y horas: hora local sin zona; una fecha 0 es «sin fecha».

use std::fmt;

/// Página de código OEM 850, bytes 0x80 a 0xFF (Unicode).
const CP850_HIGH: [u16; 128] = [
    0x00C7, 0x00FC, 0x00E9, 0x00E2, 0x00E4, 0x00E0, 0x00E5, 0x00E7, 0x00EA, 0x00EB, 0x00E8, 0x00EF,
    0x00EE, 0x00EC, 0x00C4, 0x00C5, 0x00C9, 0x00E6, 0x00C6, 0x00F4, 0x00F6, 0x00F2, 0x00FB, 0x00F9,
    0x00FF, 0x00D6, 0x00DC, 0x00F8, 0x00A3, 0x00D8, 0x00D7, 0x0192, 0x00E1, 0x00ED, 0x00F3, 0x00FA,
    0x00F1, 0x00D1, 0x00AA, 0x00BA, 0x00BF, 0x00AE, 0x00AC, 0x00BD, 0x00BC, 0x00A1, 0x00AB, 0x00BB,
    0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x00C1, 0x00C2, 0x00C0, 0x00A9, 0x2563, 0x2551, 0x2557,
    0x255D, 0x00A2, 0x00A5, 0x2510, 0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C, 0x00E3, 0x00C3,
    0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x00A4, 0x00F0, 0x00D0, 0x00CA, 0x00CB,
    0x00C8, 0x0131, 0x00CD, 0x00CE, 0x00CF, 0x2518, 0x250C, 0x2588, 0x2584, 0x00A6, 0x00CC, 0x2580,
    0x00D3, 0x00DF, 0x00D4, 0x00D2, 0x00F5, 0x00D5, 0x00B5, 0x00FE, 0x00DE, 0x00DA, 0x00DB, 0x00D9,
    0x00FD, 0x00DD, 0x00AF, 0x00B4, 0x00AD, 0x00B1, 0x2017, 0x00BE, 0x00B6, 0x00A7, 0x00F7, 0x00B8,
    0x00B0, 0x00A8, 0x00B7, 0x00B9, 0x00B3, 0x00B2, 0x25A0, 0x00A0,
];

/// Página de código con que se decodifican los nombres cortos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OemCodePage {
    /// IBM 850 (por defecto).
    #[default]
    Cp850,
}

impl OemCodePage {
    pub fn code(self) -> &'static str {
        match self {
            OemCodePage::Cp850 => "cp850",
        }
    }

    /// Carácter Unicode de un byte de la página de código.
    pub fn decode_byte(self, b: u8) -> char {
        match self {
            OemCodePage::Cp850 => {
                if b < 0x80 {
                    char::from(b)
                } else {
                    char::from_u32(u32::from(CP850_HIGH[usize::from(b - 0x80)]))
                        .unwrap_or('\u{FFFD}')
                }
            }
        }
    }
}

/// Bytes que no pueden aparecer en un nombre corto (además de los menores que 0x20).
const INVALID_SHORT: &[u8] = b"\"*+,./:;<=>?[\\]|";

/// `true` si `b` puede estar en un nombre corto (en cualquier posición salvo la regla del 0x05
/// inicial, que se comprueba aparte).
pub fn short_char_ok(b: u8) -> bool {
    b >= 0x20 && !INVALID_SHORT.contains(&b)
}

/// `true` si los 11 bytes pueden ser un nombre corto, sin mirar el primer byte si `skip_first`
/// (entradas borradas). fatgen103 solo prohíbe el espacio en el primer byte: hay volúmenes reales
/// con espacios internos (`EA DATA. SF`).
pub fn short_name_listable(raw: &[u8; 11], skip_first: bool) -> bool {
    (skip_first || raw[0] == 0x05 || (short_char_ok(raw[0]) && raw[0] != b' '))
        && raw[1..].iter().all(|&b| short_char_ok(b))
}

/// Como [`short_name_listable`] y además con los espacios solo como relleno final de cada parte:
/// regla estricta para decidir si unos bytes cualesquiera parecen un directorio.
pub fn short_name_ok(raw: &[u8; 11], skip_first: bool) -> bool {
    if !short_name_listable(raw, skip_first) {
        return false;
    }
    // Espacios solo al final de cada parte.
    let trailing = |part: &[u8]| {
        let used = part.iter().rposition(|&b| b != b' ').map_or(0, |p| p + 1);
        part[..used].iter().all(|&b| b != b' ')
    };
    trailing(&raw[1..8]) && trailing(&raw[8..11])
}

/// Nombre corto legible: `NOMBRE.EXT` (sin espacios de relleno), con las marcas de minúsculas de
/// `DIR_NTRes` y el 0x05 inicial como 0xE5. `first` sustituye al primer byte (borrados).
pub fn short_display(raw: &[u8; 11], nt_flags: u8, cp: OemCodePage, first: Option<char>) -> String {
    let lower_base = nt_flags & 0x08 != 0;
    let lower_ext = nt_flags & 0x10 != 0;
    let part = |bytes: &[u8], lower: bool, first_char: Option<char>| -> String {
        let used = bytes.iter().rposition(|&b| b != b' ').map_or(0, |p| p + 1);
        let mut s = String::new();
        for (i, &b) in bytes[..used].iter().enumerate() {
            let c = match (i, first_char) {
                (0, Some(c)) => c,
                _ => cp.decode_byte(b),
            };
            if lower && c.is_ascii_uppercase() {
                s.push(c.to_ascii_lowercase());
            } else {
                s.push(c);
            }
        }
        s
    };
    let first_char = match first {
        Some(c) => Some(c),
        None if raw[0] == 0x05 => Some(cp.decode_byte(0xE5)),
        None => None,
    };
    let base = part(&raw[..8], lower_base, first_char);
    let ext = part(&raw[8..], lower_ext, None);
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

/// Suma de los 11 bytes del nombre corto (fatgen103, *ChkSum*).
pub fn lfn_checksum(raw: &[u8; 11]) -> u8 {
    raw.iter().fold(0u8, |sum, &b| {
        ((sum & 1) << 7).wrapping_add(sum >> 1).wrapping_add(b)
    })
}

/// Primer byte del nombre corto con el que `raw[1..]` da la suma `checksum`. La suma es una
/// biyección del primer byte: siempre hay exactamente uno.
pub fn recover_first_byte(raw: &[u8; 11], checksum: u8) -> u8 {
    let mut probe = *raw;
    for b in 0..=255u8 {
        probe[0] = b;
        if lfn_checksum(&probe) == checksum {
            return b;
        }
    }
    // Inalcanzable (biyección), pero sin pánicos con datos del origen.
    raw[0]
}

/// Fecha y hora local de una entrada de directorio (sin zona horaria).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FatTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// Centésimas (0..=99), solo en la hora de creación.
    pub centis: u8,
}

/// Resultado de decodificar una marca de tiempo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeField {
    /// Fecha 0: el campo no se usa.
    Absent,
    Valid(FatTime),
    /// Campos fuera de rango (mes 0, minuto 60...): no se interpreta.
    Invalid {
        date: u16,
        time: u16,
    },
}

impl TimeField {
    pub fn valid(self) -> Option<FatTime> {
        match self {
            TimeField::Valid(t) => Some(t),
            _ => None,
        }
    }

    /// Decodifica fecha, hora y décimas (`tenths` en unidades de 10 ms, 0..=199).
    pub fn decode(date: u16, time: u16, tenths: u8) -> TimeField {
        if date == 0 {
            return TimeField::Absent;
        }
        let year = 1980 + (date >> 9);
        let month = ((date >> 5) & 0x0F) as u8;
        let day = (date & 0x1F) as u8;
        let hour = (time >> 11) as u8;
        let minute = ((time >> 5) & 0x3F) as u8;
        let second2 = (time & 0x1F) as u8;
        let ok = (1..=12).contains(&month)
            && (1..=31).contains(&day)
            && hour < 24
            && minute < 60
            && second2 < 30
            && tenths < 200;
        if !ok {
            return TimeField::Invalid { date, time };
        }
        TimeField::Valid(FatTime {
            year,
            month,
            day,
            hour,
            minute,
            second: second2 * 2 + tenths / 100,
            centis: tenths % 100,
        })
    }
}

impl fmt::Display for FatTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )?;
        if self.centis != 0 {
            write!(f, ".{:02}", self.centis)?;
        }
        Ok(())
    }
}

/// Plegado para comparar nombres sin distinguir mayúsculas.
pub fn fold(s: &str) -> String {
    s.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(s: &str) -> [u8; 11] {
        let mut r = [0u8; 11];
        r.copy_from_slice(s.as_bytes());
        r
    }

    #[test]
    fn short_names_decode_with_flags_and_codepage() {
        assert_eq!(
            short_display(&raw("README  TXT"), 0, OemCodePage::Cp850, None),
            "README.TXT"
        );
        assert_eq!(
            short_display(&raw("README  TXT"), 0x18, OemCodePage::Cp850, None),
            "readme.txt"
        );
        assert_eq!(
            short_display(&raw("MAKEFILE   "), 0, OemCodePage::Cp850, None),
            "MAKEFILE"
        );
        let mut r = raw("XANDU   BIN");
        r[1] = 0xA5; // Ñ en la 850
        r[0] = 0x05; // 0xE5 = Õ en la 850
        assert_eq!(short_display(&r, 0, OemCodePage::Cp850, None), "ÕÑNDU.BIN");
        assert_eq!(
            short_display(&raw("XILE    TXT"), 0, OemCodePage::Cp850, Some('_')),
            "_ILE.TXT"
        );
        assert!(short_name_ok(&raw("README  TXT"), false));
        assert!(!short_name_ok(&raw("READ ME TXT"), false));
        assert!(short_name_listable(&raw("READ ME TXT"), false));
        assert!(!short_name_listable(&raw(" READMETXT "), false));
        assert!(!short_name_ok(&raw("        TXT"), false));
        assert!(!short_name_ok(&raw("RE*DME  TXT"), false));
        let mut d = raw("README  TXT");
        d[0] = 0xE5;
        assert!(short_name_ok(&d, true));
        d[1] = b'?';
        assert!(!short_name_ok(&d, true));
    }

    #[test]
    fn checksum_matches_the_specification_and_recovers_the_first_byte() {
        // Valor calculado a mano con la fórmula de fatgen103.
        let r = raw("FOO     BAR");
        let mut sum: u8 = 0;
        for b in r {
            sum = (if sum & 1 != 0 { 0x80u8 } else { 0 })
                .wrapping_add(sum >> 1)
                .wrapping_add(b);
        }
        assert_eq!(lfn_checksum(&r), sum);
        // Biyección: cada primer byte da una suma distinta.
        let mut seen = [false; 256];
        let mut p = r;
        for b in 0..=255u8 {
            p[0] = b;
            let s = lfn_checksum(&p);
            assert!(!seen[usize::from(s)]);
            seen[usize::from(s)] = true;
        }
        let mut deleted = r;
        deleted[0] = 0xE5;
        assert_eq!(recover_first_byte(&deleted, sum), b'F');
    }

    #[test]
    fn timestamps_decode_and_reject_out_of_range_fields() {
        // 2024-02-29 13:45:58 y 199 décimas (1,99 s).
        let date = ((2024 - 1980) << 9) | (2 << 5) | 29;
        let time = (13 << 11) | (45 << 5) | 29;
        let t = TimeField::decode(date, time, 199).valid().unwrap();
        assert_eq!((t.year, t.month, t.day), (2024, 2, 29));
        assert_eq!((t.hour, t.minute, t.second, t.centis), (13, 45, 59, 99));
        assert_eq!(t.to_string(), "2024-02-29 13:45:59.99");
        assert_eq!(TimeField::decode(0, 0, 0), TimeField::Absent);
        assert!(matches!(
            TimeField::decode((44 << 9) | 29, 0, 0),
            TimeField::Invalid { .. }
        ));
        assert!(matches!(
            TimeField::decode(date, 24 << 11, 0),
            TimeField::Invalid { .. }
        ));
    }
}
