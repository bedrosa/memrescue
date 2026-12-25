//! JPEG (ITU-T T.81 anexo B): SOI, segmentos de marcador con longitud de 2 bytes (BE), datos
//! entrópicos tras cada SOS en los que `FF00` es un byte relleno y `FFD0`..`FFD7` son marcadores
//! de reinicio, y EOI (`FFD9`). La miniatura Exif (APP1, CIPA DC-008) lleva su propio
//! `FFD8…FFD9`, pero queda dentro de la longitud de su segmento y no corta el recorrido.

use super::{Calc, Halt, Win, CHUNK};
use crate::result::SizeSource;

/// Marcadores de segmento con longitud que pueden aparecer en un JPEG secuencial o progresivo.
fn is_segment(m: u8) -> bool {
    matches!(m, 0xC0..=0xCF | 0xDA..=0xDF | 0xE0..=0xEF | 0xFE) && m != 0xC8
}

fn is_sof(m: u8) -> bool {
    matches!(m, 0xC0..=0xCF) && !matches!(m, 0xC4 | 0xC8 | 0xCC)
}

/// Busca el siguiente marcador tras los datos entrópicos que empiezan en `pos`; devuelve el
/// desplazamiento de su `FF` (tras los `FF` de relleno).
fn next_marker(w: &mut Win<'_, '_>, mut pos: u64) -> Result<u64, Halt> {
    let stop = w.limit().min(w.max());
    loop {
        if pos >= stop {
            return Err(if w.max() < w.limit() {
                Halt::OverMax
            } else {
                Halt::End
            });
        }
        let n = (stop - pos).min(CHUNK as u64) as usize;
        let v = w.scan_chunk(pos, n)?;
        let mut i = 0;
        while i < v.len() {
            if v[i] != 0xFF {
                i += 1;
                continue;
            }
            // Mira el byte siguiente (puede estar en el próximo trozo).
            let next = match v.get(i + 1) {
                Some(b) => *b,
                None => w.u8(pos + i as u64 + 1)?,
            };
            match next {
                0x00 | 0xD0..=0xD7 => i += 2,
                0xFF => i += 1,
                _ => return Ok(pos + i as u64),
            }
        }
        pos += v.len() as u64;
        w.good(pos);
    }
}

pub fn size(w: &mut Win<'_, '_>) -> Result<Calc, Halt> {
    if w.bytes::<2>(0)? != [0xFF, 0xD8] {
        return Ok(Calc::Reject("sin SOI"));
    }
    let mut off: u64 = 2;
    let mut segments = 0u32;
    let mut frame = false;
    let mut scans = 0u32;
    let mut validated = false;
    loop {
        let fail = |validated: bool, off: u64, why: &'static str| {
            if validated {
                Calc::Broken {
                    len: off,
                    reason: why,
                }
            } else {
                Calc::Reject(why)
            }
        };
        if !w.step() {
            return Ok(fail(
                validated,
                off,
                "demasiados segmentos (límite de trabajo)",
            ));
        }
        if w.u8(off)? != 0xFF {
            return Ok(fail(validated, off, "se esperaba un marcador"));
        }
        // Bytes FF de relleno antes del marcador (T.81 B.1.1.2).
        let mut m = w.u8(off + 1)?;
        let mut fills = 0;
        while m == 0xFF && fills < 64 {
            off += 1;
            fills += 1;
            m = w.u8(off + 1)?;
        }
        match m {
            0xD9 => {
                return Ok(if scans > 0 {
                    Calc::Sized {
                        len: off + 2,
                        source: SizeSource::Structure,
                        end_verified: true,
                    }
                } else {
                    fail(validated, off, "EOI sin datos de imagen")
                });
            }
            0x01 | 0xD0..=0xD7 => off += 2,
            m if is_segment(m) => {
                let len = u64::from(w.be16(off + 2)?);
                if len < 2 || (is_sof(m) && len < 8) {
                    return Ok(fail(validated, off, "longitud de segmento no válida"));
                }
                if is_sof(m) {
                    frame = true;
                }
                let end = off + 2 + len;
                if m == 0xDA {
                    if !frame {
                        return Ok(fail(validated, off, "SOS sin SOF"));
                    }
                    // Al menos el byte siguiente al segmento debe existir para buscar datos.
                    scans += 1;
                    w.good(end);
                    off = next_marker(w, end)?;
                } else {
                    off = end;
                }
                segments += 1;
            }
            _ => return Ok(fail(validated, off, "marcador JPEG no válido")),
        }
        // Validación de primer nivel: dos segmentos coherentes seguidos.
        if !validated && segments >= 2 {
            validated = true;
            w.validated();
        }
        w.good(off);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testutil::{calc, calc_on, pad};
    use super::*;
    use crate::library::Calculator;

    fn seg(m: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![0xFF, m];
        v.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        v.extend_from_slice(body);
        v
    }

    /// JPEG mínimo con la estructura del anexo B (contenido de tablas sin significado).
    pub fn jpeg(scan: usize, thumb: bool) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8];
        v.extend(seg(0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0"));
        if thumb {
            let mut exif = b"Exif\0\0".to_vec();
            exif.extend(jpeg(10, false));
            v.extend(seg(0xE1, &exif));
        }
        v.extend(seg(0xDB, &[0u8; 65]));
        v.extend(seg(0xC0, &[8, 0, 8, 0, 8, 1, 1, 0x11, 0]));
        v.extend(seg(0xC4, &[0u8; 29]));
        v.extend(seg(0xDA, &[1, 1, 0, 0, 63, 0]));
        for i in 0..scan {
            let b = (i % 251) as u8;
            v.push(b);
            if b == 0xFF {
                v.push(0);
            }
            if i % 97 == 96 {
                v.extend_from_slice(&[0xFF, 0xD0 + (i / 97 % 8) as u8]);
            }
        }
        v.extend_from_slice(&[0xFF, 0xD9]);
        v
    }

    #[test]
    fn valid_with_thumbnail_truncated_and_broken() {
        for thumb in [false, true] {
            let j = jpeg(5000, thumb);
            let n = j.len() as u64;
            assert_eq!(
                calc(Calculator::Jpeg, &pad(j.clone(), 8192)),
                Calc::Sized {
                    len: n,
                    source: SizeSource::Structure,
                    end_verified: true
                },
                "miniatura {thumb}"
            );
        }
        let j = jpeg(5000, false);
        // Sobrescrito a mitad de los datos con un marcador imposible.
        let mut b = j.clone();
        b[3000] = 0xFF;
        b[3001] = 0x02;
        assert!(matches!(calc(Calculator::Jpeg, &b), Calc::Broken { len, .. } if len <= 3000));
        // Truncado al final del área.
        assert!(matches!(
            calc(Calculator::Jpeg, &j[..2048]),
            Calc::Broken {
                reason: "truncado (llega al final del área)",
                ..
            }
        ));
        // Ilegible a mitad (no saltable).
        let (c, _) = calc_on(Calculator::Jpeg, &pad(j.clone(), 8192), &[4], u64::MAX);
        assert!(matches!(c, Calc::Unreadable { at: 2048, .. }));
        // Cabecera con un segundo segmento imposible: no es un JPEG.
        let mut r = j;
        r[20] = 0x00;
        assert!(matches!(calc(Calculator::Jpeg, &r), Calc::Reject(_)));
    }
}
