//! Lectura de nodos con comprobación completa, copias (DUP/RAID1), caché acotada y recorrido de
//! rangos de claves; lectura de sectores de datos con su checksum.
//!
//! Un nodo solo se acepta como `Verified` si todos sus sectores son fiables, su dirección lógica
//! y su fsid coinciden, su checksum es correcto, su estructura es válida y su nivel y generación
//! son los que espera el puntero que lleva a él. Si una copia falla se prueba la siguiente (la
//! copia fallida se informa como daño compensado). En modo tolerante, un nodo legible con la
//! dirección y el fsid correctos pero con checksum o generación que no cuadran se acepta como
//! `Suspect`; en modo estricto ese subárbol no se usa y el recorrido lo informa como incompleto.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};

use mr_io::BlockDevice;

use crate::chunk::{ChunkMap, Mapping, Profile};
use crate::csum::{self, CsumType};
use crate::node::{parse_node, Key, Malformed, Node, Trust, MAX_LEVEL};
use crate::read::read_span;

/// Validación de las estructuras.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Solo se usa lo que pasa todas las comprobaciones (por defecto).
    #[default]
    Strict,
    /// Se aceptan, marcados como sospechosos, superbloques y nodos con checksum o generación que
    /// no cuadran (nunca sectores ilegibles, direcciones o fsid ajenos ni estructuras rotas).
    Tolerant,
}

impl Mode {
    pub fn code(self) -> &'static str {
        match self {
            Mode::Strict => "strict",
            Mode::Tolerant => "tolerant",
        }
    }
}

/// Problema de un nodo concreto.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeProblem {
    Unmapped,
    CrossesChunk,
    UnsupportedProfile(Profile),
    MissingDevice,
    Unreadable { lbas: Vec<u64> },
    OutsideSource,
    Io(String),
    ChecksumMismatch,
    ChecksumUnsupported,
    BytenrMismatch { found: u64 },
    FsidMismatch,
    LevelMismatch { expected: u8, found: u8 },
    GenerationMismatch { expected: u64, found: u64 },
    Malformed(Malformed),
    ParentKeyMismatch,
    Loop,
}

impl NodeProblem {
    pub fn code(&self) -> &'static str {
        match self {
            NodeProblem::Unmapped => "node_unmapped",
            NodeProblem::CrossesChunk => "node_crosses_chunk",
            NodeProblem::UnsupportedProfile(_) => "node_unsupported_profile",
            NodeProblem::MissingDevice => "node_missing_device",
            NodeProblem::Unreadable { .. } => "node_unreadable",
            NodeProblem::OutsideSource => "node_outside_source",
            NodeProblem::Io(_) => "node_io",
            NodeProblem::ChecksumMismatch => "node_checksum_mismatch",
            NodeProblem::ChecksumUnsupported => "node_checksum_unsupported",
            NodeProblem::BytenrMismatch { .. } => "node_bytenr_mismatch",
            NodeProblem::FsidMismatch => "node_fsid_mismatch",
            NodeProblem::LevelMismatch { .. } => "node_level_mismatch",
            NodeProblem::GenerationMismatch { .. } => "node_generation_mismatch",
            NodeProblem::Malformed(m) => m.code(),
            NodeProblem::ParentKeyMismatch => "node_parent_key_mismatch",
            NodeProblem::Loop => "node_loop",
        }
    }
}

/// Problema de un nodo con su dirección lógica y, si se llegó a leer, la física de la copia.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeIssue {
    pub logical: u64,
    pub physical: Option<u64>,
    pub problem: NodeProblem,
}

impl NodeIssue {
    pub fn code(&self) -> &'static str {
        self.problem.code()
    }
}

impl fmt::Display for NodeIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "nodo {}", self.logical)?;
        if let Some(p) = self.physical {
            write!(f, " (copia en {p})")?;
        }
        f.write_str(": ")?;
        match &self.problem {
            NodeProblem::Unmapped => write!(f, "dirección sin chunk"),
            NodeProblem::CrossesChunk => write!(f, "cruza el final de su chunk"),
            NodeProblem::UnsupportedProfile(p) => {
                write!(f, "perfil {} no soportado en un dispositivo", p.code())
            }
            NodeProblem::MissingDevice => write!(f, "sus copias están en otro dispositivo"),
            NodeProblem::Unreadable { lbas } => write!(f, "sectores ilegibles (LBA {lbas:?})"),
            NodeProblem::OutsideSource => write!(f, "fuera del origen"),
            NodeProblem::Io(e) => write!(f, "error de E/S: {e}"),
            NodeProblem::ChecksumMismatch => write!(f, "el checksum no coincide"),
            NodeProblem::ChecksumUnsupported => write!(f, "checksum no comprobable"),
            NodeProblem::BytenrMismatch { found } => write!(f, "dice ser el nodo {found}"),
            NodeProblem::FsidMismatch => write!(f, "fsid de otro volumen"),
            NodeProblem::LevelMismatch { expected, found } => {
                write!(f, "nivel {found}, se esperaba {expected}")
            }
            NodeProblem::GenerationMismatch { expected, found } => {
                write!(f, "generación {found}, se esperaba {expected}")
            }
            NodeProblem::Malformed(m) => write!(f, "{m}"),
            NodeProblem::ParentKeyMismatch => {
                write!(f, "su primera clave no es la del puntero que lleva a él")
            }
            NodeProblem::Loop => write!(f, "ya visitado en este recorrido (ciclo)"),
        }
    }
}

/// Raíz de un árbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeRoot {
    pub tree: u64,
    pub bytenr: u64,
    pub level: u8,
    pub generation: u64,
}

/// Lo que se espera de un nodo.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Expect {
    pub level: Option<u8>,
    pub generation: Option<u64>,
}

/// Resultado de un recorrido.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkOutcome {
    /// Daños encontrados (los de copias compensadas incluidos).
    pub issues: Vec<NodeIssue>,
    /// `false` si algún subárbol del rango no se pudo leer (puede faltar algo).
    pub complete: bool,
    /// `true` si algún nodo usado es sospechoso (modo tolerante).
    pub suspect: bool,
    /// El visitante pidió parar.
    pub stopped: bool,
}

impl WalkOutcome {
    fn new() -> Self {
        WalkOutcome {
            complete: true,
            ..Default::default()
        }
    }

    pub fn merge(&mut self, o: WalkOutcome) {
        self.issues.extend(o.issues);
        self.complete &= o.complete;
        self.suspect |= o.suspect;
        self.stopped |= o.stopped;
    }
}

/// Máximo de problemas que guarda un recorrido (los recuentos de daño se ven en `complete`).
pub const MAX_ISSUES: usize = 1000;

struct NodeCache {
    map: HashMap<u64, Arc<Node>>,
    order: VecDeque<u64>,
    max: usize,
}

/// Lector de nodos y datos de un volumen.
pub(crate) struct Reader {
    pub dev: Arc<dyn BlockDevice>,
    pub map: ChunkMap,
    pub nodesize: u32,
    pub sectorsize: u32,
    pub fsid: [u8; 16],
    pub csum: CsumType,
    pub mode: Mode,
    pub retries: u32,
    cache: Mutex<NodeCache>,
}

/// Estado de un sector de datos leído.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SectorStatus {
    /// Coincide con su checksum.
    Verified,
    /// Leído; no había checksum que comprobar.
    NoCsum,
    /// Leído, pero no coincide con su checksum en ninguna copia.
    Mismatch,
    /// Ilegible en todas las copias (LBA del primer sector ilegible).
    Unreadable(u64),
    /// Sin chunk, perfil no soportado o copias en otro dispositivo.
    Unmapped,
    OutsideSource,
}

/// Máximo de nodos en caché (como mucho 32 MiB).
const CACHE_BYTES: usize = 32 << 20;

impl Reader {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dev: Arc<dyn BlockDevice>,
        map: ChunkMap,
        nodesize: u32,
        sectorsize: u32,
        fsid: [u8; 16],
        csum: CsumType,
        mode: Mode,
        retries: u32,
    ) -> Self {
        let max = (CACHE_BYTES / nodesize as usize).max(16);
        Reader {
            dev,
            map,
            nodesize,
            sectorsize,
            fsid,
            csum,
            mode,
            retries,
            cache: Mutex::new(NodeCache {
                map: HashMap::new(),
                order: VecDeque::new(),
                max,
            }),
        }
    }

    fn cached(&self, logical: u64) -> Option<Arc<Node>> {
        self.cache.lock().ok()?.map.get(&logical).cloned()
    }

    fn remember(&self, logical: u64, n: &Arc<Node>) {
        if let Ok(mut c) = self.cache.lock() {
            if c.map.insert(logical, Arc::clone(n)).is_none() {
                c.order.push_back(logical);
            }
            while c.order.len() > c.max {
                if let Some(old) = c.order.pop_front() {
                    c.map.remove(&old);
                }
            }
        }
    }

    fn expect_ok(n: &Node, e: Expect) -> bool {
        e.level.is_none_or(|l| l == n.header.level)
            && e.generation.is_none_or(|g| g == n.header.generation)
    }

    /// Lee y comprueba el nodo de la dirección lógica `logical`. `Ok` lleva el nodo y los daños
    /// compensados por otra copia; `Err`, todos los problemas.
    pub fn read_node(
        &self,
        logical: u64,
        expect: Expect,
    ) -> Result<(Arc<Node>, Vec<NodeIssue>), Vec<NodeIssue>> {
        if let Some(n) = self.cached(logical) {
            if Self::expect_ok(&n, expect) {
                return Ok((n, Vec::new()));
            }
        }
        let issue = |physical: Option<u64>, problem: NodeProblem| NodeIssue {
            logical,
            physical,
            problem,
        };
        let ns = self.nodesize as usize;
        let mirrors = match self.map.map(logical, ns as u64) {
            Mapping::Mirrors(v) => v,
            Mapping::Unmapped => return Err(vec![issue(None, NodeProblem::Unmapped)]),
            Mapping::CrossesChunk => return Err(vec![issue(None, NodeProblem::CrossesChunk)]),
            Mapping::Unsupported(p) => {
                return Err(vec![issue(None, NodeProblem::UnsupportedProfile(p))])
            }
            Mapping::MissingDevice => return Err(vec![issue(None, NodeProblem::MissingDevice)]),
        };
        let mut issues = Vec::new();
        let mut suspect: Option<Node> = None;
        for phys in mirrors {
            let span = match read_span(self.dev.as_ref(), phys, ns, self.retries) {
                Ok(s) => s,
                Err(e) => {
                    issues.push(issue(Some(phys), NodeProblem::Io(e.to_string())));
                    continue;
                }
            };
            if span.inside < ns {
                issues.push(issue(Some(phys), NodeProblem::OutsideSource));
                continue;
            }
            if !span.untrusted.is_empty() {
                let lbas = span.untrusted.iter().map(|&(l, _, _)| l).collect();
                issues.push(issue(Some(phys), NodeProblem::Unreadable { lbas }));
                continue;
            }
            let data = span.data;
            let node = match parse_node(data, Trust::Verified) {
                Ok(n) => n,
                Err(m) => {
                    issues.push(issue(Some(phys), NodeProblem::Malformed(m)));
                    continue;
                }
            };
            if node.header.bytenr != logical {
                issues.push(issue(
                    Some(phys),
                    NodeProblem::BytenrMismatch {
                        found: node.header.bytenr,
                    },
                ));
                continue;
            }
            if node.header.fsid != self.fsid {
                issues.push(issue(Some(phys), NodeProblem::FsidMismatch));
                continue;
            }
            if let Some(l) = expect.level {
                if l != node.header.level {
                    issues.push(issue(
                        Some(phys),
                        NodeProblem::LevelMismatch {
                            expected: l,
                            found: node.header.level,
                        },
                    ));
                    continue;
                }
            }
            let mut bad = Vec::new();
            match csum::verify(self.csum, &node.data[32..], &node.header.csum) {
                Some(true) => {}
                Some(false) => bad.push(NodeProblem::ChecksumMismatch),
                None => bad.push(NodeProblem::ChecksumUnsupported),
            }
            if let Some(g) = expect.generation {
                if g != node.header.generation {
                    bad.push(NodeProblem::GenerationMismatch {
                        expected: g,
                        found: node.header.generation,
                    });
                }
            }
            if bad.is_empty() {
                let n = Arc::new(node);
                self.remember(logical, &n);
                return Ok((n, issues));
            }
            for p in bad {
                issues.push(issue(Some(phys), p));
            }
            if suspect.is_none() {
                suspect = Some(node);
            }
        }
        match (self.mode, suspect) {
            (Mode::Tolerant, Some(mut n)) => {
                n.trust = Trust::Suspect;
                let n = Arc::new(n);
                self.remember(logical, &n);
                Ok((n, issues))
            }
            _ => Err(issues),
        }
    }

    /// Visita en orden los elementos con clave en `[from, to]` del árbol `root`. El visitante
    /// recibe clave, datos y fiabilidad del nodo; devuelve `false` para parar.
    pub fn walk(
        &self,
        root: &TreeRoot,
        from: Key,
        to: Key,
        visit: &mut dyn FnMut(Key, &[u8], Trust) -> bool,
    ) -> WalkOutcome {
        let mut out = WalkOutcome::new();
        let mut visited = HashSet::new();
        self.walk_node(
            root.bytenr,
            Expect {
                level: Some(root.level),
                generation: Some(root.generation),
            },
            None,
            from,
            to,
            &mut visited,
            visit,
            &mut out,
        );
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_node(
        &self,
        logical: u64,
        expect: Expect,
        parent_key: Option<Key>,
        from: Key,
        to: Key,
        visited: &mut HashSet<u64>,
        visit: &mut dyn FnMut(Key, &[u8], Trust) -> bool,
        out: &mut WalkOutcome,
    ) -> bool {
        let push = |out: &mut WalkOutcome, i: NodeIssue| {
            if out.issues.len() < MAX_ISSUES {
                out.issues.push(i);
            }
        };
        if !visited.insert(logical) {
            out.complete = false;
            push(
                out,
                NodeIssue {
                    logical,
                    physical: None,
                    problem: NodeProblem::Loop,
                },
            );
            return true;
        }
        let node = match self.read_node(logical, expect) {
            Ok((n, compensated)) => {
                for i in compensated {
                    push(out, i);
                }
                n
            }
            Err(issues) => {
                out.complete = false;
                for i in issues {
                    push(out, i);
                }
                return true;
            }
        };
        let mut trust = node.trust;
        if let Some(pk) = parent_key {
            if node.first_key() != Some(pk) {
                push(
                    out,
                    NodeIssue {
                        logical,
                        physical: None,
                        problem: NodeProblem::ParentKeyMismatch,
                    },
                );
                if self.mode == Mode::Strict {
                    out.complete = false;
                    return true;
                }
                trust = Trust::Suspect;
            }
        }
        if trust == Trust::Suspect {
            out.suspect = true;
        }
        if node.is_leaf() {
            for (i, it) in node.items.iter().enumerate() {
                if it.key < from {
                    continue;
                }
                if it.key > to {
                    break;
                }
                if !visit(it.key, node.item_data(i), trust) {
                    out.stopped = true;
                    return false;
                }
            }
            return true;
        }
        let level = node.header.level;
        if level == 0 || level >= MAX_LEVEL {
            return true;
        }
        let n = node.ptrs.len();
        for i in 0..n {
            let p = node.ptrs[i];
            if p.key > to {
                break;
            }
            if i + 1 < n && node.ptrs[i + 1].key <= from {
                continue;
            }
            let cont = self.walk_node(
                p.blockptr,
                Expect {
                    level: Some(level - 1),
                    generation: Some(p.generation),
                },
                Some(p.key),
                from,
                to,
                visited,
                visit,
                out,
            );
            if !cont {
                return false;
            }
        }
        true
    }

    /// Datos del elemento con clave exacta `key` (y su fiabilidad) y el resultado del recorrido.
    pub fn get(&self, root: &TreeRoot, key: Key) -> (Option<(Vec<u8>, Trust)>, WalkOutcome) {
        let mut found = None;
        let o = self.walk(root, key, key, &mut |_, d, t| {
            found = Some((d.to_vec(), t));
            false
        });
        (found, o)
    }

    /// Lee los sectores de datos `[logical, logical + sectors × sectorsize)` (alineado) con el
    /// checksum de cada sector (`None`: sin checksum). Prueba las demás copias de los sectores
    /// que fallan.
    pub fn read_data(
        &self,
        logical: u64,
        csums: &[Option<[u8; 32]>],
    ) -> (Vec<u8>, Vec<SectorStatus>) {
        let ss = self.sectorsize as usize;
        let total = csums.len();
        let mut data = vec![0u8; total * ss];
        let mut st = vec![SectorStatus::Unmapped; total];
        let mut i = 0usize;
        while i < total {
            let pos = logical + (i * ss) as u64;
            let rem = self.map.remaining(pos) / ss as u64;
            if rem == 0 {
                i += 1;
                continue;
            }
            let n = (rem as usize).min(total - i);
            let len = (n * ss) as u64;
            let mirrors = match self.map.map(pos, len) {
                Mapping::Mirrors(v) => v,
                _ => {
                    i += n;
                    continue;
                }
            };
            let check = |b: &[u8], c: &Option<[u8; 32]>| -> SectorStatus {
                match c {
                    None => SectorStatus::NoCsum,
                    Some(c) => match csum::verify(self.csum, b, c) {
                        Some(true) => SectorStatus::Verified,
                        Some(false) => SectorStatus::Mismatch,
                        None => SectorStatus::NoCsum,
                    },
                }
            };
            // Primera copia de todo el tramo; las demás, sector a sector si hace falta.
            for (m, &phys) in mirrors.iter().enumerate() {
                let pending: Vec<usize> = (0..n)
                    .filter(|&k| {
                        !matches!(st[i + k], SectorStatus::Verified | SectorStatus::NoCsum)
                    })
                    .collect();
                if pending.is_empty() {
                    break;
                }
                let ranges: Vec<(usize, usize)> = if m == 0 {
                    vec![(0, n)]
                } else {
                    pending.iter().map(|&k| (k, k + 1)).collect()
                };
                for (a, b) in ranges {
                    // Una banda cerca del final del espacio de direcciones: sin copia legible.
                    let Some(off) = phys.checked_add((a * ss) as u64) else {
                        continue;
                    };
                    let Ok(span) = read_span(self.dev.as_ref(), off, (b - a) * ss, self.retries)
                    else {
                        continue;
                    };
                    for k in a..b {
                        let s = (k - a) * ss;
                        let cur = st[i + k];
                        if matches!(cur, SectorStatus::Verified | SectorStatus::NoCsum) {
                            continue;
                        }
                        let new = if s + ss > span.inside {
                            SectorStatus::OutsideSource
                        } else if !span.trusted(s, s + ss) {
                            SectorStatus::Unreadable(
                                span.untrusted_in(s, s + ss).first().copied().unwrap_or(0),
                            )
                        } else {
                            check(&span.data[s..s + ss], &csums[i + k])
                        };
                        // Mejor estado: válido > no coincide > ilegible > fuera > sin mapa.
                        let rank = |x: SectorStatus| match x {
                            SectorStatus::Verified | SectorStatus::NoCsum => 4,
                            SectorStatus::Mismatch => 3,
                            SectorStatus::Unreadable(_) => 2,
                            SectorStatus::OutsideSource => 1,
                            SectorStatus::Unmapped => 0,
                        };
                        if m == 0 || rank(new) > rank(cur) {
                            st[i + k] = new;
                            if matches!(
                                new,
                                SectorStatus::Verified
                                    | SectorStatus::NoCsum
                                    | SectorStatus::Mismatch
                            ) {
                                let d = (i + k) * ss;
                                data[d..d + ss].copy_from_slice(&span.data[s..s + ss]);
                            }
                        }
                    }
                }
            }
            i += n;
        }
        (data, st)
    }
}
