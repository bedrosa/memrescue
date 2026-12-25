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

use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use mr_fs_exfat::{
    ChainIssue, CopyError, CopyReport, DirAnomaly, EntryIssue, ExfatError, ExfatVolume, OpenMode,
    OpenOptions, Recoverability, Target, Tree, TreeObserver, TreeOptions, TreeStatus,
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
    /// Extraer también los ficheros cuya mayor parte está más allá del final del origen (casi
    /// todo relleno); sin esto se informan como error y no se escriben.
    pub include_outside_source: bool,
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
    /// Problemas de la entrada (suma, tamaños, nombre).
    pub issues: Vec<EntryIssue>,
    /// La cadena de clústeres no cubre todo el tamaño.
    pub chain: Option<ChainIssue>,
    pub error: Option<String>,
}

impl ExtractedFile {
    /// Íntegro: vivo, escrito, sin daños en su entrada ni en su cadena de clústeres y con todos
    /// sus bytes fiables. Un fichero vacío por un daño de su entrada no lo es.
    pub fn is_intact(&self) -> bool {
        !self.deleted
            && self.error.is_none()
            && self.chain.is_none()
            && !self.issues.iter().any(EntryIssue::is_damage)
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
    /// Se alcanzó un límite (elementos o profundidad): faltan elementos.
    pub truncated: bool,
    /// Anomalías de los directorios recorridos (ruta del directorio), con un máximo
    /// (`TreeOptions::max_anomalies`).
    pub anomalies: Vec<(String, DirAnomaly)>,
    /// Todas las anomalías, también las que no caben en `anomalies`.
    pub anomalies_total: u64,
    /// Anomalías por las que pueden faltar elementos ([`DirAnomaly::is_loss`]).
    pub losses: u64,
}

impl ExfatExtractReport {
    /// Todo lo pedido se recorrió sin zonas perdidas y todos los ficheros son íntegros.
    pub fn is_complete(&self) -> bool {
        !self.cancelled
            && !self.truncated
            && self.losses == 0
            && self.files.iter().all(ExtractedFile::is_intact)
    }
}

/// Máximo de renombrados por nombre.
const MAX_RENAMES: u32 = 1000;
const TOO_MANY_CONFLICTS: &str = "demasiados conflictos de nombre";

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

/// Escritor que cuenta el progreso en bytes y corta la copia al cancelar la tarea (el temporal se
/// borra al no confirmarse).
struct Progress<'a, W: Write> {
    inner: W,
    ctx: &'a TaskContext,
    done: u64,
}

impl<W: Write> Write for Progress<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.ctx.is_cancelled() {
            return Err(std::io::Error::other("cancelado"));
        }
        let n = self.inner.write(buf)?;
        self.done = self.done.saturating_add(n as u64);
        self.ctx.set_done(self.done);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Directorio pendiente de extraer.
struct PendingDir {
    target: Target,
    path: String,
    out_dir: PathBuf,
    depth: usize,
    /// Clústeres de los antecesores (compartidos entre hermanos).
    parents: Rc<Vec<u32>>,
}

struct Extractor<'a> {
    vol: &'a ExfatVolume,
    src: &'a Source,
    ctx: &'a TaskContext,
    root: mr_recover::dest::Root,
    report: ExfatExtractReport,
    include_outside_source: bool,
    /// Límites (los del árbol) e inclusión de borrados.
    limits: TreeOptions,
    /// Ficheros y directorios procesados.
    items: usize,
    /// Progreso en bytes: procesados y total de los ficheros encontrados hasta ahora.
    done: u64,
    total: u64,
}

impl Extractor<'_> {
    /// `true` (y lo anota en el informe) si se pidió cancelar.
    fn stop(&mut self) -> bool {
        self.report.cancelled |= self.ctx.is_cancelled();
        self.report.cancelled
    }

    fn anomaly(&mut self, path: String, a: DirAnomaly) {
        self.report.anomalies_total += 1;
        self.report.losses += u64::from(a.is_loss());
        if self.report.anomalies.len() < self.limits.max_anomalies {
            self.report.anomalies.push((path, a));
        }
    }

    /// Anota un elemento que no se pudo extraer.
    fn fail(&mut self, source_path: String, deleted: bool, error: String) {
        self.report.failed += 1;
        self.report.files.push(ExtractedFile {
            source_path,
            output: None,
            deleted,
            recoverability: None,
            report: None,
            issues: Vec::new(),
            chain: None,
            error: Some(error),
        });
    }

    /// Cuenta un elemento más; `false` si se alcanzó el máximo (informe recortado).
    fn admit(&mut self) -> bool {
        if self.items >= self.limits.max_items {
            self.report.truncated = true;
            return false;
        }
        self.items += 1;
        true
    }

    fn add_total(&mut self, bytes: u64) {
        self.total = self.total.saturating_add(bytes);
        self.ctx.set_total(self.total);
    }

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

    /// Contenido de la entrada, si se puede extraer. Se niega un fichero cuya mayor parte no puede
    /// estar en el origen: saldría casi todo relleno, sin más límite que el tamaño declarado.
    fn content(
        &self,
        e: &mr_fs_exfat::DirEntry,
    ) -> std::result::Result<mr_fs_exfat::FileContent<'_>, String> {
        let c = self.vol.content(e).map_err(|e| e.to_string())?;
        let outside = c.bytes_outside_source();
        if !self.include_outside_source && outside > c.len() / 2 {
            return Err(format!(
                "{outside} de {} bytes están fuera del origen (truncado o tamaño falso): no se \
                 extrae salvo petición expresa",
                c.len()
            ));
        }
        Ok(c)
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
            issues: e.issues.clone(),
            chain: None,
            error: None,
        };
        let vol = self.vol;
        let mut cancelled = false;
        match self.content(e) {
            Err(err) => item.error = Some(err),
            Ok(content) => {
                item.chain = content.layout().issue;
                // Solo aporta algo en un borrado, y recorre todos los clústeres.
                if item.deleted {
                    match vol.assess(e) {
                        Ok(a) => item.recoverability = a.recoverability,
                        Err(err) => item.error = Some(err.to_string()),
                    }
                }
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
                            let copied = content.copy_to(&mut Progress {
                                inner: &mut w,
                                ctx: self.ctx,
                                done: self.done,
                            });
                            match copied {
                                Ok(r) => match w.commit() {
                                    Ok(p) => {
                                        item.output = Some(p);
                                        item.report = Some(r);
                                    }
                                    Err(err) => item.error = Some(err.to_string()),
                                },
                                Err(CopyError::Write(_)) if self.ctx.is_cancelled() => {
                                    cancelled = true;
                                    item.error = Some("extracción cancelada".into());
                                }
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
                    item.error = Some(TOO_MANY_CONFLICTS.into());
                }
            }
        }
        if let Some(r) = &item.report {
            self.report.bytes += r.bytes;
            self.report.untrusted_bytes += r.untrusted_bytes();
            self.report.beyond_valid_bytes += r.beyond_valid_bytes();
        }
        if cancelled {
            self.report.cancelled = true;
        } else {
            self.done = self.done.saturating_add(e.data_length);
            self.ctx.set_done(self.done);
            if item.error.is_some() {
                self.report.failed += 1;
            }
        }
        self.report.files.push(item);
    }

    /// Extrae el contenido del directorio `t` (ruta `path`) dentro de `out_dir`, que se crea. Cada
    /// directorio se recorre una sola vez aunque lo citen varias entradas; los borrados se dejan
    /// para el final, de modo que una referencia borrada nunca oculta el directorio vivo.
    fn tree(&mut self, t: Target, path: String, out_dir: PathBuf) {
        let mut visited = HashSet::new();
        let mut live = vec![PendingDir {
            target: t,
            path,
            out_dir,
            depth: 0,
            parents: Rc::default(),
        }];
        let mut deleted = VecDeque::new();
        while let Some(d) = live.pop().or_else(|| deleted.pop_front()) {
            if self.stop() {
                return;
            }
            let boot = self.vol.boot();
            let (cluster, has_data, is_deleted) = match &d.target {
                Target::Root => (boot.root_cluster, true, false),
                Target::Entry(e) => (
                    e.first_cluster,
                    e.data_length > 0 && boot.is_valid_cluster(e.first_cluster),
                    e.deleted_context(),
                ),
            };
            if has_data && !visited.insert(cluster) {
                self.anomaly(
                    d.path,
                    DirAnomaly::Repeated {
                        cluster,
                        deleted: is_deleted,
                    },
                );
                continue;
            }
            // La raíz del destino ya existe.
            if d.out_dir != self.root.canonical {
                if let Err(err) = self.make_dir(&d.out_dir) {
                    self.fail(d.path, is_deleted, err);
                    continue;
                }
            }
            let listing = match self.vol.list(&d.target) {
                Ok(l) => l,
                Err(e) => {
                    self.fail(d.path, is_deleted, e.to_string());
                    continue;
                }
            };
            for a in listing.anomalies {
                self.anomaly(d.path.clone(), a);
            }
            let mut ancestors = (*d.parents).clone();
            ancestors.push(cluster);
            let ancestors = Rc::new(ancestors);
            let mut entries = listing.entries;
            entries.retain(|e| self.limits.include_deleted || !e.deleted);
            // Los vivos primero: conservan su nombre.
            entries.sort_by_key(|e| e.deleted);
            self.add_total(
                entries
                    .iter()
                    .filter(|e| !e.is_dir())
                    .fold(0u64, |n, e| n.saturating_add(e.data_length)),
            );
            let mut used = HashSet::new();
            let mut subdirs = Vec::new();
            for e in entries {
                if self.stop() || !self.admit() {
                    return;
                }
                let p = join_path(&d.path, &e.name);
                if !e.is_dir() {
                    self.file(&e, p, &d.out_dir, &mut used);
                    continue;
                }
                if ancestors.contains(&e.first_cluster) {
                    self.anomaly(
                        p,
                        DirAnomaly::Cycle {
                            cluster: e.first_cluster,
                        },
                    );
                    continue;
                }
                if d.depth + 1 >= self.limits.max_depth {
                    self.report.truncated = true;
                    continue;
                }
                let Some(name) = reserve(&mut used, &e.name_units, e.deleted_context(), true)
                else {
                    self.fail(p, e.deleted_context(), TOO_MANY_CONFLICTS.into());
                    continue;
                };
                let sub = PendingDir {
                    path: p,
                    out_dir: d.out_dir.join(name),
                    depth: d.depth + 1,
                    parents: Rc::clone(&ancestors),
                    target: Target::Entry(e),
                };
                if matches!(&sub.target, Target::Entry(e) if e.deleted_context()) {
                    deleted.push_back(sub);
                } else {
                    subdirs.push(sub);
                }
            }
            live.extend(subdirs.into_iter().rev());
        }
    }
}

/// Extrae las rutas pedidas a la carpeta de destino (ver el módulo). Errores: destino no válido
/// ([`ApiError::InvalidArgument`] o el error de la política de rutas) o ruta inexistente
/// ([`ApiError::InvalidArgument`] con el motivo); los fallos de cada fichero van en el informe. Al
/// cancelar se devuelve el informe parcial (`cancelled`) y el fichero en curso no se publica. Los
/// elementos y la profundidad tienen los límites de [`TreeOptions`] (`truncated`).
pub fn exfat_extract(
    vol: &ExfatVolume,
    src: &Source,
    req: &ExfatExtractRequest,
    ctx: &TaskContext,
) -> Result<ExfatExtractReport> {
    extract_with_limits(vol, src, req, ctx, TreeOptions::default())
}

fn extract_with_limits(
    vol: &ExfatVolume,
    src: &Source,
    req: &ExfatExtractRequest,
    ctx: &TaskContext,
    limits: TreeOptions,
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
        ctx,
        report: ExfatExtractReport {
            destination: root.canonical.clone(),
            files: Vec::new(),
            directories: 0,
            bytes: 0,
            untrusted_bytes: 0,
            beyond_valid_bytes: 0,
            failed: 0,
            cancelled: false,
            truncated: false,
            anomalies: Vec::new(),
            anomalies_total: 0,
            losses: 0,
        },
        root,
        include_outside_source: req.include_outside_source,
        limits: TreeOptions {
            include_deleted: req.include_deleted,
            ..limits
        },
        items: 0,
        done: 0,
        total: 0,
    };
    let mut used = HashSet::new();
    let base = x.root.canonical.clone();
    for (path, t) in targets {
        if x.stop() || !x.admit() {
            break;
        }
        match t {
            Target::Root => x.tree(Target::Root, "/".into(), base.clone()),
            Target::Entry(e) if e.is_dir() => {
                let Some(name) = reserve(&mut used, &e.name_units, e.deleted_context(), true)
                else {
                    x.fail(path, e.deleted_context(), TOO_MANY_CONFLICTS.into());
                    continue;
                };
                x.tree(Target::Entry(e), path, base.join(name));
            }
            Target::Entry(e) => {
                x.add_total(e.data_length);
                x.file(&e, path, &base, &mut used);
            }
        }
    }
    if x.report.cancelled {
        ctx.finish_cancelled_with_result();
    }
    Ok(x.report)
}

/// Lanza [`exfat_extract`] en segundo plano (progreso en bytes, con el total de los ficheros
/// encontrados hasta el momento; cancelable, también a mitad de un fichero, con informe parcial).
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
            include_outside_source: false,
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
                include_outside_source: false,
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
            include_outside_source: false,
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

    fn request(paths: &[&str], dest: &Path, include_deleted: bool) -> ExfatExtractRequest {
        ExfatExtractRequest {
            paths: paths.iter().map(|p| (*p).to_string()).collect(),
            destination: dest.to_path_buf(),
            include_deleted,
            include_outside_source: false,
        }
    }

    /// `levels` niveles en los que `a` y `b` apuntan al mismo directorio hijo: sin ciclos, pero
    /// con 2^levels rutas.
    fn doubling_image(levels: usize) -> Vec<u8> {
        let mut b = ImageBuilder::new(Geometry::default());
        let mut base = String::new();
        for _ in 0..levels {
            b = b
                .with(Spec::dir(&format!("{base}/a")))
                .with(Spec::dir(&format!("{base}/b")));
            base.push_str("/a");
        }
        let mut img = b
            .with(Spec::file(&format!("{base}/f.txt"), b"hoja"))
            .build();
        let mut base = String::new();
        for _ in 0..levels {
            let c = img.files[&format!("{base}/a")].clusters[0];
            img.edit_set(&format!("{base}/b"), true, |s| {
                s[1][20..24].copy_from_slice(&c.to_le_bytes())
            });
            base.push_str("/a");
        }
        img.bytes
    }

    #[test]
    fn a_shared_directory_is_extracted_once() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source(doubling_image(8), tmp.path());
        let vol = exfat_open(&src, OpenMode::Strict).unwrap();
        let dest = tmp.path().join("s");
        let ctx = TaskContext::detached();
        let r = exfat_extract(&vol, &src, &request(&["/"], &dest, false), &ctx).unwrap();
        assert_eq!(r.directories, 8);
        assert_eq!(r.files.len(), 1);
        assert!(r
            .anomalies
            .iter()
            .any(|(_, a)| a.code() == "repeated_directory"));
    }

    /// Un directorio movido deja un conjunto borrado que apunta al mismo clúster: el vivo se
    /// extrae aunque el borrado aparezca antes, y conserva su nombre.
    #[test]
    fn a_deleted_reference_never_hides_the_live_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let mut img = ImageBuilder::new(Geometry::default())
            .with(Spec::dir("/viejo").deleted())
            .with(Spec::dir("/p"))
            .with(Spec::dir("/p/nuevo"))
            .with(Spec::file("/p/nuevo/f.txt", b"dentro"))
            .build();
        let c = img.files["/p/nuevo"].clusters[0];
        img.edit_set("/viejo", false, |s| {
            s[1][20..24].copy_from_slice(&c.to_le_bytes())
        });
        let src = source(img.bytes, tmp.path());
        let vol = exfat_open(&src, OpenMode::Strict).unwrap();
        let dest = tmp.path().join("s");
        let ctx = TaskContext::detached();
        let r = exfat_extract(&vol, &src, &request(&["/"], &dest, true), &ctx).unwrap();
        assert_eq!(
            std::fs::read(dest.join("p").join("nuevo").join("f.txt")).unwrap(),
            b"dentro"
        );
        assert!(!dest.join("viejo").exists());
        assert!(r
            .anomalies
            .iter()
            .any(|(p, a)| p == "/viejo" && a.code() == "repeated_directory"));
    }

    #[test]
    fn a_requested_file_honours_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source(image(), tmp.path());
        let vol = exfat_open(&src, OpenMode::Strict).unwrap();
        let dest = tmp.path().join("s");
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let r = exfat_extract(&vol, &src, &request(&["/d/frag.bin"], &dest, false), &ctx).unwrap();
        assert!(r.cancelled);
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    }

    /// Un fichero cuya mayor parte está más allá del final del origen no se escribe (saldría casi
    /// todo relleno, sin más límite que el tamaño declarado) y se informa como error.
    #[test]
    fn files_mostly_outside_the_source_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let img = ImageBuilder::new(Geometry::default())
            .with(Spec::file("/fuera.bin", &pattern_data(1, 40_960)))
            .with(Spec::file("/ceros.bin", &pattern_data(1, 40_960)).valid_length(0))
            .build();
        let cut = img.cluster_offset(img.files["/fuera.bin"].clusters[2]) as usize;
        let src = source(img.bytes[..cut].to_vec(), tmp.path());
        let vol = exfat_open(&src, OpenMode::Strict).unwrap();
        let dest = tmp.path().join("s");
        let ctx = TaskContext::detached();
        let r = exfat_extract(&vol, &src, &request(&["/"], &dest, false), &ctx).unwrap();
        assert_eq!(r.failed, 2, "{:?}", r.files);
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
        // Con petición expresa se escriben con sus tramos marcados.
        let mut req = request(&["/fuera.bin"], &dest, false);
        req.include_outside_source = true;
        let r = exfat_extract(&vol, &src, &req, &ctx).unwrap();
        assert_eq!((r.failed, r.untrusted_bytes), (0, 8 * 4096));
        assert!(!r.is_complete());
    }

    /// Cancelar a mitad de un fichero corta su copia en el trozo siguiente.
    #[test]
    fn cancelling_stops_the_copy_of_a_file() {
        struct CancelAfterFirst<'a>(&'a TaskContext, u64);
        impl Write for CancelAfterFirst<'_> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.cancel_for_tests();
                self.1 += buf.len() as u64;
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let img = ImageBuilder::new(Geometry::default())
            .with(Spec::file("/g.bin", &pattern_data(1, 3 << 20)))
            .build();
        let src = source(img.bytes, tmp.path());
        let vol = exfat_open(&src, OpenMode::Strict).unwrap();
        let Target::Entry(e) = vol.resolve("/g.bin", false).unwrap() else {
            panic!("raíz")
        };
        let ctx = TaskContext::detached();
        let mut w = Progress {
            inner: CancelAfterFirst(&ctx, 0),
            ctx: &ctx,
            done: 5,
        };
        let r = vol.content(&e).unwrap().copy_to(&mut w);
        assert!(matches!(r, Err(CopyError::Write(_))));
        assert_eq!(w.inner.1, 1 << 20);
        assert_eq!(ctx.done(), 5 + (1 << 20));
    }

    #[test]
    fn extraction_limits_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let src = source(image(), tmp.path());
        let vol = exfat_open(&src, OpenMode::Strict).unwrap();
        let ctx = TaskContext::detached();
        let run = |name: &str, limits: TreeOptions| {
            let req = request(&["/"], &tmp.path().join(name), false);
            extract_with_limits(&vol, &src, &req, &ctx, limits).unwrap()
        };
        let r = run("todo", TreeOptions::default());
        assert!(r.is_complete() && r.files.len() == 3, "{r:?}");
        let r = run(
            "elementos",
            TreeOptions {
                max_items: 3,
                ..Default::default()
            },
        );
        assert!(
            r.truncated && !r.is_complete() && r.files.len() == 1,
            "{r:?}"
        );
        let r = run(
            "fondo",
            TreeOptions {
                max_depth: 1,
                ..Default::default()
            },
        );
        assert!(r.truncated && r.files.len() == 1, "{r:?}");
    }
}
