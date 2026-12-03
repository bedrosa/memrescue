//! RAID virtual (#82, M5): configuración TOML, apertura de los miembros con la política de rutas
//! del motor, el RAID como origen (particiones, NTFS, visor, hashes), exportación de rangos con
//! mapa de validez y verificación de paridad como tareas cancelables. Ver `mr_raid`,
//! `docs/formatos/raid.md` y ADR-031.

use crate::task::{Task, TaskContext};
use crate::{create_output, ApiError, Meta, OpenOptions, OpenSource, Result, Source};
use mr_common::{HashAlgorithm, MultiHasher};
use mr_io::resilient::{read_range, OnError, ReadPolicy, ReadReport};
use mr_io::{BlockDevice, ImageFormat, NullDevice};
use mr_raid::{ParityOptions, ParityReport, RaidConfig, RaidDevice, RaidError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

impl From<RaidError> for ApiError {
    fn from(e: RaidError) -> Self {
        match e {
            RaidError::Config(m) => ApiError::InvalidArgument(format!("RAID: {m}")),
            RaidError::Io(mr_io::IoError::Cancelled) => ApiError::Cancelled,
            RaidError::Io(io) => ApiError::Io(io),
        }
    }
}

/// Opciones de apertura de un RAID virtual.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RaidOpenOptions {
    /// Tamaño de sector de los miembros si la configuración no lo fija (0 = el nativo de cada
    /// imagen).
    pub sector_size: u32,
}

/// RAID abierto: el origen que lo presenta y el dispositivo (contadores, verificación).
pub struct OpenedRaid {
    pub source: Source,
    pub raid: Arc<RaidDevice>,
    /// Ruta canónica de cada miembro (`None` = ausente).
    pub member_paths: Vec<Option<PathBuf>>,
}

/// Lee y valida un fichero de configuración (≤ 1 MiB, ruta admitida por la política del motor).
pub fn raid_load_config(path: impl AsRef<Path>) -> Result<RaidConfig> {
    let canon = mr_io::path_policy::admit(path.as_ref())?;
    let f = mr_io::path_policy::open_regular_file(&canon)?;
    let mut text = String::new();
    f.take(mr_raid::toml::MAX_TOML_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| {
            ApiError::InvalidArgument(format!(
                "RAID: no se puede leer la configuración {}: {e}",
                path.as_ref().display()
            ))
        })?;
    Ok(RaidConfig::from_toml(&text)?)
}

/// Ruta de un miembro: absoluta tal cual, relativa al directorio de la configuración.
fn member_path(base_dir: &Path, p: &str) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

/// Guarda la configuración en `out` (validada antes de escribir) con la política de
/// [`create_output`]: nunca sobre uno de los miembros que existan, escritura atómica y sin
/// sustituir un fichero existente salvo `overwrite`. Las rutas relativas de los miembros se
/// guardan tal cual (relativas al directorio de `out`).
pub fn raid_save_config(cfg: &RaidConfig, out: &Path, overwrite: bool) -> Result<PathBuf> {
    cfg.validate()?;
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Los miembros que existen son el «origen» que la salida nunca puede ser.
    let members: Vec<PathBuf> = cfg
        .members
        .iter()
        .filter_map(|m| m.path.as_deref())
        .map(|p| member_path(dir, p))
        .filter(|p| p.is_file())
        .collect();
    let guard: Source = Arc::new(OpenSource::new(
        Arc::new(NullDevice::new(0, 512)?),
        Meta {
            path: PathBuf::new(),
            format: ImageFormat::Raw,
            detected: ImageFormat::Raw,
            description: String::new(),
            segments: Vec::new(),
            range: None,
            external_files: members,
        },
    ));
    let mut w = create_output(&guard, out, overwrite)?;
    w.write_all(cfg.to_toml().as_bytes())
        .map_err(|e| ApiError::Io(mr_io::IoError::Io(e)))?;
    w.commit()
}

/// Abre los miembros de `cfg` (rutas relativas a `base_dir`) en solo lectura con la detección
/// de formato del motor (RAW, VHD, VHDX, VMDK) y construye el RAID. `config_path` (si se da)
/// queda como ruta del origen, de modo que ninguna extracción puede escribir sobre la
/// configuración ni sobre los miembros.
pub fn raid_open(
    cfg: &RaidConfig,
    base_dir: &Path,
    config_path: Option<&Path>,
    opts: RaidOpenOptions,
) -> Result<OpenedRaid> {
    cfg.validate()?;
    let sector_size = cfg.sector_size.unwrap_or(opts.sector_size);
    let mut devs: Vec<Option<Arc<dyn BlockDevice>>> = Vec::with_capacity(cfg.members.len());
    let mut member_paths = Vec::with_capacity(cfg.members.len());
    let mut protected = Vec::new();
    for (i, m) in cfg.members.iter().enumerate() {
        let Some(p) = &m.path else {
            devs.push(None);
            member_paths.push(None);
            continue;
        };
        let src = crate::open_with(
            member_path(base_dir, p),
            OpenOptions {
                sector_size,
                ..OpenOptions::default()
            },
        )
        .map_err(|e| match e {
            ApiError::Io(io) => ApiError::InvalidArgument(format!(
                "RAID: no se puede abrir el miembro {} ({p}): {io}",
                i + 1
            )),
            other => other,
        })?;
        let info = src.info();
        member_paths.push(Some(info.path.clone()));
        protected.push(info.path.clone());
        protected.extend(info.segments.iter().cloned());
        protected.extend(info.external_files.iter().cloned());
        devs.push(Some(src as Arc<dyn BlockDevice>));
    }
    let raid = Arc::new(RaidDevice::new(cfg, devs)?);
    let path = match config_path {
        Some(p) => std::fs::canonicalize(p).map_err(|e| {
            ApiError::InvalidArgument(format!(
                "RAID: no se puede resolver la configuración {}: {e}",
                p.display()
            ))
        })?,
        None => PathBuf::new(),
    };
    let source: Source = Arc::new(OpenSource::new(
        Arc::clone(&raid) as Arc<dyn BlockDevice>,
        Meta {
            path,
            format: ImageFormat::Raw,
            detected: ImageFormat::Raw,
            description: format!("RAID virtual: {}", raid.describe()),
            segments: Vec::new(),
            range: None,
            external_files: protected,
        },
    ));
    Ok(OpenedRaid {
        source,
        raid,
        member_paths,
    })
}

/// [`raid_load_config`] y [`raid_open`] con los miembros relativos al directorio del fichero.
pub fn raid_open_file(path: impl AsRef<Path>, opts: RaidOpenOptions) -> Result<OpenedRaid> {
    let path = path.as_ref();
    let cfg = raid_load_config(path)?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    raid_open(&cfg, dir, Some(path), opts)
}

/// Resultado de una exportación de rango.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeExport {
    /// Fichero escrito.
    pub path: PathBuf,
    /// Bytes escritos.
    pub bytes: u64,
    /// Estado de cada sector (lectura tolerante; los no fiables llevan el patrón de relleno).
    pub report: ReadReport,
    /// SHA-256 del contenido, solo si todos los sectores son fiables (nunca sobre relleno).
    pub sha256: Option<String>,
}

/// Exporta `count` sectores desde `lba` de `src` (p. ej. un RAID virtual) a `out` con la
/// política de [`create_output`]. Lectura tolerante: lo que no se puede leer ni reconstruir se
/// escribe con el patrón `BAD!` y queda en el mapa de validez del informe. Progreso en sectores;
/// al cancelar no queda ninguna salida ([`ApiError::Cancelled`]).
pub fn raid_export_range(
    src: &Source,
    lba: u64,
    count: u64,
    out: &Path,
    overwrite: bool,
    ctx: &TaskContext,
) -> Result<RangeExport> {
    let total = src.sector_count();
    if count == 0 || lba.checked_add(count).is_none_or(|e| e > total) {
        return Err(ApiError::Io(mr_io::IoError::InvalidRange {
            lba,
            count,
            total,
        }));
    }
    let mut w = create_output(src, out, overwrite)?;
    let mut hasher = MultiHasher::new(&[HashAlgorithm::Sha256]);
    let mut bytes = 0u64;
    ctx.set_total(count);
    let policy = ReadPolicy {
        on_error: OnError::FillAndContinue,
        ..ReadPolicy::default()
    };
    let r = read_range(
        src.as_ref(),
        lba,
        count,
        &policy,
        |_, data, _| {
            w.write_all(data).map_err(mr_io::IoError::Io)?;
            hasher.update(data);
            bytes += data.len() as u64;
            Ok(())
        },
        |done, _| {
            ctx.set_done(done);
            !ctx.is_cancelled()
        },
    );
    let report = match r {
        Err(mr_io::IoError::Cancelled) => return Err(ApiError::Cancelled),
        other => other?,
    };
    let path = w.commit()?;
    let sha256 = report
        .map
        .all_trustworthy()
        .then(|| hasher.finish().remove(0).1);
    Ok(RangeExport {
        path,
        bytes,
        report,
        sha256,
    })
}

/// Lanza [`raid_export_range`] en segundo plano (la salida se comprueba antes de lanzarla).
pub fn start_raid_export_task(
    src: Source,
    lba: u64,
    count: u64,
    out: PathBuf,
    overwrite: bool,
) -> Result<Arc<Task<RangeExport>>> {
    crate::check_output_path(&src, &out)?;
    if !overwrite && out.exists() {
        return Err(ApiError::OutputExists(out));
    }
    Task::spawn(move |ctx| raid_export_range(&src, lba, count, &out, overwrite, ctx))
}

/// Verificación de paridad (diagnóstico; nunca corrige). Progreso en filas.
pub fn raid_verify_parity(
    raid: &RaidDevice,
    opts: &ParityOptions,
    ctx: &TaskContext,
) -> Result<ParityReport> {
    Ok(mr_raid::verify_parity(raid, opts, |done, total| {
        ctx.set_total(total);
        ctx.set_done(done);
        !ctx.is_cancelled()
    })?)
}

/// Lanza [`raid_verify_parity`] en segundo plano.
pub fn start_raid_verify_task(
    raid: Arc<RaidDevice>,
    opts: ParityOptions,
) -> Result<Arc<Task<ParityReport>>> {
    Task::spawn(move |ctx| raid_verify_parity(&raid, &opts, ctx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskState;
    use mr_raid::{Layout, Level, MemberSpec};

    /// RAID-5 left-symmetric de 3 miembros con bloques de 4 KiB y 8 filas, escrito a mano con
    /// la paridad XOR; el contenido lógico es `0..` bytes con un MBR al principio.
    fn write_raid5(dir: &Path) -> (Vec<u8>, RaidConfig) {
        let chunk = 4096usize;
        let rows = 8usize;
        let mut logical: Vec<u8> = (0..rows * 2 * chunk).map(|i| (i * 7 % 251) as u8).collect();
        // MBR con una partición de tipo 0x07 en LBA 8, 40 sectores.
        logical[..512].fill(0);
        let e = &mut logical[446..462];
        e[4] = 0x07;
        e[8..12].copy_from_slice(&8u32.to_le_bytes());
        e[12..16].copy_from_slice(&40u32.to_le_bytes());
        logical[510] = 0x55;
        logical[511] = 0xAA;
        let mut members = vec![vec![0u8; rows * chunk]; 3];
        for s in 0..rows {
            let p = 2 - s % 3;
            for d in 0..2 {
                let m = (p + 1 + d) % 3;
                let l = s * 2 + d;
                members[m][s * chunk..(s + 1) * chunk]
                    .copy_from_slice(&logical[l * chunk..(l + 1) * chunk]);
            }
            for i in 0..chunk {
                members[p][s * chunk + i] = (0..3)
                    .filter(|&m| m != p)
                    .fold(0, |x, m| x ^ members[m][s * chunk + i]);
            }
        }
        for (i, m) in members.iter().enumerate() {
            std::fs::write(dir.join(format!("d{i}.img")), m).unwrap();
        }
        let mut cfg = RaidConfig::new(
            Level::Raid5,
            (0..3)
                .map(|i| MemberSpec::path(format!("d{i}.img")))
                .collect(),
        );
        cfg.layout = Some(Layout::LeftSymmetric);
        cfg.chunk_bytes = Some(chunk as u64);
        (logical, cfg)
    }

    #[test]
    fn save_open_partitions_export_and_verify() {
        let dir = tempfile::tempdir().unwrap();
        let (logical, mut cfg) = write_raid5(dir.path());
        cfg.members[1] = MemberSpec::missing();
        let conf = dir.path().join("raid.toml");
        raid_save_config(&cfg, &conf, false).unwrap();
        assert!(matches!(
            raid_save_config(&cfg, &conf, false),
            Err(ApiError::OutputExists(_))
        ));
        // Nunca sobre un miembro.
        assert!(raid_save_config(&cfg, &dir.path().join("d0.img"), true).is_err());
        assert_eq!(raid_load_config(&conf).unwrap(), cfg);

        let r = raid_open_file(&conf, RaidOpenOptions::default()).unwrap();
        assert_eq!(r.source.size() as usize, logical.len());
        assert!(r
            .source
            .info()
            .description
            .contains("RAID-5 left-symmetric"));
        assert!(r.member_paths[1].is_none());
        let t = crate::partitions(r.source.as_ref()).unwrap();
        assert_eq!(t.partitions.len(), 1);
        assert_eq!(
            (t.partitions[0].start_lba, t.partitions[0].sector_count),
            (8, 40)
        );

        // Exportación con el miembro 2 ausente: todo reconstruido y con SHA-256.
        let out = dir.path().join("rango.bin");
        let ex =
            raid_export_range(&r.source, 8, 40, &out, false, &TaskContext::detached()).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), logical[8 * 512..48 * 512]);
        assert!(ex.report.map.all_trustworthy());
        assert_eq!(ex.bytes, 40 * 512);
        assert!(ex.sha256.is_some());
        assert!(r.raid.stats().reconstructed_sectors > 0);
        // Nunca sobre un miembro ni sobre la configuración.
        for p in ["d0.img", "raid.toml"] {
            assert!(raid_export_range(
                &r.source,
                0,
                1,
                &dir.path().join(p),
                true,
                &TaskContext::detached()
            )
            .is_err());
        }
        // Tarea.
        let out2 = dir.path().join("todo.bin");
        let task = start_raid_export_task(
            r.source.clone(),
            0,
            r.source.sector_count(),
            out2.clone(),
            false,
        )
        .unwrap();
        let ex = task.wait().unwrap();
        assert_eq!(task.state(), TaskState::Completed);
        assert_eq!(std::fs::read(&out2).unwrap(), logical);
        assert_eq!(ex.report.map.total(), r.source.sector_count());
        // Verificación: con un ausente, ninguna fila es verificable.
        let rep = start_raid_verify_task(r.raid.clone(), ParityOptions::default())
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(rep.rows_unverifiable, 8);
    }

    #[test]
    fn unrecoverable_sectors_are_exported_as_fill_without_hash() {
        let dir = tempfile::tempdir().unwrap();
        let (logical, mut cfg) = write_raid5(dir.path());
        // Dos miembros ausentes: solo los bloques del miembro 0 son legibles.
        cfg.members[1] = MemberSpec::missing();
        cfg.members[2] = MemberSpec::missing();
        let r = raid_open(&cfg, dir.path(), None, RaidOpenOptions::default()).unwrap();
        let out = dir.path().join("x.bin");
        let ex =
            raid_export_range(&r.source, 0, 16, &out, false, &TaskContext::detached()).unwrap();
        assert!(ex.sha256.is_none());
        let written = std::fs::read(&out).unwrap();
        // Fila 0: miembro 0 guarda el dato 0 (sectores 0..8); el dato 1 (miembro 1) es ilegible.
        assert_eq!(written[..4096], logical[..4096]);
        assert!(written[4096..].chunks(4).all(|c| c == b"BAD!"));
        assert_eq!(ex.report.map.count(mr_io::SectorState::Unreadable), 8);
        // Verificar un RAID-0 es un error de argumento; un fichero mal formado también.
        let bad = dir.path().join("mal.toml");
        std::fs::write(&bad, "format = \"memrescue-raid\"\nversion = 9\n").unwrap();
        assert!(matches!(
            raid_load_config(&bad),
            Err(ApiError::InvalidArgument(_))
        ));
        let mut cfg0 = RaidConfig::new(
            Level::Raid0,
            vec![MemberSpec::path("d0.img"), MemberSpec::path("d1.img")],
        );
        cfg0.chunk_bytes = Some(4096);
        let r0 = raid_open(&cfg0, dir.path(), None, RaidOpenOptions::default()).unwrap();
        assert!(matches!(
            raid_verify_parity(
                &r0.raid,
                &ParityOptions::default(),
                &TaskContext::detached()
            ),
            Err(ApiError::InvalidArgument(_))
        ));
        // Un miembro que no existe.
        let mut cfg1 = cfg0.clone();
        cfg1.members[1] = MemberSpec::path("no-existe.img");
        assert!(raid_open(&cfg1, dir.path(), None, RaidOpenOptions::default()).is_err());
    }
}
