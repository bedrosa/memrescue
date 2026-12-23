//! Lector estricto y en flujo del diario: una línea cada vez, con longitud máxima, y comprobación de
//! la integridad al final (cabecera primero, versión, una sola línea `fin` al final con el número de
//! líneas exacto y el SHA-256 de lo anterior). Un diario truncado o retocado es un error; uno sin
//! `fin` (ejecución interrumpida) solo se acepta con [`ReadOptions::allow_incomplete`] y queda
//! marcado como incompleto.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use mr_common::{HashAlgorithm, MultiHasher};

use crate::json;
use crate::model::{self, End, Entry, Header};
use crate::ReportError;

/// Versión del diario que se sabe leer.
pub const SUPPORTED_VERSION: u64 = 1;
/// Longitud máxima de una línea por defecto (64 MiB: un fichero con muchos flujos alternativos de
/// 10 000 tramos cada uno cabe con holgura).
pub const DEFAULT_MAX_LINE: usize = 64 << 20;

/// Opciones de lectura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOptions {
    /// Longitud máxima de una línea en bytes (sin el salto de línea).
    pub max_line: usize,
    /// Aceptar un diario sin línea `fin` (ejecución interrumpida): se lee hasta la última línea
    /// completa y el resultado queda [`Completion::Incomplete`]. Un diario con `fin` que no cuadra
    /// es siempre un error.
    pub allow_incomplete: bool,
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions {
            max_line: DEFAULT_MAX_LINE,
            allow_incomplete: false,
        }
    }
}

/// Cómo terminó la recuperación según el diario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    Complete,
    Cancelled,
    Failed,
    /// Sin línea `fin`: la ejecución se interrumpió (solo con `allow_incomplete`).
    Incomplete,
}

impl Completion {
    pub fn code(self) -> &'static str {
        match self {
            Completion::Complete => "completa",
            Completion::Cancelled => "cancelada",
            Completion::Failed => "fallida",
            Completion::Incomplete => "incompleta",
        }
    }
}

/// Grado de comprobación de la integridad del diario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integrity {
    /// Número de líneas y SHA-256 de `fin` comprobados.
    Verified,
    /// Solo el número de líneas (diario anterior a #27, sin `resumen_sha256`).
    LinesOnly,
    /// Sin línea `fin`: nada que comprobar (diario incompleto).
    Unverified,
}

impl Integrity {
    pub fn code(self) -> &'static str {
        match self {
            Integrity::Verified => "verificada",
            Integrity::LinesOnly => "solo_lineas",
            Integrity::Unverified => "sin_verificar",
        }
    }
}

/// Resultado de la lectura completa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub completion: Completion,
    pub integrity: Integrity,
    /// Líneas leídas (completas).
    pub lines: u64,
    /// SHA-256 del fichero leído (todos los bytes que se usaron).
    pub journal_sha256: String,
    /// Bytes descartados al final (línea incompleta de un diario interrumpido).
    pub discarded_bytes: u64,
    pub end: Option<End>,
}

fn sha() -> MultiHasher {
    MultiHasher::new(&[HashAlgorithm::Sha256])
}

fn hex(h: MultiHasher) -> String {
    h.finish()
        .into_iter()
        .next()
        .map(|(_, x)| x)
        .unwrap_or_default()
}

/// Lector del diario.
pub struct JournalReader<R: Read> {
    r: BufReader<R>,
    opts: ReadOptions,
    header: Header,
    /// Líneas completas leídas.
    lines: u64,
    /// Desplazamiento en bytes del inicio de la línea siguiente.
    offset: u64,
    /// SHA-256 de las líneas anteriores a la actual (para `fin.resumen_sha256`).
    before: Option<MultiHasher>,
    /// SHA-256 de todo lo leído.
    all: Option<MultiHasher>,
    end: Option<End>,
    done: bool,
    discarded: u64,
    buf: Vec<u8>,
}

impl JournalReader<std::fs::File> {
    /// Abre el diario `path` y lee y valida su cabecera.
    pub fn open(path: &Path, opts: ReadOptions) -> Result<Self, ReportError> {
        let f = std::fs::File::open(path).map_err(ReportError::Io)?;
        JournalReader::new(f, opts)
    }
}

/// Posición de una línea en el diario: desplazamiento de su primer byte y CRC-32 de sus bytes
/// (sin el salto de línea), para releerla y comprobar que no cambió.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinePos {
    pub offset: u64,
    pub crc32: u32,
}

/// Línea leída (bytes sin el salto) y su desplazamiento.
enum Raw {
    Line(u64),
    /// Final del fichero.
    Eof,
}

impl<R: Read> JournalReader<R> {
    /// Lector sobre `r`; lee y valida la cabecera.
    pub fn new(r: R, opts: ReadOptions) -> Result<Self, ReportError> {
        let mut jr = JournalReader {
            r: BufReader::with_capacity(64 << 10, r),
            opts,
            header: Header::default(),
            lines: 0,
            offset: 0,
            before: Some(sha()),
            all: Some(sha()),
            end: None,
            done: false,
            discarded: 0,
            buf: Vec::new(),
        };
        match jr.raw()? {
            Raw::Eof => return Err(ReportError::Empty),
            Raw::Line(_) => {}
        }
        if jr.buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
            return Err(ReportError::Malformed {
                line: 1,
                reason: "el diario empieza con una marca BOM: no es el fichero que escribe el \
                         motor (UTF-8 sin BOM)"
                    .into(),
            });
        }
        let v = jr.parse_line()?;
        let kind =
            model::kind_of(&v).map_err(|reason| ReportError::Malformed { line: 1, reason })?;
        if kind != "cabecera" {
            return Err(ReportError::HeaderMissing);
        }
        // La versión antes que el resto de campos: una versión nueva puede cambiarlos.
        match v.get("version") {
            Some(json::Value::Num(n)) if *n == SUPPORTED_VERSION => {}
            Some(json::Value::Num(n)) => return Err(ReportError::Version(n.to_string())),
            Some(o) => return Err(ReportError::Version(format!("{o:?}"))),
            None => {
                return Err(ReportError::Malformed {
                    line: 1,
                    reason: "cabecera sin «version»".into(),
                })
            }
        }
        jr.header =
            model::header(&v).map_err(|reason| ReportError::Malformed { line: 1, reason })?;
        jr.hash_line();
        Ok(jr)
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Número de líneas completas leídas hasta ahora.
    pub fn lines(&self) -> u64 {
        self.lines
    }

    /// Lee la línea siguiente en `self.buf`. Una línea sin salto final es el final de un diario
    /// interrumpido (o truncado).
    fn raw(&mut self) -> Result<Raw, ReportError> {
        self.buf.clear();
        let limit = self.opts.max_line as u64 + 1;
        let n = (&mut self.r)
            .take(limit)
            .read_until(b'\n', &mut self.buf)
            .map_err(ReportError::Io)?;
        if n == 0 {
            return Ok(Raw::Eof);
        }
        if self.buf.last() != Some(&b'\n') {
            if n as u64 >= limit {
                return Err(ReportError::LineTooLong {
                    line: self.lines + 1,
                    limit: self.opts.max_line,
                });
            }
            // Línea incompleta al final del fichero.
            if !self.opts.allow_incomplete {
                return Err(ReportError::Truncated(format!(
                    "la línea {} está cortada (sin salto de línea final)",
                    self.lines + 1
                )));
            }
            self.discarded = n as u64;
            return Ok(Raw::Eof);
        }
        let off = self.offset;
        self.offset += n as u64;
        self.lines += 1;
        Ok(Raw::Line(off))
    }

    fn parse_line(&self) -> Result<json::Value, ReportError> {
        let line = self.lines;
        let body = &self.buf[..self.buf.len() - 1];
        let s = std::str::from_utf8(body).map_err(|_| ReportError::Malformed {
            line,
            reason: "la línea no es UTF-8 válido".into(),
        })?;
        json::parse(s).map_err(|reason| ReportError::Malformed { line, reason })
    }

    /// Añade la línea actual a los dos resúmenes.
    fn hash_line(&mut self) {
        if let Some(h) = self.before.as_mut() {
            h.update(&self.buf);
        }
        if let Some(h) = self.all.as_mut() {
            h.update(&self.buf);
        }
    }

    /// Entrada siguiente (fichero o directorio) con el desplazamiento de su línea, o `None` al
    /// llegar a `fin` o al final de un diario incompleto. Comprueba que nada siga a `fin`.
    pub fn next_entry(&mut self) -> Result<Option<(Entry, LinePos)>, ReportError> {
        if self.done {
            return Ok(None);
        }
        let off = match self.raw()? {
            Raw::Eof => {
                self.done = true;
                if !self.opts.allow_incomplete {
                    return Err(ReportError::Truncated(format!(
                        "el diario termina en la línea {} sin la línea «fin»",
                        self.lines
                    )));
                }
                return Ok(None);
            }
            Raw::Line(off) => off,
        };
        let v = self.parse_line()?;
        let line = self.lines;
        let kind = model::kind_of(&v)
            .map_err(|reason| ReportError::Malformed { line, reason })?
            .to_string();
        match kind.as_str() {
            "fin" => {
                let end =
                    model::end(&v).map_err(|reason| ReportError::Malformed { line, reason })?;
                if end.lines != line {
                    return Err(ReportError::LineCount {
                        declared: end.lines,
                        actual: line,
                    });
                }
                let before = hex(self.before.take().expect("resumen en curso"));
                if let Some(d) = &end.digest {
                    if *d != before {
                        return Err(ReportError::Tampered(
                            "el SHA-256 de las líneas no coincide con el de la línea «fin»: una \
                             línea se editó, se quitó o se añadió"
                                .into(),
                        ));
                    }
                }
                if let Some(h) = self.all.as_mut() {
                    h.update(&self.buf);
                }
                // Nada puede seguir a `fin`.
                let mut probe = [0u8; 1];
                let extra = self.r.read(&mut probe).map_err(ReportError::Io)?;
                if extra != 0 {
                    return Err(ReportError::Tampered(format!(
                        "hay contenido después de la línea «fin» (línea {line})"
                    )));
                }
                self.end = Some(end);
                self.done = true;
                Ok(None)
            }
            "fichero" | "directorio" => {
                let e = model::entry(&v, line, self.header.volume_lba)
                    .map_err(|reason| ReportError::Malformed { line, reason })?;
                self.hash_line();
                let crc32 = mr_common::hash::crc32(&self.buf[..self.buf.len() - 1]);
                Ok(Some((e, LinePos { offset: off, crc32 })))
            }
            "cabecera" => Err(ReportError::Tampered(format!(
                "segunda cabecera en la línea {line}"
            ))),
            other => Err(ReportError::Malformed {
                line,
                reason: format!("tipo de línea desconocido «{other}»"),
            }),
        }
    }

    /// Termina la lectura (lee lo que falte) y da el veredicto.
    pub fn finish(mut self) -> Result<Verdict, ReportError> {
        while self.next_entry()?.is_some() {}
        let (completion, integrity) = match &self.end {
            None => (Completion::Incomplete, Integrity::Unverified),
            Some(e) => (
                match e.status.as_str() {
                    "completa" => Completion::Complete,
                    "cancelada" => Completion::Cancelled,
                    _ => Completion::Failed,
                },
                if e.digest.is_some() {
                    Integrity::Verified
                } else {
                    Integrity::LinesOnly
                },
            ),
        };
        Ok(Verdict {
            completion,
            integrity,
            lines: self.lines,
            journal_sha256: hex(self.all.take().expect("resumen en curso")),
            discarded_bytes: self.discarded,
            end: self.end,
        })
    }
}

/// Lee una sola línea del diario en `offset` (acceso directo para el índice por LBA). Devuelve sus
/// bytes sin el salto de línea.
pub fn read_line_at<F: Read + std::io::Seek>(
    f: &mut F,
    offset: u64,
    max_line: usize,
    out: &mut Vec<u8>,
) -> Result<(), ReportError> {
    f.seek(std::io::SeekFrom::Start(offset))
        .map_err(ReportError::Io)?;
    out.clear();
    let n = BufReader::new(f.take(max_line as u64 + 1))
        .read_until(b'\n', out)
        .map_err(ReportError::Io)?;
    if n == 0 || out.last() != Some(&b'\n') {
        return Err(ReportError::Changed);
    }
    out.pop();
    Ok(())
}

/// Analiza una línea `fichero` o `directorio` leída con [`read_line_at`].
pub fn parse_entry(bytes: &[u8], line: u64, volume_lba: Option<u64>) -> Result<Entry, ReportError> {
    let s = std::str::from_utf8(bytes).map_err(|_| ReportError::Changed)?;
    let v = json::parse(s).map_err(|_| ReportError::Changed)?;
    model::entry(&v, line, volume_lba).map_err(|_| ReportError::Changed)
}
