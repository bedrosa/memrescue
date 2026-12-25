//! Generador de imágenes ISO9660 sintéticas para las pruebas (característica `test-support`).
//!
//! Escrito aparte del lector a partir de ECMA-119, Joliet y SUSP/RRIP: no usa sus funciones de
//! interpretación. Produce un primario (con Rock Ridge si se pide), un suplementario Joliet, un
//! registro de arranque El Torito opcional, tablas de rutas L y M, directorios, áreas de
//! continuación para los nombres largos de Rock Ridge, ficheros (también multiextensión) y
//! enlaces simbólicos. Devuelve la posición de cada estructura para poder dañarla.

use std::collections::HashMap;

/// Tamaño de bloque (y de sector lógico) de las imágenes generadas.
pub const BS: usize = 2048;
/// Fecha fija de los registros (2024-05-17 12:00:00 UTC).
pub const RECORDED: [u8; 7] = [124, 5, 17, 12, 0, 0, 0];

/// Contenido determinista de `len` bytes con la semilla `seed`.
pub fn content(seed: u32, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

enum Kind {
    Dir(Vec<usize>),
    File { data: Vec<u8>, extent_max: u32 },
    Symlink(String),
}

struct Node {
    name: String,
    parent: usize,
    kind: Kind,
}

/// Qué lleva la imagen.
#[derive(Debug, Clone)]
pub struct Options {
    pub joliet: bool,
    pub rock_ridge: bool,
    pub el_torito: bool,
    /// Secuencia de reconocimiento de ECMA-167 (`BEA01`, `NSR02`, `TEA01`) tras el terminador,
    /// como en los discos puente UDF.
    pub udf_bridge: bool,
    pub volume_id: String,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            joliet: true,
            rock_ridge: true,
            el_torito: false,
            udf_bridge: false,
            volume_id: "MEMRESCUE".into(),
        }
    }
}

/// Posiciones de un nodo en la imagen.
#[derive(Debug, Clone, Default)]
pub struct NodeInfo {
    /// Byte de su (primer) registro en el árbol primario y en el Joliet.
    pub iso_record: u64,
    pub joliet_record: Option<u64>,
    /// Bloques de sus extensiones (ficheros) o de su directorio (primario, Joliet).
    pub extents: Vec<u32>,
    pub joliet_dir: Option<u32>,
    /// Bloque del área de continuación de su registro primario, si la tiene.
    pub ce_block: Option<u32>,
}

/// Imagen generada.
pub struct Image {
    pub bytes: Vec<u8>,
    /// Por ruta (nombres originales, `/` = raíz).
    pub nodes: HashMap<String, NodeInfo>,
    pub pvd_sector: u64,
    pub svd_sector: Option<u64>,
    pub terminator_sector: u64,
    /// Bloques de las tablas L y M del primario y del Joliet.
    pub path_tables: [u32; 4],
    pub catalog_block: Option<u32>,
}

/// Constructor de imágenes.
pub struct Builder {
    nodes: Vec<Node>,
    pub options: Options,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new(Options::default())
    }
}

fn iso_ident(name: &str, dir: bool) -> Vec<u8> {
    let mut v: Vec<u8> = name
        .chars()
        .map(|c| {
            let u = c.to_ascii_uppercase();
            if u.is_ascii_uppercase() || u.is_ascii_digit() || u == '_' || (u == '.' && !dir) {
                u as u8
            } else {
                b'_'
            }
        })
        .take(30)
        .collect();
    if !dir {
        if !v.contains(&b'.') {
            v.push(b'.');
        }
        v.extend_from_slice(b";1");
    }
    v
}

fn joliet_ident(name: &str, dir: bool) -> Vec<u8> {
    // Joliet: 64 unidades como mucho.
    let mut u: Vec<u16> = name.encode_utf16().take(64).collect();
    if !dir {
        u.extend(";1".encode_utf16());
    }
    u.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn both32(v: u32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[..4].copy_from_slice(&v.to_le_bytes());
    b[4..].copy_from_slice(&v.to_be_bytes());
    b
}

fn both16(v: u16) -> [u8; 4] {
    let mut b = [0u8; 4];
    b[..2].copy_from_slice(&v.to_le_bytes());
    b[2..].copy_from_slice(&v.to_be_bytes());
    b
}

fn susp(sig: &[u8; 2], data: &[u8]) -> Vec<u8> {
    let mut v = sig.to_vec();
    v.push((4 + data.len()) as u8);
    v.push(1);
    v.extend_from_slice(data);
    v
}

fn px(mode: u32, links: u32) -> Vec<u8> {
    let mut d = Vec::new();
    for v in [mode, links, 0, 0, 0] {
        d.extend_from_slice(&both32(v));
    }
    susp(b"PX", &d)
}

fn tf() -> Vec<u8> {
    // Modificación, acceso y atributos (formato corto).
    let mut d = vec![0x0E];
    for _ in 0..3 {
        d.extend_from_slice(&RECORDED);
    }
    susp(b"TF", &d)
}

fn record(extent: u32, size: u32, flags: u8, ident: &[u8], su: &[u8]) -> Vec<u8> {
    let pad = usize::from(ident.len().is_multiple_of(2));
    let len = 33 + ident.len() + pad + su.len();
    assert!(len <= 255, "registro de {len} bytes");
    let mut r = vec![0u8; len];
    r[0] = len as u8;
    r[2..10].copy_from_slice(&both32(extent));
    r[10..18].copy_from_slice(&both32(size));
    r[18..25].copy_from_slice(&RECORDED);
    r[25] = flags;
    r[28..32].copy_from_slice(&both16(1));
    r[32] = ident.len() as u8;
    r[33..33 + ident.len()].copy_from_slice(ident);
    r[33 + ident.len() + pad..].copy_from_slice(su);
    r
}

/// Registro planificado: lo que no depende de los bloques.
struct Planned {
    node: usize,
    kind: u8, // 0 = «.», 1 = «..», 2 = hijo
    ident: Vec<u8>,
    flags: u8,
    /// Parte de un fichero multiextensión (índice de la extensión).
    part: usize,
    size: u32,
    su: Vec<u8>,
    /// Bytes que van al área de continuación.
    ce: Option<Vec<u8>>,
}

impl Planned {
    fn len(&self) -> usize {
        let pad = usize::from(self.ident.len().is_multiple_of(2));
        33 + self.ident.len() + pad + self.su.len() + if self.ce.is_some() { 28 } else { 0 }
    }
}

impl Builder {
    pub fn new(options: Options) -> Self {
        Builder {
            nodes: vec![Node {
                name: String::new(),
                parent: 0,
                kind: Kind::Dir(Vec::new()),
            }],
            options,
        }
    }

    pub fn root(&self) -> usize {
        0
    }

    fn add(&mut self, parent: usize, name: &str, kind: Kind) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node {
            name: name.into(),
            parent,
            kind,
        });
        match &mut self.nodes[parent].kind {
            Kind::Dir(c) => c.push(id),
            _ => panic!("el padre no es un directorio"),
        }
        id
    }

    pub fn dir(&mut self, parent: usize, name: &str) -> usize {
        self.add(parent, name, Kind::Dir(Vec::new()))
    }

    pub fn file(&mut self, parent: usize, name: &str, data: &[u8]) -> usize {
        self.add(
            parent,
            name,
            Kind::File {
                data: data.to_vec(),
                extent_max: u32::MAX - (BS as u32 - 1),
            },
        )
    }

    /// Fichero multiextensión con extensiones de `extent_max` bytes (múltiplo del bloque).
    pub fn file_multi(&mut self, parent: usize, name: &str, data: &[u8], extent_max: u32) -> usize {
        assert_eq!(extent_max as usize % BS, 0);
        self.add(
            parent,
            name,
            Kind::File {
                data: data.to_vec(),
                extent_max,
            },
        )
    }

    pub fn symlink(&mut self, parent: usize, name: &str, target: &str) -> usize {
        self.add(parent, name, Kind::Symlink(target.into()))
    }

    fn path(&self, n: usize) -> String {
        if n == 0 {
            return "/".into();
        }
        let mut parts = Vec::new();
        let mut c = n;
        while c != 0 {
            parts.push(self.nodes[c].name.clone());
            c = self.nodes[c].parent;
        }
        parts.reverse();
        format!("/{}", parts.join("/"))
    }

    fn is_dir(&self, n: usize) -> bool {
        matches!(self.nodes[n].kind, Kind::Dir(_))
    }

    fn children(&self, n: usize) -> &[usize] {
        match &self.nodes[n].kind {
            Kind::Dir(c) => c,
            _ => &[],
        }
    }

    /// Directorios en orden por niveles con los hijos ordenados por identificador.
    fn bfs(&self, joliet: bool) -> Vec<usize> {
        let mut out = vec![0];
        let mut i = 0;
        while i < out.len() {
            let mut c: Vec<usize> = self
                .children(out[i])
                .iter()
                .copied()
                .filter(|&k| self.is_dir(k))
                .collect();
            c.sort_by_key(|&k| self.ident(k, joliet));
            out.extend(c);
            i += 1;
        }
        out
    }

    fn ident(&self, n: usize, joliet: bool) -> Vec<u8> {
        let d = self.is_dir(n);
        if joliet {
            joliet_ident(&self.nodes[n].name, d)
        } else {
            iso_ident(&self.nodes[n].name, d)
        }
    }

    fn file_parts(&self, n: usize) -> Vec<u32> {
        match &self.nodes[n].kind {
            Kind::File { data, extent_max } => {
                let mut v = Vec::new();
                let mut left = data.len() as u64;
                loop {
                    let p = left.min(u64::from(*extent_max));
                    v.push(p as u32);
                    left -= p;
                    if left == 0 {
                        break;
                    }
                }
                v
            }
            _ => vec![0],
        }
    }

    fn plan_dir(&self, d: usize, joliet: bool) -> Vec<Planned> {
        let rr = self.options.rock_ridge && !joliet;
        let mut v = Vec::new();
        let mut dot_su = Vec::new();
        if rr {
            if d == 0 {
                dot_su.extend(susp(b"SP", &[0xBE, 0xEF, 0]));
                let id = b"RRIP_1991A";
                let des = b"ROCK RIDGE";
                let mut er = vec![id.len() as u8, des.len() as u8, 0, 1];
                er.extend_from_slice(id);
                er.extend_from_slice(des);
                dot_su.extend(susp(b"ER", &er));
            }
            dot_su.extend(px(0o040755, 2));
        }
        v.push(Planned {
            node: d,
            kind: 0,
            ident: vec![0],
            flags: 2,
            part: 0,
            size: 0,
            su: dot_su,
            ce: None,
        });
        v.push(Planned {
            node: self.nodes[d].parent,
            kind: 1,
            ident: vec![1],
            flags: 2,
            part: 0,
            size: 0,
            su: if rr { px(0o040755, 2) } else { Vec::new() },
            ce: None,
        });
        let mut kids: Vec<usize> = self.children(d).to_vec();
        kids.sort_by_key(|&k| self.ident(k, joliet));
        for k in kids {
            let ident = self.ident(k, joliet);
            let dir = self.is_dir(k);
            let parts = self.file_parts(k);
            let nparts = parts.len();
            for (i, size) in parts.into_iter().enumerate() {
                let mut su = Vec::new();
                let mut ce = None;
                if rr && i == 0 {
                    let mode = match &self.nodes[k].kind {
                        Kind::Dir(_) => 0o040755,
                        Kind::File { .. } => 0o100644,
                        Kind::Symlink(_) => 0o120777,
                    };
                    let mut all = px(mode, if dir { 2 } else { 1 });
                    all.extend(tf());
                    if let Kind::Symlink(t) = &self.nodes[k].kind {
                        let mut d = vec![0u8];
                        for (j, comp) in t.split('/').enumerate() {
                            if j == 0 && comp.is_empty() {
                                d.extend_from_slice(&[0x08, 0]);
                            } else if comp == ".." {
                                d.extend_from_slice(&[0x04, 0]);
                            } else if comp == "." {
                                d.extend_from_slice(&[0x02, 0]);
                            } else {
                                d.push(0);
                                d.push(comp.len() as u8);
                                d.extend_from_slice(comp.as_bytes());
                            }
                        }
                        all.extend(susp(b"SL", &d));
                    }
                    let name = self.nodes[k].name.as_bytes();
                    // NM en trozos de 200 bytes con CONTINUE.
                    let chunks: Vec<&[u8]> = name.chunks(200).collect();
                    for (j, c) in chunks.iter().enumerate() {
                        let mut d = vec![u8::from(j + 1 < chunks.len())];
                        d.extend_from_slice(c);
                        all.extend(susp(b"NM", &d));
                    }
                    let pad = usize::from(ident.len().is_multiple_of(2));
                    if 33 + ident.len() + pad + all.len() <= 255 {
                        su = all;
                    } else {
                        ce = Some(all);
                    }
                }
                let mut flags = if dir { 2 } else { 0 };
                if i + 1 < nparts {
                    flags |= 0x80;
                }
                v.push(Planned {
                    node: k,
                    kind: 2,
                    ident: ident.clone(),
                    flags,
                    part: i,
                    size,
                    su,
                    ce,
                });
            }
        }
        v
    }

    /// Tamaño (múltiplo del bloque) de un directorio con estos registros.
    fn dir_size(recs: &[Planned]) -> usize {
        let mut sectors = 1;
        let mut used = 0;
        for r in recs {
            if used + r.len() > BS {
                sectors += 1;
                used = 0;
            }
            used += r.len();
        }
        sectors * BS
    }

    pub fn finish(self) -> Image {
        let o = self.options.clone();
        let mut next: u32 = 16;
        let pvd = next;
        next += 1;
        let boot_vd = o.el_torito.then(|| {
            next += 1;
            next - 1
        });
        let svd = o.joliet.then(|| {
            next += 1;
            next - 1
        });
        let term = next;
        next += 1;
        if o.udf_bridge {
            next += 3;
        }
        let trees: Vec<bool> = if o.joliet {
            vec![false, true]
        } else {
            vec![false]
        };
        // Planificación de directorios.
        let mut plans: HashMap<(bool, usize), Vec<Planned>> = HashMap::new();
        let mut order: HashMap<bool, Vec<usize>> = HashMap::new();
        for &j in &trees {
            let b = self.bfs(j);
            for &d in &b {
                plans.insert((j, d), self.plan_dir(d, j));
            }
            order.insert(j, b);
        }
        // Tablas de rutas.
        let pt_size = |j: bool| -> usize {
            order[&j]
                .iter()
                .map(|&d| {
                    let n = if d == 0 { 1 } else { self.ident(d, j).len() };
                    8 + n + n % 2
                })
                .sum()
        };
        let mut pts = [0u32; 4];
        for (i, &j) in trees.iter().enumerate() {
            let blocks = pt_size(j).div_ceil(BS) as u32;
            pts[2 * i] = next;
            next += blocks;
            pts[2 * i + 1] = next;
            next += blocks;
        }
        // Bloques de directorios.
        let mut dir_block: HashMap<(bool, usize), (u32, u32)> = HashMap::new();
        for &j in &trees {
            for &d in &order[&j] {
                let size = Self::dir_size(&plans[&(j, d)]);
                dir_block.insert((j, d), (next, size as u32));
                next += (size / BS) as u32;
            }
        }
        // Áreas de continuación.
        let mut ce_block: HashMap<usize, u32> = HashMap::new();
        for d in &order[&false] {
            for r in &plans[&(false, *d)] {
                if r.ce.is_some() {
                    ce_block.insert(r.node, next);
                    next += 1;
                }
            }
        }
        let catalog = o.el_torito.then(|| {
            next += 2;
            next - 2
        });
        // Datos.
        let mut file_blocks: HashMap<usize, Vec<u32>> = HashMap::new();
        for (n, node) in self.nodes.iter().enumerate() {
            if let Kind::File { .. } = node.kind {
                let mut v = Vec::new();
                for p in self.file_parts(n) {
                    if p == 0 {
                        v.push(0);
                        continue;
                    }
                    v.push(next);
                    next += (p as usize).div_ceil(BS) as u32;
                }
                file_blocks.insert(n, v);
            }
        }
        let total = next as usize;
        let mut img = vec![0u8; total * BS];
        let mut nodes: HashMap<String, NodeInfo> = HashMap::new();
        // Directorios.
        for &j in &trees {
            for &d in &order[&j] {
                let (blk, size) = dir_block[&(j, d)];
                let info = nodes.entry(self.path(d)).or_default();
                if j {
                    info.joliet_dir = Some(blk);
                } else {
                    info.extents = vec![blk];
                }
                let mut sector = blk as usize * BS;
                let mut used = 0;
                for r in &plans[&(j, d)] {
                    let (ext, sz) = match r.kind {
                        0 => (blk, size),
                        1 => dir_block[&(j, r.node)],
                        _ if self.is_dir(r.node) => dir_block[&(j, r.node)],
                        _ => (file_blocks.get(&r.node).map_or(0, |v| v[r.part]), r.size),
                    };
                    let mut su = r.su.clone();
                    if let Some(c) = &r.ce {
                        let b = ce_block[&r.node];
                        let mut d = Vec::new();
                        d.extend_from_slice(&both32(b));
                        d.extend_from_slice(&both32(0));
                        d.extend_from_slice(&both32(c.len() as u32));
                        su.extend(susp(b"CE", &d));
                        img[b as usize * BS..b as usize * BS + c.len()].copy_from_slice(c);
                    }
                    let rec = record(ext, sz, r.flags, &r.ident, &su);
                    if used + rec.len() > BS {
                        sector += BS;
                        used = 0;
                    }
                    let at = sector + used;
                    img[at..at + rec.len()].copy_from_slice(&rec);
                    used += rec.len();
                    if r.kind == 2 && r.part == 0 {
                        let info = nodes.entry(self.path(r.node)).or_default();
                        if j {
                            info.joliet_record = Some(at as u64);
                        } else {
                            info.iso_record = at as u64;
                            info.ce_block = ce_block.get(&r.node).copied();
                        }
                    }
                }
            }
        }
        // Ficheros.
        for (n, blocks) in &file_blocks {
            let Kind::File { data, .. } = &self.nodes[*n].kind else {
                continue;
            };
            let mut off = 0usize;
            for (b, p) in blocks.iter().zip(self.file_parts(*n)) {
                let p = p as usize;
                if p > 0 {
                    let at = *b as usize * BS;
                    img[at..at + p].copy_from_slice(&data[off..off + p]);
                }
                off += p;
            }
            nodes.entry(self.path(*n)).or_default().extents = blocks.clone();
        }
        // Tablas de rutas.
        for (i, &j) in trees.iter().enumerate() {
            let ord = &order[&j];
            let num: HashMap<usize, u16> = ord
                .iter()
                .enumerate()
                .map(|(k, &d)| (d, k as u16 + 1))
                .collect();
            for (t, be) in [(pts[2 * i], false), (pts[2 * i + 1], true)] {
                let mut v = Vec::new();
                for &d in ord {
                    let ident = if d == 0 { vec![0] } else { self.ident(d, j) };
                    let parent = if d == 0 {
                        1
                    } else {
                        num[&self.nodes[d].parent]
                    };
                    let ext = dir_block[&(j, d)].0;
                    v.push(ident.len() as u8);
                    v.push(0);
                    if be {
                        v.extend_from_slice(&ext.to_be_bytes());
                        v.extend_from_slice(&parent.to_be_bytes());
                    } else {
                        v.extend_from_slice(&ext.to_le_bytes());
                        v.extend_from_slice(&parent.to_le_bytes());
                    }
                    v.extend_from_slice(&ident);
                    if ident.len() % 2 == 1 {
                        v.push(0);
                    }
                }
                let at = t as usize * BS;
                img[at..at + v.len()].copy_from_slice(&v);
            }
        }
        // Descriptores.
        let vd = |img: &mut Vec<u8>, sector: u32, joliet: bool, pt: (u32, u32), pt_len: usize| {
            let b = &mut img[sector as usize * BS..(sector as usize + 1) * BS];
            b[0] = if joliet { 2 } else { 1 };
            b[1..6].copy_from_slice(b"CD001");
            b[6] = 1;
            let id: Vec<u8> = if joliet {
                o.volume_id
                    .encode_utf16()
                    .flat_map(|u| u.to_be_bytes())
                    .collect()
            } else {
                o.volume_id.as_bytes().to_vec()
            };
            for x in b[8..72].iter_mut() {
                *x = if joliet { 0 } else { b' ' };
            }
            if joliet {
                for k in (8..72).step_by(2) {
                    b[k + 1] = b' ';
                }
            }
            b[40..40 + id.len().min(32)].copy_from_slice(&id[..id.len().min(32)]);
            b[80..88].copy_from_slice(&both32(total as u32));
            if joliet {
                b[88..91].copy_from_slice(b"%/E");
            }
            b[120..124].copy_from_slice(&both16(1));
            b[124..128].copy_from_slice(&both16(1));
            b[128..132].copy_from_slice(&both16(BS as u16));
            b[132..140].copy_from_slice(&both32(pt_len as u32));
            b[140..144].copy_from_slice(&pt.0.to_le_bytes());
            b[148..152].copy_from_slice(&pt.1.to_be_bytes());
            let (blk, size) = dir_block[&(joliet, 0)];
            let root = record(blk, size, 2, &[0], &[]);
            b[156..190].copy_from_slice(&root);
            for k in [813, 830] {
                b[k..k + 16].copy_from_slice(b"2024051712000000");
            }
            for k in [847, 864] {
                b[k..k + 16].copy_from_slice(b"0000000000000000");
            }
            b[881] = 1;
        };
        vd(&mut img, pvd, false, (pts[0], pts[1]), pt_size(false));
        if let Some(s) = svd {
            vd(&mut img, s, true, (pts[2], pts[3]), pt_size(true));
        }
        if let (Some(bv), Some(cat)) = (boot_vd, catalog) {
            let b = &mut img[bv as usize * BS..(bv as usize + 1) * BS];
            b[1..6].copy_from_slice(b"CD001");
            b[6] = 1;
            b[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
            b[71..75].copy_from_slice(&cat.to_le_bytes());
            let c = &mut img[cat as usize * BS..(cat as usize + 1) * BS];
            c[0] = 1;
            c[4..10].copy_from_slice(b"PRUEBA");
            c[30] = 0x55;
            c[31] = 0xAA;
            let sum = c[..32].as_chunks::<2>().0.iter().fold(0u16, |a, w| {
                a.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
            });
            c[28..30].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
            c[32] = 0x88;
            c[38..40].copy_from_slice(&4u16.to_le_bytes());
            c[40..44].copy_from_slice(&(cat + 1).to_le_bytes());
        }
        let t = &mut img[term as usize * BS..(term as usize + 1) * BS];
        t[0] = 255;
        t[1..6].copy_from_slice(b"CD001");
        t[6] = 1;
        if o.udf_bridge {
            for (i, id) in [b"BEA01", b"NSR02", b"TEA01"].into_iter().enumerate() {
                let at = (term as usize + 1 + i) * BS;
                img[at + 1..at + 6].copy_from_slice(id);
                img[at + 6] = 1;
            }
        }
        Image {
            bytes: img,
            nodes,
            pvd_sector: u64::from(pvd),
            svd_sector: svd.map(u64::from),
            terminator_sector: u64::from(term),
            path_tables: pts,
            catalog_block: catalog,
        }
    }
}

/// Dos sesiones al estilo de libisoburn en un fichero: la primera en el bloque 32, la segunda
/// a continuación y una copia de los descriptores de la segunda al principio. La primera sesión
/// tiene `first` y la segunda `second` (rutas de un solo nivel en la raíz).
pub fn two_sessions(first: &[(&str, Vec<u8>)], second: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let opts = Options {
        joliet: false,
        rock_ridge: true,
        el_torito: false,
        udf_bridge: false,
        volume_id: "SESION".into(),
    };
    let mk = |files: &[(&str, Vec<u8>)]| {
        let mut b = Builder::new(opts.clone());
        for (n, d) in files {
            b.file(0, n, d);
        }
        b.finish().bytes
    };
    let s1 = relocate(&mk(first), 32);
    let s2_start = (s1.len() / BS).next_multiple_of(32) as u32;
    let s2 = relocate(&mk(second), s2_start);
    let mut img = vec![0u8; s2.len()];
    img[..s1.len()].copy_from_slice(&s1);
    let from = s2_start as usize * BS;
    img[from..].copy_from_slice(&s2[from..]);
    // Copia de los descriptores de la segunda sesión al principio.
    let n = (s2.len() - from - 16 * BS).min(16 * BS);
    img[16 * BS..16 * BS + n].copy_from_slice(&s2[from + 16 * BS..from + 16 * BS + n]);
    img
}

/// Desplaza una imagen generada `start` bloques (direcciones absolutas, como una sesión
/// posterior): devuelve una imagen de `start` bloques a cero más la imagen con sus bloques
/// corregidos.
fn relocate(img: &[u8], start: u32) -> Vec<u8> {
    let mut v = img.to_vec();
    let add = |b: &mut [u8], at: usize| {
        let x = u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        if x != 0 {
            let y = x + start;
            b[at..at + 4].copy_from_slice(&y.to_le_bytes());
            b[at + 4..at + 8].copy_from_slice(&y.to_be_bytes());
        }
    };
    let pvd = 16 * BS;
    add(&mut v, pvd + 80);
    let lpt = u32::from_le_bytes([v[pvd + 140], v[pvd + 141], v[pvd + 142], v[pvd + 143]]);
    let mpt = u32::from_be_bytes([v[pvd + 148], v[pvd + 149], v[pvd + 150], v[pvd + 151]]);
    v[pvd + 140..pvd + 144].copy_from_slice(&(lpt + start).to_le_bytes());
    v[pvd + 148..pvd + 152].copy_from_slice(&(mpt + start).to_be_bytes());
    add(&mut v, pvd + 156 + 2);
    // Registros de los directorios (todos los bloques entre las tablas y el final).
    let root = u32::from_le_bytes([v[pvd + 158], v[pvd + 159], v[pvd + 160], v[pvd + 161]]) - start;
    // La raíz es el único directorio: sus registros.
    let at = root as usize * BS;
    let mut pos = 0;
    while pos < BS && v[at + pos] != 0 {
        let len = usize::from(v[at + pos]);
        add(&mut v, at + pos + 2);
        pos += len;
    }
    // Tablas de rutas: la raíz.
    for (t, be) in [(lpt, false), (mpt, true)] {
        let a = t as usize * BS + 2;
        let x = if be {
            u32::from_be_bytes([v[a], v[a + 1], v[a + 2], v[a + 3]])
        } else {
            u32::from_le_bytes([v[a], v[a + 1], v[a + 2], v[a + 3]])
        } + start;
        v[a..a + 4].copy_from_slice(&if be { x.to_be_bytes() } else { x.to_le_bytes() });
    }
    let mut out = vec![0u8; start as usize * BS];
    out.extend_from_slice(&v);
    out
}
