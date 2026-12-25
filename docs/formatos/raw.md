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
3. **Memoria y trabajo acotados**: caché de páginas de tamaño fijo (32 × 1 MiB por defecto); cola solo
   con los aciertos validados que esperan detrás de un límite (los rechazados se descartan al
   examinarlos), con un máximo (`max_pending`, 262 144): al superarlo, el fichero que espera se cierra
   donde llegó el barrido, sin verificar y con `barrido_interrumpido`, y se cuenta en `forced`; un
   máximo de resultados (`max_findings`, 1 000 000 por defecto, estado `limite_de_resultados` al
   alcanzarlo). Los recorridos que saltan de cabecera en cabecera (ISO BMFF, RIFF, segmentos JPEG,
   FAT) gastan de un presupuesto proporcional al área; agotado, cada uno da como mucho 256 pasos y
   queda sin verificar. Los tamaños leídos del disco se suman con comprobación de desbordamiento.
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

1. Si empieza dentro de un resultado con el **final verificado**, o de la parte de otro recorrida sin
   saltos y coherente, no es independiente (`inside_other`): entradas de un ZIP, miniaturas Exif,
   imágenes de un PDF. Con `embedded` (`--embedded`), si su calculador lo mide entero dentro del
   padre, se registra como **hijo** (`parent`). Un tamaño **sin verificar** (campo, cajas o trozos
   saltados sin mirarlos, recortes, siguiente firma, máximo) no oculta nada: los aciertos que el
   validador acepta dentro de él son resultados independientes, aunque se solapen (un WAV con tamaño
   `FFFFFFFF`, un MP4 borrado cuyo `mdat` se reutilizó). Excepciones, contadas en `inside_other`: las
   cajas del propio ISO BMFF (`moov`, `mdat` y `wide` también son firmas), un segundo tipo en la misma
   posición y la entrada de un ZIP en la que este se rompió, si no tiene nada coherente propio.
2. El calculador valida y mide. Rechazo en el primer bloque → descartado (`rejected`), salvo
   `keep_invalid`, que lo registra marcado `invalido` (sin contener a otros).
3. Si el tamaño depende de lo que hay detrás (pie, siguiente firma, máximo, estructura rota o bytes
   ilegibles) se espera al **límite**: el siguiente acierto validado que sea fiable o cuyo final esté
   verificado, o a que el barrido pase el horizonte del tipo (`tamano_max`, la distancia de búsqueda
   del pie o el punto de rotura). Un JPEG no cierra un PDF ni una caja ISO BMFF cierra el fichero al
   que pertenece.

## Tamaño

| Origen (`size_source`) | Cuándo | Marca |
|---|---|---|
| `estructura` | Recorrido del formato | `fin_verificado` si termina en su marca de fin (o estructura completa coherente); si no, `tamano_estimado` |
| `campo` | Campo de tamaño (RIFF, `campo_tamano`) | `fin_verificado` si el recorrido interno encaja exactamente (RIFF); si no, `tamano_estimado` |
| `pie` | Firma de fin (`[tipo.pie]`; PDF: `%%EOF` y fin de línea) | `fin_verificado`; `tamano_estimado` si la búsqueda saltó un sector no fiable que pudo contener el pie verdadero (`unreadable_at`), si la regla `ultimo` quedó cortada por una firma no fiable o si el PDF no supera su validación |
| `siguiente_firma` | Hasta el límite (formato sin tamaño interno, rotura ilegible o pie no encontrado) | `sin_fin` |
| `maximo` | `tamano_max`, recortado al final del área | `sin_fin` |

Reglas: una estructura que se rompe tras el primer bloque se recorta al último punto coherente (o al
límite si llega antes) y se marca `probablemente_fragmentado` con `broken_at` y el motivo; si lo
coherente no llega a `tamano_min` (se rompe en su primer trozo o entrada), no se descarta: se extiende
hasta el final declarado de ese elemento (o el límite, si llega antes) y `broken_at` indica dónde deja
de ser coherente; una que pasa
del final del área se recorta ahí con el motivo «truncado»; una que supera `tamano_max` se recorta al
máximo (`excede_maximo`); cualquier otra menor que `tamano_min` se rechaza.

### Calculadores

| Calculador | Tipos | Recorrido | Validación de primer bloque | Fin verificado |
|---|---|---|---|---|
| `jpeg` | jpeg | Segmentos con longitud; tras cada SOS, datos entrópicos hasta un marcador que no sea `FF00`, `FFD0`-`FFD7` ni relleno `FF`; admite varios barridos (progresivo) | Dos segmentos coherentes; SOF antes de SOS | EOI tras al menos un barrido |
| `png` | png | Trozos longitud + tipo + datos + CRC-32 | IHDR de 13 bytes con valores válidos y CRC correcto | IEND |
| `gif` | gif | Descriptor de pantalla, paletas, imágenes y extensiones con subbloques | Pantalla e imagen de tamaño no nulo, código LZW 2 a 8 | Trailer `3B` |
| `pdf` | pdf | Cada `%%EOF` hasta el primero coherente sin continuación (ver abajo); si ninguno lo es, el último antes del límite | `%PDF-d.d` (con hasta 1024 bytes previos en la firma) | `startxref` coherente y sin continuación |
| `zip` | zip (docx, xlsx, pptx, odt, ods, odp por contenido) | Cabeceras locales (ZIP64, descriptores), directorio central, ZIP64, EOCD con comentario; CRC-32 de las entradas almacenadas | Primera cabecera local coherente | EOCD coherente con el directorio (admite el bloque de firma de un APK antes del directorio) |
| `ole` | ole (doc, xls, ppt, msg por el directorio) | FAT por DIFAT; tamaño = (mayor sector no libre + 2) × sector | Cabecera CFB v3/v4 | FAT completa y coherente (cada sector de FAT marcado `FATSECT` y sin repetir, entradas especiales o dentro del rango en uso, cadena del directorio hasta `ENDOFCHAIN`) y raíz `Root Entry`; una FAT incoherente es una estructura rota |
| `bmff` | mp4 (mov, m4a, heic, avif, 3gp por la marca de `ftyp`), mov | Cajas de nivel superior conocidas (`largesize`; tamaño 0 → sin tamaño interno) | Primera caja (ftyp de 16 a 4096 bytes con marca imprimible) | Nunca (sin marca de fin) |
| `riff` | avi (con segmentos AVIX), wav, webp | `8 + tamaño` y recorrido de los trozos de primer nivel | Tamaño ≥ 12 y primer trozo coherente | Trozos que encajan exactamente, en todos los segmentos; una cabecera ilegible donde podría empezar otro `AVIX` lo impide |

### Final de un PDF (ISO 32000-1 §7.5.5, §7.5.6 y anexo F)

Un `%%EOF` se acepta como final de una revisión si el `startxref` anterior lleva (relativo a la
cabecera, o al inicio del fichero si hay bytes previos) a una tabla `xref` o a un objeto `/XRef`
situado después del `%%EOF` anterior; en un PDF linealizado, si `/L` coincide con la longitud. El
final queda **verificado** cuando detrás no continúa el fichero (otro objeto, `xref` o comentario). Si
continúa, o no se puede leer, y no aparece otra revisión coherente, el tamaño es el de la última
coherente, `tamano_estimado`, con `unreadable_at` si se saltó un sector. La búsqueda no se detiene en
firmas ajenas (imágenes y adjuntos sin comprimir) y cruza como mucho 16 cabeceras `%PDF-`.

Bytes previos a la cabecera: en modo `sector` y `cluster` el resultado empieza en el inicio candidato
más cercano por delante de `%PDF-`, así que con menos de un sector (o clúster) previo se conserva
entero, y los bytes previos que no eran del fichero también quedan dentro. Con más, empieza en el
sector de la cabecera. En modo `byte` empieza siempre en `%PDF-`.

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
  `<nombre>.mrbad` (tramos relativos al fichero), que se publica **antes** que los datos. Si ya hay un
  `.mrbad` con ese nombre sin su fichero, el resultado es `error` y no se escribe nada; el SHA-256 lleva su ámbito: `contenido` o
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
fiables, algún resultado no íntegro, algún fichero exportado con relleno (un sector puede fallar solo
al releerlo) o barrido detenido en el máximo de resultados; 2 uso; 1 error (también errores de exportación o cancelación).

## Pruebas

- Unitarias (`core/mr-raw/src`): cada elemento de la gramática y sus errores con columna; fiabilidad;
  comparación frente a una búsqueda ingenua sobre datos pseudoaleatorios; carga de firmas con errores
  por línea y tipos de usuario inválidos que no bloquean al resto; lector por páginas (primer byte no
  fiable, sector intermitente que sigue no fiable, cancelación); cada calculador con fichero válido,
  truncado, roto a mitad, ilegible y rechazado (y `largesize`, tamaño 0, AVIX, OOXML/ODF, CFB);
  barrido por clúster, cancelación con resultado parcial, firmas de usuario con pie `primero`/`ultimo`,
  campo de tamaño y siguiente firma, relleno que imita una firma, cero falsos positivos sobre 4 MiB
  pseudoaleatorios en modo sector y byte, contenidos y límite de resultados.
- Regresiones de la revisión independiente (`core/mr-raw/src/regression_tests.rs`): PDF plano y
  linealizado con un JPEG dentro, truncado, con una copia detrás, con el `%%EOF` final ilegible y con
  bytes previos; tamaños sin verificar que no ocultan otros ficheros; cajas propias en modo byte;
  rotura en el primer elemento; tamaños cerca de 2^64; cola y trabajo acotados con imágenes hostiles.
- Corpus sintético con oráculo independiente (`core/mr-raw/tests/corpus.rs`): el generador
  `tests/generators/gen_raw_corpus.py` (solo biblioteca estándar de Python: zlib, zipfile, wave)
  construye una imagen con ficheros contiguos de cada formato (también PDF, plano y linealizado, con un
  JPEG alineado dentro), un PNG sobrescrito por un JPEG, un ZIP
  truncado al final, cabeceras falsas, un GIF no alineado y tres sectores ilegibles (cabecera de un
  PNG, datos de un JPEG y `mdat` de un MP4). La prueba exige, en modo sector y en modo byte,
  exactamente los resultados del manifiesto (posición, longitud, tipo, extensión, SHA-256, marca,
  estado y fragmentación) y ninguno más; además la miniatura Exif como hija con `embedded` y el
  determinismo con otra caché.
- `mr-api` (tarea, exportación con relleno y `.mrbad`, destino dentro del origen rechazado, nunca se
  sustituye) y CLI (`cli/tests/raw.rs`: texto, JSON, selección, `--range`, exportación, firmas de
  usuario con error por línea y errores de uso).
