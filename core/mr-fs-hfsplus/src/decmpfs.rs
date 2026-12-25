//! Atributos extendidos (TN1150, «Attributes File») y compresión decmpfs.
//!
//! **Atributos**: clave `fileID`, `startBlock`, nombre; registros en línea (`0x10`), con fork
//! (`0x20`) o de tramos adicionales (`0x30`).
//!
//! **decmpfs** (fichero con `UF_COMPRESSED` y el atributo `com.apple.decmpfs`; cabecera pública de
//! `decmpfs.h` en el código abierto de XNU): `magic` «cmpf» (little-endian), tipo y tamaño sin
//! comprimir. Tipos que se leen:
//!
//! | Tipo | Datos | Lectura |
//! |---|---|---|
//! | 1 | sin comprimir, en el atributo | sí |
//! | 3 | zlib en el atributo (si el primer byte tiene los 4 bits bajos a 1, sin comprimir) | sí, hasta [`MAX_INLINE_SIZE`] |
//! | 4 | zlib en el fork de recursos, bloques de 64 KiB con tabla de desplazamientos | sí, bloque a bloque |
//! | otros (LZVN, LZFSE...) | | se detectan y se informan; sus bytes son `undecodable` |
//!
//! Un bloque con algún byte comprimido no fiable se entrega como el estado de esos bytes (con su
//! LBA) y nunca se intenta descomprimir; un bloque que no se descomprime o no da el tamaño que
//! toca es `undecodable` (patrón).

use std::fmt;

use mr_io::BlockDevice;

use crate::fork::{
    read_layout, Chunk, ChunkBuilder, ForkLayout, RangeState, DEFAULT_FILL, MAX_READ,
};
use crate::header::ForkData;
use crate::read::{be16, be32};
use crate::HfsError;

/// Nombre del atributo.
pub const DECMPFS_ATTR: &str = "com.apple.decmpfs";
/// «cmpf» leído como little-endian.
pub const DECMPFS_MAGIC: u32 = 0x636D_7066;
/// Tamaño de bloque de los tipos con fork de recursos.
pub const BLOCK: u64 = 0x10000;
/// Máximo de bytes descomprimidos de un atributo en línea.
pub const MAX_INLINE_SIZE: u64 = 16 << 20;
/// Máximo de bloques de la tabla de un fork de recursos.
pub const MAX_BLOCKS: u64 = 1 << 20;

/// Clave de un atributo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrKey {
    pub file_id: u32,
    pub start_block: u32,
    pub name: Vec<u16>,
}

/// Interpreta la clave del árbol de atributos (con su campo de longitud).
pub fn parse_attr_key(k: &[u8]) -> Option<AttrKey> {
    if k.len() < 14 {
        return None;
    }
    let key_len = usize::from(be16(k, 0));
    let n = usize::from(be16(k, 12));
    if n > 127 || 12 + 2 * n > key_len || k.len() < 2 + key_len {
        return None;
    }
    Some(AttrKey {
        file_id: be32(k, 4),
        start_block: be32(k, 8),
        name: (0..n).map(|i| be16(k, 14 + 2 * i)).collect(),
    })
}

/// Valor de un atributo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrValue {
    Inline(Vec<u8>),
    Fork(ForkData),
    /// Tramos adicionales de un atributo con fork (no se usan: los atributos grandes de decmpfs no
    /// existen en la práctica).
    Extents,
}

/// Interpreta el valor de un registro del árbol de atributos.
pub fn parse_attr_value(v: &[u8]) -> Option<AttrValue> {
    if v.len() < 4 {
        return None;
    }
    match be32(v, 0) {
        0x10 => {
            if v.len() < 16 {
                return None;
            }
            let n = be32(v, 12) as usize;
            v.get(16..16usize.checked_add(n)?)
                .map(|d| AttrValue::Inline(d.to_vec()))
        }
        0x20 if v.len() >= 8 + ForkData::SIZE => Some(AttrValue::Fork(ForkData::parse(v, 8))),
        0x30 => Some(AttrValue::Extents),
        _ => None,
    }
}

/// Cabecera de decmpfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecmpfsHeader {
    pub kind: u32,
    pub size: u64,
}

/// Interpreta los 16 bytes de cabecera.
pub fn parse_header(x: &[u8]) -> Option<DecmpfsHeader> {
    if x.len() < 16 {
        return None;
    }
    let le32 = |at: usize| u32::from_le_bytes([x[at], x[at + 1], x[at + 2], x[at + 3]]);
    if le32(0) != DECMPFS_MAGIC {
        return None;
    }
    Some(DecmpfsHeader {
        kind: le32(4),
        size: u64::from(le32(8)) | (u64::from(le32(12)) << 32),
    })
}

/// Método de compresión.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    InlineRaw,
    InlineZlib,
    ResourceZlib,
    Unsupported(u32),
}

impl Method {
    pub fn from_kind(k: u32) -> Method {
        match k {
            1 => Method::InlineRaw,
            3 => Method::InlineZlib,
            4 => Method::ResourceZlib,
            k => Method::Unsupported(k),
        }
    }

    pub fn code(self) -> String {
        match self {
            Method::InlineRaw => "inline_raw".into(),
            Method::InlineZlib => "inline_zlib".into(),
            Method::ResourceZlib => "resource_zlib".into(),
            Method::Unsupported(k) => format!("unsupported_{k}"),
        }
    }
}

/// Problema de un fichero comprimido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressionIssue {
    /// `UF_COMPRESSED` sin atributo `com.apple.decmpfs` (el árbol se leyó y no está).
    AttributeMissing,
    /// No se sabe si hay atributo o cuál es: árbol inutilizable, nodo ilegible o valor dañado.
    AttributeUnreadable(String),
    /// Sin datos descomprimibles y con un tamaño declarado mayor que el volumen.
    SizeImplausible(u64),
    /// Atributo sin la cabecera «cmpf».
    BadHeader,
    Unsupported(u32),
    /// Datos en línea que no se descomprimen o no dan el tamaño.
    InlineUndecodable,
    /// Tamaño mayor que el admitido para datos en línea.
    InlineTooLarge(u64),
    /// Tabla de bloques del fork de recursos ilegible o no coherente.
    BlockTable(String),
}

impl CompressionIssue {
    pub fn code(&self) -> &'static str {
        match self {
            CompressionIssue::AttributeMissing => "decmpfs_attribute_missing",
            CompressionIssue::AttributeUnreadable(_) => "decmpfs_attribute_unreadable",
            CompressionIssue::SizeImplausible(_) => "decmpfs_size_implausible",
            CompressionIssue::BadHeader => "decmpfs_bad_header",
            CompressionIssue::Unsupported(_) => "decmpfs_unsupported",
            CompressionIssue::InlineUndecodable => "decmpfs_inline_undecodable",
            CompressionIssue::InlineTooLarge(_) => "decmpfs_inline_too_large",
            CompressionIssue::BlockTable(_) => "decmpfs_block_table",
        }
    }
}

impl fmt::Display for CompressionIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompressionIssue::AttributeMissing => {
                write!(f, "comprimido sin el atributo com.apple.decmpfs")
            }
            CompressionIssue::AttributeUnreadable(e) => {
                write!(f, "no se pudo leer el atributo com.apple.decmpfs: {e}")
            }
            CompressionIssue::SizeImplausible(n) => {
                write!(f, "tamaño sin comprimir de {n} B, mayor que el volumen")
            }
            CompressionIssue::BadHeader => write!(f, "cabecera decmpfs no válida"),
            CompressionIssue::Unsupported(k) => {
                write!(f, "compresión decmpfs de tipo {k} no admitida")
            }
            CompressionIssue::InlineUndecodable => {
                write!(f, "los datos comprimidos del atributo no se descomprimen")
            }
            CompressionIssue::InlineTooLarge(n) => {
                write!(f, "{n} B sin comprimir en un atributo (demasiado)")
            }
            CompressionIssue::BlockTable(e) => write!(f, "tabla de bloques: {e}"),
        }
    }
}

/// Disposición de un fichero comprimido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedLayout {
    pub method: Method,
    /// Tamaño sin comprimir.
    pub size: u64,
    /// Datos ya descomprimidos (tipos en línea); `None` si no se pudieron obtener.
    pub inline: Option<Vec<u8>>,
    /// Tipo 4: fork de recursos y tabla `(desplazamiento absoluto en el fork, longitud)`.
    pub resource: Option<ForkLayout>,
    pub blocks: Vec<(u64, u32)>,
    pub issues: Vec<CompressionIssue>,
}

impl CompressedLayout {
    /// `true` si ni siquiera se conoce el tamaño: no hay contenido que entregar (tamaño 0 no
    /// significa fichero vacío).
    pub fn size_unknown(&self) -> bool {
        self.issues.iter().any(|i| {
            matches!(
                i,
                CompressionIssue::AttributeMissing
                    | CompressionIssue::AttributeUnreadable(_)
                    | CompressionIssue::BadHeader
                    | CompressionIssue::SizeImplausible(_)
            )
        })
    }
}

fn inflate(src: &[u8], limit: usize) -> Option<Vec<u8>> {
    if src.first().is_some_and(|b| b & 0x0F == 0x0F) {
        return Some(src[1..].to_vec());
    }
    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, limit).ok()
}

/// Disposición a partir del atributo (`attr` = valor completo del atributo o por qué no lo hay).
/// `max_size` = tamaño máximo creíble cuando no hay datos que lo confirmen.
pub(crate) fn layout(
    dev: &dyn BlockDevice,
    base: u64,
    attr: Result<&[u8], CompressionIssue>,
    resource: ForkLayout,
    max_size: u64,
    retries: u32,
) -> Result<CompressedLayout, HfsError> {
    let mut l = CompressedLayout {
        method: Method::Unsupported(0),
        size: 0,
        inline: None,
        resource: None,
        blocks: Vec::new(),
        issues: Vec::new(),
    };
    let attr = match attr {
        Ok(a) => a,
        Err(i) => {
            l.issues.push(i);
            return Ok(l);
        }
    };
    let Some(h) = parse_header(attr) else {
        l.issues.push(CompressionIssue::BadHeader);
        return Ok(l);
    };
    l.method = Method::from_kind(h.kind);
    l.size = h.size;
    let payload = &attr[16..];
    match l.method {
        Method::InlineRaw | Method::InlineZlib => {
            let data = if h.size > MAX_INLINE_SIZE {
                None
            } else if l.method == Method::InlineRaw {
                Some(payload.to_vec())
            } else {
                inflate(payload, h.size as usize)
            };
            match data {
                Some(d) if d.len() as u64 == h.size => l.inline = Some(d),
                None if h.size > MAX_INLINE_SIZE => {
                    l.issues.push(CompressionIssue::InlineTooLarge(h.size))
                }
                _ => l.issues.push(CompressionIssue::InlineUndecodable),
            }
        }
        Method::ResourceZlib => match block_table(dev, base, &resource, h.size, retries)? {
            Ok(t) => {
                l.blocks = t;
                l.resource = Some(resource);
            }
            Err(e) => l.issues.push(CompressionIssue::BlockTable(e)),
        },
        Method::Unsupported(k) => l.issues.push(CompressionIssue::Unsupported(k)),
    }
    if l.inline.is_none() && l.resource.is_none() && l.size > max_size {
        l.issues.push(CompressionIssue::SizeImplausible(l.size));
        l.size = 0;
    }
    Ok(l)
}

/// Lee bytes del fork de recursos exigiendo que sean fiables.
fn trusted(
    dev: &dyn BlockDevice,
    base: u64,
    r: &ForkLayout,
    off: u64,
    len: usize,
    retries: u32,
) -> Result<Result<Vec<u8>, String>, HfsError> {
    if off.checked_add(len as u64).is_none_or(|e| e > r.size) {
        return Ok(Err(format!(
            "{len} B en {off} fuera del fork de {} B",
            r.size
        )));
    }
    let c = read_layout(dev, base, r, off, len, DEFAULT_FILL, retries)?;
    if !c.all_trustworthy() {
        return Ok(Err(format!("bytes no fiables en {off}")));
    }
    Ok(Ok(c.data))
}

fn block_table(
    dev: &dyn BlockDevice,
    base: u64,
    r: &ForkLayout,
    size: u64,
    retries: u32,
) -> Result<Result<Vec<(u64, u32)>, String>, HfsError> {
    let head = match trusted(dev, base, r, 0, 16, retries)? {
        Ok(h) => h,
        Err(e) => return Ok(Err(e)),
    };
    let data_off = u64::from(be32(&head, 0));
    let count_at = data_off + 4;
    let c = match trusted(dev, base, r, count_at, 4, retries)? {
        Ok(c) => c,
        Err(e) => return Ok(Err(e)),
    };
    let count = u64::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
    let want = size.div_ceil(BLOCK);
    if count != want || count > MAX_BLOCKS {
        return Ok(Err(format!("{count} bloques y el tamaño pide {want}")));
    }
    let n = (count * 8) as usize;
    if n == 0 {
        return Ok(Ok(Vec::new()));
    }
    if n > MAX_READ {
        return Ok(Err("tabla demasiado grande".into()));
    }
    let t = match trusted(dev, base, r, count_at + 4, n, retries)? {
        Ok(t) => t,
        Err(e) => return Ok(Err(e)),
    };
    let le = |at: usize| u32::from_le_bytes([t[at], t[at + 1], t[at + 2], t[at + 3]]);
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        let off = count_at + u64::from(le(8 * i));
        let len = le(8 * i + 4);
        if len == 0 || u64::from(len) > 2 * BLOCK || off + u64::from(len) > r.size {
            return Ok(Err(format!("bloque {i} fuera del fork o de tamaño {len}")));
        }
        out.push((off, len));
    }
    Ok(Ok(out))
}

/// Lee `len` bytes descomprimidos desde `offset`.
pub(crate) fn read_compressed(
    dev: &dyn BlockDevice,
    base: u64,
    l: &CompressedLayout,
    offset: u64,
    len: usize,
    fill: [u8; 4],
    retries: u32,
) -> Result<Chunk, HfsError> {
    if len > MAX_READ {
        return Err(HfsError::ReadTooLarge { len, max: MAX_READ });
    }
    let end = offset.saturating_add(len as u64).min(l.size);
    let mut b = ChunkBuilder::new(offset, end.saturating_sub(offset) as usize, fill);
    if offset >= end {
        return Ok(b.finish());
    }
    if let Some(d) = &l.inline {
        b.bytes(&d[offset as usize..end as usize], RangeState::Data);
        return Ok(b.finish());
    }
    let Some(r) = &l.resource else {
        b.pattern(end - offset, RangeState::Undecodable, None);
        return Ok(b.finish());
    };
    let mut pos = offset;
    while pos < end {
        let i = pos / BLOCK;
        let bstart = i * BLOCK;
        let bend = (bstart + BLOCK).min(l.size);
        let to = bend.min(end);
        let Some(&(off, clen)) = l.blocks.get(i as usize) else {
            b.pattern(to - pos, RangeState::Undecodable, None);
            pos = to;
            continue;
        };
        let c = read_layout(dev, base, r, off, clen as usize, fill, retries)?;
        if let Some(bad) = c.ranges.iter().find(|x| !x.state.is_trustworthy()) {
            b.pattern(to - pos, bad.state, bad.lbas);
            pos = to;
            continue;
        }
        match inflate(&c.data, BLOCK as usize) {
            Some(d) if d.len() as u64 == bend - bstart => {
                b.bytes(
                    &d[(pos - bstart) as usize..(to - bstart) as usize],
                    RangeState::Data,
                );
            }
            _ => b.pattern(to - pos, RangeState::Undecodable, None),
        }
        pos = to;
    }
    Ok(b.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_values_and_inline_data() {
        let mut a = Vec::new();
        a.extend_from_slice(&DECMPFS_MAGIC.to_le_bytes());
        a.extend_from_slice(&3u32.to_le_bytes());
        a.extend_from_slice(&5u64.to_le_bytes());
        let h = parse_header(&a).unwrap();
        assert_eq!((h.kind, h.size), (3, 5));
        assert!(parse_header(&a[..10]).is_none());
        assert_eq!(Method::from_kind(8).code(), "unsupported_8");
        let z = miniz_oxide::deflate::compress_to_vec_zlib(b"hello", 6);
        assert_eq!(inflate(&z, 5).unwrap(), b"hello");
        assert_eq!(inflate(&[0xFF, b'h', b'i'], 5).unwrap(), b"hi");
        assert!(inflate(&[0x78, 0x00, 0x01], 5).is_none());
        let mut v = vec![0u8; 16];
        v[3] = 0x10;
        v[15] = 3;
        v.extend_from_slice(b"abc");
        assert_eq!(
            parse_attr_value(&v),
            Some(AttrValue::Inline(b"abc".to_vec()))
        );
        v[15] = 200;
        assert_eq!(parse_attr_value(&v), None);
        assert_eq!(parse_attr_value(&[0, 0, 0, 0x30]), Some(AttrValue::Extents));
        let mut k = vec![0u8; 14];
        k[1] = 12 + 2;
        k[7] = 9;
        k[13] = 1;
        k.extend_from_slice(&[0, b'x']);
        let ak = parse_attr_key(&k).unwrap();
        assert_eq!((ak.file_id, ak.name), (9, vec![0x78]));
        assert!(parse_attr_key(&k[..10]).is_none());
    }
}
