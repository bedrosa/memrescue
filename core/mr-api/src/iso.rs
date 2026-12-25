//! Volúmenes ISO9660 (#94, `mr_fs_iso`): apertura, listado, rutas, contraste de la tabla de
//! rutas como tarea y **extracción** de ficheros a una carpeta.
//!
//! La extracción solo escribe en una carpeta validada con la misma regla que la recuperación
//! (`mr_recover::dest::prepare_root` con [`ApiSink`]: nunca el origen, uno de sus segmentos o
//! ficheros externos, ni dentro de ellos, ni un dispositivo) y cada fichero con
//! [`crate::create_output`] (`check_output_path`, temporal en el mismo directorio y publicación
//! sin sustituir). Los tramos no fiables se escriben con el patrón de relleno y se informan por
//! fichero. Los enlaces simbólicos de Rock Ridge no se crean: se informan con su destino.
//!
//! Los errores del lector se devuelven como [`IsoApiError`] sin añadir una variante a
//! [`ApiError`] (la ABI no tiene aún funciones ISO9660); en una tarea se convierten a
//! [`ApiError`] conservando el código en el mensaje.

use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mr_fs_iso::{
    CopyError, CopyPolicy, CopyReport, DirEntry, DirListing, DirRef, IsoError, IsoObserver,
    IsoVolume, OpenOptions, PathTableCheck, Resolved, TableWhich,
};
use mr_io::{BlockDevice, IoError};
use mr_recover::names::{conflict_suffix, dest_name, with_suffix};

use crate::recover::ApiSink;
use crate::task::{Task, TaskContext};
use crate::{create_output, ApiError, Source};

/// Error de una operación ISO9660: del lector o de la API (salida, cancelación...).
#[derive(Debug)]
pub enum IsoApiError {
    Iso(IsoError),
    Api(ApiError),
}

impl fmt::Display for IsoApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IsoApiError::Iso(e) => e.fmt(f),
            IsoApiError::Api(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for IsoApiError {}

impl From<IsoError> for IsoApiError {
    fn from(e: IsoError) -> Self {
        IsoApiError::Iso(e)
    }
}

impl From<ApiError> for IsoApiError {
    fn from(e: ApiError) -> Self {
        IsoApiError::Api(e)
    }
}

impl From<IsoApiError> for ApiError {
    /// Conversión para las tareas: los errores de E/S siguen siendo de E/S; los del lector pasan a
    /// `InvalidArgument` con su código estable en el mensaje.
    fn from(e: IsoApiError) -> Self {
        match e {
            IsoApiError::Api(a) => a,
            IsoApiError::Iso(IsoError::Io(io)) => ApiError::Io(io),
            IsoApiError::Iso(i) => {
                ApiError::InvalidArgument(format!("ISO9660 ({}): {i}", i.code()))
            }
        }
    }
}

impl IsoApiError {
    /// Código estable.
    pub fn code(&self) -> &'static str {
        match self {
            IsoApiError::Iso(i) => i.code(),
            IsoApiError::Api(ApiError::Cancelled) => "cancelled",
            IsoApiError::Api(ApiError::OutputExists(_)) => "output_exists",
            IsoApiError::Api(ApiError::OutputNotVerifiable { .. }) => "output_not_verifiable",
            IsoApiError::Api(ApiError::InvalidArgument(_)) => "invalid_argument",
            IsoApiError::Api(_) => "io",
        }
    }
}

pub type IsoResult<T> = std::result::Result<T, IsoApiError>;

/// Abre el volumen ISO9660 que empieza en el primer byte de `src` (imagen, partición o rango).
/// Solo lectura; descriptores estrictos salvo que `opts` pida el modo tolerante.
pub fn iso_open(src: &Source, opts: OpenOptions) -> IsoResult<IsoVolume> {
    let dev: Arc<dyn BlockDevice> = Arc::clone(src) as Arc<dyn BlockDevice>;
    Ok(IsoVolume::open(dev, opts)?)
}

/// Lista un directorio.
pub fn iso_list_dir(vol: &IsoVolume, dir: DirRef) -> IsoResult<DirListing> {
    Ok(vol.list_dir(dir)?)
}

/// Resuelve una ruta absoluta.
pub fn iso_resolve(vol: &IsoVolume, path: &str) -> IsoResult<Resolved> {
    Ok(vol.resolve(path)?)
}

struct Ctx<'a>(&'a TaskContext);

impl IsoObserver for Ctx<'_> {
    fn cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    fn progress(&self, done: u64, total: u64) {
        self.0.set_total(total);
        self.0.set_done(done);
    }
}

/// Contrasta la tabla de rutas del primario y la del Joliet (las que existan) con sus árboles.
/// Al cancelar, [`ApiError::Cancelled`].
pub fn iso_check_path_tables(vol: &IsoVolume, ctx: &TaskContext) -> IsoResult<Vec<PathTableCheck>> {
    let mut out = Vec::new();
    let i = vol.info();
    for (w, present) in [
        (TableWhich::Primary, i.primary.is_some()),
        (TableWhich::Joliet, i.joliet.is_some()),
    ] {
        if !present {
            continue;
        }
        match vol.check_path_tables(w, &Ctx(ctx))? {
            Some(c) => out.push(c),
            None => return Err(ApiError::Cancelled.into()),
        }
    }
    Ok(out)
}

/// Lanza [`iso_check_path_tables`] en segundo plano.
pub fn start_iso_check_task(vol: Arc<IsoVolume>) -> crate::Result<Arc<Task<Vec<PathTableCheck>>>> {
    Task::spawn(move |ctx| iso_check_path_tables(&vol, ctx).map_err(ApiError::from))
}

/// Qué se extrae y cómo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IsoExtractRequest {
    /// Rutas absolutas (ficheros o directorios); vacía = la raíz.
    pub paths: Vec<String>,
    pub policy: CopyPolicy,
}

/// Un fichero escrito.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoExtractedFile {
    /// Ruta en el volumen.
    pub source: String,
    pub dest: PathBuf,
    pub size: u64,
    pub report: CopyReport,
    /// Problemas de la disposición y avisos (códigos), p. ej. `zisofs_compressed`.
    pub issues: Vec<String>,
}

impl IsoExtractedFile {
    /// `true` si todos sus bytes son datos fiables y no hay avisos.
    pub fn is_complete(&self) -> bool {
        self.report.untrusted_bytes() == 0 && self.issues.is_empty()
    }
}

/// Resultado de una extracción.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IsoExtractSummary {
    pub root: PathBuf,
    pub files: Vec<IsoExtractedFile>,
    pub directories: u64,
    /// Entradas que no se pudieron escribir: ruta en el volumen y motivo.
    pub failed: Vec<(String, String)>,
    /// Entradas no escritas a propósito (enlaces simbólicos, directorios de otro volumen del
    /// conjunto): ruta y motivo.
    pub skipped: Vec<(String, String)>,
    /// Problemas de los directorios recorridos: ruta y descripción.
    pub directory_problems: Vec<(String, String)>,
}

impl IsoExtractSummary {
    pub fn incomplete_files(&self) -> usize {
        self.files.iter().filter(|f| !f.is_complete()).count()
    }

    /// `true` si se escribió todo lo pedido, todo es íntegro y los directorios se leyeron sin
    /// problemas (lo que falta por un directorio dañado no está en ninguna otra lista).
    pub fn is_complete(&self) -> bool {
        self.failed.is_empty() && self.incomplete_files() == 0 && self.directory_problems.is_empty()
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

/// Elemento planificado: directorio que lo contiene (índice en el plan; `None` = la carpeta de
/// destino), nombre ya válido en Windows y entrada.
struct Planned {
    source: String,
    parent: Option<usize>,
    name: String,
    entry: DirEntry,
}

/// Nombre de destino de una entrada. Un fichero asociado tiene el mismo nombre que el principal: se
/// distingue con un sufijo para que el principal conserve el suyo.
fn entry_name(e: &DirEntry) -> String {
    let name = dest_name(&e.units).name;
    if e.is_associated() && !e.is_dir() {
        with_suffix(&name, " (asociado)", false)
    } else {
        name
    }
}

/// Extrae a la carpeta `dest` (que se crea si no existe) las entradas pedidas, conservando la
/// estructura de directorios por debajo de cada ruta. Los nombres no válidos en Windows se
/// escapan (`mr_recover::names`) y los repetidos reciben ` (2)`; nunca se sustituye un fichero
/// existente. Progreso en bytes; al cancelar, [`ApiError::Cancelled`] (el fichero en curso no
/// queda con su nombre final).
pub fn iso_extract(
    src: &Source,
    vol: &IsoVolume,
    dest: &Path,
    req: &IsoExtractRequest,
    ctx: &TaskContext,
) -> IsoResult<IsoExtractSummary> {
    let sink = ApiSink::new(src);
    let root = mr_recover::dest::prepare_root(dest, &sink)
        .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
    let mut summary = IsoExtractSummary {
        root: root.canonical.clone(),
        ..IsoExtractSummary::default()
    };
    let paths = if req.paths.is_empty() {
        vec!["/".to_string()]
    } else {
        req.paths.clone()
    };
    let mut plan: Vec<Planned> = Vec::new();
    for p in &paths {
        let r = vol.resolve(p)?;
        let trimmed = p.trim_end_matches(['/', '\\']).to_string();
        let mut parent = None;
        let mut start = vol.root();
        if let Some(e) = &r.entry {
            plan.push(Planned {
                source: if e.is_dir() {
                    trimmed.clone()
                } else {
                    p.clone()
                },
                parent: None,
                name: entry_name(e),
                entry: e.clone(),
            });
            let Some(sub) = vol.subdir(e) else {
                // Fichero, o directorio no legible (se informa al ejecutar el plan).
                continue;
            };
            parent = Some(plan.len() - 1);
            start = sub;
        }
        let base = plan.len();
        let walked = vol.walk(start, &trimmed, &mut |it| {
            if ctx.is_cancelled() {
                return false;
            }
            plan.push(Planned {
                source: it.path.clone(),
                parent: it.parent_index.map(|i| base + i).or(parent),
                name: entry_name(&it.entry),
                entry: it.entry.clone(),
            });
            true
        })?;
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
        if w.cycles > 0 {
            summary.directory_problems.push((
                trimmed.clone(),
                format!("{} directorios repetidos (ciclos) no seguidos", w.cycles),
            ));
        }
        if w.depth_limited > 0 || w.truncated {
            summary.directory_problems.push((
                trimmed.clone(),
                "el recorrido se detuvo en un límite de profundidad, de entradas o de tamaño"
                    .into(),
            ));
        }
    }
    let total: u64 = plan
        .iter()
        .filter(|p| !p.entry.is_dir() && !p.entry.is_symlink())
        .map(|p| p.entry.size)
        .sum();
    ctx.set_total(total);
    ctx.set_done(0);
    // Directorios creados, por índice en el plan.
    let mut dir_map: HashMap<usize, PathBuf> = HashMap::new();
    for (index, item) in plan.into_iter().enumerate() {
        if ctx.is_cancelled() {
            return Err(ApiError::Cancelled.into());
        }
        let parent = match item.parent {
            None => root.canonical.clone(),
            Some(i) => match dir_map.get(&i) {
                Some(p) => p.clone(),
                // Su directorio no se pudo crear: ya está en `failed`.
                None => continue,
            },
        };
        if item.entry.is_unavailable_dir() {
            match item.entry.other_volume() {
                Some(v) => {
                    let why = format!("directorio grabado en el volumen {v} del conjunto");
                    // Pedido por su ruta no pasa por el listado de su directorio, que ya lo dice.
                    if item.parent.is_none() {
                        summary
                            .directory_problems
                            .push((item.source.clone(), why.clone()));
                    }
                    summary.skipped.push((item.source, why));
                }
                None => summary.failed.push((
                    item.source,
                    "directorio reubicado cuyo destino no es legible".into(),
                )),
            }
            continue;
        }
        if item.entry.is_dir() {
            match make_dir(&root, &parent, &item.name) {
                Ok(p) => {
                    summary.directories += 1;
                    dir_map.insert(index, p);
                }
                Err(e) => summary.failed.push((item.source.clone(), e)),
            }
            continue;
        }
        if item.entry.is_symlink() {
            summary.skipped.push((
                item.source.clone(),
                format!(
                    "enlace simbólico a «{}»: no se crea",
                    item.entry.symlink_target().unwrap_or_default()
                ),
            ));
            continue;
        }
        match write_file(src, vol, &parent, &item, req.policy, ctx) {
            Ok(f) => summary.files.push(f),
            Err(IsoApiError::Api(ApiError::Cancelled)) => return Err(ApiError::Cancelled.into()),
            Err(e) => summary.failed.push((item.source.clone(), e.to_string())),
        }
    }
    Ok(summary)
}

/// Crea (o reutiliza si ya es un directorio) `parent/name`; si existe un fichero con ese nombre,
/// usa un sufijo de conflicto.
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
    vol: &IsoVolume,
    parent: &Path,
    item: &Planned,
    policy: CopyPolicy,
    ctx: &TaskContext,
) -> IsoResult<IsoExtractedFile> {
    let name = item.name.as_str();
    let layout = vol.layout(&item.entry);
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
        Err(CopyError::Iso(e)) => return Err(e.into()),
        Err(CopyError::Write(_)) if ctx.is_cancelled() => return Err(ApiError::Cancelled.into()),
        Err(CopyError::Write(e)) => return Err(ApiError::Io(IoError::Io(e)).into()),
    };
    let dest = w.inner.commit()?;
    let mut issues: Vec<String> = layout.issues.iter().map(|i| i.code().to_string()).collect();
    if let Some(rr) = &item.entry.rock {
        if rr.zisofs.is_some() {
            issues.push("zisofs_compressed".into());
        }
        if rr.sparse {
            issues.push("rr_sparse_unsupported".into());
        }
    }
    Ok(IsoExtractedFile {
        source: item.source.clone(),
        dest,
        size: layout.size,
        report,
        issues,
    })
}

/// Lanza [`iso_extract`] en segundo plano (progreso en bytes, cancelable).
pub fn start_iso_extract_task(
    src: Source,
    vol: Arc<IsoVolume>,
    dest: PathBuf,
    req: IsoExtractRequest,
) -> crate::Result<Arc<Task<IsoExtractSummary>>> {
    Task::spawn(move |ctx| iso_extract(&src, &vol, &dest, &req, ctx).map_err(ApiError::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_fs_iso::testiso::{content, Builder, Options};
    use mr_fs_iso::RangeState;

    fn volume(dir: &Path) -> (Source, Arc<IsoVolume>) {
        let mut b = Builder::new(Options::default());
        let r = b.root();
        b.file(r, "Léeme.txt", &content(1, 1000));
        let d = b.dir(r, "Documentos");
        b.file(d, "informe.doc", &content(2, 9000));
        b.file(d, "a:b?.txt", &content(3, 10));
        b.symlink(r, "enlace", "Documentos/informe.doc");
        let p = dir.join("disco.iso");
        std::fs::write(&p, b.finish().bytes).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = Arc::new(iso_open(&src, OpenOptions::default()).unwrap());
        (src, vol)
    }

    #[test]
    fn extracts_files_to_a_validated_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol) = volume(tmp.path());
        let out = tmp.path().join("salida");
        let t = start_iso_extract_task(
            Arc::clone(&src),
            Arc::clone(&vol),
            out.clone(),
            IsoExtractRequest::default(),
        )
        .unwrap();
        let s = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(s.files.len(), 3);
        assert_eq!(s.directories, 1);
        assert_eq!(s.skipped.len(), 1);
        assert!(s.skipped[0].1.contains("Documentos/informe.doc"));
        assert_eq!(s.incomplete_files(), 0);
        assert_eq!(
            std::fs::read(out.join("Léeme.txt")).unwrap(),
            content(1, 1000)
        );
        assert_eq!(
            std::fs::read(out.join("Documentos").join("informe.doc")).unwrap(),
            content(2, 9000)
        );
        // Nombre no válido en Windows: escapado, nunca fuera de la carpeta.
        let odd = s
            .files
            .iter()
            .find(|f| f.source.ends_with("a:b?.txt"))
            .unwrap();
        assert!(odd.dest.starts_with(&s.root));
        assert_eq!(std::fs::read(&odd.dest).unwrap(), content(3, 10));
        assert_eq!(odd.report.count(RangeState::Data), 10);
        assert_eq!(t.progress().0, t.progress().1);
        // Una ruta concreta y repetir no sustituye.
        let out2 = tmp.path().join("solo");
        for expect in ["informe.doc", "informe (2).doc"] {
            let s = iso_extract(
                &src,
                &vol,
                &out2,
                &IsoExtractRequest {
                    paths: vec!["/documentos/INFORME.doc".into()],
                    ..IsoExtractRequest::default()
                },
                &TaskContext::detached(),
            )
            .unwrap();
            assert!(s.files[0].dest.ends_with(expect), "{:?}", s.files[0].dest);
        }
    }

    #[test]
    fn destination_checks_cancellation_and_path_tables() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vol) = volume(tmp.path());
        let img = tmp.path().join("disco.iso");
        for bad in [img.clone(), img.join("dentro")] {
            let e = iso_extract(
                &src,
                &vol,
                &bad,
                &IsoExtractRequest::default(),
                &TaskContext::detached(),
            )
            .unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{bad:?}: {e}");
        }
        assert!(matches!(
            iso_resolve(&vol, "/nada"),
            Err(IsoApiError::Iso(IsoError::NotFound { .. }))
        ));
        let a: ApiError = IsoApiError::Iso(IsoError::NotFound {
            path: "/x".into(),
            component: "x".into(),
        })
        .into();
        assert!(a.to_string().contains("not_found"));
        let t = start_iso_check_task(Arc::clone(&vol)).unwrap();
        let c = t.wait().unwrap();
        assert_eq!(c.len(), 2);
        assert!(c.iter().all(PathTableCheck::consistent));
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let e = iso_extract(
            &src,
            &vol,
            &tmp.path().join("cancelada"),
            &IsoExtractRequest::default(),
            &ctx,
        )
        .unwrap_err();
        assert_eq!(e.code(), "cancelled");
        assert_eq!(
            iso_check_path_tables(&vol, &ctx).unwrap_err().code(),
            "cancelled"
        );
        assert!(!tmp.path().join("cancelada").join("Léeme.txt").exists());
        let l = iso_list_dir(&vol, vol.root()).unwrap();
        assert_eq!(l.entries.len(), 3);
    }

    fn open_bytes(dir: &Path, name: &str, bytes: &[u8]) -> (Source, IsoVolume) {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        let src = crate::open_source(&p, 0).unwrap();
        let vol = iso_open(&src, OpenOptions::default()).unwrap();
        (src, vol)
    }

    fn extract_all(src: &Source, vol: &IsoVolume, to: &Path, paths: &[&str]) -> IsoExtractSummary {
        let req = IsoExtractRequest {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            ..IsoExtractRequest::default()
        };
        iso_extract(src, vol, to, &req, &TaskContext::detached()).unwrap()
    }

    #[test]
    fn a_relocated_directory_with_a_lost_target_is_not_written_as_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = Builder::new(Options {
            joliet: false,
            ..Options::default()
        });
        let r = b.root();
        b.file(r, "marcador", &content(1, 100));
        b.file(r, "otro.txt", &content(2, 100));
        let mut img = b.finish();
        let node = &img.nodes["/marcador"];
        let su = node.iso_record as usize + 33 + "MARCADOR.;1".len();
        let px = usize::from(img.bytes[su + 2]);
        let mut repl = mr_fs_iso::susp::entry(b"CL", &mr_fs_iso::susp::both(node.extents[0]));
        repl.extend(mr_fs_iso::susp::entry(b"PD", &vec![0; px - repl.len() - 4]));
        img.bytes[su..su + px].copy_from_slice(&repl);
        let (src, vol) = open_bytes(tmp.path(), "cl.iso", &img.bytes);
        for (k, paths) in [&[][..], &["/marcador"][..]].iter().enumerate() {
            let to = tmp.path().join(format!("cl{k}"));
            let s = extract_all(&src, &vol, &to, paths);
            assert_eq!(s.failed.len(), 1, "{s:?}");
            assert_eq!(s.failed[0].0, "/marcador");
            assert!(!to.join("marcador").exists());
            assert_eq!(s.files.len(), 1 - k);
        }
    }

    #[test]
    fn the_main_file_keeps_its_name_and_the_associated_one_gets_a_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = Builder::new(Options {
            joliet: false,
            rock_ridge: false,
            ..Options::default()
        });
        let r = b.root();
        b.file(r, "a1.txt", &content(1, 50));
        b.file(r, "a2.txt", &content(2, 700));
        let mut img = b.finish();
        let at = img.nodes["/a1.txt"].iso_record as usize;
        img.bytes[at + 34] = b'2';
        img.bytes[at + 25] |= 0x04;
        let (src, vol) = open_bytes(tmp.path(), "aso.iso", &img.bytes);
        let to = tmp.path().join("aso");
        let s = extract_all(&src, &vol, &to, &[]);
        assert_eq!(s.files.len(), 2);
        assert_eq!(std::fs::read(to.join("A2.TXT")).unwrap(), content(2, 700));
        assert_eq!(
            std::fs::read(to.join("A2 (asociado).TXT")).unwrap(),
            content(1, 50)
        );
        let to = tmp.path().join("uno");
        extract_all(&src, &vol, &to, &["/A2.TXT"]);
        assert_eq!(std::fs::read(to.join("A2.TXT")).unwrap(), content(2, 700));
    }
}
