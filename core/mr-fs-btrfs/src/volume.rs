//! Volumen Btrfs: apertura (superbloque y copias, mapa de chunks, árbol de raíces o una raíz de
//! respaldo), subvolúmenes e instantáneas, directorios, rutas y recorrido del árbol.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use mr_common::Confidence;
use mr_io::BlockDevice;
use mr_part::Severity;

use crate::chunk::{Chunk, ChunkError, ChunkMap, Mapping, Profile};
use crate::csum::CsumType;
use crate::items::{
    parse_dir_items, parse_inode_extrefs, parse_inode_refs, DirItem, FileType, InodeItem, RootItem,
    RootRef,
};
use crate::node::{key_type, objectid, Key, Trust};
use crate::read::read_span;
use crate::superblock::{self, DevItem, SuperError, SuperNote, Superblock, SUPER_OFFSETS};
use crate::tree::{Expect, Mode, NodeIssue, Reader, TreeRoot, WalkOutcome};
use crate::BtrfsError;

/// Qué superbloque se usa.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SuperChoice {
    /// El principal si es utilizable; si no, la copia utilizable de mayor generación.
    #[default]
    Auto,
    /// Una copia concreta (0 = principal, 1 = 64 MiB, 2 = 256 GiB).
    Copy(usize),
}

/// Qué raíz del árbol de raíces se usa.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RootChoice {
    /// La actual; si no se puede leer, la raíz de respaldo legible más reciente (informado).
    #[default]
    Auto,
    /// Solo la actual.
    Current,
    /// La raíz de respaldo de esa generación (o la actual si es la suya).
    Generation(u64),
}

/// Opciones de apertura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    pub mode: Mode,
    pub superblock: SuperChoice,
    pub root: RootChoice,
    /// Reintentos por sector.
    pub retries: u32,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            mode: Mode::Strict,
            superblock: SuperChoice::Auto,
            root: RootChoice::Auto,
            retries: 1,
        }
    }
}

/// Estado de una copia del superbloque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuperState {
    /// Pasa todas las comprobaciones.
    Valid {
        generation: u64,
    },
    /// Interpretable, con problemas que solo acepta el modo tolerante.
    Suspect {
        generation: u64,
        notes: Vec<SuperNote>,
    },
    Invalid(SuperError),
    Unreadable {
        lbas: Vec<u64>,
    },
    /// La copia no cabe en el origen.
    OutsideSource,
}

impl SuperState {
    pub fn code(&self) -> &'static str {
        match self {
            SuperState::Valid { .. } => "valid",
            SuperState::Suspect { .. } => "suspect",
            SuperState::Invalid(_) => "invalid",
            SuperState::Unreadable { .. } => "unreadable",
            SuperState::OutsideSource => "outside_source",
        }
    }

    pub fn generation(&self) -> Option<u64> {
        match self {
            SuperState::Valid { generation } | SuperState::Suspect { generation, .. } => {
                Some(*generation)
            }
            _ => None,
        }
    }
}

impl fmt::Display for SuperState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SuperState::Valid { generation } => write!(f, "válido (generación {generation})"),
            SuperState::Suspect { generation, notes } => {
                let n: Vec<String> = notes.iter().map(|n| n.to_string()).collect();
                write!(f, "sospechoso (generación {generation}): {}", n.join("; "))
            }
            SuperState::Invalid(e) => write!(f, "no válido: {e}"),
            SuperState::Unreadable { lbas } => write!(f, "ilegible (LBA {lbas:?})"),
            SuperState::OutsideSource => write!(f, "fuera del origen"),
        }
    }
}

/// Resultado de examinar una copia del superbloque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuperProbe {
    pub index: usize,
    pub offset: u64,
    pub state: SuperState,
}

impl fmt::Display for SuperProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "copia {} ({}): {}", self.index, self.offset, self.state)
    }
}

/// De dónde sale la raíz del árbol de raíces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootSource {
    Current,
    Backup { slot: usize, generation: u64 },
}

/// Anomalía del volumen (código estable y gravedad).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtrfsAnomaly {
    /// No se usa el superbloque principal (`reason`) sino una copia.
    SuperFallback { used: usize, reason: String },
    /// Una copia del superbloque está dañada o tiene otra generación.
    SuperCopy { index: usize, state: String },
    /// Se aceptó un superbloque con problemas (modo tolerante).
    SuperAccepted { notes: Vec<String> },
    /// Características incompatibles desconocidas o no soportadas (modo tolerante).
    UnsupportedFeatures(Vec<String>),
    /// Tipo de checksum que no se puede calcular: nada se comprueba.
    ChecksumUnsupported(CsumType),
    /// Volumen de varios dispositivos: solo se lee lo que está en este.
    MultiDevice { num_devices: u64, devid: u64 },
    /// Chunk de la matriz del superbloque o del árbol de chunks rechazado.
    ChunkRejected { logical: u64, reason: ChunkError },
    /// Chunk con un perfil que este lector no lee en un dispositivo.
    ChunkProfile { logical: u64, profile: Profile },
    /// Chunk cuyas copias están todas en otros dispositivos.
    ChunkMissingDevice { logical: u64 },
    /// El árbol de chunks no se pudo leer entero.
    ChunkTreeIncomplete { issues: usize },
    /// La raíz actual no se pudo leer y se usa una de respaldo (versión anterior).
    RootFallback { generation: u64, current: u64 },
    /// Se pidió una generación anterior.
    OlderGeneration { generation: u64, current: u64 },
    /// Hay un árbol de registro sin reproducir: los últimos `fsync` no se ven.
    LogTreePresent,
    /// Sin árbol de checksums: los datos no se pueden comprobar.
    CsumTreeMissing,
    /// El árbol de raíces no se pudo recorrer entero.
    RootTreeIncomplete { issues: usize },
}

impl BtrfsAnomaly {
    pub fn code(&self) -> &'static str {
        match self {
            BtrfsAnomaly::SuperFallback { .. } => "super_fallback",
            BtrfsAnomaly::SuperCopy { .. } => "super_copy",
            BtrfsAnomaly::SuperAccepted { .. } => "super_accepted_tolerant",
            BtrfsAnomaly::UnsupportedFeatures(_) => "unsupported_features",
            BtrfsAnomaly::ChecksumUnsupported(_) => "checksum_unsupported",
            BtrfsAnomaly::MultiDevice { .. } => "multi_device",
            BtrfsAnomaly::ChunkRejected { .. } => "chunk_rejected",
            BtrfsAnomaly::ChunkProfile { .. } => "chunk_profile_unsupported",
            BtrfsAnomaly::ChunkMissingDevice { .. } => "chunk_missing_device",
            BtrfsAnomaly::ChunkTreeIncomplete { .. } => "chunk_tree_incomplete",
            BtrfsAnomaly::RootFallback { .. } => "root_fallback",
            BtrfsAnomaly::OlderGeneration { .. } => "older_generation",
            BtrfsAnomaly::LogTreePresent => "log_tree_present",
            BtrfsAnomaly::CsumTreeMissing => "csum_tree_missing",
            BtrfsAnomaly::RootTreeIncomplete { .. } => "root_tree_incomplete",
        }
    }

    pub fn severity(&self) -> Severity {
        match self {
            BtrfsAnomaly::SuperFallback { .. } => Severity::Compensated,
            BtrfsAnomaly::SuperCopy { .. }
            | BtrfsAnomaly::MultiDevice { .. }
            | BtrfsAnomaly::OlderGeneration { .. }
            | BtrfsAnomaly::LogTreePresent => Severity::Notice,
            BtrfsAnomaly::SuperAccepted { .. }
            | BtrfsAnomaly::UnsupportedFeatures(_)
            | BtrfsAnomaly::ChecksumUnsupported(_)
            | BtrfsAnomaly::ChunkRejected { .. }
            | BtrfsAnomaly::ChunkProfile { .. }
            | BtrfsAnomaly::ChunkMissingDevice { .. }
            | BtrfsAnomaly::ChunkTreeIncomplete { .. }
            | BtrfsAnomaly::RootFallback { .. }
            | BtrfsAnomaly::CsumTreeMissing
            | BtrfsAnomaly::RootTreeIncomplete { .. } => Severity::Suspicious,
        }
    }
}

impl fmt::Display for BtrfsAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BtrfsAnomaly::SuperFallback { used, reason } => {
                write!(f, "superbloque principal no utilizable ({reason}): se usa la copia {used}")
            }
            BtrfsAnomaly::SuperCopy { index, state } => {
                write!(f, "copia {index} del superbloque: {state}")
            }
            BtrfsAnomaly::SuperAccepted { notes } => {
                write!(f, "superbloque aceptado en modo tolerante: {}", notes.join("; "))
            }
            BtrfsAnomaly::UnsupportedFeatures(v) => {
                write!(f, "características no soportadas: {}", v.join(", "))
            }
            BtrfsAnomaly::ChecksumUnsupported(t) => write!(
                f,
                "checksum {} no soportado: ningún nodo ni dato se puede comprobar",
                t.code()
            ),
            BtrfsAnomaly::MultiDevice { num_devices, devid } => write!(
                f,
                "volumen de {num_devices} dispositivos: solo se lee el dispositivo {devid}"
            ),
            BtrfsAnomaly::ChunkRejected { logical, reason } => {
                write!(f, "chunk {logical} rechazado: {reason}")
            }
            BtrfsAnomaly::ChunkProfile { logical, profile } => write!(
                f,
                "chunk {logical} con perfil {} (no se lee en un solo dispositivo)",
                profile.code()
            ),
            BtrfsAnomaly::ChunkMissingDevice { logical } => {
                write!(f, "chunk {logical}: sus copias están en otros dispositivos")
            }
            BtrfsAnomaly::ChunkTreeIncomplete { issues } => write!(
                f,
                "árbol de chunks incompleto ({issues} problemas): puede faltar parte del mapeo"
            ),
            BtrfsAnomaly::RootFallback {
                generation,
                current,
            } => write!(
                f,
                "la raíz actual (generación {current}) no se puede leer: se usa la de respaldo de la generación {generation} (versión anterior)"
            ),
            BtrfsAnomaly::OlderGeneration {
                generation,
                current,
            } => write!(
                f,
                "vista de la generación {generation} (la actual es {current}): datos sin checksum posiblemente sobrescritos"
            ),
            BtrfsAnomaly::LogTreePresent => write!(
                f,
                "árbol de registro sin reproducir: los últimos cambios sincronizados no se ven"
            ),
            BtrfsAnomaly::CsumTreeMissing => {
                write!(f, "sin árbol de checksums: los datos no se comprueban")
            }
            BtrfsAnomaly::RootTreeIncomplete { issues } => write!(
                f,
                "árbol de raíces incompleto ({issues} problemas): pueden faltar subvolúmenes"
            ),
        }
    }
}

/// Dispositivo del árbol de chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub item: DevItem,
}

/// Información del volumen abierto.
#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub superblock: Superblock,
    /// Copia del superbloque usada.
    pub super_used: usize,
    pub probes: Vec<SuperProbe>,
    pub root_source: RootSource,
    /// Generación de la vista (la actual o la de la raíz de respaldo).
    pub generation: u64,
    pub chunks: Vec<Chunk>,
    pub devices: Vec<DevItem>,
    pub anomalies: Vec<BtrfsAnomaly>,
    pub options: OpenOptions,
}

impl VolumeInfo {
    /// Confianza (escala de ADR-022).
    pub fn confidence(&self) -> Confidence {
        let mut fixes = Vec::new();
        let mut susp = Vec::new();
        for a in &self.anomalies {
            match a.severity() {
                Severity::Compensated => fixes.push(a.to_string()),
                Severity::Suspicious | Severity::Invalid => susp.push(a.to_string()),
                Severity::Notice => {}
            }
        }
        if !susp.is_empty() {
            Confidence::Suspicious(susp)
        } else if !fixes.is_empty() {
            Confidence::ValidWithFixes(fixes)
        } else {
            Confidence::Valid
        }
    }

    /// `true` si la vista es de una generación anterior a la del superbloque.
    pub fn is_older_generation(&self) -> bool {
        self.generation < self.superblock.generation
    }
}

/// Identificador de un inodo: árbol (subvolumen) e inodo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InodeId {
    pub tree: u64,
    pub ino: u64,
}

/// Inodo leído.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    pub id: InodeId,
    pub item: InodeItem,
    pub trust: Trust,
}

/// A qué apunta una entrada de directorio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryTarget {
    Inode(InodeId),
    /// Subvolumen enlazado aquí: `root` es su directorio raíz, o `None` si la entrada no tiene su
    /// referencia en el árbol de raíces (por ejemplo, un subvolumen anidado dentro de una
    /// instantánea), en cuyo caso se presenta como un directorio vacío, como hace Linux.
    Subvolume {
        id: u64,
        root: Option<InodeId>,
    },
}

/// Problema de una entrada de directorio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryIssue {
    /// El inodo de la entrada no existe o no se pudo leer.
    InodeMissing,
    /// El tipo de la entrada no coincide con el del inodo.
    TypeMismatch,
    /// Solo está en DIR_ITEM (falta DIR_INDEX).
    OnlyInDirItem,
    /// Solo está en DIR_INDEX (falta DIR_ITEM).
    OnlyInDirIndex,
    /// Subvolumen sin referencia que lo enlace aquí: directorio vacío.
    SubvolumeNotLinked,
    /// La raíz del subvolumen no se pudo leer.
    SubvolumeUnreadable,
    /// El nombre contiene `/` o NUL.
    InvalidName,
    /// Entrada o inodo leídos de un nodo sospechoso (modo tolerante).
    Suspect,
}

impl EntryIssue {
    /// `true` si el contenido de la entrada falta o no es el que dice (no es un simple aviso).
    pub fn is_loss(self) -> bool {
        matches!(
            self,
            EntryIssue::InodeMissing | EntryIssue::TypeMismatch | EntryIssue::SubvolumeUnreadable
        )
    }

    pub fn code(self) -> &'static str {
        match self {
            EntryIssue::InodeMissing => "inode_missing",
            EntryIssue::TypeMismatch => "type_mismatch",
            EntryIssue::OnlyInDirItem => "only_in_dir_item",
            EntryIssue::OnlyInDirIndex => "only_in_dir_index",
            EntryIssue::SubvolumeNotLinked => "subvolume_not_linked",
            EntryIssue::SubvolumeUnreadable => "subvolume_unreadable",
            EntryIssue::InvalidName => "invalid_name",
            EntryIssue::Suspect => "suspect",
        }
    }
}

/// Entrada de directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Nombre original (bytes; Btrfs no impone codificación).
    pub name: Vec<u8>,
    pub kind: FileType,
    pub target: EntryTarget,
    pub index: Option<u64>,
    pub transid: u64,
    /// Inodo de destino (la raíz del subvolumen si es un subvolumen enlazado).
    pub inode: Option<Inode>,
    pub issues: Vec<EntryIssue>,
}

impl DirEntry {
    /// Nombre visible (UTF-8 con sustitución).
    pub fn display_name(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }

    pub fn is_dir(&self) -> bool {
        self.kind == FileType::Directory || matches!(self.target, EntryTarget::Subvolume { .. })
    }

    pub fn is_subvolume(&self) -> bool {
        matches!(self.target, EntryTarget::Subvolume { .. })
    }

    /// Inodo que se abre (`None` para un subvolumen no enlazado).
    pub fn id(&self) -> Option<InodeId> {
        match self.target {
            EntryTarget::Inode(i) => Some(i),
            EntryTarget::Subvolume { root, .. } => root,
        }
    }

    /// Tamaño del inodo (0 si no se pudo leer).
    pub fn size(&self) -> u64 {
        self.inode.as_ref().map_or(0, |i| i.item.size)
    }
}

/// Contenido de un directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    pub dir: InodeId,
    pub entries: Vec<DirEntry>,
    /// Recorrido de los elementos del directorio (daños, completitud).
    pub outcome: WalkOutcome,
    /// Elementos de directorio con bytes no interpretables.
    pub malformed_items: u32,
    /// Se alcanzó el límite de entradas.
    pub truncated: bool,
}

impl DirListing {
    /// Problemas del listado, o `None` si no hay ninguno.
    pub fn problem(&self, path: &str) -> Option<DirProblem> {
        let p = DirProblem {
            path: path.to_string(),
            issues: self.outcome.issues.clone(),
            complete: self.outcome.complete,
            suspect: self.outcome.suspect,
            malformed_items: self.malformed_items,
            truncated: self.truncated,
        };
        (!p.issues.is_empty() || !p.is_reliable()).then_some(p)
    }
}

/// Máximo de entradas de un listado.
pub const MAX_DIR_ENTRIES: usize = 1 << 21;
/// Profundidad máxima de rutas y de recorridos.
pub const MAX_DEPTH: usize = 4096;
/// Bytes máximos de una ruta: en un directorio con una ruta más larga no se entra.
pub const MAX_PATH_BYTES: usize = 32 << 10;
/// Bytes de rutas de subvolúmenes que se reconstruyen en un listado.
const MAX_SUBVOL_PATH_BYTES: usize = 64 << 20;
/// Máximo de directorios con problemas que guarda un recorrido.
pub const MAX_WALK_PROBLEMS: usize = 10_000;

/// Límites de un recorrido: acotan la memoria de quien guarda las rutas visitadas aunque el
/// volumen tenga cadenas de directorios muy profundas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkLimits {
    pub entries: u64,
    /// Suma de los bytes de las rutas de todas las entradas visitadas.
    pub total_path_bytes: u64,
}

impl Default for WalkLimits {
    fn default() -> Self {
        WalkLimits {
            entries: 1 << 22,
            total_path_bytes: 512 << 20,
        }
    }
}

/// Subvolumen o instantánea.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subvolume {
    pub id: u64,
    pub root: RootItem,
    pub trust: Trust,
    /// Subvolumen que lo contiene y directorio y nombre en él (ROOT_BACKREF).
    pub parent: Option<u64>,
    pub dirid: Option<u64>,
    pub name: Option<Vec<u8>>,
    /// Ruta desde el subvolumen de nivel superior (5), si se puede reconstruir.
    pub path: Option<String>,
    /// Subvolumen del que es instantánea (por `parent_uuid`).
    pub snapshot_of: Option<u64>,
    /// `parent_uuid` no nulo.
    pub is_snapshot: bool,
    /// Sin referencias: borrado pendiente de limpieza.
    pub deleted: bool,
}

/// Lista de subvolúmenes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubvolumeList {
    pub subvolumes: Vec<Subvolume>,
    /// Subvolumen por defecto (entrada `default` del directorio del árbol de raíces).
    pub default: Option<u64>,
    pub outcome: WalkOutcome,
    /// Elementos ROOT_ITEM o ROOT_BACKREF no interpretables.
    pub malformed_items: u32,
}

impl SubvolumeList {
    /// `true` si no puede faltar ningún subvolumen.
    pub fn is_complete(&self) -> bool {
        self.outcome.complete && self.malformed_items == 0
    }
}

/// Resultado de resolver una ruta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// La entrada de la última componente (`None` para el punto de partida).
    pub entry: Option<DirEntry>,
    /// Inodo al que lleva (`None` para un subvolumen no enlazado).
    pub id: Option<InodeId>,
}

/// Elemento visitado por [`BtrfsVolume::walk`].
#[derive(Debug, Clone)]
pub struct WalkItem {
    pub path: String,
    pub entry: DirEntry,
    /// Orden de visita del directorio que lo contiene (`None` para los hijos del inicio).
    pub parent_index: Option<usize>,
    pub index: usize,
}

/// Problemas de un directorio recorrido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirProblem {
    pub path: String,
    pub issues: Vec<NodeIssue>,
    pub complete: bool,
    /// Alguna entrada (o su ausencia) sale de un nodo sospechoso.
    pub suspect: bool,
    pub malformed_items: u32,
    pub truncated: bool,
}

impl DirProblem {
    /// `false` si pueden faltar entradas o no se garantizan las que hay (los daños compensados
    /// por otra copia no cuentan).
    pub fn is_reliable(&self) -> bool {
        self.complete && !self.suspect && self.malformed_items == 0 && !self.truncated
    }

    /// Descripción de cada problema.
    pub fn messages(&self) -> Vec<String> {
        let mut v: Vec<String> = self.issues.iter().map(|i| i.to_string()).collect();
        if !self.complete {
            v.push("listado incompleto (nodos no utilizables)".into());
        }
        if self.suspect {
            v.push("entradas de nodos sospechosos: pueden faltar o no ser correctas".into());
        }
        if self.malformed_items > 0 {
            v.push(format!(
                "{} elementos no interpretables: faltan entradas",
                self.malformed_items
            ));
        }
        if self.truncated {
            v.push(format!(
                "más de {MAX_DIR_ENTRIES} entradas: el resto no se lista"
            ));
        }
        v
    }
}

/// Resumen de un recorrido.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkSummary {
    pub directories: u64,
    pub entries: u64,
    pub problems: Vec<DirProblem>,
    /// Directorios con problemas que no caben en `problems` ([`MAX_WALK_PROBLEMS`]).
    pub problems_omitted: u64,
    /// Directorios a los que se volvía (ciclos) y no se siguieron.
    pub cycles: u64,
    /// Directorios en los que no se entró por [`MAX_DEPTH`] o [`MAX_PATH_BYTES`].
    pub too_deep: u64,
    /// El recorrido se detuvo por [`WalkLimits`]: faltan entradas.
    pub limited: bool,
}

impl WalkSummary {
    /// `true` si se vio todo el subárbol a partir de metadatos comprobados.
    pub fn is_reliable(&self) -> bool {
        self.problems.iter().all(DirProblem::is_reliable)
            && self.problems_omitted == 0
            && self.cycles == 0
            && self.too_deep == 0
            && !self.limited
    }

    /// Problemas del recorrido en conjunto (los de cada directorio están en `problems`).
    pub fn messages(&self) -> Vec<String> {
        let mut v = Vec::new();
        if self.cycles > 0 {
            v.push(format!("{} directorios repetidos no seguidos", self.cycles));
        }
        if self.too_deep > 0 {
            v.push(format!(
                "{} directorios demasiado profundos no recorridos (máximo {MAX_DEPTH} niveles y rutas de {MAX_PATH_BYTES} bytes)",
                self.too_deep
            ));
        }
        if self.limited {
            v.push(format!(
                "límite del recorrido alcanzado tras {} entradas: el resto no se incluye",
                self.entries
            ));
        }
        if self.problems_omitted > 0 {
            v.push(format!(
                "{} directorios más con problemas",
                self.problems_omitted
            ));
        }
        v
    }

    fn add_problem(&mut self, p: DirProblem) {
        if self.problems.len() < MAX_WALK_PROBLEMS {
            self.problems.push(p);
        } else {
            self.problems_omitted += 1;
        }
    }
}

/// Volumen Btrfs abierto (solo lectura).
pub struct BtrfsVolume {
    pub(crate) r: Reader,
    info: VolumeInfo,
    root_tree: TreeRoot,
    pub(crate) csum_tree: Option<TreeRoot>,
    fs_roots: Mutex<HashMap<u64, Option<(RootItem, Trust)>>>,
}

impl fmt::Debug for BtrfsVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BtrfsVolume")
            .field("generation", &self.info.generation)
            .finish_non_exhaustive()
    }
}

/// Examina las tres posiciones del superbloque.
pub fn probe_superblocks(
    dev: &dyn BlockDevice,
    retries: u32,
) -> Result<Vec<(SuperProbe, Option<Superblock>)>, BtrfsError> {
    let mut out = Vec::new();
    for (index, &offset) in SUPER_OFFSETS.iter().enumerate() {
        let state_sb = if offset + superblock::SUPER_SIZE as u64 > dev.size() {
            (SuperState::OutsideSource, None)
        } else {
            let s = read_span(dev, offset, superblock::SUPER_SIZE, retries)?;
            if !s.untrusted.is_empty() {
                (
                    SuperState::Unreadable {
                        lbas: s.untrusted.iter().map(|&(l, _, _)| l).collect(),
                    },
                    None,
                )
            } else {
                match superblock::parse(&s.data, offset) {
                    Err(e) => (SuperState::Invalid(e), None),
                    Ok((sb, notes)) if notes.is_empty() => (
                        SuperState::Valid {
                            generation: sb.generation,
                        },
                        Some(sb),
                    ),
                    Ok((sb, notes)) => (
                        SuperState::Suspect {
                            generation: sb.generation,
                            notes,
                        },
                        Some(sb),
                    ),
                }
            }
        };
        out.push((
            SuperProbe {
                index,
                offset,
                state: state_sb.0,
            },
            state_sb.1,
        ));
    }
    Ok(out)
}

fn usable(state: &SuperState, mode: Mode) -> bool {
    match state {
        SuperState::Valid { .. } => true,
        SuperState::Suspect { .. } => mode == Mode::Tolerant,
        _ => false,
    }
}

impl BtrfsVolume {
    /// Abre el volumen Btrfs que empieza en el primer byte de `dev`.
    pub fn open(dev: Arc<dyn BlockDevice>, opts: OpenOptions) -> Result<BtrfsVolume, BtrfsError> {
        let probed = probe_superblocks(dev.as_ref(), opts.retries)?;
        let probes: Vec<SuperProbe> = probed.iter().map(|(p, _)| p.clone()).collect();
        let mut anomalies = Vec::new();
        let used = match opts.superblock {
            SuperChoice::Copy(i) => {
                let Some((p, _)) = probed.get(i) else {
                    return Err(BtrfsError::SuperCopyUnusable {
                        index: i,
                        reason: "no existe".into(),
                    });
                };
                if !usable(&p.state, opts.mode) {
                    return Err(BtrfsError::SuperCopyUnusable {
                        index: i,
                        reason: p.state.to_string(),
                    });
                }
                i
            }
            SuperChoice::Auto => {
                if usable(&probed[0].0.state, opts.mode) {
                    0
                } else {
                    let best = probed
                        .iter()
                        .filter(|(p, _)| p.index > 0 && usable(&p.state, opts.mode))
                        .max_by_key(|(p, _)| p.state.generation());
                    match best {
                        Some((p, _)) => {
                            anomalies.push(BtrfsAnomaly::SuperFallback {
                                used: p.index,
                                reason: probed[0].0.state.to_string(),
                            });
                            p.index
                        }
                        None => return Err(BtrfsError::NotBtrfs { probes }),
                    }
                }
            }
        };
        let sb = probed[used]
            .1
            .clone()
            .ok_or(BtrfsError::Internal("superbloque"))?;
        if let SuperState::Suspect { notes, .. } = &probed[used].0.state {
            anomalies.push(BtrfsAnomaly::SuperAccepted {
                notes: notes.iter().map(|n| n.to_string()).collect(),
            });
        }
        for (p, other) in &probed {
            if p.index == used {
                continue;
            }
            match (&p.state, other) {
                (SuperState::OutsideSource, _) => {}
                (_, Some(o)) if o.fsid == sb.fsid && o.generation == sb.generation => {}
                (_, Some(o)) if o.fsid != sb.fsid => anomalies.push(BtrfsAnomaly::SuperCopy {
                    index: p.index,
                    state: "de otro volumen (fsid distinto)".into(),
                }),
                (s, _) => anomalies.push(BtrfsAnomaly::SuperCopy {
                    index: p.index,
                    state: s.to_string(),
                }),
            }
        }
        let unsupported = sb.incompat_flags & !superblock::incompat::READABLE;
        if unsupported != 0 {
            // En modo estricto el superbloque ya sería «sospechoso» y no se habría usado.
            anomalies.push(BtrfsAnomaly::UnsupportedFeatures(
                superblock::incompat::names(unsupported),
            ));
        }
        if !sb.csum_type.supported() {
            anomalies.push(BtrfsAnomaly::ChecksumUnsupported(sb.csum_type));
        }
        if sb.num_devices > 1 {
            anomalies.push(BtrfsAnomaly::MultiDevice {
                num_devices: sb.num_devices,
                devid: sb.dev_item.devid,
            });
        }
        if sb.log_root != 0 {
            anomalies.push(BtrfsAnomaly::LogTreePresent);
        }
        // Mapa de chunks: la matriz del superbloque y luego el árbol de chunks.
        let mut map = ChunkMap::new(sb.dev_item.devid);
        for c in &sb.sys_chunks {
            if let Err(e) = map.insert(c.clone()) {
                anomalies.push(BtrfsAnomaly::ChunkRejected {
                    logical: c.logical,
                    reason: e,
                });
            }
        }
        let mut r = Reader::new(
            dev,
            map,
            sb.nodesize,
            sb.sectorsize,
            sb.node_fsid(),
            sb.csum_type,
            opts.mode,
            opts.retries,
        );
        let chunk_root = TreeRoot {
            tree: objectid::CHUNK_TREE,
            bytenr: sb.chunk_root,
            level: sb.chunk_root_level,
            generation: sb.chunk_root_generation,
        };
        let mut chunks = Vec::new();
        let mut devices = Vec::new();
        let mut bad_chunks = Vec::new();
        let o = r.walk(&chunk_root, Key::MIN, Key::MAX, &mut |k, d, _| {
            match k.kind {
                key_type::CHUNK_ITEM if k.objectid == objectid::FIRST_CHUNK_TREE => {
                    match Chunk::parse(k.offset, d) {
                        Ok((c, _)) => chunks.push(c),
                        Err(e) => bad_chunks.push((k.offset, e)),
                    }
                }
                key_type::DEV_ITEM
                    if k.objectid == objectid::DEV_ITEMS && d.len() >= DevItem::SIZE =>
                {
                    devices.push(DevItem::parse(d));
                }
                _ => {}
            }
            true
        });
        if !o.complete || o.suspect {
            anomalies.push(BtrfsAnomaly::ChunkTreeIncomplete {
                issues: o.issues.len(),
            });
        }
        for (logical, reason) in bad_chunks {
            anomalies.push(BtrfsAnomaly::ChunkRejected { logical, reason });
        }
        for c in &chunks {
            if let Err(e) = r.map.insert(c.clone()) {
                anomalies.push(BtrfsAnomaly::ChunkRejected {
                    logical: c.logical,
                    reason: e,
                });
            }
        }
        for c in r.map.chunks() {
            match r.map.map(c.logical, 1) {
                Mapping::Unsupported(p) => anomalies.push(BtrfsAnomaly::ChunkProfile {
                    logical: c.logical,
                    profile: p,
                }),
                Mapping::MissingDevice => {
                    anomalies.push(BtrfsAnomaly::ChunkMissingDevice { logical: c.logical })
                }
                _ => {}
            }
        }
        let all_chunks: Vec<Chunk> = r.map.chunks().cloned().collect();
        // Raíz del árbol de raíces.
        let current = TreeRoot {
            tree: objectid::ROOT_TREE,
            bytenr: sb.root,
            level: sb.root_level,
            generation: sb.generation,
        };
        let backups: Vec<(usize, TreeRoot)> = sb
            .backup_roots
            .iter()
            .enumerate()
            .filter(|(_, b)| b.is_used())
            .map(|(i, b)| {
                (
                    i,
                    TreeRoot {
                        tree: objectid::ROOT_TREE,
                        bytenr: b.tree_root,
                        level: b.tree_root_level,
                        generation: b.tree_root_gen,
                    },
                )
            })
            .collect();
        let readable = |r: &Reader, t: &TreeRoot| -> Result<(), Vec<NodeIssue>> {
            r.read_node(
                t.bytenr,
                Expect {
                    level: Some(t.level),
                    generation: Some(t.generation),
                },
            )
            .map(|_| ())
        };
        let (root_tree, source) = match opts.root {
            RootChoice::Current => {
                readable(&r, &current)
                    .map_err(|issues| BtrfsError::RootTreeUnreadable { issues })?;
                (current, RootSource::Current)
            }
            RootChoice::Generation(g) if g == sb.generation => {
                readable(&r, &current)
                    .map_err(|issues| BtrfsError::RootTreeUnreadable { issues })?;
                (current, RootSource::Current)
            }
            RootChoice::Generation(g) => {
                let Some((slot, t)) = backups.iter().find(|(_, t)| t.generation == g) else {
                    return Err(BtrfsError::GenerationNotFound(g));
                };
                readable(&r, t).map_err(|issues| BtrfsError::RootTreeUnreadable { issues })?;
                anomalies.push(BtrfsAnomaly::OlderGeneration {
                    generation: g,
                    current: sb.generation,
                });
                (
                    *t,
                    RootSource::Backup {
                        slot: *slot,
                        generation: g,
                    },
                )
            }
            RootChoice::Auto => match readable(&r, &current) {
                Ok(()) => (current, RootSource::Current),
                Err(issues) => {
                    let mut cands: Vec<&(usize, TreeRoot)> = backups
                        .iter()
                        .filter(|(_, t)| t.generation < sb.generation)
                        .collect();
                    cands.sort_by_key(|(_, t)| std::cmp::Reverse(t.generation));
                    let found = cands.into_iter().find(|(_, t)| readable(&r, t).is_ok());
                    match found {
                        Some((slot, t)) => {
                            anomalies.push(BtrfsAnomaly::RootFallback {
                                generation: t.generation,
                                current: sb.generation,
                            });
                            (
                                *t,
                                RootSource::Backup {
                                    slot: *slot,
                                    generation: t.generation,
                                },
                            )
                        }
                        None => return Err(BtrfsError::RootTreeUnreadable { issues }),
                    }
                }
            },
        };
        r.mode = opts.mode;
        let mut vol = BtrfsVolume {
            r,
            info: VolumeInfo {
                generation: root_tree.generation,
                superblock: sb,
                super_used: used,
                probes,
                root_source: source,
                chunks: all_chunks,
                devices,
                anomalies,
                options: opts,
            },
            root_tree,
            csum_tree: None,
            fs_roots: Mutex::new(HashMap::new()),
        };
        match vol.root_item(objectid::CSUM_TREE) {
            Some((ri, Trust::Verified)) => {
                vol.csum_tree = Some(TreeRoot {
                    tree: objectid::CSUM_TREE,
                    bytenr: ri.bytenr,
                    level: ri.level,
                    generation: ri.generation,
                })
            }
            _ => vol.info.anomalies.push(BtrfsAnomaly::CsumTreeMissing),
        }
        let o = vol
            .r
            .walk(&vol.root_tree, Key::MIN, Key::MAX, &mut |_, _, _| true);
        if !o.complete || o.suspect {
            vol.info.anomalies.push(BtrfsAnomaly::RootTreeIncomplete {
                issues: o.issues.len(),
            });
        }
        Ok(vol)
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    pub fn superblock(&self) -> &Superblock {
        &self.info.superblock
    }

    /// Raíz del árbol de raíces en uso.
    pub fn root_tree(&self) -> TreeRoot {
        self.root_tree
    }

    /// `ROOT_ITEM` más reciente del árbol `id` (mayor desplazamiento de la clave).
    pub fn root_item(&self, id: u64) -> Option<(RootItem, Trust)> {
        if let Ok(c) = self.fs_roots.lock() {
            if let Some(v) = c.get(&id) {
                return v.clone();
            }
        }
        let mut found = None;
        self.r.walk(
            &self.root_tree,
            Key::new(id, key_type::ROOT_ITEM, 0),
            Key::new(id, key_type::ROOT_ITEM, u64::MAX),
            &mut |_, d, t| {
                if let Some(ri) = RootItem::parse(d) {
                    found = Some((ri, t));
                }
                true
            },
        );
        if let Ok(mut c) = self.fs_roots.lock() {
            c.insert(id, found.clone());
        }
        found
    }

    /// Raíz del árbol de ficheros del subvolumen `id`.
    pub fn fs_tree(&self, id: u64) -> Option<TreeRoot> {
        self.root_item(id).map(|(ri, _)| TreeRoot {
            tree: id,
            bytenr: ri.bytenr,
            level: ri.level,
            generation: ri.generation,
        })
    }

    /// Directorio raíz del subvolumen `id`.
    pub fn subvolume_root(&self, id: u64) -> Result<InodeId, BtrfsError> {
        let (ri, _) = self
            .root_item(id)
            .ok_or(BtrfsError::SubvolumeNotFound(id))?;
        Ok(InodeId {
            tree: id,
            ino: ri.root_dirid,
        })
    }

    /// Directorio raíz del subvolumen de nivel superior (5).
    pub fn top(&self) -> Result<InodeId, BtrfsError> {
        self.subvolume_root(objectid::FS_TREE)
    }

    /// Lee el inodo `id` (`None` si no existe o no se puede leer) y el recorrido.
    pub fn inode(&self, id: InodeId) -> (Option<Inode>, WalkOutcome) {
        let Some(t) = self.fs_tree(id.tree) else {
            return (None, WalkOutcome::default());
        };
        let (d, o) = self.r.get(&t, Key::new(id.ino, key_type::INODE_ITEM, 0));
        let inode =
            d.and_then(|(b, trust)| InodeItem::parse(&b).map(|item| Inode { id, item, trust }));
        (inode, o)
    }

    /// Lista el directorio `dir` (entradas de DIR_INDEX contrastadas con DIR_ITEM).
    pub fn list_dir(&self, dir: InodeId) -> Result<DirListing, BtrfsError> {
        let t = self
            .fs_tree(dir.tree)
            .ok_or(BtrfsError::SubvolumeNotFound(dir.tree))?;
        let mut raw: Vec<(DirItem, Option<u64>, Trust)> = Vec::new();
        let mut malformed = 0u32;
        let mut truncated = false;
        let mut outcome = self.r.walk(
            &t,
            Key::new(dir.ino, key_type::DIR_INDEX, 0),
            Key::new(dir.ino, key_type::DIR_INDEX, u64::MAX),
            &mut |k, d, trust| {
                let (items, bad) = parse_dir_items(d);
                malformed += u32::from(bad);
                for it in items {
                    raw.push((it, Some(k.offset), trust));
                }
                if raw.len() >= MAX_DIR_ENTRIES {
                    truncated = true;
                    return false;
                }
                true
            },
        );
        let mut by_item: Vec<(DirItem, Trust)> = Vec::new();
        let o2 = self.r.walk(
            &t,
            Key::new(dir.ino, key_type::DIR_ITEM, 0),
            Key::new(dir.ino, key_type::DIR_ITEM, u64::MAX),
            &mut |_, d, trust| {
                let (items, bad) = parse_dir_items(d);
                malformed += u32::from(bad);
                for it in items {
                    by_item.push((it, trust));
                }
                truncated |= by_item.len() >= MAX_DIR_ENTRIES;
                by_item.len() < MAX_DIR_ENTRIES
            },
        );
        let stopped = outcome.stopped;
        outcome.merge(o2);
        outcome.stopped = stopped;
        let item_names: HashSet<Vec<u8>> = by_item.iter().map(|(i, _)| i.name.clone()).collect();
        let index_names: HashSet<Vec<u8>> = raw.iter().map(|(i, _, _)| i.name.clone()).collect();
        let mut entries = Vec::new();
        let complete_items = outcome.complete && !truncated;
        for (it, index, trust) in raw {
            let mut issues = Vec::new();
            if complete_items && !item_names.contains(&it.name) {
                issues.push(EntryIssue::OnlyInDirIndex);
            }
            if trust == Trust::Suspect {
                issues.push(EntryIssue::Suspect);
            }
            entries.push(self.entry(dir, it, index, issues));
        }
        for (it, trust) in by_item {
            if index_names.contains(&it.name) {
                continue;
            }
            if entries.len() >= MAX_DIR_ENTRIES {
                truncated = true;
                break;
            }
            let mut issues = vec![EntryIssue::OnlyInDirItem];
            if trust == Trust::Suspect {
                issues.push(EntryIssue::Suspect);
            }
            entries.push(self.entry(dir, it, None, issues));
        }
        Ok(DirListing {
            dir,
            entries,
            outcome,
            malformed_items: malformed,
            truncated,
        })
    }

    /// Construye una entrada: inodo de destino o subvolumen enlazado.
    fn entry(
        &self,
        dir: InodeId,
        it: DirItem,
        index: Option<u64>,
        mut issues: Vec<EntryIssue>,
    ) -> DirEntry {
        if it.name.iter().any(|&c| c == b'/' || c == 0) {
            issues.push(EntryIssue::InvalidName);
        }
        let mut kind = FileType::from_dir_type(it.dir_type);
        let (target, inode) = if it.location.kind == key_type::ROOT_ITEM {
            let sub = it.location.objectid;
            kind = FileType::Directory;
            // El enlace solo vale si el árbol de raíces tiene la referencia (padre, nombre).
            let (r, o) = self
                .r
                .get(&self.root_tree, Key::new(dir.tree, key_type::ROOT_REF, sub));
            let linked = r
                .and_then(|(d, _)| RootRef::parse(&d))
                .is_some_and(|rr| rr.dirid == dir.ino && rr.name == it.name);
            if !linked {
                // Si el árbol de raíces no se pudo leer ahí, no se sabe si el enlace existe.
                issues.push(if o.complete {
                    EntryIssue::SubvolumeNotLinked
                } else {
                    EntryIssue::SubvolumeUnreadable
                });
                (
                    EntryTarget::Subvolume {
                        id: sub,
                        root: None,
                    },
                    None,
                )
            } else {
                match self.subvolume_root(sub) {
                    Ok(root) => {
                        let (ino, _) = self.inode(root);
                        if ino.is_none() {
                            issues.push(EntryIssue::SubvolumeUnreadable);
                        }
                        (
                            EntryTarget::Subvolume {
                                id: sub,
                                root: Some(root),
                            },
                            ino,
                        )
                    }
                    Err(_) => {
                        issues.push(EntryIssue::SubvolumeUnreadable);
                        (
                            EntryTarget::Subvolume {
                                id: sub,
                                root: None,
                            },
                            None,
                        )
                    }
                }
            }
        } else {
            let id = InodeId {
                tree: dir.tree,
                ino: it.location.objectid,
            };
            let (ino, _) = self.inode(id);
            match &ino {
                None => issues.push(EntryIssue::InodeMissing),
                Some(i) if kind != FileType::Unknown && i.item.file_type() != kind => {
                    issues.push(EntryIssue::TypeMismatch)
                }
                Some(_) => {}
            }
            (EntryTarget::Inode(id), ino)
        };
        if inode.as_ref().is_some_and(|i| i.trust == Trust::Suspect)
            && !issues.contains(&EntryIssue::Suspect)
        {
            issues.push(EntryIssue::Suspect);
        }
        DirEntry {
            name: it.name,
            kind,
            target,
            index,
            transid: it.transid,
            inode,
            issues,
        }
    }

    /// Resuelve una ruta absoluta (separadores `/` o `\`) desde `start`.
    pub fn resolve(&self, start: InodeId, path: &str) -> Result<Resolved, BtrfsError> {
        let comps: Vec<&str> = path
            .split(['/', '\\'])
            .filter(|c| !c.is_empty() && *c != ".")
            .collect();
        if comps.len() > MAX_DEPTH {
            return Err(BtrfsError::InvalidPath {
                path: path.into(),
                reason: "demasiado profunda".into(),
            });
        }
        if comps.contains(&"..") {
            return Err(BtrfsError::InvalidPath {
                path: path.into(),
                reason: "«..» no se admite".into(),
            });
        }
        let mut cur = Resolved {
            entry: None,
            id: Some(start),
        };
        for (i, c) in comps.iter().enumerate() {
            let dir = match (&cur.entry, cur.id) {
                (Some(e), _) if !e.is_dir() => {
                    return Err(BtrfsError::NotADirectory { path: path.into() })
                }
                (_, Some(id)) => id,
                // Subvolumen no enlazado: directorio vacío.
                (_, None) => {
                    return Err(BtrfsError::NotFound {
                        path: path.into(),
                        component: (*c).into(),
                    })
                }
            };
            let l = self.list_dir(dir)?;
            let Some(e) = l.entries.into_iter().find(|e| e.name == c.as_bytes()) else {
                return Err(BtrfsError::NotFound {
                    path: path.into(),
                    component: comps[i].into(),
                });
            };
            cur = Resolved {
                id: e.id(),
                entry: Some(e),
            };
        }
        Ok(cur)
    }

    /// Recorre el subárbol de `start` en preorden (cada directorio antes que su contenido),
    /// entrando en los subvolúmenes enlazados. `base` es la ruta del inicio. El visitante
    /// devuelve `false` para cancelar (resultado `None`). Usa los [`WalkLimits`] por defecto.
    pub fn walk(
        &self,
        start: InodeId,
        base: &str,
        visit: &mut dyn FnMut(&WalkItem) -> bool,
    ) -> Result<Option<WalkSummary>, BtrfsError> {
        self.walk_limited(start, base, WalkLimits::default(), visit)
    }

    /// Como [`BtrfsVolume::walk`], con límites propios. Al alcanzarlos el recorrido termina con
    /// `limited`.
    pub fn walk_limited(
        &self,
        start: InodeId,
        base: &str,
        limits: WalkLimits,
        visit: &mut dyn FnMut(&WalkItem) -> bool,
    ) -> Result<Option<WalkSummary>, BtrfsError> {
        let mut summary = WalkSummary::default();
        let mut seen: HashSet<InodeId> = HashSet::new();
        seen.insert(start);
        let base = base.trim_end_matches('/').to_string();
        // Pila: (directorio, ruta, índice de visita del directorio, profundidad).
        let mut stack: Vec<(InodeId, String, Option<usize>, usize)> = vec![(start, base, None, 0)];
        let mut counter = 0usize;
        let mut path_bytes = 0u64;
        while let Some((dir, path, parent_index, depth)) = stack.pop() {
            summary.directories += 1;
            let shown = if path.is_empty() { "/" } else { path.as_str() };
            let l = match self.list_dir(dir) {
                Ok(l) => l,
                Err(_) => {
                    summary.add_problem(DirProblem {
                        path: shown.into(),
                        issues: Vec::new(),
                        complete: false,
                        suspect: false,
                        malformed_items: 0,
                        truncated: false,
                    });
                    continue;
                }
            };
            if let Some(p) = l.problem(shown) {
                summary.add_problem(p);
            }
            let mut subdirs = Vec::new();
            for e in l.entries {
                let p = format!("{path}/{}", e.display_name());
                path_bytes = path_bytes.saturating_add(p.len() as u64);
                if summary.entries >= limits.entries || path_bytes > limits.total_path_bytes {
                    summary.limited = true;
                    return Ok(Some(summary));
                }
                let item = WalkItem {
                    path: p.clone(),
                    entry: e,
                    parent_index,
                    index: counter,
                };
                counter += 1;
                summary.entries += 1;
                if !visit(&item) {
                    return Ok(None);
                }
                if item.entry.is_dir() {
                    if let Some(id) = item.entry.id() {
                        if depth + 1 >= MAX_DEPTH || p.len() > MAX_PATH_BYTES {
                            summary.too_deep += 1;
                        } else if !seen.insert(id) {
                            summary.cycles += 1;
                        } else {
                            subdirs.push((id, p, Some(item.index), depth + 1));
                        }
                    }
                }
            }
            stack.extend(subdirs.into_iter().rev());
        }
        Ok(Some(summary))
    }

    /// Ruta de un inodo dentro de su árbol (por INODE_REF/INODE_EXTREF hasta el directorio raíz
    /// del subvolumen), o `None` si no se puede reconstruir.
    pub fn inode_path(&self, id: InodeId) -> Option<String> {
        let t = self.fs_tree(id.tree)?;
        let (ri, _) = self.root_item(id.tree)?;
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut bytes = 0usize;
        let mut cur = id.ino;
        let mut seen = HashSet::new();
        while cur != ri.root_dirid {
            if !seen.insert(cur) || parts.len() > MAX_DEPTH {
                return None;
            }
            let mut found: Option<(u64, Vec<u8>)> = None;
            self.r.walk(
                &t,
                Key::new(cur, key_type::INODE_REF, 0),
                Key::new(cur, key_type::INODE_EXTREF, u64::MAX),
                &mut |k, d, _| {
                    let refs = if k.kind == key_type::INODE_REF {
                        parse_inode_refs(k.offset, d).0
                    } else if k.kind == key_type::INODE_EXTREF {
                        parse_inode_extrefs(d).0
                    } else {
                        return true;
                    };
                    if let Some(r) = refs.into_iter().next() {
                        found = Some((r.parent, r.name));
                        return false;
                    }
                    true
                },
            );
            let (parent, name) = found?;
            bytes += name.len() + 1;
            if bytes > MAX_PATH_BYTES {
                return None;
            }
            parts.push(name);
            cur = parent;
        }
        let mut s = String::new();
        for p in parts.iter().rev() {
            s.push('/');
            s.push_str(&String::from_utf8_lossy(p));
        }
        Some(s)
    }

    /// Subvolúmenes e instantáneas del árbol de raíces.
    pub fn subvolumes(&self) -> SubvolumeList {
        let mut items: HashMap<u64, (RootItem, Trust)> = HashMap::new();
        let mut backrefs: HashMap<u64, (u64, RootRef)> = HashMap::new();
        let mut malformed = 0u32;
        let mut outcome = self.r.walk(
            &self.root_tree,
            Key::new(objectid::FS_TREE, 0, 0),
            Key::new(objectid::LAST_FREE, u8::MAX, u64::MAX),
            &mut |k, d, t| {
                let id = k.objectid;
                if id != objectid::FS_TREE && id < objectid::FIRST_FREE {
                    return true;
                }
                match k.kind {
                    key_type::ROOT_ITEM => {
                        if let Some(ri) = RootItem::parse(d) {
                            items.insert(id, (ri, t));
                        } else {
                            malformed = malformed.saturating_add(1);
                        }
                    }
                    key_type::ROOT_BACKREF => {
                        if let Some(rr) = RootRef::parse(d) {
                            backrefs.entry(id).or_insert((k.offset, rr));
                        } else {
                            malformed = malformed.saturating_add(1);
                        }
                    }
                    _ => {}
                }
                true
            },
        );
        let mut default = None;
        let o = self.r.walk(
            &self.root_tree,
            Key::new(objectid::ROOT_TREE_DIR, key_type::DIR_ITEM, 0),
            Key::new(objectid::ROOT_TREE_DIR, key_type::DIR_ITEM, u64::MAX),
            &mut |_, d, _| {
                for it in parse_dir_items(d).0 {
                    if it.name == b"default" {
                        default = Some(it.location.objectid);
                    }
                }
                true
            },
        );
        outcome.merge(o);
        let by_uuid: HashMap<[u8; 16], u64> = items
            .iter()
            .filter(|(_, (ri, _))| ri.uuid != [0u8; 16])
            .map(|(&id, (ri, _))| (ri.uuid, id))
            .collect();
        let mut ids: Vec<u64> = items.keys().copied().collect();
        ids.sort_unstable();
        let mut paths: HashMap<u64, Option<String>> = HashMap::new();
        let mut out = Vec::new();
        let mut path_bytes = 0usize;
        for &id in &ids {
            // Con demasiadas rutas largas, las siguientes quedan sin reconstruir (`None`).
            let path = (path_bytes <= MAX_SUBVOL_PATH_BYTES)
                .then(|| self.subvol_path(id, &backrefs, &mut paths, 0))
                .flatten();
            path_bytes += path.as_ref().map_or(0, String::len);
            let (ri, trust) = items[&id].clone();
            let br = backrefs.get(&id);
            out.push(Subvolume {
                id,
                trust,
                parent: br.map(|(p, _)| *p),
                dirid: br.map(|(_, r)| r.dirid),
                name: br.map(|(_, r)| r.name.clone()),
                path,
                snapshot_of: (ri.parent_uuid != [0u8; 16])
                    .then(|| by_uuid.get(&ri.parent_uuid).copied())
                    .flatten(),
                is_snapshot: ri.parent_uuid != [0u8; 16],
                deleted: ri.refs == 0,
                root: ri,
            });
        }
        SubvolumeList {
            subvolumes: out,
            default,
            outcome,
            malformed_items: malformed,
        }
    }

    fn subvol_path(
        &self,
        id: u64,
        backrefs: &HashMap<u64, (u64, RootRef)>,
        memo: &mut HashMap<u64, Option<String>>,
        depth: usize,
    ) -> Option<String> {
        if id == objectid::FS_TREE {
            return Some("/".into());
        }
        if let Some(p) = memo.get(&id) {
            return p.clone();
        }
        if depth > 256 {
            return None;
        }
        memo.insert(id, None);
        let r = (|| {
            let (parent, rr) = backrefs.get(&id)?;
            let pp = self.subvol_path(*parent, backrefs, memo, depth + 1)?;
            let dir = self.inode_path(InodeId {
                tree: *parent,
                ino: rr.dirid,
            })?;
            let base = pp.trim_end_matches('/');
            let path = format!("{base}{dir}/{}", String::from_utf8_lossy(&rr.name));
            (path.len() <= MAX_PATH_BYTES).then_some(path)
        })();
        memo.insert(id, r.clone());
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anomaly_codes_and_states() {
        let a = BtrfsAnomaly::RootFallback {
            generation: 5,
            current: 7,
        };
        assert_eq!(a.code(), "root_fallback");
        assert_eq!(a.severity(), Severity::Suspicious);
        assert!(a.to_string().contains("generación 5"));
        assert_eq!(SuperState::OutsideSource.code(), "outside_source");
        assert_eq!(SuperState::Valid { generation: 3 }.generation(), Some(3));
    }
}
