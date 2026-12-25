//! Imágenes **EWF-E01** (Expert Witness Compression Format, versión 1: E01 de EnCase 2 a 7, FTK
//! Imager, linen y ewfacquire), de uno o varios segmentos, como dispositivo de bloques de solo
//! lectura (issue #97, ADR-041, `docs/formatos/ewf.md`).
//!
//! Fuente: documentación pública del formato EWF del proyecto libewf (sala limpia, ADR-001; no se
//! usa código de libewf). Las herramientas de libewf solo hacen de oráculo en un ejecutor
//! desechable (workflow `ewf-corpus.yml`).
//!
//! - **Segmentos**: [`EwfImage::open`] abre un único fichero; si el conjunto tiene más, devuelve
//!   `IoError::ExternalReference` con el nombre del siguiente. El conjunto completo se abre solo por
//!   petición explícita (`open_split` con el primer segmento, como las imágenes divididas): se
//!   listan los segmentos consecutivos del mismo directorio ([`naming::discover`]) y se comprueba
//!   el número de cada uno, que los intermedios terminan en `next` y el último en `done`, y que las
//!   copias del volumen (`data`) de cada segmento coinciden (identificador del conjunto incluido).
//! - **Validación**: estricta por defecto (cualquier daño estructural da `Corrupt`); tolerante solo
//!   por petición explícita (ADR-020): los trozos con entradas inválidas o ambiguas, de tablas
//!   perdidas o de segmentos ausentes, truncados o con la cadena de secciones rota se entregan
//!   como ilegibles. La copia `table2` sustituye a una tabla dañada en ambos modos (anomalía
//!   [`AnomalyKind::TableFromMirror`]); si ambas son válidas y difieren, estricto falla.
//! - **Trozos**: zlib (Adler-32 incluido) o sin comprimir con su Adler-32; uno que no se puede
//!   comprobar nunca se entrega como datos (`IoError::Read`, `Unreadable` en el mapa de validez).
//!   Los sectores de la sección `error2` (el adquirente no los pudo leer) también son ilegibles.
//! - **Memoria acotada**: de las tablas solo se guarda su ubicación; se cargan bajo demanda en una
//!   caché de 4 MiB, y los trozos descomprimidos en otra de 4 MiB (al menos un elemento). Trozos de
//!   hasta [`image::MAX_CHUNK_BYTES`], tablas de hasta [`image::MAX_TABLE_ENTRIES`] entradas,
//!   registro de daños dentro del presupuesto de ADR-020.
//! - **Metadatos y hashes**: [`EwfImage::info`] da los valores del caso (header2 o header), el MD5
//!   (hash o digest) y el SHA-1 (digest) almacenados, error2 y las anomalías tipadas;
//!   [`EwfImage::verify_stored_hashes`] los comprueba bajo petición.

mod image;
pub mod naming;
pub mod parse;
#[cfg(test)]
mod tests;

pub use image::{EwfImage, MAX_ACQUISITION_ERRORS, MAX_CHUNK_BYTES, MAX_TABLES, MAX_TABLE_ENTRIES};
pub use parse::Variant;

use crate::OpenOptions;
use mr_io::path_policy::{admit, open_regular_file};
use mr_io::{read_exact_at, IoError, Result};
use std::path::Path;

/// Texto de la descripción de un conjunto cuyos errores de adquisición no se conocen
/// ([`EwfInfo::acquisition_errors_unknown`]).
pub const ACQUISITION_ERRORS_UNKNOWN: &str =
    "errores de adquisición DESCONOCIDOS (puede haber relleno del adquirente sin marcar)";

/// Gravedad de una anomalía.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    /// Informativa: no afecta a los datos.
    Notice,
    /// Daño compensado por una redundancia del formato (copia `table2`): los datos son íntegros.
    Compensated,
    /// Hay datos que no se pueden entregar (se leen como ilegibles) o una información perdida.
    DataLoss,
}

/// Tipo de anomalía, con un código estable para informes y pruebas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnomalyKind {
    /// Tabla de trozos dañada; se usa su copia `table2`.
    TableFromMirror,
    /// Tabla sin copia `table2` (todas las variantes E01 la escriben).
    MirrorMissing,
    /// Copia `table2` dañada; se usa la tabla.
    MirrorDamaged,
    /// Tabla y copia dañadas (tolerante): sus trozos son ilegibles.
    TableLost,
    /// Cadena de secciones rota (tolerante): lo que sigue no se puede situar.
    SectionChainBroken,
    /// Segmentos indicados que no se usan porque la cadena se rompió antes.
    SegmentsIgnored,
    /// Faltan los últimos segmentos (tolerante): sus trozos son ilegibles.
    MissingSegments,
    /// Las tablas describen menos trozos que el volumen (tolerante).
    MissingChunks,
    /// Las tablas describen más trozos que el volumen (tolerante): se ignoran.
    ExtraChunks,
    /// Texto de metadatos (header/header2) ilegible.
    HeaderUnreadable,
    /// Sección hash o digest dañada: ese hash no se informa.
    HashSectionDamaged,
    /// Las secciones hash y digest guardan MD5 distintos.
    HashesDisagree,
    /// Copia del volumen (`data`, `disk`) dañada.
    VolumeCopyDamaged,
    /// Sectores que el adquirente no pudo leer (error2): se presentan como ilegibles.
    AcquisitionErrors,
    /// Sección error2 ilegible o no alcanzada (tolerante): no se sabe qué sectores rellenó el adquirente.
    AcquisitionErrorsUnknown,
    /// Sección `incomplete`: adquisición posiblemente incompleta.
    Incomplete,
    /// Sección desconocida, ignorada.
    UnknownSection,
    /// Bytes tras la última sección de un segmento, ignorados.
    TrailingData,
}

impl AnomalyKind {
    /// Código estable.
    pub fn code(self) -> &'static str {
        match self {
            Self::TableFromMirror => "table_from_mirror",
            Self::MirrorMissing => "mirror_missing",
            Self::MirrorDamaged => "mirror_damaged",
            Self::TableLost => "table_lost",
            Self::SectionChainBroken => "section_chain_broken",
            Self::SegmentsIgnored => "segments_ignored",
            Self::MissingSegments => "missing_segments",
            Self::MissingChunks => "missing_chunks",
            Self::ExtraChunks => "extra_chunks",
            Self::HeaderUnreadable => "header_unreadable",
            Self::HashSectionDamaged => "hash_section_damaged",
            Self::HashesDisagree => "hashes_disagree",
            Self::VolumeCopyDamaged => "volume_copy_damaged",
            Self::AcquisitionErrors => "acquisition_errors",
            Self::AcquisitionErrorsUnknown => "acquisition_errors_unknown",
            Self::Incomplete => "incomplete",
            Self::UnknownSection => "unknown_section",
            Self::TrailingData => "trailing_data",
        }
    }

    /// Gravedad.
    pub fn severity(self) -> Severity {
        match self {
            Self::TableFromMirror | Self::MirrorDamaged => Severity::Compensated,
            Self::MirrorMissing
            | Self::HeaderUnreadable
            | Self::HashesDisagree
            | Self::VolumeCopyDamaged
            | Self::Incomplete
            | Self::UnknownSection
            | Self::TrailingData
            | Self::ExtraChunks => Severity::Notice,
            Self::TableLost
            | Self::SectionChainBroken
            | Self::SegmentsIgnored
            | Self::MissingSegments
            | Self::MissingChunks
            | Self::HashSectionDamaged
            | Self::AcquisitionErrors
            | Self::AcquisitionErrorsUnknown => Severity::DataLoss,
        }
    }
}

/// Anomalía encontrada al abrir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anomaly {
    pub kind: AnomalyKind,
    /// Segmento (desde 1); 1 para las anomalías del conjunto.
    pub segment: u32,
    /// Desplazamiento en el segmento (0 si no aplica).
    pub offset: u64,
    /// Explicación legible (texto saneado).
    pub detail: String,
}

/// Información de un conjunto abierto.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EwfInfo {
    pub segments: u32,
    pub chunk_count: u64,
    pub sectors_per_chunk: u32,
    pub bytes_per_sector: u32,
    pub sector_count: u64,
    pub media_size: u64,
    /// Trozos cuya entrada indica compresión.
    pub compressed_chunks: u64,
    pub media_type: u8,
    pub media_flags: u8,
    pub compression_level: u8,
    pub set_identifier: [u8; 16],
    /// Valores del caso (identificador de header2/header → valor saneado), sin el hash de
    /// contraseña (`p`).
    pub metadata: Vec<(String, String)>,
    pub stored_md5: Option<[u8; 16]>,
    pub stored_sha1: Option<[u8; 20]>,
    /// Sectores que el adquirente no pudo leer (`(primero, nº)`).
    pub acquisition_errors: Vec<(u64, u64)>,
    /// Modo tolerante: no se pudo leer la lista de sectores con error de adquisición (error2
    /// dañada o en una parte del conjunto que falta o no se alcanza). Lo que se lee puede incluir
    /// relleno del adquirente sin marcar.
    pub acquisition_errors_unknown: bool,
    /// Anomalías (como mucho 1000; `anomaly_total` las cuenta todas).
    pub anomalies: Vec<Anomaly>,
    pub anomaly_total: u64,
}

impl EwfInfo {
    /// Valor del identificador `key` de los metadatos (`c` caso, `n` prueba, `e` examinador…).
    pub fn metadata_value(&self, key: &str) -> Option<&str> {
        self.metadata
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// Resultado de comprobar un hash almacenado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashOutcome {
    /// La imagen no guarda este hash.
    NotStored,
    /// Coincide con el contenido.
    Match { value: String },
    /// No coincide.
    Mismatch { stored: String, computed: String },
    /// Hay trozos ilegibles: no se calcula (nunca sobre relleno).
    Unverifiable { stored: String },
}

impl HashOutcome {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotStored => "not_stored",
            Self::Match { .. } => "match",
            Self::Mismatch { .. } => "mismatch",
            Self::Unverifiable { .. } => "unverifiable",
        }
    }
}

/// Resultado de [`EwfImage::verify_stored_hashes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHashCheck {
    pub md5: HashOutcome,
    pub sha1: HashOutcome,
    /// Trozos ilegibles encontrados.
    pub unreadable_chunks: u64,
    /// Los primeros (como mucho 1000).
    pub first_unreadable_chunks: Vec<u64>,
    /// Bytes recorridos.
    pub bytes: u64,
}

impl StoredHashCheck {
    /// `true` si hay al menos un hash almacenado y todos coinciden.
    pub fn verified(&self) -> bool {
        let ok = |h: &HashOutcome| matches!(h, HashOutcome::Match { .. } | HashOutcome::NotStored);
        ok(&self.md5)
            && ok(&self.sha1)
            && (self.md5 != HashOutcome::NotStored || self.sha1 != HashOutcome::NotStored)
    }
}

/// Variante EWF de un fichero (por su firma) sin interpretarlo; `None` si no es EWF. Aplica la
/// política de rutas.
pub fn probe_variant(path: &Path) -> Result<Option<Variant>> {
    let canon = admit(path)?;
    let file = open_regular_file(&canon)?;
    let len = file.metadata()?.len();
    if len < 8 {
        return Ok(None);
    }
    let mut sig = [0u8; 8];
    read_exact_at(&file, 0, &mut sig)?;
    Ok(Variant::from_signature(&sig))
}

/// Abre un E01 con la misma política que [`crate::open_image`] (un fichero) o
/// [`crate::open_split`] (`set`: el conjunto que empieza en `path`, petición explícita) y
/// devuelve el lector concreto, para consultar sus metadatos o comprobar sus hashes.
pub fn open_ewf(path: &Path, opts: OpenOptions, set: bool) -> Result<EwfImage> {
    if opts.force_raw {
        return Err(IoError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "una imagen EWF forzada como RAW no tiene hashes almacenados",
        )));
    }
    if set {
        let paths = naming::discover(path)?;
        let canon: Vec<_> = paths.iter().map(|p| admit(p)).collect::<Result<_>>()?;
        EwfImage::open_set(&canon, opts.tolerant)
    } else {
        let canon = admit(path)?;
        let file = open_regular_file(&canon)?;
        EwfImage::open(file, &canon, opts.tolerant)
    }
}
