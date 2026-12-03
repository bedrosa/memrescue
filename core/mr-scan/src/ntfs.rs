//! Clasificador NTFS (INV-03 §8.4, SC-05): sectores de arranque, registros `FILE`/`BAAD` e índices
//! `INDX` en cualquier posición múltiplo de 512 bytes, reutilizando las reglas de `mr-fs-ntfs` sin
//! relajarlas (ADR-025): `parse_boot`, `FileRecord::parse` (fixups sin tolerancia) y `parse_block`.
//!
//! Sin E/S: recibe un tramo de bytes con el estado de cada sector y emite hallazgos. Un hallazgo
//! cuya ventana contiene un sector no fiable (`Unreadable` o `Skipped`) nunca se emite (invariante 2
//! de INV-03 §8.1, ADR-019): si la firma está en un sector fiable se cuenta como «no verificable»;
//! si la propia firma está en un sector no fiable es relleno y se ignora. Un hallazgo guarda
//! posiciones y campos, nunca bytes del origen.

use mr_fs_ntfs::attr::{types, AttrBody};
use mr_fs_ntfs::boot::{parse_boot, MAX_RECORD_SIZE, MIN_RECORD_SIZE};
use mr_fs_ntfs::index::{parse_block, valid_block_size};
use mr_fs_ntfs::record::FileRecord;
use mr_fs_ntfs::runs::{decode_runs, Run};
use mr_io::SectorState;

/// Paso del clasificador: los registros y sectores de arranque NTFS empiezan en múltiplos de 512 B.
pub const STEP: usize = 512;
/// Bytes que se leen tras el final de un tramo para completar las estructuras que empiezan en él
/// (el mayor registro o nodo admitido).
pub const OVERLAP: u64 = MAX_RECORD_SIZE as u64;
/// Máximo de runs de `$DATA` que se guardan de un registro de metadatos.
pub const MAX_META_RUNS: usize = 1024;
/// Números de registro de metadatos que se guardan uno a uno.
pub const META_RECORDS: u64 = 16;

/// Sector de arranque NTFS válido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootHit {
    pub pos: u64,
    pub bps: u32,
    pub cluster_size: u32,
    pub total_sectors: u64,
    pub mft_lcn: u64,
    pub mirr_lcn: u64,
    pub record_size: u32,
    pub index_size: u32,
    pub serial: u64,
}

/// Registro `FILE` válido (fixups y cabecera correctos) con su número propio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHit {
    pub pos: u64,
    pub record_size: u32,
    pub number: u64,
    pub in_use: bool,
    pub dir: bool,
    pub lsn: u64,
}

impl FileHit {
    /// Anclaje `posición − número × tamaño de registro`.
    pub fn anchor(&self) -> i64 {
        self.pos as i64 - (self.number as i64) * i64::from(self.record_size)
    }
}

/// Registro con firma `FILE` o `BAAD`, tamaño y número legibles, pero dañado (fixups, cabecera).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadHit {
    pub pos: u64,
    pub record_size: u32,
    pub number: u64,
}

impl BadHit {
    pub fn anchor(&self) -> i64 {
        self.pos as i64 - (self.number as i64) * i64::from(self.record_size)
    }
}

/// `$DATA` no residente sin nombre de un registro de metadatos (primera extensión).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataInfo {
    pub start_vcn: u64,
    pub last_vcn: u64,
    pub allocated: u64,
    pub size: u64,
    pub runs: Vec<Run>,
}

/// Registro de metadatos (números 0 a 15) con lo necesario para deducir la geometría.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaHit {
    pub file: FileHit,
    pub sequence: u16,
    pub flags: u16,
    pub data: Option<DataInfo>,
}

/// Nodo `INDX` válido de un índice de nombres.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndxHit {
    pub pos: u64,
    pub size: u32,
    pub vcn: u64,
    /// Directorio dueño: padre citado por la primera entrada con nombre.
    pub owner: Option<(u64, u16)>,
    pub entries: u32,
}

/// Hallazgos de un tramo.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Hits {
    pub boots: Vec<BootHit>,
    pub files: Vec<FileHit>,
    pub bad: Vec<BadHit>,
    pub meta: Vec<MetaHit>,
    pub indx: Vec<IndxHit>,
    /// Firmas en sectores fiables cuya ventana incluye sectores no fiables (no se emiten).
    pub unverifiable: u64,
}

/// Bytes de un tramo con el estado de cada sector del dispositivo.
pub struct Window<'a> {
    pub buf: &'a [u8],
    pub states: &'a [SectorState],
    pub sector_size: usize,
    /// Byte del origen que corresponde a `buf[0]`.
    pub base: u64,
    /// Bytes propios del tramo: solo se emiten hallazgos que empiezan antes de este límite (el
    /// resto del búfer es solape para completar ventanas).
    pub own: usize,
}

impl Window<'_> {
    /// `true` si todos los sectores que tocan `[off, off + len)` son fiables y existen.
    fn trusted(&self, off: usize, len: usize) -> bool {
        if len == 0 || off + len > self.buf.len() {
            return false;
        }
        let first = off / self.sector_size;
        let last = (off + len - 1) / self.sector_size;
        last < self.states.len() && self.states[first..=last].iter().all(|s| s.is_trustworthy())
    }
}

fn le16(s: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([s[o], s[o + 1]])
}

fn le32(s: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([s[o], s[o + 1], s[o + 2], s[o + 3]])
}

/// Clasifica el tramo.
pub fn classify(w: &Window<'_>, out: &mut Hits) {
    let mut o = 0usize;
    let own = w.own.min(w.buf.len());
    while o < own {
        let step = classify_at(w, o, out);
        o += step.max(STEP);
    }
}

/// Examina la posición `o`; devuelve cuánto avanzar.
fn classify_at(w: &Window<'_>, o: usize, out: &mut Hits) -> usize {
    let b = w.buf;
    if o + STEP > b.len() {
        return STEP;
    }
    let sig = &b[o..o + 4];
    let boot_sig = &b[o + 3..o + 11] == b"NTFS    ";
    let record_sig = sig == b"FILE" || sig == b"BAAD";
    let indx_sig = sig == b"INDX";
    if !(boot_sig || record_sig || indx_sig) {
        return STEP;
    }
    // La firma en un sector no fiable es relleno: ni hallazgo ni «no verificable».
    if !w.trusted(o, STEP) {
        return STEP;
    }
    let pos = w.base + o as u64;
    if boot_sig {
        if let Ok(bs) = parse_boot(&b[o..o + STEP]) {
            out.boots.push(BootHit {
                pos,
                bps: bs.bytes_per_sector,
                cluster_size: bs.cluster_size,
                total_sectors: bs.total_sectors,
                mft_lcn: bs.mft_lcn,
                mirr_lcn: bs.mftmirr_lcn,
                record_size: bs.mft_record_size,
                index_size: bs.index_record_size,
                serial: bs.serial,
            });
        }
        return STEP;
    }
    if record_sig {
        return classify_record(w, o, pos, out);
    }
    classify_indx(w, o, pos, out)
}

fn classify_record(w: &Window<'_>, o: usize, pos: u64, out: &mut Hits) -> usize {
    let b = w.buf;
    let rs = le32(b, o + 0x1C);
    if !rs.is_power_of_two() || !(MIN_RECORD_SIZE..=MAX_RECORD_SIZE).contains(&rs) {
        return STEP;
    }
    let len = rs as usize;
    if o + len > b.len() {
        // Termina después del final del origen: no hay registro completo.
        return STEP;
    }
    if !w.trusted(o, len) {
        out.unverifiable += 1;
        return STEP;
    }
    // Número propio (NTFS 3.1: matriz de la secuencia de actualización en 0x30 o después).
    if le16(b, o + 4) < 0x30 {
        return STEP;
    }
    let number = u64::from(le32(b, o + 0x2C));
    match FileRecord::parse(number, b[o..o + len].to_vec(), rs) {
        Ok(rec) => {
            let h = rec.header();
            let file = FileHit {
                pos,
                record_size: rs,
                number,
                in_use: rec.in_use(),
                dir: rec.is_directory(),
                lsn: h.lsn,
            };
            out.files.push(file);
            if number < META_RECORDS {
                out.meta.push(MetaHit {
                    file,
                    sequence: h.sequence,
                    flags: h.flags,
                    data: data_info(&rec),
                });
            }
            len
        }
        Err(_) => {
            out.bad.push(BadHit {
                pos,
                record_size: rs,
                number,
            });
            STEP
        }
    }
}

/// Primera extensión del `$DATA` no residente sin nombre.
fn data_info(rec: &FileRecord) -> Option<DataInfo> {
    for a in rec.attributes() {
        let Ok(a) = a else { break };
        if a.type_code != types::DATA || a.is_named() {
            continue;
        }
        let AttrBody::NonResident(nr) = &a.body else {
            return None;
        };
        let mut runs = decode_runs(nr.mapping_pairs, nr.start_vcn, u64::MAX).ok()?;
        runs.truncate(MAX_META_RUNS);
        return Some(DataInfo {
            start_vcn: nr.start_vcn,
            last_vcn: nr.last_vcn,
            allocated: nr.allocated_size,
            size: nr.data_size,
            runs,
        });
    }
    None
}

fn classify_indx(w: &Window<'_>, o: usize, pos: u64, out: &mut Hits) -> usize {
    let b = w.buf;
    let count = usize::from(le16(b, o + 6));
    let Some(size) = count.checked_sub(1).map(|s| s * STEP) else {
        return STEP;
    };
    if !valid_block_size(size as u32) || o + size > b.len() {
        return STEP;
    }
    if !w.trusted(o, size) {
        out.unverifiable += 1;
        return STEP;
    }
    let mut copy = b[o..o + size].to_vec();
    let vcn = u64::from_le_bytes(copy[0x10..0x18].try_into().unwrap_or([0; 8]));
    let Ok(node) = parse_block(&mut copy, vcn) else {
        return STEP;
    };
    // El tamaño asignado de la cabecera de nodo debe corresponder al bloque entero.
    if node.header.allocated as usize + mr_fs_ntfs::index::INDX_HEADER_AT != size {
        return STEP;
    }
    let keyed: Vec<_> = node.entries.iter().filter_map(|e| e.key.as_ref()).collect();
    out.indx.push(IndxHit {
        pos,
        size: size as u32,
        vcn,
        owner: keyed
            .first()
            .map(|k| (k.file_name.parent.record, k.file_name.parent.sequence)),
        entries: keyed.len() as u32,
    });
    size
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_fs_ntfs::record::flags::{DIRECTORY, IN_USE};
    use mr_fs_ntfs::testvol::{
        boot_sector, encode_runs, file_name, indx_block, named_entry, non_resident, record, res,
        xorshift,
    };
    use SectorState::*;

    fn window<'a>(buf: &'a [u8], states: &'a [SectorState], own: usize) -> Window<'a> {
        Window {
            buf,
            states,
            sector_size: 512,
            base: 1 << 20,
            own,
        }
    }

    fn classify_all(buf: &[u8], states: &[SectorState]) -> Hits {
        let mut h = Hits::default();
        classify(&window(buf, states, buf.len()), &mut h);
        h
    }

    fn sample() -> Vec<u8> {
        let mut b = vec![0u8; 16 * 1024];
        b[..512].copy_from_slice(&boot_sector(512, 8, 100_000, 4, 5_000, 0xF6, 0x01, 77));
        let data = non_resident(
            0x80,
            "",
            0,
            63,
            &encode_runs(&[(Some(4), 64)]),
            64 * 4096,
            256 * 1024,
            256 * 1024,
        );
        let r0 = record(0, 1, IN_USE, &[res(0x10, "", &[0; 48], 0), data], 1024);
        b[1024..2048].copy_from_slice(&r0);
        let r20 = record(
            20,
            3,
            IN_USE | DIRECTORY,
            &[res(
                0x30,
                "",
                &file_name(5 | (5 << 48), "d", 1, 0x1000_0000, 0),
                1,
            )],
            1024,
        );
        b[2048..3072].copy_from_slice(&r20);
        let node = indx_block(
            0,
            &[
                named_entry(21 | (1 << 48), 20 | (3 << 48), "x.txt", 1, None),
                mr_fs_ntfs::testvol::index_entry(0, None, None),
            ],
            4096,
            false,
        );
        b[4096..8192].copy_from_slice(&node);
        b
    }

    #[test]
    fn finds_boot_records_and_indx() {
        let b = sample();
        let st = vec![Read; b.len() / 512];
        let h = classify_all(&b, &st);
        assert_eq!(h.boots.len(), 1);
        assert_eq!(h.boots[0].pos, 1 << 20);
        assert_eq!(
            (
                h.boots[0].cluster_size,
                h.boots[0].mft_lcn,
                h.boots[0].serial
            ),
            (4096, 4, 77)
        );
        assert_eq!(h.files.len(), 2);
        assert_eq!(h.files[0].number, 0);
        assert_eq!(h.files[0].anchor(), (1 << 20) + 1024);
        assert_eq!(h.files[1].anchor(), (1 << 20) + 2048 - 20 * 1024);
        assert!(h.files[1].dir && h.files[1].in_use);
        assert_eq!(h.meta.len(), 1);
        let d = h.meta[0].data.as_ref().unwrap();
        assert_eq!(
            (d.allocated, d.last_vcn, d.runs[0].lcn),
            (64 * 4096, 63, Some(4))
        );
        assert_eq!(h.indx.len(), 1);
        assert_eq!(h.indx[0].owner, Some((20, 3)));
        assert_eq!(
            (h.indx[0].size, h.indx[0].vcn, h.indx[0].entries),
            (4096, 0, 1)
        );
        assert_eq!(h.unverifiable, 0);
    }

    /// Un sector ilegible dentro de la ventana: nada se emite; con la firma ilegible ni se cuenta.
    #[test]
    fn unreliable_sectors_never_produce_hits() {
        let b = sample();
        let mut st = vec![Read; b.len() / 512];
        st[3] = Unreadable; // segunda mitad del registro 0
        st[5] = Skipped; // segunda mitad del registro 20
        st[0] = Unreadable; // el arranque entero
        st[9] = Unreadable; // dentro del INDX
        let h = classify_all(&b, &st);
        assert!(h.boots.is_empty() && h.files.is_empty() && h.meta.is_empty() && h.indx.is_empty());
        assert_eq!(h.unverifiable, 3);
    }

    /// Un relleno que imita una firma en un sector no fiable nunca es un hallazgo.
    #[test]
    fn fill_pattern_looking_like_a_record_is_ignored() {
        let b = sample();
        let st = vec![Unreadable; b.len() / 512];
        let h = classify_all(&b, &st);
        assert_eq!(h, Hits::default());
    }

    /// Fixups rotos: registro dañado con su número, nunca válido.
    #[test]
    fn broken_fixups_are_bad_hits() {
        let mut b = sample();
        b[1024 + 510] ^= 0xFF;
        let st = vec![Read; b.len() / 512];
        let h = classify_all(&b, &st);
        assert_eq!(h.files.len(), 1);
        assert_eq!(
            h.bad,
            vec![BadHit {
                pos: (1 << 20) + 1024,
                record_size: 1024,
                number: 0
            }]
        );
        assert!(h.meta.is_empty());
    }

    /// Solo se emiten hallazgos que empiezan en la parte propia; el solape completa ventanas.
    #[test]
    fn overlap_only_completes_windows() {
        let b = sample();
        let st = vec![Read; b.len() / 512];
        let mut h = Hits::default();
        classify(&window(&b, &st, 1536), &mut h);
        assert_eq!(h.boots.len(), 1);
        assert_eq!(h.files.len(), 1, "el registro 0 empieza en la parte propia");
        assert!(h.indx.is_empty());
    }

    /// Datos aleatorios con firmas plantadas: sin pánicos y salida acotada.
    #[test]
    fn random_data_is_safe() {
        let mut rng = xorshift(7);
        for round in 0..200 {
            let mut b: Vec<u8> = (0..8192).map(|_| rng() as u8).collect();
            for k in 0..16 {
                let o = k * 512;
                let sig: &[u8] = match (round + k) % 4 {
                    0 => b"FILE",
                    1 => b"INDX",
                    2 => b"BAAD",
                    _ => b"\xEB\x52\x90NTFS    ",
                };
                b[o..o + sig.len()].copy_from_slice(sig);
            }
            let st = vec![Read; 16];
            let h = classify_all(&b, &st);
            assert!(h.files.len() + h.bad.len() + h.indx.len() + h.boots.len() <= 16);
        }
    }
}
