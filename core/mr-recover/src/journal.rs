//! Diario de la recuperación: JSON Lines UTF-8, una línea por acontecimiento, escrita entera de
//! una vez y vaciada al momento (si la ejecución se corta, todo lo escrito es válido). Formato
//! estable y versionado en `docs/formatos/diario-recuperacion.md` ([`JOURNAL_VERSION`]); los
//! informes TXT/CSV/HTML (#27) se derivan de él.
//!
//! El fichero se crea en exclusiva (nunca se sustituye uno existente) y nunca en el origen.
//!
//! Integridad (#27): el diario lleva la cuenta de sus líneas y el SHA-256 de todos los bytes
//! escritos; la línea `fin` da los dos (`lineas` y `resumen_sha256`) para que un lector detecte una
//! línea editada, quitada o añadida. Es una comprobación de integridad, no de autenticidad: quien
//! edite el diario a propósito puede recalcular el resumen.

use std::io::Write;
use std::path::{Path, PathBuf};

use mr_common::{HashAlgorithm, MultiHasher};

/// Versión del esquema del diario.
pub const JOURNAL_VERSION: u64 = 1;
/// Carpeta del diario dentro del destino por defecto.
pub const JOURNAL_FOLDER: &str = "MemRescue-registro";

/// Diario abierto.
pub struct Journal {
    file: std::fs::File,
    path: PathBuf,
    lines: u64,
    /// SHA-256 de los bytes escritos hasta ahora (líneas completas con su salto de línea).
    digest: MultiHasher,
}

impl Journal {
    /// Crea el diario en `path` (en exclusiva; el directorio padre se crea si falta).
    pub fn create(path: &Path) -> std::io::Result<Journal> {
        if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(p)?;
        }
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(path)?;
        Ok(Journal {
            file,
            path: path.to_path_buf(),
            lines: 0,
            digest: MultiHasher::new(&[HashAlgorithm::Sha256]),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lines(&self) -> u64 {
        self.lines
    }

    /// Añade una línea (un objeto JSON sin saltos de línea) y la vacía al sistema.
    pub fn line(&mut self, json: &str) -> std::io::Result<()> {
        debug_assert!(!json.contains('\n'));
        let mut b = Vec::with_capacity(json.len() + 1);
        b.extend_from_slice(json.as_bytes());
        b.push(b'\n');
        self.file.write_all(&b)?;
        self.file.flush()?;
        self.digest.update(&b);
        self.lines += 1;
        Ok(())
    }

    /// SHA-256 (hexadecimal en minúsculas) de todas las líneas escritas hasta ahora; el cálculo
    /// vuelve a empezar después (se pide una vez, para la línea `fin`).
    pub fn digest(&mut self) -> String {
        let d = std::mem::replace(&mut self.digest, MultiHasher::new(&[HashAlgorithm::Sha256]));
        d.finish()
            .into_iter()
            .next()
            .map(|(_, h)| h)
            .unwrap_or_default()
    }

    /// Sincroniza con el disco (al final y en la cancelación).
    pub fn sync(&mut self) -> std::io::Result<()> {
        self.file.sync_all()
    }
}
