//! Dispositivo RAID virtual: mapeo, lectura con reconstrucción y asignación (INV-03b §6 y §7).

use crate::config::{MemberSpec, RaidConfig};
use crate::gf;
use crate::table::{Cell, RotationTable};
use crate::{Level, QOrder, RaidError};
use mr_io::{Allocation, AllocationRun, BlockDevice, IoError, RangeView};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Longitud máxima de un segmento de lectura dentro de un bloque.
pub const MAX_SEGMENT_BYTES: usize = 1024 * 1024;
/// Memoria de trabajo máxima de una reconstrucción (todos los miembros de una fila).
pub const MAX_WORKING_BYTES: usize = 16 * 1024 * 1024;

/// Contadores de la sesión (cada lectura cuenta; una relectura del lector tolerante vuelve a
/// contar los mismos sectores).
#[derive(Debug, Default)]
struct Counters {
    reconstructed: AtomicU64,
    unrecoverable: AtomicU64,
    member_errors: AtomicU64,
}

/// Instantánea de los contadores de lectura.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RaidStats {
    /// Sectores entregados reconstruidos (paridad o copia de RAID-1) en vez de leídos de su
    /// miembro.
    pub reconstructed_sectors: u64,
    /// Sectores pedidos que no se pudieron leer ni reconstruir (la lectura falló).
    pub unrecoverable_sectors: u64,
    /// Lecturas de miembros que fallaron (también las que después se reconstruyeron).
    pub member_read_errors: u64,
}

/// Miembro abierto.
struct Member {
    /// Vista sobre la parte disponible del miembro (`None` = ausente).
    dev: Option<Arc<dyn BlockDevice>>,
    /// Sectores que el array espera del miembro.
    nominal: Option<u64>,
    /// Sectores realmente disponibles (≤ `nominal`).
    available: u64,
}

enum Geometry {
    Striped {
        table: RotationTable,
        chunk: u64,
        /// Filas físicas útiles.
        rows: u64,
    },
    Mirror,
    /// Inicio lógico (bytes) de cada miembro; el último elemento es el tamaño.
    Concat {
        starts: Vec<u64>,
    },
}

/// RAID virtual de solo lectura.
pub struct RaidDevice {
    config: RaidConfig,
    geometry: Geometry,
    members: Vec<Member>,
    sector_size: u32,
    size: u64,
    segment: usize,
    counters: Counters,
}

/// Resultado de leer un tramo alineado de un miembro: `true` = sector borrado (ausente, fuera de
/// lo disponible o ilegible).
pub(crate) type Erased = Vec<bool>;

fn is_erasure(e: &IoError) -> bool {
    matches!(e, IoError::Read { .. } | IoError::Io(_))
}

fn unrecoverable(offset: u64, len: usize, sector: u64, why: &str) -> IoError {
    IoError::Read {
        offset,
        len,
        source: std::io::Error::other(format!(
            "RAID: el sector lógico {sector} no se puede leer ni reconstruir ({why})"
        )),
    }
}

impl RaidDevice {
    /// Construye el RAID con los miembros ya abiertos: `members[i]` corresponde a
    /// `config.members[i]` y debe ser `None` exactamente cuando ese miembro es ausente.
    pub fn new(
        config: &RaidConfig,
        members: Vec<Option<Arc<dyn BlockDevice>>>,
    ) -> Result<Self, RaidError> {
        let bad = |m: String| Err(RaidError::Config(m));
        let table = config.validate()?;
        if members.len() != config.members.len() {
            return bad(format!(
                "se han abierto {} miembros y la configuración tiene {}",
                members.len(),
                config.members.len()
            ));
        }
        // Tamaño de sector común.
        let mut ss = config.sector_size;
        for (i, (spec, dev)) in config.members.iter().zip(&members).enumerate() {
            match (spec.is_missing(), dev) {
                (true, None) => {}
                (false, Some(d)) => {
                    let s = d.sector_size();
                    match ss {
                        None => ss = Some(s),
                        Some(x) if x == s => {}
                        Some(x) => {
                            return bad(format!(
                                "el miembro {} tiene sectores de {s} bytes y el array de {x}",
                                i + 1
                            ))
                        }
                    }
                }
                (true, Some(_)) => {
                    return bad(format!(
                        "el miembro {} es ausente pero se ha abierto",
                        i + 1
                    ))
                }
                (false, None) => return bad(format!("falta abrir el miembro {}", i + 1)),
            }
        }
        let ss = ss.expect("hay al menos un miembro presente (validado)");
        mr_io::validate_sector_size(ss).map_err(|e| RaidError::Config(e.to_string()))?;
        let ss64 = u64::from(ss);
        let mut opened = Vec::with_capacity(members.len());
        for (i, (spec, dev)) in config.members.iter().zip(members).enumerate() {
            opened.push(open_member(i, spec, dev)?);
        }
        let nominal_min = || {
            opened
                .iter()
                .filter_map(|m| m.nominal)
                .min()
                .expect("hay al menos un miembro presente")
        };
        let (geometry, size) = match config.level {
            Level::Raid1 => {
                let size = nominal_min()
                    .checked_mul(ss64)
                    .ok_or_else(|| RaidError::Config("tamaño del array desbordado".into()))?;
                (Geometry::Mirror, size)
            }
            Level::Jbod => {
                let mut starts = vec![0u64];
                for m in &opened {
                    let bytes = m
                        .nominal
                        .expect("JBOD: tamaño validado")
                        .checked_mul(ss64)
                        .and_then(|b| b.checked_add(*starts.last().expect("inicio")))
                        .ok_or_else(|| RaidError::Config("tamaño del array desbordado".into()))?;
                    starts.push(bytes);
                }
                let size = *starts.last().expect("tamaño");
                (Geometry::Concat { starts }, size)
            }
            _ => {
                let table = table.expect("niveles con bloques tienen tabla");
                let chunk = config.chunk_bytes.expect("validado");
                if !chunk.is_multiple_of(ss64) {
                    return bad(format!(
                        "el tamaño de bloque {chunk} no es múltiplo del sector ({ss})"
                    ));
                }
                let rows = nominal_min() / (chunk / ss64);
                if rows == 0 {
                    return bad(format!(
                        "los miembros tienen menos sectores que un bloque de {chunk} bytes"
                    ));
                }
                let size = table
                    .data_blocks_in(rows)
                    .checked_mul(chunk)
                    .ok_or_else(|| RaidError::Config("tamaño del array desbordado".into()))?;
                (Geometry::Striped { table, chunk, rows }, size)
            }
        };
        if size == 0 {
            return bad("el array no tiene ningún sector".into());
        }
        let n = opened.len().max(1);
        let segment =
            (MAX_SEGMENT_BYTES.min(MAX_WORKING_BYTES / n) / ss as usize).max(1) * ss as usize;
        Ok(Self {
            config: config.clone(),
            geometry,
            members: opened,
            sector_size: ss,
            size,
            segment,
            counters: Counters::default(),
        })
    }

    /// Configuración con la que se construyó.
    pub fn config(&self) -> &RaidConfig {
        &self.config
    }

    /// Tabla de rotación (niveles con bloques).
    pub fn table(&self) -> Option<&RotationTable> {
        match &self.geometry {
            Geometry::Striped { table, .. } => Some(table),
            _ => None,
        }
    }

    /// Tamaño de bloque en bytes (niveles con bloques).
    pub fn chunk_bytes(&self) -> Option<u64> {
        match &self.geometry {
            Geometry::Striped { chunk, .. } => Some(*chunk),
            _ => None,
        }
    }

    /// Filas físicas útiles (niveles con bloques).
    pub fn rows(&self) -> Option<u64> {
        match &self.geometry {
            Geometry::Striped { rows, .. } => Some(*rows),
            _ => None,
        }
    }

    /// Número de miembros (incluidos los ausentes).
    pub fn member_count(&self) -> usize {
        self.members.len()
    }

    /// `true` si el miembro `i` está ausente (NULL).
    pub fn member_missing(&self, i: usize) -> bool {
        self.members[i].dev.is_none()
    }

    /// Sectores que faltan al final del miembro `i` respecto a lo que espera el array (0 si está
    /// completo o ausente).
    pub fn member_missing_sectors(&self, i: usize) -> u64 {
        let m = &self.members[i];
        match (&m.dev, m.nominal) {
            (Some(_), Some(n)) => n - m.available,
            _ => 0,
        }
    }

    /// Contadores de lectura de la sesión.
    pub fn stats(&self) -> RaidStats {
        RaidStats {
            reconstructed_sectors: self.counters.reconstructed.load(Ordering::Relaxed),
            unrecoverable_sectors: self.counters.unrecoverable.load(Ordering::Relaxed),
            member_read_errors: self.counters.member_errors.load(Ordering::Relaxed),
        }
    }

    /// Descripción legible (origen): nivel, disposición, bloque, miembros ausentes o truncados y
    /// contadores.
    pub fn describe(&self) -> String {
        let c = &self.config;
        let mut d = c.level.label().to_string();
        if let Some(l) = c.layout {
            d.push(' ');
            d.push_str(l.name());
        }
        if let Some(ch) = self.chunk_bytes() {
            d.push_str(&format!(", bloque {}", human(ch)));
        }
        if c.delay != 1 {
            d.push_str(&format!(", delay {}", c.delay));
        }
        if c.q_order == QOrder::Position {
            d.push_str(", Q posicional (DDF)");
        }
        if let Some(t) = self.table().filter(|_| c.level == Level::Custom) {
            d.push_str(&format!(
                ", tabla de {} filas y {} datos por periodo",
                t.rows(),
                t.data_per_period()
            ));
        }
        let missing: Vec<String> = (0..self.members.len())
            .filter(|&i| self.member_missing(i))
            .map(|i| (i + 1).to_string())
            .collect();
        d.push_str(&format!(", {} miembros", self.members.len()));
        if !missing.is_empty() {
            d.push_str(&format!(" (ausentes: {})", missing.join(", ")));
        }
        for i in 0..self.members.len() {
            let t = self.member_missing_sectors(i);
            if t > 0 {
                d.push_str(&format!(
                    "; miembro {} truncado: faltan {t} sectores (se tratan como ilegibles)",
                    i + 1
                ));
            }
        }
        let s = self.stats();
        if s.reconstructed_sectors + s.unrecoverable_sectors + s.member_read_errors > 0 {
            d.push_str(&format!(
                "; reconstruidos {} sectores, irrecuperables {}, lecturas de miembros fallidas {}",
                s.reconstructed_sectors, s.unrecoverable_sectors, s.member_read_errors
            ));
        }
        d
    }

    // -----------------------------------------------------------------------------------------
    // Lectura de miembros
    // -----------------------------------------------------------------------------------------

    /// Lee `buf` desde `off` del miembro `m` por la vía rápida. `Ok(false)` = borrado (ausente,
    /// fuera de lo disponible o error de lectura).
    fn try_read(&self, m: usize, off: u64, buf: &mut [u8]) -> mr_io::Result<bool> {
        let mem = &self.members[m];
        let Some(dev) = &mem.dev else {
            return Ok(false);
        };
        let avail = mem.available * u64::from(self.sector_size);
        if off.checked_add(buf.len() as u64).is_none_or(|e| e > avail) {
            return Ok(false);
        }
        match dev.read_at(off, buf) {
            Ok(()) => Ok(true),
            Err(e) if is_erasure(&e) => {
                self.counters.member_errors.fetch_add(1, Ordering::Relaxed);
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Lee sectores completos (`off` y `buf.len()` múltiplos del sector) del miembro `m` y
    /// devuelve qué sectores son borrados; si la lectura en bloque falla, relee sector a sector.
    pub(crate) fn read_member(&self, m: usize, off: u64, buf: &mut [u8]) -> mr_io::Result<Erased> {
        let ss = self.sector_size as usize;
        let n = buf.len() / ss;
        let mem = &self.members[m];
        let Some(dev) = &mem.dev else {
            return Ok(vec![true; n]);
        };
        let avail = mem.available * u64::from(self.sector_size);
        let readable = avail.saturating_sub(off).min(buf.len() as u64) as usize;
        let mut erased = vec![false; n];
        for e in erased.iter_mut().skip(readable / ss) {
            *e = true;
        }
        if readable == 0 {
            return Ok(erased);
        }
        match dev.read_at(off, &mut buf[..readable]) {
            Ok(()) => return Ok(erased),
            Err(e) if is_erasure(&e) => {
                self.counters.member_errors.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => return Err(e),
        }
        for (k, e) in erased.iter_mut().enumerate().take(readable / ss) {
            match dev.read_at(off + (k * ss) as u64, &mut buf[k * ss..(k + 1) * ss]) {
                Ok(()) => {}
                Err(err) if is_erasure(&err) => *e = true,
                Err(err) => return Err(err),
            }
        }
        Ok(erased)
    }

    // -----------------------------------------------------------------------------------------
    // Reconstrucción
    // -----------------------------------------------------------------------------------------

    /// Entrega `out` (desde el byte `u` del bloque físico `block`, fila `row` de la tabla, cuyo
    /// dato está en el miembro `target`) reconstruyendo cada sector borrado con la paridad de la
    /// fila. Falla si algún sector necesario no se puede reconstruir.
    #[allow(clippy::too_many_arguments)]
    fn reconstruct_striped(
        &self,
        table: &RotationTable,
        chunk: u64,
        row: usize,
        block: u64,
        u: u64,
        out: &mut [u8],
        target: usize,
        logical: u64,
    ) -> mr_io::Result<()> {
        let ss = u64::from(self.sector_size);
        let s0 = u / ss;
        let s1 = (u + out.len() as u64).div_ceil(ss);
        let len = ((s1 - s0) * ss) as usize;
        let base = block * chunk + s0 * ss;
        let cells = table.row(row);
        let mut bufs: Vec<Option<(Vec<u8>, Erased)>> = Vec::with_capacity(cells.len());
        for (m, c) in cells.iter().enumerate() {
            if *c == Cell::Unused {
                bufs.push(None);
                continue;
            }
            let mut b = vec![0u8; len];
            let e = self.read_member(m, base, &mut b)?;
            bufs.push(Some((b, e)));
        }
        let ssu = ss as usize;
        let mut sector = vec![0u8; ssu];
        let mut recovered = 0u64;
        let skip = (u - s0 * ss) as usize;
        let mut written = 0usize;
        for k in 0..(s1 - s0) as usize {
            let range = k * ssu..(k + 1) * ssu;
            let (tb, te) = bufs[target].as_ref().expect("el dato participa");
            if te[k] {
                if !recover_sector(table, row, &bufs, target, range.clone(), &mut sector) {
                    let first = logical / ss;
                    let lost = (s1 - s0) as usize - k;
                    self.counters
                        .unrecoverable
                        .fetch_add(lost as u64, Ordering::Relaxed);
                    return Err(unrecoverable(
                        logical,
                        out.len(),
                        first + k as u64,
                        "sin redundancia suficiente en la fila",
                    ));
                }
                recovered += 1;
            } else {
                sector.copy_from_slice(&tb[range]);
            }
            // Parte de este sector que pide `out`.
            let from = if k == 0 { skip } else { 0 };
            let take = (ssu - from).min(out.len() - written);
            out[written..written + take].copy_from_slice(&sector[from..from + take]);
            written += take;
        }
        self.counters
            .reconstructed
            .fetch_add(recovered, Ordering::Relaxed);
        Ok(())
    }

    /// RAID-1: cada sector borrado del primer miembro se toma de la primera copia fiable.
    fn reconstruct_mirror(&self, off: u64, out: &mut [u8]) -> mr_io::Result<()> {
        let ss = u64::from(self.sector_size);
        let s0 = off / ss;
        let s1 = (off + out.len() as u64).div_ceil(ss);
        let len = ((s1 - s0) * ss) as usize;
        let ssu = ss as usize;
        let mut copies = Vec::with_capacity(self.members.len());
        for m in 0..self.members.len() {
            let mut b = vec![0u8; len];
            let e = self.read_member(m, s0 * ss, &mut b)?;
            copies.push((b, e));
        }
        let primary = (0..self.members.len())
            .find(|&i| !self.member_missing(i))
            .expect("hay un miembro presente");
        let skip = (off - s0 * ss) as usize;
        let mut written = 0usize;
        let mut recovered = 0u64;
        for k in 0..(s1 - s0) as usize {
            let Some(src) = copies.iter().position(|(_, e)| !e[k]) else {
                let lost = (s1 - s0) as usize - k;
                self.counters
                    .unrecoverable
                    .fetch_add(lost as u64, Ordering::Relaxed);
                return Err(unrecoverable(
                    off,
                    out.len(),
                    s0 + k as u64,
                    "ninguna copia legible",
                ));
            };
            if src != primary {
                recovered += 1;
            }
            let from = if k == 0 { skip } else { 0 };
            let take = (ssu - from).min(out.len() - written);
            out[written..written + take]
                .copy_from_slice(&copies[src].0[k * ssu + from..k * ssu + from + take]);
            written += take;
        }
        self.counters
            .reconstructed
            .fetch_add(recovered, Ordering::Relaxed);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Ubicación
    // -----------------------------------------------------------------------------------------

    /// Tramo lógico desde `pos` (bytes): `(miembro, byte en el miembro, longitud máxima)`. En
    /// RAID-1 el miembro es el primero presente.
    fn locate(&self, pos: u64) -> (usize, u64, u64) {
        match &self.geometry {
            Geometry::Striped { table, chunk, .. } => {
                let (m, block, _) = table.map(pos / chunk);
                let u = pos % chunk;
                (m, block * chunk + u, chunk - u)
            }
            Geometry::Mirror => {
                let m = (0..self.members.len())
                    .find(|&i| !self.member_missing(i))
                    .expect("hay un miembro presente");
                (m, pos, self.size - pos)
            }
            Geometry::Concat { starts } => {
                // Último inicio ≤ pos (los miembros tienen tamaño > 0).
                let m = starts.partition_point(|&s| s <= pos) - 1;
                (m, pos - starts[m], starts[m + 1] - pos)
            }
        }
    }
}

/// Abre la vista de un miembro.
fn open_member(
    i: usize,
    spec: &MemberSpec,
    dev: Option<Arc<dyn BlockDevice>>,
) -> Result<Member, RaidError> {
    let Some(dev) = dev else {
        return Ok(Member {
            dev: None,
            nominal: spec.size_sectors,
            available: 0,
        });
    };
    let total = dev.sector_count();
    if spec.offset_sectors >= total {
        return Err(RaidError::Config(format!(
            "el desplazamiento del miembro {} ({} sectores) está fuera de la imagen ({total} \
             sectores)",
            i + 1,
            spec.offset_sectors
        )));
    }
    let available = total - spec.offset_sectors;
    let nominal = spec.size_sectors.unwrap_or(available);
    let available = available.min(nominal);
    let view = RangeView::new(dev, spec.offset_sectors, available)?;
    Ok(Member {
        dev: Some(Arc::new(view)),
        nominal: Some(nominal),
        available,
    })
}

/// Reconstruye el sector `range` del dato del miembro `target` en `out` con la redundancia de la
/// fila (§7.1): XOR con P si solo falta el dato; P y Q para dos borrados entre datos, P y Q.
/// `false` si no hay redundancia suficiente (nunca se usa un sector borrado como entrada).
fn recover_sector(
    table: &RotationTable,
    row: usize,
    bufs: &[Option<(Vec<u8>, Erased)>],
    target: usize,
    range: std::ops::Range<usize>,
    out: &mut [u8],
) -> bool {
    let k = range.start / out.len();
    let cells = table.row(row);
    let erased = |m: usize| bufs[m].as_ref().is_some_and(|(_, e)| e[k]);
    let data = |m: usize| &bufs[m].as_ref().expect("participa").0[range.clone()];
    let p = cells.iter().position(|c| *c == Cell::P);
    let q = cells.iter().position(|c| *c == Cell::Q);
    let lost: Vec<usize> = (0..cells.len())
        .filter(|&m| cells[m] != Cell::Unused && erased(m))
        .collect();
    let Some(p) = p else {
        return false;
    };
    let data_members = || (0..cells.len()).filter(|&m| matches!(cells[m], Cell::Data(_)));
    // Un borrado (el dato), o el dato y Q: XOR con P.
    let only_target_and = |other: Option<usize>| {
        lost.len() == other.map_or(1, |_| 2)
            && lost.contains(&target)
            && other.is_none_or(|o| lost.contains(&o))
    };
    if only_target_and(None) || q.is_some_and(|q| only_target_and(Some(q))) {
        out.copy_from_slice(data(p));
        for m in data_members().filter(|&m| m != target) {
            gf::xor_into(out, data(m));
        }
        return true;
    }
    let Some(q) = q else {
        return false;
    };
    if lost.len() != 2 || !lost.contains(&target) {
        return false;
    }
    let other = if lost[0] == target { lost[1] } else { lost[0] };
    let exp = |m: usize| u32::from(table.q_exponent(row, m));
    if other == p {
        // Dato y P: D = (Q ⊕ Σ g^e·D_otros) · g^-e_t.
        out.copy_from_slice(data(q));
        for m in data_members().filter(|&m| m != target) {
            gf::mul_acc(out, data(m), gf::pow_g(exp(m)));
        }
        gf::scale(out, gf::inv(gf::pow_g(exp(target))).expect("g^e ≠ 0"));
        return true;
    }
    // Dos datos: Pd = P ⊕ Σ otros, Qd = Q ⊕ Σ g^e·otros; Dt = (Qd ⊕ b·Pd) / (a ⊕ b).
    let a = gf::pow_g(exp(target));
    let b = gf::pow_g(exp(other));
    let mut pd = data(p).to_vec();
    out.copy_from_slice(data(q));
    for m in data_members().filter(|&m| m != target && m != other) {
        gf::xor_into(&mut pd, data(m));
        gf::mul_acc(out, data(m), gf::pow_g(exp(m)));
    }
    gf::mul_acc(out, &pd, b);
    gf::scale(out, gf::inv(a ^ b).expect("coeficientes distintos"));
    true
}

fn human(b: u64) -> String {
    if b.is_multiple_of(1024 * 1024) {
        format!("{} MiB", b / (1024 * 1024))
    } else if b.is_multiple_of(1024) {
        format!("{} KiB", b / 1024)
    } else {
        format!("{b} bytes")
    }
}

impl BlockDevice for RaidDevice {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> mr_io::Result<()> {
        let end = offset.checked_add(buf.len() as u64);
        if end.is_none_or(|e| e > self.size) {
            return Err(IoError::OutOfBounds {
                offset,
                len: buf.len(),
                size: self.size,
            });
        }
        let mut pos = offset;
        let mut done = 0usize;
        while done < buf.len() {
            let (m, moff, run) = self.locate(pos);
            let take = (buf.len() - done).min(self.segment).min(run as usize);
            let piece = &mut buf[done..done + take];
            if !self.try_read(m, moff, piece)? {
                match &self.geometry {
                    Geometry::Striped { table, chunk, .. } => {
                        let (_, block, row) = table.map(pos / chunk);
                        self.reconstruct_striped(
                            table,
                            *chunk,
                            row,
                            block,
                            pos % chunk,
                            piece,
                            m,
                            pos,
                        )?;
                    }
                    Geometry::Mirror => self.reconstruct_mirror(pos, piece)?,
                    Geometry::Concat { .. } => {
                        let ss = u64::from(self.sector_size);
                        let sectors = (pos + take as u64).div_ceil(ss) - pos / ss;
                        self.counters
                            .unrecoverable
                            .fetch_add(sectors, Ordering::Relaxed);
                        return Err(unrecoverable(
                            offset,
                            buf.len(),
                            pos / ss,
                            if self.member_missing(m) {
                                "miembro ausente en JBOD"
                            } else {
                                "JBOD sin redundancia"
                            },
                        ));
                    }
                }
            }
            done += take;
            pos += take as u64;
        }
        Ok(())
    }

    /// `Sparse` solo donde el miembro que guarda el dato está presente, su tramo está disponible
    /// y él mismo lo declara disperso; un miembro ausente, truncado o cuya asignación no se puede
    /// consultar es siempre `Data` (borrado que la lectura reconstruye o marca ilegible).
    fn allocation(&self, lba: u64, count: u64) -> mr_io::Result<Vec<AllocationRun>> {
        let total = self.sector_count();
        if count == 0 || lba.checked_add(count).is_none_or(|e| e > total) {
            return Err(IoError::InvalidRange { lba, count, total });
        }
        let ss = u64::from(self.sector_size);
        let mut runs: Vec<AllocationRun> = Vec::new();
        let push = |runs: &mut Vec<AllocationRun>, l: u64, c: u64, a: Allocation| {
            if let Some(last) = runs.last_mut() {
                if last.2 == a && last.0 + last.1 == l {
                    last.1 += c;
                    return;
                }
            }
            runs.push((l, c, a));
        };
        let mut s = lba;
        let end = lba + count;
        while s < end {
            let (m, moff, run) = self.locate(s * ss);
            let n = (run / ss).min(end - s);
            let mem = &self.members[m];
            let msec = moff / ss;
            let inside = msec + n <= mem.available;
            let member_runs = match (&mem.dev, inside) {
                (Some(dev), true) => dev.allocation(msec, n).ok().filter(|r| {
                    // Solo se acepta un mapa coherente que cubra exactamente el tramo.
                    let mut next = msec;
                    r.iter().all(|&(a, c, _)| {
                        let ok = a == next && c > 0;
                        next = a.saturating_add(c);
                        ok
                    }) && next == msec + n
                }),
                _ => None,
            };
            match member_runs {
                Some(r) => {
                    for (a, c, kind) in r {
                        push(&mut runs, s + (a - msec), c, kind);
                    }
                }
                None => push(&mut runs, s, n, Allocation::Data),
            }
            s += n;
        }
        Ok(runs)
    }
}

impl std::fmt::Debug for RaidDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RaidDevice")
            .field("description", &self.describe())
            .field("size", &self.size)
            .field("sector_size", &self.sector_size)
            .finish()
    }
}
