//! Generador de volúmenes FAT12/16/32 sintéticos para las pruebas (característica `test-support`).
//!
//! Se escribe aparte del lector y a partir de la especificación (fatgen103), sin reutilizar sus
//! tipos ni sus funciones: la disposición, la suma de los nombres largos, el empaquetado de FAT12 y
//! las fechas se calculan aquí de nuevo, para que un error del lector no se compense con el mismo
//! error en el generador. Produce imágenes en memoria con verdad conocida (clústeres de cada
//! fichero, posición de cada entrada) y permite dañarlas después.

/// Tipo de FAT que debe salir (se comprueba con el número de clústeres).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    F12,
    F16,
    F32,
}

/// Geometría pedida.
#[derive(Debug, Clone)]
pub struct Geometry {
    pub kind: Kind,
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub total_sectors: u32,
    pub num_fats: u32,
    /// Entradas de la raíz fija (FAT12/16).
    pub root_entries: u32,
    pub volume_id: u32,
}

impl Geometry {
    /// FAT12 de 1 MiB (512 B por sector, 1 por clúster: 2048 sectores).
    pub fn fat12() -> Geometry {
        Geometry {
            kind: Kind::F12,
            bytes_per_sector: 512,
            sectors_per_cluster: 1,
            total_sectors: 2048,
            num_fats: 2,
            root_entries: 224,
            volume_id: 0x1212_1212,
        }
    }

    /// FAT16 de 8 MiB (512 B por sector, 2 por clúster).
    pub fn fat16() -> Geometry {
        Geometry {
            kind: Kind::F16,
            bytes_per_sector: 512,
            sectors_per_cluster: 2,
            total_sectors: 16384,
            num_fats: 2,
            root_entries: 512,
            volume_id: 0x1616_1616,
        }
    }

    /// FAT32 de 34 MiB (512 B por sector, 1 por clúster: unos 69 000 clústeres).
    pub fn fat32() -> Geometry {
        Geometry {
            kind: Kind::F32,
            bytes_per_sector: 512,
            sectors_per_cluster: 1,
            total_sectors: 70_000,
            num_fats: 2,
            root_entries: 0,
            volume_id: 0x3232_3232,
        }
    }
}

const EOC32: u32 = 0x0FFF_FFFF;

/// Directorio del volumen en construcción.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirId(usize);

impl DirId {
    /// La raíz.
    pub const ROOT: DirId = DirId(0);
}

/// Lo que se sabe de un fichero o directorio creado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Made {
    pub dir: DirId,
    /// Índice de la entrada corta en su directorio (ranura).
    pub slot: usize,
    /// Número de entradas largas antes de la corta.
    pub long_slots: usize,
    pub clusters: Vec<u32>,
    pub size: u32,
}

#[derive(Debug, Clone)]
struct Dir {
    /// Clúster inicial (0 = raíz fija de FAT12/16).
    first: u32,
    clusters: Vec<u32>,
    entries: Vec<[u8; 32]>,
}

/// Volumen en construcción.
#[derive(Debug, Clone)]
pub struct Builder {
    pub geo: Geometry,
    reserved: u32,
    fat_sectors: u32,
    root_sectors: u32,
    clusters: u32,
    fat: Vec<u32>,
    data: Vec<u8>,
    dirs: Vec<Dir>,
    next: u32,
    /// Clústeres liberados por un borrado (siguen libres al terminar salvo que se reutilicen).
    freed: Vec<u32>,
}

/// Imagen terminada con su disposición.
#[derive(Debug, Clone)]
pub struct Image {
    pub bytes: Vec<u8>,
    pub geo: Geometry,
    pub reserved: u32,
    pub fat_sectors: u32,
    pub root_sectors: u32,
    pub clusters: u32,
    /// Byte de cada directorio donde empiezan sus entradas, por clúster (raíz fija: un tramo).
    dir_regions: Vec<Vec<(u64, usize)>>,
}

/// Suma del nombre largo calculada con rotación explícita (fatgen103).
fn checksum(short: &[u8; 11]) -> u8 {
    let mut s: u32 = 0;
    for &b in short {
        s = (((s & 1) << 7) | (s >> 1)) & 0xFF;
        s = (s + u32::from(b)) & 0xFF;
    }
    s as u8
}

/// Nombre corto de 11 bytes desde `NOMBRE.EXT` (ASCII, mayúsculas).
pub fn short11(name: &str) -> [u8; 11] {
    let mut r = [b' '; 11];
    let (base, ext) = match name.rfind('.') {
        Some(p) if p > 0 => (&name[..p], &name[p + 1..]),
        _ => (name, ""),
    };
    for (i, c) in base.bytes().take(8).enumerate() {
        r[i] = c.to_ascii_uppercase();
    }
    for (i, c) in ext.bytes().take(3).enumerate() {
        r[8 + i] = c.to_ascii_uppercase();
    }
    r
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Fecha y hora fijas de las entradas (2024-05-06 07:08:10).
pub const DATE: u16 = ((2024 - 1980) << 9) | (5 << 5) | 6;
pub const TIME: u16 = (7 << 11) | (8 << 5) | 5;

impl Builder {
    pub fn new(geo: Geometry) -> Builder {
        let bps = geo.bytes_per_sector;
        let (reserved, root_entries) = match geo.kind {
            Kind::F32 => (32, 0),
            _ => (1, geo.root_entries),
        };
        let root_sectors = (root_entries * 32).div_ceil(bps);
        let bits: u64 = match geo.kind {
            Kind::F12 => 12,
            Kind::F16 => 16,
            Kind::F32 => 32,
        };
        let mut fat_sectors = 1u32;
        let clusters = loop {
            let meta = reserved + geo.num_fats * fat_sectors + root_sectors;
            let clusters = (geo.total_sectors - meta) / geo.sectors_per_cluster;
            let need = ((u64::from(clusters) + 2) * bits)
                .div_ceil(8)
                .div_ceil(u64::from(bps));
            if need as u32 <= fat_sectors {
                break clusters;
            }
            fat_sectors = need as u32;
        };
        let ok = match geo.kind {
            Kind::F12 => clusters < 4085,
            Kind::F16 => (4085..65525).contains(&clusters),
            Kind::F32 => clusters >= 65525,
        };
        assert!(
            ok,
            "la geometría da {clusters} clústeres: no es {:?}",
            geo.kind
        );
        let cs = (geo.sectors_per_cluster * bps) as usize;
        let mut fat = vec![0u32; clusters as usize + 2];
        let media = 0xF8u32;
        let (f0, f1) = match geo.kind {
            Kind::F12 => (0xF00 | media, 0xFFF),
            Kind::F16 => (0xFF00 | media, 0xFFFF),
            Kind::F32 => (0x0FFF_FF00 | media, EOC32),
        };
        fat[0] = f0;
        fat[1] = f1;
        let mut b = Builder {
            geo,
            reserved,
            fat_sectors,
            root_sectors,
            clusters,
            fat,
            data: vec![0u8; clusters as usize * cs],
            dirs: Vec::new(),
            next: 2,
            freed: Vec::new(),
        };
        let root_first = if b.geo.kind == Kind::F32 {
            let c = b.take_free();
            b.set_eoc(c);
            c
        } else {
            0
        };
        b.dirs.push(Dir {
            first: root_first,
            clusters: if root_first != 0 {
                vec![root_first]
            } else {
                vec![]
            },
            entries: Vec::new(),
        });
        b
    }

    pub fn root(&self) -> DirId {
        DirId(0)
    }

    pub fn cluster_size(&self) -> usize {
        (self.geo.sectors_per_cluster * self.geo.bytes_per_sector) as usize
    }

    fn eoc(&self) -> u32 {
        match self.geo.kind {
            Kind::F12 => 0xFFF,
            Kind::F16 => 0xFFFF,
            Kind::F32 => EOC32,
        }
    }

    fn set_eoc(&mut self, c: u32) {
        self.fat[c as usize] = self.eoc();
    }

    /// Siguiente clúster libre desde el cursor.
    fn take_free(&mut self) -> u32 {
        while self.fat[self.next as usize] != 0 {
            self.next += 1;
        }
        let c = self.next;
        self.next += 1;
        c
    }

    /// `n` clústeres libres consecutivos desde el cursor.
    pub fn take_run(&mut self, n: usize) -> Vec<u32> {
        (0..n).map(|_| self.take_free()).collect()
    }

    /// Salta `n` clústeres libres (quedan libres: huecos para fragmentar).
    pub fn skip(&mut self, n: u32) {
        self.next += n;
    }

    /// Escribe la cadena `clusters` en la FAT.
    pub fn link(&mut self, clusters: &[u32]) {
        self.freed.retain(|c| !clusters.contains(c));
        for w in clusters.windows(2) {
            self.fat[w[0] as usize] = w[1];
        }
        if let Some(&l) = clusters.last() {
            self.set_eoc(l);
        }
    }

    /// Valor en bruto de una entrada de la FAT que se escribirá.
    pub fn set_fat(&mut self, c: u32, v: u32) {
        self.fat[c as usize] = v;
    }

    pub fn fat_value(&self, c: u32) -> u32 {
        self.fat[c as usize]
    }

    fn write_clusters(&mut self, clusters: &[u32], data: &[u8]) {
        let cs = self.cluster_size();
        for (i, &c) in clusters.iter().enumerate() {
            let from = i * cs;
            if from >= data.len() {
                break;
            }
            let to = (from + cs).min(data.len());
            let at = (c as usize - 2) * cs;
            self.data[at..at + (to - from)].copy_from_slice(&data[from..to]);
        }
    }

    /// Entradas largas (en orden de disco) para `long` con la suma de `short`.
    fn long_entries(long: &str, short: &[u8; 11]) -> Vec<[u8; 32]> {
        let units: Vec<u16> = long.encode_utf16().collect();
        let n = units.len().div_ceil(13);
        let sum = checksum(short);
        let pos = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        let mut out = Vec::new();
        for k in (1..=n).rev() {
            let mut e = [0u8; 32];
            e[0] = k as u8 | if k == n { 0x40 } else { 0 };
            e[11] = 0x0F;
            e[13] = sum;
            for (i, &p) in pos.iter().enumerate() {
                let j = (k - 1) * 13 + i;
                let u = match j.cmp(&units.len()) {
                    std::cmp::Ordering::Less => units[j],
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 0xFFFF,
                };
                put16(&mut e, p, u);
            }
            out.push(e);
        }
        out
    }

    fn short_entry(short: &[u8; 11], attr: u8, first: u32, size: u32) -> [u8; 32] {
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(short);
        e[11] = attr;
        e[13] = 100;
        put16(&mut e, 14, TIME);
        put16(&mut e, 16, DATE);
        put16(&mut e, 18, DATE);
        put16(&mut e, 20, (first >> 16) as u16);
        put16(&mut e, 22, TIME);
        put16(&mut e, 24, DATE);
        put16(&mut e, 26, first as u16);
        put32(&mut e, 28, size);
        e
    }

    fn push_entries(
        &mut self,
        dir: DirId,
        long: Option<&str>,
        short: [u8; 11],
        e: [u8; 32],
    ) -> (usize, usize) {
        let mut longs = match long {
            Some(l) => Self::long_entries(l, &short),
            None => Vec::new(),
        };
        let n = longs.len();
        let d = &mut self.dirs[dir.0];
        d.entries.append(&mut longs);
        d.entries.push(e);
        (d.entries.len() - 1, n)
    }

    /// Fichero con los clústeres indicados (encadenados en la FAT).
    pub fn file_at(
        &mut self,
        dir: DirId,
        long: Option<&str>,
        short: &str,
        data: &[u8],
        clusters: Vec<u32>,
    ) -> Made {
        let short = short11(short);
        self.link(&clusters);
        self.write_clusters(&clusters, data);
        let first = clusters.first().copied().unwrap_or(0);
        let e = Self::short_entry(&short, 0x20, first, data.len() as u32);
        let (slot, long_slots) = self.push_entries(dir, long, short, e);
        Made {
            dir,
            slot,
            long_slots,
            clusters,
            size: data.len() as u32,
        }
    }

    /// Fichero en clústeres consecutivos libres.
    pub fn file(&mut self, dir: DirId, long: Option<&str>, short: &str, data: &[u8]) -> Made {
        let n = data.len().div_ceil(self.cluster_size());
        let clusters = self.take_run(n);
        self.file_at(dir, long, short, data, clusters)
    }

    /// Subdirectorio (un clúster; más si hacen falta al terminar).
    pub fn mkdir(&mut self, parent: DirId, long: Option<&str>, short: &str) -> (DirId, Made) {
        let c = self.take_free();
        self.set_eoc(c);
        let parent_first = self.dirs[parent.0].first;
        let root32 = self.geo.kind == Kind::F32 && parent.0 == 0;
        let mut dot = Self::short_entry(b".          ", 0x10, c, 0);
        dot[11] = 0x10;
        let dotdot = Self::short_entry(
            b"..         ",
            0x10,
            if root32 { 0 } else { parent_first },
            0,
        );
        let id = DirId(self.dirs.len());
        self.dirs.push(Dir {
            first: c,
            clusters: vec![c],
            entries: vec![dot, dotdot],
        });
        let short = short11(short);
        let e = Self::short_entry(&short, 0x10, c, 0);
        let (slot, long_slots) = self.push_entries(parent, long, short, e);
        (
            id,
            Made {
                dir: parent,
                slot,
                long_slots,
                clusters: vec![c],
                size: 0,
            },
        )
    }

    /// Etiqueta de volumen en la raíz.
    pub fn label(&mut self, label: &str) {
        let mut raw = [b' '; 11];
        for (i, c) in label.bytes().take(11).enumerate() {
            raw[i] = c;
        }
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(&raw);
        e[11] = 0x08;
        self.dirs[0].entries.push(e);
    }

    /// Entrada en bruto al final de un directorio.
    pub fn raw_entry(&mut self, dir: DirId, e: [u8; 32]) -> usize {
        let d = &mut self.dirs[dir.0];
        d.entries.push(e);
        d.entries.len() - 1
    }

    /// Borra como lo haría un sistema: 0xE5 en la corta y en sus largas, cadena liberada.
    pub fn delete(&mut self, m: &Made) {
        let d = &mut self.dirs[m.dir.0];
        for s in m.slot - m.long_slots..=m.slot {
            d.entries[s][0] = 0xE5;
        }
        for &c in &m.clusters {
            self.fat[c as usize] = 0;
            self.freed.push(c);
        }
    }

    /// Entrada (en bruto) de un directorio para modificarla antes de terminar.
    pub fn entry_mut(&mut self, dir: DirId, slot: usize) -> &mut [u8; 32] {
        &mut self.dirs[dir.0].entries[slot]
    }

    /// Escribe la imagen.
    pub fn finish(mut self) -> Image {
        let bps = self.geo.bytes_per_sector as usize;
        let cs = self.cluster_size();
        // Clústeres que faltan para los directorios.
        for i in 0..self.dirs.len() {
            if self.dirs[i].first == 0 {
                let cap = self.root_sectors as usize * bps / 32;
                assert!(self.dirs[i].entries.len() <= cap, "raíz llena");
                continue;
            }
            let need = (self.dirs[i].entries.len() * 32).div_ceil(cs).max(1);
            while self.dirs[i].clusters.len() < need {
                let c = self.take_free();
                self.dirs[i].clusters.push(c);
            }
            let cl = self.dirs[i].clusters.clone();
            let deleted = cl.iter().any(|c| self.freed.contains(c));
            if deleted {
                for &c in &cl {
                    self.fat[c as usize] = 0;
                }
            } else {
                for w in cl.windows(2) {
                    self.fat[w[0] as usize] = w[1];
                }
                let last = *cl.last().expect("al menos un clúster");
                self.set_eoc(last);
            }
        }
        let total = self.geo.total_sectors as usize * bps;
        let mut img = vec![0u8; total];
        let boot = self.boot_sector();
        img[..512].copy_from_slice(&boot);
        if self.geo.kind == Kind::F32 {
            let fsinfo = self.fsinfo();
            img[bps..bps + 512].copy_from_slice(&fsinfo);
            img[6 * bps..6 * bps + 512].copy_from_slice(&boot);
            img[7 * bps..7 * bps + 512].copy_from_slice(&fsinfo);
        }
        let fat_bytes = self.fat_bytes();
        for k in 0..self.geo.num_fats as usize {
            let at = (self.reserved as usize + k * self.fat_sectors as usize) * bps;
            img[at..at + fat_bytes.len()].copy_from_slice(&fat_bytes);
        }
        let root_at =
            (self.reserved as usize + self.geo.num_fats as usize * self.fat_sectors as usize) * bps;
        let data_at = root_at + self.root_sectors as usize * bps;
        img[data_at..data_at + self.data.len()].copy_from_slice(&self.data);
        let mut regions = Vec::new();
        for d in &self.dirs {
            let mut reg = Vec::new();
            let bytes: Vec<u8> = d.entries.iter().flatten().copied().collect();
            if d.first == 0 {
                img[root_at..root_at + bytes.len()].copy_from_slice(&bytes);
                reg.push((root_at as u64, self.root_sectors as usize * bps));
            } else {
                for (i, &c) in d.clusters.iter().enumerate() {
                    let at = data_at + (c as usize - 2) * cs;
                    let from = (i * cs).min(bytes.len());
                    let to = ((i + 1) * cs).min(bytes.len());
                    img[at..at + (to - from)].copy_from_slice(&bytes[from..to]);
                    reg.push((at as u64, cs));
                }
            }
            regions.push(reg);
        }
        Image {
            bytes: img,
            geo: self.geo.clone(),
            reserved: self.reserved,
            fat_sectors: self.fat_sectors,
            root_sectors: self.root_sectors,
            clusters: self.clusters,
            dir_regions: regions,
        }
    }

    fn fat_bytes(&self) -> Vec<u8> {
        let n = self.fat_sectors as usize * self.geo.bytes_per_sector as usize;
        let mut out = vec![0u8; n];
        for (c, &v) in self.fat.iter().enumerate() {
            match self.geo.kind {
                Kind::F12 => {
                    let at = c * 3 / 2;
                    if c.is_multiple_of(2) {
                        out[at] = v as u8;
                        out[at + 1] = (out[at + 1] & 0xF0) | ((v >> 8) as u8 & 0x0F);
                    } else {
                        out[at] = (out[at] & 0x0F) | (((v & 0x0F) as u8) << 4);
                        out[at + 1] = (v >> 4) as u8;
                    }
                }
                Kind::F16 => put16(&mut out, c * 2, v as u16),
                Kind::F32 => put32(&mut out, c * 4, v),
            }
        }
        out
    }

    fn boot_sector(&self) -> [u8; 512] {
        let g = &self.geo;
        let mut s = [0u8; 512];
        s[0] = 0xEB;
        s[1] = if g.kind == Kind::F32 { 0x58 } else { 0x3C };
        s[2] = 0x90;
        s[3..11].copy_from_slice(b"MRTEST  ");
        put16(&mut s, 0x0B, g.bytes_per_sector as u16);
        s[0x0D] = g.sectors_per_cluster as u8;
        put16(&mut s, 0x0E, self.reserved as u16);
        s[0x10] = g.num_fats as u8;
        s[0x15] = 0xF8;
        put16(&mut s, 0x18, 32);
        put16(&mut s, 0x1A, 64);
        if g.kind == Kind::F32 {
            put32(&mut s, 0x20, g.total_sectors);
            put32(&mut s, 0x24, self.fat_sectors);
            put32(&mut s, 0x2C, self.dirs[0].first);
            put16(&mut s, 0x30, 1);
            put16(&mut s, 0x32, 6);
            s[0x40] = 0x80;
            s[0x42] = 0x29;
            put32(&mut s, 0x43, g.volume_id);
            s[0x47..0x52].copy_from_slice(b"NO NAME    ");
            s[0x52..0x5A].copy_from_slice(b"FAT32   ");
        } else {
            put16(&mut s, 0x11, g.root_entries as u16);
            if g.total_sectors < 0x10000 {
                put16(&mut s, 0x13, g.total_sectors as u16);
            } else {
                put32(&mut s, 0x20, g.total_sectors);
            }
            put16(&mut s, 0x16, self.fat_sectors as u16);
            s[0x24] = 0x80;
            s[0x26] = 0x29;
            put32(&mut s, 0x27, g.volume_id);
            s[0x2B..0x36].copy_from_slice(b"NO NAME    ");
            s[0x36..0x3E].copy_from_slice(if g.kind == Kind::F12 {
                b"FAT12   "
            } else {
                b"FAT16   "
            });
        }
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    fn fsinfo(&self) -> [u8; 512] {
        let mut s = [0u8; 512];
        put32(&mut s, 0, 0x4161_5252);
        put32(&mut s, 484, 0x6141_7272);
        let free = self.fat[2..].iter().filter(|&&v| v == 0).count() as u32;
        put32(&mut s, 488, free);
        put32(&mut s, 492, 0xFFFF_FFFF);
        put32(&mut s, 508, 0xAA55_0000);
        s
    }
}

impl Image {
    pub fn bytes_per_sector(&self) -> usize {
        self.geo.bytes_per_sector as usize
    }

    pub fn cluster_size(&self) -> usize {
        (self.geo.sectors_per_cluster * self.geo.bytes_per_sector) as usize
    }

    /// Byte del inicio de la copia `k` de la FAT.
    pub fn fat_offset(&self, k: u32) -> usize {
        (self.reserved + k * self.fat_sectors) as usize * self.bytes_per_sector()
    }

    /// Byte del clúster `c`.
    pub fn cluster_offset(&self, c: u32) -> usize {
        let data = (self.reserved + self.geo.num_fats * self.fat_sectors + self.root_sectors)
            as usize
            * self.bytes_per_sector();
        data + (c as usize - 2) * self.cluster_size()
    }

    /// Byte de la ranura `slot` del directorio `dir`.
    pub fn slot_offset(&self, dir: DirId, slot: usize) -> usize {
        let mut s = slot * 32;
        for &(at, len) in &self.dir_regions[dir.0] {
            if s < len {
                return at as usize + s;
            }
            s -= len;
        }
        panic!("ranura fuera del directorio");
    }

    /// LBA (sectores del tamaño de la imagen) que contiene el byte `at`.
    pub fn lba_of(&self, at: usize) -> u64 {
        (at / self.bytes_per_sector()) as u64
    }

    /// Escribe el valor en bruto `v` en la entrada `c` de la copia `k` de la FAT.
    pub fn set_fat(&mut self, k: u32, c: u32, v: u32) {
        let base = self.fat_offset(k);
        let b = &mut self.bytes;
        match self.geo.kind {
            Kind::F12 => {
                let at = base + c as usize * 3 / 2;
                if c.is_multiple_of(2) {
                    b[at] = v as u8;
                    b[at + 1] = (b[at + 1] & 0xF0) | ((v >> 8) as u8 & 0x0F);
                } else {
                    b[at] = (b[at] & 0x0F) | (((v & 0x0F) as u8) << 4);
                    b[at + 1] = (v >> 4) as u8;
                }
            }
            Kind::F16 => put16(b, base + c as usize * 2, v as u16),
            Kind::F32 => put32(b, base + c as usize * 4, v),
        }
    }
}

/// Contenido determinista de `n` bytes con semilla.
pub fn content(seed: u32, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(0x9E37_79B9);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}
