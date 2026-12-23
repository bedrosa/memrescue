//! Tabla de rutas (ECMA-119 9.4): copia L (little endian) y M (big endian).
//!
//! Registro: longitud del identificador (1), atributos extendidos (1), bloque de la extensión (4),
//! número del directorio padre (2, desde 1), identificador y un byte de relleno si su longitud es
//! impar. La primera entrada es la raíz (identificador 0x00, padre 1). Orden (9.4.6): por nivel, por
//! número del padre y por identificador.

use std::fmt;

/// Tamaño máximo de una tabla de rutas que se lee.
pub const MAX_PATH_TABLE: u32 = 16 << 20;

/// Entrada de la tabla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathTableEntry {
    /// Número de directorio (desde 1).
    pub number: u32,
    pub ident: Vec<u8>,
    pub extent: u32,
    pub ext_attr_len: u8,
    pub parent: u16,
}

/// Problema de una tabla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathTableIssue {
    /// Registro que se sale de la tabla o de longitud 0 (el resto no se lee).
    Truncated { offset: usize },
    /// La primera entrada no es la raíz.
    RootFirst,
    /// Padre 0, mayor o igual que el propio número (salvo la raíz) o inexistente.
    BadParent { number: u32, parent: u16 },
    /// No respeta el orden de 9.4.6.
    Order { number: u32 },
    /// Más de 65 535 directorios: los números de padre de 16 bits no bastan.
    TooManyDirectories,
}

impl PathTableIssue {
    pub fn code(&self) -> &'static str {
        match self {
            PathTableIssue::Truncated { .. } => "path_table_truncated",
            PathTableIssue::RootFirst => "path_table_root_first",
            PathTableIssue::BadParent { .. } => "path_table_bad_parent",
            PathTableIssue::Order { .. } => "path_table_order",
            PathTableIssue::TooManyDirectories => "path_table_too_many_directories",
        }
    }
}

impl fmt::Display for PathTableIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathTableIssue::Truncated { offset } => {
                write!(
                    f,
                    "registro incompleto en el byte {offset}: el resto no se lee"
                )
            }
            PathTableIssue::RootFirst => write!(f, "la primera entrada no es la raíz"),
            PathTableIssue::BadParent { number, parent } => {
                write!(
                    f,
                    "el directorio {number} declara el padre {parent}, que no es válido"
                )
            }
            PathTableIssue::Order { number } => {
                write!(f, "el directorio {number} no respeta el orden de la tabla")
            }
            PathTableIssue::TooManyDirectories => {
                write!(
                    f,
                    "más de 65 535 directorios: los números de padre no bastan"
                )
            }
        }
    }
}

/// Interpreta una tabla (`big_endian` para la M).
pub fn parse_path_table(b: &[u8], big_endian: bool) -> (Vec<PathTableEntry>, Vec<PathTableIssue>) {
    let mut out: Vec<PathTableEntry> = Vec::new();
    let mut issues = Vec::new();
    let mut pos = 0usize;
    while pos < b.len() {
        let n = usize::from(b[pos]);
        let end = pos + 8 + n + n % 2;
        if n == 0 || pos + 8 + n > b.len() {
            // Relleno final a cero: no es un problema.
            if !b[pos..].iter().all(|&x| x == 0) {
                issues.push(PathTableIssue::Truncated { offset: pos });
            }
            break;
        }
        let r = &b[pos..];
        let (extent, parent) = if big_endian {
            (
                u32::from_be_bytes([r[2], r[3], r[4], r[5]]),
                u16::from_be_bytes([r[6], r[7]]),
            )
        } else {
            (
                u32::from_le_bytes([r[2], r[3], r[4], r[5]]),
                u16::from_le_bytes([r[6], r[7]]),
            )
        };
        let number = out.len() as u32 + 1;
        if number > u32::from(u16::MAX) && !issues.contains(&PathTableIssue::TooManyDirectories) {
            issues.push(PathTableIssue::TooManyDirectories);
        }
        out.push(PathTableEntry {
            number,
            ident: r[8..8 + n].to_vec(),
            extent,
            ext_attr_len: r[1],
            parent,
        });
        pos = end.min(b.len());
    }
    if let Some(root) = out.first() {
        if root.ident != [0] || root.parent != 1 {
            issues.push(PathTableIssue::RootFirst);
        }
    }
    // Padres y orden.
    let mut level = vec![0u32; out.len()];
    for i in 1..out.len() {
        let e = &out[i];
        let p = u32::from(e.parent);
        if p == 0 || p > e.number - 1 {
            issues.push(PathTableIssue::BadParent {
                number: e.number,
                parent: e.parent,
            });
            continue;
        }
        level[i] = level[p as usize - 1] + 1;
        let prev = &out[i - 1];
        let key = |x: &PathTableEntry, lv: u32| (lv, x.parent, x.ident.clone());
        if i > 1 && key(prev, level[i - 1]) > key(e, level[i]) {
            issues.push(PathTableIssue::Order { number: e.number });
        }
    }
    (out, issues)
}

/// Bytes de una tabla (generador de pruebas).
pub fn encode_path_table(entries: &[(Vec<u8>, u32, u16)], big_endian: bool) -> Vec<u8> {
    let mut v = Vec::new();
    for (ident, extent, parent) in entries {
        v.push(ident.len() as u8);
        v.push(0);
        if big_endian {
            v.extend_from_slice(&extent.to_be_bytes());
            v.extend_from_slice(&parent.to_be_bytes());
        } else {
            v.extend_from_slice(&extent.to_le_bytes());
            v.extend_from_slice(&parent.to_le_bytes());
        }
        v.extend_from_slice(ident);
        if ident.len() % 2 == 1 {
            v.push(0);
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Vec<(Vec<u8>, u32, u16)> {
        vec![
            (vec![0], 20, 1),
            (b"A".to_vec(), 21, 1),
            (b"BB".to_vec(), 22, 1),
            (b"C".to_vec(), 23, 2),
        ]
    }

    #[test]
    fn both_orders_parse_the_same() {
        for be in [false, true] {
            let mut b = encode_path_table(&table(), be);
            b.extend_from_slice(&[0, 0]);
            let (e, issues) = parse_path_table(&b, be);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(e.len(), 4);
            assert_eq!(e[3].ident, b"C");
            assert_eq!((e[3].extent, e[3].parent, e[3].number), (23, 2, 4));
        }
    }

    #[test]
    fn bad_parents_order_and_truncation() {
        let mut t = table();
        t.swap(1, 2);
        let (_, issues) = parse_path_table(&encode_path_table(&t, false), false);
        assert_eq!(issues, vec![PathTableIssue::Order { number: 3 }]);
        let mut t = table();
        t[3].2 = 9;
        let (_, issues) = parse_path_table(&encode_path_table(&t, false), false);
        assert_eq!(issues[0].code(), "path_table_bad_parent");
        let mut t = table();
        t[0].0 = b"X".to_vec();
        let (_, issues) = parse_path_table(&encode_path_table(&t, false), false);
        assert!(issues.contains(&PathTableIssue::RootFirst));
        let b = encode_path_table(&table(), false);
        let (e, issues) = parse_path_table(&b[..b.len() - 3], false);
        assert_eq!(e.len(), 3);
        assert_eq!(issues[0].code(), "path_table_truncated");
        let mut x = 7u32;
        for n in 0..500usize {
            let v: Vec<u8> = (0..n)
                .map(|_| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    (x >> 16) as u8
                })
                .collect();
            let _ = parse_path_table(&v, n % 2 == 0);
        }
    }
}
