//! Plantillas de estructura: lenguaje propio (`docs/formatos/plantillas-hex.md`), plantillas
//! integradas e intérprete.
//!
//! Diseño propio (ADR-001, ADR-042): declarativo, sin bucles ni recursión ilimitados, sin acceso a
//! ficheros ni a otros sectores; todo lo que lee está en el búfer que se le entrega.

mod ast;
pub mod decode;
mod error;
mod lexer;
mod parser;

pub use decode::{Decoded, FixupStatus, Issue, IssueKind, Limits, Node, NodeKind, Value};
pub use error::{ErrorKind, TemplateError};
pub use parser::{
    MAX_BLOCK_DEPTH, MAX_DECLARATIONS, MAX_ENUM_ITEMS, MAX_EXPR_DEPTH, MAX_STATEMENTS,
};

use crate::validity::Validity;

/// Tamaño máximo del texto de una plantilla.
pub const MAX_TEMPLATE_BYTES: usize = 1024 * 1024;
/// Tamaño máximo del búfer que se decodifica.
pub const MAX_DECODE_BYTES: usize = 16 * 1024 * 1024;

/// Plantilla ya analizada y lista para aplicar.
#[derive(Debug, Clone)]
pub struct Template {
    ast: ast::Ast,
}

impl Template {
    /// Analiza el texto de una plantilla. Los errores llevan línea y columna.
    pub fn parse(text: &str) -> Result<Self, TemplateError> {
        if text.len() > MAX_TEMPLATE_BYTES {
            return Err(TemplateError {
                line: 1,
                column: 1,
                kind: ErrorKind::TooLarge(text.len()),
            });
        }
        let toks = lexer::tokenize(text)?;
        Ok(Self {
            ast: parser::parse(toks)?,
        })
    }

    /// Nombre de la estructura principal.
    pub fn root_name(&self) -> &str {
        &self.ast.structs[self.ast.root].name
    }

    /// Título: descripción de la estructura principal o, si no tiene, su nombre.
    pub fn title(&self) -> &str {
        let r = &self.ast.structs[self.ast.root];
        r.label.as_deref().unwrap_or(&r.name)
    }

    /// Bytes que se leen por defecto (`length`), si la plantilla lo indica.
    pub fn default_length(&self) -> Option<u64> {
        self.ast.length
    }

    /// `true` si la plantilla aplica la secuencia de actualización de NTFS (`fixups ntfs`).
    pub fn uses_ntfs_fixups(&self) -> bool {
        self.ast.fixups.is_some()
    }

    /// Aplica la plantilla a `buf` con los límites por defecto. `trust` indica los bytes no
    /// fiables (sectores ilegibles o saltados): nunca se interpretan.
    pub fn decode(&self, buf: &[u8], trust: &Validity) -> Decoded {
        self.decode_with(buf, trust, Limits::default())
    }

    /// Como [`Template::decode`] con límites propios.
    pub fn decode_with(&self, buf: &[u8], trust: &Validity, limits: Limits) -> Decoded {
        decode::decode(&self.ast, buf, trust, limits)
    }
}

/// Plantilla integrada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Builtin {
    /// Identificador estable (CLI, ABI).
    pub id: &'static str,
    /// Qué decodifica.
    pub description: &'static str,
    /// Texto de la plantilla (en `core/mr-hex/plantillas/`).
    pub source: &'static str,
}

/// Plantillas integradas, en orden de presentación.
pub const BUILTINS: [Builtin; 10] = [
    Builtin {
        id: "mbr",
        description: "MBR: código, firma de disco, 4 entradas de partición y firma 55 AA",
        source: include_str!("../../plantillas/mbr.mrt"),
    },
    Builtin {
        id: "ebr",
        description: "EBR: partición lógica y enlace al siguiente EBR",
        source: include_str!("../../plantillas/ebr.mrt"),
    },
    Builtin {
        id: "gpt_header",
        description: "Cabecera GPT (UEFI)",
        source: include_str!("../../plantillas/gpt_header.mrt"),
    },
    Builtin {
        id: "gpt_entries",
        description: "Entradas GPT de 128 bytes",
        source: include_str!("../../plantillas/gpt_entries.mrt"),
    },
    Builtin {
        id: "ntfs_boot",
        description: "Sector de arranque NTFS",
        source: include_str!("../../plantillas/ntfs_boot.mrt"),
    },
    Builtin {
        id: "fat_boot",
        description: "Sector de arranque FAT12/16/32",
        source: include_str!("../../plantillas/fat_boot.mrt"),
    },
    Builtin {
        id: "exfat_boot",
        description: "Sector de arranque exFAT",
        source: include_str!("../../plantillas/exfat_boot.mrt"),
    },
    Builtin {
        id: "ntfs_file",
        description: "Registro FILE de la MFT con sus atributos",
        source: include_str!("../../plantillas/ntfs_file.mrt"),
    },
    Builtin {
        id: "ntfs_indx",
        description: "Nodo de índice INDX con sus entradas",
        source: include_str!("../../plantillas/ntfs_indx.mrt"),
    },
    Builtin {
        id: "fat_dir",
        description: "Entradas de directorio FAT (8.3 y nombres largos)",
        source: include_str!("../../plantillas/fat_dir.mrt"),
    },
];

/// Plantilla integrada por su identificador.
pub fn builtin(id: &str) -> Option<Template> {
    let b = BUILTINS.iter().find(|b| b.id == id)?;
    // Las integradas se analizan en las pruebas: nunca fallan.
    Template::parse(b.source).ok()
}

#[cfg(test)]
pub(crate) mod tests;
