# Búsqueda RAW por firmas

Crate: `core/mr-raw`. Issue #84 (M7), diseño en
`investigacion/dmde-fase2/INV-02-busqueda-raw.md` §7, decisiones en ADR-009 y ADR-033. API en
`mr_api::raw_*` y CLI `raw-scan`.

La búsqueda RAW barre un origen (imagen, partición, rango o volumen encontrado) en busca de ficheros
por la firma de su cabecera, sin sistema de archivos, y determina el tamaño de cada uno con un
calculador por formato. Fuera de esta entrega: integración en el escaneo completo y reanudación
(RW-01, con `mr-scan`), filtrado con el mapa de clústeres (RW-05), asistente de firmas desde muestras
(RW-06), reensamblado de fragmentados (RW-08) y la ABI.

## Invariantes

1. **Un byte no fiable nunca es evidencia** (ADR-019). Todas las lecturas pasan por el lector
   tolerante con estado por sector. Un inicio candidato en un sector ilegible o saltado no se intenta
   (`unverifiable_starts`); una coincidencia que toca un byte no fiable se descarta
   (`untrusted_matches`), así que el patrón de relleno (`BAD!`, `SKIP`) nunca es una firma. Un sector
   que fue ilegible una vez sigue siendo no fiable aunque una relectura lo lea.
2. **Tamaño explicable**: cada resultado declara de dónde sale su tamaño y si el final se verificó.
3. **Memoria acotada**: caché de páginas de tamaño fijo (32 × 1 MiB por defecto), cola solo con los
   aciertos que esperan a su límite y un máximo de resultados (`max_findings`, 1 000 000 por defecto,
   estado `limite_de_resultados` al alcanzarlo).
4. **Determinista**: mismas firmas, opciones y origen dan los mismos resultados y nombres,
   independientemente del tamaño de la caché.
5. **Solo lectura**; la exportación escribe con la política común de salida (abajo).

## Ficheros de firmas

Biblioteca integrada: `core/mr-raw/firmas/integradas.toml` (escrita a partir de las especificaciones
públicas que cita cada tipo en `fuente`). Las firmas de usuario usan el mismo esquema en ficheros
aparte (`--signatures F`, repetible).

### Subconjunto de TOML admitido

Comentarios `#`, líneas vacías, tablas `[[tipo]]`, `[[tipo.cabecera]]`, `[tipo.pie]` y
`[tipo.campo_tamano]`, pares `clave = valor` con cadenas básicas (`"..."`, escapes `\"`, `\\`, `\n`,
`\t`) o literales (`'...'`), enteros decimales (con `_`) o `0x`, `true`/`false` y matrices de una
línea. En la raíz solo se admite `version = 1`. No se usa ninguna biblioteca de terceros.

### Esquema

| Tabla / clave | Tipo | Por defecto | Validación |
|---|---|---|---|
| `[[tipo]]` `id` | cadena `[a-z0-9_]+` | obligatoria | única (también frente a la integrada) |
| `extensiones` | matriz de cadenas `[a-z0-9]{1,16}` | obligatoria | no vacía; la primera es la extensión del resultado |
| `categoria` | cadena | obligatoria | `imagen`, `video`, `audio`, `documento`, `hoja_calculo`, `presentacion`, `archivo_comprimido`, `base_de_datos`, `correo`, `ejecutable`, `texto`, `otros` |
| `fuente` | cadena | vacía | especificación de la que sale el tipo |
| `contenedor` | booleano | `false` | (informativo en esta entrega: todo resultado contiene lo que empieza dentro de él) |
| `tamano_min`, `tamano_max` | entero o `"N B/KiB/MiB/GiB/TiB"` | 1 y 1 GiB | `min ≤ max` |
| `calculador` | cadena | ninguno | `jpeg`, `png`, `gif`, `pdf`, `zip`, `ole`, `bmff`, `riff` |
| `[[tipo.cabecera]]` `patron` | patrón | obligatoria | al menos una cabecera por tipo; varias = alternativas |
| `desplazamiento` | entero o `[min, max]` | 0 | `max + longitud máxima ≤ 4096` |
| `[tipo.pie]` `patron` | patrón | obligatoria | no se combina con `calculador` ni con `campo_tamano` |
| `regla` | `primero` \| `ultimo` | `primero` | |
| `incluir` | booleano | `true` | el pie forma parte del fichero |
| `busqueda_max` | tamaño | `tamano_max` | |
| `[tipo.campo_tamano]` `desplazamiento` | entero | obligatoria | `desplazamiento + ancho ≤ 4096` |
| `ancho` | 1, 2, 4 u 8 | obligatoria | |
| `orden` | `le` \| `be` | `le` | |
| `escala`, `ajuste` | enteros | 1 y 0 | tamaño = valor × escala + ajuste (≥ 0) |

Errores de carga (`LoadErrorKind`, con fichero y línea): sintaxis, patrón no válido, campo que falta,
tipo de valor erróneo, clave o tabla desconocida, identificador no válido o repetido, extensión,
calculador o categoría desconocidos, tamaño no válido, `tamano_min > tamano_max`, firma fuera de los
4096 bytes, tipo sin cabecera, pie o campo combinados con un calculador, versión de esquema. En la
biblioteca integrada cualquier error es fatal (una prueba lo garantiza); en un fichero de usuario el
tipo con error se descarta y los demás se cargan. Aviso `DisabledHeader`: una cabecera **no fiable**
de un tipo **sin calculador** se carga desactivada (nunca produciría un resultado confirmado).

### Patrones

```text
patron   = elemento { elemento } ;
elemento = byte | mascara | comodin | salto | texto | rango ;
byte     = HEX HEX ;                       4B
mascara  = HEX HEX "/" HEX HEX ;           valor/máscara: 02/03 fija los dos bits bajos
comodin  = "??" ;                          un byte cualquiera
salto    = "{" NUM [ "," NUM ] "}" ;       de n a m bytes cualesquiera (suma de máximos ≤ 64)
texto    = [ "i" ] '"' { CARACTER } '"' ;  ASCII imprimible; con i, sin distinguir mayúsculas
rango    = "[" HEX HEX "-" HEX HEX "]" ;   un byte dentro del intervalo
```

Dentro de un texto, `\"` y `\\`. Un patrón no puede empezar ni terminar con un salto, debe fijar algún
bit y abarcar como mucho 4096 bytes. Errores tipados con columna (`PatternError`).

**Fuerza** (`bits_fijos`): suma de los bits fijados por los elementos en posición fija (antes del
primer salto variable); la máscara cuenta sus bits, una letra sin mayúsculas cuenta 7, comodines,
rangos y saltos no cuentan. **Fiable** si `bits_fijos ≥ 32` y los valores fijados no son todos
iguales. Una cabecera no fiable nunca cierra otro fichero y solo produce resultado si su calculador la
confirma.

## Barrido

Granularidad (`--mode`): `sector` (por defecto: cada sector del origen), `cluster:TAMAÑO[:ORIGEN]`
(inicios de clúster; el tamaño debe ser múltiplo del sector) o `byte` (cada byte: ficheros no
alineados o incrustados). La granularidad solo fija dónde puede **empezar** un fichero; calculadores
y pies trabajan siempre por bytes.

Emparejador: las cabeceras de desplazamiento fijo se agrupan por la posición de su primer byte
totalmente fijo (sonda) en tablas de 256 entradas; las de desplazamiento variable `[min, max]` se
buscan en `[p + min, p + min + g − 1] ∩ [p + min, p + max]` (g = granularidad), con lo que cada
aparición se atribuye a un solo inicio (en modo byte, `p = aparición − min`). Un tipo da como mucho un
acierto por posición; en la misma posición, en el orden de la biblioteca.

Los aciertos se resuelven en orden:

1. Si empieza dentro de un resultado ya decidido, no es independiente (`inside_other`): entradas de
   un ZIP, miniaturas Exif, ficheros dentro de otro de tamaño exacto. Con `embedded` (`--embedded`),
   si su calculador lo confirma entero dentro del padre, se registra como **hijo** (`parent`).
2. El calculador valida y mide. Rechazo en el primer bloque → descartado (`rejected`), salvo
   `keep_invalid`, que lo registra marcado `invalido` (sin contener a otros).
3. Si el tamaño depende de lo que hay detrás (pie, siguiente firma, máximo, estructura rota o bytes
   ilegibles) se espera al **límite**: el siguiente acierto validado que sea fiable o cuyo final esté
   verificado, o a que el barrido pase el horizonte del tipo (`tamano_max`, la distancia de búsqueda
   del pie o el punto de rotura).

## Tamaño

| Origen (`size_source`) | Cuándo | Marca |
|---|---|---|
| `estructura` | Recorrido del formato | `fin_verificado` si termina en su marca de fin (o estructura completa coherente); si no, `tamano_estimado` |
| `campo` | Campo de tamaño (RIFF, `campo_tamano`) | `fin_verificado` si el recorrido interno encaja exactamente (RIFF); si no, `tamano_estimado` |
| `pie` | Firma de fin (`[tipo.pie]`, PDF con `%%EOF` regla `ultimo` y fin de línea) | `fin_verificado` |
| `siguiente_firma` | Hasta el límite (formato sin tamaño interno, rotura ilegible o pie no encontrado) | `sin_fin` |
| `maximo` | `tamano_max`, recortado al final del área | `sin_fin` |

Reglas: una estructura que se rompe tras el primer bloque se recorta al último punto coherente (o al
límite si llega antes) y se marca `probablemente_fragmentado` con `broken_at` y el motivo; una que pasa
del final del área se recorta ahí con el motivo «truncado»; una que supera `tamano_max` se recorta al
máximo (`excede_maximo`); una menor que `tamano_min` se rechaza.

### Calculadores

| Calculador | Tipos | Recorrido | Validación de primer bloque | Fin verificado |
|---|---|---|---|---|
| `jpeg` | jpeg | Segmentos con longitud; tras cada SOS, datos entrópicos hasta un marcador que no sea `FF00`, `FFD0`-`FFD7` ni relleno `FF`; admite varios barridos (progresivo) | Dos segmentos coherentes; SOF antes de SOS | EOI tras al menos un barrido |
| `png` | png | Trozos longitud + tipo + datos + CRC-32 | IHDR de 13 bytes con valores válidos y CRC correcto | IEND |
| `gif` | gif | Descriptor de pantalla, paletas, imágenes y extensiones con subbloques | Pantalla e imagen de tamaño no nulo, código LZW 2 a 8 | Trailer `3B` |
| `pdf` | pdf | Pie `%%EOF` (regla `ultimo`) hasta el límite y fin de línea | `%PDF-d.d` (con hasta 1024 bytes previos en la firma) | Pie encontrado |
| `zip` | zip (docx, xlsx, pptx, odt, ods, odp por contenido) | Cabeceras locales (ZIP64, descriptores), directorio central, ZIP64, EOCD con comentario; CRC-32 de las entradas almacenadas | Primera cabecera local coherente | EOCD coherente con el directorio |
| `ole` | ole (doc, xls, ppt, msg por el directorio) | FAT por DIFAT; tamaño = (mayor sector no libre + 2) × sector | Cabecera CFB v3/v4 | FAT completa y raíz `Root Entry` |
| `bmff` | mp4 (mov, m4a, heic, avif, 3gp por la marca de `ftyp`), mov | Cajas de nivel superior conocidas (`largesize`; tamaño 0 → sin tamaño interno) | Primera caja (ftyp de 16 a 4096 bytes con marca imprimible) | Nunca (sin marca de fin) |
| `riff` | avi (con segmentos AVIX), wav, webp | `8 + tamaño` y recorrido de los trozos de primer nivel | Tamaño ≥ 12 y primer trozo coherente | Trozos que encajan exactamente |

### Sectores ilegibles (INV-02 §7.10)

- Cabecera ilegible: el inicio no se intenta (`unverifiable_starts`).
- Ilegible en el primer bloque de un acierto: si la cabecera es fiable, resultado con
  `ilegible`, tamaño por pie, siguiente firma o máximo; si no es fiable, descartado
  (`unverifiable_hits`).
- Ilegible a mitad de un recorrido **no saltable** (JPEG, PNG, GIF, ZIP, OLE): el tamaño pasa al pie
  (si el tipo lo tiene), a la siguiente firma o al máximo, con `unreadable_at`.
- **Saltable** (ISO BMFF, RIFF): el recorrido solo lee cabeceras y conserva el tamaño exacto.
- Estado de los datos (`data_state`): `integro` (fin verificado y todos los bytes fiables),
  `integro_no_verificable` (todo fiable sin fin verificado), `parcial` (algún byte no fiable dentro) y
  `no_determinado` (barrido cancelado antes del final del resultado o registro de sectores no fiables
  desbordado, más de 1 000 000 de tramos).

## Resultados

Campos de `Finding`: `offset`, `length`, `type_id`, `extension`, `category`, `reliable`,
`size_source`, `end_verified`, `mark`, `probably_fragmented`, `broken_at`, `broken_reason`,
`unreadable_at`, `exceeds_max`, `invalid`, `interrupted`, `parent`, `untrusted_bytes`, `data_state` y
`name`. Anomalías (códigos estables): `probablemente_fragmentado`, `ilegible`, `excede_maximo`,
`invalido`, `barrido_interrumpido`.

Nombre determinista por posición: `raw_<desplazamiento en hexadecimal de 12 dígitos>.<ext>` (p. ej.
`raw_000000001800.jpg`); un hijo incrustado añade `_en_raw_<desplazamiento del padre>`.

Progreso cada página (1 MiB): bytes barridos, aciertos, resultados, pendientes e inicios no
verificables. Cancelación entre páginas y dentro de las lecturas: el resultado parcial tiene estado
`cancelado`, los pendientes ya analizados se cierran sin leer más con `barrido_interrumpido` y los no
analizados se cuentan en `not_sized`.

## Exportación (`mr_api::raw_export`, `--export DIR`)

- La carpeta se valida y se crea con `mr_recover::dest::prepare_root` y `ApiSink` (nunca el origen,
  uno de sus segmentos o ficheros externos, ni algo dentro de ellos, ni una ruta de dispositivo ni un
  punto de reanálisis). Cada subcarpeta se comprueba con `check_contained`.
- Cada fichero se escribe en `DIR/<categoría>/<extensión>/<nombre>` con `create_output` (que aplica
  `check_output_path`; temporal y publicación). Nunca se sustituye un fichero existente: queda como
  `exists`.
- Los bytes de sectores no fiables se escriben con el patrón de relleno, se cuentan y se listan en
  `<nombre>.mrbad` (tramos relativos al fichero); el SHA-256 lleva su ámbito: `contenido` o
  `escrito_con_relleno`.

## CLI

```text
memrescue-cli raw-scan <imagen> [--mode sector|byte|cluster:TAMAÑO[:ORIGEN]] [--types LISTA]
                       [--categories LISTA] [--signatures F]... [--embedded] [--keep-invalid]
                       [--max-results N] [--retries N] [--export DIR] [--json] [ORIGEN]
```

Las opciones de ORIGEN (`--partition`, `--range`, `--found`, `--split`...) son las de los demás
comandos; los desplazamientos son relativos al origen abierto. Salida JSON:
`{"status", "granularity", "stats": {...}, "findings": [...], "export": null | {"destination",
"cancelled", "files": [{"offset", "path", "status": written|exists|error, "error", "bytes",
"untrusted_bytes", "sha256", "hash_scope"}]}}`. Códigos de salida: 0 todo íntegro; 3 sectores no
fiables o algún resultado no íntegro; 2 uso; 1 error (también errores de exportación o cancelación).

## Pruebas

- Unitarias (`core/mr-raw/src`): cada elemento de la gramática y sus errores con columna; fiabilidad;
  comparación frente a una búsqueda ingenua sobre datos pseudoaleatorios; carga de firmas con errores
  por línea y tipos de usuario inválidos que no bloquean al resto; lector por páginas (primer byte no
  fiable, sector intermitente que sigue no fiable, cancelación); cada calculador con fichero válido,
  truncado, roto a mitad, ilegible y rechazado (y `largesize`, tamaño 0, AVIX, OOXML/ODF, CFB);
  barrido por clúster, cancelación con resultado parcial, firmas de usuario con pie `primero`/`ultimo`,
  campo de tamaño y siguiente firma, relleno que imita una firma, cero falsos positivos sobre 4 MiB
  pseudoaleatorios en modo sector y byte, contenidos y límite de resultados.
- Corpus sintético con oráculo independiente (`core/mr-raw/tests/corpus.rs`): el generador
  `tests/generators/gen_raw_corpus.py` (solo biblioteca estándar de Python: zlib, zipfile, wave)
  construye una imagen con ficheros contiguos de cada formato, un PNG sobrescrito por un JPEG, un ZIP
  truncado al final, cabeceras falsas, un GIF no alineado y tres sectores ilegibles (cabecera de un
  PNG, datos de un JPEG y `mdat` de un MP4). La prueba exige, en modo sector y en modo byte,
  exactamente los resultados del manifiesto (posición, longitud, tipo, extensión, SHA-256, marca,
  estado y fragmentación) y ninguno más; además la miniatura Exif como hija con `embedded` y el
  determinismo con otra caché.
- `mr-api` (tarea, exportación con relleno y `.mrbad`, destino dentro del origen rechazado, nunca se
  sustituye) y CLI (`cli/tests/raw.rs`: texto, JSON, selección, `--range`, exportación, firmas de
  usuario con error por línea y errores de uso).
