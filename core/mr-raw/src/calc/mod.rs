//! Calculadores de tamaño por formato (INV-02 §4 y §7.5).
//!
//! Cada calculador recorre la estructura del formato desde el inicio del acierto con lecturas
//! acotadas a través de [`Win`] y devuelve un [`Calc`]. Sirve también de validador de primer
//! nivel (§7.6): si la estructura no es coherente en el primer bloque, el acierto se rechaza.
//!
//! Reglas comunes que aplica [`run`] a partir de lo que marca el calculador:
//! - `Win::good(n)`: la estructura es coherente hasta el desplazamiento `n` (relativo).
//! - `Win::validated()`: la cabecera y el primer bloque son coherentes; a partir de aquí un fallo
//!   ya no rechaza el acierto, lo marca como roto.
//! - Un byte no fiable (sector ilegible o saltado) detiene el recorrido: antes de validar, el
//!   acierto no se puede verificar; después, el resultado lleva `ilegible_en` y el tamaño se
//!   decide sin el calculador (§7.10). Los calculadores que pueden saltar la zona (cajas ISO BMFF,
//!   trozos RIFF) solo leen cabeceras y no llegan a tocarla.
//! - Leer más allá del final del área es un fichero truncado; más allá de `tamano_max`, un
//!   fichero que excede el máximo.
//! - `Win::declared(n)`: final declarado del elemento que se está comprobando; da la extensión de
//!   un fichero validado que se rompe ya en su primer elemento.
//! - `Win::unreadable(at)`: un byte no fiable impide saber si el fichero continúa.
//! - `Win::step()`: trabajo acotado en los recorridos que saltan de cabecera en cabecera.
//!
//! Todo tamaño leído del disco se suma con comprobación de desbordamiento.

pub(crate) mod bmff;
pub(crate) mod gif;
pub(crate) mod jpeg;
pub(crate) mod ole;
pub(crate) mod pdf;
pub(crate) mod png;
pub(crate) mod riff;
pub(crate) mod zip;

use crate::library::{Calculator, Category};
use crate::pages::{Pages, Stop};
use crate::result::SizeSource;
use mr_io::IoError;

/// Motivo de detención de una lectura dentro de un calculador.
#[derive(Debug)]
pub enum Halt {
    Untrusted(u64),
    End,
    OverMax,
    Io(IoError),
    Cancelled,
}

impl From<Stop> for Halt {
    fn from(s: Stop) -> Self {
        match s {
            Stop::Untrusted(a) => Halt::Untrusted(a),
            Stop::End => Halt::End,
            Stop::Io(e) => Halt::Io(e),
            Stop::Cancelled => Halt::Cancelled,
        }
    }
}

/// Resultado de un calculador.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Calc {
    /// No es un fichero de este tipo (validación de primer nivel).
    Reject(&'static str),
    /// La cabecera coincide pero los bytes necesarios para validarla no son fiables.
    Unverifiable(u64),
    /// Tamaño determinado por la estructura o por un campo.
    Sized {
        len: u64,
        source: SizeSource,
        end_verified: bool,
    },
    /// Estructura coherente hasta `len` y rota después (probablemente fragmentado o
    /// sobrescrito).
    Broken { len: u64, reason: &'static str },
    /// El recorrido llegó a un byte no fiable en `at` (absoluto) con la estructura coherente
    /// hasta `len`.
    Unreadable { at: u64, len: u64 },
    /// El formato no declara su final (caja ISO BMFF de tamaño 0): siguiente firma o máximo.
    Open,
    /// El tamaño sale de una firma de fin: búsqueda del pie (en un PDF, sin final coherente).
    NeedsFooter,
}

/// Ventana de lectura de un calculador: desplazamientos relativos al inicio del acierto.
pub struct Win<'a, 'd> {
    pages: &'a mut Pages<'d>,
    start: u64,
    /// Bytes disponibles hasta el final del área.
    limit: u64,
    /// `tamano_max` del tipo.
    max: u64,
    good: u64,
    validated: bool,
    /// Desplazamiento de la firma de cabecera respecto al inicio.
    header: u64,
    declared: Option<u64>,
    unreadable_at: Option<u64>,
    /// Pasos que quedan y pasos dados (ver [`Win::step`]).
    steps_left: u64,
    steps: u64,
    /// Reclasificación por contenido (extensión y categoría).
    class: Option<(&'static str, Category)>,
}

impl<'a, 'd> Win<'a, 'd> {
    pub fn new(pages: &'a mut Pages<'d>, start: u64, limit: u64, max: u64) -> Self {
        Win {
            pages,
            start,
            limit,
            max,
            good: 0,
            validated: false,
            header: 0,
            declared: None,
            unreadable_at: None,
            steps_left: u64::MAX,
            steps: 0,
            class: None,
        }
    }

    /// Fija el desplazamiento de la firma de cabecera y el máximo de pasos.
    pub fn with(mut self, header: u64, max_steps: u64) -> Self {
        self.header = header;
        self.steps_left = max_steps;
        self
    }

    /// Inicio del acierto (absoluto).
    pub fn start(&self) -> u64 {
        self.start
    }

    pub fn header(&self) -> u64 {
        self.header
    }

    /// Desplazamiento relativo del sector siguiente al del byte absoluto `at`.
    pub fn after_bad_sector(&self, at: u64) -> u64 {
        let ss = self.pages.sector_size();
        (at / ss + 1) * ss - self.start
    }

    /// Final declarado del elemento en curso (relativo).
    pub fn declared(&mut self, end: u64) {
        self.declared = Some(end);
    }

    /// Final declarado del elemento que falló, si pasa de lo coherente.
    pub fn declared_end(&self) -> Option<u64> {
        self.declared.filter(|d| *d > self.good)
    }

    pub fn coherent(&self) -> u64 {
        self.good
    }

    /// Un byte no fiable (absoluto) impide verificar el final.
    pub fn unreadable(&mut self, at: u64) {
        self.unreadable_at.get_or_insert(at);
    }

    pub fn unreadable_at(&self) -> Option<u64> {
        self.unreadable_at
    }

    /// Da un paso de un recorrido que salta de cabecera en cabecera; `false` si se agotaron.
    pub fn step(&mut self) -> bool {
        if self.steps_left == 0 {
            return false;
        }
        self.steps_left -= 1;
        self.steps += 1;
        true
    }

    pub fn steps(&self) -> u64 {
        self.steps
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }

    pub fn max(&self) -> u64 {
        self.max
    }

    /// Estructura coherente hasta `n`.
    pub fn good(&mut self, n: u64) {
        self.good = self.good.max(n);
    }

    /// Primer bloque validado.
    pub fn validated(&mut self) {
        self.validated = true;
    }

    pub fn classify(&mut self, ext: &'static str, cat: Category) {
        self.class = Some((ext, cat));
    }

    pub fn class(&self) -> Option<(&'static str, Category)> {
        self.class
    }

    pub fn read(&mut self, off: u64, buf: &mut [u8]) -> Result<(), Halt> {
        let end = off.checked_add(buf.len() as u64).ok_or(Halt::End)?;
        if end > self.max && end <= self.limit {
            return Err(Halt::OverMax);
        }
        if end > self.limit {
            return Err(Halt::End);
        }
        self.pages.read(self.start + off, buf).map_err(Halt::from)
    }

    pub fn bytes<const N: usize>(&mut self, off: u64) -> Result<[u8; N], Halt> {
        let mut b = [0u8; N];
        self.read(off, &mut b)?;
        Ok(b)
    }

    pub fn u8(&mut self, off: u64) -> Result<u8, Halt> {
        Ok(self.bytes::<1>(off)?[0])
    }

    pub fn be16(&mut self, off: u64) -> Result<u16, Halt> {
        Ok(u16::from_be_bytes(self.bytes(off)?))
    }

    pub fn be32(&mut self, off: u64) -> Result<u32, Halt> {
        Ok(u32::from_be_bytes(self.bytes(off)?))
    }

    pub fn le32(&mut self, off: u64) -> Result<u32, Halt> {
        Ok(u32::from_le_bytes(self.bytes(off)?))
    }

    pub fn be64(&mut self, off: u64) -> Result<u64, Halt> {
        Ok(u64::from_be_bytes(self.bytes(off)?))
    }

    pub fn le64(&mut self, off: u64) -> Result<u64, Halt> {
        Ok(u64::from_le_bytes(self.bytes(off)?))
    }

    /// Trozo de un recorrido secuencial: hasta `n` bytes desde `off`, acortado antes del primer
    /// byte no fiable (los recorridos que buscan un marcador no deben fallar por un sector
    /// ilegible que está más allá de lo que necesitan). Falla con [`Halt::Untrusted`] solo si el
    /// primer byte no es fiable.
    pub fn scan_chunk(&mut self, off: u64, n: usize) -> Result<Vec<u8>, Halt> {
        match self.vec(off, n) {
            Err(Halt::Untrusted(at)) if at > self.start + off => {
                self.vec(off, (at - self.start - off) as usize)
            }
            other => other,
        }
    }

    /// Lee `n` bytes (acotado por el llamador).
    pub fn vec(&mut self, off: u64, n: usize) -> Result<Vec<u8>, Halt> {
        let mut v = vec![0u8; n];
        self.read(off, &mut v)?;
        Ok(v)
    }
}

/// Reclasificación por contenido: extensión y categoría.
pub type Class = (&'static str, Category);

/// Tamaño de trozo para recorridos secuenciales (JPEG, CRC de PNG y ZIP).
pub const CHUNK: usize = 64 * 1024;

/// Ejecuta el calculador `c` y aplica las reglas comunes del módulo. Devuelve el resultado y la
/// reclasificación por contenido.
pub fn run(c: Calculator, w: &mut Win<'_, '_>) -> Result<(Calc, Option<Class>), Halt> {
    let r = match c {
        Calculator::Jpeg => jpeg::size(w),
        Calculator::Png => png::size(w),
        Calculator::Gif => gif::size(w),
        Calculator::Pdf => pdf::size(w),
        Calculator::Zip => zip::size(w),
        Calculator::Ole => ole::size(w),
        Calculator::Bmff => bmff::size(w),
        Calculator::Riff => riff::size(w),
    };
    let calc = match r {
        Ok(c) => c,
        Err(Halt::Untrusted(at)) if !w.validated => Calc::Unverifiable(at),
        Err(Halt::Untrusted(at)) => Calc::Unreadable { at, len: w.good },
        Err(Halt::End) if !w.validated => {
            Calc::Reject("truncado antes de completar el primer bloque")
        }
        Err(Halt::End) => Calc::Broken {
            len: w.good,
            reason: "truncado (llega al final del área)",
        },
        Err(Halt::OverMax) if !w.validated => Calc::Reject("primer bloque mayor que el máximo"),
        Err(Halt::OverMax) => Calc::Sized {
            len: w.max.saturating_add(1),
            source: SizeSource::Structure,
            end_verified: false,
        },
        Err(e @ (Halt::Io(_) | Halt::Cancelled)) => return Err(e),
    };
    Ok((calc, w.class()))
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use mr_io::resilient::ReadPolicy;
    use mr_io::{FaultyDevice, MemDevice};

    /// Ejecuta un calculador sobre `data` (rellenado a sector) con sectores ilegibles opcionales.
    pub fn calc_on(
        c: Calculator,
        data: &[u8],
        bad: &[u64],
        max: u64,
    ) -> (Calc, Option<(&'static str, Category)>) {
        let mut v = data.to_vec();
        let pad = (512 - v.len() % 512) % 512;
        v.extend(std::iter::repeat_n(0u8, pad));
        let dev = FaultyDevice::new(MemDevice::new(v, 512).unwrap()).with_bad(bad.iter().copied());
        let no = || false;
        let mut pages = Pages::new(&dev, ReadPolicy::default(), 4096, 4, &no);
        let limit = pages.end();
        let mut w = Win::new(&mut pages, 0, limit, max);
        run(c, &mut w).unwrap()
    }

    pub fn calc(c: Calculator, data: &[u8]) -> Calc {
        calc_on(c, data, &[], u64::MAX).0
    }

    /// Rellena hasta `n` bytes con un patrón que no contiene firmas.
    pub fn pad(mut v: Vec<u8>, n: usize) -> Vec<u8> {
        while v.len() < n {
            v.push(0x5A);
        }
        v
    }
}
