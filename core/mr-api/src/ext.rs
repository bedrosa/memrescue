//! Volúmenes Ext2/3/4 (#92, `mr_fs_ext`): apertura, listado, rutas, búsqueda de inodos borrados
//! como tarea y **extracción** de ficheros vivos y borrados a una carpeta.
//!
//! La extracción solo escribe en una carpeta validada con la misma regla que la recuperación
//! (`mr_recover::dest::prepare_root` con [`ApiSink`]: nunca el origen, uno de sus segmentos o
//! ficheros externos, ni dentro de ellos, ni un dispositivo) y cada fichero con
//! [`crate::create_output`] (`check_output_path`, temporal en el mismo directorio y publicación
//! sin sustituir). Los tramos no fiables se escriben con el patrón de relleno (y los posiblemente
//! sobrescritos también, salvo petición explícita) y se informan por fichero. Los enlaces
//! simbólicos, los ficheros especiales y los borrados sin nada recuperable no se escriben: se
//! informan como omitidos.
//!
//! Los errores del lector Ext se devuelven como [`ExtApiError`] sin añadir una variante a
//! [`ApiError`] (la ABI no tiene aún funciones Ext); en una tarea se convierten a [`ApiError`]
//! conservando el código en el mensaje.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_ext::{
    CopyError, CopyPolicy, CopyReport, DeletedScan, DirEntry, DirListing, EntryStatus, ExtError,
    ExtVolume, FileLayout, FileType, Observer, OpenOptions, Recoverability, Resolved, ROOT_INO,
};
use mr_io::{BlockDevice, IoError};
use mr_recover::names::{conflict_suffix, dest_name, with_suffix};

use crate::recover::ApiSink;
use crate::task::{Task, TaskContext};
use crate::{create_output, ApiError, Source};

/// Carpeta de los inodos borrados sin nombre en una extracción.
pub const EXT_ORPHANS_FOLDER: &str = "[Inodos borrados sin nombre]";

/// Error de una operación Ext: del lector o de la API (salida, cancelación...).
#[derive(Debug)]
pub enum ExtApiError {
    Ext(ExtError),
    Api(ApiError),
}

impl fmt::Display for ExtApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtApiError::Ext(e) => e.fmt(f),
            ExtApiError::Api(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ExtApiError {}

impl From<ExtError> for ExtApiError {
    fn from(e: ExtError) -> Self {
        ExtApiError::Ext(e)
    }
}

impl From<ApiError> for ExtApiError {
    fn from(e: ApiError) -> Self {
        ExtApiError::Api(e)
    }
}

impl From<IoError> for ExtApiError {
    fn from(e: IoError) -> Self {
        ExtApiError::Api(ApiError::Io(e))
    }
}

impl From<ExtApiError> for ApiError {
    /// Conversión para las tareas: los errores de E/S siguen siendo de E/S; los del lector Ext
    /// pasan a `InvalidArgument` con su código estable en el mensaje.
    fn from(e: ExtApiError) -> Self {
        match e {
            ExtApiError::Api(a) => a,
            ExtApiError::Ext(ExtError::Io(io)) => ApiError::Io(io),
            ExtApiError::Ext(x) => ApiError::InvalidArgument(format!("Ext ({}): {x}", x.code())),
        }
    }
}

impl ExtApiError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            ExtApiError::Ext(x) => x.code(),
            ExtApiError::Api(ApiError::Cancelled) => "cancelled",
            ExtApiError::Api(ApiError::OutputExists(_)) => "output_exists",
            ExtApiError::Api(ApiError::OutputNotVerifiable { .. }) => "output_not_verifiable",
            ExtApiError::Api(ApiError::InvalidArgument(_)) => "invalid_argument",
            ExtApiError::Api(_) => "io",
        }
    }
}

pub type ExtResult<T> = std::result::Result<T, ExtApiError>;

/// Abre el volumen Ext que empieza en el primer byte de `src` (imagen sin tabla, partición o
/// volumen encontrado). Solo lectura; superbloque estricto salvo que `opts` pida el tolerante.
pub fn ext_open(src: &Source, opts: OpenOptions) -> ExtResult<ExtVolume> {
    let dev: Arc<dyn BlockDevice> = Arc::clone(src) as Arc<dyn BlockDevice>;
    Ok(ExtVolume::open(dev, opts)?)
}

/// Lista el directorio del inodo `ino` (entradas vivas y borradas, con sus problemas).
pub fn ext_list_dir(vol: &ExtVolume, ino: u32) -> ExtResult<DirListing> {
    Ok(vol.list_dir(ino)?)
}

/// Resuelve una ruta absoluta entre las entradas vivas.
pub fn ext_resolve(vol: &ExtVolume, path: &str) -> ExtResult<Resolved> {
    Ok(vol.resolve(path)?)
}

struct Obs<'a>(&'a TaskContext);

impl Observer for Obs<'_> {
    fn cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    fn progress(&self, done: u64, total: u64) {
        self.0.set_total(total);
        self.0.set_done(done);
    }
}

/// Busca los inodos borrados en las tablas de inodos (progreso por grupos). Al cancelar,
/// [`ApiError::Cancelled`].
pub fn ext_deleted_inodes(vol: &ExtVolume, ctx: &TaskContext) -> ExtResult<DeletedScan> {
    vol.deleted_inodes(&Obs(ctx))?
        .ok_or(ExtApiError::Api(ApiError::Cancelled))
}

/// Lanza [`ext_deleted_inodes`] en segundo plano.
pub fn start_ext_deleted_task(vol: Arc<ExtVolume>) -> crate::Result<Arc<Task<DeletedScan>>> {
    Task::spawn(move |ctx| ext_deleted_inodes(&vol, ctx).map_err(ApiError::from))
}

/// Qué se extrae y cómo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtExtractRequest {
    /// Rutas absolutas de entradas vivas (ficheros o directorios); vacía = la raíz.
    pub paths: Vec<String>,
    /// Incluir entradas borradas (y el contenido de los directorios borrados).
    pub include_deleted: bool,
    /// Incluir los inodos borrados sin nombre en [`EXT_ORPHANS_FOLDER`].
    pub orphans: bool,
    pub policy: CopyPolicy,
}

/// Un fichero escrito.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtExtractedFile {
    /// Ruta en el volumen (o `<inodo N>` para un inodo sin nombre).
    pub source: String,
    pub inode: u32,
    pub dest: PathBuf,
    pub size: u64,
    pub deleted: bool,
    pub recoverability: Option<Recoverability>,
    pub report: CopyReport,
    /// Problemas de la disposición (códigos).
    pub issues: Vec<String>,
    /// La disposición permite presentar el fichero como íntegro (sin cifrado ni compresión).
    pub layout_complete: bool,
}

impl ExtExtractedFile {
    /// `true` si todos sus bytes son datos fiables.
    pub fn is_complete(&self) -> bool {
        self.report.untrusted_bytes() == 0 && self.layout_complete
    }
}

/// Resultado de una extracción.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtExtractSummary {
    pub root: PathBuf,
    pub files: Vec<ExtExtractedFile>,
    pub directories: u64,
    /// Entradas que no se pudieron escribir: ruta en el volumen y motivo.
    pub failed: Vec<(String, String)>,
    /// Entradas que no se escriben a propósito (enlaces, especiales, borrados sin datos).
    pub skipped: Vec<(String, String)>,
    /// Problemas de los directorios recorridos: ruta y descripción.
    pub directory_problems: Vec<(String, String)>,
}

impl ExtExtractSummary {
    pub fn incomplete_files(&self) -> usize {
        self.files.iter().filter(|f| !f.is_complete()).count()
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

/// Elemento planificado: ruta relativa (componentes ya válidos en Windows) y lo que se escribe.
struct Planned {
    source: String,
    rel: Vec<String>,
    kind: PlanKind,
}

enum PlanKind {
    Dir { deleted: bool },
    File { layout: FileLayout, deleted: bool },
    Skip(String),
}

fn skip_reason(vol: &ExtVolume, e: &DirEntry, layout: Option<&FileLayout>) -> Option<String> {
    match e.file_type() {
        FileType::Regular | FileType::Directory => {}
        FileType::Symlink => {
            let t = vol
                .symlink_target(e)
                .ok()
                .flatten()
                .map(|t| String::from_utf8_lossy(&t).into_owned());
            return Some(match t {
                Some(t) => format!("enlace simbólico a «{t}» (no se crea)"),
                None => "enlace simbólico (no se crea)".to_string(),
            });
        }
        t => return Some(format!("fichero especial ({}) sin datos", t.code())),
    }
    if e.is_deleted() && !e.is_dir() {
        if let Some(l) = layout {
            if l.recoverability == Some(Recoverability::None) {
                let why: Vec<String> = l.issues.iter().map(|i| i.to_string()).collect();
                return Some(format!(
                    "borrado sin datos recuperables ({})",
                    if why.is_empty() {
                        "ningún bloque libre".to_string()
                    } else {
                        why.join("; ")
                    }
                ));
            }
        }
    }
    None
}

fn plan_entry(
    vol: &ExtVolume,
    source: String,
    rel: Vec<String>,
    e: &DirEntry,
) -> ExtResult<Planned> {
    if e.is_dir() {
        if matches!(e.status, EntryStatus::Live | EntryStatus::Deleted) {
            return Ok(Planned {
                source,
                rel,
                kind: PlanKind::Dir {
                    deleted: e.is_deleted(),
                },
            });
        }
        return Ok(Planned {
            source,
            rel,
            kind: PlanKind::Skip(format!(
                "directorio borrado sin inodo ({})",
                e.status.code()
            )),
        });
    }
    let layout = if e.file_type() == FileType::Regular || e.file_type() == FileType::Unknown {
        Some(vol.entry_layout(e)?)
    } else {
        None
    };
    if let Some(r) = skip_reason(vol, e, layout.as_ref()) {
        return Ok(Planned {
            source,
            rel,
            kind: PlanKind::Skip(r),
        });
    }
    let layout = match layout {
        Some(l) => l,
        None => vol.entry_layout(e)?,
    };
    Ok(Planned {
        source,
        rel,
        kind: PlanKind::File {
            layout,
            deleted: e.is_deleted(),
        },
    })
}

/// Extrae a la carpeta `dest` (que se crea si no existe) las entradas pedidas, conservando la
/// estructura de directorios por debajo de cada ruta. Los nombres no válidos en Windows (y los
/// bytes que no son UTF-8) se escapan (`mr_recover::names`) y los repetidos reciben ` (2)` o
/// ` (borrado)`; nunca se sustituye un fichero existente. Progreso en bytes; al cancelar,
/// [`ApiError::Cancelled`] (el fichero en curso no queda con su nombre final).
pub fn ext_extract(
    src: &Source,
    vol: &ExtVolume,
    dest: &Path,
    req: &ExtExtractRequest,
    ctx: &TaskContext,
) -> ExtResult<ExtExtractSummary> {
    let sink = ApiSink::new(src);
    let root = mr_recover::dest::prepare_root(dest, &sink)
        .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
    let mut summary = ExtExtractSummary {
        root: root.canonical.clone(),
        ..ExtExtractSummary::default()
    };
    let paths = if req.paths.is_empty() {
        vec!["/".to_string()]
    } else {
        req.paths.clone()
    };
    let mut plan: Vec<Planned> = Vec::new();
    for p in &paths {
        let r = vol.resolve(p)?;
        let trimmed = p.trim_end_matches('/').to_string();
        let (start, base_rel) = match &r.entry {
            None => (ROOT_INO, Vec::new()),
            Some(e) if e.is_dir() => {
                let name = dest_name(&e.name_units()).name;
                plan.push(plan_entry(vol, trimmed.clone(), vec![name.clone()], e)?);
                (e.inode, vec![name])
            }
            Some(e) => {
                let name = dest_name(&e.name_units()).name;
                plan.push(plan_entry(vol, p.clone(), vec![name], e)?);
                continue;
            }
        };
        let mut rels: Vec<Option<Vec<String>>> = Vec::new();
        let mut err: Option<ExtApiError> = None;
        let walked = vol.walk(start, &trimmed, req.include_deleted, &mut |it| {
            if ctx.is_cancelled() {
                return false;
            }
            let mut rel = match it.parent_index {
                Some(i) => rels.get(i).cloned().flatten().unwrap_or_default(),
                None => base_rel.clone(),
            };
            rel.push(dest_name(&it.entry.name_units()).name);
            rels.push(it.entry.is_dir().then(|| rel.clone()));
            match plan_entry(vol, it.path.clone(), rel, &it.entry) {
                Ok(pl) => {
                    plan.push(pl);
                    true
                }
                Err(e) => {
                    err = Some(e);
                    false
                }
            }
        })?;
        if let Some(e) = err {
            return Err(e);
        }
        let Some(w) = walked else {
            return Err(ApiError::Cancelled.into());
        };
        for d in w.problems {
            for i in &d.issues {
                summary
                    .directory_problems
                    .push((d.path.clone(), i.to_string()));
            }
        }
    }
    if req.orphans {
        let named: HashSet<u32> = {
            let mut s = HashSet::new();
            vol.walk(ROOT_INO, "", true, &mut |it| {
                if it.entry.is_deleted() {
                    s.insert(it.entry.inode);
                }
                !ctx.is_cancelled()
            })?
            .ok_or(ExtApiError::Api(ApiError::Cancelled))?;
            s
        };
        let scan = vol
            .deleted_inodes(&mr_fs_ext::NoObserver)?
            .ok_or(ExtApiError::Api(ApiError::Cancelled))?;
        let mut folder_added = false;
        for d in scan.inodes {
            if named.contains(&d.ino) || d.inode.file_type() != FileType::Regular {
                continue;
            }
            let layout = vol.layout(&d.inode, true)?;
            if !folder_added {
                plan.push(Planned {
                    source: format!("/{EXT_ORPHANS_FOLDER}"),
                    rel: vec![EXT_ORPHANS_FOLDER.to_string()],
                    kind: PlanKind::Dir { deleted: false },
                });
                folder_added = true;
            }
            let source = format!("<inodo {}>", d.ino);
            let rel = vec![EXT_ORPHANS_FOLDER.to_string(), format!("inodo_{}", d.ino)];
            if layout.recoverability == Some(Recoverability::None) {
                plan.push(Planned {
                    source,
                    rel,
                    kind: PlanKind::Skip("inodo borrado sin datos recuperables".into()),
                });
            } else {
                plan.push(Planned {
                    source,
                    rel,
                    kind: PlanKind::File {
                        layout,
                        deleted: true,
                    },
                });
            }
        }
    }
    let total: u64 = plan
        .iter()
        .map(|p| match &p.kind {
            PlanKind::File { layout, .. } => layout.size,
            _ => 0,
        })
        .sum();
    ctx.set_total(total);
    ctx.set_done(0);
    if ctx.is_cancelled() {
        return Err(ApiError::Cancelled.into());
    }
    let mut dir_map: HashMap<Vec<String>, PathBuf> = HashMap::new();
    dir_map.insert(Vec::new(), root.canonical.clone());
    for item in plan {
        if ctx.is_cancelled() {
            return Err(ApiError::Cancelled.into());
        }
        let parent_rel = &item.rel[..item.rel.len() - 1];
        let Some(parent) = dir_map.get(parent_rel).cloned() else {
            continue;
        };
        let name = item.rel.last().cloned().unwrap_or_default();
        match item.kind {
            PlanKind::Skip(why) => summary.skipped.push((item.source, why)),
            PlanKind::Dir { deleted } => match make_dir(&root, &parent, &name, deleted) {
                Ok(p) => {
                    summary.directories += 1;
                    dir_map.insert(item.rel.clone(), p);
                }
                Err(e) => summary.failed.push((item.source, e)),
            },
            PlanKind::File { layout, deleted } => {
                match write_file(src, vol, &parent, &name, &layout, deleted, req.policy, ctx) {
                    Ok((dest, report)) => summary.files.push(ExtExtractedFile {
                        source: item.source,
                        inode: layout.ino,
                        dest,
                        size: layout.size,
                        deleted,
                        recoverability: layout.recoverability,
                        report,
                        issues: layout.issues.iter().map(|i| i.code().to_string()).collect(),
                        layout_complete: layout.is_complete(),
                    }),
                    Err(ExtApiError::Api(ApiError::Cancelled)) => {
                        return Err(ApiError::Cancelled.into())
                    }
                    Err(e) => summary.failed.push((item.source, e.to_string())),
                }
            }
        }
    }
    Ok(summary)
}

/// Crea (o reutiliza si ya es un directorio creado por esta extracción) `parent/name`; si existe
/// un fichero con ese nombre, usa un sufijo de conflicto.
fn make_dir(
    root: &mr_recover::dest::Root,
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
            continue;
        }
        std::fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        mr_recover::dest::check_contained(root, &p)?;
        return Ok(p);
    }
    Err(format!("demasiados conflictos de nombre para {name}"))
}

#[allow(clippy::too_many_arguments)]
fn write_file(
    src: &Source,
    vol: &ExtVolume,
    parent: &Path,
    name: &str,
    layout: &FileLayout,
    deleted: bool,
    policy: CopyPolicy,
    ctx: &TaskContext,
) -> ExtResult<(PathBuf, CopyReport)> {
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
    let report = match vol.copy(layout, policy, &mut w) {
        Ok(r) => r,
        Err(CopyError::Ext(e)) => return Err(e.into()),
        Err(CopyError::Write(_)) if ctx.is_cancelled() => return Err(ApiError::Cancelled.into()),
        Err(CopyError::Write(e)) => return Err(ApiError::Io(IoError::Io(e)).into()),
    };
    let dest = w.inner.commit()?;
    Ok((dest, report))
}

/// Lanza [`ext_extract`] en segundo plano (progreso en bytes, cancelable).
pub fn start_ext_extract_task(
    src: Source,
    vol: Arc<ExtVolume>,
    dest: PathBuf,
    req: ExtExtractRequest,
) -> crate::Result<Arc<Task<ExtExtractSummary>>> {
    Task::spawn(move |ctx| ext_extract(&src, &vol, &dest, &req, ctx).map_err(ApiError::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_fs_ext::testvol::{content, Builder, Options};
    use mr_fs_ext::RangeState;

    fn volume(dir: &Path) -> (Source, Arc<ExtVolume>) {
        let mut b = Builder::new(Options::ext4());
        let root = b.root();
        b.file(root, "Léeme.txt", &content(1, 1000));
        let d = b.mkdir(root, "Documentos");
        b.file(d, "informe.doc", &content(2, 9000));
        b.file(d, "viejo.bin", &content(3, 5000));
        b.file(root, "huérfano.bin", &content(5, 3000));
        b.file(root, "Léeme.txt.tmp", &content(4, 50));
        b.symlink(root, "enlace", "Documentos/informe.doc");
        b.delete(d, "viejo.bin", false);
        b.delete(root, "Léeme.txt.tmp", true);
        let p = dir.join("ext4.img");
        std::fs::write(&p, b.finish()).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = Arc::new(ext_open(&src, OpenOptions::default()).unwrap());
        (src, vol)
    }

    #[test]
    fn extracts_live_and_deleted_files_to_a_validated_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol) = volume(tmp.path());
        let out = tmp.path().join("salida");
        let t = start_ext_extract_task(
            Arc::clone(&src),
            Arc::clone(&vol),
            out.clone(),
            ExtExtractRequest {
                include_deleted: true,
                ..ExtExtractRequest::default()
            },
        )
        .unwrap();
        let s = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(s.files.len(), 4, "{:?}", s.files);
        assert_eq!(s.directories, 1);
        assert_eq!(
            std::fs::read(out.join("Léeme.txt")).unwrap(),
            content(1, 1000)
        );
        assert_eq!(
            std::fs::read(out.join("Documentos").join("informe.doc")).unwrap(),
            content(2, 9000)
        );
        let viejo = s
            .files
            .iter()
            .find(|f| f.source.ends_with("viejo.bin"))
            .unwrap();
        assert!(viejo.deleted);
        assert_eq!(viejo.recoverability, Some(Recoverability::Full));
        assert_eq!(viejo.report.count(RangeState::Data), 5000);
        assert_eq!(std::fs::read(&viejo.dest).unwrap(), content(3, 5000));
        // Omitidos: el enlace y el borrado sin mapa ni tamaño.
        let skipped: Vec<&str> = s.skipped.iter().map(|(p, _)| p.as_str()).collect();
        assert!(skipped.contains(&"/enlace"), "{skipped:?}");
        assert!(skipped.contains(&"/Léeme.txt.tmp"), "{skipped:?}");
        assert!(!out.join("Léeme.txt.tmp").exists());
        assert_eq!(t.progress().0, t.progress().1);
        // Una sola ruta; repetir no sustituye.
        let out2 = tmp.path().join("solo");
        for expect in ["informe.doc", "informe (2).doc"] {
            let s = ext_extract(
                &src,
                &vol,
                &out2,
                &ExtExtractRequest {
                    paths: vec!["/Documentos/informe.doc".into()],
                    ..ExtExtractRequest::default()
                },
                &TaskContext::detached(),
            )
            .unwrap();
            assert!(s.files[0].dest.ends_with(expect));
        }
    }

    #[test]
    fn orphans_destination_rules_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = Builder::new(Options::ext2());
        let root = b.root();
        b.file(root, "sin nombre.bin", &content(9, 4000));
        b.delete(root, "sin nombre.bin", false);
        b.drop_deleted_entry(root, "sin nombre.bin");
        let p = tmp.path().join("ext2.img");
        std::fs::write(&p, b.finish()).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = ext_open(&src, OpenOptions::default()).unwrap();
        let scan = ext_deleted_inodes(&vol, &TaskContext::detached()).unwrap();
        assert_eq!(scan.inodes.len(), 1);
        let out = tmp.path().join("huérfanos");
        let s = ext_extract(
            &src,
            &vol,
            &out,
            &ExtExtractRequest {
                orphans: true,
                ..ExtExtractRequest::default()
            },
            &TaskContext::detached(),
        )
        .unwrap();
        assert_eq!(s.files.len(), 1, "{:?}", s.files);
        let f = &s.files[0];
        assert_eq!(f.source, format!("<inodo {}>", scan.inodes[0].ino));
        assert_eq!(f.recoverability, Some(Recoverability::Full));
        assert_eq!(
            std::fs::read(
                out.join(EXT_ORPHANS_FOLDER)
                    .join(format!("inodo_{}", scan.inodes[0].ino))
            )
            .unwrap(),
            content(9, 4000)
        );
        for bad in [p.clone(), p.join("dentro")] {
            let e = ext_extract(
                &src,
                &vol,
                &bad,
                &ExtExtractRequest::default(),
                &TaskContext::detached(),
            )
            .unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{bad:?}: {e}");
        }
        assert!(matches!(
            ext_resolve(&vol, "/nada"),
            Err(ExtApiError::Ext(ExtError::NotFound { .. }))
        ));
        let a: ApiError = ExtApiError::Ext(ExtError::NotFound {
            path: "/x".into(),
            component: "x".into(),
        })
        .into();
        assert!(a.to_string().contains("not_found"));
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let e = ext_extract(
            &src,
            &vol,
            &tmp.path().join("cancelada"),
            &ExtExtractRequest::default(),
            &ctx,
        )
        .unwrap_err();
        assert_eq!(e.code(), "cancelled");
        assert!(ext_deleted_inodes(&vol, &ctx).is_err());
        let t = start_ext_deleted_task(Arc::new(vol)).unwrap();
        assert_eq!(t.wait().unwrap().inodes.len(), 1);
    }

    #[test]
    fn unnamed_deleted_inodes_go_to_their_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol) = volume(tmp.path());
        // En `volume` todos los borrados tienen nombre: ningún huérfano.
        let s = ext_extract(
            &src,
            &vol,
            &tmp.path().join("o"),
            &ExtExtractRequest {
                orphans: true,
                ..ExtExtractRequest::default()
            },
            &TaskContext::detached(),
        )
        .unwrap();
        assert!(s.files.iter().all(|f| !f.deleted));
        let l = ext_list_dir(&vol, ROOT_INO).unwrap();
        assert_eq!(l.live().count(), 4);
    }
}
