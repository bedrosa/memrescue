//! Volúmenes HFS+ y HFSX (#93, `mr_fs_hfsplus`): apertura, listado, rutas, búsqueda de borrados
//! como tarea y **extracción** de ficheros vivos y borrados a una carpeta.
//!
//! La extracción solo escribe en una carpeta validada con la misma regla que la recuperación
//! (`mr_recover::dest::prepare_root` con [`ApiSink`]: nunca el origen, uno de sus segmentos o
//! ficheros externos, ni dentro de ellos, ni un dispositivo) y cada fichero con
//! [`crate::create_output`] (`check_output_path`, temporal en el mismo directorio y publicación
//! sin sustituir). Los tramos no fiables se escriben con el patrón de relleno (y los
//! posiblemente sobrescritos también, salvo petición explícita) y se informan por fichero. El
//! fork de recursos se escribe como fichero hermano `nombre.rsrc`; los enlaces simbólicos no se
//! crean: se informan con su destino.
//!
//! Una entrada cuyo contenido no se conoce (enlace duro sin su nodo indirecto, comprimido sin
//! atributo decmpfs legible) **no** se escribe como fichero vacío: va a
//! [`HfsExtractSummary::failed`]. De un comprimido que no se pudo descomprimir entero se escribe
//! además el fork de recursos en crudo, que tiene los datos comprimidos.
//!
//! Los errores del lector se devuelven como [`HfsApiError`] sin añadir una variante a
//! [`ApiError`] (la ABI no tiene aún funciones HFS+); en una tarea se convierten a [`ApiError`]
//! conservando el código en el mensaje.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_hfsplus::{
    CatalogEntry, Content, CopyError, CopyPolicy, CopyReport, DeletedScan, DirListing, ForkKind,
    HfsError, HfsVolume, LinkKind, OpenOptions, Recoverability, Resolved, ScanObserver, ROOT_ID,
};
use mr_io::{BlockDevice, IoError};
use mr_recover::names::{conflict_suffix, dest_name, with_suffix};

use crate::recover::ApiSink;
use crate::task::{Task, TaskContext};
use crate::{create_output, ApiError, Source};

/// Error de una operación HFS+: del lector o de la API (salida, cancelación...).
#[derive(Debug)]
pub enum HfsApiError {
    Hfs(HfsError),
    Api(ApiError),
}

impl fmt::Display for HfsApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HfsApiError::Hfs(e) => e.fmt(f),
            HfsApiError::Api(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for HfsApiError {}

impl From<HfsError> for HfsApiError {
    fn from(e: HfsError) -> Self {
        HfsApiError::Hfs(e)
    }
}

impl From<ApiError> for HfsApiError {
    fn from(e: ApiError) -> Self {
        HfsApiError::Api(e)
    }
}

impl From<HfsApiError> for ApiError {
    /// Conversión para las tareas: los errores de E/S siguen siendo de E/S; los del lector pasan a
    /// `InvalidArgument` con su código estable en el mensaje.
    fn from(e: HfsApiError) -> Self {
        match e {
            HfsApiError::Api(a) => a,
            HfsApiError::Hfs(HfsError::Io(io)) => ApiError::Io(io),
            HfsApiError::Hfs(f) => ApiError::InvalidArgument(format!("HFS+ ({}): {f}", f.code())),
        }
    }
}

impl HfsApiError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            HfsApiError::Hfs(f) => f.code(),
            HfsApiError::Api(ApiError::Cancelled) => "cancelled",
            HfsApiError::Api(ApiError::OutputExists(_)) => "output_exists",
            HfsApiError::Api(ApiError::OutputNotVerifiable { .. }) => "output_not_verifiable",
            HfsApiError::Api(ApiError::InvalidArgument(_)) => "invalid_argument",
            HfsApiError::Api(_) => "io",
        }
    }
}

pub type HfsResult<T> = std::result::Result<T, HfsApiError>;

/// Abre el volumen HFS+/HFSX que empieza en el primer byte de `src` (imagen sin tabla, partición
/// o volumen encontrado; también dentro de un envoltorio HFS). Solo lectura; cabecera y árboles
/// estrictos salvo que `opts` pida el modo tolerante.
pub fn hfs_open(src: &Source, opts: OpenOptions) -> HfsResult<HfsVolume> {
    let dev: Arc<dyn BlockDevice> = Arc::clone(src) as Arc<dyn BlockDevice>;
    Ok(HfsVolume::open(dev, opts)?)
}

/// Lista un directorio (CNID) con o sin borrados.
pub fn hfs_list_dir(vol: &HfsVolume, dir: u32, include_deleted: bool) -> HfsResult<DirListing> {
    Ok(vol.list_dir(dir, include_deleted)?)
}

/// Resuelve una ruta absoluta entre las entradas vivas.
pub fn hfs_resolve(vol: &HfsVolume, path: &str) -> HfsResult<Resolved> {
    Ok(vol.resolve(path)?)
}

struct ScanCtx<'a>(&'a TaskContext);

impl ScanObserver for ScanCtx<'_> {
    fn cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    fn progress(&self, done: u64, total: u64) {
        self.0.set_total(total);
        self.0.set_done(done);
    }
}

/// Busca los registros borrados del catálogo (progreso en nodos). Al cancelar,
/// [`ApiError::Cancelled`].
pub fn hfs_deleted(vol: &HfsVolume, ctx: &TaskContext) -> HfsResult<Arc<DeletedScan>> {
    vol.deleted(&ScanCtx(ctx))?
        .ok_or(HfsApiError::Api(ApiError::Cancelled))
}

/// Lanza [`hfs_deleted`] en segundo plano.
pub fn start_hfs_deleted_task(vol: Arc<HfsVolume>) -> crate::Result<Arc<Task<Arc<DeletedScan>>>> {
    Task::spawn(move |ctx| hfs_deleted(&vol, ctx).map_err(ApiError::from))
}

/// Qué se extrae y cómo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfsExtractRequest {
    /// Rutas absolutas de entradas vivas (ficheros o directorios); vacía = la raíz.
    pub paths: Vec<String>,
    /// Incluir entradas borradas (y, desde la raíz, la carpeta sintética de los borrados sin
    /// carpeta).
    pub include_deleted: bool,
    /// Escribir el fork de recursos como `nombre.rsrc` (por defecto, sí).
    pub resource_forks: bool,
    pub policy: CopyPolicy,
}

impl Default for HfsExtractRequest {
    fn default() -> Self {
        HfsExtractRequest {
            paths: Vec::new(),
            include_deleted: false,
            resource_forks: true,
            policy: CopyPolicy::default(),
        }
    }
}

/// Un fichero escrito.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedFile {
    /// Ruta en el volumen.
    pub source: String,
    pub fork: ForkKind,
    pub dest: PathBuf,
    pub size: u64,
    pub deleted: bool,
    pub compressed: bool,
    pub recoverability: Option<Recoverability>,
    pub report: CopyReport,
    /// Problemas de la disposición o de la compresión (códigos).
    pub issues: Vec<String>,
}

impl ExtractedFile {
    /// `true` si todos sus bytes son datos fiables y no hay ningún problema de disposición ni de
    /// compresión.
    pub fn is_complete(&self) -> bool {
        self.report.untrusted_bytes() == 0 && self.issues.is_empty()
    }
}

/// Resultado de una extracción.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HfsExtractSummary {
    pub root: PathBuf,
    pub files: Vec<ExtractedFile>,
    pub directories: u64,
    /// Enlaces simbólicos no creados: ruta en el volumen y destino (si es legible).
    pub symlinks: Vec<(String, Option<String>)>,
    /// Entradas que no se pudieron escribir: ruta en el volumen y motivo.
    pub failed: Vec<(String, String)>,
    /// Problemas de los directorios recorridos (pueden faltar entradas): ruta y descripción.
    pub directory_problems: Vec<(String, String)>,
    /// Enlaces duros a carpetas ya extraídas, creados como carpeta vacía: ruta y primera ruta de
    /// esa carpeta, donde está su contenido.
    pub not_followed: Vec<(String, String)>,
}

impl HfsExtractSummary {
    pub fn incomplete_files(&self) -> usize {
        self.files.iter().filter(|f| !f.is_complete()).count()
    }

    /// Enlaces simbólicos cuyo destino no se pudo leer.
    pub fn unreadable_symlinks(&self) -> usize {
        self.symlinks.iter().filter(|(_, t)| t.is_none()).count()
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

/// Elemento planificado: ruta relativa (componentes ya válidos en Windows) y entrada.
struct Planned {
    source: String,
    rel: Vec<String>,
    entry: CatalogEntry,
}

fn dest_of(e: &CatalogEntry) -> String {
    dest_name(&mr_fs_hfsplus::unicode::posix_units(&e.name_units)).name
}

/// Extrae a la carpeta `dest` (que se crea si no existe) las entradas pedidas, conservando la
/// estructura de directorios por debajo de cada ruta. Los nombres no válidos en Windows se
/// escapan (`mr_recover::names`) y los repetidos reciben ` (2)` o ` (borrado)`; nunca se sustituye
/// un fichero existente. Progreso en bytes; al cancelar, [`ApiError::Cancelled`] (el fichero en
/// curso no queda con su nombre final).
pub fn hfs_extract(
    src: &Source,
    vol: &HfsVolume,
    dest: &Path,
    req: &HfsExtractRequest,
    ctx: &TaskContext,
) -> HfsResult<HfsExtractSummary> {
    let sink = ApiSink::new(src);
    let root = mr_recover::dest::prepare_root(dest, &sink)
        .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
    let mut summary = HfsExtractSummary {
        root: root.canonical.clone(),
        ..HfsExtractSummary::default()
    };
    if req.include_deleted {
        // La búsqueda de borrados (una vez por volumen) es cancelable.
        hfs_deleted(vol, ctx)?;
    }
    let paths = if req.paths.is_empty() {
        vec!["/".to_string()]
    } else {
        req.paths.clone()
    };
    let mut plan: Vec<Planned> = Vec::new();
    for p in &paths {
        let r = vol.resolve(p)?;
        let trimmed = p.trim_end_matches(['/', '\\']).to_string();
        let (start, base_rel) = match &r.entry {
            None => (ROOT_ID, Vec::new()),
            Some(e) if e.is_dir() => {
                let name = dest_of(e);
                plan.push(Planned {
                    source: trimmed.clone(),
                    rel: vec![name.clone()],
                    entry: e.clone(),
                });
                let sub = vol.subdir(e).ok_or_else(|| match e.link {
                    LinkKind::Directory { inode } => HfsError::HardLinkUnresolved { inode },
                    _ => HfsError::NotADirectory { path: p.clone() },
                })?;
                (sub, vec![name])
            }
            Some(e) => {
                plan.push(Planned {
                    source: p.clone(),
                    rel: vec![dest_of(e)],
                    entry: e.clone(),
                });
                continue;
            }
        };
        let mut rels: Vec<Option<Vec<String>>> = Vec::new();
        let walked = vol.walk_observed(
            start,
            &trimmed,
            req.include_deleted,
            &ScanCtx(ctx),
            &mut |it| {
                if ctx.is_cancelled() {
                    return false;
                }
                let mut rel = match it.parent_index {
                    Some(i) => rels.get(i).cloned().flatten().unwrap_or_default(),
                    None => base_rel.clone(),
                };
                rel.push(dest_of(&it.entry));
                rels.push(it.entry.is_dir().then(|| rel.clone()));
                plan.push(Planned {
                    source: it.path.clone(),
                    rel,
                    entry: it.entry.clone(),
                });
                true
            },
        )?;
        let Some(w) = walked else {
            return Err(ApiError::Cancelled.into());
        };
        for (path, i) in w.problems {
            summary.directory_problems.push((path, i.to_string()));
        }
        summary.not_followed.extend(w.not_followed);
    }
    let max_size = vol.header().volume_bytes();
    let mut total = 0u64;
    for p in plan
        .iter()
        .filter(|p| !p.entry.is_dir() && !p.entry.is_symlink())
    {
        let rsrc = if req.resource_forks {
            p.entry.resource_fork.logical_size.min(max_size)
        } else {
            0
        };
        total = total.saturating_add(if p.entry.is_compressed() {
            vol.content(&p.entry, ForkKind::Data).map_or(0, |c| {
                c.size() + if c.issue_codes().is_empty() { 0 } else { rsrc }
            })
        } else {
            p.entry.data_size().min(max_size) + rsrc
        });
    }
    ctx.set_total(total);
    ctx.set_done(0);
    let mut dir_map: std::collections::HashMap<Vec<String>, PathBuf> = Default::default();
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
        let deleted = item.entry.is_deleted();
        if let (LinkKind::Directory { inode }, None) = (item.entry.link, item.entry.link_target) {
            // Sin su carpeta, una vacía parecería un resultado bueno.
            let e = HfsError::HardLinkUnresolved { inode };
            summary.failed.push((item.source.clone(), e.to_string()));
            continue;
        }
        if item.entry.is_dir() {
            match make_dir(&root, &parent, &name, deleted) {
                Ok(p) => {
                    summary.directories += 1;
                    dir_map.insert(item.rel.clone(), p);
                }
                Err(e) => summary.failed.push((item.source.clone(), e)),
            }
            continue;
        }
        if item.entry.is_symlink() {
            let target = vol.symlink_target(&item.entry).ok().flatten();
            summary.symlinks.push((item.source.clone(), target));
            continue;
        }
        let data = match vol.content(&item.entry, ForkKind::Data) {
            Ok(c) => c,
            Err(e) => {
                summary.failed.push((item.source.clone(), e.to_string()));
                continue;
            }
        };
        // El fork de recursos de un comprimido guarda los datos comprimidos: solo se escribe si no
        // se pudieron descomprimir enteros.
        let mut want_rsrc = !matches!(data, Content::Compressed(_));
        if let Some(why) = data.unavailable() {
            summary.failed.push((item.source.clone(), why));
            want_rsrc = true;
        } else {
            match write_file(src, vol, &parent, &name, &item, &data, req.policy, ctx) {
                Ok(f) => {
                    want_rsrc |= !f.is_complete();
                    summary.files.push(f);
                }
                Err(HfsApiError::Api(ApiError::Cancelled)) => {
                    return Err(ApiError::Cancelled.into())
                }
                Err(e) => summary.failed.push((item.source.clone(), e.to_string())),
            }
        }
        if req.resource_forks && want_rsrc && item.entry.resource_fork.logical_size > 0 {
            let rname = format!("{name}.rsrc");
            let res = vol
                .content(&item.entry, ForkKind::Resource)
                .map_err(HfsApiError::from)
                .and_then(|c| match c.unavailable() {
                    Some(why) => Err(ApiError::InvalidArgument(why).into()),
                    None => Ok(c),
                })
                .and_then(|c| write_file(src, vol, &parent, &rname, &item, &c, req.policy, ctx));
            match res {
                Ok(f) => summary.files.push(f),
                Err(HfsApiError::Api(ApiError::Cancelled)) => {
                    return Err(ApiError::Cancelled.into())
                }
                Err(e) => summary
                    .failed
                    .push((format!("{} (recursos)", item.source), e.to_string())),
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
    vol: &HfsVolume,
    parent: &Path,
    name: &str,
    item: &Planned,
    content: &Content,
    policy: CopyPolicy,
    ctx: &TaskContext,
) -> HfsResult<ExtractedFile> {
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
    let report = match vol.copy(content, policy, &mut w) {
        Ok(r) => r,
        Err(CopyError::Hfs(e)) => return Err(e.into()),
        Err(CopyError::Write(_)) if ctx.is_cancelled() => return Err(ApiError::Cancelled.into()),
        Err(CopyError::Write(e)) => return Err(ApiError::Io(IoError::Io(e)).into()),
    };
    let dest = w.inner.commit()?;
    let fork = match content {
        Content::Fork(l) => l.kind,
        Content::Compressed(_) => ForkKind::Data,
    };
    Ok(ExtractedFile {
        source: item.source.clone(),
        fork,
        dest,
        size: content.size(),
        deleted,
        compressed: matches!(content, Content::Compressed(_)),
        recoverability: content.recoverability(),
        report,
        issues: content
            .issue_codes()
            .into_iter()
            .map(str::to_string)
            .collect(),
    })
}

/// Lanza [`hfs_extract`] en segundo plano (progreso en bytes, cancelable).
pub fn start_hfs_extract_task(
    src: Source,
    vol: Arc<HfsVolume>,
    dest: PathBuf,
    req: HfsExtractRequest,
) -> crate::Result<Arc<Task<HfsExtractSummary>>> {
    Task::spawn(move |ctx| hfs_extract(&src, &vol, &dest, &req, ctx).map_err(ApiError::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_fs_hfsplus::testvol::{content, Builder, Geometry};
    use mr_fs_hfsplus::RangeState;

    fn volume(dir: &Path) -> (Source, Arc<HfsVolume>) {
        let mut b = Builder::new(Geometry::standard());
        let root = b.root();
        b.file(root, "Léeme.txt", &content(1, 1000));
        let d = b.mkdir(root, "Documentos");
        b.file(d, "informe.doc", &content(2, 4096 * 3));
        b.file_with_rsrc(d, "icono", b"datos", &content(5, 300));
        b.symlink(root, "enlace", "Documentos/informe.doc");
        b.compressed(root, "comprimido.txt", &b"abc".repeat(5000), 4);
        b.deleted_in_free_node(d, "viejo.bin", &content(3, 9000));
        b.deleted_in_free_node(root, "Léeme.txt", &content(4, 50));
        let p = dir.join("hfsplus.img");
        std::fs::write(&p, b.finish().bytes).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = Arc::new(hfs_open(&src, OpenOptions::default()).unwrap());
        (src, vol)
    }

    #[test]
    fn extracts_live_deleted_resource_and_compressed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol) = volume(tmp.path());
        let out = tmp.path().join("salida");
        let t = start_hfs_extract_task(
            Arc::clone(&src),
            Arc::clone(&vol),
            out.clone(),
            HfsExtractRequest {
                include_deleted: true,
                ..HfsExtractRequest::default()
            },
        )
        .unwrap();
        let s = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(s.directories, 1);
        assert_eq!(
            std::fs::read(out.join("Léeme.txt")).unwrap(),
            content(1, 1000)
        );
        assert_eq!(
            std::fs::read(out.join("Léeme (borrado).txt")).unwrap(),
            content(4, 50)
        );
        let docs = out.join("Documentos");
        assert_eq!(
            std::fs::read(docs.join("informe.doc")).unwrap(),
            content(2, 4096 * 3)
        );
        assert_eq!(
            std::fs::read(docs.join("icono.rsrc")).unwrap(),
            content(5, 300)
        );
        assert_eq!(
            std::fs::read(out.join("comprimido.txt")).unwrap(),
            b"abc".repeat(5000)
        );
        assert!(!out.join("comprimido.txt.rsrc").exists());
        assert_eq!(
            s.symlinks,
            vec![("/enlace".into(), Some("Documentos/informe.doc".into()))]
        );
        let viejo = s
            .files
            .iter()
            .find(|f| f.source.ends_with("viejo.bin"))
            .unwrap();
        assert!(viejo.deleted);
        assert_eq!(viejo.recoverability, Some(Recoverability::Likely));
        assert_eq!(viejo.report.count(RangeState::Data), 9000);
        assert_eq!(std::fs::read(&viejo.dest).unwrap(), content(3, 9000));
        assert_eq!(t.progress().0, t.progress().1);
        // Una ruta y sin sustituir.
        let out2 = tmp.path().join("solo");
        for expect in ["informe.doc", "informe (2).doc"] {
            let s = hfs_extract(
                &src,
                &vol,
                &out2,
                &HfsExtractRequest {
                    paths: vec!["/documentos/INFORME.DOC".into()],
                    ..HfsExtractRequest::default()
                },
                &TaskContext::detached(),
            )
            .unwrap();
            assert!(s.files[0].dest.ends_with(expect));
        }
    }

    #[test]
    fn destination_rules_errors_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol) = volume(tmp.path());
        let img = tmp.path().join("hfsplus.img");
        for bad in [img.clone(), img.join("dentro")] {
            let e = hfs_extract(
                &src,
                &vol,
                &bad,
                &HfsExtractRequest::default(),
                &TaskContext::detached(),
            )
            .unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{bad:?}: {e}");
        }
        assert!(matches!(
            hfs_resolve(&vol, "/nada"),
            Err(HfsApiError::Hfs(HfsError::NotFound { .. }))
        ));
        let a: ApiError = HfsApiError::Hfs(HfsError::NotFound {
            path: "/x".into(),
            component: "x".into(),
        })
        .into();
        assert!(a.to_string().contains("not_found"));
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let e = hfs_extract(
            &src,
            &vol,
            &tmp.path().join("cancelada"),
            &HfsExtractRequest::default(),
            &ctx,
        )
        .unwrap_err();
        assert_eq!(e.code(), "cancelled");
        assert!(!tmp.path().join("cancelada").join("Léeme.txt").exists());
        let t = start_hfs_deleted_task(Arc::clone(&vol)).unwrap();
        assert_eq!(t.wait().unwrap().entries.len(), 2);
        let l = hfs_list_dir(&vol, ROOT_ID, false).unwrap();
        assert_eq!(l.live().count(), 4);
        // Un origen que no es HFS+.
        let p = tmp.path().join("ceros.img");
        std::fs::write(&p, vec![0u8; 65536]).unwrap();
        let z = crate::open_source(&p, 0).unwrap();
        assert_eq!(
            hfs_open(&z, OpenOptions::default()).unwrap_err().code(),
            "not_hfsplus"
        );
    }
}
