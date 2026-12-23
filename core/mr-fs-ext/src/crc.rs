//! Sumas de comprobación de Ext4 (documentación del núcleo Linux, `Documentation/filesystems/ext4`,
//! apartado *Checksums*).
//!
//! - **CRC-32C** (Castagnoli, polinomio reflejado 0x82F63B78) en su forma «en bruto»: sin inversión
//!   inicial ni final implícitas. Ext4 la encadena empezando por `!0` (o por la semilla del
//!   sistema de archivos) y guarda el valor sin invertir; el CRC-32C estándar de un mensaje es
//!   `!crc32c_raw(!0, mensaje)`.
//! - **CRC-16** (polinomio reflejado 0xA001, la variante de `gdt_csum`), también en bruto y empezando
//!   por `0xFFFF`.
//!
//! Implementación propia por tablas generadas en tiempo de compilación.

const fn table32() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn table16() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u16;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xA001
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static T32: [u32; 256] = table32();
static T16: [u16; 256] = table16();

/// Actualiza un CRC-32C en bruto con `data`.
pub fn crc32c_raw(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = (crc >> 8) ^ T32[((crc ^ u32::from(b)) & 0xFF) as usize];
    }
    crc
}

/// Actualiza un CRC-16 (0xA001) en bruto con `data`.
pub fn crc16_raw(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc = (crc >> 8) ^ T16[((crc ^ u16::from(b)) & 0xFF) as usize];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_check_values() {
        // CRC-32C estándar (RFC 3720) y CRC-16/MODBUS (inicio 0xFFFF, reflejado, sin XOR final).
        assert_eq!(!crc32c_raw(!0, b"123456789"), 0xE306_9283);
        assert_eq!(!crc32c_raw(!0, &[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc16_raw(0xFFFF, b"123456789"), 0x4B37);
        // Encadenar es lo mismo que calcular de una vez.
        let a = crc32c_raw(!0, b"1234");
        assert_eq!(crc32c_raw(a, b"56789"), crc32c_raw(!0, b"123456789"));
    }
}
