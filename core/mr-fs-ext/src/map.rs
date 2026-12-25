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
//! Los huecos de un fichero vivo solo son ceros fiables si el mapa que los deja es coherente: con
//! extents descartados, nodos dañados o con la suma incorrecta, o un límite alcanzado, lo que falta
//! es `Unmapped`.
//!
//! **Memoria y trabajo acotados**: como mucho [`MAX_RUNS`] tramos por fichero (los contiguos se
//! unen), profundidad máxima 5 del árbol de extents (la del núcleo), [`MAX_MAP_BLOCKS`] bloques de
//! mapa por fichero, cada uno leído una sola vez (uno repetido es un mapa dañado: su rama queda sin
//! mapa), y [`MAX_MAP_ISSUES`] problemas detallados (el resto se cuenta).

use std::collections::HashSet;
use std::fmt;

use crate::read::{le16, le32};
use crate::superblock::Superblock;
use crate::ExtError;

/// Máximo de tramos por fichero.
pub const MAX_RUNS: usize = 1 << 20;
/// Máximo de bloques del árbol o indirectos por fichero. El mayor fichero con punteros necesita
/// unos 2^21 (bloques de 8 KiB: 2^32 bloques de datos y 2048 punteros por bloque).
pub const MAX_MAP_BLOCKS: u64 = 1 << 22;
/// Máximo de problemas del mapa que se guardan uno a uno.
pub const MAX_MAP_ISSUES: usize = 1000;
/// Bloques lógicos que admite un inodo con extents (`ee_block` de 32 bits).
const MAX_EXTENT_BLOCKS: u64 = u32::MAX as u64;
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
    /// Bloque del árbol o indirecto ya usado en el mismo mapa (ciclo o puntero dañado).
    MapBlockRepeated { block: u64 },
    /// Demasiados bloques de mapa: el resto queda sin mapa.
    TooManyMapBlocks,
    /// Más problemas de los que se guardan.
    MoreIssues { count: u64 },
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
            MapIssue::MapBlockRepeated { .. } => "map_block_repeated",
            MapIssue::TooManyMapBlocks => "too_many_map_blocks",
            MapIssue::MoreIssues { .. } => "more_map_issues",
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
            MapIssue::MapBlockRepeated { block } => write!(
                f,
                "el bloque del mapa {block} aparece más de una vez en el mismo fichero: su rama queda sin mapa"
            ),
            MapIssue::TooManyMapBlocks => {
                write!(f, "demasiados bloques de mapa: el resto queda sin mapa")
            }
            MapIssue::MoreIssues { count } => {
                write!(f, "{count} problemas más del mapa (no se detallan)")
            }
        }
    }
}

impl MapIssue {
    /// `true` si el problema quita validez a los huecos: puede faltar algo del mapa sin que se
    /// sepa dónde.
    fn hides_blocks(&self) -> bool {
        matches!(
            self,
            MapIssue::ExtentHeader { .. }
                | MapIssue::ExtentOutside { .. }
                | MapIssue::ExtentOrder { .. }
                | MapIssue::ExtentChecksum { .. }
                | MapIssue::TooManyRuns
                | MapIssue::MapBlockRepeated { .. }
                | MapIssue::TooManyMapBlocks
        )
    }
}

/// Problemas de un mapa: los primeros [`MAX_MAP_ISSUES`] y el recuento del resto.
#[derive(Default)]
struct Issues {
    list: Vec<MapIssue>,
    more: u64,
    hides_blocks: bool,
    too_many_runs: bool,
    too_many_blocks: bool,
}

impl Issues {
    fn push(&mut self, i: MapIssue) {
        self.hides_blocks |= i.hides_blocks();
        // Los límites se anotan una vez y siempre se guardan.
        let seen = match i {
            MapIssue::TooManyRuns => Some(&mut self.too_many_runs),
            MapIssue::TooManyMapBlocks => Some(&mut self.too_many_blocks),
            _ => None,
        };
        match seen {
            Some(true) => {}
            Some(s) => {
                *s = true;
                self.list.push(i);
            }
            None if self.list.len() < MAX_MAP_ISSUES => self.list.push(i),
            None => self.more += 1,
        }
    }

    fn into_vec(mut self) -> Vec<MapIssue> {
        if self.more > 0 {
            self.list.push(MapIssue::MoreIssues { count: self.more });
        }
        self.list
    }
}

/// Bloques lógicos que puede tener un inodo según su tipo de mapa.
pub(crate) fn max_blocks(sb: &Superblock, extents: bool) -> u64 {
    if extents {
        return MAX_EXTENT_BLOCKS;
    }
    let per = u64::from(sb.block_size / 4);
    (12 + per + per * per + per * per * per).min(MAX_EXTENT_BLOCKS)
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
    /// La suma del inodo es incorrecta: los huecos de su mapa tampoco son de fiar.
    pub unverified: bool,
    /// Límite de bloques de mapa ([`MAX_MAP_BLOCKS`]).
    pub max_map_blocks: u64,
    /// Cancelación (se consulta en cada bloque de mapa).
    pub cancelled: &'a dyn Fn() -> bool,
}

/// Normaliza los tramos encontrados (ordenados por bloque lógico) para que cubran exactamente
/// `[0, blocks)`: los huecos son `Hole` en un vivo con el mapa coherente y `Unmapped` en un borrado o
/// si el mapa tiene un problema que puede haber escondido bloques.
fn finish(found: Vec<Run>, p: &MapParams<'_>, issues: &mut Issues) -> Vec<Run> {
    let gap = if p.deleted || p.unverified || issues.hides_blocks {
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
    issues: &mut Issues,
    seen: &mut HashSet<u64>,
    suspect: &mut bool,
) -> Result<Option<Vec<u8>>, ExtError> {
    if (p.cancelled)() {
        return Err(ExtError::Cancelled);
    }
    if seen.contains(&b) {
        issues.push(MapIssue::MapBlockRepeated { block: b });
        return Ok(None);
    }
    if seen.len() as u64 >= p.max_map_blocks {
        issues.push(MapIssue::TooManyMapBlocks);
        return Ok(None);
    }
    seen.insert(b);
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
    let mut issues = Issues::default();
    let mut found = Vec::new();
    let mut seen = HashSet::new();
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
                &mut seen,
            )?;
        }
    }
    let runs = finish(found, p, &mut issues);
    Ok(BlockMap {
        runs,
        issues: issues.into_vec(),
        meta_blocks: seen.len() as u64,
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
    issues: &mut Issues,
    seen: &mut HashSet<u64>,
) -> Result<(), ExtError> {
    let n = usize::from(h.entries);
    let end_of_fs = p.sb.blocks_count;
    let next_logical = |found: &Vec<Run>| found.last().map_or(0, |r| r.logical + r.len);
    if h.depth == 0 {
        for i in 0..n {
            if found.len() > MAX_RUNS {
                issues.push(MapIssue::TooManyRuns);
                return Ok(());
            }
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
        }
        return Ok(());
    }
    let bs = p.sb.block_size as usize;
    for i in 0..n {
        if found.len() > MAX_RUNS {
            issues.push(MapIssue::TooManyRuns);
            return Ok(());
        }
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
        let Some(data) = map_block(src, child, p, issues, seen, &mut s)? else {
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
            seen,
        )?;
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
    let mut issues = Issues::default();
    let mut acc = Acc {
        runs: Vec::new(),
        full: false,
    };
    let mut seen = HashSet::new();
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
            &mut seen,
            false,
        )?;
        logical = logical.saturating_add(span);
        span = span.saturating_mul(per);
    }
    if acc.full {
        issues.push(MapIssue::TooManyRuns);
    }
    let runs = finish(acc.runs, p, &mut issues);
    Ok(BlockMap {
        runs,
        issues: issues.into_vec(),
        meta_blocks: seen.len() as u64,
    })
}

fn leaf(
    ptr: u64,
    logical: u64,
    p: &MapParams<'_>,
    acc: &mut Acc,
    issues: &mut Issues,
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
    issues: &mut Issues,
    seen: &mut HashSet<u64>,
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
    let mut s = suspect;
    let Some(data) = map_block(src, ptr, p, issues, seen, &mut s)? else {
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
            indirect(src, q, level - 1, l, child_span, p, acc, issues, seen, s)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::superblock::{parse_superblock, tests::minimal, SuperMode};

    const PER_LEAF: u64 = (65536 - 12) / 12;

    fn header_bytes(b: &mut [u8], entries: u64, max: u64, depth: u16) {
        b[0..2].copy_from_slice(&EXTENT_MAGIC.to_le_bytes());
        b[2..4].copy_from_slice(&(entries as u16).to_le_bytes());
        b[4..6].copy_from_slice(&(max as u16).to_le_bytes());
        b[6..8].copy_from_slice(&depth.to_le_bytes());
    }

    fn index(b: &mut [u8], i: u64, lblk: u64, child: u64) {
        let o = 12 + 12 * i as usize;
        b[o..o + 4].copy_from_slice(&(lblk as u32).to_le_bytes());
        b[o + 4..o + 8].copy_from_slice(&(child as u32).to_le_bytes());
    }

    /// Bloque 1: índice con `leaves` hojas (bloques 10 y siguientes) llenas de extents de un
    /// bloque, todos contiguos.
    struct Contiguous {
        leaves: u64,
    }

    impl BlockSource for Contiguous {
        fn block(&self, b: u64) -> Result<BlockData, ExtError> {
            let mut d = vec![0u8; 65536];
            if b == 1 {
                header_bytes(&mut d, self.leaves, PER_LEAF, 1);
                for i in 0..self.leaves {
                    index(&mut d, i, i * PER_LEAF, 10 + i);
                }
            } else {
                header_bytes(&mut d, PER_LEAF, PER_LEAF, 0);
                for i in 0..PER_LEAF {
                    let l = (b - 10) * PER_LEAF + i;
                    let o = 12 + 12 * i as usize;
                    d[o..o + 4].copy_from_slice(&(l as u32).to_le_bytes());
                    d[o + 4] = 1;
                    d[o + 8..o + 12].copy_from_slice(&(1000 + l as u32).to_le_bytes());
                }
            }
            Ok(BlockData::Ok(d))
        }
        fn block_alloc(&self, _: u64) -> Result<Alloc, ExtError> {
            Ok(Alloc::Used)
        }
    }

    fn big_superblock() -> Superblock {
        let mut sb = parse_superblock(&minimal(), SuperMode::Tolerant).unwrap();
        sb.block_size = 65536;
        sb.blocks_count = 1 << 32;
        sb
    }

    /// Lista de extents por encima de `MAX_RUNS`: el resto del fichero vivo queda sin mapa.
    #[test]
    fn the_tail_after_too_many_extents_is_unmapped() {
        let sb = big_superblock();
        let leaves = MAX_RUNS as u64 / PER_LEAF + 2;
        let blocks = leaves * PER_LEAF;
        let mut root = [0u8; 60];
        header_bytes(&mut root, 1, 4, 2);
        index(&mut root, 0, 0, 1);
        let p = MapParams {
            sb: &sb,
            blocks,
            deleted: false,
            csum_seed: None,
            unverified: false,
            max_map_blocks: MAX_MAP_BLOCKS,
            cancelled: &|| false,
        };
        let m = map_extents(&Contiguous { leaves }, &root, &p).unwrap();
        assert!(m.issues.contains(&MapIssue::TooManyRuns));
        let last = m.runs.last().unwrap();
        assert_eq!(last.kind, RunKind::Unmapped);
        assert_eq!(last.logical + last.len, blocks);
    }

    /// Bloque de punteros `b`: todos apuntan a bloques distintos según `b`.
    struct Fan;

    impl BlockSource for Fan {
        fn block(&self, b: u64) -> Result<BlockData, ExtError> {
            let mut d = vec![0u8; 1024];
            for i in 0..256u64 {
                let v = (100 + (b % 1000) * 256 + i) as u32;
                d[4 * i as usize..4 * i as usize + 4].copy_from_slice(&v.to_le_bytes());
            }
            Ok(BlockData::Ok(d))
        }
        fn block_alloc(&self, _: u64) -> Result<Alloc, ExtError> {
            Ok(Alloc::Used)
        }
    }

    #[test]
    fn map_block_budget_and_cancellation() {
        let mut sb = parse_superblock(&minimal(), SuperMode::Tolerant).unwrap();
        sb.blocks_count = 1 << 32;
        let mut root = [0u8; 60];
        root[52] = 1; // doble indirecto en el bloque 1
        let p = MapParams {
            sb: &sb,
            blocks: 12 + 256 + 65536,
            deleted: false,
            csum_seed: None,
            unverified: false,
            max_map_blocks: 10,
            cancelled: &|| false,
        };
        let m = map_indirect(&Fan, &root, &p).unwrap();
        assert_eq!(m.meta_blocks, 10);
        assert_eq!(m.issues, vec![MapIssue::TooManyMapBlocks]);
        assert_eq!(m.runs.last().unwrap().kind, RunKind::Unmapped);
        let p = MapParams {
            cancelled: &|| true,
            ..p
        };
        assert!(matches!(
            map_indirect(&Fan, &root, &p),
            Err(ExtError::Cancelled)
        ));
    }
}
