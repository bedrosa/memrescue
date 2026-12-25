//! Volúmenes Ext sintéticos para pruebas (característica `test-support`).
//!
//! Construye en memoria una imagen coherente con la documentación del núcleo: superbloque y sus
//! copias (`sparse_super`), descriptores de 32 o 64 bytes, mapas de bits, tablas de inodos,
//! directorios (lineales o con raíz de índice hash), ficheros con árbol de extents (en el inodo o
//! con un nivel de hojas) o con punteros directos, indirectos y doblemente indirectos, huecos,
//! enlaces simbólicos rápidos, diario jbd2 y sumas `metadata_csum`. Los borrados imitan a
//! `debugfs rm` (mapa intacto) o al núcleo Ext4 (`wipe`: tamaño y mapa a cero). Los bloques se
//! asignan con el primer libre, de modo que un fichero creado tras un borrado reutiliza sus
//! bloques.

use std::collections::HashMap;

use crate::crc::crc32c_raw;
use crate::group::desc_checksum;
use crate::superblock::{parse_superblock, SuperMode, Superblock};

/// Contenido determinista de prueba.
pub fn content(seed: u32, len: usize) -> Vec<u8> {
    let mut x = u64::from(seed).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Byte de la imagen `img` donde empieza el inodo `ino` (para dañarlo en las pruebas).
pub fn inode_offset(img: &[u8], ino: u32) -> usize {
    let sb = parse_superblock(&img[1024..2048], SuperMode::Tolerant).expect("superbloque");
    let g = (ino - 1) / sb.inodes_per_group;
    let at = sb.desc_offset(g, false).expect("descriptor") as usize;
    let table = u32::from_le_bytes(img[at + 8..at + 12].try_into().expect("4 bytes"));
    table as usize * sb.block_size as usize
        + ((ino - 1) % sb.inodes_per_group) as usize * usize::from(sb.inode_size)
}

/// Escribe `v` (little-endian) en el byte `at` de la imagen.
pub fn put32(img: &mut [u8], at: usize, v: u32) {
    img[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Opciones del volumen.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub block_size: u32,
    pub groups: u32,
    pub inodes_per_group: u32,
    pub inode_size: u16,
    pub extents: bool,
    pub bit64: bool,
    pub metadata_csum: bool,
    pub journal: bool,
    pub needs_recovery: bool,
}

impl Options {
    /// Ext2 con bloques de 1 KiB, dos grupos, inodos de 128 bytes y punteros indirectos.
    pub fn ext2() -> Self {
        Options {
            block_size: 1024,
            groups: 2,
            inodes_per_group: 128,
            inode_size: 128,
            extents: false,
            bit64: false,
            metadata_csum: false,
            journal: false,
            needs_recovery: false,
        }
    }

    /// Ext4 con bloques de 4 KiB, 64 bits, extents, sumas y diario.
    pub fn ext4() -> Self {
        Options {
            block_size: 4096,
            groups: 1,
            inodes_per_group: 256,
            inode_size: 256,
            extents: true,
            bit64: true,
            metadata_csum: true,
            journal: true,
            needs_recovery: false,
        }
    }
}

const UUID: [u8; 16] = *b"memrescue-ext-01";

#[derive(Debug, Clone)]
struct DEnt {
    name: Vec<u8>,
    ino: u32,
    ft: u8,
    deleted: bool,
}

#[derive(Debug, Clone, Default)]
struct DirData {
    /// Bloques lógicos con sus entradas (con índice, el 0 es la raíz: solo `.` y `..`).
    blocks: Vec<Vec<DEnt>>,
    physical: Vec<u64>,
    indexed: bool,
    written: bool,
}

#[derive(Debug, Clone)]
struct Ino {
    mode: u16,
    size: u64,
    links: u16,
    dtime: u32,
    flags: u32,
    iblock: [u8; 60],
    blocks512: u64,
    data: Vec<Option<u64>>,
    meta: Vec<u64>,
    /// Resto de los datos en línea (atributo `system.data` del área extendida).
    inline_tail: Option<Vec<u8>>,
}

impl Default for Ino {
    fn default() -> Self {
        Ino {
            mode: 0,
            size: 0,
            links: 0,
            dtime: 0,
            flags: 0,
            iblock: [0; 60],
            blocks512: 0,
            data: Vec::new(),
            meta: Vec::new(),
            inline_tail: None,
        }
    }
}

/// Constructor de volúmenes.
pub struct Builder {
    o: Options,
    fdb: u64,
    bpg: u64,
    img: Vec<u8>,
    used: Vec<bool>,
    inode_used: Vec<bool>,
    inodes: HashMap<u32, Ino>,
    dirs: HashMap<u32, DirData>,
    next_ino: u32,
    gdt_blocks: u64,
    inline_used: bool,
}

fn dirent_len(name_len: usize) -> usize {
    (8 + name_len).div_ceil(4) * 4
}

fn group_has_super(g: u32) -> bool {
    if g <= 1 {
        return true;
    }
    [3u32, 5, 7].iter().any(|&base| {
        let mut p = base;
        while p < g {
            p *= base;
        }
        p == g
    })
}

fn put_ent(b: &mut [u8], off: usize, ino: u32, rl: u16, name: &[u8], ft: u8) {
    b[off..off + 4].copy_from_slice(&ino.to_le_bytes());
    b[off + 4..off + 6].copy_from_slice(&rl.to_le_bytes());
    b[off + 6] = name.len() as u8;
    b[off + 7] = ft;
    b[off + 8..off + 8 + name.len()].copy_from_slice(name);
}

fn dot(ino: u32, name: &[u8]) -> DEnt {
    DEnt {
        name: name.to_vec(),
        ino,
        ft: 2,
        deleted: false,
    }
}

impl Builder {
    pub fn new(o: Options) -> Builder {
        let bs = u64::from(o.block_size);
        let fdb = u64::from(bs == 1024);
        let bpg = 8 * bs;
        let total = fdb + bpg * u64::from(o.groups);
        let desc = if o.bit64 { 64 } else { 32 };
        let gdt_blocks = (u64::from(o.groups) * desc).div_ceil(bs);
        let mut b = Builder {
            o,
            fdb,
            bpg,
            img: vec![0u8; (total * bs) as usize],
            used: vec![false; total as usize],
            inode_used: vec![false; (o.groups * o.inodes_per_group) as usize + 1],
            inodes: HashMap::new(),
            dirs: HashMap::new(),
            next_ino: 11,
            gdt_blocks,
            inline_used: false,
        };
        for blk in 0..fdb {
            b.used[blk as usize] = true;
        }
        for g in 0..o.groups {
            let (start, end) = b.meta_range(g);
            for blk in start..end {
                b.used[blk as usize] = true;
            }
        }
        for ino in 1..11 {
            b.inode_used[ino] = true;
        }
        b.inodes.insert(
            2,
            Ino {
                mode: 0o40755,
                links: 2,
                ..Ino::default()
            },
        );
        let blk = b.alloc();
        b.dirs.insert(
            2,
            DirData {
                blocks: vec![vec![dot(2, b"."), dot(2, b"..")]],
                physical: vec![blk],
                ..DirData::default()
            },
        );
        if o.journal {
            let n = 64usize;
            let data: Vec<Option<u64>> = (0..n).map(|_| Some(b.alloc())).collect();
            let jb = data[0].expect("asignado") as usize * bs as usize;
            for (off, v) in [
                (0usize, 0xC03B_3998u32),
                (4, 4),
                (0x0C, o.block_size),
                (0x10, n as u32),
                (0x14, 1),
                (0x18, 7),
                (0x1C, u32::from(o.needs_recovery)),
            ] {
                b.img[jb + off..jb + off + 4].copy_from_slice(&v.to_be_bytes());
            }
            let mut ino = Ino {
                mode: 0o100600,
                size: n as u64 * bs,
                links: 1,
                ..Ino::default()
            };
            b.map(&mut ino, data);
            b.inodes.insert(8, ino);
        }
        b
    }

    fn super_blocks(&self, g: u32) -> u64 {
        if group_has_super(g) {
            1 + self.gdt_blocks
        } else {
            0
        }
    }

    /// Bloques de metadatos del grupo `g`: `[inicio, fin)`.
    fn meta_range(&self, g: u32) -> (u64, u64) {
        let start = self.fdb + u64::from(g) * self.bpg;
        let itb = (u64::from(self.o.inodes_per_group) * u64::from(self.o.inode_size))
            .div_ceil(u64::from(self.o.block_size));
        (start, start + self.super_blocks(g) + 2 + itb)
    }

    /// Mapa de bits de bloques, de inodos y tabla de inodos del grupo `g`.
    fn bitmaps(&self, g: u32) -> (u64, u64, u64) {
        let s = self.fdb + u64::from(g) * self.bpg + self.super_blocks(g);
        (s, s + 1, s + 2)
    }

    /// Primer bloque libre.
    fn alloc(&mut self) -> u64 {
        let i = self
            .used
            .iter()
            .position(|u| !u)
            .expect("volumen de prueba lleno");
        self.used[i] = true;
        i as u64
    }

    fn alloc_ino(&mut self) -> u32 {
        let ino = self.next_ino;
        self.next_ino += 1;
        self.inode_used[ino as usize] = true;
        ino
    }

    pub fn block_size(&self) -> usize {
        self.o.block_size as usize
    }

    pub fn root(&self) -> u32 {
        2
    }

    fn add_entry(&mut self, parent: u32, name: &[u8], ino: u32, ft: u8) {
        let bs = self.o.block_size as usize;
        let room = bs - if self.o.metadata_csum { 12 } else { 0 };
        let need = dirent_len(name.len());
        let full = {
            let d = &self.dirs[&parent];
            let last = d.blocks.last().expect("bloque");
            let used: usize = last.iter().map(|e| dirent_len(e.name.len())).sum();
            (d.indexed && d.blocks.len() == 1) || used + need > room
        };
        if full {
            let blk = self.alloc();
            let d = self.dirs.get_mut(&parent).expect("directorio");
            d.blocks.push(Vec::new());
            d.physical.push(blk);
        }
        let d = self.dirs.get_mut(&parent).expect("directorio");
        d.blocks.last_mut().expect("bloque").push(DEnt {
            name: name.to_vec(),
            ino,
            ft,
            deleted: false,
        });
    }

    fn new_dir(&mut self, parent: u32, name: &str, indexed: bool) -> u32 {
        let ino = self.alloc_ino();
        let blk = self.alloc();
        self.dirs.insert(
            ino,
            DirData {
                blocks: vec![vec![dot(ino, b"."), dot(parent, b"..")]],
                physical: vec![blk],
                indexed,
                written: false,
            },
        );
        self.inodes.insert(
            ino,
            Ino {
                mode: 0o40755,
                links: 2,
                flags: if indexed {
                    crate::inode::flags::INDEX
                } else {
                    0
                },
                ..Ino::default()
            },
        );
        self.add_entry(parent, name.as_bytes(), ino, 2);
        if let Some(p) = self.inodes.get_mut(&parent) {
            p.links += 1;
        }
        ino
    }

    /// Directorio lineal.
    pub fn mkdir(&mut self, parent: u32, name: &str) -> u32 {
        self.new_dir(parent, name, false)
    }

    /// Directorio con raíz de índice hash (las entradas van a los bloques 1 y siguientes).
    pub fn mkdir_indexed(&mut self, parent: u32, name: &str) -> u32 {
        self.new_dir(parent, name, true)
    }

    /// Escribe el mapa de bloques `data` (lógico → físico) en el inodo.
    fn map(&mut self, ino: &mut Ino, data: Vec<Option<u64>>) {
        let bs = u64::from(self.o.block_size);
        let mut meta = Vec::new();
        let mut iblock = [0u8; 60];
        if self.o.extents {
            ino.flags |= crate::inode::flags::EXTENTS;
            let mut runs: Vec<(u32, u64, u16)> = Vec::new();
            for (l, p) in data.iter().enumerate() {
                let Some(p) = *p else { continue };
                if let Some(last) = runs.last_mut() {
                    if u64::from(last.0) + u64::from(last.2) == l as u64
                        && last.1 + u64::from(last.2) == p
                        && last.2 < 32768
                    {
                        last.2 += 1;
                        continue;
                    }
                }
                runs.push((l as u32, p, 1));
            }
            let hdr = |b: &mut [u8], entries: u16, max: u16, depth: u16| {
                b[0..2].copy_from_slice(&0xF30Au16.to_le_bytes());
                b[2..4].copy_from_slice(&entries.to_le_bytes());
                b[4..6].copy_from_slice(&max.to_le_bytes());
                b[6..8].copy_from_slice(&depth.to_le_bytes());
            };
            let leaf = |b: &mut [u8], i: usize, r: (u32, u64, u16)| {
                let o = 12 + 12 * i;
                b[o..o + 4].copy_from_slice(&r.0.to_le_bytes());
                b[o + 4..o + 6].copy_from_slice(&r.2.to_le_bytes());
                b[o + 6..o + 8].copy_from_slice(&((r.1 >> 32) as u16).to_le_bytes());
                b[o + 8..o + 12].copy_from_slice(&(r.1 as u32).to_le_bytes());
            };
            if runs.len() <= 4 {
                hdr(&mut iblock, runs.len() as u16, 4, 0);
                for (i, r) in runs.iter().enumerate() {
                    leaf(&mut iblock, i, *r);
                }
            } else {
                let per = ((bs - 12) / 12) as usize;
                let chunks: Vec<Vec<(u32, u64, u16)>> =
                    runs.chunks(per).map(<[_]>::to_vec).collect();
                assert!(chunks.len() <= 4, "árbol de prueba demasiado grande");
                hdr(&mut iblock, chunks.len() as u16, 4, 1);
                for (i, c) in chunks.iter().enumerate() {
                    let blk = self.alloc();
                    meta.push(blk);
                    let o = 12 + 12 * i;
                    iblock[o..o + 4].copy_from_slice(&c[0].0.to_le_bytes());
                    iblock[o + 4..o + 8].copy_from_slice(&(blk as u32).to_le_bytes());
                    iblock[o + 8..o + 10].copy_from_slice(&((blk >> 32) as u16).to_le_bytes());
                    let at = (blk * bs) as usize;
                    let node = &mut self.img[at..at + bs as usize];
                    node.fill(0);
                    hdr(node, c.len() as u16, per as u16, 0);
                    for (k, r) in c.iter().enumerate() {
                        leaf(node, k, *r);
                    }
                }
            }
        } else {
            let per = (bs / 4) as usize;
            let put = |b: &mut [u8], i: usize, v: u64| {
                b[4 * i..4 * i + 4].copy_from_slice(&(v as u32).to_le_bytes())
            };
            for (l, p) in data.iter().enumerate().take(12) {
                put(&mut iblock, l, p.unwrap_or(0));
            }
            if data.len() > 12 {
                let end = data.len().min(12 + per);
                let blk = self.indirect_block(&data[12..end], 1, per, &mut meta);
                put(&mut iblock, 12, blk);
            }
            if data.len() > 12 + per {
                let blk = self.indirect_block(&data[12 + per..], 2, per, &mut meta);
                put(&mut iblock, 13, blk);
            }
            assert!(
                data.len() <= 12 + per + per * per,
                "fichero de prueba demasiado grande"
            );
        }
        let data_blocks = data.iter().filter(|p| p.is_some()).count() as u64;
        ino.iblock = iblock;
        ino.blocks512 = (data_blocks + meta.len() as u64) * (bs / 512);
        ino.data = data;
        ino.meta = meta;
    }

    fn indirect_block(
        &mut self,
        data: &[Option<u64>],
        level: u32,
        per: usize,
        meta: &mut Vec<u64>,
    ) -> u64 {
        let span = if level == 1 { 1 } else { per };
        if data.iter().all(Option::is_none) {
            return 0;
        }
        let blk = self.alloc();
        meta.push(blk);
        let bs = self.o.block_size as usize;
        let mut buf = vec![0u8; bs];
        for (i, c) in data.chunks(span).enumerate().take(per) {
            let v = if level == 1 {
                c[0].unwrap_or(0)
            } else {
                self.indirect_block(c, 1, per, meta)
            };
            buf[4 * i..4 * i + 4].copy_from_slice(&(v as u32).to_le_bytes());
        }
        let at = blk as usize * bs;
        self.img[at..at + bs].copy_from_slice(&buf);
        blk
    }

    fn create(&mut self, parent: u32, name: &str, data: &[u8], holes: &[u64], gap: bool) -> u32 {
        let ino = self.alloc_ino();
        let bs = self.o.block_size as usize;
        let mut blocks = Vec::new();
        let mut gaps = Vec::new();
        for (l, chunk) in data.chunks(bs).enumerate() {
            if holes.contains(&(l as u64)) {
                blocks.push(None);
                continue;
            }
            let p = self.alloc();
            if gap {
                gaps.push(self.alloc());
            }
            let at = p as usize * bs;
            self.img[at..at + chunk.len()].copy_from_slice(chunk);
            blocks.push(Some(p));
        }
        for g in gaps {
            self.used[g as usize] = false;
        }
        let mut i = Ino {
            mode: 0o100644,
            size: data.len() as u64,
            links: 1,
            ..Ino::default()
        };
        self.map(&mut i, blocks);
        self.inodes.insert(ino, i);
        self.add_entry(parent, name.as_bytes(), ino, 1);
        ino
    }

    /// Fichero regular contiguo.
    pub fn file(&mut self, parent: u32, name: &str, data: &[u8]) -> u32 {
        self.create(parent, name, data, &[], false)
    }

    /// Fichero con huecos en los bloques lógicos `holes` (el contenido debe ser cero en ellos).
    pub fn sparse_file(&mut self, parent: u32, name: &str, data: &[u8], holes: &[u64]) -> u32 {
        self.create(parent, name, data, holes, false)
    }

    /// Fichero fragmentado: un bloque libre entre cada dos de datos.
    pub fn fragmented_file(&mut self, parent: u32, name: &str, data: &[u8]) -> u32 {
        self.create(parent, name, data, &[], true)
    }

    /// Fichero con los datos en línea (`inline_data`): 60 bytes en `i_block` y el resto en el
    /// atributo `system.data` del inodo (necesita inodos de más de 128 bytes).
    pub fn inline_file(&mut self, parent: u32, name: &str, data: &[u8]) -> u32 {
        let room = usize::from(self.o.inode_size).saturating_sub(128 + 32 + 4 + 20 + 4);
        assert!(data.len() <= 60 + room);
        self.inline_used = true;
        let ino = self.alloc_ino();
        let mut i = Ino {
            mode: 0o100644,
            size: data.len() as u64,
            links: 1,
            flags: 0x1000_0000,
            inline_tail: Some(data.get(60..).unwrap_or(&[]).to_vec()),
            ..Ino::default()
        };
        let head = data.len().min(60);
        i.iblock[..head].copy_from_slice(&data[..head]);
        self.inodes.insert(ino, i);
        self.add_entry(parent, name.as_bytes(), ino, 1);
        ino
    }

    /// Enlace simbólico rápido (destino de menos de 60 bytes).
    pub fn symlink(&mut self, parent: u32, name: &str, target: &str) -> u32 {
        assert!(target.len() < 60);
        let ino = self.alloc_ino();
        let mut i = Ino {
            mode: 0o120777,
            size: target.len() as u64,
            links: 1,
            ..Ino::default()
        };
        i.iblock[..target.len()].copy_from_slice(target.as_bytes());
        self.inodes.insert(ino, i);
        self.add_entry(parent, name.as_bytes(), ino, 7);
        ino
    }

    /// Escribe los bloques del directorio `ino` y su mapa (una vez).
    fn materialize(&mut self, ino: u32) {
        let Some(d) = self.dirs.get(&ino).cloned() else {
            return;
        };
        if d.written {
            return;
        }
        let bs = self.o.block_size as usize;
        let mut blocks = Vec::new();
        for (k, ents) in d.blocks.iter().enumerate() {
            if d.indexed && k == 0 {
                let mut b0 = vec![0u8; bs];
                put_ent(&mut b0, 0, ents[0].ino, 12, b".", 2);
                put_ent(&mut b0, 12, ents[1].ino, (bs - 12) as u16, b"..", 2);
                b0[0x1C] = 1;
                b0[0x1D] = 8;
                let limit = ((bs - 0x20) / 8) as u16;
                b0[0x20..0x22].copy_from_slice(&limit.to_le_bytes());
                b0[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
                b0[0x24..0x28].copy_from_slice(&1u32.to_le_bytes());
                blocks.push(b0);
            } else {
                blocks.push(self.dir_block(ents, ino));
            }
        }
        for (k, data) in blocks.iter().enumerate() {
            let at = d.physical[k] as usize * bs;
            self.img[at..at + bs].copy_from_slice(data);
        }
        let mut i = self.inodes.remove(&ino).expect("inodo del directorio");
        i.size = (blocks.len() * bs) as u64;
        self.map(&mut i, d.physical.iter().map(|p| Some(*p)).collect());
        self.inodes.insert(ino, i);
        self.dirs.get_mut(&ino).expect("directorio").written = true;
    }

    /// Borra la entrada `name` de `parent` y libera su inodo y sus bloques. Con `wipe`, como el
    /// núcleo Ext4: tamaño y mapa a cero; sin él, como `debugfs rm`: mapa intacto.
    pub fn delete(&mut self, parent: u32, name: &str, wipe: bool) {
        let d = self.dirs.get_mut(&parent).expect("directorio");
        let e = d
            .blocks
            .iter_mut()
            .flatten()
            .find(|e| !e.deleted && e.name == name.as_bytes())
            .expect("entrada");
        e.deleted = true;
        let ino = e.ino;
        self.materialize(ino);
        self.inode_used[ino as usize] = false;
        let extents = self.o.extents;
        let i = self.inodes.get_mut(&ino).expect("inodo");
        i.dtime = 1_700_100_000;
        i.links = 0;
        let blocks: Vec<u64> = i
            .data
            .iter()
            .flatten()
            .copied()
            .chain(i.meta.clone())
            .collect();
        if wipe {
            i.size = 0;
            i.blocks512 = 0;
            i.iblock = [0; 60];
            if extents && i.flags & crate::inode::flags::EXTENTS != 0 {
                i.iblock[0..2].copy_from_slice(&0xF30Au16.to_le_bytes());
                i.iblock[4..6].copy_from_slice(&4u16.to_le_bytes());
            }
        }
        for b in blocks {
            self.used[b as usize] = false;
        }
    }

    /// Quita del directorio la entrada borrada `name` (como si otra entrada la hubiera pisado): su
    /// inodo queda sin nombre.
    pub fn drop_deleted_entry(&mut self, parent: u32, name: &str) {
        let d = self.dirs.get_mut(&parent).expect("directorio");
        for b in &mut d.blocks {
            b.retain(|e| !(e.deleted && e.name == name.as_bytes()));
        }
    }

    /// Superbloque interpretado (para las sumas).
    fn sb(&self) -> Superblock {
        parse_superblock(&self.superblock(0), SuperMode::Tolerant).expect("superbloque de prueba")
    }

    /// Imagen final.
    pub fn finish(mut self) -> Vec<u8> {
        let o = self.o;
        let bs = o.block_size as usize;
        let mut dirs: Vec<u32> = self.dirs.keys().copied().collect();
        dirs.sort_unstable();
        for d in dirs {
            self.materialize(d);
        }
        let sb = self.sb();
        let isz = usize::from(o.inode_size);
        let mut inos: Vec<(u32, Ino)> = self.inodes.iter().map(|(k, v)| (*k, v.clone())).collect();
        inos.sort_unstable_by_key(|x| x.0);
        for (n, i) in &inos {
            let raw = self.inode_bytes(*n, i, &sb);
            let g = (n - 1) / o.inodes_per_group;
            let k = (n - 1) % o.inodes_per_group;
            let (_, _, it) = self.bitmaps(g);
            let at = it as usize * bs + k as usize * isz;
            self.img[at..at + isz].copy_from_slice(&raw);
            // Sumas de los nodos de extents.
            if o.metadata_csum && o.extents {
                let seed = crc32c_raw(crc32c_raw(sb.csum_seed, &n.to_le_bytes()), &n.to_le_bytes());
                for m in &i.meta {
                    let at = *m as usize * bs;
                    let max = usize::from(u16::from_le_bytes([self.img[at + 4], self.img[at + 5]]));
                    let tail = 12 + 12 * max;
                    let c = crc32c_raw(seed, &self.img[at..at + tail]);
                    self.img[at + tail..at + tail + 4].copy_from_slice(&c.to_le_bytes());
                }
            }
        }
        let desc = if o.bit64 { 64 } else { 32 };
        let mut gdt = vec![0u8; self.gdt_blocks as usize * bs];
        for g in 0..o.groups {
            let (bb, ib, it) = self.bitmaps(g);
            let start = self.fdb + u64::from(g) * self.bpg;
            let mut bmap = vec![0u8; bs];
            let mut free_b = 0u32;
            for k in 0..self.bpg {
                if self.used[(start + k) as usize] {
                    bmap[(k / 8) as usize] |= 1 << (k % 8);
                } else {
                    free_b += 1;
                }
            }
            let mut imap = vec![0u8; bs];
            let mut free_i = 0u32;
            for k in 0..o.inodes_per_group as usize {
                let n = g as usize * o.inodes_per_group as usize + k + 1;
                if self.inode_used[n] {
                    imap[k / 8] |= 1 << (k % 8);
                } else {
                    free_i += 1;
                }
            }
            for k in o.inodes_per_group as usize..bs * 8 {
                imap[k / 8] |= 1 << (k % 8);
            }
            self.img[bb as usize * bs..(bb as usize + 1) * bs].copy_from_slice(&bmap);
            self.img[ib as usize * bs..(ib as usize + 1) * bs].copy_from_slice(&imap);
            let d = &mut gdt[g as usize * desc..(g as usize + 1) * desc];
            d[0..4].copy_from_slice(&(bb as u32).to_le_bytes());
            d[4..8].copy_from_slice(&(ib as u32).to_le_bytes());
            d[8..12].copy_from_slice(&(it as u32).to_le_bytes());
            d[0x0C..0x0E].copy_from_slice(&(free_b as u16).to_le_bytes());
            d[0x0E..0x10].copy_from_slice(&(free_i as u16).to_le_bytes());
            if let Some(c) = desc_checksum(&sb, g, d) {
                d[0x1E..0x20].copy_from_slice(&c.to_le_bytes());
            }
        }
        for g in 0..o.groups {
            if !group_has_super(g) {
                continue;
            }
            let start = self.fdb + u64::from(g) * self.bpg;
            let sbr = self.superblock(g as u16);
            let at = if g == 0 { 1024 } else { start as usize * bs };
            self.img[at..at + 1024].copy_from_slice(&sbr);
            let gat = (start as usize + 1) * bs;
            self.img[gat..gat + gdt.len()].copy_from_slice(&gdt);
        }
        self.img
    }

    fn dir_block(&self, ents: &[DEnt], dir_ino: u32) -> Vec<u8> {
        let o = self.o;
        let bs = o.block_size as usize;
        let room = bs - if o.metadata_csum { 12 } else { 0 };
        let mut b = vec![0u8; bs];
        if ents.is_empty() {
            b[4..6].copy_from_slice(&(room as u16).to_le_bytes());
        }
        let mut pos = Vec::new();
        let mut off = 0;
        for e in ents {
            pos.push(off);
            off += dirent_len(e.name.len());
        }
        for (k, e) in ents.iter().enumerate() {
            // Hasta la siguiente entrada viva (o el final).
            let next_live = ents
                .iter()
                .enumerate()
                .skip(k + 1)
                .find(|(_, x)| !x.deleted)
                .map_or(room, |(j, _)| pos[j]);
            let rl = (next_live - pos[k]) as u16;
            let ino = if e.deleted && k == 0 { 0 } else { e.ino };
            put_ent(&mut b, pos[k], ino, rl, &e.name, e.ft);
        }
        if o.metadata_csum {
            let t = bs - 12;
            b[t + 4..t + 6].copy_from_slice(&12u16.to_le_bytes());
            b[t + 7] = 0xDE;
            let sb = self.sb();
            let seed = crc32c_raw(
                crc32c_raw(sb.csum_seed, &dir_ino.to_le_bytes()),
                &dir_ino.to_le_bytes(),
            );
            let c = crc32c_raw(seed, &b[..t]);
            b[t + 8..t + 12].copy_from_slice(&c.to_le_bytes());
        }
        b
    }

    fn superblock(&self, group: u16) -> Vec<u8> {
        let o = self.o;
        let mut b = vec![0u8; 1024];
        fn p32(b: &mut [u8], at: usize, v: u32) {
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        fn p16(b: &mut [u8], at: usize, v: u16) {
            b[at..at + 2].copy_from_slice(&v.to_le_bytes());
        }
        let blocks = self.fdb + self.bpg * u64::from(o.groups);
        p32(&mut b, 0x00, o.groups * o.inodes_per_group);
        p32(&mut b, 0x04, blocks as u32);
        p32(
            &mut b,
            0x0C,
            self.used.iter().filter(|u| !**u).count() as u32,
        );
        p32(
            &mut b,
            0x10,
            self.inode_used.iter().skip(1).filter(|u| !**u).count() as u32,
        );
        p32(&mut b, 0x14, self.fdb as u32);
        let log = o.block_size.trailing_zeros() - 10;
        p32(&mut b, 0x18, log);
        p32(&mut b, 0x1C, log);
        p32(&mut b, 0x20, self.bpg as u32);
        p32(&mut b, 0x24, self.bpg as u32);
        p32(&mut b, 0x28, o.inodes_per_group);
        p32(&mut b, 0x30, 1_700_000_000);
        p16(&mut b, 0x38, 0xEF53);
        p16(&mut b, 0x3A, 1);
        p16(&mut b, 0x3C, 1);
        p32(&mut b, 0x4C, 1);
        p32(&mut b, 0x54, 11);
        p16(&mut b, 0x58, o.inode_size);
        p16(&mut b, 0x5A, group);
        let mut compat = 0x8u32;
        if o.journal {
            compat |= 0x4;
        }
        if self.dirs.values().any(|d| d.indexed) {
            compat |= 0x20;
        }
        let mut inc = 0x2u32;
        if o.extents {
            inc |= 0x40;
        }
        if o.bit64 {
            inc |= 0x80;
        }
        if o.needs_recovery {
            inc |= 0x4;
        }
        if self.inline_used {
            inc |= 0x8000;
        }
        let mut ro = 0x1u32 | 0x2;
        if o.metadata_csum {
            ro |= 0x400;
        }
        if o.inode_size > 128 {
            ro |= 0x40;
        }
        p32(&mut b, 0x5C, compat);
        p32(&mut b, 0x60, inc);
        p32(&mut b, 0x64, ro);
        b[0x68..0x78].copy_from_slice(&UUID);
        b[0x78..0x81].copy_from_slice(b"MEMRESCUE");
        if o.journal {
            p32(&mut b, 0xE0, 8);
        }
        if o.bit64 {
            p16(&mut b, 0xFE, 64);
        }
        if o.inode_size > 128 {
            p16(&mut b, 0x15C, 32);
            p16(&mut b, 0x15E, 32);
        }
        if o.metadata_csum {
            b[0x175] = 1;
            let c = crc32c_raw(!0, &b[..0x3FC]);
            p32(&mut b, 0x3FC, c);
        }
        b
    }

    fn inode_bytes(&self, n: u32, i: &Ino, sb: &Superblock) -> Vec<u8> {
        let isz = usize::from(self.o.inode_size);
        let mut b = vec![0u8; isz];
        fn p32(b: &mut [u8], at: usize, v: u32) {
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        fn p16(b: &mut [u8], at: usize, v: u16) {
            b[at..at + 2].copy_from_slice(&v.to_le_bytes());
        }
        p16(&mut b, 0x00, i.mode);
        p32(&mut b, 0x04, i.size as u32);
        let t = 1_700_000_000 + n;
        p32(&mut b, 0x08, t);
        p32(&mut b, 0x0C, t);
        p32(&mut b, 0x10, t);
        p32(&mut b, 0x14, i.dtime);
        p16(&mut b, 0x1A, i.links);
        p32(&mut b, 0x1C, i.blocks512 as u32);
        p32(&mut b, 0x20, i.flags);
        b[0x28..0x64].copy_from_slice(&i.iblock);
        p32(&mut b, 0x64, n);
        p32(&mut b, 0x6C, (i.size >> 32) as u32);
        if isz > 128 {
            p16(&mut b, 0x80, 32);
            p32(&mut b, 0x88, 123 << 2);
            p32(&mut b, 0x90, t - 10);
            if let Some(tail) = &i.inline_tail {
                // Cabecera, una entrada `system.data` (índice 7, nombre «data») y el valor al final.
                let base = 128 + 32 + 4;
                p32(&mut b, base - 4, 0xEA02_0000);
                let voff = (isz - base - tail.len()) / 4 * 4;
                b[base] = 4;
                b[base + 1] = 7;
                p16(&mut b, base + 2, voff as u16);
                p32(&mut b, base + 8, tail.len() as u32);
                b[base + 16..base + 20].copy_from_slice(b"data");
                b[base + voff..base + voff + tail.len()].copy_from_slice(tail);
            }
        }
        if self.o.metadata_csum {
            let mut c = crc32c_raw(sb.csum_seed, &n.to_le_bytes());
            c = crc32c_raw(c, &n.to_le_bytes());
            c = crc32c_raw(c, &b);
            p16(&mut b, 0x7C, (c & 0xFFFF) as u16);
            if isz > 128 {
                p16(&mut b, 0x82, (c >> 16) as u16);
            }
        }
        b
    }
}
