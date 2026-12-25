//! Tabla de rotación compilada (INV-03b §6.1).
//!
//! Toda disposición con bloques (RAID 0, 4, 5, 6 y rotación personalizada) se compila a una tabla
//! periódica de `R` filas × `n` miembros cuyas celdas son `Data(j)`, `P`, `Q` o `Unused`, con `K`
//! celdas de datos numeradas `0..K` exactamente una vez. El bloque lógico `L` está en el periodo
//! `L / K`, celda de datos `j = L mod K`; si `j` está en la fila `i` y el miembro `m`, su bloque
//! físico en `m` es `(L / K) · R + i`.
//!
//! Disposiciones estándar (fórmulas públicas de md, `raid5_compute_sector`; INV-03b §3.2 y §3.3):
//! con `R = n · D` filas, la fila `i` usa la fila de rotación `t = ⌊i / D⌋` en lugar de la fila `s`
//! de md. `D = 1` reproduce exactamente md.

use crate::{Layout, Level, QOrder, RaidError};

/// Máximo de celdas de una tabla (cota de memoria, INV-03b §6.1).
pub const MAX_TABLE_CELLS: u64 = 1 << 20;

/// Celda de la tabla.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cell {
    /// Bloque de datos con su número dentro del periodo.
    Data(u32),
    /// Primera paridad (XOR).
    P,
    /// Segunda paridad (Reed-Solomon en GF(2^8)).
    Q,
    /// Bloque sin uso (no se lee ni interviene en la paridad).
    Unused,
}

impl Cell {
    /// Valor en la tabla personalizada del fichero de configuración: `j ≥ 0` dato, −1 P, −2 sin
    /// uso, −3 Q (INV-03b §6.1, formato de DMDE ampliado con Q).
    pub fn from_code(v: i64) -> Option<Cell> {
        match v {
            -1 => Some(Cell::P),
            -2 => Some(Cell::Unused),
            -3 => Some(Cell::Q),
            j if j >= 0 => u32::try_from(j).ok().map(Cell::Data),
            _ => None,
        }
    }

    /// Código de la celda en el fichero de configuración.
    pub fn code(self) -> i64 {
        match self {
            Cell::Data(j) => i64::from(j),
            Cell::P => -1,
            Cell::Unused => -2,
            Cell::Q => -3,
        }
    }
}

/// Tabla compilada y validada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationTable {
    rows: usize,
    members: usize,
    cells: Vec<Cell>,
    data_count: u32,
    /// `j → (fila, miembro)`.
    inverse: Vec<(u32, u16)>,
    /// `prefix[i]` = celdas de datos en las filas `0..i` (longitud `rows + 1`).
    prefix: Vec<u32>,
    /// Exponente de `g` del coeficiente de Q de cada celda de datos (fila-mayor; 0 fuera de datos
    /// o en filas sin Q).
    q_exp: Vec<u8>,
}

impl RotationTable {
    /// Compila la tabla de una disposición estándar.
    pub fn standard(
        level: Level,
        layout: Layout,
        members: usize,
        delay: u32,
        q_order: QOrder,
    ) -> Result<Self, RaidError> {
        let n = members;
        let bad = |m: String| Err(RaidError::Config(m));
        let rotating = !matches!(layout, Layout::ParityFirst | Layout::ParityLast);
        let rows: u64 = match level {
            Level::Raid0 => 1,
            Level::Raid4 => {
                if rotating {
                    return bad(format!(
                        "RAID-4 solo admite las disposiciones parity-last y parity-first, no {}",
                        layout.name()
                    ));
                }
                1
            }
            Level::Raid5 | Level::Raid6 if rotating => (n as u64) * u64::from(delay.max(1)),
            Level::Raid5 | Level::Raid6 => 1,
            other => {
                return bad(format!(
                    "{} no usa una tabla de rotación estándar",
                    other.name()
                ))
            }
        };
        if rows.saturating_mul(n as u64) > MAX_TABLE_CELLS {
            return bad(format!(
                "la tabla de rotación tendría {} celdas (máximo {MAX_TABLE_CELLS}): reduzca el \
                 delay o el número de miembros",
                rows.saturating_mul(n as u64)
            ));
        }
        let rows = rows as usize;
        let d = delay.max(1) as usize;
        let mut cells = vec![Cell::Unused; rows * n];
        let mut next = 0u32;
        for i in 0..rows {
            let row = &mut cells[i * n..(i + 1) * n];
            let t = i / d;
            match level {
                Level::Raid0 => {
                    for c in row.iter_mut() {
                        *c = Cell::Data(next);
                        next += 1;
                    }
                }
                Level::Raid4 | Level::Raid5 => {
                    let k = n - 1;
                    let p = raid5_parity(layout, n, t);
                    row[p] = Cell::P;
                    for dd in 0..k {
                        let m = raid5_data(layout, n, p, dd);
                        row[m] = Cell::Data(next + dd as u32);
                    }
                    next += k as u32;
                }
                Level::Raid6 => {
                    let k = n - 2;
                    let (p, q) = raid6_parities(layout, n, t);
                    row[p] = Cell::P;
                    row[q] = Cell::Q;
                    for dd in 0..k {
                        let m = raid6_data(layout, n, p, dd);
                        row[m] = Cell::Data(next + dd as u32);
                    }
                    next += k as u32;
                }
                _ => unreachable!(),
            }
        }
        Self::from_cells(rows, n, cells, q_order)
    }

    /// Compila y valida una tabla personalizada (`rows` filas de `members` códigos).
    pub fn custom(codes: &[Vec<i64>], members: usize, q_order: QOrder) -> Result<Self, RaidError> {
        let rows = codes.len();
        if rows == 0 {
            return Err(RaidError::Config(
                "la tabla personalizada está vacía".into(),
            ));
        }
        if (rows as u64).saturating_mul(members as u64) > MAX_TABLE_CELLS {
            return Err(RaidError::Config(format!(
                "la tabla personalizada tiene demasiadas celdas (máximo {MAX_TABLE_CELLS})"
            )));
        }
        let mut cells = Vec::with_capacity(rows * members);
        for (i, r) in codes.iter().enumerate() {
            if r.len() != members {
                return Err(RaidError::Config(format!(
                    "la fila {} de la tabla personalizada tiene {} celdas y hay {members} miembros",
                    i + 1,
                    r.len()
                )));
            }
            for &v in r {
                cells.push(Cell::from_code(v).ok_or_else(|| {
                    RaidError::Config(format!(
                        "valor {v} no válido en la fila {} de la tabla personalizada (dato ≥ 0, \
                         −1 = P, −2 = sin uso, −3 = Q)",
                        i + 1
                    ))
                })?);
            }
        }
        Self::from_cells(rows, members, cells, q_order)
    }

    /// Valida las celdas y precalcula el inverso, los prefijos y los coeficientes de Q.
    fn from_cells(
        rows: usize,
        n: usize,
        cells: Vec<Cell>,
        q_order: QOrder,
    ) -> Result<Self, RaidError> {
        let err = |m: String| RaidError::Config(m);
        let data_count = cells.iter().filter(|c| matches!(c, Cell::Data(_))).count();
        if data_count == 0 {
            return Err(err("la tabla no tiene ningún bloque de datos".into()));
        }
        let mut inverse = vec![(u32::MAX, u16::MAX); data_count];
        let mut prefix = Vec::with_capacity(rows + 1);
        prefix.push(0u32);
        let mut q_exp = vec![0u8; cells.len()];
        for i in 0..rows {
            let row = &cells[i * n..(i + 1) * n];
            let p_count = row.iter().filter(|c| **c == Cell::P).count();
            let q_count = row.iter().filter(|c| **c == Cell::Q).count();
            if p_count > 1 || q_count > 1 {
                return Err(err(format!(
                    "la fila {} tiene más de una P o más de una Q",
                    i + 1
                )));
            }
            if q_count == 1 && p_count == 0 {
                return Err(err(format!(
                    "la fila {} tiene Q sin P (una fila con Q debe tener también P)",
                    i + 1
                )));
            }
            let start = *prefix.last().expect("prefijo inicial");
            let mut in_row = 0u32;
            for (m, c) in row.iter().enumerate() {
                if let Cell::Data(j) = *c {
                    let ju = j as usize;
                    if ju >= data_count {
                        return Err(err(format!(
                            "el bloque de datos {j} está fuera de 0..{} (la tabla tiene \
                             {data_count} celdas de datos)",
                            data_count - 1
                        )));
                    }
                    if inverse[ju].0 != u32::MAX {
                        return Err(err(format!("el bloque de datos {j} aparece dos veces")));
                    }
                    inverse[ju] = (i as u32, m as u16);
                    in_row += 1;
                }
            }
            let end = start + in_row;
            // Numeración por filas: los datos de la fila i son exactamente start..end, así un
            // periodo incompleto al final aporta un prefijo contiguo del espacio lógico.
            if let Some(c) = row
                .iter()
                .find(|c| matches!(c, Cell::Data(j) if *j < start || *j >= end))
            {
                return Err(err(format!(
                    "la fila {} contiene el bloque {} pero sus bloques deben ser {start}..{} \
                     (los números de datos deben crecer de una fila a la siguiente)",
                    i + 1,
                    c.code(),
                    end.saturating_sub(1)
                )));
            }
            prefix.push(end);
            if q_count == 1 {
                let qm = row.iter().position(|c| *c == Cell::Q).expect("Q presente");
                let k = row.iter().filter(|c| matches!(c, Cell::Data(_))).count();
                if k > 255 {
                    return Err(err(format!(
                        "la fila {} tiene {k} datos con Q (máximo 255 en GF(2^8))",
                        i + 1
                    )));
                }
                match q_order {
                    // md (`raid6_d0`, `raid6_idx_to_slot`): los datos se numeran recorriendo los
                    // miembros desde el siguiente a Q, de forma cíclica.
                    QOrder::Md => {
                        let mut e = 0u8;
                        for step in 1..=n {
                            let m = (qm + step) % n;
                            if matches!(row[m], Cell::Data(_)) {
                                q_exp[i * n + m] = e;
                                e += 1;
                            }
                        }
                    }
                    // DDF: el coeficiente es la posición física del miembro.
                    QOrder::Position => {
                        for (m, c) in row.iter().enumerate() {
                            if matches!(c, Cell::Data(_)) {
                                q_exp[i * n + m] = m as u8;
                            }
                        }
                    }
                }
            }
        }
        Ok(Self {
            rows,
            members: n,
            data_count: data_count as u32,
            cells,
            inverse,
            prefix,
            q_exp,
        })
    }

    /// Filas del periodo (`R`).
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Miembros (`n`).
    pub fn members(&self) -> usize {
        self.members
    }

    /// Celdas de datos por periodo (`K`).
    pub fn data_per_period(&self) -> u32 {
        self.data_count
    }

    /// Celda `(fila, miembro)`.
    pub fn cell(&self, row: usize, member: usize) -> Cell {
        self.cells[row * self.members + member]
    }

    /// Fila completa.
    pub fn row(&self, row: usize) -> &[Cell] {
        &self.cells[row * self.members..(row + 1) * self.members]
    }

    /// `(fila, miembro)` del bloque de datos `j` del periodo.
    pub fn locate(&self, j: u32) -> (usize, usize) {
        let (r, m) = self.inverse[j as usize];
        (r as usize, m as usize)
    }

    /// Bloques de datos en las filas `0..rows` de un periodo.
    pub fn data_before_row(&self, rows: usize) -> u32 {
        self.prefix[rows]
    }

    /// Exponente del coeficiente de Q del dato en `(fila, miembro)`.
    pub fn q_exponent(&self, row: usize, member: usize) -> u8 {
        self.q_exp[row * self.members + member]
    }

    /// Bloques de datos lógicos que caben en `phys_rows` filas físicas (periodos completos más las
    /// filas completas del último).
    pub fn data_blocks_in(&self, phys_rows: u64) -> u64 {
        let r = self.rows as u64;
        (phys_rows / r) * u64::from(self.data_count)
            + u64::from(self.prefix[(phys_rows % r) as usize])
    }

    /// Bloque lógico → `(miembro, bloque físico, fila de la tabla)`.
    pub fn map(&self, logical_block: u64) -> (usize, u64, usize) {
        let k = u64::from(self.data_count);
        let period = logical_block / k;
        let (row, member) = self.locate((logical_block % k) as u32);
        (member, period * self.rows as u64 + row as u64, row)
    }

    /// Códigos de la tabla (para guardar una tabla compilada como personalizada).
    pub fn codes(&self) -> Vec<Vec<i64>> {
        (0..self.rows)
            .map(|i| self.row(i).iter().map(|c| c.code()).collect())
            .collect()
    }
}

/// Miembro de paridad de RAID-4/5 en la fila de rotación `t`.
fn raid5_parity(layout: Layout, n: usize, t: usize) -> usize {
    match layout {
        Layout::LeftAsymmetric | Layout::LeftSymmetric => n - 1 - (t % n),
        Layout::RightAsymmetric | Layout::RightSymmetric => t % n,
        Layout::ParityFirst => 0,
        Layout::ParityLast => n - 1,
    }
}

/// Miembro del dato `d` de RAID-4/5 con la paridad en `p`.
fn raid5_data(layout: Layout, n: usize, p: usize, d: usize) -> usize {
    match layout {
        Layout::LeftAsymmetric | Layout::RightAsymmetric => {
            if d < p {
                d
            } else {
                d + 1
            }
        }
        Layout::LeftSymmetric | Layout::RightSymmetric => (p + 1 + d) % n,
        Layout::ParityFirst => d + 1,
        Layout::ParityLast => d,
    }
}

/// Miembros de P y Q de RAID-6 en la fila de rotación `t`.
fn raid6_parities(layout: Layout, n: usize, t: usize) -> (usize, usize) {
    match layout {
        Layout::LeftSymmetric => {
            let p = n - 1 - (t % n);
            (p, (p + 1) % n)
        }
        Layout::RightSymmetric => {
            let p = t % n;
            (p, (p + 1) % n)
        }
        Layout::LeftAsymmetric | Layout::RightAsymmetric => {
            let p = raid5_parity(layout, n, t);
            (p, if p == n - 1 { 0 } else { p + 1 })
        }
        Layout::ParityFirst => (0, 1),
        Layout::ParityLast => (n - 2, n - 1),
    }
}

/// Miembro del dato `d` de RAID-6 con la paridad P en `p`.
fn raid6_data(layout: Layout, n: usize, p: usize, d: usize) -> usize {
    match layout {
        Layout::LeftSymmetric | Layout::RightSymmetric => (p + 2 + d) % n,
        Layout::LeftAsymmetric | Layout::RightAsymmetric => {
            if p == n - 1 {
                d + 1
            } else if d < p {
                d
            } else {
                d + 2
            }
        }
        Layout::ParityFirst => d + 2,
        Layout::ParityLast => d,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Cell::*;

    fn std5(layout: Layout, n: usize) -> RotationTable {
        RotationTable::standard(Level::Raid5, layout, n, 1, QOrder::Md).unwrap()
    }

    #[test]
    fn raid5_layouts_match_the_published_grids() {
        // Rejillas de 4 discos (Runtime, RAID Calculator; md): filas 0..3.
        let t = std5(Layout::LeftSymmetric, 4);
        assert_eq!(t.row(0), [Data(0), Data(1), Data(2), P]);
        assert_eq!(t.row(1), [Data(4), Data(5), P, Data(3)]);
        assert_eq!(t.row(2), [Data(8), P, Data(6), Data(7)]);
        assert_eq!(t.row(3), [P, Data(9), Data(10), Data(11)]);
        let t = std5(Layout::LeftAsymmetric, 4);
        assert_eq!(t.row(1), [Data(3), Data(4), P, Data(5)]);
        assert_eq!(t.row(3), [P, Data(9), Data(10), Data(11)]);
        let t = std5(Layout::RightSymmetric, 4);
        assert_eq!(t.row(0), [P, Data(0), Data(1), Data(2)]);
        assert_eq!(t.row(1), [Data(5), P, Data(3), Data(4)]);
        let t = std5(Layout::RightAsymmetric, 4);
        assert_eq!(t.row(1), [Data(3), P, Data(4), Data(5)]);
        let t = std5(Layout::ParityFirst, 4);
        assert_eq!(
            (t.rows(), t.row(0)),
            (1, &[P, Data(0), Data(1), Data(2)][..])
        );
        let t = std5(Layout::ParityLast, 4);
        assert_eq!(t.row(0), [Data(0), Data(1), Data(2), P]);
    }

    #[test]
    fn delay_repeats_each_rotation_row() {
        let t =
            RotationTable::standard(Level::Raid5, Layout::LeftSymmetric, 3, 2, QOrder::Md).unwrap();
        assert_eq!(t.rows(), 6);
        assert_eq!(t.row(0), [Data(0), Data(1), P]);
        assert_eq!(t.row(1), [Data(2), Data(3), P]);
        assert_eq!(t.row(2), [Data(5), P, Data(4)]);
        assert_eq!(t.row(3), [Data(7), P, Data(6)]);
        assert_eq!(t.row(4), [P, Data(8), Data(9)]);
        assert_eq!(t.data_per_period(), 12);
    }

    #[test]
    fn raid6_layouts_and_md_q_order() {
        let t =
            RotationTable::standard(Level::Raid6, Layout::LeftSymmetric, 5, 1, QOrder::Md).unwrap();
        assert_eq!(t.row(0), [Q, Data(0), Data(1), Data(2), P]);
        assert_eq!(t.row(1), [Data(3), Data(4), Data(5), P, Q]);
        assert_eq!(t.row(2), [Data(7), Data(8), P, Q, Data(6)]);
        // md recorre desde el miembro siguiente a Q: fila 2 → miembros 4, 0, 1.
        assert_eq!(
            [t.q_exponent(2, 4), t.q_exponent(2, 0), t.q_exponent(2, 1)],
            [0, 1, 2]
        );
        let t = RotationTable::standard(Level::Raid6, Layout::LeftAsymmetric, 5, 1, QOrder::Md)
            .unwrap();
        assert_eq!(t.row(0), [Q, Data(0), Data(1), Data(2), P]);
        assert_eq!(t.row(1), [Data(3), Data(4), Data(5), P, Q]);
        assert_eq!(t.row(2), [Data(6), Data(7), P, Q, Data(8)]);
        // Asimétrica: el orden de Q empieza tras Q (miembro 4 = dato 8) y no es el lógico.
        assert_eq!(
            [t.q_exponent(2, 4), t.q_exponent(2, 0), t.q_exponent(2, 1)],
            [0, 1, 2]
        );
        let t =
            RotationTable::standard(Level::Raid6, Layout::LeftAsymmetric, 5, 1, QOrder::Position)
                .unwrap();
        assert_eq!(
            [t.q_exponent(2, 4), t.q_exponent(2, 0), t.q_exponent(2, 1)],
            [4, 0, 1]
        );
        let t =
            RotationTable::standard(Level::Raid6, Layout::ParityLast, 5, 1, QOrder::Md).unwrap();
        assert_eq!(t.row(0), [Data(0), Data(1), Data(2), P, Q]);
    }

    #[test]
    fn mapping_is_a_bijection_over_several_periods() {
        for (level, layout, n, d) in [
            (Level::Raid0, Layout::LeftSymmetric, 3, 1),
            (Level::Raid5, Layout::LeftSymmetric, 5, 3),
            (Level::Raid5, Layout::RightAsymmetric, 4, 1),
            (Level::Raid6, Layout::RightSymmetric, 6, 2),
            (Level::Raid4, Layout::ParityFirst, 4, 1),
        ] {
            let t = RotationTable::standard(level, layout, n, d, QOrder::Md).unwrap();
            let k = u64::from(t.data_per_period());
            let mut seen = std::collections::HashSet::new();
            for l in 0..k * 3 {
                let (m, b, row) = t.map(l);
                assert_eq!(row as u64, b % t.rows() as u64);
                assert!(matches!(t.cell(row, m), Data(j) if u64::from(j) == l % k));
                assert!(
                    seen.insert((m, b)),
                    "{level:?} {layout:?}: ({m}, {b}) repetido"
                );
            }
        }
    }

    #[test]
    fn custom_tables_are_validated() {
        // Ejemplo del manual de DMDE (M8): RAID-6 con Q como sin uso (4 × 4).
        let codes = vec![
            vec![0, 1, -1, -2],
            vec![2, -1, -2, 3],
            vec![-1, -2, 4, 5],
            vec![-2, 6, 7, -1],
        ];
        let t = RotationTable::custom(&codes, 4, QOrder::Md).unwrap();
        assert_eq!(t.data_per_period(), 8);
        assert_eq!(t.codes(), codes);
        assert_eq!(t.data_blocks_in(5), 8 + 2);
        let bad = |codes: Vec<Vec<i64>>| RotationTable::custom(&codes, 3, QOrder::Md).is_err();
        assert!(bad(vec![]));
        assert!(bad(vec![vec![0, 1]]));
        assert!(bad(vec![vec![0, 0, -1]]));
        assert!(bad(vec![vec![0, 2, -1]]));
        assert!(bad(vec![vec![-1, -1, 0]]));
        assert!(bad(vec![vec![0, 1, -3]]));
        assert!(bad(vec![vec![0, -4, 1]]));
        assert!(bad(vec![vec![-2, -2, -1]]));
        // Numeración no creciente entre filas.
        assert!(bad(vec![vec![2, 3, -1], vec![0, 1, -1]]));
        assert!(!bad(vec![vec![1, 0, -1], vec![-1, 3, 2]]));
        assert!(!bad(vec![vec![0, -1, -3]]));
    }

    #[test]
    fn oversized_tables_are_refused() {
        assert!(
            RotationTable::standard(Level::Raid5, Layout::LeftSymmetric, 64, 257, QOrder::Md)
                .is_err()
        );
        assert!(
            RotationTable::standard(Level::Raid5, Layout::LeftSymmetric, 64, 256, QOrder::Md)
                .is_ok()
        );
        assert!(
            RotationTable::standard(Level::Raid4, Layout::LeftSymmetric, 4, 1, QOrder::Md).is_err()
        );
    }
}
