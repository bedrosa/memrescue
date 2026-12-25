//! Resultados de la búsqueda RAW (INV-02 §7.5, §7.10 y §7.13).

use crate::library::Category;

/// De dónde sale el tamaño de un resultado (§7.5), de más a menos fiable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SizeSource {
    /// Recorrido de la estructura del formato.
    Structure,
    /// Campo de tamaño declarado.
    Field,
    /// Firma de fin.
    Footer,
    /// Hasta el inicio del siguiente resultado con firma fiable.
    NextSignature,
    /// `tamano_max` del tipo, recortado al final del área.
    Maximum,
}

impl SizeSource {
    pub fn name(self) -> &'static str {
        match self {
            SizeSource::Structure => "estructura",
            SizeSource::Field => "campo",
            SizeSource::Footer => "pie",
            SizeSource::NextSignature => "siguiente_firma",
            SizeSource::Maximum => "maximo",
        }
    }
}

/// Marca visible del final (paridad RW-07: «+EOF», «sin EOF», «tamaño estimado»).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EndMark {
    /// El final se verificó (marcador de fin, pie o estructura completa y coherente).
    Verified,
    /// Tamaño exacto por estructura o campo sin marca de fin, o estructura rota: estimado.
    Estimated,
    /// No se encontró el final: siguiente firma o máximo.
    NotFound,
}

impl EndMark {
    pub fn name(self) -> &'static str {
        match self {
            EndMark::Verified => "fin_verificado",
            EndMark::Estimated => "tamano_estimado",
            EndMark::NotFound => "sin_fin",
        }
    }
}

/// Fiabilidad de los datos del resultado (§7.10; mismos nombres que el árbol virtual).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataState {
    /// Final verificado, estructura completa y todos los bytes fiables.
    Integro,
    /// Todos los bytes fiables, pero el final no está verificado.
    IntegroNoVerificable,
    /// Hay bytes no fiables (ilegibles o saltados) dentro del resultado.
    Parcial,
    /// No se pudo determinar (barrido interrumpido antes del final del resultado, o registro de
    /// sectores no fiables desbordado).
    NoDeterminado,
}

impl DataState {
    pub fn name(self) -> &'static str {
        match self {
            DataState::Integro => "integro",
            DataState::IntegroNoVerificable => "integro_no_verificable",
            DataState::Parcial => "parcial",
            DataState::NoDeterminado => "no_determinado",
        }
    }
}

/// Fichero encontrado por firma.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Desplazamiento en bytes desde el inicio del origen barrido.
    pub offset: u64,
    pub length: u64,
    /// Tipo de la biblioteca que lo encontró.
    pub type_id: String,
    /// Extensión final (reclasificada por contenido si procede: docx, xlsx, doc...).
    pub extension: String,
    pub category: Category,
    /// La cabecera que coincidió es fiable (§7.6).
    pub reliable: bool,
    pub size_source: SizeSource,
    pub end_verified: bool,
    pub mark: EndMark,
    /// La estructura se rompe antes del final o el fichero está truncado.
    pub probably_fragmented: bool,
    /// Desplazamiento absoluto donde se rompe la estructura.
    pub broken_at: Option<u64>,
    /// Motivo de la rotura.
    pub broken_reason: Option<String>,
    /// Primer byte no fiable dentro del resultado (absoluto).
    pub unreadable_at: Option<u64>,
    /// El tamaño de la estructura supera `tamano_max` y se recortó.
    pub exceeds_max: bool,
    /// Registrado con la opción `keep_invalid` aunque el validador lo rechazara.
    pub invalid: bool,
    /// El barrido se interrumpió antes de decidir el tamaño definitivo.
    pub interrupted: bool,
    /// Desplazamiento del resultado que lo contiene (incrustados, opción `embedded`).
    pub parent: Option<u64>,
    /// Bytes no fiables dentro de `[offset, offset + length)`.
    pub untrusted_bytes: u64,
    pub data_state: DataState,
    /// Nombre determinista por posición (`raw_<desplazamiento hex de 12 dígitos>.<ext>`).
    pub name: String,
}

impl Finding {
    pub fn end(&self) -> u64 {
        self.offset + self.length
    }

    /// Códigos de anomalía estables (JSON, CLI).
    pub fn anomalies(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.probably_fragmented {
            v.push("probablemente_fragmentado");
        }
        if self.unreadable_at.is_some() {
            v.push("ilegible");
        }
        if self.exceeds_max {
            v.push("excede_maximo");
        }
        if self.invalid {
            v.push("invalido");
        }
        if self.interrupted {
            v.push("barrido_interrumpido");
        }
        v
    }
}

/// Nombre determinista de un resultado (§7.13).
pub fn finding_name(offset: u64, ext: &str, parent: Option<u64>) -> String {
    match parent {
        Some(p) => format!("raw_{offset:012X}_en_raw_{p:012X}.{ext}"),
        None => format!("raw_{offset:012X}.{ext}"),
    }
}
