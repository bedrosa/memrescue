//! Lector de conjuntos EWF-E01 como dispositivo de bloques de solo lectura (ADR-041).
//!
//! Apertura en dos pasadas:
//! 1. **Secciones**: en cada segmento, en el orden del conjunto, se recorre la cadena de
//!    descriptores desde el byte 13 (suma Adler-32 de cada descriptor, «siguiente» estrictamente
//!    creciente y dentro del fichero, tamaño declarado igual a la distancia hasta la siguiente,
//!    `next` y `done` apuntando a sí mismas). Se leen el volumen, los metadatos, los hashes, error2
//!    y la ubicación de cada tabla (`table` y su copia `table2`) con la zona de datos de su sección
//!    `sectors`. De las tablas solo se guarda la ubicación, nunca su contenido.
//! 2. **Tablas**: cada tabla se lee una vez (como mucho [`MAX_TABLE_ENTRIES`] entradas, con la
//!    suma de su pie), se elige la copia válida y se comparan ambas; cada entrada debe caer en su
//!    zona `sectors`, en orden estrictamente creciente y con un tamaño almacenado acotado.
//!
//! Lectura: la tabla del trozo se carga bajo demanda (caché acotada, suma comprobada de nuevo) y
//! el trozo se lee, se descomprime (zlib con Adler-32) o se comprueba (sin comprimir: Adler-32 tras
//! los datos) y se guarda en una caché LRU acotada. Un trozo que falla, uno descartado en modo
//! tolerante, uno de un segmento ausente y los sectores que el adquirente no pudo leer (sección
//! `error2`) dan `IoError::Read` con el rango virtual: el lector tolerante los marca `Unreadable`
//! y nunca se entregan como datos.

use super::parse::{
    adler32, le_u32, parse_descriptor, parse_digest, parse_error2_entries, parse_error2_header,
    parse_file_header, parse_hash, parse_header_section, parse_table_header, parse_volume,
    TableHeader, Volume, DESCRIPTOR_LEN, ENTRY_COMPRESSED, ENTRY_OFFSET_MASK, ERROR2_HEADER_LEN,
    FILE_HEADER_LEN, TABLE_HEADER_LEN, VOLUME_E01_LEN,
};
use super::{
    naming, Anomaly, AnomalyKind, EwfInfo, HashOutcome, StoredHashCheck, ACQUISITION_ERRORS_UNKNOWN,
};
use crate::budget::Budget;
use crate::external::sanitize;
use crate::tolerant::{describe_suffix, Damage};
use crate::vmdk_stream::{inflate_grain, GrainCache};
use mr_common::{HashAlgorithm, MultiHasher};
use mr_io::{validate_sector_size, BlockDevice, IoError, Result};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) const FORMAT: &str = "EWF";
/// Trozo máximo admitido (16 MiB: 32 768 sectores de 512 B).
pub const MAX_CHUNK_BYTES: u64 = 16 * 1024 * 1024;
/// Entradas máximas de una tabla (4 MiB); EnCase escribe como mucho 65 534.
pub const MAX_TABLE_ENTRIES: u32 = 1 << 20;
/// Tablas máximas de un conjunto (de cada una solo se guarda la ubicación).
pub const MAX_TABLES: usize = 1 << 20;
/// Tramos máximos de la sección error2.
pub const MAX_ACQUISITION_ERRORS: u32 = 1 << 20;
/// Datos comprimidos máximos de una sección header/header2.
const MAX_HEADER_COMPRESSED: u64 = 16 * 1024 * 1024;
/// Memoria máxima de la caché de tablas (como mínimo cabe una).
const TABLE_CACHE_BYTES: u64 = 4 * 1024 * 1024;
/// Tablas máximas en la caché, que se recorre en cada consulta (cuentan las tablas diminutas).
const TABLE_CACHE_SLOTS: u64 = 256;
/// Anomalías máximas que se guardan (las siguientes solo se cuentan en la descripción).
const MAX_ANOMALIES: usize = 1000;

fn corrupt(detail: String) -> IoError {
    IoError::Corrupt {
        format: FORMAT,
        detail,
    }
}

fn unsupported(detail: String) -> IoError {
    IoError::UnsupportedFeature {
        format: FORMAT,
        detail,
    }
}

fn mismatch(detail: String) -> IoError {
    IoError::ExternalMismatch {
        format: FORMAT,
        detail,
    }
}

fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<()> {
    mr_io::read_exact_at(file, offset, buf).map_err(|source| IoError::Read {
        offset,
        len: buf.len(),
        source,
    })
}

/// Un fichero del conjunto.
#[derive(Debug)]
struct Segment {
    path: PathBuf,
    file: File,
    len: u64,
}

/// Ubicación de una tabla en uso (las entradas se leen bajo demanda).
#[derive(Debug, Clone)]
struct TableRef {
    segment: usize,
    /// Desplazamiento de las entradas de la copia elegida (`None`: tabla perdida, solo en modo
    /// tolerante; sus trozos están en el registro de daños).
    entries_at: Option<u64>,
    /// Entradas de la otra copia, también válida, para compararlas.
    mirror_at: Option<u64>,
    count: u32,
    base: u64,
    first_chunk: u64,
    /// Zona de datos de su sección `sectors` en el fichero.
    area: (u64, u64),
    /// Fin del último trozo de la tabla en el fichero: inicio del primero de la siguiente tabla de
    /// la misma zona o fin de la zona `sectors`.
    last_end: u64,
}

/// Tabla encontrada en la cadena de secciones (primera pasada).
#[derive(Debug, Clone)]
struct RawTable {
    mirror: bool,
    offset: u64,
    area: (u64, u64),
    header: Option<TableHeader>,
    /// Entradas y pie dentro de la sección y suma correcta.
    entries_ok: bool,
}

impl RawTable {
    fn entries_at(&self) -> u64 {
        self.offset + DESCRIPTOR_LEN + TABLE_HEADER_LEN
    }
}

/// Cómo terminó la cadena de un segmento.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Next,
    Done,
    Broken,
}

/// Lector de un conjunto EWF-E01 abierto.
#[derive(Debug)]
pub struct EwfImage {
    segments: Vec<Segment>,
    tables: Vec<TableRef>,
    chunk_bytes: u64,
    chunk_count: u64,
    /// Trozos que describen las tablas disponibles (menos que `chunk_count` si faltan segmentos o
    /// la cadena se rompió, solo en modo tolerante).
    known_chunks: u64,
    media_size: u64,
    sector_size: u32,
    damage: Damage,
    tolerant: bool,
    /// Sectores con error de adquisición (`(primero, nº)`), ordenados y fusionados.
    acquisition_errors: Vec<(u64, u64)>,
    chunk_cache: GrainCache,
    table_cache: GrainCache,
    info: EwfInfo,
}

/// Motivo por el que un trozo no se entrega.
enum ChunkError {
    Io(io::Error),
    Damaged(String),
    Discarded,
    Lost,
}

impl EwfImage {
    /// Abre un único fichero E01 (ya admitido por la política de rutas). Si el conjunto tiene más
    /// segmentos devuelve `IoError::ExternalReference` con el nombre del siguiente: los demás
    /// segmentos solo se usan con una apertura explícita del conjunto ([`Self::open_set`]).
    pub fn open(file: File, path: &Path, tolerant: bool) -> Result<Self> {
        let len = file.metadata()?.len();
        let seg = Segment {
            path: path.to_path_buf(),
            file,
            len,
        };
        Opener::new(vec![seg], tolerant, false).run()
    }

    /// Abre el conjunto formado por `paths` (ya admitidos por la política de rutas), en orden: el
    /// primero debe ser el segmento 1 y cada uno el siguiente del anterior.
    pub fn open_set(paths: &[PathBuf], tolerant: bool) -> Result<Self> {
        if paths.is_empty() || paths.len() > naming::MAX_SEGMENTS as usize {
            return Err(unsupported(format!(
                "un conjunto E01 tiene entre 1 y {} segmentos ({} indicados)",
                naming::MAX_SEGMENTS,
                paths.len()
            )));
        }
        let mut segs = Vec::with_capacity(paths.len());
        for p in paths {
            let file = mr_io::path_policy::open_regular_file(p)?;
            let len = file.metadata()?.len();
            segs.push(Segment {
                path: p.clone(),
                file,
                len,
            });
        }
        Opener::new(segs, tolerant, true).run()
    }

    #[cfg(test)]
    pub(crate) fn chunk_cache_len(&self) -> usize {
        self.chunk_cache.len()
    }

    #[cfg(test)]
    pub(crate) fn table_cache_slots(&self) -> usize {
        self.table_cache.slots()
    }

    #[cfg(test)]
    pub(crate) fn damage_words(&self) -> usize {
        self.damage.words()
    }

    /// Metadatos, hashes almacenados y anomalías del conjunto.
    pub fn info(&self) -> &EwfInfo {
        &self.info
    }

    /// Rutas de los segmentos abiertos, en orden.
    pub fn segment_paths(&self) -> Vec<PathBuf> {
        self.segments.iter().map(|s| s.path.clone()).collect()
    }

    /// Trozos que se entregan como ilegibles por haberse descartado en modo tolerante (entradas
    /// inválidas o ambiguas, tablas perdidas, segmentos ausentes o dañados).
    pub fn discarded_blocks(&self) -> u64 {
        self.damage.count() + (self.chunk_count - self.known_chunks)
    }

    /// Descripción legible de la variante, la geometría, los metadatos y los hashes.
    pub fn describe(&self) -> String {
        let i = &self.info;
        let mut s = format!(
            "EWF-E01, {} segmento{}, trozos de {} ({} sectores de {} B), {} trozos ({} comprimidos)",
            i.segments,
            if i.segments == 1 { "" } else { "s" },
            human(self.chunk_bytes),
            i.sectors_per_chunk,
            i.bytes_per_sector,
            i.chunk_count,
            i.compressed_chunks
        );
        for (key, label) in [
            ("c", "caso"),
            ("n", "prueba"),
            ("a", "descripción"),
            ("e", "examinador"),
            ("t", "notas"),
            ("m", "adquirido"),
            ("av", "versión"),
            ("ov", "plataforma"),
            ("md", "modelo"),
            ("sn", "número de serie"),
        ] {
            if let Some(v) = i.metadata_value(key).filter(|v| !v.is_empty()) {
                s.push_str(&format!("; {label} «{v}»"));
            }
        }
        if let Some(m) = i.stored_md5 {
            s.push_str(&format!("; MD5 almacenado {}", hex(&m)));
        }
        if let Some(h) = i.stored_sha1 {
            s.push_str(&format!("; SHA-1 almacenado {}", hex(&h)));
        }
        if !i.acquisition_errors.is_empty() {
            let n: u64 = i.acquisition_errors.iter().map(|e| e.1).sum();
            s.push_str(&format!(
                "; {n} sectores con error de adquisición (ilegibles)"
            ));
        }
        if i.acquisition_errors_unknown {
            s.push_str("; ");
            s.push_str(ACQUISITION_ERRORS_UNKNOWN);
        }
        if !i.anomalies.is_empty() {
            let mut codes: Vec<&str> = i.anomalies.iter().map(|a| a.kind.code()).collect();
            codes.dedup();
            s.push_str(&format!(
                "; {} anomalías ({})",
                i.anomalies.len(),
                codes.join(", ")
            ));
        }
        if self.tolerant {
            s.push_str(&describe_suffix(self.discarded_blocks(), "trozo", "trozos"));
        }
        s
    }

    fn load_table(&self, idx: usize) -> std::result::Result<Arc<Vec<u8>>, ChunkError> {
        if let Some(t) = self.table_cache.get(idx as u64) {
            return Ok(t);
        }
        let t = &self.tables[idx];
        let at = t.entries_at.ok_or(ChunkError::Discarded)?;
        let n = t.count as usize * 4;
        let mut buf = vec![0u8; n + 4];
        mr_io::read_exact_at(&self.segments[t.segment].file, at, &mut buf)
            .map_err(ChunkError::Io)?;
        if adler32(&buf[..n]) != le_u32(&buf, n) {
            return Err(ChunkError::Damaged(
                "la tabla de trozos ha cambiado desde la apertura (suma Adler-32)".into(),
            ));
        }
        buf.truncate(n);
        Ok(self.table_cache.insert(idx as u64, buf))
    }

    /// Bytes del contenido que cubre el trozo `k` (el último puede ser más corto).
    fn chunk_len(&self, k: u64) -> u64 {
        (self.media_size - k * self.chunk_bytes).min(self.chunk_bytes)
    }

    /// Ubicación de un trozo en el fichero: (segmento, inicio, fin, comprimido).
    fn locate(&self, k: u64) -> std::result::Result<(usize, u64, u64, bool), ChunkError> {
        if k >= self.known_chunks {
            return Err(ChunkError::Lost);
        }
        if self.damage.contains(k) {
            return Err(ChunkError::Discarded);
        }
        // `k < known_chunks`: la primera tabla empieza en el trozo 0, así que el índice es ≥ 1.
        let idx = self.tables.partition_point(|t| t.first_chunk <= k) - 1;
        let entries = self.load_table(idx)?;
        let t = &self.tables[idx];
        let j = (k - t.first_chunk) as usize;
        let v = le_u32(&entries, j * 4);
        let start = t.base + u64::from(v & ENTRY_OFFSET_MASK);
        let end = if j + 1 < t.count as usize {
            t.base + u64::from(le_u32(&entries, (j + 1) * 4) & ENTRY_OFFSET_MASK)
        } else {
            t.last_end
        };
        if end <= start || end - start > max_stored(self.chunk_bytes) {
            return Err(ChunkError::Damaged(format!(
                "ubicación incoherente (bytes {start} a {end} del segmento {})",
                t.segment + 1
            )));
        }
        Ok((t.segment, start, end, v & ENTRY_COMPRESSED != 0))
    }

    /// Contenido verificado del trozo `k` (de la caché o del fichero).
    fn read_chunk(&self, k: u64) -> std::result::Result<Arc<Vec<u8>>, ChunkError> {
        if let Some(c) = self.chunk_cache.get(k) {
            return Ok(c);
        }
        let (seg, start, end, compressed) = self.locate(k)?;
        let mut stored = vec![0u8; (end - start) as usize];
        mr_io::read_exact_at(&self.segments[seg].file, start, &mut stored)
            .map_err(ChunkError::Io)?;
        let len = self.chunk_len(k) as usize;
        let full = self.chunk_bytes as usize;
        let mut data = if compressed {
            inflate_grain(&stored, full, len).map_err(ChunkError::Damaged)?
        } else {
            // Datos seguidos de su Adler-32 (el último trozo puede guardarse entero).
            let n = stored.len().saturating_sub(4);
            if stored.len() < 4 || (n != len && n != full) {
                return Err(ChunkError::Damaged(format!(
                    "trozo sin comprimir de {} bytes almacenados (se esperaban {})",
                    stored.len(),
                    len + 4
                )));
            }
            if adler32(&stored[..n]) != le_u32(&stored, n) {
                return Err(ChunkError::Damaged(
                    "suma Adler-32 del trozo sin comprimir incorrecta".into(),
                ));
            }
            stored.truncate(n);
            stored
        };
        data.truncate(len);
        Ok(self.chunk_cache.insert(k, data))
    }

    fn chunk_failure(k: u64, e: ChunkError, offset: u64, len: usize) -> IoError {
        let why = match e {
            ChunkError::Io(e) => format!("error de E/S al leer el trozo {k}: {e}"),
            ChunkError::Damaged(w) => format!("trozo {k} dañado: {w}"),
            ChunkError::Discarded => format!(
                "trozo {k} descartado en modo tolerante (su entrada de tabla no es válida o es ambigua)"
            ),
            ChunkError::Lost => format!(
                "trozo {k} de un segmento ausente o dañado (descartado en modo tolerante)"
            ),
        };
        IoError::Read {
            offset,
            len,
            source: io::Error::new(io::ErrorKind::InvalidData, format!("EWF: {why}")),
        }
    }

    /// Comprueba el MD5 y el SHA-1 almacenados contra el contenido guardado, tal como lo guardó el
    /// adquirente (incluidos los sectores de error2, que el adquirente rellenó). `progress(hecho,
    /// total)` en bytes; si devuelve `false` se cancela con `IoError::Cancelled`. Un trozo ilegible
    /// deja los hashes como no verificables (nunca se calculan sobre relleno).
    pub fn verify_stored_hashes(
        &self,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<StoredHashCheck> {
        let i = &self.info;
        let mut algos = Vec::new();
        if i.stored_md5.is_some() {
            algos.push(HashAlgorithm::Md5);
        }
        if i.stored_sha1.is_some() {
            algos.push(HashAlgorithm::Sha1);
        }
        let mut hasher = MultiHasher::new(&algos);
        let mut unreadable = Vec::new();
        let mut unreadable_count = 0u64;
        let mut done = 0u64;
        if !algos.is_empty() {
            for k in 0..self.known_chunks {
                if !progress(done, self.media_size) {
                    return Err(IoError::Cancelled);
                }
                match self.read_chunk(k) {
                    Ok(c) if unreadable_count == 0 => hasher.update(&c),
                    Ok(_) => {}
                    Err(_) => {
                        unreadable_count += 1;
                        if unreadable.len() < 1000 {
                            unreadable.push(k);
                        }
                    }
                }
                done += self.chunk_len(k);
            }
            // Los trozos sin tabla son ilegibles: se cuentan sin recorrerlos (su número sale del
            // volumen, no de lo que hay en los ficheros).
            if self.known_chunks < self.chunk_count {
                unreadable_count += self.chunk_count - self.known_chunks;
                let room = 1000 - unreadable.len() as u64;
                unreadable.extend((self.known_chunks..self.chunk_count).take(room as usize));
                done = self.media_size;
            }
            progress(done, self.media_size);
        }
        let computed = hasher.finish();
        let outcome = |stored: Option<&[u8]>, alg: HashAlgorithm| match stored {
            None => HashOutcome::NotStored,
            Some(s) => {
                let stored = hex(s);
                let got = computed
                    .iter()
                    .find(|(a, _)| *a == alg)
                    .map(|(_, h)| h.clone())
                    .unwrap_or_default();
                if unreadable_count > 0 {
                    HashOutcome::Unverifiable { stored }
                } else if got == stored {
                    HashOutcome::Match { value: stored }
                } else {
                    HashOutcome::Mismatch {
                        stored,
                        computed: got,
                    }
                }
            }
        };
        Ok(StoredHashCheck {
            md5: outcome(i.stored_md5.as_ref().map(|h| &h[..]), HashAlgorithm::Md5),
            sha1: outcome(i.stored_sha1.as_ref().map(|h| &h[..]), HashAlgorithm::Sha1),
            unreadable_chunks: unreadable_count,
            first_unreadable_chunks: unreadable,
            bytes: done,
        })
    }
}

impl BlockDevice for EwfImage {
    fn size(&self) -> u64 {
        self.media_size
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|&e| e <= self.media_size)
            .ok_or(IoError::OutOfBounds {
                offset,
                len: buf.len(),
                size: self.media_size,
            })?;
        if buf.is_empty() {
            return Ok(());
        }
        // Sectores que el adquirente no pudo leer: nunca se entregan como datos.
        let ss = u64::from(self.sector_size);
        let (s0, s1) = (offset / ss, end.div_ceil(ss));
        let first = self.acquisition_errors.partition_point(|e| e.0 + e.1 <= s0);
        if let Some(&(a, n)) = self.acquisition_errors.get(first).filter(|e| e.0 < s1) {
            return Err(IoError::Read {
                offset,
                len: buf.len(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "EWF: sectores {a} a {} con error de adquisición (sección error2): el adquirente no pudo leerlos",
                        a + n - 1
                    ),
                ),
            });
        }
        let mut pos = offset;
        while pos < end {
            let k = pos / self.chunk_bytes;
            let in_chunk = (pos - k * self.chunk_bytes) as usize;
            let take = (self.chunk_len(k) - in_chunk as u64).min(end - pos) as usize;
            let chunk = self
                .read_chunk(k)
                .map_err(|e| Self::chunk_failure(k, e, offset, buf.len()))?;
            let at = (pos - offset) as usize;
            buf[at..at + take].copy_from_slice(&chunk[in_chunk..in_chunk + take]);
            pos += take as u64;
        }
        Ok(())
    }
}

/// Bytes almacenados máximos de un trozo: el doble del trozo (deflate de datos incompresibles
/// apenas supera el tamaño original; un trozo sin comprimir ocupa el trozo y 4 bytes).
fn max_stored(chunk_bytes: u64) -> u64 {
    chunk_bytes * 2 + 4
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn human(bytes: u64) -> String {
    if bytes >= 1024 * 1024 && bytes.is_multiple_of(1024 * 1024) {
        format!("{} MiB", bytes / (1024 * 1024))
    } else if bytes >= 1024 && bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

/// Resultado de interpretar una sección.
enum SectionError {
    /// La cadena se rompe aquí (estricto: `Corrupt`; tolerante: se deja de leer el conjunto).
    Broken(String),
    /// Error que hace fallar la apertura en ambos modos.
    Fatal(IoError),
}
use SectionError::{Broken, Fatal};

impl From<IoError> for SectionError {
    fn from(e: IoError) -> Self {
        Fatal(e)
    }
}

/// Qué viene después de una sección.
enum Step {
    Continue(u64),
    End(End),
}

/// Estado de la apertura.
struct Opener {
    segs: Vec<Segment>,
    tolerant: bool,
    explicit_set: bool,
    volume: Option<Volume>,
    /// Tablas de cada segmento interpretado, en orden.
    raw: Vec<Vec<RawTable>>,
    metadata2: Option<Vec<(String, String)>>,
    metadata: Option<Vec<(String, String)>>,
    hash_md5: Option<[u8; 16]>,
    digest: (Option<[u8; 16]>, Option<[u8; 20]>),
    errors: Vec<(u64, u64)>,
    /// Se leyó una sección error2 válida.
    errors_read: bool,
    /// Hay una sección error2 ilegible (ya anotada).
    errors_unknown: bool,
    /// Tablas encontradas en todo el conjunto.
    table_total: usize,
    anomalies: Vec<Anomaly>,
    anomaly_total: u64,
}

impl Opener {
    fn new(segs: Vec<Segment>, tolerant: bool, explicit_set: bool) -> Self {
        Self {
            segs,
            tolerant,
            explicit_set,
            volume: None,
            raw: Vec::new(),
            metadata2: None,
            metadata: None,
            hash_md5: None,
            digest: (None, None),
            errors: Vec::new(),
            errors_read: false,
            errors_unknown: false,
            table_total: 0,
            anomalies: Vec::new(),
            anomaly_total: 0,
        }
    }

    fn note(&mut self, kind: AnomalyKind, segment: usize, offset: u64, detail: String) {
        self.anomaly_total += 1;
        if self.anomalies.len() < MAX_ANOMALIES {
            self.anomalies.push(Anomaly {
                kind,
                segment: segment as u32 + 1,
                offset,
                detail,
            });
        }
    }

    fn seg_name(&self, i: usize) -> String {
        self.segs[i]
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Nombre esperado del segmento `n` (desde 1) según el nombre del primero.
    fn expected_name(&self, n: u32) -> String {
        naming::segment_name(&self.segs[0].path, n)
            .unwrap_or_else(|| format!("segmento {n} del conjunto"))
    }

    fn run(mut self) -> Result<EwfImage> {
        let mut last = End::Broken;
        for i in 0..self.segs.len() {
            last = self.walk_segment(i)?;
            match last {
                End::Broken => {
                    if i + 1 < self.segs.len() {
                        self.note(
                            AnomalyKind::SegmentsIgnored,
                            i,
                            0,
                            format!(
                                "no se usan los {} segmentos siguientes: sus trozos no se pueden situar",
                                self.segs.len() - i - 1
                            ),
                        );
                        // Sus tablas no se usan, pero error2 (en el último segmento) guarda
                        // sectores absolutos del medio.
                        for j in i + 1..self.segs.len() {
                            last = self.scan_error2(j);
                        }
                    }
                    break;
                }
                End::Done if i + 1 < self.segs.len() => {
                    return Err(mismatch(format!(
                        "el segmento {} («{}») cierra el conjunto y se indicaron {} ficheros más",
                        i + 1,
                        self.seg_name(i),
                        self.segs.len() - i - 1
                    )));
                }
                _ => {}
            }
        }
        if last == End::Next {
            let used = self.raw.len();
            let missing = self.expected_name(used as u32 + 1);
            if !self.explicit_set || !self.tolerant {
                return Err(IoError::ExternalReference {
                    format: FORMAT,
                    reference: sanitize(&missing),
                });
            }
            let len = self.segs[used - 1].len;
            self.note(
                AnomalyKind::MissingSegments,
                used - 1,
                len,
                format!("falta «{missing}» y los segmentos siguientes: sus trozos son ilegibles"),
            );
        }
        // error2 va al final del conjunto: si no se llegó a `done`, puede haber sectores que el
        // adquirente no leyó y rellenó sin que aquí se sepa cuáles.
        if last != End::Done && !self.errors_read && !self.errors_unknown {
            self.errors_unknown = true;
            let i = self.raw.len() - 1;
            self.note(
                AnomalyKind::AcquisitionErrorsUnknown,
                i,
                0,
                "no se llegó al final del conjunto: los sectores que el adquirente no pudo leer y \
                 rellenó (sección error2) no se pueden marcar"
                    .into(),
            );
        }
        self.finish()
    }

    /// Modo tolerante: busca la sección error2 en un segmento cuyas tablas no se usan porque la
    /// cadena se rompió antes. Solo se acepta si el segmento es el que corresponde a esa posición y
    /// su copia del volumen coincide con la del primero. Devuelve cómo termina el segmento.
    fn scan_error2(&mut self, i: usize) -> End {
        let len = self.segs[i].len;
        let mut head = [0u8; FILE_HEADER_LEN as usize];
        if len < FILE_HEADER_LEN || read_exact_at(&self.segs[i].file, 0, &mut head).is_err() {
            return End::Broken;
        }
        match parse_file_header(&head) {
            Ok(h) if h.variant.is_supported() && u32::from(h.segment) == i as u32 + 1 => {}
            _ => return End::Broken,
        }
        let mut same_set = false;
        let mut off = FILE_HEADER_LEN;
        loop {
            let mut d = [0u8; DESCRIPTOR_LEN as usize];
            if off.checked_add(DESCRIPTOR_LEN).is_none_or(|e| e > len)
                || read_exact_at(&self.segs[i].file, off, &mut d).is_err()
            {
                return End::Broken;
            }
            let Ok(desc) = parse_descriptor(&d) else {
                return End::Broken;
            };
            let kind = desc.kind.as_str();
            if kind == "next" || kind == "done" {
                return match (same_set && desc.next == off, kind) {
                    (false, _) => End::Broken,
                    (true, "done") => End::Done,
                    (true, _) => End::Next,
                };
            }
            let next = desc.next;
            if next < off + DESCRIPTOR_LEN
                || next > len
                || (desc.size != 0 && desc.size != next - off)
            {
                return End::Broken;
            }
            let data_len = next - off - DESCRIPTOR_LEN;
            match kind {
                "volume" | "disk" | "data" => {
                    let copy = self
                        .section_data(i, off, data_len.min(VOLUME_E01_LEN as u64))
                        .ok()
                        .and_then(|b| parse_volume(&b).ok());
                    match (copy, self.volume) {
                        (Some(v), Some(first)) if volume_differs(&first, &v).is_none() => {
                            same_set = true;
                        }
                        (Some(_), _) => return End::Broken,
                        (None, _) => {}
                    }
                }
                "error2" if same_set => match self.read_error2(i, off, data_len) {
                    Ok(()) => {}
                    Err(_) => return End::Broken,
                },
                _ => {}
            }
            off = next;
        }
    }

    /// Recorre la cadena de secciones del segmento `i`.
    fn walk_segment(&mut self, i: usize) -> Result<End> {
        let len = self.segs[i].len;
        if len < FILE_HEADER_LEN {
            return Err(corrupt(format!(
                "«{}» es más corto que la cabecera EWF",
                self.seg_name(i)
            )));
        }
        let mut head = [0u8; FILE_HEADER_LEN as usize];
        read_exact_at(&self.segs[i].file, 0, &mut head)?;
        let fh = parse_file_header(&head)
            .map_err(|e| corrupt(format!("«{}»: {e}", self.seg_name(i))))?;
        if !fh.variant.is_supported() {
            return Err(unsupported(format!(
                "variante {} no soportada (solo EWF-E01)",
                fh.variant.name()
            )));
        }
        let want = i as u32 + 1;
        if u32::from(fh.segment) != want {
            if i == 0 {
                return Err(IoError::ExternalReference {
                    format: FORMAT,
                    reference: sanitize(&format!(
                        "{} (este fichero es el segmento {}; el conjunto empieza por el segmento 1)",
                        self.expected_name(1),
                        fh.segment
                    )),
                });
            }
            return Err(mismatch(format!(
                "«{}» es el segmento {} y en esa posición del conjunto va el segmento {want}",
                self.seg_name(i),
                fh.segment
            )));
        }
        let mut tables = Vec::new();
        let mut area: Option<(u64, u64)> = None;
        let mut off = FILE_HEADER_LEN;
        let end = loop {
            match self.section(i, off, &mut area, &mut tables) {
                Ok(Step::Continue(next)) => off = next,
                Ok(Step::End(kind)) => break kind,
                Err(Broken(why)) => {
                    let detail = format!(
                        "segmento {} («{}»), sección en el byte {off}: {why}",
                        i + 1,
                        self.seg_name(i)
                    );
                    if !self.tolerant {
                        return Err(corrupt(detail));
                    }
                    self.note(AnomalyKind::SectionChainBroken, i, off, detail);
                    break End::Broken;
                }
                Err(Fatal(e)) => return Err(e),
            }
        };
        self.raw.push(tables);
        Ok(end)
    }

    /// Lee los datos de una sección (acotados por quien llama).
    fn section_data(&self, i: usize, off: u64, len: u64) -> Result<Vec<u8>> {
        let mut b = vec![0u8; len as usize];
        read_exact_at(&self.segs[i].file, off + DESCRIPTOR_LEN, &mut b)?;
        Ok(b)
    }

    /// Interpreta la sección del byte `off` del segmento `i`.
    fn section(
        &mut self,
        i: usize,
        off: u64,
        area: &mut Option<(u64, u64)>,
        tables: &mut Vec<RawTable>,
    ) -> std::result::Result<Step, SectionError> {
        let len = self.segs[i].len;
        if off.checked_add(DESCRIPTOR_LEN).is_none_or(|e| e > len) {
            return Err(Broken(format!(
                "el descriptor sale del fichero ({len} bytes): segmento truncado"
            )));
        }
        let mut d = [0u8; DESCRIPTOR_LEN as usize];
        read_exact_at(&self.segs[i].file, off, &mut d)?;
        let desc = parse_descriptor(&d).map_err(Broken)?;
        let kind = desc.kind.as_str();
        if kind == "next" || kind == "done" {
            if desc.next != off {
                return Err(Broken(format!(
                    "la sección {kind} debe apuntar a sí misma y apunta al byte {}",
                    desc.next
                )));
            }
            if off + DESCRIPTOR_LEN < len {
                self.note(
                    AnomalyKind::TrailingData,
                    i,
                    off + DESCRIPTOR_LEN,
                    format!(
                        "{} bytes tras la sección {kind}, ignorados",
                        len - off - DESCRIPTOR_LEN
                    ),
                );
            }
            return Ok(Step::End(if kind == "done" {
                End::Done
            } else {
                End::Next
            }));
        }
        let next = desc.next;
        if next <= off || next < off + DESCRIPTOR_LEN || next > len {
            return Err(Broken(format!(
                "la siguiente sección ({next}) no está detrás de esta ni dentro del fichero ({len} bytes)"
            )));
        }
        if desc.size != 0 && desc.size != next - off {
            return Err(Broken(format!(
                "el tamaño declarado ({}) no coincide con la distancia a la siguiente sección ({}): dos interpretaciones posibles",
                desc.size,
                next - off
            )));
        }
        let data_len = next - off - DESCRIPTOR_LEN;
        match kind {
            "header2" | "header" => {
                let have = if kind == "header2" {
                    self.metadata2.is_some()
                } else {
                    self.metadata.is_some()
                };
                if i == 0 && !have {
                    if data_len > MAX_HEADER_COMPRESSED {
                        self.note(
                            AnomalyKind::HeaderUnreadable,
                            i,
                            off,
                            format!(
                                "sección {kind} de {data_len} bytes, demasiado grande; se ignora"
                            ),
                        );
                    } else {
                        let b = self.section_data(i, off, data_len)?;
                        match parse_header_section(&b, kind == "header2") {
                            Ok(v) if kind == "header2" => self.metadata2 = Some(v),
                            Ok(v) => self.metadata = Some(v),
                            Err(e) => self.note(
                                AnomalyKind::HeaderUnreadable,
                                i,
                                off,
                                format!("sección {kind}: {e}"),
                            ),
                        }
                    }
                }
            }
            "volume" | "disk" | "data" => {
                let n = data_len.min(VOLUME_E01_LEN as u64);
                let b = self.section_data(i, off, n)?;
                match (parse_volume(&b), self.volume) {
                    (Ok(v), None) if i == 0 && kind != "data" => self.volume = Some(v),
                    (Ok(v), Some(first)) => {
                        if let Some(why) = volume_differs(&first, &v) {
                            let detail = format!(
                                "la sección {kind} del segmento {} («{}») no corresponde al volumen del segmento 1: {why}",
                                i + 1,
                                self.seg_name(i)
                            );
                            return Err(Fatal(if i == 0 {
                                corrupt(detail)
                            } else {
                                mismatch(detail)
                            }));
                        }
                    }
                    (Ok(_), None) => {
                        return Err(Fatal(corrupt(format!(
                        "sección {kind} en el segmento {} sin sección de volumen en el segmento 1",
                        i + 1
                    ))))
                    }
                    (Err(e), None) if i == 0 && kind != "data" => {
                        return Err(Fatal(corrupt(format!("sección {kind}: {e}"))))
                    }
                    (Err(e), _) => self.note(
                        AnomalyKind::VolumeCopyDamaged,
                        i,
                        off,
                        format!("copia {kind} del volumen dañada: {e}"),
                    ),
                }
            }
            "sectors" => *area = Some((off + DESCRIPTOR_LEN, next)),
            "table" | "table2" => {
                let Some(a) = *area else {
                    return Err(Fatal(unsupported(
                        "tabla sin sección sectors previa en el segmento (disposición de EnCase 1 o SMART, no soportada)"
                            .into(),
                    )));
                };
                if self.table_total >= MAX_TABLES {
                    return Err(Fatal(unsupported(format!(
                        "más de {MAX_TABLES} tablas en el conjunto"
                    ))));
                }
                self.table_total += 1;
                let t = self.read_raw_table(i, off, data_len, a, kind == "table2")?;
                tables.push(t);
            }
            "hash" => {
                let b = self.section_data(i, off, data_len.min(36))?;
                match parse_hash(&b) {
                    Ok(h) => self.hash_md5 = h,
                    Err(e) => self.note(AnomalyKind::HashSectionDamaged, i, off, e),
                }
            }
            "digest" => {
                let b = self.section_data(i, off, data_len.min(80))?;
                match parse_digest(&b) {
                    Ok(d) => self.digest = d,
                    Err(e) => self.note(AnomalyKind::HashSectionDamaged, i, off, e),
                }
            }
            "error2" => self.read_error2(i, off, data_len)?,
            "ltree" | "ltypes" => {
                return Err(Fatal(unsupported(
                    "sección de pruebas lógicas (EWF-L01) no soportada".into(),
                )))
            }
            "session" | "xheader" | "xhash" => {}
            "incomplete" => self.note(
                AnomalyKind::Incomplete,
                i,
                off,
                "sección incomplete: la adquisición pudo quedar incompleta".into(),
            ),
            other => {
                let other = sanitize(other);
                self.note(
                    AnomalyKind::UnknownSection,
                    i,
                    off,
                    format!("sección desconocida «{other}», ignorada"),
                )
            }
        }
        Ok(Step::Continue(next))
    }

    fn read_raw_table(
        &mut self,
        i: usize,
        off: u64,
        data_len: u64,
        area: (u64, u64),
        mirror: bool,
    ) -> Result<RawTable> {
        let mut t = RawTable {
            mirror,
            offset: off,
            area,
            header: None,
            entries_ok: false,
        };
        if data_len < TABLE_HEADER_LEN {
            return Ok(t);
        }
        let hb = self.section_data(i, off, TABLE_HEADER_LEN)?;
        let Ok(h) = parse_table_header(&hb) else {
            return Ok(t);
        };
        if h.count == 0 || h.count > MAX_TABLE_ENTRIES {
            if h.count > MAX_TABLE_ENTRIES {
                return Err(unsupported(format!(
                    "tabla de {} entradas (como mucho {MAX_TABLE_ENTRIES})",
                    h.count
                )));
            }
            return Ok(t);
        }
        t.header = Some(h);
        let need = TABLE_HEADER_LEN + u64::from(h.count) * 4 + 4;
        if need <= data_len {
            let n = h.count as usize * 4;
            let mut b = vec![0u8; n + 4];
            read_exact_at(&self.segs[i].file, t.entries_at(), &mut b)?;
            t.entries_ok = adler32(&b[..n]) == le_u32(&b, n);
        }
        Ok(t)
    }

    fn read_error2(
        &mut self,
        i: usize,
        off: u64,
        data_len: u64,
    ) -> std::result::Result<(), SectionError> {
        let parsed = (|| -> std::result::Result<Vec<(u64, u64)>, String> {
            if data_len < ERROR2_HEADER_LEN as u64 {
                return Err("sección error2 incompleta".into());
            }
            let h = self
                .section_data(i, off, ERROR2_HEADER_LEN as u64)
                .map_err(|e| e.to_string())?;
            let count = parse_error2_header(&h)?;
            if count > MAX_ACQUISITION_ERRORS {
                return Err(format!(
                    "error2 con {count} entradas (como mucho {MAX_ACQUISITION_ERRORS})"
                ));
            }
            let need = u64::from(count) * 8 + 4;
            if ERROR2_HEADER_LEN as u64 + need > data_len {
                return Err("entradas de error2 fuera de la sección".into());
            }
            let mut b = vec![0u8; need as usize];
            read_exact_at(
                &self.segs[i].file,
                off + DESCRIPTOR_LEN + ERROR2_HEADER_LEN as u64,
                &mut b,
            )
            .map_err(|e| e.to_string())?;
            parse_error2_entries(&b, count)
        })();
        match parsed {
            Ok(v) => {
                self.errors.extend(v);
                self.errors_read = true;
                Ok(())
            }
            Err(e) if !self.tolerant => Err(Fatal(corrupt(format!(
                "sección error2 ilegible ({e}): no se sabe qué sectores no pudo leer el adquirente"
            )))),
            Err(e) => {
                self.errors_unknown = true;
                self.note(
                    AnomalyKind::AcquisitionErrorsUnknown,
                    i,
                    off,
                    format!("sección error2 ilegible ({e}): los sectores que el adquirente no pudo leer y rellenó no se pueden marcar"),
                );
                Ok(())
            }
        }
    }

    /// Segunda pasada: elige la copia de cada tabla, valida las entradas y construye el lector.
    fn finish(mut self) -> Result<EwfImage> {
        let v = self
            .volume
            .ok_or_else(|| corrupt("falta la sección de volumen en el segmento 1".into()))?;
        let bps = v.bytes_per_sector;
        validate_sector_size(bps).map_err(|_| {
            unsupported(format!(
                "{bps} bytes por sector (se admiten potencias de 2 de 512 a 65536)"
            ))
        })?;
        let chunk_bytes = u64::from(v.sectors_per_chunk) * u64::from(bps);
        if v.sectors_per_chunk == 0 || chunk_bytes > MAX_CHUNK_BYTES {
            return Err(unsupported(format!(
                "trozos de {} sectores de {bps} B (como mucho {MAX_CHUNK_BYTES} bytes)",
                v.sectors_per_chunk
            )));
        }
        let media_size = v
            .sector_count
            .checked_mul(u64::from(bps))
            .filter(|&m| m > 0)
            .ok_or_else(|| corrupt(format!("número de sectores no válido ({})", v.sector_count)))?;
        let chunk_count = u64::from(v.chunk_count);
        if chunk_count != media_size.div_ceil(chunk_bytes) {
            return Err(corrupt(format!(
                "el volumen declara {chunk_count} trozos y {} sectores de {bps} B, que ocupan {} trozos de {chunk_bytes} B",
                v.sector_count,
                media_size.div_ceil(chunk_bytes)
            )));
        }

        // Elección de la copia de cada tabla.
        let raw = std::mem::take(&mut self.raw);
        let mut picked: Vec<(usize, RawTable, Option<RawTable>)> = Vec::new();
        for (seg, list) in raw.into_iter().enumerate() {
            let mut k = 0;
            while k < list.len() {
                let t = list[k].clone();
                let m = list
                    .get(k + 1)
                    .filter(|m| m.mirror && !t.mirror && m.area == t.area)
                    .cloned();
                k += if m.is_some() { 2 } else { 1 };
                picked.push((seg, t, m));
            }
        }
        let mut total: u64 = 0;
        let mut tables: Vec<TableRef> = Vec::new();
        let mut lost: Vec<(u64, u32)> = Vec::new();
        for (seg, t, m) in picked {
            let table_ok = t.header.is_some() && t.entries_ok;
            let mirror_ok = m
                .as_ref()
                .is_some_and(|m| m.header.is_some() && m.entries_ok);
            let (use_t, mirror_cmp) = match (table_ok, mirror_ok) {
                (true, true) => {
                    let (a, b) = (t.header.unwrap(), m.as_ref().unwrap().header.unwrap());
                    if a.count != b.count || a.base != b.base {
                        let detail = format!(
                            "segmento {}: la tabla del byte {} y su copia table2 declaran {} y {} entradas (base {} y {})",
                            seg + 1,
                            t.offset,
                            a.count,
                            b.count,
                            a.base,
                            b.base
                        );
                        if !self.tolerant {
                            return Err(corrupt(detail));
                        }
                        self.note(AnomalyKind::SectionChainBroken, seg, t.offset, detail);
                        break;
                    }
                    (Some(t.clone()), m.clone())
                }
                (true, false) => {
                    if !t.mirror {
                        let (kind, why) = match &m {
                            None => (AnomalyKind::MirrorMissing, "sin copia table2"),
                            Some(_) => (AnomalyKind::MirrorDamaged, "copia table2 dañada"),
                        };
                        self.note(
                            kind,
                            seg,
                            t.offset,
                            format!("tabla del byte {}: {why}", t.offset),
                        );
                    } else {
                        self.note(
                            AnomalyKind::MirrorMissing,
                            seg,
                            t.offset,
                            format!(
                                "table2 del byte {} sin tabla principal; se usa la copia",
                                t.offset
                            ),
                        );
                    }
                    (Some(t.clone()), None)
                }
                (false, true) => {
                    let mm = m.clone().unwrap();
                    self.note(
                        AnomalyKind::TableFromMirror,
                        seg,
                        t.offset,
                        format!(
                            "tabla del byte {} dañada; se usa su copia table2 del byte {}",
                            t.offset, mm.offset
                        ),
                    );
                    (Some(mm), None)
                }
                (false, false) => {
                    let count = t
                        .header
                        .or(m.as_ref().and_then(|m| m.header))
                        .map(|h| h.count)
                        .filter(|&c| {
                            m.as_ref()
                                .and_then(|m| m.header)
                                .is_none_or(|h| h.count == c)
                        });
                    let detail = format!(
                        "segmento {}: la tabla del byte {} y su copia están dañadas",
                        seg + 1,
                        t.offset
                    );
                    if !self.tolerant {
                        return Err(corrupt(detail));
                    }
                    match count {
                        Some(c) => {
                            self.note(
                                AnomalyKind::TableLost,
                                seg,
                                t.offset,
                                format!("{detail}: sus {c} trozos son ilegibles"),
                            );
                            lost.push((total, c));
                            tables.push(TableRef {
                                segment: seg,
                                entries_at: None,
                                mirror_at: None,
                                count: c,
                                base: 0,
                                first_chunk: total,
                                area: t.area,
                                last_end: t.area.1,
                            });
                            total += u64::from(c);
                            continue;
                        }
                        None => {
                            self.note(
                                AnomalyKind::SectionChainBroken,
                                seg,
                                t.offset,
                                format!("{detail} y no se sabe cuántos trozos describen: los siguientes no se pueden situar"),
                            );
                            break;
                        }
                    }
                }
            };
            let u = use_t.unwrap();
            let h = u.header.unwrap();
            tables.push(TableRef {
                segment: seg,
                entries_at: Some(u.entries_at()),
                mirror_at: mirror_cmp.map(|m| m.entries_at()),
                count: h.count,
                base: h.base,
                first_chunk: total,
                area: u.area,
                last_end: u.area.1,
            });
            total += u64::from(h.count);
        }
        let mut known = total;
        if known > chunk_count {
            let detail =
                format!("las tablas describen {known} trozos y el volumen declara {chunk_count}");
            if !self.tolerant {
                return Err(corrupt(detail));
            }
            self.note(
                AnomalyKind::ExtraChunks,
                0,
                0,
                format!("{detail}; los sobrantes se ignoran"),
            );
            known = chunk_count;
        } else if known < chunk_count
            && self.anomalies.iter().all(|a| {
                !matches!(
                    a.kind,
                    AnomalyKind::MissingSegments
                        | AnomalyKind::SectionChainBroken
                        | AnomalyKind::SegmentsIgnored
                )
            })
        {
            let detail =
                format!("las tablas describen {known} trozos y el volumen declara {chunk_count}");
            if !self.tolerant {
                return Err(corrupt(detail));
            }
            self.note(
                AnomalyKind::MissingChunks,
                0,
                0,
                format!("{detail}; los que faltan son ilegibles"),
            );
        }

        // Presupuesto: registro de daños (1 bit por trozo) proporcional a las tablas leídas, nunca
        // al número de trozos que declara el volumen (los que no tienen tabla no necesitan bit).
        let mut budget = Budget::new(FORMAT);
        budget.add_tables(total.saturating_mul(4));
        let mut damage = Damage::new(FORMAT, known.max(1), self.tolerant, &mut budget)?;
        for &(first, c) in &lost {
            for k in first..(first + u64::from(c)).min(known) {
                damage.add(k, String::new)?;
            }
        }

        // Validación de las entradas, zona por zona.
        let segs = &self.segs;
        let max = max_stored(chunk_bytes);
        let mut prev: Option<(u64, u64)> = None; // (trozo, inicio) pendiente de cerrar
        let mut cur_area: Option<(usize, (u64, u64))> = None;
        let mut prev_table: Option<usize> = None;
        let mut compressed = 0u64;
        // El primer trozo sobrante (`known`, solo en modo tolerante) cierra el último válido con su
        // inicio, pero no se marca ni se cuenta.
        let mark = |damage: &mut Damage, k: u64, why: &dyn Fn() -> String| -> Result<()> {
            if k < known {
                damage.add(k, why)?;
            }
            Ok(())
        };
        let close = |prev: &mut Option<(u64, u64)>, end: u64, damage: &mut Damage| -> Result<()> {
            if let Some((pk, pstart)) = prev.take().filter(|p| p.0 < known) {
                if end <= pstart || end - pstart > max {
                    damage.add(pk, || {
                        format!("el trozo {pk} ocupa los bytes {pstart} a {end}: tamaño almacenado fuera de límites")
                    })?;
                }
            }
            Ok(())
        };
        for ti in 0..tables.len() {
            let t = tables[ti].clone();
            if t.first_chunk > known {
                break;
            }
            let key = (t.segment, t.area);
            if cur_area != Some(key) {
                if let Some((_, a)) = cur_area {
                    close(&mut prev, a.1, &mut damage)?;
                }
                prev = None;
                prev_table = None;
                cur_area = Some(key);
            }
            let Some(at) = t.entries_at else {
                // Tabla perdida: sus trozos ya están descartados y el final del trozo anterior
                // de la misma zona es desconocido.
                if let Some((pk, _)) = prev.take() {
                    damage.add(pk, String::new)?;
                }
                prev_table = None;
                continue;
            };
            let entries = read_entries(&segs[t.segment].file, at, t.count)?;
            let mirror = match t.mirror_at {
                Some(mat) => Some(read_entries(&segs[t.segment].file, mat, t.count)?),
                None => None,
            };
            for (j, &e) in entries.iter().enumerate() {
                let k = t.first_chunk + j as u64;
                if k > known {
                    break;
                }
                if let Some(m) = &mirror {
                    if m[j] != e {
                        let detail = format!(
                            "la entrada del trozo {k} difiere entre la tabla y su copia table2 ({e:#010x} y {:#010x})",
                            m[j]
                        );
                        if j > 0 {
                            damage.add(k - 1, || detail.clone())?;
                        }
                        mark(&mut damage, k, &|| detail.clone())?;
                    }
                }
                if e & ENTRY_COMPRESSED != 0 && k < known {
                    compressed += 1;
                }
                let start = t.base.checked_add(u64::from(e & ENTRY_OFFSET_MASK));
                match start.filter(|&s| s >= t.area.0 && s < t.area.1) {
                    None => {
                        let s = start.unwrap_or(u64::MAX);
                        mark(&mut damage, k, &|| {
                            format!(
                                "el trozo {k} empieza en el byte {s}, fuera de su sección sectors"
                            )
                        })?;
                        if let Some((pk, _)) = prev.take() {
                            damage.add(pk, || {
                                format!("el trozo {pk} termina donde empieza el trozo {k}, que no es válido")
                            })?;
                        }
                    }
                    Some(s) => {
                        if let Some((pk, pstart)) = prev {
                            if s <= pstart {
                                let prev_off = pstart.saturating_sub(t.base);
                                if !self.tolerant
                                    && overflows_31_bits(prev_off, e, t.base, t.area.1)
                                {
                                    return Err(unsupported(format!(
                                        "la sección sectors pasa de 2 GiB y la tabla usa desplazamientos de 32 bits desde el trozo {k} (EnCase 6.7), no soportados"
                                    )));
                                }
                                damage.add(pk, || {
                                    format!("los trozos {pk} y {k} no están en orden creciente en el fichero")
                                })?;
                                mark(&mut damage, k, &String::new)?;
                                prev = Some((k, s));
                                continue;
                            }
                        }
                        close(&mut prev, s, &mut damage)?;
                        if j == 0 {
                            if let Some(pt) = prev_table {
                                tables[pt].last_end = s;
                            }
                        }
                        prev = Some((k, s));
                    }
                }
            }
            prev_table = Some(ti);
        }
        if let Some((_, a)) = cur_area {
            close(&mut prev, a.1, &mut damage)?;
        }

        // Hashes almacenados.
        let (dmd5, dsha1) = self.digest;
        if let (Some(a), Some(b)) = (self.hash_md5, dmd5) {
            if a != b {
                self.note(
                    AnomalyKind::HashesDisagree,
                    0,
                    0,
                    format!(
                        "las secciones hash ({}) y digest ({}) guardan MD5 distintos; se usa el de digest",
                        hex(&a),
                        hex(&b)
                    ),
                );
            }
        }
        let stored_md5 = dmd5.or(self.hash_md5);

        // Sectores con error de adquisición, ordenados, fusionados y recortados al contenido.
        let sectors = v.sector_count;
        let mut errors: Vec<(u64, u64)> = self
            .errors
            .iter()
            .filter(|e| e.0 < sectors)
            .map(|&(a, n)| (a, n.min(sectors - a)))
            .collect();
        errors.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (a, n) in errors {
            match merged.last_mut() {
                Some(l) if a <= l.0 + l.1 => l.1 = l.1.max(a + n - l.0),
                _ => merged.push((a, n)),
            }
        }
        if !merged.is_empty() {
            let n: u64 = merged.iter().map(|e| e.1).sum();
            self.note(
                AnomalyKind::AcquisitionErrors,
                self.segs.len() - 1,
                0,
                format!(
                    "{n} sectores en {} tramos no se pudieron leer al adquirir (error2)",
                    merged.len()
                ),
            );
        }

        let metadata: Vec<(String, String)> = self
            .metadata2
            .take()
            .or(self.metadata.take())
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, _)| k != "p")
            .map(|(k, v)| (sanitize(&k), sanitize(&v)))
            .collect();
        let max_count = tables.iter().map(|t| t.count).max().unwrap_or(1);
        let info = EwfInfo {
            segments: self.segs.len() as u32,
            chunk_count,
            sectors_per_chunk: v.sectors_per_chunk,
            bytes_per_sector: bps,
            sector_count: v.sector_count,
            media_size,
            compressed_chunks: compressed,
            media_type: v.media_type,
            media_flags: v.media_flags,
            compression_level: v.compression_level,
            set_identifier: v.set_identifier,
            metadata,
            stored_md5,
            stored_sha1: dsha1,
            acquisition_errors: merged.clone(),
            acquisition_errors_unknown: self.errors_unknown,
            anomalies: std::mem::take(&mut self.anomalies),
            anomaly_total: self.anomaly_total,
        };
        Ok(EwfImage {
            segments: self.segs,
            tables,
            chunk_bytes,
            chunk_count,
            known_chunks: known,
            media_size,
            sector_size: bps,
            damage,
            tolerant: self.tolerant,
            acquisition_errors: merged,
            chunk_cache: GrainCache::new(chunk_bytes),
            table_cache: GrainCache::with_capacity(
                TABLE_CACHE_BYTES,
                (u64::from(max_count) * 4).max(TABLE_CACHE_BYTES / TABLE_CACHE_SLOTS),
            ),
            info,
        })
    }
}

/// `true` si una entrada `e` que parece retroceder respecto al desplazamiento anterior `prev` es en
/// realidad un desplazamiento de 32 bits: EnCase 6.7 escribe secciones sectors de más de 2 GiB en
/// las que el bit 31 deja de indicar compresión.
pub(super) fn overflows_31_bits(prev: u64, e: u32, base: u64, area_end: u64) -> bool {
    e & ENTRY_COMPRESSED != 0
        && u64::from(e & ENTRY_OFFSET_MASK) <= prev
        && u64::from(e) > prev
        && base
            .checked_add(u64::from(e))
            .is_some_and(|start| start < area_end)
}

/// Lee las `count` entradas de una tabla y comprueba la suma del pie.
fn read_entries(file: &File, at: u64, count: u32) -> Result<Vec<u32>> {
    let n = count as usize * 4;
    let mut b = vec![0u8; n + 4];
    read_exact_at(file, at, &mut b)?;
    if adler32(&b[..n]) != le_u32(&b, n) {
        return Err(corrupt(format!(
            "la tabla del byte {at} ha cambiado durante la apertura"
        )));
    }
    Ok(b[..n]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect())
}

/// Diferencia entre el volumen del segmento 1 y una copia (`disk`, `data`), si la hay.
fn volume_differs(a: &Volume, b: &Volume) -> Option<String> {
    if a.chunk_count != b.chunk_count {
        return Some(format!("{} y {} trozos", a.chunk_count, b.chunk_count));
    }
    if a.sectors_per_chunk != b.sectors_per_chunk || a.bytes_per_sector != b.bytes_per_sector {
        return Some("geometría de trozo distinta".into());
    }
    if a.sector_count != b.sector_count {
        return Some(format!("{} y {} sectores", a.sector_count, b.sector_count));
    }
    if a.set_identifier != [0; 16]
        && b.set_identifier != [0; 16]
        && a.set_identifier != b.set_identifier
    {
        return Some(format!(
            "identificador del conjunto {} y {}",
            hex(&a.set_identifier),
            hex(&b.set_identifier)
        ));
    }
    None
}
