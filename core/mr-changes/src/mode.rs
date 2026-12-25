//! Modo global de solo lectura (IM-08, ADR-045).
//!
//! Un único interruptor por proceso, **activado por defecto**. Mientras está activado, toda
//! operación de este crate que modifica un conjunto de cambios (escribir, deshacer, rehacer,
//! puntos de restauración, consolidar, descartar) o escribe un fichero (guardar el conjunto de
//! cambios, exportar una imagen, desbordar datos a disco) falla con
//! [`ChangeError::ReadOnly`] antes de tocar nada. Leer, comparar y cargar un fichero de cambios
//! siempre están permitidos. La exportación lo vuelve a consultar en cada bloque: si se activa a
//! mitad, se detiene y no publica nada.
//!
//! La interfaz y la CLI lo consultan con [`is_read_only`] y lo cambian con [`set_read_only`]
//! (a través de `mr-api`). Nunca habilita escribir en un origen: eso no existe en este crate
//! (M12).

use std::sync::atomic::{AtomicBool, Ordering};

use crate::ChangeError;

static READ_ONLY: AtomicBool = AtomicBool::new(true);

/// Operaciones que el modo de solo lectura bloquea.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteOp {
    /// Escribir bytes en la superposición.
    Edit,
    Undo,
    Redo,
    /// Crear o borrar un punto de restauración.
    RestorePoint,
    /// Ir a un punto de restauración o a una posición del historial.
    Restore,
    /// Consolidar el historial.
    Flatten,
    /// Descartar todos los cambios.
    Discard,
    /// Guardar el fichero de cambios.
    Save,
    /// Exportar una imagen nueva.
    Export,
    /// Desbordar datos de sectores a la carpeta de trabajo.
    Spill,
}

impl WriteOp {
    /// Nombre estable (JSON, registros).
    pub fn name(self) -> &'static str {
        match self {
            WriteOp::Edit => "edit",
            WriteOp::Undo => "undo",
            WriteOp::Redo => "redo",
            WriteOp::RestorePoint => "restore_point",
            WriteOp::Restore => "restore",
            WriteOp::Flatten => "flatten",
            WriteOp::Discard => "discard",
            WriteOp::Save => "save",
            WriteOp::Export => "export",
            WriteOp::Spill => "spill",
        }
    }
}

impl std::fmt::Display for WriteOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            WriteOp::Edit => "modificar sectores",
            WriteOp::Undo => "deshacer",
            WriteOp::Redo => "rehacer",
            WriteOp::RestorePoint => "crear o borrar puntos de restauración",
            WriteOp::Restore => "volver a un punto de restauración",
            WriteOp::Flatten => "consolidar el historial",
            WriteOp::Discard => "descartar los cambios",
            WriteOp::Save => "guardar el fichero de cambios",
            WriteOp::Export => "exportar una imagen",
            WriteOp::Spill => "desbordar cambios a disco",
        })
    }
}

/// `true` si el modo de solo lectura está activado (valor inicial: `true`).
pub fn is_read_only() -> bool {
    READ_ONLY.load(Ordering::SeqCst)
}

/// Activa (`true`) o desactiva (`false`) el modo de solo lectura. Devuelve el valor anterior.
pub fn set_read_only(on: bool) -> bool {
    READ_ONLY.swap(on, Ordering::SeqCst)
}

/// Falla con [`ChangeError::ReadOnly`] si el modo de solo lectura está activado.
pub fn ensure_writable(op: WriteOp) -> Result<(), ChangeError> {
    if is_read_only() {
        Err(ChangeError::ReadOnly(op))
    } else {
        Ok(())
    }
}

/// Serializa las pruebas de este crate que cambian el modo global (es de todo el proceso).
#[cfg(test)]
pub(crate) fn test_guard(read_only: bool) -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_read_only(read_only);
    g
}
