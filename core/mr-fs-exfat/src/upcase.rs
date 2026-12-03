//! Tabla de mayúsculas (§7.2) y valor hash de los nombres (§7.6.4).
//!
//! La tabla se guarda comprimida: cada palabra de 16 bits es la mayúscula del carácter siguiente,
//! salvo `FFFFh`, que va seguida del número de caracteres que se representan a sí mismos. Su suma
//! (`TableChecksum`) es la rotación de 32 bits de §3.4 sobre todos los bytes de la tabla. Los
//! caracteres que la tabla no cubre se representan a sí mismos.
//!
//! Si la tabla del volumen falta, no es legible o su suma no coincide, se usa un plegado simple
//! documentado (la mayúscula de un solo carácter de Unicode según Rust, solo en el plano básico) y se
//! informa: los nombres se comparan igual en casi todos los casos, pero no hay garantía.

/// Tamaño máximo de la tabla en bytes (65 536 caracteres sin comprimir).
pub const MAX_TABLE_BYTES: u64 = 2 * 65536;

/// Tabla expandida (65 536 entradas).
#[derive(Clone)]
pub struct Upcase {
    map: Vec<u16>,
    /// `true` si es la del volumen; `false` si es el plegado de reserva.
    from_volume: bool,
}

impl std::fmt::Debug for Upcase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upcase")
            .field("from_volume", &self.from_volume)
            .finish_non_exhaustive()
    }
}

/// Suma de la tabla (misma rotación que la región de arranque, sin excepciones).
pub fn table_checksum(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0u32, |c, &b| c.rotate_right(1).wrapping_add(u32::from(b)))
}

impl Upcase {
    /// Expande la tabla comprimida. `Err` con el motivo si no se puede interpretar.
    pub fn from_table(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
            return Err(format!("tamaño de tabla no válido: {}", bytes.len()));
        }
        let mut map: Vec<u16> = (0..=u16::MAX).collect();
        let (words, _) = bytes.as_chunks::<2>();
        let mut index = 0usize;
        let mut i = 0usize;
        while i < words.len() {
            let w = u16::from_le_bytes(words[i]);
            if w == 0xFFFF && i + 1 < words.len() {
                let run = usize::from(u16::from_le_bytes(words[i + 1]));
                index += run;
                i += 2;
            } else {
                if index >= map.len() {
                    return Err("la tabla describe más de 65 536 caracteres".into());
                }
                map[index] = w;
                index += 1;
                i += 1;
            }
            if index > map.len() {
                return Err("la tabla describe más de 65 536 caracteres".into());
            }
        }
        Ok(Upcase {
            map,
            from_volume: true,
        })
    }

    /// Plegado de reserva (sin tabla del volumen).
    pub fn fallback() -> Self {
        let map = (0..=u16::MAX)
            .map(|u| {
                let Some(c) = char::from_u32(u32::from(u)) else {
                    return u;
                };
                let mut up = c.to_uppercase();
                match (up.next(), up.next()) {
                    (Some(x), None) if (x as u32) <= 0xFFFF => x as u32 as u16,
                    _ => u,
                }
            })
            .collect();
        Upcase {
            map,
            from_volume: false,
        }
    }

    pub fn from_volume(&self) -> bool {
        self.from_volume
    }

    pub fn up(&self, u: u16) -> u16 {
        self.map[usize::from(u)]
    }

    /// `true` si dos nombres son iguales sin distinguir mayúsculas según la tabla.
    pub fn eq(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| self.up(x) == self.up(y))
    }

    /// `NameHash` de §7.6.4: rotación de 16 bits sobre los dos bytes de cada carácter en
    /// mayúsculas.
    pub fn name_hash(&self, name: &[u16]) -> u16 {
        let mut h: u16 = 0;
        for &u in name {
            let v = self.up(u);
            h = h.rotate_right(1).wrapping_add(v & 0xFF);
            h = h.rotate_right(1).wrapping_add(v >> 8);
        }
        h
    }
}

/// Tabla comprimida mínima: ASCII `a`..`z` a mayúsculas y el resto idéntico (para pruebas y para
/// el generador sintético).
pub fn minimal_table() -> Vec<u8> {
    let mut w: Vec<u16> = vec![0xFFFF, 0x61];
    w.extend(0x41..=0x5A);
    w.extend([0xFFFF, 0xFFFF - 0x7B + 1]);
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_table_expands_and_hashes() {
        let t = Upcase::from_table(&minimal_table()).unwrap();
        assert!(t.from_volume());
        assert_eq!(t.up(u16::from(b'a')), u16::from(b'A'));
        assert_eq!(t.up(u16::from(b'z')), u16::from(b'Z'));
        assert_eq!(t.up(0xE9), 0xE9);
        assert_eq!(t.up(0xFFFF), 0xFFFF);
        let a: Vec<u16> = "Hola.TXT".encode_utf16().collect();
        let b: Vec<u16> = "hOLA.txt".encode_utf16().collect();
        assert!(t.eq(&a, &b));
        assert_eq!(t.name_hash(&a), t.name_hash(&b));
        // Valor conocido calculado a mano para «A»: rotr(0)+0x41 = 0x41; rotr(0x41)+0 = 0x8020.
        assert_eq!(t.name_hash(&[0x61]), 0x8020);
        let f = Upcase::fallback();
        assert!(!f.from_volume());
        assert_eq!(f.up(0xE9), 0xC9);
        assert_eq!(f.up(0xDF), 0xDF);
        assert!(Upcase::from_table(&[1]).is_err());
        assert!(Upcase::from_table(&[]).is_err());
        let too_long: Vec<u8> = (0..65537u32).flat_map(|_| [0x41u8, 0]).collect();
        assert!(Upcase::from_table(&too_long).is_err());
        assert_eq!(
            table_checksum(&[1, 2]),
            (1u32.rotate_right(1)).wrapping_add(2)
        );
    }
}
