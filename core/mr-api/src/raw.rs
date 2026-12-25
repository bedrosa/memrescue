//! Búsqueda RAW por firmas (#84) sobre `mr_raw`: biblioteca (integrada más ficheros de firmas
//! del usuario), barrido como tarea con progreso y cancelación, y exportación de lo encontrado a
//! una carpeta de destino con la política de salida común.
//!
//! La exportación valida la carpeta con [`mr_recover::dest::prepare_root`] y [`ApiSink`] (nunca
//! el origen, ni uno de sus segmentos o ficheros externos, ni algo dentro de ellos, ni un
//! dispositivo, ni un punto de reanálisis) y escribe cada fichero con [`crate::create_output`]
//! (que aplica [`crate::check_output_path`]; temporal y publicación sin sustituir). Los bytes de
//! sectores no fiables se escriben con el patrón de relleno, se cuentan y se listan en un fichero
//! lateral `.mrbad`, publicado antes que los datos; el SHA-256 lleva su ámbito (`contenido` o `escrito_con_relleno`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_common::{HashAlgorithm, MultiHasher};
use mr_io::resilient::{read_range, OnError, ReadPolicy};
use mr_raw::{Finding, Library, LoadError, ScanObserver, ScanOptions, ScanProgress, ScanReport};

use crate::task::{Task, TaskContext};
use crate::{ApiError, ApiSink, Result, Source};

/// Biblioteca integrada más los ficheros de firmas del usuario. Los tipos de usuario inválidos se
/// descartan y sus errores (con fichero y línea) se devuelven junto a los avisos; un fichero que
/// no se puede leer es un error.
pub fn raw_library(user_files: &[PathBuf]) -> Result<(Library, Vec<LoadError>)> {
    let mut lib = Library::builtin();
    let mut notes = Vec::new();
    for p in user_files {
        mr_io::path_policy::check_lexical(&p.to_string_lossy())?;
        let text = std::fs::read_to_string(p).map_err(|e| {
            ApiError::InvalidArgument(format!(
                "no se puede leer el fichero de firmas {}: {e}",
                p.display()
            ))
        })?;
        notes.extend(lib.add_user(&text, &p.display().to_string()));
    }
    Ok((lib, notes))
}

struct Obs<'c>(&'c TaskContext);

impl ScanObserver for Obs<'_> {
    fn cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    fn progress(&self, p: &ScanProgress) {
        self.0.set_total(p.bytes_total);
        self.0.set_done(p.bytes_done.min(p.bytes_total));
    }
}

fn scan_error(e: mr_raw::ScanError) -> ApiError {
    match e {
        mr_raw::ScanError::Io(e) => ApiError::Io(e),
        mr_raw::ScanError::Options(m) => ApiError::InvalidArgument(m),
    }
}

/// Barrido RAW síncrono (progreso en bytes del área en `ctx`). Al cancelar devuelve el resultado
/// parcial con estado `Cancelled`.
pub fn raw_scan(
    src: &Source,
    lib: &Library,
    opts: &ScanOptions,
    ctx: &TaskContext,
) -> Result<ScanReport> {
    let r = mr_raw::scan(src.device().as_ref(), lib, opts, &Obs(ctx)).map_err(scan_error)?;
    if r.status == mr_raw::ScanStatus::Cancelled {
        ctx.finish_cancelled_with_result();
    }
    Ok(r)
}

/// [`raw_scan`] como tarea en segundo plano.
pub fn start_raw_scan_task(
    src: Source,
    lib: Library,
    opts: ScanOptions,
) -> Result<Arc<Task<ScanReport>>> {
    Task::spawn(move |ctx| raw_scan(&src, &lib, &opts, ctx))
}

/// Opciones de la exportación.
#[derive(Debug, Clone)]
pub struct RawExportOptions {
    /// Carpeta de destino (se crea si no existe).
    pub destination: PathBuf,
    /// Subcarpetas `<categoría>/<extensión>/` (por defecto) o todo en la raíz.
    pub by_category: bool,
    /// Reintentos de lectura y patrones de relleno (se fuerza `FillAndContinue`).
    pub read_policy: ReadPolicy,
}

impl RawExportOptions {
    pub fn new(destination: impl Into<PathBuf>) -> Self {
        RawExportOptions {
            destination: destination.into(),
            by_category: true,
            read_policy: ReadPolicy::default(),
        }
    }
}

/// Resultado de exportar un resultado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawExportStatus {
    Written,
    /// Ya existe un fichero con ese nombre: no se sustituye.
    Exists,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawExported {
    /// Desplazamiento del resultado en el origen.
    pub offset: u64,
    pub path: PathBuf,
    pub status: RawExportStatus,
    pub bytes: u64,
    /// Bytes escritos con el patrón de relleno (sectores no fiables).
    pub untrusted_bytes: u64,
    /// SHA-256 de lo escrito (vacío si no se escribió).
    pub sha256: String,
    /// `contenido` si no hay bytes no fiables; `escrito_con_relleno` si los hay.
    pub hash_scope: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawExportSummary {
    /// Carpeta de destino (forma canónica para mostrar).
    pub destination: String,
    pub files: Vec<RawExported>,
    pub cancelled: bool,
}

impl RawExportSummary {
    pub fn count(&self, s: &RawExportStatus) -> usize {
        self.files.iter().filter(|f| &f.status == s).count()
    }
    /// Ficheros escritos con bytes de relleno (sectores que no se pudieron leer al exportar,
    /// aunque el barrido sí los leyera).
    pub fn with_untrusted(&self) -> usize {
        self.files.iter().filter(|f| f.untrusted_bytes > 0).count()
    }
    pub fn errors(&self) -> usize {
        self.files
            .iter()
            .filter(|f| matches!(f.status, RawExportStatus::Error(_)))
            .count()
    }
}

/// Bytes no fiables, tramos no fiables relativos `[inicio, fin)` y SHA-256 de lo escrito.
type Copied = (u64, Vec<(u64, u64)>, String);

/// Copia `[offset, offset + length)` del origen en `out` con relleno en los sectores no fiables.
/// Devuelve (bytes no fiables, tramos no fiables relativos, SHA-256).
fn copy_finding(
    src: &Source,
    f: &Finding,
    policy: &ReadPolicy,
    out: &mut dyn Write,
    ctx: &TaskContext,
    done: &mut u64,
) -> Result<Copied> {
    let dev = src.device();
    let ss = u64::from(dev.sector_size());
    let end = f.offset + f.length;
    let first = f.offset / ss;
    let count = end.div_ceil(ss) - first;
    let mut hasher = MultiHasher::new(&[HashAlgorithm::Sha256]);
    let mut untrusted = 0u64;
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut werr: Option<std::io::Error> = None;
    let base_done = *done;
    read_range(
        dev.as_ref(),
        first,
        count,
        policy,
        |lba, data, states| {
            for (i, st) in states.iter().enumerate() {
                let s = (lba + i as u64) * ss;
                let (a, b) = (s.max(f.offset), (s + ss).min(end));
                if a >= b {
                    continue;
                }
                let chunk =
                    &data[(i as u64 * ss + (a - s)) as usize..(i as u64 * ss + (b - s)) as usize];
                if !st.is_trustworthy() {
                    untrusted += b - a;
                    let (ra, rb) = (a - f.offset, b - f.offset);
                    match runs.last_mut() {
                        Some(r) if r.1 == ra => r.1 = rb,
                        _ => runs.push((ra, rb)),
                    }
                }
                hasher.update(chunk);
                if werr.is_none() {
                    if let Err(e) = out.write_all(chunk) {
                        werr = Some(e);
                    }
                }
            }
            match werr.take() {
                Some(e) => Err(mr_io::IoError::Io(e)),
                None => Ok(()),
            }
        },
        |d, _| {
            ctx.set_done(base_done + (d * ss).min(f.length));
            !ctx.is_cancelled()
        },
    )
    .map_err(|e| match e {
        mr_io::IoError::Cancelled => ApiError::Cancelled,
        other => ApiError::Io(other),
    })?;
    *done = base_done + f.length;
    let sha = hasher
        .finish()
        .into_iter()
        .next()
        .map(|(_, h)| h)
        .unwrap_or_default();
    Ok((untrusted, runs, sha))
}

/// Exporta los resultados a la carpeta de destino (ver el módulo). Un fichero que ya existe no se
/// sustituye (`Exists`); un error de un fichero no detiene los demás. Al cancelar devuelve lo
/// exportado hasta entonces con `cancelled`.
pub fn raw_export(
    src: &Source,
    findings: &[Finding],
    opts: &RawExportOptions,
    ctx: &TaskContext,
) -> Result<RawExportSummary> {
    let sink = ApiSink::new(src);
    let root = mr_recover::dest::prepare_root(&opts.destination, &sink)
        .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
    let mut policy = opts.read_policy.clone();
    policy.on_error = OnError::FillAndContinue;
    mr_io::resilient::validate_fill_patterns(policy.bad_fill, policy.skip_fill)
        .map_err(|e| ApiError::InvalidArgument(format!("patrones de relleno: {e:?}")))?;
    ctx.set_total(findings.iter().map(|f| f.length).sum());
    let mut done = 0u64;
    let mut files = Vec::new();
    let mut cancelled = false;
    for f in findings {
        if ctx.is_cancelled() {
            cancelled = true;
            break;
        }
        let dir = if opts.by_category {
            root.canonical.join(f.category.name()).join(&f.extension)
        } else {
            root.canonical.clone()
        };
        let path = dir.join(&f.name);
        let mut rec = RawExported {
            offset: f.offset,
            path: PathBuf::from(mr_recover::dest::display_path(&path)),
            status: RawExportStatus::Written,
            bytes: 0,
            untrusted_bytes: 0,
            sha256: String::new(),
            hash_scope: "contenido",
        };
        match export_one(src, f, &dir, &path, &root, &policy, ctx, &mut done) {
            Ok((untrusted, sha)) => {
                rec.bytes = f.length;
                rec.untrusted_bytes = untrusted;
                rec.sha256 = sha;
                if untrusted > 0 {
                    rec.hash_scope = "escrito_con_relleno";
                }
            }
            Err(ApiError::OutputExists(_)) => rec.status = RawExportStatus::Exists,
            Err(ApiError::Cancelled) => {
                cancelled = true;
                break;
            }
            Err(e) => rec.status = RawExportStatus::Error(e.to_string()),
        }
        files.push(rec);
    }
    if cancelled {
        ctx.finish_cancelled_with_result();
    }
    Ok(RawExportSummary {
        destination: root.display,
        files,
        cancelled,
    })
}

#[allow(clippy::too_many_arguments)]
fn export_one(
    src: &Source,
    f: &Finding,
    dir: &Path,
    path: &Path,
    root: &mr_recover::dest::Root,
    policy: &ReadPolicy,
    ctx: &TaskContext,
    done: &mut u64,
) -> Result<(u64, String)> {
    std::fs::create_dir_all(dir).map_err(|e| ApiError::Io(mr_io::IoError::Io(e)))?;
    mr_recover::dest::check_contained(root, dir).map_err(ApiError::InvalidArgument)?;
    let mut out = crate::create_output(src, path, false)?;
    let mut side = path.as_os_str().to_owned();
    side.push(".mrbad");
    let side = PathBuf::from(side);
    // Un lateral de otra exportación describiría tramos que no son los de este fichero.
    if std::fs::symlink_metadata(&side).is_ok() {
        return Err(stale_side(&side));
    }
    let (untrusted, runs, sha) = copy_finding(src, f, policy, &mut out, ctx, done)?;
    let mut published = None;
    if untrusted > 0 {
        // El lateral se publica antes que los datos: nunca queda un fichero con relleno sin él.
        let mut m = crate::create_output(src, &side, false).map_err(|e| side_error(e, &side))?;
        let mut text = format!(
            "MemRescue: {} contiene {} bytes no fiables (sectores ilegibles o saltados) escritos con el patrón de relleno; no son datos del origen.\nDesplazamiento del resultado en el origen: {}\nTramos no fiables (relativos al fichero, [inicio, fin)):\n",
            f.name, untrusted, f.offset
        );
        for (a, b) in runs {
            text.push_str(&format!("{a}\t{b}\n"));
        }
        m.write_all(text.as_bytes())
            .map_err(|e| ApiError::Io(mr_io::IoError::Io(e)))?;
        m.commit().map_err(|e| side_error(e, &side))?;
        published = Some(&side);
    }
    if let Err(e) = out.commit() {
        // Sin datos publicados, el lateral recién creado no describe nada.
        if let Some(s) = published {
            if let Err(r) = std::fs::remove_file(s) {
                return Err(ApiError::InvalidArgument(format!(
                    "{e}; además queda el lateral {} sin su fichero: {r}",
                    mr_recover::dest::display_path(s)
                )));
            }
        }
        return Err(e);
    }
    Ok((untrusted, sha))
}

fn stale_side(side: &Path) -> ApiError {
    ApiError::InvalidArgument(format!(
        "ya existe el lateral {} de otra exportación: no se escribió el fichero (retire el lateral o use otra carpeta)",
        mr_recover::dest::display_path(side)
    ))
}

/// Un lateral que aparece entretanto no es «el fichero ya existía».
fn side_error(e: ApiError, side: &Path) -> ApiError {
    match e {
        ApiError::OutputExists(_) => stale_side(side),
        other => other,
    }
}

/// [`raw_export`] como tarea en segundo plano.
pub fn start_raw_export_task(
    src: Source,
    findings: Vec<Finding>,
    opts: RawExportOptions,
) -> Result<Arc<Task<RawExportSummary>>> {
    Task::spawn(move |ctx| raw_export(&src, &findings, &opts, ctx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_raw::{DataState, Granularity};

    fn png() -> Vec<u8> {
        fn chunk(ty: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut v = (data.len() as u32).to_be_bytes().to_vec();
            v.extend_from_slice(ty);
            v.extend_from_slice(data);
            let mut h = crc32fast_hash(ty, data).to_be_bytes().to_vec();
            v.append(&mut h);
            v
        }
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.extend(chunk(b"IHDR", &[0, 0, 0, 4, 0, 0, 0, 4, 8, 2, 0, 0, 0]));
        v.extend(chunk(b"IDAT", &[0x55; 1500]));
        v.extend(chunk(b"IEND", &[]));
        v
    }

    fn crc32fast_hash(ty: &[u8], data: &[u8]) -> u32 {
        let mut b = ty.to_vec();
        b.extend_from_slice(data);
        mr_common::hash::crc32(&b)
    }

    /// Imagen en disco con dos PNG (los sectores ilegibles se prueban con un origen en memoria).
    fn image(dir: &Path) -> (PathBuf, Vec<u8>) {
        let mut v = vec![0u8; 64 * 1024];
        let p = png();
        v[4096..4096 + p.len()].copy_from_slice(&p);
        v[16384..16384 + p.len()].copy_from_slice(&p);
        let path = dir.join("disco.img");
        std::fs::write(&path, &v).unwrap();
        (path, p)
    }

    #[test]
    fn scan_task_lists_and_export_writes_to_a_validated_folder() {
        let d = tempfile::tempdir().unwrap();
        let (img, p) = image(d.path());
        let src = crate::open_source(&img, 512).unwrap();
        let (lib, notes) = raw_library(&[]).unwrap();
        assert!(notes.is_empty());
        let t = start_raw_scan_task(Arc::clone(&src), lib, ScanOptions::default()).unwrap();
        let r = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(t.progress(), (65536, 65536));
        let offs: Vec<u64> = r.findings.iter().map(|f| f.offset).collect();
        assert_eq!(offs, vec![4096, 16384]);
        assert!(r
            .findings
            .iter()
            .all(|f| f.data_state == DataState::Integro));
        let out = d.path().join("salida");
        let ctx = TaskContext::detached();
        let s = raw_export(&src, &r.findings, &RawExportOptions::new(&out), &ctx).unwrap();
        assert_eq!(s.count(&RawExportStatus::Written), 2);
        let f0 = out.join("imagen").join("png").join("raw_000000001000.png");
        assert_eq!(std::fs::read(&f0).unwrap(), p);
        assert_eq!(s.files[0].hash_scope, "contenido");
        assert_eq!(s.files[0].sha256.len(), 64);
        // Repetir: no se sustituye nada.
        let s2 = raw_export(&src, &r.findings, &RawExportOptions::new(&out), &ctx).unwrap();
        assert_eq!(s2.count(&RawExportStatus::Exists), 2);
        // Destino dentro del origen o igual a él: rechazado antes de escribir.
        for bad in [img.clone(), img.join("dentro")] {
            assert!(raw_export(&src, &r.findings, &RawExportOptions::new(&bad), &ctx).is_err());
        }
        assert!(img.is_file());
    }

    #[test]
    fn export_fills_and_marks_untrusted_bytes() {
        let d = tempfile::tempdir().unwrap();
        let (_, p) = image(d.path());
        let mut v = vec![0u8; 64 * 1024];
        v[4096..4096 + p.len()].copy_from_slice(&p);
        let dev = mr_io::FaultyDevice::new(mr_io::MemDevice::new(v, 512).unwrap()).with_bad([10]);
        let src = crate::source_from_device(Arc::new(dev), "memoria");
        let lib = Library::builtin();
        let r = raw_scan(
            &src,
            &lib,
            &ScanOptions {
                granularity: Granularity::Sector,
                ..ScanOptions::default()
            },
            &TaskContext::detached(),
        )
        .unwrap();
        let f = &r.findings[0];
        assert_eq!(f.data_state, DataState::Parcial);
        let out = d.path().join("parcial");
        let s = raw_export(
            &src,
            &r.findings,
            &RawExportOptions::new(&out),
            &TaskContext::detached(),
        )
        .unwrap();
        let e = &s.files[0];
        assert_eq!(e.status, RawExportStatus::Written);
        assert_eq!(e.untrusted_bytes, 512);
        assert_eq!(e.hash_scope, "escrito_con_relleno");
        let written = std::fs::read(&e.path).unwrap();
        assert_eq!(written.len() as u64, f.length);
        let rel = 10 * 512 - 4096;
        assert_eq!(&written[rel..rel + 4], b"BAD!");
        let side = std::fs::read_to_string(format!("{}.mrbad", e.path.display())).unwrap();
        assert!(side.contains(&format!("{rel}\t{}", rel + 512)));
    }

    #[test]
    fn a_stale_sidecar_never_hides_a_file_written_with_fill() {
        let d = tempfile::tempdir().unwrap();
        let (_, p) = image(d.path());
        let mut v = vec![0u8; 64 * 1024];
        v[4096..4096 + p.len()].copy_from_slice(&p);
        let dev = mr_io::FaultyDevice::new(mr_io::MemDevice::new(v, 512).unwrap()).with_bad([10]);
        let src = crate::source_from_device(Arc::new(dev), "memoria");
        let ctx = TaskContext::detached();
        let r = raw_scan(&src, &Library::builtin(), &ScanOptions::default(), &ctx).unwrap();
        let out = d.path().join("s");
        let opts = RawExportOptions::new(&out);
        let first = raw_export(&src, &r.findings, &opts, &ctx).unwrap();
        assert_eq!(first.with_untrusted(), 1);
        let file = first.files[0].path.clone();
        let side = PathBuf::from(format!("{}.mrbad", file.display()));
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&side, b"anterior").unwrap();
        let s = raw_export(&src, &r.findings, &opts, &ctx).unwrap();
        // Ni se publica el fichero ni se dice que ya existía, y el lateral ajeno no se toca.
        match &s.files[0].status {
            RawExportStatus::Error(m) => assert!(m.contains(".mrbad"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(!file.exists());
        assert_eq!(std::fs::read(&side).unwrap(), b"anterior");
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn unreadable_user_signature_file_is_an_error_and_invalid_types_are_reported() {
        let d = tempfile::tempdir().unwrap();
        assert!(raw_library(&[d.path().join("no-existe.toml")]).is_err());
        let f = d.path().join("firmas.toml");
        std::fs::write(&f, "[[tipo]]\nid = \"x\"\n").unwrap();
        let (lib, notes) = raw_library(&[f]).unwrap();
        assert_eq!(lib.types.len(), Library::builtin().types.len());
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].line, 1);
    }
}
