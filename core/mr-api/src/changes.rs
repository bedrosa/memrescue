//! Cambios diferidos (#101, ADR-045): sesión de cambios sobre un origen, fichero de cambios,
//! exportación a una imagen nueva y modo global de solo lectura.
//!
//! Nunca se escribe en el origen. Las dos únicas salidas son el fichero de cambios y la imagen
//! exportada, ambas con [`create_output`] (nunca el origen, sus segmentos ni sus ficheros externos,
//! nunca un dispositivo ni un directorio, temporal y publicación atómica). La exportación nunca
//! sustituye un fichero existente; el fichero de cambios solo sustituye a otro fichero de cambios
//! y solo con `overwrite`. El modo de solo lectura ([`mr_changes::mode`]) se comprueba antes de
//! crear ningún fichero.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use mr_changes::{ensure_writable, WriteOp};
use mr_changes::{ChangeError, ChangeLayer, ExportOptions, ExportReport, Limits, SaveReport};
use mr_io::BlockDevice;

use crate::task::{Task, TaskContext};
use crate::{check_output_path, create_output, ApiError, Meta, OpenSource, Result, Source};

impl From<ChangeError> for ApiError {
    fn from(e: ChangeError) -> Self {
        match e {
            ChangeError::Io(io) => ApiError::Io(io),
            ChangeError::Cancelled => ApiError::Cancelled,
            other => ApiError::InvalidArgument(other.to_string()),
        }
    }
}

/// `true` si el modo global de solo lectura está activado (lo está al iniciar el proceso).
pub fn read_only_mode() -> bool {
    mr_changes::is_read_only()
}

/// Activa o desactiva el modo global de solo lectura; devuelve el valor anterior. Desactivarlo
/// solo permite modificar conjuntos de cambios, guardarlos y exportar imágenes nuevas: nunca
/// escribir en un origen.
pub fn set_read_only_mode(on: bool) -> bool {
    mr_changes::set_read_only(on)
}

/// Conjunto de cambios abierto sobre un origen. Las consultas usan [`ChangeSession::layer`] y
/// las modificaciones [`ChangeSession::layer_mut`]; todas las que modifican comprueban el modo de
/// solo lectura.
pub struct ChangeSession {
    src: Source,
    layer: RwLock<ChangeLayer>,
}

impl ChangeSession {
    pub fn source(&self) -> &Source {
        &self.src
    }

    pub fn layer(&self) -> RwLockReadGuard<'_, ChangeLayer> {
        self.layer.read().unwrap_or_else(|p| p.into_inner())
    }

    pub fn layer_mut(&self) -> RwLockWriteGuard<'_, ChangeLayer> {
        self.layer.write().unwrap_or_else(|p| p.into_inner())
    }
}

/// Valida la carpeta de desbordamiento: un directorio existente que no es un dispositivo y donde
/// un fichero nuevo no sería el origen (la misma comprobación que cualquier salida).
fn check_limits(src: &Source, limits: &Limits) -> Result<()> {
    if let Some(dir) = &limits.spill_dir {
        if !dir.is_dir() {
            return Err(ApiError::InvalidArgument(format!(
                "la carpeta de trabajo {} no es un directorio",
                dir.display()
            )));
        }
        check_output_path(src, &dir.join(".mrchanges-comprobacion.mrspill"))?;
    }
    Ok(())
}

/// Conjunto de cambios vacío sobre `src`.
pub fn changes_new(src: &Source, limits: Limits) -> Result<Arc<ChangeSession>> {
    check_limits(src, &limits)?;
    let layer = ChangeLayer::new(src.device().clone(), &src.info().description, limits)?;
    Ok(Arc::new(ChangeSession {
        src: Arc::clone(src),
        layer: RwLock::new(layer),
    }))
}

/// Carga y valida un fichero de cambios de `src` (permitido también en modo de solo lectura).
pub fn changes_load(src: &Source, path: &Path, limits: Limits) -> Result<Arc<ChangeSession>> {
    check_limits(src, &limits)?;
    let layer = ChangeLayer::load(src.device().clone(), path, limits)?;
    Ok(Arc::new(ChangeSession {
        src: Arc::clone(src),
        layer: RwLock::new(layer),
    }))
}

/// Guarda el conjunto de cambios completo en `path` con [`create_output`]. Si `path` existe, solo
/// se sustituye con `overwrite` y si es un fichero de cambios (firma `MRCHANGE`).
pub fn changes_save(session: &ChangeSession, path: &Path, overwrite: bool) -> Result<SaveReport> {
    ensure_writable(WriteOp::Save)?;
    if std::fs::symlink_metadata(path).is_ok() {
        if !overwrite {
            return Err(ApiError::OutputExists(path.to_path_buf()));
        }
        let mut head = [0u8; 8];
        let is_changes = std::fs::File::open(path)
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head))
            .is_ok()
            && mr_changes::format::has_magic(&head);
        if !is_changes {
            return Err(ApiError::InvalidArgument(format!(
                "{} existe y no es un fichero de cambios: no se sustituye",
                path.display()
            )));
        }
    }
    let out = create_output(&session.src, path, overwrite)?;
    let mut publish_err = None;
    let r = session.layer_mut().save(out, |o| {
        o.commit().map_err(|e| {
            let m = e.to_string();
            publish_err = Some(e);
            std::io::Error::other(m)
        })
    });
    match (r, publish_err) {
        (Ok(rep), _) => Ok(rep),
        (Err(_), Some(e)) => Err(e),
        (Err(e), None) => Err(e.into()),
    }
}

/// Exporta la vista combinada a una imagen RAW **nueva** en `out` (nunca sustituye un fichero
/// existente; nunca el origen ni un dispositivo). Progreso en sectores; cancelable.
pub fn changes_export(
    session: &ChangeSession,
    out: &Path,
    opts: &ExportOptions,
    ctx: &TaskContext,
) -> Result<ExportReport> {
    ensure_writable(WriteOp::Export)?;
    let mut o = create_output(&session.src, out, false)?;
    let report = session.layer().export(&mut o, opts, &mut |done, total| {
        ctx.set_total(total);
        ctx.set_done(done);
        !ctx.is_cancelled()
    })?;
    o.commit()?;
    Ok(report)
}

/// Lanza [`changes_export`] en segundo plano.
pub fn start_changes_export_task(
    session: Arc<ChangeSession>,
    out: PathBuf,
    opts: ExportOptions,
) -> Result<Arc<Task<ExportReport>>> {
    Task::spawn(move |ctx| changes_export(&session, &out, &opts, ctx))
}

struct SessionDevice(Arc<ChangeSession>);

impl BlockDevice for SessionDevice {
    fn size(&self) -> u64 {
        self.0.layer().size()
    }
    fn sector_size(&self) -> u32 {
        self.0.layer().sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> mr_io::Result<()> {
        self.0.layer().read_at(offset, buf)
    }
    fn allocation(&self, lba: u64, count: u64) -> mr_io::Result<Vec<mr_io::AllocationRun>> {
        self.0.layer().allocation(lba, count)
    }
}

/// La vista combinada (origen con los cambios) como origen de solo lectura, para el visor y los
/// lectores de sistemas de archivos. Conserva las rutas del origen, así que ninguna salida que se
/// valide contra esta vista puede ser el origen.
pub fn changes_source(session: &Arc<ChangeSession>) -> Source {
    let info = session.src.info();
    Arc::new(OpenSource::new(
        Arc::new(SessionDevice(Arc::clone(session))),
        Meta {
            path: info.path.clone(),
            format: info.format,
            detected: info.detected,
            description: format!("{} con cambios diferidos", info.description),
            segments: info.segments.clone(),
            range: info.range,
            external_files: info.external_files.clone(),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_changes::CombinedState;
    use mr_io::resilient::{OnError, ReadPolicy};

    /// El modo es de todo el proceso: las pruebas que lo cambian se serializan.
    fn guard(read_only: bool) -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_read_only_mode(read_only);
        g
    }

    fn image(dir: &Path) -> (PathBuf, Source, Vec<u8>) {
        let data: Vec<u8> = (0..64 * 512u32).map(|i| (i % 253) as u8).collect();
        let p = dir.join("origen.img");
        std::fs::write(&p, &data).unwrap();
        (p.clone(), crate::open_source(&p, 512).unwrap(), data)
    }

    #[test]
    fn create_save_load_export_and_never_touch_the_source() {
        let _g = guard(false);
        let dir = tempfile::tempdir().unwrap();
        let (img, src, data) = image(dir.path());
        let s = changes_new(&src, Limits::default()).unwrap();
        s.layer_mut().write(510, b"HOLA", "a").unwrap();
        s.layer_mut().create_restore_point("p").unwrap();
        s.layer_mut().write_sectors(3, &[0xEE; 512], "b").unwrap();
        // Fichero de cambios: nunca sobre el origen ni sobre otro fichero.
        assert!(changes_save(&s, &img, true).is_err());
        let other = dir.path().join("otro.txt");
        std::fs::write(&other, b"datos").unwrap();
        assert!(matches!(
            changes_save(&s, &other, true),
            Err(ApiError::InvalidArgument(_))
        ));
        let cs = dir.path().join("cambios.mrchg");
        changes_save(&s, &cs, false).unwrap();
        assert!(matches!(
            changes_save(&s, &cs, false),
            Err(ApiError::OutputExists(_))
        ));
        s.layer_mut().undo().unwrap();
        changes_save(&s, &cs, true).unwrap();
        // Carga: posición y puntos conservados.
        let l = changes_load(&src, &cs, Limits::default()).unwrap();
        assert_eq!(l.layer().position(), 1);
        assert_eq!(l.layer().restore_points()[0].name, "p");
        l.layer_mut().redo().unwrap();
        // Exportación: nunca sobre un fichero existente ni el origen.
        assert!(changes_export(
            &l,
            &img,
            &ExportOptions::default(),
            &TaskContext::detached()
        )
        .is_err());
        assert!(matches!(
            changes_export(&l, &cs, &ExportOptions::default(), &TaskContext::detached()),
            Err(ApiError::OutputExists(_))
        ));
        let out = dir.path().join("exportada.img");
        let t = start_changes_export_task(Arc::clone(&l), out.clone(), ExportOptions::default())
            .unwrap();
        let rep = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(t.progress(), (64, 64));
        assert!(rep.all_trustworthy());
        let mut expect = data.clone();
        expect[510..514].copy_from_slice(b"HOLA");
        expect[3 * 512..4 * 512].fill(0xEE);
        assert!(std::fs::read(&out).unwrap() == expect);
        assert_eq!(rep.bytes, expect.len() as u64);
        // El origen no cambió.
        assert!(std::fs::read(&img).unwrap() == data);
        // La vista combinada como origen: lee los cambios y protege las rutas del origen.
        let view = changes_source(&l);
        let b = crate::read_sectors(view.as_ref(), 0, 2).unwrap();
        assert_eq!(&b[510..514], b"HOLA");
        assert!(check_output_path(&view, &img).is_err());
        let (_, st) = l
            .layer()
            .read_mapped(
                0,
                4,
                &ReadPolicy {
                    on_error: OnError::FillAndContinue,
                    ..ReadPolicy::default()
                },
            )
            .unwrap();
        assert_eq!(st[0], CombinedState::Modified);
        assert_eq!(st[2], CombinedState::Source(mr_io::SectorState::Read));
    }

    #[test]
    fn read_only_mode_blocks_save_and_export_before_creating_files() {
        let dir = tempfile::tempdir().unwrap();
        let (img, src, _) = image(dir.path());
        let s = {
            let _g = guard(false);
            let s = changes_new(&src, Limits::default()).unwrap();
            s.layer_mut().write(0, &[1], "a").unwrap();
            s
        };
        let _g = guard(true);
        assert!(read_only_mode());
        let n = std::fs::read_dir(dir.path()).unwrap().count();
        let e = changes_save(&s, &dir.path().join("c.mrchg"), false).unwrap_err();
        assert!(e.to_string().contains("solo lectura"), "{e}");
        let e = changes_export(
            &s,
            &dir.path().join("x.img"),
            &ExportOptions::default(),
            &TaskContext::detached(),
        )
        .unwrap_err();
        assert!(e.to_string().contains("solo lectura"), "{e}");
        assert!(s.layer_mut().write(0, &[2], "b").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), n);
        // Cargar y leer siguen permitidos.
        let b = crate::read_sectors(changes_source(&s).as_ref(), 0, 1).unwrap();
        assert_eq!(b[0], 1);
        let _ = img;
    }

    #[test]
    fn spill_dir_is_validated() {
        let _g = guard(false);
        let dir = tempfile::tempdir().unwrap();
        let (img, src, _) = image(dir.path());
        let bad = Limits {
            spill_dir: Some(img.clone()),
            ..Limits::default()
        };
        assert!(changes_new(&src, bad).is_err());
        let ok = Limits {
            mem_budget: 512,
            spill_dir: Some(dir.path().to_path_buf()),
            ..Limits::default()
        };
        let s = changes_new(&src, ok).unwrap();
        s.layer_mut().write_sectors(0, &[3; 2048], "a").unwrap();
        assert!(s.layer().summary().spilled_bytes > 0);
    }
}
