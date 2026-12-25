//! Registros del catálogo (TN1150, «Catalog File»): claves, carpetas, ficheros e hilos, enlaces
//! duros (`hlnk`/`hfs+` y `fdrp`/`MACS`) y simbólicos (`slnk`/`rhap`).

use std::cmp::Ordering;

use crate::header::ForkData;
use crate::read::{be16, be32};
use crate::time::HfsTime;
use crate::unicode::display_name;

/// Padre de la raíz.
pub const ROOT_PARENT_ID: u32 = 1;
/// Carpeta raíz.
pub const ROOT_ID: u32 = 2;
/// Fichero de bloques defectuosos (sus tramos están en el árbol de extents).
pub const BAD_BLOCKS_ID: u32 = 5;
/// Primer identificador de usuario.
pub const FIRST_USER_ID: u32 = 16;

pub const FOLDER_RECORD: i16 = 1;
pub const FILE_RECORD: i16 = 2;
pub const FOLDER_THREAD: i16 = 3;
pub const FILE_THREAD: i16 = 4;

/// Tamaños de los registros.
pub const FOLDER_SIZE: usize = 88;
pub const FILE_SIZE: usize = 248;

/// Tipos y creadores de los enlaces (TN1150, «Hard Links» y «Symbolic Links»).
pub const HARD_LINK_TYPE: u32 = u32::from_be_bytes(*b"hlnk");
pub const HARD_LINK_CREATOR: u32 = u32::from_be_bytes(*b"hfs+");
pub const DIR_LINK_TYPE: u32 = u32::from_be_bytes(*b"fdrp");
pub const DIR_LINK_CREATOR: u32 = u32::from_be_bytes(*b"MACS");
pub const SYMLINK_TYPE: u32 = u32::from_be_bytes(*b"slnk");
pub const SYMLINK_CREATOR: u32 = u32::from_be_bytes(*b"rhap");

/// Bit `UF_COMPRESSED` de `ownerFlags` (decmpfs).
pub const UF_COMPRESSED: u8 = 0x20;
/// `kHFSHasAttributesBit`.
pub const HAS_ATTRIBUTES: u16 = 0x0004;

/// Nombre de la carpeta privada de los enlaces duros de fichero: cuatro U+0000 y «HFS+ Private
/// Data».
pub fn private_data_name() -> Vec<u16> {
    let mut v = vec![0u16; 4];
    v.extend("HFS+ Private Data".encode_utf16());
    v
}

/// Nombre de la carpeta privada de los enlaces duros de directorio.
pub fn private_dir_name() -> Vec<u16> {
    ".HFS+ Private Directory Data\r".encode_utf16().collect()
}

/// Clave del catálogo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogKey {
    pub parent_id: u32,
    pub name: Vec<u16>,
}

/// Interpreta una clave (con su campo de longitud). `None` si no es coherente.
pub fn parse_key(k: &[u8]) -> Option<CatalogKey> {
    if k.len() < 8 {
        return None;
    }
    let key_len = usize::from(be16(k, 0));
    let n = usize::from(be16(k, 6));
    if key_len < 6 || n > 255 || 6 + 2 * n > key_len || k.len() < 2 + key_len {
        return None;
    }
    Some(CatalogKey {
        parent_id: be32(k, 2),
        name: (0..n).map(|i| be16(k, 8 + 2 * i)).collect(),
    })
}

/// Compara el padre de una clave con `parent` (los nombres no intervienen).
pub fn cmp_parent(k: &[u8], parent: u32) -> Option<Ordering> {
    if k.len() < 6 || be16(k, 0) < 6 {
        return None;
    }
    Some(be32(k, 2).cmp(&parent))
}

/// Tipo de entrada.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    Folder,
    File,
}

/// Permisos BSD (`HFSPlusBSDInfo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BsdInfo {
    pub owner_id: u32,
    pub group_id: u32,
    pub admin_flags: u8,
    pub owner_flags: u8,
    pub file_mode: u16,
    /// `iNodeNum` en los enlaces duros, `linkCount` en los nodos indirectos, `rawDevice`.
    pub special: u32,
}

impl BsdInfo {
    fn parse(b: &[u8], at: usize) -> BsdInfo {
        BsdInfo {
            owner_id: be32(b, at),
            group_id: be32(b, at + 4),
            admin_flags: b[at + 8],
            owner_flags: b[at + 9],
            file_mode: be16(b, at + 10),
            special: be32(b, at + 12),
        }
    }
}

/// Enlace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    None,
    /// Enlace duro de fichero al nodo indirecto `iNode<inode>`.
    Hard {
        inode: u32,
    },
    /// Enlace duro de directorio a `dir_<inode>`.
    Directory {
        inode: u32,
    },
    /// Enlace simbólico (el destino es el contenido del fork de datos).
    Symbolic,
}

/// De dónde sale un registro borrado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordOrigin {
    /// Nodo libre del catálogo (según el mapa de nodos).
    FreeNode,
    /// Espacio sin usar de un nodo hoja en uso (detrás del último registro).
    NodeSlack,
    /// Nodo en uso que no supera las comprobaciones (se talla entero).
    DamagedNode,
}

impl RecordOrigin {
    pub fn code(self) -> &'static str {
        match self {
            RecordOrigin::FreeNode => "free_node",
            RecordOrigin::NodeSlack => "node_slack",
            RecordOrigin::DamagedNode => "damaged_node",
        }
    }
}

/// Situación del padre de un registro borrado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParentState {
    /// Carpeta viva.
    Live,
    /// Carpeta borrada encontrada también.
    Deleted,
    /// No se encuentra (el registro va a la carpeta sintética de borrados sin carpeta).
    Missing,
}

impl ParentState {
    pub fn code(self) -> &'static str {
        match self {
            ParentState::Live => "live",
            ParentState::Deleted => "deleted",
            ParentState::Missing => "missing",
        }
    }
}

/// Procedencia de un registro borrado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletedInfo {
    pub origin: RecordOrigin,
    pub node: u32,
    pub offset: u16,
    pub parent: ParentState,
    /// El hilo vivo del CNID confirma el registro (mismo padre y nombre) y el registro vivo no se
    /// puede leer: es una entrada **viva** rescatada de una hoja dañada; sus bloques son suyos.
    pub live_thread: bool,
}

/// Carpeta o fichero del catálogo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub parent_id: u32,
    pub cnid: u32,
    /// Nombre tal como está en el catálogo.
    pub name_units: Vec<u16>,
    /// Nombre visible («/» y «:» intercambiados, U+FFFD en sustitutos sueltos).
    pub name: String,
    pub kind: EntryKind,
    pub flags: u16,
    /// Carpetas: número de hijos directos.
    pub valence: Option<u32>,
    pub create_date: HfsTime,
    pub content_mod_date: HfsTime,
    pub attribute_mod_date: HfsTime,
    pub access_date: HfsTime,
    pub backup_date: HfsTime,
    pub bsd: BsdInfo,
    pub file_type: u32,
    pub creator: u32,
    pub finder_flags: u16,
    pub text_encoding: u32,
    pub data_fork: ForkData,
    pub resource_fork: ForkData,
    pub link: LinkKind,
    /// Enlace duro resuelto: identificador del nodo indirecto cuyos forks se usan.
    pub link_target: Option<u32>,
    /// Solo en los borrados.
    pub deleted: Option<DeletedInfo>,
}

impl CatalogEntry {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Folder || matches!(self.link, LinkKind::Directory { .. })
    }

    pub fn is_deleted(&self) -> bool {
        self.deleted.is_some()
    }

    /// `true` si la entrada es viva: se listó como tal o se rescató de una hoja dañada y su hilo la
    /// confirma ([`DeletedInfo::live_thread`]).
    pub fn is_allocated(&self) -> bool {
        self.deleted.is_none_or(|d| d.live_thread)
    }

    pub fn is_symlink(&self) -> bool {
        self.link == LinkKind::Symbolic
    }

    /// `true` si el fichero está comprimido con decmpfs (`UF_COMPRESSED`).
    pub fn is_compressed(&self) -> bool {
        self.kind == EntryKind::File && self.bsd.owner_flags & UF_COMPRESSED != 0
    }

    /// Tamaño del fork de datos (sin descomprimir).
    pub fn data_size(&self) -> u64 {
        self.data_fork.logical_size
    }

    /// `FourCC` imprimible.
    pub fn four_cc(v: u32) -> String {
        v.to_be_bytes()
            .iter()
            .map(|&c| {
                if c.is_ascii_graphic() || c == b' ' {
                    c as char
                } else {
                    '.'
                }
            })
            .collect()
    }
}

/// Interpreta el valor de un registro de carpeta o fichero (`None` si es un hilo, otro tipo o
/// no cabe).
pub fn parse_entry(key: &CatalogKey, v: &[u8]) -> Option<CatalogEntry> {
    if v.len() < 2 {
        return None;
    }
    let t = be16(v, 0) as i16;
    let (kind, size) = match t {
        FOLDER_RECORD => (EntryKind::Folder, FOLDER_SIZE),
        FILE_RECORD => (EntryKind::File, FILE_SIZE),
        _ => return None,
    };
    if v.len() < size {
        return None;
    }
    let file = kind == EntryKind::File;
    let bsd = BsdInfo::parse(v, 32);
    let file_type = be32(v, 48);
    let creator = be32(v, 52);
    let link = if !file {
        LinkKind::None
    } else if file_type == HARD_LINK_TYPE && creator == HARD_LINK_CREATOR {
        LinkKind::Hard { inode: bsd.special }
    } else if file_type == DIR_LINK_TYPE && creator == DIR_LINK_CREATOR {
        LinkKind::Directory { inode: bsd.special }
    } else if (file_type == SYMLINK_TYPE && creator == SYMLINK_CREATOR)
        || bsd.file_mode & 0o170000 == 0o120000
    {
        LinkKind::Symbolic
    } else {
        LinkKind::None
    };
    Some(CatalogEntry {
        parent_id: key.parent_id,
        cnid: be32(v, 8),
        name_units: key.name.clone(),
        name: display_name(&key.name),
        kind,
        flags: be16(v, 2),
        valence: (!file).then(|| be32(v, 4)),
        create_date: HfsTime(be32(v, 12)),
        content_mod_date: HfsTime(be32(v, 16)),
        attribute_mod_date: HfsTime(be32(v, 20)),
        access_date: HfsTime(be32(v, 24)),
        backup_date: HfsTime(be32(v, 28)),
        bsd,
        file_type,
        creator,
        finder_flags: be16(v, 56),
        text_encoding: be32(v, 80),
        data_fork: if file {
            ForkData::parse(v, 88)
        } else {
            ForkData::default()
        },
        resource_fork: if file {
            ForkData::parse(v, 168)
        } else {
            ForkData::default()
        },
        link,
        link_target: None,
        deleted: None,
    })
}

/// Registro hilo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub kind: EntryKind,
    pub parent_id: u32,
    pub name: Vec<u16>,
}

/// Interpreta un registro hilo.
pub fn parse_thread(v: &[u8]) -> Option<Thread> {
    if v.len() < 10 {
        return None;
    }
    let kind = match be16(v, 0) as i16 {
        FOLDER_THREAD => EntryKind::Folder,
        FILE_THREAD => EntryKind::File,
        _ => return None,
    };
    let n = usize::from(be16(v, 8));
    if n > 255 || v.len() < 10 + 2 * n {
        return None;
    }
    Some(Thread {
        kind,
        parent_id: be32(v, 4),
        name: (0..n).map(|i| be16(v, 10 + 2 * i)).collect(),
    })
}

/// Límites que usa la búsqueda de borrados para descartar lo que no puede ser un registro.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Plausibility {
    pub total_blocks: u32,
    pub block_size: u32,
}

impl Plausibility {
    fn fork_ok(&self, f: &ForkData) -> bool {
        let mut ended = false;
        let mut sum = 0u64;
        for e in &f.extents {
            if e.block_count == 0 {
                ended = true;
                if e.start_block != 0 {
                    return false;
                }
                continue;
            }
            if ended
                || u64::from(e.start_block) + u64::from(e.block_count)
                    > u64::from(self.total_blocks)
            {
                return false;
            }
            sum += u64::from(e.block_count);
        }
        let cap = u64::from(f.total_blocks) * u64::from(self.block_size);
        sum <= u64::from(f.total_blocks)
            && f.logical_size <= cap
            && (f.total_blocks == 0
                || f.logical_size > cap.saturating_sub(u64::from(self.block_size) * 64))
    }

    /// `true` si el registro tallado parece un registro real.
    pub fn entry_ok(&self, e: &CatalogEntry) -> bool {
        if e.cnid < FIRST_USER_ID || e.parent_id < ROOT_PARENT_ID || e.cnid == e.parent_id {
            return false;
        }
        if e.name_units.is_empty() {
            return false;
        }
        if e.kind == EntryKind::File {
            return self.fork_ok(&e.data_fork) && self.fork_ok(&e.resource_fork);
        }
        true
    }
}

/// Busca registros de carpeta y fichero en `data[from..to]` (alineados a 2 bytes) sin tabla de
/// desplazamientos. Devuelve `(desplazamiento, entrada)`.
pub(crate) fn carve(
    data: &[u8],
    from: usize,
    to: usize,
    p: &Plausibility,
) -> Vec<(usize, CatalogEntry)> {
    let mut out = Vec::new();
    let to = to.min(data.len());
    let mut at = from + (from & 1);
    while at + 8 <= to {
        let found = (|| {
            let key_len = usize::from(be16(data, at));
            let n = usize::from(be16(data, at + 6));
            if key_len != 6 + 2 * n || n == 0 || n > 255 {
                return None;
            }
            let v = at + 2 + key_len;
            if v + 2 > to {
                return None;
            }
            let key = parse_key(&data[at..to])?;
            let t = be16(data, v) as i16;
            let size = match t {
                FOLDER_RECORD => FOLDER_SIZE,
                FILE_RECORD => FILE_SIZE,
                _ => return None,
            };
            if v + size > to {
                return None;
            }
            let e = parse_entry(&key, &data[v..v + size])?;
            p.entry_ok(&e).then_some((e, v + size))
        })();
        match found {
            Some((e, end)) => {
                out.push((at, e));
                at = end;
            }
            None => at += 2,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(parent: u32, name: &str) -> Vec<u8> {
        let u: Vec<u16> = name.encode_utf16().collect();
        let mut k = Vec::new();
        k.extend_from_slice(&((6 + 2 * u.len()) as u16).to_be_bytes());
        k.extend_from_slice(&parent.to_be_bytes());
        k.extend_from_slice(&(u.len() as u16).to_be_bytes());
        for x in u {
            k.extend_from_slice(&x.to_be_bytes());
        }
        k
    }

    #[test]
    fn keys_entries_and_threads() {
        let k = key(2, "a/b");
        let ck = parse_key(&k).unwrap();
        assert_eq!(ck.parent_id, 2);
        assert_eq!(cmp_parent(&k, 3), Some(Ordering::Less));
        assert!(parse_key(&k[..5]).is_none());
        let mut bad = k.clone();
        bad[7] = 200;
        assert!(parse_key(&bad).is_none());
        let mut v = vec![0u8; FILE_SIZE];
        v[0..2].copy_from_slice(&2u16.to_be_bytes());
        v[8..12].copy_from_slice(&20u32.to_be_bytes());
        v[48..52].copy_from_slice(b"slnk");
        v[52..56].copy_from_slice(b"rhap");
        let e = parse_entry(&ck, &v).unwrap();
        assert_eq!(e.name, "a:b");
        assert!(e.is_symlink());
        assert!(parse_entry(&ck, &v[..100]).is_none());
        v[48..52].copy_from_slice(b"hlnk");
        v[52..56].copy_from_slice(b"hfs+");
        v[44..48].copy_from_slice(&77u32.to_be_bytes());
        assert_eq!(
            parse_entry(&ck, &v).unwrap().link,
            LinkKind::Hard { inode: 77 }
        );
        let mut t = vec![0u8; 12];
        t[0..2].copy_from_slice(&3u16.to_be_bytes());
        t[4..8].copy_from_slice(&2u32.to_be_bytes());
        t[8..10].copy_from_slice(&1u16.to_be_bytes());
        t[10..12].copy_from_slice(&0x41u16.to_be_bytes());
        let th = parse_thread(&t).unwrap();
        assert_eq!(
            (th.kind, th.parent_id, th.name),
            (EntryKind::Folder, 2, vec![0x41])
        );
        assert!(parse_thread(&t[..11]).is_none());
        assert_eq!(private_data_name().len(), 21);
    }

    #[test]
    fn carving_finds_records_and_ignores_noise() {
        let p = Plausibility {
            total_blocks: 1000,
            block_size: 4096,
        };
        let mut v = vec![0u8; FILE_SIZE];
        v[0..2].copy_from_slice(&2u16.to_be_bytes());
        v[8..12].copy_from_slice(&40u32.to_be_bytes());
        // Fork de datos: 5000 B en 2 bloques desde el 100.
        v[88..96].copy_from_slice(&5000u64.to_be_bytes());
        v[100..104].copy_from_slice(&2u32.to_be_bytes());
        v[104..108].copy_from_slice(&100u32.to_be_bytes());
        v[108..112].copy_from_slice(&2u32.to_be_bytes());
        let mut node = vec![0xEEu8; 14];
        node.extend(key(30, "borrado.txt"));
        node.extend(&v);
        node.extend(vec![0x11u8; 40]);
        let found = carve(&node, 14, node.len(), &p);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 14);
        assert_eq!(found[0].1.cnid, 40);
        // Un tramo fuera del volumen lo descarta.
        let mut w = v.clone();
        w[104..108].copy_from_slice(&999u32.to_be_bytes());
        let mut node2 = key(30, "x");
        node2.extend(&w);
        assert!(carve(&node2, 0, node2.len(), &p).is_empty());
        // Ruido aleatorio: sin pánicos.
        let mut x = 12345u64;
        let noise: Vec<u8> = (0..8192)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                (x >> 33) as u8
            })
            .collect();
        let _ = carve(&noise, 0, noise.len(), &p);
    }
}
