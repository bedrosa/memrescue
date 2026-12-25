//! Fichero de cambios (`docs/formatos/cambios.md`, versión 1).
//!
//! Binario, little-endian, escrito de una vez en secuencia (cabecera, versiones de sector, pasos
//! del historial, puntos de restauración y cola). Cada registro lleva su CRC-32 y la cola el
//! SHA-256 de todo lo anterior. El lector valida **todo** el fichero antes de usar nada: firma,
//! versión, límites, sumas, orden de los registros y coherencia del historial (cada versión
//! pertenece a un solo paso y el «antes» de cada cambio es exactamente el estado que dejan los
//! pasos anteriores).

use std::io::{Read, Write};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    Limits, MAX_DESCRIPTION_BYTES, MAX_LABEL_BYTES, MAX_POINT_NAME_BYTES, MAX_RESTORE_POINTS,
};

/// Firma de la cabecera.
pub const MAGIC: [u8; 8] = *b"MRCHANGE";
/// Firma de la cola.
pub const TRAILER_MAGIC: [u8; 8] = *b"MRCHGEND";
/// Versión del formato que escribe y lee este código.
pub const FORMAT_VERSION: u16 = 1;
/// Valor de `antes` cuando el sector no estaba modificado.
pub const NONE: u64 = u64::MAX;
/// Bytes fijos de la cabecera (sin descripción ni CRC).
pub const HEADER_FIXED: usize = 95;
/// Bytes de la cola.
pub const TRAILER_LEN: u64 = 8 + 8 + 32;

const KIND_VERSION: u8 = b'V';
const KIND_STEP: u8 = b'S';
const KIND_POINT: u8 = b'P';
const FLAG_PARTIAL: u8 = 1;

/// Motivo por el que un fichero de cambios se rechaza.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FileError {
    #[error("no es un fichero de cambios de MemRescue (firma incorrecta)")]
    NotAChangeSet,
    #[error("versión {0} del formato no soportada (se admite la {FORMAT_VERSION})")]
    UnsupportedVersion(u16),
    #[error("fichero truncado: faltan datos en el byte {offset}")]
    Truncated { offset: u64 },
    #[error("suma de verificación incorrecta en {what} (byte {offset})")]
    Checksum { what: &'static str, offset: u64 },
    #[error(
        "registros solapados o desordenados: el paso {step} repite o desordena el sector {lba}"
    )]
    Overlap { step: u64, lba: u64 },
    #[error("estructura no válida en el byte {offset}: {reason}")]
    Invalid { offset: u64, reason: String },
    #[error("hay datos después del final declarado del fichero")]
    TrailingData,
    #[error("error de E/S al leer el fichero de cambios: {0}")]
    Io(String),
}

/// Cabecera del fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub sector_size: u32,
    pub source_size: u64,
    pub source_sectors: u64,
    /// SHA-256 de los primeros sectores del origen (`None` si no se pudieron leer).
    pub fingerprint: Option<[u8; 32]>,
    pub versions: u64,
    pub steps: u64,
    /// Posición actual en el historial (pasos aplicados).
    pub cursor: u64,
    pub points: u32,
    /// Descripción informativa del origen.
    pub description: String,
}

/// Escritor secuencial con CRC por registro y SHA-256 de todo el fichero.
pub struct Encoder<W: Write> {
    w: W,
    sha: Sha256,
    crc: crc32fast::Hasher,
    pos: u64,
}

impl<W: Write> Encoder<W> {
    pub fn new(w: W) -> Self {
        Self {
            w,
            sha: Sha256::new(),
            crc: crc32fast::Hasher::new(),
            pos: 0,
        }
    }

    /// Bytes escritos hasta ahora.
    pub fn position(&self) -> u64 {
        self.pos
    }

    fn put(&mut self, b: &[u8]) -> std::io::Result<()> {
        self.w.write_all(b)?;
        self.sha.update(b);
        self.crc.update(b);
        self.pos += b.len() as u64;
        Ok(())
    }

    fn end_record(&mut self) -> std::io::Result<()> {
        let crc = std::mem::take(&mut self.crc).finalize();
        self.put(&crc.to_le_bytes())?;
        self.crc = crc32fast::Hasher::new();
        Ok(())
    }

    pub fn header(&mut self, h: &Header) -> std::io::Result<()> {
        self.header_with_version(h, FORMAT_VERSION)
    }

    /// Cabecera con otra versión del formato (pruebas del lector).
    pub fn header_with_version(&mut self, h: &Header, version: u16) -> std::io::Result<()> {
        let mut b = Vec::with_capacity(HEADER_FIXED + h.description.len());
        b.extend_from_slice(&MAGIC);
        b.extend_from_slice(&version.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&h.sector_size.to_le_bytes());
        b.extend_from_slice(&h.source_size.to_le_bytes());
        b.extend_from_slice(&h.source_sectors.to_le_bytes());
        b.push(u8::from(h.fingerprint.is_some()));
        b.extend_from_slice(&h.fingerprint.unwrap_or([0; 32]));
        b.extend_from_slice(&h.versions.to_le_bytes());
        b.extend_from_slice(&h.steps.to_le_bytes());
        b.extend_from_slice(&h.cursor.to_le_bytes());
        b.extend_from_slice(&h.points.to_le_bytes());
        let d = truncate_utf8(&h.description, MAX_DESCRIPTION_BYTES).as_bytes();
        b.extend_from_slice(&(d.len() as u16).to_le_bytes());
        b.extend_from_slice(d);
        self.crc = crc32fast::Hasher::new();
        self.put(&b)?;
        self.end_record()
    }

    /// Registro de versión: devuelve el desplazamiento de sus datos en el fichero.
    pub fn version(&mut self, lba: u64, partial: bool, blob: &[u8]) -> std::io::Result<u64> {
        self.put(&[KIND_VERSION])?;
        self.put(&lba.to_le_bytes())?;
        self.put(&[if partial { FLAG_PARTIAL } else { 0 }])?;
        let off = self.pos;
        self.put(blob)?;
        self.end_record()?;
        Ok(off)
    }

    /// Registro de paso: `(lba, antes o NONE, después)` por cambio.
    pub fn step(&mut self, label: &str, changes: &[(u64, u64, u64)]) -> std::io::Result<()> {
        self.put(&[KIND_STEP])?;
        self.put(&(label.len() as u16).to_le_bytes())?;
        self.put(label.as_bytes())?;
        self.put(&(changes.len() as u32).to_le_bytes())?;
        for &(lba, before, after) in changes {
            let mut c = [0u8; 24];
            c[..8].copy_from_slice(&lba.to_le_bytes());
            c[8..16].copy_from_slice(&before.to_le_bytes());
            c[16..].copy_from_slice(&after.to_le_bytes());
            self.put(&c)?;
        }
        self.end_record()
    }

    /// Registro de punto de restauración.
    pub fn point(&mut self, position: u64, name: &str) -> std::io::Result<()> {
        self.put(&[KIND_POINT])?;
        self.put(&position.to_le_bytes())?;
        self.put(&[name.len() as u8])?;
        self.put(name.as_bytes())?;
        self.end_record()
    }

    /// Escribe la cola (firma, longitud total y SHA-256) y devuelve el escritor y la longitud.
    pub fn finish(mut self) -> std::io::Result<(W, u64)> {
        let len = self.pos + TRAILER_LEN;
        let mut t = Vec::with_capacity(16);
        t.extend_from_slice(&TRAILER_MAGIC);
        t.extend_from_slice(&len.to_le_bytes());
        self.put(&t)?;
        let digest = std::mem::take(&mut self.sha).finalize();
        self.w.write_all(&digest)?;
        self.w.flush()?;
        Ok((self.w, len))
    }
}

/// Paso de un [`RawSet`]: etiqueta y cambios `(lba, antes o NONE, después)`.
pub type RawStep = (String, Vec<(u64, u64, u64)>);

/// Descripción completa de un fichero (posiblemente incoherente) para construirlo en memoria.
/// La usan las pruebas del lector para fabricar ficheros con sumas correctas pero contenido no
/// válido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSet {
    pub version: u16,
    pub header: Header,
    /// `(lba, parcial, datos y máscara)`.
    pub versions: Vec<(u64, bool, Vec<u8>)>,
    /// `(etiqueta, cambios (lba, antes, después))`.
    pub steps: Vec<RawStep>,
    /// `(posición, nombre)`.
    pub points: Vec<(u64, String)>,
}

/// Codifica `raw` tal cual (sin validar), con sumas de verificación correctas.
pub fn encode(raw: &RawSet) -> Vec<u8> {
    let mut e = Encoder::new(Vec::new());
    let io = "escritura en memoria";
    e.header_with_version(&raw.header, raw.version).expect(io);
    for (lba, partial, blob) in &raw.versions {
        e.version(*lba, *partial, blob).expect(io);
    }
    for (label, changes) in &raw.steps {
        e.step(label, changes).expect(io);
    }
    for (pos, name) in &raw.points {
        e.point(*pos, name).expect(io);
    }
    e.finish().expect(io).0
}

/// Prefijo de `s` de como mucho `max` bytes que no corta ningún carácter.
pub fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `true` si `head` empieza por la firma de un fichero de cambios.
pub fn has_magic(head: &[u8]) -> bool {
    head.len() >= MAGIC.len() && head[..MAGIC.len()] == MAGIC
}

/// Versión de sector leída: datos en `offset` (y máscara a continuación si es parcial).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedVersion {
    pub lba: u64,
    pub partial: bool,
    pub offset: u64,
}

/// Paso leído.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStep {
    pub label: String,
    /// `(lba, antes, después)`, con índices de versión.
    pub changes: Vec<(u64, Option<u64>, u64)>,
}

/// Fichero validado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub header: Header,
    pub versions: Vec<ParsedVersion>,
    pub steps: Vec<ParsedStep>,
    /// `(nombre, posición)`.
    pub points: Vec<(String, u64)>,
    pub file_len: u64,
}

struct Rd<R: Read> {
    r: R,
    sha: Sha256,
    crc: crc32fast::Hasher,
    pos: u64,
}

impl<R: Read> Rd<R> {
    fn get(&mut self, buf: &mut [u8]) -> Result<(), FileError> {
        self.raw(buf)?;
        self.sha.update(&*buf);
        self.crc.update(buf);
        Ok(())
    }

    fn raw(&mut self, buf: &mut [u8]) -> Result<(), FileError> {
        let at = self.pos;
        self.r.read_exact(buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                FileError::Truncated { offset: at }
            } else {
                FileError::Io(e.to_string())
            }
        })?;
        self.pos += buf.len() as u64;
        Ok(())
    }

    fn u8(&mut self) -> Result<u8, FileError> {
        let mut b = [0u8; 1];
        self.get(&mut b)?;
        Ok(b[0])
    }
    fn u16(&mut self) -> Result<u16, FileError> {
        let mut b = [0u8; 2];
        self.get(&mut b)?;
        Ok(u16::from_le_bytes(b))
    }
    fn u32(&mut self) -> Result<u32, FileError> {
        let mut b = [0u8; 4];
        self.get(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> Result<u64, FileError> {
        let mut b = [0u8; 8];
        self.get(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn text(&mut self, len: usize, max: usize, what: &str) -> Result<String, FileError> {
        let at = self.pos;
        if len > max {
            return Err(invalid(at, format!("{what} de {len} bytes (máximo {max})")));
        }
        let mut b = vec![0u8; len];
        self.get(&mut b)?;
        String::from_utf8(b).map_err(|_| invalid(at, format!("{what} no es UTF-8 válido")))
    }

    fn begin(&mut self) {
        self.crc = crc32fast::Hasher::new();
    }

    fn end(&mut self, what: &'static str) -> Result<(), FileError> {
        let at = self.pos;
        let expected = std::mem::take(&mut self.crc).finalize();
        let mut b = [0u8; 4];
        self.raw(&mut b)?;
        self.sha.update(b);
        if u32::from_le_bytes(b) != expected {
            return Err(FileError::Checksum { what, offset: at });
        }
        Ok(())
    }
}

fn invalid(offset: u64, reason: impl Into<String>) -> FileError {
    FileError::Invalid {
        offset,
        reason: reason.into(),
    }
}

/// Lee y valida un fichero de cambios completo. No comprueba que corresponda a un origen
/// concreto (eso lo hace [`crate::ChangeLayer::load`]). Memoria: proporcional al número de
/// versiones (acotado por `limits`), nunca a los datos.
pub fn parse(r: impl Read, limits: &Limits) -> Result<Parsed, FileError> {
    let mut rd = Rd {
        r,
        sha: Sha256::new(),
        crc: crc32fast::Hasher::new(),
        pos: 0,
    };
    let header = read_header(&mut rd, limits)?;
    let ss = header.sector_size as usize;
    let mut versions = Vec::with_capacity((header.versions as usize).min(1 << 16));
    let mut buf = vec![0u8; ss + ss / 8];
    for _ in 0..header.versions {
        let at = rd.pos;
        rd.begin();
        if rd.u8()? != KIND_VERSION {
            return Err(invalid(at, "se esperaba un registro de versión"));
        }
        let lba = rd.u64()?;
        if lba >= header.source_sectors {
            return Err(invalid(at, format!("sector {lba} fuera del origen")));
        }
        let flags = rd.u8()?;
        if flags & !FLAG_PARTIAL != 0 {
            return Err(invalid(
                at,
                format!("indicadores de versión desconocidos: {flags:#x}"),
            ));
        }
        let partial = flags & FLAG_PARTIAL != 0;
        let offset = rd.pos;
        let n = if partial { ss + ss / 8 } else { ss };
        rd.get(&mut buf[..n])?;
        if partial {
            let mask = &buf[ss..n];
            if mask.iter().all(|&b| b == 0xFF) || mask.iter().all(|&b| b == 0) {
                return Err(invalid(
                    at,
                    "máscara de bytes no canónica (vacía o completa en una versión parcial)",
                ));
            }
        }
        rd.end("una versión de sector")?;
        versions.push(ParsedVersion {
            lba,
            partial,
            offset,
        });
    }
    let steps = read_steps(&mut rd, &header, &versions)?;
    let mut points: Vec<(String, u64)> = Vec::with_capacity(header.points as usize);
    for _ in 0..header.points {
        let at = rd.pos;
        rd.begin();
        if rd.u8()? != KIND_POINT {
            return Err(invalid(at, "se esperaba un punto de restauración"));
        }
        let pos = rd.u64()?;
        let len = rd.u8()? as usize;
        if len == 0 {
            return Err(invalid(at, "punto de restauración sin nombre"));
        }
        let name = rd.text(len, MAX_POINT_NAME_BYTES, "nombre del punto")?;
        rd.end("un punto de restauración")?;
        if pos > header.steps {
            return Err(invalid(at, format!("punto «{name}» fuera del historial")));
        }
        if points.iter().any(|(n, _)| *n == name) {
            return Err(invalid(at, format!("punto «{name}» repetido")));
        }
        points.push((name, pos));
    }
    // Cola.
    let at = rd.pos;
    let mut magic = [0u8; 8];
    rd.raw(&mut magic)?;
    rd.sha.update(magic);
    if magic != TRAILER_MAGIC {
        return Err(invalid(at, "falta la cola del fichero"));
    }
    let mut lb = [0u8; 8];
    rd.raw(&mut lb)?;
    rd.sha.update(lb);
    let file_len = u64::from_le_bytes(lb);
    if file_len != rd.pos + 32 {
        return Err(invalid(at, "la longitud declarada no coincide"));
    }
    let mut digest = [0u8; 32];
    let dat = rd.pos;
    rd.raw(&mut digest)?;
    let expected = std::mem::take(&mut rd.sha).finalize();
    if digest[..] != expected[..] {
        return Err(FileError::Checksum {
            what: "el fichero completo (SHA-256)",
            offset: dat,
        });
    }
    let mut extra = [0u8; 1];
    match rd.r.read(&mut extra) {
        Ok(0) => {}
        Ok(_) => return Err(FileError::TrailingData),
        Err(e) => return Err(FileError::Io(e.to_string())),
    }
    Ok(Parsed {
        header,
        versions,
        steps,
        points,
        file_len,
    })
}

fn read_header<R: Read>(rd: &mut Rd<R>, limits: &Limits) -> Result<Header, FileError> {
    let mut magic = [0u8; 8];
    rd.get(&mut magic).map_err(|e| match e {
        FileError::Truncated { .. } => FileError::NotAChangeSet,
        e => e,
    })?;
    if magic != MAGIC {
        return Err(FileError::NotAChangeSet);
    }
    let version = rd.u16()?;
    if version != FORMAT_VERSION {
        return Err(FileError::UnsupportedVersion(version));
    }
    let flags = rd.u16()?;
    if flags != 0 {
        return Err(invalid(
            10,
            format!("indicadores de cabecera desconocidos: {flags:#x}"),
        ));
    }
    let sector_size = rd.u32()?;
    if mr_io::validate_sector_size(sector_size).is_err() {
        return Err(invalid(
            12,
            format!("tamaño de sector no válido: {sector_size}"),
        ));
    }
    let source_size = rd.u64()?;
    let source_sectors = rd.u64()?;
    if source_sectors != source_size / u64::from(sector_size) {
        return Err(invalid(
            24,
            "el número de sectores no corresponde al tamaño",
        ));
    }
    let kind = rd.u8()?;
    let mut fp = [0u8; 32];
    rd.get(&mut fp)?;
    let fingerprint = match kind {
        0 if fp == [0; 32] => None,
        1 => Some(fp),
        _ => return Err(invalid(32, "tipo de huella del origen no válido")),
    };
    let versions = rd.u64()?;
    let steps = rd.u64()?;
    let cursor = rd.u64()?;
    let points = rd.u32()?;
    if versions > limits.effective_max_versions() as u64 {
        return Err(invalid(
            65,
            format!(
                "{versions} versiones (límite {})",
                limits.effective_max_versions()
            ),
        ));
    }
    if steps > limits.max_steps as u64 {
        return Err(invalid(
            73,
            format!("{steps} pasos (límite {})", limits.max_steps),
        ));
    }
    if cursor > steps {
        return Err(invalid(81, "la posición actual está fuera del historial"));
    }
    if points as usize > MAX_RESTORE_POINTS {
        return Err(invalid(
            89,
            format!("{points} puntos de restauración (límite {MAX_RESTORE_POINTS})"),
        ));
    }
    let dlen = rd.u16()? as usize;
    let description = rd.text(dlen, MAX_DESCRIPTION_BYTES, "descripción del origen")?;
    rd.end("la cabecera")?;
    Ok(Header {
        sector_size,
        source_size,
        source_sectors,
        fingerprint,
        versions,
        steps,
        cursor,
        points,
        description,
    })
}

fn read_steps<R: Read>(
    rd: &mut Rd<R>,
    header: &Header,
    versions: &[ParsedVersion],
) -> Result<Vec<ParsedStep>, FileError> {
    let nv = versions.len() as u64;
    let mut owned = vec![false; versions.len()];
    // Estado tras los pasos leídos: sector → versión.
    let mut replay: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    let mut steps = Vec::with_capacity((header.steps as usize).min(1 << 16));
    for s in 0..header.steps {
        let at = rd.pos;
        rd.begin();
        if rd.u8()? != KIND_STEP {
            return Err(invalid(at, "se esperaba un paso del historial"));
        }
        let llen = rd.u16()? as usize;
        let label = rd.text(llen, MAX_LABEL_BYTES, "etiqueta del paso")?;
        let count = u64::from(rd.u32()?);
        if count == 0 || count > nv {
            return Err(invalid(at, format!("paso {s} con {count} cambios")));
        }
        let mut changes = Vec::with_capacity(count as usize);
        let mut prev: Option<u64> = None;
        for _ in 0..count {
            let lba = rd.u64()?;
            let before = rd.u64()?;
            let after = rd.u64()?;
            if prev.is_some_and(|p| lba <= p) {
                return Err(FileError::Overlap { step: s, lba });
            }
            prev = Some(lba);
            let before = (before != NONE).then_some(before);
            changes.push((lba, before, after));
        }
        rd.end("un paso del historial")?;
        for &(lba, before, after) in &changes {
            if after >= nv || versions[after as usize].lba != lba {
                return Err(invalid(
                    at,
                    format!("paso {s}: versión «después» no válida para el sector {lba}"),
                ));
            }
            if owned[after as usize] {
                return Err(invalid(
                    at,
                    format!("paso {s}: la versión {after} ya pertenece a otro cambio"),
                ));
            }
            if let Some(b) = before {
                if b >= nv || versions[b as usize].lba != lba {
                    return Err(invalid(
                        at,
                        format!("paso {s}: versión «antes» no válida para el sector {lba}"),
                    ));
                }
            }
            if replay.get(&lba).copied() != before {
                return Err(invalid(
                    at,
                    format!("paso {s}: historial incoherente en el sector {lba}"),
                ));
            }
            owned[after as usize] = true;
            replay.insert(lba, after);
        }
        steps.push(ParsedStep { label, changes });
    }
    if let Some(i) = owned.iter().position(|o| !o) {
        return Err(invalid(
            rd.pos,
            format!("la versión {i} no pertenece a ningún paso"),
        ));
    }
    Ok(steps)
}
