//! Volúmenes HFS+/HFSX sintéticos para las pruebas (TN1150): cabecera y copia, fichero de
//! asignación, árboles B (cabecera, hojas, índices, nodos libres y mapa), forks con tramos de
//! desbordamiento, enlaces duros y simbólicos, decmpfs y registros borrados en nodos libres o en el
//! espacio sin usar de una hoja. Se exporta con la característica `test-support`.

use crate::catalog::{
    private_data_name, private_dir_name, DIR_LINK_CREATOR, DIR_LINK_TYPE, FILE_RECORD, FILE_THREAD,
    FOLDER_RECORD, FOLDER_THREAD, HARD_LINK_CREATOR, HARD_LINK_TYPE, ROOT_ID, ROOT_PARENT_ID,
    SYMLINK_CREATOR, SYMLINK_TYPE, UF_COMPRESSED,
};
use crate::header::{SIG_HFS, SIG_HFSPLUS, SIG_HFSX};

/// Fecha fija de los registros (2024-01-02 03:04:05 UTC).
pub const DATE: u32 = 1_704_164_645 + 2_082_844_800;

/// Contenido determinista de prueba.
pub fn content(seed: u32, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(12345) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 8) as u8
        })
        .collect()
}

/// Geometría del volumen.
#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    pub block_size: u32,
    pub node_size: u32,
    pub hfsx: bool,
    pub case_sensitive: bool,
    /// Registros por nodo como mucho (para forzar varios niveles).
    pub max_leaf_records: usize,
    /// Nodos libres al final de cada árbol.
    pub free_nodes: usize,
}

impl Geometry {
    pub fn standard() -> Geometry {
        Geometry {
            block_size: 4096,
            node_size: 4096,
            hfsx: false,
            case_sensitive: false,
            max_leaf_records: 8,
            free_nodes: 4,
        }
    }

    pub fn hfsx_case_sensitive() -> Geometry {
        Geometry {
            hfsx: true,
            case_sensitive: true,
            ..Geometry::standard()
        }
    }

    pub fn small_blocks() -> Geometry {
        Geometry {
            block_size: 512,
            ..Geometry::standard()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Live,
    FreeNode,
    Slack,
}

#[derive(Debug, Clone)]
struct Item {
    parent: u32,
    cnid: u32,
    name: Vec<u16>,
    folder: bool,
    data: Vec<u8>,
    rsrc: Vec<u8>,
    file_type: u32,
    creator: u32,
    mode: u16,
    special: u32,
    owner_flags: u8,
    xattr: Option<Vec<u8>>,
    fragmented: bool,
    place: Place,
    /// Borrado cuyos bloques reutiliza el fichero vivo con este CNID.
    reuse_of: Option<u32>,
    data_ext: Vec<(u32, u32)>,
    rsrc_ext: Vec<(u32, u32)>,
}

impl Item {
    fn new(parent: u32, cnid: u32, name: Vec<u16>, folder: bool, data: Vec<u8>) -> Item {
        Item {
            parent,
            cnid,
            name,
            folder,
            data,
            rsrc: Vec::new(),
            file_type: 0,
            creator: 0,
            mode: if folder { 0o40755 } else { 0o100644 },
            special: 0,
            owner_flags: 0,
            xattr: None,
            fragmented: false,
            place: Place::Live,
            reuse_of: None,
            data_ext: Vec::new(),
            rsrc_ext: Vec::new(),
        }
    }
}

/// Imagen generada.
#[derive(Debug, Clone)]
pub struct Image {
    pub bytes: Vec<u8>,
    pub block_size: u32,
    pub node_size: u32,
    /// Byte del nodo 0 del catálogo (el fork del catálogo es contiguo).
    pub catalog_offset: u64,
    pub catalog_nodes: u32,
    /// Nodos hoja del catálogo en uso.
    pub catalog_leaves: Vec<u32>,
    pub catalog_root: u32,
    /// Byte del nodo 0 del árbol de atributos (0 si no hay árbol).
    pub attributes_offset: u64,
    /// Nodos hoja del árbol de atributos en uso.
    pub attributes_leaves: Vec<u32>,
}

impl Image {
    /// Rango de bytes del nodo `n` del catálogo.
    pub fn catalog_node(&self, n: u32) -> std::ops::Range<usize> {
        let a = self.catalog_offset as usize + n as usize * self.node_size as usize;
        a..a + self.node_size as usize
    }

    /// Rango de bytes del nodo `n` del árbol de atributos.
    pub fn attributes_node(&self, n: u32) -> std::ops::Range<usize> {
        let a = self.attributes_offset as usize + n as usize * self.node_size as usize;
        a..a + self.node_size as usize
    }

    /// Primera hoja del catálogo con el registro (no el hilo) de `name` en la carpeta `parent` y
    /// byte de la imagen donde empieza su valor.
    pub fn catalog_record(&self, parent: u32, name: &str) -> (u32, usize) {
        let k = key(parent, &u16s(name));
        self.catalog_leaves
            .iter()
            .find_map(|&n| {
                let r = self.catalog_node(n);
                self.bytes[r.clone()]
                    .windows(k.len())
                    .position(|w| w == k)
                    .map(|p| (n, r.start + p + k.len()))
            })
            .expect("registro del catálogo")
    }

    /// Cambia todas las apariciones del nombre `from` por `to` (misma longitud) en el catálogo.
    pub fn rename_everywhere(&mut self, from: &str, to: &str) {
        let units = |s: &str| -> Vec<u8> { u16s(s).iter().flat_map(|u| u.to_be_bytes()).collect() };
        let (a, b) = (units(from), units(to));
        assert_eq!(a.len(), b.len());
        for n in self.catalog_leaves.clone() {
            let r = self.catalog_node(n);
            let mut at = r.start;
            while at + a.len() <= r.end {
                if self.bytes[at..at + a.len()] == a[..] {
                    self.bytes[at..at + a.len()].copy_from_slice(&b);
                }
                at += 2;
            }
        }
    }

    /// La misma imagen dentro de un envoltorio HFS (bloque maestro «BD» con el volumen
    /// incrustado en el bloque 1 de 4096 B a partir del sector 16).
    pub fn wrapped(&self) -> Vec<u8> {
        let lead = 16 * 512 + 4096;
        let mut out = vec![0u8; lead];
        out.extend_from_slice(&self.bytes);
        out.extend(vec![0u8; 4096]);
        let m = &mut out[1024..1536];
        m[0..2].copy_from_slice(&SIG_HFS.to_be_bytes());
        m[20..24].copy_from_slice(&4096u32.to_be_bytes());
        m[28..30].copy_from_slice(&16u16.to_be_bytes());
        m[124..126].copy_from_slice(&SIG_HFSPLUS.to_be_bytes());
        m[126..128].copy_from_slice(&1u16.to_be_bytes());
        m[128..130].copy_from_slice(&((self.bytes.len() / 4096) as u16).to_be_bytes());
        out
    }
}

/// Constructor.
pub struct Builder {
    geo: Geometry,
    next: u32,
    items: Vec<Item>,
    journaled: bool,
    private_data: Option<u32>,
    private_dirs: Option<u32>,
    stale_copies: Vec<u32>,
}

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn key(parent: u32, name: &[u16]) -> Vec<u8> {
    let mut k = Vec::with_capacity(8 + 2 * name.len());
    k.extend_from_slice(&((6 + 2 * name.len()) as u16).to_be_bytes());
    k.extend_from_slice(&parent.to_be_bytes());
    k.extend_from_slice(&(name.len() as u16).to_be_bytes());
    for u in name {
        k.extend_from_slice(&u.to_be_bytes());
    }
    k
}

fn fork_bytes(size: u64, ext: &[(u32, u32)], out: &mut Vec<u8>) {
    let total: u32 = ext.iter().map(|e| e.1).sum();
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&total.to_be_bytes());
    for i in 0..8 {
        let (s, c) = ext.get(i).copied().unwrap_or((0, 0));
        out.extend_from_slice(&s.to_be_bytes());
        out.extend_from_slice(&c.to_be_bytes());
    }
}

impl Builder {
    pub fn new(geo: Geometry) -> Builder {
        Builder {
            geo,
            next: 16,
            items: Vec::new(),
            journaled: false,
            private_data: None,
            private_dirs: None,
            stale_copies: Vec::new(),
        }
    }

    pub fn root(&self) -> u32 {
        ROOT_ID
    }

    fn add(&mut self, parent: u32, name: &[u16], folder: bool, data: Vec<u8>) -> u32 {
        let cnid = self.next;
        self.next += 1;
        self.items
            .push(Item::new(parent, cnid, name.to_vec(), folder, data));
        cnid
    }

    fn item(&mut self, cnid: u32) -> &mut Item {
        self.items
            .iter_mut()
            .find(|i| i.cnid == cnid)
            .expect("CNID del constructor")
    }

    pub fn mkdir(&mut self, parent: u32, name: &str) -> u32 {
        self.add(parent, &u16s(name), true, Vec::new())
    }

    pub fn file(&mut self, parent: u32, name: &str, data: &[u8]) -> u32 {
        self.add(parent, &u16s(name), false, data.to_vec())
    }

    /// Fichero con el nombre en unidades UTF-16 exactas (p. ej. descompuestas).
    pub fn file_units(&mut self, parent: u32, name: &[u16], data: &[u8]) -> u32 {
        self.add(parent, name, false, data.to_vec())
    }

    pub fn file_with_rsrc(&mut self, parent: u32, name: &str, data: &[u8], rsrc: &[u8]) -> u32 {
        let c = self.file(parent, name, data);
        self.item(c).rsrc = rsrc.to_vec();
        c
    }

    /// Fichero con un tramo por bloque y un bloque libre entre tramos (más de 8 tramos → árbol
    /// de extents).
    pub fn fragmented(&mut self, parent: u32, name: &str, data: &[u8]) -> u32 {
        let c = self.file(parent, name, data);
        self.item(c).fragmented = true;
        c
    }

    pub fn symlink(&mut self, parent: u32, name: &str, target: &str) -> u32 {
        let c = self.file(parent, name, target.as_bytes());
        let it = self.item(c);
        it.file_type = SYMLINK_TYPE;
        it.creator = SYMLINK_CREATOR;
        it.mode = 0o120777;
        c
    }

    fn private(&mut self, data: bool) -> u32 {
        let slot = if data {
            self.private_data
        } else {
            self.private_dirs
        };
        if let Some(p) = slot {
            return p;
        }
        let name = if data {
            private_data_name()
        } else {
            private_dir_name()
        };
        let p = self.add(ROOT_ID, &name, true, Vec::new());
        if data {
            self.private_data = Some(p);
        } else {
            self.private_dirs = Some(p);
        }
        p
    }

    fn link(&mut self, parent: u32, name: &[u16], target: u32, dir: bool) -> u32 {
        let c = self.add(parent, name, false, Vec::new());
        let it = self.item(c);
        if dir {
            it.file_type = DIR_LINK_TYPE;
            it.creator = DIR_LINK_CREATOR;
        } else {
            it.file_type = HARD_LINK_TYPE;
            it.creator = HARD_LINK_CREATOR;
        }
        it.special = target;
        c
    }

    /// Convierte el fichero `target` en nodo indirecto (`iNode<target>` en la carpeta privada) y
    /// crea dos enlaces: el nombre original y `name` en `parent`.
    pub fn hard_link(&mut self, parent: u32, name: &str, target: u32) -> u32 {
        let pd = self.private(true);
        let t = self.item(target).clone();
        self.link(t.parent, &t.name, target, false);
        let it = self.item(target);
        it.parent = pd;
        it.name = u16s(&format!("iNode{target}"));
        it.special = 2;
        self.link(parent, &u16s(name), target, false)
    }

    /// Lo mismo con una carpeta (`dir_<target>` en la carpeta privada de directorios).
    pub fn dir_link(&mut self, parent: u32, name: &str, target: u32) -> u32 {
        let pd = self.private(false);
        let t = self.item(target).clone();
        self.link(t.parent, &t.name, target, true);
        let it = self.item(target);
        it.parent = pd;
        it.name = u16s(&format!("dir_{target}"));
        self.link(parent, &u16s(name), target, true)
    }

    /// Fichero comprimido con decmpfs: tipo 1 (sin comprimir en el atributo), 3 (zlib en el
    /// atributo) o 4 (zlib en el fork de recursos, bloques de 64 KiB, los impares guardados sin
    /// comprimir); otro tipo se guarda tal cual (no admitido).
    pub fn compressed(&mut self, parent: u32, name: &str, plain: &[u8], kind: u32) -> u32 {
        let c = self.file(parent, name, &[]);
        let mut attr = Vec::new();
        attr.extend_from_slice(&crate::decmpfs::DECMPFS_MAGIC.to_le_bytes());
        attr.extend_from_slice(&kind.to_le_bytes());
        attr.extend_from_slice(&(plain.len() as u64).to_le_bytes());
        let mut rsrc = Vec::new();
        if kind == 3 {
            attr.extend(miniz_oxide::deflate::compress_to_vec_zlib(plain, 6));
        } else if kind == 4 {
            let blocks: Vec<Vec<u8>> = plain
                .chunks(0x10000)
                .enumerate()
                .map(|(i, b)| {
                    if i % 2 == 1 {
                        let mut v = vec![0xFF];
                        v.extend_from_slice(b);
                        v
                    } else {
                        miniz_oxide::deflate::compress_to_vec_zlib(b, 6)
                    }
                })
                .collect();
            let data_off = 0x100u32;
            let table = 4 + 8 * blocks.len();
            let mut body = Vec::new();
            body.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
            let mut off = table as u32;
            for b in &blocks {
                body.extend_from_slice(&off.to_le_bytes());
                body.extend_from_slice(&(b.len() as u32).to_le_bytes());
                off += b.len() as u32;
            }
            for b in &blocks {
                body.extend_from_slice(b);
            }
            rsrc = vec![0u8; data_off as usize];
            rsrc[0..4].copy_from_slice(&data_off.to_be_bytes());
            rsrc[8..12].copy_from_slice(&((body.len() + 4) as u32).to_be_bytes());
            rsrc.extend_from_slice(&(body.len() as u32).to_be_bytes());
            rsrc.extend(body);
        } else {
            attr.extend_from_slice(plain);
        }
        let it = self.item(c);
        it.owner_flags = UF_COMPRESSED;
        it.xattr = Some(attr);
        it.rsrc = rsrc;
        c
    }

    /// Borrado: datos en bloques libres y registro en un nodo libre del catálogo.
    pub fn deleted_in_free_node(&mut self, parent: u32, name: &str, data: &[u8]) -> u32 {
        let c = self.file(parent, name, data);
        self.item(c).place = Place::FreeNode;
        c
    }

    /// Carpeta borrada en un nodo libre.
    pub fn deleted_dir_in_free_node(&mut self, parent: u32, name: &str) -> u32 {
        let c = self.mkdir(parent, name);
        self.item(c).place = Place::FreeNode;
        c
    }

    /// Borrado: datos en bloques libres y registro detrás del último registro de la última hoja.
    pub fn deleted_in_slack(&mut self, parent: u32, name: &str, data: &[u8]) -> u32 {
        let c = self.file(parent, name, data);
        self.item(c).place = Place::Slack;
        c
    }

    /// Borrado cuyos bloques ocupa ahora el fichero vivo `live`.
    pub fn deleted_reused(&mut self, parent: u32, name: &str, size: usize, live: u32) -> u32 {
        let c = self.file(parent, name, &vec![0u8; size]);
        let it = self.item(c);
        it.place = Place::FreeNode;
        it.reuse_of = Some(live);
        c
    }

    /// Copia vieja del registro vivo `cnid` en un nodo libre (debe descartarse).
    pub fn stale_copy(&mut self, cnid: u32) {
        self.stale_copies.push(cnid);
    }

    pub fn journaled(&mut self) {
        self.journaled = true;
    }

    fn record(&self, it: &Item) -> (Vec<u8>, Vec<u8>) {
        let k = key(it.parent, &it.name);
        let mut v = Vec::new();
        let ty = if it.folder {
            FOLDER_RECORD
        } else {
            FILE_RECORD
        };
        v.extend_from_slice(&(ty as u16).to_be_bytes());
        let flags: u16 = 0x2 | if it.xattr.is_some() { 0x4 } else { 0 };
        v.extend_from_slice(&flags.to_be_bytes());
        let valence = if it.folder {
            self.items
                .iter()
                .filter(|c| c.parent == it.cnid && c.place == Place::Live)
                .count() as u32
        } else {
            0
        };
        v.extend_from_slice(&valence.to_be_bytes());
        v.extend_from_slice(&it.cnid.to_be_bytes());
        for _ in 0..5 {
            v.extend_from_slice(&DATE.to_be_bytes());
        }
        v.extend_from_slice(&99u32.to_be_bytes());
        v.extend_from_slice(&99u32.to_be_bytes());
        v.push(0);
        v.push(it.owner_flags);
        v.extend_from_slice(&it.mode.to_be_bytes());
        v.extend_from_slice(&it.special.to_be_bytes());
        v.extend_from_slice(&it.file_type.to_be_bytes());
        v.extend_from_slice(&it.creator.to_be_bytes());
        v.extend(vec![0u8; 8 + 16]);
        v.extend_from_slice(&0u32.to_be_bytes());
        v.extend_from_slice(&0u32.to_be_bytes());
        if !it.folder {
            fork_bytes(it.data.len() as u64, &it.data_ext, &mut v);
            fork_bytes(it.rsrc.len() as u64, &it.rsrc_ext, &mut v);
        }
        (k, v)
    }

    fn thread(&self, it: &Item) -> (Vec<u8>, Vec<u8>) {
        let k = key(it.cnid, &[]);
        let mut v = Vec::new();
        let ty = if it.folder {
            FOLDER_THREAD
        } else {
            FILE_THREAD
        };
        v.extend_from_slice(&(ty as u16).to_be_bytes());
        v.extend_from_slice(&0u16.to_be_bytes());
        v.extend_from_slice(&it.parent.to_be_bytes());
        v.extend_from_slice(&(it.name.len() as u16).to_be_bytes());
        for u in &it.name {
            v.extend_from_slice(&u.to_be_bytes());
        }
        (k, v)
    }

    /// Genera la imagen.
    pub fn finish(mut self) -> Image {
        let g = self.geo;
        let bs = u64::from(g.block_size);
        let ns = g.node_size as usize;
        self.items.insert(
            0,
            Item::new(ROOT_PARENT_ID, ROOT_ID, u16s("MemRescue"), true, Vec::new()),
        );
        let live: Vec<usize> = (0..self.items.len())
            .filter(|&i| self.items[i].place == Place::Live)
            .collect();
        let n_stale = self
            .items
            .iter()
            .filter(|i| i.place == Place::FreeNode)
            .count()
            + self.stale_copies.len();
        let gc = Geometry {
            free_nodes: g.free_nodes.max(n_stale + 1),
            ..g
        };
        let per = g.max_leaf_records.max(2);
        let tree_nodes = |records: usize, free: usize| {
            let leaves = records.div_ceil(per).max(1);
            let mut n = 1 + leaves;
            let mut level = leaves;
            while level > 1 {
                level = level.div_ceil(per);
                n += level;
            }
            n + free.max(1)
        };
        let cat_nodes = tree_nodes(live.len() * 2, gc.free_nodes);
        let attr_items = self.items.iter().filter(|i| i.xattr.is_some()).count();
        let attr_nodes = if attr_items > 0 {
            tree_nodes(attr_items, g.free_nodes)
        } else {
            0
        };
        let blocks_of = |n: usize| (n as u64).div_ceil(bs);
        let mut data_blocks = 0u64;
        for it in &self.items {
            if it.reuse_of.is_some() {
                continue;
            }
            let b = blocks_of(it.data.len());
            data_blocks += if it.fragmented { 2 * b } else { b } + blocks_of(it.rsrc.len());
        }
        let overflow_recs: usize = self
            .items
            .iter()
            .filter(|i| i.fragmented)
            .map(|i| blocks_of(i.data.len()).saturating_sub(8).div_ceil(8) as usize)
            .sum();
        let ext_nodes = tree_nodes(overflow_recs, g.free_nodes);
        let node_blocks = |n: usize| (n as u64 * ns as u64).div_ceil(bs);
        let head = 1536u64.div_ceil(bs);
        let tail = 1024u64.div_ceil(bs);
        let meta = node_blocks(cat_nodes) + node_blocks(ext_nodes) + node_blocks(attr_nodes);
        let mut alloc_blocks = 1u64;
        let total = loop {
            let t = head + alloc_blocks + meta + data_blocks + 16 + tail;
            let need = t.div_ceil(8).div_ceil(bs);
            if need <= alloc_blocks {
                break t;
            }
            alloc_blocks = need;
        };
        let mut used = vec![false; total as usize];
        let mut next = 0u64;
        let mut take = |n: u64, used: &mut Vec<bool>, mark: bool| -> u32 {
            let s = next;
            for b in s..s + n {
                used[b as usize] = mark;
            }
            next += n;
            s as u32
        };
        take(head, &mut used, true);
        let alloc_start = take(alloc_blocks, &mut used, true);
        let ext_start = take(node_blocks(ext_nodes), &mut used, true);
        let cat_start = take(node_blocks(cat_nodes), &mut used, true);
        let attr_start = take(node_blocks(attr_nodes), &mut used, true);
        type Overflow = (u32, u32, Vec<(u32, u32)>);
        let mut overflow: Vec<Overflow> = Vec::new();
        for i in 0..self.items.len() {
            let it = &self.items[i];
            if it.folder || it.reuse_of.is_some() {
                continue;
            }
            let keep = it.place == Place::Live;
            let nb = blocks_of(it.data.len());
            let mut ext = Vec::new();
            if it.fragmented {
                for _ in 0..nb {
                    ext.push((take(1, &mut used, keep), 1));
                    take(1, &mut used, false);
                }
            } else if nb > 0 {
                ext.push((take(nb, &mut used, keep), nb as u32));
            }
            let rb = blocks_of(it.rsrc.len());
            let rext = if rb > 0 {
                vec![(take(rb, &mut used, keep), rb as u32)]
            } else {
                Vec::new()
            };
            if ext.len() > 8 {
                let mut start = 8u32;
                for chunk in ext[8..].chunks(8) {
                    overflow.push((it.cnid, start, chunk.to_vec()));
                    start += chunk.len() as u32;
                }
            }
            let it = &mut self.items[i];
            it.data_ext = ext;
            it.rsrc_ext = rext;
        }
        for i in 0..self.items.len() {
            if let Some(live) = self.items[i].reuse_of {
                let ext = self
                    .items
                    .iter()
                    .find(|x| x.cnid == live)
                    .map(|x| x.data_ext.clone())
                    .unwrap_or_default();
                self.items[i].data_ext = ext;
            }
        }
        let mut img = vec![0u8; (total * bs) as usize];
        let bsz = bs as usize;
        for it in self.items.iter().filter(|i| i.reuse_of.is_none()) {
            let mut pos = 0usize;
            for &(s, c) in &it.data_ext {
                let n = (c as usize * bsz).min(it.data.len() - pos);
                let at = s as usize * bsz;
                img[at..at + n].copy_from_slice(&it.data[pos..pos + n]);
                pos += n;
            }
            if let Some(&(s, _)) = it.rsrc_ext.first() {
                let at = s as usize * bsz;
                img[at..at + it.rsrc.len()].copy_from_slice(&it.rsrc);
            }
        }
        // Catálogo.
        let mut recs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for &i in &live {
            let it = &self.items[i];
            recs.push(self.record(it));
            recs.push(self.thread(it));
        }
        recs.sort_by_key(|r| cat_order(&r.0));
        let mut cat = build_tree(&recs, gc, true, 516, g.case_sensitive);
        let mut free_slot = cat.first_free;
        let mut stale: Vec<(Vec<u8>, Vec<u8>)> = self
            .items
            .iter()
            .filter(|i| i.place == Place::FreeNode)
            .map(|it| self.record(it))
            .collect();
        for &c in &self.stale_copies {
            let it = self.items.iter().find(|i| i.cnid == c).expect("CNID vivo");
            stale.push(self.record(it));
        }
        for r in stale {
            write_stale_leaf(&mut cat.nodes[free_slot], &[r]);
            free_slot += 1;
        }
        let slack: Vec<_> = self
            .items
            .iter()
            .filter(|i| i.place == Place::Slack)
            .map(|it| self.record(it))
            .collect();
        if !slack.is_empty() {
            let leaf = *cat.leaves.last().expect("hoja");
            let node = &mut cat.nodes[leaf as usize];
            let nrec = usize::from(u16::from_be_bytes([node[10], node[11]]));
            let p = ns - 2 * (nrec + 1);
            let mut at = usize::from(u16::from_be_bytes([node[p], node[p + 1]]));
            for (k, v) in slack {
                let len = k.len() + v.len();
                assert!(at + len <= p, "sin sitio en la hoja");
                node[at..at + k.len()].copy_from_slice(&k);
                node[at + k.len()..at + len].copy_from_slice(&v);
                at += len;
            }
        }
        // Extents.
        let mut ext_recs: Vec<(Vec<u8>, Vec<u8>)> = overflow
            .iter()
            .map(|(id, start, exts)| {
                let mut k = Vec::new();
                k.extend_from_slice(&10u16.to_be_bytes());
                k.push(0);
                k.push(0);
                k.extend_from_slice(&id.to_be_bytes());
                k.extend_from_slice(&start.to_be_bytes());
                let mut v = Vec::new();
                for i in 0..8 {
                    let (s, c) = exts.get(i).copied().unwrap_or((0, 0));
                    v.extend_from_slice(&s.to_be_bytes());
                    v.extend_from_slice(&c.to_be_bytes());
                }
                (k, v)
            })
            .collect();
        ext_recs.sort_by_key(|r| (r.0[4..8].to_vec(), r.0[2], r.0[8..12].to_vec()));
        let ext = build_tree(&ext_recs, g, false, 10, false);
        // Atributos.
        let mut attr_recs: Vec<(Vec<u8>, Vec<u8>)> = self
            .items
            .iter()
            .filter_map(|it| {
                let x = it.xattr.as_ref()?;
                let name = u16s(crate::decmpfs::DECMPFS_ATTR);
                let mut k = Vec::new();
                k.extend_from_slice(&((12 + 2 * name.len()) as u16).to_be_bytes());
                k.extend_from_slice(&0u16.to_be_bytes());
                k.extend_from_slice(&it.cnid.to_be_bytes());
                k.extend_from_slice(&0u32.to_be_bytes());
                k.extend_from_slice(&(name.len() as u16).to_be_bytes());
                for u in name {
                    k.extend_from_slice(&u.to_be_bytes());
                }
                let mut v = vec![0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0];
                v.extend_from_slice(&(x.len() as u32).to_be_bytes());
                v.extend_from_slice(x);
                if v.len() % 2 == 1 {
                    v.push(0);
                }
                Some((k, v))
            })
            .collect();
        attr_recs.sort();
        let attr = (attr_nodes > 0).then(|| build_tree(&attr_recs, g, true, 266, false));
        let put_tree = |img: &mut Vec<u8>, start: u32, t: &Tree| {
            for (i, n) in t.nodes.iter().enumerate() {
                let at = start as usize * bsz + i * ns;
                img[at..at + ns].copy_from_slice(n);
            }
        };
        put_tree(&mut img, ext_start, &ext);
        put_tree(&mut img, cat_start, &cat);
        if let Some(a) = &attr {
            put_tree(&mut img, attr_start, a);
        }
        for b in total - tail..total {
            used[b as usize] = true;
        }
        let ab = alloc_start as usize * bsz;
        for (b, &u) in used.iter().enumerate() {
            if u {
                img[ab + b / 8] |= 0x80 >> (b % 8);
            }
        }
        let free = used.iter().filter(|&&u| !u).count() as u32;
        // Cabecera y copia alternativa.
        let mut h = vec![0u8; 512];
        let (sig, ver) = if g.hfsx {
            (SIG_HFSX, 5u16)
        } else {
            (SIG_HFSPLUS, 4)
        };
        h[0..2].copy_from_slice(&sig.to_be_bytes());
        h[2..4].copy_from_slice(&ver.to_be_bytes());
        let mut attrs = crate::header::attr::UNMOUNTED;
        if self.journaled {
            attrs |= crate::header::attr::JOURNALED;
        }
        h[4..8].copy_from_slice(&attrs.to_be_bytes());
        h[8..12].copy_from_slice(b"10.0");
        for o in [16, 20, 24, 28] {
            h[o..o + 4].copy_from_slice(&DATE.to_be_bytes());
        }
        let count = |folder: bool| {
            self.items
                .iter()
                .filter(|i| i.folder == folder && i.place == Place::Live)
                .count() as u32
        };
        h[32..36].copy_from_slice(&count(false).to_be_bytes());
        h[36..40].copy_from_slice(&(count(true) - 1).to_be_bytes());
        h[40..44].copy_from_slice(&g.block_size.to_be_bytes());
        h[44..48].copy_from_slice(&(total as u32).to_be_bytes());
        h[48..52].copy_from_slice(&free.to_be_bytes());
        h[64..68].copy_from_slice(&self.next.to_be_bytes());
        let mut put_fork = |at: usize, size: u64, start: u32, blocks: u64| {
            let mut f = Vec::new();
            let ext = if blocks > 0 {
                vec![(start, blocks as u32)]
            } else {
                vec![]
            };
            fork_bytes(size, &ext, &mut f);
            h[at..at + 80].copy_from_slice(&f);
        };
        put_fork(112, alloc_blocks * bs, alloc_start, alloc_blocks);
        put_fork(
            192,
            (ext_nodes * ns) as u64,
            ext_start,
            node_blocks(ext_nodes),
        );
        put_fork(
            272,
            (cat_nodes * ns) as u64,
            cat_start,
            node_blocks(cat_nodes),
        );
        put_fork(
            352,
            (attr_nodes * ns) as u64,
            attr_start,
            node_blocks(attr_nodes),
        );
        img[1024..1536].copy_from_slice(&h);
        let alt = img.len() - 1024;
        img[alt..alt + 512].copy_from_slice(&h);
        Image {
            bytes: img,
            block_size: g.block_size,
            node_size: g.node_size,
            catalog_offset: u64::from(cat_start) * bs,
            catalog_nodes: cat_nodes as u32,
            catalog_leaves: cat.leaves,
            catalog_root: cat.root,
            attributes_offset: u64::from(attr_start) * bs,
            attributes_leaves: attr.map(|a| a.leaves).unwrap_or_default(),
        }
    }
}

/// Orden del catálogo del constructor: padre y unidades del nombre (el lector no depende del
/// orden de los nombres).
fn cat_order(k: &[u8]) -> (u32, Vec<u16>) {
    let p = u32::from_be_bytes([k[2], k[3], k[4], k[5]]);
    let n = usize::from(u16::from_be_bytes([k[6], k[7]]));
    (
        p,
        (0..n)
            .map(|i| u16::from_be_bytes([k[8 + 2 * i], k[9 + 2 * i]]))
            .collect(),
    )
}

struct Tree {
    nodes: Vec<Vec<u8>>,
    leaves: Vec<u32>,
    root: u32,
    first_free: usize,
}

fn write_node(node: &mut [u8], kind: i8, height: u8, recs: &[Vec<u8>]) {
    let ns = node.len();
    node[8] = kind as u8;
    node[9] = height;
    node[10..12].copy_from_slice(&(recs.len() as u16).to_be_bytes());
    let mut off = 14usize;
    for (i, r) in recs.iter().enumerate() {
        node[off..off + r.len()].copy_from_slice(r);
        node[ns - 2 * (i + 1)..ns - 2 * i].copy_from_slice(&(off as u16).to_be_bytes());
        off += r.len();
    }
    let i = recs.len();
    assert!(off <= ns - 2 * (i + 1), "nodo lleno");
    node[ns - 2 * (i + 1)..ns - 2 * i].copy_from_slice(&(off as u16).to_be_bytes());
}

/// Un nodo libre con el contenido de una hoja vieja (como lo deja un controlador al liberarlo).
fn write_stale_leaf(node: &mut [u8], recs: &[(Vec<u8>, Vec<u8>)]) {
    let r: Vec<Vec<u8>> = recs
        .iter()
        .map(|(k, v)| [k.as_slice(), v.as_slice()].concat())
        .collect();
    write_node(node, -1, 1, &r);
}

fn build_tree(
    recs: &[(Vec<u8>, Vec<u8>)],
    g: Geometry,
    variable_keys: bool,
    max_key: u16,
    binary: bool,
) -> Tree {
    let ns = g.node_size as usize;
    let per = g.max_leaf_records.max(2);
    let mut nodes: Vec<Vec<u8>> = vec![vec![0u8; ns]];
    let mut level: Vec<(Vec<u8>, u32)> = Vec::new();
    let mut leaves = Vec::new();
    for grp in recs.chunks(per) {
        let n = nodes.len() as u32;
        let mut node = vec![0u8; ns];
        let r: Vec<Vec<u8>> = grp
            .iter()
            .map(|(k, v)| [k.as_slice(), v.as_slice()].concat())
            .collect();
        write_node(&mut node, -1, 1, &r);
        nodes.push(node);
        leaves.push(n);
        level.push((grp[0].0.clone(), n));
    }
    for w in leaves.windows(2) {
        nodes[w[0] as usize][0..4].copy_from_slice(&w[1].to_be_bytes());
        nodes[w[1] as usize][4..8].copy_from_slice(&w[0].to_be_bytes());
    }
    let mut height = 1u8;
    while level.len() > 1 {
        height += 1;
        let mut up = Vec::new();
        for grp in level.chunks(per) {
            let n = nodes.len() as u32;
            let mut node = vec![0u8; ns];
            let r: Vec<Vec<u8>> = grp
                .iter()
                .map(|(k, child)| {
                    let mut x = k.clone();
                    if !variable_keys {
                        x.resize(usize::from(max_key) + 2, 0);
                        x[0..2].copy_from_slice(&max_key.to_be_bytes());
                    }
                    x.extend_from_slice(&child.to_be_bytes());
                    x
                })
                .collect();
            write_node(&mut node, 0, height, &r);
            nodes.push(node);
            up.push((grp[0].0.clone(), n));
        }
        level = up;
    }
    let root = level.first().map_or(0, |l| l.1);
    let depth = if recs.is_empty() { 0 } else { height };
    let first_free = nodes.len();
    // Al menos un nodo libre siempre (para registros viejos).
    for _ in 0..g.free_nodes.max(1) {
        nodes.push(vec![0u8; ns]);
    }
    let total = nodes.len();
    let mut hr = vec![0u8; 106];
    hr[0..2].copy_from_slice(&u16::from(depth).to_be_bytes());
    hr[2..6].copy_from_slice(&root.to_be_bytes());
    hr[6..10].copy_from_slice(&(recs.len() as u32).to_be_bytes());
    hr[10..14].copy_from_slice(&leaves.first().copied().unwrap_or(0).to_be_bytes());
    hr[14..18].copy_from_slice(&leaves.last().copied().unwrap_or(0).to_be_bytes());
    hr[18..20].copy_from_slice(&(ns as u16).to_be_bytes());
    hr[20..22].copy_from_slice(&max_key.to_be_bytes());
    hr[22..26].copy_from_slice(&(total as u32).to_be_bytes());
    hr[26..30].copy_from_slice(&((total - first_free) as u32).to_be_bytes());
    hr[37] = if binary { 0xBC } else { 0xCF };
    let attrs: u32 = 0x2 | if variable_keys { 0x4 } else { 0 };
    hr[38..42].copy_from_slice(&attrs.to_be_bytes());
    let map_len = ns - 14 - 106 - 128 - 8;
    let mut map = vec![0u8; map_len];
    for n in 0..first_free {
        map[n / 8] |= 0x80 >> (n % 8);
    }
    write_node(&mut nodes[0], 1, 0, &[hr, vec![0u8; 128], map]);
    Tree {
        nodes,
        leaves,
        root,
        first_free,
    }
}
