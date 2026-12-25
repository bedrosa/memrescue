//! Volúmenes FAT12/16/32 (#85, `mr_fs_fat`): apertura, listado, rutas, comparación de las tablas
//! FAT como tarea y **extracción** de ficheros vivos y borrados a una carpeta.
//!
//! La extracción solo escribe en una carpeta validada con la misma regla que la recuperación
//! (`mr_recover::dest::prepare_root` con [`ApiSink`]: nunca el origen, uno de sus segmentos o
//! ficheros externos, ni dentro de ellos, ni un dispositivo) y cada fichero con
//! [`crate::create_output`] (`check_output_path`, temporal en el mismo directorio y publicación
//! sin sustituir). Los tramos no fiables se escriben con el patrón de relleno (y los
//! posiblemente sobrescritos también, salvo petición explícita) y se informan por fichero.
//!
//! Los errores del lector FAT se devuelven como [`FatApiError`] sin añadir una variante a
//! [`ApiError`] (la ABI no tiene aún funciones FAT); en una tarea se convierten a [`ApiError`]
//! conservando el código en el mensaje.

use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_fat::file::CopyError;
use mr_fs_fat::table::CompareObserver;
use mr_fs_fat::{
    CopyPolicy, CopyReport, DirEntry, DirListing, DirRef, FatComparison, FatError, FatVolume,
    OpenOptions, Recoverability, Resolved,
};
use mr_io::{BlockDevice, IoError};
use mr_recover::names::{conflict_suffix, dest_name, with_suffix};

use crate::recover::ApiSink;
use crate::task::{Task, TaskContext};
use crate::{create_output, ApiError, Source};

/// Error de una operación FAT: del lector o de la API (salida, cancelación...).
#[derive(Debug)]
pub enum FatApiError {
    Fat(FatError),
    Api(ApiError),
}

impl fmt::Display for FatApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FatApiError::Fat(e) => e.fmt(f),
            FatApiError::Api(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FatApiError {}

impl From<FatError> for FatApiError {
    fn from(e: FatError) -> Self {
        FatApiError::Fat(e)
    }
}

impl From<ApiError> for FatApiError {
    fn from(e: ApiError) -> Self {
        FatApiError::Api(e)
    }
}

impl From<IoError> for FatApiError {
    fn from(e: IoError) -> Self {
        FatApiError::Api(ApiError::Io(e))
    }
}

impl From<FatApiError> for ApiError {
    /// Conversión para las tareas: los errores de E/S siguen siendo de E/S; los del lector FAT
    /// pasan a `InvalidArgument` con su código estable en el mensaje.
    fn from(e: FatApiError) -> Self {
        match e {
            FatApiError::Api(a) => a,
            FatApiError::Fat(FatError::Io(io)) => ApiError::Io(io),
            FatApiError::Fat(f) => ApiError::InvalidArgument(format!("FAT ({}): {f}", f.code())),
        }
    }
}

impl FatApiError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            FatApiError::Fat(f) => f.code(),
            FatApiError::Api(ApiError::Cancelled) => "cancelled",
            FatApiError::Api(ApiError::OutputExists(_)) => "output_exists",
            FatApiError::Api(ApiError::OutputNotVerifiable { .. }) => "output_not_verifiable",
            FatApiError::Api(ApiError::InvalidArgument(_)) => "invalid_argument",
            FatApiError::Api(_) => "io",
        }
    }
}

pub type FatResult<T> = std::result::Result<T, FatApiError>;

/// Abre el volumen FAT que empieza en el primer byte de `src` (imagen sin tabla, partición o
/// volumen encontrado). Solo lectura; arranque estricto salvo que `opts` pida el tolerante.
pub fn fat_open(src: &Source, opts: OpenOptions) -> FatResult<FatVolume> {
    let dev: Arc<dyn BlockDevice> = Arc::clone(src) as Arc<dyn BlockDevice>;
    Ok(FatVolume::open(dev, opts)?)
}

/// Lista un directorio (vivas y borradas, con sus problemas).
pub fn fat_list_dir(vol: &FatVolume, dir: DirRef) -> FatResult<DirListing> {
    Ok(vol.list_dir(dir)?)
}

/// Resuelve una ruta absoluta entre las entradas vivas.
pub fn fat_resolve(vol: &FatVolume, path: &str) -> FatResult<Resolved> {
    Ok(vol.resolve(path)?)
}

struct CompareCtx<'a>(&'a TaskContext);

impl CompareObserver for CompareCtx<'_> {
    fn cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    fn progress(&self, done: u64, total: u64) {
        self.0.set_total(total);
        self.0.set_done(done);
    }
}

/// Compara todas las copias de la FAT (progreso en páginas de 64 KiB). Al cancelar,
/// [`ApiError::Cancelled`].
pub fn fat_compare(vol: &FatVolume, ctx: &TaskContext) -> FatResult<FatComparison> {
    vol.compare_fats(&CompareCtx(ctx))?
        .ok_or(FatApiError::Api(ApiError::Cancelled))
}

/// Lanza [`fat_compare`] en segundo plano.
pub fn start_fat_compare_task(vol: Arc<FatVolume>) -> crate::Result<Arc<Task<FatComparison>>> {
    Task::spawn(move |ctx| fat_compare(&vol, ctx).map_err(ApiError::from))
}

/// Qué se extrae y cómo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FatExtractRequest {
    /// Rutas absolutas de entradas vivas (ficheros o directorios); vacía = la raíz.
    pub paths: Vec<String>,
    /// Incluir entradas borradas (y el contenido de los directorios borrados).
    pub include_deleted: bool,
    pub policy: CopyPolicy,
}

/// Un fichero escrito.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedFile {
    /// Ruta en el volumen.
    pub source: String,
    pub dest: PathBuf,
    pub size: u64,
    pub deleted: bool,
    pub recoverability: Option<Recoverability>,
    pub report: CopyReport,
    /// Problemas de la cadena (códigos).
    pub issues: Vec<String>,
}

impl ExtractedFile {
    /// `true` si todos sus bytes son datos fiables.
    pub fn is_complete(&self) -> bool {
        self.report.untrusted_bytes() == 0
    }
}

/// Resultado de una extracción.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FatExtractSummary {
    pub root: PathBuf,
    pub files: Vec<ExtractedFile>,
    pub directories: u64,
    /// Entradas que no se pudieron escribir: ruta en el volumen y motivo.
    pub failed: Vec<(String, String)>,
    /// Problemas de los directorios recorridos: ruta y descripción (número acotado por recorrido).
    pub directory_problems: Vec<(String, String)>,
    /// Problemas que no se guardaron por el límite.
    pub directory_problems_omitted: u64,
    /// Problemas por los que pueden faltar entradas (recuento exacto): directorios ilegibles, con la
    /// cadena rota, sin inicio válido o repetidos, y ranuras ilegibles o no válidas.
    pub lost_entries: u64,
    /// Un recorrido llegó a un límite: falta parte del árbol.
    pub truncated: bool,
}

impl FatExtractSummary {
    pub fn incomplete_files(&self) -> usize {
        self.files.iter().filter(|f| !f.is_complete()).count()
    }

    /// `true` si se recorrió todo lo pedido: ningún directorio perdió entradas.
    pub fn tree_is_complete(&self) -> bool {
        self.lost_entries == 0 && !self.truncated
    }
}

/// Escritura que cuenta bytes y atiende la cancelación.
struct Counting<'a, W: Write> {
    inner: W,
    ctx: &'a TaskContext,
}

impl<W: Write> Write for Counting<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.ctx.is_cancelled() {
            return Err(std::io::Error::other("cancelado"));
        }
        let n = self.inner.write(buf)?;
        self.ctx.set_done(self.ctx.done() + n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Elemento planificado.
struct Planned {
    source: String,
    /// Nombre de destino (ya válido en Windows).
    name: String,
    /// Posición en el plan del directorio que lo contiene (`None` = la carpeta de salida). Nunca se
    /// busca por nombre: un directorio vivo y uno borrado pueden llamarse igual.
    parent: Option<usize>,
    entry: DirEntry,
}

fn units_of(e: &DirEntry) -> Vec<u16> {
    match &e.long_name_units {
        Some(u) => u.clone(),
        None => e.short_name.encode_utf16().collect(),
    }
}

/// Extrae a la carpeta `dest` (que se crea si no existe) las entradas pedidas, conservando la
/// estructura de directorios por debajo de cada ruta. Los nombres no válidos en Windows se
/// escapan (`mr_recover::names`) y los repetidos reciben ` (2)` o ` (borrado)`; nunca se sustituye
/// un fichero existente. Progreso en bytes; al cancelar, [`ApiError::Cancelled`] (el fichero en
/// curso no queda con su nombre final).
pub fn fat_extract(
    src: &Source,
    vol: &FatVolume,
    dest: &Path,
    req: &FatExtractRequest,
    ctx: &TaskContext,
) -> FatResult<FatExtractSummary> {
    let sink = ApiSink::new(src);
    let root = mr_recover::dest::prepare_root(dest, &sink)
        .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
    let mut summary = FatExtractSummary {
        root: root.canonical.clone(),
        ..FatExtractSummary::default()
    };
    // Plan: se recorre antes de escribir (total de bytes para el progreso).
    let paths = if req.paths.is_empty() {
        vec!["/".to_string()]
    } else {
        req.paths.clone()
    };
    let mut plan: Vec<Planned> = Vec::new();
    for p in &paths {
        let r = vol.resolve(p)?;
        let (start, top, base_src) = match &r.entry {
            None => (DirRef::Root, None, String::new()),
            Some(e) if e.is_dir() => {
                let top = plan.len();
                plan.push(Planned {
                    source: p.trim_end_matches(['/', '\\']).to_string(),
                    name: dest_name(&units_of(e)).name,
                    parent: None,
                    entry: e.clone(),
                });
                let sub = vol
                    .subdir(e)
                    .ok_or_else(|| FatError::NotADirectory { path: p.clone() })?;
                (sub, Some(top), p.trim_end_matches(['/', '\\']).to_string())
            }
            Some(e) => {
                plan.push(Planned {
                    source: p.clone(),
                    name: dest_name(&units_of(e)).name,
                    parent: None,
                    entry: e.clone(),
                });
                continue;
            }
        };
        // Cada entrada visitada ocupa una posición: `base` + su orden de visita.
        let base = plan.len();
        let walked = vol.walk(start, &base_src, req.include_deleted, &mut |it| {
            if ctx.is_cancelled() {
                return false;
            }
            plan.push(Planned {
                source: it.path.clone(),
                name: dest_name(&units_of(&it.entry)).name,
                parent: it.parent_index.map(|i| base + i).or(top),
                entry: it.entry.clone(),
            });
            true
        })?;
        let Some(w) = walked else {
            return Err(ApiError::Cancelled.into());
        };
        summary.directory_problems_omitted += w.problems_omitted;
        summary.lost_entries += w.lost;
        summary.truncated |= w.truncated;
        for d in w.problems {
            for i in &d.issues {
                summary
                    .directory_problems
                    .push((d.path.clone(), i.to_string()));
            }
            for i in &d.slot_issues {
                summary
                    .directory_problems
                    .push((d.path.clone(), i.to_string()));
            }
        }
    }
    let total: u64 = plan
        .iter()
        .filter(|p| !p.entry.is_dir())
        .map(|p| u64::from(p.entry.size))
        .sum();
    ctx.set_total(total);
    ctx.set_done(0);
    // Carpeta creada para cada directorio del plan. Primero todo lo vivo y después lo borrado, para
    // que en un conflicto de nombre el sufijo lo lleve el borrado (el padre de un vivo es vivo).
    let mut dirs: Vec<Option<PathBuf>> = vec![None; plan.len()];
    let mut used: HashSet<PathBuf> = HashSet::new();
    let (live, gone): (Vec<usize>, Vec<usize>) =
        (0..plan.len()).partition(|&i| !plan[i].entry.is_deleted());
    for i in live.into_iter().chain(gone) {
        if ctx.is_cancelled() {
            return Err(ApiError::Cancelled.into());
        }
        let item = &plan[i];
        let parent = match item.parent {
            None => root.canonical.clone(),
            Some(d) => match &dirs[d] {
                Some(p) => p.clone(),
                // Su directorio no se pudo crear (ya informado).
                None => continue,
            },
        };
        if item.entry.is_dir() {
            let deleted = item.entry.is_deleted();
            match make_dir(&root, &mut used, &parent, &item.name, deleted) {
                Ok(p) => {
                    summary.directories += 1;
                    dirs[i] = Some(p);
                }
                Err(e) => summary.failed.push((item.source.clone(), e)),
            }
            continue;
        }
        match write_file(src, vol, &parent, &item.name, item, req.policy, ctx) {
            Ok(f) => summary.files.push(f),
            Err(FatApiError::Api(ApiError::Cancelled)) => return Err(ApiError::Cancelled.into()),
            Err(e) => summary.failed.push((item.source.clone(), e.to_string())),
        }
    }
    Ok(summary)
}

/// Crea `parent/name` (o lo reutiliza si ya existía antes de esta extracción); si existe
/// un fichero con ese nombre, usa un sufijo de conflicto.
///
/// Un directorio que ya existía se reutiliza solo si no es de otra entrada de esta extracción
/// (`used`): dos directorios distintos nunca se mezclan.
fn make_dir(
    root: &mr_recover::dest::Root,
    used: &mut HashSet<PathBuf>,
    parent: &Path,
    name: &str,
    deleted: bool,
) -> Result<PathBuf, String> {
    for n in 0..1000u32 {
        let candidate = if n == 0 {
            name.to_string()
        } else {
            with_suffix(name, &conflict_suffix(n, deleted), true)
        };
        let p = parent.join(&candidate);
        if p.exists() && !p.is_dir() {
            continue;
        }
        if p.exists() && n == 0 && deleted {
            // Un borrado con el nombre de un vivo va aparte.
            continue;
        }
        std::fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        mr_recover::dest::check_contained(root, &p)?;
        // Ruta canónica: el destino puede no distinguir mayúsculas.
        let real = std::fs::canonicalize(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        if !used.insert(real) {
            continue;
        }
        return Ok(p);
    }
    Err(format!("demasiados conflictos de nombre para {name}"))
}

fn write_file(
    src: &Source,
    vol: &FatVolume,
    parent: &Path,
    name: &str,
    item: &Planned,
    policy: CopyPolicy,
    ctx: &TaskContext,
) -> FatResult<ExtractedFile> {
    let layout = vol.layout(&item.entry)?;
    let deleted = item.entry.is_deleted();
    let mut out = None;
    for n in 0..1000u32 {
        let candidate = if n == 0 {
            name.to_string()
        } else {
            with_suffix(name, &conflict_suffix(n, deleted), false)
        };
        match create_output(src, &parent.join(&candidate), false) {
            Ok(f) => {
                out = Some(f);
                break;
            }
            Err(ApiError::OutputExists(_)) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let file = out.ok_or_else(|| {
        ApiError::InvalidArgument(format!("demasiados conflictos de nombre para {name}"))
    })?;
    let mut w = Counting { inner: file, ctx };
    let report = match vol.copy(&layout, policy, &mut w) {
        Ok(r) => r,
        Err(CopyError::Fat(e)) => return Err(e.into()),
        Err(CopyError::Write(_)) if ctx.is_cancelled() => return Err(ApiError::Cancelled.into()),
        Err(CopyError::Write(e)) => return Err(ApiError::Io(IoError::Io(e)).into()),
    };
    let dest = w.inner.commit()?;
    Ok(ExtractedFile {
        source: item.source.clone(),
        dest,
        size: layout.size,
        deleted,
        recoverability: layout.recoverability,
        report,
        issues: layout.issues.iter().map(|i| i.code().to_string()).collect(),
    })
}

/// Lanza [`fat_extract`] en segundo plano (progreso en bytes, cancelable).
pub fn start_fat_extract_task(
    src: Source,
    vol: Arc<FatVolume>,
    dest: PathBuf,
    req: FatExtractRequest,
) -> crate::Result<Arc<Task<FatExtractSummary>>> {
    Task::spawn(move |ctx| fat_extract(&src, &vol, &dest, &req, ctx).map_err(ApiError::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_fs_fat::testvol::{content, Builder, Geometry};
    use mr_fs_fat::RangeState;

    fn volume(dir: &Path) -> (Source, Arc<FatVolume>, usize) {
        let mut b = Builder::new(Geometry::fat16());
        let cs = b.cluster_size();
        let root = b.root();
        b.file(root, Some("Léeme.txt"), "LEEME.TXT", &content(1, 1000));
        let (d, _) = b.mkdir(root, Some("Documentos"), "DOCUME~1");
        b.file(d, Some("informe.doc"), "INFORME.DOC", &content(2, cs * 3));
        let gone = b.file(d, Some("viejo.bin"), "VIEJO.BIN", &content(3, cs * 2));
        // Un borrado con el mismo nombre que un vivo.
        let dup = b.file(root, Some("Léeme.txt"), "LEEME~1.TXT", &content(4, 50));
        b.delete(&gone);
        b.delete(&dup);
        let p = dir.join("fat16.img");
        std::fs::write(&p, b.finish().bytes).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = Arc::new(fat_open(&src, OpenOptions::default()).unwrap());
        (src, vol, cs)
    }

    #[test]
    fn extracts_live_and_deleted_files_to_a_validated_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol, cs) = volume(tmp.path());
        let out = tmp.path().join("salida");
        let t = start_fat_extract_task(
            Arc::clone(&src),
            Arc::clone(&vol),
            out.clone(),
            FatExtractRequest {
                include_deleted: true,
                ..FatExtractRequest::default()
            },
        )
        .unwrap();
        let s = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(s.files.len(), 4);
        assert_eq!(s.directories, 1);
        assert_eq!(
            std::fs::read(out.join("Léeme.txt")).unwrap(),
            content(1, 1000)
        );
        assert_eq!(
            std::fs::read(out.join("Léeme (borrado).txt")).unwrap(),
            content(4, 50)
        );
        assert_eq!(
            std::fs::read(out.join("Documentos").join("informe.doc")).unwrap(),
            content(2, cs * 3)
        );
        let viejo = s
            .files
            .iter()
            .find(|f| f.source.ends_with("viejo.bin"))
            .unwrap();
        assert!(viejo.deleted);
        assert_eq!(viejo.recoverability, Some(Recoverability::Likely));
        assert_eq!(viejo.report.count(RangeState::Assumed), cs as u64);
        assert!(!viejo.is_complete());
        assert_eq!(
            std::fs::read(&viejo.dest).unwrap(),
            content(3, cs * 2),
            "los bytes supuestos son los del disco"
        );
        assert_eq!(t.progress().0, t.progress().1);
        // Sin borrados, solo una ruta: un fichero.
        let out2 = tmp.path().join("solo");
        let s = fat_extract(
            &src,
            &vol,
            &out2,
            &FatExtractRequest {
                paths: vec!["/documentos/INFORME.DOC".into()],
                ..FatExtractRequest::default()
            },
            &TaskContext::detached(),
        )
        .unwrap();
        assert_eq!(s.files.len(), 1);
        assert!(out2.join("informe.doc").exists());
        // Repetir no sustituye: nombre con sufijo.
        let s = fat_extract(
            &src,
            &vol,
            &out2,
            &FatExtractRequest {
                paths: vec!["/Documentos/informe.doc".into()],
                ..FatExtractRequest::default()
            },
            &TaskContext::detached(),
        )
        .unwrap();
        assert!(s.files[0].dest.ends_with("informe (2).doc"));
    }

    #[test]
    fn the_destination_can_never_be_the_source_or_inside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol, _) = volume(tmp.path());
        let img = tmp.path().join("fat16.img");
        for bad in [img.clone(), img.join("dentro")] {
            let e = fat_extract(
                &src,
                &vol,
                &bad,
                &FatExtractRequest::default(),
                &TaskContext::detached(),
            )
            .unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{bad:?}: {e}");
        }
        assert!(matches!(
            fat_resolve(&vol, "/nada"),
            Err(FatApiError::Fat(FatError::NotFound { .. }))
        ));
        let a: ApiError = FatApiError::Fat(FatError::NotFound {
            path: "/x".into(),
            component: "x".into(),
        })
        .into();
        assert!(a.to_string().contains("not_found"));
    }

    #[test]
    fn compare_task_reports_and_cancellation_stops_extraction() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol, _) = volume(tmp.path());
        let t = start_fat_compare_task(Arc::clone(&vol)).unwrap();
        let c = t.wait().unwrap();
        assert_eq!(c.differing_entries, 0);
        assert_eq!(t.progress().0, t.progress().1);
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let e = fat_extract(
            &src,
            &vol,
            &tmp.path().join("cancelada"),
            &FatExtractRequest::default(),
            &ctx,
        )
        .unwrap_err();
        assert_eq!(e.code(), "cancelled");
        assert!(fat_compare(&vol, &ctx).is_err());
        assert!(!tmp.path().join("cancelada").join("Léeme.txt").exists());
        let l = fat_list_dir(&vol, DirRef::Root).unwrap();
        assert_eq!(l.live().count(), 2);
    }

    fn extract_deleted(b: Builder, tmp: &Path) -> (FatExtractSummary, PathBuf) {
        let p = tmp.join("v.img");
        std::fs::write(&p, b.finish().bytes).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = fat_open(&src, OpenOptions::default()).unwrap();
        let out = tmp.join("out");
        let s = fat_extract(
            &src,
            &vol,
            &out,
            &FatExtractRequest {
                include_deleted: true,
                ..FatExtractRequest::default()
            },
            &TaskContext::detached(),
        )
        .unwrap();
        (s, out)
    }

    #[test]
    fn same_named_live_and_deleted_directories_keep_their_own_files() {
        for live_first in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let mut b = Builder::new(Geometry::fat16());
            let root = b.root();
            let mut gone = None;
            for live in [live_first, !live_first] {
                let (d, m) = b.mkdir(root, Some("Docs"), "DOCS");
                if live {
                    b.file(d, None, "VIVO.TXT", &content(1, 100));
                } else {
                    b.file(d, None, "ANTIGUO.TXT", &content(2, 100));
                    gone = Some(m);
                }
            }
            b.delete(&gone.unwrap());
            let (s, out) = extract_deleted(b, tmp.path());
            assert!(s.failed.is_empty(), "{:?}", s.failed);
            let names = |d: &str| -> Vec<String> {
                std::fs::read_dir(out.join(d))
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            };
            assert_eq!(names("Docs"), ["VIVO.TXT"], "vivo primero: {live_first}");
            assert_eq!(names("Docs (borrado)"), ["ANTIGUO.TXT"]);
        }
    }

    #[test]
    fn a_renamed_directory_is_extracted_with_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = Builder::new(Geometry::fat16());
        let root = b.root();
        let slot = b.raw_entry(root, [0u8; 32]);
        let (d, m) = b.mkdir(root, None, "NUEVO");
        b.file(d, None, "VIVO.TXT", &content(1, 100));
        let mut old = *b.entry_mut(root, m.slot);
        old[..5].copy_from_slice(b"\xE5IEJO");
        *b.entry_mut(root, slot) = old;
        let (_, out) = extract_deleted(b, tmp.path());
        assert_eq!(
            std::fs::read(out.join("NUEVO").join("VIVO.TXT")).unwrap(),
            content(1, 100)
        );
    }
}
