//! Identificadores: caracteres `a` y `d` de ECMA-119 (7.4), nombres de fichero con versión
//! (7.5) y UCS-2 big endian de Joliet.

/// Caracteres `d` (ECMA-119 7.4.1): `A`-`Z`, `0`-`9` y `_`.
pub fn is_d_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
}

/// Caracteres `a` (ECMA-119 7.4.1): los `d` y `! " % & ' ( ) * + , - . / : ; < = > ?` y espacio.
pub fn is_a_char(b: u8) -> bool {
    is_d_char(b) || b" !\"%&'()*+,-./:;<=>?".contains(&b)
}

/// Texto de un identificador de 8 bits: UTF-8 si lo es, si no Latin-1 (cada byte un carácter).
/// Sin los espacios ni los NUL finales.
pub fn text8(b: &[u8]) -> String {
    let end = b
        .iter()
        .rposition(|&x| x != b' ' && x != 0)
        .map_or(0, |p| p + 1);
    let b = &b[..end];
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => b.iter().map(|&x| char::from(x)).collect(),
    }
}

/// Unidades UCS-2 big endian (un byte final suelto se descarta y se devuelve `true`).
pub fn ucs2_units(b: &[u8]) -> (Vec<u16>, bool) {
    let units = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    (units, b.len() % 2 == 1)
}

/// Texto de un identificador Joliet de un descriptor (sin espacios ni NUL finales).
pub fn text16(b: &[u8]) -> String {
    let (mut u, _) = ucs2_units(b);
    while matches!(u.last(), Some(0x20) | Some(0)) {
        u.pop();
    }
    String::from_utf16_lossy(&u)
}

/// Quita la versión (`;1`) y el punto final de un nombre sin extensión (`NOMBRE.`), como hacen
/// los sistemas que presentan ISO9660. Devuelve el nombre y la versión si la había y era un
/// número válido (1 a 32767, ECMA-119 7.5.1).
pub fn split_version<T: Copy + PartialEq>(
    units: &[T],
    semicolon: T,
    dot: T,
    digit: impl Fn(T) -> Option<u16>,
) -> (Vec<T>, Option<u16>) {
    let mut name = units.to_vec();
    let mut version = None;
    if let Some(p) = units.iter().rposition(|&c| c == semicolon) {
        let tail = &units[p + 1..];
        let mut v: u32 = 0;
        let mut ok = !tail.is_empty() && tail.len() <= 5;
        for &c in tail {
            match digit(c) {
                Some(d) if ok => v = v * 10 + u32::from(d),
                _ => ok = false,
            }
        }
        if ok && (1..=32767).contains(&v) {
            version = Some(v as u16);
            name.truncate(p);
        }
    }
    if name.len() > 1 && name.last() == Some(&dot) {
        name.pop();
    }
    (name, version)
}

/// Nombre ISO (8 bits) sin versión.
pub fn iso_name(ident: &[u8]) -> (String, Option<u16>) {
    let (n, v) = split_version(ident, b';', b'.', |c| {
        c.is_ascii_digit().then(|| u16::from(c - b'0'))
    });
    (text8(&n), v)
}

/// Nombre Joliet sin versión, en unidades UTF-16.
pub fn joliet_name(units: &[u16]) -> (Vec<u16>, Option<u16>) {
    split_version(units, u16::from(b';'), u16::from(b'.'), |c| {
        (u16::from(b'0')..=u16::from(b'9'))
            .contains(&c)
            .then(|| c - u16::from(b'0'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_and_versions() {
        assert!(is_d_char(b'Z') && is_d_char(b'_') && !is_d_char(b'a'));
        assert!(is_a_char(b' ') && is_a_char(b'?') && !is_a_char(b'@'));
        assert_eq!(text8(b"CDROM   \0\0"), "CDROM");
        assert_eq!(text8(&[0x41, 0xE9]), "A\u{e9}");
        assert_eq!(text8("ñandú ".as_bytes()), "ñandú");
        assert_eq!(iso_name(b"README.TXT;1"), ("README.TXT".into(), Some(1)));
        assert_eq!(iso_name(b"MAKEFILE.;1"), ("MAKEFILE".into(), Some(1)));
        assert_eq!(iso_name(b"DIR"), ("DIR".into(), None));
        assert_eq!(iso_name(b"A;B"), ("A;B".into(), None));
        assert_eq!(iso_name(b"A;0"), ("A;0".into(), None));
        assert_eq!(iso_name(b"A;32768"), ("A;32768".into(), None));
        assert_eq!(iso_name(b"."), (".".into(), None));
        let u: Vec<u16> = "Año.txt;1".encode_utf16().collect();
        let (n, v) = joliet_name(&u);
        assert_eq!(String::from_utf16(&n).unwrap(), "Año.txt");
        assert_eq!(v, Some(1));
        let (u, odd) = ucs2_units(&[0, 0x41, 0, 0x42, 7]);
        assert_eq!(u, vec![0x41, 0x42]);
        assert!(odd);
        assert_eq!(text16(&[0, 0x41, 0, 0x20, 0, 0]), "A");
    }
}
