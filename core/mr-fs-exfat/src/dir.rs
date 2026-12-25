//! Directorios: conjuntos de entradas (§6, §7.4, §7.6, §7.7) vivos y borrados, rutas y árbol.
//!
//! **Entradas de 32 bytes.** `EntryType` = `TypeCode` (bits 0-4), `TypeImportance` (5),
//! `TypeCategory` (6) e `InUse` (7). `00h` marca el final del directorio (§6.2.1): no se mira más
//! allá. Un conjunto de fichero es una entrada primaria `85h` seguida de `SecondaryCount` (2 a 18)
//! secundarias: la extensión de flujo `C0h` y `ceil(NameLength / 15)` entradas de nombre `C1h`
//! (más secundarias benignas opcionales). `SetChecksum` (§6.3.3) es la rotación de 16 bits sobre
//! todos los bytes del conjunto salvo los bytes 2 y 3 de la primaria.
//!
//! **Borrados.** Al borrar, los sistemas que se han observado ponen a 0 el bit `InUse` de cada
//! entrada del conjunto (`05h`, `40h`, `41h`) y no tocan el resto (INV-04 §6, INFERIDO y
//! comprobado con el corpus de Linux). Un conjunto borrado se acepta solo si su estructura es
//! completa; su suma se comprueba tal cual y con el bit `InUse` restaurado
//! ([`SetChecksum::OkInUseRestored`]). Lo que no forma un conjunto completo se informa
//! ([`DirAnomaly::BrokenSet`]) y nunca se presenta como fichero.
//!
//! **Validez.** Solo se interpretan las entradas cuyos 32 bytes son `data` (ADR-019): una entrada
//! que toca un sector ilegible, o que en un directorio borrado cae en un clúster asignado a otro
//! fichero o localizado por enlaces no verificados, se informa como zona no interpretada.

use std::fmt;
use std::rc::Rc;

use crate::data::{assess, Assessment, FileContent, RangeState};
use crate::layout::{resolve, ChainIssue, Layout};
use crate::read::{le16, le32, le64};
use crate::time::Timestamp;
use crate::volume::{ExfatVolume, MAX_DIRECTORY_BYTES};
use crate::ExfatError;

/// Máximo de entradas que devuelve un listado.
pub const MAX_LISTING_ENTRIES: usize = 1 << 20;
/// Máximo de anomalías por listado.
pub const MAX_LISTING_ANOMALIES: usize = 10_000;
/// Bytes de directorio por lectura.
const DIR_PIECE: usize = 64 * 1024;

/// Atributos (§7.4.4).
pub mod attr {
    pub const READ_ONLY: u16 = 0x01;
    pub const HIDDEN: u16 = 0x02;
    pub const SYSTEM: u16 = 0x04;
    pub const DIRECTORY: u16 = 0x10;
    pub const ARCHIVE: u16 = 0x20;
}

/// Suma `SetChecksum` de un conjunto (§6.3.3).
pub fn set_checksum(entries: &[[u8; 32]]) -> u16 {
    let mut c: u16 = 0;
    for (k, e) in entries.iter().enumerate() {
        for (i, &b) in e.iter().enumerate() {
            if k == 0 && (i == 2 || i == 3) {
                continue;
            }
            c = c.rotate_right(1).wrapping_add(u16::from(b));
        }
    }
    c
}

/// Elemento crudo de un directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RawItem {
    /// Conjunto de fichero completo (primaria y secundarias).
    Set {
        offset: u64,
        deleted: bool,
        entries: Vec<[u8; 32]>,
    },
    /// Otra entrada primaria en uso (bitmap, mayúsculas, etiqueta, GUID, desconocida).
    Primary { offset: u64, entry: [u8; 32] },
    /// Zona no interpretada (bytes no fiables).
    Untrusted {
        offset: u64,
        len: u64,
        state: RangeState,
    },
    /// Conjunto incompleto o mal formado.
    Broken {
        offset: u64,
        deleted: bool,
        reason: String,
    },
    /// Marca de final (`00h`).
    End { offset: u64 },
}

/// Lector de entradas con ventana acotada sobre el contenido del directorio.
struct Slots<'a> {
    content: FileContent<'a>,
    total: u64,
    page_index: Option<u64>,
    page: Vec<Slot>,
    prev_index: Option<u64>,
    prev: Vec<Slot>,
}

/// Entrada de 32 bytes y, si no es fiable, el estado que la afecta.
type Slot = ([u8; 32], Option<RangeState>);

const SLOTS_PER_PAGE: u64 = (DIR_PIECE / 32) as u64;

impl Slots<'_> {
    /// Entrada `i`: bytes y `None` si es fiable o el estado no fiable que la afecta.
    fn get(&mut self, i: u64) -> Result<Option<Slot>, ExfatError> {
        if i >= self.total {
            return Ok(None);
        }
        let p = i / SLOTS_PER_PAGE;
        let at = (i % SLOTS_PER_PAGE) as usize;
        if self.page_index == Some(p) {
            return Ok(Some(self.page[at]));
        }
        if self.prev_index == Some(p) {
            return Ok(Some(self.prev[at]));
        }
        let off = p * SLOTS_PER_PAGE * 32;
        let n = ((self.total - p * SLOTS_PER_PAGE) * 32).min(DIR_PIECE as u64) as usize;
        let c = self.content.read(off, n)?;
        let mut v = Vec::with_capacity(n / 32);
        for (k, chunk) in c.data.as_chunks::<32>().0.iter().enumerate() {
            let a = off + k as u64 * 32;
            let b = a + 32;
            let bad = c
                .ranges
                .iter()
                .filter(|r| r.offset < b && a < r.offset + r.length)
                .map(|r| r.state)
                .find(|s| *s != RangeState::Data);
            v.push((*chunk, bad));
        }
        self.prev = std::mem::replace(&mut self.page, v);
        self.prev_index = self.page_index.replace(p);
        Ok(self.page.get(at).copied())
    }
}

/// Recorre el contenido de un directorio (los primeros `len` bytes de `layout`) y devuelve sus
/// elementos crudos. `deleted` = el directorio está borrado (el bitmap decide qué es dato).
pub(crate) fn scan_layout(
    vol: &ExfatVolume,
    layout: &Layout,
    len: u64,
    deleted: bool,
) -> Result<Vec<RawItem>, ExfatError> {
    let content = FileContent::new(vol, layout.clone(), len, len, deleted, false);
    let mut s = Slots {
        content,
        total: len / 32,
        page_index: None,
        page: Vec::new(),
        prev_index: None,
        prev: Vec::new(),
    };
    let mut items = Vec::new();
    let mut i = 0u64;
    while let Some((e, bad)) = s.get(i)? {
        let offset = i * 32;
        if let Some(state) = bad {
            let mut j = i + 1;
            while let Some((_, Some(st))) = s.get(j)? {
                if st != state {
                    break;
                }
                j += 1;
            }
            items.push(RawItem::Untrusted {
                offset,
                len: (j - i) * 32,
                state,
            });
            i = j;
            continue;
        }
        let t = e[0];
        match t {
            0x00 => {
                items.push(RawItem::End { offset });
                break;
            }
            0x85 | 0x05 => {
                let deleted = t == 0x05;
                let sc = u64::from(e[1]);
                let broken = |reason: String| RawItem::Broken {
                    offset,
                    deleted,
                    reason,
                };
                if !(2..=18).contains(&sc) {
                    items.push(broken(format!("SecondaryCount {sc} fuera de 2..=18")));
                    i += 1;
                    continue;
                }
                let mut entries = vec![e];
                let mut reason = None;
                for k in 1..=sc {
                    match s.get(i + k)? {
                        None => {
                            reason = Some("el conjunto se sale del directorio".to_string());
                            break;
                        }
                        Some((_, Some(st))) => {
                            reason = Some(format!("secundaria {k} no fiable ({})", st.code()));
                            break;
                        }
                        Some((x, None)) => {
                            let want = if deleted { 0x40 } else { 0xC0 };
                            let ok = if k == 1 {
                                x[0] == want
                            } else {
                                x[0] & 0xC0 == want
                            };
                            if !ok {
                                reason =
                                    Some(format!("la entrada {k} del conjunto es {:#04X}", x[0]));
                                break;
                            }
                            entries.push(x);
                        }
                    }
                }
                match reason {
                    None => {
                        items.push(RawItem::Set {
                            offset,
                            deleted,
                            entries,
                        });
                        i += sc + 1;
                    }
                    Some(r) => {
                        items.push(broken(r));
                        i += 1;
                    }
                }
            }
            t if t & 0xC0 == 0x80 => {
                items.push(RawItem::Primary { offset, entry: e });
                i += 1;
                // Las primarias benignas genéricas llevan `SecondaryCount` en el byte 1.
                if t & 0x20 != 0 {
                    let mut k = 0;
                    while k < u64::from(e[1]) {
                        match s.get(i)? {
                            Some((x, None)) if x[0] & 0xC0 == 0xC0 => {
                                i += 1;
                                k += 1;
                            }
                            _ => break,
                        }
                    }
                }
            }
            t if t & 0xC0 == 0xC0 => {
                items.push(RawItem::Broken {
                    offset,
                    deleted: false,
                    reason: format!("secundaria {t:#04X} fuera de un conjunto"),
                });
                i += 1;
            }
            // Entradas sin uso (`01h`..`7Fh`) que no empiezan un conjunto borrado.
            _ => i += 1,
        }
    }
    Ok(items)
}

/// Comprobación de `SetChecksum`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetChecksum {
    Ok,
    /// Borrado: coincide al restaurar el bit `InUse` de cada entrada.
    OkInUseRestored,
    Mismatch {
        stored: u16,
        computed: u16,
    },
}

impl SetChecksum {
    pub fn code(self) -> &'static str {
        match self {
            SetChecksum::Ok => "ok",
            SetChecksum::OkInUseRestored => "ok_in_use_restored",
            SetChecksum::Mismatch { .. } => "mismatch",
        }
    }

    pub fn is_ok(self) -> bool {
        !matches!(self, SetChecksum::Mismatch { .. })
    }
}

/// Particularidad de una entrada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryIssue {
    /// `SetChecksum` incorrecta: las posiciones no son verificables.
    Checksum { stored: u16, computed: u16 },
    /// `NameHash` distinto del calculado con la tabla de mayúsculas.
    NameHash { stored: u16, computed: u16 },
    /// Faltan entradas de nombre.
    NameIncomplete { expected: usize, found: usize },
    /// `NameLength` 0.
    EmptyName,
    /// `ValidDataLength` mayor que `DataLength` (se usa `DataLength`).
    ValidLengthExceedsData { valid: u64, data: u64 },
    /// `AllocationPossible` = 0 con clúster o tamaño.
    AllocationInconsistent,
    /// Directorio con `ValidDataLength` distinto de `DataLength` o mayor de 256 MiB.
    DirectoryLength { valid: u64, data: u64 },
    /// `DataLength` mayor que el montículo: el contenido no se lee.
    SizeExceedsHeap { data: u64 },
    /// Secundaria crítica desconocida en el conjunto.
    UnknownCriticalSecondary { entry_type: u8 },
}

impl EntryIssue {
    pub fn code(&self) -> &'static str {
        match self {
            EntryIssue::Checksum { .. } => "set_checksum",
            EntryIssue::NameHash { .. } => "name_hash",
            EntryIssue::NameIncomplete { .. } => "name_incomplete",
            EntryIssue::EmptyName => "empty_name",
            EntryIssue::ValidLengthExceedsData { .. } => "valid_length_exceeds_data",
            EntryIssue::AllocationInconsistent => "allocation_inconsistent",
            EntryIssue::DirectoryLength { .. } => "directory_length",
            EntryIssue::SizeExceedsHeap { .. } => "size_exceeds_heap",
            EntryIssue::UnknownCriticalSecondary { .. } => "unknown_critical_secondary",
        }
    }

    /// `true` si el nombre, el tamaño o la posición de la entrada pueden no ser los originales: un
    /// fichero vivo así nunca es íntegro. Un `NameHash` distinto con la suma correcta es solo un
    /// aviso, igual que un directorio con `ValidDataLength` distinto de `DataLength` (se lee
    /// entero).
    pub fn is_damage(&self) -> bool {
        match self {
            EntryIssue::NameHash { .. } => false,
            EntryIssue::DirectoryLength { data, .. } => *data > MAX_DIRECTORY_BYTES,
            _ => true,
        }
    }
}

impl fmt::Display for EntryIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EntryIssue::Checksum { stored, computed } => write!(
                f,
                "SetChecksum {stored:#06X} distinta de la calculada {computed:#06X}"
            ),
            EntryIssue::NameHash { stored, computed } => write!(
                f,
                "NameHash {stored:#06X} distinto del calculado {computed:#06X}"
            ),
            EntryIssue::NameIncomplete { expected, found } => {
                write!(f, "faltan entradas de nombre ({found} de {expected})")
            }
            EntryIssue::EmptyName => write!(f, "nombre vacío"),
            EntryIssue::ValidLengthExceedsData { valid, data } => {
                write!(f, "ValidDataLength {valid} mayor que DataLength {data}")
            }
            EntryIssue::AllocationInconsistent => write!(
                f,
                "AllocationPossible = 0 con clúster o tamaño (se trata como vacío)"
            ),
            EntryIssue::DirectoryLength { valid, data } => write!(
                f,
                "directorio con ValidDataLength {valid} y DataLength {data}"
            ),
            EntryIssue::SizeExceedsHeap { data } => {
                write!(f, "DataLength {data} mayor que el montículo de clústeres")
            }
            EntryIssue::UnknownCriticalSecondary { entry_type } => {
                write!(f, "secundaria crítica desconocida {entry_type:#04X}")
            }
        }
    }
}

/// Entrada de directorio (conjunto de fichero) interpretada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Nombre visible (UTF-16 con sustitución de unidades sueltas).
    pub name: String,
    /// Unidades UTF-16 originales.
    pub name_units: Vec<u16>,
    /// Bit `InUse` a 0.
    pub deleted: bool,
    /// Cuelga de un directorio borrado.
    pub in_deleted_dir: bool,
    pub attributes: u16,
    pub created: Timestamp,
    pub modified: Timestamp,
    pub accessed: Timestamp,
    pub allocation_possible: bool,
    pub no_fat_chain: bool,
    pub first_cluster: u32,
    pub data_length: u64,
    pub valid_data_length: u64,
    pub checksum: SetChecksum,
    /// Byte de la entrada primaria dentro de su directorio.
    pub offset: u64,
    /// Primer clúster del directorio que la contiene.
    pub parent_cluster: u32,
    pub issues: Vec<EntryIssue>,
}

impl DirEntry {
    pub fn is_dir(&self) -> bool {
        self.attributes & attr::DIRECTORY != 0
    }

    /// Borrado o dentro de un directorio borrado: el bitmap decide qué bytes son datos.
    pub fn deleted_context(&self) -> bool {
        self.deleted || self.in_deleted_dir
    }

    /// Algún problema de la entrada es un daño ([`EntryIssue::is_damage`]).
    pub fn is_damaged(&self) -> bool {
        self.issues.iter().any(EntryIssue::is_damage)
    }

    /// Tamaño que se lee (0 si el tamaño es imposible).
    fn readable(&self) -> bool {
        !self
            .issues
            .iter()
            .any(|i| matches!(i, EntryIssue::SizeExceedsHeap { .. }))
    }
}

/// Interpreta un conjunto completo.
fn parse_set(
    vol: &ExfatVolume,
    offset: u64,
    deleted: bool,
    entries: &[[u8; 32]],
    parent_cluster: u32,
    in_deleted_dir: bool,
) -> DirEntry {
    let p = &entries[0];
    let st = &entries[1];
    let mut issues = Vec::new();
    let stored = le16(p, 2);
    let computed = set_checksum(entries);
    let checksum = if computed == stored {
        SetChecksum::Ok
    } else {
        let restored: Vec<[u8; 32]> = entries
            .iter()
            .map(|e| {
                let mut x = *e;
                x[0] |= 0x80;
                x
            })
            .collect();
        let r = set_checksum(&restored);
        if deleted && r == stored {
            SetChecksum::OkInUseRestored
        } else {
            issues.push(EntryIssue::Checksum {
                stored,
                computed: if deleted { r } else { computed },
            });
            SetChecksum::Mismatch {
                stored,
                computed: if deleted { r } else { computed },
            }
        }
    };
    let flags = st[1];
    let name_len = usize::from(st[3]);
    let name_entries = name_len.div_ceil(15);
    let mut units = Vec::with_capacity(name_len);
    let name_type = if deleted { 0x41 } else { 0xC1 };
    let mut found = 0;
    for e in entries.iter().skip(2).take(name_entries) {
        if e[0] != name_type {
            break;
        }
        found += 1;
        units.extend((0..15).map(|i| le16(e, 2 + 2 * i)));
    }
    units.truncate(name_len);
    if name_len == 0 {
        issues.push(EntryIssue::EmptyName);
    } else if found < name_entries {
        issues.push(EntryIssue::NameIncomplete {
            expected: name_entries,
            found,
        });
    }
    for e in entries.iter().skip(2 + found) {
        // Secundarias críticas (bit 5 a 0) desconocidas tras los nombres.
        if e[0] & 0x20 == 0 {
            issues.push(EntryIssue::UnknownCriticalSecondary { entry_type: e[0] });
        }
    }
    let stored_hash = le16(st, 4);
    if !units.is_empty() && found == name_entries {
        let h = vol.upcase().name_hash(&units);
        if h != stored_hash {
            issues.push(EntryIssue::NameHash {
                stored: stored_hash,
                computed: h,
            });
        }
    }
    let attributes = le16(p, 4);
    let mut first_cluster = le32(st, 20);
    let mut data_length = le64(st, 24);
    let mut valid = le64(st, 8);
    let allocation_possible = flags & 1 != 0;
    if !allocation_possible && (first_cluster != 0 || data_length != 0) {
        issues.push(EntryIssue::AllocationInconsistent);
        first_cluster = 0;
        data_length = 0;
        valid = 0;
    }
    if valid > data_length {
        issues.push(EntryIssue::ValidLengthExceedsData {
            valid,
            data: data_length,
        });
        valid = data_length;
    }
    let boot = vol.boot();
    let heap = u64::from(boot.cluster_count) * boot.cluster_size();
    if data_length > heap {
        issues.push(EntryIssue::SizeExceedsHeap { data: data_length });
    }
    if attributes & attr::DIRECTORY != 0
        && (le64(st, 8) != data_length || data_length > MAX_DIRECTORY_BYTES)
    {
        issues.push(EntryIssue::DirectoryLength {
            valid: le64(st, 8),
            data: data_length,
        });
    }
    let ts = |o: usize, ten: Option<usize>, off: usize| Timestamp {
        raw: le32(p, o),
        ten_ms: ten.map_or(0, |t| p[t]),
        utc_offset: p[off],
    };
    DirEntry {
        name: String::from_utf16_lossy(&units),
        name_units: units,
        deleted,
        in_deleted_dir,
        attributes,
        created: ts(8, Some(20), 22),
        modified: ts(12, Some(21), 23),
        accessed: ts(16, None, 24),
        allocation_possible,
        no_fat_chain: flags & 2 != 0,
        first_cluster,
        data_length,
        valid_data_length: valid,
        checksum,
        offset,
        parent_cluster,
        issues,
    }
}

/// Anomalía de un directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirAnomaly {
    /// Zona de entradas que no se interpreta.
    Untrusted {
        offset: u64,
        len: u64,
        state: RangeState,
    },
    /// Conjunto incompleto o mal formado (nunca se presenta como fichero).
    BrokenSet {
        offset: u64,
        deleted: bool,
        reason: String,
    },
    /// La cadena del directorio está rota: lo que queda no se lee.
    Chain(ChainIssue),
    /// Entrada primaria inesperada fuera de la raíz.
    UnexpectedPrimary { offset: u64, entry_type: u8 },
    /// Sin marca de final y sin más clústeres (normal en un directorio lleno).
    NoEndMarker,
    /// Listado recortado a [`MAX_LISTING_ENTRIES`].
    Truncated { limit: usize },
    /// El directorio se repite en la ruta (ciclo): no se baja.
    Cycle { cluster: u32 },
    /// Otra entrada ya llevó al mismo directorio: no se recorre otra vez. `deleted` = esta
    /// referencia está borrada (normal tras mover o renombrar un directorio).
    Repeated { cluster: u32, deleted: bool },
    /// Problema de la entrada (viva) del propio directorio: el listado puede estar incompleto.
    Entry(EntryIssue),
    /// Anomalías que no caben en [`MAX_LISTING_ANOMALIES`]; `loss` = alguna es
    /// [`DirAnomaly::is_loss`].
    Omitted { count: u64, loss: bool },
}

impl DirAnomaly {
    pub fn code(&self) -> &'static str {
        match self {
            DirAnomaly::Untrusted { .. } => "untrusted_entries",
            DirAnomaly::BrokenSet { deleted: false, .. } => "broken_set",
            DirAnomaly::BrokenSet { deleted: true, .. } => "broken_deleted_set",
            DirAnomaly::Chain(c) => c.code(),
            DirAnomaly::UnexpectedPrimary { .. } => "unexpected_primary",
            DirAnomaly::NoEndMarker => "no_end_marker",
            DirAnomaly::Truncated { .. } => "listing_truncated",
            DirAnomaly::Cycle { .. } => "directory_cycle",
            DirAnomaly::Repeated { .. } => "repeated_directory",
            DirAnomaly::Entry(i) => i.code(),
            DirAnomaly::Omitted { .. } => "anomalies_omitted",
        }
    }

    /// `true` si por esta anomalía pueden faltar entradas vivas en el listado o en el árbol (o las
    /// zonas no fiables de un directorio borrado).
    pub fn is_loss(&self) -> bool {
        match self {
            DirAnomaly::Untrusted { .. }
            | DirAnomaly::Chain(_)
            | DirAnomaly::Truncated { .. }
            | DirAnomaly::Cycle { .. } => true,
            DirAnomaly::BrokenSet { deleted, .. } | DirAnomaly::Repeated { deleted, .. } => {
                !deleted
            }
            DirAnomaly::Entry(i) => i.is_damage(),
            DirAnomaly::Omitted { loss, .. } => *loss,
            DirAnomaly::UnexpectedPrimary { .. } | DirAnomaly::NoEndMarker => false,
        }
    }
}

impl fmt::Display for DirAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DirAnomaly::Untrusted { offset, len, state } => write!(
                f,
                "bytes {offset}..{} del directorio no interpretados ({})",
                offset + len,
                state.label()
            ),
            DirAnomaly::BrokenSet {
                offset,
                deleted,
                reason,
            } => write!(
                f,
                "conjunto {}en el byte {offset} descartado: {reason}",
                if *deleted { "borrado " } else { "" }
            ),
            DirAnomaly::Chain(c) => write!(f, "cadena del directorio: {c}"),
            DirAnomaly::UnexpectedPrimary { offset, entry_type } => write!(
                f,
                "entrada primaria {entry_type:#04X} inesperada en el byte {offset}"
            ),
            DirAnomaly::NoEndMarker => write!(f, "sin marca de final de directorio"),
            DirAnomaly::Truncated { limit } => {
                write!(f, "listado recortado a {limit} entradas")
            }
            DirAnomaly::Cycle { cluster } => write!(
                f,
                "el directorio del clúster {cluster} ya está en la ruta (ciclo): no se recorre"
            ),
            DirAnomaly::Repeated { cluster, deleted } => write!(
                f,
                "referencia {}al directorio del clúster {cluster}, ya recorrido: no se repite",
                if *deleted { "borrada " } else { "" }
            ),
            DirAnomaly::Entry(i) => write!(f, "entrada del directorio: {i}"),
            DirAnomaly::Omitted { count, .. } => {
                write!(f, "{count} anomalías más sin detallar")
            }
        }
    }
}

/// Listado de un directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    pub entries: Vec<DirEntry>,
    pub anomalies: Vec<DirAnomaly>,
}

impl DirListing {
    pub fn live(&self) -> impl Iterator<Item = &DirEntry> {
        self.entries.iter().filter(|e| !e.deleted)
    }
}

/// Destino de una ruta: la raíz o una entrada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Root,
    Entry(DirEntry),
}

/// Opciones del árbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeOptions {
    /// Incluir borrados (y el contenido de los directorios borrados).
    pub include_deleted: bool,
    pub max_depth: usize,
    pub max_items: usize,
    /// Máximo de anomalías guardadas entre todos los directorios.
    pub max_anomalies: usize,
}

impl Default for TreeOptions {
    fn default() -> Self {
        TreeOptions {
            include_deleted: false,
            max_depth: 256,
            max_items: 1 << 21,
            max_anomalies: 1 << 20,
        }
    }
}

/// Observador del árbol (cancelación y progreso en directorios listados).
pub trait TreeObserver {
    fn cancelled(&self) -> bool {
        false
    }
    fn progress(&self, _dirs: u64) {}
}

impl TreeObserver for () {}

/// Elemento del árbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeItem {
    /// Ruta con `/` (los nombres tal como se ven).
    pub path: String,
    pub depth: usize,
    pub entry: DirEntry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeStatus {
    Complete,
    /// Se alcanzó un límite (elementos, profundidad o anomalías).
    Truncated,
    Cancelled,
}

impl TreeStatus {
    pub fn code(self) -> &'static str {
        match self {
            TreeStatus::Complete => "complete",
            TreeStatus::Truncated => "truncated",
            TreeStatus::Cancelled => "cancelled",
        }
    }
}

/// Árbol (en orden de recorrido en profundidad).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub items: Vec<TreeItem>,
    /// Anomalías con la ruta del directorio en el que se encontraron.
    pub anomalies: Vec<(String, DirAnomaly)>,
    pub status: TreeStatus,
}

fn join(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

impl ExfatVolume {
    fn list_layout(
        &self,
        layout: &Layout,
        len: u64,
        deleted_dir: bool,
        cluster: u32,
        root: bool,
    ) -> Result<DirListing, ExfatError> {
        let mut out = DirListing {
            entries: Vec::new(),
            anomalies: Vec::new(),
        };
        if let Some(c) = layout.issue {
            out.anomalies.push(DirAnomaly::Chain(c));
        }
        let mapped = (layout.mapped_clusters() * self.boot().cluster_size()).min(len);
        let items = scan_layout(self, layout, mapped, deleted_dir)?;
        let mut end = false;
        let (mut omitted, mut omitted_loss) = (0u64, false);
        let mut push_anomaly = |out: &mut DirListing, a: DirAnomaly| {
            if out.anomalies.len() < MAX_LISTING_ANOMALIES {
                out.anomalies.push(a);
            } else {
                omitted += 1;
                omitted_loss |= a.is_loss();
            }
        };
        for it in items {
            match it {
                RawItem::Set {
                    offset,
                    deleted,
                    entries,
                } => {
                    if out.entries.len() >= MAX_LISTING_ENTRIES {
                        push_anomaly(
                            &mut out,
                            DirAnomaly::Truncated {
                                limit: MAX_LISTING_ENTRIES,
                            },
                        );
                        break;
                    }
                    out.entries.push(parse_set(
                        self,
                        offset,
                        deleted,
                        &entries,
                        cluster,
                        deleted_dir,
                    ));
                }
                RawItem::Primary { offset, entry } => {
                    if !root {
                        push_anomaly(
                            &mut out,
                            DirAnomaly::UnexpectedPrimary {
                                offset,
                                entry_type: entry[0],
                            },
                        );
                    }
                }
                RawItem::Untrusted { offset, len, state } => {
                    push_anomaly(&mut out, DirAnomaly::Untrusted { offset, len, state })
                }
                RawItem::Broken {
                    offset,
                    deleted,
                    reason,
                } => push_anomaly(
                    &mut out,
                    DirAnomaly::BrokenSet {
                        offset,
                        deleted,
                        reason,
                    },
                ),
                RawItem::End { .. } => end = true,
            }
        }
        if !end && layout.issue.is_none() && !deleted_dir {
            out.anomalies.push(DirAnomaly::NoEndMarker);
        }
        if omitted > 0 {
            out.anomalies.push(DirAnomaly::Omitted {
                count: omitted,
                loss: omitted_loss,
            });
        }
        Ok(out)
    }

    /// Lista el directorio raíz (vivos y borrados; las entradas críticas del volumen no se
    /// listan).
    pub fn list_root(&self) -> Result<DirListing, ExfatError> {
        let l = self.info.root_layout.clone();
        let len = l.clusters * self.boot().cluster_size();
        self.list_layout(&l, len, false, self.boot().root_cluster, true)
    }

    /// Disposición de una entrada (fichero o directorio).
    pub fn layout_of(&self, e: &DirEntry) -> Result<Layout, ExfatError> {
        let cs = self.boot().cluster_size();
        let mut len = e.data_length;
        if e.is_dir() {
            len = len.min(MAX_DIRECTORY_BYTES);
        }
        if !e.readable() || len == 0 {
            return Ok(Layout::empty());
        }
        let clusters = len.div_ceil(cs);
        Ok(resolve(
            self.boot(),
            &self.fat,
            e.first_cluster,
            Some(clusters),
            clusters,
            e.no_fat_chain,
            e.deleted_context(),
        )?)
    }

    /// Lista el directorio de la entrada `e`. Un directorio borrado se lee con las reglas de los
    /// borrados: solo se interpretan las entradas de clústeres libres con posición exacta.
    pub fn list_dir(&self, e: &DirEntry) -> Result<DirListing, ExfatError> {
        if !e.is_dir() {
            return Err(ExfatError::NotADirectory(e.name.clone()));
        }
        let l = self.layout_of(e)?;
        let len = e.data_length.min(MAX_DIRECTORY_BYTES);
        let mut out = self.list_layout(&l, len, e.deleted_context(), e.first_cluster, false)?;
        if !e.deleted_context() {
            let own = e.issues.iter().filter(|i| i.is_damage()).cloned();
            out.anomalies.splice(0..0, own.map(DirAnomaly::Entry));
        }
        Ok(out)
    }

    /// Lista la raíz o una entrada.
    pub fn list(&self, t: &Target) -> Result<DirListing, ExfatError> {
        match t {
            Target::Root => self.list_root(),
            Target::Entry(e) => self.list_dir(e),
        }
    }

    /// Contenido de una entrada con el estado de cada tramo.
    pub fn content(&self, e: &DirEntry) -> Result<FileContent<'_>, ExfatError> {
        if !e.readable() {
            let b = self.boot();
            return Err(ExfatError::ImplausibleSize {
                data_length: e.data_length,
                heap_bytes: u64::from(b.cluster_count) * b.cluster_size(),
            });
        }
        let l = self.layout_of(e)?;
        let unverified = !e.checksum.is_ok();
        Ok(FileContent::new(
            self,
            l,
            e.data_length,
            e.valid_data_length,
            e.deleted_context(),
            unverified,
        ))
    }

    /// Clasificación de los clústeres de una entrada y, si está borrada, su recuperabilidad.
    pub fn assess(&self, e: &DirEntry) -> Result<Assessment, ExfatError> {
        let l = self.layout_of(e)?;
        assess(self, e, &l)
    }

    /// Resuelve una ruta absoluta (`/a/b`, sin distinguir mayúsculas según la tabla del volumen).
    /// Cada componente se busca primero entre los vivos y, con `include_deleted`, después entre
    /// los borrados (el primero en orden del directorio).
    pub fn resolve(&self, path: &str, include_deleted: bool) -> Result<Target, ExfatError> {
        if !path.starts_with('/') {
            return Err(ExfatError::InvalidPath {
                path: path.into(),
                reason: "debe empezar por /".into(),
            });
        }
        let mut cur = Target::Root;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            if let Target::Entry(e) = &cur {
                if !e.is_dir() {
                    return Err(ExfatError::NotADirectory(e.name.clone()));
                }
            }
            let units: Vec<u16> = comp.encode_utf16().collect();
            let listing = self.list(&cur)?;
            let up = self.upcase();
            let found = listing
                .entries
                .iter()
                .find(|e| !e.deleted && up.eq(&e.name_units, &units))
                .or_else(|| {
                    include_deleted
                        .then(|| {
                            listing
                                .entries
                                .iter()
                                .find(|e| e.deleted && up.eq(&e.name_units, &units))
                        })
                        .flatten()
                })
                .cloned();
            match found {
                Some(e) => cur = Target::Entry(e),
                None => {
                    return Err(ExfatError::NotFound {
                        path: path.into(),
                        component: comp.into(),
                    })
                }
            }
        }
        Ok(cur)
    }

    /// Árbol desde `start` (ruta `start_path`), en profundidad, con límites y cancelación.
    pub fn walk(
        &self,
        start: &Target,
        start_path: &str,
        opts: &TreeOptions,
        obs: &dyn TreeObserver,
    ) -> Result<Tree, ExfatError> {
        let mut tree = Tree {
            items: Vec::new(),
            anomalies: Vec::new(),
            status: TreeStatus::Complete,
        };
        // Pila: (directorio, ruta, profundidad, clústeres de los antecesores, compartidos entre
        // hermanos).
        let mut stack: Vec<(Target, String, usize, Rc<Vec<u32>>)> =
            vec![(start.clone(), start_path.to_string(), 0, Rc::default())];
        let mut dirs = 0u64;
        while let Some((t, path, depth, parents)) = stack.pop() {
            if obs.cancelled() {
                tree.status = TreeStatus::Cancelled;
                break;
            }
            let listing = self.list(&t)?;
            dirs += 1;
            obs.progress(dirs);
            let mut own = (*parents).clone();
            own.push(match &t {
                Target::Root => self.boot().root_cluster,
                Target::Entry(e) => e.first_cluster,
            });
            let ancestors = Rc::new(own);
            for a in listing.anomalies {
                if tree.anomalies.len() >= opts.max_anomalies {
                    tree.status = TreeStatus::Truncated;
                    break;
                }
                tree.anomalies.push((path.clone(), a));
            }
            let mut children = Vec::new();
            for e in listing.entries {
                if e.deleted && !opts.include_deleted {
                    continue;
                }
                if tree.items.len() >= opts.max_items {
                    tree.status = TreeStatus::Truncated;
                    break;
                }
                let p = join(&path, &e.name);
                if e.is_dir() {
                    if ancestors.contains(&e.first_cluster) {
                        tree.anomalies.push((
                            p.clone(),
                            DirAnomaly::Cycle {
                                cluster: e.first_cluster,
                            },
                        ));
                    } else if depth + 1 >= opts.max_depth {
                        tree.status = TreeStatus::Truncated;
                    } else if !e.deleted_context() || opts.include_deleted {
                        children.push((
                            Target::Entry(e.clone()),
                            p.clone(),
                            depth + 1,
                            Rc::clone(&ancestors),
                        ));
                    }
                }
                tree.items.push(TreeItem {
                    path: p,
                    depth: depth + 1,
                    entry: e,
                });
            }
            // En orden del directorio al sacarlos de la pila.
            stack.extend(children.into_iter().rev());
            if tree.status == TreeStatus::Truncated && tree.items.len() >= opts.max_items {
                break;
            }
        }
        Ok(tree)
    }
}
