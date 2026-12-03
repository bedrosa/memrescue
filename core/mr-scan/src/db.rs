//! Acceso a las tablas `scan_*` de la base de trabajo (esquema v2 de `mr-store`,
//! `docs/formatos/escaneo.md`). Todas las funciones reciben una conexión o una transacción del
//! llamador: el motor confirma cada lote (hallazgos, cobertura, cola, contadores y punto de control)
//! en una sola transacción.

use mr_store::rusqlite::{params, Connection, OptionalExtension};
use mr_store::{from_i64, to_i64};

use crate::ntfs::{BootHit, IndxHit, MetaHit};
use crate::plan::ScanMode;
use crate::runs::{Run, RunKind, GAP};
use crate::{Result, ScanError};

/// Sistema de archivos de las filas de esta versión.
pub const FS_NTFS: &str = "ntfs";
/// Máximo de filas de sectores no fiables por trabajo (los recuentos exactos van en `scan_area`).
pub const MAX_UNRELIABLE_ROWS: u64 = 100_000;

/// Fila de `scan_area`: parámetros y huella del origen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Area {
    pub start_byte: u64,
    pub end_byte: u64,
    pub chunk_bytes: u64,
    pub chunk_count: u64,
    pub mode: ScanMode,
    pub families: String,
    pub retries: u32,
    pub commit_chunks: u32,
    pub max_runs: u64,
    pub max_singletons: u64,
    pub source_path: String,
    pub source_size: u64,
    pub sector_size: u32,
}

/// Contadores confirmados (`scan_area`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub chunks_done: u64,
    pub chunks_sparse: u64,
    pub chunks_unreliable: u64,
    pub bytes_read: u64,
    pub sectors_unreadable: u64,
    pub sectors_skipped: u64,
    pub hits_file: u64,
    pub hits_file_bad: u64,
    pub hits_boot: u64,
    pub hits_indx: u64,
    pub hits_unverifiable: u64,
    pub rows_runs: u64,
    pub rows_singletons: u64,
    pub limit_reached: bool,
}

const COUNTER_COLS: &str = "chunks_done, chunks_sparse, chunks_unreliable, bytes_read, \
     sectors_unreadable, sectors_skipped, hits_file, hits_file_bad, hits_boot, hits_indx, \
     hits_unverifiable, rows_runs, rows_singletons, limit_reached";

fn i(v: u64) -> Result<i64> {
    Ok(to_i64(v)?)
}

fn u(v: i64) -> Result<u64> {
    Ok(from_i64(v)?)
}

pub fn insert_area(conn: &Connection, job: i64, a: &Area) -> Result<()> {
    conn.execute(
        "INSERT INTO scan_area (job_id, start_byte, end_byte, chunk_bytes, chunk_count, mode, families,
             retries, commit_chunks, max_runs, max_singletons, source_path, source_size, sector_size)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            job,
            i(a.start_byte)?,
            i(a.end_byte)?,
            i(a.chunk_bytes)?,
            i(a.chunk_count)?,
            a.mode.code(),
            a.families,
            a.retries,
            a.commit_chunks,
            i(a.max_runs)?,
            i(a.max_singletons)?,
            a.source_path,
            i(a.source_size)?,
            a.sector_size,
        ],
    )?;
    Ok(())
}

pub fn load_area(conn: &Connection, job: i64) -> Result<Area> {
    let row = conn
        .query_row(
            "SELECT start_byte, end_byte, chunk_bytes, chunk_count, mode, families, retries,
                    commit_chunks, max_runs, max_singletons, source_path, source_size, sector_size
             FROM scan_area WHERE job_id = ?1",
            [job],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, u32>(6)?,
                    r.get::<_, u32>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, u32>(12)?,
                ))
            },
        )
        .optional()?
        .ok_or(ScanError::NotAScan(job))?;
    Ok(Area {
        start_byte: u(row.0)?,
        end_byte: u(row.1)?,
        chunk_bytes: u(row.2)?,
        chunk_count: u(row.3)?,
        mode: ScanMode::from_code(&row.4)
            .ok_or_else(|| ScanError::Corrupt(format!("modo desconocido: {}", row.4)))?,
        families: row.5,
        retries: row.6,
        commit_chunks: row.7,
        max_runs: u(row.8)?,
        max_singletons: u(row.9)?,
        source_path: row.10,
        source_size: u(row.11)?,
        sector_size: row.12,
    })
}

pub fn load_counters(conn: &Connection, job: i64) -> Result<Counters> {
    let v: Vec<i64> = conn.query_row(
        &format!("SELECT {COUNTER_COLS} FROM scan_area WHERE job_id = ?1"),
        [job],
        |r| (0..14).map(|k| r.get::<_, i64>(k)).collect(),
    )?;
    Ok(Counters {
        chunks_done: u(v[0])?,
        chunks_sparse: u(v[1])?,
        chunks_unreliable: u(v[2])?,
        bytes_read: u(v[3])?,
        sectors_unreadable: u(v[4])?,
        sectors_skipped: u(v[5])?,
        hits_file: u(v[6])?,
        hits_file_bad: u(v[7])?,
        hits_boot: u(v[8])?,
        hits_indx: u(v[9])?,
        hits_unverifiable: u(v[10])?,
        rows_runs: u(v[11])?,
        rows_singletons: u(v[12])?,
        limit_reached: v[13] != 0,
    })
}

pub fn store_counters(conn: &Connection, job: i64, c: &Counters) -> Result<()> {
    conn.execute(
        "UPDATE scan_area SET chunks_done = ?2, chunks_sparse = ?3, chunks_unreliable = ?4,
             bytes_read = ?5, sectors_unreadable = ?6, sectors_skipped = ?7, hits_file = ?8,
             hits_file_bad = ?9, hits_boot = ?10, hits_indx = ?11, hits_unverifiable = ?12,
             rows_runs = ?13, rows_singletons = ?14, limit_reached = ?15
         WHERE job_id = ?1",
        params![
            job,
            i(c.chunks_done)?,
            i(c.chunks_sparse)?,
            i(c.chunks_unreliable)?,
            i(c.bytes_read)?,
            i(c.sectors_unreadable)?,
            i(c.sectors_skipped)?,
            i(c.hits_file)?,
            i(c.hits_file_bad)?,
            i(c.hits_boot)?,
            i(c.hits_indx)?,
            i(c.hits_unverifiable)?,
            i(c.rows_runs)?,
            i(c.rows_singletons)?,
            i64::from(c.limit_reached),
        ],
    )?;
    Ok(())
}

fn run_from_row(kind: RunKind, r: &mr_store::rusqlite::Row<'_>) -> mr_store::rusqlite::Result<Run> {
    Ok(Run {
        kind,
        record_size: r.get(0)?,
        anchor: r.get(1)?,
        first: r.get::<_, i64>(2)? as u64,
        last: r.get::<_, i64>(3)? as u64,
        valid: r.get::<_, i64>(4)? as u64,
        in_use: r.get::<_, i64>(5)? as u64,
        dirs: r.get::<_, i64>(6)? as u64,
        lsn_min: r.get::<_, i64>(7)? as u64,
        lsn_max: r.get::<_, i64>(8)? as u64,
    })
}

const RUN_COLS: &str =
    "record_size, anchor, num_first, num_last, valid, in_use, dirs, lsn_min, lsn_max";

/// Funde la corrida con las de la base que toca (misma clave, a distancia [`GAP`]). Las corridas
/// guardadas nunca se tocan entre sí, así que basta una pasada. Una corrida nueva que no cabe en
/// `max_runs` se descarta y se marca el límite.
pub fn merge_run(
    conn: &Connection,
    job: i64,
    r: &Run,
    c: &mut Counters,
    max_runs: u64,
) -> Result<()> {
    let lo = r.first.saturating_sub(GAP + 1);
    let hi = r.last.saturating_add(GAP + 1);
    let mut st = conn.prepare_cached(&format!(
        "SELECT {RUN_COLS}, id FROM scan_runs
         WHERE job_id = ?1 AND fs = ?2 AND kind = ?3 AND record_size = ?4 AND anchor = ?5
           AND num_last >= ?6 AND num_first <= ?7
         ORDER BY id"
    ))?;
    let found: Vec<(i64, Run)> = st
        .query_map(
            params![
                job,
                FS_NTFS,
                r.kind.code(),
                r.record_size,
                r.anchor,
                i(lo)?,
                i(hi)?
            ],
            |row| {
                let id: i64 = row.get(9)?;
                Ok((id, run_from_row(r.kind, row)?))
            },
        )?
        .collect::<std::result::Result<_, _>>()?;
    let mut merged = *r;
    for (_, x) in &found {
        merged = merged.merge(x);
    }
    match found.split_first() {
        None => {
            if c.rows_runs >= max_runs {
                c.limit_reached = true;
                return Ok(());
            }
            conn.execute(
                "INSERT INTO scan_runs (job_id, fs, kind, record_size, anchor, num_first, num_last,
                     valid, in_use, dirs, lsn_min, lsn_max)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    job,
                    FS_NTFS,
                    merged.kind.code(),
                    merged.record_size,
                    merged.anchor,
                    i(merged.first)?,
                    i(merged.last)?,
                    i(merged.valid)?,
                    i(merged.in_use)?,
                    i(merged.dirs)?,
                    merged.lsn_min as i64,
                    merged.lsn_max as i64,
                ],
            )?;
            c.rows_runs += 1;
        }
        Some(((keep, _), rest)) => {
            conn.execute(
                "UPDATE scan_runs SET num_first = ?2, num_last = ?3, valid = ?4, in_use = ?5,
                     dirs = ?6, lsn_min = ?7, lsn_max = ?8 WHERE id = ?1",
                params![
                    keep,
                    i(merged.first)?,
                    i(merged.last)?,
                    i(merged.valid)?,
                    i(merged.in_use)?,
                    i(merged.dirs)?,
                    merged.lsn_min as i64,
                    merged.lsn_max as i64,
                ],
            )?;
            for (id, _) in rest {
                conn.execute("DELETE FROM scan_runs WHERE id = ?1", [id])?;
                c.rows_runs -= 1;
            }
        }
    }
    Ok(())
}

/// Corridas de una clave que se solapan con los números `[lo, hi]` (`None` = todas).
pub fn runs_for_key(
    conn: &Connection,
    job: i64,
    kind: RunKind,
    record_size: u32,
    anchor: i64,
    range: Option<(u64, u64)>,
) -> Result<Vec<Run>> {
    let (lo, hi) = range.unwrap_or((0, i64::MAX as u64));
    let mut st = conn.prepare_cached(&format!(
        "SELECT {RUN_COLS} FROM scan_runs
         WHERE job_id = ?1 AND fs = ?2 AND kind = ?3 AND record_size = ?4 AND anchor = ?5
           AND num_last >= ?6 AND num_first <= ?7
         ORDER BY num_first"
    ))?;
    let v = st
        .query_map(
            params![
                job,
                FS_NTFS,
                kind.code(),
                record_size,
                anchor,
                i(lo)?,
                i(hi.min(i64::MAX as u64))?
            ],
            |row| run_from_row(kind, row),
        )?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}

/// Todas las corridas de una clase, en orden determinista (exportación y comparación).
pub fn all_runs(conn: &Connection, job: i64, kind: RunKind) -> Result<Vec<Run>> {
    let mut st = conn.prepare(&format!(
        "SELECT {RUN_COLS} FROM scan_runs WHERE job_id = ?1 AND kind = ?2
         ORDER BY record_size, anchor, num_first"
    ))?;
    let v = st
        .query_map(params![job, kind.code()], |row| run_from_row(kind, row))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}

/// Corridas válidas de un tamaño de registro cuyos registros se solapan con `[from, to)` bytes y
/// cuyo anclaje no es `except`.
pub fn foreign_runs_in(
    conn: &Connection,
    job: i64,
    record_size: u32,
    except: &[i64],
    from: i64,
    to: i64,
) -> Result<Vec<Run>> {
    let mut st = conn.prepare_cached(&format!(
        "SELECT {RUN_COLS} FROM scan_runs
         WHERE job_id = ?1 AND kind = 'file' AND record_size = ?2
           AND anchor + (num_last + 1) * record_size > ?3 AND anchor + num_first * record_size < ?4
         ORDER BY anchor, num_first"
    ))?;
    let v: Vec<Run> = st
        .query_map(params![job, record_size, from, to], |row| {
            run_from_row(RunKind::File, row)
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v.into_iter()
        .filter(|r| !except.contains(&r.anchor))
        .collect())
}

fn singleton_room(c: &mut Counters, max: u64) -> bool {
    if c.rows_singletons >= max {
        c.limit_reached = true;
        false
    } else {
        true
    }
}

pub fn insert_boot(
    conn: &Connection,
    job: i64,
    b: &BootHit,
    c: &mut Counters,
    max: u64,
) -> Result<()> {
    if !singleton_room(c, max) {
        return Ok(());
    }
    let n = conn.execute(
        "INSERT OR IGNORE INTO scan_boots (job_id, pos, bps, cluster_size, total_sectors, mft_lcn,
             mirr_lcn, record_size, index_size, serial)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            job,
            i(b.pos)?,
            b.bps,
            b.cluster_size,
            i(b.total_sectors)?,
            i(b.mft_lcn)?,
            i(b.mirr_lcn)?,
            b.record_size,
            b.index_size,
            b.serial as i64,
        ],
    )?;
    c.rows_singletons += n as u64;
    Ok(())
}

pub fn load_boots(conn: &Connection, job: i64) -> Result<Vec<BootHit>> {
    let mut st = conn.prepare(
        "SELECT pos, bps, cluster_size, total_sectors, mft_lcn, mirr_lcn, record_size, index_size, serial
         FROM scan_boots WHERE job_id = ?1 ORDER BY pos",
    )?;
    let v = st
        .query_map([job], |r| {
            Ok(BootHit {
                pos: r.get::<_, i64>(0)? as u64,
                bps: r.get(1)?,
                cluster_size: r.get(2)?,
                total_sectors: r.get::<_, i64>(3)? as u64,
                mft_lcn: r.get::<_, i64>(4)? as u64,
                mirr_lcn: r.get::<_, i64>(5)? as u64,
                record_size: r.get(6)?,
                index_size: r.get(7)?,
                serial: r.get::<_, i64>(8)? as u64,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}

/// Runs como texto `vcn:lcn:clústeres` separados por comas (`-` = disperso).
pub fn runs_text(runs: &[mr_fs_ntfs::runs::Run]) -> String {
    runs.iter()
        .map(|r| match r.lcn {
            Some(l) => format!("{}:{l}:{}", r.vcn, r.length),
            None => format!("{}:-:{}", r.vcn, r.length),
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub fn parse_runs_text(s: &str) -> Option<Vec<mr_fs_ntfs::runs::Run>> {
    if s.is_empty() {
        return Some(Vec::new());
    }
    s.split(',')
        .map(|t| {
            let mut p = t.split(':');
            let vcn = p.next()?.parse().ok()?;
            let lcn = match p.next()? {
                "-" => None,
                l => Some(l.parse().ok()?),
            };
            let length = p.next()?.parse().ok()?;
            Some(mr_fs_ntfs::runs::Run { vcn, lcn, length })
        })
        .collect()
}

pub fn insert_meta(
    conn: &Connection,
    job: i64,
    m: &MetaHit,
    c: &mut Counters,
    max: u64,
) -> Result<()> {
    if !singleton_room(c, max) {
        return Ok(());
    }
    let d = m.data.as_ref();
    let n = conn.execute(
        "INSERT OR IGNORE INTO scan_mft_meta (job_id, pos, record_size, anchor, number, sequence,
             flags, data_start_vcn, data_last_vcn, data_allocated, data_size, data_runs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            job,
            i(m.file.pos)?,
            m.file.record_size,
            m.file.anchor(),
            i(m.file.number)?,
            m.sequence,
            m.flags,
            d.map(|d| d.start_vcn as i64),
            d.map(|d| d.last_vcn as i64),
            d.map(|d| d.allocated as i64),
            d.map(|d| d.size as i64),
            d.map(|d| runs_text(&d.runs)),
        ],
    )?;
    c.rows_singletons += n as u64;
    Ok(())
}

/// Fila de `scan_mft_meta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaRow {
    pub pos: u64,
    pub record_size: u32,
    pub anchor: i64,
    pub number: u64,
    pub sequence: u16,
    pub flags: u16,
    pub data: Option<crate::ntfs::DataInfo>,
}

pub fn load_meta(conn: &Connection, job: i64, number: Option<u64>) -> Result<Vec<MetaRow>> {
    let mut st = conn.prepare(
        "SELECT pos, record_size, anchor, number, sequence, flags, data_start_vcn, data_last_vcn,
                data_allocated, data_size, data_runs
         FROM scan_mft_meta WHERE job_id = ?1 AND (?2 IS NULL OR number = ?2) ORDER BY pos",
    )?;
    let v = st
        .query_map(params![job, number.map(|n| n as i64)], |r| {
            let runs: Option<String> = r.get(10)?;
            let data = match (
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<i64>>(9)?,
                runs.as_deref().and_then(parse_runs_text),
            ) {
                (Some(a), Some(b), Some(al), Some(sz), Some(runs)) => Some(crate::ntfs::DataInfo {
                    start_vcn: a as u64,
                    last_vcn: b as u64,
                    allocated: al as u64,
                    size: sz as u64,
                    runs,
                }),
                _ => None,
            };
            Ok(MetaRow {
                pos: r.get::<_, i64>(0)? as u64,
                record_size: r.get(1)?,
                anchor: r.get(2)?,
                number: r.get::<_, i64>(3)? as u64,
                sequence: r.get(4)?,
                flags: r.get(5)?,
                data,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}

pub fn insert_indx(
    conn: &Connection,
    job: i64,
    x: &IndxHit,
    c: &mut Counters,
    max: u64,
) -> Result<()> {
    if !singleton_room(c, max) {
        return Ok(());
    }
    let n = conn.execute(
        "INSERT OR IGNORE INTO scan_indx (job_id, pos, size, vcn, owner_record, owner_seq, entries)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            job,
            i(x.pos)?,
            x.size,
            x.vcn as i64,
            x.owner.map(|o| o.0 as i64),
            x.owner.map(|o| o.1),
            x.entries,
        ],
    )?;
    c.rows_singletons += n as u64;
    Ok(())
}

/// Nodos `INDX` con dueño cuya posición está en `[from, to)`, como mucho `limit`.
pub fn indx_in(
    conn: &Connection,
    job: i64,
    from: i64,
    to: i64,
    limit: u64,
) -> Result<Vec<IndxHit>> {
    let mut st = conn.prepare_cached(
        "SELECT pos, size, vcn, owner_record, owner_seq, entries FROM scan_indx
         WHERE job_id = ?1 AND pos >= ?2 AND pos < ?3 AND owner_record IS NOT NULL
         ORDER BY pos LIMIT ?4",
    )?;
    let v = st
        .query_map(params![job, from, to, i(limit)?], |r| {
            Ok(IndxHit {
                pos: r.get::<_, i64>(0)? as u64,
                size: r.get(1)?,
                vcn: r.get::<_, i64>(2)? as u64,
                owner: Some((r.get::<_, i64>(3)? as u64, r.get(4)?)),
                entries: r.get(5)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}

/// Todos los nodos `INDX` (comparación y exportación).
pub fn all_indx(conn: &Connection, job: i64) -> Result<Vec<IndxHit>> {
    indx_in(conn, job, i64::MIN, i64::MAX, i64::MAX as u64).and_then(|mut v| {
        let mut st = conn.prepare(
            "SELECT pos, size, vcn, entries FROM scan_indx WHERE job_id = ?1 AND owner_record IS NULL ORDER BY pos",
        )?;
        let rest: Vec<IndxHit> = st
            .query_map([job], |r| {
                Ok(IndxHit {
                    pos: r.get::<_, i64>(0)? as u64,
                    size: r.get(1)?,
                    vcn: r.get::<_, i64>(2)? as u64,
                    owner: None,
                    entries: r.get(3)?,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        v.extend(rest);
        v.sort_by_key(|x| x.pos);
        Ok(v)
    })
}

pub fn add_unreliable(
    conn: &Connection,
    job: i64,
    lba: u64,
    count: u64,
    state: &str,
) -> Result<()> {
    let rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM scan_unreliable WHERE job_id = ?1",
        [job],
        |r| r.get(0),
    )?;
    if rows as u64 >= MAX_UNRELIABLE_ROWS {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO scan_unreliable (job_id, lba, count, state) VALUES (?1, ?2, ?3, ?4)",
        params![job, i(lba)?, i(count)?, state],
    )?;
    Ok(())
}

/// Tramos de sectores no fiables `(lba, sectores, estado)` ordenados.
pub fn unreliable(conn: &Connection, job: i64) -> Result<Vec<(u64, u64, String)>> {
    let mut st = conn.prepare(
        "SELECT lba, count, state FROM scan_unreliable WHERE job_id = ?1 ORDER BY lba, count",
    )?;
    let v = st
        .query_map([job], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                r.get::<_, i64>(1)? as u64,
                r.get(2)?,
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}

/// Añade los tramos `[first, end)` cubiertos por expansión, fusionándolos con los contiguos.
pub fn add_coverage(conn: &Connection, job: i64, first: u64, end: u64) -> Result<()> {
    let (mut a, mut b) = (i(first)?, i(end)?);
    let near: Vec<(i64, i64)> = conn
        .prepare_cached(
            "SELECT first_chunk, end_chunk FROM scan_coverage
             WHERE job_id = ?1 AND end_chunk >= ?2 AND first_chunk <= ?3",
        )?
        .query_map(params![job, a, b], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for (x, y) in near {
        a = a.min(x);
        b = b.max(y);
        conn.execute(
            "DELETE FROM scan_coverage WHERE job_id = ?1 AND first_chunk = ?2",
            params![job, x],
        )?;
    }
    conn.execute(
        "INSERT INTO scan_coverage (job_id, first_chunk, end_chunk) VALUES (?1, ?2, ?3)",
        params![job, a, b],
    )?;
    Ok(())
}

pub fn coverage(conn: &Connection, job: i64) -> Result<Vec<(u64, u64)>> {
    let mut st = conn.prepare(
        "SELECT first_chunk, end_chunk FROM scan_coverage WHERE job_id = ?1 ORDER BY first_chunk",
    )?;
    let v = st
        .query_map([job], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}

pub fn replace_queue(conn: &Connection, job: i64, queue: impl Iterator<Item = u64>) -> Result<()> {
    conn.execute("DELETE FROM scan_queue WHERE job_id = ?1", [job])?;
    let mut st = conn.prepare_cached("INSERT INTO scan_queue (job_id, chunk) VALUES (?1, ?2)")?;
    for c in queue {
        st.execute(params![job, i(c)?])?;
    }
    Ok(())
}

pub fn queue(conn: &Connection, job: i64) -> Result<Vec<u64>> {
    let mut st = conn.prepare("SELECT chunk FROM scan_queue WHERE job_id = ?1 ORDER BY chunk")?;
    let v = st
        .query_map([job], |r| Ok(r.get::<_, i64>(0)? as u64))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}
