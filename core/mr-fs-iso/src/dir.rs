//! Registros de directorio (ECMA-119 9.1).
//!
//! | Desplazamiento | Tamaño | Campo |
//! |---|---|---|
//! | 0 | 1 | longitud del registro |
//! | 1 | 1 | longitud del registro de atributos extendidos (bloques) |
//! | 2 | 8 | bloque de la extensión (ambos órdenes) |
//! | 10 | 8 | longitud de los datos (ambos órdenes) |
//! | 18 | 7 | fecha de grabación |
//! | 25 | 1 | indicadores |
//! | 26 | 1 | tamaño de la unidad de fichero (intercalado) |
//! | 27 | 1 | hueco de intercalado |
//! | 28 | 4 | número de volumen del conjunto (ambos órdenes) |
//! | 32 | 1 | longitud del identificador |
//! | 33 | n | identificador, relleno si n es par, uso del sistema |
//!
//! Un registro nunca cruza un sector lógico de 2048 bytes: un byte de longitud 0 indica que el
//! resto del sector es relleno.

use std::fmt;

use crate::time::{parse_short, TimeField};

/// Longitud mínima de un registro (33 bytes fijos y un byte de identificador).
pub const MIN_RECORD: usize = 34;

/// Indicadores (ECMA-119 9.1.6).
pub mod flags {
    /// Oculto («existence»).
    pub const HIDDEN: u8 = 0x01;
    pub const DIRECTORY: u8 = 0x02;
    /// Fichero asociado.
    pub const ASSOCIATED: u8 = 0x04;
    /// Formato descrito en el registro de atributos extendidos.
    pub const RECORD: u8 = 0x08;
    /// Permisos en el registro de atributos extendidos.
    pub const PROTECTION: u8 = 0x10;
    /// El fichero sigue en el registro siguiente (multiextensión).
    pub const MULTI_EXTENT: u8 = 0x80;
}

/// Registro que no se puede interpretar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// Longitud menor que 34 o mayor que lo que queda del sector.
    BadLength { len: u8 },
    /// El identificador no cabe en el registro.
    IdentifierBeyondRecord { ident_len: u8 },
    /// Identificador de longitud 0.
    EmptyIdentifier,
}

impl RecordError {
    pub fn code(&self) -> &'static str {
        match self {
            RecordError::BadLength { .. } => "record_bad_length",
            RecordError::IdentifierBeyondRecord { .. } => "record_identifier_beyond_record",
            RecordError::EmptyIdentifier => "record_empty_identifier",
        }
    }
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordError::BadLength { len } => write!(f, "longitud de registro no válida ({len})"),
            RecordError::IdentifierBeyondRecord { ident_len } => {
                write!(
                    f,
                    "el identificador ({ident_len} bytes) no cabe en el registro"
                )
            }
            RecordError::EmptyIdentifier => write!(f, "identificador vacío"),
        }
    }
}

/// Valor de 32 bits en ambos órdenes: el little endian y si coincide con el big endian.
pub(crate) fn both32(b: &[u8], at: usize) -> (u32, bool) {
    let le = u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    let be = u32::from_be_bytes([b[at + 4], b[at + 5], b[at + 6], b[at + 7]]);
    (le, le == be)
}

/// Valor de 16 bits en ambos órdenes.
pub(crate) fn both16(b: &[u8], at: usize) -> (u16, bool) {
    let le = u16::from_le_bytes([b[at], b[at + 1]]);
    let be = u16::from_be_bytes([b[at + 2], b[at + 3]]);
    (le, le == be)
}

/// Registro de directorio tal como está en el disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawRecord {
    pub len: u8,
    pub ext_attr_len: u8,
    pub extent: u32,
    pub size: u32,
    pub recorded: TimeField,
    pub flags: u8,
    pub unit_size: u8,
    pub gap: u8,
    pub volume_seq: u16,
    pub ident: Vec<u8>,
    /// Área de uso del sistema (tras el identificador y su relleno).
    pub system_use: Vec<u8>,
    /// Campos de ambos órdenes cuyas mitades no coinciden (se usa la little endian).
    pub endian_mismatch: Vec<&'static str>,
}

impl RawRecord {
    pub fn is_dir(&self) -> bool {
        self.flags & flags::DIRECTORY != 0
    }

    /// `.` (identificador 0x00).
    pub fn is_self(&self) -> bool {
        self.ident == [0]
    }

    /// `..` (identificador 0x01).
    pub fn is_parent(&self) -> bool {
        self.ident == [1]
    }
}

/// Interpreta el registro que empieza en `b[0]`; `b` llega como mucho hasta el final del sector.
pub fn parse_record(b: &[u8]) -> Result<RawRecord, RecordError> {
    let len = *b.first().ok_or(RecordError::BadLength { len: 0 })?;
    let n = usize::from(len);
    if n < MIN_RECORD || n > b.len() {
        return Err(RecordError::BadLength { len });
    }
    let r = &b[..n];
    let ident_len = usize::from(r[32]);
    if ident_len == 0 {
        return Err(RecordError::EmptyIdentifier);
    }
    if 33 + ident_len > n {
        return Err(RecordError::IdentifierBeyondRecord { ident_len: r[32] });
    }
    let mut endian_mismatch = Vec::new();
    let (extent, ok) = both32(r, 2);
    if !ok {
        endian_mismatch.push("extent");
    }
    let (size, ok) = both32(r, 10);
    if !ok {
        endian_mismatch.push("data_length");
    }
    let (volume_seq, ok) = both16(r, 28);
    if !ok {
        endian_mismatch.push("volume_sequence");
    }
    let su_start = (33 + ident_len + usize::from(ident_len % 2 == 0)).min(n);
    Ok(RawRecord {
        len,
        ext_attr_len: r[1],
        extent,
        size,
        recorded: parse_short(&r[18..25]),
        flags: r[25],
        unit_size: r[26],
        gap: r[27],
        volume_seq,
        ident: r[33..33 + ident_len].to_vec(),
        system_use: r[su_start..].to_vec(),
        endian_mismatch,
    })
}

/// Bytes de un registro (lo usan el generador de pruebas y el fuzzing).
pub fn encode_record(
    extent: u32,
    size: u32,
    flags: u8,
    ident: &[u8],
    system_use: &[u8],
    recorded: [u8; 7],
) -> Vec<u8> {
    let pad = usize::from(ident.len().is_multiple_of(2));
    let len = 33 + ident.len() + pad + system_use.len();
    let mut r = vec![0u8; len];
    r[0] = len.min(255) as u8;
    r[2..6].copy_from_slice(&extent.to_le_bytes());
    r[6..10].copy_from_slice(&extent.to_be_bytes());
    r[10..14].copy_from_slice(&size.to_le_bytes());
    r[14..18].copy_from_slice(&size.to_be_bytes());
    r[18..25].copy_from_slice(&recorded);
    r[25] = flags;
    r[28..30].copy_from_slice(&1u16.to_le_bytes());
    r[30..32].copy_from_slice(&1u16.to_be_bytes());
    r[32] = ident.len() as u8;
    r[33..33 + ident.len()].copy_from_slice(ident);
    r[33 + ident.len() + pad..].copy_from_slice(system_use);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_reject_bad_lengths() {
        let b = encode_record(
            20,
            4096,
            flags::DIRECTORY,
            b"DOCS",
            b"XY",
            [124, 1, 2, 3, 4, 5, 0],
        );
        assert_eq!(b.len(), 33 + 4 + 1 + 2);
        let r = parse_record(&b).unwrap();
        assert_eq!(
            (r.extent, r.size, r.ident.as_slice()),
            (20, 4096, &b"DOCS"[..])
        );
        assert!(r.is_dir() && !r.is_self());
        assert_eq!(r.system_use, b"XY");
        assert!(r.endian_mismatch.is_empty());
        let mut bad = b.clone();
        bad[9] ^= 1;
        assert_eq!(parse_record(&bad).unwrap().endian_mismatch, vec!["extent"]);
        // Odd identifier: no padding byte.
        let b = encode_record(1, 1, 0, b"A.;1", b"", [0; 7]);
        assert_eq!(parse_record(&b).unwrap().system_use, b"");
        let b = encode_record(1, 1, 0, b"AB.;1", b"Q", [0; 7]);
        assert_eq!(parse_record(&b).unwrap().system_use, b"Q");
        assert_eq!(
            parse_record(&b[..10]),
            Err(RecordError::BadLength { len: b[0] })
        );
        let mut z = vec![0u8; 40];
        z[0] = 40;
        assert_eq!(parse_record(&z), Err(RecordError::EmptyIdentifier));
        z[32] = 20;
        assert_eq!(
            parse_record(&z),
            Err(RecordError::IdentifierBeyondRecord { ident_len: 20 })
        );
        z[0] = 3;
        assert_eq!(parse_record(&z), Err(RecordError::BadLength { len: 3 }));
        assert!(parse_record(&[]).is_err());
    }
}
