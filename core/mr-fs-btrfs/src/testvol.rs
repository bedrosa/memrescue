//! Generador de volúmenes Btrfs sintéticos para las pruebas (característica `test-support`).
//!
//! Escrito aparte del lector y solo a partir del formato público: superbloque (con raíces de
//! respaldo), chunks del sistema, de metadatos y de datos (single o DUP), árbol de chunks, de
//! raíces, de ficheros (uno por subvolumen), de checksums y árboles vacíos de extents y de
//! dispositivos, con hojas y nodos internos reales (tamaño de nodo configurable para obtener
//! árboles de varios niveles). Cada `commit` escribe los árboles en direcciones nuevas (copia al
//! escribir), así que las generaciones anteriores quedan en el disco y en las raíces de respaldo.
//!
//! No reproduce el árbol de extents ni los contadores de espacio: el lector no los usa.

use std::collections::BTreeMap;

use crate::csum::{self, CsumType};
use crate::node::{key_type as kt, objectid as oid, Key};

/// Contenido determinista de prueba.
pub fn content(seed: u64, len: usize) -> Vec<u8> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 24) as u8
        })
        .collect()
}

/// Opciones del volumen.
#[derive(Debug, Clone)]
pub struct Options {
    pub nodesize: u32,
    pub sectorsize: u32,
    pub csum: CsumType,
    pub metadata_dup: bool,
    pub data_dup: bool,
    pub no_holes: bool,
    /// Añade la copia del superbloque de 64 MiB (imagen de 65 MiB).
    pub mirror_super: bool,
    pub label: String,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            nodesize: 4096,
            sectorsize: 4096,
            csum: CsumType::Crc32c,
            metadata_dup: false,
            data_dup: false,
            no_holes: true,
            mirror_super: false,
            label: "PRUEBA".into(),
        }
    }
}

/// Trozo del contenido de un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// Datos en extents normales de 128 KiB como mucho.
    Data(Vec<u8>),
    /// Datos comprimidos con zlib (un extent cada 128 KiB).
    Zlib(Vec<u8>),
    /// Hueco (extent explícito salvo con NO_HOLES).
    Hole(u64),
    /// Espacio reservado (se lee como ceros).
    Prealloc(u64),
}

/// Cómo se guarda un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// Extent en línea sin comprimir.
    Inline(Vec<u8>),
    /// Extent en línea comprimido con zlib.
    InlineZlib(Vec<u8>),
    Segments(Vec<Segment>),
}

/// Inodo creado: árbol e inodo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Made {
    pub tree: u64,
    pub ino: u64,
}

/// Nodo escrito.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRec {
    pub tree: u64,
    pub logical: u64,
    pub level: u8,
    pub generation: u64,
    pub first_key: Key,
}

/// Imagen generada.
#[derive(Debug, Clone)]
pub struct Image {
    pub bytes: Vec<u8>,
    pub nodes: Vec<NodeRec>,
    /// Extents de datos escritos: (inodo, dirección lógica, bytes en disco).
    pub data: Vec<(Made, u64, u64)>,
    meta_stripes: Vec<u64>,
    data_stripes: Vec<u64>,
    nodesize: usize,
    csum: CsumType,
}

const SYS_LOGICAL: u64 = 1 << 20;
const SYS_PHYS: u64 = 1 << 20;
const META_LOGICAL: u64 = 32 << 20;
const META_LEN: u64 = 2 << 20;
const DATA_LOGICAL: u64 = 64 << 20;
const DATA_LEN: u64 = 4 << 20;
pub const FSID: [u8; 16] = *b"memrescue-btrfs!";
const MAX_EXTENT: usize = 128 << 10;

impl Image {
    /// Direcciones físicas de cada copia de una dirección lógica.
    pub fn physical(&self, logical: u64) -> Vec<u64> {
        if (SYS_LOGICAL..SYS_LOGICAL + (1 << 20)).contains(&logical) {
            vec![logical - SYS_LOGICAL + SYS_PHYS]
        } else if (META_LOGICAL..META_LOGICAL + META_LEN).contains(&logical) {
            self.meta_stripes
                .iter()
                .map(|s| s + logical - META_LOGICAL)
                .collect()
        } else if (DATA_LOGICAL..DATA_LOGICAL + DATA_LEN).contains(&logical) {
            self.data_stripes
                .iter()
                .map(|s| s + logical - DATA_LOGICAL)
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Modifica los datos de un elemento de la última generación de `tree` (pruebas de daños).
    /// `f` recibe los 17 bytes de la clave y los datos. Con `resign` se recalcula el checksum del
    /// nodo; sin él la hoja queda con el checksum erróneo.
    pub fn patch_item(
        &mut self,
        tree: u64,
        key: Key,
        resign: bool,
        f: impl Fn(&mut [u8], &mut [u8]),
    ) {
        let ns = self.nodesize;
        let leaves: Vec<u64> = self
            .nodes_of(tree)
            .iter()
            .filter(|n| n.level == 0)
            .flat_map(|n| self.physical(n.logical))
            .collect();
        let mut found = false;
        for p in leaves {
            let node = &mut self.bytes[p as usize..p as usize + ns];
            let le32 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
            let count = le32(&node[96..]);
            for s in 0..count {
                let at = 101 + s * 25;
                if Key::parse(&node[at..]) != key {
                    continue;
                }
                let off = 101 + le32(&node[at + 17..]);
                let len = le32(&node[at + 21..]);
                let (head, data) = node.split_at_mut(off);
                f(&mut head[at..at + 17], &mut data[..len]);
                found = true;
            }
            if resign {
                let c = csum::compute(self.csum, &node[32..]).expect("checksum soportado");
                node[..32].copy_from_slice(&c);
            }
        }
        assert!(found, "elemento {key:?} no encontrado");
    }

    /// Nodos de la última generación de un árbol.
    pub fn nodes_of(&self, tree: u64) -> Vec<&NodeRec> {
        let g = self
            .nodes
            .iter()
            .filter(|n| n.tree == tree)
            .map(|n| n.generation)
            .max()
            .unwrap_or(0);
        self.nodes
            .iter()
            .filter(|n| n.tree == tree && n.generation == g)
            .collect()
    }
}

#[derive(Debug, Clone)]
struct Tree {
    items: BTreeMap<Key, Vec<u8>>,
    next_ino: u64,
    next_index: BTreeMap<u64, u64>,
    uuid: [u8; 16],
    parent_uuid: [u8; 16],
    readonly: bool,
}

impl Tree {
    fn new(id: u64, gen: u64) -> Tree {
        let mut t = Tree {
            items: BTreeMap::new(),
            next_ino: 257,
            next_index: BTreeMap::new(),
            uuid: uuid_of(id),
            parent_uuid: [0; 16],
            readonly: false,
        };
        t.items.insert(
            Key::new(256, kt::INODE_ITEM, 0),
            inode(0o40755, 0, 1, gen, 0),
        );
        let mut r = 0u64.to_le_bytes().to_vec();
        r.extend_from_slice(&2u16.to_le_bytes());
        r.extend_from_slice(b"..");
        t.items.insert(Key::new(256, kt::INODE_REF, 256), r);
        t
    }
}

fn uuid_of(id: u64) -> [u8; 16] {
    let mut u = [0x5A; 16];
    u[..8].copy_from_slice(&id.to_le_bytes());
    u
}

fn inode(mode: u32, size: u64, nlink: u32, gen: u64, flags: u64) -> Vec<u8> {
    let mut b = vec![0u8; 160];
    b[0..8].copy_from_slice(&gen.to_le_bytes());
    b[8..16].copy_from_slice(&gen.to_le_bytes());
    b[16..24].copy_from_slice(&size.to_le_bytes());
    b[24..32].copy_from_slice(&size.to_le_bytes());
    b[40..44].copy_from_slice(&nlink.to_le_bytes());
    b[52..56].copy_from_slice(&mode.to_le_bytes());
    b[64..72].copy_from_slice(&flags.to_le_bytes());
    for t in [112, 124, 136, 148] {
        b[t..t + 8].copy_from_slice(&1_700_000_000u64.to_le_bytes());
    }
    b
}

/// CRC-32C sin complemento final con semilla `!1`: el hash de los nombres de DIR_ITEM.
fn name_hash(name: &[u8]) -> u64 {
    let mut c: u32 = !1;
    for &b in name {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
        }
    }
    u64::from(c)
}

fn dir_item(location: Key, gen: u64, t: u8, name: &[u8]) -> Vec<u8> {
    let mut b = location.to_bytes().to_vec();
    b.extend_from_slice(&gen.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&(name.len() as u16).to_le_bytes());
    b.push(t);
    b.extend_from_slice(name);
    b
}

fn file_extent(
    gen: u64,
    ram: u64,
    comp: u8,
    kind: u8,
    reg: Option<[u64; 4]>,
    inline: &[u8],
) -> Vec<u8> {
    let mut b = gen.to_le_bytes().to_vec();
    b.extend_from_slice(&ram.to_le_bytes());
    b.extend_from_slice(&[comp, 0, 0, 0, kind]);
    match reg {
        Some(r) => r.iter().for_each(|v| b.extend_from_slice(&v.to_le_bytes())),
        None => b.extend_from_slice(inline),
    }
    b
}

type Backup = ([u64; 12], [u8; 6]);

/// Generador.
pub struct Builder {
    pub opts: Options,
    trees: BTreeMap<u64, Tree>,
    next_subvol: u64,
    gen: u64,
    data_next: u64,
    meta_next: u64,
    sys_next: u64,
    csums: BTreeMap<u64, [u8; 32]>,
    root_refs: Vec<(u64, u64, u64, u64, Vec<u8>)>,
    default_subvol: Option<u64>,
    img: Image,
    backups: Vec<Backup>,
}

impl Builder {
    pub fn new(opts: Options) -> Builder {
        let size = if opts.mirror_super {
            (64 << 20) + (1 << 20)
        } else {
            16 << 20
        };
        let meta_stripes = if opts.metadata_dup {
            vec![2 << 20, 4 << 20]
        } else {
            vec![2 << 20]
        };
        let data_stripes = if opts.data_dup {
            vec![6 << 20, 10 << 20]
        } else {
            vec![6 << 20]
        };
        let mut trees = BTreeMap::new();
        trees.insert(oid::FS_TREE, Tree::new(oid::FS_TREE, 1));
        let (nodesize, csum) = (opts.nodesize as usize, opts.csum);
        Builder {
            opts,
            trees,
            next_subvol: 256,
            gen: 1,
            data_next: DATA_LOGICAL,
            meta_next: META_LOGICAL,
            sys_next: SYS_LOGICAL,
            csums: BTreeMap::new(),
            root_refs: Vec::new(),
            default_subvol: None,
            img: Image {
                bytes: vec![0u8; size],
                nodes: Vec::new(),
                data: Vec::new(),
                meta_stripes,
                data_stripes,
                nodesize,
                csum,
            },
            backups: Vec::new(),
        }
    }

    /// Directorio raíz del subvolumen de nivel superior.
    pub fn root(&self) -> Made {
        Made {
            tree: oid::FS_TREE,
            ino: 256,
        }
    }

    /// Generación que escribirá el próximo `commit`.
    pub fn generation(&self) -> u64 {
        self.gen
    }

    fn tree(&mut self, id: u64) -> &mut Tree {
        self.trees.get_mut(&id).expect("árbol de prueba")
    }

    fn link(&mut self, parent: Made, name: &[u8], location: Key, t: u8) -> u64 {
        let gen = self.gen;
        let tr = self.tree(parent.tree);
        let idx = tr.next_index.entry(parent.ino).or_insert(2);
        let index = *idx;
        *idx += 1;
        let di = dir_item(location, gen, t, name);
        tr.items
            .entry(Key::new(parent.ino, kt::DIR_ITEM, name_hash(name)))
            .or_default()
            .extend_from_slice(&di);
        tr.items
            .insert(Key::new(parent.ino, kt::DIR_INDEX, index), di);
        if location.kind == kt::INODE_ITEM {
            let mut r = index.to_le_bytes().to_vec();
            r.extend_from_slice(&(name.len() as u16).to_le_bytes());
            r.extend_from_slice(name);
            tr.items
                .entry(Key::new(location.objectid, kt::INODE_REF, parent.ino))
                .or_default()
                .extend_from_slice(&r);
        }
        index
    }

    fn new_inode(&mut self, tree: u64, mode: u32, size: u64, flags: u64) -> Made {
        let gen = self.gen;
        let tr = self.tree(tree);
        let ino = tr.next_ino;
        tr.next_ino += 1;
        tr.items.insert(
            Key::new(ino, kt::INODE_ITEM, 0),
            inode(mode, size, 1, gen, flags),
        );
        Made { tree, ino }
    }

    pub fn mkdir(&mut self, parent: Made, name: &str) -> Made {
        let m = self.new_inode(parent.tree, 0o40755, 0, 0);
        self.link(
            parent,
            name.as_bytes(),
            Key::new(m.ino, kt::INODE_ITEM, 0),
            2,
        );
        m
    }

    pub fn symlink(&mut self, parent: Made, name: &str, target: &str) -> Made {
        let m = self.new_inode(parent.tree, 0o120777, target.len() as u64, 0);
        let gen = self.gen;
        self.tree(parent.tree).items.insert(
            Key::new(m.ino, kt::EXTENT_DATA, 0),
            file_extent(gen, target.len() as u64, 0, 0, None, target.as_bytes()),
        );
        self.link(
            parent,
            name.as_bytes(),
            Key::new(m.ino, kt::INODE_ITEM, 0),
            7,
        );
        m
    }

    /// Enlace duro adicional de un fichero existente.
    pub fn hardlink(&mut self, parent: Made, name: &str, target: Made) {
        self.link(
            parent,
            name.as_bytes(),
            Key::new(target.ino, kt::INODE_ITEM, 0),
            1,
        );
        let k = Key::new(target.ino, kt::INODE_ITEM, 0);
        if let Some(b) = self.tree(target.tree).items.get_mut(&k) {
            let n = u32::from_le_bytes([b[40], b[41], b[42], b[43]]) + 1;
            b[40..44].copy_from_slice(&n.to_le_bytes());
        }
    }

    fn write_data(&mut self, owner: Made, disk: &[u8], nodatasum: bool) -> u64 {
        let ss = self.opts.sectorsize as usize;
        let padded = disk.len().div_ceil(ss) * ss;
        let logical = self.data_next;
        self.data_next += padded as u64;
        assert!(
            self.data_next <= DATA_LOGICAL + DATA_LEN,
            "chunk de datos lleno"
        );
        let mut buf = disk.to_vec();
        buf.resize(padded, 0);
        for p in self.img.physical(logical) {
            self.img.bytes[p as usize..p as usize + padded].copy_from_slice(&buf);
        }
        if !nodatasum {
            for (i, s) in buf.chunks(ss).enumerate() {
                let c = csum::compute(self.opts.csum, s).expect("checksum soportado");
                self.csums.insert(logical + (i * ss) as u64, c);
            }
        }
        self.img.data.push((owner, logical, padded as u64));
        logical
    }

    fn sectors(&self, n: usize) -> u64 {
        let ss = self.opts.sectorsize as usize;
        (n.div_ceil(ss) * ss) as u64
    }

    /// Crea un fichero. `nodatasum`: sin checksums de datos (como `chattr +C`).
    pub fn file(&mut self, parent: Made, name: &str, body: Body, nodatasum: bool) -> Made {
        let flags = if nodatasum { 3 } else { 0 };
        let m = self.new_inode(parent.tree, 0o100644, 0, flags);
        let gen = self.gen;
        let mut items = Vec::new();
        let size = match body {
            Body::Inline(d) => {
                items.push((0, file_extent(gen, d.len() as u64, 0, 0, None, &d)));
                d.len() as u64
            }
            Body::InlineZlib(d) => {
                let z = miniz_oxide::deflate::compress_to_vec_zlib(&d, 6);
                items.push((0, file_extent(gen, d.len() as u64, 1, 0, None, &z)));
                d.len() as u64
            }
            Body::Segments(segs) => {
                let mut off = 0u64;
                for s in segs {
                    match s {
                        Segment::Data(d) => {
                            for piece in d.chunks(MAX_EXTENT) {
                                let l = self.write_data(m, piece, nodatasum);
                                let disk = self.sectors(piece.len());
                                let n = piece.len() as u64;
                                items.push((
                                    off,
                                    file_extent(gen, disk, 0, 1, Some([l, disk, 0, n]), &[]),
                                ));
                                off += n;
                            }
                        }
                        Segment::Zlib(d) => {
                            for piece in d.chunks(MAX_EXTENT) {
                                let z = miniz_oxide::deflate::compress_to_vec_zlib(piece, 6);
                                let l = self.write_data(m, &z, nodatasum);
                                let disk = self.sectors(z.len());
                                let n = piece.len() as u64;
                                let ram = self.sectors(piece.len());
                                items.push((
                                    off,
                                    file_extent(gen, ram, 1, 1, Some([l, disk, 0, n]), &[]),
                                ));
                                off += n;
                            }
                        }
                        Segment::Hole(n) => {
                            if !self.opts.no_holes {
                                items.push((
                                    off,
                                    file_extent(gen, n, 0, 1, Some([0, 0, 0, n]), &[]),
                                ));
                            }
                            off += n;
                        }
                        Segment::Prealloc(n) => {
                            let l = self.data_next;
                            self.data_next += n.div_ceil(4096) * 4096;
                            items.push((off, file_extent(gen, n, 0, 2, Some([l, n, 0, n]), &[])));
                            off += n;
                        }
                    }
                }
                off
            }
        };
        let tr = self.tree(parent.tree);
        for (off, it) in items {
            tr.items.insert(Key::new(m.ino, kt::EXTENT_DATA, off), it);
        }
        if let Some(b) = tr.items.get_mut(&Key::new(m.ino, kt::INODE_ITEM, 0)) {
            b[16..24].copy_from_slice(&size.to_le_bytes());
        }
        self.link(
            parent,
            name.as_bytes(),
            Key::new(m.ino, kt::INODE_ITEM, 0),
            1,
        );
        m
    }

    /// Crea un subvolumen enlazado en `parent`; devuelve su directorio raíz.
    pub fn subvolume(&mut self, parent: Made, name: &str) -> Made {
        let id = self.next_subvol;
        self.next_subvol += 1;
        self.trees.insert(id, Tree::new(id, self.gen));
        self.link_subvol(parent, name, id);
        Made { tree: id, ino: 256 }
    }

    fn link_subvol(&mut self, parent: Made, name: &str, id: u64) {
        let index = self.link(
            parent,
            name.as_bytes(),
            Key::new(id, kt::ROOT_ITEM, u64::MAX),
            2,
        );
        self.root_refs
            .push((parent.tree, id, parent.ino, index, name.as_bytes().to_vec()));
    }

    /// Instantánea de `source` (copia de su árbol) enlazada en `parent`.
    pub fn snapshot(&mut self, source: u64, parent: Made, name: &str, readonly: bool) -> Made {
        let id = self.next_subvol;
        self.next_subvol += 1;
        let mut t = self.trees[&source].clone();
        t.parent_uuid = t.uuid;
        t.uuid = uuid_of(id);
        t.readonly = readonly;
        self.trees.insert(id, t);
        self.link_subvol(parent, name, id);
        Made { tree: id, ino: 256 }
    }

    pub fn set_default_subvolume(&mut self, id: u64) {
        self.default_subvol = Some(id);
    }

    /// Quita la entrada `name` de `parent` (y el inodo con sus extents si era su único nombre).
    pub fn unlink(&mut self, parent: Made, name: &str) {
        let tr = self.tree(parent.tree);
        let k = Key::new(parent.ino, kt::DIR_ITEM, name_hash(name.as_bytes()));
        let Some(d) = tr.items.remove(&k) else {
            return;
        };
        let target = Key::parse(&d).objectid;
        let idx: Vec<Key> = tr
            .items
            .iter()
            .filter(|(k, v)| {
                k.objectid == parent.ino && k.kind == kt::DIR_INDEX && v[30..] == *name.as_bytes()
            })
            .map(|(k, _)| *k)
            .collect();
        for k in idx {
            tr.items.remove(&k);
        }
        tr.items
            .remove(&Key::new(target, kt::INODE_REF, parent.ino));
        let left: Vec<Key> = tr
            .items
            .keys()
            .filter(|k| k.objectid == target)
            .copied()
            .collect();
        if !left.iter().any(|k| k.kind == kt::INODE_REF) {
            for k in left {
                tr.items.remove(&k);
            }
        }
    }

    /// Inserta o sustituye un elemento arbitrario (pruebas de daños).
    pub fn raw_item(&mut self, tree: u64, key: Key, data: Vec<u8>) {
        self.tree(tree).items.insert(key, data);
    }

    fn alloc_node(&mut self, system: bool) -> u64 {
        let ns = u64::from(self.opts.nodesize);
        if system {
            let l = self.sys_next;
            self.sys_next += ns;
            assert!(self.sys_next <= SYS_LOGICAL + (1 << 20));
            l
        } else {
            let l = self.meta_next;
            self.meta_next += ns;
            assert!(
                self.meta_next <= META_LOGICAL + META_LEN,
                "chunk de metadatos lleno"
            );
            l
        }
    }

    fn write_node(&mut self, logical: u64, mut n: Vec<u8>) {
        n[32..48].copy_from_slice(&FSID);
        n[48..56].copy_from_slice(&logical.to_le_bytes());
        n[56..64].copy_from_slice(&(1u64 | (1 << 56)).to_le_bytes());
        n[80..88].copy_from_slice(&self.gen.to_le_bytes());
        let c = csum::compute(self.opts.csum, &n[32..]).expect("checksum soportado");
        n[..32].copy_from_slice(&c);
        for p in self.img.physical(logical) {
            self.img.bytes[p as usize..p as usize + n.len()].copy_from_slice(&n);
        }
    }

    fn push_node(&mut self, tree: u64, level: u8, first_key: Key, n: Vec<u8>, system: bool) -> u64 {
        let l = self.alloc_node(system);
        self.write_node(l, n);
        self.img.nodes.push(NodeRec {
            tree,
            logical: l,
            level,
            generation: self.gen,
            first_key,
        });
        l
    }

    /// Escribe un árbol; devuelve (raíz, nivel).
    fn write_tree(&mut self, tree: u64, items: &[(Key, Vec<u8>)], system: bool) -> (u64, u8) {
        let ns = self.opts.nodesize as usize;
        let cap = ns - 101;
        let mut level_nodes: Vec<(Key, u64)> = Vec::new();
        let mut i = 0;
        loop {
            let mut used = 0;
            let mut j = i;
            while j < items.len() && used + 25 + items[j].1.len() <= cap {
                used += 25 + items[j].1.len();
                j += 1;
            }
            assert!(j > i || items.is_empty(), "elemento demasiado grande");
            let mut n = vec![0u8; ns];
            n[88..96].copy_from_slice(&tree.to_le_bytes());
            n[96..100].copy_from_slice(&((j - i) as u32).to_le_bytes());
            let mut end = cap;
            for (s, (k, v)) in items[i..j].iter().enumerate() {
                end -= v.len();
                let at = 101 + s * 25;
                n[at..at + 17].copy_from_slice(&k.to_bytes());
                n[at + 17..at + 21].copy_from_slice(&(end as u32).to_le_bytes());
                n[at + 21..at + 25].copy_from_slice(&(v.len() as u32).to_le_bytes());
                n[101 + end..101 + end + v.len()].copy_from_slice(v);
            }
            let fk = items.get(i).map_or(Key::MIN, |x| x.0);
            let l = self.push_node(tree, 0, fk, n, system);
            level_nodes.push((fk, l));
            i = j;
            if i >= items.len() {
                break;
            }
        }
        let mut level = 0u8;
        let per = cap / 33;
        while level_nodes.len() > 1 {
            level += 1;
            let mut up = Vec::new();
            for group in level_nodes.chunks(per) {
                let mut n = vec![0u8; ns];
                n[88..96].copy_from_slice(&tree.to_le_bytes());
                n[96..100].copy_from_slice(&(group.len() as u32).to_le_bytes());
                n[100] = level;
                for (s, (k, ptr)) in group.iter().enumerate() {
                    let at = 101 + s * 33;
                    n[at..at + 17].copy_from_slice(&k.to_bytes());
                    n[at + 17..at + 25].copy_from_slice(&ptr.to_le_bytes());
                    n[at + 25..at + 33].copy_from_slice(&self.gen.to_le_bytes());
                }
                let l = self.push_node(tree, level, group[0].0, n, system);
                up.push((group[0].0, l));
            }
            level_nodes = up;
        }
        (level_nodes[0].1, level)
    }

    fn root_item(&self, t: Option<&Tree>, bytenr: u64, level: u8) -> Vec<u8> {
        let mut b = vec![0u8; 439];
        b[..160].copy_from_slice(&inode(0o40755, 3, 1, self.gen, 0));
        b[160..168].copy_from_slice(&self.gen.to_le_bytes());
        b[168..176].copy_from_slice(&256u64.to_le_bytes());
        b[176..184].copy_from_slice(&bytenr.to_le_bytes());
        b[216..220].copy_from_slice(&1u32.to_le_bytes());
        b[238] = level;
        b[239..247].copy_from_slice(&self.gen.to_le_bytes());
        if let Some(t) = t {
            if t.readonly {
                b[208] = 1;
            }
            b[247..263].copy_from_slice(&t.uuid);
            b[263..279].copy_from_slice(&t.parent_uuid);
        }
        b
    }

    fn chunk_bytes(&self, len: u64, flags: u64, stripes: &[u64]) -> Vec<u8> {
        let mut b = len.to_le_bytes().to_vec();
        b.extend_from_slice(&2u64.to_le_bytes());
        b.extend_from_slice(&65536u64.to_le_bytes());
        b.extend_from_slice(&flags.to_le_bytes());
        for v in [4096u32, 4096, self.opts.sectorsize] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&(stripes.len() as u16).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        for &s in stripes {
            b.extend_from_slice(&1u64.to_le_bytes());
            b.extend_from_slice(&s.to_le_bytes());
            b.extend_from_slice(&[7u8; 16]);
        }
        b
    }

    /// Escribe todos los árboles con la generación actual y el superbloque; la siguiente
    /// generación escribe en direcciones nuevas.
    pub fn commit(&mut self) {
        let gen = self.gen;
        let ids: Vec<u64> = self.trees.keys().copied().collect();
        let mut roots = Vec::new();
        for id in ids {
            let items: Vec<(Key, Vec<u8>)> = self.trees[&id]
                .items
                .iter()
                .map(|(k, v)| (*k, v.clone()))
                .collect();
            let (r, l) = self.write_tree(id, &items, false);
            roots.push((id, r, l));
        }
        // Checksums en tramos contiguos de 256 como mucho.
        let cs = self.opts.csum.size();
        let ss = u64::from(self.opts.sectorsize);
        let mut citems: Vec<(Key, Vec<u8>)> = Vec::new();
        for (&a, c) in &self.csums {
            match citems.last_mut() {
                Some((k, v))
                    if k.offset + (v.len() / cs) as u64 * ss == a && v.len() / cs < 256 =>
                {
                    v.extend_from_slice(&c[..cs])
                }
                _ => citems.push((
                    Key::new(oid::EXTENT_CSUM, kt::EXTENT_CSUM, a),
                    c[..cs].to_vec(),
                )),
            }
        }
        let (csum_root, csum_level) = self.write_tree(oid::CSUM_TREE, &citems, false);
        let (ext_root, ext_level) = self.write_tree(oid::EXTENT_TREE, &[], false);
        let (dev_root, dev_level) = self.write_tree(oid::DEV_TREE, &[], false);
        let mut ritems: BTreeMap<Key, Vec<u8>> = BTreeMap::new();
        ritems.insert(
            Key::new(oid::EXTENT_TREE, kt::ROOT_ITEM, 0),
            self.root_item(None, ext_root, ext_level),
        );
        ritems.insert(
            Key::new(oid::DEV_TREE, kt::ROOT_ITEM, 0),
            self.root_item(None, dev_root, dev_level),
        );
        ritems.insert(
            Key::new(oid::CSUM_TREE, kt::ROOT_ITEM, 0),
            self.root_item(None, csum_root, csum_level),
        );
        for &(id, r, l) in &roots {
            let ri = self.root_item(self.trees.get(&id), r, l);
            ritems.insert(Key::new(id, kt::ROOT_ITEM, 0), ri);
        }
        for (parent, child, dirid, seq, name) in &self.root_refs {
            let mut b = dirid.to_le_bytes().to_vec();
            b.extend_from_slice(&seq.to_le_bytes());
            b.extend_from_slice(&(name.len() as u16).to_le_bytes());
            b.extend_from_slice(name);
            ritems.insert(Key::new(*parent, kt::ROOT_REF, *child), b.clone());
            ritems.insert(Key::new(*child, kt::ROOT_BACKREF, *parent), b);
        }
        ritems.insert(
            Key::new(oid::ROOT_TREE_DIR, kt::INODE_ITEM, 0),
            inode(0o40755, 0, 1, gen, 0),
        );
        let def = self.default_subvol.unwrap_or(oid::FS_TREE);
        ritems.insert(
            Key::new(oid::ROOT_TREE_DIR, kt::DIR_ITEM, name_hash(b"default")),
            dir_item(Key::new(def, kt::ROOT_ITEM, u64::MAX), gen, 2, b"default"),
        );
        let ritems: Vec<(Key, Vec<u8>)> = ritems.into_iter().collect();
        let (root, root_level) = self.write_tree(oid::ROOT_TREE, &ritems, false);
        // Árbol de chunks.
        let sys = self.chunk_bytes(1 << 20, 2, &[SYS_PHYS]);
        let meta_flags = 4 | if self.opts.metadata_dup { 32 } else { 0 };
        let data_flags = 1 | if self.opts.data_dup { 32 } else { 0 };
        let meta = self.chunk_bytes(META_LEN, meta_flags, &self.img.meta_stripes.clone());
        let data = self.chunk_bytes(DATA_LEN, data_flags, &self.img.data_stripes.clone());
        let mut dev = vec![0u8; 98];
        dev[0..8].copy_from_slice(&1u64.to_le_bytes());
        dev[8..16].copy_from_slice(&(self.img.bytes.len() as u64).to_le_bytes());
        dev[66..82].copy_from_slice(&[7u8; 16]);
        dev[82..98].copy_from_slice(&FSID);
        let chunk_items = vec![
            (Key::new(oid::DEV_ITEMS, kt::DEV_ITEM, 1), dev.clone()),
            (Key::new(256, kt::CHUNK_ITEM, SYS_LOGICAL), sys.clone()),
            (Key::new(256, kt::CHUNK_ITEM, META_LOGICAL), meta),
            (Key::new(256, kt::CHUNK_ITEM, DATA_LOGICAL), data),
        ];
        let (chunk_root, chunk_level) = self.write_tree(oid::CHUNK_TREE, &chunk_items, true);
        let fs_level = roots.first().map_or(0, |r| r.2);
        self.backups.push((
            [
                root,
                gen,
                chunk_root,
                gen,
                ext_root,
                gen,
                roots.first().map_or(0, |r| r.1),
                gen,
                dev_root,
                gen,
                csum_root,
                gen,
            ],
            [
                root_level,
                chunk_level,
                ext_level,
                fs_level,
                dev_level,
                csum_level,
            ],
        ));
        let mut sb = vec![0u8; 4096];
        sb[0x20..0x30].copy_from_slice(&FSID);
        sb[0x40..0x48].copy_from_slice(b"_BHRfS_M");
        sb[0x48..0x50].copy_from_slice(&gen.to_le_bytes());
        sb[0x50..0x58].copy_from_slice(&root.to_le_bytes());
        sb[0x58..0x60].copy_from_slice(&chunk_root.to_le_bytes());
        sb[0x70..0x78].copy_from_slice(&(self.img.bytes.len() as u64).to_le_bytes());
        sb[0x80..0x88].copy_from_slice(&6u64.to_le_bytes());
        sb[0x88..0x90].copy_from_slice(&1u64.to_le_bytes());
        sb[0x90..0x94].copy_from_slice(&self.opts.sectorsize.to_le_bytes());
        sb[0x94..0x98].copy_from_slice(&self.opts.nodesize.to_le_bytes());
        sb[0x98..0x9C].copy_from_slice(&self.opts.nodesize.to_le_bytes());
        sb[0x9C..0xA0].copy_from_slice(&self.opts.sectorsize.to_le_bytes());
        let mut arr = Key::new(256, kt::CHUNK_ITEM, SYS_LOGICAL)
            .to_bytes()
            .to_vec();
        arr.extend_from_slice(&sys);
        sb[0xA0..0xA4].copy_from_slice(&(arr.len() as u32).to_le_bytes());
        sb[0xA4..0xAC].copy_from_slice(&gen.to_le_bytes());
        let incompat: u64 = 1 | 2 | 64 | 256 | if self.opts.no_holes { 512 } else { 0 };
        sb[0xBC..0xC4].copy_from_slice(&incompat.to_le_bytes());
        let ct: u16 = match self.opts.csum {
            CsumType::Crc32c => 0,
            CsumType::XxHash64 => 1,
            CsumType::Sha256 => 2,
            CsumType::Blake2b => 3,
            CsumType::Unknown(n) => n,
        };
        sb[0xC4..0xC6].copy_from_slice(&ct.to_le_bytes());
        sb[0xC6] = root_level;
        sb[0xC7] = chunk_level;
        sb[0xC9..0xC9 + 98].copy_from_slice(&dev);
        let label = self.opts.label.as_bytes();
        sb[0x12B..0x12B + label.len()].copy_from_slice(label);
        sb[0x32B..0x32B + arr.len()].copy_from_slice(&arr);
        let start = self.backups.len().saturating_sub(4);
        for (slot, (vals, levels)) in self.backups[start..].iter().enumerate() {
            let at = 0xB2B + slot * 168;
            for (i, v) in vals.iter().enumerate() {
                sb[at + i * 8..at + i * 8 + 8].copy_from_slice(&v.to_le_bytes());
            }
            sb[at + 152..at + 158].copy_from_slice(levels);
        }
        for off in [0x1_0000u64, 0x400_0000] {
            if off as usize + 4096 > self.img.bytes.len() {
                continue;
            }
            let mut s = sb.clone();
            s[0x30..0x38].copy_from_slice(&off.to_le_bytes());
            let c = csum::compute(self.opts.csum, &s[0x20..]).expect("checksum soportado");
            s[..32].copy_from_slice(&c);
            self.img.bytes[off as usize..off as usize + 4096].copy_from_slice(&s);
        }
        self.gen += 1;
    }

    /// Escribe la última generación y devuelve la imagen.
    pub fn finish(mut self) -> Image {
        self.commit();
        self.img
    }

    /// Imagen tal como está tras el último `commit` (sin escribir nada más).
    pub fn image(&self) -> &Image {
        &self.img
    }
}
