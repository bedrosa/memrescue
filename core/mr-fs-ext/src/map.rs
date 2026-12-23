//! Mapa de bloques de un inodo: árbol de extents (Ext4) o punteros directos e indirectos
//! (Ext2/3). Documentación del núcleo Linux, *The Contents of inode.i_block*; `INV-04-ext.md`
//! §3.4 y §8.5.
//!
//! El resultado es una lista ordenada de tramos lógicos que cubre exactamente los bloques del
//! tamaño del fichero: bloques físicos (con la marca `unwritten` de los extents reservados y la
//! marca `suspect` si salen de un bloque del árbol que hoy está asignado a otro), huecos y tramos
//! sin mapa (puntero imposible, bloque del árbol ilegible o dañado). Nada se adivina: un puntero
//! fuera del volumen o un nodo dañado dejan su parte sin mapa.
//!
//! **Memoria acotada**: como mucho [`MAX_RUNS`] tramos por fichero (los contiguos se unen) y
//! profundidad máxima 5 del árbol de extents (la del núcleo).

use std::fmt;

use crate::read::{le16, le32};
use crate::superblock::Superblock;
use crate::ExtError;

/// Máximo de tramos por fichero.
pub const MAX_RUNS: usize = 1 << 20;
/// Profundidad máxima del árbol de extents.
pub const MAX_EXTENT_DEPTH: u16 = 5;
/// Firma de la cabecera de un nodo de extents.
pub const EXTENT_MAGIC: u16 = 0xF30A;
/// Longitud máxima de un extent inicializado.
const INIT_MAX_LEN: u16 = 32768;

/// Estado de asignación de un bloque o un inodo en su mapa de bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alloc {
    Free,
    Used,
    /// Mapa de bits ilegible o grupo sin descriptor utilizable.
    Unknown,
}

/// Bloque leído del volumen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockData {
    Ok(Vec<u8>),
    Unreadable(Vec<u64>),
    Outside,
}

/// Acceso a bloques y asignación (lo da el volumen).
pub(crate) trait BlockSource {
    fn block(&self, b: u64) -> Result<BlockData, ExtError>;
    fn block_alloc(&self, b: u64) -> Result<Alloc, ExtError>;
}

/// Tipo de un tramo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    /// Bloques físicos consecutivos desde `physical`.
    Mapped {
        physical: u64,
        /// Extent reservado sin escribir (se lee como ceros).
        unwritten: bool,
        /// El bloque del árbol que lo describe está hoy asignado (inodo borrado): el puntero
        /// puede ser de otro fichero.
        suspect: bool,
    },
    /// Hueco (fichero disperso): ceros.
    Hole,
    /// Sin mapa conocido.
    Unmapped,
}

/// Tramo lógico `[logical, logical + len)` en bloques.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub logical: u64,
    pub len: u64,
    pub kind: RunKind,
}

/// Problema del mapa de bloques.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapIssue {
    /// Cabecera de extents no válida (firma, recuentos o profundidad).
    ExtentHeader {
        block: Option<u64>,
        reason: &'static str,
    },
    /// Extent o índice que apunta fuera del volumen o con longitud nula.
    ExtentOutside {
        logical: u64,
        physical: u64,
        len: u64,
    },
    /// Extents desordenados o solapados.
    ExtentOrder { logical: u64 },
    /// Suma de un bloque del árbol (`metadata_csum`) incorrecta.
    ExtentChecksum { block: u64 },
    /// Puntero (directo o indirecto) fuera del volumen.
    PointerOutside { logical: u64, pointer: u64 },
    /// Bloque del árbol o indirecto ilegible.
    MapBlockUnreadable { block: u64, lbas: Vec<u64> },
    /// Bloque del árbol o indirecto fuera del origen.
    MapBlockOutside { block: u64 },
    /// Inodo borrado: un bloque del árbol o indirecto está asignado hoy.
    MapBlockReused { block: u64 },
    /// Demasiados tramos: el resto queda sin mapa.
    TooManyRuns,
}

impl MapIssue {
    pub fn code(&self) -> &'static str {
        match self {
            MapIssue::ExtentHeader { .. } => "extent_header",
            MapIssue::ExtentOutside { .. } => "extent_outside",
            MapIssue::ExtentOrder { .. } => "extent_order",
            MapIssue::ExtentChecksum { .. } => "extent_checksum",
            MapIssue::PointerOutside { .. } => "pointer_outside",
            MapIssue::MapBlockUnreadable { .. } => "map_block_unreadable",
            MapIssue::MapBlockOutside { .. } => "map_block_outside_source",
            MapIssue::MapBlockReused { .. } => "map_block_reused",
            MapIssue::TooManyRuns => "too_many_runs",
        }
    }
}

impl fmt::Display for MapIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MapIssue::ExtentHeader { block, reason } => match block {
                Some(b) => write!(f, "nodo de extents del bloque {b} no válido: {reason}"),
                None => write!(f, "raíz de extents del inodo no válida: {reason}"),
            },
            MapIssue::ExtentOutside {
                logical,
                physical,
                len,
            } => write!(
                f,
                "el extent del bloque lógico {logical} ({len} bloques desde {physical}) queda fuera del volumen"
            ),
            MapIssue::ExtentOrder { logical } => {
                write!(f, "extents desordenados o solapados en el bloque lógico {logical}")
            }
            MapIssue::ExtentChecksum { block } => {
                write!(f, "suma del nodo de extents del bloque {block} incorrecta")
            }
            MapIssue::PointerOutside { logical, pointer } => write!(
                f,
                "el bloque lógico {logical} apunta a {pointer}, fuera del volumen"
            ),
            MapIssue::MapBlockUnreadable { block, lbas } => {
                write!(f, "bloque del mapa {block} ilegible (LBA {lbas:?})")
            }
            MapIssue::MapBlockOutside { block } => {
                write!(f, "bloque del mapa {block} fuera del origen")
            }
            MapIssue::MapBlockReused { block } => write!(
                f,
                "el bloque del mapa {block} está asignado hoy: sus punteros pueden ser de otro fichero"
            ),
            MapIssue::TooManyRuns => write!(f, "demasiados tramos: el resto queda sin mapa"),
        }
    }
}

/// Mapa resultante.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockMap {
    /// Tramos ordenados que cubren `[0, blocks)`.
    pub runs: Vec<Run>,
    pub issues: Vec<MapIssue>,
    /// Bloques del árbol o indirectos usados.
    pub meta_blocks: u64,
}

impl BlockMap {
    /// Bloques físicos asignados por el mapa (sin huecos ni reservados).
    pub fn mapped_blocks(&self) -> u64 {
        self.runs
            .iter()
            .filter(|r| matches!(r.kind, RunKind::Mapped { .. }))
            .map(|r| r.len)
            .sum()
    }
}

struct Acc {
    runs: Vec<Run>,
    full: bool,
}

impl Acc {
    fn push(&mut self, r: Run) -> bool {
        if r.len == 0 {
            return true;
        }
        if let Some(last) = self.runs.last_mut() {
            if last.logical + last.len == r.logical {
                let joined = match (last.kind, r.kind) {
                    (RunKind::Hole, RunKind::Hole) | (RunKind::Unmapped, RunKind::Unmapped) => true,
                    (
                        RunKind::Mapped {
                            physical: a,
                            unwritten: u1,
                            suspect: s1,
                        },
                        RunKind::Mapped {
                            physical: b,
                            unwritten: u2,
                            suspect: s2,
                        },
                    ) => u1 == u2 && s1 == s2 && a.checked_add(last.len) == Some(b),
                    _ => false,
                };
                if joined {
                    last.len += r.len;
                    return true;
                }
            }
        }
        if self.runs.len() >= MAX_RUNS {
            self.full = true;
            return false;
        }
        self.runs.push(r);
        true
    }
}

/// Opciones del recorrido.
pub(crate) struct MapParams<'a> {
    pub sb: &'a Superblock,
    /// Bloques lógicos que cubre el tamaño.
    pub blocks: u64,
    /// Inodo borrado: comprobar si los bloques del árbol se reutilizaron y no presentar huecos.
    pub deleted: bool,
    /// Semilla de suma del inodo (con `metadata_csum`).
    pub csum_seed: Option<u32>,
}

/// Normaliza los tramos encontrados (ordenados por bloque lógico) para que cubran exactamente
/// `[0, blocks)`: los huecos son `Hole` en un vivo y `Unmapped` en un borrado.
fn finish(found: Vec<Run>, p: &MapParams<'_>, issues: &mut Vec<MapIssue>) -> Vec<Run> {
    let gap = if p.deleted {
        RunKind::Unmapped
    } else {
        RunKind::Hole
    };
    let mut acc = Acc {
        runs: Vec::new(),
        full: false,
    };
    let mut pos = 0u64;
    for r in found {
        if pos >= p.blocks {
            break;
        }
        let start = r.logical.max(pos);
        let end = (r.logical + r.len).min(p.blocks);
        if end <= start {
            continue;
        }
        if start > pos
            && !acc.push(Run {
                logical: pos,
                len: start - pos,
                kind: gap,
            })
        {
            break;
        }
        let kind = match r.kind {
            RunKind::Mapped {
                physical,
                unwritten,
                suspect,
            } => RunKind::Mapped {
                physical: physical + (start - r.logical),
                unwritten,
                suspect,
            },
            k => k,
        };
        if !acc.push(Run {
            logical: start,
            len: end - start,
            kind,
        }) {
            break;
        }
        pos = end;
    }
    if acc.full {
        issues.push(MapIssue::TooManyRuns);
        let mut runs = acc.runs;
        let have = runs.last().map_or(0, |r| r.logical + r.len);
        if have < p.blocks {
            runs.push(Run {
                logical: have,
                len: p.blocks - have,
                kind: RunKind::Unmapped,
            });
        }
        return runs;
    }
    if pos < p.blocks {
        acc.push(Run {
            logical: pos,
            len: p.blocks - pos,
            kind: gap,
        });
    }
    acc.runs
}

/// Lee un bloque del mapa; `None` (con el problema anotado) si no se puede usar.
fn map_block(
    src: &dyn BlockSource,
    b: u64,
    p: &MapParams<'_>,
    issues: &mut Vec<MapIssue>,
    suspect: &mut bool,
) -> Result<Option<Vec<u8>>, ExtError> {
    if p.deleted && src.block_alloc(b)? != Alloc::Free {
        if !*suspect {
            issues.push(MapIssue::MapBlockReused { block: b });
        }
        *suspect = true;
    }
    match src.block(b)? {
        BlockData::Ok(d) => Ok(Some(d)),
        BlockData::Unreadable(lbas) => {
            issues.push(MapIssue::MapBlockUnreadable { block: b, lbas });
            Ok(None)
        }
        BlockData::Outside => {
            issues.push(MapIssue::MapBlockOutside { block: b });
            Ok(None)
        }
    }
}

/// Cabecera de un nodo de extents.
struct Header {
    entries: u16,
    depth: u16,
    max: u16,
}

fn header(node: &[u8], capacity: usize) -> Result<Header, &'static str> {
    if le16(node, 0) != EXTENT_MAGIC {
        return Err("firma");
    }
    let h = Header {
        entries: le16(node, 2),
        max: le16(node, 4),
        depth: le16(node, 6),
    };
    if h.max == 0 || usize::from(h.max) > capacity {
        return Err("capacidad");
    }
    if h.entries > h.max {
        return Err("más entradas que capacidad");
    }
    if h.depth > MAX_EXTENT_DEPTH {
        return Err("profundidad");
    }
    Ok(h)
}

/// Mapa de un inodo con árbol de extents (`i_block` es la raíz).
pub(crate) fn map_extents(
    src: &dyn BlockSource,
    root: &[u8; 60],
    p: &MapParams<'_>,
) -> Result<BlockMap, ExtError> {
    let mut issues = Vec::new();
    let mut found = Vec::new();
    let mut meta = 0u64;
    match header(root, 4) {
        Err(reason) => {
            issues.push(MapIssue::ExtentHeader {
                block: None,
                reason,
            });
            found.push(Run {
                logical: 0,
                len: p.blocks,
                kind: RunKind::Unmapped,
            });
        }
        Ok(h) => {
            walk_node(
                src,
                root,
                &h,
                None,
                u64::MAX,
                false,
                p,
                &mut found,
                &mut issues,
                &mut meta,
            )?;
        }
    }
    let runs = finish(found, p, &mut issues);
    Ok(BlockMap {
        runs,
        issues,
        meta_blocks: meta,
    })
}

#[allow(clippy::too_many_arguments)]
fn walk_node(
    src: &dyn BlockSource,
    node: &[u8],
    h: &Header,
    at: Option<u64>,
    limit: u64,
    suspect: bool,
    p: &MapParams<'_>,
    found: &mut Vec<Run>,
    issues: &mut Vec<MapIssue>,
    meta: &mut u64,
) -> Result<(), ExtError> {
    let n = usize::from(h.entries);
    let end_of_fs = p.sb.blocks_count;
    let next_logical = |found: &Vec<Run>| found.last().map_or(0, |r| r.logical + r.len);
    if h.depth == 0 {
        for i in 0..n {
            let o = 12 + 12 * i;
            let lblk = u64::from(le32(node, o));
            let raw_len = le16(node, o + 4);
            let (len, unwritten) = if raw_len > INIT_MAX_LEN {
                (u64::from(raw_len - INIT_MAX_LEN), true)
            } else {
                (u64::from(raw_len), false)
            };
            let phys = (u64::from(le16(node, o + 6)) << 32) | u64::from(le32(node, o + 8));
            if lblk < next_logical(found) || lblk >= limit {
                issues.push(MapIssue::ExtentOrder { logical: lblk });
                continue;
            }
            if len == 0 || phys == 0 || phys.checked_add(len).is_none_or(|e| e > end_of_fs) {
                issues.push(MapIssue::ExtentOutside {
                    logical: lblk,
                    physical: phys,
                    len,
                });
                found.push(Run {
                    logical: lblk,
                    len: len.max(1),
                    kind: RunKind::Unmapped,
                });
                continue;
            }
            found.push(Run {
                logical: lblk,
                len,
                kind: RunKind::Mapped {
                    physical: phys,
                    unwritten,
                    suspect,
                },
            });
            if found.len() > MAX_RUNS {
                issues.push(MapIssue::TooManyRuns);
                return Ok(());
            }
        }
        return Ok(());
    }
    let bs = p.sb.block_size as usize;
    for i in 0..n {
        let o = 12 + 12 * i;
        let lblk = u64::from(le32(node, o));
        let child = u64::from(le32(node, o + 4)) | (u64::from(le16(node, o + 8)) << 32);
        let child_limit = if i + 1 < n {
            u64::from(le32(node, o + 12)).min(limit)
        } else {
            limit
        };
        if lblk < next_logical(found) || lblk >= limit || child_limit < lblk {
            issues.push(MapIssue::ExtentOrder { logical: lblk });
            continue;
        }
        let unmapped = |found: &mut Vec<Run>| {
            let end = child_limit.min(p.blocks.max(lblk + 1));
            found.push(Run {
                logical: lblk,
                len: end.saturating_sub(lblk).max(1),
                kind: RunKind::Unmapped,
            });
        };
        if child == 0 || child >= end_of_fs {
            issues.push(MapIssue::ExtentOutside {
                logical: lblk,
                physical: child,
                len: 1,
            });
            unmapped(found);
            continue;
        }
        if lblk >= p.blocks {
            break;
        }
        let mut s = suspect;
        *meta += 1;
        let Some(data) = map_block(src, child, p, issues, &mut s)? else {
            unmapped(found);
            continue;
        };
        let cap = (bs - 12) / 12;
        let ch = match header(&data, cap) {
            Ok(ch) if ch.depth + 1 == h.depth => ch,
            Ok(_) => {
                issues.push(MapIssue::ExtentHeader {
                    block: Some(child),
                    reason: "profundidad incoherente",
                });
                unmapped(found);
                continue;
            }
            Err(reason) => {
                issues.push(MapIssue::ExtentHeader {
                    block: Some(child),
                    reason,
                });
                unmapped(found);
                continue;
            }
        };
        if let Some(seed) = p.csum_seed {
            let tail = 12 + 12 * usize::from(ch.max);
            if tail + 4 <= data.len()
                && crate::crc::crc32c_raw(seed, &data[..tail]) != le32(&data, tail)
            {
                issues.push(MapIssue::ExtentChecksum { block: child });
            }
        }
        walk_node(
            src,
            &data,
            &ch,
            Some(child),
            child_limit,
            s,
            p,
            found,
            issues,
            meta,
        )?;
        if found.len() > MAX_RUNS {
            return Ok(());
        }
    }
    let _ = at;
    Ok(())
}

/// Mapa de un inodo con punteros directos e indirectos.
pub(crate) fn map_indirect(
    src: &dyn BlockSource,
    iblock: &[u8; 60],
    p: &MapParams<'_>,
) -> Result<BlockMap, ExtError> {
    let mut issues = Vec::new();
    let mut acc = Acc {
        runs: Vec::new(),
        full: false,
    };
    let mut meta = 0u64;
    let per = u64::from(p.sb.block_size / 4);
    let ptr = |i: usize| u64::from(le32(iblock, 4 * i));
    let mut logical = 0u64;
    for i in 0..12 {
        if logical >= p.blocks {
            break;
        }
        leaf(ptr(i), logical, p, &mut acc, &mut issues, false);
        logical += 1;
    }
    let mut span = per;
    for (level, slot) in [(1u32, 12usize), (2, 13), (3, 14)] {
        if logical >= p.blocks || acc.full {
            break;
        }
        indirect(
            src,
            ptr(slot),
            level,
            logical,
            span,
            p,
            &mut acc,
            &mut issues,
            &mut meta,
            false,
        )?;
        logical = logical.saturating_add(span);
        span = span.saturating_mul(per);
    }
    let runs = finish(acc.runs, p, &mut issues);
    if acc.full && !issues.contains(&MapIssue::TooManyRuns) {
        issues.push(MapIssue::TooManyRuns);
    }
    Ok(BlockMap {
        runs,
        issues,
        meta_blocks: meta,
    })
}

fn leaf(
    ptr: u64,
    logical: u64,
    p: &MapParams<'_>,
    acc: &mut Acc,
    issues: &mut Vec<MapIssue>,
    suspect: bool,
) {
    let kind = if ptr == 0 {
        RunKind::Hole
    } else if ptr >= p.sb.blocks_count {
        issues.push(MapIssue::PointerOutside {
            logical,
            pointer: ptr,
        });
        RunKind::Unmapped
    } else {
        RunKind::Mapped {
            physical: ptr,
            unwritten: false,
            suspect,
        }
    };
    if !matches!(kind, RunKind::Hole) {
        acc.push(Run {
            logical,
            len: 1,
            kind,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn indirect(
    src: &dyn BlockSource,
    ptr: u64,
    level: u32,
    logical: u64,
    span: u64,
    p: &MapParams<'_>,
    acc: &mut Acc,
    issues: &mut Vec<MapIssue>,
    meta: &mut u64,
    suspect: bool,
) -> Result<(), ExtError> {
    if ptr == 0 || logical >= p.blocks {
        return Ok(());
    }
    let cover = span.min(p.blocks - logical);
    if ptr >= p.sb.blocks_count {
        issues.push(MapIssue::PointerOutside {
            logical,
            pointer: ptr,
        });
        acc.push(Run {
            logical,
            len: cover,
            kind: RunKind::Unmapped,
        });
        return Ok(());
    }
    *meta += 1;
    let mut s = suspect;
    let Some(data) = map_block(src, ptr, p, issues, &mut s)? else {
        acc.push(Run {
            logical,
            len: cover,
            kind: RunKind::Unmapped,
        });
        return Ok(());
    };
    let per = u64::from(p.sb.block_size / 4);
    let child_span = span / per;
    for i in 0..per as usize {
        let l = logical + i as u64 * child_span;
        if l >= p.blocks || acc.full {
            break;
        }
        let q = u64::from(le32(&data, 4 * i));
        if level == 1 {
            leaf(q, l, p, acc, issues, s);
        } else {
            indirect(src, q, level - 1, l, child_span, p, acc, issues, meta, s)?;
        }
    }
    Ok(())
}
