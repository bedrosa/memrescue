//! Lectura del origen por páginas con estado de validez (ADR-019, INV-02 §7.10).
//!
//! Todas las lecturas (barrido y calculadores) pasan por aquí: páginas alineadas a sector leídas
//! con el lector tolerante (`mr_io::resilient::read_range` con `FillAndContinue`), una caché LRU
//! de tamaño fijo y un registro de los sectores no fiables vistos. Un sector que fue ilegible una
//! vez se considera no fiable en adelante aunque una relectura lo lea (un sector intermitente no
//! cambia de estado a mitad de un análisis). Los bytes no fiables nunca se entregan como datos:
//! [`Pages::read`] falla con [`Stop::Untrusted`] en el primero.

use mr_io::resilient::{read_range, OnError, ReadPolicy};
use mr_io::{BlockDevice, IoError};
use std::collections::BTreeMap;

/// Tamaño de página por defecto (1 MiB).
pub const DEFAULT_PAGE_BYTES: usize = 1 << 20;
/// Páginas en caché por defecto (32 MiB).
pub const DEFAULT_CACHE_PAGES: usize = 32;
/// Máximo de tramos no fiables registrados (los recuentos dejan de ser completos al superarlo).
pub const MAX_BAD_RUNS: usize = 1_000_000;

/// Motivo por el que una lectura no entrega datos.
#[derive(Debug)]
pub enum Stop {
    /// El byte de ese desplazamiento absoluto no es fiable (ilegible o saltado).
    Untrusted(u64),
    /// La lectura pasa del final legible del origen.
    End,
    /// Error del dispositivo que el lector tolerante no absorbe.
    Io(IoError),
    /// Cancelación pedida por el llamador.
    Cancelled,
}

struct Page {
    idx: u64,
    data: Vec<u8>,
    /// Estado por sector (`true` = fiable).
    trusted: Vec<bool>,
    all_trusted: bool,
    stamp: u64,
}

/// Lector por páginas (ver el módulo).
pub struct Pages<'d> {
    dev: &'d dyn BlockDevice,
    policy: ReadPolicy,
    ss: u64,
    page_bytes: u64,
    /// Fin legible (sectores completos).
    end: u64,
    cache: Vec<Page>,
    max_pages: usize,
    tick: u64,
    cancel: &'d dyn Fn() -> bool,
    /// Sectores no fiables vistos: LBA inicial → LBA final (exclusiva), fusionados.
    bad: BTreeMap<u64, u64>,
    bad_truncated: bool,
    /// Páginas leídas del dispositivo (estadística).
    pub loads: u64,
}

impl<'d> Pages<'d> {
    pub fn new(
        dev: &'d dyn BlockDevice,
        mut policy: ReadPolicy,
        page_bytes: usize,
        max_pages: usize,
        cancel: &'d dyn Fn() -> bool,
    ) -> Self {
        policy.on_error = OnError::FillAndContinue;
        let ss = u64::from(dev.sector_size());
        let page_bytes = (page_bytes as u64).max(ss) / ss * ss;
        Pages {
            dev,
            policy,
            ss,
            page_bytes,
            end: dev.sector_count() * ss,
            cache: Vec::new(),
            max_pages: max_pages.max(2),
            tick: 0,
            cancel,
            bad: BTreeMap::new(),
            bad_truncated: false,
            loads: 0,
        }
    }

    /// Final legible del origen en bytes (los bytes finales que no completan un sector no se leen).
    pub fn end(&self) -> u64 {
        self.end
    }

    pub fn sector_size(&self) -> u64 {
        self.ss
    }

    pub fn page_bytes(&self) -> u64 {
        self.page_bytes
    }

    pub fn is_cancelled(&self) -> bool {
        (self.cancel)()
    }

    fn record_bad(&mut self, lba: u64, count: u64) {
        let (mut s, mut e) = (lba, lba + count);
        // Fusión con el tramo anterior y los siguientes que se solapan o tocan.
        if let Some((&ps, &pe)) = self.bad.range(..=s).next_back() {
            if pe >= s {
                s = ps;
                e = e.max(pe);
                self.bad.remove(&ps);
            }
        }
        while let Some((&ns, &ne)) = self.bad.range(s..).next() {
            if ns > e {
                break;
            }
            e = e.max(ne);
            self.bad.remove(&ns);
        }
        if self.bad.len() >= MAX_BAD_RUNS {
            self.bad_truncated = true;
            return;
        }
        self.bad.insert(s, e);
    }

    fn is_known_bad(&self, lba: u64) -> bool {
        self.bad
            .range(..=lba)
            .next_back()
            .is_some_and(|(_, &e)| lba < e)
    }

    /// Índice en la caché de la página `idx`, leyéndola si hace falta.
    fn load(&mut self, idx: u64) -> Result<usize, Stop> {
        self.tick += 1;
        if let Some(i) = self.cache.iter().position(|p| p.idx == idx) {
            self.cache[i].stamp = self.tick;
            return Ok(i);
        }
        if (self.cancel)() {
            return Err(Stop::Cancelled);
        }
        let start = idx * self.page_bytes;
        if start >= self.end {
            return Err(Stop::End);
        }
        let len = self.page_bytes.min(self.end - start);
        let lba = start / self.ss;
        let count = len / self.ss;
        let mut data = Vec::with_capacity(len as usize);
        let mut trusted = Vec::with_capacity(count as usize);
        let mut new_bad: Vec<(u64, u64)> = Vec::new();
        let cancel = self.cancel;
        read_range(
            self.dev,
            lba,
            count,
            &self.policy,
            |l, d, st| {
                data.extend_from_slice(d);
                for (i, s) in st.iter().enumerate() {
                    let ok = s.is_trustworthy();
                    trusted.push(ok);
                    if !ok {
                        let x = l + i as u64;
                        match new_bad.last_mut() {
                            Some((_, e)) if *e == x => *e += 1,
                            _ => new_bad.push((x, x + 1)),
                        }
                    }
                }
                Ok(())
            },
            |_, _| !cancel(),
        )
        .map_err(|e| match e {
            IoError::Cancelled => Stop::Cancelled,
            other => Stop::Io(other),
        })?;
        self.loads += 1;
        for (s, e) in new_bad {
            self.record_bad(s, e - s);
        }
        for (i, t) in trusted.iter_mut().enumerate() {
            if *t && self.is_known_bad(lba + i as u64) {
                *t = false;
            }
        }
        let page = Page {
            idx,
            all_trusted: trusted.iter().all(|t| *t),
            data,
            trusted,
            stamp: self.tick,
        };
        if self.cache.len() < self.max_pages {
            self.cache.push(page);
            Ok(self.cache.len() - 1)
        } else {
            let (i, _) = self
                .cache
                .iter()
                .enumerate()
                .min_by_key(|(_, p)| p.stamp)
                .expect("caché no vacía");
            self.cache[i] = page;
            Ok(i)
        }
    }

    /// Lee `buf.len()` bytes desde `abs`. Falla con [`Stop::End`] si pasa del final legible y con
    /// [`Stop::Untrusted`] en el primer byte no fiable.
    pub fn read(&mut self, abs: u64, buf: &mut [u8]) -> Result<(), Stop> {
        let end = abs.checked_add(buf.len() as u64).ok_or(Stop::End)?;
        if end > self.end {
            return Err(Stop::End);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = abs + done as u64;
            let idx = pos / self.page_bytes;
            let i = self.load(idx)?;
            let p = &self.cache[i];
            let off = (pos - idx * self.page_bytes) as usize;
            let n = (p.data.len() - off).min(buf.len() - done);
            if !p.all_trusted {
                let first = off / self.ss as usize;
                let last = (off + n - 1) / self.ss as usize;
                if let Some(s) = (first..=last).find(|s| !p.trusted[*s]) {
                    let at = (idx * self.page_bytes + s as u64 * self.ss).max(pos);
                    return Err(Stop::Untrusted(at));
                }
            }
            buf[done..done + n].copy_from_slice(&p.data[off..off + n]);
            done += n;
        }
        Ok(())
    }

    /// Copia la página `idx` (datos y fiabilidad por sector) en los búferes dados.
    pub fn page_into(
        &mut self,
        idx: u64,
        data: &mut Vec<u8>,
        trusted: &mut Vec<bool>,
    ) -> Result<(), Stop> {
        let i = self.load(idx)?;
        let p = &self.cache[i];
        data.clear();
        data.extend_from_slice(&p.data);
        trusted.clear();
        trusted.extend_from_slice(&p.trusted);
        Ok(())
    }

    /// Bytes no fiables registrados dentro de `[start, end)`.
    pub fn untrusted_bytes_in(&self, start: u64, end: u64) -> u64 {
        if start >= end {
            return 0;
        }
        let first = start / self.ss;
        let mut total = 0u64;
        let mut it = self.bad.range(..=first).next_back().into_iter().chain(
            self.bad
                .range(first + 1..)
                .take_while(|(s, _)| **s * self.ss < end),
        );
        for (&s, &e) in &mut it {
            let bs = (s * self.ss).max(start);
            let be = (e * self.ss).min(end);
            if be > bs {
                total += be - bs;
            }
        }
        total
    }

    /// Primer byte no fiable registrado en `[start, end)`.
    pub fn first_untrusted_in(&self, start: u64, end: u64) -> Option<u64> {
        let first = start / self.ss;
        let prev = self.bad.range(..=first).next_back();
        if let Some((_, &e)) = prev {
            if e > first {
                return Some(start).filter(|s| *s < end);
            }
        }
        self.bad
            .range(first + 1..)
            .next()
            .map(|(s, _)| s * self.ss)
            .filter(|s| *s < end)
    }

    /// `true` si se superó [`MAX_BAD_RUNS`] (los recuentos no fiables pueden estar incompletos).
    pub fn bad_truncated(&self) -> bool {
        self.bad_truncated
    }

    /// Sectores no fiables registrados.
    pub fn bad_sectors(&self) -> u64 {
        self.bad.iter().map(|(s, e)| e - s).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mr_io::{FaultyDevice, MemDevice};

    fn dev(n: usize) -> FaultyDevice<MemDevice> {
        let data: Vec<u8> = (0..n * 512).map(|i| (i / 512) as u8).collect();
        FaultyDevice::new(MemDevice::new(data, 512).unwrap())
    }

    #[test]
    fn reads_across_pages_and_reports_the_first_untrusted_byte() {
        let d = dev(64).with_bad([10, 11, 40]);
        let no = || false;
        let mut p = Pages::new(&d, ReadPolicy::default(), 4096, 2, &no);
        let mut b = vec![0u8; 1024];
        p.read(4096 - 512, &mut b).unwrap();
        assert!(b[..512].iter().all(|&x| x == 7) && b[512..].iter().all(|&x| x == 8));
        let mut b = vec![0u8; 2048];
        match p.read(9 * 512 + 100, &mut b) {
            Err(Stop::Untrusted(at)) => assert_eq!(at, 10 * 512),
            other => panic!("{other:?}"),
        }
        match p.read(10 * 512 + 7, &mut [0u8; 3]) {
            Err(Stop::Untrusted(at)) => assert_eq!(at, 10 * 512 + 7),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            p.read(64 * 512 - 1, &mut [0u8; 2]),
            Err(Stop::End)
        ));
        assert_eq!(p.untrusted_bytes_in(0, 64 * 512), 1024);
        let mut b = vec![0u8; 1];
        let _ = p.read(40 * 512, &mut b);
        assert_eq!(p.untrusted_bytes_in(0, 64 * 512), 1536);
        assert_eq!(p.untrusted_bytes_in(10 * 512 + 100, 11 * 512), 412);
        assert_eq!(p.first_untrusted_in(0, 64 * 512), Some(10 * 512));
        assert_eq!(
            p.first_untrusted_in(10 * 512 + 3, 64 * 512),
            Some(10 * 512 + 3)
        );
        assert_eq!(p.first_untrusted_in(12 * 512, 40 * 512), None);
        assert_eq!(p.bad_sectors(), 3);
    }

    #[test]
    fn a_sector_once_unreadable_stays_untrusted() {
        // Intermitente: falla en la primera lectura (bloque) y en el primer intento individual.
        let d = dev(16).with_flaky(3, 3);
        let no = || false;
        let mut p = Pages::new(&d, ReadPolicy::default(), 2048, 2, &no);
        assert!(matches!(
            p.read(3 * 512, &mut [0u8; 4]),
            Err(Stop::Untrusted(_))
        ));
        // Expulsa la página y la vuelve a leer: el sector ya se lee, pero sigue no fiable.
        p.read(8 * 512, &mut [0u8; 4]).unwrap();
        p.read(12 * 512, &mut [0u8; 4]).unwrap();
        assert!(matches!(
            p.read(3 * 512, &mut [0u8; 4]),
            Err(Stop::Untrusted(_))
        ));
    }

    #[test]
    fn cancellation_stops_reads() {
        let d = dev(16);
        let yes = || true;
        let mut p = Pages::new(&d, ReadPolicy::default(), 2048, 2, &yes);
        assert!(matches!(p.read(0, &mut [0u8; 4]), Err(Stop::Cancelled)));
    }

    #[test]
    fn bad_runs_merge() {
        let d = dev(4);
        let no = || false;
        let mut p = Pages::new(&d, ReadPolicy::default(), 2048, 2, &no);
        p.record_bad(10, 2);
        p.record_bad(14, 1);
        p.record_bad(12, 2);
        assert_eq!(
            p.bad.iter().map(|(a, b)| (*a, *b)).collect::<Vec<_>>(),
            vec![(10, 15)]
        );
        p.record_bad(5, 1);
        p.record_bad(4, 20);
        assert_eq!(
            p.bad.iter().map(|(a, b)| (*a, *b)).collect::<Vec<_>>(),
            vec![(4, 24)]
        );
    }
}
