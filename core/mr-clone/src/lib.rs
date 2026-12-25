//! Copia de sectores (#96, M9): clonado de un origen de bloques a un fichero de imagen en bruto
//! (o dividido en partes) con registro, reanudación exacta, reintento de ilegibles desde el
//! registro y mapfile compatible con GNU ddrescue. Comportamiento en `docs/formatos/clonado.md`,
//! decisiones en ADR-040.
//!
//! Invariantes (comprobadas por las pruebas):
//! 1. **Lo ilegible nunca pasa por dato**: cada sector del origen tiene su estado en el mapa
//!    ([`map::CloneMap`]); en el destino, los ilegibles llevan el relleno de ilegibles y los
//!    saltados (sin recortar, sin raspar) el de saltados (ADR-019, ADR-021). El mapa se exporta
//!    como mapfile ([`CloneLog::render`]), como lista de rangos ([`ranges`]) y como mapa de
//!    validez ([`map::CloneMap::validity_map`]).
//! 2. **Reanudación exacta**: el siguiente paso depende solo del registro ([`engine`]); una copia
//!    cortada en cualquier punto y reanudada da el mismo destino y el mismo mapa.
//! 3. **El registro nunca se adelanta al destino**: se guarda después de sincronizar lo escrito.
//! 4. **Memoria acotada**: un bloque de lectura (como mucho `MAX_READ_REQUEST`), una cola de dos
//!    bloques con el hilo de escritura y un mapa de como mucho [`map::MAX_RUNS`] tramos.
//! 5. Este crate no abre ficheros de destino: los recibe abiertos de `mr-api`, que aplica la
//!    política de salida (nunca el origen, ni un dispositivo, ni un fichero ajeno).

pub mod engine;
pub mod log;
pub mod map;
pub mod mapfile;
pub mod ranges;
pub mod target;

use std::io;

use thiserror::Error;

pub use engine::{
    run, CloneObserver, CloneProgress, CloneSummary, CloneTarget, LogStore, NoObserver, RunOptions,
    RunStatus,
};
pub use log::{
    CloneLog, CloneOptions, DestMeta, Direction, Geometry, LogError, Position, SourceMeta,
};
pub use map::{CloneMap, MapError, Status};
pub use mapfile::{Mapfile, MapfileError, Phase};
pub use target::{MemLog, MemTarget, PartedFiles};

/// Errores del clonado.
#[derive(Debug, Error)]
pub enum CloneError {
    #[error("opciones de clonado no válidas: {0}")]
    InvalidOptions(String),
    #[error(transparent)]
    Map(#[from] MapError),
    #[error(transparent)]
    Log(#[from] LogError),
    #[error("el registro no corresponde a este clonado: {0}")]
    Mismatch(String),
    #[error("error al escribir el destino del clonado: {0}")]
    Target(#[source] io::Error),
    #[error("error al guardar el registro del clonado: {0}")]
    LogSave(#[source] io::Error),
}

/// Clonado en curso o por reanudar: su registro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneJob {
    log: CloneLog,
}

impl CloneJob {
    /// Clonado nuevo de un origen de `geometry`: todo no intentado, primera pasada de copia.
    pub fn new(
        id: String,
        created: u64,
        geometry: Geometry,
        source: SourceMeta,
        dest: DestMeta,
        options: CloneOptions,
    ) -> Result<Self, CloneError> {
        mr_io::validate_sector_size(geometry.sector_size)
            .map_err(|e| CloneError::InvalidOptions(e.to_string()))?;
        if geometry.size == 0 {
            return Err(CloneError::InvalidOptions("el origen está vacío".into()));
        }
        engine::validate_options(&options, geometry.sector_size)?;
        let units = geometry.units();
        let pos = match options.direction {
            Direction::Forward => 0,
            Direction::Reverse => units,
        };
        Ok(Self {
            log: CloneLog {
                id,
                engine: mr_common::ENGINE_VERSION.to_string(),
                created,
                geometry,
                source,
                dest,
                options,
                position: Position {
                    phase: Phase::Copying,
                    pass: 1,
                    pos,
                },
                finalized: false,
                map: CloneMap::new(units),
            },
        })
    }

    /// Clonado a partir del texto de su registro (reanudación).
    pub fn parse(text: &str) -> Result<Self, CloneError> {
        Ok(Self {
            log: CloneLog::parse(text)?,
        })
    }

    pub fn log(&self) -> &CloneLog {
        &self.log
    }

    /// Texto del registro (con metadatos) o del mapfile limpio (sin ellos).
    pub fn render(&self, now: u64, with_meta: bool) -> String {
        self.log.render(now, with_meta)
    }

    /// Longitud mínima que tiene un fichero del destino con los bytes `[start, end)` de la imagen
    /// según el registro: hasta el último byte escrito, sin contar lo no intentado ni lo que el
    /// origen `src` declara disperso (se da por copiado sin escribirlo). Un fichero más corto ha
    /// perdido datos que el registro da por escritos.
    pub fn min_written_len(&self, src: &dyn mr_io::BlockDevice, start: u64, end: u64) -> u64 {
        engine::min_written_len(&self.log, src, start, end)
    }

    /// `true` si todas las fases terminaron.
    pub fn is_finished(&self) -> bool {
        self.log.position.phase == Phase::Finished
    }

    /// Cambia el número de pasadas de reintento (CL-05). En un clonado terminado con sectores
    /// ilegibles y `passes` > 0, vuelve a la fase de reintentos desde la pasada 1: los ilegibles
    /// del registro se leen otra vez y los que se lean pasan a copiados.
    pub fn set_retry_passes(&mut self, passes: u32) -> Result<(), CloneError> {
        let mut o = self.log.options.clone();
        o.retry_passes = passes;
        engine::validate_options(&o, self.log.geometry.sector_size)?;
        self.log.options = o;
        if self.is_finished() && passes > 0 && self.log.map.count(Status::Bad) > 0 {
            self.log.position = Position {
                phase: Phase::Retrying,
                pass: 1,
                pos: match self.log.options.direction {
                    Direction::Forward => 0,
                    Direction::Reverse => self.log.geometry.units(),
                },
            };
        }
        Ok(())
    }
}
