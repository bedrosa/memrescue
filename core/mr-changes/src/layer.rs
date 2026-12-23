//! Superposición de sectores modificados con historial (ADR-045).
//!
//! Modelo: cada escritura crea, para cada sector que toca, una **versión** nueva del sector
//! (contenido completo y, si no se ha escrito entero, máscara de bytes escritos). El estado
//! actual es un mapa `sector → versión`; cada paso del historial guarda `(sector, antes,
//! después)` y deshacer o rehacer solo cambia ese mapa. Los bytes no escritos de un sector
//! parcial se toman **siempre del origen en el momento de leer**, con su estado de validez.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_io::resilient::{read_sectors_mapped, ReadPolicy};
use mr_io::{
    sector_span, Allocation, AllocationRun, BlockDevice, IoError, SectorState, MAX_READ_REQUEST,
};
use sha2::{Digest, Sha256};

use crate::format::{self, Encoder, Header};
use crate::mode::{ensure_writable, WriteOp};
use crate::store::{Store, VersionId};
use crate::{
    ChangeError, Limits, Result, MAX_DESCRIPTION_BYTES, MAX_LABEL_BYTES, MAX_POINT_NAME_BYTES,
    MAX_RESTORE_POINTS, MAX_WRITE_BYTES,
};

/// Sectores del principio del origen que forman su huella.
const FINGERPRINT_SECTORS: u64 = 16;

/// Estado de un sector en la vista combinada (origen + cambios).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CombinedState {
    /// Sector sin cambios: el estado del origen tal cual.
    Source(SectorState),
    /// Sector modificado y fiable: escrito por completo (aunque el origen sea ilegible, sus
    /// bytes son los del usuario) o escrito en parte sobre un sector fiable del origen.
    Modified,
    /// Sector escrito en parte sobre un sector **no fiable** del origen (ilegible o saltado): los
    /// bytes no escritos son el patrón de relleno. No es fiable.
    ModifiedOverFill(SectorState),
}

impl CombinedState {
    /// `false` solo si alguno de sus bytes es un patrón de relleno.
    pub fn is_trustworthy(self) -> bool {
        match self {
            CombinedState::Source(s) => s.is_trustworthy(),
            CombinedState::Modified => true,
            CombinedState::ModifiedOverFill(_) => false,
        }
    }

    pub fn is_modified(self) -> bool {
        !matches!(self, CombinedState::Source(_))
    }

    /// Nombre estable (JSON).
    pub fn name(self) -> &'static str {
        match self {
            CombinedState::Source(SectorState::Read) => "read",
            CombinedState::Source(SectorState::Recovered) => "recovered",
            CombinedState::Source(SectorState::Unreadable) => "unreadable",
            CombinedState::Source(SectorState::Skipped) => "skipped",
            CombinedState::Source(SectorState::Sparse) => "sparse",
            CombinedState::Modified => "modified",
            CombinedState::ModifiedOverFill(_) => "modified_over_fill",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Change {
    lba: u64,
    before: Option<VersionId>,
    after: VersionId,
}

struct Step {
    label: String,
    changes: Vec<Change>,
}

/// Punto de restauración: nombre y posición del historial (pasos aplicados).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePoint {
    pub name: String,
    pub position: usize,
}

/// Paso del historial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepInfo {
    pub label: String,
    pub sectors: u64,
    pub first_lba: u64,
    pub last_lba: u64,
    /// `true` si está aplicado (anterior a la posición actual); `false` si se puede rehacer.
    pub applied: bool,
}

/// Resumen del conjunto de cambios.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub modified_sectors: u64,
    /// Sectores modificados que solo están escritos en parte.
    pub partial_sectors: u64,
    pub steps: usize,
    pub position: usize,
    pub restore_points: usize,
    /// Versiones de sector vivas (estado actual e historial).
    pub versions: usize,
    pub resident_bytes: usize,
    pub spilled_bytes: u64,
    /// Hay versiones que se leen del fichero de cambios guardado o cargado.
    pub file_backed: bool,
}

/// Comparación de un tramo modificado con el origen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunComparison {
    pub lba: u64,
    pub count: u64,
    /// Bytes escritos por el usuario en el tramo.
    pub bytes_written: u64,
    /// Bytes escritos que difieren de un byte **fiable** del origen.
    pub bytes_changed: u64,
    /// Sectores del tramo cuyo original no es fiable (no se puede decir si cambian).
    pub untrusted_source_sectors: u64,
    pub partial_sectors: u64,
}

/// Resultado de guardar el fichero de cambios.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveReport {
    pub path: PathBuf,
    pub bytes: u64,
    pub versions: u64,
    pub steps: u64,
}

/// Capa de cambios diferidos sobre un origen de solo lectura. Implementa [`BlockDevice`]: la
/// lectura combinada es exacta byte a byte y nunca escribe en el origen.
pub struct ChangeLayer {
    source: Arc<dyn BlockDevice>,
    ss: usize,
    sectors: u64,
    fingerprint: Option<[u8; 32]>,
    description: String,
    store: Store,
    current: BTreeMap<u64, VersionId>,
    steps: Vec<Step>,
    cursor: usize,
    points: Vec<RestorePoint>,
    limits: Limits,
}

fn mask_get(mask: &[u8], i: usize) -> bool {
    mask[i / 8] & (1 << (i % 8)) != 0
}

fn mask_set(mask: &mut [u8], from: usize, to: usize) {
    for i in from..to {
        mask[i / 8] |= 1 << (i % 8);
    }
}

fn invalid(m: impl Into<String>) -> ChangeError {
    ChangeError::InvalidArgument(m.into())
}

/// Huella del origen: SHA-256 del tamaño, del sector y de los primeros 16 sectores leídos en
/// modo estricto. `None` si alguno no se puede leer.
fn fingerprint(src: &dyn BlockDevice) -> Option<[u8; 32]> {
    let n = src.sector_count().min(FINGERPRINT_SECTORS);
    let mut h = Sha256::new();
    h.update(src.size().to_le_bytes());
    h.update(src.sector_size().to_le_bytes());
    if n > 0 {
        let mut buf = vec![0u8; n as usize * src.sector_size() as usize];
        src.read_sectors(0, n, &mut buf).ok()?;
        h.update(&buf);
    }
    Some(h.finalize().into())
}

/// Tramos contiguos de una secuencia creciente de sectores.
fn runs_of(lbas: impl Iterator<Item = u64>) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for l in lbas {
        match out.last_mut() {
            Some((s, n)) if *s + *n == l => *n += 1,
            _ => out.push((l, 1)),
        }
    }
    out
}

impl ChangeLayer {
    /// Capa vacía sobre `source`. `description` (informativa) se guarda en el fichero.
    pub fn new(source: Arc<dyn BlockDevice>, description: &str, limits: Limits) -> Result<Self> {
        let ss = source.sector_size();
        mr_io::validate_sector_size(ss)?;
        let fingerprint = fingerprint(source.as_ref());
        Ok(Self {
            ss: ss as usize,
            sectors: source.sector_count(),
            fingerprint,
            description: format::truncate_utf8(description, MAX_DESCRIPTION_BYTES).to_string(),
            store: Store::new(ss as usize, limits.mem_budget, limits.spill_dir.clone()),
            source,
            current: BTreeMap::new(),
            steps: Vec::new(),
            cursor: 0,
            points: Vec::new(),
            limits,
        })
    }

    /// Carga y valida un fichero de cambios (solo lectura) para `source`. El fichero se admite con
    /// la política de rutas (ADR-014: solo ficheros normales) y queda abierto: los datos de los
    /// sectores se leen de él cuando hacen falta. Rechaza un fichero de otro origen (tamaño,
    /// sector o huella de los primeros sectores distintos; si la huella no se puede comprobar,
    /// también).
    pub fn load(source: Arc<dyn BlockDevice>, path: &Path, limits: Limits) -> Result<Self> {
        let canon = mr_io::path_policy::admit(path)?;
        let file = mr_io::path_policy::open_regular_file(&canon)?;
        let parsed = format::parse(BufReader::new(&file), &limits)?;
        let h = &parsed.header;
        let mut layer = Self::new(source, &h.description, limits)?;
        if u64::from(h.sector_size) != layer.ss as u64 || h.source_size != layer.source.size() {
            return Err(ChangeError::SourceMismatch(format!(
                "el fichero es de un origen de {} bytes con sectores de {} y este tiene {} bytes con \
                 sectores de {}",
                h.source_size,
                h.sector_size,
                layer.source.size(),
                layer.ss
            )));
        }
        if let Some(fp) = h.fingerprint {
            match layer.fingerprint {
                Some(mine) if mine == fp => {}
                Some(_) => {
                    return Err(ChangeError::SourceMismatch(
                        "los primeros sectores del origen no coinciden".into(),
                    ))
                }
                None => {
                    return Err(ChangeError::SourceMismatch(
                        "los primeros sectores del origen no se pueden leer para comprobarlo"
                            .into(),
                    ))
                }
            }
        }
        layer.fingerprint = h.fingerprint.or(layer.fingerprint);
        let ids: Vec<VersionId> = parsed
            .versions
            .iter()
            .map(|v| layer.store.insert_backing(v.partial, v.offset))
            .collect();
        for s in &parsed.steps {
            layer.steps.push(Step {
                label: s.label.clone(),
                changes: s
                    .changes
                    .iter()
                    .map(|&(lba, before, after)| Change {
                        lba,
                        before: before.map(|b| ids[b as usize]),
                        after: ids[after as usize],
                    })
                    .collect(),
            });
        }
        layer.store.set_backing(file);
        for _ in 0..h.cursor {
            layer.redo_inner();
        }
        layer.points = parsed
            .points
            .iter()
            .map(|(name, pos)| RestorePoint {
                name: name.clone(),
                position: *pos as usize,
            })
            .collect();
        Ok(layer)
    }

    pub fn source(&self) -> &Arc<dyn BlockDevice> {
        &self.source
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    // -----------------------------------------------------------------------------------------
    // Edición
    // -----------------------------------------------------------------------------------------

    /// Escribe `data` en el desplazamiento `offset` de la vista combinada como un paso nuevo del
    /// historial (descarta lo que se pudiera rehacer y los puntos de restauración posteriores).
    /// Solo sectores completos del origen (los bytes finales que no completan un sector no se
    /// pueden modificar). Atómica: si falla, nada cambia.
    pub fn write(&mut self, offset: u64, data: &[u8], label: &str) -> Result<()> {
        ensure_writable(WriteOp::Edit)?;
        if data.is_empty() {
            return Err(invalid("escritura vacía"));
        }
        if data.len() > MAX_WRITE_BYTES {
            return Err(invalid(format!(
                "escritura de {} bytes (máximo {MAX_WRITE_BYTES})",
                data.len()
            )));
        }
        if label.len() > MAX_LABEL_BYTES {
            return Err(invalid(format!(
                "etiqueta de {} bytes (máximo {MAX_LABEL_BYTES})",
                label.len()
            )));
        }
        let ss = self.ss as u64;
        let limit = self.sectors * ss;
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|e| *e <= limit)
            .ok_or_else(|| {
                invalid(format!(
                    "escritura fuera de los sectores del origen: desplazamiento {offset}, {} bytes \
                     (sectores completos: {limit} bytes)",
                    data.len()
                ))
            })?;
        if self.cursor + 1 > self.limits.max_steps {
            return Err(ChangeError::LimitExceeded {
                what: "pasos del historial (consolide el historial)",
                limit: self.limits.max_steps as u64,
            });
        }
        let first = offset / ss;
        let last = (end - 1) / ss;
        let n = (last - first + 1) as usize;
        let redo: usize = self.steps[self.cursor..]
            .iter()
            .map(|s| s.changes.len())
            .sum();
        let max = self.limits.effective_max_versions();
        if self.store.live() - redo + n > max {
            return Err(ChangeError::LimitExceeded {
                what: "versiones de sector (consolide o descarte el historial)",
                limit: max as u64,
            });
        }
        let mut changes: Vec<Change> = Vec::with_capacity(n);
        let mut blob = vec![0u8; self.ss + self.ss / 8];
        for lba in first..=last {
            let s0 = lba * ss;
            let a = (offset.max(s0) - s0) as usize;
            let b = (end.min(s0 + ss) - s0) as usize;
            let src = &data[(s0 + a as u64 - offset) as usize..(s0 + b as u64 - offset) as usize];
            let before = self.current.get(&lba).copied();
            match self.new_version(before, a, b, src, &mut blob) {
                Ok(after) => changes.push(Change { lba, before, after }),
                Err(e) => {
                    for c in &changes {
                        self.store.free(c.after);
                    }
                    return Err(e);
                }
            }
        }
        self.truncate_redo();
        for c in &changes {
            self.current.insert(c.lba, c.after);
        }
        self.steps.push(Step {
            label: label.to_string(),
            changes,
        });
        self.cursor += 1;
        Ok(())
    }

    fn new_version(
        &mut self,
        before: Option<VersionId>,
        a: usize,
        b: usize,
        src: &[u8],
        blob: &mut [u8],
    ) -> Result<VersionId> {
        let ss = self.ss;
        if a == 0 && b == ss {
            return self.store.insert(false, src);
        }
        blob.fill(0);
        if let Some(v) = before {
            if self.store.partial(v) {
                self.store.load(v, blob)?;
            } else {
                self.store.load(v, &mut blob[..ss])?;
                blob[ss..].fill(0xFF);
            }
        }
        blob[a..b].copy_from_slice(src);
        mask_set(&mut blob[ss..], a, b);
        if blob[ss..].iter().all(|&m| m == 0xFF) {
            self.store.insert(false, &blob[..ss])
        } else {
            self.store.insert(true, blob)
        }
    }

    /// Escribe sectores completos desde `lba`.
    pub fn write_sectors(&mut self, lba: u64, data: &[u8], label: &str) -> Result<()> {
        if !data.len().is_multiple_of(self.ss) {
            return Err(invalid("la longitud no es un múltiplo del sector"));
        }
        let off = lba
            .checked_mul(self.ss as u64)
            .ok_or_else(|| invalid("LBA fuera del origen"))?;
        self.write(off, data, label)
    }

    fn truncate_redo(&mut self) {
        for step in self.steps.drain(self.cursor..) {
            for c in step.changes {
                self.store.free(c.after);
            }
        }
        let cur = self.cursor;
        self.points.retain(|p| p.position <= cur);
    }

    fn undo_inner(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        for c in &self.steps[self.cursor].changes {
            match c.before {
                Some(b) => self.current.insert(c.lba, b),
                None => self.current.remove(&c.lba),
            };
        }
        true
    }

    fn redo_inner(&mut self) -> bool {
        if self.cursor == self.steps.len() {
            return false;
        }
        for c in &self.steps[self.cursor].changes {
            self.current.insert(c.lba, c.after);
        }
        self.cursor += 1;
        true
    }

    /// Deshace el último paso aplicado. `false` si no había nada que deshacer.
    pub fn undo(&mut self) -> Result<bool> {
        ensure_writable(WriteOp::Undo)?;
        Ok(self.undo_inner())
    }

    /// Rehace el siguiente paso. `false` si no había nada que rehacer.
    pub fn redo(&mut self) -> Result<bool> {
        ensure_writable(WriteOp::Redo)?;
        Ok(self.redo_inner())
    }

    /// Va a la posición `position` del historial (0 = sin cambios aplicados).
    pub fn goto(&mut self, position: usize) -> Result<()> {
        ensure_writable(WriteOp::Restore)?;
        if position > self.steps.len() {
            return Err(invalid(format!(
                "posición {position} fuera del historial (0 a {})",
                self.steps.len()
            )));
        }
        while self.cursor > position {
            self.undo_inner();
        }
        while self.cursor < position {
            self.redo_inner();
        }
        Ok(())
    }

    pub fn can_undo(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_redo(&self) -> bool {
        self.cursor < self.steps.len()
    }

    /// Posición actual (pasos aplicados).
    pub fn position(&self) -> usize {
        self.cursor
    }

    /// Crea un punto de restauración con nombre en la posición actual.
    pub fn create_restore_point(&mut self, name: &str) -> Result<()> {
        ensure_writable(WriteOp::RestorePoint)?;
        if name.is_empty() || name.len() > MAX_POINT_NAME_BYTES {
            return Err(invalid(format!(
                "el nombre del punto debe tener entre 1 y {MAX_POINT_NAME_BYTES} bytes"
            )));
        }
        if self.points.iter().any(|p| p.name == name) {
            return Err(invalid(format!("ya existe el punto «{name}»")));
        }
        if self.points.len() >= MAX_RESTORE_POINTS {
            return Err(ChangeError::LimitExceeded {
                what: "puntos de restauración",
                limit: MAX_RESTORE_POINTS as u64,
            });
        }
        self.points.push(RestorePoint {
            name: name.to_string(),
            position: self.cursor,
        });
        Ok(())
    }

    /// Borra un punto de restauración. `false` si no existía.
    pub fn delete_restore_point(&mut self, name: &str) -> Result<bool> {
        ensure_writable(WriteOp::RestorePoint)?;
        let n = self.points.len();
        self.points.retain(|p| p.name != name);
        Ok(self.points.len() != n)
    }

    /// Vuelve al estado de un punto de restauración (deshaciendo o rehaciendo).
    pub fn restore(&mut self, name: &str) -> Result<()> {
        let pos = self
            .points
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.position)
            .ok_or_else(|| invalid(format!("no existe el punto «{name}»")))?;
        self.goto(pos)
    }

    pub fn restore_points(&self) -> &[RestorePoint] {
        &self.points
    }

    /// Consolida el historial: conserva el estado actual como un único paso (`label`) y libera
    /// todas las versiones intermedias, lo que se podía rehacer y los puntos de restauración.
    pub fn flatten(&mut self, label: &str) -> Result<()> {
        ensure_writable(WriteOp::Flatten)?;
        if label.len() > MAX_LABEL_BYTES {
            return Err(invalid("etiqueta demasiado larga"));
        }
        let keep: HashSet<VersionId> = self.current.values().copied().collect();
        for step in std::mem::take(&mut self.steps) {
            for c in step.changes {
                if !keep.contains(&c.after) {
                    self.store.free(c.after);
                }
            }
        }
        self.points.clear();
        if self.current.is_empty() {
            self.cursor = 0;
        } else {
            self.steps.push(Step {
                label: label.to_string(),
                changes: self
                    .current
                    .iter()
                    .map(|(&lba, &after)| Change {
                        lba,
                        before: None,
                        after,
                    })
                    .collect(),
            });
            self.cursor = 1;
        }
        Ok(())
    }

    /// Descarta todos los cambios y todo el historial (irreversible).
    pub fn discard(&mut self) -> Result<()> {
        ensure_writable(WriteOp::Discard)?;
        self.store.clear();
        self.current.clear();
        self.steps.clear();
        self.cursor = 0;
        self.points.clear();
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Consulta
    // -----------------------------------------------------------------------------------------

    pub fn is_modified(&self) -> bool {
        !self.current.is_empty()
    }

    pub fn summary(&self) -> Summary {
        Summary {
            modified_sectors: self.current.len() as u64,
            partial_sectors: self
                .current
                .values()
                .filter(|v| self.store.partial(**v))
                .count() as u64,
            steps: self.steps.len(),
            position: self.cursor,
            restore_points: self.points.len(),
            versions: self.store.live(),
            resident_bytes: self.store.resident_bytes(),
            spilled_bytes: self.store.spilled_bytes(),
            file_backed: self.store.has_backing(),
        }
    }

    pub fn history(&self) -> Vec<StepInfo> {
        self.steps
            .iter()
            .enumerate()
            .map(|(i, s)| StepInfo {
                label: s.label.clone(),
                sectors: s.changes.len() as u64,
                first_lba: s.changes.first().map_or(0, |c| c.lba),
                last_lba: s.changes.last().map_or(0, |c| c.lba),
                applied: i < self.cursor,
            })
            .collect()
    }

    /// Tramos `(lba, nº)` de sectores modificados en el estado actual.
    pub fn modified_runs(&self) -> Vec<(u64, u64)> {
        runs_of(self.current.keys().copied())
    }

    /// Tramos de sectores cuyo contenido difiere entre las posiciones `from` y `to` del
    /// historial (versiones distintas).
    pub fn diff(&self, from: usize, to: usize) -> Result<Vec<(u64, u64)>> {
        let n = self.steps.len();
        if from > n || to > n {
            return Err(invalid(format!("posición fuera del historial (0 a {n})")));
        }
        let (lo, hi) = (from.min(to), from.max(to));
        let mut m: BTreeMap<u64, (Option<VersionId>, VersionId)> = BTreeMap::new();
        for s in &self.steps[lo..hi] {
            for c in &s.changes {
                m.entry(c.lba).or_insert((c.before, c.after)).1 = c.after;
            }
        }
        Ok(runs_of(
            m.into_iter()
                .filter(|(_, (a, b))| *a != Some(*b))
                .map(|(l, _)| l),
        ))
    }

    /// Lectura combinada de `count` sectores desde `lba` con el estado de cada sector. Los
    /// sectores que hace falta leer del origen (sin cambios o escritos en parte) se leen con
    /// `policy` (mapa de validez de `mr_io::resilient`); los escritos por completo no se leen.
    pub fn read_mapped(
        &self,
        lba: u64,
        count: u64,
        policy: &ReadPolicy,
    ) -> Result<(Vec<u8>, Vec<CombinedState>)> {
        let (_, len) = sector_span(self, lba, count)?;
        let ss = self.ss;
        let end = lba + count;
        let mut data = vec![0u8; len];
        let mut states = vec![CombinedState::Source(SectorState::Read); count as usize];
        let mut need: Vec<(u64, u64)> = Vec::new();
        let mut add = |s: u64, n: u64| match need.last_mut() {
            Some((ps, pn)) if *ps + *pn == s => *pn += n,
            _ => need.push((s, n)),
        };
        let mut p = lba;
        for (&l, &v) in self.current.range(lba..end) {
            if l > p {
                add(p, l - p);
            }
            if self.store.partial(v) {
                add(l, 1);
            }
            p = l + 1;
        }
        if p < end {
            add(p, end - p);
        }
        for (s, n) in need {
            let (d, st) = read_sectors_mapped(self.source.as_ref(), s, n, policy)?;
            let i = (s - lba) as usize;
            data[i * ss..(i + n as usize) * ss].copy_from_slice(&d);
            for (k, x) in st.into_iter().enumerate() {
                states[i + k] = CombinedState::Source(x);
            }
        }
        let mut blob = vec![0u8; ss + ss / 8];
        for (&l, &v) in self.current.range(lba..end) {
            let i = (l - lba) as usize;
            let dst = &mut data[i * ss..(i + 1) * ss];
            if self.store.partial(v) {
                self.store.load(v, &mut blob)?;
                let mask = &blob[ss..];
                for (k, d) in dst.iter_mut().enumerate() {
                    if mask_get(mask, k) {
                        *d = blob[k];
                    }
                }
                let base = match states[i] {
                    CombinedState::Source(s) => s,
                    _ => SectorState::Read,
                };
                states[i] = if base.is_trustworthy() {
                    CombinedState::Modified
                } else {
                    CombinedState::ModifiedOverFill(base)
                };
            } else {
                self.store.load(v, &mut blob[..ss])?;
                dst.copy_from_slice(&blob[..ss]);
                states[i] = CombinedState::Modified;
            }
        }
        Ok((data, states))
    }

    /// Compara cada tramo modificado con el origen (leído con `policy`).
    pub fn compare_with_source(&self, policy: &ReadPolicy) -> Result<Vec<RunComparison>> {
        let ss = self.ss;
        let chunk = (MAX_READ_REQUEST / ss).min(2048) as u64;
        let mut out = Vec::new();
        let mut blob = vec![0u8; ss + ss / 8];
        for (start, count) in self.modified_runs() {
            let mut r = RunComparison {
                lba: start,
                count,
                bytes_written: 0,
                bytes_changed: 0,
                untrusted_source_sectors: 0,
                partial_sectors: 0,
            };
            let mut l = start;
            while l < start + count {
                let n = chunk.min(start + count - l);
                let (src, st) = read_sectors_mapped(self.source.as_ref(), l, n, policy)?;
                for k in 0..n as usize {
                    let v = self.current[&(l + k as u64)];
                    let partial = self.store.partial(v);
                    let bl = self.store.blob_len(partial);
                    self.store.load(v, &mut blob[..bl])?;
                    let trusted = st[k].is_trustworthy();
                    if !trusted {
                        r.untrusted_source_sectors += 1;
                    }
                    if partial {
                        r.partial_sectors += 1;
                    }
                    let s = &src[k * ss..(k + 1) * ss];
                    for (j, &orig) in s.iter().enumerate() {
                        if partial && !mask_get(&blob[ss..], j) {
                            continue;
                        }
                        r.bytes_written += 1;
                        if trusted && blob[j] != orig {
                            r.bytes_changed += 1;
                        }
                    }
                }
                l += n;
            }
            out.push(r);
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------------------------
    // Fichero de cambios
    // -----------------------------------------------------------------------------------------

    /// Escribe el conjunto de cambios completo (historial, posición y puntos incluidos) en `out`
    /// y lo publica con `publish`, que devuelve la ruta final (en `mr-api`, la confirmación de
    /// `create_output`). Después, los datos de todas las versiones se leen del fichero publicado
    /// y se libera la memoria y el desbordamiento. Si algo falla, la capa no cambia.
    pub fn save<W: Write>(
        &mut self,
        out: W,
        publish: impl FnOnce(W) -> std::io::Result<PathBuf>,
    ) -> Result<SaveReport> {
        ensure_writable(WriteOp::Save)?;
        let mut enc = Encoder::new(out);
        let nv: usize = self.steps.iter().map(|s| s.changes.len()).sum();
        enc.header(&Header {
            sector_size: self.ss as u32,
            source_size: self.source.size(),
            source_sectors: self.sectors,
            fingerprint: self.fingerprint,
            versions: nv as u64,
            steps: self.steps.len() as u64,
            cursor: self.cursor as u64,
            points: self.points.len() as u32,
            description: self.description.clone(),
        })?;
        let mut offsets: Vec<(VersionId, u64)> = Vec::with_capacity(nv);
        let mut index: std::collections::HashMap<VersionId, u64> =
            std::collections::HashMap::with_capacity(nv);
        let mut blob = vec![0u8; self.ss + self.ss / 8];
        for s in &self.steps {
            for c in &s.changes {
                let partial = self.store.partial(c.after);
                let bl = self.store.blob_len(partial);
                self.store.load(c.after, &mut blob[..bl])?;
                let off = enc.version(c.lba, partial, &blob[..bl])?;
                index.insert(c.after, offsets.len() as u64);
                offsets.push((c.after, off));
            }
        }
        for s in &self.steps {
            let ch: Vec<(u64, u64, u64)> = s
                .changes
                .iter()
                .map(|c| {
                    (
                        c.lba,
                        c.before.map_or(format::NONE, |b| index[&b]),
                        index[&c.after],
                    )
                })
                .collect();
            enc.step(&s.label, &ch)?;
        }
        for p in &self.points {
            enc.point(p.position as u64, &p.name)?;
        }
        let (w, len) = enc.finish()?;
        let path = publish(w)?;
        let canon = mr_io::path_policy::admit(&path)?;
        let file = mr_io::path_policy::open_regular_file(&canon)?;
        let actual = file.metadata()?.len();
        if actual != len {
            return Err(ChangeError::Io(IoError::Io(std::io::Error::other(
                format!("el fichero publicado mide {actual} bytes y se escribieron {len}"),
            ))));
        }
        self.store.rebase(file, &offsets);
        Ok(SaveReport {
            path,
            bytes: len,
            versions: nv as u64,
            steps: self.steps.len() as u64,
        })
    }
}

impl BlockDevice for ChangeLayer {
    fn size(&self) -> u64 {
        self.source.size()
    }

    fn sector_size(&self) -> u32 {
        self.ss as u32
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> mr_io::Result<()> {
        let size = self.source.size();
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|e| *e <= size)
            .ok_or(IoError::OutOfBounds {
                offset,
                len: buf.len(),
                size,
            })?;
        if buf.is_empty() {
            return Ok(());
        }
        let ss = self.ss as u64;
        let mut cur = offset;
        let mut blob = vec![0u8; self.ss + self.ss / 8];
        for (&lba, &v) in self.current.range(offset / ss..end.div_ceil(ss)) {
            let s0 = lba * ss;
            if cur < s0 {
                self.source.read_at(
                    cur,
                    &mut buf[(cur - offset) as usize..(s0 - offset) as usize],
                )?;
                cur = s0;
            }
            let b = end.min(s0 + ss);
            let partial = self.store.partial(v);
            let bl = self.store.blob_len(partial);
            self.store
                .load(v, &mut blob[..bl])
                .map_err(|e| IoError::Read {
                    offset: cur,
                    len: (b - cur) as usize,
                    source: e,
                })?;
            let (ia, ib) = ((cur - s0) as usize, (b - s0) as usize);
            let dst = &mut buf[(cur - offset) as usize..(b - offset) as usize];
            if partial {
                let mask = &blob[self.ss..bl];
                // Los bytes no escritos vienen del origen (si es ilegible, la lectura falla).
                if (ia..ib).any(|i| !mask_get(mask, i)) {
                    self.source.read_at(cur, dst)?;
                }
                for i in ia..ib {
                    if mask_get(mask, i) {
                        dst[i - ia] = blob[i];
                    }
                }
            } else {
                dst.copy_from_slice(&blob[ia..ib]);
            }
            cur = b;
        }
        if cur < end {
            self.source
                .read_at(cur, &mut buf[(cur - offset) as usize..])?;
        }
        Ok(())
    }

    /// Asignación del origen con los sectores modificados como `Data`.
    fn allocation(&self, lba: u64, count: u64) -> mr_io::Result<Vec<AllocationRun>> {
        let runs = self.source.allocation(lba, count)?;
        if self
            .current
            .range(lba..lba.saturating_add(count))
            .next()
            .is_none()
        {
            return Ok(runs);
        }
        let mut out: Vec<AllocationRun> = Vec::with_capacity(runs.len());
        let mut push = |s: u64, n: u64, a: Allocation| {
            if n == 0 {
                return;
            }
            match out.last_mut() {
                Some((ps, pn, pa)) if *pa == a && *ps + *pn == s => *pn += n,
                _ => out.push((s, n, a)),
            }
        };
        for (s, n, a) in runs {
            if a == Allocation::Data {
                push(s, n, a);
                continue;
            }
            let mut p = s;
            for &m in self.current.range(s..s + n).map(|(k, _)| k) {
                push(p, m - p, Allocation::Sparse);
                push(m, 1, Allocation::Data);
                p = m + 1;
            }
            push(p, s + n - p, Allocation::Sparse);
        }
        Ok(out)
    }
}
