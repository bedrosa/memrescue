//! Generador de imágenes exFAT sintéticas para las pruebas (escrito aparte del lector, a partir de
//! la especificación). No es un formateador de uso general: produce volúmenes pequeños y
//! deterministas con ficheros contiguos o fragmentados, `ValidDataLength` menor que `DataLength`,
//! directorios y conjuntos borrados (bit `InUse` a 0, bitmap liberado y FAT intacta, como hace el
//! controlador de Linux).

use std::collections::BTreeMap;

use crate::boot::{region_checksum, EXTENDED_SIGNATURE};
use crate::dir::set_checksum;
use crate::upcase::{minimal_table, table_checksum, Upcase};

/// Geometría del volumen sintético (sectores de 512 B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub sector_shift: u8,
    pub cluster_shift: u8,
    pub cluster_count: u32,
}

impl Default for Geometry {
    fn default() -> Self {
        Geometry {
            sector_shift: 9,
            cluster_shift: 3,
            cluster_count: 1024,
        }
    }
}

/// Cómo se asignan los clústeres de un fichero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Contiguo con `NoFatChain` = 1.
    Contiguous,
    /// Contiguo pero descrito con la FAT.
    ContiguousFat,
    /// Clústeres alternos (con huecos) por la FAT.
    Fragmented,
}

/// Fichero o directorio que se añade.
#[derive(Debug, Clone)]
pub struct Spec {
    pub path: String,
    pub data: Vec<u8>,
    pub dir: bool,
    pub placement: Placement,
    pub valid_length: Option<u64>,
    pub deleted: bool,
}

impl Spec {
    pub fn file(path: &str, data: &[u8]) -> Self {
        Spec {
            path: path.into(),
            data: data.to_vec(),
            dir: false,
            placement: Placement::Contiguous,
            valid_length: None,
            deleted: false,
        }
    }

    pub fn dir(path: &str) -> Self {
        Spec {
            dir: true,
            ..Spec::file(path, &[])
        }
    }

    pub fn placement(mut self, p: Placement) -> Self {
        self.placement = p;
        self
    }

    pub fn valid_length(mut self, v: u64) -> Self {
        self.valid_length = Some(v);
        self
    }

    pub fn deleted(mut self) -> Self {
        self.deleted = true;
        self
    }
}

/// Lo que el generador sabe de cada fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub clusters: Vec<u32>,
    /// Byte de la imagen de la entrada primaria.
    pub entry_offset: u64,
    pub deleted: bool,
}

/// Imagen generada.
#[derive(Debug, Clone)]
pub struct TestImage {
    pub bytes: Vec<u8>,
    pub geometry: Geometry,
    pub fat_offset: u64,
    pub heap_offset: u64,
    pub bitmap_offset: u64,
    pub root_clusters: Vec<u32>,
    pub files: BTreeMap<String, FileInfo>,
}

impl TestImage {
    pub fn cluster_size(&self) -> u64 {
        1u64 << (self.geometry.sector_shift + self.geometry.cluster_shift)
    }

    pub fn cluster_offset(&self, c: u32) -> u64 {
        self.heap_offset + u64::from(c - 2) * self.cluster_size()
    }

    /// Cambia el bit del bitmap del clúster `c`.
    pub fn set_allocated(&mut self, c: u32, allocated: bool) {
        let bit = u64::from(c - 2);
        let at = (self.bitmap_offset + bit / 8) as usize;
        if allocated {
            self.bytes[at] |= 1 << (bit % 8);
        } else {
            self.bytes[at] &= !(1 << (bit % 8));
        }
    }

    /// Escribe una entrada de la FAT.
    pub fn set_fat(&mut self, c: u32, v: u32) {
        let at = (self.fat_offset + u64::from(c) * 4) as usize;
        self.bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Modifica las entradas de 32 bytes del conjunto de `path` (primaria, flujo y nombres); con
    /// `fix_sum` se rehace `SetChecksum`, sin él queda la antigua (daño).
    pub fn edit_set(&mut self, path: &str, fix_sum: bool, f: impl FnOnce(&mut [[u8; 32]])) {
        let at = self.files[path].entry_offset as usize;
        let n = 1 + usize::from(self.bytes[at + 1]);
        let mut set: Vec<[u8; 32]> = self.bytes[at..at + 32 * n].as_chunks::<32>().0.to_vec();
        f(&mut set);
        if fix_sum {
            let c = set_checksum(&set);
            put16(&mut set[0], 2, c);
        }
        for (k, e) in set.iter().enumerate() {
            self.bytes[at + 32 * k..at + 32 * (k + 1)].copy_from_slice(e);
        }
    }

    /// Sector de 512 B que contiene el byte `offset`.
    pub fn lba_of(&self, offset: u64) -> u64 {
        offset / 512
    }
}

struct Node {
    spec: Spec,
    children: Vec<usize>,
}

/// Generador.
pub struct ImageBuilder {
    geo: Geometry,
    label: Option<String>,
    guid: Option<[u8; 16]>,
    nodes: Vec<Node>,
}

const EOC: u32 = 0xFFFF_FFFF;

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// Marca fija: 2024-05-06 07:08:10 con 0,50 s y UTC+2.
const TS: u32 = ((2024 - 1980) << 25) | (5 << 21) | (6 << 16) | (7 << 11) | (8 << 5) | 5;

impl ImageBuilder {
    pub fn new(geo: Geometry) -> Self {
        ImageBuilder {
            geo,
            label: None,
            guid: None,
            nodes: vec![Node {
                spec: Spec::dir("/"),
                children: Vec::new(),
            }],
        }
    }

    pub fn label(mut self, l: &str) -> Self {
        self.label = Some(l.into());
        self
    }

    pub fn guid(mut self, g: [u8; 16]) -> Self {
        self.guid = Some(g);
        self
    }

    /// Añade un fichero o directorio; su padre debe existir (se busca el último con esa ruta).
    pub fn with(mut self, s: Spec) -> Self {
        let (parent, _) = s.path.rsplit_once('/').expect("ruta absoluta");
        let parent = if parent.is_empty() { "/" } else { parent };
        let p = self
            .nodes
            .iter()
            .rposition(|n| n.spec.dir && n.spec.path == parent)
            .expect("el padre existe");
        self.nodes.push(Node {
            spec: s,
            children: Vec::new(),
        });
        let i = self.nodes.len() - 1;
        self.nodes[p].children.push(i);
        self
    }

    pub fn build(self) -> TestImage {
        let g = self.geo;
        let ss = 1u64 << g.sector_shift;
        let spc = 1u64 << g.cluster_shift;
        let cs = ss * spc;
        let fat_offset = 32u64;
        let fat_length = ((u64::from(g.cluster_count) + 2) * 4).div_ceil(ss);
        let heap = (fat_offset + fat_length).next_multiple_of(spc);
        let volume_length = heap + u64::from(g.cluster_count) * spc;
        let mut img = vec![0u8; (volume_length * ss) as usize];
        let mut fat: Vec<u32> = vec![0; g.cluster_count as usize + 2];
        fat[0] = 0xFFFF_FFF8;
        fat[1] = EOC;
        let mut alloc = vec![false; g.cluster_count as usize + 2];
        let mut next = 2u32;
        let mut take = |n: u64, frag: bool, alloc: &mut Vec<bool>| -> Vec<u32> {
            let mut v = Vec::new();
            for _ in 0..n {
                v.push(next);
                alloc[next as usize] = true;
                next += if frag { 2 } else { 1 };
            }
            v
        };
        let chain = |fat: &mut Vec<u32>, cl: &[u32]| {
            for w in cl.windows(2) {
                fat[w[0] as usize] = w[1];
            }
            if let Some(&l) = cl.last() {
                fat[l as usize] = EOC;
            }
        };
        let cluster_off = |c: u32| ((heap + u64::from(c - 2) * spc) * ss) as usize;
        // Bitmap, mayúsculas y raíz.
        let bitmap_len = u64::from(g.cluster_count).div_ceil(8);
        let bitmap_cl = take(bitmap_len.div_ceil(cs), false, &mut alloc);
        chain(&mut fat, &bitmap_cl);
        let up = minimal_table();
        let up_cl = take((up.len() as u64).div_ceil(cs), false, &mut alloc);
        chain(&mut fat, &up_cl);
        let o = cluster_off(up_cl[0]);
        img[o..o + up.len()].copy_from_slice(&up);
        let upcase = Upcase::from_table(&up).unwrap();

        // Contenido de los ficheros y tamaño de los directorios (de las hojas a la raíz).
        let n = self.nodes.len();
        let mut clusters: Vec<Vec<u32>> = vec![Vec::new(); n];
        let set_len = |s: &Spec| -> u64 {
            let name_len = s.path.rsplit('/').next().unwrap().encode_utf16().count() as u64;
            32 * (2 + name_len.div_ceil(15))
        };
        let mut dir_bytes = vec![0u64; n];
        for i in (0..n).rev() {
            if self.nodes[i].spec.dir {
                let mut b: u64 = self.nodes[i]
                    .children
                    .iter()
                    .map(|&c| set_len(&self.nodes[c].spec))
                    .sum();
                if i == 0 {
                    b += 32 * 4;
                }
                dir_bytes[i] = (b + 32).div_ceil(cs).max(1) * cs;
            }
        }
        // Asignación en orden de inserción (la raíz primero).
        for i in 0..n {
            let s = &self.nodes[i].spec;
            let bytes = if s.dir {
                dir_bytes[i]
            } else {
                s.data.len() as u64
            };
            let count = bytes.div_ceil(cs);
            let frag = s.placement == Placement::Fragmented;
            let cl = take(count, frag, &mut alloc);
            if i == 0 || s.placement != Placement::Contiguous {
                chain(&mut fat, &cl);
            }
            if s.deleted {
                for &c in &cl {
                    alloc[c as usize] = false;
                }
            }
            if !s.dir {
                // Se escribe todo, también lo que hay tras `ValidDataLength`: el lector nunca
                // debe leerlo.
                for (k, &c) in cl.iter().enumerate() {
                    let a = k * cs as usize;
                    let b = ((k + 1) * cs as usize).min(s.data.len());
                    if a < b {
                        let o = cluster_off(c);
                        img[o..o + (b - a)].copy_from_slice(&s.data[a..b]);
                    }
                }
            }
            clusters[i] = cl;
        }
        // Entradas de los directorios.
        let mut files = BTreeMap::new();
        for i in 0..n {
            if !self.nodes[i].spec.dir {
                continue;
            }
            let mut entries: Vec<[u8; 32]> = Vec::new();
            if i == 0 {
                if let Some(l) = &self.label {
                    let mut e = [0u8; 32];
                    e[0] = 0x83;
                    let u: Vec<u16> = l.encode_utf16().collect();
                    e[1] = u.len() as u8;
                    for (k, x) in u.iter().enumerate() {
                        put16(&mut e, 2 + 2 * k, *x);
                    }
                    entries.push(e);
                }
                let mut e = [0u8; 32];
                e[0] = 0x81;
                put32(&mut e, 20, bitmap_cl[0]);
                put64(&mut e, 24, bitmap_len);
                entries.push(e);
                let mut e = [0u8; 32];
                e[0] = 0x82;
                put32(&mut e, 4, table_checksum(&up));
                put32(&mut e, 20, up_cl[0]);
                put64(&mut e, 24, up.len() as u64);
                entries.push(e);
                if let Some(gd) = self.guid {
                    let mut e = [0u8; 32];
                    e[0] = 0xA0;
                    e[6..22].copy_from_slice(&gd);
                    let c = set_checksum(&[e]);
                    put16(&mut e, 2, c);
                    entries.push(e);
                }
            }
            let mut set_offsets = Vec::new();
            for &c in &self.nodes[i].children {
                let s = &self.nodes[c].spec;
                let name: Vec<u16> = s.path.rsplit('/').next().unwrap().encode_utf16().collect();
                let name_entries = name.len().div_ceil(15);
                let mut set = vec![[0u8; 32]; 2 + name_entries];
                set[0][0] = 0x85;
                set[0][1] = (1 + name_entries) as u8;
                put16(&mut set[0], 4, if s.dir { 0x10 } else { 0x20 });
                for o in [8, 12, 16] {
                    put32(&mut set[0], o, TS);
                }
                set[0][20] = 50;
                set[0][21] = 50;
                for o in [22, 23, 24] {
                    set[0][o] = 0x80 | 8;
                }
                let st = &mut set[1];
                st[0] = 0xC0;
                let dl = if s.dir {
                    dir_bytes[c]
                } else {
                    s.data.len() as u64
                };
                let contiguous = s.placement == Placement::Contiguous;
                st[1] = 1 | if contiguous && dl > 0 { 2 } else { 0 };
                st[3] = name.len() as u8;
                put16(st, 4, upcase.name_hash(&name));
                put64(st, 8, s.valid_length.unwrap_or(dl));
                put32(st, 20, clusters[c].first().copied().unwrap_or(0));
                put64(st, 24, dl);
                for (k, chunk) in name.chunks(15).enumerate() {
                    let e = &mut set[2 + k];
                    e[0] = 0xC1;
                    for (j, u) in chunk.iter().enumerate() {
                        put16(e, 2 + 2 * j, *u);
                    }
                }
                let cs16 = set_checksum(&set);
                put16(&mut set[0], 2, cs16);
                if s.deleted {
                    for e in &mut set {
                        e[0] &= 0x7F;
                    }
                }
                set_offsets.push((c, entries.len()));
                entries.extend(set);
            }
            let base_cl = &clusters[i];
            let slot_off = |slot: usize| -> u64 {
                let b = slot as u64 * 32;
                let c = base_cl[(b / cs) as usize];
                cluster_off(c) as u64 + b % cs
            };
            for (k, e) in entries.iter().enumerate() {
                let o = slot_off(k) as usize;
                img[o..o + 32].copy_from_slice(e);
            }
            for (c, slot) in set_offsets {
                let s = &self.nodes[c].spec;
                files.insert(
                    s.path.clone(),
                    FileInfo {
                        clusters: clusters[c].clone(),
                        entry_offset: slot_off(slot),
                        deleted: s.deleted,
                    },
                );
            }
        }
        // FAT y bitmap.
        let fat_abs = (fat_offset * ss) as usize;
        for (k, v) in fat.iter().enumerate() {
            put32(&mut img, fat_abs + 4 * k, *v);
        }
        let bm_abs = cluster_off(bitmap_cl[0]);
        for c in 2..alloc.len() {
            if alloc[c] {
                img[bm_abs + (c - 2) / 8] |= 1 << ((c - 2) % 8);
            }
        }
        // Región de arranque y copia.
        let mut region = vec![0u8; 12 * ss as usize];
        let s = &mut region[..ss as usize];
        s[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        s[3..11].copy_from_slice(b"EXFAT   ");
        put64(s, 72, volume_length);
        put32(s, 80, fat_offset as u32);
        put32(s, 84, fat_length as u32);
        put32(s, 88, heap as u32);
        put32(s, 92, g.cluster_count);
        put32(s, 96, clusters[0][0]);
        put32(s, 100, 0x1234_5678);
        put16(s, 104, 0x0100);
        s[108] = g.sector_shift;
        s[109] = g.cluster_shift;
        s[110] = 1;
        s[111] = 0x80;
        s[112] = 0xFF;
        s[510] = 0x55;
        s[511] = 0xAA;
        let ssz = ss as usize;
        for k in 1..=8 {
            put32(&mut region, (k + 1) * ssz - 4, EXTENDED_SIGNATURE);
        }
        let sum = region_checksum(&region[..11 * ssz]);
        for w in region[11 * ssz..].chunks_mut(4) {
            w.copy_from_slice(&sum.to_le_bytes());
        }
        img[..12 * ssz].copy_from_slice(&region);
        img[12 * ssz..24 * ssz].copy_from_slice(&region);
        TestImage {
            bytes: img,
            geometry: g,
            fat_offset: fat_offset * ss,
            heap_offset: heap * ss,
            bitmap_offset: bm_abs as u64,
            root_clusters: clusters[0].clone(),
            files,
        }
    }
}

/// Rehace la suma de la región de arranque en `base` (tras modificar un campo en una prueba).
pub fn fix_region_checksum(img: &mut [u8], base: usize, ss: usize) {
    let sum = region_checksum(&img[base..base + 11 * ss]);
    for w in img[base + 11 * ss..base + 12 * ss].chunks_mut(4) {
        w.copy_from_slice(&sum.to_le_bytes());
    }
}

/// Contenido determinista de `n` bytes con semilla.
pub fn pattern_data(seed: u32, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 8) as u8
        })
        .collect()
}
