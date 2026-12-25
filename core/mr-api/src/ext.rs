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
//! informan como omitidos. Las entradas cuyo inodo no se pudo leer tampoco se escriben (nunca un
//! fichero vacío con su nombre): van a [`ExtExtractSummary::unreadable`], y todo lo que pueda faltar
//! (directorios con bloques perdidos, recorridos o exámenes incompletos) queda en el resumen
//! ([`ExtExtractSummary::is_incomplete`]).
//!
//! Los errores del lector Ext se devuelven como [`ExtApiError`] sin añadir una variante a
//! [`ApiError`] (la ABI no tiene aún funciones Ext); en una tarea se convierten a [`ApiError`]
//! conservando el código en el mensaje.

use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_ext::{
    CopyError, CopyPolicy, CopyReport, DeletedScan, DirEntry, DirListing, EntryStatus, ExtError,
    ExtVolume, FileLayout, FileType, Observer, OpenOptions, Recoverability, Resolved, WalkSummary,
    ROOT_INO,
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
        match e {
            ExtError::Cancelled => ExtApiError::Api(ApiError::Cancelled),
            e => ExtApiError::Ext(e),
        }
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

/// Solo cancelación: el progreso de la extracción se mide en bytes escritos.
struct CancelOnly<'a>(&'a TaskContext);

impl Observer for CancelOnly<'_> {
    fn cancelled(&self) -> bool {
        self.0.is_cancelled()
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
    /// La disposición permite presentar el fichero como íntegro ([`FileLayout::is_complete`]: sin
    /// ningún problema en el inodo ni en su mapa, ni cifrado ni compresión).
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
    /// Entradas que no se escriben porque su inodo no se pudo leer o no es válido (de un
    /// directorio, falta también todo su contenido): ruta y motivo.
    pub unreadable: Vec<(String, String)>,
    /// Problemas de los directorios recorridos: ruta y descripción.
    pub directory_problems: Vec<(String, String)>,
    /// Directorios cuyo listado puede no ser completo o correcto.
    pub incomplete_directories: u64,
    /// Directorios encontrados más de una vez (no se siguen).
    pub cycles: u64,
    /// Algún recorrido llegó al límite de entradas o de profundidad.
    pub truncated: bool,
    /// La búsqueda de inodos borrados sin nombre llegó a su límite.
    pub orphans_truncated: bool,
    /// Inodos que esa búsqueda no pudo leer.
    pub unreadable_inodes: u64,
    /// Grupos sin descriptor utilizable en esa búsqueda.
    pub unusable_groups: Vec<u32>,
}

impl ExtExtractSummary {
    pub fn incomplete_files(&self) -> usize {
        self.files.iter().filter(|f| !f.is_complete()).count()
    }

    /// `true` si puede faltar algo que no está en `files` ni en `failed`: entradas ilegibles,
    /// directorios incompletos, recorridos truncados o examen de inodos incompleto.
    pub fn is_incomplete(&self) -> bool {
        !self.unreadable.is_empty()
            || self.incomplete_directories > 0
            || self.cycles > 0
            || self.truncated
            || self.orphans_truncated
            || self.unreadable_inodes > 0
            || !self.unusable_groups.is_empty()
    }

    fn add_walk(&mut self, w: WalkSummary) {
        self.truncated |= w.truncated;
        self.cycles += w.cycles as u64;
        for d in w.problems {
            self.incomplete_directories += u64::from(d.is_incomplete());
            for i in &d.issues {
                self.directory_problems
                    .push((d.path.clone(), i.to_string()));
            }
        }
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

/// Elemento planificado: nombre de destino (ya válido en Windows), posición en el plan de su
/// directorio (`None` = la carpeta de salida; nunca su nombre: puede haber varios directorios con
/// el mismo) y lo que se escribe.
struct Planned {
    source: String,
    parent: Option<usize>,
    name: String,
    kind: PlanKind,
}

enum PlanKind {
    Dir { deleted: bool },
    File { layout: FileLayout, deleted: bool },
    Skip(String),
    Unreadable(&'static str),
}

fn skip_reason(vol: &ExtVolume, e: &DirEntry, layout: &FileLayout) -> Option<String> {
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
    if e.is_deleted() && layout.recoverability == Some(Recoverability::None) {
        let why: Vec<String> = layout.issues.iter().map(|i| i.to_string()).collect();
        return Some(format!(
            "borrado sin datos recuperables ({})",
            if why.is_empty() {
                "ningún bloque libre".to_string()
            } else {
                why.join("; ")
            }
        ));
    }
    None
}

fn plan_entry(vol: &ExtVolume, e: &DirEntry, ctx: &TaskContext) -> ExtResult<PlanKind> {
    if e.is_unreadable() {
        return Ok(PlanKind::Unreadable(match (e.status, e.is_dir()) {
            (EntryStatus::Unavailable, true) => {
                "el inodo del directorio no se pudo leer: falta todo su contenido"
            }
            (EntryStatus::Unavailable, false) => "el inodo no se pudo leer",
            _ => "el inodo no tiene un tipo de fichero válido",
        }));
    }
    if e.is_dir() {
        return Ok(match e.status {
            EntryStatus::Live | EntryStatus::Deleted => PlanKind::Dir {
                deleted: e.is_deleted(),
            },
            s => PlanKind::Skip(format!("directorio borrado sin inodo ({})", s.code())),
        });
    }
    let layout = vol.entry_layout_with(e, &CancelOnly(ctx))?;
    if let Some(r) = skip_reason(vol, e, &layout) {
        return Ok(PlanKind::Skip(r));
    }
    Ok(PlanKind::File {
        layout,
        deleted: e.is_deleted(),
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
        let (start, base) = match &r.entry {
            None => (ROOT_INO, None),
            Some(e) => {
                let dir = e.is_dir();
                let kind = plan_entry(vol, e, ctx)?;
                let descend = matches!(kind, PlanKind::Dir { .. });
                plan.push(Planned {
                    source: if dir { trimmed.clone() } else { p.clone() },
                    parent: None,
                    name: dest_name(&e.name_units()).name,
                    kind,
                });
                if !descend {
                    continue;
                }
                (e.inode, Some(plan.len() - 1))
            }
        };
        // Cada elemento visitado añade exactamente uno al plan: el índice del recorrido más `first`
        // es su posición.
        let first = plan.len();
        let mut err: Option<ExtApiError> = None;
        let walked = vol.walk(start, &trimmed, req.include_deleted, &mut |it| {
            if ctx.is_cancelled() {
                return false;
            }
            match plan_entry(vol, &it.entry, ctx) {
                Ok(kind) => {
                    plan.push(Planned {
                        source: it.path.clone(),
                        parent: it.parent_index.map(|i| first + i).or(base),
                        name: dest_name(&it.entry.name_units()).name,
                        kind,
                    });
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
        summary.add_walk(w);
    }
    if req.orphans {
        let named: HashSet<u32> = {
            let mut s = HashSet::new();
            let w = vol
                .walk(ROOT_INO, "", true, &mut |it| {
                    if it.entry.is_deleted() {
                        s.insert(it.entry.inode);
                    }
                    !ctx.is_cancelled()
                })?
                .ok_or(ExtApiError::Api(ApiError::Cancelled))?;
            // Un recorrido incompleto deja sin nombre inodos que lo tienen: salen como huérfanos.
            summary.truncated |= w.truncated;
            s
        };
        let scan = vol
            .deleted_inodes(&CancelOnly(ctx))?
            .ok_or(ExtApiError::Api(ApiError::Cancelled))?;
        summary.orphans_truncated = scan.truncated;
        summary.unreadable_inodes = scan.unreadable_inodes;
        summary.unusable_groups = scan.unusable_groups;
        let mut folder = None;
        for d in scan.inodes {
            if named.contains(&d.ino) || d.inode.file_type() != FileType::Regular {
                continue;
            }
            let layout = vol.layout_with(&d.inode, true, &CancelOnly(ctx))?;
            let parent = *folder.get_or_insert_with(|| {
                plan.push(Planned {
                    source: format!("/{EXT_ORPHANS_FOLDER}"),
                    parent: None,
                    name: EXT_ORPHANS_FOLDER.to_string(),
                    kind: PlanKind::Dir { deleted: false },
                });
                plan.len() - 1
            });
            let kind = if layout.recoverability == Some(Recoverability::None) {
                PlanKind::Skip("inodo borrado sin datos recuperables".into())
            } else {
                PlanKind::File {
                    layout,
                    deleted: true,
                }
            };
            plan.push(Planned {
                source: format!("<inodo {}>", d.ino),
                parent: Some(parent),
                name: format!("inodo_{}", d.ino),
                kind,
            });
        }
    }
    let total: u64 = plan
        .iter()
        .map(|p| match &p.kind {
            PlanKind::File { layout, .. } => layout.size,
            _ => 0,
        })
        .fold(0, u64::saturating_add);
    ctx.set_total(total);
    ctx.set_done(0);
    if ctx.is_cancelled() {
        return Err(ApiError::Cancelled.into());
    }
    // Primero los directorios vivos (sus padres también lo son) y después los borrados: un borrado
    // con el mismo nombre nunca le quita el suyo a uno vivo ni mezcla su contenido.
    let mut dirs: Vec<Option<PathBuf>> = vec![None; plan.len()];
    let mut created: HashSet<String> = HashSet::new();
    let parent_of = |dirs: &[Option<PathBuf>], parent: Option<usize>| match parent {
        None => Some(root.canonical.clone()),
        Some(i) => dirs.get(i).cloned().flatten(),
    };
    for pass in [false, true] {
        for (i, item) in plan.iter().enumerate() {
            let PlanKind::Dir { deleted } = item.kind else {
                continue;
            };
            if deleted != pass {
                continue;
            }
            if ctx.is_cancelled() {
                return Err(ApiError::Cancelled.into());
            }
            // Sin directorio padre: ya se informó en `failed`.
            let Some(parent) = parent_of(&dirs, item.parent) else {
                continue;
            };
            match make_dir(&root, &parent, &item.name, deleted, &mut created) {
                Ok(p) => {
                    summary.directories += 1;
                    dirs[i] = Some(p);
                }
                Err(e) => summary.failed.push((item.source.clone(), e)),
            }
        }
    }
    for item in plan {
        if ctx.is_cancelled() {
            return Err(ApiError::Cancelled.into());
        }
        match item.kind {
            PlanKind::Dir { .. } => {}
            PlanKind::Skip(why) => summary.skipped.push((item.source, why)),
            PlanKind::Unreadable(why) => summary.unreadable.push((item.source, why.into())),
            PlanKind::File { layout, deleted } => {
                let Some(parent) = parent_of(&dirs, item.parent) else {
                    summary
                        .failed
                        .push((item.source, "no se pudo crear su directorio".into()));
                    continue;
                };
                match write_file(
                    src, vol, &parent, &item.name, &layout, deleted, req.policy, ctx,
                ) {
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

/// Crea `parent/name` (o reutiliza un directorio que ya estaba en el destino). Si existe un fichero
/// con ese nombre o esta extracción ya creó ese directorio para otra entrada (`created`), usa un
/// sufijo de conflicto; un directorio borrado nunca reutiliza el nombre sin sufijo.
fn make_dir(
    root: &mr_recover::dest::Root,
    parent: &Path,
    name: &str,
    deleted: bool,
    created: &mut HashSet<String>,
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
        // Sin distinguir mayúsculas; donde sí se distinguen, `exists` ya separa los nombres.
        let key = p.to_string_lossy().to_lowercase();
        if p.exists() && ((n == 0 && deleted) || created.contains(&key)) {
            continue;
        }
        std::fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        mr_recover::dest::check_contained(root, &p)?;
        created.insert(key);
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
    // Reserva el tamaño antes de escribir: si no cabe en el destino (p. ej. por un `i_size` dañado)
    // falla ya, en vez de llenarlo de ceros (NTFS asigna los clústeres al fijar el tamaño).
    if let Some(f) = &file.writer {
        f.get_ref()
            .set_len(layout.size)
            .map_err(|e| ApiError::Io(IoError::Io(e)))?;
    }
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

    /// Un directorio vivo y uno borrado con el mismo nombre no mezclan su contenido.
    #[test]
    fn live_and_deleted_directories_with_the_same_name_stay_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = Builder::new(Options::ext2());
        let root = b.root();
        let old = b.mkdir(root, "docs");
        b.file(old, "viejo.txt", &content(1, 1500));
        let new = b.mkdir(root, "docs");
        b.file(new, "nuevo.txt", &content(2, 1500));
        // `delete` borra la primera entrada viva con ese nombre: la antigua.
        b.delete(old, "viejo.txt", false);
        b.delete(root, "docs", false);
        let p = tmp.path().join("v.img");
        std::fs::write(&p, b.finish()).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = ext_open(&src, OpenOptions::default()).unwrap();
        let out = tmp.path().join("salida");
        let s = ext_extract(
            &src,
            &vol,
            &out,
            &ExtExtractRequest {
                include_deleted: true,
                ..ExtExtractRequest::default()
            },
            &TaskContext::detached(),
        )
        .unwrap();
        let of = |n: &str| {
            let f = s.files.iter().find(|f| f.source.ends_with(n)).unwrap();
            let d = f.dest.parent().unwrap().file_name().unwrap();
            (f.deleted, d.to_string_lossy().into_owned())
        };
        let (live, dead) = (of("nuevo.txt"), of("viejo.txt"));
        assert!(!live.0 && dead.0);
        assert_ne!(live.1, dead.1);
        // El vivo conserva su nombre aunque el borrado esté antes en el directorio.
        assert_eq!(live.1, "docs");
        assert_eq!(dead.1, "docs (borrado)");
    }

    /// Un tamaño que no cabe en el destino falla antes de escribir y no detiene la extracción.
    #[cfg(windows)]
    #[test]
    fn a_file_larger_than_the_destination_fails_before_writing() {
        use mr_fs_ext::testvol::{inode_offset, put32};
        let tmp = tempfile::tempdir().unwrap();
        let mut b = Builder::new(Options {
            metadata_csum: false,
            ..Options::ext4()
        });
        let root = b.root();
        let ino = b.file(root, "a", &content(1, 1000));
        b.file(root, "b", &content(2, 1000));
        let mut img = b.finish();
        let at = inode_offset(&img, ino);
        put32(&mut img, at + 0x6C, 0x800); // 8 TiB
        let p = tmp.path().join("v.img");
        std::fs::write(&p, img).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = Arc::new(ext_open(&src, OpenOptions::default()).unwrap());
        let out = tmp.path().join("salida");
        let t =
            start_ext_extract_task(src, vol, out.clone(), ExtExtractRequest::default()).unwrap();
        for _ in 0..200 {
            if t.state() != TaskState::Running {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if t.state() == TaskState::Running {
            t.cancel();
            let _ = t.wait();
            panic!("la extracción sigue escribiendo");
        }
        let s = t.wait().unwrap();
        assert_eq!(s.failed.len(), 1, "{:?}", s.failed);
        assert_eq!(s.failed[0].0, "/a");
        assert!(!out.join("a").exists());
        assert_eq!(std::fs::read(out.join("b")).unwrap(), content(2, 1000));
    }
}
