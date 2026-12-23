# Plantillas de estructura y búsqueda del editor hexadecimal

Crate: `core/mr-hex` (pruebas: `src/template/tests.rs`, `src/search/tests.rs`, `src/pattern.rs`,
`src/special.rs`; contra el corpus: `cli/tests/corpus/hex.rs` y `cli/tests/corpus/ntfs_hex.rs`).
API: `mr_api::{hex_template_file, hex_decode, hex_search, start_hex_search_task}`. CLI:
`hex-template` y `hex-search`. Decisiones: ADR-042.

## Objetivo

El editor hexadecimal (HX-02, HX-03 y HX-06 de `PARIDAD_DMDE_PRO.md`) necesita dos piezas de motor
que no dependen de la interfaz:

1. **Plantillas de estructura**: un lenguaje propio, pequeño y declarativo, que describe cómo se
   interpreta un tramo de bytes (MBR, cabecera GPT, sector de arranque, registro FILE...) y un
   decodificador que produce un árbol de campos con desplazamiento, tamaño, valor y estado de
   fiabilidad.
2. **Búsqueda**: cadenas (ASCII, UTF-16LE, hexadecimal con comodines) y sectores especiales
   (arranques, MBR, cabeceras GPT, registros FILE, nodos INDX, sectores a cero o con un patrón de
   relleno) con progreso, cancelación, memoria acotada y coincidencias que cruzan los límites de
   lectura.

Todo es de **solo lectura**. Los sectores que el mapa de validez marca como no fiables
(`Unreadable`, `Skipped`; `mapa-de-validez.md`) nunca se presentan como datos: sus campos no tienen
valor y la búsqueda no informa de coincidencias que los toquen.

El diseño es propio (ADR-001): la sintaxis no imita la de ninguna otra herramienta y las
estructuras salen de las especificaciones públicas (UEFI para GPT, documentación de Microsoft para
MBR, FAT, exFAT y NTFS, `ntfs.md`, `gpt.md`).

## Lenguaje de plantillas

Un fichero de plantilla es texto UTF-8 (extensión recomendada `.mrt`) de como mucho 1 MiB. Los
comentarios empiezan por `#` y llegan al final de la línea. Los espacios y saltos de línea solo
separan elementos.

### Ejemplo

```
# Entrada de 16 bytes y tabla de cuatro entradas.
enum tipo { 0x07 = "NTFS/exFAT"  0x0C = "FAT32 (LBA)" }
flags estado { 0x80 = "activa" }

struct entrada "Entrada de partición" {
    status: u8 "Indicador" flags estado
    at 4
    type: u8 "Tipo" enum tipo
    at 8
    lba_start: u32 "Primer sector"
    sectors: u32 "Número de sectores"
    check sectors == 0 || lba_start != 0 "una partición con tamaño debe tener inicio"
}

length 512
root struct tabla "Tabla de ejemplo" {
    at 0x1BE
    partitions: entrada[4]
    signature: u16 hex expect 0xAA55
    let usadas = (partitions[0].type != 0) + (partitions[1].type != 0) "Entradas usadas"
}
```

### Gramática

Notación: `[x]` opcional, `{x}` cero o más repeticiones, `|` alternativa, literales entre comillas.

```
plantilla   = { declaración }
declaración = "length" número
            | "fixups" "ntfs"
            | ("enum" | "flags") ident "{" { número "=" cadena [ "," | ";" ] } "}"
            | ["root"] "struct" ident [cadena] "{" { sentencia } "}"
sentencia   = campo
            | "if" expr "{" { sentencia } "}" [ "else" ( "if" ... | "{" { sentencia } "}" ) ]
            | "at" expr
            | "size" expr
            | "check" expr cadena
            | "let" ident "=" expr [cadena] [ "hex" | "enum" ident | "flags" ident ]
campo       = ident ":" tipo [ "[" cuenta "]" ] { modificador }
cuenta      = expr | "*" | "until" expr
modificador = cadena | "hex" | "enum" ident | "flags" ident | "expect" ( expr | cadena )
tipo        = entero | "guid" | "filetime" | "fatdate" | "fattime"
            | "bytes" "[" expr "]" | "ascii" "[" expr "]" | "utf16" "[" expr "]" | ident
```

- Debe haber exactamente un `root struct`: es lo que se decodifica. `length N` da la longitud por
  defecto que se lee del origen (si falta, un sector). `fixups ntfs` aplica la secuencia de
  actualización de NTFS antes de decodificar (ver más abajo).
- Los `struct`, `enum` y `flags` pueden usarse antes de declararse. Un `struct` puede contenerse
  a sí mismo (directa o indirectamente, dentro de un `if` o de una matriz con cuenta variable): la
  profundidad de decodificación (32) lo acota.
- `enum` asocia valores con textos; `flags` asocia bits con textos y se muestran los bits activos.
- Identificadores: letras ASCII, dígitos y `_`, sin empezar por dígito, hasta 64 caracteres.
  Números: decimal, `0x` hexadecimal o `0b` binario, con `_` como separador (`0x1F_00`). Cadenas:
  entre comillas dobles, con los escapes `\"`, `\\`, `\n` y `\t`, hasta 4096 caracteres.

### Tipos

| Tipo | Bytes | Valor |
|---|---|---|
| `u8` `u16` `u24` `u32` `u48` `u64` | 1 a 8 | Entero sin signo, little endian |
| `u16be` `u24be` `u32be` `u48be` `u64be` | 2 a 8 | Entero sin signo, big endian |
| `i8` `i16` `i32` `i64` (y `i16be` `i32be` `i64be`) | 1 a 8 | Entero con signo (complemento a dos) |
| `guid` | 16 | GUID en el orden mixto de Microsoft, mostrado `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` |
| `filetime` | 8 | Intervalos de 100 ns desde 1601-01-01 UTC, mostrado como fecha y hora UTC |
| `fatdate` `fattime` | 2 | Fecha y hora de directorio FAT (resolución de 2 s) |
| `bytes[n]` | n | Bytes sin interpretar (se muestran los 32 primeros) |
| `ascii[n]` | n | Texto de un byte por carácter; los no imprimibles se escapan |
| `utf16[n]` | 2n | Texto UTF-16LE de `n` unidades; las sustitutas sueltas se muestran como U+FFFD |
| nombre de `struct` | el de la estructura | Estructura anidada |

### Matrices

- `campo: tipo[expr]`: número fijo de elementos, evaluado antes de leer.
- `campo: tipo[*]`: elementos hasta el final de la estructura que lo contiene (su `size` si lo
  declara; si no, hasta el final del tramo leído).
- `campo: tipo[until expr]`: lee elementos hasta que `expr`, evaluada con los campos del elemento
  recién leído, es distinta de cero. Si se acaba el espacio antes, se informa `until_not_met` (no
  fatal).
- `$index` es el índice del elemento en curso.

### Posición, tamaño y comprobaciones

- Los campos se leen uno tras otro desde el inicio de su estructura. `at expr` mueve la posición
  a `expr` bytes desde ese inicio (también hacia atrás, para ver un mismo tramo de dos maneras).
- `size expr` declara el tamaño de la estructura (por ejemplo, el campo de longitud de un
  atributo NTFS): la siguiente estructura de una matriz empieza después, aunque los campos leídos
  ocupen menos. Sin `size`, el tamaño es el byte más alto leído.
- `check expr "mensaje"` y el modificador `expect` comprueban valores. Si fallan, el nodo queda
  marcado y se añade un aviso; la decodificación sigue.
- `let nombre = expr` crea un valor calculado (no ocupa bytes) que puede usarse en expresiones
  posteriores y se muestra en el árbol.

### Expresiones

Aritmética entera con comprobación de desbordamiento (128 bits con signo; desbordar o dividir por
cero es un error de evaluación). Operadores, de menor a mayor precedencia: `||`, `&&`, `|`, `^`,
`&`, `==` `!=`, `<` `<=` `>` `>=`, `<<` `>>`, `+` `-`, `*` `/` `%`, y los unarios `-` `!` `~`.

Operandos: números, nombres de campos y valores `let` ya leídos en la estructura actual o en las que
la contienen (`a.b[2].c` para entrar en estructuras y matrices), las variables `$pos` (posición
actual dentro de la estructura), `$start` (inicio de la estructura en el tramo), `$len` (longitud
del tramo) y `$remaining` (bytes que quedan en el tramo desde la posición actual), `$index`, y las
funciones `u8(o)`, `u16(o)`, `u32(o)` y `u64(o)`, que leen un entero little endian en el
desplazamiento `o` desde el inicio de la estructura actual (sirven para decidir la forma de una
estructura antes de leerla, como en las entradas de directorio FAT).

### Límites

| Límite | Valor |
|---|---|
| Tamaño del fichero de plantilla | 1 MiB |
| Profundidad de bloques anidados (`struct`, `if`) | 32 |
| Profundidad de expresiones | 64 |
| Declaraciones | 1024 |
| Elementos de un `enum` o `flags` | 4096 |
| Sentencias en total | 100 000 |
| Bytes decodificados de una vez | 16 MiB |
| Profundidad de estructuras al decodificar | 32 |
| Elementos de una matriz | 65 536 |
| Nodos del árbol | 200 000 |

Superar un límite de análisis es un error; superar uno de decodificación detiene la decodificación
con un aviso `limit` y conserva los nodos ya producidos.

### Errores de análisis

Cada error lleva línea y columna (desde 1) y un código estable: `too_large`, `unexpected_char`,
`unterminated_string`, `invalid_escape`, `string_too_long`, `identifier_too_long`,
`invalid_number`, `unexpected_token`, `unknown_type`, `unknown_enum`, `unknown_variable`,
`duplicate`, `root`, `too_deep`, `too_many`, `invalid`. Se muestran como
`plantilla, línea L, columna C: mensaje`.

## Decodificación

El resultado (`Decoded`) es una lista de nodos en preorden (profundidad, nombre, ruta como
`partitions[0].lba_start`, etiqueta, desplazamiento, tamaño, clase, valor, texto mostrado,
fiabilidad y resultado de la comprobación), una lista de avisos y el estado de las correcciones
NTFS.

Reglas:

1. **Bytes no fiables**: un campo que toca un byte de un sector no fiable no tiene valor (`null` en
   JSON) y se marca. Si una expresión necesita ese valor (una cuenta, un `if`, un `at`), la
   decodificación se detiene con `untrusted_dependency`: nunca se decide la forma de una estructura
   con bytes de relleno.
2. **Fuera del tramo**: leer más allá del tramo detiene la decodificación con `out_of_buffer`
   (cuántos bytes hacían falta y cuántos hay). Los nodos anteriores se conservan.
3. **Elemento vacío**: un elemento de tamaño cero en `[*]` o `[until]` detiene la decodificación
   (`zero_size_element`) para no repetir sin fin.
4. **Avisos no fatales**: `check_failed`, `expect_failed`, `until_not_met`.
5. **Correcciones NTFS** (`fixups ntfs`): se comprueba que los dos últimos bytes de cada tramo de
   512 bytes coinciden con el número de secuencia y se sustituyen por los valores guardados. Si un
   tramo fiable no coincide, no se aplica ninguna corrección y se muestran los bytes tal cual con el
   aviso `fixups`; los tramos no fiables se omiten (sus bytes siguen sin valor).

## Plantillas integradas

En `core/mr-hex/plantillas/` (se compilan dentro del crate y se comprueban en las pruebas):

| Id | Longitud | Contenido |
|---|---|---|
| `mbr` | 512 | Código, firma de disco, cuatro entradas (CHS, tipo con nombre, LBA) y firma 55 AA |
| `ebr` | 512 | Partición lógica y enlace al EBR siguiente (LBA relativas) |
| `gpt_header` | 512 | Cabecera GPT con comprobaciones de firma, revisión y tamaños |
| `gpt_entries` | 16 384 | Entradas de 128 bytes: GUID de tipo y único, LBA, atributos y nombre |
| `ntfs_boot` | 512 | BPB NTFS con tamaños de clúster, registro e índice ya calculados |
| `fat_boot` | 512 | BPB FAT12/16/32 (rama FAT32 si los sectores por FAT de 16 bits son 0), tipo de FAT calculado por número de clústeres |
| `exfat_boot` | 512 | Sector de arranque exFAT con desplazamientos, desplazamientos de bits y comprobaciones |
| `ntfs_file` | 1024 | Registro FILE con correcciones, atributos residentes y no residentes, `$STANDARD_INFORMATION` y `$FILE_NAME` |
| `ntfs_indx` | 4096 | Nodo INDX con correcciones, cabecera de nodo y entradas con su clave `$FILE_NAME` |
| `fat_dir` | 512 | Entradas de directorio de 32 bytes: libres, borradas, nombres largos y 8.3 |

## Búsqueda

### Patrones

Todos son de longitud fija (1 a 4096 bytes):

- **ASCII** (`--text`): los bytes del texto; con `--ignore-case`, las letras ASCII en ambas formas.
- **UTF-16LE** (`--utf16`): el texto codificado; sin distinguir mayúsculas solo en las letras cuya
  mayúscula y minúscula comparten el byte alto (ASCII y Latin-1).
- **Hexadecimal con comodines** (`--hex`), la misma sintaxis que las firmas RAW:

| Elemento | Significado |
|---|---|
| `4B` | Byte exacto |
| `??` | Cualquier byte |
| `HH/MM` | Byte con máscara: coincide si `byte & MM == HH & MM` |
| `[HH-HH]` | Byte en el rango (inclusivo) |
| `{n}` | `n` bytes cualesquiera |
| `"texto"` | Bytes ASCII del texto |
| `i"texto"` | Texto ASCII sin distinguir mayúsculas |

Los saltos variables `{n,m}` de las firmas RAW no se admiten (`variable_skip`): la búsqueda informa
de coincidencias de longitud fija. Los errores llevan la columna del patrón.

### Sectores especiales

`--special` acepta una lista separada por comas de estas clases, o `boot` (las cuatro de
arranque) y `all` (todas salvo `fill`):

| Clase | Dónde | Criterio |
|---|---|---|
| `mbr` | Inicio de sector | 55 AA, indicadores de arranque válidos y al menos una entrada usada con tamaño |
| `gpt` | Inicio de sector | `EFI PART` y CRC-32 de la cabecera correcta |
| `ntfs_boot` | Inicio de sector | 55 AA, `NTFS    `, bytes por sector y sectores por clúster válidos, total distinto de 0 |
| `fat_boot`, `fat32_boot` | Inicio de sector | Salto x86, 55 AA y BPB coherente (FAT32 si sectores por FAT de 16 bits = 0) |
| `exfat_boot` | Inicio de sector | 55 AA, `EXFAT   `, zona a cero y desplazamientos de bits en rango |
| `file`, `indx` | Cada 512 bytes | Firma, matriz de secuencia coherente con el primer tramo y cabecera coherente con el tamaño |
| `zeros` | Por sector | Sector entero a cero; los sectores consecutivos se unen en una sola coincidencia |
| `fill` | Por sector | Sector que repite el patrón de `--fill` (1 a 64 bytes, por defecto `BAD!`); se unen igual |

`ntfs_boot`, `fat_boot`, `fat32_boot` y `exfat_boot` se pueden decodificar con la plantilla del
mismo nombre; `gpt` con `gpt_header`, `file` con `ntfs_file` e `indx` con `ntfs_indx`.

### Funcionamiento

- Se lee el rango en bloques de 1 MiB con el lector tolerante (`FillAndContinue`, reintentos
  configurables). Entre bloques se conservan los últimos `m - 1` bytes (siendo `m` la longitud del
  patrón), así que las coincidencias que cruzan el límite de un bloque se encuentran y la memoria
  no depende del tamaño del origen.
- Se informa de todas las coincidencias, también las solapadas, en orden de desplazamiento. Opciones:
  inicio y fin del rango (`--from`, `--to`), alineación (`--align`) y máximo de resultados
  (`--max-matches`, por defecto 10 000, como mucho 1 000 000).
- Solo se examinan sectores completos. Una coincidencia que toca un byte no fiable se descarta y se
  cuenta en `rejected_untrusted`; los sectores no fiables se cuentan y se agrupan en tramos (hasta
  10 000, después se indica que la lista está truncada).
- Estados finales: `complete`, `cancelled` (con los resultados parciales) y `limit_reached`.
- La tarea de `mr-api` informa del progreso en bytes y se cancela entre bloques.

## API (`mr-api`)

- `hex_template_file(ruta) -> Template`: lee y analiza una plantilla (como mucho 1 MiB, UTF-8). Un
  error de análisis es `InvalidArgument` con línea y columna.
- `hex_decode(origen, plantilla, desplazamiento, longitud, reintentos) -> HexDecodeResult`: lee el
  tramo (por defecto, la longitud de la plantilla), con el estado de cada sector, y lo decodifica.
  El tramo se recorta al final del origen.
- `hex_search(origen, objetivo, opciones, contexto)` y `start_hex_search_task(origen, objetivo,
  opciones)`: búsqueda síncrona o como tarea con progreso y cancelación.

## CLI

```
memrescue-cli hex-template --list [--json]
memrescue-cli hex-template <imagen> (--template NOMBRE | --template-file F)
                           [--offset B | --lba N] [--length B] [--retries N] [ORIGEN] [--json]
memrescue-cli hex-search <imagen> (--text T | --utf16 T | --hex PATRÓN | --special LISTA)
                         [--ignore-case] [--fill PATRÓN] [--from B] [--to B] [--align N]
                         [--max-matches N] [--retries N] [ORIGEN] [--json]
```

Los números admiten decimal o `0x`. `--fill` admite dígitos hexadecimales (`00FF`, `0xDEADBEEF`) o
texto ASCII. Códigos de salida: 0 correcto, 1 error, 2 uso incorrecto y 3 si el tramo o el rango
tenía sectores no fiables (la salida es válida, pero hay campos sin valor o sectores sin examinar).

## Pruebas

- Lenguaje: tipos, matrices, `if`, `at`, `size`, `let`, funciones de lectura, errores con línea y
  columna, límites, correcciones NTFS y bytes no fiables.
- Plantillas integradas frente a los analizadores del motor (`mr_part`, `mr_fs_ntfs`) con
  estructuras sintéticas, y sobre el corpus de particiones (MBR, EBR, cabeceras y entradas GPT) y
  el corpus NTFS (arranque, registros FILE y nodos INDX).
- Búsqueda: cada tipo de patrón, coincidencias en los límites de bloque con sectores de 512 y 4096
  bytes, sectores ilegibles que nunca coinciden, clasificación de sectores especiales, tramos de
  ceros dispersos, límites y cancelación, y comparación con una búsqueda ingenua.
- Pruebas aleatorias con semilla fija: el analizador de plantillas con texto mutado y aleatorio
  (nunca entra en pánico ni excede los límites) y la búsqueda frente a la referencia ingenua.
