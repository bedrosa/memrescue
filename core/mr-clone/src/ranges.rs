//! Lista de rangos no copiados (ilegibles, sin recortar, sin raspar y no intentados), CL-09.
//!
//! Texto UTF-8 con líneas CRLF: comentarios `#` con el origen y el tamaño de sector, una cabecera
//! y una línea por tramo del mapa que no está copiado (`docs/formatos/clonado.md`). Sirve para
//! situar los ficheros afectados y como entrada de otras herramientas.

use std::fmt::Write as _;

use crate::log::CloneLog;
use crate::map::Status;

/// Cabecera de columnas.
pub const HEADER: &str = "lba;sectores;desplazamiento;bytes;estado;lba_origen";

/// Texto de la lista de rangos no copiados del registro `log`.
pub fn render(log: &CloneLog) -> String {
    let mut o = String::new();
    let g = log.geometry;
    let base = log.source.range.map_or(0, |r| r.0);
    let clean = |s: &str| s.replace(['\r', '\n'], " ");
    let _ = write!(
        o,
        "# MemRescue: rangos no copiados del clonado {}\r\n# origen: {}\r\n# tamano: {} bytes; \
         tamano_sector: {}; lba_origen = lba + {base}\r\n# copiado: {} bytes; ilegible: {}; \
         sin_recortar: {}; sin_raspar: {}; no_intentado: {}\r\n{HEADER}\r\n",
        log.id,
        clean(&log.source.path),
        g.size,
        g.sector_size,
        g.bytes(&log.map, Status::Finished),
        g.bytes(&log.map, Status::Bad),
        g.bytes(&log.map, Status::NonTrimmed),
        g.bytes(&log.map, Status::NonScraped),
        g.bytes(&log.map, Status::NonTried),
    );
    for (s, e, st) in log.map.runs().filter(|r| r.2 != Status::Finished) {
        let (off, len) = g.span(s, e);
        let _ = write!(
            o,
            "{s};{};{off};{len};{};{}\r\n",
            e - s,
            st.code(),
            base + s
        );
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::tests::sample;

    #[test]
    fn lists_every_run_that_is_not_copied() {
        let t = render(&sample());
        let rows: Vec<&str> = t
            .split("\r\n")
            .skip_while(|l| *l != HEADER)
            .skip(1)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            rows,
            vec![
                "3;1;1536;512;ilegible;2051",
                "4;2;2048;1024;sin_recortar;2052",
                "6;4;3072;2048;no_intentado;2054",
            ]
        );
        assert!(t.contains("# origen: C:\\imágenes\\100% disco raro.img\r\n"));
    }
}
