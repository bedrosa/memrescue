//! exFAT (#86, ADR-035): apertura de un volumen, listados, árbol como tarea y extracción de
//! ficheros vivos y borrados a una carpeta validada.
//!
//! **Destino.** La carpeta se valida con la misma regla que la recuperación
//! (`mr_recover::dest::prepare_root` sobre [`ApiSink`]: nunca el origen ni dentro de él, de sus
//! segmentos o ficheros externos, ni una ruta de dispositivo ni un punto de reanálisis), cada
//! directorio creado se comprueba con `check_contained` y cada fichero se escribe con
//! [`create_output`] (que aplica [`crate::check_output_path`], temporal y publicación sin
//! sustituir). Los nombres se escapan con `mr_recover::names::dest_name` y los conflictos se
//! renombran (` (2)`, ` (borrado)`...).
//!
//! **Contenido.** Cada fichero se copia con el estado de cada tramo (`mr_fs_exfat::data`): lo no
//! fiable lleva el patrón de relleno o, si son bytes del disco no verificados, se marca; lo que
//! hay entre `ValidDataLength` y `DataLength` se escribe como ceros y se cuenta aparte, nunca como
//! datos recuperados.
//!
//! Los errores propios de exFAT se devuelven como [`ExfatApiError`] (sin cambiar [`ApiError`],
//! que la ABI enumera); la tarea del árbol entrega el `Result` de exFAT dentro de su resultado.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_exfat::{
    CopyError, CopyReport, DirAnomaly, ExfatError, ExfatVolume, OpenMode, OpenOptions,
    Recoverability, Target, Tree, TreeObserver, TreeOptions, TreeStatus,
};
use mr_io::BlockDevice;
use mr_recover::dest::{check_contained, prepare_root};
use mr_recover::names::{conflict_suffix, dest_name, with_suffix};

use crate::task::{Task, TaskContext};
use crate::{create_output, ApiError, ApiSink, Result, Source};

/// Error de las operaciones exFAT de la API.
#[derive(Debug, thiserror::Error)]
pub enum ExfatApiError {
    #[error(transparent)]
    Exfat(#[from] ExfatError),
    #[error(transparent)]
    Api(#[from] ApiError),
}

impl ExfatApiError {
    /// Código estable (`mr_fs_exfat::ExfatError::code` o un código de la API).
    pub fn code(&self) -> &'static str {
        match self {
            ExfatApiError::Exfat(e) => e.code(),
            ExfatApiError::Api(ApiError::InvalidArgument(_)) => "invalid_argument",
            ExfatApiError::Api(ApiError::Cancelled) => "cancelled",
            ExfatApiError::Api(_) => "api",
        }
    }
}

/// Abre el volumen exFAT que empieza en el origen (imagen sin tabla, partición o volumen
/// encontrado) en modo estricto o tolerante.
pub fn exfat_open(src: &Source, mode: OpenMode) -> std::result::Result<ExfatVolume, ExfatApiError> {
    let dev: Arc<dyn BlockDevice> = Arc::clone(src) as Arc<dyn BlockDevice>;
    Ok(ExfatVolume::open(
        dev,
        OpenOptions {
            mode,
            ..OpenOptions::default()
        },
    )?)
}

/// Lista el directorio de una ruta absoluta (vivos y borrados, cada uno con su estado).
pub fn exfat_list(
    vol: &ExfatVolume,
    path: &str,
    include_deleted_path: bool,
) -> std::result::Result<mr_fs_exfat::DirListing, ExfatApiError> {
    let t = vol.resolve(path, include_deleted_path)?;
    Ok(vol.list(&t)?)
}

impl TreeObserver for TaskContext {
    fn cancelled(&self) -> bool {
        self.is_cancelled()
    }
    fn progress(&self, dirs: u64) {
        self.set_done(dirs);
    }
}

/// Árbol desde `path`. Al cancelar devuelve el árbol parcial (`TreeStatus::Cancelled`) y la tarea
/// termina cancelada con ese resultado.
pub fn exfat_tree(
    vol: &ExfatVolume,
    path: &str,
    opts: &TreeOptions,
    ctx: &TaskContext,
) -> std::result::Result<Tree, ExfatError> {
    let t = vol.resolve(path, opts.include_deleted)?;
    let tree = vol.walk(&t, path, opts, ctx)?;
    if tree.status == TreeStatus::Cancelled {
        ctx.finish_cancelled_with_result();
    }
    Ok(tree)
}

/// Lanza [`exfat_tree`] en segundo plano (cancelable; progreso en directorios listados).
pub fn start_exfat_tree_task(
    vol: Arc<ExfatVolume>,
    path: String,
    opts: TreeOptions,
) -> Result<Arc<Task<std::result::Result<Tree, ExfatError>>>> {
    Task::spawn(move |ctx| Ok(exfat_tree(&vol, &path, &opts, ctx)))
}

/// Qué extraer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExfatExtractRequest {
    /// Rutas absolutas (ficheros o directorios; `/` = todo el volumen).
    pub paths: Vec<String>,
    /// Carpeta de destino (se crea si no existe).
    pub destination: PathBuf,
    /// Incluir borrados (y el contenido de los directorios borrados); también permite que una
    /// ruta pedida termine en un borrado.
    pub include_deleted: bool,
}

/// Resultado de un fichero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedFile {
    /// Ruta en el volumen.
    pub source_path: String,
    /// Fichero escrito (si se escribió).
    pub output: Option<PathBuf>,
    pub deleted: bool,
    /// Recuperabilidad evaluada antes de leer (borrados).
    pub recoverability: Option<Recoverability>,
    pub report: Option<CopyReport>,
    pub error: Option<String>,
}

impl ExtractedFile {
    /// Íntegro: vivo, escrito y todos sus bytes fiables.
    pub fn is_intact(&self) -> bool {
        !self.deleted
            && self.error.is_none()
            && self
                .report
                .as_ref()
                .is_some_and(|r| r.untrusted_bytes() == 0)
    }
}

/// Informe de una extracción.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExfatExtractReport {
    /// Forma canónica del destino.
    pub destination: PathBuf,
    pub files: Vec<ExtractedFile>,
    pub directories: u64,
    pub bytes: u64,
    /// Bytes no fiables escritos (patrón o bytes del disco no verificados).
    pub untrusted_bytes: u64,
    /// Ceros entre `ValidDataLength` y `DataLength` (no son datos recuperados).
    pub beyond_valid_bytes: u64,
    pub failed: u64,
    pub cancelled: bool,
    /// Anomalías de los directorios recorridos (ruta del directorio).
    pub anomalies: Vec<(String, DirAnomaly)>,
}

/// Máximo de renombrados por nombre.
const MAX_RENAMES: u32 = 1000;

fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// Reserva un nombre libre en `used` (sin distinguir mayúsculas) a partir de `units`.
fn reserve(used: &mut HashSet<String>, units: &[u16], deleted: bool, dir: bool) -> Option<String> {
    let base = dest_name(units).name;
    for n in 0..=MAX_RENAMES {
        let cand = if n == 0 {
            base.clone()
        } else {
            with_suffix(&base, &conflict_suffix(n, deleted), dir)
        };
        if used.insert(cand.to_lowercase()) {
            return Some(cand);
        }
    }
    None
}

struct Extractor<'a> {
    vol: &'a ExfatVolume,
    src: &'a Source,
    root: mr_recover::dest::Root,
    report: ExfatExtractReport,
    include_deleted: bool,
}

impl Extractor<'_> {
    /// Crea (o reutiliza) un directorio de salida y comprueba que sigue dentro del destino.
    fn make_dir(&mut self, dir: &Path) -> std::result::Result<(), String> {
        match std::fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
        check_contained(&self.root, dir)?;
        self.report.directories += 1;
        Ok(())
    }

    fn file(
        &mut self,
        e: &mr_fs_exfat::DirEntry,
        source_path: String,
        out_dir: &Path,
        used: &mut HashSet<String>,
    ) {
        let mut item = ExtractedFile {
            source_path,
            output: None,
            deleted: e.deleted_context(),
            recoverability: None,
            report: None,
            error: None,
        };
        match self.vol.assess(e) {
            Ok(a) => item.recoverability = a.recoverability,
            Err(err) => item.error = Some(err.to_string()),
        }
        let content = match self.vol.content(e) {
            Ok(c) => Some(c),
            Err(err) => {
                item.error = Some(err.to_string());
                None
            }
        };
        if let Some(content) = content {
            let base = dest_name(&e.name_units).name;
            let mut written = false;
            for n in 0..=MAX_RENAMES {
                let name = if n == 0 {
                    base.clone()
                } else {
                    with_suffix(&base, &conflict_suffix(n, item.deleted), false)
                };
                if !used.insert(name.to_lowercase()) {
                    continue;
                }
                match create_output(self.src, &out_dir.join(&name), false) {
                    Ok(mut w) => {
                        match content.copy_to(&mut w) {
                            Ok(r) => match w.commit() {
                                Ok(p) => {
                                    item.output = Some(p);
                                    item.report = Some(r);
                                }
                                Err(err) => item.error = Some(err.to_string()),
                            },
                            Err(CopyError::Exfat(err)) => item.error = Some(err.to_string()),
                            Err(CopyError::Write(err)) => {
                                item.error = Some(format!("error de escritura: {err}"))
                            }
                        }
                        written = true;
                        break;
                    }
                    // Ya existe en el destino: siguiente sufijo, nunca se sustituye.
                    Err(ApiError::OutputExists(_)) => {}
                    Err(err) => {
                        item.error = Some(err.to_string());
                        written = true;
                        break;
                    }
                }
            }
            if !written {
                item.error = Some("demasiados conflictos de nombre".into());
            }
        }
        if let Some(r) = &item.report {
            self.report.bytes += r.bytes;
            self.report.untrusted_bytes += r.untrusted_bytes();
            self.report.beyond_valid_bytes += r.beyond_valid_bytes();
        }
        if item.error.is_some() {
            self.report.failed += 1;
        }
        self.report.files.push(item);
    }

    /// Extrae el contenido del directorio `t` (ruta `path`) dentro de `out_dir`.
    fn tree(&mut self, t: Target, path: String, out_dir: PathBuf, ctx: &TaskContext) {
        let first = match &t {
            Target::Root => self.vol.boot().root_cluster,
            Target::Entry(e) => e.first_cluster,
        };
        let mut stack = vec![(t, path, out_dir, vec![first])];
        while let Some((t, path, out_dir, ancestors)) = stack.pop() {
            if ctx.is_cancelled() {
                self.report.cancelled = true;
                return;
            }
            let listing = match self.vol.list(&t) {
                Ok(l) => l,
                Err(e) => {
                    self.report.failed += 1;
                    self.report.files.push(ExtractedFile {
                        source_path: path.clone(),
                        output: None,
                        deleted: matches!(&t, Target::Entry(e) if e.deleted_context()),
                        recoverability: None,
                        report: None,
                        error: Some(e.to_string()),
                    });
                    continue;
                }
            };
            for a in listing.anomalies {
                self.report.anomalies.push((path.clone(), a));
            }
            let mut used = HashSet::new();
            let mut subdirs = Vec::new();
            for e in listing.entries {
                if e.deleted && !self.include_deleted {
                    continue;
                }
                if ctx.is_cancelled() {
                    self.report.cancelled = true;
                    return;
                }
                let p = join_path(&path, &e.name);
                if e.is_dir() {
                    if ancestors.contains(&e.first_cluster) {
                        self.report.anomalies.push((
                            p,
                            DirAnomaly::Cycle {
                                cluster: e.first_cluster,
                            },
                        ));
                        continue;
                    }
                    let Some(name) = reserve(&mut used, &e.name_units, e.deleted_context(), true)
                    else {
                        continue;
                    };
                    let d = out_dir.join(name);
                    match self.make_dir(&d) {
                        Ok(()) => {
                            let mut anc = ancestors.clone();
                            anc.push(e.first_cluster);
                            subdirs.push((Target::Entry(e), p, d, anc));
                        }
                        Err(err) => {
                            self.report.failed += 1;
                            self.report.files.push(ExtractedFile {
                                source_path: p,
                                output: None,
                                deleted: e.deleted_context(),
                                recoverability: None,
                                report: None,
                                error: Some(err),
                            });
                        }
                    }
                } else {
                    self.file(&e, p, &out_dir, &mut used);
                    ctx.set_done(self.report.files.len() as u64);
                }
            }
            stack.extend(subdirs.into_iter().rev());
        }
    }
}

/// Extrae las rutas pedidas a la carpeta de destino (ver el módulo). Errores: destino no válido
/// ([`ApiError::InvalidArgument`] o el error de la política de rutas) o ruta inexistente
/// ([`ApiError::InvalidArgument`] con el motivo); los fallos de cada fichero van en el informe. Al
/// cancelar se devuelve el informe parcial (`cancelled`).
pub fn exfat_extract(
    vol: &ExfatVolume,
    src: &Source,
    req: &ExfatExtractRequest,
    ctx: &TaskContext,
) -> Result<ExfatExtractReport> {
    mr_io::path_policy::check_lexical(&req.destination.to_string_lossy())?;
    // Las rutas se resuelven antes de crear nada.
    let mut targets = Vec::new();
    for p in &req.paths {
        let t = vol
            .resolve(p, req.include_deleted)
            .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
        targets.push((p.clone(), t));
    }
    if targets.is_empty() {
        targets.push(("/".to_string(), Target::Root));
    }
    let sink = ApiSink::new(src);
    let root = prepare_root(&req.destination, &sink)
        .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
    let mut x = Extractor {
        vol,
        src,
        report: ExfatExtractReport {
            destination: root.canonical.clone(),
            files: Vec::new(),
            directories: 0,
            bytes: 0,
            untrusted_bytes: 0,
            beyond_valid_bytes: 0,
            failed: 0,
            cancelled: false,
            anomalies: Vec::new(),
        },
        root,
        include_deleted: req.include_deleted,
    };
    let mut used = HashSet::new();
    let base = x.root.canonical.clone();
    for (path, t) in targets {
        if x.report.cancelled {
            break;
        }
        match t {
            Target::Root => x.tree(Target::Root, "/".into(), base.clone(), ctx),
            Target::Entry(e) if e.is_dir() => {
                let Some(name) = reserve(&mut used, &e.name_units, e.deleted_context(), true)
                else {
                    continue;
                };
                let d = base.join(name);
                match x.make_dir(&d) {
                    Ok(()) => x.tree(Target::Entry(e), path, d, ctx),
                    Err(err) => {
                        x.report.failed += 1;
                        x.report.files.push(ExtractedFile {
                            source_path: path,
                            output: None,
                            deleted: e.deleted_context(),
                            recoverability: None,
                            report: None,
                            error: Some(err),
                        });
                    }
                }
            }
            Target::Entry(e) => x.file(&e, path, &base, &mut used),
        }
    }
    if x.report.cancelled {
        ctx.finish_cancelled_with_result();
    }
    Ok(x.report)
}

/// Lanza [`exfat_extract`] en segundo plano (progreso en ficheros procesados; cancelable con
/// informe parcial).
pub fn start_exfat_extract_task(
    vol: Arc<ExfatVolume>,
    src: Source,
    req: ExfatExtractRequest,
) -> Result<Arc<Task<ExfatExtractReport>>> {
    Task::spawn(move |ctx| exfat_extract(&vol, &src, &req, ctx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_fs_exfat::testimg::{pattern_data, Geometry, ImageBuilder, Placement, Spec};
    use mr_fs_exfat::RangeState;

    fn source(bytes: Vec<u8>, dir: &Path) -> Source {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let img = dir.join(format!("exfat{}.img", N.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&img, bytes).unwrap();
        crate::open_source(&img, 512).unwrap()
    }

    fn image() -> Vec<u8> {
        ImageBuilder::new(Geometry::default())
            .with(Spec::file("/a.txt", b"vivo"))
            .with(Spec::dir("/d"))
            .with(
                Spec::file("/d/frag.bin", &pattern_data(1, 20_000))
                    .placement(Placement::Fragmented),
            )
            .with(Spec::file("/d/vdl.bin", &pattern_data(2, 9000)).valid_length(100))
            .with(Spec::file("/a.txt", b"borrado").deleted())
            .with(
                Spec::file("/d/frag-borrado.bin", &pattern_data(3, 9000))
                    .placement(Placement::Fragmented)
                    .deleted(),
            )
            .with(Spec::file("/con:dos puntos", b"x").deleted())
            .build()
            .bytes
    }

    #[test]
    fn extracts_live_and_deleted_into_a_validated_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source(image(), tmp.path());
        let vol = Arc::new(exfat_open(&src, OpenMode::Strict).unwrap());
        let dest = tmp.path().join("salida");
        let req = ExfatExtractRequest {
            paths: vec!["/".into()],
            destination: dest.clone(),
            include_deleted: true,
        };
        let task = start_exfat_extract_task(Arc::clone(&vol), Arc::clone(&src), req).unwrap();
        let r = task.wait().unwrap();
        assert_eq!(task.state(), TaskState::Completed);
        assert_eq!(r.failed, 0, "{:?}", r.files);
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"vivo");
        assert_eq!(
            std::fs::read(dest.join("a (borrado).txt")).unwrap(),
            b"borrado"
        );
        assert_eq!(std::fs::read(dest.join("con%3Ados puntos")).unwrap(), b"x");
        assert_eq!(
            std::fs::read(dest.join("d").join("frag.bin")).unwrap(),
            pattern_data(1, 20_000)
        );
        let vdl = std::fs::read(dest.join("d").join("vdl.bin")).unwrap();
        assert_eq!(&vdl[..100], &pattern_data(2, 100)[..]);
        assert!(vdl[100..].iter().all(|&b| b == 0));
        assert_eq!(r.beyond_valid_bytes, 8900);
        let fb = r
            .files
            .iter()
            .find(|f| f.source_path == "/d/frag-borrado.bin")
            .unwrap();
        assert_eq!(fb.recoverability, Some(Recoverability::Probable));
        let rep = fb.report.as_ref().unwrap();
        assert_eq!(rep.count(RangeState::Unverified), 9000 - 4096);
        assert_eq!(r.untrusted_bytes, 9000 - 4096);
        assert!(!fb.is_intact());
        assert!(r
            .files
            .iter()
            .find(|f| f.source_path == "/a.txt")
            .unwrap()
            .is_intact());
        // Repetir: sin sustituir, con sufijos.
        let again = exfat_extract(
            &vol,
            &src,
            &ExfatExtractRequest {
                paths: vec!["/a.txt".into()],
                destination: dest.clone(),
                include_deleted: false,
            },
            &TaskContext::detached(),
        )
        .unwrap();
        assert!(again.files[0]
            .output
            .as_ref()
            .unwrap()
            .ends_with("a (2).txt"));
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"vivo");
    }

    #[test]
    fn destination_and_paths_are_checked_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source(image(), tmp.path());
        let img_path = src.info().path.clone();
        let vol = exfat_open(&src, OpenMode::Strict).unwrap();
        let ctx = TaskContext::detached();
        let mk = |dest: PathBuf, paths: Vec<String>| ExfatExtractRequest {
            paths,
            destination: dest,
            include_deleted: false,
        };
        // Dentro del propio origen: rechazado.
        let e = exfat_extract(&vol, &src, &mk(img_path.join("x"), vec![]), &ctx).unwrap_err();
        assert!(matches!(e, ApiError::InvalidArgument(_)), "{e}");
        // Ruta de dispositivo: rechazada por la política de rutas.
        assert!(exfat_extract(
            &vol,
            &src,
            &mk(PathBuf::from(r"\\.\PhysicalDrive0"), vec![]),
            &ctx
        )
        .is_err());
        // Ruta inexistente: nada se crea.
        let dest = tmp.path().join("nada");
        assert!(exfat_extract(&vol, &src, &mk(dest.clone(), vec!["/no".into()]), &ctx).is_err());
        assert!(!dest.exists());
        // Un borrado solo con include_deleted.
        assert!(exfat_list(&vol, "/d", false).is_ok());
        assert_eq!(
            exfat_list(&vol, "/a.txt", false).unwrap_err().code(),
            "not_a_directory"
        );
    }

    #[test]
    fn tree_task_and_errors_are_typed() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source(image(), tmp.path());
        let vol = Arc::new(exfat_open(&src, OpenMode::Strict).unwrap());
        let opts = TreeOptions {
            include_deleted: true,
            ..Default::default()
        };
        let t = start_exfat_tree_task(Arc::clone(&vol), "/".into(), opts).unwrap();
        let tree = t.wait().unwrap().unwrap();
        assert_eq!(tree.items.len(), 7);
        let t = start_exfat_tree_task(vol, "/nada".into(), opts).unwrap();
        assert_eq!(t.wait().unwrap().unwrap_err().code(), "not_found");
        let mut b = image();
        b[3] = b'X';
        b[12 * 512 + 3] = b'X';
        let src = source(b, tmp.path());
        assert_eq!(
            exfat_open(&src, OpenMode::Tolerant).unwrap_err().code(),
            "not_exfat"
        );
    }
}
