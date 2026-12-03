//! Configuración del RAID virtual: tipos, validación y fichero TOML versionado (RD-10).
//!
//! Formato en `docs/formatos/raid.md`. La configuración no abre ningún fichero: las rutas de los
//! miembros se guardan tal como las indica el usuario (relativas al directorio del fichero de
//! configuración o absolutas) y las abre quien construye el dispositivo (`mr-api`), con la política
//! de rutas del motor.

use crate::table::RotationTable;
use crate::toml::{self, Entry, Value};
use crate::{Layout, Level, QOrder, RaidError};

/// Identificador del formato del fichero.
pub const CONFIG_FORMAT: &str = "memrescue-raid";
/// Versión del formato que escribe y lee esta implementación.
pub const CONFIG_VERSION: i64 = 1;
/// Máximo de miembros en los niveles con bloques y en RAID-1.
pub const MAX_STRIPED_MEMBERS: usize = 64;
/// Máximo de miembros en JBOD.
pub const MAX_JBOD_MEMBERS: usize = 256;
/// Tamaño máximo de bloque (stripe/chunk).
pub const MAX_CHUNK_BYTES: u64 = 64 * 1024 * 1024;

/// Miembro del array, en su posición (orden de los discos).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberSpec {
    /// Ruta de la imagen; `None` = miembro ausente (NULL).
    pub path: Option<String>,
    /// Inicio de los datos en el miembro, en sectores (desplazamiento).
    pub offset_sectors: u64,
    /// Sectores del miembro que pertenecen al array desde el desplazamiento; `None` = hasta el
    /// final. Si un miembro presente tiene menos sectores, se trata como **truncado**: lo que falta
    /// son borrados (se reconstruye si hay redundancia, si no es ilegible). En JBOD es obligatorio
    /// para un miembro ausente.
    pub size_sectors: Option<u64>,
}

impl MemberSpec {
    /// Miembro presente desde el sector 0 y hasta el final.
    pub fn path(p: impl Into<String>) -> Self {
        Self {
            path: Some(p.into()),
            offset_sectors: 0,
            size_sectors: None,
        }
    }

    /// Miembro ausente (NULL).
    pub fn missing() -> Self {
        Self {
            path: None,
            offset_sectors: 0,
            size_sectors: None,
        }
    }

    pub fn is_missing(&self) -> bool {
        self.path.is_none()
    }
}

/// Parámetros del RAID virtual.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaidConfig {
    pub level: Level,
    /// Disposición de RAID-4/5/6 (obligatoria en esos niveles, ausente en los demás).
    pub layout: Option<Layout>,
    /// Tamaño de bloque en bytes (RAID-0/4/5/6 y personalizada).
    pub chunk_bytes: Option<u64>,
    /// Filas consecutivas que comparten la rotación (RAID-5/6 con paridad rotatoria; 1 = md).
    pub delay: u32,
    /// Convención de los coeficientes de Q (RAID-6 y tablas personalizadas con Q).
    pub q_order: QOrder,
    /// Tamaño de sector lógico de los miembros (`None` = el nativo de cada imagen).
    pub sector_size: Option<u32>,
    /// Tabla personalizada (filas × miembros; dato ≥ 0, −1 P, −2 sin uso, −3 Q).
    pub custom_table: Option<Vec<Vec<i64>>>,
    pub members: Vec<MemberSpec>,
}

impl RaidConfig {
    /// Configuración mínima de un nivel con los valores por defecto (`delay` 1, Q de md).
    pub fn new(level: Level, members: Vec<MemberSpec>) -> Self {
        Self {
            level,
            layout: None,
            chunk_bytes: None,
            delay: 1,
            q_order: QOrder::Md,
            sector_size: None,
            custom_table: None,
            members,
        }
    }

    /// Valida la coherencia de los parámetros (sin abrir los miembros) y compila la tabla de
    /// rotación de los niveles con bloques.
    pub fn validate(&self) -> Result<Option<RotationTable>, RaidError> {
        let bad = |m: String| Err(RaidError::Config(m));
        let n = self.members.len();
        let level = self.level;
        let min = match level {
            Level::Jbod => 1,
            Level::Raid0 | Level::Raid1 | Level::Raid4 | Level::Raid5 | Level::Custom => 2,
            Level::Raid6 => 3,
        };
        let max = if level == Level::Jbod {
            MAX_JBOD_MEMBERS
        } else {
            MAX_STRIPED_MEMBERS
        };
        if n < min || n > max {
            return bad(format!(
                "{} necesita entre {min} y {max} miembros (hay {n})",
                level.name()
            ));
        }
        if self.members.iter().all(MemberSpec::is_missing) {
            return bad("todos los miembros están ausentes (NULL)".into());
        }
        for (i, m) in self.members.iter().enumerate() {
            if let Some(p) = &m.path {
                if p.is_empty() || p.contains('\0') {
                    return bad(format!("la ruta del miembro {} no es válida", i + 1));
                }
            }
            if m.size_sectors == Some(0) {
                return bad(format!("el miembro {} tiene tamaño 0", i + 1));
            }
            if m.is_missing() && level == Level::Jbod && m.size_sectors.is_none() {
                return bad(format!(
                    "en JBOD el miembro ausente {} necesita su tamaño (size_sectors)",
                    i + 1
                ));
            }
        }
        if let Some(s) = self.sector_size {
            mr_io::validate_sector_size(s).map_err(|e| RaidError::Config(e.to_string()))?;
        }
        let uses_layout = matches!(level, Level::Raid4 | Level::Raid5 | Level::Raid6);
        if uses_layout != self.layout.is_some() {
            return bad(if uses_layout {
                format!(
                    "{} necesita la disposición (layout): left-asymmetric, right-asymmetric, \
                     left-symmetric, right-symmetric, parity-first o parity-last",
                    level.name()
                )
            } else {
                format!("{} no usa disposición (layout)", level.name())
            });
        }
        let uses_chunk = !matches!(level, Level::Raid1 | Level::Jbod);
        match (uses_chunk, self.chunk_bytes) {
            (true, None) => {
                return bad(format!(
                    "{} necesita el tamaño de bloque (chunk_bytes)",
                    level.name()
                ))
            }
            (false, Some(_)) => {
                return bad(format!(
                    "{} no usa tamaño de bloque (chunk_bytes)",
                    level.name()
                ))
            }
            (true, Some(c)) if c == 0 || c > MAX_CHUNK_BYTES || !c.is_multiple_of(512) => {
                return bad(format!(
                    "tamaño de bloque {c} no válido: múltiplo de 512 entre 512 y {MAX_CHUNK_BYTES}"
                ))
            }
            _ => {}
        }
        if let (Some(c), Some(s)) = (self.chunk_bytes, self.sector_size) {
            if !c.is_multiple_of(u64::from(s)) {
                return bad(format!(
                    "el tamaño de bloque {c} no es múltiplo del sector ({s})"
                ));
            }
        }
        let rotating = matches!(level, Level::Raid5 | Level::Raid6)
            && !matches!(self.layout, Some(Layout::ParityFirst | Layout::ParityLast));
        if self.delay == 0 || (!rotating && self.delay != 1) {
            return bad(if self.delay == 0 {
                "delay debe ser al menos 1".into()
            } else {
                "delay solo se aplica a RAID-5/6 con paridad rotatoria".into()
            });
        }
        if (level == Level::Custom) != self.custom_table.is_some() {
            return bad(if level == Level::Custom {
                "la rotación personalizada necesita la tabla (custom_table)".into()
            } else {
                "custom_table solo se aplica a la rotación personalizada (level = \"custom\")"
                    .into()
            });
        }
        let table = match level {
            Level::Raid1 | Level::Jbod => None,
            Level::Custom => Some(RotationTable::custom(
                self.custom_table.as_deref().unwrap_or_default(),
                n,
                self.q_order,
            )?),
            _ => Some(RotationTable::standard(
                level,
                // RAID-0 no tiene paridad: la disposición no interviene.
                self.layout.unwrap_or(Layout::ParityLast),
                n,
                self.delay,
                self.q_order,
            )?),
        };
        let has_q = table
            .as_ref()
            .is_some_and(|t| (0..t.rows()).any(|i| t.row(i).contains(&crate::Cell::Q)));
        if !has_q && self.q_order != QOrder::Md {
            return bad("q_order solo se aplica a RAID-6 o a tablas personalizadas con Q".into());
        }
        Ok(table)
    }

    /// Fichero TOML (`docs/formatos/raid.md`). La salida se vuelve a leer igual con
    /// [`RaidConfig::from_toml`].
    pub fn to_toml(&self) -> String {
        let mut o = String::new();
        o.push_str("# RAID virtual de MemRescue (docs/formatos/raid.md)\n");
        o.push_str(&format!("format = {}\n", toml::quote(CONFIG_FORMAT)));
        o.push_str(&format!("version = {CONFIG_VERSION}\n"));
        o.push_str(&format!("level = {}\n", toml::quote(self.level.name())));
        if let Some(l) = self.layout {
            o.push_str(&format!("layout = {}\n", toml::quote(l.name())));
        }
        if let Some(c) = self.chunk_bytes {
            o.push_str(&format!("chunk_bytes = {c}\n"));
        }
        if self.delay != 1 {
            o.push_str(&format!("delay = {}\n", self.delay));
        }
        if self.q_order != QOrder::Md {
            o.push_str(&format!("q_order = {}\n", toml::quote(self.q_order.name())));
        }
        if let Some(s) = self.sector_size {
            o.push_str(&format!("sector_size = {s}\n"));
        }
        if let Some(t) = &self.custom_table {
            o.push_str("custom_table = [\n");
            for row in t {
                let cells: Vec<String> = row.iter().map(i64::to_string).collect();
                o.push_str(&format!("  [{}],\n", cells.join(", ")));
            }
            o.push_str("]\n");
        }
        for m in &self.members {
            o.push_str("\n[[member]]\n");
            match &m.path {
                Some(p) => o.push_str(&format!("path = {}\n", toml::quote(p))),
                None => o.push_str("missing = true\n"),
            }
            if m.offset_sectors != 0 {
                o.push_str(&format!("offset_sectors = {}\n", m.offset_sectors));
            }
            if let Some(s) = m.size_sectors {
                o.push_str(&format!("size_sectors = {s}\n"));
            }
        }
        o
    }

    /// Lee y valida un fichero TOML. Las claves desconocidas, los tipos incorrectos y una versión
    /// o un formato distintos son errores (nunca se ignoran).
    pub fn from_toml(text: &str) -> Result<Self, RaidError> {
        let doc = toml::parse(text).map_err(RaidError::Config)?;
        let cfg = from_document(doc)?;
        cfg.validate()?;
        Ok(cfg)
    }
}

fn from_document(doc: toml::Document) -> Result<RaidConfig, RaidError> {
    let err = |m: String| RaidError::Config(m);
    let mut format = None;
    let mut version = None;
    let mut level = None;
    let mut cfg = RaidConfig::new(Level::Raid0, Vec::new());
    for e in &doc.root {
        match e.key.as_str() {
            "format" => format = Some(string(e)?),
            "version" => version = Some(int(e, i64::MIN, i64::MAX)?),
            "level" => {
                let s = string(e)?;
                level = Some(Level::parse(&s).ok_or_else(|| {
                    err(format!(
                        "línea {}: nivel «{s}» desconocido (raid0, raid1, raid4, raid5, raid6, \
                         jbod, custom)",
                        e.line
                    ))
                })?);
            }
            "layout" => {
                let s = string(e)?;
                cfg.layout = Some(Layout::parse(&s).ok_or_else(|| {
                    err(format!(
                        "línea {}: disposición «{s}» desconocida (left-asymmetric, \
                         right-asymmetric, left-symmetric, right-symmetric, parity-first, \
                         parity-last)",
                        e.line
                    ))
                })?);
            }
            "chunk_bytes" => cfg.chunk_bytes = Some(int(e, 1, i64::MAX)? as u64),
            "delay" => cfg.delay = int(e, 1, i64::from(u32::MAX))? as u32,
            "q_order" => {
                let s = string(e)?;
                cfg.q_order = QOrder::parse(&s).ok_or_else(|| {
                    err(format!(
                        "línea {}: q_order «{s}» desconocido (md, position)",
                        e.line
                    ))
                })?;
            }
            "sector_size" => cfg.sector_size = Some(int(e, 1, i64::from(u32::MAX))? as u32),
            "custom_table" => {
                let Value::Array(rows) = &e.value else {
                    return Err(type_error(e, "array de arrays de enteros"));
                };
                let mut t = Vec::with_capacity(rows.len());
                for r in rows {
                    let Value::Array(cells) = r else {
                        return Err(type_error(e, "array de arrays de enteros"));
                    };
                    let mut row = Vec::with_capacity(cells.len());
                    for c in cells {
                        let Value::Int(v) = c else {
                            return Err(type_error(e, "array de arrays de enteros"));
                        };
                        row.push(*v);
                    }
                    t.push(row);
                }
                cfg.custom_table = Some(t);
            }
            other => {
                return Err(err(format!(
                    "línea {}: clave «{other}» desconocida",
                    e.line
                )))
            }
        }
    }
    match format.as_deref() {
        Some(CONFIG_FORMAT) => {}
        Some(f) => {
            return Err(err(format!(
                "el fichero es de formato «{f}», no «{CONFIG_FORMAT}»"
            )))
        }
        None => return Err(err(format!("falta format = \"{CONFIG_FORMAT}\""))),
    }
    match version {
        Some(CONFIG_VERSION) => {}
        Some(v) => {
            return Err(err(format!(
                "versión {v} del fichero no admitida (esta versión lee la {CONFIG_VERSION})"
            )))
        }
        None => return Err(err("falta version".into())),
    }
    cfg.level = level.ok_or_else(|| err("falta level".into()))?;
    for (name, line, entries) in &doc.tables {
        if name != "member" {
            return Err(err(format!(
                "línea {line}: tabla [[{name}]] desconocida (solo [[member]])"
            )));
        }
        let mut m = MemberSpec::missing();
        let mut missing = None;
        for e in entries {
            match e.key.as_str() {
                "path" => m.path = Some(string(e)?),
                "missing" => {
                    let Value::Bool(b) = e.value else {
                        return Err(type_error(e, "booleano"));
                    };
                    missing = Some(b);
                }
                "offset_sectors" => m.offset_sectors = int(e, 0, i64::MAX)? as u64,
                "size_sectors" => m.size_sectors = Some(int(e, 1, i64::MAX)? as u64),
                other => {
                    return Err(err(format!(
                        "línea {}: clave «{other}» desconocida en [[member]]",
                        e.line
                    )))
                }
            }
        }
        match (&m.path, missing) {
            (Some(_), None | Some(false)) | (None, Some(true)) => {}
            (Some(_), Some(true)) => {
                return Err(err(format!(
                    "línea {line}: un miembro no puede tener path y missing = true"
                )))
            }
            (None, _) => {
                return Err(err(format!(
                    "línea {line}: el miembro necesita path o missing = true"
                )))
            }
        }
        cfg.members.push(m);
    }
    Ok(cfg)
}

fn type_error(e: &Entry, expected: &str) -> RaidError {
    RaidError::Config(format!(
        "línea {}: «{}» debe ser {expected} (es {})",
        e.line,
        e.key,
        e.value.kind()
    ))
}

fn string(e: &Entry) -> Result<String, RaidError> {
    match &e.value {
        Value::Str(s) => Ok(s.clone()),
        _ => Err(type_error(e, "una cadena")),
    }
}

fn int(e: &Entry, min: i64, max: i64) -> Result<i64, RaidError> {
    match e.value {
        Value::Int(v) if (min..=max).contains(&v) => Ok(v),
        Value::Int(v) => Err(RaidError::Config(format!(
            "línea {}: «{}» = {v} fuera de rango ({min}..={max})",
            e.line, e.key
        ))),
        _ => Err(type_error(e, "un entero")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raid5() -> RaidConfig {
        let mut c = RaidConfig::new(
            Level::Raid5,
            vec![
                MemberSpec::path("d0.img"),
                MemberSpec::missing(),
                MemberSpec {
                    path: Some("C:\\x\\\"d2\".vhd".into()),
                    offset_sectors: 2048,
                    size_sectors: Some(100_000),
                },
            ],
        );
        c.layout = Some(Layout::LeftSymmetric);
        c.chunk_bytes = Some(65536);
        c.delay = 4;
        c
    }

    #[test]
    fn round_trip() {
        let mut cfgs = vec![raid5()];
        let mut r6 = raid5();
        r6.level = Level::Raid6;
        r6.members.push(MemberSpec::path("d3"));
        r6.q_order = QOrder::Position;
        r6.sector_size = Some(4096);
        cfgs.push(r6);
        let mut cu = RaidConfig::new(
            Level::Custom,
            vec![
                MemberSpec::path("a"),
                MemberSpec::path("b"),
                MemberSpec::path("c"),
            ],
        );
        cu.chunk_bytes = Some(4096);
        cu.custom_table = Some(vec![vec![0, 1, -1], vec![-1, -2, 2], vec![3, -1, -3]]);
        cfgs.push(cu);
        let mut j = RaidConfig::new(
            Level::Jbod,
            vec![
                MemberSpec::path("a"),
                MemberSpec {
                    size_sectors: Some(8),
                    ..MemberSpec::missing()
                },
            ],
        );
        j.sector_size = Some(512);
        cfgs.push(j);
        cfgs.push(RaidConfig::new(
            Level::Raid1,
            vec![MemberSpec::path("a"), MemberSpec::path("b")],
        ));
        for c in cfgs {
            c.validate().unwrap();
            let text = c.to_toml();
            assert_eq!(RaidConfig::from_toml(&text).unwrap(), c, "{text}");
        }
    }

    #[test]
    fn validation_rejects_incoherent_parameters() {
        let check = |f: &dyn Fn(&mut RaidConfig), what: &str| {
            let mut c = raid5();
            f(&mut c);
            let e = c.validate().expect_err(what).to_string();
            assert!(e.contains(what), "{what}: {e}");
        };
        check(&|c| c.layout = None, "disposición");
        check(&|c| c.chunk_bytes = None, "tamaño de bloque");
        check(&|c| c.chunk_bytes = Some(1000), "no válido");
        check(&|c| c.chunk_bytes = Some(MAX_CHUNK_BYTES * 2), "no válido");
        check(&|c| c.delay = 0, "delay");
        check(&|c| c.layout = Some(Layout::ParityLast), "delay");
        check(&|c| c.q_order = QOrder::Position, "q_order");
        check(&|c| c.sector_size = Some(1000), "sector");
        check(
            &|c| {
                c.sector_size = Some(4096);
                c.chunk_bytes = Some(512 * 3);
            },
            "múltiplo",
        );
        check(&|c| c.members.truncate(1), "miembros");
        check(
            &|c| c.members.iter_mut().for_each(|m| m.path = None),
            "ausentes",
        );
        check(&|c| c.members[0].size_sectors = Some(0), "tamaño 0");
        check(&|c| c.members[0].path = Some(String::new()), "ruta");
        check(
            &|c| c.custom_table = Some(vec![vec![0, 1, -1]]),
            "custom_table",
        );
        check(
            &|c| {
                c.level = Level::Raid4;
                c.delay = 1;
            },
            "parity-last",
        );
        check(
            &|c| {
                c.level = Level::Raid1;
                c.layout = None;
                c.delay = 1;
            },
            "no usa tamaño de bloque",
        );
        check(
            &|c| {
                c.level = Level::Jbod;
                c.layout = None;
                c.chunk_bytes = None;
                c.delay = 1;
            },
            "size_sectors",
        );
        check(
            &|c| {
                c.level = Level::Raid0;
                c.delay = 1;
            },
            "no usa disposición",
        );
    }

    #[test]
    fn files_with_errors_are_rejected_with_their_line() {
        let base = raid5().to_toml();
        for (edit, what) in [
            (base.replace("version = 1", "version = 2"), "versión 2"),
            (
                base.replace("format = \"memrescue-raid\"\n", ""),
                "falta format",
            ),
            (base.replace("memrescue-raid", "otro"), "formato «otro»"),
            (
                base.replace("level = \"raid5\"", "level = \"raid7\""),
                "raid7",
            ),
            (base.replace("left-symmetric", "zigzag"), "zigzag"),
            (
                base.replace("chunk_bytes = 65536", "chunk_bytes = \"64K\""),
                "entero",
            ),
            (base.replace("delay = 4", "delay = 0"), "fuera de rango"),
            (
                base.replace("delay = 4", "retraso = 4"),
                "«retraso» desconocida",
            ),
            (base.replace("missing = true", "missing = 1"), "booleano"),
            (
                base.replace("missing = true", "missing = false"),
                "path o missing",
            ),
            (format!("{base}\n[[disk]]\npath = \"x\"\n"), "[[disk]]"),
            (format!("{base}extra = 1\n"), "desconocida en [[member]]"),
            (
                base.replace("missing = true", "missing = true\npath = \"x\""),
                "path y missing",
            ),
            (
                base.replace("offset_sectors = 2048", "offset_sectors = -1"),
                "fuera de rango",
            ),
        ] {
            let e = RaidConfig::from_toml(&edit).expect_err(what).to_string();
            assert!(e.contains(what), "{what}: {e}");
        }
    }
}
