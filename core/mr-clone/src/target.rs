//! Destinos del clonado: ficheros (uno o varias partes, CL-07) y memoria (pruebas).
//!
//! Este módulo no abre ni crea ficheros: los recibe ya abiertos. Quien los abre (`mr-api`)
//! aplica la política de rutas de salida (nunca el origen, ni un dispositivo, ni un fichero ajeno;
//! ver `docs/formatos/clonado.md`).

use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};

use crate::engine::{CloneTarget, LogStore};

/// Nombre de la parte `index` (desde 0) de un destino dividido en `parts` partes: `base.001`,
/// `base.002`... con al menos tres cifras (las que hagan falta si hay más de 999), la convención
/// que abre `mr-image` (`open_split`).
pub fn part_name(base: &str, index: u32, parts: u32) -> String {
    let width = parts.to_string().len().max(3);
    format!("{base}.{:0width$}", index + 1)
}

/// Número de partes de `size` bytes en trozos de `part_size` (0 = sin dividir).
pub fn part_count(size: u64, part_size: u64) -> u64 {
    if part_size == 0 {
        1
    } else {
        size.div_ceil(part_size).max(1)
    }
}

/// Imagen en uno o varios ficheros ya abiertos para escritura: la parte `i` contiene los bytes
/// `[i × part_size, (i + 1) × part_size)` de la imagen (sin división, `part_size` = 0 y un único
/// fichero).
pub struct PartedFiles {
    parts: Vec<File>,
    part_size: u64,
}

impl PartedFiles {
    pub fn new(parts: Vec<File>, part_size: u64) -> io::Result<Self> {
        if parts.is_empty() || (part_size == 0 && parts.len() != 1) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "número de partes incoherente con el tamaño de parte",
            ));
        }
        Ok(Self { parts, part_size })
    }

    pub fn into_files(self) -> Vec<File> {
        self.parts
    }

    fn locate(&self, offset: u64) -> (usize, u64, u64) {
        if self.part_size == 0 {
            return (0, offset, u64::MAX);
        }
        let i = offset / self.part_size;
        let within = offset % self.part_size;
        (i as usize, within, self.part_size - within)
    }
}

#[cfg(windows)]
fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "escritura vacía"));
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, off)
}

impl CloneTarget for PartedFiles {
    fn write_at(&mut self, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let (i, within, room) = self.locate(offset);
            let f = self.parts.get(i).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "escritura fuera de las partes del destino (parte {})",
                        i + 1
                    ),
                )
            })?;
            let n = (data.len() as u64).min(room) as usize;
            write_all_at(f, &data[..n], within)?;
            data = &data[n..];
            offset += n as u64;
        }
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        for f in &self.parts {
            f.sync_data()?;
        }
        Ok(())
    }

    fn finish(&mut self, total: u64) -> io::Result<()> {
        for (i, f) in self.parts.iter().enumerate() {
            let len = if self.part_size == 0 {
                total
            } else {
                let start = i as u64 * self.part_size;
                (total - start.min(total)).min(self.part_size)
            };
            if f.metadata()?.len() != len {
                f.set_len(len)?;
            }
            f.sync_all()?;
        }
        Ok(())
    }
}

/// Destino en memoria compartida (pruebas y comparaciones).
#[derive(Clone, Default)]
pub struct MemTarget {
    pub data: Arc<Mutex<Vec<u8>>>,
    /// Si es `Some(n)`, las escrituras fallan cuando ya se han hecho `n` (simula un corte).
    pub fail_after_writes: Option<u64>,
    pub writes: u64,
}

impl MemTarget {
    pub fn bytes(&self) -> Vec<u8> {
        self.data.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl CloneTarget for MemTarget {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.fail_after_writes.is_some_and(|n| self.writes >= n) {
            return Err(io::Error::other("corte simulado del destino"));
        }
        self.writes += 1;
        let mut v = self.data.lock().unwrap_or_else(|p| p.into_inner());
        let end = offset as usize + data.len();
        if v.len() < end {
            v.resize(end, 0);
        }
        v[offset as usize..end].copy_from_slice(data);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn finish(&mut self, total: u64) -> io::Result<()> {
        self.data
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resize(total as usize, 0);
        Ok(())
    }
}

/// Registro en memoria compartida (pruebas): guarda el último texto.
#[derive(Clone, Default)]
pub struct MemLog {
    pub text: Arc<Mutex<Option<String>>>,
    /// Si es `Some(n)`, el guardado falla cuando ya se han hecho `n` (simula un corte).
    pub fail_after_saves: Option<u64>,
    pub saves: u64,
}

impl MemLog {
    pub fn last(&self) -> Option<String> {
        self.text.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl LogStore for MemLog {
    fn save(&mut self, text: &str) -> io::Result<()> {
        if self.fail_after_saves.is_some_and(|n| self.saves >= n) {
            return Err(io::Error::other("corte simulado del registro"));
        }
        self.saves += 1;
        *self.text.lock().unwrap_or_else(|p| p.into_inner()) = Some(text.to_string());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_names_follow_the_split_image_convention() {
        assert_eq!(part_name("d.img", 0, 3), "d.img.001");
        assert_eq!(part_name("d.img", 999, 1000), "d.img.1000");
        assert_eq!(part_name("d.img", 0, 1000), "d.img.0001");
        assert_eq!(part_count(10, 0), 1);
        assert_eq!(part_count(10, 4), 3);
        assert_eq!(part_count(12, 4), 3);
    }

    #[test]
    fn writes_cross_part_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<File> = (0..3)
            .map(|i| File::create(dir.path().join(format!("p{i}"))).unwrap())
            .collect();
        let mut t = PartedFiles::new(files, 4).unwrap();
        t.write_at(2, b"abcdefgh").unwrap();
        t.finish(10).unwrap();
        let read = |i: u32| std::fs::read(dir.path().join(format!("p{i}"))).unwrap();
        assert_eq!(read(0), b"\0\0ab");
        assert_eq!(read(1), b"cdef");
        assert_eq!(read(2), b"gh");
        assert!(t.write_at(12, b"x").is_err());
        assert!(PartedFiles::new(Vec::new(), 4).is_err());
    }
}
