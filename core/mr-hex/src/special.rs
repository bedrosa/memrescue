//! Reconocimiento de sectores especiales para la búsqueda (HX-06).
//!
//! Comprobaciones propias a partir de las especificaciones públicas (UEFI para GPT; Microsoft
//! fatgen103 y la especificación de exFAT; disposición pública de NTFS y del MBR). Son
//! deliberadamente más estrictas que una simple firma para no inundar los resultados de falsos
//! positivos, y solo miran los primeros bytes del sector o del registro:
//!
//! | Clase | Dónde | Condiciones |
//! |---|---|---|
//! | `ntfs_boot` | inicio de sector | `NTFS    ` en 3, 55 AA, bytes por sector 512 a 4096, sectores por clúster válidos, total no nulo |
//! | `exfat_boot` | inicio de sector | `EXFAT   ` en 3, 55 AA, bytes 11 a 63 a cero, potencias de 2 válidas |
//! | `fat_boot`, `fat32_boot` | inicio de sector | salto x86, 55 AA y BPB coherente; FAT32 si los sectores por FAT de 16 bits son 0 |
//! | `mbr` | inicio de sector | 55 AA, no es un arranque de volumen, indicadores 00/80 y al menos una entrada usada con sectores |
//! | `gpt` | inicio de sector | `EFI PART` y CRC-32 de la cabecera correcta |
//! | `file` | cada 512 bytes | `FILE`, secuencia de actualización coherente con el tamaño asignado y el primer tramo |
//! | `indx` | cada 512 bytes | `INDX`, secuencia de actualización y cabecera de nodo coherentes y el primer tramo |
//! | `zeros` | sector | todo el sector a cero (también los dispersos: son ceros por definición) |
//! | `fill` | sector | todo el sector repite el patrón indicado desde su inicio |

/// Clase de sector especial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SpecialKind {
    Mbr,
    GptHeader,
    NtfsBoot,
    FatBoot,
    Fat32Boot,
    ExfatBoot,
    FileRecord,
    IndxBlock,
    Zeros,
    Fill,
}

impl SpecialKind {
    pub const ALL: [SpecialKind; 10] = [
        SpecialKind::Mbr,
        SpecialKind::GptHeader,
        SpecialKind::NtfsBoot,
        SpecialKind::FatBoot,
        SpecialKind::Fat32Boot,
        SpecialKind::ExfatBoot,
        SpecialKind::FileRecord,
        SpecialKind::IndxBlock,
        SpecialKind::Zeros,
        SpecialKind::Fill,
    ];

    /// Código estable (CLI, JSON).
    pub fn code(self) -> &'static str {
        match self {
            SpecialKind::Mbr => "mbr",
            SpecialKind::GptHeader => "gpt",
            SpecialKind::NtfsBoot => "ntfs_boot",
            SpecialKind::FatBoot => "fat_boot",
            SpecialKind::Fat32Boot => "fat32_boot",
            SpecialKind::ExfatBoot => "exfat_boot",
            SpecialKind::FileRecord => "file",
            SpecialKind::IndxBlock => "indx",
            SpecialKind::Zeros => "zeros",
            SpecialKind::Fill => "fill",
        }
    }

    /// Descripción en español.
    pub fn label(self) -> &'static str {
        match self {
            SpecialKind::Mbr => "tabla MBR/EBR",
            SpecialKind::GptHeader => "cabecera GPT",
            SpecialKind::NtfsBoot => "arranque NTFS",
            SpecialKind::FatBoot => "arranque FAT12/16",
            SpecialKind::Fat32Boot => "arranque FAT32",
            SpecialKind::ExfatBoot => "arranque exFAT",
            SpecialKind::FileRecord => "registro FILE de la MFT",
            SpecialKind::IndxBlock => "nodo de índice INDX",
            SpecialKind::Zeros => "sectores a cero",
            SpecialKind::Fill => "sectores con el patrón de relleno",
        }
    }

    /// Plantilla integrada que decodifica esta estructura.
    pub fn template_id(self) -> Option<&'static str> {
        Some(match self {
            SpecialKind::Mbr => "mbr",
            SpecialKind::GptHeader => "gpt_header",
            SpecialKind::NtfsBoot => "ntfs_boot",
            SpecialKind::FatBoot | SpecialKind::Fat32Boot => "fat_boot",
            SpecialKind::ExfatBoot => "exfat_boot",
            SpecialKind::FileRecord => "ntfs_file",
            SpecialKind::IndxBlock => "ntfs_indx",
            SpecialKind::Zeros | SpecialKind::Fill => return None,
        })
    }

    /// `true` para las clases que se agrupan por tramos de sectores consecutivos.
    pub fn is_run(self) -> bool {
        matches!(self, SpecialKind::Zeros | SpecialKind::Fill)
    }

    fn bit(self) -> u16 {
        1 << (self as u16)
    }
}

/// Conjunto de clases buscadas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SpecialSet(u16);

impl SpecialSet {
    pub fn new(kinds: impl IntoIterator<Item = SpecialKind>) -> Self {
        Self(kinds.into_iter().fold(0, |a, k| a | k.bit()))
    }

    pub fn contains(self, k: SpecialKind) -> bool {
        self.0 & k.bit() != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn kinds(self) -> impl Iterator<Item = SpecialKind> {
        SpecialKind::ALL
            .into_iter()
            .filter(move |k| self.contains(*k))
    }

    /// Lista separada por comas: códigos de [`SpecialKind::code`], `boot` (los cuatro arranques)
    /// y `all` (todo salvo `fill`, que necesita un patrón).
    pub fn parse_list(s: &str) -> Result<Self, String> {
        let mut set = 0u16;
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            set |= match part {
                "boot" => {
                    SpecialSet::new([
                        SpecialKind::NtfsBoot,
                        SpecialKind::FatBoot,
                        SpecialKind::Fat32Boot,
                        SpecialKind::ExfatBoot,
                    ])
                    .0
                }
                "all" => {
                    SpecialSet::new(
                        SpecialKind::ALL
                            .into_iter()
                            .filter(|k| *k != SpecialKind::Fill),
                    )
                    .0
                }
                p => match SpecialKind::ALL.into_iter().find(|k| k.code() == p) {
                    Some(k) => k.bit(),
                    None => {
                        return Err(format!(
                            "clase de sector desconocida «{p}» (use boot, all o {})",
                            SpecialKind::ALL.map(|k| k.code()).join(", ")
                        ))
                    }
                },
            };
        }
        if set == 0 {
            return Err("no se indicó ninguna clase de sector".into());
        }
        Ok(Self(set))
    }
}

fn le16(s: &[u8], o: usize) -> u64 {
    u64::from(u16::from_le_bytes([s[o], s[o + 1]]))
}

fn le32(s: &[u8], o: usize) -> u64 {
    u64::from(u32::from_le_bytes([s[o], s[o + 1], s[o + 2], s[o + 3]]))
}

fn le64(s: &[u8], o: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&s[o..o + 8]);
    u64::from_le_bytes(b)
}

fn sig55aa(s: &[u8]) -> bool {
    s[510] == 0x55 && s[511] == 0xAA
}

fn bps_ok(v: u64) -> bool {
    matches!(v, 512 | 1024 | 2048 | 4096)
}

/// Estructura que empieza al inicio de un sector (`s` es el sector entero, al menos 512 bytes).
/// No reconoce ceros ni relleno (ver [`uniform`]).
pub fn classify_sector(s: &[u8]) -> Option<SpecialKind> {
    if s.len() < 512 {
        return None;
    }
    if let Some(k) = boot(s) {
        return Some(k);
    }
    if gpt(s) {
        return Some(SpecialKind::GptHeader);
    }
    if mbr(s) {
        return Some(SpecialKind::Mbr);
    }
    None
}

fn boot(s: &[u8]) -> Option<SpecialKind> {
    if !sig55aa(s) {
        return None;
    }
    if &s[3..11] == b"NTFS    " {
        let spc = s[0x0D];
        let spc_ok = (spc != 0 && spc <= 0x80 && spc.is_power_of_two()) || spc >= 0xF4;
        return (bps_ok(le16(s, 0x0B)) && spc_ok && le64(s, 0x28) != 0)
            .then_some(SpecialKind::NtfsBoot);
    }
    if &s[3..11] == b"EXFAT   " {
        let (b, c) = (s[0x6C], s[0x6D]);
        let ok = s[11..64].iter().all(|&x| x == 0) && (9..=12).contains(&b) && c <= 25 - b;
        return ok.then_some(SpecialKind::ExfatBoot);
    }
    let jump = (s[0] == 0xEB && s[2] == 0x90) || s[0] == 0xE9;
    let spc = s[0x0D];
    let media = s[0x15];
    let ok = jump
        && bps_ok(le16(s, 0x0B))
        && spc != 0
        && spc.is_power_of_two()
        && le16(s, 0x0E) >= 1
        && (1..=4).contains(&s[0x10])
        && (media == 0xF0 || media >= 0xF8)
        && (le16(s, 0x13) != 0 || le32(s, 0x20) != 0);
    if !ok {
        return None;
    }
    if le16(s, 0x16) == 0 {
        (le32(s, 0x24) != 0 && le16(s, 0x11) == 0).then_some(SpecialKind::Fat32Boot)
    } else {
        Some(SpecialKind::FatBoot)
    }
}

fn gpt(s: &[u8]) -> bool {
    if &s[..8] != b"EFI PART" {
        return false;
    }
    let hs = le32(s, 12) as usize;
    if !(92..=s.len()).contains(&hs) {
        return false;
    }
    let mut h = crc32fast::Hasher::new();
    h.update(&s[..16]);
    h.update(&[0; 4]);
    h.update(&s[20..hs]);
    h.finalize() == le32(s, 16) as u32
}

fn mbr(s: &[u8]) -> bool {
    if !sig55aa(s) {
        return false;
    }
    let mut used = 0;
    for i in 0..4 {
        let e = &s[0x1BE + 16 * i..0x1BE + 16 * (i + 1)];
        if e[0] & 0x7F != 0 {
            return false;
        }
        if e[4] != 0 {
            if le32(e, 12) == 0 {
                return false;
            }
            used += 1;
        }
    }
    used > 0
}

/// Registro FILE o nodo INDX que empieza en `s` (al menos 512 bytes; solo se miran los primeros
/// 512). Devuelve la clase y el tamaño del registro.
pub fn classify_record(s: &[u8]) -> Option<(SpecialKind, u32)> {
    if s.len() < 512 {
        return None;
    }
    let kind = match &s[..4] {
        b"FILE" => SpecialKind::FileRecord,
        b"INDX" => SpecialKind::IndxBlock,
        _ => return None,
    };
    let off = le16(s, 4) as usize;
    let count = le16(s, 6) as usize;
    if !(2..=129).contains(&count) || off < 0x28 || !off.is_multiple_of(2) || off + 2 * count > 510
    {
        return None;
    }
    let size = (count - 1) * 512;
    // Primer tramo: sus dos últimos bytes son el número de secuencia.
    if s[510..512] != s[off..off + 2] {
        return None;
    }
    let ok = match kind {
        SpecialKind::FileRecord => {
            let attrs = le16(s, 0x14) as usize;
            let in_use = le32(s, 0x18) as usize;
            let alloc = le32(s, 0x1C) as usize;
            alloc == size
                && attrs.is_multiple_of(8)
                && attrs >= off + 2 * count
                && attrs + 4 <= size
                && in_use <= alloc
                && in_use >= attrs + 4
        }
        _ => {
            let eo = le32(s, 0x18) as usize;
            let il = le32(s, 0x1C) as usize;
            let al = le32(s, 0x20) as usize;
            eo >= 0x10 && eo.is_multiple_of(8) && il >= eo && al >= il && al + 0x18 == size
        }
    };
    ok.then_some((kind, size as u32))
}

/// `true` si todo `s` repite `pattern` desde su inicio (`pattern` no vacío).
pub fn uniform(s: &[u8], pattern: &[u8]) -> bool {
    !pattern.is_empty()
        && s.iter()
            .enumerate()
            .all(|(i, &b)| b == pattern[i % pattern.len()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_parsing() {
        let s = SpecialSet::parse_list("boot, file").unwrap();
        assert!(s.contains(SpecialKind::Fat32Boot) && s.contains(SpecialKind::FileRecord));
        assert!(!s.contains(SpecialKind::Mbr));
        let a = SpecialSet::parse_list("all").unwrap();
        assert!(!a.contains(SpecialKind::Fill) && a.contains(SpecialKind::Zeros));
        assert!(SpecialSet::parse_list("nada").is_err());
        assert!(SpecialSet::parse_list(" , ").is_err());
        for k in SpecialKind::ALL {
            assert_eq!(
                SpecialSet::parse_list(k.code())
                    .unwrap()
                    .kinds()
                    .collect::<Vec<_>>(),
                vec![k]
            );
        }
    }

    #[test]
    fn short_or_garbage_sectors_are_not_special() {
        assert_eq!(classify_sector(&[0u8; 100]), None);
        assert_eq!(classify_sector(&[0u8; 512]), None);
        assert_eq!(classify_record(&[0u8; 512]), None);
        let mut s = vec![0u8; 512];
        s[510] = 0x55;
        s[511] = 0xAA;
        // Firma sin entradas: no es una tabla.
        assert_eq!(classify_sector(&s), None);
        s[0x1BE + 4] = 0x07;
        s[0x1BE + 12] = 1;
        assert_eq!(classify_sector(&s), Some(SpecialKind::Mbr));
        s[0x1BE] = 0x12;
        assert_eq!(classify_sector(&s), None);
        assert!(uniform(b"BAD!BAD!BA", b"BAD!"));
        assert!(!uniform(b"BAD!BAD?", b"BAD!"));
        assert!(!uniform(b"x", b""));
    }
}
