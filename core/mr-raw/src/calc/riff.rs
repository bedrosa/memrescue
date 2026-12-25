//! RIFF (AVI, WAVE, WebP): `RIFF` + tamaño (4, LE) + forma; tamaño = 8 + tamaño declarado (más
//! el byte de relleno si es impar). Se recorren los trozos de primer nivel (identificador, tamaño
//! y relleno a par): si cubren exactamente el tamaño declarado el final queda verificado; si no,
//! el tamaño es el del campo sin verificar. Un AVI de más de 1 GiB encadena segmentos
//! `RIFF…AVIX` (OpenDML) que se suman. El recorrido solo lee cabeceras de trozo: una zona
//! ilegible dentro de un trozo se salta y el tamaño se conserva.

use super::{Calc, Halt, Win};
use crate::result::SizeSource;

/// Máximo de trozos de primer nivel que se recorren para verificar el final.
const MAX_CHUNKS: u32 = 100_000;
/// Máximo de segmentos AVIX encadenados.
const MAX_AVIX: u32 = 1024;

fn printable(id: &[u8]) -> bool {
    id.iter().all(|c| (0x20..=0x7E).contains(c))
}

/// Recorre los trozos de `[from, to)`; `Ok(true)` si encajan exactamente.
fn walk(w: &mut Win<'_, '_>, from: u64, to: u64) -> Result<bool, Halt> {
    let mut off = from;
    let mut n = 0;
    while off < to {
        if off + 8 > to || n >= MAX_CHUNKS || !w.step() {
            return Ok(false);
        }
        let id = w.bytes::<4>(off)?;
        let size = u64::from(w.le32(off + 4)?);
        if !printable(&id) {
            return Ok(false);
        }
        off += 8 + size + (size & 1);
        n += 1;
    }
    Ok(off == to)
}

/// Verificación por recorrido: una cabecera ilegible o fuera del área solo impide verificar.
fn verify(w: &mut Win<'_, '_>, from: u64, to: u64) -> Result<bool, Halt> {
    match walk(w, from, to) {
        Err(Halt::Untrusted(at)) => {
            w.unreadable(at);
            Ok(false)
        }
        Err(Halt::End | Halt::OverMax) => Ok(false),
        other => other,
    }
}

pub fn size(w: &mut Win<'_, '_>) -> Result<Calc, Halt> {
    let h = w.bytes::<20>(0)?;
    let size = u64::from(u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
    let form = [h[8], h[9], h[10], h[11]];
    let first_id = &h[12..16];
    let first_size = u64::from(u32::from_le_bytes([h[16], h[17], h[18], h[19]]));
    if &h[..4] != b"RIFF" || size < 12 || !printable(&form) {
        return Ok(Calc::Reject("cabecera RIFF no válida"));
    }
    if !printable(first_id) || 8 + first_size > size - 4 + 1 {
        return Ok(Calc::Reject("primer trozo RIFF no válido"));
    }
    w.validated();
    w.good(20);
    let mut total = 8 + size + (size & 1);
    let mut verified = verify(w, 12, 8 + size)?;
    if &form == b"AVI " {
        for _ in 0..MAX_AVIX {
            let next = match w.bytes::<12>(total) {
                Ok(b) => b,
                Err(Halt::Io(e)) => return Err(Halt::Io(e)),
                Err(Halt::Cancelled) => return Err(Halt::Cancelled),
                // No se sabe si el AVI continúa: lo medido puede ser solo el principio.
                Err(Halt::Untrusted(at)) => {
                    w.unreadable(at);
                    verified = false;
                    break;
                }
                Err(Halt::OverMax) => {
                    verified = false;
                    break;
                }
                Err(Halt::End) => break,
            };
            if &next[..4] != b"RIFF" || &next[8..] != b"AVIX" {
                break;
            }
            let s = u64::from(u32::from_le_bytes([next[4], next[5], next[6], next[7]]));
            verified &= s >= 4 && verify(w, total + 12, total + 8 + s)?;
            total += 8 + s + (s & 1);
        }
    }
    Ok(Calc::Sized {
        len: total,
        source: SizeSource::Field,
        end_verified: verified,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testutil::{calc, calc_on, pad};
    use super::*;
    use crate::library::Calculator;

    pub fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
        v
    }

    pub fn riff(form: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = chunks.concat();
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        v.extend_from_slice(form);
        v.extend(body);
        v
    }

    pub fn wav(samples: usize) -> Vec<u8> {
        riff(
            b"WAVE",
            &[
                chunk(
                    b"fmt ",
                    &[1, 0, 1, 0, 0x40, 0x1F, 0, 0, 0x80, 0x3E, 0, 0, 2, 0, 16, 0],
                ),
                chunk(b"data", &vec![0x10; samples * 2]),
            ],
        )
    }

    #[test]
    fn declared_size_verified_by_walk_avix_and_unreadable() {
        let w = wav(3000);
        let n = w.len() as u64;
        assert_eq!(
            calc(Calculator::Riff, &pad(w.clone(), 8192)),
            Calc::Sized {
                len: n,
                source: SizeSource::Field,
                end_verified: true
            }
        );
        // Ilegible dentro del trozo data: el tamaño del campo se conserva.
        let (c, _) = calc_on(Calculator::Riff, &pad(w.clone(), 8192), &[5], u64::MAX);
        assert_eq!(
            c,
            Calc::Sized {
                len: n,
                source: SizeSource::Field,
                end_verified: true
            }
        );
        // Trozo interno incoherente: tamaño del campo sin verificar.
        let mut b = w.clone();
        b[40] = 0xFF;
        b[41] = 0xFF;
        assert!(matches!(
            calc(Calculator::Riff, &b),
            Calc::Sized {
                end_verified: false,
                ..
            }
        ));
        // AVI con un segmento AVIX encadenado.
        let a = riff(b"AVI ", &[chunk(b"LIST", &[0x33; 100])]);
        let x = riff(b"AVIX", &[chunk(b"LIST", &[0x44; 60])]);
        let mut av = a.clone();
        av.extend(&x);
        let total = av.len() as u64;
        assert!(matches!(
            calc(Calculator::Riff, &pad(av, 2048)),
            Calc::Sized { len, end_verified: true, .. } if len == total
        ));
        let mut r = w;
        r[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert!(matches!(calc(Calculator::Riff, &r), Calc::Reject(_)));
    }

    #[test]
    fn every_avix_segment_is_verified() {
        let verified = |v: &[u8], bad: &[u64]| match calc_on(Calculator::Riff, v, bad, u64::MAX).0 {
            Calc::Sized { end_verified, .. } => end_verified,
            other => panic!("{other:?}"),
        };
        let a = riff(b"AVI ", &[chunk(b"LIST", &[0x33; 1004])]);
        assert_eq!(a.len(), 1024);
        let x = riff(b"AVIX", &[chunk(b"LIST", &[0x44; 600])]);
        let av = [a, x].concat();
        assert!(verified(&av, &[]));
        // Cabecera del segundo segmento ilegible: no se sabe si el AVI continúa.
        assert!(!verified(&av, &[2]));
        // Segundo segmento incoherente por dentro.
        let mut b = av;
        b[1024 + 16] ^= 0x40;
        assert!(!verified(&b, &[]));
    }
}
