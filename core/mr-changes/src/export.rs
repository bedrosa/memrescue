//! Exportación de la vista combinada a una imagen nueva (RAW sector a sector).
//!
//! El destino lo crea el llamador (en `mr-api`, `create_output` sin sustituir nunca: siempre un
//! fichero nuevo, nunca el origen ni un dispositivo). Aquí solo se escriben bytes en un
//! [`Write`]: el origen no se toca.

use std::io::Write;

use mr_io::resilient::{OnError, ReadPolicy};
use mr_io::{BlockDevice, IoError, MAX_READ_REQUEST};
use sha2::{Digest, Sha256};

use crate::mode::{ensure_writable, WriteOp};
use crate::{ChangeError, ChangeLayer, CombinedState, Result};

/// Máximo de tramos no fiables que guarda el informe (los recuentos siempre son exactos).
pub const MAX_REPORT_RUNS: usize = 100_000;

/// Opciones de la exportación.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// Política de lectura del origen. Por defecto, `FillAndContinue`: los sectores ilegibles se
    /// escriben con el patrón de relleno y se informan; con `Fail`, la exportación se detiene.
    pub policy: ReadPolicy,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            policy: ReadPolicy {
                on_error: OnError::FillAndContinue,
                ..ReadPolicy::default()
            },
        }
    }
}

/// Informe de la exportación.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// Bytes escritos (el tamaño del origen, incluidos los bytes finales que no completan un
    /// sector).
    pub bytes: u64,
    pub sectors: u64,
    /// Sectores modificados (fiables).
    pub modified: u64,
    /// Sectores escritos en parte sobre un sector no fiable del origen.
    pub modified_over_fill: u64,
    /// Sectores sin cambios cuyo origen no es fiable (relleno).
    pub source_untrusted: u64,
    /// Tramos `(lba, nº, estado)` no fiables (como mucho [`MAX_REPORT_RUNS`]).
    pub untrusted_runs: Vec<(u64, u64, CombinedState)>,
    pub runs_truncated: bool,
    /// Los bytes finales que no completan un sector no se pudieron leer (se escribió relleno).
    pub trailing_untrusted: bool,
    /// SHA-256 de lo escrito (incluye el relleno si lo hay: no es el hash de un contenido fiable
    /// salvo que todo sea fiable).
    pub sha256: String,
}

impl ExportReport {
    /// `true` si todo lo escrito es fiable.
    pub fn all_trustworthy(&self) -> bool {
        self.modified_over_fill == 0 && self.source_untrusted == 0 && !self.trailing_untrusted
    }
}

impl ChangeLayer {
    /// Escribe la vista combinada completa en `out`. `progress(hechos, total)` en sectores;
    /// `false` cancela ([`ChangeError::Cancelled`]). El modo de solo lectura se comprueba antes
    /// de cada bloque.
    pub fn export(
        &self,
        out: &mut dyn Write,
        opts: &ExportOptions,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<ExportReport> {
        ensure_writable(WriteOp::Export)?;
        let ss = u64::from(self.sector_size());
        let total = self.sector_count();
        let chunk =
            u64::from(opts.policy.chunk_sectors.max(1)).min((MAX_READ_REQUEST as u64 / ss).max(1));
        let mut sha = Sha256::new();
        let mut r = ExportReport {
            bytes: 0,
            sectors: total,
            modified: 0,
            modified_over_fill: 0,
            source_untrusted: 0,
            untrusted_runs: Vec::new(),
            runs_truncated: false,
            trailing_untrusted: false,
            sha256: String::new(),
        };
        let mut lba = 0u64;
        while lba < total {
            ensure_writable(WriteOp::Export)?;
            if !progress(lba, total) {
                return Err(ChangeError::Cancelled);
            }
            let n = chunk.min(total - lba);
            let (data, states) = self.read_mapped(lba, n, &opts.policy)?;
            out.write_all(&data)?;
            sha.update(&data);
            r.bytes += data.len() as u64;
            for (k, st) in states.iter().enumerate() {
                match st {
                    CombinedState::Modified => r.modified += 1,
                    CombinedState::ModifiedOverFill(_) => r.modified_over_fill += 1,
                    CombinedState::Source(s) if !s.is_trustworthy() => r.source_untrusted += 1,
                    CombinedState::Source(_) => {}
                }
                if !st.is_trustworthy() {
                    let l = lba + k as u64;
                    let len = r.untrusted_runs.len();
                    match r.untrusted_runs.last_mut() {
                        Some((s, c, prev)) if *prev == *st && *s + *c == l => *c += 1,
                        _ if len < MAX_REPORT_RUNS => r.untrusted_runs.push((l, 1, *st)),
                        _ => r.runs_truncated = true,
                    }
                }
            }
            lba += n;
        }
        let tail = self.size() - total * ss;
        if tail > 0 {
            ensure_writable(WriteOp::Export)?;
            let mut t = vec![0u8; tail as usize];
            if let Err(e) = self.source().read_at(total * ss, &mut t) {
                if opts.policy.on_error == OnError::Fail {
                    return Err(e.into());
                }
                for (i, b) in t.iter_mut().enumerate() {
                    *b = opts.policy.bad_fill[i % 4];
                }
                r.trailing_untrusted = true;
            }
            out.write_all(&t)?;
            sha.update(&t);
            r.bytes += tail;
        }
        out.flush().map_err(|e| ChangeError::Io(IoError::Io(e)))?;
        progress(total, total);
        r.sha256 = hex::encode(sha.finalize());
        Ok(r)
    }
}
