//! Nombres de los segmentos de un conjunto EWF-E01 (documentación pública del formato EWF de
//! libewf, «Segment file extensions»): `.E01` … `.E99`, después `.EAA` … `.EZZ`, `.FAA` … y así
//! hasta `.ZZZ` (14 971 segmentos). Se conserva la caja del primer segmento (`.e01` → `.e02`).
//!
//! [`discover`] solo **lista** los segmentos consecutivos que existen en el directorio del primero;
//! nunca abre su contenido (ADR-018: la apertura de un conjunto es una petición explícita).

use mr_io::path_policy::{admit, check_lexical};
use mr_io::{IoError, Result};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Número máximo de segmentos de un conjunto E01 (`.E01` a `.ZZZ`).
pub const MAX_SEGMENTS: u32 = 99 + 22 * 26 * 26;

const FORMAT: &str = "EWF";

/// Extensión (sin punto) del segmento `n` (desde 1), en mayúsculas o minúsculas.
pub fn segment_extension(n: u32, lowercase: bool) -> Option<String> {
    if n == 0 || n > MAX_SEGMENTS {
        return None;
    }
    let ext = if n <= 99 {
        format!("E{n:02}")
    } else {
        let k = n - 100;
        let first = (b'E' + (k / 676) as u8) as char;
        let second = (b'A' + ((k / 26) % 26) as u8) as char;
        let third = (b'A' + (k % 26) as u8) as char;
        format!("{first}{second}{third}")
    };
    Some(if lowercase {
        ext.to_ascii_lowercase()
    } else {
        ext
    })
}

/// Número de segmento de una extensión (`E01` → 1, `EAA` → 100), sin distinguir mayúsculas.
pub fn segment_number(ext: &str) -> Option<u32> {
    let e = ext.to_ascii_uppercase();
    let b = e.as_bytes();
    if b.len() != 3 {
        return None;
    }
    if b[0] == b'E' && b[1].is_ascii_digit() && b[2].is_ascii_digit() {
        let n = u32::from(b[1] - b'0') * 10 + u32::from(b[2] - b'0');
        return (n > 0).then_some(n);
    }
    if (b'E'..=b'Z').contains(&b[0]) && b[1].is_ascii_uppercase() && b[2].is_ascii_uppercase() {
        return Some(
            100 + u32::from(b[0] - b'E') * 676
                + u32::from(b[1] - b'A') * 26
                + u32::from(b[2] - b'A'),
        );
    }
    None
}

/// Nombre (sin directorio) del segmento `n` del conjunto cuyo primer segmento es `first`.
pub fn segment_name(first: &Path, n: u32) -> Option<String> {
    let name = first.file_name()?.to_str()?;
    let (stem, ext) = name.rsplit_once('.')?;
    let lower = ext.chars().next()?.is_ascii_lowercase();
    Some(format!("{stem}.{}", segment_extension(n, lower)?))
}

/// `true` si el nombre de `path` termina en `.E01` (sin distinguir mayúsculas).
pub fn is_first_segment_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.rsplit_once('.'))
        .is_some_and(|(stem, ext)| !stem.is_empty() && ext.eq_ignore_ascii_case("e01"))
}

fn entry_exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(IoError::Io(e)),
    }
}

/// Lista los segmentos de un conjunto E01 a partir del **primero** (`x.E01`): `x.E02`, `x.E03`…
/// del mismo directorio, hasta el primero que falta. Cada uno debe pasar [`admit`] (fichero normal,
/// nunca un dispositivo ni un directorio). No abre ninguno para leer.
pub fn discover(first: &Path) -> Result<Vec<PathBuf>> {
    check_lexical(&first.to_string_lossy())?;
    if !is_first_segment_name(first) {
        return Err(IoError::UnsupportedFeature {
            format: FORMAT,
            detail: format!(
                "«{}» no es el primer segmento de un conjunto E01 (debe terminar en .E01)",
                first.display()
            ),
        });
    }
    let dir = first.parent().unwrap_or(Path::new(""));
    let mut out = Vec::new();
    for n in 1..=MAX_SEGMENTS {
        // `segment_name` no falla: el nombre ya se comprobó y `n` está en el intervalo.
        let Some(name) = segment_name(first, n) else {
            break;
        };
        let path = dir.join(name);
        if !entry_exists(&path)? {
            break;
        }
        admit(&path)?;
        out.push(path);
    }
    if out.is_empty() {
        return Err(IoError::Io(std::io::Error::new(
            ErrorKind::NotFound,
            format!("no existe «{}»", first.display()),
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_sequence() {
        assert_eq!(segment_extension(1, false).unwrap(), "E01");
        assert_eq!(segment_extension(99, false).unwrap(), "E99");
        assert_eq!(segment_extension(100, false).unwrap(), "EAA");
        assert_eq!(segment_extension(101, true).unwrap(), "eab");
        assert_eq!(segment_extension(125, false).unwrap(), "EAZ");
        assert_eq!(segment_extension(126, false).unwrap(), "EBA");
        assert_eq!(segment_extension(775, false).unwrap(), "EZZ");
        assert_eq!(segment_extension(776, false).unwrap(), "FAA");
        assert_eq!(segment_extension(MAX_SEGMENTS, false).unwrap(), "ZZZ");
        assert!(segment_extension(0, false).is_none());
        assert!(segment_extension(MAX_SEGMENTS + 1, false).is_none());
        for n in 1..=MAX_SEGMENTS {
            let e = segment_extension(n, n % 2 == 0).unwrap();
            assert_eq!(segment_number(&e), Some(n), "{e}");
        }
        assert_eq!(segment_number("E00"), None);
        assert_eq!(segment_number("D01"), None);
        assert_eq!(segment_number("E1"), None);
        assert_eq!(segment_number("L01"), None);
    }

    #[test]
    fn names_keep_case_and_stem() {
        let p = Path::new("dir/caso.v1.e01");
        assert!(is_first_segment_name(p));
        assert_eq!(segment_name(p, 2).unwrap(), "caso.v1.e02");
        assert_eq!(segment_name(Path::new("a.E01"), 100).unwrap(), "a.EAA");
        assert!(!is_first_segment_name(Path::new("a.E02")));
        assert!(!is_first_segment_name(Path::new(".E01")));
        assert!(!is_first_segment_name(Path::new("a.001")));
    }

    #[test]
    fn discover_lists_consecutive_segments_only() {
        let dir = tempfile::tempdir().unwrap();
        for e in ["E01", "E02", "E03", "E05"] {
            std::fs::write(dir.path().join(format!("img.{e}")), b"x").unwrap();
        }
        let segs = discover(&dir.path().join("img.E01")).unwrap();
        let names: Vec<_> = segs
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["img.E01", "img.E02", "img.E03"]);
        assert!(matches!(
            discover(&dir.path().join("img.E02")),
            Err(IoError::UnsupportedFeature { .. })
        ));
        assert!(matches!(
            discover(&dir.path().join("otra.E01")),
            Err(IoError::Io(_))
        ));
        std::fs::create_dir(dir.path().join("d.E01")).unwrap();
        assert!(discover(&dir.path().join("d.E01")).is_err());
    }
}
