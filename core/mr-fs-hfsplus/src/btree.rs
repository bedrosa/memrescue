//! Árboles B de HFS+ (TN1150, «B-Trees»): nodo de cabecera, nodos índice y hoja comprobados uno a
//! uno, descenso por la clave, recorrido de la cadena de hojas y mapa de nodos en uso.
//!
//! **Comprobaciones de cada nodo** ([`NodeError`]): todos sus bytes fiables y dentro del fork del
//! árbol; tipo conocido; tabla de desplazamientos dentro del nodo, primer registro en el byte 14,
//! desplazamientos estrictamente crecientes y fin de los registros antes de la tabla; altura 1 en
//! las hojas y mayor que 1 en los índices; claves dentro de su registro.
//!
//! **Recorridos acotados**: el descenso tiene como mucho [`MAX_TREE_DEPTH`] niveles, exige alturas
//! decrecientes y no repite nodos; la cadena de hojas se sigue con un conjunto de visitados (un
//! bucle se detecta y se informa) y como mucho `totalNodes` pasos. Si el descenso falla, se recorre
//! la cadena desde la primera hoja (más lento, mismo resultado); si la cadena se rompe (nodo
//! ilegible o dañado, bucle), se miran las demás hojas en uso según el mapa de nodos. Ningún nodo
//! dañado detiene el programa: se informa como [`TreeIssue`].
//!
//! El lector solo compara las partes **numéricas** de las claves (padre, identificador, tipo de
//! fork, bloque inicial). Los nombres no intervienen en el recorrido (ver `unicode.rs`).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use mr_io::BlockDevice;

use crate::fork::{read_layout, ForkLayout, RangeState, DEFAULT_FILL};
use crate::header::Mode;
use crate::read::{be16, be32};
use crate::HfsError;

/// Profundidad máxima que se acepta.
pub const MAX_TREE_DEPTH: u16 = 16;
/// Tamaños de nodo admitidos.
pub const MIN_NODE_SIZE: u32 = 512;
pub const MAX_NODE_SIZE: u32 = 32_768;
/// Nodos índice en caché por árbol.
const INDEX_CACHE: usize = 1024;

/// Atributos del árbol (`BTHeaderRec.attributes`).
pub const BIG_KEYS: u32 = 0x2;
pub const VARIABLE_INDEX_KEYS: u32 = 0x4;
/// `keyCompareType` del catálogo HFSX.
pub const CASE_FOLDING: u8 = 0xCF;
pub const BINARY_COMPARE: u8 = 0xBC;

/// Árbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreeKind {
    Extents,
    Catalog,
    Attributes,
}

impl TreeKind {
    pub fn code(self) -> &'static str {
        match self {
            TreeKind::Extents => "extents",
            TreeKind::Catalog => "catalog",
            TreeKind::Attributes => "attributes",
        }
    }

    /// `maxKeyLength` de TN1150.
    pub fn max_key_length(self) -> u16 {
        match self {
            TreeKind::Extents => 10,
            TreeKind::Catalog => 516,
            TreeKind::Attributes => 266,
        }
    }
}

/// Tipo de nodo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Leaf,
    Index,
    Header,
    Map,
}

impl NodeKind {
    fn from_i8(k: i8) -> Option<NodeKind> {
        match k {
            -1 => Some(NodeKind::Leaf),
            0 => Some(NodeKind::Index),
            1 => Some(NodeKind::Header),
            2 => Some(NodeKind::Map),
            _ => None,
        }
    }
}

/// Descriptor de nodo (14 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeDescriptor {
    pub f_link: u32,
    pub b_link: u32,
    pub kind: NodeKind,
    pub height: u8,
    pub num_records: u16,
}

/// Nodo comprobado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub number: u32,
    pub desc: NodeDescriptor,
    pub data: Vec<u8>,
    /// `num_records + 1` desplazamientos (el último, inicio del espacio libre).
    pub offsets: Vec<u16>,
}

impl Node {
    pub fn record(&self, i: usize) -> &[u8] {
        &self.data[self.offsets[i] as usize..self.offsets[i + 1] as usize]
    }

    pub fn records(&self) -> usize {
        self.offsets.len() - 1
    }

    /// Bytes entre el fin del último registro y la tabla de desplazamientos.
    pub fn slack(&self) -> (usize, usize) {
        let end = self.data.len() - 2 * self.offsets.len();
        (*self.offsets.last().unwrap_or(&14) as usize, end)
    }
}

/// Por qué un nodo no se puede usar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeError {
    /// Algún sector del nodo es ilegible, está fuera del origen o del fork.
    Unreadable {
        node: u32,
        lbas: Vec<u64>,
    },
    Unmapped {
        node: u32,
    },
    /// Número de nodo fuera del árbol.
    OutOfTree {
        node: u32,
    },
    Kind {
        node: u32,
        kind: i8,
    },
    /// La tabla de desplazamientos no cabe o no es coherente.
    Offsets {
        node: u32,
    },
    Height {
        node: u32,
        height: u8,
    },
}

impl NodeError {
    pub fn code(&self) -> &'static str {
        match self {
            NodeError::Unreadable { .. } => "node_unreadable",
            NodeError::Unmapped { .. } => "node_unmapped",
            NodeError::OutOfTree { .. } => "node_out_of_tree",
            NodeError::Kind { .. } => "node_kind",
            NodeError::Offsets { .. } => "node_offsets",
            NodeError::Height { .. } => "node_height",
        }
    }

    pub fn node(&self) -> u32 {
        match self {
            NodeError::Unreadable { node, .. }
            | NodeError::Unmapped { node }
            | NodeError::OutOfTree { node }
            | NodeError::Kind { node, .. }
            | NodeError::Offsets { node }
            | NodeError::Height { node, .. } => *node,
        }
    }
}

impl fmt::Display for NodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeError::Unreadable { node, lbas } => {
                write!(f, "nodo {node} ilegible (LBA {lbas:?})")
            }
            NodeError::Unmapped { node } => write!(f, "nodo {node} sin tramo en el fork"),
            NodeError::OutOfTree { node } => write!(f, "nodo {node} fuera del árbol"),
            NodeError::Kind { node, kind } => write!(f, "nodo {node} de tipo {kind}"),
            NodeError::Offsets { node } => {
                write!(f, "nodo {node} con la tabla de registros dañada")
            }
            NodeError::Height { node, height } => {
                write!(f, "nodo {node} con altura {height} no coherente")
            }
        }
    }
}

/// Comprueba un nodo leído.
pub fn parse_node(number: u32, data: Vec<u8>) -> Result<Node, NodeError> {
    let size = data.len();
    if size < 14 + 2 {
        return Err(NodeError::Offsets { node: number });
    }
    let kind_raw = data[8] as i8;
    let kind = NodeKind::from_i8(kind_raw).ok_or(NodeError::Kind {
        node: number,
        kind: kind_raw,
    })?;
    let desc = NodeDescriptor {
        f_link: be32(&data, 0),
        b_link: be32(&data, 4),
        kind,
        height: data[9],
        num_records: be16(&data, 10),
    };
    let n = usize::from(desc.num_records);
    let table = 2 * (n + 1);
    if 14 + table > size {
        return Err(NodeError::Offsets { node: number });
    }
    let mut offsets = Vec::with_capacity(n + 1);
    for i in 0..=n {
        offsets.push(be16(&data, size - 2 * (i + 1)));
    }
    let limit = size - table;
    let ok = offsets[0] == 14
        && offsets.windows(2).all(|w| w[0] < w[1])
        && usize::from(offsets[n]) <= limit;
    if !ok {
        return Err(NodeError::Offsets { node: number });
    }
    let height_ok = match kind {
        NodeKind::Leaf => desc.height == 1,
        NodeKind::Index => desc.height > 1,
        NodeKind::Header | NodeKind::Map => desc.height == 0,
    };
    if !height_ok {
        return Err(NodeError::Height {
            node: number,
            height: desc.height,
        });
    }
    Ok(Node {
        number,
        desc,
        data,
        offsets,
    })
}

/// Registro de cabecera (`BTHeaderRec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BTreeHeader {
    pub depth: u16,
    pub root: u32,
    pub leaf_records: u32,
    pub first_leaf: u32,
    pub last_leaf: u32,
    pub node_size: u16,
    pub max_key_length: u16,
    pub total_nodes: u32,
    pub free_nodes: u32,
    pub clump_size: u32,
    pub btree_type: u8,
    pub key_compare_type: u8,
    pub attributes: u32,
}

impl BTreeHeader {
    fn parse(r: &[u8]) -> BTreeHeader {
        BTreeHeader {
            depth: be16(r, 0),
            root: be32(r, 2),
            leaf_records: be32(r, 6),
            first_leaf: be32(r, 10),
            last_leaf: be32(r, 14),
            node_size: be16(r, 18),
            max_key_length: be16(r, 20),
            total_nodes: be32(r, 22),
            free_nodes: be32(r, 26),
            clump_size: be32(r, 32),
            btree_type: r[36],
            key_compare_type: r[37],
            attributes: be32(r, 38),
        }
    }
}

/// Por qué un árbol entero no se puede usar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeError {
    HeaderNode(NodeError),
    NotHeader {
        kind: NodeKind,
    },
    NodeSize(u16),
    Depth(u16),
    Root {
        root: u32,
        total: u32,
    },
    Empty,
    /// Nota que el modo estricto no acepta.
    Strict(TreeNote),
}

impl TreeError {
    pub fn code(&self) -> &'static str {
        match self {
            TreeError::HeaderNode(e) => e.code(),
            TreeError::NotHeader { .. } => "tree_not_header",
            TreeError::NodeSize(_) => "tree_node_size",
            TreeError::Depth(_) => "tree_depth",
            TreeError::Root { .. } => "tree_root",
            TreeError::Empty => "tree_empty",
            TreeError::Strict(n) => n.code(),
        }
    }
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TreeError::HeaderNode(e) => write!(f, "nodo de cabecera: {e}"),
            TreeError::NotHeader { kind } => {
                write!(f, "el nodo 0 no es de cabecera ({kind:?})")
            }
            TreeError::NodeSize(s) => write!(f, "tamaño de nodo no válido ({s})"),
            TreeError::Depth(d) => write!(f, "profundidad {d} (máximo {MAX_TREE_DEPTH})"),
            TreeError::Root { root, total } => {
                write!(f, "raíz {root} fuera de los {total} nodos")
            }
            TreeError::Empty => write!(f, "el árbol no tiene nodos"),
            TreeError::Strict(n) => write!(f, "{n} (rechazado en modo estricto)"),
        }
    }
}

/// Incumplimiento de la especificación en la cabecera de un árbol (en tolerante, anomalía).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeNote {
    /// El fork no tiene sitio para `totalNodes` nodos: se recorta.
    NodesBeyondFork {
        total: u32,
        fit: u32,
    },
    SmallCatalogNodes(u16),
    MissingBigKeys,
    MissingVariableKeys,
    MaxKeyLength(u16),
    FreeNodes {
        free: u32,
        total: u32,
    },
    LeafPointers,
}

impl TreeNote {
    pub fn code(&self) -> &'static str {
        match self {
            TreeNote::NodesBeyondFork { .. } => "tree_nodes_beyond_fork",
            TreeNote::SmallCatalogNodes(_) => "tree_small_catalog_nodes",
            TreeNote::MissingBigKeys => "tree_big_keys",
            TreeNote::MissingVariableKeys => "tree_variable_keys",
            TreeNote::MaxKeyLength(_) => "tree_max_key_length",
            TreeNote::FreeNodes { .. } => "tree_free_nodes",
            TreeNote::LeafPointers => "tree_leaf_pointers",
        }
    }
}

impl fmt::Display for TreeNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TreeNote::NodesBeyondFork { total, fit } => {
                write!(f, "{total} nodos y el fork solo tiene sitio para {fit}")
            }
            TreeNote::SmallCatalogNodes(s) => {
                write!(f, "nodos del catálogo de {s} B (TN1150 pide 4096 o más)")
            }
            TreeNote::MissingBigKeys => write!(f, "sin el atributo kBTBigKeysMask"),
            TreeNote::MissingVariableKeys => {
                write!(f, "sin el atributo kBTVariableIndexKeysMask")
            }
            TreeNote::MaxKeyLength(m) => write!(f, "longitud máxima de clave {m}"),
            TreeNote::FreeNodes { free, total } => {
                write!(f, "{free} nodos libres de {total}")
            }
            TreeNote::LeafPointers => {
                write!(f, "primera o última hoja fuera del árbol")
            }
        }
    }
}

/// Problema encontrado al recorrer un árbol (el recorrido sigue o se corta, nunca falla entero).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeIssue {
    /// Un nodo del descenso no se pudo usar: se recorrió la cadena desde la primera hoja.
    DescentFailed(NodeError),
    /// Un índice apunta a un nodo ya visitado o con altura incoherente.
    DescentLoop { node: u32 },
    /// La cadena de hojas vuelve a un nodo ya visitado.
    ChainLoop { node: u32 },
    /// La cadena de hojas llega a un nodo que no se puede usar: lo que sigue no se ve.
    ChainBroken(NodeError),
    /// La cadena de hojas llega a un nodo que no es una hoja.
    ChainNotLeaf { node: u32 },
    /// Registro con la clave dañada (se salta).
    BadRecord { node: u32, record: u16 },
}

impl TreeIssue {
    pub fn code(&self) -> &'static str {
        match self {
            TreeIssue::DescentFailed(_) => "tree_descent_failed",
            TreeIssue::DescentLoop { .. } => "tree_descent_loop",
            TreeIssue::ChainLoop { .. } => "tree_chain_loop",
            TreeIssue::ChainBroken(_) => "tree_chain_broken",
            TreeIssue::ChainNotLeaf { .. } => "tree_chain_not_leaf",
            TreeIssue::BadRecord { .. } => "tree_bad_record",
        }
    }
}

impl fmt::Display for TreeIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TreeIssue::DescentFailed(e) => {
                write!(
                    f,
                    "descenso interrumpido ({e}): se recorrió la cadena de hojas"
                )
            }
            TreeIssue::DescentLoop { node } => {
                write!(f, "el índice vuelve al nodo {node} o su altura no baja")
            }
            TreeIssue::ChainLoop { node } => {
                write!(f, "la cadena de hojas vuelve al nodo {node}")
            }
            TreeIssue::ChainBroken(e) => {
                write!(f, "la cadena de hojas se corta: {e}")
            }
            TreeIssue::ChainNotLeaf { node } => {
                write!(
                    f,
                    "la cadena de hojas llega al nodo {node}, que no es una hoja"
                )
            }
            TreeIssue::BadRecord { node, record } => {
                write!(f, "registro {record} del nodo {node} con la clave dañada")
            }
        }
    }
}

/// Visitante de registros hoja: nodo, clave (con su longitud) y valor; `false` para parar.
pub type RecordVisitor<'a> = dyn FnMut(&Node, &[u8], &[u8]) -> bool + 'a;

/// Árbol abierto.
pub struct BTree {
    pub kind: TreeKind,
    pub header: BTreeHeader,
    pub notes: Vec<TreeNote>,
    /// Nodos que se usan (`totalNodes` recortado al fork en tolerante).
    pub nodes: u32,
    layout: ForkLayout,
    dev: Arc<dyn BlockDevice>,
    base: u64,
    retries: u32,
    cache: Mutex<HashMap<u32, Arc<Node>>>,
}

impl fmt::Debug for BTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BTree")
            .field("kind", &self.kind)
            .field("header", &self.header)
            .field("notes", &self.notes)
            .finish()
    }
}

/// Resultado de leer un nodo cualquiera (para la búsqueda de borrados).
pub enum RawNode {
    Ok(Node),
    /// Bytes fiables pero el nodo no es coherente (se puede tallar).
    Damaged(Vec<u8>, NodeError),
    Unusable(NodeError),
}

impl BTree {
    /// Abre el árbol cuyo fork es `layout`.
    pub fn open(
        dev: Arc<dyn BlockDevice>,
        base: u64,
        retries: u32,
        kind: TreeKind,
        layout: ForkLayout,
        mode: Mode,
    ) -> Result<BTree, HfsError> {
        if layout.size < 512 {
            return Err(HfsError::Tree {
                tree: kind,
                error: TreeError::Empty,
            });
        }
        let err = |error| HfsError::Tree { tree: kind, error };
        let first = read_layout(&*dev, base, &layout, 0, 512, DEFAULT_FILL, retries)?;
        if !first.all_trustworthy() {
            return Err(err(TreeError::HeaderNode(node_error(0, &first.ranges))));
        }
        let node_size = be16(&first.data, 14 + 18);
        if !u32::from(node_size).is_power_of_two()
            || !(MIN_NODE_SIZE..=MAX_NODE_SIZE).contains(&u32::from(node_size))
        {
            return Err(err(TreeError::NodeSize(node_size)));
        }
        let mut tree = BTree {
            kind,
            header: BTreeHeader::parse(&first.data[14..]),
            notes: Vec::new(),
            nodes: 0,
            layout,
            dev,
            base,
            retries,
            cache: Mutex::new(HashMap::new()),
        };
        tree.nodes = 1;
        let node0 = tree
            .read_node(0)
            .map_err(|e| err(TreeError::HeaderNode(e)))?;
        if node0.desc.kind != NodeKind::Header || node0.records() < 1 || node0.record(0).len() < 106
        {
            return Err(err(TreeError::NotHeader {
                kind: node0.desc.kind,
            }));
        }
        let h = BTreeHeader::parse(node0.record(0));
        tree.header = h;
        if h.total_nodes == 0 {
            return Err(err(TreeError::Empty));
        }
        if h.depth > MAX_TREE_DEPTH {
            return Err(err(TreeError::Depth(h.depth)));
        }
        let fit = (tree.layout.size / u64::from(node_size)).min(u64::from(u32::MAX)) as u32;
        let mut notes = Vec::new();
        let mut nodes = h.total_nodes;
        if h.total_nodes > fit {
            notes.push(TreeNote::NodesBeyondFork {
                total: h.total_nodes,
                fit,
            });
            nodes = fit;
        }
        if h.depth > 0 && h.root >= nodes {
            return Err(err(TreeError::Root {
                root: h.root,
                total: nodes,
            }));
        }
        if kind == TreeKind::Catalog && node_size < 4096 {
            notes.push(TreeNote::SmallCatalogNodes(node_size));
        }
        if h.attributes & BIG_KEYS == 0 {
            notes.push(TreeNote::MissingBigKeys);
        }
        if kind != TreeKind::Extents && h.attributes & VARIABLE_INDEX_KEYS == 0 {
            notes.push(TreeNote::MissingVariableKeys);
        }
        if h.max_key_length != kind.max_key_length() {
            notes.push(TreeNote::MaxKeyLength(h.max_key_length));
        }
        if h.free_nodes > h.total_nodes {
            notes.push(TreeNote::FreeNodes {
                free: h.free_nodes,
                total: h.total_nodes,
            });
        }
        if h.depth > 0 && (h.first_leaf >= nodes || h.last_leaf >= nodes) {
            notes.push(TreeNote::LeafPointers);
        }
        if mode == Mode::Strict {
            if let Some(n) = notes.first() {
                return Err(err(TreeError::Strict(*n)));
            }
        }
        tree.notes = notes;
        tree.nodes = nodes;
        Ok(tree)
    }

    pub fn node_size(&self) -> u32 {
        u32::from(self.header.node_size)
    }

    /// Lee y comprueba el nodo `n`.
    pub fn read_node(&self, n: u32) -> Result<Node, NodeError> {
        match self.read_raw(n) {
            RawNode::Ok(node) => Ok(node),
            RawNode::Damaged(_, e) | RawNode::Unusable(e) => Err(e),
        }
    }

    /// Lee el nodo `n` sin exigir que sea coherente.
    pub fn read_raw(&self, n: u32) -> RawNode {
        if n >= self.nodes.max(1) {
            return RawNode::Unusable(NodeError::OutOfTree { node: n });
        }
        // `open` ya comprobó el tamaño de nodo antes de la primera lectura.
        let ns = u64::from(self.header.node_size.max(512));
        let chunk = match read_layout(
            &*self.dev,
            self.base,
            &self.layout,
            u64::from(n) * ns,
            ns as usize,
            DEFAULT_FILL,
            self.retries,
        ) {
            Ok(c) => c,
            Err(_) => return RawNode::Unusable(NodeError::Unmapped { node: n }),
        };
        if chunk.data.len() as u64 != ns || !chunk.all_trustworthy() {
            return RawNode::Unusable(node_error(n, &chunk.ranges));
        }
        let data = chunk.data;
        match parse_node(n, data.clone()) {
            Ok(node) => RawNode::Ok(node),
            Err(e) => RawNode::Damaged(data, e),
        }
    }

    fn index_node(&self, n: u32) -> Result<Arc<Node>, NodeError> {
        if let Some(x) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).get(&n) {
            return Ok(Arc::clone(x));
        }
        let node = Arc::new(self.read_node(n)?);
        if node.desc.kind == NodeKind::Index {
            let mut c = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if c.len() >= INDEX_CACHE {
                c.clear();
            }
            c.insert(n, Arc::clone(&node));
        }
        Ok(node)
    }

    /// Separa un registro en clave (con su campo de longitud) y valor.
    pub fn split<'a>(&self, node: &'a Node, i: usize) -> Option<(&'a [u8], &'a [u8])> {
        let r = node.record(i);
        if r.len() < 2 {
            return None;
        }
        let key_len = if node.desc.kind == NodeKind::Index
            && self.header.attributes & VARIABLE_INDEX_KEYS == 0
        {
            usize::from(self.header.max_key_length) + 2
        } else {
            usize::from(be16(r, 0)) + 2
        };
        // Las claves de HFS+ ocupan un número par de bytes (relleno si hace falta).
        let key_len_padded = key_len + (key_len & 1);
        if key_len_padded > r.len() || key_len < 2 {
            return None;
        }
        Some((&r[..key_len], &r[key_len_padded..]))
    }

    /// Recorre en orden los registros hoja cuya clave da `Equal` con `cmp` (que compara la clave
    /// con lo buscado: `Less` si la clave es menor). `f` devuelve `false` para parar.
    pub fn scan(
        &self,
        cmp: &dyn Fn(&[u8]) -> Option<Ordering>,
        f: &mut RecordVisitor<'_>,
    ) -> Vec<TreeIssue> {
        let mut issues = Vec::new();
        if self.header.depth == 0 || self.nodes <= 1 {
            return issues;
        }
        let start = match self.descend(cmp) {
            Ok(leaf) => leaf,
            Err(issue) => {
                issues.push(issue);
                self.header.first_leaf
            }
        };
        self.chain(start, cmp, f, &mut issues);
        issues
    }

    /// Desciende hasta la hoja donde estaría el primer registro igual o mayor.
    fn descend(&self, cmp: &dyn Fn(&[u8]) -> Option<Ordering>) -> Result<u32, TreeIssue> {
        let mut n = self.header.root;
        let mut seen = HashSet::new();
        let mut last_height = u16::MAX;
        for _ in 0..=MAX_TREE_DEPTH {
            if !seen.insert(n) {
                return Err(TreeIssue::DescentLoop { node: n });
            }
            let node = self.index_node(n).map_err(TreeIssue::DescentFailed)?;
            if u16::from(node.desc.height) >= last_height {
                return Err(TreeIssue::DescentLoop { node: n });
            }
            last_height = u16::from(node.desc.height);
            match node.desc.kind {
                NodeKind::Leaf => return Ok(n),
                NodeKind::Index => {}
                _ => {
                    return Err(TreeIssue::DescentFailed(NodeError::Kind {
                        node: n,
                        kind: node.data[8] as i8,
                    }))
                }
            }
            let mut child = None;
            for i in 0..node.records() {
                let Some((key, value)) = self.split(&node, i) else {
                    return Err(TreeIssue::DescentFailed(NodeError::Offsets { node: n }));
                };
                if value.len() < 4 {
                    return Err(TreeIssue::DescentFailed(NodeError::Offsets { node: n }));
                }
                match cmp(key) {
                    Some(Ordering::Less) => child = Some(be32(value, 0)),
                    Some(_) => {
                        if child.is_none() {
                            child = Some(be32(value, 0));
                        }
                        break;
                    }
                    None => return Err(TreeIssue::DescentFailed(NodeError::Offsets { node: n })),
                }
            }
            n = child.ok_or(TreeIssue::DescentFailed(NodeError::Offsets { node: n }))?;
        }
        Err(TreeIssue::DescentLoop { node: n })
    }

    fn chain(
        &self,
        start: u32,
        cmp: &dyn Fn(&[u8]) -> Option<Ordering>,
        f: &mut RecordVisitor<'_>,
        issues: &mut Vec<TreeIssue>,
    ) {
        let mut n = start;
        let mut seen = HashSet::new();
        loop {
            if !seen.insert(n) {
                issues.push(TreeIssue::ChainLoop { node: n });
                self.rescue(&seen, cmp, f);
                return;
            }
            let node = match self.read_node(n) {
                Ok(x) => x,
                Err(e) => {
                    issues.push(TreeIssue::ChainBroken(e));
                    self.rescue(&seen, cmp, f);
                    return;
                }
            };
            if node.desc.kind != NodeKind::Leaf {
                issues.push(TreeIssue::ChainNotLeaf { node: n });
                self.rescue(&seen, cmp, f);
                return;
            }
            for i in 0..node.records() {
                let Some((key, value)) = self.split(&node, i) else {
                    issues.push(TreeIssue::BadRecord {
                        node: n,
                        record: i as u16,
                    });
                    continue;
                };
                match cmp(key) {
                    Some(Ordering::Less) => {}
                    Some(Ordering::Equal) => {
                        if !f(&node, key, value) {
                            return;
                        }
                    }
                    Some(Ordering::Greater) => return,
                    None => issues.push(TreeIssue::BadRecord {
                        node: n,
                        record: i as u16,
                    }),
                }
            }
            if node.desc.f_link == 0 || seen.len() as u64 > u64::from(self.nodes) {
                return;
            }
            n = node.desc.f_link;
        }
    }

    /// Tras romperse la cadena de hojas: recorre todas las hojas **en uso** según el mapa de
    /// nodos que no se hayan visitado y entrega sus registros iguales (sin orden garantizado).
    /// Los nodos libres no se miran (sus registros son viejos) y un nodo con el bit ilegible
    /// tampoco.
    fn rescue(
        &self,
        seen: &HashSet<u32>,
        cmp: &dyn Fn(&[u8]) -> Option<Ordering>,
        f: &mut RecordVisitor<'_>,
    ) {
        let (map, _) = self.node_map();
        for n in 1..self.nodes {
            if seen.contains(&n) || map.get(n as usize).copied().flatten() != Some(true) {
                continue;
            }
            let Ok(node) = self.read_node(n) else {
                continue;
            };
            if node.desc.kind != NodeKind::Leaf {
                continue;
            }
            for i in 0..node.records() {
                if let Some((key, value)) = self.split(&node, i) {
                    if cmp(key) == Some(Ordering::Equal) && !f(&node, key, value) {
                        return;
                    }
                }
            }
        }
    }

    /// Mapa de nodos en uso (bit a 1 = en uso) del registro de mapa del nodo de cabecera y de
    /// los nodos de mapa encadenados. Los bits que no se pudieron leer se dan como `None`.
    pub fn node_map(&self) -> (Vec<Option<bool>>, Vec<TreeIssue>) {
        let total = self.nodes as usize;
        let mut map = vec![None; total];
        let mut issues = Vec::new();
        let mut pos = 0usize;
        let mut seen = HashSet::new();
        let mut n = 0u32;
        loop {
            if !seen.insert(n) {
                issues.push(TreeIssue::ChainLoop { node: n });
                break;
            }
            let node = match self.read_node(n) {
                Ok(x) => x,
                Err(e) => {
                    issues.push(TreeIssue::ChainBroken(e));
                    break;
                }
            };
            let rec = match (n, node.desc.kind) {
                (0, NodeKind::Header) if node.records() >= 3 => node.record(2),
                (_, NodeKind::Map) if node.records() >= 1 => node.record(0),
                _ => {
                    issues.push(TreeIssue::ChainNotLeaf { node: n });
                    break;
                }
            };
            for &byte in rec {
                for bit in 0..8 {
                    if pos < total {
                        map[pos] = Some(byte & (0x80 >> bit) != 0);
                    }
                    pos += 1;
                }
            }
            if pos >= total || node.desc.f_link == 0 {
                break;
            }
            n = node.desc.f_link;
        }
        (map, issues)
    }
}

/// Error de un nodo a partir de los tramos no fiables de su lectura.
fn node_error(node: u32, ranges: &[crate::fork::FileRange]) -> NodeError {
    let lbas: Vec<u64> = ranges
        .iter()
        .filter_map(|r| match (r.state, r.lbas) {
            (RangeState::Unreadable, Some((l, c))) => Some((l..l + c).collect::<Vec<_>>()),
            _ => None,
        })
        .flatten()
        .take(64)
        .collect();
    if lbas.is_empty() {
        NodeError::Unmapped { node }
    } else {
        NodeError::Unreadable { node, lbas }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(kind: i8, height: u8, records: &[&[u8]], size: usize) -> Vec<u8> {
        let mut d = vec![0u8; size];
        d[8] = kind as u8;
        d[9] = height;
        d[10..12].copy_from_slice(&(records.len() as u16).to_be_bytes());
        let mut off = 14usize;
        for (i, r) in records.iter().enumerate() {
            d[off..off + r.len()].copy_from_slice(r);
            d[size - 2 * (i + 1)..size - 2 * i].copy_from_slice(&(off as u16).to_be_bytes());
            off += r.len();
        }
        let i = records.len();
        d[size - 2 * (i + 1)..size - 2 * i].copy_from_slice(&(off as u16).to_be_bytes());
        d
    }

    #[test]
    fn node_checks() {
        let n = parse_node(3, node(-1, 1, &[b"abcd", b"ef"], 512)).unwrap();
        assert_eq!(n.records(), 2);
        assert_eq!(n.record(1), b"ef");
        assert_eq!(n.slack(), (20, 512 - 6));
        assert_eq!(
            parse_node(3, node(5, 1, &[], 512)).unwrap_err().code(),
            "node_kind"
        );
        assert_eq!(
            parse_node(3, node(-1, 2, &[], 512)).unwrap_err().code(),
            "node_height"
        );
        assert_eq!(
            parse_node(3, node(0, 1, &[], 512)).unwrap_err().code(),
            "node_height"
        );
        let mut bad = node(-1, 1, &[b"abcd", b"ef"], 512);
        bad[510..512].copy_from_slice(&16u16.to_be_bytes());
        assert_eq!(parse_node(3, bad).unwrap_err().code(), "node_offsets");
        let mut many = node(-1, 1, &[], 512);
        many[10..12].copy_from_slice(&300u16.to_be_bytes());
        assert_eq!(parse_node(3, many).unwrap_err().code(), "node_offsets");
        assert!(parse_node(3, vec![0; 10]).is_err());
    }

    #[test]
    fn node_parser_survives_random_bytes() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for round in 0..20_000 {
            let size = [512usize, 1024, 4096][round % 3];
            let mut d = node(-1, 1, &[b"0123456789", b"abcdef"], size);
            for _ in 0..(round % 7) + 1 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let p = (x as usize) % size;
                d[p] = (x >> 32) as u8;
            }
            if let Ok(n) = parse_node(1, d) {
                for i in 0..n.records() {
                    let _ = n.record(i);
                }
                let (a, b) = n.slack();
                assert!(a <= b && b <= size);
            }
        }
    }
}
