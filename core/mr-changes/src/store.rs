//! Almacén de versiones de sector con memoria acotada.
//!
//! Cada versión guarda el contenido completo de un sector (`sector_size` bytes) y, si el sector
//! solo se ha escrito en parte, la máscara de bytes escritos (`sector_size / 8` bytes, bit `i`
//! del byte `i / 8`, del menos significativo al más). Los datos viven en uno de tres sitios:
//! - memoria, mientras quepan en el presupuesto;
//! - el fichero de desbordamiento (temporal propio en la carpeta de trabajo indicada, que se
//!   borra al cerrar el almacén), cuando el presupuesto se agota;
//! - el fichero de cambios guardado o cargado (solo lectura), tras guardar o cargar.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::mode::{ensure_writable, WriteOp};
use crate::{ChangeError, Result};

pub(crate) type VersionId = u32;

enum Loc {
    Mem(Box<[u8]>),
    Spill(u64),
    Backing(u64),
    Free,
}

struct Version {
    partial: bool,
    loc: Loc,
}

/// Fichero de desbordamiento: creado en exclusiva, nunca sustituye nada y se borra al cerrar.
struct Spill {
    file: Option<File>,
    path: PathBuf,
    len: u64,
}

impl Spill {
    fn file(&self) -> &File {
        self.file.as_ref().expect("desbordamiento abierto")
    }
}

impl Drop for Spill {
    fn drop(&mut self) {
        // Se cierra antes de borrar (en Windows no se borra un fichero abierto).
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(crate) struct Store {
    ss: usize,
    versions: Vec<Version>,
    free: Vec<VersionId>,
    live: usize,
    resident: usize,
    budget: usize,
    spill_dir: Option<PathBuf>,
    spill: Option<Spill>,
    backing: Option<File>,
}

impl Store {
    pub fn new(ss: usize, budget: usize, spill_dir: Option<PathBuf>) -> Self {
        Self {
            ss,
            versions: Vec::new(),
            free: Vec::new(),
            live: 0,
            resident: 0,
            budget,
            spill_dir,
            spill: None,
            backing: None,
        }
    }

    pub fn blob_len(&self, partial: bool) -> usize {
        self.ss + if partial { self.ss / 8 } else { 0 }
    }

    pub fn live(&self) -> usize {
        self.live
    }

    pub fn resident_bytes(&self) -> usize {
        self.resident
    }

    pub fn spilled_bytes(&self) -> u64 {
        self.spill.as_ref().map_or(0, |s| s.len)
    }

    pub fn has_backing(&self) -> bool {
        self.backing.is_some()
    }

    pub fn partial(&self, id: VersionId) -> bool {
        self.versions[id as usize].partial
    }

    fn slot(&mut self, v: Version) -> VersionId {
        self.live += 1;
        match self.free.pop() {
            Some(id) => {
                self.versions[id as usize] = v;
                id
            }
            None => {
                self.versions.push(v);
                (self.versions.len() - 1) as VersionId
            }
        }
    }

    /// Guarda una versión nueva (`bytes` = datos y, si `partial`, máscara).
    pub fn insert(&mut self, partial: bool, bytes: &[u8]) -> Result<VersionId> {
        debug_assert_eq!(bytes.len(), self.blob_len(partial));
        if self.resident + bytes.len() <= self.budget {
            self.resident += bytes.len();
            return Ok(self.slot(Version {
                partial,
                loc: Loc::Mem(bytes.into()),
            }));
        }
        let off = self.spill_write(bytes)?;
        Ok(self.slot(Version {
            partial,
            loc: Loc::Spill(off),
        }))
    }

    /// Registra una versión que está en el fichero de cambios cargado.
    pub fn insert_backing(&mut self, partial: bool, offset: u64) -> VersionId {
        self.slot(Version {
            partial,
            loc: Loc::Backing(offset),
        })
    }

    fn spill_write(&mut self, bytes: &[u8]) -> Result<u64> {
        ensure_writable(WriteOp::Spill)?;
        if self.spill.is_none() {
            let Some(dir) = &self.spill_dir else {
                return Err(ChangeError::MemoryBudgetExceeded {
                    budget: self.budget,
                });
            };
            self.spill = Some(create_spill(dir)?);
        }
        let s = self.spill.as_mut().expect("desbordamiento abierto");
        let off = s.len;
        let mut f = s.file();
        f.seek(SeekFrom::Start(off))?;
        f.write_all(bytes)?;
        s.len += bytes.len() as u64;
        Ok(off)
    }

    /// Libera una versión (su identificador se reutiliza). El espacio del fichero de
    /// desbordamiento no se recupera hasta guardar o descartar.
    pub fn free(&mut self, id: VersionId) {
        let v = &mut self.versions[id as usize];
        if let Loc::Mem(b) = &v.loc {
            self.resident -= b.len();
        }
        debug_assert!(!matches!(v.loc, Loc::Free));
        v.loc = Loc::Free;
        self.live -= 1;
        self.free.push(id);
    }

    /// Lee la versión `id` en `buf` (longitud [`Self::blob_len`]).
    pub fn load(&self, id: VersionId, buf: &mut [u8]) -> std::io::Result<()> {
        let v = &self.versions[id as usize];
        debug_assert_eq!(buf.len(), self.blob_len(v.partial));
        match &v.loc {
            Loc::Mem(b) => {
                buf.copy_from_slice(b);
                Ok(())
            }
            Loc::Spill(off) => {
                let s = self.spill.as_ref().expect("desbordamiento abierto");
                mr_io::read_exact_at(s.file(), *off, buf)
            }
            Loc::Backing(off) => {
                let f = self.backing.as_ref().expect("fichero de cambios abierto");
                mr_io::read_exact_at(f, *off, buf)
            }
            Loc::Free => Err(std::io::Error::other("versión liberada (error interno)")),
        }
    }

    /// Tras guardar: todas las versiones pasan a leerse del fichero `file` en los desplazamientos
    /// indicados; se libera la memoria y el fichero de desbordamiento.
    pub fn rebase(&mut self, file: File, offsets: &[(VersionId, u64)]) {
        for &(id, off) in offsets {
            let v = &mut self.versions[id as usize];
            if let Loc::Mem(b) = &v.loc {
                self.resident -= b.len();
            }
            v.loc = Loc::Backing(off);
        }
        debug_assert_eq!(self.resident, 0);
        self.backing = Some(file);
        self.spill = None;
    }

    pub fn set_backing(&mut self, file: File) {
        self.backing = Some(file);
    }

    /// Descarta todas las versiones.
    pub fn clear(&mut self) {
        self.versions.clear();
        self.free.clear();
        self.live = 0;
        self.resident = 0;
        self.spill = None;
        self.backing = None;
    }
}

fn create_spill(dir: &Path) -> Result<Spill> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut last = None;
    for _ in 0..16 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".mrchanges-{}-{n}.mrspill", std::process::id()));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                return Ok(Spill {
                    file: Some(file),
                    path,
                    len: 0,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last
        .unwrap_or_else(|| std::io::Error::other("no se pudo crear el desbordamiento"))
        .into())
}
