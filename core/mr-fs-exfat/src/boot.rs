//! Región de arranque exFAT: sector de arranque principal, sectores de arranque extendidos y suma
//! de comprobación (Microsoft, *exFAT file system specification* §3).
//!
//! Disposición del sector de arranque (little-endian): `JumpBoot` (3) en 0, `FileSystemName`
//! `EXFAT   ` (8) en 3, `MustBeZero` (53) en 11, `PartitionOffset` (8) en 64, `VolumeLength` (8)
//! en 72, `FatOffset` (4) en 80, `FatLength` (4) en 84, `ClusterHeapOffset` (4) en 88,
//! `ClusterCount` (4) en 92, `FirstClusterOfRootDirectory` (4) en 96, `VolumeSerialNumber` (4) en
//! 100, `FileSystemRevision` (2) en 104, `VolumeFlags` (2) en 106, `BytesPerSectorShift` (1) en 108,
//! `SectorsPerClusterShift` (1) en 109, `NumberOfFats` (1) en 110, `DriveSelect` (1) en 111,
//! `PercentInUse` (1) en 112 y `BootSignature` `55 AA` en 510.
//!
//! La región ocupa 12 sectores del volumen (de 2^`BytesPerSectorShift` bytes): arranque (0),
//! arranque extendido (1 a 8, terminados en `AA550000h`), parámetros OEM (9), reservado (10) y suma
//! (11: la suma de 32 bits de los sectores 0 a 10, sin los bytes 106, 107 y 112, repetida en todo el
//! sector). La copia ocupa los sectores 12 a 23 (§3).

use std::fmt;

use crate::read::{le16, le32, le64};

/// Sectores de una región de arranque.
pub const REGION_SECTORS: u64 = 12;
/// Firma de los sectores de arranque extendidos (§3.2.2).
pub const EXTENDED_SIGNATURE: u32 = 0xAA55_0000;
/// Índice máximo de clúster válido más uno que admite el formato (§3.1.9: `ClusterCount` como
/// mucho 2^32 - 11).
pub const MAX_CLUSTER_COUNT: u32 = 0xFFFF_FFF5;
/// Tamaño máximo de clúster (§3.1.15: 32 MiB).
pub const MAX_CLUSTER_SHIFT: u8 = 25;

/// Campos del sector de arranque ya validados.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSector {
    pub partition_offset: u64,
    /// Sectores del volumen.
    pub volume_length: u64,
    /// Sector de la primera FAT.
    pub fat_offset: u32,
    /// Sectores de cada FAT.
    pub fat_length: u32,
    /// Sector del montículo de clústeres (clúster 2).
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub root_cluster: u32,
    pub serial: u32,
    /// Revisión (mayor, menor).
    pub revision: (u8, u8),
    pub volume_flags: u16,
    pub bytes_per_sector_shift: u8,
    pub sectors_per_cluster_shift: u8,
    pub number_of_fats: u8,
    pub drive_select: u8,
    pub percent_in_use: u8,
    /// Particularidades que no impiden usar el sector.
    pub notes: Vec<BootNote>,
}

impl BootSector {
    pub fn sector_size(&self) -> u32 {
        1 << self.bytes_per_sector_shift
    }

    pub fn cluster_size(&self) -> u64 {
        1u64 << (self.bytes_per_sector_shift + self.sectors_per_cluster_shift)
    }

    /// Bytes del volumen (ya comprobado sin desbordamiento al validar).
    pub fn volume_bytes(&self) -> u64 {
        self.volume_length << self.bytes_per_sector_shift
    }

    /// Byte (desde el inicio del volumen) donde empieza la FAT `n` (0 o 1).
    pub fn fat_byte_offset(&self, n: u8) -> u64 {
        (u64::from(self.fat_offset) + u64::from(n) * u64::from(self.fat_length))
            << self.bytes_per_sector_shift
    }

    /// Byte donde empieza el montículo de clústeres.
    pub fn heap_byte_offset(&self) -> u64 {
        u64::from(self.cluster_heap_offset) << self.bytes_per_sector_shift
    }

    /// `true` si `c` es un índice de clúster del montículo (2 ..= `ClusterCount` + 1).
    pub fn is_valid_cluster(&self, c: u32) -> bool {
        c >= 2 && u64::from(c) <= u64::from(self.cluster_count) + 1
    }

    /// Byte donde empieza el clúster `c` (que debe ser válido).
    pub fn cluster_byte_offset(&self, c: u32) -> u64 {
        self.heap_byte_offset() + u64::from(c - 2) * self.cluster_size()
    }

    /// `ActiveFat` (§3.1.13.1).
    pub fn active_fat(&self) -> u8 {
        (self.volume_flags & 1) as u8
    }

    pub fn volume_dirty(&self) -> bool {
        self.volume_flags & 2 != 0
    }

    pub fn media_failure(&self) -> bool {
        self.volume_flags & 4 != 0
    }
}

/// Particularidad del sector de arranque que no lo invalida.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootNote {
    /// `JumpBoot` distinto de `EB 76 90`.
    NoJump,
    /// `PercentInUse` mayor que 100 y distinto de `FFh` (desconocido).
    PercentInUse(u8),
    /// `ActiveFat` = 1 con una sola FAT.
    ActiveFatWithoutSecondFat,
    /// `VolumeDirty`: el volumen no se desmontó limpiamente.
    VolumeDirty,
    /// `MediaFailure`: el sistema de archivos anotó errores del medio.
    MediaFailure,
}

impl BootNote {
    pub fn code(self) -> &'static str {
        match self {
            BootNote::NoJump => "boot_no_jump",
            BootNote::PercentInUse(_) => "boot_percent_in_use",
            BootNote::ActiveFatWithoutSecondFat => "boot_active_fat_without_second",
            BootNote::VolumeDirty => "volume_dirty",
            BootNote::MediaFailure => "media_failure",
        }
    }
}

impl fmt::Display for BootNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootNote::NoJump => write!(f, "el sector de arranque no empieza por EB 76 90"),
            BootNote::PercentInUse(v) => write!(f, "PercentInUse fuera de rango ({v})"),
            BootNote::ActiveFatWithoutSecondFat => {
                write!(f, "ActiveFat indica la segunda FAT, pero solo hay una")
            }
            BootNote::VolumeDirty => {
                write!(f, "VolumeDirty: el volumen no se desmontó limpiamente")
            }
            BootNote::MediaFailure => {
                write!(f, "MediaFailure: el sistema anotó errores del medio")
            }
        }
    }
}

/// Motivo por el que un sector no es un arranque exFAT válido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootError {
    TooShort(usize),
    /// Sin `EXFAT   ` en el byte 3.
    NoFsName,
    /// Sin firma `55 AA` en 510.
    NoSignature,
    /// `MustBeZero` con algún byte distinto de cero (un BPB de FAT en esa zona).
    MustBeZero,
    /// `BytesPerSectorShift` fuera de 9..=12.
    BytesPerSectorShift(u8),
    /// `SectorsPerClusterShift` que da un clúster mayor de 32 MiB.
    SectorsPerClusterShift(u8),
    /// `NumberOfFats` distinto de 1 y 2.
    NumberOfFats(u8),
    /// `VolumeLength` menor de 1 MiB o que no cabe en 64 bits en bytes.
    VolumeLength(u64),
    /// `FatOffset` menor de 24 o FAT fuera del volumen.
    FatOffset(u32),
    /// `FatLength` insuficiente para `ClusterCount` + 2 entradas.
    FatLength(u32),
    /// Montículo antes del final de las FAT o fuera del volumen.
    ClusterHeapOffset(u32),
    /// `ClusterCount` 0, mayor que el máximo o que no cabe en el volumen.
    ClusterCount(u32),
    /// Clúster del directorio raíz fuera del montículo.
    RootCluster(u32),
    /// Revisión mayor distinta de 1.
    Revision(u8, u8),
}

impl BootError {
    pub fn code(&self) -> &'static str {
        match self {
            BootError::TooShort(_) => "too_short",
            BootError::NoFsName => "no_fs_name",
            BootError::NoSignature => "no_signature",
            BootError::MustBeZero => "must_be_zero",
            BootError::BytesPerSectorShift(_) => "bytes_per_sector_shift",
            BootError::SectorsPerClusterShift(_) => "sectors_per_cluster_shift",
            BootError::NumberOfFats(_) => "number_of_fats",
            BootError::VolumeLength(_) => "volume_length",
            BootError::FatOffset(_) => "fat_offset",
            BootError::FatLength(_) => "fat_length",
            BootError::ClusterHeapOffset(_) => "cluster_heap_offset",
            BootError::ClusterCount(_) => "cluster_count",
            BootError::RootCluster(_) => "root_cluster",
            BootError::Revision(..) => "revision",
        }
    }
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootError::TooShort(n) => write!(f, "sector de {n} bytes (se necesitan 512)"),
            BootError::NoFsName => write!(f, "sin identificador «EXFAT»"),
            BootError::NoSignature => write!(f, "sin firma 55 AA"),
            BootError::MustBeZero => write!(f, "zona MustBeZero con bytes distintos de cero"),
            BootError::BytesPerSectorShift(v) => write!(f, "BytesPerSectorShift no válido: {v}"),
            BootError::SectorsPerClusterShift(v) => {
                write!(f, "SectorsPerClusterShift no válido: {v}")
            }
            BootError::NumberOfFats(v) => write!(f, "NumberOfFats no válido: {v}"),
            BootError::VolumeLength(v) => write!(f, "VolumeLength no válido: {v}"),
            BootError::FatOffset(v) => write!(f, "FatOffset no válido: {v}"),
            BootError::FatLength(v) => write!(f, "FatLength insuficiente: {v}"),
            BootError::ClusterHeapOffset(v) => write!(f, "ClusterHeapOffset no válido: {v}"),
            BootError::ClusterCount(v) => write!(f, "ClusterCount no válido: {v}"),
            BootError::RootCluster(v) => {
                write!(f, "FirstClusterOfRootDirectory fuera del montículo: {v}")
            }
            BootError::Revision(a, b) => write!(f, "revisión {a}.{b} no admitida"),
        }
    }
}

/// Valida un sector de arranque exFAT (como mínimo 512 bytes). Comprueba todos los campos de §3.1
/// con aritmética comprobada; no comprueba la suma (ver [`region_checksum`]).
pub fn parse_boot(s: &[u8]) -> Result<BootSector, BootError> {
    if s.len() < 512 {
        return Err(BootError::TooShort(s.len()));
    }
    if &s[3..11] != b"EXFAT   " {
        return Err(BootError::NoFsName);
    }
    if s[510] != 0x55 || s[511] != 0xAA {
        return Err(BootError::NoSignature);
    }
    if s[11..64].iter().any(|&b| b != 0) {
        return Err(BootError::MustBeZero);
    }
    let bpss = s[108];
    if !(9..=12).contains(&bpss) {
        return Err(BootError::BytesPerSectorShift(bpss));
    }
    let spcs = s[109];
    if u16::from(bpss) + u16::from(spcs) > u16::from(MAX_CLUSTER_SHIFT) {
        return Err(BootError::SectorsPerClusterShift(spcs));
    }
    let nfats = s[110];
    if nfats != 1 && nfats != 2 {
        return Err(BootError::NumberOfFats(nfats));
    }
    let (rev_minor, rev_major) = (s[104], s[105]);
    if rev_major != 1 {
        return Err(BootError::Revision(rev_major, rev_minor));
    }
    let volume_length = le64(s, 72);
    // §3.1.5: como mínimo 2^20 / 2^BytesPerSectorShift sectores (1 MiB).
    if volume_length < (1u64 << (20 - bpss)) || volume_length.leading_zeros() < u32::from(bpss) {
        return Err(BootError::VolumeLength(volume_length));
    }
    let fat_offset = le32(s, 80);
    let fat_length = le32(s, 84);
    let heap = le32(s, 88);
    let cluster_count = le32(s, 92);
    let root = le32(s, 96);
    // §3.1.6: FatOffset >= 24 (después de las dos regiones de arranque).
    if fat_offset < 24 {
        return Err(BootError::FatOffset(fat_offset));
    }
    let fats_end = u64::from(fat_offset) + u64::from(fat_length) * u64::from(nfats);
    if fats_end > volume_length {
        return Err(BootError::FatOffset(fat_offset));
    }
    if cluster_count == 0 || cluster_count > MAX_CLUSTER_COUNT {
        return Err(BootError::ClusterCount(cluster_count));
    }
    // §3.1.7: FatLength >= (ClusterCount + 2) × 4 bytes redondeado a sectores.
    let needed = ((u64::from(cluster_count) + 2) * 4).div_ceil(1u64 << bpss);
    if u64::from(fat_length) < needed {
        return Err(BootError::FatLength(fat_length));
    }
    // §3.1.8: el montículo empieza después de las FAT.
    if u64::from(heap) < fats_end || u64::from(heap) >= volume_length {
        return Err(BootError::ClusterHeapOffset(heap));
    }
    // §3.1.9: ClusterCount <= (VolumeLength - ClusterHeapOffset) / 2^SectorsPerClusterShift.
    if u64::from(cluster_count) > (volume_length - u64::from(heap)) >> spcs {
        return Err(BootError::ClusterCount(cluster_count));
    }
    if root < 2 || u64::from(root) > u64::from(cluster_count) + 1 {
        return Err(BootError::RootCluster(root));
    }
    let volume_flags = le16(s, 106);
    let percent = s[112];
    let mut notes = Vec::new();
    if s[0..3] != [0xEB, 0x76, 0x90] {
        notes.push(BootNote::NoJump);
    }
    if percent > 100 && percent != 0xFF {
        notes.push(BootNote::PercentInUse(percent));
    }
    if volume_flags & 1 != 0 && nfats == 1 {
        notes.push(BootNote::ActiveFatWithoutSecondFat);
    }
    if volume_flags & 2 != 0 {
        notes.push(BootNote::VolumeDirty);
    }
    if volume_flags & 4 != 0 {
        notes.push(BootNote::MediaFailure);
    }
    Ok(BootSector {
        partition_offset: le64(s, 64),
        volume_length,
        fat_offset,
        fat_length,
        cluster_heap_offset: heap,
        cluster_count,
        root_cluster: root,
        serial: le32(s, 100),
        revision: (rev_major, rev_minor),
        volume_flags,
        bytes_per_sector_shift: bpss,
        sectors_per_cluster_shift: spcs,
        number_of_fats: nfats,
        drive_select: s[111],
        percent_in_use: percent,
        notes,
    })
}

/// Suma de comprobación de la región de arranque (§3.4): rotación a la derecha de 32 bits más cada
/// byte de los sectores 0 a 10, sin `VolumeFlags` (106, 107) ni `PercentInUse` (112).
pub fn region_checksum(first_11_sectors: &[u8]) -> u32 {
    let mut c: u32 = 0;
    for (i, &b) in first_11_sectors.iter().enumerate() {
        if matches!(i, 106 | 107 | 112) {
            continue;
        }
        c = c.rotate_right(1).wrapping_add(u32::from(b));
    }
    c
}

/// Resultado de comprobar la suma de una región ya leída (12 sectores de `sector_size`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumCheck {
    Ok(u32),
    /// Algún valor del sector 11 no coincide con la suma calculada.
    Mismatch {
        computed: u32,
        stored: u32,
    },
}

/// Comprueba el sector 11 de una región contra la suma de los sectores 0 a 10.
pub fn check_region_checksum(region: &[u8], sector_size: usize) -> ChecksumCheck {
    let computed = region_checksum(&region[..11 * sector_size]);
    let sum_sector = &region[11 * sector_size..12 * sector_size];
    let (words, _) = sum_sector.as_chunks::<4>();
    match words
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .find(|&w| w != computed)
    {
        None => ChecksumCheck::Ok(computed),
        Some(stored) => ChecksumCheck::Mismatch { computed, stored },
    }
}

/// Sectores de arranque extendidos (1 a 8) cuya firma final no es `AA550000h` (§3.2.2).
pub fn bad_extended_signatures(region: &[u8], sector_size: usize) -> Vec<u8> {
    (1..=8u8)
        .filter(|&i| {
            let end = (usize::from(i) + 1) * sector_size;
            le32(region, end - 4) != EXTENDED_SIGNATURE
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        s[3..11].copy_from_slice(b"EXFAT   ");
        s[72..80].copy_from_slice(&65536u64.to_le_bytes());
        s[80..84].copy_from_slice(&128u32.to_le_bytes());
        s[84..88].copy_from_slice(&128u32.to_le_bytes());
        s[88..92].copy_from_slice(&256u32.to_le_bytes());
        s[92..96].copy_from_slice(&8000u32.to_le_bytes());
        s[96..100].copy_from_slice(&4u32.to_le_bytes());
        s[104] = 0;
        s[105] = 1;
        s[108] = 9;
        s[109] = 3;
        s[110] = 1;
        s[112] = 0xFF;
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    #[test]
    fn valid_boot_sector_is_parsed() {
        let b = parse_boot(&sample()).unwrap();
        assert_eq!(b.cluster_size(), 4096);
        assert_eq!(b.volume_bytes(), 65536 * 512);
        assert_eq!(b.cluster_byte_offset(2), 256 * 512);
        assert_eq!(b.cluster_byte_offset(3), 256 * 512 + 4096);
        assert!(b.is_valid_cluster(8001) && !b.is_valid_cluster(8002) && !b.is_valid_cluster(1));
        assert!(b.notes.is_empty());
    }

    #[test]
    fn each_invalid_field_is_typed() {
        type Mutation = Box<dyn Fn(&mut Vec<u8>)>;
        let cases: Vec<(Mutation, &str)> = vec![
            (Box::new(|s| s[3] = b'F'), "no_fs_name"),
            (Box::new(|s| s[510] = 0), "no_signature"),
            (Box::new(|s| s[20] = 1), "must_be_zero"),
            (Box::new(|s| s[108] = 8), "bytes_per_sector_shift"),
            (Box::new(|s| s[108] = 13), "bytes_per_sector_shift"),
            (Box::new(|s| s[109] = 17), "sectors_per_cluster_shift"),
            (Box::new(|s| s[110] = 0), "number_of_fats"),
            (Box::new(|s| s[110] = 3), "number_of_fats"),
            (Box::new(|s| s[105] = 2), "revision"),
            (
                Box::new(|s| s[72..80].copy_from_slice(&100u64.to_le_bytes())),
                "volume_length",
            ),
            (
                Box::new(|s| s[72..80].copy_from_slice(&u64::MAX.to_le_bytes())),
                "volume_length",
            ),
            (
                Box::new(|s| s[80..84].copy_from_slice(&10u32.to_le_bytes())),
                "fat_offset",
            ),
            (
                Box::new(|s| s[84..88].copy_from_slice(&10u32.to_le_bytes())),
                "fat_length",
            ),
            (
                Box::new(|s| s[88..92].copy_from_slice(&200u32.to_le_bytes())),
                "cluster_heap_offset",
            ),
            (
                Box::new(|s| s[92..96].copy_from_slice(&0u32.to_le_bytes())),
                "cluster_count",
            ),
            (
                Box::new(|s| s[92..96].copy_from_slice(&9000u32.to_le_bytes())),
                "cluster_count",
            ),
            (
                Box::new(|s| s[96..100].copy_from_slice(&1u32.to_le_bytes())),
                "root_cluster",
            ),
            (
                Box::new(|s| s[96..100].copy_from_slice(&8002u32.to_le_bytes())),
                "root_cluster",
            ),
        ];
        for (mutate, code) in cases {
            let mut s = sample();
            mutate(&mut s);
            assert_eq!(parse_boot(&s).unwrap_err().code(), code);
        }
        assert_eq!(parse_boot(&[0u8; 100]).unwrap_err().code(), "too_short");
    }

    #[test]
    fn notes_do_not_invalidate() {
        let mut s = sample();
        s[0] = 0;
        s[112] = 150;
        s[106] = 0b111;
        let b = parse_boot(&s).unwrap();
        let codes: Vec<_> = b.notes.iter().map(|n| n.code()).collect();
        assert_eq!(
            codes,
            [
                "boot_no_jump",
                "boot_percent_in_use",
                "boot_active_fat_without_second",
                "volume_dirty",
                "media_failure"
            ]
        );
    }

    #[test]
    fn checksum_skips_flags_and_percent() {
        let mut region = vec![0u8; 12 * 512];
        region[..512].copy_from_slice(&sample());
        let c = region_checksum(&region[..11 * 512]);
        for w in region[11 * 512..].chunks_mut(4) {
            w.copy_from_slice(&c.to_le_bytes());
        }
        assert_eq!(check_region_checksum(&region, 512), ChecksumCheck::Ok(c));
        // VolumeFlags y PercentInUse no cuentan.
        region[106] ^= 0xFF;
        region[107] ^= 0xFF;
        region[112] ^= 0xFF;
        assert_eq!(check_region_checksum(&region, 512), ChecksumCheck::Ok(c));
        region[113] ^= 1;
        assert!(matches!(
            check_region_checksum(&region, 512),
            ChecksumCheck::Mismatch { stored, .. } if stored == c
        ));
        assert_eq!(
            bad_extended_signatures(&region, 512),
            (1..=8).collect::<Vec<u8>>()
        );
    }

    #[test]
    fn fuzzed_boot_sectors_never_panic() {
        let base = sample();
        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..20_000 {
            let mut s = base.clone();
            for _ in 0..4 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let at = (seed % 512) as usize;
                s[at] = (seed >> 32) as u8;
            }
            if let Ok(b) = parse_boot(&s) {
                let _ = b.volume_bytes();
                let _ = b.fat_byte_offset(1);
                let _ = b.cluster_byte_offset(b.cluster_count + 1);
            }
        }
    }
}
