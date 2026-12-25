//! Tablas FAT: lectura de entradas con el mapa de validez, selección de copia y comparación (SC-10).
//!
//! - Las entradas se leen por páginas de [`PAGE_BYTES`] de cada copia con una caché acotada
//!   ([`MAX_CACHED_PAGES`]). Un byte de un sector no fiable (o fuera del origen) deja la entrada
//!   **ilegible**: nunca se interpreta su valor.
//! - Selección ([`FatSelection`]): `auto` (copia preferida y, por entrada, otra copia legible si el
//!   sector de la preferida no es fiable; nunca una copia anticuada, con el reflejo desactivado, ni
//!   una con la cabecera dañada), una copia concreta, o ninguna.
//! - Comparación ([`FatTable::compare`]): todas las copias página a página, con progreso y
//!   cancelación; por copia, sectores ilegibles, entradas reservadas o fuera de rango y cabecera;
//!   entre copias, entradas distintas y las primeras diferencias; libres según la copia preferida.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use mr_io::{BlockDevice, IoError};

use crate::boot::{BootSector, FatType};
use crate::read::{read_span, Span};

/// Bytes de una página de FAT en la caché.
pub const PAGE_BYTES: u64 = 64 * 1024;
/// Páginas en memoria como mucho (4 MiB).
pub const MAX_CACHED_PAGES: usize = 64;
/// Diferencias entre copias que se guardan (los recuentos son exactos).
pub const MAX_LISTED_DIFFERENCES: usize = 1000;

/// Valor interpretado de una entrada de la FAT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FatEntry {
    Free,
    Next(u32),
    /// Fin de cadena.
    Eoc,
    Bad,
    /// Valor 1 o reservado entre el máximo y el de defectuoso (no puede estar en una cadena).
    Reserved(u32),
    /// Apunta más allá del último clúster del volumen.
    OutOfRange(u32),
}

impl FatEntry {
    /// Interpreta el valor `v` (ya sin los 4 bits altos en FAT32).
    pub fn decode(v: u32, fat_type: FatType, max_cluster: u32) -> FatEntry {
        let (bad, eoc) = match fat_type {
            FatType::Fat12 => (0xFF7, 0xFF8),
            FatType::Fat16 => (0xFFF7, 0xFFF8),
            FatType::Fat32 => (0x0FFF_FFF7, 0x0FFF_FFF8),
        };
        match v {
            0 => FatEntry::Free,
            1 => FatEntry::Reserved(1),
            v if v >= eoc => FatEntry::Eoc,
            v if v == bad => FatEntry::Bad,
            v if v <= max_cluster => FatEntry::Next(v),
            // Entre el máximo y el de defectuoso: los valores por encima de 0x?FF0 están
            // reservados; los demás apuntan fuera del volumen.
            v if v >= bad - 7 => FatEntry::Reserved(v),
            v => FatEntry::OutOfRange(v),
        }
    }

    pub fn is_free(self) -> bool {
        self == FatEntry::Free
    }

    pub fn code(self) -> &'static str {
        match self {
            FatEntry::Free => "free",
            FatEntry::Next(_) => "next",
            FatEntry::Eoc => "eoc",
            FatEntry::Bad => "bad",
            FatEntry::Reserved(_) => "reserved",
            FatEntry::OutOfRange(_) => "out_of_range",
        }
    }
}

impl fmt::Display for FatEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FatEntry::Free => write!(f, "libre"),
            FatEntry::Next(c) => write!(f, "siguiente {c}"),
            FatEntry::Eoc => write!(f, "fin de cadena"),
            FatEntry::Bad => write!(f, "defectuoso"),
            FatEntry::Reserved(v) => write!(f, "reservado (0x{v:X})"),
            FatEntry::OutOfRange(v) => write!(f, "fuera del volumen ({v})"),
        }
    }
}

/// Qué tablas FAT se usan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FatSelection {
    /// La preferida (ver el módulo) y, por entrada, otra legible si su sector no es fiable (solo
    /// copias con la cabecera correcta y con el reflejo activado).
    #[default]
    Auto,
    /// Solo la copia `n` (desde 0: FAT1 = 0).
    Copy(u32),
    /// Ninguna: no hay cadenas; todo se lee como contiguo desde su clúster inicial (supuesto).
    None,
}

impl FatSelection {
    pub fn code(self) -> String {
        match self {
            FatSelection::Auto => "auto".into(),
            FatSelection::Copy(n) => format!("fat{}", n + 1),
            FatSelection::None => "none".into(),
        }
    }
}

/// Resultado de buscar una entrada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lookup {
    /// `None` si ninguna copia usable tiene esa entrada en sectores fiables.
    pub entry: Option<FatEntry>,
    /// Copia de la que salió (desde 0).
    pub copy: Option<u32>,
    /// `true` si salió de otra copia porque la preferida no era fiable (modo `auto`).
    pub fallback: bool,
}

/// Página de una copia de la FAT.
struct Page {
    span: Span,
}

/// Estado de la cabecera (`FAT[0]`, `FAT[1]`) de una copia.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadState {
    /// `FAT[0]` con el byte de medio y `FAT[1]` fin de cadena.
    Ok,
    /// Legible pero incoherente.
    Mismatch {
        fat0: u32,
        fat1: u32,
    },
    Unreadable,
}

impl HeadState {
    pub fn code(self) -> &'static str {
        match self {
            HeadState::Ok => "ok",
            HeadState::Mismatch { .. } => "mismatch",
            HeadState::Unreadable => "unreadable",
        }
    }
}

/// Acceso a las copias de la FAT de un volumen.
pub struct FatTable {
    dev: Arc<dyn BlockDevice>,
    boot: BootSector,
    retries: u32,
    selection: FatSelection,
    /// Copia preferida (en `auto` y en `copy`).
    preferred: Option<u32>,
    /// Copias que pueden sustituir a la preferida en `auto`, entrada a entrada.
    substitutes: Vec<u32>,
    cache: Mutex<HashMap<(u32, u64), Arc<Page>>>,
    fallbacks: std::sync::atomic::AtomicU64,
}

impl fmt::Debug for FatTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FatTable")
            .field("selection", &self.selection)
            .field("preferred", &self.preferred)
            .finish()
    }
}

/// Número de bytes que ocupa la entrada `c` y su desplazamiento dentro de la copia.
fn entry_bytes(fat_type: FatType, c: u32) -> (u64, usize) {
    let c = u64::from(c);
    match fat_type {
        FatType::Fat12 => (c + c / 2, 2),
        FatType::Fat16 => (c * 2, 2),
        FatType::Fat32 => (c * 4, 4),
    }
}

fn raw_value(fat_type: FatType, c: u32, b: &[u8]) -> u32 {
    match fat_type {
        FatType::Fat12 => {
            let v = u32::from(u16::from_le_bytes([b[0], b[1]]));
            if c & 1 == 0 {
                v & 0x0FFF
            } else {
                v >> 4
            }
        }
        FatType::Fat16 => u32::from(u16::from_le_bytes([b[0], b[1]])),
        FatType::Fat32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & 0x0FFF_FFFF,
    }
}

impl FatTable {
    pub(crate) fn new(
        dev: Arc<dyn BlockDevice>,
        boot: BootSector,
        retries: u32,
        selection: FatSelection,
    ) -> FatTable {
        FatTable {
            dev,
            boot,
            retries,
            selection,
            preferred: None,
            substitutes: Vec::new(),
            cache: Mutex::new(HashMap::new()),
            fallbacks: Default::default(),
        }
    }

    /// Fija la copia preferida y, según las cabeceras, las que pueden sustituirla. Con el reflejo
    /// desactivado (`ExtFlags` bit 7) las demás copias no se mantienen al día, y una copia con la
    /// cabecera dañada no es de fiar: sus entradas nunca se toman por las de la preferida.
    pub(crate) fn set_preferred(&mut self, p: Option<u32>, heads: &[HeadState]) {
        self.preferred = p;
        self.substitutes = if self.boot.active_fat().is_some() {
            Vec::new()
        } else {
            (0..self.boot.num_fats)
                .filter(|&k| Some(k) != p && heads.get(k as usize) == Some(&HeadState::Ok))
                .collect()
        };
    }

    pub fn selection(&self) -> FatSelection {
        self.selection
    }

    /// Copia preferida (`None` con la selección `none`).
    pub fn preferred(&self) -> Option<u32> {
        self.preferred
    }

    /// Entradas leídas de otra copia porque la preferida no era fiable.
    pub fn fallbacks(&self) -> u64 {
        self.fallbacks.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn page(&self, copy: u32, index: u64) -> Result<Arc<Page>, IoError> {
        if let Some(p) = self
            .cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(copy, index))
        {
            return Ok(Arc::clone(p));
        }
        let fat_bytes = self.boot.fat_bytes();
        let start = index * PAGE_BYTES;
        let len = (fat_bytes - start).min(PAGE_BYTES) as usize;
        let span = read_span(
            &*self.dev,
            self.boot.fat_offset(copy) + start,
            len,
            self.retries,
        )?;
        let page = Arc::new(Page { span });
        let mut c = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if c.len() >= MAX_CACHED_PAGES {
            c.clear();
        }
        c.insert((copy, index), Arc::clone(&page));
        Ok(page)
    }

    /// Bytes `[at, at + n)` de la copia `copy` si todos son fiables.
    fn bytes(&self, copy: u32, at: u64, n: usize) -> Result<Option<[u8; 4]>, IoError> {
        let mut out = [0u8; 4];
        for (i, slot) in out.iter_mut().enumerate().take(n) {
            let pos = at + i as u64;
            if pos >= self.boot.fat_bytes() {
                return Ok(None);
            }
            let page = self.page(copy, pos / PAGE_BYTES)?;
            let off = (pos % PAGE_BYTES) as usize;
            if !page.span.trusted(off, off + 1) {
                return Ok(None);
            }
            *slot = page.span.data[off];
        }
        Ok(Some(out))
    }

    /// Valor en bruto de la entrada `c` de la copia `copy` (`None` si no es fiable).
    pub fn raw(&self, copy: u32, c: u32) -> Result<Option<u32>, IoError> {
        let (at, n) = entry_bytes(self.boot.fat_type, c);
        Ok(self
            .bytes(copy, at, n)?
            .map(|b| raw_value(self.boot.fat_type, c, &b)))
    }

    /// Entrada `c` de la copia `copy` (`None` si no es fiable).
    pub fn entry_in(&self, copy: u32, c: u32) -> Result<Option<FatEntry>, IoError> {
        Ok(self
            .raw(copy, c)?
            .map(|v| FatEntry::decode(v, self.boot.fat_type, self.boot.max_cluster())))
    }

    /// Entrada del clúster `c` según la selección.
    pub fn lookup(&self, c: u32) -> Result<Lookup, IoError> {
        let none = Lookup {
            entry: None,
            copy: None,
            fallback: false,
        };
        let Some(p) = self.preferred else {
            return Ok(none);
        };
        if let Some(e) = self.entry_in(p, c)? {
            return Ok(Lookup {
                entry: Some(e),
                copy: Some(p),
                fallback: false,
            });
        }
        if self.selection == FatSelection::Auto {
            for &k in &self.substitutes {
                if let Some(e) = self.entry_in(k, c)? {
                    self.fallbacks
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return Ok(Lookup {
                        entry: Some(e),
                        copy: Some(k),
                        fallback: true,
                    });
                }
            }
        }
        Ok(none)
    }

    /// Estado de la cabecera de la copia `copy`.
    pub fn head(&self, copy: u32) -> Result<HeadState, IoError> {
        let (Some(f0), Some(f1)) = (self.raw(copy, 0)?, self.raw(copy, 1)?) else {
            return Ok(HeadState::Unreadable);
        };
        let (media_mask, eoc_min) = match self.boot.fat_type {
            FatType::Fat12 => (0xFFF, 0xFF8),
            FatType::Fat16 => (0xFFFF, 0xFFF8),
            // FAT32: bits altos de FAT[1] (sucio, errores) se ignoran; basta con que sea EOC
            // en los bits bajos.
            FatType::Fat32 => (0x0FFF_FFFF, 0x0FFF_FFF8),
        };
        let fat0_ok = f0 & 0xFF == u32::from(self.boot.media) && f0 | 0xFF == media_mask;
        let fat1_ok = match self.boot.fat_type {
            FatType::Fat32 => f1 & 0x03FF_FFFF >= 0x03FF_FFF8,
            FatType::Fat16 => f1 & 0x3FFF >= 0x3FF8,
            FatType::Fat12 => f1 >= eoc_min,
        };
        Ok(if fat0_ok && fat1_ok {
            HeadState::Ok
        } else {
            HeadState::Mismatch { fat0: f0, fat1: f1 }
        })
    }

    /// Recorre todas las copias y las compara (ver el módulo). `None` si se cancela.
    pub fn compare(&self, obs: &dyn CompareObserver) -> Result<Option<FatComparison>, IoError> {
        let b = &self.boot;
        let n = b.num_fats;
        let entries = u64::from(b.max_cluster()) + 1;
        let (last_at, last_n) = entry_bytes(b.fat_type, b.max_cluster());
        let used_bytes = last_at + last_n as u64;
        let pages = used_bytes.div_ceil(PAGE_BYTES);
        let mut copies: Vec<CopyReport> = (0..n)
            .map(|k| CopyReport {
                copy: k,
                head: HeadState::Unreadable,
                unreadable_entries: 0,
                unreadable_lbas: Vec::new(),
                reserved_entries: 0,
                out_of_range_entries: 0,
                bad_clusters: 0,
                free_clusters: 0,
            })
            .collect();
        for (k, c) in copies.iter_mut().enumerate() {
            c.head = self.head(k as u32)?;
        }
        let mut differing = 0u64;
        let mut unreadable_somewhere = 0u64;
        let mut differences = Vec::new();
        let mut values: Vec<Option<u32>> = Vec::with_capacity(n as usize);
        obs.progress(0, pages);
        for p in 0..pages {
            if obs.cancelled() {
                return Ok(None);
            }
            let start = p * PAGE_BYTES;
            let len = (b.fat_bytes() - start).min(PAGE_BYTES) as usize;
            let spans: Vec<Span> = (0..n)
                .map(|k| read_span(&*self.dev, b.fat_offset(k) + start, len, self.retries))
                .collect::<Result<_, _>>()?;
            for (k, s) in spans.iter().enumerate() {
                for &(lba, _, _) in &s.untrusted {
                    if copies[k].unreadable_lbas.len() < MAX_LISTED_DIFFERENCES
                        && copies[k].unreadable_lbas.last() != Some(&lba)
                    {
                        copies[k].unreadable_lbas.push(lba);
                    }
                }
            }
            // Entradas cuyo primer byte está en esta página.
            let first = first_entry_at(b.fat_type, start).max(2);
            let mut c = first;
            while u64::from(c) < entries {
                let (at, w) = entry_bytes(b.fat_type, c);
                if at >= start + len as u64 {
                    break;
                }
                values.clear();
                for (k, s) in spans.iter().enumerate() {
                    let off = (at - start) as usize;
                    let v = if off + w <= len {
                        s.trusted(off, off + w)
                            .then(|| raw_value(b.fat_type, c, &s.data[off..off + w]))
                    } else {
                        // Cruza a la página siguiente (FAT12): lectura por la caché.
                        self.raw(k as u32, c)?
                    };
                    values.push(v);
                }
                for (k, v) in values.iter().enumerate() {
                    let r = &mut copies[k];
                    match v {
                        None => r.unreadable_entries += 1,
                        Some(v) => match FatEntry::decode(*v, b.fat_type, b.max_cluster()) {
                            FatEntry::Free => r.free_clusters += 1,
                            FatEntry::Bad => r.bad_clusters += 1,
                            FatEntry::Reserved(_) => r.reserved_entries += 1,
                            FatEntry::OutOfRange(_) => r.out_of_range_entries += 1,
                            _ => {}
                        },
                    }
                }
                if values.iter().any(Option::is_none) {
                    unreadable_somewhere += 1;
                }
                let mut readable = values.iter().flatten();
                let first_value = readable.next();
                if first_value.is_some_and(|f| readable.any(|v| v != f)) {
                    differing += 1;
                    if differences.len() < MAX_LISTED_DIFFERENCES {
                        differences.push(FatDifference {
                            cluster: c,
                            values: values.clone(),
                        });
                    }
                }
                c += 1;
            }
            obs.progress(p + 1, pages);
        }
        Ok(Some(FatComparison {
            copies,
            entries: entries - 2,
            differing_entries: differing,
            entries_unreadable_in_some_copy: unreadable_somewhere,
            differences,
            preferred: self.preferred,
        }))
    }
}

/// Primera entrada cuyo primer byte está en o después de `byte`.
fn first_entry_at(t: FatType, byte: u64) -> u32 {
    let c = match t {
        FatType::Fat12 => (byte * 2).div_ceil(3),
        FatType::Fat16 => byte.div_ceil(2),
        FatType::Fat32 => byte.div_ceil(4),
    };
    u32::try_from(c).unwrap_or(u32::MAX)
}

/// Progreso y cancelación de la comparación.
pub trait CompareObserver {
    fn cancelled(&self) -> bool {
        false
    }
    fn progress(&self, _done: u64, _total: u64) {}
}

/// Observador nulo.
pub struct NoObserver;
impl CompareObserver for NoObserver {}

/// Lo que se sabe de una copia tras recorrerla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyReport {
    pub copy: u32,
    pub head: HeadState,
    /// Entradas de clústeres (2..=máximo) en sectores no fiables.
    pub unreadable_entries: u64,
    /// LBA (relativas al volumen) de los sectores no fiables (como mucho
    /// [`MAX_LISTED_DIFFERENCES`]).
    pub unreadable_lbas: Vec<u64>,
    pub reserved_entries: u64,
    pub out_of_range_entries: u64,
    pub bad_clusters: u64,
    pub free_clusters: u64,
}

/// Entrada distinta entre copias (valor en bruto de cada una; `None` = ilegible).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatDifference {
    pub cluster: u32,
    pub values: Vec<Option<u32>>,
}

/// Resultado de comparar las copias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatComparison {
    pub copies: Vec<CopyReport>,
    /// Entradas de clústeres comparadas (2..=máximo).
    pub entries: u64,
    /// Entradas con valores distintos entre las copias legibles.
    pub differing_entries: u64,
    pub entries_unreadable_in_some_copy: u64,
    pub differences: Vec<FatDifference>,
    pub preferred: Option<u32>,
}

impl FatComparison {
    /// Libres según la copia preferida si toda ella es legible.
    pub fn free_clusters(&self) -> Option<u64> {
        let p = self.preferred?;
        let r = self.copies.get(p as usize)?;
        (r.unreadable_entries == 0).then_some(r.free_clusters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_decode_per_type() {
        let max = 5000;
        assert_eq!(FatEntry::decode(0, FatType::Fat16, max), FatEntry::Free);
        assert_eq!(
            FatEntry::decode(1, FatType::Fat16, max),
            FatEntry::Reserved(1)
        );
        assert_eq!(FatEntry::decode(7, FatType::Fat16, max), FatEntry::Next(7));
        assert_eq!(
            FatEntry::decode(5000, FatType::Fat16, max),
            FatEntry::Next(5000)
        );
        assert_eq!(
            FatEntry::decode(5001, FatType::Fat16, max),
            FatEntry::OutOfRange(5001)
        );
        assert_eq!(
            FatEntry::decode(0xFFF0, FatType::Fat16, max),
            FatEntry::Reserved(0xFFF0)
        );
        assert_eq!(FatEntry::decode(0xFFF7, FatType::Fat16, max), FatEntry::Bad);
        assert_eq!(FatEntry::decode(0xFFF8, FatType::Fat16, max), FatEntry::Eoc);
        assert_eq!(FatEntry::decode(0xFFF, FatType::Fat12, 100), FatEntry::Eoc);
        assert_eq!(FatEntry::decode(0xFF7, FatType::Fat12, 100), FatEntry::Bad);
        assert_eq!(
            FatEntry::decode(0x0FFF_FFFF, FatType::Fat32, 1 << 20),
            FatEntry::Eoc
        );
        assert_eq!(
            FatEntry::decode(0x0FFF_FFF7, FatType::Fat32, 1 << 20),
            FatEntry::Bad
        );
    }

    #[test]
    fn fat12_entries_are_unpacked_from_shared_bytes() {
        // Entradas 2 = 0x123 y 3 = 0x456 en los bytes 3..6: 23 61 45.
        let b = [0x23u8, 0x61, 0x45];
        assert_eq!(entry_bytes(FatType::Fat12, 2), (3, 2));
        assert_eq!(entry_bytes(FatType::Fat12, 3), (4, 2));
        assert_eq!(raw_value(FatType::Fat12, 2, &b[0..2]), 0x123);
        assert_eq!(raw_value(FatType::Fat12, 3, &b[1..3]), 0x456);
        assert_eq!(first_entry_at(FatType::Fat12, 3), 2);
        assert_eq!(first_entry_at(FatType::Fat12, 4), 3);
        assert_eq!(first_entry_at(FatType::Fat12, 6), 4);
        assert_eq!(first_entry_at(FatType::Fat32, 8), 2);
    }
}
