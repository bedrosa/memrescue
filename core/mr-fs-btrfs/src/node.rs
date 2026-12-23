//! Claves, cabecera de nodo, hojas y nodos internos de los árboles B de Btrfs.
//!
//! Formato público (documentación de Btrfs, *On-disk format*): cabecera de 101 bytes (checksum,
//! fsid, dirección lógica, indicadores, UUID del árbol de chunks, generación, árbol dueño, número
//! de elementos y nivel); en una hoja siguen descriptores de 25 bytes (clave, desplazamiento de los
//! datos desde el final de la cabecera y tamaño); en un nodo interno, punteros de 33 bytes (clave,
//! dirección lógica del hijo y su generación). El checksum cubre los bytes `0x20..nodesize`.
//!
//! [`parse_node`] solo interpreta la estructura con límites comprobados; la comprobación del
//! checksum, la dirección, el fsid, el nivel y la generación esperados la hace `tree`.

use std::fmt;

pub const HEADER_SIZE: usize = 101;
pub const ITEM_SIZE: usize = 25;
pub const KEY_PTR_SIZE: usize = 33;
pub const KEY_SIZE: usize = 17;
/// Nivel máximo de un árbol (8 niveles, de 0 a 7).
pub const MAX_LEVEL: u8 = 8;

/// Tipos de clave usados por el lector.
pub mod key_type {
    pub const INODE_ITEM: u8 = 1;
    pub const INODE_REF: u8 = 12;
    pub const INODE_EXTREF: u8 = 13;
    pub const XATTR_ITEM: u8 = 24;
    pub const DIR_ITEM: u8 = 84;
    pub const DIR_INDEX: u8 = 96;
    pub const EXTENT_DATA: u8 = 108;
    pub const EXTENT_CSUM: u8 = 128;
    pub const ROOT_ITEM: u8 = 132;
    pub const ROOT_BACKREF: u8 = 144;
    pub const ROOT_REF: u8 = 156;
    pub const DEV_ITEM: u8 = 216;
    pub const CHUNK_ITEM: u8 = 228;
}

/// Identificadores de objeto y de árbol.
pub mod objectid {
    pub const ROOT_TREE: u64 = 1;
    pub const EXTENT_TREE: u64 = 2;
    pub const CHUNK_TREE: u64 = 3;
    pub const DEV_TREE: u64 = 4;
    pub const FS_TREE: u64 = 5;
    pub const ROOT_TREE_DIR: u64 = 6;
    pub const CSUM_TREE: u64 = 7;
    pub const DEV_ITEMS: u64 = 1;
    pub const FIRST_CHUNK_TREE: u64 = 256;
    pub const FIRST_FREE: u64 = 256;
    /// `-256` como entero sin signo: último identificador de subvolumen.
    pub const LAST_FREE: u64 = u64::MAX - 255;
    /// `-10`: elementos del árbol de checksums.
    pub const EXTENT_CSUM: u64 = u64::MAX - 9;
    /// Directorio vacío que el controlador muestra en lugar de un subvolumen no enlazado.
    pub const EMPTY_SUBVOL_DIR: u64 = 2;
}

/// Clave de 17 bytes; el orden derivado (objectid, tipo, desplazamiento) es el de Btrfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Key {
    pub objectid: u64,
    pub kind: u8,
    pub offset: u64,
}

impl Key {
    pub const fn new(objectid: u64, kind: u8, offset: u64) -> Self {
        Key {
            objectid,
            kind,
            offset,
        }
    }

    pub const MIN: Key = Key::new(0, 0, 0);
    pub const MAX: Key = Key::new(u64::MAX, u8::MAX, u64::MAX);

    /// Lee una clave de 17 bytes (`b` debe medir al menos 17).
    pub fn parse(b: &[u8]) -> Key {
        Key {
            objectid: le64(b, 0),
            kind: b[8],
            offset: le64(b, 9),
        }
    }

    pub fn to_bytes(self) -> [u8; KEY_SIZE] {
        let mut o = [0u8; KEY_SIZE];
        o[..8].copy_from_slice(&self.objectid.to_le_bytes());
        o[8] = self.kind;
        o[9..].copy_from_slice(&self.offset.to_le_bytes());
        o
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "({} {} {})",
            self.objectid as i64, self.kind, self.offset
        )
    }
}

pub(crate) fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn le64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// Cabecera de un nodo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub csum: [u8; 32],
    pub fsid: [u8; 16],
    pub bytenr: u64,
    pub flags: u64,
    pub chunk_tree_uuid: [u8; 16],
    pub generation: u64,
    pub owner: u64,
    pub nritems: u32,
    pub level: u8,
}

impl Header {
    pub fn parse(b: &[u8]) -> Option<Header> {
        if b.len() < HEADER_SIZE {
            return None;
        }
        let mut csum = [0u8; 32];
        csum.copy_from_slice(&b[..32]);
        let mut fsid = [0u8; 16];
        fsid.copy_from_slice(&b[32..48]);
        let mut cu = [0u8; 16];
        cu.copy_from_slice(&b[64..80]);
        Some(Header {
            csum,
            fsid,
            bytenr: le64(b, 48),
            flags: le64(b, 56),
            chunk_tree_uuid: cu,
            generation: le64(b, 80),
            owner: le64(b, 88),
            nritems: le32(b, 96),
            level: b[100],
        })
    }
}

/// Descriptor de un elemento de hoja: `data` = `[HEADER_SIZE + offset, + size)` dentro del nodo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    pub key: Key,
    pub offset: u32,
    pub size: u32,
}

/// Puntero de un nodo interno.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPtr {
    pub key: Key,
    pub blockptr: u64,
    pub generation: u64,
}

/// Fiabilidad de un nodo aceptado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Trust {
    /// Checksum, dirección, fsid, nivel y generación comprobados.
    Verified,
    /// Aceptado solo en modo tolerante (checksum o generación que no cuadran, o el tipo de
    /// checksum no se puede calcular).
    Suspect,
}

/// Nodo interpretado (hoja o interno) con sus bytes.
#[derive(Debug, Clone)]
pub struct Node {
    pub header: Header,
    pub data: Vec<u8>,
    pub items: Vec<Item>,
    pub ptrs: Vec<KeyPtr>,
    pub trust: Trust,
}

impl Node {
    pub fn is_leaf(&self) -> bool {
        self.header.level == 0
    }

    /// Datos del elemento `i` de una hoja (límites ya comprobados por [`parse_node`]).
    pub fn item_data(&self, i: usize) -> &[u8] {
        let it = &self.items[i];
        let a = HEADER_SIZE + it.offset as usize;
        &self.data[a..a + it.size as usize]
    }

    /// Primera clave del nodo.
    pub fn first_key(&self) -> Option<Key> {
        if self.is_leaf() {
            self.items.first().map(|i| i.key)
        } else {
            self.ptrs.first().map(|p| p.key)
        }
    }
}

/// Motivo por el que unos bytes no son un nodo interpretable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Malformed {
    Short,
    Level,
    TooManyItems,
    ItemOutOfBounds,
    KeysOutOfOrder,
    EmptyInternal,
}

impl Malformed {
    pub fn code(self) -> &'static str {
        match self {
            Malformed::Short => "node_short",
            Malformed::Level => "node_level",
            Malformed::TooManyItems => "node_too_many_items",
            Malformed::ItemOutOfBounds => "node_item_out_of_bounds",
            Malformed::KeysOutOfOrder => "node_keys_out_of_order",
            Malformed::EmptyInternal => "node_empty_internal",
        }
    }
}

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Malformed::Short => "nodo más corto que su cabecera",
            Malformed::Level => "nivel fuera de rango",
            Malformed::TooManyItems => "más elementos de los que caben",
            Malformed::ItemOutOfBounds => "datos de un elemento fuera del nodo",
            Malformed::KeysOutOfOrder => "claves desordenadas o repetidas",
            Malformed::EmptyInternal => "nodo interno sin punteros",
        })
    }
}

/// Interpreta `data` (exactamente un nodo) con todos los límites comprobados. No comprueba el
/// checksum ni los campos que dependen del contexto.
pub fn parse_node(data: Vec<u8>, trust: Trust) -> Result<Node, Malformed> {
    let header = Header::parse(&data).ok_or(Malformed::Short)?;
    if header.level >= MAX_LEVEL {
        return Err(Malformed::Level);
    }
    let n = header.nritems as usize;
    let body = data.len() - HEADER_SIZE;
    let mut items = Vec::new();
    let mut ptrs = Vec::new();
    if header.level == 0 {
        if n > body / ITEM_SIZE {
            return Err(Malformed::TooManyItems);
        }
        let table_end = n * ITEM_SIZE;
        items.reserve_exact(n);
        for i in 0..n {
            let at = HEADER_SIZE + i * ITEM_SIZE;
            let key = Key::parse(&data[at..]);
            let offset = le32(&data, at + 17);
            let size = le32(&data, at + 21);
            let end = (offset as usize).checked_add(size as usize);
            if (offset as usize) < table_end || end.is_none_or(|e| e > body) {
                return Err(Malformed::ItemOutOfBounds);
            }
            if items.last().is_some_and(|p: &Item| p.key >= key) {
                return Err(Malformed::KeysOutOfOrder);
            }
            items.push(Item { key, offset, size });
        }
    } else {
        if n == 0 {
            return Err(Malformed::EmptyInternal);
        }
        if n > body / KEY_PTR_SIZE {
            return Err(Malformed::TooManyItems);
        }
        ptrs.reserve_exact(n);
        for i in 0..n {
            let at = HEADER_SIZE + i * KEY_PTR_SIZE;
            let key = Key::parse(&data[at..]);
            if ptrs.last().is_some_and(|p: &KeyPtr| p.key >= key) {
                return Err(Malformed::KeysOutOfOrder);
            }
            ptrs.push(KeyPtr {
                key,
                blockptr: le64(&data, at + 17),
                generation: le64(&data, at + 25),
            });
        }
    }
    Ok(Node {
        header,
        data,
        items,
        ptrs,
        trust,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(items: &[(Key, &[u8])], size: usize) -> Vec<u8> {
        let mut d = vec![0u8; size];
        d[96..100].copy_from_slice(&(items.len() as u32).to_le_bytes());
        let mut end = size - HEADER_SIZE;
        for (i, (k, v)) in items.iter().enumerate() {
            end -= v.len();
            let at = HEADER_SIZE + i * ITEM_SIZE;
            d[at..at + 17].copy_from_slice(&k.to_bytes());
            d[at + 17..at + 21].copy_from_slice(&(end as u32).to_le_bytes());
            d[at + 21..at + 25].copy_from_slice(&(v.len() as u32).to_le_bytes());
            d[HEADER_SIZE + end..HEADER_SIZE + end + v.len()].copy_from_slice(v);
        }
        d
    }

    #[test]
    fn parses_leaves_and_rejects_malformed_nodes() {
        let d = leaf(
            &[(Key::new(1, 1, 0), b"ab"), (Key::new(1, 2, 0), b"cde")],
            4096,
        );
        let n = parse_node(d.clone(), Trust::Verified).unwrap();
        assert_eq!(n.items.len(), 2);
        assert_eq!(n.item_data(1), b"cde");
        assert_eq!(n.first_key(), Some(Key::new(1, 1, 0)));
        // Desordenadas.
        let d2 = leaf(
            &[(Key::new(2, 1, 0), b"ab"), (Key::new(1, 2, 0), b"c")],
            4096,
        );
        assert_eq!(
            parse_node(d2, Trust::Verified).unwrap_err(),
            Malformed::KeysOutOfOrder
        );
        // Elemento fuera del nodo.
        let mut d3 = d.clone();
        d3[HEADER_SIZE + 21..HEADER_SIZE + 25].copy_from_slice(&9999u32.to_le_bytes());
        assert_eq!(
            parse_node(d3, Trust::Verified).unwrap_err(),
            Malformed::ItemOutOfBounds
        );
        let mut d4 = d.clone();
        d4[96..100].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            parse_node(d4, Trust::Verified).unwrap_err(),
            Malformed::TooManyItems
        );
        let mut d5 = d;
        d5[100] = 1;
        d5[96..100].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            parse_node(d5, Trust::Verified).unwrap_err(),
            Malformed::EmptyInternal
        );
        assert_eq!(
            parse_node(vec![0; 50], Trust::Verified).unwrap_err(),
            Malformed::Short
        );
        assert!(Key::new(1, 2, 3) < Key::new(1, 3, 0));
        assert_eq!(Key::parse(&Key::new(7, 8, 9).to_bytes()), Key::new(7, 8, 9));
    }

    #[test]
    fn fuzzed_nodes_never_panic() {
        let base = leaf(
            &[
                (Key::new(256, 1, 0), &[7u8; 160]),
                (Key::new(256, 12, 256), b"xyz"),
            ],
            4096,
        );
        let mut s: u64 = 0x1234_5678;
        for _ in 0..3000 {
            let mut d = base.clone();
            for _ in 0..8 {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let at = (s >> 33) as usize % 400;
                d[at] = (s >> 13) as u8;
            }
            if let Ok(n) = parse_node(d, Trust::Suspect) {
                for i in 0..n.items.len() {
                    let _ = n.item_data(i);
                }
            }
        }
    }
}
