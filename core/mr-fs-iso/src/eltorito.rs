//! Catálogo de arranque El Torito (*"El Torito" Bootable CD-ROM Format Specification* 1.0):
//! solo se informa, nunca se ejecuta ni se interpreta la imagen de arranque.
//!
//! Entradas de 32 bytes: validación (cabecera 0x01, plataforma, cadena, suma de palabras de 16
//! bits igual a 0, bytes 0x55 0xAA), inicial o por defecto (0x88 arrancable, 0x00 no), cabeceras
//! de sección (0x90 siguen más, 0x91 última) con sus entradas y extensiones (0x44).

use std::fmt;

/// Bloques del catálogo que se leen como mucho.
pub const MAX_CATALOG_BLOCKS: usize = 8;

/// Plataforma.
pub fn platform_name(p: u8) -> &'static str {
    match p {
        0x00 => "x86",
        0x01 => "PowerPC",
        0x02 => "Mac",
        0xEF => "EFI",
        _ => "desconocida",
    }
}

/// Emulación de la imagen de arranque.
pub fn media_name(m: u8) -> &'static str {
    match m & 0x0F {
        0 => "no_emulation",
        1 => "floppy_1200k",
        2 => "floppy_1440k",
        3 => "floppy_2880k",
        4 => "hard_disk",
        _ => "unknown",
    }
}

/// Entrada de arranque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootEntry {
    /// Sección (`None` = entrada inicial).
    pub section: Option<usize>,
    pub platform: u8,
    pub bootable: bool,
    pub media: u8,
    pub load_segment: u16,
    pub system_type: u8,
    /// Sectores virtuales de 512 bytes que se cargan.
    pub sector_count: u16,
    /// Bloque de la imagen de arranque.
    pub load_rba: u32,
}

/// Problema del catálogo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogIssue {
    Unreadable {
        lbas: Vec<u64>,
    },
    OutsideSource,
    /// La primera entrada no es de validación (cabecera, clave o suma).
    Validation(&'static str),
    /// Entrada desconocida: el resto no se interpreta.
    UnknownEntry {
        index: usize,
        byte: u8,
    },
    /// Sin cabecera final dentro del límite.
    Unterminated,
}

impl CatalogIssue {
    pub fn code(&self) -> &'static str {
        match self {
            CatalogIssue::Unreadable { .. } => "boot_catalog_unreadable",
            CatalogIssue::OutsideSource => "boot_catalog_outside_source",
            CatalogIssue::Validation(_) => "boot_catalog_validation",
            CatalogIssue::UnknownEntry { .. } => "boot_catalog_unknown_entry",
            CatalogIssue::Unterminated => "boot_catalog_unterminated",
        }
    }
}

impl fmt::Display for CatalogIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CatalogIssue::Unreadable { lbas } => write!(f, "catálogo ilegible (LBA {lbas:?})"),
            CatalogIssue::OutsideSource => write!(f, "el catálogo queda fuera del origen"),
            CatalogIssue::Validation(w) => write!(f, "entrada de validación no válida ({w})"),
            CatalogIssue::UnknownEntry { index, byte } => {
                write!(
                    f,
                    "entrada {index} desconocida (0x{byte:02X}): el resto no se lee"
                )
            }
            CatalogIssue::Unterminated => write!(f, "el catálogo no termina dentro del límite"),
        }
    }
}

/// Catálogo de arranque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootCatalog {
    pub catalog_block: u32,
    pub platform: u8,
    pub id_string: String,
    pub entries: Vec<BootEntry>,
    pub issues: Vec<CatalogIssue>,
}

/// Interpreta los bytes del catálogo (leídos y fiables).
pub fn parse_catalog(catalog_block: u32, b: &[u8]) -> BootCatalog {
    let mut c = BootCatalog {
        catalog_block,
        platform: 0,
        id_string: String::new(),
        entries: Vec::new(),
        issues: Vec::new(),
    };
    let Some(v) = b.get(..32) else {
        c.issues.push(CatalogIssue::Validation("demasiado corto"));
        return c;
    };
    let sum = v.as_chunks::<2>().0.iter().fold(0u16, |a, w| {
        a.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
    });
    if v[0] != 0x01 {
        c.issues.push(CatalogIssue::Validation("cabecera"));
        return c;
    }
    if v[30] != 0x55 || v[31] != 0xAA {
        c.issues.push(CatalogIssue::Validation("clave 55 AA"));
        return c;
    }
    if sum != 0 {
        c.issues.push(CatalogIssue::Validation("suma"));
    }
    c.platform = v[1];
    c.id_string = crate::names::text8(&v[4..28]);
    let entry = |e: &[u8], section: Option<usize>, platform: u8| BootEntry {
        section,
        platform,
        bootable: e[0] == 0x88,
        media: e[1],
        load_segment: u16::from_le_bytes([e[2], e[3]]),
        system_type: e[4],
        sector_count: u16::from_le_bytes([e[6], e[7]]),
        load_rba: u32::from_le_bytes([e[8], e[9], e[10], e[11]]),
    };
    let Some(init) = b.get(32..64) else {
        c.issues.push(CatalogIssue::Unterminated);
        return c;
    };
    c.entries.push(entry(init, None, c.platform));
    let mut i = 2usize;
    let mut section = 0usize;
    loop {
        let Some(h) = b.get(i * 32..i * 32 + 32) else {
            c.issues.push(CatalogIssue::Unterminated);
            return c;
        };
        match h[0] {
            0x90 | 0x91 => {
                let last = h[0] == 0x91;
                let n = usize::from(u16::from_le_bytes([h[2], h[3]]));
                let platform = h[1];
                section += 1;
                i += 1;
                let mut k = 0;
                while k < n {
                    let Some(e) = b.get(i * 32..i * 32 + 32) else {
                        c.issues.push(CatalogIssue::Unterminated);
                        return c;
                    };
                    if e[0] == 0x44 {
                        // Extensión de la entrada anterior.
                        i += 1;
                        continue;
                    }
                    c.entries.push(entry(e, Some(section), platform));
                    k += 1;
                    i += 1;
                }
                if last {
                    return c;
                }
            }
            0x00 => return c,
            x => {
                c.issues
                    .push(CatalogIssue::UnknownEntry { index: i, byte: x });
                return c;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn validation(platform: u8) -> [u8; 32] {
        let mut v = [0u8; 32];
        v[0] = 1;
        v[1] = platform;
        v[4..10].copy_from_slice(b"PRUEBA");
        v[30] = 0x55;
        v[31] = 0xAA;
        let sum = v.as_chunks::<2>().0.iter().fold(0u16, |a, w| {
            a.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
        });
        v[28..30].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
        v
    }

    fn boot(rba: u32, count: u16) -> [u8; 32] {
        let mut e = [0u8; 32];
        e[0] = 0x88;
        e[6..8].copy_from_slice(&count.to_le_bytes());
        e[8..12].copy_from_slice(&rba.to_le_bytes());
        e
    }

    #[test]
    fn catalog_with_an_efi_section() {
        let mut b = Vec::new();
        b.extend_from_slice(&validation(0));
        b.extend_from_slice(&boot(40, 4));
        let mut h = [0u8; 32];
        h[0] = 0x91;
        h[1] = 0xEF;
        h[2] = 1;
        b.extend_from_slice(&h);
        b.extend_from_slice(&boot(50, 2880));
        b.resize(2048, 0);
        let c = parse_catalog(33, &b);
        assert!(c.issues.is_empty(), "{:?}", c.issues);
        assert_eq!(c.id_string, "PRUEBA");
        assert_eq!(c.entries.len(), 2);
        assert_eq!(c.entries[1].platform, 0xEF);
        assert_eq!(c.entries[1].section, Some(1));
        assert_eq!(c.entries[1].load_rba, 50);
        assert_eq!(platform_name(0xEF), "EFI");
        assert_eq!(media_name(0), "no_emulation");
        // Suma incorrecta: se informa y se sigue; cabecera incorrecta: no se interpreta.
        b[5] ^= 1;
        assert_eq!(
            parse_catalog(33, &b).issues[0].code(),
            "boot_catalog_validation"
        );
        b[0] = 2;
        assert!(parse_catalog(33, &b).entries.is_empty());
        let mut x = 99u32;
        for n in 0..300 {
            let mut v: Vec<u8> = validation(0).to_vec();
            v.extend((0..n).map(|_| {
                x = x.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
                (x >> 24) as u8
            }));
            let _ = parse_catalog(1, &v);
        }
    }
}
