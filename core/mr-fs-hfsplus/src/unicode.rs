//! Nombres Unicode de HFS+ (TN1150, «Unicode Subtleties»).
//!
//! Los nombres del catálogo son UTF-16 big-endian **descompuestos** (descomposición canónica de
//! Unicode 3.2 salvo U+2000..U+2FFF, U+F900..U+FAFF y U+2F800..U+2FAFF). La tabla
//! (`decomp_table.rs`) se genera con `tests/generators/hfsplus/gen_decomposition.py` a partir de la
//! base de datos Unicode 3.2.0 de Python; las sílabas Hangul se descomponen con el algoritmo de
//! Unicode.
//!
//! El lector **nunca** usa la comparación de nombres para recorrer los árboles B (solo compara el
//! identificador del padre y recorre las hojas en orden), así que una diferencia con la tabla de
//! Apple no puede esconder registros: la comparación de aquí solo sirve para resolver las rutas
//! que escribe el usuario. Se descomponen ambos lados y, en los volúmenes que no distinguen
//! mayúsculas (HFS+ y HFSX con `kHFSCaseFolding`), se comparan con la minúscula simple de Unicode
//! que da `char::to_lowercase` cuando es un único carácter (aproximación documentada de la tabla
//! `gLowerCaseTable` de TN1150).

use crate::decomp_table::{INDEX, KEYS, UNITS};

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = 21 * 28;
const S_COUNT: u32 = 19 * N_COUNT;

/// Añade a `out` la descomposición de la unidad `u` (o la propia unidad).
fn decompose_unit(u: u16, out: &mut Vec<u16>) {
    let c = u32::from(u);
    if (S_BASE..S_BASE + S_COUNT).contains(&c) {
        let s = c - S_BASE;
        out.push((L_BASE + s / N_COUNT) as u16);
        out.push((V_BASE + (s % N_COUNT) / T_COUNT) as u16);
        let t = s % T_COUNT;
        if t != 0 {
            out.push((T_BASE + t) as u16);
        }
        return;
    }
    match KEYS.binary_search(&u) {
        Ok(i) => out.extend_from_slice(&UNITS[INDEX[i] as usize..INDEX[i + 1] as usize]),
        Err(_) => out.push(u),
    }
}

/// Forma descompuesta (como la guarda HFS+) de unas unidades UTF-16.
pub fn decompose(units: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len() + 4);
    for &u in units {
        decompose_unit(u, &mut out);
    }
    out
}

/// Forma de comparación sin distinguir mayúsculas: descompuesta y con la minúscula simple.
fn folded(units: &[u16]) -> Vec<u16> {
    let d = decompose(units);
    let mut out = Vec::with_capacity(d.len());
    for r in char::decode_utf16(d.iter().copied()) {
        match r {
            Ok(c) => {
                let mut low = c.to_lowercase();
                let one = match (low.next(), low.next()) {
                    (Some(l), None) => l,
                    _ => c,
                };
                let mut buf = [0u16; 2];
                out.extend_from_slice(one.encode_utf16(&mut buf));
            }
            Err(e) => out.push(e.unpaired_surrogate()),
        }
    }
    out
}

/// `true` si el nombre del catálogo `stored` corresponde a lo que escribió el usuario (`typed`).
pub fn names_match(stored: &[u16], typed: &[u16], case_sensitive: bool) -> bool {
    if stored == typed {
        return true;
    }
    if case_sensitive {
        decompose(stored) == decompose(typed)
    } else {
        folded(stored) == folded(typed)
    }
}

/// Unidades del nombre tal como se presenta: el catálogo guarda «/» donde la capa POSIX muestra
/// «:» (y al revés), así que se intercambian para que «/» quede como separador de rutas.
pub fn posix_units(stored: &[u16]) -> Vec<u16> {
    stored
        .iter()
        .map(|&u| match u {
            0x2F => 0x3A,
            0x3A => 0x2F,
            u => u,
        })
        .collect()
}

/// Nombre visible (UTF-8, U+FFFD en sustitutos sueltos) de un nombre del catálogo.
pub fn display_name(stored: &[u16]) -> String {
    String::from_utf16_lossy(&posix_units(stored))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn decomposition_follows_tn1150() {
        assert_eq!(decompose(&u("ñandú")), u("n\u{303}andu\u{301}"));
        // Composición de dos niveles (U+1E09: c con cedilla y acento agudo).
        assert_eq!(decompose(&[0x1E09]), vec![0x63, 0x327, 0x301]);
        // Hangul algorítmico.
        assert_eq!(decompose(&[0xD55C]), vec![0x1112, 0x1161, 0x11AB]);
        assert_eq!(decompose(&[0xAC00]), vec![0x1100, 0x1161]);
        // Rangos excluidos: U+2126 (ohmio) y U+F900 no se descomponen.
        assert_eq!(decompose(&[0x2126]), vec![0x2126]);
        assert_eq!(decompose(&[0xF900]), vec![0xF900]);
        // Tabla ordenada y coherente.
        assert!(KEYS.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(INDEX.len(), KEYS.len() + 1);
        assert_eq!(*INDEX.last().unwrap() as usize, UNITS.len());
    }

    #[test]
    fn matching_and_display() {
        let stored = u("Nin\u{303}o.TXT");
        assert!(names_match(&stored, &u("Niño.TXT"), true));
        assert!(names_match(&stored, &u("niño.txt"), false));
        assert!(!names_match(&stored, &u("niño.txt"), true));
        assert!(!names_match(&stored, &u("nino.txt"), false));
        assert_eq!(display_name(&u("a/b:c")), "a:b/c");
        assert_eq!(display_name(&[0xD800, 0x41]), "\u{FFFD}A");
    }
}
