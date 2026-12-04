//! OLE / Compound File Binary ([MS-CFB]): cabecera de 512 bytes (§2.2), sectores de 512 bytes
//! (versión 3) o 4096 (versión 4), FAT (§2.3) localizada por el DIFAT de la cabecera y su cadena
//! (§2.5), y directorio (§2.6).
//!
//! Tamaño = (mayor sector no libre de la FAT + 1) × tamaño de sector + cabecera (que ocupa un
//! sector). El final se considera verificado si la FAT se lee entera y la primera entrada del
//! directorio es la raíz. El tipo concreto sale de los nombres del directorio: `WordDocument`
//! (doc), `Workbook`/`Book` (xls), `PowerPoint Document` (ppt), `__substg1.0_*` (msg).

use super::{Calc, Halt, Win};
use crate::library::Category;
use crate::result::SizeSource;

const SIG: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const FREESECT: u32 = 0xFFFF_FFFF;
const ENDOFCHAIN: u32 = 0xFFFF_FFFE;
const MAXREGSECT: u32 = 0xFFFF_FFFA;
/// Máximo de sectores de FAT que se aceptan (4 GiB con sectores de 4096).
const MAX_FAT_SECTORS: u32 = 1 << 20;
/// Máximo de sectores de directorio que se examinan para clasificar.
const MAX_DIR_SECTORS: u32 = 1024;

pub fn size(w: &mut Win<'_, '_>) -> Result<Calc, Halt> {
    let h = w.vec(0, 512)?;
    let le16 = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]);
    let le32 = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
    if h[..8] != SIG {
        return Ok(Calc::Reject("firma CFB incompleta"));
    }
    let major = le16(0x1A);
    let shift = le16(0x1E);
    let ok = matches!((major, shift), (3, 9) | (4, 12))
        && le16(0x1C) == 0xFFFE
        && le16(0x20) == 6
        && le32(0x38) == 4096
        && (major == 4 || le32(0x28) == 0);
    let num_fat = le32(0x2C);
    let first_dir = le32(0x30);
    let first_difat = le32(0x44);
    let num_difat = le32(0x48);
    if !ok || num_fat == 0 || num_fat > MAX_FAT_SECTORS || first_dir > MAXREGSECT {
        return Ok(Calc::Reject("cabecera CFB no válida"));
    }
    let ss = 1u64 << shift;
    let per = (ss / 4) as u32;
    w.validated();
    w.good(512);
    // Lista de sectores de FAT: 109 en la cabecera y el resto en la cadena DIFAT.
    let mut fat: Vec<u32> = Vec::with_capacity(num_fat as usize);
    for i in 0..109usize {
        if fat.len() == num_fat as usize {
            break;
        }
        fat.push(le32(0x4C + 4 * i));
    }
    let mut d = first_difat;
    let mut hops = 0u32;
    while fat.len() < num_fat as usize {
        if d > MAXREGSECT || hops > num_difat {
            return Ok(Calc::Broken {
                len: 512,
                reason: "cadena DIFAT incompleta",
            });
        }
        let sec = w.vec((u64::from(d) + 1) * ss, ss as usize)?;
        for i in 0..(per - 1) as usize {
            if fat.len() == num_fat as usize {
                break;
            }
            fat.push(u32::from_le_bytes(
                sec[4 * i..4 * i + 4].try_into().expect("4"),
            ));
        }
        d = u32::from_le_bytes(sec[ss as usize - 4..].try_into().expect("4"));
        hops += 1;
    }
    if fat.iter().any(|s| *s > MAXREGSECT) {
        return Ok(Calc::Broken {
            len: 512,
            reason: "sector de FAT no válido",
        });
    }
    // Mayor sector en uso.
    let mut max_used: Option<u64> = None;
    for (k, s) in fat.iter().enumerate() {
        let sec = w.vec((u64::from(*s) + 1) * ss, ss as usize)?;
        for (j, e) in sec.as_chunks::<4>().0.iter().enumerate() {
            if u32::from_le_bytes(*e) != FREESECT {
                max_used = Some(k as u64 * u64::from(per) + j as u64);
            }
        }
    }
    let Some(max_used) = max_used else {
        return Ok(Calc::Broken {
            len: 512,
            reason: "FAT vacía",
        });
    };
    let len = (max_used + 2) * ss;
    // FAT de un sector `s` (para seguir la cadena del directorio).
    let next = |w: &mut Win<'_, '_>, s: u32| -> Result<u32, Halt> {
        let k = (s / per) as usize;
        let Some(fs) = fat.get(k) else {
            return Ok(ENDOFCHAIN);
        };
        w.le32((u64::from(*fs) + 1) * ss + 4 * u64::from(s % per))
    };
    // Directorio: raíz y nombres para clasificar.
    let mut root_ok = false;
    let mut class: Option<(&'static str, Category)> = None;
    let mut s = first_dir;
    let mut n = 0u32;
    while s <= MAXREGSECT && n < MAX_DIR_SECTORS && u64::from(s) <= max_used {
        let sec = w.vec((u64::from(s) + 1) * ss, ss as usize)?;
        for (i, e) in sec.as_chunks::<128>().0.iter().enumerate() {
            let nlen = usize::from(u16::from_le_bytes([e[64], e[65]])).min(64);
            let name: String = char::decode_utf16(
                e[..nlen.saturating_sub(2)]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c)),
            )
            .map(|c| c.unwrap_or('\u{FFFD}'))
            .collect();
            if n == 0 && i == 0 {
                root_ok = e[66] == 5 && name == "Root Entry";
            }
            let c = match name.as_str() {
                "WordDocument" => Some(("doc", Category::Documento)),
                "Workbook" | "Book" => Some(("xls", Category::HojaCalculo)),
                "PowerPoint Document" => Some(("ppt", Category::Presentacion)),
                x if x.starts_with("__substg1.0_") => Some(("msg", Category::Correo)),
                _ => None,
            };
            if class.is_none() {
                class = c;
            }
        }
        s = next(w, s)?;
        n += 1;
    }
    if let Some((e, c)) = class {
        w.classify(e, c);
    }
    Ok(Calc::Sized {
        len,
        source: SizeSource::Structure,
        end_verified: root_ok,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testutil::{calc, calc_on, pad};
    use super::*;
    use crate::library::Calculator;

    fn dir_entry(name: &str, kind: u8) -> Vec<u8> {
        let mut e = vec![0u8; 128];
        let u: Vec<u16> = name.encode_utf16().collect();
        for (i, c) in u.iter().enumerate() {
            e[2 * i..2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        e[64..66].copy_from_slice(&(((u.len() + 1) * 2) as u16).to_le_bytes());
        e[66] = kind;
        e
    }

    /// CFB versión 3: cabecera, FAT (sector 0), directorio (sector 1) y `data` sectores de datos.
    pub fn cfb(data_sectors: u32, stream: &str) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..8].copy_from_slice(&SIG);
        h[0x18..0x1A].copy_from_slice(&0x3Eu16.to_le_bytes());
        h[0x1A..0x1C].copy_from_slice(&3u16.to_le_bytes());
        h[0x1C..0x1E].copy_from_slice(&0xFFFEu16.to_le_bytes());
        h[0x1E..0x20].copy_from_slice(&9u16.to_le_bytes());
        h[0x20..0x22].copy_from_slice(&6u16.to_le_bytes());
        h[0x2C..0x30].copy_from_slice(&1u32.to_le_bytes());
        h[0x30..0x34].copy_from_slice(&1u32.to_le_bytes());
        h[0x38..0x3C].copy_from_slice(&4096u32.to_le_bytes());
        h[0x3C..0x40].copy_from_slice(&ENDOFCHAIN.to_le_bytes());
        h[0x44..0x48].copy_from_slice(&ENDOFCHAIN.to_le_bytes());
        for i in 0..109 {
            h[0x4C + 4 * i..0x50 + 4 * i].copy_from_slice(&FREESECT.to_le_bytes());
        }
        h[0x4C..0x50].copy_from_slice(&0u32.to_le_bytes());
        let mut fat = vec![0xFFu8; 512];
        fat[0..4].copy_from_slice(&0xFFFF_FFFDu32.to_le_bytes());
        fat[4..8].copy_from_slice(&ENDOFCHAIN.to_le_bytes());
        for i in 0..data_sectors {
            let s = 2 + i;
            let v = if i + 1 == data_sectors {
                ENDOFCHAIN
            } else {
                s + 1
            };
            fat[4 * s as usize..4 * s as usize + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mut dir = dir_entry("Root Entry", 5);
        dir.extend(dir_entry(stream, 2));
        dir.resize(512, 0);
        let mut v = h;
        v.extend(fat);
        v.extend(dir);
        v.extend(std::iter::repeat_n(0x42u8, 512 * data_sectors as usize));
        v
    }

    #[test]
    fn size_from_the_fat_and_type_from_the_directory() {
        let c = cfb(5, "WordDocument");
        let n = c.len() as u64;
        let (r, k) = calc_on(Calculator::Ole, &pad(c.clone(), 8192), &[], u64::MAX);
        assert_eq!(
            r,
            Calc::Sized {
                len: n,
                source: SizeSource::Structure,
                end_verified: true
            }
        );
        assert_eq!(k, Some(("doc", Category::Documento)));
        assert_eq!(
            calc_on(Calculator::Ole, &cfb(1, "Workbook"), &[], u64::MAX).1,
            Some(("xls", Category::HojaCalculo))
        );
        // Cabecera con versión imposible: no es CFB.
        let mut r = c.clone();
        r[0x1A] = 7;
        assert!(matches!(calc(Calculator::Ole, &r), Calc::Reject(_)));
        // FAT ilegible tras validar la cabecera.
        let (u, _) = calc_on(Calculator::Ole, &c, &[1], u64::MAX);
        assert_eq!(u, Calc::Unreadable { at: 512, len: 512 });
    }
}
