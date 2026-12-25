//! Escape de texto para cada formato. Los nombres de fichero vienen del disco analizado y pueden
//! ser hostiles (marcado HTML, comillas, fórmulas de hoja de cálculo, caracteres de control,
//! marcas de dirección bidireccional que invierten lo que se ve): nada de ellos llega sin escapar.

use std::borrow::Cow;

/// `true` si el carácter no se muestra tal cual en TXT y HTML: controles C0 y C1, DEL, marcas y
/// formatos bidireccionales (U+061C, U+200E, U+200F, U+202A a U+202E, U+2066 a U+2069),
/// separadores de línea y párrafo (U+2028, U+2029), espacios de anchura cero (U+200B a U+200D) y
/// la marca BOM (U+FEFF).
pub fn is_hidden(c: char) -> bool {
    let u = c as u32;
    u < 0x20
        || (0x7F..=0x9F).contains(&u)
        || u == 0x061C
        || (0x200B..=0x200F).contains(&u)
        || (0x2028..=0x202E).contains(&u)
        || (0x2066..=0x2069).contains(&u)
        || u == 0xFEFF
}

/// Texto visible: cada carácter oculto se sustituye por `[U+XXXX]` (el diario conserva el nombre
/// exacto).
pub fn visible(s: &str) -> Cow<'_, str> {
    if !s.chars().any(is_hidden) {
        return Cow::Borrowed(s);
    }
    let mut o = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        if is_hidden(c) {
            o.push_str(&format!("[U+{:04X}]", c as u32));
        } else {
            o.push(c);
        }
    }
    Cow::Owned(o)
}

/// Texto para HTML: [`visible`] y después `&`, `<`, `>`, `"` y `'` como referencias de carácter.
/// Sirve tanto para el contenido de un elemento como para el valor de un atributo entre comillas.
pub fn html(s: &str) -> String {
    let v = visible(s);
    let mut o = String::with_capacity(v.len() + 8);
    for c in v.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

/// Primeros caracteres que una hoja de cálculo interpreta como fórmula (inyección de CSV).
pub fn starts_like_formula(s: &str) -> bool {
    matches!(
        s.chars().next(),
        Some(
            '=' | '+' | '-' | '@' | '\t' | '\r' | '\u{FF1D}' | '\u{FF0B}' | '\u{FF0D}' | '\u{FF20}'
        )
    )
}

/// Campo CSV según RFC 4180: entre comillas (con las comillas duplicadas) si contiene `,`, `"`,
/// CR o LF o empieza o termina con un espacio. Con `guard`, un texto que empieza como una fórmula
/// lleva delante un apóstrofo (`'`) para que una hoja de cálculo lo trate como texto; solo se
/// aplica a columnas de texto, nunca a números.
pub fn csv_text(s: &str, guard: bool) -> Cow<'_, str> {
    let guarded: Cow<'_, str> = if guard && starts_like_formula(s) {
        Cow::Owned(format!("'{s}"))
    } else {
        Cow::Borrowed(s)
    };
    let needs = guarded.contains([',', '"', '\r', '\n'])
        || guarded.starts_with(' ')
        || guarded.ends_with(' ');
    if !needs {
        return guarded;
    }
    let mut o = String::with_capacity(guarded.len() + 4);
    o.push('"');
    for c in guarded.chars() {
        if c == '"' {
            o.push('"');
        }
        o.push(c);
    }
    o.push('"');
    Cow::Owned(o)
}

/// Fecha y hora UTC (`AAAA-MM-DDTHH:MM:SSZ`) de segundos desde 1970.
pub fn iso_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Algoritmo de Howard Hinnant (dominio público).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_text_is_neutralised() {
        assert_eq!(
            html("<script>alert('x')</script> & \"q\""),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; &quot;q&quot;"
        );
        assert_eq!(visible("abc\u{202E}txt.exe"), "abc[U+202E]txt.exe");
        assert_eq!(visible("a\nb\u{0}"), "a[U+000A]b[U+0000]");
        assert_eq!(visible("normal ñ"), "normal ñ");
        assert_eq!(csv_text("a,b", true), "\"a,b\"");
        assert_eq!(csv_text("di \"x\"", true), "\"di \"\"x\"\"\"");
        assert_eq!(csv_text("=1+1", true), "'=1+1");
        assert_eq!(csv_text("=1+1", false), "=1+1");
        assert_eq!(csv_text("-a, b", true), "\"'-a, b\"");
        assert_eq!(csv_text("x\r\ny", false), "\"x\r\ny\"");
        assert_eq!(csv_text(" lead", false), "\" lead\"");
        assert_eq!(iso_utc(1_767_225_600), "2026-01-01T00:00:00Z");
    }
}
