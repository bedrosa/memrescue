//! PNG (W3C, tercera edición): firma de 8 bytes (§5.2) y trozos con longitud (4, BE), tipo,
//! datos y CRC-32 de tipo y datos (§5.3), con IHDR primero (13 bytes, §11.2.1) e IEND al final
//! (§11.2.4). El CRC de cada trozo es el validador de segundo nivel: el primer trozo cuyo CRC
//! no coincide marca dónde se rompe la continuidad.

use super::{Calc, Halt, Win, CHUNK};
use crate::result::SizeSource;

const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn ihdr_ok(d: &[u8]) -> bool {
    let w = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
    let h = u32::from_be_bytes([d[4], d[5], d[6], d[7]]);
    let (depth, color) = (d[8], d[9]);
    let depth_ok = match color {
        0 => [1, 2, 4, 8, 16].contains(&depth),
        3 => [1, 2, 4, 8].contains(&depth),
        2 | 4 | 6 => [8, 16].contains(&depth),
        _ => false,
    };
    (1..=0x7FFF_FFFF).contains(&w)
        && (1..=0x7FFF_FFFF).contains(&h)
        && depth_ok
        && d[10] == 0
        && d[11] == 0
        && d[12] <= 1
}

pub fn size(w: &mut Win<'_, '_>) -> Result<Calc, Halt> {
    if w.bytes::<8>(0)? != SIG {
        return Ok(Calc::Reject("firma PNG incompleta"));
    }
    let mut off: u64 = 8;
    let mut first = true;
    loop {
        let len = u64::from(w.be32(off)?);
        let ty = w.bytes::<4>(off + 4)?;
        let bad = |first: bool, off: u64, why: &'static str| {
            if first {
                Calc::Reject(why)
            } else {
                Calc::Broken {
                    len: off,
                    reason: why,
                }
            }
        };
        if len > 0x7FFF_FFFF || !ty.iter().all(u8::is_ascii_alphabetic) {
            return Ok(bad(first, off, "cabecera de trozo PNG no válida"));
        }
        if first && (&ty != b"IHDR" || len != 13) {
            return Ok(Calc::Reject("el primer trozo no es IHDR de 13 bytes"));
        }
        let mut crc = crc32fast::Hasher::new();
        crc.update(&ty);
        let data_end = off + 8 + len;
        w.declared(data_end + 4);
        let mut pos = off + 8;
        let mut ihdr = Vec::new();
        while pos < data_end {
            let n = (data_end - pos).min(CHUNK as u64) as usize;
            let v = w.vec(pos, n)?;
            crc.update(&v);
            if first {
                ihdr.extend_from_slice(&v);
            }
            pos += n as u64;
        }
        if w.be32(data_end)? != crc.finalize() {
            return Ok(bad(first, off, "CRC de trozo PNG incorrecto"));
        }
        if first {
            if !ihdr_ok(&ihdr) {
                return Ok(Calc::Reject("IHDR con valores no válidos"));
            }
            w.validated();
        }
        off = data_end + 4;
        w.good(off);
        if &ty == b"IEND" {
            return Ok(Calc::Sized {
                len: off,
                source: SizeSource::Structure,
                end_verified: true,
            });
        }
        first = false;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testutil::{calc, calc_on, pad};
    use super::*;
    use crate::library::Calculator;

    pub fn chunk(ty: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut v = (data.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(ty);
        v.extend_from_slice(data);
        let mut h = crc32fast::Hasher::new();
        h.update(ty);
        h.update(data);
        v.extend_from_slice(&h.finalize().to_be_bytes());
        v
    }

    pub fn png(idat: usize) -> Vec<u8> {
        let mut v = SIG.to_vec();
        v.extend(chunk(b"IHDR", &[0, 0, 0, 4, 0, 0, 0, 4, 8, 2, 0, 0, 0]));
        v.extend(chunk(b"IDAT", &vec![0x33; idat]));
        v.extend(chunk(b"IEND", &[]));
        v
    }

    #[test]
    fn valid_truncated_and_broken() {
        let p = png(3000);
        let n = p.len() as u64;
        assert_eq!(
            calc(Calculator::Png, &pad(p.clone(), 8192)),
            Calc::Sized {
                len: n,
                source: SizeSource::Structure,
                end_verified: true
            }
        );
        // Truncado: termina el área a mitad del IDAT.
        assert_eq!(
            calc(Calculator::Png, &p[..1024]),
            Calc::Broken {
                len: 33,
                reason: "truncado (llega al final del área)"
            }
        );
        // Sobrescrito a mitad del IDAT: CRC incorrecto, coherente hasta el inicio del IDAT.
        let mut b = p.clone();
        b[1500] ^= 0xFF;
        assert!(matches!(
            calc(Calculator::Png, &b),
            Calc::Broken { len: 33, .. }
        ));
        // IHDR dañado: no es un PNG (se rechaza).
        let mut r = p.clone();
        r[20] ^= 1;
        assert!(matches!(calc(Calculator::Png, &r), Calc::Reject(_)));
        // Ilegible a mitad: coherente hasta el IDAT, ilegible en el sector 2.
        let (c, _) = calc_on(Calculator::Png, &pad(p.clone(), 8192), &[2], u64::MAX);
        assert_eq!(c, Calc::Unreadable { at: 1024, len: 33 });
        // Ilegible antes de validar el IHDR.
        let (c, _) = calc_on(Calculator::Png, &pad(p, 8192), &[0], u64::MAX);
        assert!(matches!(c, Calc::Unverifiable(0)));
    }

    #[test]
    fn exceeding_the_maximum() {
        let p = png(5000);
        let (c, _) = calc_on(Calculator::Png, &p, &[], 2000);
        assert!(matches!(
            c,
            Calc::Sized {
                len: 2001,
                end_verified: false,
                ..
            }
        ));
    }
}
