//! Bloques de directorio: entradas lineales, entradas borradas en el espacio sobrante e índice
//! hash (htree). Documentación del núcleo Linux, *Directory Entries*; `INV-04-ext.md` §3.5 y §8.6.
//!
//! - Una entrada viva se encadena por `rec_len` desde el principio del bloque.
//! - Al borrar una entrada, su espacio se suma al `rec_len` de la anterior (o, si es la primera del
//!   bloque, su número de inodo se pone a 0): el nombre y, en el primer caso, el número de inodo
//!   siguen en el **espacio sobrante** de la entrada anterior. Se buscan ahí entradas plausibles
//!   (inodo dentro del volumen, nombre no vacío y sin `/` ni `\0`, longitudes coherentes,
//!   alineación de 4 bytes).
//! - Con índice hash, el bloque 0 lleva tras `..` la raíz del índice y los nodos internos son una
//!   entrada vacía que ocupa todo el bloque: ni la raíz ni los nodos internos se interpretan como
//!   entradas borradas.
//! - Con `metadata_csum`, la cola de 12 bytes (`inode = 0`, `rec_len = 12`, tipo 0xDE) lleva el
//!   CRC-32C del bloque.

use std::fmt;

use crate::read::{le16, le32};

/// Entrada encontrada en un bloque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub inode: u32,
    pub name: Vec<u8>,
    /// Byte de tipo (0 sin `filetype`).
    pub file_type: u8,
    pub deleted: bool,
    /// Posición dentro del bloque.
    pub offset: u32,
}

/// Problema de un bloque de directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockIssue {
    /// `rec_len` o `name_len` imposibles: el resto del bloque solo se examina como espacio sobrante.
    BadEntry { offset: u32, rec_len: u32 },
    /// Entrada viva con un inodo fuera del volumen (no se usa).
    InodeOutOfRange { offset: u32, inode: u32 },
    /// Suma de la cola (`metadata_csum`) incorrecta.
    Checksum { stored: u32, computed: u32 },
}

impl BlockIssue {
    pub fn code(&self) -> &'static str {
        match self {
            BlockIssue::BadEntry { .. } => "dirent_bad",
            BlockIssue::InodeOutOfRange { .. } => "dirent_inode_out_of_range",
            BlockIssue::Checksum { .. } => "dir_block_checksum",
        }
    }
}

impl fmt::Display for BlockIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockIssue::BadEntry { offset, rec_len } => write!(
                f,
                "entrada no válida en el byte {offset} (rec_len {rec_len}): el resto del bloque no se encadena"
            ),
            BlockIssue::InodeOutOfRange { offset, inode } => write!(
                f,
                "la entrada del byte {offset} apunta al inodo {inode}, fuera del volumen"
            ),
            BlockIssue::Checksum { stored, computed } => write!(
                f,
                "suma del bloque de directorio 0x{stored:08X} y la calculada es 0x{computed:08X}"
            ),
        }
    }
}

/// Opciones de interpretación de un bloque.
#[derive(Debug, Clone, Copy)]
pub struct BlockOptions {
    pub filetype: bool,
    pub inodes_count: u32,
    pub block_size: u32,
    /// Bloque 0 de un directorio con índice: tras `..` está la raíz del índice (no se examina).
    pub dx_root: bool,
    /// Semilla de suma del inodo del directorio (`metadata_csum`).
    pub csum_seed: Option<u32>,
}

/// Resultado de un bloque.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedBlock {
    pub entries: Vec<RawEntry>,
    pub issues: Vec<BlockIssue>,
    /// Cola de suma encontrada.
    pub tail: bool,
}

fn rec_len(raw: u16, bs: u32) -> u32 {
    if bs >= 65536 && (raw == 65535 || raw == 0) {
        65536
    } else {
        u32::from(raw)
    }
}

fn align4(n: usize) -> usize {
    n.div_ceil(4) * 4
}

fn name_ok(name: &[u8]) -> bool {
    !name.is_empty() && !name.contains(&0) && !name.contains(&b'/')
}

/// Interpreta un bloque (o la parte de datos en línea) de directorio.
pub fn parse_block(data: &[u8], o: &BlockOptions) -> ParsedBlock {
    let mut out = ParsedBlock::default();
    let len = data.len();
    let mut end = len;
    // Cola de suma.
    if o.csum_seed.is_some() && len >= 12 {
        let t = len - 12;
        if le32(data, t) == 0 && le16(data, t + 4) == 12 && data[t + 6] == 0 && data[t + 7] == 0xDE
        {
            out.tail = true;
            end = t;
            if let Some(seed) = o.csum_seed {
                let computed = crate::crc::crc32c_raw(seed, &data[..t]);
                let stored = le32(data, t + 8);
                if computed != stored {
                    out.issues.push(BlockIssue::Checksum { stored, computed });
                }
            }
        }
    }
    let mut off = 0usize;
    while off + 8 <= end {
        let inode = le32(data, off);
        let rl = rec_len(le16(data, off + 4), o.block_size) as usize;
        let (name_len, ft) = if o.filetype {
            (usize::from(data[off + 6]), data[off + 7])
        } else {
            (usize::from(le16(data, off + 6)), 0)
        };
        if rl < 8 || !rl.is_multiple_of(4) || off + rl > end || 8 + name_len > rl {
            out.issues.push(BlockIssue::BadEntry {
                offset: off as u32,
                rec_len: rl as u32,
            });
            scan_slack(data, off, end, o, &mut out);
            break;
        }
        let name = &data[off + 8..off + 8 + name_len];
        let mut used = align4(8 + name_len);
        if inode != 0 {
            if inode > o.inodes_count {
                out.issues.push(BlockIssue::InodeOutOfRange {
                    offset: off as u32,
                    inode,
                });
            } else if name_ok(name) {
                out.entries.push(RawEntry {
                    inode,
                    name: name.to_vec(),
                    file_type: ft,
                    deleted: false,
                    offset: off as u32,
                });
            }
        } else if name_len > 0 && name_ok(name) && name != b"." && name != b".." {
            // Primera entrada del bloque borrada: queda el nombre sin inodo.
            out.entries.push(RawEntry {
                inode: 0,
                name: name.to_vec(),
                file_type: ft,
                deleted: true,
                offset: off as u32,
            });
        } else if name_len == 0 {
            used = 8;
        }
        if o.dx_root && inode != 0 && name == b".." {
            // La raíz del índice ocupa el resto del bloque: no es espacio sobrante.
            break;
        }
        if used < rl {
            scan_slack(data, off + used, off + rl, o, &mut out);
        }
        off += rl;
    }
    out
}

/// Busca entradas borradas plausibles en `data[from..to)`.
fn scan_slack(data: &[u8], from: usize, to: usize, o: &BlockOptions, out: &mut ParsedBlock) {
    let mut p = align4(from);
    while p + 8 < to {
        let inode = le32(data, p);
        let rl = rec_len(le16(data, p + 4), o.block_size) as usize;
        let (name_len, ft) = if o.filetype {
            (usize::from(data[p + 6]), data[p + 7])
        } else {
            (usize::from(le16(data, p + 6)), 0)
        };
        let plausible = inode >= 1
            && inode <= o.inodes_count
            && name_len >= 1
            && p + 8 + name_len <= to
            && rl >= 8 + name_len
            && rl.is_multiple_of(4)
            && p + rl <= data.len()
            && (!o.filetype || (1..=7).contains(&ft))
            && name_ok(&data[p + 8..p + 8 + name_len])
            && &data[p + 8..p + 8 + name_len] != b"."
            && &data[p + 8..p + 8 + name_len] != b"..";
        if plausible {
            out.entries.push(RawEntry {
                inode,
                name: data[p + 8..p + 8 + name_len].to_vec(),
                file_type: ft,
                deleted: true,
                offset: p as u32,
            });
            p += align4(8 + name_len);
        } else {
            p += 4;
        }
    }
}

/// Raíz del índice hash (bloque 0 de un directorio con `INDEX_FL`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DxRoot {
    pub hash_version: u8,
    pub levels: u8,
    pub count: u16,
    pub limit: u16,
    /// Bloques lógicos a los que apunta la raíz.
    pub blocks: Vec<u32>,
}

/// Interpreta la raíz del índice; `Err` con el motivo si no es coherente.
pub fn parse_dx_root(block0: &[u8], block_size: u32) -> Result<DxRoot, &'static str> {
    if block0.len() < 0x28 {
        return Err("bloque corto");
    }
    if le16(block0, 4) != 12 || block0[6] != 1 || block0[8] != b'.' {
        return Err("sin entrada «.»");
    }
    if block0[12 + 6] != 2 || &block0[20..22] != b".." {
        return Err("sin entrada «..»");
    }
    let info_len = block0[0x1D];
    let levels = block0[0x1E];
    if info_len != 8 {
        return Err("longitud de la información");
    }
    if levels > 2 {
        return Err("niveles");
    }
    let limit = le16(block0, 0x20);
    let count = le16(block0, 0x22);
    let max = ((block_size as usize - 0x20) / 8) as u16;
    if limit == 0 || limit > max || count == 0 || count > limit {
        return Err("recuento del índice");
    }
    Ok(DxRoot {
        hash_version: block0[0x1C],
        levels,
        count,
        limit,
        blocks: dx_blocks(block0, 0x20, count),
    })
}

fn dx_blocks(b: &[u8], at: usize, count: u16) -> Vec<u32> {
    let mut v = vec![le32(b, at + 4)];
    for i in 1..usize::from(count) {
        v.push(le32(b, at + 8 * i + 4));
    }
    v
}

/// Nodo interno del índice: entrada vacía que ocupa todo el bloque y recuentos coherentes.
pub fn parse_dx_node(block: &[u8], block_size: u32) -> Option<Vec<u32>> {
    if block.len() < 16
        || le32(block, 0) != 0
        || rec_len(le16(block, 4), block_size) != block_size
        || block[6] != 0
    {
        return None;
    }
    let limit = le16(block, 8);
    let count = le16(block, 10);
    let max = ((block_size as usize - 8) / 8) as u16;
    if limit == 0 || limit > max || count == 0 || count > limit {
        return None;
    }
    Some(dx_blocks(block, 8, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ent(b: &mut [u8], off: usize, ino: u32, rl: u16, name: &[u8], ft: u8) {
        b[off..off + 4].copy_from_slice(&ino.to_le_bytes());
        b[off + 4..off + 6].copy_from_slice(&rl.to_le_bytes());
        b[off + 6] = name.len() as u8;
        b[off + 7] = ft;
        b[off + 8..off + 8 + name.len()].copy_from_slice(name);
    }

    fn opts() -> BlockOptions {
        BlockOptions {
            filetype: true,
            inodes_count: 1000,
            block_size: 1024,
            dx_root: false,
            csum_seed: None,
        }
    }

    #[test]
    fn live_and_deleted_entries() {
        let mut b = vec![0u8; 1024];
        ent(&mut b, 0, 2, 12, b".", 2);
        ent(&mut b, 12, 2, 12, b"..", 2);
        // «a» absorbió a «borrado» (inodo 20) al borrarlo.
        ent(&mut b, 24, 12, 40, b"a", 1);
        ent(&mut b, 36, 20, 28, b"borrado", 1);
        ent(&mut b, 64, 13, 960, b"b", 1);
        let p = parse_block(&b, &opts());
        let names: Vec<(&[u8], bool, u32)> = p
            .entries
            .iter()
            .map(|e| (e.name.as_slice(), e.deleted, e.inode))
            .collect();
        assert_eq!(
            names,
            vec![
                (&b"."[..], false, 2),
                (&b".."[..], false, 2),
                (&b"a"[..], false, 12),
                (&b"borrado"[..], true, 20),
                (&b"b"[..], false, 13)
            ]
        );
        // Primera entrada de un bloque borrada: nombre sin inodo.
        let mut b = vec![0u8; 1024];
        ent(&mut b, 0, 0, 1024, b"primero", 1);
        let p = parse_block(&b, &opts());
        assert_eq!(p.entries.len(), 1);
        assert!(p.entries[0].deleted);
        assert_eq!(p.entries[0].inode, 0);
        // Entrada dañada: se informa y no hay pánico.
        let mut b = vec![0u8; 1024];
        ent(&mut b, 0, 5, 3, b"x", 1);
        let p = parse_block(&b, &opts());
        assert_eq!(p.issues[0].code(), "dirent_bad");
    }

    #[test]
    fn fuzzed_blocks_never_panic() {
        let mut x: u64 = 0x9E37_79B9;
        for _ in 0..5000 {
            let mut b = vec![0u8; 1024];
            ent(&mut b, 0, 2, 12, b".", 2);
            ent(&mut b, 12, 2, 1012, b"..", 2);
            for _ in 0..16 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                b[(x % 1024) as usize] = (x >> 40) as u8;
            }
            for dx in [false, true] {
                let o = BlockOptions {
                    dx_root: dx,
                    csum_seed: Some(1),
                    ..opts()
                };
                let _ = parse_block(&b, &o);
                let _ = parse_block(&b[..56], &o);
            }
            let _ = parse_dx_root(&b, 1024);
            let _ = parse_dx_node(&b, 1024);
        }
    }
}
