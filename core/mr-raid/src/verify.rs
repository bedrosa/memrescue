//! Verificación de paridad como **diagnóstico** (INV-03b §7.4): recorre filas físicas y comprueba
//! que P (XOR) y Q (GF(2^8)) coinciden con los datos cuando todos los miembros que intervienen son
//! legibles. En RAID-6 localiza el miembro discrepante (Anvin §4: con `P* = P ⊕ P'` y
//! `Q* = Q ⊕ Q'`, solo P* ≠ 0 → P; solo Q* ≠ 0 → Q; ambos → el dato con `g^e = Q*/P*`). En RAID-1
//! compara las copias por ventanas de [`MIRROR_ROW_BYTES`]. Nunca corrige nada ni cambia lo que
//! entrega la lectura normal.

use crate::device::RaidDevice;
use crate::gf;
use crate::table::Cell;
use crate::{Level, RaidError, MAX_WORKING_BYTES};
use mr_io::{BlockDevice, IoError};

/// «Fila» de la verificación de RAID-1 (no tiene bloques).
pub const MIRROR_ROW_BYTES: u64 = 64 * 1024;
/// Incidencias detalladas que se guardan por defecto (los recuentos siempre son exactos).
pub const DEFAULT_MAX_ISSUES: usize = 1000;

/// Opciones de la verificación.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParityOptions {
    /// Primera fila física.
    pub start_row: u64,
    /// Filas que se comprueban (`None` = hasta la última).
    pub rows: Option<u64>,
    /// Máximo de incidencias detalladas en el informe.
    pub max_issues: usize,
}

impl Default for ParityOptions {
    fn default() -> Self {
        Self {
            start_row: 0,
            rows: None,
            max_issues: DEFAULT_MAX_ISSUES,
        }
    }
}

/// Miembro al que apunta una incoherencia.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Suspect {
    /// Todos los bytes discrepantes de la fila señalan a este miembro (índice desde 0).
    Member(usize),
    /// Los bytes señalan a miembros distintos o a ninguno: no se puede localizar.
    Inconclusive,
}

/// Fila incoherente.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowIssue {
    /// Fila física (bloque de cada miembro; en RAID-1, ventana de [`MIRROR_ROW_BYTES`]).
    pub row: u64,
    /// Primer sector discrepante dentro de la fila.
    pub first_sector: u64,
    /// Sectores discrepantes de la fila.
    pub mismatched_sectors: u64,
    /// P no coincide con los datos (en RAID-1: las copias difieren).
    pub p_mismatch: bool,
    /// Q no coincide con los datos.
    pub q_mismatch: bool,
    /// Miembro discrepante (solo RAID-6 o tablas con Q).
    pub suspect: Option<Suspect>,
}

/// Resultado de la verificación.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParityReport {
    /// Filas del rango pedido.
    pub rows_total: u64,
    /// Filas cuya paridad coincide.
    pub rows_consistent: u64,
    /// Filas con alguna discrepancia.
    pub rows_inconsistent: u64,
    /// Filas que no se pueden comprobar: un miembro que interviene está ausente, truncado o
    /// tiene sectores ilegibles (un borrado nunca es evidencia).
    pub rows_unverifiable: u64,
    /// Filas sin paridad (tabla personalizada).
    pub rows_without_redundancy: u64,
    /// Sectores discrepantes en total.
    pub mismatched_sectors: u64,
    /// Incidencias detalladas (como mucho `max_issues`).
    pub issues: Vec<RowIssue>,
    /// `true` si hubo más incidencias de las guardadas.
    pub issues_truncated: bool,
}

/// Estado de una fila durante la comprobación.
#[derive(Default)]
struct RowState {
    unverifiable: bool,
    issue: Option<RowIssue>,
}

impl RowState {
    fn mismatch(&mut self, row: u64, sector: u64, p: bool, q: bool, suspect: Option<Suspect>) {
        let i = self.issue.get_or_insert(RowIssue {
            row,
            first_sector: sector,
            mismatched_sectors: 0,
            p_mismatch: false,
            q_mismatch: false,
            suspect,
        });
        i.mismatched_sectors += 1;
        i.p_mismatch |= p;
        i.q_mismatch |= q;
        i.suspect = match (i.suspect, suspect) {
            (Some(Suspect::Member(a)), Some(Suspect::Member(b))) if a == b => {
                Some(Suspect::Member(a))
            }
            (None, None) => None,
            _ => Some(Suspect::Inconclusive),
        };
    }
}

/// Comprueba la paridad de las filas pedidas. `progress(hechas, total)` en filas; si devuelve
/// `false` la verificación se cancela con `IoError::Cancelled`. RAID-0 y JBOD no tienen paridad:
/// error de configuración.
pub fn verify_parity(
    dev: &RaidDevice,
    opts: &ParityOptions,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> Result<ParityReport, RaidError> {
    let level = dev.config().level;
    if matches!(level, Level::Raid0 | Level::Jbod) {
        return Err(RaidError::Config(format!(
            "{} no tiene redundancia que verificar",
            level.label()
        )));
    }
    let total_rows = match dev.rows() {
        Some(r) => r,
        None => dev.size().div_ceil(MIRROR_ROW_BYTES),
    };
    if opts.start_row >= total_rows {
        return Err(RaidError::Config(format!(
            "la fila inicial {} está fuera del array ({total_rows} filas)",
            opts.start_row
        )));
    }
    let count = opts
        .rows
        .unwrap_or(total_rows - opts.start_row)
        .min(total_rows - opts.start_row);
    let mut report = ParityReport {
        rows_total: count,
        ..ParityReport::default()
    };
    for (done, row) in (opts.start_row..opts.start_row + count).enumerate() {
        if !progress(done as u64, count) {
            return Err(RaidError::Io(IoError::Cancelled));
        }
        let state = if level == Level::Raid1 {
            check_mirror_row(dev, row)?
        } else {
            match check_striped_row(dev, row)? {
                Some(s) => s,
                None => {
                    report.rows_without_redundancy += 1;
                    continue;
                }
            }
        };
        if state.unverifiable {
            report.rows_unverifiable += 1;
        } else if let Some(issue) = state.issue {
            report.rows_inconsistent += 1;
            report.mismatched_sectors += issue.mismatched_sectors;
            if report.issues.len() < opts.max_issues {
                report.issues.push(issue);
            } else {
                report.issues_truncated = true;
            }
        } else {
            report.rows_consistent += 1;
        }
    }
    progress(count, count);
    Ok(report)
}

/// Tamaño de ventana por miembro para que todos los miembros quepan en la memoria de trabajo.
fn window(dev: &RaidDevice, limit: u64) -> u64 {
    let ss = u64::from(dev.sector_size());
    let n = dev.member_count().max(1) as u64;
    ((MAX_WORKING_BYTES as u64 / n).min(limit) / ss).max(1) * ss
}

/// `None` si la fila no tiene paridad.
fn check_striped_row(dev: &RaidDevice, row: u64) -> Result<Option<RowState>, RaidError> {
    let table = dev.table().expect("nivel con bloques");
    let chunk = dev.chunk_bytes().expect("nivel con bloques");
    let r = (row % table.rows() as u64) as usize;
    let cells = table.row(r);
    let Some(p) = cells.iter().position(|c| *c == Cell::P) else {
        return Ok(None);
    };
    let q = cells.iter().position(|c| *c == Cell::Q);
    let mut st = RowState::default();
    let participants: Vec<usize> = (0..cells.len())
        .filter(|&m| cells[m] != Cell::Unused)
        .collect();
    if participants.iter().any(|&m| dev.member_missing(m)) {
        st.unverifiable = true;
        return Ok(Some(st));
    }
    let ss = u64::from(dev.sector_size());
    let w = window(dev, chunk);
    let data: Vec<usize> = participants
        .iter()
        .copied()
        .filter(|&m| matches!(cells[m], Cell::Data(_)))
        .collect();
    let mut off = 0u64;
    while off < chunk {
        let len = w.min(chunk - off) as usize;
        let mut bufs = vec![Vec::new(); cells.len()];
        for &m in &participants {
            let mut b = vec![0u8; len];
            let erased = dev.read_member(m, row * chunk + off, &mut b)?;
            if erased.iter().any(|&e| e) {
                st.unverifiable = true;
                return Ok(Some(st));
            }
            bufs[m] = b;
        }
        let ssu = ss as usize;
        let mut pc = vec![0u8; ssu];
        let mut qc = vec![0u8; ssu];
        for k in 0..len / ssu {
            let sec = k * ssu..(k + 1) * ssu;
            pc.fill(0);
            qc.fill(0);
            for &m in &data {
                gf::xor_into(&mut pc, &bufs[m][sec.clone()]);
                if q.is_some() {
                    let e = u32::from(table.q_exponent(r, m));
                    gf::mul_acc(&mut qc, &bufs[m][sec.clone()], gf::pow_g(e));
                }
            }
            let p_bad = pc != bufs[p][sec.clone()];
            let q_bad = q.is_some_and(|q| qc != bufs[q][sec.clone()]);
            if !p_bad && !q_bad {
                continue;
            }
            let suspect = q.map(|q| {
                let mut who: Option<usize> = None;
                for i in 0..ssu {
                    let ps = pc[i] ^ bufs[p][sec.start + i];
                    let qs = qc[i] ^ bufs[q][sec.start + i];
                    let m = match (ps != 0, qs != 0) {
                        (false, false) => continue,
                        (true, false) => Some(p),
                        (false, true) => Some(q),
                        (true, true) => {
                            let e = (gf::log_g(qs).expect("≠ 0") + 255
                                - gf::log_g(ps).expect("≠ 0"))
                                % 255;
                            data.iter()
                                .copied()
                                .find(|&m| u32::from(table.q_exponent(r, m)) == e)
                        }
                    };
                    match (m, who) {
                        (None, _) => return Suspect::Inconclusive,
                        (Some(m), None) => who = Some(m),
                        (Some(m), Some(w)) if m == w => {}
                        _ => return Suspect::Inconclusive,
                    }
                }
                who.map_or(Suspect::Inconclusive, Suspect::Member)
            });
            st.mismatch(row, (off / ss) + k as u64, p_bad, q_bad, suspect);
        }
        off += len as u64;
    }
    Ok(Some(st))
}

fn check_mirror_row(dev: &RaidDevice, row: u64) -> Result<RowState, RaidError> {
    let ss = u64::from(dev.sector_size());
    let start = row * MIRROR_ROW_BYTES;
    let end = (start + MIRROR_ROW_BYTES).min(dev.size());
    let mut st = RowState::default();
    let present: Vec<usize> = (0..dev.member_count())
        .filter(|&m| !dev.member_missing(m))
        .collect();
    if present.len() < 2 {
        st.unverifiable = true;
        return Ok(st);
    }
    let w = window(dev, MIRROR_ROW_BYTES);
    let mut off = start;
    while off < end {
        let len = w.min(end - off) as usize;
        let mut bufs = Vec::with_capacity(present.len());
        for &m in &present {
            let mut b = vec![0u8; len];
            let erased = dev.read_member(m, off, &mut b)?;
            if erased.iter().any(|&e| e) {
                st.unverifiable = true;
                return Ok(st);
            }
            bufs.push(b);
        }
        let ssu = ss as usize;
        for k in 0..len / ssu {
            let sec = k * ssu..(k + 1) * ssu;
            if bufs[1..]
                .iter()
                .any(|b| b[sec.clone()] != bufs[0][sec.clone()])
            {
                st.mismatch(row, (off - start) / ss + k as u64, true, false, None);
            }
        }
        off += len as u64;
    }
    Ok(st)
}
