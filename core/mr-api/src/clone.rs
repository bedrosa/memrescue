//! Copia de sectores (#96, `mr_clone`) con la política de salida común.
//!
//! - **Clonado nuevo**: el destino (o cada una de sus partes), el registro y las exportaciones
//!   pasan por [`crate::check_output_path`] (nunca el origen, ni uno de sus segmentos o ficheros
//!   externos, ni una ruta de dispositivo, ni un directorio) y **no pueden existir**: las partes se
//!   crean en exclusiva (`create_new`) y el registro se publica con [`crate::create_output`].
//! - **Reanudación**: solo se abren para escribir los ficheros que nombra el registro, que deben
//!   existir, ser ficheros normales, tener el tamaño que implica el registro, no ser el origen con
//!   otro nombre (enlace duro) y volver a pasar [`crate::check_output_path`]; el registro debe describir este mismo origen (ruta canónica,
//!   tamaño, sector y rango). Nunca se trunca nada.
//! - El primer fichero del destino se bloquea en exclusiva mientras dura el clonado (dos clonados
//!   no pueden escribir en el mismo destino).
//! - El registro se sustituye de forma atómica en cada guardado (temporal y renombrado de
//!   [`crate::create_output`]); las exportaciones (mapfile limpio y lista de rangos no copiados) se
//!   escriben al terminar o al cancelar y nunca sustituyen un fichero existente.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mr_clone::{
    CloneJob, CloneLog, CloneObserver, CloneOptions, CloneProgress, CloneSummary, DestMeta,
    Geometry, LogStore, Mapfile, PartedFiles, RunOptions, RunStatus, SourceMeta, Status,
};

use mr_io::BlockDevice;

use crate::task::{Task, TaskContext, TaskState};
use crate::{check_output_path, create_output, ApiError, Result, Source};

/// Tamaño máximo de un registro o mapfile que se lee (memoria acotada).
pub const MAX_MAPFILE_BYTES: u64 = 256 * 1024 * 1024;

/// Máximo de partes de un destino dividido (el mismo límite que la apertura de imágenes
/// divididas).
pub const MAX_CLONE_PARTS: u64 = 10_000;

/// Petición de clonado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneRequest {
    /// Imagen de destino (sin división) o base de las partes (`destino.001`, `destino.002`...).
    pub dest: PathBuf,
    /// Registro; por defecto [`default_log_path`].
    pub log: Option<PathBuf>,
    /// Reanudar el clonado que describe el registro en lugar de empezar uno nuevo.
    pub resume: bool,
    /// Opciones de un clonado nuevo (en una reanudación se toman del registro).
    pub options: CloneOptions,
    /// En una reanudación, nuevo número de pasadas de reintento (CL-05); `None` = el del registro.
    pub retry_passes: Option<u32>,
    /// Tamaño de cada parte del destino en bytes (0 = un solo fichero); múltiplo del sector.
    pub part_size: u64,
    pub run: RunOptions,
    /// Exportar al final un mapfile limpio de GNU ddrescue.
    pub mapfile: Option<PathBuf>,
    /// Exportar al final la lista de rangos no copiados.
    pub bad_ranges: Option<PathBuf>,
}

impl CloneRequest {
    /// Clonado nuevo a `dest` con las opciones por defecto para `sector_size`.
    pub fn new(dest: impl Into<PathBuf>, sector_size: u32) -> Self {
        Self {
            dest: dest.into(),
            log: None,
            resume: false,
            options: CloneOptions::for_sector_size(sector_size),
            retry_passes: None,
            part_size: 0,
            run: RunOptions::default(),
            mapfile: None,
            bad_ranges: None,
        }
    }
}

/// Resultado de un clonado (también cancelado).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneResult {
    pub summary: CloneSummary,
    /// Registro tal como quedó al final.
    pub log: CloneLog,
    pub log_path: PathBuf,
    /// Ficheros del destino (uno, o las partes en orden).
    pub parts: Vec<PathBuf>,
    pub mapfile: Option<PathBuf>,
    pub bad_ranges: Option<PathBuf>,
}

impl CloneResult {
    /// Bytes del origen que no están copiados (ilegibles, saltados o sin intentar).
    pub fn bytes_not_copied(&self) -> u64 {
        self.log.geometry.size - self.log.geometry.bytes(&self.log.map, Status::Finished)
    }
}

/// Registro por defecto: `<destino>.mrclone`.
pub fn default_log_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".mrclone");
    PathBuf::from(s)
}

/// Ficheros del destino: el propio `dest` sin división o `dest.001`, `dest.002`...
pub fn clone_part_paths(dest: &Path, size: u64, part_size: u64) -> Vec<PathBuf> {
    if part_size == 0 {
        return vec![dest.to_path_buf()];
    }
    let n = mr_clone::target::part_count(size, part_size) as u32;
    let base = dest.to_string_lossy();
    (0..n)
        .map(|i| PathBuf::from(mr_clone::target::part_name(&base, i, n)))
        .collect()
}

/// Errores del clonado en la API: los de E/S del destino o del registro como [`ApiError::Io`];
/// los demás (opciones, registro que no corresponde, mapa) como [`ApiError::InvalidArgument`] con
/// el mensaje del error tipado de `mr_clone`.
pub fn clone_error(e: mr_clone::CloneError) -> ApiError {
    match e {
        mr_clone::CloneError::Target(io) | mr_clone::CloneError::LogSave(io) => io_err(io),
        other => ApiError::InvalidArgument(other.to_string()),
    }
}

fn io_err(e: std::io::Error) -> ApiError {
    ApiError::Io(mr_io::IoError::Io(e))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Forma comparable (absoluta, sin `\\?\`, minúsculas) para detectar dos salidas iguales.
fn key(p: &Path) -> String {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy().replace('/', "\\");
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_lowercase()
}

/// Lee un fichero de texto acotado a [`MAX_MAPFILE_BYTES`].
fn read_bounded(path: &Path) -> Result<String> {
    mr_io::path_policy::check_lexical(&path.to_string_lossy())?;
    let md = std::fs::metadata(path).map_err(io_err)?;
    if !md.is_file() {
        return Err(ApiError::InvalidArgument(format!(
            "{} no es un fichero",
            path.display()
        )));
    }
    if md.len() > MAX_MAPFILE_BYTES {
        return Err(ApiError::InvalidArgument(format!(
            "{} mide {} bytes: como mucho {MAX_MAPFILE_BYTES}",
            path.display(),
            md.len()
        )));
    }
    let bytes = std::fs::read(path).map_err(io_err)?;
    String::from_utf8(bytes)
        .map_err(|_| ApiError::InvalidArgument(format!("{} no es texto UTF-8", path.display())))
}

/// Importa un mapfile de GNU ddrescue (o un registro de clonado) para examinarlo; no escribe
/// nada (CL-06).
pub fn read_mapfile(path: impl AsRef<Path>) -> Result<Mapfile> {
    let text = read_bounded(path.as_ref())?;
    mr_clone::mapfile::parse(&text).map_err(|e| ApiError::InvalidArgument(e.to_string()))
}

/// Lee un registro de clonado de MemRescue.
pub fn read_clone_log(path: impl AsRef<Path>) -> Result<CloneLog> {
    let text = read_bounded(path.as_ref())?;
    CloneLog::parse(&text).map_err(|e| ApiError::InvalidArgument(e.to_string()))
}

/// Registro guardado con [`create_output`]: el primer guardado de un clonado nuevo no sustituye
/// nada; los siguientes sustituyen el registro de forma atómica.
struct ApiLog {
    src: Source,
    path: PathBuf,
}

impl LogStore for ApiLog {
    fn save(&mut self, text: &str) -> std::io::Result<()> {
        let to_io = |e: ApiError| match e {
            ApiError::Io(mr_io::IoError::Io(e)) => e,
            other => std::io::Error::other(other.to_string()),
        };
        let mut f = create_output(&self.src, &self.path, true).map_err(to_io)?;
        f.write_all(text.as_bytes())?;
        f.commit().map_err(to_io)?;
        Ok(())
    }
}

/// Clonado preparado: comprobaciones hechas y ficheros abiertos y bloqueados.
struct Prepared {
    job: CloneJob,
    files: Vec<File>,
    parts: Vec<PathBuf>,
    log_path: PathBuf,
    /// Partes creadas por esta llamada (se borran si la preparación falla).
    created: Vec<PathBuf>,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        // Solo tiene algo que borrar si la preparación no terminó (ver `disarm`).
        for p in &self.created {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl Prepared {
    fn disarm(&mut self) {
        self.created.clear();
    }
}

fn lock(f: &File, p: &Path) -> Result<()> {
    f.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => ApiError::InvalidArgument(format!(
            "el destino {} está en uso por otro clonado",
            p.display()
        )),
        std::fs::TryLockError::Error(e) => io_err(e),
    })
}

fn source_meta(src: &Source) -> SourceMeta {
    let i = src.info();
    SourceMeta {
        path: i.path.to_string_lossy().into_owned(),
        description: i.description.clone(),
        range: i.range,
    }
}

/// Comprueba las salidas comunes (registro y exportaciones) y que no coincidan entre sí.
fn check_outputs(src: &Source, all: &[PathBuf], must_not_exist: &[PathBuf]) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for p in all {
        check_output_path(src, p)?;
        if !seen.insert(key(p)) {
            return Err(ApiError::InvalidArgument(format!(
                "{} aparece dos veces entre el destino, el registro y las exportaciones",
                p.display()
            )));
        }
    }
    for p in must_not_exist {
        if p.exists() {
            return Err(ApiError::OutputExists(p.clone()));
        }
    }
    Ok(())
}

/// Comprueba que ninguno de los ficheros `files` (abiertos para escribir; `parts` son sus rutas)
/// es el origen con otro nombre (enlace duro), que [`check_output_path`] no detecta en Windows.
/// Se comprueba sobre los ficheros ya abiertos y antes de escribir nada; si la identidad no se
/// puede averiguar, se rechaza.
fn check_not_source(src: &Source, files: &[File], parts: &[PathBuf]) -> Result<()> {
    let info = src.info();
    let main = (!info.path.as_os_str().is_empty()).then_some(&info.path);
    let sources = main
        .into_iter()
        .chain(&info.segments)
        .chain(&info.external_files);
    identity::check(sources, files, parts)
}

fn unverifiable(out: &Path, reason: String) -> ApiError {
    ApiError::OutputNotVerifiable {
        output: out.to_path_buf(),
        reason,
    }
}

#[cfg(unix)]
mod identity {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// Compara dispositivo e inodo.
    pub fn check<'a>(
        sources: impl Iterator<Item = &'a PathBuf>,
        files: &[File],
        parts: &[PathBuf],
    ) -> Result<()> {
        let mut ids = std::collections::BTreeMap::new();
        for (f, p) in files.iter().zip(parts) {
            let md = f.metadata().map_err(|e| unverifiable(p, e.to_string()))?;
            ids.insert((md.dev(), md.ino()), p);
        }
        for s in sources {
            let md = std::fs::metadata(s)
                .map_err(|e| unverifiable(&parts[0], format!("{}: {e}", s.display())))?;
            if let Some(p) = ids.get(&(md.dev(), md.ino())) {
                return Err(ApiError::InvalidArgument(format!(
                    "la salida {} es el propio origen: nunca se escribe sobre él",
                    p.display()
                )));
            }
        }
        Ok(())
    }
}

/// En Windows el índice del fichero no está en Rust estable sin `unsafe`, pero los modos de uso
/// compartido son del fichero, no del nombre: con los destinos abiertos para escribir, abrir un
/// fichero del origen sin compartir la escritura falla si es uno de ellos.
#[cfg(windows)]
mod identity {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_DELETE: u32 = 4;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    /// `true` si alguien (este proceso incluido) tiene `p` abierto para escribir.
    fn open_for_write(p: &Path) -> std::io::Result<bool> {
        match std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(p)
        {
            Ok(_) => Ok(false),
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(true),
            Err(e) => Err(e),
        }
    }

    pub fn check<'a>(
        sources: impl Iterator<Item = &'a PathBuf>,
        _files: &[File],
        parts: &[PathBuf],
    ) -> Result<()> {
        // Control: los destinos, que sí están abiertos para escribir, tienen que dar positivo. Si
        // no, el sistema de ficheros no aplica los modos compartidos y no se puede saber.
        for p in parts {
            match open_for_write(p) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(unverifiable(
                        p,
                        "no se puede comprobar que no sea el origen con otro nombre (el sistema \
                         de ficheros no aplica los modos de uso compartido)"
                            .into(),
                    ))
                }
                Err(e) => return Err(unverifiable(p, e.to_string())),
            }
        }
        for s in sources {
            match open_for_write(s) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(ApiError::InvalidArgument(format!(
                        "el fichero del origen {} está abierto para escribir: un destino es el \
                         propio origen con otro nombre (enlace duro) u otro programa lo está \
                         modificando; nunca se escribe sobre el origen",
                        s.display()
                    )))
                }
                Err(e) => return Err(unverifiable(&parts[0], format!("{}: {e}", s.display()))),
            }
        }
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
mod identity {
    use super::*;

    pub fn check<'a>(
        _sources: impl Iterator<Item = &'a PathBuf>,
        _files: &[File],
        parts: &[PathBuf],
    ) -> Result<()> {
        Err(unverifiable(
            &parts[0],
            "esta plataforma no permite comprobar la identidad de los ficheros".into(),
        ))
    }
}

fn prepare(src: &Source, req: &CloneRequest) -> Result<Prepared> {
    mr_io::path_policy::check_lexical(&req.dest.to_string_lossy())?;
    let log_path = req
        .log
        .clone()
        .unwrap_or_else(|| default_log_path(&req.dest));
    let exports: Vec<PathBuf> = req
        .mapfile
        .iter()
        .chain(req.bad_ranges.iter())
        .cloned()
        .collect();
    if req.resume {
        prepare_resume(src, req, log_path, exports)
    } else {
        prepare_new(src, req, log_path, exports)
    }
}

fn prepare_new(
    src: &Source,
    req: &CloneRequest,
    log_path: PathBuf,
    exports: Vec<PathBuf>,
) -> Result<Prepared> {
    if req.retry_passes.is_some() {
        return Err(ApiError::InvalidArgument(
            "el cambio de reintentos solo se aplica al reanudar (en un clonado nuevo, use las \
             opciones)"
                .into(),
        ));
    }
    let geometry = Geometry {
        size: src.size(),
        sector_size: src.sector_size(),
    };
    let ss = u64::from(geometry.sector_size);
    if req.part_size > 0 {
        if req.part_size < ss || !req.part_size.is_multiple_of(ss) {
            return Err(ApiError::InvalidArgument(format!(
                "el tamaño de parte ({}) debe ser un múltiplo del sector ({ss} B)",
                req.part_size
            )));
        }
        let n = mr_clone::target::part_count(geometry.size, req.part_size);
        if n > MAX_CLONE_PARTS {
            return Err(ApiError::InvalidArgument(format!(
                "el destino tendría {n} partes: como mucho {MAX_CLONE_PARTS}"
            )));
        }
    }
    let parts = clone_part_paths(&req.dest, geometry.size, req.part_size);
    let dest_abs = std::path::absolute(&req.dest).map_err(io_err)?;
    let job = CloneJob::new(
        mr_clone::log::new_id(),
        now_secs(),
        geometry,
        source_meta(src),
        DestMeta {
            path: dest_abs.to_string_lossy().into_owned(),
            part_size: req.part_size,
            parts: parts.len() as u32,
        },
        req.options.clone(),
    )
    .map_err(clone_error)?;
    let all: Vec<PathBuf> = parts
        .iter()
        .chain(std::iter::once(&log_path))
        .chain(exports.iter())
        .cloned()
        .collect();
    check_outputs(src, &all, &all)?;
    let mut prep = Prepared {
        job,
        files: Vec::with_capacity(parts.len()),
        parts: parts.clone(),
        log_path,
        created: Vec::new(),
    };
    for p in &parts {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(p)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    ApiError::OutputExists(p.clone())
                } else {
                    io_err(e)
                }
            })?;
        prep.created.push(p.clone());
        prep.files.push(f);
    }
    lock(&prep.files[0], &parts[0])?;
    // Primer registro antes de leer nada: sin sustituir (si apareció entretanto, se rechaza).
    let mut f = create_output(src, &prep.log_path, false)?;
    f.write_all(prep.job.render(now_secs(), true).as_bytes())
        .map_err(io_err)?;
    f.commit()?;
    prep.disarm();
    Ok(prep)
}

fn prepare_resume(
    src: &Source,
    req: &CloneRequest,
    log_path: PathBuf,
    exports: Vec<PathBuf>,
) -> Result<Prepared> {
    let text = read_bounded(&log_path)?;
    prepare_resume_from(src, req, log_path, exports, &text)
}

/// [`prepare_resume`] a partir del texto `text` leído del registro.
fn prepare_resume_from(
    src: &Source,
    req: &CloneRequest,
    log_path: PathBuf,
    exports: Vec<PathBuf>,
    text: &str,
) -> Result<Prepared> {
    let mismatch = |m: String| clone_error(mr_clone::CloneError::Mismatch(m));
    let mut job = CloneJob::parse(text).map_err(clone_error)?;
    let log = job.log().clone();
    // El registro debe describir este origen.
    let info = src.info();
    if log.geometry.size != src.size() || log.geometry.sector_size != src.sector_size() {
        return Err(mismatch(format!(
            "el registro es de un origen de {} bytes con sectores de {} B; este tiene {} bytes \
             con sectores de {} B",
            log.geometry.size,
            log.geometry.sector_size,
            src.size(),
            src.sector_size()
        )));
    }
    if key(Path::new(&log.source.path)) != key(&info.path) || log.source.range != info.range {
        return Err(mismatch(format!(
            "el registro es del origen {} (rango {:?}), no de {} (rango {:?})",
            log.source.path,
            log.source.range,
            info.path.display(),
            info.range
        )));
    }
    if key(Path::new(&log.dest.path)) != key(&req.dest) {
        return Err(mismatch(format!(
            "el registro escribe en {}, no en {}",
            log.dest.path,
            req.dest.display()
        )));
    }
    // Antes de construir la lista de partes: un registro dañado no puede pedir millones.
    let part_size = log.dest.part_size;
    let n = mr_clone::target::part_count(log.geometry.size, part_size);
    if !part_size.is_multiple_of(u64::from(log.geometry.sector_size)) || n > MAX_CLONE_PARTS {
        return Err(mismatch(format!(
            "tamaño de parte no válido en el registro: {part_size}"
        )));
    }
    if n != u64::from(log.dest.parts) {
        return Err(mismatch(format!(
            "el registro declara {} partes y su tamaño de parte da {n}",
            log.dest.parts,
        )));
    }
    let parts = clone_part_paths(&req.dest, log.geometry.size, part_size);
    let all: Vec<PathBuf> = parts
        .iter()
        .chain(std::iter::once(&log_path))
        .chain(exports.iter())
        .cloned()
        .collect();
    check_outputs(src, &all, &exports)?;
    let mut files = Vec::with_capacity(parts.len());
    for (i, p) in parts.iter().enumerate() {
        let md = std::fs::symlink_metadata(p).map_err(|e| {
            mismatch(format!(
                "falta el fichero del destino {} que nombra el registro: {e}",
                p.display()
            ))
        })?;
        if !md.is_file() {
            return Err(mismatch(format!("{} no es un fichero normal", p.display())));
        }
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .map_err(io_err)?;
        if i == 0 {
            lock(&f, p)?;
            // Otro clonado pudo avanzar o terminar entre la lectura del registro y el bloqueo: con
            // un mapa viejo se volvería a leer (y quizá a rellenar) lo que ya copió.
            if read_bounded(&log_path)? != text {
                return Err(mismatch(
                    "el registro cambió mientras se abría el destino (otro clonado lo estaba \
                     usando); vuelva a intentarlo"
                        .into(),
                ));
            }
        }
        files.push(f);
    }
    check_not_source(src, &files, &parts)?;
    for (i, (f, p)) in files.iter().zip(&parts).enumerate() {
        let start = i as u64 * part_size;
        let full = if part_size == 0 {
            log.geometry.size
        } else {
            (log.geometry.size - start).min(part_size)
        };
        // Finalizado: tamaño exacto. Tras un corte: al menos hasta lo último escrito. Un fichero
        // más corto ha perdido datos que el registro da por copiados y al terminar se rellenaría
        // con ceros.
        let min = if log.finalized {
            full
        } else {
            job.min_written_len(src.as_ref(), start, start + full)
        };
        let len = f.metadata().map_err(io_err)?.len();
        if len < min || len > full {
            return Err(mismatch(format!(
                "{} mide {len} bytes y según el registro debe medir {}: está truncado o no es \
                 el fichero de este clonado",
                p.display(),
                if min == full {
                    format!("{full}")
                } else {
                    format!("entre {min} y {full}")
                }
            )));
        }
    }
    if let Some(n) = req.retry_passes {
        job.set_retry_passes(n).map_err(clone_error)?;
    }
    Ok(Prepared {
        job,
        files,
        parts,
        log_path,
        created: Vec::new(),
    })
}

/// Observador sobre el contexto de una tarea.
struct CtxObserver<'c> {
    ctx: &'c TaskContext,
    shared: Option<&'c Mutex<CloneProgress>>,
}

impl CloneObserver for CtxObserver<'_> {
    fn cancelled(&self) -> bool {
        self.ctx.is_cancelled()
    }

    fn progress(&self, p: &CloneProgress) {
        self.ctx.set_total(p.total_bytes);
        self.ctx
            .set_done(p.bytes_of(Status::Finished) + p.bytes_of(Status::Bad));
        if let Some(s) = self.shared {
            *s.lock().unwrap_or_else(|x| x.into_inner()) = p.clone();
        }
    }
}

fn execute(
    src: &Source,
    req: &CloneRequest,
    mut prep: Prepared,
    ctx: &TaskContext,
    shared: Option<&Mutex<CloneProgress>>,
) -> Result<CloneResult> {
    let files = std::mem::take(&mut prep.files);
    let mut target = PartedFiles::new(files, prep.job.log().dest.part_size).map_err(io_err)?;
    let mut store = ApiLog {
        src: Arc::clone(src),
        path: prep.log_path.clone(),
    };
    let obs = CtxObserver { ctx, shared };
    let summary = mr_clone::run(
        &mut prep.job,
        src.as_ref(),
        &mut target,
        &mut store,
        &obs,
        &req.run,
    )
    .map_err(clone_error)?;
    // Libera el bloqueo antes de exportar.
    drop(target);
    let now = now_secs();
    let export = |p: &Option<PathBuf>, text: String| -> Result<Option<PathBuf>> {
        match p {
            Some(p) => {
                let mut f = create_output(src, p, false)?;
                f.write_all(text.as_bytes()).map_err(io_err)?;
                Ok(Some(f.commit()?))
            }
            None => Ok(None),
        }
    };
    let mapfile = export(&req.mapfile, prep.job.render(now, false))?;
    let bad_ranges = export(&req.bad_ranges, mr_clone::ranges::render(prep.job.log()))?;
    if summary.status == RunStatus::Cancelled {
        ctx.finish_cancelled_with_result();
    }
    Ok(CloneResult {
        summary,
        log: prep.job.log().clone(),
        log_path: prep.log_path.clone(),
        parts: prep.parts.clone(),
        mapfile,
        bad_ranges,
    })
}

/// Clona (o reanuda) de forma síncrona. Todas las comprobaciones se hacen antes de crear o abrir
/// nada; un error durante la copia deja el último registro guardado para reanudar.
pub fn clone_source(src: &Source, req: &CloneRequest, ctx: &TaskContext) -> Result<CloneResult> {
    let prep = prepare(src, req)?;
    execute(src, req, prep, ctx, None)
}

/// Clonado en segundo plano con progreso detallado.
pub struct CloneTask {
    task: Arc<Task<CloneResult>>,
    shared: Arc<Mutex<CloneProgress>>,
}

impl CloneTask {
    pub fn task(&self) -> &Arc<Task<CloneResult>> {
        &self.task
    }
    pub fn state(&self) -> TaskState {
        self.task.state()
    }
    /// Fase, pasada, posición, bytes por estado, lecturas y errores.
    pub fn progress(&self) -> CloneProgress {
        self.shared
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .clone()
    }
    pub fn cancel(&self) {
        self.task.cancel();
    }
    pub fn wait(&self) -> Result<CloneResult> {
        self.task.wait()
    }
}

/// Lanza el clonado en segundo plano. Las comprobaciones, la creación o apertura de los ficheros
/// del destino y el primer registro se hacen antes de lanzar la tarea (errores al momento).
pub fn start_clone_task(src: Source, req: CloneRequest) -> Result<CloneTask> {
    let prep = prepare(&src, &req)?;
    let shared = Arc::new(Mutex::new(CloneProgress::default()));
    let sh = Arc::clone(&shared);
    let task = Task::spawn(move |ctx| execute(&src, &req, prep, ctx, Some(&sh)))?;
    Ok(CloneTask { task, shared })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_clone::Phase;
    use mr_io::{FaultyDevice, MemDevice};

    fn content(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 512) as u8 | 1).collect()
    }

    fn image(dir: &Path, name: &str, data: &[u8]) -> (PathBuf, Source) {
        let p = dir.join(name);
        std::fs::write(&p, data).unwrap();
        let src = crate::open_source(&p, 512).unwrap();
        (p, src)
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn clones_into_parts_that_open_as_a_split_image_and_exports_the_maps() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(512 * 300 + 100);
        let (p, src) = image(dir.path(), "origen.img", &data);
        let out = dir.path().join("salida");
        std::fs::create_dir(&out).unwrap();
        let dest = out.join("copia.img");
        let mut req = CloneRequest::new(&dest, 512);
        req.part_size = 512 * 64;
        req.mapfile = Some(out.join("copia.mapfile"));
        req.bad_ranges = Some(out.join("copia.rangos.txt"));
        req.run.threads = 2;
        let r = clone_source(&src, &req, &TaskContext::detached()).unwrap();
        assert!(r.summary.complete());
        assert_eq!(r.parts.len(), 5);
        assert_eq!(r.bytes_not_copied(), 0);
        let split = crate::open_split_source(&r.parts[0], crate::OpenOptions::default()).unwrap();
        assert_eq!(
            crate::read_sectors(split.as_ref(), 0, 300).unwrap(),
            data[..512 * 300]
        );
        let mut tail = vec![0u8; 100];
        split.read_at(512 * 300, &mut tail).unwrap();
        assert_eq!(tail, data[512 * 300..]);
        let log = read_clone_log(&r.log_path).unwrap();
        assert_eq!(log.position.phase, Phase::Finished);
        let mf = read_mapfile(r.mapfile.as_ref().unwrap()).unwrap();
        assert_eq!(mf.end(), data.len() as u64);
        assert_eq!(mf.bytes(Status::Finished), data.len() as u64);
        assert!(std::fs::read_to_string(r.bad_ranges.unwrap())
            .unwrap()
            .contains("lba;sectores"));
        assert_eq!(std::fs::read(&p).unwrap(), data);
        // Sin temporales ni restos.
        assert_eq!(
            files_in(&out),
            vec![
                "copia.img.001",
                "copia.img.002",
                "copia.img.003",
                "copia.img.004",
                "copia.img.005",
                "copia.img.mrclone",
                "copia.mapfile",
                "copia.rangos.txt"
            ]
        );
    }

    #[test]
    fn unsafe_or_existing_outputs_are_refused_before_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(512 * 16);
        let (p, src) = image(dir.path(), "origen.img", &data);
        let existing = dir.path().join("existe.img");
        std::fs::write(&existing, b"ajeno").unwrap();
        let ok = dir.path().join("nueva.img");
        let mut cases: Vec<CloneRequest> = [
            p.clone(),
            PathBuf::from(p.to_string_lossy().to_uppercase()),
            existing.clone(),
            dir.path().to_path_buf(),
            dir.path().join("no-existe").join("x.img"),
            PathBuf::from(r"\\.\PhysicalDrive0"),
            PathBuf::from(r"\\?\GLOBALROOT\Device\Harddisk0\Partition1"),
        ]
        .into_iter()
        .map(|d| CloneRequest::new(d, 512))
        .collect();
        let mut r = CloneRequest::new(&ok, 512);
        r.log = Some(p.clone());
        cases.push(r);
        let mut r = CloneRequest::new(&ok, 512);
        r.log = Some(ok.clone());
        cases.push(r);
        let mut r = CloneRequest::new(&ok, 512);
        r.mapfile = Some(existing.clone());
        cases.push(r);
        let mut r = CloneRequest::new(&ok, 512);
        r.part_size = 1000;
        cases.push(r);
        let mut r = CloneRequest::new(&ok, 512);
        r.options.block_sectors = 0;
        cases.push(r);
        let mut r = CloneRequest::new(&ok, 512);
        r.retry_passes = Some(2);
        cases.push(r);
        for req in &cases {
            assert!(
                clone_source(&src, req, &TaskContext::detached()).is_err(),
                "{req:?}"
            );
            assert!(start_clone_task(Arc::clone(&src), req.clone()).is_err());
        }
        assert_eq!(files_in(dir.path()), vec!["existe.img", "origen.img"]);
        assert_eq!(std::fs::read(&p).unwrap(), data);
        assert_eq!(std::fs::read(&existing).unwrap(), b"ajeno");
    }

    #[test]
    fn a_cancelled_clone_resumes_only_with_its_own_log_source_and_destination() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(512 * 64);
        let (_, src) = image(dir.path(), "origen.img", &data);
        let (_, other) = image(dir.path(), "otro.img", &data);
        let dest = dir.path().join("copia.img");
        let req = CloneRequest::new(&dest, 512);
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let r = clone_source(&src, &req, &ctx).unwrap();
        assert_eq!(r.summary.status, RunStatus::Cancelled);
        assert_eq!(r.log.position.phase, Phase::Copying);
        // Un clonado nuevo al mismo destino se rechaza: ya existe.
        assert!(matches!(
            clone_source(&src, &req, &TaskContext::detached()),
            Err(ApiError::OutputExists(_))
        ));
        let mut resume = req.clone();
        resume.resume = true;
        // Otro origen con el mismo contenido, otro destino o un registro ajeno: no.
        assert!(matches!(
            clone_source(&other, &resume, &TaskContext::detached()),
            Err(ApiError::InvalidArgument(m)) if m.contains("no corresponde")
        ));
        let mut wrong_dest = resume.clone();
        wrong_dest.dest = dir.path().join("otra.img");
        wrong_dest.log = Some(default_log_path(&dest));
        assert!(clone_source(&src, &wrong_dest, &TaskContext::detached()).is_err());
        let mut foreign = resume.clone();
        let fake = dir.path().join("ajeno.mapfile");
        std::fs::write(&fake, "0 + 1\n0 0x8000 +\n").unwrap();
        foreign.log = Some(fake);
        assert!(clone_source(&src, &foreign, &TaskContext::detached()).is_err());
        // Mientras un clonado tiene el destino, otro no puede reanudarlo.
        let held = prepare(&src, &resume).unwrap();
        assert!(clone_source(&src, &resume, &TaskContext::detached()).is_err());
        drop(held);
        let task = start_clone_task(Arc::clone(&src), resume.clone()).unwrap();
        let r = task.wait().unwrap();
        assert!(r.summary.complete());
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(
            task.progress().bytes_of(Status::Finished),
            data.len() as u64
        );
        // Un destino que ya no corresponde (más grande que el origen) no se reanuda.
        std::fs::write(&dest, vec![0u8; data.len() + 1]).unwrap();
        assert!(clone_source(&src, &resume, &TaskContext::detached()).is_err());
    }

    #[test]
    fn bad_sectors_are_kept_in_the_map_and_retried_from_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(512 * 32);
        let dev = FaultyDevice::new(MemDevice::new(data.clone(), 512).unwrap())
            .with_bad([7])
            .with_flaky(20, 2);
        let src = crate::source_from_device(Arc::new(dev), "simulado");
        let dest = dir.path().join("copia.img");
        let mut req = CloneRequest::new(&dest, 512);
        req.options.retry_passes = 0;
        req.options.block_sectors = 8;
        req.bad_ranges = Some(dir.path().join("rangos.txt"));
        let r = clone_source(&src, &req, &TaskContext::detached()).unwrap();
        assert_eq!(r.log.map.count(Status::Bad), 2);
        let img = std::fs::read(&dest).unwrap();
        assert_eq!(&img[7 * 512..7 * 512 + 8], b"BAD!BAD!");
        assert_eq!(&img[20 * 512..20 * 512 + 4], b"BAD!");
        let ranges = std::fs::read_to_string(r.bad_ranges.unwrap()).unwrap();
        assert!(ranges.contains("7;1;3584;512;ilegible;7\r\n"));
        let mut retry = req.clone();
        retry.resume = true;
        retry.retry_passes = Some(1);
        retry.bad_ranges = None;
        let r = clone_source(&src, &retry, &TaskContext::detached()).unwrap();
        assert_eq!(r.log.map.count(Status::Bad), 1);
        assert_eq!(r.summary.progress.recovered_sectors, 1);
        let img = std::fs::read(&dest).unwrap();
        assert_eq!(img[20 * 512..21 * 512], data[20 * 512..21 * 512]);
        assert_eq!(&img[7 * 512..7 * 512 + 4], b"BAD!");
    }

    /// Clonado cancelado antes de copiar nada: destino a su tamaño final y registro sin terminar.
    fn cancelled_clone(src: &Source, req: &CloneRequest) {
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let r = clone_source(src, req, &ctx).unwrap();
        assert_eq!(r.summary.status, RunStatus::Cancelled);
    }

    fn resume_of(req: &CloneRequest) -> CloneRequest {
        let mut r = req.clone();
        r.resume = true;
        r.bad_ranges = None;
        r.mapfile = None;
        r
    }

    #[test]
    fn a_destination_that_became_a_hard_link_to_the_source_is_never_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(512 * 64);
        let (p, src) = image(dir.path(), "origen.img", &data);
        // También como una parte cualquiera de un destino dividido.
        for (name, part_size, linked) in [
            ("copia.img", 0, "copia.img"),
            ("partes.img", 512 * 64, "partes.img.001"),
        ] {
            let mut req = CloneRequest::new(dir.path().join(name), 512);
            req.part_size = part_size;
            cancelled_clone(&src, &req);
            let linked = dir.path().join(linked);
            std::fs::remove_file(&linked).unwrap();
            std::fs::hard_link(&p, &linked).unwrap();
            let r = clone_source(&src, &resume_of(&req), &TaskContext::detached());
            assert!(
                matches!(&r, Err(ApiError::InvalidArgument(m)) if m.contains("origen")),
                "{name}: {r:?}"
            );
            assert_eq!(std::fs::read(&p).unwrap(), data);
        }
    }

    #[test]
    fn a_truncated_destination_is_not_resumed_as_if_its_data_were_there() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(512 * 32);
        let faulty = || {
            let dev =
                FaultyDevice::new(MemDevice::new(data.clone(), 512).unwrap()).with_flaky(20, 2);
            crate::source_from_device(Arc::new(dev), "simulado")
        };
        for (i, (part_size, truncated, len)) in [
            (0, "", 512 * 10),
            (0, "", 0),
            (0, "", 512 * 32 - 1),
            (512 * 8, ".002", 0),
            (512 * 8, ".004", 100),
        ]
        .into_iter()
        .enumerate()
        {
            // Terminado con un ilegible que el reintento recuperaría.
            let src = faulty();
            let dest = dir.path().join(format!("copia{i}.img"));
            let mut req = CloneRequest::new(&dest, 512);
            req.part_size = part_size;
            req.options.retry_passes = 0;
            req.options.block_sectors = 8;
            let r = clone_source(&src, &req, &TaskContext::detached()).unwrap();
            assert_eq!(r.log.map.count(Status::Bad), 1);
            let part = PathBuf::from(format!("{}{truncated}", dest.display()));
            let f = std::fs::OpenOptions::new().write(true).open(&part).unwrap();
            f.set_len(len).unwrap();
            drop(f);
            let mut retry = resume_of(&req);
            retry.retry_passes = Some(1);
            let r = clone_source(&src, &retry, &TaskContext::detached());
            assert!(
                matches!(&r, Err(ApiError::InvalidArgument(m)) if m.contains("no corresponde")),
                "caso {i}: {r:?}"
            );
            assert_eq!(std::fs::metadata(&part).unwrap().len(), len, "caso {i}");
        }
        // Cancelado: el destino ya tenía su tamaño final.
        let (_, src) = image(dir.path(), "origen.img", &data);
        let req = CloneRequest::new(dir.path().join("cancelado.img"), 512);
        cancelled_clone(&src, &req);
        std::fs::write(&req.dest, b"").unwrap();
        assert!(clone_source(&src, &resume_of(&req), &TaskContext::detached()).is_err());
    }

    /// Registro que quedaría tras un corte abrupto con `[0, copied)` y `[from, 32)` en el mapa.
    fn crashed_log(src: &Source, req: &CloneRequest, done: &[(u64, u64)]) {
        let mut log = read_clone_log(default_log_path(&req.dest)).unwrap();
        for &(a, b) in done {
            log.map.set(a, b, Status::Finished).unwrap();
        }
        let text = log
            .render(now_secs(), true)
            .replace("destino.finalizado=si", "destino.finalizado=no");
        let mut f = create_output(src, &default_log_path(&req.dest), true).unwrap();
        f.write_all(text.as_bytes()).unwrap();
        f.commit().unwrap();
    }

    #[test]
    fn after_a_crash_the_destination_must_reach_the_last_written_sector() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = content(512 * 32);
        data[512 * 24..].fill(0);
        let dev = FaultyDevice::new(MemDevice::new(data.clone(), 512).unwrap()).with_sparse(24, 8);
        let src = crate::source_from_device(Arc::new(dev), "simulado");
        // (nombre, tamaño del destino, se puede reanudar): copiados 0..10 y lo disperso, que no se
        // escribe.
        for (name, len, ok) in [
            ("justo.img", 512 * 10, true),
            ("corto.img", 512 * 10 - 1, false),
            ("vacio.img", 0, false),
        ] {
            let req = CloneRequest::new(dir.path().join(name), 512);
            cancelled_clone(&src, &req);
            crashed_log(&src, &req, &[(0, 10), (24, 32)]);
            std::fs::write(&req.dest, &data[..len]).unwrap();
            let r = clone_source(&src, &resume_of(&req), &TaskContext::detached());
            assert_eq!(r.is_ok(), ok, "{name}: {r:?}");
            if ok {
                assert_eq!(std::fs::read(&req.dest).unwrap(), data);
            }
        }
    }

    #[test]
    fn a_log_that_changed_before_the_lock_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let data = content(512 * 64);
        let (_, src) = image(dir.path(), "origen.img", &data);
        let req = CloneRequest::new(dir.path().join("copia.img"), 512);
        cancelled_clone(&src, &req);
        let log_path = default_log_path(&req.dest);
        let resume = resume_of(&req);
        let stale = read_bounded(&log_path).unwrap();
        // Otro proceso termina el clonado entre la lectura del registro y el bloqueo.
        clone_source(&src, &resume, &TaskContext::detached()).unwrap();
        let r = prepare_resume_from(&src, &resume, log_path, Vec::new(), &stale);
        assert!(r.is_err());
    }

    #[test]
    fn a_log_with_an_absurd_part_size_is_rejected_without_building_the_parts() {
        let dir = tempfile::tempdir().unwrap();
        let (_, src) = image(dir.path(), "origen.img", &content(512 * 64));
        let req = CloneRequest::new(dir.path().join("copia.img"), 512);
        cancelled_clone(&src, &req);
        let log_path = default_log_path(&req.dest);
        let text = read_bounded(&log_path).unwrap();
        for part in ["1", "513"] {
            let t = text.replace("tamano_parte=0", &format!("tamano_parte={part}"));
            std::fs::write(&log_path, t).unwrap();
            let r = clone_source(&src, &resume_of(&req), &TaskContext::detached());
            assert!(
                matches!(&r, Err(ApiError::InvalidArgument(m)) if m.contains("tamaño de parte no válido")),
                "{part}: {r:?}"
            );
        }
    }
}
