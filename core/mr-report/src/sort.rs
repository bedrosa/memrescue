//! Ordenación externa de las extensiones en disco (índice inverso y mapa de dominio) con memoria
//! acotada: hasta [`crate::ReportOptions::sort_memory_records`] registros en memoria; el resto se
//! vuelca en tandas ordenadas a ficheros temporales (en la carpeta de la salida, creados en
//! exclusiva y borrados al terminar) que se mezclan al leer.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Extensión en disco para ordenar por LBA del origen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rec {
    /// LBA del origen (clave principal).
    pub lba: u64,
    /// Línea del diario, flujo y extensión dentro de la línea (desempates deterministas).
    pub line: u64,
    pub stream: u32,
    pub item: u32,
    pub sectors: u64,
    /// Desplazamiento de la línea en el diario (para releerla).
    pub offset: u64,
    /// CRC-32 de la línea (detecta un diario cambiado entre la lectura y la relectura).
    pub crc: u32,
}

const REC_BYTES: usize = 44;

impl Rec {
    fn to_bytes(self) -> [u8; REC_BYTES] {
        let mut b = [0u8; REC_BYTES];
        b[0..8].copy_from_slice(&self.lba.to_le_bytes());
        b[8..16].copy_from_slice(&self.line.to_le_bytes());
        b[16..20].copy_from_slice(&self.stream.to_le_bytes());
        b[20..24].copy_from_slice(&self.item.to_le_bytes());
        b[24..32].copy_from_slice(&self.sectors.to_le_bytes());
        b[32..40].copy_from_slice(&self.offset.to_le_bytes());
        b[40..44].copy_from_slice(&self.crc.to_le_bytes());
        b
    }

    fn from_bytes(b: &[u8; REC_BYTES]) -> Rec {
        let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().expect("4 bytes"));
        Rec {
            lba: u64_at(0),
            line: u64_at(8),
            stream: u32_at(16),
            item: u32_at(20),
            sectors: u64_at(24),
            offset: u64_at(32),
            crc: u32_at(40),
        }
    }
}

/// Fichero temporal de una tanda; se borra al soltarlo.
pub struct Spill {
    path: PathBuf,
}

impl Drop for Spill {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Ordenador con memoria acotada.
pub struct Sorter {
    mem: Vec<Rec>,
    cap: usize,
    dir: PathBuf,
    runs: Vec<Spill>,
}

static NEXT: AtomicU64 = AtomicU64::new(0);

impl Sorter {
    /// `cap`: registros en memoria (mínimo 1); `dir`: carpeta de las tandas temporales.
    pub fn new(cap: usize, dir: &Path) -> Sorter {
        Sorter {
            mem: Vec::new(),
            cap: cap.max(1),
            dir: dir.to_path_buf(),
            runs: Vec::new(),
        }
    }

    pub fn push(&mut self, r: Rec) -> std::io::Result<()> {
        if self.mem.len() >= self.cap {
            self.spill()?;
        }
        self.mem.push(r);
        Ok(())
    }

    /// Tandas volcadas a disco (pruebas).
    pub fn spilled_runs(&self) -> usize {
        self.runs.len()
    }

    fn spill(&mut self) -> std::io::Result<()> {
        self.mem.sort_unstable();
        let mut last = None;
        for _ in 0..16 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = self
                .dir
                .join(format!(".mrsort-{}-{n}.tmp", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(f) => {
                    let spill = Spill { path };
                    let mut w = BufWriter::new(f);
                    for r in &self.mem {
                        w.write_all(&r.to_bytes())?;
                    }
                    w.flush()?;
                    self.runs.push(spill);
                    self.mem.clear();
                    return Ok(());
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("no se pudo crear un temporal")))
    }

    /// Recorre todos los registros en orden.
    pub fn into_sorted(mut self) -> std::io::Result<Sorted> {
        if self.runs.is_empty() {
            self.mem.sort_unstable();
            return Ok(Sorted::Mem(self.mem.into_iter()));
        }
        if !self.mem.is_empty() {
            self.spill()?;
        }
        let mut readers = Vec::with_capacity(self.runs.len());
        let mut heap = BinaryHeap::new();
        for (i, s) in self.runs.iter().enumerate() {
            let mut r = BufReader::with_capacity(16 << 10, std::fs::File::open(&s.path)?);
            if let Some(x) = read_rec(&mut r)? {
                heap.push(Reverse((x, i)));
            }
            readers.push(r);
        }
        Ok(Sorted::Merge {
            heap,
            readers,
            _runs: std::mem::take(&mut self.runs),
        })
    }
}

fn read_rec(r: &mut impl Read) -> std::io::Result<Option<Rec>> {
    let mut b = [0u8; REC_BYTES];
    match r.read_exact(&mut b) {
        Ok(()) => Ok(Some(Rec::from_bytes(&b))),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

/// Registros en orden.
pub enum Sorted {
    Mem(std::vec::IntoIter<Rec>),
    Merge {
        heap: BinaryHeap<Reverse<(Rec, usize)>>,
        readers: Vec<BufReader<std::fs::File>>,
        /// Las tandas se borran cuando se suelta el recorrido (después de cerrar los lectores).
        _runs: Vec<Spill>,
    },
}

impl Iterator for Sorted {
    type Item = std::io::Result<Rec>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Sorted::Mem(it) => it.next().map(Ok),
            Sorted::Merge { heap, readers, .. } => {
                let Reverse((r, i)) = heap.pop()?;
                match read_rec(&mut readers[i]) {
                    Ok(Some(x)) => heap.push(Reverse((x, i))),
                    Ok(None) => {}
                    Err(e) => return Some(Err(e)),
                }
                Some(Ok(r))
            }
        }
    }
}

impl Drop for Sorted {
    fn drop(&mut self) {
        // En Windows no se borra un fichero abierto: primero los lectores, luego las tandas.
        if let Sorted::Merge { readers, .. } = self {
            readers.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spills_merge_in_order_and_clean_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Sorter::new(7, dir.path());
        let mut want = Vec::new();
        let mut x: u64 = 12345;
        for i in 0..100u64 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let r = Rec {
                lba: x % 50,
                line: i,
                stream: 0,
                item: 0,
                sectors: 1,
                offset: i * 10,
                crc: i as u32,
            };
            want.push(r);
            s.push(r).unwrap();
        }
        assert!(s.spilled_runs() > 10);
        want.sort();
        let got: Vec<Rec> = s.into_sorted().unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(got, want);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "tandas borradas"
        );
    }
}
