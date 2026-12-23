//! Fechas de ISO9660 (ECMA-119 8.4.26.1 y 9.1.5) y de Rock Ridge (RRIP 4.1.6).
//!
//! - **Registro de directorio** (7 bytes): años desde 1900, mes, día, hora, minuto, segundo y
//!   desplazamiento respecto a UTC en cuartos de hora (con signo, de -48 a +52).
//! - **Descriptor de volumen** (17 bytes): `AAAAMMDDhhmmsscc` en dígitos ASCII y el mismo
//!   desplazamiento. Todo `0` con desplazamiento 0 significa «sin fecha».
//!
//! Una fecha fuera de rango nunca se corrige: se presenta como no válida con sus bytes.

use std::fmt;

/// Fecha con su desplazamiento respecto a UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IsoTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// Centésimas (solo en el formato de 17 bytes).
    pub centis: Option<u8>,
    /// Desplazamiento respecto a UTC en cuartos de hora.
    pub offset_quarters: i8,
}

impl fmt::Display for IsoTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )?;
        if let Some(c) = self.centis {
            write!(f, ".{c:02}")?;
        }
        let q = i32::from(self.offset_quarters);
        let sign = if q < 0 { '-' } else { '+' };
        let m = q.abs() * 15;
        write!(f, " {sign}{:02}:{:02}", m / 60, m % 60)
    }
}

/// Campo de fecha.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimeField {
    Valid(IsoTime),
    /// Todo a cero: el formato dice «sin fecha».
    Absent,
    /// Fuera de rango (no se corrige).
    Invalid,
}

impl TimeField {
    pub fn valid(self) -> Option<IsoTime> {
        match self {
            TimeField::Valid(t) => Some(t),
            _ => None,
        }
    }
}

fn check(t: IsoTime) -> TimeField {
    let ok = (1..=12).contains(&t.month)
        && (1..=31).contains(&t.day)
        && t.hour < 24
        && t.minute < 60
        && t.second < 61
        && t.centis.is_none_or(|c| c < 100)
        && (-48..=52).contains(&t.offset_quarters);
    if ok {
        TimeField::Valid(t)
    } else {
        TimeField::Invalid
    }
}

/// Fecha de 7 bytes (registro de directorio, TF corto de Rock Ridge).
pub fn parse_short(b: &[u8]) -> TimeField {
    let Some(b) = b.get(..7) else {
        return TimeField::Invalid;
    };
    if b.iter().all(|&x| x == 0) {
        return TimeField::Absent;
    }
    check(IsoTime {
        year: 1900 + u16::from(b[0]),
        month: b[1],
        day: b[2],
        hour: b[3],
        minute: b[4],
        second: b[5],
        centis: None,
        offset_quarters: b[6] as i8,
    })
}

/// Fecha de 17 bytes (descriptor de volumen, TF largo de Rock Ridge).
pub fn parse_long(b: &[u8]) -> TimeField {
    let Some(b) = b.get(..17) else {
        return TimeField::Invalid;
    };
    if b[..16].iter().all(|&x| x == b'0' || x == 0) && b[16] == 0 {
        return TimeField::Absent;
    }
    if !b[..16].iter().all(u8::is_ascii_digit) {
        return TimeField::Invalid;
    }
    let num = |a: usize, n: usize| -> u16 {
        b[a..a + n]
            .iter()
            .fold(0u16, |acc, &d| acc * 10 + u16::from(d - b'0'))
    };
    check(IsoTime {
        year: num(0, 4),
        month: num(4, 2) as u8,
        day: num(6, 2) as u8,
        hour: num(8, 2) as u8,
        minute: num(10, 2) as u8,
        second: num(12, 2) as u8,
        centis: Some(num(14, 2) as u8),
        offset_quarters: b[16] as i8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_and_long_dates() {
        let t = parse_short(&[124, 5, 17, 13, 45, 30, 4]).valid().unwrap();
        assert_eq!(t.to_string(), "2024-05-17 13:45:30 +01:00");
        assert_eq!(parse_short(&[0; 7]), TimeField::Absent);
        assert_eq!(parse_short(&[124, 13, 1, 0, 0, 0, 0]), TimeField::Invalid);
        assert_eq!(parse_short(&[124, 1, 1, 0, 0, 0, 0x80]), TimeField::Invalid);
        assert_eq!(parse_short(&[1, 2]), TimeField::Invalid);
        let mut l = *b"2023123123595999\0";
        l[16] = (-20i8) as u8;
        let t = parse_long(&l).valid().unwrap();
        assert_eq!(t.to_string(), "2023-12-31 23:59:59.99 -05:00");
        assert_eq!(parse_long(b"0000000000000000\0"), TimeField::Absent);
        assert_eq!(parse_long(&[0; 17]), TimeField::Absent);
        assert_eq!(parse_long(b"20231231235959AA\0"), TimeField::Invalid);
        assert_eq!(parse_long(b"2023003123595900\0"), TimeField::Invalid);
    }
}
