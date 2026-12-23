//! Descriptores de volumen (ECMA-119 8): primario, suplementario (Joliet), registro de arranque
//! (El Torito), partición y terminador.
//!
//! La secuencia empieza en el sector lógico 16 (sectores de 2048 bytes) y termina con el
//! terminador. Cada descriptor ocupa un sector: tipo (1 byte), identificador `CD001`, versión.
//!
//! **Validación** ([`ValidationMode`]):
//! - Siempre se exige lo necesario para interpretar el árbol: identificador `CD001`, tipo 1 o 2,
//!   tamaño de bloque lógico 512, 1024 o 2048 (ECMA-119 6.2.2), tamaño del volumen no nulo y un
//!   registro de la raíz interpretable, de directorio y con extensión no nula ([`VdError`]).
//! - Solo en modo estricto (en tolerante es una [`VdNote`] y una anomalía sospechosa): versión del
//!   descriptor y de la estructura de ficheros, mitades de los campos de ambos órdenes que no
//!   coinciden, identificador de la raíz distinto de 0x00, raíz o tablas de rutas fuera del volumen.
//! - Informativo (nunca se rechaza): caracteres no permitidos en el identificador del volumen y
//!   fechas no válidas.

use std::fmt;

use crate::dir::{both16, both32, parse_record, RawRecord, RecordError};
use crate::names::{is_d_char, text16, text8};
use crate::time::{parse_long, TimeField};

/// Tamaño del sector lógico (ECMA-119 6.1.2).
pub const SECTOR_SIZE: usize = 2048;
/// Primer sector de la secuencia de descriptores.
pub const FIRST_DESCRIPTOR: u64 = 16;
/// Descriptores leídos como mucho antes del terminador.
pub const MAX_DESCRIPTORS: usize = 64;
/// Identificador estándar.
pub const STANDARD_ID: &[u8; 5] = b"CD001";

/// Modo de validación de los descriptores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ValidationMode {
    #[default]
    Strict,
    Tolerant,
}

impl ValidationMode {
    pub fn code(self) -> &'static str {
        match self {
            ValidationMode::Strict => "strict",
            ValidationMode::Tolerant => "tolerant",
        }
    }
}

/// Tipo de descriptor (byte 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DescriptorType {
    BootRecord,
    Primary,
    Supplementary,
    Partition,
    Terminator,
    Reserved(u8),
}

impl DescriptorType {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0 => DescriptorType::BootRecord,
            1 => DescriptorType::Primary,
            2 => DescriptorType::Supplementary,
            3 => DescriptorType::Partition,
            255 => DescriptorType::Terminator,
            x => DescriptorType::Reserved(x),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            DescriptorType::BootRecord => "boot_record",
            DescriptorType::Primary => "primary",
            DescriptorType::Supplementary => "supplementary",
            DescriptorType::Partition => "partition",
            DescriptorType::Terminator => "terminator",
            DescriptorType::Reserved(_) => "reserved",
        }
    }
}

/// Defecto que impide usar un descriptor en cualquier modo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdError {
    /// No empieza por `CD001`.
    NotIso,
    /// No es primario ni suplementario.
    WrongType {
        found: u8,
    },
    /// Tamaño de bloque lógico que no es 512, 1024 ni 2048.
    BlockSize {
        found: u16,
    },
    VolumeSpaceZero,
    /// Registro de la raíz no interpretable.
    Root(RecordError),
    RootNotDirectory,
    RootExtentZero,
}

impl VdError {
    pub fn code(&self) -> &'static str {
        match self {
            VdError::NotIso => "vd_not_iso",
            VdError::WrongType { .. } => "vd_wrong_type",
            VdError::BlockSize { .. } => "vd_block_size",
            VdError::VolumeSpaceZero => "vd_volume_space_zero",
            VdError::Root(_) => "vd_root_record",
            VdError::RootNotDirectory => "vd_root_not_directory",
            VdError::RootExtentZero => "vd_root_extent_zero",
        }
    }
}

impl fmt::Display for VdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VdError::NotIso => write!(f, "no tiene el identificador CD001"),
            VdError::WrongType { found } => {
                write!(f, "tipo {found}: no es primario ni suplementario")
            }
            VdError::BlockSize { found } => {
                write!(
                    f,
                    "tamaño de bloque lógico {found} (debe ser 512, 1024 o 2048)"
                )
            }
            VdError::VolumeSpaceZero => write!(f, "tamaño del volumen 0"),
            VdError::Root(e) => write!(f, "registro de la raíz: {e}"),
            VdError::RootNotDirectory => write!(f, "la raíz no es un directorio"),
            VdError::RootExtentZero => write!(f, "la raíz no tiene extensión"),
        }
    }
}

/// Desviación de un descriptor que el modo estricto rechaza o que solo se informa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdNote {
    Version {
        found: u8,
    },
    FileStructureVersion {
        found: u8,
    },
    /// Las dos mitades de un campo de ambos órdenes no coinciden (se usa la little endian).
    BothEndian {
        field: &'static str,
    },
    RootIdentifier {
        found: u8,
    },
    RootOutsideVolume {
        extent: u32,
    },
    PathTableOutsideVolume {
        lba: u32,
    },
    /// Identificador del volumen con caracteres que no son `d` (informativo).
    VolumeIdCharacters,
    /// Fecha no válida (informativo).
    InvalidDate {
        field: &'static str,
    },
    /// Suplementario sin las secuencias de escape de Joliet (informativo: no se usa).
    NotJoliet,
}

impl VdNote {
    pub fn code(&self) -> &'static str {
        match self {
            VdNote::Version { .. } => "vd_version",
            VdNote::FileStructureVersion { .. } => "vd_file_structure_version",
            VdNote::BothEndian { .. } => "vd_both_endian_mismatch",
            VdNote::RootIdentifier { .. } => "vd_root_identifier",
            VdNote::RootOutsideVolume { .. } => "vd_root_outside_volume",
            VdNote::PathTableOutsideVolume { .. } => "vd_path_table_outside_volume",
            VdNote::VolumeIdCharacters => "vd_volume_id_characters",
            VdNote::InvalidDate { .. } => "vd_invalid_date",
            VdNote::NotJoliet => "vd_supplementary_not_joliet",
        }
    }

    /// `true` si el modo estricto rechaza el descriptor.
    pub fn rejected_in_strict(&self) -> bool {
        !matches!(
            self,
            VdNote::VolumeIdCharacters | VdNote::InvalidDate { .. } | VdNote::NotJoliet
        )
    }
}

impl fmt::Display for VdNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VdNote::Version { found } => write!(f, "versión del descriptor {found} (se espera 1)"),
            VdNote::FileStructureVersion { found } => {
                write!(f, "versión de la estructura de ficheros {found} (se espera 1)")
            }
            VdNote::BothEndian { field } => write!(
                f,
                "las mitades little y big endian de «{field}» no coinciden (se usa la little endian)"
            ),
            VdNote::RootIdentifier { found } => {
                write!(f, "identificador de la raíz 0x{found:02X} (se espera 0x00)")
            }
            VdNote::RootOutsideVolume { extent } => {
                write!(f, "la raíz (bloque {extent}) queda fuera del volumen")
            }
            VdNote::PathTableOutsideVolume { lba } => {
                write!(f, "una tabla de rutas (bloque {lba}) queda fuera del volumen")
            }
            VdNote::VolumeIdCharacters => {
                write!(f, "el identificador del volumen tiene caracteres no permitidos")
            }
            VdNote::InvalidDate { field } => write!(f, "fecha «{field}» no válida"),
            VdNote::NotJoliet => write!(f, "descriptor suplementario sin secuencia de escape Joliet"),
        }
    }
}

/// Descriptor primario o suplementario interpretado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeDescriptor {
    pub kind: DescriptorType,
    /// Sector lógico (2048 bytes) donde está.
    pub sector: u64,
    pub version: u8,
    /// Indicadores del volumen (solo suplementario).
    pub volume_flags: u8,
    /// Nivel Joliet (1, 2 o 3) si el suplementario declara la secuencia de escape.
    pub joliet_level: Option<u8>,
    /// Descriptor mejorado (ISO 9660:1999, versión 2).
    pub enhanced: bool,
    pub system_id: String,
    pub volume_id: String,
    pub volume_space_size: u32,
    pub volume_set_size: u16,
    pub volume_seq: u16,
    pub block_size: u16,
    pub path_table_size: u32,
    pub l_path_table: u32,
    pub l_path_table_opt: u32,
    pub m_path_table: u32,
    pub m_path_table_opt: u32,
    pub root: RawRecord,
    pub volume_set_id: String,
    pub publisher_id: String,
    pub preparer_id: String,
    pub application_id: String,
    pub created: TimeField,
    pub modified: TimeField,
    pub expires: TimeField,
    pub effective: TimeField,
    pub file_structure_version: u8,
    pub notes: Vec<VdNote>,
}

impl VolumeDescriptor {
    pub fn is_joliet(&self) -> bool {
        self.joliet_level.is_some()
    }

    /// Bytes del volumen que declara.
    pub fn volume_bytes(&self) -> u64 {
        u64::from(self.volume_space_size) * u64::from(self.block_size)
    }
}

/// Nivel Joliet de la secuencia de escape (`%/@`, `%/C`, `%/E`); en tolerante se busca en todo
/// el campo.
fn joliet_level(esc: &[u8], mode: ValidationMode) -> Option<u8> {
    let level = |w: &[u8]| match w {
        [0x25, 0x2F, 0x40] => Some(1),
        [0x25, 0x2F, 0x43] => Some(2),
        [0x25, 0x2F, 0x45] => Some(3),
        _ => None,
    };
    match mode {
        ValidationMode::Strict => level(&esc[..3]),
        ValidationMode::Tolerant => esc.windows(3).find_map(level),
    }
}

/// Interpreta un descriptor primario (tipo 1) o suplementario (tipo 2) de 2048 bytes.
pub fn parse_volume_descriptor(
    sector: u64,
    b: &[u8],
    mode: ValidationMode,
) -> Result<VolumeDescriptor, VdError> {
    if b.len() < SECTOR_SIZE || &b[1..6] != STANDARD_ID {
        return Err(VdError::NotIso);
    }
    let kind = DescriptorType::from_byte(b[0]);
    if !matches!(
        kind,
        DescriptorType::Primary | DescriptorType::Supplementary
    ) {
        return Err(VdError::WrongType { found: b[0] });
    }
    let mut notes = Vec::new();
    let both32n = |at: usize, field: &'static str, notes: &mut Vec<VdNote>| {
        let (v, ok) = both32(b, at);
        if !ok {
            notes.push(VdNote::BothEndian { field });
        }
        v
    };
    let volume_space_size = both32n(80, "volume_space_size", &mut notes);
    let path_table_size = both32n(132, "path_table_size", &mut notes);
    let mut both16n = |at: usize, field: &'static str| {
        let (v, ok) = both16(b, at);
        if !ok {
            notes.push(VdNote::BothEndian { field });
        }
        v
    };
    let volume_set_size = both16n(120, "volume_set_size");
    let volume_seq = both16n(124, "volume_sequence_number");
    let block_size = both16n(128, "logical_block_size");
    if !matches!(block_size, 512 | 1024 | 2048) {
        return Err(VdError::BlockSize { found: block_size });
    }
    if volume_space_size == 0 {
        return Err(VdError::VolumeSpaceZero);
    }
    let root = parse_record(&b[156..190]).map_err(VdError::Root)?;
    if !root.is_dir() {
        return Err(VdError::RootNotDirectory);
    }
    if root.extent == 0 {
        return Err(VdError::RootExtentZero);
    }
    for f in &root.endian_mismatch {
        notes.push(VdNote::BothEndian { field: f });
    }
    if root.ident != [0] {
        notes.push(VdNote::RootIdentifier {
            found: root.ident.first().copied().unwrap_or(0),
        });
    }
    let version = b[6];
    let file_structure_version = b[881];
    let enhanced = kind == DescriptorType::Supplementary && version == 2;
    if !(version == 1 || enhanced) {
        notes.push(VdNote::Version { found: version });
    }
    if !(file_structure_version == 1 || (enhanced && file_structure_version == 2)) {
        notes.push(VdNote::FileStructureVersion {
            found: file_structure_version,
        });
    }
    // En una sesión añadida (descriptor más allá del sector 16) el tamaño puede ser relativo al
    // inicio de la sesión, que está como mucho 16 sectores antes del descriptor (libisoburn); las
    // direcciones son absolutas. En la primera sesión el margen es el índice del descriptor.
    let base = sector.saturating_sub(FIRST_DESCRIPTOR) * SECTOR_SIZE as u64 / u64::from(block_size);
    let volume_limit = u64::from(volume_space_size) + base;
    if u64::from(root.extent) >= volume_limit {
        notes.push(VdNote::RootOutsideVolume {
            extent: root.extent,
        });
    }
    let le = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    let be = |at: usize| u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    let (l_path_table, l_path_table_opt) = (le(140), le(144));
    let (m_path_table, m_path_table_opt) = (be(148), be(152));
    for lba in [l_path_table, m_path_table] {
        if u64::from(lba) >= volume_limit {
            notes.push(VdNote::PathTableOutsideVolume { lba });
        }
    }
    let joliet = if kind == DescriptorType::Supplementary {
        let j = joliet_level(&b[88..120], mode);
        if j.is_none() {
            notes.push(VdNote::NotJoliet);
        }
        j
    } else {
        None
    };
    let text = |r: std::ops::Range<usize>| {
        if joliet.is_some() {
            text16(&b[r])
        } else {
            text8(&b[r])
        }
    };
    if joliet.is_none()
        && !b[40..72]
            .iter()
            .all(|&c| is_d_char(c) || c == b' ' || c == 0)
    {
        notes.push(VdNote::VolumeIdCharacters);
    }
    let mut date = |r: std::ops::Range<usize>, field: &'static str| {
        let t = parse_long(&b[r]);
        if t == TimeField::Invalid {
            notes.push(VdNote::InvalidDate { field });
        }
        t
    };
    let created = date(813..830, "creation");
    let modified = date(830..847, "modification");
    let expires = date(847..864, "expiration");
    let effective = date(864..881, "effective");
    Ok(VolumeDescriptor {
        kind,
        sector,
        version,
        volume_flags: if kind == DescriptorType::Supplementary {
            b[7]
        } else {
            0
        },
        joliet_level: joliet,
        enhanced,
        system_id: text(8..40),
        volume_id: text(40..72),
        volume_space_size,
        volume_set_size,
        volume_seq,
        block_size,
        path_table_size,
        l_path_table,
        l_path_table_opt,
        m_path_table,
        m_path_table_opt,
        root,
        volume_set_id: text(190..318),
        publisher_id: text(318..446),
        preparer_id: text(446..574),
        application_id: text(574..702),
        created,
        modified,
        expires,
        effective,
        file_structure_version,
        notes,
    })
}

/// `true` si el descriptor se puede usar en `mode`.
pub fn acceptable(vd: &VolumeDescriptor, mode: ValidationMode) -> Result<(), VdNote> {
    match mode {
        ValidationMode::Tolerant => Ok(()),
        ValidationMode::Strict => match vd.notes.iter().find(|n| n.rejected_in_strict()) {
            Some(n) => Err(*n),
            None => Ok(()),
        },
    }
}

/// Registro de arranque El Torito (tipo 0, ECMA-119 8.2 y El Torito 2.0): bloque del catálogo.
pub fn el_torito_catalog(b: &[u8]) -> Option<u32> {
    const ID: &[u8] = b"EL TORITO SPECIFICATION";
    if b.len() < SECTOR_SIZE || b[0] != 0 || &b[1..6] != STANDARD_ID {
        return None;
    }
    let sys = &b[7..39];
    if !sys.starts_with(ID) || !sys[ID.len()..].iter().all(|&c| c == 0) {
        return None;
    }
    Some(u32::from_le_bytes([b[71], b[72], b[73], b[74]]))
}

/// Identificadores de la secuencia de reconocimiento de ECMA-167 (puente UDF).
pub fn is_udf_marker(b: &[u8]) -> bool {
    b.len() >= 6
        && b[0] == 0
        && matches!(
            &b[1..6],
            b"BEA01" | b"NSR02" | b"NSR03" | b"TEA01" | b"BOOT2" | b"CDW02"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dir::{encode_record, flags};

    pub(crate) fn pvd() -> Vec<u8> {
        let mut b = vec![0u8; SECTOR_SIZE];
        b[0] = 1;
        b[1..6].copy_from_slice(STANDARD_ID);
        b[6] = 1;
        b[40..48].copy_from_slice(b"VOLUMEN1");
        b[48..72].fill(b' ');
        let put32 = |b: &mut [u8], at: usize, v: u32| {
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
            b[at + 4..at + 8].copy_from_slice(&v.to_be_bytes());
        };
        let put16 = |b: &mut [u8], at: usize, v: u16| {
            b[at..at + 2].copy_from_slice(&v.to_le_bytes());
            b[at + 2..at + 4].copy_from_slice(&v.to_be_bytes());
        };
        put32(&mut b, 80, 100);
        put16(&mut b, 120, 1);
        put16(&mut b, 124, 1);
        put16(&mut b, 128, 2048);
        put32(&mut b, 132, 10);
        b[140..144].copy_from_slice(&19u32.to_le_bytes());
        b[148..152].copy_from_slice(&20u32.to_be_bytes());
        b[156..190].copy_from_slice(&encode_record(
            22,
            2048,
            flags::DIRECTORY,
            &[0],
            &[],
            [0; 7],
        ));
        b[813..830].copy_from_slice(b"2024051712000000\x04");
        b[881] = 1;
        b
    }

    #[test]
    fn primary_and_joliet_descriptors() {
        let b = pvd();
        let vd = parse_volume_descriptor(16, &b, ValidationMode::Strict).unwrap();
        assert_eq!(vd.volume_id, "VOLUMEN1");
        assert_eq!((vd.volume_space_size, vd.block_size), (100, 2048));
        assert_eq!(vd.root.extent, 22);
        assert!(vd.notes.is_empty(), "{:?}", vd.notes);
        assert_eq!(vd.created.valid().unwrap().year, 2024);
        assert_eq!(vd.volume_bytes(), 204_800);
        // Joliet: tipo 2 con %/E.
        let mut j = b.clone();
        j[0] = 2;
        j[88..91].copy_from_slice(b"%/E");
        j[40..72].fill(0);
        j[40..44].copy_from_slice(&[0, b'J', 0, b'V']);
        let vd = parse_volume_descriptor(17, &j, ValidationMode::Strict).unwrap();
        assert_eq!(vd.joliet_level, Some(3));
        assert_eq!(vd.volume_id, "JV");
        // Escape desplazada: solo en tolerante.
        j[88..91].fill(0);
        j[95..98].copy_from_slice(b"%/@");
        let s = parse_volume_descriptor(17, &j, ValidationMode::Strict).unwrap();
        assert_eq!(s.joliet_level, None);
        assert!(s.notes.contains(&VdNote::NotJoliet));
        let t = parse_volume_descriptor(17, &j, ValidationMode::Tolerant).unwrap();
        assert_eq!(t.joliet_level, Some(1));
    }

    #[test]
    fn strict_rejects_what_tolerant_reports() {
        let mut b = pvd();
        b[87] ^= 1; // mitad big endian del tamaño del volumen
        b[6] = 3;
        let vd = parse_volume_descriptor(16, &b, ValidationMode::Tolerant).unwrap();
        assert!(vd.notes.contains(&VdNote::BothEndian {
            field: "volume_space_size"
        }));
        assert!(vd.notes.contains(&VdNote::Version { found: 3 }));
        assert!(acceptable(&vd, ValidationMode::Strict).is_err());
        assert!(acceptable(&vd, ValidationMode::Tolerant).is_ok());
        // Siempre rechazado.
        let mut b = pvd();
        b[128..132].copy_from_slice(&[0, 3, 3, 0]);
        assert_eq!(
            parse_volume_descriptor(16, &b, ValidationMode::Tolerant),
            Err(VdError::BlockSize { found: 768 })
        );
        let mut b = pvd();
        b[1] = b'X';
        assert_eq!(
            parse_volume_descriptor(16, &b, ValidationMode::Tolerant),
            Err(VdError::NotIso)
        );
        let mut b = pvd();
        b[156 + 25] = 0;
        assert_eq!(
            parse_volume_descriptor(16, &b, ValidationMode::Tolerant),
            Err(VdError::RootNotDirectory)
        );
        let mut b = pvd();
        b[80..88].fill(0);
        assert_eq!(
            parse_volume_descriptor(16, &b, ValidationMode::Tolerant),
            Err(VdError::VolumeSpaceZero)
        );
        let mut b = pvd();
        b[156] = 2;
        assert!(matches!(
            parse_volume_descriptor(16, &b, ValidationMode::Tolerant),
            Err(VdError::Root(_))
        ));
        let mut b = pvd();
        b[0] = 0;
        assert_eq!(
            parse_volume_descriptor(16, &b, ValidationMode::Tolerant),
            Err(VdError::WrongType { found: 0 })
        );
        // Informativo: caracteres del identificador y fechas.
        let mut b = pvd();
        b[40] = b'v';
        b[813] = b'X';
        let vd = parse_volume_descriptor(16, &b, ValidationMode::Strict).unwrap();
        assert!(acceptable(&vd, ValidationMode::Strict).is_ok());
        assert_eq!(vd.notes.len(), 2);
    }

    #[test]
    fn boot_record_and_udf_markers() {
        let mut b = vec![0u8; SECTOR_SIZE];
        b[1..6].copy_from_slice(STANDARD_ID);
        b[6] = 1;
        b[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
        b[71..75].copy_from_slice(&33u32.to_le_bytes());
        assert_eq!(el_torito_catalog(&b), Some(33));
        b[30] = b'X';
        assert_eq!(el_torito_catalog(&b), None);
        assert!(is_udf_marker(b"\0BEA01\x01"));
        assert!(!is_udf_marker(b"\0CD001\x01"));
    }
}
