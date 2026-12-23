//! Volumen HFS+/HFSX: apertura (cabecera, copia alternativa, envoltorio HFS, árboles), listado,
//! rutas, enlaces, contenido de los forks (con decmpfs), recorrido y búsqueda de borrados.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use mr_common::Confidence;
use mr_io::BlockDevice;
use mr_part::Severity;

use crate::btree::{BTree, BTreeHeader, RawNode, TreeIssue, TreeKind, TreeNote, BINARY_COMPARE};
use crate::catalog::{
    carve, cmp_parent, parse_entry, parse_key, parse_thread, private_data_name, private_dir_name,
    CatalogEntry, DeletedInfo, EntryKind, LinkKind, ParentState, Plausibility, RecordOrigin,
    Thread, BAD_BLOCKS_ID, ROOT_ID,
};
use crate::decmpfs::{
    parse_attr_key, parse_attr_value, read_compressed, AttrValue, CompressedLayout,
    CompressionIssue, Method, DECMPFS_ATTR,
};
use crate::fork::{
    apply_policy, layout_deleted, layout_live, read_layout, Allocation, Chunk, CopyError,
    CopyPolicy, CopyReport, ForkIssue, ForkKind, ForkLayout, Recoverability, COPY_CHUNK,
    DEFAULT_FILL,
};
use crate::header::{
    attr, parse_wrapper, ExtentDescriptor, Flavor, HeaderError, Mode, SpecialFile, VolumeHeader,
    Wrapper, HEADER_OFFSET, HEADER_SIZE, SIG_HFS,
};
use crate::read::{be16, be32, read_span};
use crate::unicode::{names_match, posix_units};
use crate::HfsError;

/// Máximo de entradas de un listado.
pub const MAX_LISTING: usize = 1_000_000;
/// Máximo de registros borrados que se guardan.
pub const MAX_DELETED: usize = 1_000_000;
/// Profundidad máxima del recorrido.
pub const MAX_DEPTH: usize = 4096;
/// Bytes máximos del destino de un enlace simbólico.
pub const MAX_SYMLINK: u64 = 4096;
/// Nombre de la carpeta sintética de los borrados cuyo padre no se encuentra (ADR-029).
pub const ORPHANS_FOLDER: &str = "[Borrados sin carpeta]";

/// Qué cabecera usar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeaderChoice {
    /// La principal y, si no es utilizable, la alternativa.
    #[default]
    Auto,
    Primary,
    Alternate,
}

impl HeaderChoice {
    pub fn code(self) -> &'static str {
        match self {
            HeaderChoice::Auto => "auto",
            HeaderChoice::Primary => "primary",
            HeaderChoice::Alternate => "alternate",
        }
    }
}

/// Opciones de apertura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    pub mode: Mode,
    pub header: HeaderChoice,
    /// Reintentos por sector.
    pub retries: u32,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            mode: Mode::Strict,
            header: HeaderChoice::Auto,
            retries: 1,
        }
    }
}

/// Cabecera usada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderSource {
    Primary,
    Alternate,
}

impl HeaderSource {
    pub fn code(self) -> &'static str {
        match self {
            HeaderSource::Primary => "primary",
            HeaderSource::Alternate => "alternate",
        }
    }
}

/// Resultado de leer una cabecera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderProbe {
    Valid,
    Unreadable { lbas: Vec<u64> },
    OutsideSource,
    Invalid(HeaderError),
    NotChecked,
}

impl HeaderProbe {
    pub fn code(&self) -> &'static str {
        match self {
            HeaderProbe::Valid => "valid",
            HeaderProbe::Unreadable { .. } => "unreadable",
            HeaderProbe::OutsideSource => "outside_source",
            HeaderProbe::Invalid(_) => "invalid",
            HeaderProbe::NotChecked => "not_checked",
        }
    }
}

impl fmt::Display for HeaderProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderProbe::Valid => write!(f, "válida"),
            HeaderProbe::Unreadable { lbas } => write!(f, "ilegible (LBA {lbas:?})"),
            HeaderProbe::OutsideSource => write!(f, "fuera del origen"),
            HeaderProbe::Invalid(e) => write!(f, "no válida: {e}"),
            HeaderProbe::NotChecked => write!(f, "no comprobada"),
        }
    }
}

/// Comparación con la cabecera alternativa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlternateState {
    Matches,
    Differs(Vec<&'static str>),
    Probe(HeaderProbe),
}

impl AlternateState {
    pub fn code(&self) -> &'static str {
        match self {
            AlternateState::Matches => "matches",
            AlternateState::Differs(_) => "differs",
            AlternateState::Probe(p) => p.code(),
        }
    }
}

/// Anomalía del volumen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HfsAnomaly {
    PrimaryHeader(HeaderProbe),
    Alternate(AlternateState),
    HeaderNote(crate::header::HeaderNote),
    Wrapper { offset: u64 },
    TreeNote { tree: TreeKind, note: TreeNote },
    TreeUnusable { tree: TreeKind, error: String },
    SpecialFork { file: SpecialFile, issue: ForkIssue },
    VolumeTruncated { needed: u64, have: u64 },
    Journaled,
    JournalNotReplayed,
    NotUnmounted,
    Inconsistent,
    BadBlocks { blocks: u64 },
}

impl HfsAnomaly {
    pub fn code(&self) -> &'static str {
        match self {
            HfsAnomaly::PrimaryHeader(HeaderProbe::Unreadable { .. }) => {
                "header_primary_unreadable"
            }
            HfsAnomaly::PrimaryHeader(_) => "header_primary_invalid",
            HfsAnomaly::Alternate(AlternateState::Differs(_)) => "header_alternate_differs",
            HfsAnomaly::Alternate(AlternateState::Probe(HeaderProbe::Unreadable { .. })) => {
                "header_alternate_unreadable"
            }
            HfsAnomaly::Alternate(AlternateState::Probe(HeaderProbe::OutsideSource)) => {
                "header_alternate_outside_source"
            }
            HfsAnomaly::Alternate(_) => "header_alternate_invalid",
            HfsAnomaly::HeaderNote(n) => n.code(),
            HfsAnomaly::Wrapper { .. } => "hfs_wrapper",
            HfsAnomaly::TreeNote { note, .. } => note.code(),
            HfsAnomaly::TreeUnusable { .. } => "tree_unusable",
            HfsAnomaly::SpecialFork { .. } => "special_fork",
            HfsAnomaly::VolumeTruncated { .. } => "volume_truncated",
            HfsAnomaly::Journaled => "journaled",
            HfsAnomaly::JournalNotReplayed => "journal_not_replayed",
            HfsAnomaly::NotUnmounted => "not_unmounted",
            HfsAnomaly::Inconsistent => "inconsistent",
            HfsAnomaly::BadBlocks { .. } => "bad_blocks",
        }
    }

    pub fn severity(&self) -> Severity {
        match self {
            HfsAnomaly::PrimaryHeader(_) => Severity::Compensated,
            HfsAnomaly::Alternate(AlternateState::Probe(HeaderProbe::OutsideSource)) => {
                Severity::Notice
            }
            HfsAnomaly::Alternate(_) => Severity::Compensated,
            HfsAnomaly::Wrapper { .. } | HfsAnomaly::Journaled | HfsAnomaly::BadBlocks { .. } => {
                Severity::Notice
            }
            _ => Severity::Suspicious,
        }
    }
}

impl fmt::Display for HfsAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HfsAnomaly::PrimaryHeader(p) => {
                write!(f, "cabecera principal {p}: se usa la alternativa")
            }
            HfsAnomaly::Alternate(AlternateState::Differs(d)) => {
                write!(f, "la cabecera alternativa difiere en {}", d.join(", "))
            }
            HfsAnomaly::Alternate(AlternateState::Probe(p)) => {
                write!(f, "cabecera alternativa {p}")
            }
            HfsAnomaly::Alternate(AlternateState::Matches) => write!(f, "cabecera alternativa igual"),
            HfsAnomaly::HeaderNote(n) => write!(f, "cabecera: {n}"),
            HfsAnomaly::Wrapper { offset } => {
                write!(f, "volumen HFS+ dentro de un envoltorio HFS (byte {offset})")
            }
            HfsAnomaly::TreeNote { tree, note } => write!(f, "árbol {}: {note}", tree.code()),
            HfsAnomaly::TreeUnusable { tree, error } => {
                write!(f, "árbol {} no utilizable: {error}", tree.code())
            }
            HfsAnomaly::SpecialFork { file, issue } => {
                write!(f, "fichero especial {}: {issue}", file.code())
            }
            HfsAnomaly::VolumeTruncated { needed, have } => write!(
                f,
                "el volumen ocupa {needed} B y el origen solo tiene {have} B"
            ),
            HfsAnomaly::Journaled => write!(f, "volumen con diario (el diario no se aplica)"),
            HfsAnomaly::JournalNotReplayed => write!(
                f,
                "volumen con diario no desmontado limpiamente: el diario no se aplica y el catálogo puede estar atrasado"
            ),
            HfsAnomaly::NotUnmounted => write!(f, "volumen no desmontado limpiamente"),
            HfsAnomaly::Inconsistent => write!(f, "el volumen se marcó como inconsistente"),
            HfsAnomaly::BadBlocks { blocks } => {
                write!(f, "{blocks} bloques en el fichero de bloques defectuosos")
            }
        }
    }
}

/// Información del volumen.
#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub header: VolumeHeader,
    pub source: HeaderSource,
    pub primary: HeaderProbe,
    pub alternate: AlternateState,
    pub wrapper: Option<Wrapper>,
    /// Byte del origen donde empieza el volumen HFS+.
    pub base: u64,
    pub case_sensitive: bool,
    pub catalog: BTreeHeader,
    pub extents: Option<BTreeHeader>,
    pub attributes: Option<BTreeHeader>,
    pub private_data_dir: Option<u32>,
    pub private_dir_dir: Option<u32>,
    pub bad_blocks: Vec<ExtentDescriptor>,
    pub anomalies: Vec<HfsAnomaly>,
    pub options: OpenOptions,
}

impl VolumeInfo {
    pub fn confidence(&self) -> Confidence {
        let of = |s: Severity| -> Vec<String> {
            self.anomalies
                .iter()
                .filter(|a| a.severity() == s)
                .map(|a| a.to_string())
                .collect()
        };
        let susp = of(Severity::Suspicious);
        if !susp.is_empty() {
            return Confidence::Suspicious(susp);
        }
        let comp = of(Severity::Compensated);
        if !comp.is_empty() {
            return Confidence::ValidWithFixes(comp);
        }
        Confidence::Valid
    }
}

/// Problema de un listado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingIssue {
    Tree(TreeIssue),
    Truncated { max: usize },
    HardLinkUnresolved { name: String, inode: u32 },
}

impl ListingIssue {
    pub fn code(&self) -> &'static str {
        match self {
            ListingIssue::Tree(t) => t.code(),
            ListingIssue::Truncated { .. } => "listing_truncated",
            ListingIssue::HardLinkUnresolved { .. } => "hard_link_unresolved",
        }
    }
}

impl fmt::Display for ListingIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListingIssue::Tree(t) => t.fmt(f),
            ListingIssue::Truncated { max } => write!(f, "listado cortado en {max} entradas"),
            ListingIssue::HardLinkUnresolved { name, inode } => {
                write!(
                    f,
                    "{name}: no se encuentra el nodo indirecto {inode} del enlace duro"
                )
            }
        }
    }
}

/// Listado de un directorio.
#[derive(Debug, Clone, Default)]
pub struct DirListing {
    pub entries: Vec<CatalogEntry>,
    pub issues: Vec<ListingIssue>,
}

impl DirListing {
    pub fn live(&self) -> impl Iterator<Item = &CatalogEntry> {
        self.entries.iter().filter(|e| !e.is_deleted())
    }
}

/// Ruta resuelta (`entry` = `None` para la raíz).
#[derive(Debug, Clone)]
pub struct Resolved {
    pub entry: Option<CatalogEntry>,
}

/// Elemento de un recorrido.
#[derive(Debug, Clone)]
pub struct WalkItem {
    pub path: String,
    pub entry: CatalogEntry,
    /// Índice (en orden de visita) del directorio padre, si se visitó.
    pub parent_index: Option<usize>,
    pub depth: usize,
}

/// Resumen de un recorrido.
#[derive(Debug, Clone, Default)]
pub struct WalkSummary {
    /// Ruta del directorio y problema.
    pub problems: Vec<(String, ListingIssue)>,
    /// Directorios repetidos (enlaces o bucles) no seguidos.
    pub cycles: u64,
    pub files: u64,
    pub directories: u64,
}

/// Progreso y cancelación de la búsqueda de borrados.
pub trait ScanObserver {
    fn cancelled(&self) -> bool {
        false
    }
    fn progress(&self, _done: u64, _total: u64) {}
}

/// Observador que no hace nada.
pub struct NoObserver;
impl ScanObserver for NoObserver {}

/// Resultado de la búsqueda de registros borrados del catálogo.
#[derive(Debug, Clone, Default)]
pub struct DeletedScan {
    pub entries: Vec<CatalogEntry>,
    pub nodes_scanned: u64,
    pub free_nodes: u64,
    pub unreadable_nodes: Vec<u32>,
    /// Copias viejas de registros vivos (su CNID tiene hilo) descartadas.
    pub stale_live_copies: u64,
    /// Duplicados del mismo CNID descartados (se queda el más reciente).
    pub duplicates: u64,
    pub truncated: bool,
    pub map_issues: Vec<TreeIssue>,
    by_parent: HashMap<u32, Vec<usize>>,
}

impl DeletedScan {
    pub fn children(&self, parent: u32) -> impl Iterator<Item = &CatalogEntry> {
        self.by_parent
            .get(&parent)
            .into_iter()
            .flatten()
            .map(|&i| &self.entries[i])
    }

    pub fn orphans(&self) -> impl Iterator<Item = &CatalogEntry> {
        self.entries
            .iter()
            .filter(|e| e.deleted.is_some_and(|d| d.parent == ParentState::Missing))
    }
}

/// Contenido de un fork.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Fork(ForkLayout),
    Compressed(CompressedLayout),
}

impl Content {
    pub fn size(&self) -> u64 {
        match self {
            Content::Fork(l) => l.size,
            Content::Compressed(c) => c.size,
        }
    }

    /// Códigos de los problemas.
    pub fn issue_codes(&self) -> Vec<&'static str> {
        match self {
            Content::Fork(l) => l.issues.iter().map(ForkIssue::code).collect(),
            Content::Compressed(c) => c.issues.iter().map(CompressionIssue::code).collect(),
        }
    }

    pub fn recoverability(&self) -> Option<Recoverability> {
        match self {
            Content::Fork(l) => l.recoverability,
            Content::Compressed(_) => None,
        }
    }

    pub fn method(&self) -> Option<Method> {
        match self {
            Content::Compressed(c) => Some(c.method),
            Content::Fork(_) => None,
        }
    }
}

/// Nodos indirectos de los enlaces duros por nombre.
type InodeMap = HashMap<Vec<u16>, CatalogEntry>;

/// Volumen abierto.
pub struct HfsVolume {
    dev: Arc<dyn BlockDevice>,
    info: VolumeInfo,
    catalog: BTree,
    extents: Option<BTree>,
    attributes: Option<BTree>,
    allocation: ForkLayout,
    deleted: Mutex<Option<Arc<DeletedScan>>>,
    inodes: Mutex<Option<Arc<InodeMap>>>,
}

impl fmt::Debug for HfsVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HfsVolume")
            .field("info", &self.info)
            .finish()
    }
}

fn read_header(
    dev: &dyn BlockDevice,
    at: u64,
    mode: Mode,
    retries: u32,
) -> Result<(HeaderProbe, Option<VolumeHeader>, Vec<u8>), HfsError> {
    let span = read_span(dev, at, HEADER_SIZE, retries)?;
    if span.inside < HEADER_SIZE {
        return Ok((HeaderProbe::OutsideSource, None, span.data));
    }
    if !span.trusted(0, HEADER_SIZE) {
        return Ok((
            HeaderProbe::Unreadable {
                lbas: span.untrusted_in(0, HEADER_SIZE),
            },
            None,
            span.data,
        ));
    }
    match VolumeHeader::parse(&span.data, mode) {
        Ok(h) => Ok((HeaderProbe::Valid, Some(h), span.data)),
        Err(e) => Ok((HeaderProbe::Invalid(e), None, span.data)),
    }
}

/// Registros de desbordamiento de `file_id`/`kind`: `(startBlock, tramos)` en orden. `None` si el
/// árbol no se pudo recorrer entero.
fn overflow_records(
    tree: &BTree,
    file_id: u32,
    kind: ForkKind,
) -> Option<Vec<(u32, [ExtentDescriptor; 8])>> {
    let target = (file_id, kind.key_byte());
    let cmp = |k: &[u8]| -> Option<Ordering> {
        if k.len() < 12 || be16(k, 0) < 10 {
            return None;
        }
        Some((be32(k, 4), k[2]).cmp(&target))
    };
    let mut out = Vec::new();
    let issues = tree.scan(&cmp, &mut |_, k, v| {
        if v.len() >= 64 && out.len() < crate::fork::MAX_EXTENTS {
            let mut e = [ExtentDescriptor::default(); 8];
            for (i, x) in e.iter_mut().enumerate() {
                x.start_block = be32(v, i * 8);
                x.block_count = be32(v, i * 8 + 4);
            }
            out.push((be32(k, 8), e));
        }
        true
    });
    let fatal = issues.iter().any(|i| {
        !matches!(
            i,
            TreeIssue::DescentFailed(_) | TreeIssue::DescentLoop { .. }
        )
    });
    (!fatal).then_some(out)
}

impl HfsVolume {
    /// Abre el volumen HFS+ o HFSX que empieza en el primer byte de `dev` (o dentro de un
    /// envoltorio HFS que empieza ahí).
    pub fn open(dev: Arc<dyn BlockDevice>, opts: OpenOptions) -> Result<HfsVolume, HfsError> {
        let d = &*dev;
        let dev_size = d.sector_count() * u64::from(d.sector_size());
        let mut anomalies = Vec::new();
        // Envoltorio HFS: el bloque maestro está donde estaría la cabecera.
        let (probe0, h0, raw0) = read_header(d, HEADER_OFFSET, opts.mode, opts.retries)?;
        let mut wrapper = None;
        let (mut base, mut vol_len) = (0u64, dev_size);
        let (mut primary, mut ph) = (probe0, h0);
        if primary != HeaderProbe::Valid && raw0.len() >= 2 && be16(&raw0, 0) == SIG_HFS {
            if let Some(w) = parse_wrapper(&raw0) {
                wrapper = Some(w);
                base = w.offset;
                vol_len = w.length;
                anomalies.push(HfsAnomaly::Wrapper { offset: w.offset });
                let (p, h, _) = read_header(d, base + HEADER_OFFSET, opts.mode, opts.retries)?;
                primary = p;
                ph = h;
            }
        }
        let alt_at = (base + vol_len)
            .checked_sub(1024)
            .filter(|&a| a > base + HEADER_OFFSET);
        let (alt_probe, alt_h) = match (opts.header, alt_at) {
            (HeaderChoice::Primary, _) if ph.is_some() => (HeaderProbe::NotChecked, None),
            (_, None) => (HeaderProbe::OutsideSource, None),
            (_, Some(a)) => {
                let (p, h, _) = read_header(d, a, opts.mode, opts.retries)?;
                // El volumen puede ser menor que el origen: probar también su propio final.
                if p != HeaderProbe::Valid {
                    if let Some(h0) = &ph {
                        let own = (base + h0.volume_bytes()).checked_sub(1024);
                        if let Some(o) = own.filter(|&o| o != a && o > base + HEADER_OFFSET) {
                            let (p2, h2, _) = read_header(d, o, opts.mode, opts.retries)?;
                            if p2 == HeaderProbe::Valid {
                                (p2, h2)
                            } else {
                                (p, h)
                            }
                        } else {
                            (p, h)
                        }
                    } else {
                        (p, h)
                    }
                } else {
                    (p, h)
                }
            }
        };
        let (header, source, alternate) = match (opts.header, ph, alt_h) {
            (HeaderChoice::Alternate, _, Some(a)) => (
                a,
                HeaderSource::Alternate,
                AlternateState::Probe(HeaderProbe::Valid),
            ),
            (HeaderChoice::Alternate, _, None) | (_, None, None) => {
                return Err(HfsError::NotHfsPlus {
                    primary,
                    alternate: alt_probe,
                })
            }
            (_, Some(p), alt) => {
                let st = match alt {
                    Some(a) => {
                        let diff = p.differing_fields(&a);
                        if diff.is_empty() {
                            AlternateState::Matches
                        } else {
                            AlternateState::Differs(diff)
                        }
                    }
                    None => AlternateState::Probe(alt_probe.clone()),
                };
                (p, HeaderSource::Primary, st)
            }
            (HeaderChoice::Primary, None, Some(_)) => {
                return Err(HfsError::NotHfsPlus {
                    primary,
                    alternate: alt_probe,
                })
            }
            (HeaderChoice::Auto, None, Some(a)) => {
                anomalies.push(HfsAnomaly::PrimaryHeader(primary.clone()));
                (
                    a,
                    HeaderSource::Alternate,
                    AlternateState::Probe(HeaderProbe::Valid),
                )
            }
        };
        if !matches!(
            alternate,
            AlternateState::Matches
                | AlternateState::Probe(HeaderProbe::Valid | HeaderProbe::NotChecked)
        ) {
            anomalies.push(HfsAnomaly::Alternate(alternate.clone()));
        }
        for n in &header.notes {
            anomalies.push(HfsAnomaly::HeaderNote(n.clone()));
        }
        let needed = header.volume_bytes();
        let have = dev_size.saturating_sub(base);
        if needed > have {
            anomalies.push(HfsAnomaly::VolumeTruncated { needed, have });
        }
        if header.has(attr::JOURNALED) {
            anomalies.push(if header.has(attr::UNMOUNTED) {
                HfsAnomaly::Journaled
            } else {
                HfsAnomaly::JournalNotReplayed
            });
        } else if !header.has(attr::UNMOUNTED) {
            anomalies.push(HfsAnomaly::NotUnmounted);
        }
        if header.has(attr::BOOT_VOLUME_INCONSISTENT) {
            anomalies.push(HfsAnomaly::Inconsistent);
        }
        let (bs, tb) = (header.block_size, header.total_blocks);
        let special = |anoms: &mut Vec<HfsAnomaly>, s: SpecialFile, l: &ForkLayout| {
            for i in &l.issues {
                anoms.push(HfsAnomaly::SpecialFork { file: s, issue: *i });
            }
        };
        // Árbol de extents: solo los 8 tramos de la cabecera (no puede desbordar).
        let ext_layout = layout_live(ForkKind::Data, &header.extents_file, Some(&[]), bs, tb);
        special(&mut anomalies, SpecialFile::Extents, &ext_layout);
        let extents = match BTree::open(
            Arc::clone(&dev),
            base,
            opts.retries,
            TreeKind::Extents,
            ext_layout,
            opts.mode,
        ) {
            Ok(t) => Some(t),
            Err(e @ HfsError::Io(_)) => return Err(e),
            Err(e) if opts.mode == Mode::Strict => return Err(e),
            Err(e) => {
                anomalies.push(HfsAnomaly::TreeUnusable {
                    tree: TreeKind::Extents,
                    error: e.to_string(),
                });
                None
            }
        };
        let special_layout = |s: SpecialFile| {
            let f = header.fork(s);
            let ovf = if f.record_blocks() < f.logical_size.div_ceil(u64::from(bs)) {
                extents
                    .as_ref()
                    .and_then(|t| overflow_records(t, s.cnid(), ForkKind::Data))
            } else {
                Some(Vec::new())
            };
            layout_live(ForkKind::Data, f, ovf.as_deref(), bs, tb)
        };
        let cat_layout = special_layout(SpecialFile::Catalog);
        special(&mut anomalies, SpecialFile::Catalog, &cat_layout);
        let catalog = BTree::open(
            Arc::clone(&dev),
            base,
            opts.retries,
            TreeKind::Catalog,
            cat_layout,
            opts.mode,
        )?;
        let allocation = special_layout(SpecialFile::Allocation);
        special(&mut anomalies, SpecialFile::Allocation, &allocation);
        let attributes = if header.attributes_file.is_empty() {
            None
        } else {
            let l = special_layout(SpecialFile::Attributes);
            special(&mut anomalies, SpecialFile::Attributes, &l);
            // Árbol opcional: solo hace falta para decmpfs; se abre en tolerante y sus notas se
            // informan.
            match BTree::open(
                Arc::clone(&dev),
                base,
                opts.retries,
                TreeKind::Attributes,
                l,
                Mode::Tolerant,
            ) {
                Ok(t) => Some(t),
                Err(e @ HfsError::Io(_)) => return Err(e),
                Err(e) => {
                    anomalies.push(HfsAnomaly::TreeUnusable {
                        tree: TreeKind::Attributes,
                        error: e.to_string(),
                    });
                    None
                }
            }
        };
        for t in [Some(&catalog), extents.as_ref(), attributes.as_ref()]
            .into_iter()
            .flatten()
        {
            for n in &t.notes {
                anomalies.push(HfsAnomaly::TreeNote {
                    tree: t.kind,
                    note: *n,
                });
            }
        }
        let bad_blocks: Vec<ExtentDescriptor> = extents
            .as_ref()
            .and_then(|t| overflow_records(t, BAD_BLOCKS_ID, ForkKind::Data))
            .unwrap_or_default()
            .into_iter()
            .flat_map(|(_, e)| e.into_iter().filter(|x| x.block_count != 0))
            .collect();
        if !bad_blocks.is_empty() {
            anomalies.push(HfsAnomaly::BadBlocks {
                blocks: bad_blocks.iter().map(|e| u64::from(e.block_count)).sum(),
            });
        }
        let case_sensitive =
            header.flavor == Flavor::Hfsx && catalog.header.key_compare_type == BINARY_COMPARE;
        let info = VolumeInfo {
            catalog: catalog.header,
            extents: extents.as_ref().map(|t| t.header),
            attributes: attributes.as_ref().map(|t| t.header),
            header,
            source,
            primary,
            alternate,
            wrapper,
            base,
            case_sensitive,
            private_data_dir: None,
            private_dir_dir: None,
            bad_blocks,
            anomalies,
            options: opts,
        };
        let mut vol = HfsVolume {
            dev,
            info,
            catalog,
            extents,
            attributes,
            allocation,
            deleted: Mutex::new(None),
            inodes: Mutex::new(None),
        };
        let (root, _) = vol.children(ROOT_ID);
        let pd = private_data_name();
        let pdir = private_dir_name();
        for e in &root {
            if e.kind == EntryKind::Folder && e.name_units == pd {
                vol.info.private_data_dir = Some(e.cnid);
            }
            if e.kind == EntryKind::Folder && e.name_units == pdir {
                vol.info.private_dir_dir = Some(e.cnid);
            }
        }
        Ok(vol)
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    pub fn header(&self) -> &VolumeHeader {
        &self.info.header
    }

    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }

    /// `true` si la entrada es una de las carpetas privadas de los enlaces duros.
    pub fn is_private(&self, e: &CatalogEntry) -> bool {
        e.parent_id == ROOT_ID
            && (Some(e.cnid) == self.info.private_data_dir
                || Some(e.cnid) == self.info.private_dir_dir)
    }

    /// Hilo del CNID (`Ok(None)` si no existe).
    pub fn thread(&self, cnid: u32) -> (Option<Thread>, Vec<TreeIssue>) {
        let cmp = |k: &[u8]| -> Option<Ordering> {
            let c = cmp_parent(k, cnid)?;
            Some(match c {
                Ordering::Equal if k.len() >= 8 && be16(k, 6) == 0 => Ordering::Equal,
                Ordering::Equal => Ordering::Greater,
                o => o,
            })
        };
        let mut found = None;
        let issues = self.catalog.scan(&cmp, &mut |_, _, v| {
            found = parse_thread(v);
            false
        });
        (found, issues)
    }

    /// Hijos vivos de una carpeta en el orden del catálogo (sin resolver enlaces).
    fn children(&self, parent: u32) -> (Vec<CatalogEntry>, Vec<ListingIssue>) {
        let mut out = Vec::new();
        let mut truncated = false;
        let issues = self
            .catalog
            .scan(&|k| cmp_parent(k, parent), &mut |_, k, v| {
                if out.len() >= MAX_LISTING {
                    truncated = true;
                    return false;
                }
                if let Some(key) = parse_key(k) {
                    if !key.name.is_empty() {
                        if let Some(e) = parse_entry(&key, v) {
                            out.push(e);
                        }
                    }
                }
                true
            });
        let mut li: Vec<ListingIssue> = issues.into_iter().map(ListingIssue::Tree).collect();
        if truncated {
            li.push(ListingIssue::Truncated { max: MAX_LISTING });
        }
        (out, li)
    }

    /// Nodos indirectos de los enlaces duros (de fichero y de directorio) por nombre.
    fn inodes(&self) -> Arc<InodeMap> {
        let mut g = self.inodes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(m) = &*g {
            return Arc::clone(m);
        }
        let mut m = HashMap::new();
        for d in [self.info.private_data_dir, self.info.private_dir_dir]
            .into_iter()
            .flatten()
        {
            for e in self.children(d).0 {
                m.insert(e.name_units.clone(), e);
            }
        }
        let m = Arc::new(m);
        *g = Some(Arc::clone(&m));
        m
    }

    /// Resuelve los enlaces duros de una entrada viva: los forks, los indicadores y los permisos
    /// pasan a ser los del nodo indirecto y `link_target` su CNID.
    fn resolve_link(&self, e: &mut CatalogEntry) -> Option<ListingIssue> {
        let (name, inode) = match e.link {
            LinkKind::Hard { inode } => (format!("iNode{inode}"), inode),
            LinkKind::Directory { inode } => (format!("dir_{inode}"), inode),
            _ => return None,
        };
        let units: Vec<u16> = name.encode_utf16().collect();
        match self.inodes().get(&units) {
            Some(t) => {
                e.link_target = Some(t.cnid);
                if e.link != (LinkKind::Directory { inode }) {
                    e.data_fork = t.data_fork;
                    e.resource_fork = t.resource_fork;
                    e.flags = t.flags;
                    e.bsd.owner_flags = t.bsd.owner_flags;
                }
                None
            }
            None => Some(ListingIssue::HardLinkUnresolved {
                name: e.name.clone(),
                inode,
            }),
        }
    }

    /// Lista un directorio: vivos (con los enlaces resueltos) y, si se pide, los borrados cuyo
    /// padre es este directorio (la primera vez recorre el catálogo entero; ver
    /// [`HfsVolume::deleted`]).
    pub fn list_dir(&self, dir: u32, include_deleted: bool) -> Result<DirListing, HfsError> {
        let (mut entries, mut issues) = self.children(dir);
        for e in &mut entries {
            if let Some(i) = self.resolve_link(e) {
                issues.push(i);
            }
        }
        if include_deleted {
            if let Some(scan) = self.deleted(&NoObserver)? {
                entries.extend(scan.children(dir).cloned());
            }
        }
        Ok(DirListing { entries, issues })
    }

    /// CNID de la carpeta a la que lleva una entrada (carpeta o enlace duro de directorio).
    pub fn subdir(&self, e: &CatalogEntry) -> Option<u32> {
        match (e.kind, e.link) {
            (EntryKind::Folder, _) => Some(e.cnid),
            (_, LinkKind::Directory { .. }) => e.link_target,
            _ => None,
        }
    }

    /// Resuelve una ruta absoluta entre las entradas vivas («/» o «\» como separador).
    pub fn resolve(&self, path: &str) -> Result<Resolved, HfsError> {
        let parts: Vec<&str> = path
            .split(['/', '\\'])
            .filter(|p| !p.is_empty() && *p != ".")
            .collect();
        if parts.contains(&"..") {
            return Err(HfsError::InvalidPath {
                path: path.into(),
                reason: "«..» no se admite".into(),
            });
        }
        let mut dir = ROOT_ID;
        let mut entry = None;
        for (i, part) in parts.iter().enumerate() {
            let typed: Vec<u16> = part.encode_utf16().collect();
            let listing = self.list_dir(dir, false)?;
            let exact = listing
                .entries
                .iter()
                .find(|e| posix_units(&e.name_units) == typed);
            let found = exact.or_else(|| {
                listing.entries.iter().find(|e| {
                    names_match(
                        &posix_units(&e.name_units),
                        &typed,
                        self.info.case_sensitive,
                    )
                })
            });
            let Some(e) = found else {
                return Err(HfsError::NotFound {
                    path: path.into(),
                    component: (*part).into(),
                });
            };
            if i + 1 < parts.len() {
                dir = self
                    .subdir(e)
                    .ok_or_else(|| HfsError::NotADirectory { path: path.into() })?;
            }
            entry = Some(e.clone());
        }
        Ok(Resolved { entry })
    }

    /// Recorre en profundidad desde `start` (CNID de una carpeta) con rutas que empiezan por
    /// `base`. Las carpetas privadas no se recorren; un directorio ya visitado no se repite. Con
    /// `include_deleted`, también los borrados y, desde la raíz, la carpeta sintética
    /// [`ORPHANS_FOLDER`]. `visit` devuelve `false` para cancelar (resultado `None`).
    pub fn walk(
        &self,
        start: u32,
        base: &str,
        include_deleted: bool,
        visit: &mut dyn FnMut(&WalkItem) -> bool,
    ) -> Result<Option<WalkSummary>, HfsError> {
        let mut summary = WalkSummary::default();
        let mut seen = HashSet::new();
        seen.insert(start);
        let mut index = 0usize;
        // Pila de (carpeta, ruta, índice del padre, profundidad, entradas pendientes).
        struct Frame {
            path: String,
            parent: Option<usize>,
            depth: usize,
            pending: std::vec::IntoIter<CatalogEntry>,
        }
        let base = base.trim_end_matches(['/', '\\']).to_string();
        let list = |dir: u32, deleted_dir: bool, path: &str, s: &mut WalkSummary| {
            if deleted_dir {
                return Ok::<_, HfsError>(
                    self.deleted(&NoObserver)?
                        .map(|d| d.children(dir).cloned().collect())
                        .unwrap_or_default(),
                );
            }
            let l = self.list_dir(dir, include_deleted)?;
            for i in l.issues {
                s.problems.push((path.to_string(), i));
            }
            Ok(l.entries
                .into_iter()
                .filter(|e| !self.is_private(e))
                .collect::<Vec<_>>())
        };
        let mut first = list(start, false, &base, &mut summary)?;
        if include_deleted && start == ROOT_ID {
            if let Some(d) = self.deleted(&NoObserver)? {
                if d.orphans().next().is_some() {
                    first.push(synthetic_folder());
                }
            }
        }
        let mut stack = vec![Frame {
            path: base,
            parent: None,
            depth: 0,
            pending: first.into_iter(),
        }];
        while let Some(top) = stack.last_mut() {
            let Some(e) = top.pending.next() else {
                stack.pop();
                continue;
            };
            let path = format!("{}/{}", top.path, e.name);
            let item = WalkItem {
                path: path.clone(),
                entry: e,
                parent_index: top.parent,
                depth: top.depth,
            };
            if !visit(&item) {
                return Ok(None);
            }
            let my_index = index;
            index += 1;
            let e = item.entry;
            if !e.is_dir() {
                summary.files += 1;
                continue;
            }
            summary.directories += 1;
            let depth = item.depth + 1;
            if depth > MAX_DEPTH {
                summary.cycles += 1;
                continue;
            }
            let children = if e.cnid == 0 {
                self.deleted(&NoObserver)?
                    .map(|d| d.orphans().cloned().collect())
                    .unwrap_or_default()
            } else if e.is_deleted() {
                if !seen.insert(e.cnid) {
                    summary.cycles += 1;
                    continue;
                }
                list(e.cnid, true, &path, &mut summary)?
            } else {
                let Some(d) = self.subdir(&e) else {
                    continue;
                };
                if !seen.insert(d) {
                    summary.cycles += 1;
                    continue;
                }
                list(d, false, &path, &mut summary)?
            };
            stack.push(Frame {
                path,
                parent: Some(my_index),
                depth,
                pending: children.into_iter(),
            });
        }
        Ok(Some(summary))
    }

    /// Estado de asignación de `[start, start + count)` en tramos.
    fn allocation_runs(&self, start: u32, count: u32) -> Vec<(u32, Allocation)> {
        let mut out: Vec<(u32, Allocation)> = Vec::new();
        let mut push = |a: Allocation| match out.last_mut() {
            Some((n, s)) if *s == a => *n += 1,
            _ => out.push((1, a)),
        };
        let (from, to) = (u64::from(start), u64::from(start) + u64::from(count));
        let mut b = from;
        while b < to {
            let byte0 = b / 8;
            let nbytes = ((to - 1) / 8 - byte0 + 1).min(1 << 20) as usize;
            let chunk = read_layout(
                &*self.dev,
                self.info.base,
                &self.allocation,
                byte0,
                nbytes,
                DEFAULT_FILL,
                self.info.options.retries,
            );
            let (data, bad): (Vec<u8>, Vec<(u64, u64)>) = match chunk {
                Ok(c) => {
                    let bad = c
                        .ranges
                        .iter()
                        .filter(|r| !r.state.is_trustworthy())
                        .map(|r| (r.offset, r.offset + r.length))
                        .collect();
                    (c.data, bad)
                }
                Err(_) => (vec![0; nbytes], vec![(byte0, byte0 + nbytes as u64)]),
            };
            let end = to.min((byte0 + nbytes as u64) * 8);
            while b < end {
                let byte = b / 8;
                let idx = (byte - byte0) as usize;
                let a = if idx >= data.len() || bad.iter().any(|&(x, y)| x <= byte && byte < y) {
                    Allocation::Unknown
                } else if data[idx] & (0x80 >> (b % 8)) != 0 {
                    Allocation::Used
                } else {
                    Allocation::Free
                };
                push(a);
                b += 1;
            }
        }
        out
    }

    /// Valor del atributo `name` del fichero `file_id` (solo en línea o con fork, hasta 1 MiB).
    fn attribute(&self, file_id: u32, name: &str) -> Option<Vec<u8>> {
        let tree = self.attributes.as_ref()?;
        let want: Vec<u16> = name.encode_utf16().collect();
        let cmp = |k: &[u8]| -> Option<Ordering> {
            if k.len() < 8 {
                return None;
            }
            Some(be32(k, 4).cmp(&file_id))
        };
        let mut found = None;
        tree.scan(&cmp, &mut |_, k, v| match parse_attr_key(k) {
            Some(ak) if ak.name == want && ak.start_block == 0 => {
                found = parse_attr_value(v);
                false
            }
            _ => true,
        });
        match found? {
            AttrValue::Inline(d) => Some(d),
            AttrValue::Fork(f) if f.logical_size <= 1 << 20 => {
                let l = layout_live(
                    ForkKind::Data,
                    &f,
                    Some(&[]),
                    self.info.header.block_size,
                    self.info.header.total_blocks,
                );
                let c = read_layout(
                    &*self.dev,
                    self.info.base,
                    &l,
                    0,
                    f.logical_size as usize,
                    DEFAULT_FILL,
                    self.info.options.retries,
                )
                .ok()?;
                c.all_trustworthy().then_some(c.data)
            }
            _ => None,
        }
    }

    fn fork_layout(&self, e: &CatalogEntry, kind: ForkKind) -> ForkLayout {
        let f = match kind {
            ForkKind::Data => &e.data_fork,
            ForkKind::Resource => &e.resource_fork,
        };
        let (bs, tb) = (self.info.header.block_size, self.info.header.total_blocks);
        if e.is_deleted() {
            return layout_deleted(kind, f, bs, tb, &mut |s, c| self.allocation_runs(s, c));
        }
        let id = e.link_target.unwrap_or(e.cnid);
        let ovf = if f.record_blocks() < f.logical_size.div_ceil(u64::from(bs)) {
            self.extents
                .as_ref()
                .and_then(|t| overflow_records(t, id, kind))
        } else {
            Some(Vec::new())
        };
        layout_live(kind, f, ovf.as_deref(), bs, tb)
    }

    /// Contenido de un fork de una entrada. El fork de datos de un fichero comprimido (decmpfs)
    /// se da descomprimido; el de recursos, tal cual.
    pub fn content(&self, e: &CatalogEntry, kind: ForkKind) -> Result<Content, HfsError> {
        if kind == ForkKind::Data && e.is_compressed() {
            if e.is_deleted() {
                let mut c = decmpfs_missing();
                c.issues = vec![CompressionIssue::AttributeMissing];
                return Ok(Content::Compressed(c));
            }
            let id = e.link_target.unwrap_or(e.cnid);
            let attr = self.attribute(id, DECMPFS_ATTR);
            let rsrc = self.fork_layout(e, ForkKind::Resource);
            let c = crate::decmpfs::layout(
                &*self.dev,
                self.info.base,
                attr.as_deref(),
                rsrc,
                self.info.options.retries,
            )?;
            return Ok(Content::Compressed(c));
        }
        Ok(Content::Fork(self.fork_layout(e, kind)))
    }

    /// Lee `len` bytes desde `offset`.
    pub fn read(
        &self,
        c: &Content,
        offset: u64,
        len: usize,
        fill: [u8; 4],
    ) -> Result<Chunk, HfsError> {
        let r = self.info.options.retries;
        match c {
            Content::Fork(l) => read_layout(&*self.dev, self.info.base, l, offset, len, fill, r),
            Content::Compressed(cl) => {
                read_compressed(&*self.dev, self.info.base, cl, offset, len, fill, r)
            }
        }
    }

    /// Copia el contenido a `w` por trozos.
    pub fn copy(
        &self,
        c: &Content,
        policy: CopyPolicy,
        w: &mut dyn std::io::Write,
    ) -> Result<CopyReport, CopyError> {
        let mut report = CopyReport::default();
        let size = c.size();
        let mut off = 0u64;
        while off < size {
            let n = (size - off).min(COPY_CHUNK as u64) as usize;
            let mut chunk = self.read(c, off, n, policy.fill)?;
            apply_policy(&mut chunk, policy);
            w.write_all(&chunk.data).map_err(CopyError::Write)?;
            for r in chunk.ranges {
                report.add(r);
            }
            off += n as u64;
        }
        Ok(report)
    }

    /// Destino de un enlace simbólico (`None` si no lo es o si sus bytes no son fiables).
    pub fn symlink_target(&self, e: &CatalogEntry) -> Result<Option<String>, HfsError> {
        if !e.is_symlink() || e.data_fork.logical_size > MAX_SYMLINK {
            return Ok(None);
        }
        let c = self.content(e, ForkKind::Data)?;
        let chunk = self.read(&c, 0, c.size() as usize, DEFAULT_FILL)?;
        Ok(chunk
            .all_trustworthy()
            .then(|| String::from_utf8_lossy(&chunk.data).into_owned()))
    }

    /// Busca registros de carpeta y fichero borrados en los nodos libres del catálogo, en el
    /// espacio sin usar de las hojas y en los nodos dañados. La primera llamada recorre el
    /// catálogo entero (cancelable: `None`); el resultado se guarda.
    pub fn deleted(&self, obs: &dyn ScanObserver) -> Result<Option<Arc<DeletedScan>>, HfsError> {
        if let Some(d) = &*self.deleted.lock().unwrap_or_else(|p| p.into_inner()) {
            return Ok(Some(Arc::clone(d)));
        }
        let Some(scan) = self.scan_deleted(obs) else {
            return Ok(None);
        };
        let scan = Arc::new(scan);
        *self.deleted.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&scan));
        Ok(Some(scan))
    }

    fn scan_deleted(&self, obs: &dyn ScanObserver) -> Option<DeletedScan> {
        let mut s = DeletedScan::default();
        let (map, map_issues) = self.catalog.node_map();
        s.map_issues = map_issues;
        let p = Plausibility {
            total_blocks: self.info.header.total_blocks,
            block_size: self.info.header.block_size,
        };
        let total = u64::from(self.catalog.nodes);
        let mut found: Vec<(CatalogEntry, DeletedInfo)> = Vec::new();
        for n in 1..self.catalog.nodes {
            if obs.cancelled() {
                return None;
            }
            if n % 64 == 0 {
                obs.progress(u64::from(n), total);
            }
            s.nodes_scanned += 1;
            let free = map.get(n as usize).copied().flatten() == Some(false);
            if free {
                s.free_nodes += 1;
            }
            let (data, from, to, origin) = match self.catalog.read_raw(n) {
                RawNode::Unusable(e) => {
                    if !matches!(e, crate::btree::NodeError::OutOfTree { .. }) && !free {
                        s.unreadable_nodes.push(n);
                    }
                    continue;
                }
                RawNode::Ok(node) if free => {
                    let len = node.data.len();
                    (node.data, 14, len, RecordOrigin::FreeNode)
                }
                RawNode::Damaged(d, _) => {
                    let len = d.len();
                    let o = if free {
                        RecordOrigin::FreeNode
                    } else {
                        RecordOrigin::DamagedNode
                    };
                    (d, 14, len, o)
                }
                RawNode::Ok(node) => {
                    if node.desc.kind != crate::btree::NodeKind::Leaf {
                        continue;
                    }
                    let (a, b) = node.slack();
                    (node.data, a, b, RecordOrigin::NodeSlack)
                }
            };
            for (off, e) in carve(&data, from, to, &p) {
                if found.len() >= MAX_DELETED {
                    s.truncated = true;
                    break;
                }
                found.push((
                    e,
                    DeletedInfo {
                        origin,
                        node: n,
                        offset: off as u16,
                        parent: ParentState::Missing,
                    },
                ));
            }
        }
        obs.progress(total, total);
        // Un CNID con hilo vivo es una copia vieja de un registro vivo.
        let mut live_cache: HashMap<u32, Option<EntryKind>> = HashMap::new();
        let mut live = |cnid: u32| -> Option<EntryKind> {
            *live_cache
                .entry(cnid)
                .or_insert_with(|| self.thread(cnid).0.map(|t| t.kind))
        };
        let mut best: HashMap<u32, usize> = HashMap::new();
        let mut kept: Vec<CatalogEntry> = Vec::new();
        for (mut e, d) in found {
            if obs.cancelled() {
                return None;
            }
            if live(e.cnid).is_some() {
                s.stale_live_copies += 1;
                continue;
            }
            e.deleted = Some(d);
            match best.get(&e.cnid) {
                Some(&i) => {
                    s.duplicates += 1;
                    let k = &kept[i];
                    if (e.content_mod_date, e.attribute_mod_date)
                        > (k.content_mod_date, k.attribute_mod_date)
                    {
                        kept[i] = e;
                    }
                }
                None => {
                    best.insert(e.cnid, kept.len());
                    kept.push(e);
                }
            }
        }
        let deleted_folders: HashSet<u32> = kept
            .iter()
            .filter(|e| e.kind == EntryKind::Folder)
            .map(|e| e.cnid)
            .collect();
        for (i, e) in kept.iter_mut().enumerate() {
            let parent = if live(e.parent_id) == Some(EntryKind::Folder) {
                ParentState::Live
            } else if deleted_folders.contains(&e.parent_id) {
                ParentState::Deleted
            } else {
                ParentState::Missing
            };
            if let Some(d) = &mut e.deleted {
                d.parent = parent;
            }
            if parent != ParentState::Missing {
                s.by_parent.entry(e.parent_id).or_default().push(i);
            }
        }
        s.entries = kept;
        Some(s)
    }
}

fn synthetic_folder() -> CatalogEntry {
    let units: Vec<u16> = ORPHANS_FOLDER.encode_utf16().collect();
    let mut e = parse_entry(
        &crate::catalog::CatalogKey {
            parent_id: ROOT_ID,
            name: units,
        },
        &{
            let mut v = vec![0u8; crate::catalog::FOLDER_SIZE];
            v[1] = 1;
            v
        },
    )
    .expect("registro de carpeta sintético");
    e.cnid = 0;
    e
}

fn decmpfs_missing() -> CompressedLayout {
    CompressedLayout {
        method: Method::Unsupported(0),
        size: 0,
        inline: None,
        resource: None,
        blocks: Vec::new(),
        issues: Vec::new(),
    }
}

impl CatalogEntry {
    /// `true` en la carpeta sintética de los borrados sin carpeta.
    pub fn is_synthetic(&self) -> bool {
        self.cnid == 0
    }
}
