//! Marcas de tiempo de la entrada de fichero (§7.4.8 a §7.4.10).
//!
//! `Timestamp` (32 bits): segundos dobles (bits 0-4), minuto (5-10), hora (11-15), día (16-20),
//! mes (21-24) y año desde 1980 (25-31). `10msIncrement` (0 a 199) añade centésimas hasta 1,99 s.
//! `UtcOffset`: bit 7 `OffsetValid` y bits 0-6 desplazamiento con signo en intervalos de 15 minutos;
//! sin `OffsetValid` la hora es local de una zona desconocida.

/// Marca de tiempo tal como está en la entrada.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timestamp {
    pub raw: u32,
    /// Centésimas añadidas (0 a 199); 0 para el último acceso, que no las tiene.
    pub ten_ms: u8,
    pub utc_offset: u8,
}

/// Componentes de una marca válida.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub centis: u8,
    /// Minutos respecto a UTC, si `OffsetValid`.
    pub offset_minutes: Option<i16>,
}

impl Timestamp {
    /// Componentes, o `None` si algún campo está fuera de rango (mes 0, hora 24...).
    pub fn decode(&self) -> Option<DateTime> {
        let r = self.raw;
        let dsec = (r & 0x1F) as u8;
        let minute = ((r >> 5) & 0x3F) as u8;
        let hour = ((r >> 11) & 0x1F) as u8;
        let day = ((r >> 16) & 0x1F) as u8;
        let month = ((r >> 21) & 0x0F) as u8;
        let year = 1980 + (r >> 25) as u16;
        if dsec > 29 || minute > 59 || hour > 23 || day == 0 || !(1..=12).contains(&month) {
            return None;
        }
        if self.ten_ms > 199 {
            return None;
        }
        let total_centis = u16::from(dsec) * 200 + u16::from(self.ten_ms);
        let offset_minutes = (self.utc_offset & 0x80 != 0).then(|| {
            // 7 bits con signo.
            let v = i16::from(self.utc_offset & 0x7F);
            let v = if v >= 64 { v - 128 } else { v };
            v * 15
        });
        Some(DateTime {
            year,
            month,
            day,
            hour,
            minute,
            second: (total_centis / 100) as u8,
            centis: (total_centis % 100) as u8,
            offset_minutes,
        })
    }

    /// ISO 8601 con centésimas y el desplazamiento si es válido (`2024-05-06T07:08:09.10+02:00`);
    /// sin desplazamiento si no consta. `None` si la marca no es válida (también la marca 0).
    pub fn iso(&self) -> Option<String> {
        if self.raw == 0 {
            return None;
        }
        let d = self.decode()?;
        let mut s = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:02}",
            d.year, d.month, d.day, d.hour, d.minute, d.second, d.centis
        );
        if let Some(m) = d.offset_minutes {
            let sign = if m < 0 { '-' } else { '+' };
            let a = m.unsigned_abs();
            s.push_str(&format!("{sign}{:02}:{:02}", a / 60, a % 60));
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(y: u32, mo: u32, d: u32, h: u32, mi: u32, s2: u32) -> u32 {
        ((y - 1980) << 25) | (mo << 21) | (d << 16) | (h << 11) | (mi << 5) | s2
    }

    #[test]
    fn timestamps_with_centiseconds_and_offsets() {
        let t = Timestamp {
            raw: raw(2024, 5, 6, 7, 8, 4),
            ten_ms: 110,
            utc_offset: 0x80 | 8,
        };
        assert_eq!(t.iso().unwrap(), "2024-05-06T07:08:09.10+02:00");
        let t = Timestamp {
            raw: raw(2024, 12, 31, 23, 59, 29),
            ten_ms: 199,
            utc_offset: 0x80 | 0x7C,
        };
        assert_eq!(t.iso().unwrap(), "2024-12-31T23:59:59.99-01:00");
        let t = Timestamp {
            raw: raw(2000, 1, 1, 0, 0, 0),
            ten_ms: 0,
            utc_offset: 0x7C,
        };
        assert_eq!(t.iso().unwrap(), "2000-01-01T00:00:00.00");
        assert_eq!(Timestamp::default().iso(), None);
        let bad = Timestamp {
            raw: raw(2000, 13, 1, 0, 0, 0),
            ..Default::default()
        };
        assert_eq!(bad.iso(), None);
        let bad = Timestamp {
            raw: raw(2000, 1, 1, 0, 0, 0),
            ten_ms: 200,
            utc_offset: 0,
        };
        assert_eq!(bad.iso(), None);
    }
}
