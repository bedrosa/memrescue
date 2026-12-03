//! GIF87a/GIF89a (GIF89a §17 a §27): cabecera, descriptor de pantalla lógica (§18), paleta
//! global (§19), bloques de imagen (§20 a §22) y de extensión (§23 a §26) con subbloques, y
//! trailer `3B` (§27).

use super::{Calc, Halt, Win};
use crate::result::SizeSource;

/// Recorre subbloques desde `off` hasta el terminador; devuelve el desplazamiento siguiente.
fn sub_blocks(w: &mut Win<'_, '_>, mut off: u64) -> Result<u64, Halt> {
    loop {
        let n = u64::from(w.u8(off)?);
        off += 1;
        if n == 0 {
            return Ok(off);
        }
        off += n;
    }
}

fn palette(flags: u8) -> u64 {
    if flags & 0x80 != 0 {
        3 << ((flags & 7) + 1)
    } else {
        0
    }
}

pub fn size(w: &mut Win<'_, '_>) -> Result<Calc, Halt> {
    let h = w.bytes::<13>(0)?;
    if &h[..3] != b"GIF" || !(&h[3..6] == b"87a" || &h[3..6] == b"89a") {
        return Ok(Calc::Reject("cabecera GIF no válida"));
    }
    let width = u16::from_le_bytes([h[6], h[7]]);
    let height = u16::from_le_bytes([h[8], h[9]]);
    if width == 0 || height == 0 {
        return Ok(Calc::Reject("pantalla lógica de tamaño cero"));
    }
    let mut off = 13 + palette(h[10]);
    let mut first = true;
    loop {
        let b = w.u8(off)?;
        match b {
            0x2C => {
                let d = w.bytes::<10>(off)?;
                let iw = u16::from_le_bytes([d[5], d[6]]);
                let ih = u16::from_le_bytes([d[7], d[8]]);
                if iw == 0 || ih == 0 {
                    return Ok(if first {
                        Calc::Reject("imagen de tamaño cero")
                    } else {
                        Calc::Broken {
                            len: off,
                            reason: "descriptor de imagen no válido",
                        }
                    });
                }
                off += 10 + palette(d[9]);
                let lzw = w.u8(off)?;
                if !(2..=8).contains(&lzw) {
                    return Ok(if first {
                        Calc::Reject("tamaño de código LZW no válido")
                    } else {
                        Calc::Broken {
                            len: off,
                            reason: "tamaño de código LZW no válido",
                        }
                    });
                }
                off = sub_blocks(w, off + 1)?;
            }
            0x21 => {
                off = sub_blocks(w, off + 2)?;
            }
            0x3B => {
                if first {
                    return Ok(Calc::Reject("GIF sin bloques"));
                }
                return Ok(Calc::Sized {
                    len: off + 1,
                    source: SizeSource::Structure,
                    end_verified: true,
                });
            }
            _ => {
                return Ok(if first {
                    Calc::Reject("bloque GIF desconocido")
                } else {
                    Calc::Broken {
                        len: off,
                        reason: "bloque GIF desconocido",
                    }
                })
            }
        }
        if first {
            w.validated();
            first = false;
        }
        w.good(off);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testutil::{calc, pad};
    use super::*;
    use crate::library::Calculator;

    pub fn gif(frames: usize) -> Vec<u8> {
        let mut v = b"GIF89a".to_vec();
        v.extend_from_slice(&[4, 0, 4, 0, 0x80, 0, 0]);
        v.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        for _ in 0..frames {
            v.extend_from_slice(&[0x21, 0xF9, 4, 0, 10, 0, 0, 0]);
            v.extend_from_slice(&[0x2C, 0, 0, 0, 0, 4, 0, 4, 0, 0, 2]);
            v.extend_from_slice(&[200]);
            v.extend(std::iter::repeat_n(0x11u8, 200));
            v.extend_from_slice(&[3, 1, 2, 3, 0]);
        }
        v.push(0x3B);
        v
    }

    #[test]
    fn valid_broken_and_rejected() {
        let g = gif(3);
        let n = g.len() as u64;
        assert_eq!(
            calc(Calculator::Gif, &pad(g.clone(), 2048)),
            Calc::Sized {
                len: n,
                source: SizeSource::Structure,
                end_verified: true
            }
        );
        let mut b = g.clone();
        // El segundo fotograma empieza con un bloque desconocido.
        let second = 19 + 8 + 11 + 1 + 200 + 5;
        b[second] = 0x99;
        assert!(
            matches!(calc(Calculator::Gif, &b), Calc::Broken { len, .. } if len == second as u64)
        );
        let mut r = g;
        r[6] = 0;
        r[7] = 0;
        assert!(matches!(calc(Calculator::Gif, &r), Calc::Reject(_)));
    }
}
