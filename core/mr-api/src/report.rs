//! Informes de la recuperación (#27) sobre `mr_report`: cada informe se escribe con la política de
//! salida común (temporal en el mismo directorio y publicación sin sustituir salvo petición
//! explícita, como [`crate::create_output`]) y nunca sobre los ficheros protegidos: el **diario**
//! del que se deriva y el **origen** que cita su cabecera (y, si se da, el origen abierto con sus
//! segmentos y ficheros externos).
//!
//! El origen citado en el diario se protege si se puede resolver; una ruta de dispositivo (que
//! nunca puede ser una salida) o una que ya no existe (no hay nada que sobrescribir) no se
//! comprueban; cualquier otro fallo al resolverla rechaza la salida (cierre ante la duda, como
//! `check_output_path`).

use std::path::{Path, PathBuf};

use mr_report::reader::{JournalReader, ReadOptions};
use mr_report::{LbaLookup, ReportFormat, ReportInfo, ReportOptions};

use crate::{ApiError, Result, Source};

/// Ficheros que un informe del diario `journal` nunca sustituye.
fn protected(journal: &Path, src: Option<&Source>) -> Result<Vec<PathBuf>> {
    mr_io::path_policy::check_lexical(&journal.to_string_lossy())?;
    let header = JournalReader::open(
        journal,
        ReadOptions {
            allow_incomplete: true,
            ..ReadOptions::default()
        },
    )?
    .header()
    .clone();
    let mut list = vec![journal.to_path_buf()];
    let origin = header.source_path;
    if !origin.is_empty() && mr_io::path_policy::check_lexical(&origin).is_ok() {
        match std::fs::canonicalize(&origin) {
            Ok(_) => list.push(PathBuf::from(&origin)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(ApiError::OutputNotVerifiable {
                    output: PathBuf::from(&origin),
                    reason: format!("no se puede resolver el origen que cita el diario: {e}"),
                })
            }
        }
    }
    if let Some(s) = src {
        let i = s.info();
        list.extend(
            std::iter::once(&i.path)
                .chain(&i.segments)
                .chain(&i.external_files)
                .filter(|p| !p.as_os_str().is_empty())
                .cloned(),
        );
    }
    Ok(list)
}

fn spill_dir(out: &Path) -> PathBuf {
    out.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn write_one(
    journal: &Path,
    format: ReportFormat,
    out: &Path,
    overwrite: bool,
    opts: &ReportOptions,
    prot: &[PathBuf],
) -> Result<ReportInfo> {
    let refs: Vec<&Path> = prot.iter().map(PathBuf::as_path).collect();
    let mut f = crate::create_output_against(&refs, out, overwrite)?;
    let info = mr_report::generate(journal, format, &mut f, opts, &spill_dir(out))?;
    f.commit()?;
    Ok(info)
}

/// Genera el informe `format` del diario `journal` en `out`. Sin `overwrite`, una salida que ya
/// existe es [`ApiError::OutputExists`]. `src`: el origen abierto, si se tiene (se protegen
/// también sus segmentos y ficheros externos). Un diario truncado, retocado o de otra versión es
/// [`ApiError::Report`] y no deja ningún fichero.
pub fn report_generate(
    journal: &Path,
    format: ReportFormat,
    out: &Path,
    overwrite: bool,
    opts: &ReportOptions,
    src: Option<&Source>,
) -> Result<ReportInfo> {
    let prot = protected(journal, src)?;
    write_one(journal, format, out, overwrite, opts, &prot)
}

/// Nombre por defecto del informe `format` del diario (`mr_report::default_name`).
pub fn report_default_name(journal: &Path, format: ReportFormat) -> String {
    mr_report::default_name(journal, format)
}

/// Genera todos los formatos en la carpeta `dir` (se crea si no existe) con sus nombres por
/// defecto. Sin `overwrite`, si alguna salida ya existe no se escribe ninguna.
pub fn report_generate_all(
    journal: &Path,
    dir: &Path,
    overwrite: bool,
    opts: &ReportOptions,
    src: Option<&Source>,
) -> Result<Vec<(PathBuf, ReportInfo)>> {
    mr_io::path_policy::check_lexical(&dir.to_string_lossy())?;
    let prot = protected(journal, src)?;
    // Se valida el diario una vez antes de crear nada.
    mr_report::verify(journal, opts)?;
    let outs: Vec<(ReportFormat, PathBuf)> = ReportFormat::ALL
        .into_iter()
        .map(|f| (f, dir.join(report_default_name(journal, f))))
        .collect();
    if !overwrite {
        if let Some((_, p)) = outs.iter().find(|(_, p)| p.exists()) {
            return Err(ApiError::OutputExists(p.clone()));
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| ApiError::Io(mr_io::IoError::Io(e)))?;
    outs.into_iter()
        .map(|(f, p)| write_one(journal, f, &p, overwrite, opts, &prot).map(|i| (p, i)))
        .collect()
}

/// Consulta inversa: tramos no fiables del diario en los sectores `[first, first + count)` del
/// origen (`mr_report::lookup_lba`).
pub fn report_lookup_lba(
    journal: &Path,
    first: u64,
    count: u64,
    max_hits: usize,
    opts: &ReportOptions,
) -> Result<LbaLookup> {
    mr_io::path_policy::check_lexical(&journal.to_string_lossy())?;
    Ok(mr_report::lookup_lba(
        journal, first, count, max_hits, opts,
    )?)
}

#[cfg(test)]
mod tests {
    use mr_fs_ntfs::stream::RangeState;
    use mr_report::model;
    use mr_vfs::{Category, DataState};

    /// Los códigos que valida el lector del diario son los del motor (sin depender de él).
    #[test]
    fn journal_codes_match_the_engine() {
        let ds: Vec<&str> = DataState::ALL.iter().map(|d| d.code()).collect();
        assert_eq!(ds, model::DATA_STATES);
        let rs: Vec<&str> = RangeState::ALL.iter().map(|r| r.code()).collect();
        assert_eq!(rs, model::RANGE_STATES);
        for (i, r) in RangeState::ALL.iter().enumerate() {
            assert_eq!(r.is_trustworthy(), i < model::TRUSTED_RANGE_STATES);
        }
        let cats: Vec<&str> = Category::ALL.iter().map(|c| c.code()).collect();
        assert_eq!(cats, model::CATEGORIES);
        assert_eq!(
            mr_recover::JOURNAL_VERSION,
            mr_report::reader::SUPPORTED_VERSION
        );
    }
}
