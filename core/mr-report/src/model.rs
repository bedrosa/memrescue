//! Registros del diario (versión 1, `docs/formatos/diario-recuperacion.md`) con su validación: cada
//! campo documentado debe estar con su tipo, los códigos deben ser los de la versión y los hashes
//! deben ser coherentes con su ámbito. Los campos que no se conocen se ignoran (la versión admite
//! campos nuevos al final de un objeto).

use crate::json::Value;

/// Estados de los datos de un fichero (`mr_vfs::DataState`, en su orden).
pub const DATA_STATES: [&str; 7] = [
    "integro",
    "integro_no_verificable",
    "parcial",
    "sobrescrito",
    "sin_datos",
    "no_disponible",
    "cifrado",
];

/// Estados de un tramo de bytes (`mr_fs_ntfs::stream::RangeState`, en su orden). Los tres
/// primeros son fiables.
pub const RANGE_STATES: [&str; 8] = [
    "data",
    "sparse",
    "uninitialized",
    "unreadable",
    "unmapped",
    "outside_source",
    "corrupt",
    "possibly_overwritten",
];

/// Número de estados de tramo fiables (los primeros de [`RANGE_STATES`]).
pub const TRUSTED_RANGE_STATES: usize = 3;

/// Acciones de un fichero.
pub const FILE_ACTIONS: [&str; 9] = [
    "escrito",
    "escrito_sustituyendo",
    "omitido_estado",
    "omitido_conflicto",
    "omitido_identico",
    "omitido_directorio",
    "no_soportado",
    "cancelado",
    "error",
];

/// Acciones de un directorio.
pub const DIR_ACTIONS: [&str; 7] = [
    "creado",
    "fusionado",
    "no_creado",
    "omitido_conflicto",
    "omitido_directorio",
    "cancelado",
    "error",
];

/// Categorías (`mr_vfs::Category`).
pub const CATEGORIES: [&str; 6] = [
    "vivo",
    "borrado",
    "huerfano",
    "metadatos",
    "encontrado",
    "raw",
];

/// Decisiones de un conflicto.
pub const CONFLICT_DECISIONS: [&str; 6] = [
    "renombrado",
    "omitido",
    "identico",
    "sustituido",
    "fusionado",
    "omitido_limite",
];

/// Estados finales de la ejecución en la línea `fin`.
pub const RUN_STATES: [&str; 3] = ["completa", "cancelada", "fallida"];

/// Ámbito de los hashes de un flujo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Ningún tramo no fiable: es el hash del contenido.
    Content,
    /// Hay tramos no fiables: identifica el fichero escrito (con relleno), **nunca** es el hash
    /// del original.
    WrittenWithFill,
    /// Sin valores (omitido, cancelado o con error).
    NotComputed,
}

impl Scope {
    pub fn code(self) -> &'static str {
        match self {
            Scope::Content => "contenido",
            Scope::WrittenWithFill => "escrito_con_relleno",
            Scope::NotComputed => "no_calculado",
        }
    }
}

/// Hashes de un flujo o de una parte con su ámbito. Los valores solo existen si el ámbito no es
/// [`Scope::NotComputed`] (en ese caso están los cuatro).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hashes {
    pub scope: Scope,
    /// CRC-32, MD5, SHA-1 y SHA-256 en hexadecimal en minúsculas.
    pub values: Option<[String; 4]>,
}

/// Nombres de los algoritmos en el orden de [`Hashes::values`] (claves del diario).
pub const HASH_KEYS: [&str; 4] = ["crc32", "md5", "sha1", "sha256"];
/// Nombres para mostrar.
pub const HASH_LABELS: [&str; 4] = ["CRC-32", "MD5", "SHA-1", "SHA-256"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorInfo {
    pub class: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub policy: String,
    pub requested: String,
    pub reason: String,
    pub decision: String,
    pub attempts: u64,
}

/// Tramo no fiable de un flujo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    pub offset: u64,
    pub length: u64,
    pub state: String,
    pub filled: bool,
    /// LBA del volumen, LBA del origen y número de sectores (`None` si el tramo no está en disco).
    pub lba: Option<u64>,
    pub lba_source: Option<u64>,
    pub sectors: Option<u64>,
}

/// Extensión en disco de un flujo (#27): bytes `[offset, offset + length)` del flujo en los
/// sectores `lba_source..lba_source + sectors` del origen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub offset: u64,
    pub length: u64,
    pub lba: u64,
    pub lba_source: u64,
    pub sectors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub dest: String,
    pub offset: u64,
    pub length: u64,
    pub hashes: Hashes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    /// `""` = flujo principal.
    pub name: String,
    pub dest: Option<String>,
    pub form: String,
    pub size: u64,
    pub written: u64,
    /// Bytes por estado de tramo (orden de [`RANGE_STATES`]).
    pub by_state: [u64; 8],
    pub untrusted: u64,
    pub filled: u64,
    pub ranges: Vec<Range>,
    pub truncated: bool,
    pub hashes: Hashes,
    pub parts: Vec<Part>,
    pub error: Option<ErrorInfo>,
    /// Extensiones en disco en orden de desplazamiento (`None` en diarios anteriores a #27, sin
    /// el campo `extensiones`).
    pub extents: Option<Vec<Extent>>,
    /// Hay más extensiones que las listadas.
    pub extents_truncated: bool,
}

impl Stream {
    /// Bytes no fiables de los tramos listados que caen en `[offset, offset + length)` del flujo
    /// y sus estados (sin repetir, en orden de aparición).
    pub fn untrusted_in(&self, offset: u64, length: u64) -> (u64, Vec<&str>) {
        let end = offset.saturating_add(length);
        let mut bytes = 0u64;
        let mut states: Vec<&str> = Vec::new();
        for r in &self.ranges {
            let a = r.offset.max(offset);
            let b = r.offset.saturating_add(r.length).min(end);
            if a < b {
                bytes += b - a;
                if !states.contains(&r.state.as_str()) {
                    states.push(&r.state);
                }
            }
        }
        (bytes, states)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

/// Línea `fichero` o `directorio`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Número de línea en el diario (desde 1).
    pub line: u64,
    pub kind: Kind,
    pub node: u64,
    pub virtual_path: String,
    pub name: String,
    pub name_utf16: Option<String>,
    pub name_changed: bool,
    pub name_truncated: bool,
    pub category: String,
    pub deleted: bool,
    pub record: Option<u64>,
    pub sequence: Option<u64>,
    pub size: u64,
    /// Fecha de modificación ISO (o `None`).
    pub modified: Option<String>,
    pub dest: Option<String>,
    pub long_path: bool,
    pub action: String,
    pub conflict: Option<Conflict>,
    pub streams: Vec<Stream>,
    pub error: Option<ErrorInfo>,
    /// Solo ficheros.
    pub initial_state: Option<String>,
    pub state: Option<String>,
    pub mark: Option<String>,
    pub times_applied: bool,
}

/// Línea `cabecera`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Header {
    pub version: u64,
    pub engine: String,
    pub id: String,
    pub started: String,
    pub source_path: String,
    pub source_description: String,
    pub source_size: u64,
    /// Tamaño de sector del origen (0 = desconocido).
    pub sector_size: u64,
    pub volume_lba: Option<u64>,
    pub filesystem: String,
    pub cluster_size: u64,
    pub dest_root: String,
    pub named_streams: bool,
    pub case_sensitive: bool,
    pub max_file_size: Option<u64>,
    pub conflicts: String,
    pub write_states: Vec<String>,
    pub include_reallocated: bool,
    pub fill: String,
    pub alternate_streams: bool,
    pub times: bool,
    pub attributes: bool,
    pub mark_incomplete: bool,
    /// `"auto"`, `"nunca"` o el tamaño de parte.
    pub split: String,
    pub rename_limit: u64,
    pub selection: Vec<(u64, String)>,
    pub filter_categories: Vec<String>,
    pub filter_states: Vec<String>,
    pub filter_deleted_only: bool,
    pub filter_rules: String,
    pub plan_files: u64,
    pub plan_dirs: u64,
    pub plan_bytes: u64,
}

/// Línea `fin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct End {
    pub status: String,
    pub finished: String,
    pub reason: Option<String>,
    /// Totales tal como los da el motor (en su orden), sin `escritos_por_estado`.
    pub totals: Vec<(String, u64)>,
    pub written_by_state: Vec<(String, u64)>,
    pub lines: u64,
    /// SHA-256 de los bytes anteriores (`None` en diarios escritos antes de #27).
    pub digest: Option<String>,
}

// ---------------------------------------------------------------------------------------------

/// Acceso tipado a los campos de un objeto con el contexto para el mensaje de error.
struct F<'a> {
    v: &'a Value,
    ctx: String,
}

type R<T> = Result<T, String>;

impl<'a> F<'a> {
    fn new(v: &'a Value, ctx: impl Into<String>) -> R<Self> {
        let ctx = ctx.into();
        match v {
            Value::Obj(_) => Ok(F { v, ctx }),
            other => Err(format!(
                "{ctx}: se esperaba un objeto, hay {}",
                other.kind()
            )),
        }
    }

    fn any(&self, k: &str) -> R<&'a Value> {
        self.v
            .get(k)
            .ok_or_else(|| format!("{}: falta el campo «{k}»", self.ctx))
    }

    fn bad<T>(&self, k: &str, want: &str, got: &Value) -> R<T> {
        Err(format!(
            "{}: «{k}» debe ser {want}, no {}",
            self.ctx,
            got.kind()
        ))
    }

    fn str(&self, k: &str) -> R<String> {
        match self.any(k)? {
            Value::Str(s) => Ok(s.clone()),
            o => self.bad(k, "una cadena", o),
        }
    }

    fn opt_str(&self, k: &str) -> R<Option<String>> {
        match self.any(k)? {
            Value::Str(s) => Ok(Some(s.clone())),
            Value::Null => Ok(None),
            o => self.bad(k, "una cadena o null", o),
        }
    }

    fn num(&self, k: &str) -> R<u64> {
        match self.any(k)? {
            Value::Num(n) => Ok(*n),
            o => self.bad(k, "un número", o),
        }
    }

    fn opt_num(&self, k: &str) -> R<Option<u64>> {
        match self.any(k)? {
            Value::Num(n) => Ok(Some(*n)),
            Value::Null => Ok(None),
            o => self.bad(k, "un número o null", o),
        }
    }

    fn bool(&self, k: &str) -> R<bool> {
        match self.any(k)? {
            Value::Bool(b) => Ok(*b),
            o => self.bad(k, "un booleano", o),
        }
    }

    fn arr(&self, k: &str) -> R<&'a [Value]> {
        match self.any(k)? {
            Value::Arr(a) => Ok(a),
            o => self.bad(k, "una lista", o),
        }
    }

    fn obj(&self, k: &str) -> R<F<'a>> {
        F::new(self.any(k)?, format!("{}.{k}", self.ctx))
    }

    fn opt_obj(&self, k: &str) -> R<Option<F<'a>>> {
        match self.any(k)? {
            Value::Null => Ok(None),
            v => F::new(v, format!("{}.{k}", self.ctx)).map(Some),
        }
    }

    fn code(&self, k: &str, allowed: &[&str]) -> R<String> {
        let s = self.str(k)?;
        if allowed.contains(&s.as_str()) {
            Ok(s)
        } else {
            Err(format!(
                "{}: «{k}» tiene un código desconocido: «{s}»",
                self.ctx
            ))
        }
    }

    fn strings(&self, k: &str) -> R<Vec<String>> {
        self.arr(k)?
            .iter()
            .map(|v| match v {
                Value::Str(s) => Ok(s.clone()),
                o => self.bad(k, "una lista de cadenas", o),
            })
            .collect()
    }

    /// Pares `(clave, número)` de un objeto (en su orden).
    fn counts(&self) -> R<Vec<(String, u64)>> {
        match self.v {
            Value::Obj(v) => v
                .iter()
                .map(|(k, x)| match x {
                    Value::Num(n) => Ok((k.clone(), *n)),
                    o => self.bad(k, "un número", o),
                })
                .collect(),
            _ => unreachable!("F siempre es un objeto"),
        }
    }
}

/// Tipo de una línea (`tipo`).
pub fn kind_of(v: &Value) -> R<&str> {
    match v.get("tipo") {
        Some(Value::Str(s)) => Ok(s.as_str()),
        Some(o) => Err(format!("«tipo» debe ser una cadena, no {}", o.kind())),
        None => Err("falta el campo «tipo»".into()),
    }
}

pub fn header(v: &Value) -> R<Header> {
    let f = F::new(v, "cabecera")?;
    let o = f.obj("origen")?;
    let d = f.obj("destino")?;
    let op = f.obj("opciones")?;
    let fl = f.obj("filtro")?;
    let pl = f.obj("plan")?;
    let split = match op.any("division")? {
        Value::Str(s) => s.clone(),
        Value::Num(n) => n.to_string(),
        x => return op.bad("division", "una cadena o un número", x),
    };
    let selection = f
        .arr("seleccion")?
        .iter()
        .enumerate()
        .map(|(i, x)| {
            let s = F::new(x, format!("cabecera.seleccion[{i}]"))?;
            Ok((s.num("nodo")?, s.str("ruta")?))
        })
        .collect::<R<Vec<_>>>()?;
    let write_states = op.strings("estados_escritos")?;
    for s in &write_states {
        if !DATA_STATES.contains(&s.as_str()) {
            return Err(format!(
                "cabecera.opciones: estado escrito desconocido «{s}»"
            ));
        }
    }
    // 0 = desconocido (el motor lo escribe así si el llamador no da el origen, p. ej. en pruebas
    // sobre contenido en memoria): los productos que lo necesitan lo indican o lo rechazan.
    let sector_size = o.num("tamano_sector")?;
    Ok(Header {
        version: f.num("version")?,
        engine: f.str("motor")?,
        id: f.str("id")?,
        started: f.str("inicio")?,
        source_path: o.str("ruta")?,
        source_description: o.str("descripcion")?,
        source_size: o.num("tamano")?,
        sector_size,
        volume_lba: o.opt_num("lba_volumen")?,
        filesystem: o.str("sistema_archivos")?,
        cluster_size: o.num("tamano_cluster")?,
        dest_root: d.str("raiz")?,
        named_streams: d.bool("flujos_con_nombre")?,
        case_sensitive: d.bool("distingue_mayusculas")?,
        max_file_size: d.opt_num("tamano_maximo_fichero")?,
        conflicts: op.str("conflictos")?,
        write_states,
        include_reallocated: op.bool("incluir_bytes_reasignados")?,
        fill: op.str("relleno")?,
        alternate_streams: op.bool("flujos_alternativos")?,
        times: op.bool("fechas")?,
        attributes: op.bool("atributos")?,
        mark_incomplete: op.bool("marcar_incompletos")?,
        split,
        rename_limit: op.num("limite_renombrados")?,
        selection,
        filter_categories: fl.strings("categorias")?,
        filter_states: fl.strings("estados")?,
        filter_deleted_only: fl.bool("solo_borrados")?,
        filter_rules: fl.str("reglas")?,
        plan_files: pl.num("ficheros")?,
        plan_dirs: pl.num("directorios")?,
        plan_bytes: pl.num("bytes")?,
    })
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hashes(f: &F<'_>) -> R<Hashes> {
    let scope = match f.str("ambito")?.as_str() {
        "contenido" => Scope::Content,
        "escrito_con_relleno" => Scope::WrittenWithFill,
        "no_calculado" => Scope::NotComputed,
        s => return Err(format!("{}: ámbito de hash desconocido «{s}»", f.ctx)),
    };
    let present = HASH_KEYS.iter().filter(|k| f.v.get(k).is_some()).count();
    if scope == Scope::NotComputed {
        if present != 0 {
            return Err(format!(
                "{}: ámbito «no_calculado» con valores de hash",
                f.ctx
            ));
        }
        return Ok(Hashes {
            scope,
            values: None,
        });
    }
    let lens = [8, 32, 40, 64];
    let mut values: [String; 4] = Default::default();
    for (i, k) in HASH_KEYS.iter().enumerate() {
        let v = f.str(k)?;
        if !is_hex(&v, lens[i]) {
            return Err(format!("{}: «{k}» no es un hash válido", f.ctx));
        }
        values[i] = v;
    }
    Ok(Hashes {
        scope,
        values: Some(values),
    })
}

fn error_info(f: Option<F<'_>>) -> R<Option<ErrorInfo>> {
    f.map(|f| {
        Ok(ErrorInfo {
            class: f.code("clase", &["origen", "destino"])?,
            code: f.str("codigo")?,
            message: f.str("mensaje")?,
        })
    })
    .transpose()
}

fn stream(v: &Value, ctx: String, volume_lba: Option<u64>) -> R<Stream> {
    let f = F::new(v, ctx)?;
    let bs = f.obj("bytes_por_estado")?;
    let mut by_state = [0u64; 8];
    for (i, k) in RANGE_STATES.iter().enumerate() {
        by_state[i] = bs.num(k)?;
    }
    let untrusted = f.num("bytes_no_fiables")?;
    let sum = by_state[TRUSTED_RANGE_STATES..]
        .iter()
        .try_fold(0u64, |a, b| a.checked_add(*b));
    if sum != Some(untrusted) {
        return Err(format!(
            "{}: bytes_no_fiables ({untrusted}) no es la suma de los estados no fiables",
            f.ctx
        ));
    }
    let ranges = f
        .arr("tramos_no_fiables")?
        .iter()
        .enumerate()
        .map(|(i, x)| {
            let r = F::new(x, format!("{}.tramos_no_fiables[{i}]", f.ctx))?;
            let state = r.code("estado", &RANGE_STATES[TRUSTED_RANGE_STATES..])?;
            let lba = r.opt_num("lba")?;
            let lba_source = r.opt_num("lba_origen")?;
            let sectors = r.opt_num("sectores")?;
            match (lba, lba_source, sectors) {
                (Some(l), Some(s), Some(n)) => {
                    if l.checked_add(volume_lba.unwrap_or(0)) != Some(s) {
                        return Err(format!(
                            "{}: lba_origen ({s}) no es lba_volumen + lba ({l})",
                            r.ctx
                        ));
                    }
                    if n == 0 || s.checked_add(n).is_none() {
                        return Err(format!("{}: número de sectores no válido", r.ctx));
                    }
                }
                (None, None, None) => {}
                _ => {
                    return Err(format!(
                        "{}: lba, lba_origen y sectores deben ir juntos",
                        r.ctx
                    ))
                }
            }
            let length = r.num("longitud")?;
            if length == 0 {
                return Err(format!("{}: tramo vacío", r.ctx));
            }
            Ok(Range {
                offset: r.num("desplazamiento")?,
                length,
                state,
                filled: r.bool("relleno")?,
                lba,
                lba_source,
                sectors,
            })
        })
        .collect::<R<Vec<_>>>()?;
    if untrusted == 0 && !ranges.is_empty() {
        return Err(format!("{}: tramos no fiables sin bytes no fiables", f.ctx));
    }
    let h = hashes(&f.obj("hashes")?)?;
    // Regla de #27: un hash con tramos no fiables nunca es el del contenido.
    if h.scope == Scope::Content && untrusted > 0 {
        return Err(format!(
            "{}: hash con ámbito «contenido» en un flujo con {untrusted} bytes no fiables",
            f.ctx
        ));
    }
    let parts = match f.any("partes")? {
        Value::Null => Vec::new(),
        Value::Arr(a) => a
            .iter()
            .enumerate()
            .map(|(i, x)| {
                let p = F::new(x, format!("{}.partes[{i}]", f.ctx))?;
                let ph = hashes(&p.obj("hashes")?)?;
                if ph.scope != h.scope && h.scope != Scope::NotComputed {
                    return Err(format!(
                        "{}: el ámbito de la parte no es el del conjunto",
                        p.ctx
                    ));
                }
                Ok(Part {
                    dest: p.str("destino")?,
                    offset: p.num("desplazamiento")?,
                    length: p.num("longitud")?,
                    hashes: ph,
                })
            })
            .collect::<R<Vec<_>>>()?,
        o => return f.bad("partes", "una lista o null", o),
    };
    let size = f.num("tamano")?;
    let (extents, extents_truncated) = match f.v.get("extensiones") {
        None => (None, false),
        Some(_) => (
            Some(extents(&f, size, volume_lba)?),
            f.bool("extensiones_truncadas")?,
        ),
    };
    Ok(Stream {
        name: f.str("nombre")?,
        dest: f.opt_str("destino")?,
        form: f.code(
            "forma",
            &["principal", "partes", "flujo", "fichero_hermano"],
        )?,
        size,
        written: f.num("bytes_escritos")?,
        by_state,
        untrusted,
        filled: f.num("bytes_relleno")?,
        ranges,
        truncated: f.bool("tramos_truncados")?,
        hashes: h,
        parts,
        error: error_info(f.opt_obj("error")?)?,
        extents,
        extents_truncated,
    })
}

/// `extensiones` de un flujo: dentro del flujo, en orden y sin solaparse, con la LBA del origen
/// coherente con la del volumen.
fn extents(f: &F<'_>, size: u64, volume_lba: Option<u64>) -> R<Vec<Extent>> {
    let mut next = 0u64;
    f.arr("extensiones")?
        .iter()
        .enumerate()
        .map(|(i, x)| {
            let e = F::new(x, format!("{}.extensiones[{i}]", f.ctx))?;
            let x = Extent {
                offset: e.num("desplazamiento")?,
                length: e.num("longitud")?,
                lba: e.num("lba")?,
                lba_source: e.num("lba_origen")?,
                sectors: e.num("sectores")?,
            };
            if x.length == 0 || x.sectors == 0 {
                return Err(format!("{}: extensión vacía", e.ctx));
            }
            let end = x.offset.checked_add(x.length);
            if x.offset < next || end.is_none_or(|v| v > size) {
                return Err(format!(
                    "{}: extensión fuera del flujo o desordenada",
                    e.ctx
                ));
            }
            if x.lba.checked_add(volume_lba.unwrap_or(0)) != Some(x.lba_source)
                || x.lba_source.checked_add(x.sectors).is_none()
            {
                return Err(format!(
                    "{}: lba_origen no es lba_volumen + lba o se sale del rango",
                    e.ctx
                ));
            }
            next = end.unwrap_or(u64::MAX);
            Ok(x)
        })
        .collect()
}

/// Línea `fichero` o `directorio` (`line`: su número; `volume_lba`: de la cabecera).
pub fn entry(v: &Value, line: u64, volume_lba: Option<u64>) -> R<Entry> {
    let kind = match kind_of(v)? {
        "fichero" => Kind::File,
        "directorio" => Kind::Dir,
        k => return Err(format!("tipo de línea inesperado «{k}»")),
    };
    let ctx = if kind == Kind::File {
        "fichero"
    } else {
        "directorio"
    };
    let f = F::new(v, ctx)?;
    let action = f.code(
        "accion",
        if kind == Kind::File {
            &FILE_ACTIONS
        } else {
            &DIR_ACTIONS
        },
    )?;
    let conflict = f
        .opt_obj("conflicto")?
        .map(|c| {
            Ok::<_, String>(Conflict {
                policy: c.str("politica")?,
                requested: c.str("nombre_pedido")?,
                reason: c.code("motivo", &["existe_en_destino", "misma_recuperacion"])?,
                decision: c.code("decision", &CONFLICT_DECISIONS)?,
                attempts: c.num("intentos")?,
            })
        })
        .transpose()?;
    let streams = f
        .arr("flujos")?
        .iter()
        .enumerate()
        .map(|(i, x)| stream(x, format!("{ctx}.flujos[{i}]"), volume_lba))
        .collect::<R<Vec<_>>>()?;
    let times = f.obj("tiempos")?;
    let (initial_state, state, mark, times_applied) = if kind == Kind::File {
        let st = f.code("estado", &DATA_STATES)?;
        // Un fichero cuyo flujo principal tiene hash de contenido debe ser íntegro (o íntegro no
        // verificable): un estado rebajado con hash de contenido indicaría un diario retocado.
        if let Some(m) = streams.iter().find(|s| s.name.is_empty()) {
            if m.hashes.scope == Scope::Content
                && !matches!(st.as_str(), "integro" | "integro_no_verificable")
            {
                return Err(format!(
                    "fichero: hash con ámbito «contenido» en un fichero en estado «{st}»"
                ));
            }
        }
        (
            Some(f.code("estado_inicial", &DATA_STATES)?),
            Some(st),
            f.opt_str("marca_incompleto")?,
            f.bool("fechas_aplicadas")?,
        )
    } else {
        (None, None, None, false)
    };
    Ok(Entry {
        line,
        kind,
        node: f.num("nodo")?,
        virtual_path: f.str("ruta_virtual")?,
        name: f.str("nombre")?,
        name_utf16: f.opt_str("nombre_utf16")?,
        name_changed: f.bool("nombre_cambiado")?,
        name_truncated: f.bool("nombre_recortado")?,
        category: f.code("categoria", &CATEGORIES)?,
        deleted: f.bool("borrado")?,
        record: f.opt_num("registro")?,
        sequence: f.opt_num("secuencia")?,
        size: f.num("tamano")?,
        modified: times.opt_str("modificacion")?,
        dest: f.opt_str("destino")?,
        long_path: f.bool("ruta_larga")?,
        action,
        conflict,
        streams,
        error: error_info(f.opt_obj("error")?)?,
        initial_state,
        state,
        mark,
        times_applied,
    })
}

pub fn end(v: &Value) -> R<End> {
    let f = F::new(v, "fin")?;
    let t = f.obj("totales")?;
    let by_state = t.obj("escritos_por_estado")?.counts()?;
    let totals = match t.v {
        Value::Obj(v) => v
            .iter()
            .filter(|(k, _)| k != "escritos_por_estado")
            .map(|(k, x)| match x {
                Value::Num(n) => Ok((k.clone(), *n)),
                o => t.bad(k, "un número", o),
            })
            .collect::<R<Vec<_>>>()?,
        _ => unreachable!("F siempre es un objeto"),
    };
    let digest = match f.v.get("resumen_sha256") {
        None => None,
        Some(Value::Str(s)) if is_hex(s, 64) => Some(s.clone()),
        Some(_) => return Err("fin: «resumen_sha256» no es un SHA-256".into()),
    };
    Ok(End {
        status: f.code("estado", &RUN_STATES)?,
        finished: f.str("fin")?,
        reason: f.opt_str("motivo")?,
        totals,
        written_by_state: by_state,
        lines: f.num("lineas")?,
        digest,
    })
}
