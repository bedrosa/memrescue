//! Área de uso del sistema: SUSP (IEEE P1281, *System Use Sharing Protocol* 1.12) y las entradas
//! de Rock Ridge (IEEE P1282, RRIP 1.12).
//!
//! Cada entrada: firma (2 bytes), longitud (1, incluye la cabecera), versión (1), datos. Se
//! interpretan:
//!
//! | Firma | Uso |
//! |---|---|
//! | `SP` | indicador SUSP en el `.` de la raíz, con los bytes que se saltan (`LEN_SKP`) |
//! | `CE` | área de continuación (bloque, desplazamiento, longitud) |
//! | `ER` | extensión en uso (`RRIP_1991A`, `IEEE_P1282`, `IEEE_1282`) |
//! | `ST`, `PD`, `ES` | terminador, relleno, selector |
//! | `RR` | indicador de Rock Ridge 1.09 |
//! | `PX`, `PN` | modo, enlaces, propietario, número de serie, dispositivo |
//! | `NM`, `SL` | nombre y enlace simbólico (con continuación) |
//! | `TF` | fechas (formato corto o largo) |
//! | `CL`, `PL`, `RE` | reubicación de directorios profundos |
//! | `SF`, `ZF` | fichero disperso (no soportado) y comprimido con zisofs (se informa) |
//!
//! **Límites** (datos del origen): como mucho [`MAX_CE_HOPS`] áreas de continuación por registro,
//! [`MAX_SU_BYTES`] bytes en total y detección exacta de bucles (`CE` que vuelve a un área ya
//! leída). Un área de continuación ilegible no se interpreta. Lo que se conserva de cada registro
//! también está acotado ([`MAX_NAME_BYTES`], [`MAX_SYMLINK_BYTES`], [`MAX_RECORD_ISSUES`]): muchos
//! registros pueden apuntar a la misma área.

use std::collections::HashSet;
use std::fmt;

use mr_io::IoError;

use crate::dir::both32;
use crate::time::{parse_long, parse_short, TimeField};

/// Áreas de continuación por registro.
pub const MAX_CE_HOPS: u32 = 32;
/// Bytes de uso del sistema por registro (área del registro y continuaciones).
pub const MAX_SU_BYTES: usize = 64 * 1024;
/// Bytes de un nombre `NM` (ningún sistema POSIX habitual pasa de 255).
pub const MAX_NAME_BYTES: usize = 1024;
/// Bytes del destino de un enlace simbólico (`PATH_MAX` habitual).
pub const MAX_SYMLINK_BYTES: usize = 4096;
/// Problemas que se guardan por registro (después, [`SuspIssue::TooManyIssues`]).
pub const MAX_RECORD_ISSUES: usize = 16;

/// Identificadores de extensión de Rock Ridge (RRIP 1.09, 1.10 y 1.12).
pub const RRIP_IDS: [&str; 3] = ["RRIP_1991A", "IEEE_P1282", "IEEE_1282"];

/// Resultado de leer un área de continuación.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CeFetch {
    Data(Vec<u8>),
    /// Algún sector no es fiable (LBA del origen).
    Unreadable(Vec<u64>),
    OutsideSource,
}

/// Lectura de las áreas de continuación (bloque lógico, desplazamiento, longitud).
pub trait ContinuationSource {
    fn fetch(&self, block: u32, offset: u32, len: u32) -> Result<CeFetch, IoError>;
}

/// Problema al interpretar el área de uso del sistema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuspIssue {
    /// Entrada con longitud menor que 4 o que se sale del área.
    Malformed {
        signature: [u8; 2],
    },
    /// Datos de una entrada conocida demasiado cortos.
    ShortEntry {
        signature: [u8; 2],
    },
    ContinuationUnreadable {
        block: u32,
        lbas: Vec<u64>,
    },
    ContinuationOutsideSource {
        block: u32,
    },
    ContinuationLoop {
        block: u32,
        offset: u32,
    },
    TooManyContinuations,
    /// El área de continuación cruza el bloque lógico (SUSP 5.1).
    ContinuationBeyondBlock {
        block: u32,
        offset: u32,
        len: u32,
    },
    TooLarge,
    /// Los bytes que se saltan (`LEN_SKP`) superan el área.
    SkipBeyondArea,
    /// `NM` tras un `NM` completo.
    NameRepeated,
    /// Fichero disperso (`SF`): no se interpreta, se lee como si no lo fuera.
    SparseUnsupported,
    /// Nombre de más de [`MAX_NAME_BYTES`]: se corta.
    NameTooLong,
    /// Destino de más de [`MAX_SYMLINK_BYTES`]: se corta.
    SymlinkTooLong,
    /// Más de [`MAX_RECORD_ISSUES`] problemas en el registro: el resto no se guarda.
    TooManyIssues,
}

impl SuspIssue {
    pub fn code(&self) -> &'static str {
        match self {
            SuspIssue::Malformed { .. } => "susp_malformed",
            SuspIssue::ShortEntry { .. } => "susp_short_entry",
            SuspIssue::ContinuationUnreadable { .. } => "susp_ce_unreadable",
            SuspIssue::ContinuationOutsideSource { .. } => "susp_ce_outside_source",
            SuspIssue::ContinuationLoop { .. } => "susp_ce_loop",
            SuspIssue::TooManyContinuations => "susp_ce_too_many",
            SuspIssue::ContinuationBeyondBlock { .. } => "susp_ce_beyond_block",
            SuspIssue::TooLarge => "susp_too_large",
            SuspIssue::SkipBeyondArea => "susp_skip_beyond_area",
            SuspIssue::NameRepeated => "rr_name_repeated",
            SuspIssue::SparseUnsupported => "rr_sparse_unsupported",
            SuspIssue::NameTooLong => "rr_name_too_long",
            SuspIssue::SymlinkTooLong => "rr_symlink_too_long",
            SuspIssue::TooManyIssues => "susp_too_many_issues",
        }
    }
}

fn sig(s: [u8; 2]) -> String {
    String::from_utf8_lossy(&s).into_owned()
}

impl fmt::Display for SuspIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SuspIssue::Malformed { signature } => {
                write!(f, "entrada SUSP «{}» mal formada: el resto del área no se lee", sig(*signature))
            }
            SuspIssue::ShortEntry { signature } => {
                write!(f, "entrada «{}» demasiado corta", sig(*signature))
            }
            SuspIssue::ContinuationUnreadable { block, lbas } => write!(
                f,
                "el área de continuación del bloque {block} es ilegible (LBA {lbas:?})"
            ),
            SuspIssue::ContinuationOutsideSource { block } => {
                write!(f, "el área de continuación del bloque {block} queda fuera del origen")
            }
            SuspIssue::ContinuationLoop { block, offset } => write!(
                f,
                "bucle de continuaciones: vuelve al bloque {block}, desplazamiento {offset}"
            ),
            SuspIssue::TooManyContinuations => {
                write!(f, "más de {MAX_CE_HOPS} áreas de continuación: el resto no se lee")
            }
            SuspIssue::ContinuationBeyondBlock { block, offset, len } => write!(
                f,
                "el área de continuación (bloque {block}, desplazamiento {offset}, {len} bytes) cruza el bloque"
            ),
            SuspIssue::TooLarge => write!(f, "uso del sistema de más de {MAX_SU_BYTES} bytes"),
            SuspIssue::SkipBeyondArea => write!(f, "LEN_SKP supera el área de uso del sistema"),
            SuspIssue::NameRepeated => write!(f, "nombre Rock Ridge (NM) repetido: se usa el primero"),
            SuspIssue::SparseUnsupported => {
                write!(f, "fichero disperso Rock Ridge (SF): no se interpreta")
            }
            SuspIssue::NameTooLong => {
                write!(f, "nombre Rock Ridge (NM) de más de {MAX_NAME_BYTES} bytes: se corta")
            }
            SuspIssue::SymlinkTooLong => write!(
                f,
                "destino del enlace simbólico (SL) de más de {MAX_SYMLINK_BYTES} bytes: se corta"
            ),
            SuspIssue::TooManyIssues => {
                write!(f, "más de {MAX_RECORD_ISSUES} problemas en el registro: el resto no se detalla")
            }
        }
    }
}

/// Compresión zisofs (`ZF`, extensión de mkzftree/libisofs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zisofs {
    pub algorithm: [u8; 2],
    pub header_size_div4: u8,
    pub block_log2: u8,
    pub uncompressed_size: u32,
}

/// Lo que dice Rock Ridge de un registro.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RockRidge {
    /// Nombre (`NM`), bytes POSIX.
    pub name: Option<Vec<u8>>,
    pub mode: Option<u32>,
    pub links: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub serial: Option<u32>,
    pub device: Option<(u32, u32)>,
    /// Destino del enlace simbólico (`SL`), bytes POSIX.
    pub symlink: Option<Vec<u8>>,
    pub created: Option<TimeField>,
    pub modified: Option<TimeField>,
    pub accessed: Option<TimeField>,
    /// Cambio de atributos (`ctime`).
    pub changed: Option<TimeField>,
    /// Directorio reubicado: bloque del directorio real (`CL`).
    pub child_link: Option<u32>,
    /// Padre real de un directorio reubicado (`PL`).
    pub parent_link: Option<u32>,
    /// Entrada reubicada (`RE`): se oculta en el árbol Rock Ridge.
    pub relocated: bool,
    pub sparse: bool,
    pub zisofs: Option<Zisofs>,
}

impl RockRidge {
    pub fn is_symlink(&self) -> bool {
        self.symlink.is_some() || self.mode.is_some_and(|m| m & 0o170000 == 0o120000)
    }
}

/// Área de uso del sistema interpretada.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SystemUse {
    /// `SP` al principio del área: bytes que se saltan en los demás registros.
    pub sp_skip: Option<u8>,
    /// Identificadores `ER`.
    pub extensions: Vec<String>,
    /// Hay alguna entrada de Rock Ridge (o `RR`).
    pub rock_ridge_entries: bool,
    pub rock: RockRidge,
    pub issues: Vec<SuspIssue>,
    pub continuations: u32,
    /// Bytes de áreas de continuación pedidos.
    pub continuation_bytes: usize,
}

impl SystemUse {
    /// Añade un problema sin pasar de [`MAX_RECORD_ISSUES`].
    fn issue(&mut self, i: SuspIssue) {
        match self.issues.len().cmp(&MAX_RECORD_ISSUES) {
            std::cmp::Ordering::Less => self.issues.push(i),
            std::cmp::Ordering::Equal => self.issues.push(SuspIssue::TooManyIssues),
            std::cmp::Ordering::Greater => {}
        }
    }

    /// `true` si `ER` declara Rock Ridge.
    pub fn declares_rock_ridge(&self) -> bool {
        self.extensions
            .iter()
            .any(|e| RRIP_IDS.contains(&e.as_str()))
    }
}

struct State {
    su: SystemUse,
    nm_done: bool,
    sl_sep: bool,
}

/// Interpreta el área `area` saltando `skip` bytes y siguiendo las continuaciones.
pub fn parse_system_use(
    area: &[u8],
    skip: usize,
    src: &dyn ContinuationSource,
) -> Result<SystemUse, IoError> {
    let mut st = State {
        su: SystemUse::default(),
        nm_done: false,
        sl_sep: false,
    };
    let Some(first) = area.get(skip..) else {
        st.su.issue(SuspIssue::SkipBeyondArea);
        return Ok(st.su);
    };
    let mut cur = first.to_vec();
    let mut total = cur.len();
    let mut seen = HashSet::new();
    let mut is_first = true;
    loop {
        let ce = entries(&cur, is_first, &mut st);
        is_first = false;
        let Some((block, offset, len)) = ce else {
            break;
        };
        if st.su.continuations >= MAX_CE_HOPS {
            st.su.issue(SuspIssue::TooManyContinuations);
            break;
        }
        if !seen.insert((block, offset)) {
            st.su.issue(SuspIssue::ContinuationLoop { block, offset });
            break;
        }
        if u64::from(offset) + u64::from(len) > 2048 {
            st.su
                .issue(SuspIssue::ContinuationBeyondBlock { block, offset, len });
        }
        total = total.saturating_add(len as usize);
        if total > MAX_SU_BYTES {
            st.su.issue(SuspIssue::TooLarge);
            break;
        }
        if len == 0 {
            break;
        }
        st.su.continuations += 1;
        st.su.continuation_bytes += len as usize;
        match src.fetch(block, offset, len)? {
            CeFetch::Data(d) => cur = d,
            CeFetch::Unreadable(lbas) => {
                st.su
                    .issue(SuspIssue::ContinuationUnreadable { block, lbas });
                break;
            }
            CeFetch::OutsideSource => {
                st.su.issue(SuspIssue::ContinuationOutsideSource { block });
                break;
            }
        }
    }
    Ok(st.su)
}

/// Entradas de un área; devuelve la continuación (`CE`) si la hay.
fn entries(b: &[u8], first_area: bool, st: &mut State) -> Option<(u32, u32, u32)> {
    let mut ce = None;
    let mut pos = 0usize;
    while pos + 4 <= b.len() {
        let s = [b[pos], b[pos + 1]];
        if s == [0, 0] {
            break;
        }
        let len = usize::from(b[pos + 2]);
        if len < 4 || pos + len > b.len() {
            st.su.issue(SuspIssue::Malformed { signature: s });
            break;
        }
        let d = &b[pos + 4..pos + len];
        let short = |st: &mut State| st.su.issue(SuspIssue::ShortEntry { signature: s });
        match &s {
            // Fin de esta área (una `CE` anterior se sigue igualmente).
            b"ST" => break,
            b"CE" => {
                if d.len() >= 24 {
                    ce = Some((both32(d, 0).0, both32(d, 8).0, both32(d, 16).0));
                } else {
                    short(st);
                }
            }
            b"SP" => {
                if first_area && pos == 0 && d.len() >= 3 && d[0] == 0xBE && d[1] == 0xEF {
                    st.su.sp_skip = Some(d[2]);
                }
            }
            b"ER" => {
                if d.len() >= 4 && d.len() >= 4 + usize::from(d[0]) {
                    let id = &d[4..4 + usize::from(d[0])];
                    st.su
                        .extensions
                        .push(String::from_utf8_lossy(id).into_owned());
                } else {
                    short(st);
                }
            }
            b"PD" | b"ES" => {}
            b"RR" => st.su.rock_ridge_entries = true,
            b"PX" => {
                st.su.rock_ridge_entries = true;
                if d.len() >= 32 {
                    let r = &mut st.su.rock;
                    r.mode = Some(both32(d, 0).0);
                    r.links = Some(both32(d, 8).0);
                    r.uid = Some(both32(d, 16).0);
                    r.gid = Some(both32(d, 24).0);
                    if d.len() >= 40 {
                        r.serial = Some(both32(d, 32).0);
                    }
                } else {
                    short(st);
                }
            }
            b"PN" => {
                st.su.rock_ridge_entries = true;
                if d.len() >= 16 {
                    st.su.rock.device = Some((both32(d, 0).0, both32(d, 8).0));
                } else {
                    short(st);
                }
            }
            b"NM" => {
                st.su.rock_ridge_entries = true;
                if d.is_empty() {
                    short(st);
                } else if st.nm_done {
                    if !st.su.issues.contains(&SuspIssue::NameRepeated) {
                        st.su.issue(SuspIssue::NameRepeated);
                    }
                } else {
                    let fl = d[0];
                    // CURRENT (0x02) y PARENT (0x04) solo aparecen en `.` y `..`: sin nombre.
                    if fl & 0x06 == 0 {
                        let name = st.su.rock.name.get_or_insert_with(Vec::new);
                        let room = MAX_NAME_BYTES - name.len();
                        name.extend_from_slice(&d[1..][..room.min(d.len() - 1)]);
                        if d.len() - 1 > room && !st.su.issues.contains(&SuspIssue::NameTooLong) {
                            st.su.issue(SuspIssue::NameTooLong);
                        }
                    }
                    st.nm_done = fl & 0x01 == 0;
                }
            }
            b"SL" => {
                st.su.rock_ridge_entries = true;
                if d.is_empty() {
                    short(st);
                } else {
                    symlink(&d[1..], st);
                }
            }
            b"TF" => {
                st.su.rock_ridge_entries = true;
                if d.is_empty() {
                    short(st);
                } else {
                    timestamps(d, st);
                }
            }
            b"CL" | b"PL" => {
                st.su.rock_ridge_entries = true;
                if d.len() >= 8 {
                    let v = both32(d, 0).0;
                    if &s == b"CL" {
                        st.su.rock.child_link = Some(v);
                    } else {
                        st.su.rock.parent_link = Some(v);
                    }
                } else {
                    short(st);
                }
            }
            b"RE" => {
                st.su.rock_ridge_entries = true;
                st.su.rock.relocated = true;
            }
            b"SF" => {
                st.su.rock_ridge_entries = true;
                st.su.rock.sparse = true;
                if !st.su.issues.contains(&SuspIssue::SparseUnsupported) {
                    st.su.issue(SuspIssue::SparseUnsupported);
                }
            }
            b"ZF" => {
                if d.len() >= 12 {
                    st.su.rock.zisofs = Some(Zisofs {
                        algorithm: [d[0], d[1]],
                        header_size_div4: d[2],
                        block_log2: d[3],
                        uncompressed_size: both32(d, 4).0,
                    });
                } else {
                    short(st);
                }
            }
            _ => {}
        }
        pos += len;
    }
    ce
}

fn symlink(c: &[u8], st: &mut State) {
    let mut path = st.su.rock.symlink.take().unwrap_or_default();
    if path.len() < MAX_SYMLINK_BYTES {
        components(c, &mut path, st);
        if path.len() > MAX_SYMLINK_BYTES {
            path.truncate(MAX_SYMLINK_BYTES);
            st.su.issue(SuspIssue::SymlinkTooLong);
        }
    } else if !st.su.issues.contains(&SuspIssue::SymlinkTooLong) {
        st.su.issue(SuspIssue::SymlinkTooLong);
    }
    st.su.rock.symlink = Some(path);
}

/// Añade a `path` los componentes de una entrada `SL` (menos de 1 KiB por entrada).
fn components(mut c: &[u8], path: &mut Vec<u8>, st: &mut State) {
    while c.len() >= 2 {
        let (fl, n) = (c[0], usize::from(c[1]));
        let Some(content) = c.get(2..2 + n) else {
            st.su.issue(SuspIssue::ShortEntry { signature: *b"SL" });
            return;
        };
        c = &c[2 + n..];
        if fl & 0x08 != 0 {
            path.push(b'/');
            st.sl_sep = false;
            continue;
        }
        if st.sl_sep {
            path.push(b'/');
        }
        if fl & 0x02 != 0 {
            path.push(b'.');
        } else if fl & 0x04 != 0 {
            path.extend_from_slice(b"..");
        } else {
            path.extend_from_slice(content);
        }
        st.sl_sep = fl & 0x01 == 0;
    }
}

fn timestamps(d: &[u8], st: &mut State) {
    let fl = d[0];
    let long = fl & 0x80 != 0;
    let size = if long { 17 } else { 7 };
    let mut at = 1usize;
    for bit in 0..7 {
        if fl & (1 << bit) == 0 {
            continue;
        }
        let Some(raw) = d.get(at..at + size) else {
            st.su.issue(SuspIssue::ShortEntry { signature: *b"TF" });
            return;
        };
        at += size;
        let t = if long {
            parse_long(raw)
        } else {
            parse_short(raw)
        };
        let r = &mut st.su.rock;
        match bit {
            0 => r.created = Some(t),
            1 => r.modified = Some(t),
            2 => r.accessed = Some(t),
            3 => r.changed = Some(t),
            _ => {}
        }
    }
}

/// Bytes de una entrada (generador de pruebas y fuzzing).
pub fn entry(signature: &[u8; 2], data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + data.len());
    v.extend_from_slice(signature);
    v.push((4 + data.len()).min(255) as u8);
    v.push(1);
    v.extend_from_slice(data);
    v
}

/// Valor en ambos órdenes (8 bytes).
pub fn both(v: u32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[..4].copy_from_slice(&v.to_le_bytes());
    b[4..].copy_from_slice(&v.to_be_bytes());
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Áreas de continuación en memoria por (bloque, desplazamiento).
    pub(crate) struct Areas(pub HashMap<(u32, u32), CeFetch>);

    impl ContinuationSource for Areas {
        fn fetch(&self, block: u32, offset: u32, len: u32) -> Result<CeFetch, IoError> {
            Ok(match self.0.get(&(block, offset)) {
                Some(CeFetch::Data(d)) => {
                    CeFetch::Data(d.iter().copied().take(len as usize).collect())
                }
                Some(o) => o.clone(),
                None => CeFetch::OutsideSource,
            })
        }
    }

    fn ce(block: u32, offset: u32, len: u32) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&both(block));
        d.extend_from_slice(&both(offset));
        d.extend_from_slice(&both(len));
        entry(b"CE", &d)
    }

    #[test]
    fn rock_ridge_entries_across_a_continuation() {
        let mut area = entry(b"SP", &[0xBE, 0xEF, 0]);
        let mut px = Vec::new();
        for v in [0o100644u32, 1, 1000, 100, 77] {
            px.extend_from_slice(&both(v));
        }
        area.extend(entry(b"PX", &px));
        area.extend(entry(b"NM", b"\x01nombre "));
        area.extend(ce(40, 100, 200));
        let mut cont = entry(b"NM", b"\x00largo.txt");
        cont.extend(entry(b"TF", &[0x02, 124, 1, 2, 3, 4, 5, 0]));
        cont.extend(entry(b"ER", b"\x0a\x00\x00\x01RRIP_1991A"));
        cont.extend(entry(b"ST", b""));
        cont.extend(entry(b"NM", b"\x00ignorado"));
        let src = Areas(HashMap::from([((40, 100), CeFetch::Data(cont))]));
        let su = parse_system_use(&area, 0, &src).unwrap();
        assert_eq!(su.sp_skip, Some(0));
        assert!(su.declares_rock_ridge());
        assert_eq!(su.rock.name.as_deref(), Some(&b"nombre largo.txt"[..]));
        assert_eq!(su.rock.mode, Some(0o100644));
        assert_eq!(su.rock.serial, Some(77));
        assert_eq!(su.rock.modified.unwrap().valid().unwrap().year, 2024);
        assert_eq!(su.continuations, 1);
        assert!(su.issues.is_empty(), "{:?}", su.issues);
    }

    #[test]
    fn symlinks_relocation_and_compression() {
        // /usr/lib/../share/x con «share» partido en dos componentes.
        let mut sl1 = vec![1u8, 0x08, 0, 0, 3];
        sl1.extend_from_slice(b"usr");
        sl1.extend_from_slice(&[0, 3]);
        sl1.extend_from_slice(b"lib");
        sl1.extend_from_slice(&[0x04, 0]);
        sl1.extend_from_slice(&[0x01, 2]);
        sl1.extend_from_slice(b"sh");
        let mut sl2 = vec![0u8, 0, 3];
        sl2.extend_from_slice(b"are");
        sl2.extend_from_slice(&[0, 1, b'x']);
        let mut area = entry(b"SL", &sl1);
        area.extend(entry(b"SL", &sl2));
        area.extend(entry(b"CL", &both(55)));
        area.extend(entry(b"RE", b""));
        let mut zf = b"pz\x04\x0f".to_vec();
        zf.extend_from_slice(&both(123_456));
        area.extend(entry(b"ZF", &zf));
        let su = parse_system_use(&area, 0, &Areas(HashMap::new())).unwrap();
        assert_eq!(
            su.rock.symlink.as_deref(),
            Some(&b"/usr/lib/../share/x"[..])
        );
        assert!(su.rock.is_symlink());
        assert_eq!(su.rock.child_link, Some(55));
        assert!(su.rock.relocated);
        assert_eq!(su.rock.zisofs.unwrap().uncompressed_size, 123_456);
        let rel = {
            let mut d = vec![0u8, 0x02, 0];
            d.extend_from_slice(&[0x04, 0, 0, 1, b'a']);
            d
        };
        let su = parse_system_use(&entry(b"SL", &rel), 0, &Areas(HashMap::new())).unwrap();
        assert_eq!(su.rock.symlink.as_deref(), Some(&b"./../a"[..]));
    }

    #[test]
    fn continuation_chains_are_bounded() {
        // Bucle: el área 1 apunta a sí misma.
        let src = Areas(HashMap::from([((1, 0), CeFetch::Data(ce(1, 0, 28)))]));
        let su = parse_system_use(&ce(1, 0, 28), 0, &src).unwrap();
        assert_eq!(
            su.issues,
            vec![SuspIssue::ContinuationLoop {
                block: 1,
                offset: 0
            }]
        );
        // Cadena larga sin bucle.
        let mut m = HashMap::new();
        for i in 0..100u32 {
            m.insert((i, 0), CeFetch::Data(ce(i + 1, 0, 28)));
        }
        let su = parse_system_use(&ce(0, 0, 28), 0, &Areas(m)).unwrap();
        assert_eq!(su.issues, vec![SuspIssue::TooManyContinuations]);
        assert_eq!(su.continuations, MAX_CE_HOPS);
        // Ilegible, fuera del origen, demasiado grande, cruza el bloque.
        let src = Areas(HashMap::from([((2, 0), CeFetch::Unreadable(vec![9]))]));
        let su = parse_system_use(&ce(2, 0, 10), 0, &src).unwrap();
        assert_eq!(su.issues[0].code(), "susp_ce_unreadable");
        let su = parse_system_use(&ce(3, 0, 10), 0, &src).unwrap();
        assert_eq!(su.issues[0].code(), "susp_ce_outside_source");
        let su = parse_system_use(&ce(3, 0, 100_000), 0, &src).unwrap();
        assert!(su.issues.iter().any(|i| i.code() == "susp_too_large"));
        let su = parse_system_use(&ce(3, 2000, 100), 0, &src).unwrap();
        assert_eq!(su.issues[0].code(), "susp_ce_beyond_block");
    }

    #[test]
    fn malformed_areas_never_panic() {
        let src = Areas(HashMap::new());
        let su = parse_system_use(b"NM\x02\x01", 0, &src).unwrap();
        assert_eq!(su.issues[0].code(), "susp_malformed");
        let su = parse_system_use(b"PX\x08\x01abcd", 0, &src).unwrap();
        assert_eq!(su.issues[0].code(), "susp_short_entry");
        let su = parse_system_use(b"abc", 5, &src).unwrap();
        assert_eq!(su.issues[0].code(), "susp_skip_beyond_area");
        let su = parse_system_use(&entry(b"TF", &[0x83, 1, 2]), 0, &src).unwrap();
        assert_eq!(su.issues[0].code(), "susp_short_entry");
        let mut nm = entry(b"NM", b"\x00a");
        nm.extend(entry(b"NM", b"\x00b"));
        let su = parse_system_use(&nm, 0, &src).unwrap();
        assert_eq!(su.rock.name.as_deref(), Some(&b"a"[..]));
        assert_eq!(su.issues, vec![SuspIssue::NameRepeated]);
        // Bytes pseudoaleatorios.
        let mut x = 0x1234_5678u32;
        for n in 0..2000 {
            let len = n % 300;
            let v: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            let _ = parse_system_use(&v, n % 5, &src).unwrap();
        }
    }
}
