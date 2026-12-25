//! PDF (ISO 32000-1 §7.5): `%PDF-` seguido de `d.d` (§7.5.2) y final `startxref`, desplazamiento
//! y `%%EOF` (§7.5.5).
//!
//! Un `%%EOF` por sí solo no prueba nada: un PDF linealizado (anexo F) tiene uno tras la primera
//! página, cada actualización incremental (§7.5.6) añade otro, y un fichero de datos puede
//! contener el texto. El final solo se da por verificado si:
//!
//! 1. el `startxref` anterior lleva, relativo a la cabecera (o al inicio del fichero si hay bytes
//!    previos), a una tabla `xref` o a un flujo de referencias (`/XRef`, §7.5.8);
//! 2. esa sección está después del `%%EOF` anterior (es la de esta revisión y no la de otro
//!    fichero o copia) o, en un PDF linealizado, `/L` coincide con la longitud; y
//! 3. lo que sigue no es la continuación del fichero (otra actualización incremental cuyo final
//!    falta o no se pudo leer).
//!
//! Las imágenes `DCTDecode` son JPEG completos y los adjuntos pueden ser cualquier formato: la
//! búsqueda no se detiene en firmas ajenas, solo tras [`MAX_INNER`] cabeceras `%PDF-` (así cada
//! byte del área se recorre un número acotado de veces).

use super::{Calc, Halt, Win, CHUNK};
use crate::result::SizeSource;

/// Cabeceras `%PDF-d.d` (adjuntos sin comprimir u otros ficheros) que se cruzan buscando el final.
const MAX_INNER: u32 = 16;
/// Bytes que se examinan en busca del diccionario de linealización (anexo F.2: los primeros 1024).
const LIN_WINDOW: u64 = 1024;
/// Bytes que se examinan detrás de `%%EOF` para saber si el fichero continúa.
const AFTER: u64 = 512;
/// Bytes que se examinan de un objeto de flujo de referencias en busca de `/XRef`.
const XREF_WINDOW: u64 = 4096;

const EOF: &[u8] = b"%%EOF";
/// Longitud de `%PDF-d.d`.
const HEADER: usize = 8;

fn is_header(b: &[u8]) -> bool {
    b.len() >= HEADER
        && b.starts_with(b"%PDF-")
        && b[5].is_ascii_digit()
        && b[6] == b'.'
        && b[7].is_ascii_digit()
}

fn is_space(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn skip_space(b: &[u8]) -> &[u8] {
    let n = b.iter().take_while(|c| is_space(**c)).count();
    &b[n..]
}

/// Entero decimal al inicio de `b` y el resto.
fn number(b: &[u8]) -> Option<(u64, &[u8])> {
    let n = b.iter().take_while(|c| c.is_ascii_digit()).count();
    let v = std::str::from_utf8(&b[..n]).ok()?.parse().ok()?;
    Some((v, &b[n..]))
}

/// Resto tras `n g obj`, si `b` empieza por un objeto indirecto (§7.3.10).
fn object(b: &[u8]) -> Option<&[u8]> {
    let (_, r) = number(b)?;
    let (_, r) = number(skip_space(r))?;
    skip_space(r).strip_prefix(b"obj")
}

fn find(b: &[u8], pat: &[u8]) -> Option<usize> {
    b.windows(pat.len()).position(|w| w == pat)
}

/// Lee hasta `n` bytes desde `off` sin pasar de `stop`; se acorta ante el primer byte no fiable,
/// cuyo desplazamiento absoluto se devuelve aparte.
fn peek(w: &mut Win<'_, '_>, off: u64, n: u64, stop: u64) -> Result<(Vec<u8>, Option<u64>), Halt> {
    let n = n.min(stop.saturating_sub(off));
    match w.vec(off, n as usize) {
        Ok(v) => Ok((v, None)),
        Err(Halt::Untrusted(at)) => {
            let good = at - w.start() - off;
            Ok((w.vec(off, good as usize)?, Some(at)))
        }
        Err(e) => Err(e),
    }
}

/// Longitud declarada (`/L`) por el diccionario de linealización, si lo hay.
fn linearized(head: &[u8]) -> Option<u64> {
    let p = find(head, b"/Linearized")?;
    let start = head[..p].windows(2).rposition(|x| x == b"<<").unwrap_or(p);
    let end = find(&head[p..], b">>").map_or(head.len(), |e| p + e);
    let dict = &head[start..end];
    // Un diccionario linealizado sin `/L` legible no coincide con ninguna longitud.
    let l = (0..dict.len()).find_map(|i| {
        let r = dict[i..].strip_prefix(b"/L")?;
        number(skip_space(r)).map(|(v, _)| v)
    });
    Some(l.unwrap_or(u64::MAX))
}

enum Token {
    Eof,
    Header,
}

/// `%%EOF` y cabeceras `%PDF-d.d` en `b`; sin `last`, deja para el siguiente trozo los inicios que
/// podrían quedar cortados.
fn tokens(b: &[u8], last: bool) -> Vec<(usize, Token)> {
    let n = if last {
        b.len()
    } else {
        b.len().saturating_sub(HEADER - 1)
    };
    (0..n)
        .filter(|i| b[*i] == b'%')
        .filter_map(|i| {
            if b[i..].starts_with(EOF) {
                Some((i, Token::Eof))
            } else if is_header(&b[i..]) {
                Some((i, Token::Header))
            } else {
                None
            }
        })
        .collect()
}

struct Search {
    /// Cabecera `%PDF-` (relativa al inicio del fichero).
    header: u64,
    stop: u64,
    linear: Option<u64>,
    /// La longitud `/L` ya coincidió (lo que sigue son actualizaciones).
    linear_ok: bool,
    /// Final del último `%%EOF` visto, válido o no.
    prev_eof: u64,
    /// Final de la última revisión validada.
    best: Option<u64>,
    /// Primer byte no fiable (absoluto) detrás de `best`.
    unread: Option<u64>,
    inner: u32,
}

impl Search {
    /// Sección de referencias de esta revisión: `xref` u objeto con `/XRef` en `x`.
    fn is_xref(&self, w: &mut Win<'_, '_>, x: u64, eof: u64) -> Result<bool, Halt> {
        let (b, _) = peek(w, x, XREF_WINDOW, eof)?;
        let b = skip_space(&b);
        if let Some(r) = b.strip_prefix(b"xref") {
            return Ok(r.first().is_some_and(|c| is_space(*c)));
        }
        Ok(object(b).is_some_and(|r| find(r, b"/XRef").is_some()))
    }

    /// Final (con su fin de línea) del `%%EOF` de `s` y si es el de una revisión coherente.
    fn eof(&mut self, w: &mut Win<'_, '_>, s: u64) -> Result<(u64, bool), Halt> {
        let mut end = s + EOF.len() as u64;
        let (eol, _) = peek(w, end, 2, self.stop)?;
        end += match eol.as_slice() {
            [b'\r', b'\n'] => 2,
            [b'\r' | b'\n', ..] => 1,
            _ => 0,
        };
        let floor = std::mem::replace(&mut self.prev_eof, end);
        let from = s.saturating_sub(64).max(self.header);
        let (before, bad) = peek(w, from, s - from, s)?;
        if bad.is_some() {
            return Ok((end, false));
        }
        let key = b"startxref";
        let Some(p) = before.windows(key.len()).rposition(|x| x == key) else {
            return Ok((end, false));
        };
        let Some((n, rest)) = number(skip_space(&before[p + key.len()..])) else {
            return Ok((end, false));
        };
        if !skip_space(rest).is_empty() {
            return Ok((end, false));
        }
        let bases = [Some(self.header), (self.header > 0).then_some(0)];
        for base in bases.into_iter().flatten() {
            let Some(x) = base.checked_add(n).filter(|x| *x < s && *x > base) else {
                continue;
            };
            let whole = self
                .linear
                .and_then(|l| base.checked_add(l))
                .is_some_and(|e| (s + EOF.len() as u64..=end).contains(&e));
            let revision = x >= floor && (self.linear.is_none() || self.linear_ok);
            if (whole || revision) && self.is_xref(w, x, s)? {
                self.linear_ok |= whole;
                return Ok((end, true));
            }
        }
        Ok((end, false))
    }

    /// `true` si detrás de `end` el fichero continúa con una actualización incremental o si no se
    /// puede saber porque no se pudo leer.
    fn continues(&mut self, w: &mut Win<'_, '_>, end: u64) -> Result<bool, Halt> {
        let (b, bad) = peek(w, end, AFTER, self.stop)?;
        let next = skip_space(&b);
        if next.len() < 32 && bad.is_some() {
            return Ok(true);
        }
        Ok(object(next).is_some()
            || next.starts_with(b"xref")
            || (next.starts_with(b"%") && !next.starts_with(b"%PDF-")))
    }

    /// Procesa los tokens de un trozo; `Some` si el final quedó decidido.
    fn chunk(
        &mut self,
        w: &mut Win<'_, '_>,
        base: u64,
        b: &[u8],
        last: bool,
    ) -> Result<Option<bool>, Halt> {
        for (i, t) in tokens(b, last) {
            match t {
                Token::Header => {
                    self.inner += 1;
                    if self.inner > MAX_INNER {
                        return Ok(Some(false));
                    }
                }
                Token::Eof => {
                    let (end, valid) = self.eof(w, base + i as u64)?;
                    if valid {
                        self.best = Some(end);
                        self.unread = None;
                        w.good(end);
                        if !self.continues(w, end)? {
                            return Ok(Some(true));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// Recorre el área; `true` si encontró el final verificado.
    fn run(&mut self, w: &mut Win<'_, '_>) -> Result<bool, Halt> {
        let mut pos = self.header + HEADER as u64;
        let mut window: Vec<u8> = Vec::new();
        // Trozos crecientes: un final cercano no cuesta un trozo entero.
        let mut step = 4096;
        loop {
            let base = pos - window.len() as u64;
            let (v, bad) = peek(w, pos, step, self.stop)?;
            step = (step * 2).min(CHUNK as u64);
            window.extend_from_slice(&v);
            pos += v.len() as u64;
            let last = bad.is_some() || pos >= self.stop;
            if let Some(done) = self.chunk(w, base, &window, last)? {
                return Ok(done);
            }
            match bad {
                Some(at) => {
                    self.unread.get_or_insert(at);
                    window.clear();
                    pos = w.after_bad_sector(at);
                }
                None => {
                    let keep = window.len().min(HEADER - 1);
                    window.drain(..window.len() - keep);
                }
            }
            if pos >= self.stop {
                return Ok(false);
            }
        }
    }
}

pub fn size(w: &mut Win<'_, '_>) -> Result<Calc, Halt> {
    let header = w.header();
    if !is_header(&w.bytes::<HEADER>(header)?) {
        return Ok(Calc::Reject("versión de PDF no válida"));
    }
    w.validated();
    w.good(header + HEADER as u64);
    let stop = w.limit().min(w.max());
    // Con el inicio ilegible no se sabe si es linealizado: solo vale la regla de la revisión.
    let (head, _) = peek(w, header, LIN_WINDOW, stop)?;
    let mut s = Search {
        header,
        stop,
        linear: linearized(&head),
        linear_ok: false,
        prev_eof: 0,
        best: None,
        unread: None,
        inner: 0,
    };
    let verified = s.run(w)?;
    Ok(match s.best {
        Some(len) => {
            if let (false, Some(at)) = (verified, s.unread) {
                w.unreadable(at);
            }
            Calc::Sized {
                len,
                source: SizeSource::Footer,
                end_verified: verified,
            }
        }
        None => Calc::NeedsFooter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linearization_dictionary() {
        assert_eq!(linearized(b"%PDF-1.4\n1 0 obj << /Type /X >>"), None);
        assert_eq!(
            linearized(b"%PDF-1.4\n1 0 obj << /Linearized 1 /H [1 2] /L 5120/O 3 >>"),
            Some(5120)
        );
        assert_eq!(
            linearized(b"%PDF-1.4\n1 0 obj << /L 77 /Linearized 1.0 >> /L 99"),
            Some(77)
        );
        assert_eq!(linearized(b"<< /Linearized 1 >>"), Some(u64::MAX));
        assert_eq!(
            linearized(b"<< /Linearized 1 /L 99999999999999999999999 >>"),
            Some(u64::MAX)
        );
    }

    #[test]
    fn tokens_cut_at_a_chunk_edge_wait_for_the_next_one() {
        let b = b"..%%EOF%PDF-1.7";
        assert_eq!(tokens(b, true).len(), 2);
        assert_eq!(tokens(&b[..10], false).len(), 1);
        assert_eq!(tokens(&b[..6], false).len(), 0);
        assert_eq!(tokens(&b[..7], true).len(), 1);
    }
}
