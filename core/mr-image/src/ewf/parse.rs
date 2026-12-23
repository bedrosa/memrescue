//! Estructuras fijas de EWF-E01 (documentación pública del formato EWF del proyecto libewf,
//! «Expert Witness Compression Format specification»): cabecera de fichero, descriptor de sección,
//! volumen, cabecera de tabla, hash, digest, error2 y texto de las secciones header/header2.
//!
//! Funciones puras sobre `&[u8]`: no leen ficheros, no reservan más de lo que reciben (salvo el
//! texto descomprimido de los metadatos, acotado) y devuelven `Err(motivo)` ante cualquier
//! incoherencia, nunca un pánico. Todas se prueban con entradas alteradas al azar (`tests.rs`).

/// Firma de EWF versión 1 (E01 y S01).
pub const SIGNATURE_EVF: [u8; 8] = *b"EVF\x09\x0d\x0a\xff\x00";
/// Firma de EWF-L01 (pruebas lógicas de EnCase).
pub const SIGNATURE_LVF: [u8; 8] = *b"LVF\x09\x0d\x0a\xff\x00";
/// Firma de EWF versión 2 (Ex01).
pub const SIGNATURE_EVF2: [u8; 8] = *b"EVF2\r\n\x81\x00";
/// Firma de EWF versión 2 lógica (Lx01).
pub const SIGNATURE_LEF2: [u8; 8] = *b"LEF2\r\n\x81\x00";

/// Bytes de la cabecera de un segmento (firma, inicio de campos, número de segmento, fin).
pub const FILE_HEADER_LEN: u64 = 13;
/// Bytes del descriptor de sección.
pub const DESCRIPTOR_LEN: u64 = 76;
/// Bytes de los datos de la sección de volumen de EnCase, FTK Imager y linen.
pub const VOLUME_E01_LEN: usize = 1052;
/// Bytes de los datos de la sección de volumen de la especificación original (SMART).
pub const VOLUME_EWF_LEN: usize = 94;
/// Bytes de la cabecera de una tabla de trozos.
pub const TABLE_HEADER_LEN: u64 = 24;
/// Bytes de la cabecera de la sección error2.
pub const ERROR2_HEADER_LEN: usize = 520;
/// Bit de una entrada de tabla que indica un trozo comprimido.
pub const ENTRY_COMPRESSED: u32 = 0x8000_0000;
/// Máscara del desplazamiento de una entrada de tabla.
pub const ENTRY_OFFSET_MASK: u32 = 0x7FFF_FFFF;

/// Variante indicada por la firma del fichero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    /// EWF versión 1 (E01 de EnCase, FTK Imager, linen, ewfacquire; también S01).
    E01,
    /// EWF-L01 (pruebas lógicas de EnCase 5 a 7).
    L01,
    /// EWF versión 2 (Ex01 de EnCase 7 y posteriores).
    Ex01,
    /// EWF versión 2 lógica (Lx01).
    Lx01,
}

impl Variant {
    /// Variante de una firma de 8 bytes; `None` si no es EWF.
    pub fn from_signature(sig: &[u8]) -> Option<Self> {
        let sig = sig.get(..8)?;
        if sig == SIGNATURE_EVF {
            Some(Self::E01)
        } else if sig == SIGNATURE_LVF {
            Some(Self::L01)
        } else if sig == SIGNATURE_EVF2 {
            Some(Self::Ex01)
        } else if sig == SIGNATURE_LEF2 {
            Some(Self::Lx01)
        } else {
            None
        }
    }

    /// Nombre legible.
    pub fn name(self) -> &'static str {
        match self {
            Self::E01 => "EWF-E01 (versión 1)",
            Self::L01 => "EWF-L01 (pruebas lógicas)",
            Self::Ex01 => "EWF2-Ex01 (versión 2)",
            Self::Lx01 => "EWF2-Lx01 (versión 2, pruebas lógicas)",
        }
    }

    /// `true` si MemRescue sabe leer esta variante.
    pub fn is_supported(self) -> bool {
        self == Self::E01
    }
}

/// Adler-32 (RFC 1950), la suma de control de todas las estructuras de EWF.
pub fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    // 5552 es el mayor bloque con el que las sumas no desbordan u32 antes del módulo.
    let (mut a, mut b) = (1u32, 0u32);
    for block in data.chunks(5552) {
        for &x in block {
            a += u32::from(x);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

fn le_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub(crate) fn le_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le_u64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// Comprueba la suma Adler-32 guardada en `b[at..at + 4]` sobre `b[..at]`.
fn check_sum(b: &[u8], at: usize, what: &str) -> Result<(), String> {
    let stored = le_u32(b, at);
    let computed = adler32(&b[..at]);
    if stored == computed {
        Ok(())
    } else {
        Err(format!(
            "{what}: suma Adler-32 incorrecta (guardada {stored:#010x}, calculada {computed:#010x})"
        ))
    }
}

/// Cabecera de un segmento.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHeader {
    pub variant: Variant,
    /// Número de segmento (desde 1).
    pub segment: u16,
}

/// Interpreta los 13 bytes iniciales de un segmento. `Ok` también para variantes no soportadas
/// (el llamador decide); `Err` si no es EWF o los campos fijos no cuadran.
pub fn parse_file_header(b: &[u8]) -> Result<FileHeader, String> {
    if b.len() < FILE_HEADER_LEN as usize {
        return Err("el fichero es más corto que la cabecera EWF (13 bytes)".into());
    }
    let variant =
        Variant::from_signature(b).ok_or_else(|| "falta la firma EWF al inicio".to_string())?;
    if matches!(variant, Variant::Ex01 | Variant::Lx01) {
        // EWF2 tiene otra cabecera de fichero: no se interpreta más.
        return Ok(FileHeader {
            variant,
            segment: 0,
        });
    }
    if b[8] != 1 || b[11] != 0 || b[12] != 0 {
        return Err(format!(
            "campos fijos de la cabecera de fichero incorrectos ({:#04x} {:#04x} {:#04x})",
            b[8], b[11], b[12]
        ));
    }
    let segment = le_u16(b, 9);
    if segment == 0 {
        return Err("número de segmento 0 en la cabecera de fichero".into());
    }
    Ok(FileHeader { variant, segment })
}

/// Descriptor de sección: tipo, desplazamiento de la siguiente sección (desde el inicio del
/// segmento) y tamaño declarado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    pub kind: String,
    pub next: u64,
    pub size: u64,
}

/// Interpreta un descriptor de sección (76 bytes) y comprueba su suma Adler-32.
pub fn parse_descriptor(b: &[u8]) -> Result<Descriptor, String> {
    if b.len() < DESCRIPTOR_LEN as usize {
        return Err("descriptor de sección incompleto".into());
    }
    check_sum(b, 72, "descriptor de sección")?;
    let raw = &b[..16];
    let end = raw.iter().position(|&c| c == 0).unwrap_or(16);
    let kind = &raw[..end];
    if kind.is_empty() || !kind.iter().all(|c| c.is_ascii_graphic()) {
        return Err("tipo de sección vacío o no imprimible".into());
    }
    Ok(Descriptor {
        kind: String::from_utf8_lossy(kind).into_owned(),
        next: le_u64(b, 16),
        size: le_u64(b, 24),
    })
}

/// Datos de la sección de volumen (o de sus copias `disk` y `data`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Volume {
    pub media_type: u8,
    pub chunk_count: u32,
    pub sectors_per_chunk: u32,
    pub bytes_per_sector: u32,
    pub sector_count: u64,
    pub media_flags: u8,
    pub compression_level: u8,
    pub error_granularity: u32,
    /// Identificador del conjunto de segmentos (ceros si el programa no lo escribe).
    pub set_identifier: [u8; 16],
}

/// Interpreta los datos de una sección de volumen: 1052 bytes (EnCase, FTK Imager, linen) o 94
/// (especificación original), con su suma Adler-32.
pub fn parse_volume(b: &[u8]) -> Result<Volume, String> {
    if b.len() >= VOLUME_E01_LEN {
        check_sum(b, 1048, "volumen")?;
        let mut set_identifier = [0u8; 16];
        set_identifier.copy_from_slice(&b[64..80]);
        Ok(Volume {
            media_type: b[0],
            chunk_count: le_u32(b, 4),
            sectors_per_chunk: le_u32(b, 8),
            bytes_per_sector: le_u32(b, 12),
            sector_count: le_u64(b, 16),
            media_flags: b[36],
            compression_level: b[52],
            error_granularity: le_u32(b, 56),
            set_identifier,
        })
    } else if b.len() >= VOLUME_EWF_LEN {
        check_sum(b, 90, "volumen")?;
        Ok(Volume {
            media_type: 1,
            chunk_count: le_u32(b, 4),
            sectors_per_chunk: le_u32(b, 8),
            bytes_per_sector: le_u32(b, 12),
            sector_count: u64::from(le_u32(b, 16)),
            media_flags: 0,
            compression_level: 0,
            error_granularity: 0,
            set_identifier: [0; 16],
        })
    } else {
        Err(format!(
            "datos de volumen de {} bytes (se esperaban {VOLUME_E01_LEN} o {VOLUME_EWF_LEN})",
            b.len()
        ))
    }
}

/// Cabecera de una tabla de trozos: número de entradas y desplazamiento base (EnCase 6 y
/// posteriores; 0 en las versiones anteriores, que guardan desplazamientos absolutos).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableHeader {
    pub count: u32,
    pub base: u64,
}

/// Interpreta la cabecera de una tabla (24 bytes) y comprueba su suma.
pub fn parse_table_header(b: &[u8]) -> Result<TableHeader, String> {
    if b.len() < TABLE_HEADER_LEN as usize {
        return Err("cabecera de tabla incompleta".into());
    }
    check_sum(b, 20, "cabecera de tabla")?;
    Ok(TableHeader {
        count: le_u32(b, 0),
        base: le_u64(b, 8),
    })
}

/// MD5 de la sección `hash` (36 bytes con suma); `None` si el valor es todo ceros.
pub fn parse_hash(b: &[u8]) -> Result<Option<[u8; 16]>, String> {
    if b.len() < 36 {
        return Err("sección hash incompleta".into());
    }
    check_sum(b, 32, "sección hash")?;
    let mut md5 = [0u8; 16];
    md5.copy_from_slice(&b[..16]);
    Ok((md5 != [0; 16]).then_some(md5))
}

/// MD5 y SHA-1 almacenados (cada uno `None` si no hay).
pub type StoredDigests = (Option<[u8; 16]>, Option<[u8; 20]>);

/// MD5 y SHA-1 de la sección `digest` (80 bytes con suma); cada uno `None` si es todo ceros.
pub fn parse_digest(b: &[u8]) -> Result<StoredDigests, String> {
    if b.len() < 80 {
        return Err("sección digest incompleta".into());
    }
    check_sum(b, 76, "sección digest")?;
    let mut md5 = [0u8; 16];
    md5.copy_from_slice(&b[..16]);
    let mut sha1 = [0u8; 20];
    sha1.copy_from_slice(&b[16..36]);
    Ok((
        (md5 != [0; 16]).then_some(md5),
        (sha1 != [0; 20]).then_some(sha1),
    ))
}

/// Número de entradas de la sección `error2` según su cabecera (520 bytes con suma).
pub fn parse_error2_header(b: &[u8]) -> Result<u32, String> {
    if b.len() < ERROR2_HEADER_LEN {
        return Err("cabecera de error2 incompleta".into());
    }
    check_sum(b, 516, "cabecera de error2")?;
    Ok(le_u32(b, 0))
}

/// Entradas de `error2` (`(primer sector, nº de sectores)`), con la suma del pie: `b` son las
/// entradas (8 bytes cada una) seguidas de los 4 bytes del pie.
pub fn parse_error2_entries(b: &[u8], count: u32) -> Result<Vec<(u64, u64)>, String> {
    let n = count as usize;
    let len = n.checked_mul(8).ok_or("demasiadas entradas en error2")?;
    if b.len() < len + 4 {
        return Err("entradas de error2 incompletas".into());
    }
    check_sum(&b[..len + 4], len, "entradas de error2")?;
    Ok(b[..len]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|e| (u64::from(le_u32(e, 0)), u64::from(le_u32(e, 4))))
        .filter(|e| e.1 > 0)
        .collect())
}

/// Texto máximo descomprimido de una sección header/header2.
pub const MAX_HEADER_TEXT: usize = 1024 * 1024;

/// Pares (identificador, valor) de la categoría `main` del texto de una sección header (ASCII o
/// la página de códigos del adquirente: los bytes no ASCII se leen como Latin-1) o header2
/// (UTF-16 con marca de orden). `compressed` son los datos zlib de la sección.
pub fn parse_header_section(
    compressed: &[u8],
    utf16: bool,
) -> Result<Vec<(String, String)>, String> {
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(compressed, MAX_HEADER_TEXT)
        .map_err(|e| format!("texto de metadatos no descomprimible ({:?})", e.status))?;
    let text = if utf16 {
        decode_utf16(&raw)?
    } else {
        raw.iter().map(|&c| char::from(c)).collect()
    };
    parse_header_text(&text)
}

fn decode_utf16(raw: &[u8]) -> Result<String, String> {
    let (big, body) = match raw {
        [0xFF, 0xFE, rest @ ..] => (false, rest),
        [0xFE, 0xFF, rest @ ..] => (true, rest),
        _ => (false, raw),
    };
    let units = body.as_chunks::<2>().0.iter().map(|p| {
        if big {
            u16::from_be_bytes([p[0], p[1]])
        } else {
            u16::from_le_bytes([p[0], p[1]])
        }
    });
    Ok(char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect())
}

/// Busca la línea `main`, la siguiente con los identificadores y la siguiente con los valores
/// (separados por tabuladores) y los empareja.
pub fn parse_header_text(text: &str) -> Result<Vec<(String, String)>, String> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let main = lines
        .iter()
        .position(|l| l.trim() == "main")
        .ok_or("el texto de metadatos no tiene la categoría main")?;
    let (Some(ids), Some(values)) = (lines.get(main + 1), lines.get(main + 2)) else {
        return Err("categoría main incompleta".into());
    };
    Ok(ids
        .split('\t')
        .zip(values.split('\t'))
        .map(|(k, v)| (k.trim().to_string(), v.to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect())
}
