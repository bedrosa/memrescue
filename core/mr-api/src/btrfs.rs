//! Volúmenes Btrfs de un solo dispositivo (#95, `mr_fs_btrfs`): apertura, subvolúmenes,
//! listado, rutas y **extracción** de ficheros a una carpeta.
//!
//! La extracción solo escribe en una carpeta validada con la misma regla que la recuperación
//! (`mr_recover::dest::prepare_root` con [`ApiSink`]: nunca el origen, uno de sus segmentos o
//! ficheros externos, ni dentro de ellos, ni un dispositivo) y cada fichero con
//! [`crate::create_output`] (temporal en el mismo directorio y publicación sin sustituir). Los
//! tramos sin datos se escriben con el patrón de relleno (y los posiblemente sobrescritos o con
//! checksum erróneo también, salvo petición explícita) y se informan por fichero. Los enlaces
//! simbólicos, dispositivos, FIFO y sockets no se escriben: se informan como omitidos.
//!
//! Los errores del lector se devuelven como [`BtrfsApiError`] sin añadir una variante a
//! [`ApiError`] (la ABI no tiene aún funciones Btrfs); en una tarea se convierten a [`ApiError`]
//! conservando el código en el mensaje.

use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_btrfs::{
    BtrfsError, BtrfsVolume, CopyError, CopyPolicy, CopyReport, DirEntry, DirListing, FileType,
    InodeId, OpenOptions, Resolved, SubvolumeList,
};
use mr_io::{BlockDevice, IoError};
use mr_recover::names::{conflict_suffix, dest_name, with_suffix};

use crate::recover::ApiSink;
use crate::task::{Task, TaskContext};
use crate::{create_output, ApiError, Source};

/// Error de una operación Btrfs: del lector o de la API (salida, cancelación...).
#[derive(Debug)]
pub enum BtrfsApiError {
    Btrfs(BtrfsError),
    Api(ApiError),
}

impl fmt::Display for BtrfsApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BtrfsApiError::Btrfs(e) => e.fmt(f),
            BtrfsApiError::Api(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for BtrfsApiError {}

impl From<BtrfsError> for BtrfsApiError {
    fn from(e: BtrfsError) -> Self {
        BtrfsApiError::Btrfs(e)
    }
}

impl From<ApiError> for BtrfsApiError {
    fn from(e: ApiError) -> Self {
        BtrfsApiError::Api(e)
    }
}

impl From<IoError> for BtrfsApiError {
    fn from(e: IoError) -> Self {
        BtrfsApiError::Api(ApiError::Io(e))
    }
}

impl From<BtrfsApiError> for ApiError {
    /// Conversión para las tareas: los errores de E/S siguen siendo de E/S; los del lector pasan
    /// a `InvalidArgument` con su código estable en el mensaje.
    fn from(e: BtrfsApiError) -> Self {
        match e {
            BtrfsApiError::Api(a) => a,
            BtrfsApiError::Btrfs(BtrfsError::Io(io)) => ApiError::Io(io),
            BtrfsApiError::Btrfs(b) => {
                ApiError::InvalidArgument(format!("Btrfs ({}): {b}", b.code()))
            }
        }
    }
}

impl BtrfsApiError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            BtrfsApiError::Btrfs(b) => b.code(),
            BtrfsApiError::Api(ApiError::Cancelled) => "cancelled",
            BtrfsApiError::Api(ApiError::OutputExists(_)) => "output_exists",
            BtrfsApiError::Api(ApiError::OutputNotVerifiable { .. }) => "output_not_verifiable",
            BtrfsApiError::Api(ApiError::InvalidArgument(_)) => "invalid_argument",
            BtrfsApiError::Api(_) => "io",
        }
    }
}

pub type BtrfsResult<T> = std::result::Result<T, BtrfsApiError>;

/// Abre el volumen Btrfs que empieza en el primer byte de `src` (imagen sin tabla, partición o
/// volumen encontrado). Solo lectura; validación estricta salvo que `opts` pida la tolerante.
pub fn btrfs_open(src: &Source, opts: OpenOptions) -> BtrfsResult<BtrfsVolume> {
    let dev: Arc<dyn BlockDevice> = Arc::clone(src) as Arc<dyn BlockDevice>;
    Ok(BtrfsVolume::open(dev, opts)?)
}

/// Subvolúmenes e instantáneas.
pub fn btrfs_subvolumes(vol: &BtrfsVolume) -> SubvolumeList {
    vol.subvolumes()
}

/// Directorio raíz de un subvolumen (`None`: el de nivel superior, 5).
pub fn btrfs_start(vol: &BtrfsVolume, subvolume: Option<u64>) -> BtrfsResult<InodeId> {
    Ok(match subvolume {
        None => vol.top()?,
        Some(id) => vol.subvolume_root(id)?,
    })
}

/// Lista un directorio.
pub fn btrfs_list_dir(vol: &BtrfsVolume, dir: InodeId) -> BtrfsResult<DirListing> {
    Ok(vol.list_dir(dir)?)
}

/// Resuelve una ruta absoluta desde `start`.
pub fn btrfs_resolve(vol: &BtrfsVolume, start: InodeId, path: &str) -> BtrfsResult<Resolved> {
    Ok(vol.resolve(start, path)?)
}

/// Qué se extrae y cómo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BtrfsExtractRequest {
    /// Subvolumen de partida (`None`: el de nivel superior, que contiene a los demás).
    pub subvolume: Option<u64>,
    /// Rutas absolutas (ficheros o directorios); vacía = la raíz.
    pub paths: Vec<String>,
    pub policy: CopyPolicy,
}

/// Un fichero escrito.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtrfsExtractedFile {
    /// Ruta en el volumen.
    pub source: String,
    pub dest: PathBuf,
    pub size: u64,
    pub report: CopyReport,
    /// Problemas de la disposición (códigos).
    pub issues: Vec<String>,
}

impl BtrfsExtractedFile {
    /// `true` si todos sus bytes son fiables (verificados, sin checksum o huecos).
    pub fn is_complete(&self) -> bool {
        self.report.untrusted_bytes() == 0
    }
}

/// Resultado de una extracción.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BtrfsExtractSummary {
    pub root: PathBuf,
    pub files: Vec<BtrfsExtractedFile>,
    pub directories: u64,
    /// Entradas que no se escriben por su tipo (enlace simbólico, dispositivo...): ruta y tipo.
    pub skipped: Vec<(String, String)>,
    /// Entradas que no se pudieron escribir: ruta y motivo.
    pub failed: Vec<(String, String)>,
    /// Problemas de los directorios recorridos: ruta y descripción.
    pub directory_problems: Vec<(String, String)>,
}

impl BtrfsExtractSummary {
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

struct Planned {
    source: String,
    rel: Vec<String>,
    entry: DirEntry,
}

fn name_of(e: &DirEntry) -> String {
    let units: Vec<u16> = e.display_name().encode_utf16().collect();
    dest_name(&units).name
}

/// Extrae a la carpeta `dest` (que se crea si no existe) las entradas pedidas, conservando la
/// estructura de directorios (y de subvolúmenes enlazados) por debajo de cada ruta. Los nombres
/// no válidos en Windows se escapan (`mr_recover::names`) y los repetidos reciben ` (2)`; nunca se
/// sustituye un fichero existente. Progreso en bytes; al cancelar, [`ApiError::Cancelled`].
pub fn btrfs_extract(
    src: &Source,
    vol: &BtrfsVolume,
    dest: &Path,
    req: &BtrfsExtractRequest,
    ctx: &TaskContext,
) -> BtrfsResult<BtrfsExtractSummary> {
    let sink = ApiSink::new(src);
    let root = mr_recover::dest::prepare_root(dest, &sink)
        .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
    let mut summary = BtrfsExtractSummary {
        root: root.canonical.clone(),
        ..BtrfsExtractSummary::default()
    };
    let start = btrfs_start(vol, req.subvolume)?;
    let paths = if req.paths.is_empty() {
        vec!["/".to_string()]
    } else {
        req.paths.clone()
    };
    let mut plan: Vec<Planned> = Vec::new();
    for p in &paths {
        let r = vol.resolve(start, p)?;
        let trimmed = p.trim_end_matches(['/', '\\']).to_string();
        let (dir, base_rel) = match &r.entry {
            None => (start, Vec::new()),
            Some(e) if e.is_dir() => {
                let name = name_of(e);
                plan.push(Planned {
                    source: trimmed.clone(),
                    rel: vec![name.clone()],
                    entry: e.clone(),
                });
                match e.id() {
                    Some(id) => (id, vec![name]),
                    None => continue,
                }
            }
            Some(e) => {
                plan.push(Planned {
                    source: p.clone(),
                    rel: vec![name_of(e)],
                    entry: e.clone(),
                });
                continue;
            }
        };
        let mut rels: Vec<Option<Vec<String>>> = Vec::new();
        let mut index_of: HashMap<usize, usize> = HashMap::new();
        let walked = vol.walk(dir, &trimmed, &mut |it| {
            if ctx.is_cancelled() {
                return false;
            }
            let mut rel = match it.parent_index.and_then(|i| index_of.get(&i)) {
                Some(&k) => rels.get(k).cloned().flatten().unwrap_or_default(),
                None => base_rel.clone(),
            };
            rel.push(name_of(&it.entry));
            index_of.insert(it.index, rels.len());
            rels.push(it.entry.is_dir().then(|| rel.clone()));
            plan.push(Planned {
                source: it.path.clone(),
                rel,
                entry: it.entry.clone(),
            });
            true
        })?;
        let Some(w) = walked else {
            return Err(ApiError::Cancelled.into());
        };
        for d in w.problems {
            let mut text: Vec<String> = d.issues.iter().map(|i| i.to_string()).collect();
            if !d.complete {
                text.push("listado incompleto (nodos no utilizables)".into());
            }
            if d.malformed_items > 0 {
                text.push(format!("{} elementos no interpretables", d.malformed_items));
            }
            for t in text {
                summary.directory_problems.push((d.path.clone(), t));
            }
        }
    }
    let total: u64 = plan
        .iter()
        .filter(|p| p.entry.kind == FileType::Regular)
        .map(|p| p.entry.size())
        .sum();
    ctx.set_total(total);
    ctx.set_done(0);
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
        if item.entry.is_dir() {
            match make_dir(&root, &parent, &name) {
                Ok(p) => {
                    summary.directories += 1;
                    dir_map.insert(item.rel.clone(), p);
                }
                Err(e) => summary.failed.push((item.source.clone(), e)),
            }
            continue;
        }
        let kind = item
            .entry
            .inode
            .as_ref()
            .map_or(item.entry.kind, |i| i.item.file_type());
        if kind != FileType::Regular {
            summary
                .skipped
                .push((item.source.clone(), kind.code().to_string()));
            continue;
        }
        match write_file(src, vol, &parent, &name, &item, req.policy, ctx) {
            Ok(f) => summary.files.push(f),
            Err(BtrfsApiError::Api(ApiError::Cancelled)) => return Err(ApiError::Cancelled.into()),
            Err(e) => summary.failed.push((item.source.clone(), e.to_string())),
        }
    }
    Ok(summary)
}

fn make_dir(root: &mr_recover::dest::Root, parent: &Path, name: &str) -> Result<PathBuf, String> {
    for n in 0..1000u32 {
        let candidate = if n == 0 {
            name.to_string()
        } else {
            with_suffix(name, &conflict_suffix(n, false), true)
        };
        let p = parent.join(&candidate);
        if p.exists() && !p.is_dir() {
            continue;
        }
        std::fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        mr_recover::dest::check_contained(root, &p)?;
        return Ok(p);
    }
    Err(format!("demasiados conflictos de nombre para {name}"))
}

fn write_file(
    src: &Source,
    vol: &BtrfsVolume,
    parent: &Path,
    name: &str,
    item: &Planned,
    policy: CopyPolicy,
    ctx: &TaskContext,
) -> BtrfsResult<BtrfsExtractedFile> {
    let id = item
        .entry
        .id()
        .ok_or(BtrfsError::Internal("entrada sin inodo"))?;
    let layout = vol.layout(id)?;
    let mut out = None;
    for n in 0..1000u32 {
        let candidate = if n == 0 {
            name.to_string()
        } else {
            with_suffix(name, &conflict_suffix(n, false), false)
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
        Err(CopyError::Btrfs(e)) => return Err(e.into()),
        Err(CopyError::Write(_)) if ctx.is_cancelled() => return Err(ApiError::Cancelled.into()),
        Err(CopyError::Write(e)) => return Err(ApiError::Io(IoError::Io(e)).into()),
    };
    let dest = w.inner.commit()?;
    Ok(BtrfsExtractedFile {
        source: item.source.clone(),
        dest,
        size: layout.size,
        report,
        issues: layout.issues.iter().map(|i| i.code().to_string()).collect(),
    })
}

/// Lanza [`btrfs_extract`] en segundo plano (progreso en bytes, cancelable).
pub fn start_btrfs_extract_task(
    src: Source,
    vol: Arc<BtrfsVolume>,
    dest: PathBuf,
    req: BtrfsExtractRequest,
) -> crate::Result<Arc<Task<BtrfsExtractSummary>>> {
    Task::spawn(move |ctx| btrfs_extract(&src, &vol, &dest, &req, ctx).map_err(ApiError::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_fs_btrfs::testvol::{content, Body, Builder, Options, Segment};
    use mr_fs_btrfs::RangeState;

    fn volume(dir: &Path) -> (Source, Arc<BtrfsVolume>) {
        let mut b = Builder::new(Options::default());
        let root = b.root();
        b.file(root, "Léeme.txt", Body::Inline(b"hola".to_vec()), false);
        let d = b.mkdir(root, "Documentos");
        b.file(
            d,
            "informe:doc",
            Body::Segments(vec![Segment::Data(content(2, 50_000))]),
            false,
        );
        b.symlink(root, "enlace", "Léeme.txt");
        let sub = b.subvolume(root, "sub");
        b.file(
            sub,
            "z.txt",
            Body::Segments(vec![Segment::Zlib(b"zz".repeat(5000))]),
            false,
        );
        let p = dir.join("btrfs.img");
        std::fs::write(&p, b.finish().bytes).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = Arc::new(btrfs_open(&src, OpenOptions::default()).unwrap());
        (src, vol)
    }

    #[test]
    fn extracts_files_and_subvolumes_to_a_validated_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol) = volume(tmp.path());
        let out = tmp.path().join("salida");
        let t = start_btrfs_extract_task(
            Arc::clone(&src),
            Arc::clone(&vol),
            out.clone(),
            BtrfsExtractRequest::default(),
        )
        .unwrap();
        let s = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(s.files.len(), 3);
        assert_eq!(s.directories, 2);
        assert_eq!(
            s.skipped,
            vec![("/enlace".to_string(), "symlink".to_string())]
        );
        assert_eq!(std::fs::read(out.join("Léeme.txt")).unwrap(), b"hola");
        let inf = s
            .files
            .iter()
            .find(|f| f.source.ends_with("informe:doc"))
            .unwrap();
        assert_eq!(std::fs::read(&inf.dest).unwrap(), content(2, 50_000));
        assert!(!inf.dest.to_string_lossy().ends_with("informe:doc"));
        assert_eq!(inf.report.count(RangeState::Verified), 50_000);
        assert_eq!(
            std::fs::read(out.join("sub").join("z.txt")).unwrap(),
            b"zz".repeat(5000)
        );
        assert_eq!(t.progress().0, t.progress().1);
        // Solo un subvolumen, y repetir no sustituye.
        let out2 = tmp.path().join("solo");
        for expect in ["z.txt", "z (2).txt"] {
            let s = btrfs_extract(
                &src,
                &vol,
                &out2,
                &BtrfsExtractRequest {
                    subvolume: Some(256),
                    paths: vec!["/z.txt".into()],
                    ..BtrfsExtractRequest::default()
                },
                &TaskContext::detached(),
            )
            .unwrap();
            assert!(s.files[0].dest.ends_with(expect));
        }
    }

    #[test]
    fn the_destination_is_validated_and_errors_keep_their_code() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol) = volume(tmp.path());
        let img = tmp.path().join("btrfs.img");
        for bad in [img.clone(), img.join("dentro")] {
            let e = btrfs_extract(
                &src,
                &vol,
                &bad,
                &BtrfsExtractRequest::default(),
                &TaskContext::detached(),
            )
            .unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{bad:?}: {e}");
        }
        let top = btrfs_start(&vol, None).unwrap();
        assert!(matches!(
            btrfs_resolve(&vol, top, "/nada"),
            Err(BtrfsApiError::Btrfs(BtrfsError::NotFound { .. }))
        ));
        assert_eq!(
            btrfs_start(&vol, Some(999)).unwrap_err().code(),
            "subvolume_not_found"
        );
        let a: ApiError = BtrfsApiError::Btrfs(BtrfsError::GenerationNotFound(3)).into();
        assert!(a.to_string().contains("generation_not_found"));
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let e = btrfs_extract(
            &src,
            &vol,
            &tmp.path().join("cancelada"),
            &BtrfsExtractRequest::default(),
            &ctx,
        )
        .unwrap_err();
        assert_eq!(e.code(), "cancelled");
        assert_eq!(btrfs_subvolumes(&vol).subvolumes.len(), 2);
        assert_eq!(btrfs_list_dir(&vol, top).unwrap().entries.len(), 4);
    }
}
