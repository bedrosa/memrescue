//! Bytes no fiables de un búfer (sectores ilegibles o saltados del mapa de validez, ADR-019).
//!
//! Las plantillas y la búsqueda nunca presentan como datos un byte de un tramo no fiable: su
//! contenido es el patrón de relleno del lector, no el origen.

use mr_io::SectorState;

/// Tramos de bytes no fiables de un búfer, `[inicio, fin)` relativos a su primer byte, ordenados y
/// sin solapes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validity {
    ranges: Vec<(u64, u64)>,
}

impl Validity {
    /// Todo el búfer es fiable.
    pub fn trusted() -> Self {
        Self::default()
    }

    /// Desde tramos `(inicio, longitud)` en cualquier orden (se ordenan y se unen).
    pub fn from_ranges(ranges: impl IntoIterator<Item = (u64, u64)>) -> Self {
        let mut v: Vec<(u64, u64)> = ranges
            .into_iter()
            .filter(|r| r.1 > 0)
            .map(|(s, l)| (s, s.saturating_add(l)))
            .collect();
        v.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
        for (s, e) in v {
            match out.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => out.push((s, e)),
            }
        }
        Self { ranges: out }
    }

    /// Desde el estado de cada sector de una lectura (`states[i]` es el sector `i` de los datos
    /// leídos). El búfer empieza `skip` bytes después del inicio del primer sector y mide `len`
    /// bytes.
    pub fn from_sectors(states: &[SectorState], sector_size: u32, skip: u64, len: u64) -> Self {
        let ss = u64::from(sector_size.max(1));
        let end = skip.saturating_add(len);
        Self::from_ranges(
            states
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.is_trustworthy())
                .filter_map(|(i, _)| {
                    let a = (i as u64).saturating_mul(ss).max(skip);
                    let b = (i as u64 + 1).saturating_mul(ss).min(end);
                    (a < b).then(|| (a - skip, b - a))
                }),
        )
    }

    /// `true` si ningún byte de `[offset, offset + len)` es no fiable.
    pub fn is_trusted(&self, offset: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let end = offset.saturating_add(len);
        let i = self.ranges.partition_point(|r| r.1 <= offset);
        self.ranges.get(i).is_none_or(|r| r.0 >= end)
    }

    /// Tramos no fiables `(inicio, fin)`.
    pub fn untrusted_ranges(&self) -> &[(u64, u64)] {
        &self.ranges
    }

    /// `true` si hay algún byte no fiable.
    pub fn any_untrusted(&self) -> bool {
        !self.ranges.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SectorState::*;

    #[test]
    fn ranges_merge_and_lookup() {
        let v = Validity::from_ranges([(10, 5), (0, 2), (12, 10), (40, 0)]);
        assert_eq!(v.untrusted_ranges(), &[(0, 2), (10, 22)]);
        assert!(!v.is_trusted(0, 1));
        assert!(v.is_trusted(2, 8));
        assert!(!v.is_trusted(9, 2));
        assert!(v.is_trusted(22, 100));
        assert!(v.is_trusted(5, 0));
        assert!(Validity::trusted().is_trusted(0, u64::MAX));
    }

    #[test]
    fn from_sector_states_with_offset() {
        let st = [Read, Unreadable, Sparse, Skipped];
        let v = Validity::from_sectors(&st, 512, 100, 1800);
        // Sector 1 = [512, 1024) → [412, 924); sector 3 = [1536, 1900) → [1436, 1800).
        assert_eq!(v.untrusted_ranges(), &[(412, 924), (1436, 1800)]);
        assert!(v.is_trusted(924, 512));
        let all = Validity::from_sectors(&st, 512, 0, 2048);
        assert_eq!(all.untrusted_ranges(), &[(512, 1024), (1536, 2048)]);
    }
}
