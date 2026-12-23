//! Analizador JSON estricto (RFC 8259) para las líneas del diario, sin dependencias e independiente
//! del escritor (`mr_recover::json`).
//!
//! Más estricto que la RFC en lo que el diario nunca contiene, para que un diario retocado no se
//! acepte en silencio: solo enteros sin signo que caben en 64 bits (sin signo, fracción ni
//! exponente, sin ceros a la izquierda), claves repetidas rechazadas, sustitutos UTF-16 sueltos en
//! `\u` rechazados, caracteres de control sin escapar rechazados y profundidad máxima
//! [`MAX_DEPTH`].

/// Profundidad máxima de anidamiento (el diario usa 5).
pub const MAX_DEPTH: usize = 32;

/// Valor JSON. Los objetos conservan el orden de las claves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(u64),
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
}

impl Value {
    /// Nombre del tipo (mensajes de error).
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "booleano",
            Value::Num(_) => "número",
            Value::Str(_) => "cadena",
            Value::Arr(_) => "lista",
            Value::Obj(_) => "objeto",
        }
    }

    /// Campo de un objeto (`None` si no es un objeto o no lo tiene).
    pub fn get(&self, k: &str) -> Option<&Value> {
        match self {
            Value::Obj(v) => v.iter().find(|(x, _)| x == k).map(|(_, v)| v),
            _ => None,
        }
    }
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

type R<T> = Result<T, String>;

impl P<'_> {
    fn err<T>(&self, m: &str) -> R<T> {
        Err(format!("{m} (columna {})", self.i + 1))
    }

    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\r' | b'\n') = self.s.get(self.i) {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn lit(&mut self, w: &str, v: Value) -> R<Value> {
        if self.s[self.i..].starts_with(w.as_bytes()) {
            self.i += w.len();
            Ok(v)
        } else {
            self.err("valor no válido")
        }
    }

    fn value(&mut self, depth: usize) -> R<Value> {
        if depth > MAX_DEPTH {
            return self.err("anidamiento excesivo");
        }
        self.ws();
        match self.peek() {
            None => self.err("fin inesperado"),
            Some(b'n') => self.lit("null", Value::Null),
            Some(b't') => self.lit("true", Value::Bool(true)),
            Some(b'f') => self.lit("false", Value::Bool(false)),
            Some(b'"') => self.string().map(Value::Str),
            Some(b'[') => {
                self.i += 1;
                let mut v = Vec::new();
                self.ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(Value::Arr(v));
                }
                loop {
                    v.push(self.value(depth + 1)?);
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Value::Arr(v));
                        }
                        _ => return self.err("se esperaba «,» o «]»"),
                    }
                }
            }
            Some(b'{') => {
                self.i += 1;
                let mut v: Vec<(String, Value)> = Vec::new();
                self.ws();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    return Ok(Value::Obj(v));
                }
                loop {
                    self.ws();
                    if self.peek() != Some(b'"') {
                        return self.err("se esperaba una clave");
                    }
                    let k = self.string()?;
                    if v.iter().any(|(x, _)| *x == k) {
                        return self.err(&format!("clave repetida «{k}»"));
                    }
                    self.ws();
                    if self.peek() != Some(b':') {
                        return self.err("se esperaba «:»");
                    }
                    self.i += 1;
                    let x = self.value(depth + 1)?;
                    v.push((k, x));
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(Value::Obj(v));
                        }
                        _ => return self.err("se esperaba «,» o «}»"),
                    }
                }
            }
            Some(b'0'..=b'9') => self.number(),
            Some(b'-') => self.err("número negativo: el diario solo tiene enteros sin signo"),
            Some(_) => self.err("carácter inesperado"),
        }
    }

    fn number(&mut self) -> R<Value> {
        let start = self.i;
        while let Some(b'0'..=b'9') = self.peek() {
            self.i += 1;
        }
        let digits = &self.s[start..self.i];
        if digits.len() > 1 && digits[0] == b'0' {
            return self.err("número con ceros a la izquierda");
        }
        if let Some(b'.' | b'e' | b'E') = self.peek() {
            return self.err("número no entero: el diario solo tiene enteros sin signo");
        }
        let mut n: u64 = 0;
        for d in digits {
            n = match n
                .checked_mul(10)
                .and_then(|x| x.checked_add(u64::from(d - b'0')))
            {
                Some(x) => x,
                None => return self.err("número fuera de rango (más de 64 bits)"),
            };
        }
        Ok(Value::Num(n))
    }

    fn hex4(&mut self) -> R<u32> {
        let h = self
            .s
            .get(self.i..self.i + 4)
            .ok_or("escape \\u incompleto")?;
        let t = std::str::from_utf8(h).map_err(|_| "escape \\u no válido".to_string())?;
        if !t.bytes().all(|b| b.is_ascii_hexdigit()) {
            return self.err("escape \\u no válido");
        }
        self.i += 4;
        Ok(u32::from_str_radix(t, 16).expect("hexadecimal comprobado"))
    }

    fn string(&mut self) -> R<String> {
        self.i += 1; // comilla inicial
        let mut o = String::new();
        loop {
            let start = self.i;
            while let Some(b) = self.peek() {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.i += 1;
            }
            // La línea entera ya es UTF-8 válido y el corte está en un byte ASCII.
            o.push_str(std::str::from_utf8(&self.s[start..self.i]).expect("UTF-8 comprobado"));
            match self.peek() {
                None => return self.err("cadena sin cerrar"),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(o);
                }
                Some(b'\\') => {
                    self.i += 1;
                    let e = self.peek().ok_or("escape incompleto")?;
                    self.i += 1;
                    match e {
                        b'"' => o.push('"'),
                        b'\\' => o.push('\\'),
                        b'/' => o.push('/'),
                        b'b' => o.push('\u{8}'),
                        b'f' => o.push('\u{c}'),
                        b'n' => o.push('\n'),
                        b'r' => o.push('\r'),
                        b't' => o.push('\t'),
                        b'u' => {
                            let a = self.hex4()?;
                            let c = if (0xD800..0xDC00).contains(&a) {
                                if self.s.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return self.err("sustituto alto sin pareja");
                                }
                                self.i += 2;
                                let b = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&b) {
                                    return self.err("sustituto alto sin pareja");
                                }
                                0x10000 + ((a - 0xD800) << 10) + (b - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&a) {
                                return self.err("sustituto bajo suelto");
                            } else {
                                a
                            };
                            o.push(char::from_u32(c).ok_or("escape \\u no válido")?);
                        }
                        _ => return self.err("escape no válido"),
                    }
                }
                Some(_) => return self.err("carácter de control sin escapar en una cadena"),
            }
        }
    }
}

/// Analiza un documento JSON completo (un único valor, sin nada detrás salvo espacios).
pub fn parse(s: &str) -> Result<Value, String> {
    let mut p = P {
        s: s.as_bytes(),
        i: 0,
    };
    let v = p.value(0)?;
    p.ws();
    if p.i != p.s.len() {
        return p.err("contenido después del valor");
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_what_the_journal_writes() {
        let v = parse(r#"{"a":"x\"\\\n\u0001ñ😀","b":7,"c":[true,false,null],"d":{}}"#).unwrap();
        assert_eq!(
            v.get("a"),
            Some(&Value::Str("x\"\\\n\u{1}ñ\u{1F600}".into()))
        );
        assert_eq!(v.get("b"), Some(&Value::Num(7)));
        assert_eq!(parse("18446744073709551615").unwrap(), Value::Num(u64::MAX));
    }

    #[test]
    fn rejects_what_the_journal_never_writes() {
        for bad in [
            "",
            "{",
            r#"{"a":1,"a":2}"#,
            "-1",
            "1.5",
            "1e3",
            "01",
            "18446744073709551616",
            r#""\ud800""#,
            r#""\udc00""#,
            "\"a\u{1}b\"",
            r#""\x""#,
            "[1,]",
            "{\"a\":1}x",
            "nul",
            &"[".repeat(40),
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
