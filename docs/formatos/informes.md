# Informes de la recuperación (versión 1)

Generador: `core/mr-report` (`report.rs`, lector en `reader.rs` y `model.rs`). Issue #27 (M4; paridad
RC-10 a RC-13); diseño en INV-01 §7.10 y decisión en ADR-030. Entrada: el **diario** de una
recuperación ([`diario-recuperacion.md`](diario-recuperacion.md)), la única fuente: ningún informe
vuelve a leer el origen.

## Lectura del diario

El diario es una entrada no confiable. Antes de escribir nada se valida entero:

- Primera línea `cabecera` con `version` 1 (otra versión: error `report_journal_version`); sin marca
  BOM; cada línea UTF-8, JSON estricto (enteros sin signo de 64 bits, sin claves repetidas, sin
  sustitutos sueltos, anidamiento máximo 32) y de 64 MiB como máximo.
- Cada campo documentado con su tipo y cada código de la versión (estados, acciones, categorías,
  decisiones de conflicto). Los campos desconocidos se ignoran.
- Coherencia: `bytes_no_fiables` es la suma de los estados no fiables; `lba_origen` = `lba_volumen` de
  la cabecera + `lba` en tramos y extensiones; extensiones dentro del flujo, en orden y sin solaparse;
  hashes de 8, 32, 40 y 64 dígitos hexadecimales en minúsculas; ámbito `no_calculado` sin valores;
  **ámbito `contenido` imposible con bytes no fiables o con un estado distinto de `integro` o
  `integro_no_verificable`**; partes con el ámbito del conjunto.
- Una sola línea `fin`, la última, con `lineas` igual al número de líneas y, si existe,
  `resumen_sha256` igual al SHA-256 de las líneas anteriores (con sus saltos de línea).

Cualquier fallo es un error (`report_journal_malformed`, `report_journal_truncated`,
`report_journal_tampered`, `report_journal_line_too_long`) y no deja ningún fichero de salida. Si el
diario cambia entre las pasadas de un informe: `report_journal_changed`.

| Situación | Resultado |
|---|---|
| `fin` con `estado` `completa` | `recuperacion` = `completa` |
| `cancelada` o `fallida` | Informes completos de lo procesado, marcados `cancelada` / `fallida` (con el motivo) |
| Sin línea `fin` (ejecución interrumpida) | Error salvo con `--allow-incomplete` (`allow_incomplete`, `MR_REPORT_ALLOW_INCOMPLETE`): `incompleta`, sin totales del motor, una línea final cortada se descarta y se dice cuántos bytes |
| `integridad_diario` | `verificada` (líneas y SHA-256), `solo_lineas` (diario de #26, sin `resumen_sha256`), `sin_verificar` (sin `fin`) |

## Hashes y ámbito (regla de #27)

Los valores CRC-32, MD5, SHA-1 y SHA-256 son los del diario, calculados por el motor sobre los bytes
**escritos**. Nunca aparecen sin su ámbito:

| Ámbito | Significado | Dónde aparece el valor |
|---|---|---|
| `contenido` | Ningún tramo no fiable: hash del contenido del fichero | Columnas `*_contenido`; «Hashes del CONTENIDO» en TXT; columna «Hashes del contenido» en HTML; SHA-256 en la lista de texto |
| `escrito_con_relleno` | Hay tramos no fiables (con el patrón de relleno o, si se pidió, los bytes actuales del disco): identifica el fichero escrito y **no** es el hash del original | Solo columnas `*_escrito_con_relleno`; «Hashes de lo ESCRITO CON RELLENO (... NO son los del fichero original)» en TXT; columna propia en HTML; **nunca** en la lista de texto |
| `no_calculado` | Omitido, cancelado o con error | Ningún valor |

Un fichero `integro_no_verificable` (borrado sin tramos no fiables) tiene ámbito `contenido`; los
informes TXT y HTML añaden una nota: es el hash de los bytes leídos, cuya procedencia no se puede
comprobar.

## Formatos

| Código (CLI) | ABI | Nombre por defecto | Contenido |
|---|---|---|---|
| `txt` | `MR_REPORT_FORMAT_TXT` (1) | `<diario>-informe.txt` | Informe de texto (RC-10) |
| `list` | `_LIST` (7) | `<diario>-lista.txt` | Lista de texto de ancho fijo (RC-11) |
| `csv` | `_CSV` (2) | `<diario>-lista.csv` | Lista CSV, una fila por flujo (RC-11) |
| `html` | `_HTML` (3) | `<diario>-informe.html` | Informe y lista HTML (RC-10, RC-12) |
| `sectors` | `_SECTORS` (4) | `<diario>-sectores.csv` | Lista de sectores: extensiones en disco (RC-13) |
| `ranges` | `_RANGES` (8) | `<diario>-tramos.csv` | Tramos no fiables con su LBA (errores de E/S por fichero) |
| `lba-index` | `_LBA_INDEX` (5) | `<diario>-indice-lba.csv` | Extensiones ordenadas por LBA del origen (D33) |
| `mapfile` | `_MAPFILE` (6) | `<diario>-dominio.map` | Mapa de dominio de ddrescue (clonado parcial, G2) |

`<diario>` es el nombre del diario sin `.jsonl`. Todos los formatos son deterministas: el mismo
diario da los mismos bytes salvo la fecha de generación (una línea en TXT, lista, HTML y mapa), que se
puede fijar (`--generated-at`, `generated_at`). Orden de las filas: el del diario (el de la
recuperación), salvo el índice por LBA y el mapa.

### Texto común: escape

Los nombres vienen del disco analizado y pueden ser hostiles. En TXT, lista, HTML y mapa, cada
carácter de control C0/C1, DEL, marca o formato bidireccional (U+061C, U+200E, U+200F, U+202A a
U+202E, U+2066 a U+2069), separador de línea o párrafo, espacio de anchura cero y U+FEFF se muestra
como `[U+XXXX]`: ningún nombre parte una línea ni invierte lo que se ve. El CSV conserva el texto
exacto (RFC 4180). El diario conserva siempre el nombre original (`nombre`, `nombre_utf16`).

### Informe TXT (`txt`)

UTF-8 con BOM (sin ella con `--no-bom`), fin de línea CRLF. Secciones:

1. **Cabecera**: estado de la recuperación, diario (nombre y SHA-256 del fichero), integridad del
   diario, motor, ejecución, inicio y fin, origen (ruta, descripción, tamaño, tamaño de sector),
   volumen (sistema de archivos, clúster, LBA de inicio), destino y sus capacidades, política de
   conflictos, estados que se escriben, relleno (hexadecimal y ASCII), opciones, selección, filtro,
   plan y fecha de generación.
2. **Resumen** (recalculado de las líneas, sin fiarse de `fin`): ficheros por estado final (y
   escritos), ficheros y directorios por acción, flujos por ámbito de hash, bytes escritos, no fiables
   y con relleno, tramos (con y sin LBA, listas truncadas), extensiones y sectores en disco, errores,
   conflictos, renombrados, nombres cambiados y rutas largas; y los **totales del motor** de `fin`.
3. **Notas**: el significado de los ámbitos y, si procede, `integro_no_verificable`, rutas de más de
   259 caracteres, listas truncadas y flujos sin extensiones.
4. **Ficheros y directorios**: por entrada, línea del diario, ruta virtual, nombre original si el de
   destino cambió (con el UTF-16 si tiene unidades sueltas), destino, categoría, estado (e inicial),
   acción, tamaño, registro MFT, conflicto, marca `.mrbad`, ruta larga, error; por flujo, tamaños,
   bytes por estado, extensiones en disco (número, sectores y LBA del origen entre las que están),
   hashes con su ámbito, partes con sus hashes, número de tramos y error.
5. **Tramos no fiables**: por flujo, cada tramo con desplazamiento, longitud, estado, relleno y LBA del
   volumen y del origen (o «sin LBA»).

### Lista de texto (`list`)

UTF-8 con BOM, CRLF. Cabecera (título, diario con su SHA-256, estado e integridad, fecha) y una nota sobre los
hashes; después una fila por flujo (por entrada sin flujos, una fila) con columnas de ancho fijo:
línea (8, a la derecha), tipo (`fich`/`dir`), estado (22), acción (20), tamaño (15, a la derecha),
bytes no fiables (15, a la derecha), ámbito (19), **SHA-256 del contenido** (64; `-` si el ámbito no
es `contenido`) y la ruta (virtual, con `:flujo` en los flujos alternativos) al final, sin límite.

### Lista CSV (`csv`)

RFC 4180: separador `,`, CRLF, comillas dobles solo si el campo tiene `,`, `"`, CR, LF o espacios al
principio o al final (comillas duplicadas dentro). UTF-8 con BOM. **Protección contra fórmulas** (por
defecto; `--no-formula-guard` la quita): un texto que empieza por `=`, `+`, `-`, `@`, tabulador, CR o
sus formas de anchura completa lleva delante un apóstrofo (`'`); solo en columnas de texto, nunca en
números. Booleanos `true`/`false`; vacío = sin valor. Una fila por flujo; los directorios sin flujos
y los ficheros sin flujos (omitidos) tienen una fila con las columnas de flujo vacías y ámbito
`no_calculado`.

| Columnas | Contenido |
|---|---|
| `linea`, `tipo` | Línea del diario; `fichero` o `directorio` |
| `ruta_virtual`, `nombre`, `nombre_utf16`, `nombre_cambiado` | Ruta y nombre originales; unidades UTF-16 si tiene sueltas; el nombre de destino difiere |
| `flujo`, `forma`, `destino` | Nombre del flujo (vacío = principal), forma y ruta relativa escrita |
| `categoria`, `borrado`, `registro`, `secuencia` | Del árbol virtual |
| `estado_inicial`, `estado`, `accion` | Ficheros: estado de los datos antes y después; acción |
| `tamano`, `bytes_escritos` | Tamaño del flujo y bytes escritos |
| `bytes_data` ... `bytes_possibly_overwritten` | Bytes por estado de tramo (8 columnas, orden de `bytes_por_estado`) |
| `bytes_no_fiables`, `bytes_relleno`, `tramos_no_fiables`, `tramos_truncados`, `partes` | Recuentos |
| `extensiones`, `sectores_en_disco`, `extensiones_truncadas` | Extensiones en disco (vacío en diarios sin ellas) |
| `ambito_hash` | `contenido`, `escrito_con_relleno` o `no_calculado` |
| `crc32_contenido`, `md5_contenido`, `sha1_contenido`, `sha256_contenido` | Solo con ámbito `contenido` |
| `crc32_escrito_con_relleno` ... `sha256_escrito_con_relleno` | Solo con ámbito `escrito_con_relleno` |
| `conflicto_decision`, `conflicto_motivo`, `conflicto_nombre_pedido` | Conflicto de nombre |
| `marca_incompleto`, `ruta_larga`, `modificacion` | `.mrbad`, ruta de más de 259 caracteres, fecha ISO |
| `error`, `error_flujo` | `clase / código: mensaje` de la entrada y del flujo |
| `recuperacion`, `integridad_diario` | Estado de la recuperación y del diario (en cada fila) |

### Informe HTML (`html`)

Un solo fichero UTF-8 autónomo: sin scripts, enlaces ni recursos externos, con
`Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'`; todo el texto escapado
(`& < > " '`) y con los caracteres ocultos visibles. Contenido: banda de estado (recuperación e
integridad, con texto además del color), tabla de cabecera, tablas de resumen, notas, tabla de
ficheros (una fila por flujo, en el orden de la recuperación: línea, tipo, ruta virtual y nombre
original si cambió, flujo, destino, categoría, estado, acción, tamaño, bytes no fiables, extensiones
en disco, ámbito, **hashes del contenido** y **hashes de lo escrito con relleno** en columnas
separadas, conflicto, error) y tabla de tramos no fiables con su LBA.

### Lista de sectores (`sectors`, RC-13)

CSV como la lista. Una fila por **extensión en disco** de cada flujo (los sectores del origen donde
están sus datos), en el orden del diario; sirve para clonar solo lo recuperado o para saber dónde está
cada fichero. Las extensiones se fusionan si son contiguas en el flujo y en el disco.

`linea`, `ruta_virtual`, `flujo`, `destino`, `desplazamiento` y `longitud` (bytes del flujo),
`lba_volumen`, `lba_origen`, `lba_origen_fin` (último sector, incluido), `sectores`, `byte_origen`
(`lba_origen` × `tamano_sector`; vacío si el tamaño de sector es desconocido, 0), `tamano_sector`,
`bytes_no_fiables` y `estados_no_fiables` (tramos no fiables listados que caen en la extensión,
estados separados por `;`), `extensiones_truncadas`, `tramos_truncados`, `estado_fichero`,
`accion`, `recuperacion`, `integridad_diario`.

Los datos residentes, dispersos, comprimidos o no leídos no tienen extensión. Un diario sin
`extensiones` (de #26) da la lista vacía y los informes lo indican.

### Tramos no fiables (`ranges`)

CSV como la lista; una fila por tramo no fiable del diario: `linea`, `ruta_virtual`, `flujo`,
`destino`, `desplazamiento`, `longitud`, `estado`, `relleno`, `lba_volumen`, `lba_origen`,
`lba_origen_fin`, `sectores`, `byte_origen`, `tamano_sector` (LBA vacías si el tramo no está en
disco), `tramos_truncados`, `estado_fichero`, `recuperacion`, `integridad_diario`.

### Índice por LBA (`lba-index`)

Las filas de la lista de sectores ordenadas por `lba_origen` (desempate: línea, flujo, extensión),
con las columnas `lba_origen`, `lba_origen_fin`, `sectores`, `byte_origen`, `tamano_sector`,
`lba_volumen`, `ruta_virtual`, `flujo`, `destino`, `desplazamiento`, `longitud`, `bytes_no_fiables`,
`estados_no_fiables`, `linea`, `extensiones_truncadas`, `tramos_truncados`, `estado_fichero`, `accion`,
`recuperacion`, `integridad_diario`. La ordenación es externa: hasta `sort_memory_records`
registros (262 144, 44 bytes cada uno) en memoria y el resto en tandas temporales en la carpeta de la
salida, creadas en exclusiva y borradas al terminar; cada línea se relee del diario comprobando su
CRC-32.

### Consulta inversa (`report --lookup LBA[+N]`, `lookup_lba`, `mr_report_lba_lookup`)

Las extensiones que ocupan algún sector de `[LBA, LBA + N)` del origen, en el orden del diario, con
el estado del tramo no fiable que ocupe esos sectores (o ninguno: datos fiables) y si se escribió con
relleno. Más de 2^20 coincidencias es un error (acotar el rango). Si algún flujo tiene la lista de
extensiones truncada o no tiene extensiones, el resultado lo advierte (`incomplete_lists`).

### Mapa de dominio (`mapfile`)

Formato de mapfile de GNU ddrescue (texto ASCII, LF): comentarios `#` con versión, diario y su
SHA-256, estado, origen y fecha; la línea de estado `0x00000000     +               1`; y bloques
`0xPOS  0xTAMAÑO  ESTADO` en bytes que cubren el origen de 0 a su tamaño sin huecos: `+` = sectores de
las extensiones (fusionadas si se solapan o son contiguas) y `?` = el resto. Con
`ddrescue --domain-mapfile=<mapa> origen copia copia.map` se leen solo los sectores de los ficheros
recuperados. Requiere el tamaño de sector del origen (si el diario da 0, error de opciones).

## Salida

`mr_api::report_generate`, `report_generate_all`, la CLI y la ABI escriben con la política común de
`create_output` (ADR-026): temporal en la misma carpeta y publicación atómica; sin `--overwrite`
(`MR_REPORT_OVERWRITE`) una salida existente es un error (código 2 en la CLI, `MR_ERR_ALREADY_EXISTS`)
y con él se sustituye. Nunca se escribe sobre el diario, el origen que cita su cabecera (si existe) ni,
si se da, el origen abierto con sus segmentos y ficheros externos, ni sobre un dispositivo.
`report_generate_all` (y `recover --report-dir`, `report --report-dir`) genera los ocho formatos en
una carpeta con los nombres por defecto; sin `--overwrite`, si alguno existe no escribe ninguno.

## CLI

```
memrescue-cli report <diario.jsonl> --format FORMATO -o SALIDA [--overwrite] [--no-bom]
                     [--no-formula-guard] [--allow-incomplete] [--generated-at FECHA]
memrescue-cli report <diario.jsonl> --report-dir DIR [--overwrite] [...]
memrescue-cli report <diario.jsonl> --lookup LBA[+N] [--allow-incomplete] [--json]
memrescue-cli recover ... --report-dir DIR [--overwrite]
```

Códigos de `report`: 0 correcto; 3 si la recuperación no terminó completa o el diario no se pudo
verificar entero; 1 si el diario no es válido o falla la escritura; 2 error de uso o salida existente.
`recover --report-dir` mantiene los códigos de `recover`.

## Pruebas

- `core/mr-report/tests/reports.rs`: recuperaciones reales sobre árboles sintéticos con nombres
  hostiles (marcado, comillas, fórmulas, control, bidireccionales): HTML sin etiquetas ni atributos
  ajenos, TXT y lista sin caracteres ocultos; CSV leído con un analizador propio (mismas filas, hashes
  en la columna de su ámbito, protección contra fórmulas); lista de sectores, tramos, índice por LBA
  (también con tandas en disco), consulta inversa sector a sector y mapa de dominio coherentes;
  determinismo; cancelado e incompleto; 13 diarios retocados rechazados sin salida; diario de #26
  aceptado; política de salida; diario sintético de 2000 ficheros en orden inverso en disco.
- `core/mr-ffi/src/report_tests.rs`: la ABI (estructuras, formatos, errores, consulta).
- `cli/tests/report.rs`: extremo a extremo sobre el volumen sintético y, con `--ignored`, contra el
  corpus NTFS: el SHA-256 de cada fichero íntegro de 6 manifiestos coincide con el manifiesto en
  `sha256_contenido` (y los cuatro valores con el fichero escrito), los parciales y sobrescritos solo
  tienen valores en `*_escrito_con_relleno` (con los bytes reasignados, `recovered_sha256`), los
  flujos alternativos dan su SHA-256 y la lista de sectores reproduce los runs del manifiesto
  (también de ficheros fragmentados y en una partición GPT).
