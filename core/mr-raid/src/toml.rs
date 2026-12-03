//! Lector estricto de un **subconjunto de TOML 1.0**, suficiente para el fichero de configuración
//! del RAID virtual (`docs/formatos/raid.md`), sin dependencias (como el JSON del diario de
//! `mr-recover`). Todo fichero que acepta es TOML válido con el mismo significado; lo que queda
//! fuera del subconjunto se rechaza con la línea del problema, nunca se interpreta a medias.
//!
//! Admite: comentarios `#`, pares `clave = valor` con claves simples (`A-Za-z0-9_-`), la cabecera
//! de tabla de array `[[member]]`, enteros decimales (signo y `_` entre dígitos), booleanos,
//! cadenas básicas (`"…"` con los escapes de TOML) y literales (`'…'`) de una línea, y arrays de
//! esos valores (también de arrays) que pueden ocupar varias líneas con comentarios y coma final.
//! No admite: tablas `[t]`, claves con punto o entre comillas, tablas en línea, cadenas multilínea,
//! números con base, flotantes ni fechas.

use std::fmt::Write as _;

/// Tamaño máximo del fichero que se analiza.
pub const MAX_TOML_BYTES: usize = 1024 * 1024;
/// Profundidad máxima de arrays anidados.
const MAX_DEPTH: usize = 2;

/// Valor de TOML del subconjunto.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Bool(bool),
    Str(String),
    Array(Vec<Value>),
}

impl Value {
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Int(_) => "entero",
            Value::Bool(_) => "booleano",
            Value::Str(_) => "cadena",
            Value::Array(_) => "array",
        }
    }
}

/// Par `clave = valor` con su línea (desde 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    pub value: Value,
    pub line: usize,
}

/// Documento: claves de nivel superior y una lista de tablas por cada `[[nombre]]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Document {
    pub root: Vec<Entry>,
    /// `(nombre, línea de la cabecera, entradas)` en orden de aparición.
    pub tables: Vec<(String, usize, Vec<Entry>)>,
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
    line: usize,
}

type PResult<T> = Result<T, String>;

impl<'a> Parser<'a> {
    fn err<T>(&self, msg: impl std::fmt::Display) -> PResult<T> {
        Err(format!("línea {}: {msg}", self.line))
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    /// Salta un comentario hasta el final de línea (sin consumir el salto).
    fn skip_comment(&mut self) -> PResult<()> {
        if self.peek() == Some(b'#') {
            while let Some(c) = self.peek() {
                if c == b'\n' {
                    break;
                }
                if c == b'\r' && self.s.get(self.pos + 1) != Some(&b'\n') {
                    return self.err("retorno de carro suelto");
                }
                if (c < 0x20 && c != b'\t' && c != b'\r') || c == 0x7F {
                    return self.err("carácter de control en un comentario");
                }
                self.pos += 1;
            }
        }
        Ok(())
    }

    /// Consume el final de línea (o de fichero) tras espacios y comentario.
    fn end_of_line(&mut self) -> PResult<()> {
        self.skip_ws();
        self.skip_comment()?;
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.pos += 1;
                self.line += 1;
                Ok(())
            }
            Some(b'\r') if self.s.get(self.pos + 1) == Some(&b'\n') => {
                self.pos += 2;
                self.line += 1;
                Ok(())
            }
            Some(c) => self.err(format!(
                "se esperaba el final de la línea y hay «{}»",
                c as char
            )),
        }
    }

    /// Salta espacios, comentarios y saltos de línea (dentro de arrays).
    fn skip_ws_nl(&mut self) -> PResult<()> {
        loop {
            self.skip_ws();
            self.skip_comment()?;
            match self.peek() {
                Some(b'\n') => {
                    self.pos += 1;
                    self.line += 1;
                }
                Some(b'\r') if self.s.get(self.pos + 1) == Some(&b'\n') => {
                    self.pos += 2;
                    self.line += 1;
                }
                _ => return Ok(()),
            }
        }
    }

    fn key(&mut self) -> PResult<String> {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            self.pos += 1;
        }
        if self.pos == start {
            return match self.peek() {
                Some(b'"' | b'\'') => self.err("las claves entre comillas no se admiten"),
                Some(c) => self.err(format!("clave no válida (empieza por «{}»)", c as char)),
                None => self.err("falta la clave"),
            };
        }
        if self.peek() == Some(b'.') {
            return self.err("las claves con punto no se admiten");
        }
        Ok(String::from_utf8_lossy(&self.s[start..self.pos]).into_owned())
    }

    fn value(&mut self, depth: usize) -> PResult<Value> {
        match self.peek() {
            Some(b'"') => self.basic_string().map(Value::Str),
            Some(b'\'') => self.literal_string().map(Value::Str),
            Some(b'[') => {
                if depth >= MAX_DEPTH {
                    return self.err(format!("arrays anidados a más de {MAX_DEPTH} niveles"));
                }
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_ws_nl()?;
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        break;
                    }
                    items.push(self.value(depth + 1)?);
                    self.skip_ws_nl()?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            break;
                        }
                        None => return self.err("array sin cerrar"),
                        Some(c) => {
                            return self.err(format!(
                                "se esperaba «,» o «]» en el array y hay «{}»",
                                c as char
                            ))
                        }
                    }
                }
                Ok(Value::Array(items))
            }
            Some(b'{') => self.err("las tablas en línea no se admiten"),
            Some(b't' | b'f') => {
                let rest = &self.s[self.pos..];
                for (word, v) in [("true", true), ("false", false)] {
                    if rest.starts_with(word.as_bytes())
                        && !rest
                            .get(word.len())
                            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                    {
                        self.pos += word.len();
                        return Ok(Value::Bool(v));
                    }
                }
                self.err("valor no válido")
            }
            Some(c) if c.is_ascii_digit() || c == b'+' || c == b'-' => self.integer(),
            Some(c) => self.err(format!("valor no válido (empieza por «{}»)", c as char)),
            None => self.err("falta el valor"),
        }
    }

    fn integer(&mut self) -> PResult<Value> {
        let mut neg = false;
        if let Some(c @ (b'+' | b'-')) = self.peek() {
            neg = c == b'-';
            self.pos += 1;
        }
        let mut text = String::new();
        let mut prev_digit = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                text.push(c as char);
                prev_digit = true;
            } else if c == b'_' {
                if !prev_digit || !self.s.get(self.pos + 1).is_some_and(u8::is_ascii_digit) {
                    return self.err("«_» solo se admite entre dígitos");
                }
                prev_digit = false;
            } else {
                break;
            }
            self.pos += 1;
        }
        if text.is_empty() {
            return self.err("número no válido");
        }
        if text.len() > 1 && text.starts_with('0') {
            return self.err(
                "los enteros no pueden empezar por 0 (bases y ceros a la izquierda no se admiten)",
            );
        }
        if matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'.') {
            return self
                .err("solo se admiten enteros decimales (sin base, sin decimales y sin unidades)");
        }
        let mag: i128 = text
            .parse()
            .map_err(|_| format!("línea {}: entero demasiado grande", self.line))?;
        let v = if neg { -mag } else { mag };
        i64::try_from(v)
            .map(Value::Int)
            .map_err(|_| format!("línea {}: entero fuera del rango de 64 bits", self.line))
    }

    fn basic_string(&mut self) -> PResult<String> {
        if self.s[self.pos..].starts_with(b"\"\"\"") {
            return self.err("las cadenas multilínea no se admiten");
        }
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(c) = self.peek() else {
                return self.err("cadena sin cerrar");
            };
            self.pos += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let Some(e) = self.peek() else {
                        return self.err("cadena sin cerrar");
                    };
                    self.pos += 1;
                    let ch = match e {
                        b'b' => '\u{8}',
                        b't' => '\t',
                        b'n' => '\n',
                        b'f' => '\u{c}',
                        b'r' => '\r',
                        b'"' => '"',
                        b'\\' => '\\',
                        b'u' | b'U' => {
                            let len = if e == b'u' { 4 } else { 8 };
                            let hex = self
                                .s
                                .get(self.pos..self.pos + len)
                                .and_then(|h| std::str::from_utf8(h).ok())
                                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
                            let Some(hex) = hex else {
                                return self.err("escape \\u no válido");
                            };
                            self.pos += len;
                            let cp = u32::from_str_radix(hex, 16).expect("dígitos hexadecimales");
                            match char::from_u32(cp) {
                                Some(ch) => ch,
                                None => {
                                    return self.err("escape \\u con un valor escalar no válido")
                                }
                            }
                        }
                        other => {
                            return self.err(format!("escape «\\{}» no válido", other as char))
                        }
                    };
                    let mut b = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                }
                b'\n' | b'\r' => return self.err("cadena sin cerrar en la misma línea"),
                c if (c < 0x20 && c != b'\t') || c == 0x7F => {
                    return self.err("carácter de control en una cadena (use un escape)")
                }
                c => out.push(c),
            }
        }
        String::from_utf8(out)
            .map_err(|_| format!("línea {}: cadena con UTF-8 no válido", self.line))
    }

    fn literal_string(&mut self) -> PResult<String> {
        if self.s[self.pos..].starts_with(b"'''") {
            return self.err("las cadenas multilínea no se admiten");
        }
        self.pos += 1;
        let start = self.pos;
        loop {
            match self.peek() {
                None | Some(b'\n' | b'\r') => {
                    return self.err("cadena literal sin cerrar en la misma línea")
                }
                Some(b'\'') => break,
                Some(c) if (c < 0x20 && c != b'\t') || c == 0x7F => {
                    return self.err("carácter de control en una cadena literal")
                }
                Some(_) => self.pos += 1,
            }
        }
        let s = std::str::from_utf8(&self.s[start..self.pos])
            .map_err(|_| format!("línea {}: cadena con UTF-8 no válido", self.line))?
            .to_string();
        self.pos += 1;
        Ok(s)
    }
}

/// Analiza `text`. Las claves repetidas en la misma tabla son un error.
pub fn parse(text: &str) -> Result<Document, String> {
    if text.len() > MAX_TOML_BYTES {
        return Err(format!(
            "el fichero mide {} bytes (máximo {MAX_TOML_BYTES})",
            text.len()
        ));
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut p = Parser {
        s: text.as_bytes(),
        pos: 0,
        line: 1,
    };
    let mut doc = Document::default();
    loop {
        p.skip_ws();
        match p.peek() {
            None => break,
            Some(b'#' | b'\n' | b'\r') => p.end_of_line()?,
            Some(b'[') => {
                if p.s.get(p.pos + 1) != Some(&b'[') {
                    return p.err("las tablas [nombre] no se admiten (solo [[member]])");
                }
                let line = p.line;
                p.pos += 2;
                p.skip_ws();
                let name = p.key()?;
                p.skip_ws();
                if !p.s[p.pos..].starts_with(b"]]") {
                    return p.err("cabecera de tabla sin cerrar con «]]»");
                }
                p.pos += 2;
                p.end_of_line()?;
                doc.tables.push((name, line, Vec::new()));
            }
            Some(_) => {
                let line = p.line;
                let key = p.key()?;
                p.skip_ws();
                if p.peek() != Some(b'=') {
                    return p.err(format!("se esperaba «=» tras la clave «{key}»"));
                }
                p.pos += 1;
                p.skip_ws();
                let value = p.value(0)?;
                p.end_of_line()?;
                let target = match doc.tables.last_mut() {
                    Some((_, _, entries)) => entries,
                    None => &mut doc.root,
                };
                if target.iter().any(|e| e.key == key) {
                    return Err(format!("línea {line}: la clave «{key}» está repetida"));
                }
                target.push(Entry { key, value, line });
            }
        }
    }
    Ok(doc)
}

/// Cadena básica de TOML con los escapes necesarios.
pub fn quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7F}' => {
                let _ = write!(o, "\\u{:04X}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_subset() {
        let doc = parse(
            "\u{feff}# comentario\r\nlevel = \"raid5\" # fin\nchunk_bytes = 65_536\nneg = -3\n\
             ok = true\nlit = 'C:\\raid\\d0.img'\nesc = \"a\\\"b\\\\c\\u00e9\\t\"\n\
             table = [\n  [0, 1, -1], # fila\n  [2, -1, 3],\n]\n\n[[member]]\npath = \"x\"\n\
             [[member]]\nmissing = true\n",
        )
        .unwrap();
        let v = |k: &str| doc.root.iter().find(|e| e.key == k).unwrap().value.clone();
        assert_eq!(v("level"), Value::Str("raid5".into()));
        assert_eq!(v("chunk_bytes"), Value::Int(65536));
        assert_eq!(v("neg"), Value::Int(-3));
        assert_eq!(v("ok"), Value::Bool(true));
        assert_eq!(v("lit"), Value::Str("C:\\raid\\d0.img".into()));
        assert_eq!(v("esc"), Value::Str("a\"b\\c\u{e9}\t".into()));
        assert_eq!(
            v("table"),
            Value::Array(vec![
                Value::Array(vec![Value::Int(0), Value::Int(1), Value::Int(-1)]),
                Value::Array(vec![Value::Int(2), Value::Int(-1), Value::Int(3)]),
            ])
        );
        assert_eq!(doc.tables.len(), 2);
        assert_eq!(doc.tables[0].0, "member");
        assert_eq!(doc.tables[1].2[0].value, Value::Bool(true));
        assert_eq!(doc.root[0].line, 2);
    }

    #[test]
    fn rejects_everything_outside_the_subset() {
        for (text, what) in [
            ("a = 1\na = 2\n", "repetida"),
            ("[t]\n", "no se admiten"),
            ("a.b = 1\n", "punto"),
            ("\"a\" = 1\n", "comillas"),
            ("a = 0x10\n", "decimales"),
            ("a = 1.5\n", "decimales"),
            ("a = 64K\n", "decimales"),
            ("a = 012\n", "ceros"),
            ("a = 1__0\n", "_"),
            ("a = _1\n", "valor no válido"),
            ("a = 99999999999999999999\n", "rango"),
            ("a = \"\"\"x\"\"\"\n", "multilínea"),
            ("a = \"abc\n", "sin cerrar"),
            ("a = 'abc\n", "sin cerrar"),
            ("a = \"\\q\"\n", "escape"),
            ("a = \"\\uD800\"\n", "escalar"),
            ("a = {x = 1}\n", "en línea"),
            ("a = [1, 2\n", "sin cerrar"),
            ("a = [[[1]]]\n", "anidados"),
            ("a = 1 b = 2\n", "final de la línea"),
            ("a 1\n", "«=»"),
            ("[[member]\n", "]]"),
            ("a = tru\n", "valor no válido"),
            ("a = truex\n", "valor no válido"),
            ("a = \"x\u{1}\"\n", "control"),
            ("a = 1\r\n# x\ry\n", "retorno"),
        ] {
            let e = parse(text).expect_err(text);
            assert!(e.contains(what), "{text:?}: {e}");
            assert!(e.starts_with("línea"), "{e}");
        }
        assert!(parse(&"#".repeat(MAX_TOML_BYTES + 1)).is_err());
    }

    #[test]
    fn quoted_strings_round_trip() {
        for s in [
            "",
            "a b",
            "C:\\x\\y.img",
            "q\"uote",
            "tab\tnl\n",
            "\u{1}\u{7f}",
            "ñ€𝄞",
        ] {
            let doc = parse(&format!("k = {}\n", quote(s))).unwrap();
            assert_eq!(doc.root[0].value, Value::Str(s.into()), "{s:?}");
        }
    }
}
