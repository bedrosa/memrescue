//! Registro del clonado: un mapfile de GNU ddrescue con los metadatos de MemRescue en líneas de
//! comentario `#@ clave=valor` (`docs/formatos/clonado.md`). Es la única fuente de verdad para
//! reanudar: origen, destino, opciones que determinan el resultado, posición en curso y mapa.
//! Como los metadatos son comentarios, el propio registro es un mapfile válido para GNU ddrescue
//! y ddrescuelog.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use thiserror::Error;

use crate::map::{CloneMap, MapError, Status};
use crate::mapfile::{self, Block, MapfileError, Phase};

/// Versión del formato del registro.
pub const LOG_VERSION: u32 = 1;
/// Valor de la clave `formato`.
pub const LOG_FORMAT: &str = "memrescue-clonado";

/// Tamaño del origen en bytes y de su sector. Las unidades del mapa son sectores; la última es
/// parcial si el tamaño no es múltiplo del sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub size: u64,
    pub sector_size: u32,
}

impl Geometry {
    pub fn units(&self) -> u64 {
        self.size.div_ceil(u64::from(self.sector_size))
    }

    /// Byte inicial de la unidad `u` (o el tamaño si `u` es el final).
    pub fn offset(&self, u: u64) -> u64 {
        u.saturating_mul(u64::from(self.sector_size)).min(self.size)
    }

    /// Bytes de `[a, b)`.
    pub fn span(&self, a: u64, b: u64) -> (u64, u64) {
        let s = self.offset(a);
        (s, self.offset(b) - s)
    }

    /// Unidad que empieza en el byte `pos` (el tamaño corresponde al final). `None` si `pos` no
    /// está alineado al sector o queda fuera.
    pub fn unit_of(&self, pos: u64) -> Option<u64> {
        let ss = u64::from(self.sector_size);
        if pos == self.size {
            Some(self.units())
        } else if pos < self.size && pos.is_multiple_of(ss) {
            Some(pos / ss)
        } else {
            None
        }
    }

    /// Bytes de las unidades con `status` según `map`.
    pub fn bytes(&self, map: &CloneMap, status: Status) -> u64 {
        let ss = u64::from(self.sector_size);
        let mut b = map.count(status).saturating_mul(ss);
        let units = self.units();
        if units > 0 && map.status_at(units - 1) == Some(status) {
            b -= units * ss - self.size;
        }
        b
    }
}

/// Sentido de la copia.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Directa: de la LBA 0 hacia el final.
    Forward,
    /// Inversa: del final hacia la LBA 0.
    Reverse,
}

impl Direction {
    pub fn opposite(self) -> Self {
        match self {
            Direction::Forward => Direction::Reverse,
            Direction::Reverse => Direction::Forward,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Direction::Forward => "directa",
            Direction::Reverse => "inversa",
        }
    }
}

/// Opciones que determinan el resultado del clonado: se guardan en el registro y una reanudación
/// las toma de él (salvo los reintentos, ver [`crate::CloneJob::set_retry_passes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneOptions {
    pub direction: Direction,
    /// Sectores por lectura en la primera pasada de copia (la segunda usa bloques 16 veces
    /// menores; recorte, raspado y reintentos van sector a sector).
    pub block_sectors: u32,
    /// Sectores que se saltan tras un bloque fallido en la primera pasada (0 = no saltar). Lo
    /// saltado se lee en la segunda pasada, en sentido contrario.
    pub jump_sectors: u64,
    /// Pasadas de reintento sobre los sectores ilegibles (sentido alterno).
    pub retry_passes: u32,
    /// Relleno de los sectores ilegibles en el destino.
    pub bad_fill: [u8; 4],
    /// Relleno de los sectores sin recortar o sin raspar (saltados) en el destino.
    pub skip_fill: [u8; 4],
}

impl CloneOptions {
    /// Valores por defecto para un tamaño de sector: bloques de 1 MiB, sin salto, un reintento,
    /// rellenos `BAD!` y `SKIP` (ADR-021).
    pub fn for_sector_size(sector_size: u32) -> Self {
        Self {
            direction: Direction::Forward,
            block_sectors: (1024 * 1024 / sector_size.max(1)).max(1),
            jump_sectors: 0,
            retry_passes: 1,
            bad_fill: mr_io::resilient::DEFAULT_BAD_FILL,
            skip_fill: mr_io::resilient::DEFAULT_SKIP_FILL,
        }
    }
}

/// Origen tal como lo describe el registro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceMeta {
    /// Ruta canónica del fichero (o del primer segmento).
    pub path: String,
    pub description: String,
    /// Si el origen es un rango de otro: `(LBA inicial, nº de sectores)` en el padre.
    pub range: Option<(u64, u64)>,
}

/// Destino tal como lo describe el registro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestMeta {
    /// Ruta absoluta pedida (sin partes) o base de las partes (`ruta.001`, `ruta.002`...).
    pub path: String,
    /// Tamaño de cada parte en bytes (0 = un solo fichero).
    pub part_size: u64,
    /// Número de partes (1 sin división).
    pub parts: u32,
}

/// Fase, pasada y posición en curso (unidades).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub phase: Phase,
    pub pass: u32,
    pub pos: u64,
}

/// Contenido completo del registro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneLog {
    pub id: String,
    pub engine: String,
    /// Creación (segundos desde 1970, UTC).
    pub created: u64,
    pub geometry: Geometry,
    pub source: SourceMeta,
    pub dest: DestMeta,
    pub options: CloneOptions,
    pub position: Position,
    /// El destino ya se llevó una vez a su tamaño final (al terminar o al cancelar): desde
    /// entonces cada parte mide exactamente lo suyo, porque ninguna escritura la acorta.
    pub finalized: bool,
    pub map: CloneMap,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum LogError {
    #[error(transparent)]
    Mapfile(#[from] MapfileError),
    #[error(transparent)]
    Map(#[from] MapError),
    #[error(
        "el fichero no es un registro de clonado de MemRescue (falta «#@ formato={LOG_FORMAT}»)"
    )]
    NotALog,
    #[error("versión del registro de clonado no admitida: {0}")]
    Version(String),
    #[error("registro de clonado: falta la clave «{0}»")]
    Missing(&'static str),
    #[error("registro de clonado: valor no válido de «{key}»: {value}")]
    Value { key: &'static str, value: String },
    #[error("registro de clonado: {0}")]
    Inconsistent(String),
}

/// Escapa un valor de metadatos: `%`, controles y `DEL` como `%XX`.
fn escape(v: &str) -> String {
    let mut o = String::with_capacity(v.len());
    for c in v.chars() {
        if c == '%' || (c as u32) < 0x20 || c == '\u{7f}' {
            let _ = write!(o, "%{:02X}", c as u32);
        } else {
            o.push(c);
        }
    }
    o
}

fn unescape(v: &str) -> Option<String> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = v.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Fecha y hora UTC `AAAA-MM-DD HH:MM:SS`.
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Algoritmo público de conversión de días a fecha civil (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn hex4(p: [u8; 4]) -> String {
    format!("{:02X}{:02X}{:02X}{:02X}", p[0], p[1], p[2], p[3])
}

fn parse_hex4(s: &str) -> Option<[u8; 4]> {
    if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut o = [0u8; 4];
    for (i, x) in o.iter_mut().enumerate() {
        *x = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(o)
}

impl CloneLog {
    /// Sentido de la pasada en curso.
    pub fn current_direction(&self) -> Direction {
        let d = self.options.direction;
        match self.position.phase {
            Phase::Copying | Phase::Retrying if self.position.pass.is_multiple_of(2) => {
                d.opposite()
            }
            _ => d,
        }
    }

    /// Bloques del mapa en bytes.
    pub fn blocks(&self) -> impl Iterator<Item = Block> + '_ {
        let g = self.geometry;
        self.map.runs().map(move |(s, e, st)| {
            let (pos, size) = g.span(s, e);
            Block {
                pos,
                size,
                status: st,
            }
        })
    }

    /// Texto del registro. Con `with_meta = false` es un mapfile limpio (exportación), sin las
    /// líneas `#@`.
    pub fn render(&self, now: u64, with_meta: bool) -> String {
        let mut o = String::new();
        let p = self.position;
        let _ = writeln!(o, "# Mapfile. Created by MemRescue {}", self.engine);
        let _ = writeln!(
            o,
            "# Command line: memrescue-cli clone (MemRescue clone log, docs/formatos/clonado.md)"
        );
        let _ = writeln!(o, "# Start time:   {}", utc_stamp(self.created));
        let _ = writeln!(o, "# Current time: {}", utc_stamp(now));
        let _ = writeln!(
            o,
            "# {}",
            mapfile::phase_message(
                p.phase,
                p.pass,
                self.current_direction() == Direction::Forward
            )
        );
        if with_meta {
            let mut kv = |k: &str, v: String| {
                let _ = writeln!(o, "#@ {k}={}", escape(&v));
            };
            kv("formato", LOG_FORMAT.into());
            kv("version", LOG_VERSION.to_string());
            kv("id", self.id.clone());
            kv("motor", self.engine.clone());
            kv("creado", self.created.to_string());
            kv("origen.ruta", self.source.path.clone());
            kv("origen.descripcion", self.source.description.clone());
            kv("origen.tamano", self.geometry.size.to_string());
            kv(
                "origen.tamano_sector",
                self.geometry.sector_size.to_string(),
            );
            kv(
                "origen.rango",
                self.source
                    .range
                    .map_or(String::new(), |(a, n)| format!("{a}:{n}")),
            );
            kv("destino.ruta", self.dest.path.clone());
            kv("destino.tamano_parte", self.dest.part_size.to_string());
            kv("destino.partes", self.dest.parts.to_string());
            kv(
                "destino.finalizado",
                if self.finalized { "si" } else { "no" }.into(),
            );
            kv("opciones.direccion", self.options.direction.code().into());
            kv("opciones.bloque", self.options.block_sectors.to_string());
            kv("opciones.salto", self.options.jump_sectors.to_string());
            kv("opciones.reintentos", self.options.retry_passes.to_string());
            kv("opciones.relleno_ilegible", hex4(self.options.bad_fill));
            kv("opciones.relleno_saltado", hex4(self.options.skip_fill));
        }
        mapfile::write_body(
            &mut o,
            self.geometry.offset(p.pos),
            p.phase,
            p.pass,
            self.blocks(),
        );
        o
    }

    /// Lee un registro escrito por [`CloneLog::render`] con metadatos.
    pub fn parse(text: &str) -> Result<Self, LogError> {
        let mut kv: BTreeMap<&str, String> = BTreeMap::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("#@ ") {
                if let Some((k, v)) = rest.split_once('=') {
                    let v = unescape(v).ok_or(LogError::Value {
                        key: "(escape)",
                        value: v.to_string(),
                    })?;
                    kv.insert(k, v);
                }
            }
        }
        if kv.get("formato").map(String::as_str) != Some(LOG_FORMAT) {
            return Err(LogError::NotALog);
        }
        let get = |k: &'static str| kv.get(k).cloned().ok_or(LogError::Missing(k));
        let num = |k: &'static str| -> Result<u64, LogError> {
            let v = get(k)?;
            v.parse::<u64>()
                .map_err(|_| LogError::Value { key: k, value: v })
        };
        let small = |k: &'static str| -> Result<u32, LogError> {
            let v = num(k)?;
            u32::try_from(v).map_err(|_| LogError::Value {
                key: k,
                value: v.to_string(),
            })
        };
        let fill = |k: &'static str| -> Result<[u8; 4], LogError> {
            let v = get(k)?;
            parse_hex4(&v).ok_or(LogError::Value { key: k, value: v })
        };
        let version = get("version")?;
        if version != LOG_VERSION.to_string() {
            return Err(LogError::Version(version));
        }
        let sector_size = small("origen.tamano_sector")?;
        if mr_io::validate_sector_size(sector_size).is_err() {
            return Err(LogError::Value {
                key: "origen.tamano_sector",
                value: sector_size.to_string(),
            });
        }
        let geometry = Geometry {
            size: num("origen.tamano")?,
            sector_size,
        };
        if geometry.size == 0 {
            return Err(LogError::Value {
                key: "origen.tamano",
                value: "0".into(),
            });
        }
        let range = match get("origen.rango")?.as_str() {
            "" => None,
            r => {
                let parsed = r
                    .split_once(':')
                    .and_then(|(a, n)| Some((a.parse().ok()?, n.parse().ok()?)));
                Some(parsed.ok_or(LogError::Value {
                    key: "origen.rango",
                    value: r.to_string(),
                })?)
            }
        };
        let direction = match get("opciones.direccion")?.as_str() {
            "directa" => Direction::Forward,
            "inversa" => Direction::Reverse,
            other => {
                return Err(LogError::Value {
                    key: "opciones.direccion",
                    value: other.into(),
                })
            }
        };
        let options = CloneOptions {
            direction,
            block_sectors: small("opciones.bloque")?,
            jump_sectors: num("opciones.salto")?,
            retry_passes: small("opciones.reintentos")?,
            bad_fill: fill("opciones.relleno_ilegible")?,
            skip_fill: fill("opciones.relleno_saltado")?,
        };
        let dest = DestMeta {
            path: get("destino.ruta")?,
            part_size: num("destino.tamano_parte")?,
            parts: small("destino.partes")?,
        };
        let mf = mapfile::parse(text)?;
        let units = geometry.units();
        let mut runs = Vec::with_capacity(mf.blocks.len());
        for b in &mf.blocks {
            let (s, e) = match (geometry.unit_of(b.pos), geometry.unit_of(b.end())) {
                (Some(s), Some(e)) => (s, e),
                _ => {
                    return Err(LogError::Inconsistent(format!(
                        "bloque 0x{:X} + 0x{:X} no alineado al sector de {sector_size} B o fuera \
                         del origen",
                        b.pos, b.size
                    )))
                }
            };
            runs.push((s, e, b.status));
        }
        let map = CloneMap::from_runs(units, runs)?;
        let pos = geometry
            .unit_of(mf.current_pos)
            .ok_or_else(|| LogError::Inconsistent("posición en curso no alineada".into()))?;
        let phase = mf.current_phase;
        if matches!(phase, Phase::Sweeping | Phase::Filling | Phase::Generating) {
            return Err(LogError::Inconsistent(format!(
                "fase {} no usada por MemRescue",
                phase.as_char()
            )));
        }
        let finalized = match kv.get("destino.finalizado").map(String::as_str) {
            Some("si") => true,
            Some("no") => false,
            Some(other) => {
                return Err(LogError::Value {
                    key: "destino.finalizado",
                    value: other.into(),
                })
            }
            // Sin la clave, un registro terminado se supone finalizado (lo más estricto).
            None => phase == Phase::Finished,
        };
        let log = CloneLog {
            id: get("id")?,
            engine: get("motor")?,
            created: num("creado")?,
            geometry,
            source: SourceMeta {
                path: get("origen.ruta")?,
                description: get("origen.descripcion")?,
                range,
            },
            dest,
            options,
            position: Position {
                phase,
                pass: mf.current_pass,
                pos,
            },
            finalized,
            map,
        };
        crate::engine::validate_options(&log.options, sector_size)
            .map_err(|e| LogError::Inconsistent(e.to_string()))?;
        Ok(log)
    }
}

/// Identificador nuevo de un clonado (16 dígitos hexadecimales): hora, proceso y contador.
pub fn new_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut x = t ^ (u64::from(std::process::id()) << 32) ^ N.fetch_add(1, Ordering::Relaxed);
    // Mezcla (splitmix64).
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    format!("{:016x}", x ^ (x >> 31))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> CloneLog {
        let geometry = Geometry {
            size: 10 * 512 + 100,
            sector_size: 512,
        };
        let mut map = CloneMap::new(geometry.units());
        map.set(0, 3, Status::Finished).unwrap();
        map.set(3, 4, Status::Bad).unwrap();
        map.set(4, 6, Status::NonTrimmed).unwrap();
        map.set(10, 11, Status::Finished).unwrap();
        CloneLog {
            id: "00112233445566aa".into(),
            engine: "0.2.0".into(),
            created: 1_765_000_000,
            geometry,
            source: SourceMeta {
                path: "C:\\imágenes\\100% disco\nraro.img".into(),
                description: "RAW (sector a sector)".into(),
                range: Some((2048, 11)),
            },
            dest: DestMeta {
                path: "D:\\copia\\disco.img".into(),
                part_size: 0,
                parts: 1,
            },
            options: CloneOptions::for_sector_size(512),
            position: Position {
                phase: Phase::Copying,
                pass: 2,
                pos: 6,
            },
            finalized: false,
            map,
        }
    }

    #[test]
    fn render_and_parse_round_trip_including_hostile_values() {
        let log = sample();
        let text = log.render(1_765_000_100, true);
        assert_eq!(CloneLog::parse(&text).unwrap(), log);
        // El registro es un mapfile válido; la exportación no lleva metadatos.
        let mf = mapfile::parse(&text).unwrap();
        assert_eq!(mf.end(), log.geometry.size);
        assert_eq!(mf.current_pos, 6 * 512);
        let clean = log.render(1_765_000_100, false);
        assert!(!clean.contains("#@"));
        assert_eq!(mapfile::parse(&clean).unwrap(), mf);
        assert!(matches!(CloneLog::parse(&clean), Err(LogError::NotALog)));
        // La última unidad es parcial: 100 bytes.
        assert_eq!(
            log.geometry.bytes(&log.map, Status::Finished),
            3 * 512 + 100
        );
    }

    #[test]
    fn damaged_logs_are_rejected_with_typed_errors() {
        let text = sample().render(0, true);
        let cases = [
            text.replace("version=1", "version=2"),
            text.replace("#@ opciones.salto=0\n", ""),
            text.replace("opciones.direccion=directa", "opciones.direccion=x"),
            text.replace("origen.tamano_sector=512", "origen.tamano_sector=500"),
            text.replace(
                "opciones.relleno_ilegible=42414421",
                "opciones.relleno_ilegible=42",
            ),
            text.replace("0x00000600  0x00000200  -", "0x00000600  0x00000201  -"),
            text.replace("0x00000C00     ?", "0x00000C01     ?"),
            text.replace("origen.tamano=5220", "origen.tamano=9999"),
            text.replace("opciones.bloque=2048", "opciones.bloque=0"),
            text.replace("destino.finalizado=no", "destino.finalizado=x"),
        ];
        for (i, t) in cases.iter().enumerate() {
            assert_ne!(t, &text, "caso {i} no cambia nada");
            assert!(CloneLog::parse(t).is_err(), "caso {i}");
        }
    }

    #[test]
    fn utc_stamps() {
        assert_eq!(utc_stamp(0), "1970-01-01 00:00:00");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(utc_stamp(1_765_000_000), "2025-12-06 05:46:40");
        assert_ne!(new_id(), new_id());
    }
}
