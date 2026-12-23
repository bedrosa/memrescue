//! Descompresión de extents.
//!
//! - zlib (tipo 1): un flujo zlib por extent (comprobado con el corpus del controlador de Linux);
//!   se infla con `miniz_oxide` (el mismo inflado de VMDK, ADR-017) con el tamaño de salida
//!   acotado. Si la cabecera zlib no es válida se prueba deflate sin envoltorio.
//! - LZO (tipo 2) y zstd (tipo 3): **pendientes** (ADR-039). Sus tramos se informan como
//!   `unsupported` y nunca se presentan como datos.

use crate::items::Compression;

/// Máximo de bytes descomprimidos de un extent (Btrfs no pasa de 128 KiB).
pub const MAX_DECOMPRESSED: usize = 4 << 20;
/// Máximo de bytes comprimidos de un extent que se leen.
pub const MAX_COMPRESSED: u64 = 4 << 20;

/// Por qué no se pudo descomprimir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecompressError {
    /// Algoritmo que este lector no implementa.
    Unsupported,
    /// Datos que no son un flujo válido o que dan otro tamaño.
    Damaged,
    /// Tamaño declarado fuera de los límites.
    TooLarge,
}

/// Descomprime `input` con `alg` y devuelve exactamente `out_len` bytes (si el flujo da menos, el
/// resultado es `Damaged`; si da más, se recorta: Btrfs puede declarar `ram_bytes` mayor que lo
/// que el fichero usa, nunca menor de lo que el flujo contiene).
pub fn decompress(
    alg: Compression,
    input: &[u8],
    out_len: u64,
) -> Result<Vec<u8>, DecompressError> {
    let out_len = usize::try_from(out_len).map_err(|_| DecompressError::TooLarge)?;
    if out_len > MAX_DECOMPRESSED {
        return Err(DecompressError::TooLarge);
    }
    match alg {
        Compression::None => {
            if input.len() < out_len {
                return Err(DecompressError::Damaged);
            }
            Ok(input[..out_len].to_vec())
        }
        Compression::Zlib => {
            use miniz_oxide::inflate::{
                decompress_to_vec_with_limit, decompress_to_vec_zlib_with_limit,
            };
            let mut out = decompress_to_vec_zlib_with_limit(input, MAX_DECOMPRESSED)
                .or_else(|_| decompress_to_vec_with_limit(input, MAX_DECOMPRESSED))
                .map_err(|_| DecompressError::Damaged)?;
            if out.len() < out_len {
                return Err(DecompressError::Damaged);
            }
            out.truncate(out_len);
            Ok(out)
        }
        Compression::Lzo | Compression::Zstd | Compression::Unknown(_) => {
            Err(DecompressError::Unsupported)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zlib_roundtrip_limits_and_pending_algorithms() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        let mut z = miniz_oxide::deflate::compress_to_vec_zlib(&data, 6);
        // Btrfs rellena el último sector con ceros.
        z.resize(z.len().div_ceil(4096) * 4096, 0);
        assert_eq!(
            decompress(Compression::Zlib, &z, data.len() as u64).unwrap(),
            data
        );
        assert_eq!(
            decompress(Compression::Zlib, &z, 100).unwrap(),
            &data[..100]
        );
        assert_eq!(
            decompress(Compression::Zlib, &z, data.len() as u64 + 1).unwrap_err(),
            DecompressError::Damaged
        );
        assert_eq!(
            decompress(Compression::Zlib, &[1, 2, 3, 4], 10).unwrap_err(),
            DecompressError::Damaged
        );
        assert_eq!(
            decompress(Compression::Zstd, &z, 10).unwrap_err(),
            DecompressError::Unsupported
        );
        assert_eq!(
            decompress(Compression::Lzo, &z, 10).unwrap_err(),
            DecompressError::Unsupported
        );
        assert_eq!(
            decompress(Compression::Zlib, &z, 1 << 40).unwrap_err(),
            DecompressError::TooLarge
        );
        let raw = miniz_oxide::deflate::compress_to_vec(&data, 6);
        assert_eq!(
            decompress(Compression::Zlib, &raw, data.len() as u64).unwrap(),
            data
        );
        // Fuzzing: nunca un pánico.
        let mut s = 7u64;
        for _ in 0..500 {
            let mut b = z.clone();
            for _ in 0..4 {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
                let at = (s >> 33) as usize % b.len();
                b[at] ^= (s >> 20) as u8;
            }
            let _ = decompress(Compression::Zlib, &b, data.len() as u64);
        }
    }
}
