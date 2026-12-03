//! Aritmética en GF(2^8) para la segunda paridad (Q) de RAID-6.
//!
//! Campo con el polinomio `x^8 + x^4 + x^3 + x^2 + 1` (0x11D) y generador `g = {02}`, el mismo de
//! H. P. Anvin, *The mathematics of RAID-6* §1, y de SNIA DDF 1.2 §4.2.19.2 (INV-03b §3.4). La suma
//! es XOR. Las tablas de exponentes y logaritmos se calculan en compilación (768 bytes estáticos).
//!
//! Recuperación (Anvin §2), con `a = g^ea` y `b = g^eb` los coeficientes de los datos perdidos:
//! - un dato con P: `D = P ⊕ Σ otros`;
//! - un dato con Q: `D = (Q ⊕ Q_parcial) · a^-1`;
//! - dos datos `x`, `y`: `Dx ⊕ Dy = Pd` y `a·Dx ⊕ b·Dy = Qd`, luego `Dx = (Qd ⊕ b·Pd) / (a ⊕ b)` y
//!   `Dy = Pd ⊕ Dx` (`a ≠ b` porque los exponentes de una fila son distintos y menores que 255).

/// Polinomio reductor (sin el bit 8).
const POLY: u16 = 0x11D;

const fn build_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= POLY;
        }
        i += 1;
    }
    // Segunda copia para sumar dos logaritmos sin reducir módulo 255.
    while i < 512 {
        exp[i] = exp[i - 255];
        i += 1;
    }
    (exp, log)
}

const TABLES: ([u8; 512], [u8; 256]) = build_tables();
/// `EXP[i] = g^i` para `0 ≤ i < 510`.
static EXP: [u8; 512] = TABLES.0;
/// `LOG[x] = log_g(x)` para `x ≠ 0` (`LOG[0]` no está definido y vale 0).
static LOG: [u8; 256] = TABLES.1;

/// `g^e` (con `e` reducido módulo 255).
pub fn pow_g(e: u32) -> u8 {
    EXP[(e % 255) as usize]
}

/// Logaritmo en base `g` de `x ≠ 0`.
pub fn log_g(x: u8) -> Option<u32> {
    (x != 0).then(|| u32::from(LOG[x as usize]))
}

/// Producto en el campo.
pub fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        EXP[LOG[a as usize] as usize + LOG[b as usize] as usize]
    }
}

/// Inverso multiplicativo de `a ≠ 0`.
pub fn inv(a: u8) -> Option<u8> {
    (a != 0).then(|| EXP[(255 - u32::from(LOG[a as usize])) as usize % 255])
}

/// `dst[i] ^= c · src[i]` para cada byte.
pub fn mul_acc(dst: &mut [u8], src: &[u8], c: u8) {
    debug_assert_eq!(dst.len(), src.len());
    match c {
        0 => {}
        1 => xor_into(dst, src),
        _ => {
            let lc = LOG[c as usize] as usize;
            for (d, &s) in dst.iter_mut().zip(src) {
                if s != 0 {
                    *d ^= EXP[lc + LOG[s as usize] as usize];
                }
            }
        }
    }
}

/// `buf[i] = c · buf[i]` para cada byte.
pub fn scale(buf: &mut [u8], c: u8) {
    match c {
        1 => {}
        0 => buf.fill(0),
        _ => {
            let lc = LOG[c as usize] as usize;
            for b in buf.iter_mut() {
                if *b != 0 {
                    *b = EXP[lc + LOG[*b as usize] as usize];
                }
            }
        }
    }
}

/// `dst[i] ^= src[i]` para cada byte.
pub fn xor_into(dst: &mut [u8], src: &[u8]) {
    debug_assert_eq!(dst.len(), src.len());
    for (d, &s) in dst.iter_mut().zip(src) {
        *d ^= s;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Multiplicación «de libro» (desplazamientos y reducción), independiente de las tablas.
    fn slow_mul(mut a: u8, mut b: u8) -> u8 {
        let mut r = 0u8;
        while b != 0 {
            if b & 1 != 0 {
                r ^= a;
            }
            let hi = a & 0x80;
            a <<= 1;
            if hi != 0 {
                a ^= (POLY & 0xFF) as u8;
            }
            b >>= 1;
        }
        r
    }

    #[test]
    fn tables_match_the_field_definition() {
        // Valores publicados (Anvin §1; DDF 1.2 §4.2.19.2, tabla gfilog): g^8 = 0x1D, g^9 = 0x3A,
        // g^254 = 0x8E (inverso de g), g^255 = 1.
        assert_eq!(pow_g(0), 1);
        assert_eq!(pow_g(1), 2);
        assert_eq!(pow_g(7), 0x80);
        assert_eq!(pow_g(8), 0x1D);
        assert_eq!(pow_g(9), 0x3A);
        assert_eq!(pow_g(254), 0x8E);
        assert_eq!(pow_g(255), 1);
        assert_eq!(log_g(0x1D), Some(8));
        assert_eq!(log_g(0), None);
        // El generador recorre los 255 elementos no nulos.
        let mut seen = [false; 256];
        for e in 0..255 {
            let x = pow_g(e);
            assert!(!seen[x as usize], "g^{e} repetido");
            seen[x as usize] = true;
            assert_eq!(log_g(x), Some(e));
        }
        assert!(!seen[0]);
    }

    #[test]
    fn mul_and_inv_match_schoolbook_arithmetic() {
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                assert_eq!(mul(a, b), slow_mul(a, b), "{a} · {b}");
            }
            match inv(a) {
                None => assert_eq!(a, 0),
                Some(i) => assert_eq!(slow_mul(a, i), 1, "inverso de {a}"),
            }
        }
    }

    #[test]
    fn buffer_helpers() {
        let src: Vec<u8> = (0..=255u8).collect();
        for c in [0u8, 1, 2, 0x1D, 0x8E, 0xFF] {
            let mut d = vec![0x5Au8; 256];
            mul_acc(&mut d, &src, c);
            for (i, &x) in d.iter().enumerate() {
                assert_eq!(x, 0x5A ^ slow_mul(c, i as u8));
            }
            let mut s = src.clone();
            scale(&mut s, c);
            for (i, &x) in s.iter().enumerate() {
                assert_eq!(x, slow_mul(c, i as u8));
            }
        }
    }
}
