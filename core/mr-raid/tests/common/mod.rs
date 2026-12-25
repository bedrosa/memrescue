//! Generador independiente de arrays sintéticos para las pruebas de `mr-raid`.
//!
//! No comparte código con el crate: coloca cada bloque lógico con las fórmulas por fila de md
//! (`raid5_compute_sector`, INV-03b §3.2 y §3.3) evaluadas directamente para cada fila (sin tabla
//! compilada ni inverso), calcula P por XOR y Q por el método de Horner con la multiplicación por
//! `{02}` por desplazamiento (sin tablas de logaritmos), y escribe los miembros. El oráculo md
//! (`tests/md_oracle.rs`, workflow `raid-md-oracle.yml`) comprueba además que este generador
//! produce exactamente los mismos bytes que md.

#![allow(dead_code)]

/// Parámetros de un array sintético.
#[derive(Debug, Clone)]
pub struct Spec {
    /// "raid0", "raid4", "raid5", "raid6" o "custom".
    pub level: &'static str,
    /// Nombre de md de la disposición (ignorado en raid0 y custom).
    pub layout: &'static str,
    pub n: usize,
    pub chunk: usize,
    pub delay: usize,
    /// Q con coeficientes por posición física (DDF) en vez del orden de md.
    pub q_position: bool,
    /// Tabla personalizada (códigos de DMDE ampliados: −1 P, −2 sin uso, −3 Q).
    pub custom: Option<Vec<Vec<i64>>>,
}

impl Spec {
    pub fn new(level: &'static str, layout: &'static str, n: usize, chunk: usize) -> Self {
        Self {
            level,
            layout,
            n,
            chunk,
            delay: 1,
            q_position: false,
            custom: None,
        }
    }
}

/// Papel de cada miembro en una fila.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Dato con su índice dentro de la fila (0..k).
    Data(usize),
    P,
    Q,
    Unused,
}

/// Papeles de los `n` miembros en la fila física `s`.
pub fn roles(spec: &Spec, s: usize) -> Vec<Role> {
    let n = spec.n;
    let mut r = vec![Role::Unused; n];
    if let Some(t) = &spec.custom {
        let row = &t[s % t.len()];
        // Índice dentro de la fila: orden de los números de la tabla.
        let mut nums: Vec<i64> = row.iter().copied().filter(|&v| v >= 0).collect();
        nums.sort_unstable();
        for (m, &v) in row.iter().enumerate() {
            r[m] = match v {
                -1 => Role::P,
                -2 => Role::Unused,
                -3 => Role::Q,
                v => Role::Data(nums.iter().position(|&x| x == v).unwrap()),
            };
        }
        return r;
    }
    let stripe = s / spec.delay;
    match spec.level {
        "raid0" => {
            for (m, x) in r.iter_mut().enumerate() {
                *x = Role::Data(m);
            }
        }
        "raid4" | "raid5" => {
            let k = n - 1;
            let pd = match spec.layout {
                "left-asymmetric" | "left-symmetric" => n - 1 - stripe % n,
                "right-asymmetric" | "right-symmetric" => stripe % n,
                "parity-first" => 0,
                "parity-last" => n - 1,
                other => panic!("disposición {other}"),
            };
            r[pd] = Role::P;
            for dd in 0..k {
                let m = match spec.layout {
                    "left-asymmetric" | "right-asymmetric" => {
                        if dd >= pd {
                            dd + 1
                        } else {
                            dd
                        }
                    }
                    "left-symmetric" | "right-symmetric" => (pd + 1 + dd) % n,
                    "parity-first" => dd + 1,
                    _ => dd,
                };
                r[m] = Role::Data(dd);
            }
        }
        "raid6" => {
            let k = n - 2;
            let (pd, qd) = match spec.layout {
                "left-asymmetric" => {
                    let pd = n - 1 - stripe % n;
                    (pd, if pd == n - 1 { 0 } else { pd + 1 })
                }
                "right-asymmetric" => {
                    let pd = stripe % n;
                    (pd, if pd == n - 1 { 0 } else { pd + 1 })
                }
                "left-symmetric" => {
                    let pd = n - 1 - stripe % n;
                    (pd, (pd + 1) % n)
                }
                "right-symmetric" => {
                    let pd = stripe % n;
                    (pd, (pd + 1) % n)
                }
                "parity-first" => (0, 1),
                "parity-last" => (n - 2, n - 1),
                other => panic!("disposición {other}"),
            };
            r[pd] = Role::P;
            r[qd] = Role::Q;
            for dd in 0..k {
                let m = match spec.layout {
                    "left-asymmetric" | "right-asymmetric" => {
                        if pd == n - 1 {
                            dd + 1
                        } else if dd >= pd {
                            dd + 2
                        } else {
                            dd
                        }
                    }
                    "left-symmetric" | "right-symmetric" => (pd + 2 + dd) % n,
                    "parity-first" => dd + 2,
                    _ => dd,
                };
                r[m] = Role::Data(dd);
            }
        }
        other => panic!("nivel {other}"),
    }
    r
}

/// Datos por fila.
pub fn data_per_row(spec: &Spec, s: usize) -> usize {
    roles(spec, s)
        .iter()
        .filter(|r| matches!(r, Role::Data(_)))
        .count()
}

/// Multiplicación por {02} en GF(2^8) con 0x11D.
fn xtime(b: u8) -> u8 {
    (b << 1) ^ if b & 0x80 != 0 { 0x1D } else { 0 }
}

/// Construye los miembros (`rows` filas de `chunk` bytes) con el contenido lógico `logical`, que
/// debe medir exactamente lo que caben en esas filas. Devuelve también, por cada bloque lógico,
/// `(miembro, fila)`.
pub fn build(spec: &Spec, logical: &[u8], rows: usize) -> (Vec<Vec<u8>>, Vec<(usize, usize)>) {
    let c = spec.chunk;
    let n = spec.n;
    let mut members = vec![vec![0u8; rows * c]; n];
    let mut map = Vec::new();
    let mut l = 0usize;
    for s in 0..rows {
        let r = roles(spec, s);
        let k = r.iter().filter(|x| matches!(x, Role::Data(_))).count();
        for dd in 0..k {
            let m = r.iter().position(|x| *x == Role::Data(dd)).unwrap();
            members[m][s * c..(s + 1) * c]
                .copy_from_slice(&logical[(l + dd) * c..(l + dd + 1) * c]);
            map.push((m, s));
        }
        l += k;
        // P: XOR de los datos.
        if let Some(p) = r.iter().position(|x| *x == Role::P) {
            for i in 0..c {
                let mut x = 0u8;
                for m in 0..n {
                    if matches!(r[m], Role::Data(_)) {
                        x ^= members[m][s * c + i];
                    }
                }
                members[p][s * c + i] = x;
            }
        }
        // Q por Horner en el orden de coeficientes que corresponde.
        if let Some(q) = r.iter().position(|x| *x == Role::Q) {
            let order: Vec<Option<usize>> = if spec.q_position {
                (0..n)
                    .map(|m| matches!(r[m], Role::Data(_)).then_some(m))
                    .collect()
            } else {
                (1..=n)
                    .map(|step| (q + step) % n)
                    .filter(|&m| matches!(r[m], Role::Data(_)))
                    .map(Some)
                    .collect()
            };
            for i in 0..c {
                let mut acc = 0u8;
                for m in order.iter().rev() {
                    acc = xtime(acc) ^ m.map_or(0, |m| members[m][s * c + i]);
                }
                members[q][s * c + i] = acc;
            }
        }
    }
    assert_eq!(l * c, logical.len(), "contenido lógico de otro tamaño");
    (members, map)
}

/// Bytes lógicos que caben en `rows` filas.
pub fn logical_len(spec: &Spec, rows: usize) -> usize {
    (0..rows).map(|s| data_per_row(spec, s)).sum::<usize>() * spec.chunk
}

/// Contenido pseudoaleatorio determinista (xorshift64*), sin bytes de relleno reconocibles.
pub fn content(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v = Vec::with_capacity(len + 8);
    while v.len() < len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        v.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    v.truncate(len);
    v
}
