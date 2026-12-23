//! Fechas de HFS+: segundos sin signo desde el 1 de enero de 1904 (UTC en el catálogo; la fecha
//! de creación de la cabecera del volumen es hora local, TN1150 «HFS Plus Dates»).

use std::fmt;

/// Segundos entre 1904-01-01 y 1970-01-01.
const EPOCH_DELTA: i64 = 2_082_844_800;

/// Fecha HFS+ (0 = ausente).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct HfsTime(pub u32);

impl HfsTime {
    pub fn is_absent(self) -> bool {
        self.0 == 0
    }

    /// Segundos Unix (`None` si está ausente).
    pub fn unix(self) -> Option<i64> {
        (!self.is_absent()).then(|| i64::from(self.0) - EPOCH_DELTA)
    }
}

/// Fecha civil (año, mes, día) de un número de días desde 1970-01-01 (algoritmo de H. Hinnant).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

impl fmt::Display for HfsTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.unix() {
            None => write!(f, "-"),
            Some(s) => {
                let (y, m, d) = civil(s.div_euclid(86_400));
                let r = s.rem_euclid(86_400);
                write!(
                    f,
                    "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
                    r / 3600,
                    (r / 60) % 60,
                    r % 60
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(HfsTime(0).to_string(), "-");
        assert_eq!(HfsTime(EPOCH_DELTA as u32).unix(), Some(0));
        assert_eq!(
            HfsTime(EPOCH_DELTA as u32).to_string(),
            "1970-01-01 00:00:00"
        );
        assert_eq!(HfsTime(1).to_string(), "1904-01-01 00:00:01");
        assert_eq!(HfsTime(u32::MAX).to_string(), "2040-02-06 06:28:15");
        // 2024-02-29 12:34:56 UTC = 1709210096 Unix.
        assert_eq!(
            HfsTime((1_709_210_096 + EPOCH_DELTA) as u32).to_string(),
            "2024-02-29 12:34:56"
        );
    }
}
