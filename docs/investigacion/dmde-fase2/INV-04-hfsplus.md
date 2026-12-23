# INV-04 · HFS+ y HFSX: cabecera, árboles B, catálogo, forks, compresión y borrados

Fecha: 2026-12-23 · Issue #93 (hito M8 · Otros sistemas de archivos) · Alimenta `mr-fs-hfsplus`
(FS-10).

> Sala limpia (ADR-001): en esta investigación **no** se ha ejecutado DMDE ni se ha analizado su binario
> (ni decompilación, ni desensamblado, ni cadenas, ni herramientas de ingeniería inversa). Las fuentes
> son la nota técnica pública de Apple TN1150, la cabecera pública `decmpfs.h` de XNU (solo como
> descripción del formato), las páginas de manual de hfsprogs y la documentación pública de The Sleuth
> Kit, el resumen del manual público de DMDE ya versionado (`investigacion/dmde-manual-oficial.md`) y el
> código de este repositorio. No se ha copiado código de proyectos GPL: hfsprogs, el controlador hfsplus
> de Linux y The Sleuth Kit solo se ejecutan como oráculos independientes en ejecutores desechables. El
> diseño de §8 es propio de MemRescue.

Leyenda (la misma que INV-03):

- **OBS** = observado en la documentación pública de DMDE (se indica la página).
- **REPO** = consta en un documento o en el código de este repositorio (se indica dónde).
- **SPEC** = especificación o documentación pública de terceros (se indica la fuente y la sección).
- **INF** = inferencia propia, razonada a partir de lo anterior.
- **DESC** = desconocido: no se puede afirmar con las fuentes permitidas.

## 1. Fuentes consultadas

| Fuente | URL | Uso |
|---|---|---|
| Apple, *Technical Note TN1150: HFS Plus Volume Format* | <https://developer.apple.com/library/archive/technotes/tn/tn1150.html> | *Volume Header*, *HFS Wrapper*, *Fork Data Structure*, *B-Trees*, *Catalog File*, *Extents Overflow File*, *Allocation File*, *Attributes File*, *Hard Links*, *Symbolic Links*, *Unicode Subtleties*, *HFSX*, *Journal* |
| Apple, *Technical Q&A QA1173* y TN1150 *Canonical Decomposition* | <https://developer.apple.com/library/archive/technotes/tn/tn1150.html#CanonicalDecomposition> | Descomposición canónica de Unicode 3.2 con las exclusiones de Apple |
| Unicode Consortium, *UnicodeData* 3.2.0 (expuesto por Python como `unicodedata.ucd_3_2_0`) | <https://www.unicode.org/Public/3.2-Update/> | Datos de los que se genera la tabla de descomposición |
| XNU, `bsd/sys/decmpfs.h` (Apple Open Source) | <https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/decmpfs.h> | Cabecera `decmpfs_disk_header` (magia `cmpf`, tipo, tamaño), tipos 1, 3 y 4, nombre del atributo |
| hfsprogs, `mkfs.hfsplus(8)` | <https://manpages.debian.org/bookworm/hfsprogs/mkfs.hfsplus.8.en.html> | Opciones del generador del corpus (`-b`, `-s`, `-v`, `-J`) |
| The Sleuth Kit, `fls(1)`, `icat(1)`, `fsstat(1)` | <https://www.sleuthkit.org/sleuthkit/man/> | Lector independiente de los manifiestos del corpus |
| Manual de DMDE: *About*, *Full Scan* | <https://dmde.com/manual/about.html>, <https://dmde.com/manual/fullscan.html> | Sistemas soportados y contraste por firmas (resumen en `dmde-manual-oficial.md`) |
| Documentos y código del repositorio | `formatos/ntfs.md`, `formatos/mapa-de-validez.md`, `formatos/recuperacion.md`, `DECISIONES.md` (ADR-001, ADR-019, ADR-020, ADR-022 a ADR-029), `core/mr-part/src/sector.rs`, `core/mr-io`, `core/mr-recover`, `core/mr-api` | Contexto, restricciones y piezas existentes |

## 2. Lo que dice el manual de DMDE (comportamiento visible)

| # | Afirmación | Etiqueta y fuente |
|---|---|---|
| E1 | DMDE lee HFS+ y HFSX (además de NTFS, FAT, exFAT, ReFS, Ext, Btrfs y APFS). | OBS: about.html; `dmde-manual-oficial.md`, *Capacidades generales* |
| E2 | En el escaneo completo los volúmenes HFS se contrastan con ficheros hallados por firma. | OBS: fullscan.html; `dmde-manual-oficial.md`, *Escaneo completo* |
| E3 | La matriz de paridad pide catálogo, extensiones y fork de recursos. | REPO: `PARIDAD_DMDE_PRO.md`, FS-10 |

## 3. La especificación (TN1150)

### 3.1 Cabecera del volumen y envoltorio

- SPEC (*Volume Header*): 512 bytes en el byte 1024 del volumen, big-endian; copia alternativa en
  los 1024 bytes anteriores al final. Firma `H+` (versión 4) o `HX` (versión 5); tamaño de bloque de
  asignación, bloques totales y libres; atributos (desmontado limpio, inconsistente, con diario); cinco
  forks especiales (asignación, extensiones, catálogo, atributos, arranque) de 80 bytes.
- SPEC (*HFS Wrapper*): un volumen HFS con `drEmbedSigWord` = `H+` lleva el HFS+ incrustado en
  `drEmbedExtent` (bloque inicial y número de bloques del HFS) a partir de `drAlBlSt` sectores.
- SPEC: la copia alternativa solo se actualiza cuando cambian los campos estructurales; diferencias
  en contadores (ficheros, bloques libres, fechas) son normales.

### 3.2 Forks y extensiones

- SPEC (*Fork Data Structure*): tamaño lógico, bloques totales y ocho extensiones (bloque inicial,
  número). Las demás, en el árbol de desbordamiento con clave (tipo de fork `0x00` datos o `0xFF`
  recursos, CNID, bloque inicial dentro del fork).
- SPEC (*Allocation File*): un bit por bloque, el más significativo primero.

### 3.3 Árboles B

- SPEC (*B-Trees*): nodos de tamaño fijo (512 a 32 768) con descriptor de 14 bytes (enlaces adelante y
  atrás, tipo, altura, número de registros) y tabla de desplazamientos al final del nodo. Nodo 0 de
  cabecera con profundidad, raíz, primera y última hoja, tamaño de nodo, nodos totales y libres, tipo de
  comparación (`0xCF` insensible, `0xBC` binaria, solo HFSX) y atributos (claves grandes, claves índice
  variables); registro de mapa de nodos en uso y nodos de mapa encadenados.
- SPEC: los registros de un nodo están ordenados por clave; los nodos índice apuntan al primer
  registro de su hijo; las hojas están encadenadas.

### 3.4 Catálogo

- SPEC (*Catalog File*): clave (padre, nombre UTF-16 de hasta 255 unidades). Registros de carpeta,
  fichero e hilo (de carpeta y de fichero). Los CNID 1 a 15 están reservados (2 es la raíz).
- SPEC (*Unicode Subtleties*): los nombres se guardan con descomposición canónica (Unicode 3.2 con
  exclusiones: U+2000 a U+2FFF, U+F900 a U+FAFF y U+2F800 a U+2FAFF); la comparación en HFS+ es
  insensible a mayúsculas con una tabla propia que ignora algunos caracteres.
- SPEC (*HFSX*): `keyCompareType` `0xBC` = comparación binaria (sensible a mayúsculas).

### 3.5 Enlaces

- SPEC (*Hard Links*): el fichero visible es un registro de tipo `hlnk` y creador `hfs+` cuyo campo
  `iNodeNum` (en `special`) nombra `iNode<n>` en la carpeta `\0\0\0\0HFS+ Private Data`.
- SPEC (enlaces de carpeta, Mac OS X 10.5): tipo `fdrp` y creador `MACS` hacia `dir_<n>` en
  `.HFS+ Private Directory Data\r`.
- SPEC (*Symbolic Links*): tipo `slnk` y creador `rhap`; el destino UTF-8 es el fork de datos.

### 3.6 Compresión (decmpfs)

- SPEC (`decmpfs.h`): atributo `com.apple.decmpfs` con cabecera de 16 bytes (magia `cmpf`
  little-endian, tipo, tamaño sin comprimir); tipo 1 datos en el atributo, tipo 3 zlib en el atributo,
  tipo 4 zlib en el fork de recursos (bloques de 64 KiB con tabla). Bandera `UF_COMPRESSED` en el
  registro. Otros tipos (LZVN, LZFSE) existen y no se cubren.

### 3.7 Borrado y diario

- SPEC (*B-Trees*): al borrar un registro se compacta el nodo; un nodo vacío vuelve a la lista de
  libres en el mapa. Los bytes no se borran.
- SPEC (*Journal*): con diario activo, el estado coherente puede estar en el diario y no en el volumen.
- INF: un registro borrado puede quedar en el espacio sin usar de una hoja (tras compactar), en un nodo
  libre o como copia vieja en un nodo reorganizado; su árbol de desbordamiento ya se ha borrado.

## 4. Práctica de herramientas libres

| # | Hecho | Fuente |
|---|---|---|
| G1 | `mkfs.hfsplus` crea HFS+; `-b` fija el tamaño de bloque, `-s` crea HFSX sensible a mayúsculas y `-J` añade diario. | SPEC: `mkfs.hfsplus(8)` |
| G2 | El controlador hfsplus de Linux monta en lectura y escritura los volúmenes sin diario y crea enlaces duros con el nodo indirecto de TN1150. | INF: corpus de #93 (el lector resuelve los enlaces duros con el contenido del original) |
| G3 | The Sleuth Kit lista HFS+ y HFSX (`fsstat` da `HFS+` o `HFSX`), extrae el fork de datos con `icat` y no lista el contenido de una carpeta que contiene enlaces duros creados por Linux. | INF: corpus de #93 (`fls -r` sin hijos en `/enlaces`) |

## 5. Lo que ya existe en el repositorio

- REPO (`core/mr-part/src/sector.rs`, ADR-019): `read_trusted` entrega solo sectores fiables.
- REPO (ADR-025 a ADR-029, `formatos/ntfs.md`): modelo de lector con anomalías con código y gravedad,
  estados por tramo, recuperabilidad conservadora de borrados y límites de memoria.
- REPO (ADR-026 y su adenda, `formatos/recuperacion.md`): `prepare_root`, `ApiSink`, `create_output` y
  `mr_recover::names` para escribir solo en destinos validados.
- REPO (`core/mr-io/src/resilient.rs`): patrón `BAD!` para los bytes no fiables.

## 6. Inferencias sobre DMDE

| # | Inferencia | Base |
|---|---|---|
| I1 | DMDE recorre el catálogo por sus árboles B y sigue las extensiones desbordadas (E3). | INF de E3 y §3.2 |
| I2 | El contraste con firmas del escaneo completo (E2) sirve para valorar volúmenes HFS encontrados, no para leer uno montado. | INF de E2 |

## 7. Desconocido

- DESC: si DMDE busca registros borrados en nodos libres del catálogo y con qué criterio los acepta.
- DESC: si DMDE descomprime decmpfs y qué tipos.
- DESC: si DMDE reproduce el diario.

## 8. Diseño propio para MemRescue (`mr-fs-hfsplus`)

### 8.1 Invariantes

1. Solo lectura; toda lectura por `read_trusted` (en `read_span`): un sector ilegible nunca se
   interpreta y en los ficheros es un tramo `unreadable` con patrón.
2. Ningún pánico con datos del origen; memoria acotada (lecturas, listados, extensiones, caché).
3. Anomalías tipadas con código estable y gravedad (escala de ADR-022).

### 8.2 Cabecera: estricto por defecto, tolerante por petición

Lo imprescindible (firma, bloque, totales, catálogo) se exige siempre; lo demás solo en estricto. Con la
principal inutilizable se usa la alternativa (`header_primary_*`); `--header` fuerza una. La alternativa
solo «difiere» en campos estructurales (§3.1).

### 8.3 Árboles B

Cada nodo se valida antes de usarse. La búsqueda compara solo la parte numérica de la clave (padre o
CNID) y después recorre la cadena de hojas comparando el nombre con las reglas de §8.5: así no depende
de reproducir el orden exacto de Apple. Bucles detectados de forma exacta; si la cadena se rompe se
rescatan las hojas en uso según el mapa.

### 8.4 Ficheros

Ocho extensiones más el árbol de desbordamiento, con continuidad exigida; estados por tramo como NTFS
(ADR-027); fork de recursos como segundo flujo; decmpfs tipos 1, 3 y 4 (zlib con `miniz_oxide`, ya en el
espacio de trabajo), otros `undecodable`.

### 8.5 Nombres

Tabla de descomposición (solo el plano básico, donde están los nombres UTF-16 sin sustitutos)
generada de Unicode 3.2 con las exclusiones de TN1150 por un generador
versionado (`tests/generators/hfsplus/gen_decomposition.py`), comprobada en el corpus. Comparación:
descomposición de los dos lados y minúsculas simples (HFS+ y HFSX insensible) o binaria (HFSX
sensible). La tabla de minúsculas de Apple y los caracteres ignorables quedan fuera (§11).

### 8.6 Borrados

Registros completos y plausibles en nodos libres, huecos de hojas y nodos dañados; descarte de copias
con CNID vivo; deduplicación; padre vivo, borrado o desconocido; solo las ocho extensiones del registro;
recuperabilidad por el mapa de asignación actual.

### 8.7 API, CLI y extracción

Funciones y tareas `hfs_*` en `mr-api` sin cambiar la ABI; CLI `hfsplus-info`, `hfsplus-ls` y
`hfsplus-extract` con códigos 0, 3 y 1.

## 9. Correspondencia con la matriz de paridad

| Fila | Cobertura |
|---|---|
| FS-10 | Catálogo, extensiones (con desbordamiento) y fork de recursos; además HFSX, envoltorio HFS, enlaces, decmpfs 1/3/4 y borrados del catálogo con fiabilidad. |

## 10. Plan de pruebas

Unitarias por módulo, volúmenes sintéticos con todas las estructuras y daños (sectores ilegibles,
bucles, nodos corrompidos), fuzzing de nodos y volúmenes, y corpus `hfsplus-corpus.yml` (cuatro
imágenes de `mkfs.hfsplus` rellenadas con el controlador de Linux, contrastadas con TSK y con la
intención del generador). Detalle en `formatos/hfsplus.md`.

## 11. Preguntas abiertas para el propietario

1. ¿Hace falta la comparación de nombres completa de TN1150 (tabla de minúsculas y caracteres
   ignorables) o basta la aproximación actual para resolver rutas?
2. ¿Prioridad de reproducir el diario frente a informar de él?
3. ¿Se cubren LZVN y LZFSE (necesitan un descompresor propio o una dependencia nueva)?
