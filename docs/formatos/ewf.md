# EWF-E01 (Expert Witness Compression Format, versión 1): lector de solo lectura

Módulo: `core/mr-image/src/ewf/` (`mr_image::ewf::EwfImage`). Issue #97 (hito M9), ADR-041 e
[INV-11](../investigacion/dmde-fase2/INV-11-ewf.md). Solo lectura; nunca se escribe en un segmento.

## Especificación usada

Joachim Metz, *Expert Witness Compression Format (EWF)*, documento público del proyecto libewf
(<https://github.com/libyal/libewf/blob/main/documentation/Expert%20Witness%20Compression%20Format%20(EWF).asciidoc>,
licencia GFDL). La implementación es original y se basa solo en ese documento y en las observaciones
del corpus (abajo); no se ha leído ni copiado código de libewf (LGPL). Todos los enteros son
little-endian y todas las sumas de control son Adler-32 (RFC 1950, implementación propia en
`parse::adler32`).

- **Cabecera de fichero** (13 bytes): firma `EVF\x09\x0d\x0a\xff\x00`, `0x01`, número de segmento
  (u16, desde 1) y `0x0000`. Las firmas `LVF` (L01), `EVF2` (Ex01) y `LEF2` (Lx01) se reconocen para
  informar de la variante, pero no se abren (`UnsupportedFeature`).
- **Descriptor de sección** (76 bytes): tipo (16 bytes ASCII), desplazamiento de la siguiente
  sección (absoluto en el segmento), tamaño de la sección (descriptor incluido), relleno y Adler-32 de
  los 72 bytes anteriores. Las secciones `next` y `done` apuntan a sí mismas y cierran el segmento.
- **`header2`** (zlib, UTF-16LE con BOM) y **`header`** (zlib, ASCII/Latin-1): metadatos del caso como
  texto con columnas separadas por tabulador (`c` caso, `n` prueba, `a` descripción, `e`
  examinador, `t` notas, `m`/`u` fechas, `av` versión, `ov` plataforma...). Se prefiere `header2`.
- **`volume`/`disk`/`data`** (1052 bytes de datos; Adler-32 en 1048): número de trozos, sectores por
  trozo, bytes por sector, número de sectores, indicadores del medio, nivel de compresión e
  identificador del conjunto (GUID). Se acepta también la forma corta de 94 bytes. Los segmentos
  siguientes al primero llevan `data` con la misma geometría.
- **`sectors`**: los trozos almacenados. Sin compresión, un trozo es `datos + Adler-32 (LE)`; con
  compresión, un flujo zlib que se infla a exactamente el tamaño del trozo (el último trozo es el resto
  del medio).
- **`table`** y su copia **`table2`**: cabecera de 24 bytes (número de entradas, desplazamiento base
  y Adler-32), entradas u32 (bit 31 = comprimido, bits 0-30 = desplazamiento relativo a la base) y
  Adler-32 de las entradas. El tamaño de cada trozo se deduce de la entrada siguiente o del final del
  área `sectors`.
- **`hash`** (MD5, Adler-32 en 32) y **`digest`** (MD5 + SHA-1, Adler-32 en 76): hashes de todo el
  medio calculados por el programa de adquisición.
- **`error2`**: cabecera de 520 bytes (número de entradas, Adler-32 en 516) y entradas (sector
  inicial, número de sectores) con Adler-32 final: sectores que no se pudieron leer al adquirir.
- **Nombres de segmento**: `.E01`-`.E99`, `.EAA`-`.EZZ`, `.FAA`... hasta `.ZZZ` (14 971 segmentos), con
  la caja del primero (`naming.rs`).

## Variantes soportadas

| Variante | Comportamiento |
|---|---|
| E01 de EnCase 2 a 7, FTK Imager y linen (un segmento o varios) | Lectura completa (salvo secciones `sectors` de más de 2 GiB de EnCase 6.7, ver Limitaciones); `describe()` → «EWF-E01, N segmento(s), trozos de 32 KiB (64 sectores de 512 B), ...». |
| Sin comprimir, compresión rápida o máxima, bloques vacíos comprimidos | Lectura completa. |
| Sectores de 512 a 64 KiB (potencia de dos); cualquier número de sectores por trozo con trozo ≤ 16 MiB (probados 16, 64 y 128, y sectores de 4096 bytes) | Lectura completa. |
| Tablas de la disposición EnCase 1 / SMART (`table` sin `sectors` previo) | `UnsupportedFeature`. |
| L01, Ex01, Lx01 (`ltree`, `ltypes`, firmas de la versión 2) | `UnsupportedFeature`; `probe` informa de la variante. |
| `session`, `xheader`, `xhash` | Se ignoran (no afectan a los datos). |

## Apertura y conjuntos de segmentos

- **Un fichero** (`open_image` o la detección normal): si es el único segmento (termina en `done`) se
  abre; si termina en `next` el lector devuelve `IoError::ExternalReference` con el nombre del
  segmento siguiente y no abre ningún otro fichero (ADR-018). Un segmento distinto del primero pide el
  `.E01`.
- **Conjunto** (`open_split` con el `.E01`, `--split` en la CLI, `MR_OPEN_SPLIT` en la ABI):
  `naming::discover` lista los segmentos consecutivos del mismo directorio (`split-list` los
  muestra); cada uno pasa la política de rutas (`admit`) y se abre una sola vez.
- **Orden y enlace**: el número de la cabecera de cada fichero debe coincidir con su posición; todos
  los segmentos deben repetir la geometría del primero (`volume`/`data`); solo el último termina en
  `done` y no puede haber ficheros después. Segmentos intercambiados o ajenos → `ExternalMismatch` en
  los dos modos (ewfverify los acepta porque los ordena por número; aquí se prefiere avisar).
- **Segmentos que faltan o truncados al final**: estricto → error; tolerante → los trozos sin tabla se
  presentan como ilegibles (anomalía `missing_segments` o `section_chain_broken`).
- **Errores de adquisición de un conjunto incompleto**: `error2` va al final del conjunto. Si la
  cadena se rompe antes, los segmentos siguientes (que no se usan para los datos) se recorren solo
  para encontrarla: sus sectores son absolutos. Se exige que el número de segmento sea el de su
  posición y que su copia del volumen coincida. Si no se llega a `done` y no hay una `error2`
  válida, no se sabe qué sectores rellenó el adquirente: anomalía `acquisition_errors_unknown`,
  `EwfInfo::acquisition_errors_unknown`, aviso en `describe()` y, en la CLI, código 3 en cualquier
  orden que abra la imagen y `"acquisition_errors_unknown":true` en el JSON de `verify`.

## Validaciones

- Cabecera de fichero, firma y número de segmento; cada descriptor con su Adler-32, límites dentro
  del fichero, siguiente sección siempre hacia delante y tamaño coherente con ella.
- `volume`: Adler-32, tamaño de sector (512-64 KiB, potencia de dos), trozo ≤ 16 MiB, medio no vacío
  y `chunk_count = ceil(medio / trozo)`. Una copia en otro segmento que no coincide → error.
- Tablas: Adler-32 de la cabecera y de las entradas, número de entradas ≤ 2^20 por tabla, ≤ 2^20
  tablas en el conjunto, desplazamientos dentro del área `sectors`, crecientes, y tamaño almacenado ≤ 2 × trozo + 4.
  `table` y `table2` deben coincidir entrada a entrada.
- Trozos: sin comprimir, Adler-32 final; comprimidos, inflado con límite (nunca más que el trozo) y
  tamaño exacto.
- Total de trozos de las tablas frente al de `volume` (`missing_chunks`, `extra_chunks`). La primera
  entrada sobrante solo se usa para saber dónde acaba el último trozo válido.

### Mapa de validez

Un trozo que falla cualquier comprobación (al abrir o al leerlo) nunca se presenta como datos: la
lectura devuelve `IoError::Read` con el tramo virtual y el lector resistente lo marca `Unreadable`
(ADR-019). Lo mismo ocurre con los sectores de `error2`: lo que guarda la imagen en ellos es el
relleno que puso el programa de adquisición, no datos del disco. Un fichero que encoge después de
abrirlo da errores, nunca otros datos.

## Modo estricto y tolerante (ADR-020)

| Situación | Estricto | Tolerante |
|---|---|---|
| `table` dañada, `table2` válida | Se usa `table2` (anomalía `table_from_mirror`, compensada) | Igual |
| `table2` ausente o dañada, `table` válida | Anomalía de aviso | Igual |
| Las dos válidas pero distintas | Error si difieren en número o base; si difieren entradas, esos trozos (y el anterior) se descartan | Se descartan |
| Las dos dañadas | Error | Los trozos de la tabla se presentan como ilegibles (`table_lost`) |
| Entrada fuera del área, no creciente o demasiado grande | El trozo afectado se descarta (ilegible) | Igual, con presupuesto de descartes |
| Cadena de secciones rota, segmentos que faltan | Error | Ilegible desde ahí (`section_chain_broken`, `missing_segments`) |
| `error2` dañada o no alcanzada | Error | Anomalía `acquisition_errors_unknown` |
| `header`, `hash` o `digest` dañados | Anomalía de aviso (no afectan a los datos) | Igual |
| Copia de `volume`/`data` dañada en un segmento posterior | Anomalía `volume_copy_damaged` | Igual |
| `volume` del primer segmento dañado, geometría imposible, firma o número de segmento erróneos | Error | Error |

Las anomalías son tipadas (`AnomalyKind`, con código estable y gravedad `notice`, `compensated` o
`data_loss`); se guardan como mucho 1000 y se cuenta el total. `describe()` resume la variante, los
metadatos, los hashes almacenados, los sectores con error de adquisición y las anomalías.

## Hashes almacenados

`EwfImage::verify_stored_hashes` recorre el medio, calcula MD5 y SHA-1 y los compara con los de
`digest` (o `hash`). Resultado por algoritmo: `not_stored`, `match`, `mismatch` o `unverifiable`
(algún trozo ilegible: el hash no se calcula sobre relleno). Los sectores de `error2` se incluyen
con el relleno almacenado, porque eso es lo que hashea el programa de adquisición. Si `hash` y
`digest` discrepan se informa (`hashes_disagree`). Es cancelable por progreso. En la CLI:
`verify <imagen.E01> --stored-hashes [--split] [--tolerant] [--json]` (código 3 si no queda
verificado) y `probe` informa de la variante (`EWF-E01 (versión 1) (soportado)`).

## Memoria y límites

- Las tablas se leen bajo demanda y se guardan en una caché LRU de 4 MiB y 256 tablas; de cada tabla solo se
  guarda su posición (y nunca más de 2^20 tablas).
- Los trozos inflados se guardan en la caché de granos de `vmdk_stream` (`GrainCache`), limitada en
  bytes; el texto de `header`/`header2` se limita a 1 MiB inflado y 16 MiB comprimido.
- El registro de trozos descartados ocupa un bit por trozo descrito en las tablas leídas, no por
  trozo declarado en `volume`.
- `error2` como mucho 2^20 entradas; se recortan al medio y se fusionan.
- zlib con `miniz_oxide` (la misma dependencia que VMDK); no se añaden dependencias.

## Pruebas y resultados reales

- **Unitarias** (`ewf/tests.rs`, `ewf/naming.rs`): escritor sintético propio de E01 (un segmento o
  varios, trozos comprimidos y sin comprimir, `table2`, `hash`, `digest`, `error2`); lectura y
  metadatos, orden y completitud del conjunto, trozos dañados ilegibles en los dos modos, `table2`,
  entradas inválidas, errores de adquisición, hashes que no coinciden, estructuras críticas, fichero
  que encoge, cachés acotadas, 20 000 entradas aleatorias a los analizadores de secciones sin pánico y
  300 rondas de daño aleatorio comparando con el original (nunca otros datos).
- **Corpus** (`.github/workflows/ewf-corpus.yml`, `tests/generators/ewf/`): en un runner Linux
  desechable se instala `ewf-tools` 20140814 (Ubuntu 24.04) y `ewfacquire` crea 15 imágenes a partir
  de entradas deterministas (formatos EnCase 2, 4, 5, 6 y 7, FTK y linen; compresión ninguna, rápida,
  máxima y de bloques vacíos; 16, 64 y 128 sectores por trozo; sectores de 4096 bytes; conjuntos de 4
  y 7 segmentos). `ewfinfo`, `ewfverify` y `ewfexport` hacen de oráculo independiente: el RAW
  exportado debe tener el SHA-256 de la entrada. Además se crean 8 variantes dañadas (trozo comprimido
  y sin comprimir, `table`, `table` y `table2`, segmento truncado, segmento que falta, segmentos
  intercambiados y `volume`). Después, en Windows, `tests/ewf_corpus.rs` compara byte a byte el
  lector con la entrada en los dos modos, comprueba MD5/SHA-1 almacenados, metadatos y el
  comportamiento esperado de cada variante dañada.

## Limitaciones

- EnCase 6.7 puede escribir una sección `sectors` de más de 2 GiB, en la que las entradas de la tabla
  pasan a usar los 32 bits como desplazamiento. No se admite: en modo estricto,
  `UnsupportedFeature` con ese motivo; en tolerante, los trozos a partir de ahí son ilegibles.
- Sin L01, Ex01/Lx01 ni disposición EnCase 1 / SMART.
- No se abren otros segmentos por su cuenta: el conjunto se pide explícitamente.
- Contraseñas (`p` en `header`) y cifrado no se usan ni se muestran.
- La interfaz gráfica y la ABI todavía no muestran los metadatos ni la verificación de hashes (solo
  la lectura a través de la detección de contenedores).
