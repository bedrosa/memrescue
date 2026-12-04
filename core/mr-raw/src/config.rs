//! Lector del subconjunto de TOML que usan los ficheros de firmas (`docs/formatos/raw.md`).
//!
//! Admite exactamente lo que necesita el esquema de firmas, sin dependencias externas:
//! - comentarios `#` (fuera de las cadenas) y líneas vacías;
//! - tablas `[[tipo]]`, `[[tipo.cabecera]]`, `[tipo.pie]` y `[tipo.campo_tamano]` (cualquier
//!   ruta de nombres `[a-z0-9_]` separados por puntos);
//! - pares `clave = valor` con valores: cadena básica `"..."` (escapes `\"`, `\\`, `\n`, `\t`),
//!   cadena literal `'...'`, entero decimal (con `_`) o hexadecimal `0x`, `true`/`false` y
//!   matrices de una línea `[v, v, ...]` de esos valores.
//!
//! Cada tabla y cada valor conservan su línea para los errores.

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("línea {line}: {msg}")]
pub struct SyntaxError {
    pub line: usize,
    pub msg: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Int(i128),
    Bool(bool),
    Array(Vec<Value>),
}

impl Value {
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Str(_) => "cadena",
            Value::Int(_) => "entero",
            Value::Bool(_) => "booleano",
            Value::Array(_) => "matriz",
        }
    }
}

/// Tabla leída: su ruta (`["tipo", "cabecera"]`), si es de matriz (`[[...]]`), la línea de su
/// cabecera y sus pares en orden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub path: Vec<String>,
    pub array: bool,
    pub line: usize,
    pub entries: Vec<(String, Value, usize)>,
}

/// Documento: lista de tablas en orden (la primera, implícita y sin ruta, recoge los pares
/// anteriores a cualquier cabecera) y errores de sintaxis por línea. Una línea con error se
/// ignora; el resto se sigue leyendo, para que el llamador decida qué descartar.
#[derive(Debug, Clone, Default)]
pub struct Document {
    pub tables: Vec<Table>,
    pub errors: Vec<SyntaxError>,
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'
}

/// Quita un comentario `#` que no esté dentro de una cadena.
fn strip_comment(line: &str) -> &str {
    let mut in_basic = false;
    let mut in_lit = false;
    let mut esc = false;
    for (i, c) in line.char_indices() {
        if in_basic {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_basic = false;
            }
            continue;
        }
        if in_lit {
            if c == '\'' {
                in_lit = false;
            }
            continue;
        }
        match c {
            '"' => in_basic = true,
            '\'' => in_lit = true,
            '#' => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Lee un valor al principio de `s`; devuelve el valor y el resto.
fn parse_value(s: &str) -> Result<(Value, &str), String> {
    let s = s.trim_start();
    let mut chars = s.char_indices();
    match chars.next() {
        None => Err("falta el valor".into()),
        Some((_, '"')) => {
            let mut out = String::new();
            let mut esc = false;
            for (i, c) in chars {
                if esc {
                    match c {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        other => return Err(format!("escape no admitido \\{other}")),
                    }
                    esc = false;
                } else if c == '\\' {
                    esc = true;
                } else if c == '"' {
                    return Ok((Value::Str(out), &s[i + 1..]));
                } else {
                    out.push(c);
                }
            }
            Err("cadena sin cerrar".into())
        }
        Some((_, '\'')) => match s[1..].find('\'') {
            Some(end) => Ok((Value::Str(s[1..1 + end].to_string()), &s[2 + end..])),
            None => Err("cadena literal sin cerrar".into()),
        },
        Some((_, '[')) => {
            let mut items = Vec::new();
            let mut rest = s[1..].trim_start();
            if let Some(r) = rest.strip_prefix(']') {
                return Ok((Value::Array(items), r));
            }
            loop {
                let (v, r) = parse_value(rest)?;
                if matches!(v, Value::Array(_)) {
                    return Err("no se admiten matrices anidadas".into());
                }
                items.push(v);
                let r = r.trim_start();
                if let Some(r) = r.strip_prefix(',') {
                    rest = r.trim_start();
                    if let Some(r) = rest.strip_prefix(']') {
                        return Ok((Value::Array(items), r));
                    }
                } else if let Some(r) = r.strip_prefix(']') {
                    return Ok((Value::Array(items), r));
                } else {
                    return Err("matriz sin cerrar (se espera «,» o «]»)".into());
                }
            }
        }
        Some(_) => {
            let end = s
                .find(|c: char| c == ',' || c == ']' || c.is_whitespace())
                .unwrap_or(s.len());
            let tok = &s[..end];
            let v = match tok {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => {
                    let neg = tok.starts_with('-');
                    let body = tok.trim_start_matches(['-', '+']);
                    let n = if let Some(h) = body.strip_prefix("0x") {
                        i128::from_str_radix(&h.replace('_', ""), 16)
                    } else if !body.is_empty()
                        && body.bytes().all(|b| b.is_ascii_digit() || b == b'_')
                        && !body.starts_with('_')
                    {
                        body.replace('_', "").parse::<i128>()
                    } else {
                        return Err(format!("valor no reconocido «{tok}»"));
                    }
                    .map_err(|_| format!("entero no válido «{tok}»"))?;
                    Value::Int(if neg { -n } else { n })
                }
            };
            Ok((v, &s[end..]))
        }
    }
}

/// Lee un documento completo.
pub fn parse(text: &str) -> Document {
    let mut doc = Document {
        tables: vec![Table {
            path: Vec::new(),
            array: false,
            line: 0,
            entries: Vec::new(),
        }],
        errors: Vec::new(),
    };
    for (n, raw) in text.lines().enumerate() {
        let line = n + 1;
        let l = strip_comment(raw).trim();
        if l.is_empty() {
            continue;
        }
        let err = |msg: String| SyntaxError { line, msg };
        if l.starts_with('[') {
            let (array, inner) = if let Some(x) = l.strip_prefix("[[") {
                (true, x.strip_suffix("]]"))
            } else {
                (false, l.strip_prefix('[').and_then(|x| x.strip_suffix(']')))
            };
            let Some(inner) = inner else {
                doc.errors.push(err("cabecera de tabla sin cerrar".into()));
                continue;
            };
            let path: Vec<String> = inner.split('.').map(|p| p.trim().to_string()).collect();
            if path
                .iter()
                .any(|p| p.is_empty() || !p.chars().all(is_key_char))
            {
                doc.errors
                    .push(err(format!("nombre de tabla no válido «{inner}»")));
                continue;
            }
            doc.tables.push(Table {
                path,
                array,
                line,
                entries: Vec::new(),
            });
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            doc.errors.push(err(
                "se esperaba «clave = valor» o una cabecera de tabla".into()
            ));
            continue;
        };
        let key = k.trim();
        if key.is_empty() || !key.chars().all(is_key_char) {
            doc.errors.push(err(format!("clave no válida «{key}»")));
            continue;
        }
        match parse_value(v) {
            Ok((val, rest)) if rest.trim().is_empty() => {
                let t = doc.tables.last_mut().expect("tabla");
                if t.entries.iter().any(|(k, _, _)| k == key) {
                    doc.errors.push(err(format!("clave repetida «{key}»")));
                } else {
                    t.entries.push((key.to_string(), val, line));
                }
            }
            Ok((_, rest)) => doc.errors.push(err(format!(
                "texto sobrante tras el valor: «{}»",
                rest.trim()
            ))),
            Err(m) => doc.errors.push(err(m)),
        }
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_signature_subset() {
        let d = parse(
            r#"
# comentario
[[tipo]]
id = "png"   # fin de línea
extensiones = ["png", 'x#y']
tamano_max = "256 MiB"
contenedor = false
tamano_min = 1_024
  [[tipo.cabecera]]
  patron = '89 "PNG" 0D 0A 1A 0A'
  desplazamiento = [0, 0x10]
"#,
        );
        assert!(d.errors.is_empty(), "{:?}", d.errors);
        assert_eq!(d.tables.len(), 3);
        let t = &d.tables[1];
        assert_eq!(t.path, vec!["tipo"]);
        assert!(t.array);
        assert_eq!(t.line, 3);
        assert_eq!(t.entries[0], ("id".into(), Value::Str("png".into()), 4));
        assert_eq!(
            t.entries[1].1,
            Value::Array(vec![Value::Str("png".into()), Value::Str("x#y".into())])
        );
        assert_eq!(t.entries[3].1, Value::Bool(false));
        assert_eq!(t.entries[4].1, Value::Int(1024));
        let c = &d.tables[2];
        assert_eq!(c.path, vec!["tipo", "cabecera"]);
        assert_eq!(c.entries[0].1, Value::Str(r#"89 "PNG" 0D 0A 1A 0A"#.into()));
        assert_eq!(
            c.entries[1].1,
            Value::Array(vec![Value::Int(0), Value::Int(16)])
        );
    }

    #[test]
    fn errors_carry_their_line_and_do_not_stop_the_rest() {
        let d = parse(
            "[[tipo]]\nid = \"a\nx\nb = 1 2\n[tipo\nC = 1\nok = true\nok = false\nn = 12ab\n",
        );
        let lines: Vec<usize> = d.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, vec![2, 3, 4, 5, 6, 8, 9]);
        assert_eq!(d.tables[1].entries.len(), 1);
    }
}
