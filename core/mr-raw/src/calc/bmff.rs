//! ISO BMFF (ISO/IEC 14496-12 §4.2) y QuickTime: cajas de nivel superior tamaño (4, BE) + tipo;
//! tamaño 1 → `largesize` de 8 bytes; tamaño 0 → hasta el final del fichero (sin tamaño
//! interno: siguiente firma). El recorrido solo lee cabeceras, así que salta `mdat` aunque mida
//! GB o tenga sectores ilegibles dentro. Termina en la primera caja de tipo no reconocido; el
//! final no tiene marca propia y queda como tamaño estimado.

use super::{Calc, Halt, Win};
use crate::library::Category;
use crate::result::SizeSource;

/// Cajas de nivel superior conocidas (ISO/IEC 14496-12 y QuickTime).
const TOP: [&[u8; 4]; 20] = [
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"uuid", b"meta", b"pdin", b"moof",
    b"mfra", b"sidx", b"styp", b"emsg", b"prft", b"ssix", b"pnot", b"junk", b"udta", b"mvhd",
];

/// Final (relativo) de la caja de nivel superior que empieza en `off`, si tiene uno: sirve para
/// reconocer las cajas de un fichero ya encontrado, cuyos tipos (`moov`, `mdat`, `wide`) también
/// son firmas.
pub fn next_box(w: &mut Win<'_, '_>, off: u64) -> Result<Option<u64>, Halt> {
    let size = u64::from(w.be32(off)?);
    let ty = w.bytes::<4>(off + 4)?;
    let len = if size == 1 { w.be64(off + 8)? } else { size };
    let min = if size == 1 { 16 } else { 8 };
    Ok(off
        .checked_add(len)
        .filter(|_| len >= min && TOP.contains(&&ty)))
}

fn brand_class(b: &[u8; 4]) -> Option<(&'static str, Category)> {
    match b {
        b"qt  " => Some(("mov", Category::Video)),
        b"M4A " | b"M4B " => Some(("m4a", Category::Audio)),
        b"heic" | b"heix" | b"mif1" | b"msf1" => Some(("heic", Category::Imagen)),
        b"avif" => Some(("avif", Category::Imagen)),
        b"3gp4" | b"3gp5" | b"3gp6" | b"3g2a" => Some(("3gp", Category::Video)),
        _ => None,
    }
}

pub fn size(w: &mut Win<'_, '_>) -> Result<Calc, Halt> {
    let mut off: u64 = 0;
    let mut first = true;
    loop {
        if off + 8 > w.limit() {
            break;
        }
        if !w.step() {
            return Ok(Calc::Broken {
                len: off,
                reason: "demasiadas cajas (límite de trabajo)",
            });
        }
        let size = u64::from(w.be32(off)?);
        let ty = w.bytes::<4>(off + 4)?;
        let printable = ty.iter().all(|c| (0x20..=0x7E).contains(c));
        let known = TOP.contains(&&ty);
        if !printable || (!first && !known) {
            if first {
                return Ok(Calc::Reject("tipo de caja no válido"));
            }
            break;
        }
        let len = match size {
            0 => {
                if first {
                    return Ok(Calc::Reject("primera caja de tamaño 0"));
                }
                return Ok(Calc::Open);
            }
            1 => {
                let l = w.be64(off + 8)?;
                if l < 16 {
                    if first {
                        return Ok(Calc::Reject("largesize no válido"));
                    }
                    break;
                }
                l
            }
            n if n < 8 => {
                if first {
                    return Ok(Calc::Reject("tamaño de caja no válido"));
                }
                break;
            }
            n => n,
        };
        if first {
            if &ty == b"ftyp" {
                if !(16..=4096).contains(&len) {
                    return Ok(Calc::Reject("caja ftyp de tamaño no válido"));
                }
                let brand = w.bytes::<4>(off + 8)?;
                if !brand.iter().all(|c| (0x20..=0x7E).contains(c)) {
                    return Ok(Calc::Reject("marca ftyp no válida"));
                }
                if let Some((e, c)) = brand_class(&brand) {
                    w.classify(e, c);
                }
            }
            w.validated();
            first = false;
        }
        let Some(next) = off.checked_add(len) else {
            break;
        };
        off = next;
        if off > w.limit() || off > w.max() {
            // Caja que pasa del área o del máximo: el llamador recorta y lo marca.
            break;
        }
        w.good(off);
    }
    Ok(Calc::Sized {
        len: off,
        source: SizeSource::Structure,
        end_verified: false,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testutil::{calc, calc_on, pad};
    use super::*;
    use crate::library::Calculator;

    pub fn bbox(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(ty);
        v.extend_from_slice(body);
        v
    }

    pub fn mp4(mdat: usize, large: bool) -> Vec<u8> {
        let mut v = bbox(b"ftyp", b"isom\0\0\x02\0isomiso2");
        v.extend(bbox(b"moov", &[0x11; 300]));
        if large {
            v.extend_from_slice(&1u32.to_be_bytes());
            v.extend_from_slice(b"mdat");
            v.extend_from_slice(&((mdat + 16) as u64).to_be_bytes());
            v.extend(std::iter::repeat_n(0x22u8, mdat));
        } else {
            v.extend(bbox(b"mdat", &vec![0x22; mdat]));
        }
        v
    }

    #[test]
    fn walk_largesize_skippable_unreadable_and_truncated() {
        for large in [false, true] {
            let m = mp4(5000, large);
            let n = m.len() as u64;
            assert_eq!(
                calc(Calculator::Bmff, &pad(m, 8192)),
                Calc::Sized {
                    len: n,
                    source: SizeSource::Structure,
                    end_verified: false
                }
            );
        }
        // Ilegible dentro de mdat: se salta y el tamaño se conserva.
        let m = mp4(5000, false);
        let n = m.len() as u64;
        let (c, _) = calc_on(Calculator::Bmff, &pad(m.clone(), 8192), &[3, 4], u64::MAX);
        assert_eq!(
            c,
            Calc::Sized {
                len: n,
                source: SizeSource::Structure,
                end_verified: false
            }
        );
        // mdat que pasa del área: el llamador lo recorta.
        assert!(matches!(calc(Calculator::Bmff, &m[..3072]), Calc::Sized { len, .. } if len == n));
        // Caja de tamaño 0 (hasta el final): sin tamaño interno.
        let mut z = mp4(100, false);
        let p = z.len() - 108;
        z[p..p + 4].copy_from_slice(&[0, 0, 0, 0]);
        assert_eq!(calc(Calculator::Bmff, &z), Calc::Open);
        let (_, k) = calc_on(
            Calculator::Bmff,
            &bbox(b"ftyp", b"qt  \0\0\0\0qt  "),
            &[],
            u64::MAX,
        );
        assert_eq!(k, Some(("mov", Category::Video)));
        assert!(matches!(
            calc(Calculator::Bmff, &bbox(b"ftyp", b"\x01\x02")),
            Calc::Reject(_)
        ));
    }
}
