//! ZIP (APPNOTE.TXT 6.3.10): recorrido de cabeceras locales (§4.3.7) con sus datos y
//! descriptores (§4.3.9), directorio central (§4.3.12), registro y localizador ZIP64 (§4.3.14,
//! §4.3.15) y fin del directorio central (EOCD, §4.3.16) con su comentario. El final queda
//! verificado si el EOCD es coherente con el directorio recorrido (número de entradas, tamaño y
//! posición). Las entradas almacenadas sin cifrar se comprueban con su CRC-32 (validador de
//! segundo nivel).
//!
//! Reclasificación por contenido: OOXML si contiene `[Content_Types].xml` (ECMA-376 parte 2),
//! con `word/`, `xl/` o `ppt/` para el tipo concreto; ODF si la primera entrada es `mimetype`
//! almacenada con `application/vnd.oasis.opendocument.*` (ODF 1.2 parte 3 §3.3).

use super::{Calc, Halt, Win, CHUNK};
use crate::library::Category;
use crate::result::SizeSource;

const LOCAL: u32 = 0x0403_4B50;
const CENTRAL: u32 = 0x0201_4B50;
const DESCRIPTOR: u32 = 0x0807_4B50;
const EOCD: u32 = 0x0605_4B50;
const EOCD64: u32 = 0x0606_4B50;
const LOCATOR64: u32 = 0x0706_4B50;

#[derive(Default)]
struct Kind {
    content_types: bool,
    word: bool,
    xl: bool,
    ppt: bool,
    odf: Option<&'static str>,
}

impl Kind {
    fn see(&mut self, name: &[u8]) {
        if name == b"[Content_Types].xml" {
            self.content_types = true;
        }
        self.word |= name.starts_with(b"word/");
        self.xl |= name.starts_with(b"xl/");
        self.ppt |= name.starts_with(b"ppt/");
    }

    fn class(&self) -> Option<(&'static str, Category)> {
        if let Some(o) = self.odf {
            return Some(match o {
                "odt" => ("odt", Category::Documento),
                "ods" => ("ods", Category::HojaCalculo),
                _ => ("odp", Category::Presentacion),
            });
        }
        if !self.content_types {
            return None;
        }
        Some(if self.word {
            ("docx", Category::Documento)
        } else if self.xl {
            ("xlsx", Category::HojaCalculo)
        } else if self.ppt {
            ("pptx", Category::Presentacion)
        } else {
            ("ooxml", Category::Documento)
        })
    }
}

/// Busca la siguiente cabecera local o central desde `pos` (entradas con descriptor sin tamaño).
fn find_next_header(w: &mut Win<'_, '_>, mut pos: u64) -> Result<u64, Halt> {
    let stop = w.limit().min(w.max());
    loop {
        if pos + 4 > stop {
            return Err(if w.max() < w.limit() {
                Halt::OverMax
            } else {
                Halt::End
            });
        }
        let n = (stop - pos).min(CHUNK as u64) as usize;
        let v = w.scan_chunk(pos, n)?;
        for i in 0..v.len().saturating_sub(3) {
            if v[i] == b'P' && v[i + 1] == b'K' {
                let s = u32::from_le_bytes([v[i], v[i + 1], v[i + 2], v[i + 3]]);
                if s == LOCAL || s == CENTRAL {
                    return Ok(pos + i as u64);
                }
            }
        }
        pos += v.len().saturating_sub(3).max(1) as u64;
    }
}

/// Valores ZIP64 del campo extra 0x0001 (tamaño original, comprimido), si los hay.
fn zip64_sizes(extra: &[u8], usize32: u32, csize32: u32) -> (u64, u64) {
    let (mut u, mut c) = (u64::from(usize32), u64::from(csize32));
    let mut i = 0;
    while i + 4 <= extra.len() {
        let id = u16::from_le_bytes([extra[i], extra[i + 1]]);
        let len = usize::from(u16::from_le_bytes([extra[i + 2], extra[i + 3]]));
        let body = &extra[i + 4..(i + 4 + len).min(extra.len())];
        if id == 1 {
            let mut j = 0;
            let mut take = |v: &mut u64| {
                if *v == 0xFFFF_FFFF && j + 8 <= body.len() {
                    *v = u64::from_le_bytes(body[j..j + 8].try_into().expect("8 bytes"));
                    j += 8;
                }
            };
            take(&mut u);
            take(&mut c);
        }
        i += 4 + len;
    }
    (u, c)
}

fn crc_of(w: &mut Win<'_, '_>, mut pos: u64, len: u64) -> Result<u32, Halt> {
    let end = pos.checked_add(len).ok_or(Halt::End)?;
    let mut h = crc32fast::Hasher::new();
    while pos < end {
        let n = (end - pos).min(CHUNK as u64) as usize;
        h.update(&w.vec(pos, n)?);
        pos += n as u64;
    }
    Ok(h.finalize())
}

/// Tamaño del bloque de firma de un APK (documentación pública de Android, «APK Signature Scheme
/// v2»: tamaño u64, pares, el mismo tamaño y `APK Sig Block 42`) si empieza en `off`. Va entre la
/// última entrada y el directorio central.
fn apk_block(w: &mut Win<'_, '_>, off: u64) -> Result<Option<u64>, Halt> {
    let r = (|| {
        let size = w.le64(off)?;
        let Some(tail) = off.checked_add(size).filter(|_| size >= 24) else {
            return Ok(None);
        };
        // El tamaño no se cuenta a sí mismo: el bloque acaba en `off + 8 + size`.
        let b = w.bytes::<24>(tail - 16)?;
        Ok((b[..8] == size.to_le_bytes() && &b[8..] == b"APK Sig Block 42").then_some(size + 8))
    })();
    match r {
        Err(Halt::End | Halt::OverMax) => Ok(None),
        other => other,
    }
}

pub fn size(w: &mut Win<'_, '_>) -> Result<Calc, Halt> {
    let mut kind = Kind::default();
    let r = walk(w, &mut kind);
    if let Some((e, c)) = kind.class() {
        w.classify(e, c);
    }
    r
}

fn walk(w: &mut Win<'_, '_>, kind: &mut Kind) -> Result<Calc, Halt> {
    let mut off: u64 = 0;
    let mut entries: u64 = 0;
    loop {
        let sig = w.le32(off)?;
        w.good(off);
        if sig == LOCAL {
            let h = w.bytes::<30>(off)?;
            let le16 = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]);
            let le32 = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
            let (version, flags, method) = (le16(4), le16(6), le16(8));
            let (crc, csize32, usize32) = (le32(14), le32(18), le32(22));
            let (nlen, xlen) = (u64::from(le16(26)), u64::from(le16(28)));
            let bad = |entries: u64, off: u64, why: &'static str| {
                if entries == 0 {
                    Calc::Reject(why)
                } else {
                    Calc::Broken {
                        len: off,
                        reason: why,
                    }
                }
            };
            if (version & 0xFF) > 63 || method > 99 || nlen == 0 {
                return Ok(bad(entries, off, "cabecera local ZIP no válida"));
            }
            let name = w.vec(off + 30, nlen as usize)?;
            if name.iter().any(|&c| c < 0x20) {
                return Ok(bad(entries, off, "nombre de entrada ZIP no válido"));
            }
            let extra = w.vec(off + 30 + nlen, xlen as usize)?;
            let (_, csize) = zip64_sizes(&extra, usize32, csize32);
            let data = off + 30 + nlen + xlen;
            if entries == 0 {
                w.validated();
                if name == b"mimetype" && method == 0 && csize <= 128 {
                    let m = w.vec(data, csize as usize)?;
                    let tail = m.strip_prefix(b"application/vnd.oasis.opendocument.");
                    kind.odf = match tail {
                        Some(b"text") => Some("odt"),
                        Some(b"spreadsheet") => Some("ods"),
                        Some(b"presentation") => Some("odp"),
                        _ => None,
                    };
                }
            }
            kind.see(&name);
            let next = if flags & 8 != 0 && csize == 0 {
                // Tamaño desconocido hasta el descriptor: siguiente cabecera.
                w.declared(w.limit());
                let n = find_next_header(w, data)?;
                w.declared(n);
                n
            } else {
                let mut next = data.saturating_add(csize);
                w.declared(next);
                if next == u64::MAX {
                    return Err(Halt::End);
                }
                if flags & 8 == 0 && method == 0 && flags & 1 == 0 {
                    w.good(off);
                    if crc_of(w, data, csize)? != crc {
                        return Ok(Calc::Broken {
                            len: off,
                            reason: "CRC de entrada ZIP almacenada incorrecto",
                        });
                    }
                }
                if flags & 8 != 0 {
                    // Descriptor con firma opcional; 12 o 20 bytes (ZIP64) sin ella.
                    let has_sig = w.le32(next)? == DESCRIPTOR;
                    let base = if has_sig { 4 } else { 0 };
                    let mut found = None;
                    for body in [12u64, 20] {
                        let Some(cand) = next.checked_add(base + body) else {
                            break;
                        };
                        if let Ok(s) = w.le32(cand) {
                            if s == LOCAL || s == CENTRAL || apk_block(w, cand)?.is_some() {
                                found = Some(cand);
                                break;
                            }
                        }
                    }
                    next = match found {
                        Some(n) => n,
                        None => {
                            return Ok(Calc::Broken {
                                len: next,
                                reason: "descriptor de datos ZIP no válido",
                            })
                        }
                    };
                }
                next
            };
            entries += 1;
            off = next;
            continue;
        }
        if entries == 0 {
            return Ok(Calc::Reject("sin cabecera local"));
        }
        if sig != CENTRAL && sig != EOCD && sig != EOCD64 {
            if let Some(n) = apk_block(w, off)? {
                if w.le32(off + n)? == CENTRAL {
                    off += n;
                    continue;
                }
            }
            return Ok(Calc::Broken {
                len: off,
                reason: "firma inesperada tras las entradas ZIP",
            });
        }
        // Directorio central.
        let cd_start = off;
        let mut cd_entries: u64 = 0;
        while w.le32(off)? == CENTRAL {
            let h = w.bytes::<46>(off)?;
            let le16 = |i: usize| u64::from(u16::from_le_bytes([h[i], h[i + 1]]));
            off += 46 + le16(28) + le16(30) + le16(32);
            cd_entries += 1;
            w.good(off);
        }
        let cd_end = off;
        let mut z64: Option<(u64, u64, u64)> = None;
        if w.le32(off)? == EOCD64 {
            let rec = w.le64(off + 4)?;
            let b = w.bytes::<56>(off)?;
            let le64 = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
            z64 = Some((le64(32), le64(40), le64(48)));
            off = off
                .checked_add(12)
                .and_then(|o| o.checked_add(rec))
                .ok_or(Halt::End)?;
            if w.le32(off)? != LOCATOR64 {
                return Ok(Calc::Broken {
                    len: cd_end,
                    reason: "falta el localizador ZIP64",
                });
            }
            off += 20;
        }
        if w.le32(off)? != EOCD {
            return Ok(Calc::Broken {
                len: cd_end,
                reason: "falta el fin del directorio central",
            });
        }
        let e = w.bytes::<22>(off)?;
        let le16 = |i: usize| u64::from(u16::from_le_bytes([e[i], e[i + 1]]));
        let le32 = |i: usize| u64::from(u32::from_le_bytes([e[i], e[i + 1], e[i + 2], e[i + 3]]));
        let (mut total, mut size, mut start) = (le16(10), le32(12), le32(16));
        if let Some((t, s, o)) = z64 {
            if total == 0xFFFF {
                total = t;
            }
            if size == 0xFFFF_FFFF {
                size = s;
            }
            if start == 0xFFFF_FFFF {
                start = o;
            }
        }
        let len = off + 22 + le16(20);
        let coherent = total == cd_entries && size == cd_end - cd_start && start == cd_start;
        if coherent {
            // El comentario debe existir (fin dentro del área).
            if len > w.limit() {
                return Err(Halt::End);
            }
        }
        // Entradas, directorio y EOCD encadenados: contiguo aunque los totales no cuadren.
        w.good(len);
        return Ok(Calc::Sized {
            len,
            source: SizeSource::Structure,
            end_verified: coherent,
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::testutil::{calc, calc_on, pad};
    use super::*;
    use crate::library::Calculator;

    /// ZIP almacenado (método 0) con las entradas dadas.
    pub fn zip(entries: &[(&str, &[u8])], comment: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in entries {
            let crc = crc32fast::hash(data);
            let off = v.len() as u32;
            v.extend_from_slice(&LOCAL.to_le_bytes());
            v.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            v.extend_from_slice(&crc.to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(name.len() as u16).to_le_bytes());
            v.extend_from_slice(&[0, 0]);
            v.extend_from_slice(name.as_bytes());
            v.extend_from_slice(data);
            cd.extend_from_slice(&CENTRAL.to_le_bytes());
            cd.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0; 12]);
            cd.extend_from_slice(&off.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = v.len() as u32;
        v.extend_from_slice(&cd);
        v.extend_from_slice(&EOCD.to_le_bytes());
        v.extend_from_slice(&[0, 0, 0, 0]);
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        v.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        v.extend_from_slice(&cd_off.to_le_bytes());
        v.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        v.extend_from_slice(comment);
        v
    }

    #[test]
    fn valid_ooxml_odf_broken_and_rejected() {
        let z = zip(&[("a.txt", &[1u8; 700]), ("b/c.bin", &[2u8; 900])], b"hola");
        let n = z.len() as u64;
        assert_eq!(
            calc(Calculator::Zip, &pad(z.clone(), 4096)),
            Calc::Sized {
                len: n,
                source: SizeSource::Structure,
                end_verified: true
            }
        );
        let d = zip(
            &[
                ("[Content_Types].xml", b"<Types/>"),
                ("word/document.xml", b"<w/>"),
            ],
            b"",
        );
        let (c, k) = calc_on(Calculator::Zip, &d, &[], u64::MAX);
        assert!(matches!(
            c,
            Calc::Sized {
                end_verified: true,
                ..
            }
        ));
        assert_eq!(k, Some(("docx", Category::Documento)));
        let o = zip(
            &[
                (
                    "mimetype",
                    b"application/vnd.oasis.opendocument.spreadsheet",
                ),
                ("content.xml", b"<x/>"),
            ],
            b"",
        );
        assert_eq!(
            calc_on(Calculator::Zip, &o, &[], u64::MAX).1,
            Some(("ods", Category::HojaCalculo))
        );
        // Entrada almacenada sobrescrita: CRC incorrecto en la segunda entrada.
        let mut b = z.clone();
        b[800] ^= 0xFF;
        assert!(matches!(
            calc(Calculator::Zip, &b),
            Calc::Broken { len: 735, .. }
        ));
        // EOCD incoherente: tamaño estimado sin verificar.
        let mut e = z.clone();
        let p = e.len() - 4 - 2 - 4;
        e[p] ^= 1;
        assert!(matches!(
            calc(Calculator::Zip, &e),
            Calc::Sized {
                end_verified: false,
                ..
            }
        ));
        // Truncado antes del directorio central.
        assert!(matches!(
            calc(Calculator::Zip, &z[..1200]),
            Calc::Broken { .. }
        ));
        // Cabecera local con un nombre de control: no es un ZIP.
        let mut r = z;
        r[30] = 1;
        assert!(matches!(calc(Calculator::Zip, &r), Calc::Reject(_)));
    }

    /// Cabecera local «a» con versión 45 y un campo ZIP64 con el tamaño comprimido dado.
    fn local64(method: u16, csize: u64) -> Vec<u8> {
        let mut v = LOCAL.to_le_bytes().to_vec();
        v.extend_from_slice(&[45, 0, 0, 0]);
        v.extend_from_slice(&method.to_le_bytes());
        v.extend_from_slice(&[0; 8]);
        v.extend_from_slice(&u32::MAX.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&[1, 0, 12, 0, b'a']);
        v.extend_from_slice(&[1, 0, 8, 0]);
        v.extend_from_slice(&csize.to_le_bytes());
        v
    }

    #[test]
    fn hostile_zip64_sizes_do_not_overflow() {
        for method in [0, 8] {
            for csize in [u64::MAX - 15, u64::MAX, u64::MAX - 43, 1 << 63] {
                let c = calc(Calculator::Zip, &local64(method, csize));
                assert!(matches!(c, Calc::Broken { .. }), "{method} {csize}: {c:?}");
            }
        }
        // Registro EOCD ZIP64 con un tamaño imposible.
        let mut z = zip(&[("a.txt", &[1u8; 700])], b"");
        z.truncate(z.len() - 22);
        z.extend_from_slice(&EOCD64.to_le_bytes());
        z.extend_from_slice(&(u64::MAX - 3).to_le_bytes());
        z.extend_from_slice(&[0; 100]);
        assert!(matches!(calc(Calculator::Zip, &z), Calc::Broken { .. }));
    }

    /// APK: bloque de firma (esquema v2) entre la última entrada y el directorio central.
    fn apk(descriptor: bool) -> Vec<u8> {
        let mut z = zip(&[("classes.dex", &[3u8; 900])], b"");
        let cd = z.len() - 22 - 46 - 11;
        let mut block = Vec::new();
        let size = 1000u64 + 24;
        block.extend_from_slice(&size.to_le_bytes());
        block.extend_from_slice(&[0x77; 1000]);
        block.extend_from_slice(&size.to_le_bytes());
        block.extend_from_slice(b"APK Sig Block 42");
        if descriptor {
            z[6] = 8;
            let mut d = DESCRIPTOR.to_le_bytes().to_vec();
            d.extend_from_slice(&z[14..26]);
            block = [d, block].concat();
        }
        let start = (cd + block.len()) as u32;
        z.splice(cd..cd, block);
        let p = z.len() - 6;
        z[p..p + 4].copy_from_slice(&start.to_le_bytes());
        z
    }

    #[test]
    fn a_signed_apk_keeps_its_central_directory() {
        for descriptor in [false, true] {
            let z = apk(descriptor);
            let n = z.len() as u64;
            assert_eq!(
                calc(Calculator::Zip, &pad(z, 8192)),
                Calc::Sized {
                    len: n,
                    source: SizeSource::Structure,
                    end_verified: true
                },
                "descriptor {descriptor}"
            );
        }
    }
}
