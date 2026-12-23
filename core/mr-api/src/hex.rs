//! Editor hexadecimal (#98, `mr_hex`): plantillas de estructura aplicadas a un rango del origen y
//! búsqueda de cadenas y sectores especiales como tarea cancelable con progreso. Todo de solo
//! lectura; los sectores ilegibles o saltados nunca se interpretan ni producen coincidencias.

use std::path::Path;
use std::sync::Arc;

use mr_hex::{SearchOptions, SearchReport, SearchStatus, SearchTarget, Template, Validity};
use mr_io::resilient::{OnError, ReadPolicy};
use mr_io::{BlockDevice, SectorState};

use crate::task::{Task, TaskContext};
use crate::{ApiError, Result, Source};

/// Resultado de [`hex_decode`]: bytes leídos, estado de cada sector y nodos de la plantilla.
#[derive(Debug, Clone)]
pub struct HexDecodeResult {
    /// Desplazamiento en el origen del primer byte de `data`.
    pub offset: u64,
    pub data: Vec<u8>,
    /// Primer sector leído y estado de cada sector (el primero puede empezar antes de `offset`).
    pub first_lba: u64,
    pub states: Vec<SectorState>,
    /// Bytes no fiables de `data` (relativos a su inicio).
    pub validity: Validity,
    pub decoded: mr_hex::Decoded,
}

/// Lee una plantilla de usuario (como mucho [`mr_hex::template::MAX_TEMPLATE_BYTES`], UTF-8).
/// Un error de análisis se devuelve como [`ApiError::InvalidArgument`] con su línea y columna;
/// para el error tipado use [`Template::parse`].
pub fn hex_template_file(path: impl AsRef<Path>) -> Result<Template> {
    let path = path.as_ref();
    let meta = std::fs::metadata(path).map_err(mr_io::IoError::Io)?;
    let max = mr_hex::template::MAX_TEMPLATE_BYTES as u64;
    if meta.len() > max {
        return Err(ApiError::InvalidArgument(format!(
            "la plantilla {} mide {} bytes (máximo {max})",
            path.display(),
            meta.len()
        )));
    }
    let bytes = std::fs::read(path).map_err(mr_io::IoError::Io)?;
    let text = String::from_utf8(bytes).map_err(|_| {
        ApiError::InvalidArgument(format!("la plantilla {} no es UTF-8", path.display()))
    })?;
    Template::parse(&text).map_err(|e| ApiError::InvalidArgument(e.to_string()))
}

/// Aplica `template` a `length` bytes del origen desde `offset` (por defecto, el `length` de la
/// plantilla o un sector). La lectura es tolerante: los sectores ilegibles se marcan y la
/// plantilla nunca los interpreta. Si el rango pasa del final del origen se recorta (la
/// decodificación lo indica si le faltan bytes).
pub fn hex_decode(
    src: &dyn BlockDevice,
    template: &Template,
    offset: u64,
    length: Option<u64>,
    retries: u32,
) -> Result<HexDecodeResult> {
    let ss = u64::from(src.sector_size());
    let limit = src.sector_count() * ss;
    let len = length.or(template.default_length()).unwrap_or(ss);
    let max = (mr_hex::template::MAX_DECODE_BYTES as u64).min(mr_io::MAX_READ_REQUEST as u64);
    if len == 0 || len > max {
        return Err(ApiError::InvalidArgument(format!(
            "longitud {len} fuera de 1 a {max} bytes"
        )));
    }
    if offset >= limit {
        return Err(ApiError::InvalidArgument(format!(
            "desplazamiento {offset} fuera del origen ({limit} bytes en sectores completos)"
        )));
    }
    let end = offset.saturating_add(len).min(limit);
    let first_lba = offset / ss;
    let count = end.div_ceil(ss) - first_lba;
    let policy = ReadPolicy {
        retries,
        on_error: OnError::FillAndContinue,
        ..ReadPolicy::default()
    };
    let (sectors, states) = mr_io::resilient::read_sectors_mapped(src, first_lba, count, &policy)?;
    let skip = offset - first_lba * ss;
    let data = sectors[skip as usize..(skip + end - offset) as usize].to_vec();
    let validity = Validity::from_sectors(&states, src.sector_size(), skip, data.len() as u64);
    let decoded = template.decode(&data, &validity);
    Ok(HexDecodeResult {
        offset,
        data,
        first_lba,
        states,
        validity,
        decoded,
    })
}

/// Busca en el origen. Progreso en bytes; al cancelar devuelve el resultado parcial (estado
/// `Cancelled`) y la tarea termina como cancelada.
pub fn hex_search(
    src: &dyn BlockDevice,
    target: &SearchTarget,
    opts: &SearchOptions,
    ctx: &TaskContext,
) -> Result<SearchReport> {
    let r = mr_hex::search(src, target, opts, |done, total| {
        ctx.set_total(total);
        ctx.set_done(done);
        !ctx.is_cancelled()
    })
    .map_err(|e| match e {
        mr_hex::search::SearchError::Io(io) => ApiError::Io(io),
        mr_hex::search::SearchError::InvalidArgument(m) => ApiError::InvalidArgument(m),
    })?;
    if r.status == SearchStatus::Cancelled {
        ctx.finish_cancelled_with_result();
    }
    Ok(r)
}

/// Lanza [`hex_search`] en segundo plano.
pub fn start_hex_search_task(
    src: Source,
    target: SearchTarget,
    opts: SearchOptions,
) -> Result<Arc<Task<SearchReport>>> {
    Task::spawn(move |ctx| hex_search(src.as_ref(), &target, &opts, ctx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_hex::{Pattern, SpecialKind};
    use mr_io::{FaultyDevice, MemDevice};

    fn image() -> Vec<u8> {
        let mut d = vec![0u8; 64 * 512];
        d[510] = 0x55;
        d[511] = 0xAA;
        d[0x1BE] = 0x80;
        d[0x1BE + 4] = 0x07;
        d[0x1BE + 8..0x1BE + 12].copy_from_slice(&2048u32.to_le_bytes());
        d[0x1BE + 12..0x1BE + 16].copy_from_slice(&4096u32.to_le_bytes());
        d[5000..5007].copy_from_slice(b"memoria");
        d
    }

    #[test]
    fn decode_reads_the_range_and_marks_unreadable_sectors() {
        let dev = MemDevice::new(image(), 512).unwrap();
        let mbr = mr_hex::builtin("mbr").unwrap();
        let r = hex_decode(&dev, &mbr, 0, None, 1).unwrap();
        assert_eq!(r.data.len(), 512);
        assert_eq!(r.decoded.u64("partitions[0].lba_start"), Some(2048));
        assert_eq!(r.decoded.failed_checks(), 0);
        // Desplazamiento no alineado, cruzando un sector ilegible.
        let dev = FaultyDevice::new(MemDevice::new(image(), 512).unwrap()).with_bad([10]);
        let t = Template::parse("root struct t { a: u8[8] }").unwrap();
        let r = hex_decode(&dev, &t, 10 * 512 - 4, Some(8), 0).unwrap();
        assert_eq!((r.first_lba, r.states.len()), (9, 2));
        assert_eq!(r.validity.untrusted_ranges(), &[(4, 8)]);
        assert!(r.decoded.find("a[3]").unwrap().trusted);
        assert_eq!(
            r.decoded.find("a[4]").unwrap().value,
            Some(mr_hex::template::Value::Untrusted)
        );
        // Recorte al final y argumentos.
        let r = hex_decode(&dev, &t, 64 * 512 - 4, Some(8), 0).unwrap();
        assert_eq!(r.data.len(), 4);
        assert!(!r.decoded.complete);
        assert!(hex_decode(&dev, &t, 64 * 512, Some(8), 0).is_err());
        assert!(hex_decode(&dev, &t, 0, Some(0), 0).is_err());
    }

    #[test]
    fn template_file_errors_carry_the_position() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p.mrt");
        std::fs::write(&p, "root struct t {\n  x: u7\n}").unwrap();
        let e = hex_template_file(&p).unwrap_err().to_string();
        assert!(e.contains("línea 2, columna 6"), "{e}");
        std::fs::write(&p, "root struct t { x: u8 }").unwrap();
        assert_eq!(hex_template_file(&p).unwrap().root_name(), "t");
        std::fs::write(&p, [0xFFu8, 0xFE]).unwrap();
        assert!(hex_template_file(&p).is_err());
    }

    #[test]
    fn search_task_reports_progress_and_results() {
        let src =
            crate::source_from_device(Arc::new(MemDevice::new(image(), 512).unwrap()), "memoria");
        let t = start_hex_search_task(
            Arc::clone(&src),
            SearchTarget::Pattern(Pattern::ascii("MEMORIA", true).unwrap()),
            SearchOptions::default(),
        )
        .unwrap();
        let r = t.wait().unwrap();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(r.matches[0].offset, 5000);
        assert_eq!(t.progress(), (64 * 512, 64 * 512));
        let special = SearchTarget::Special {
            kinds: mr_hex::special::SpecialSet::parse_list("mbr").unwrap(),
            fill: Vec::new(),
        };
        let r = hex_search(
            src.as_ref(),
            &special,
            &SearchOptions::default(),
            &TaskContext::detached(),
        )
        .unwrap();
        assert_eq!(
            r.matches[0].kind,
            mr_hex::MatchKind::Special(SpecialKind::Mbr)
        );
        let ctx = TaskContext::detached();
        ctx.cancel_for_tests();
        let r = hex_search(src.as_ref(), &special, &SearchOptions::default(), &ctx).unwrap();
        assert_eq!(r.status, SearchStatus::Cancelled);
        let bad = SearchOptions {
            align: 0,
            ..SearchOptions::default()
        };
        assert!(matches!(
            hex_search(src.as_ref(), &special, &bad, &TaskContext::detached()),
            Err(ApiError::InvalidArgument(_))
        ));
    }
}
