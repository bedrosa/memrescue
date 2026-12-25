# Btrfs de un dispositivo (`mr-fs-btrfs`)

Contrato del lector Btrfs de MemRescue (issue #95, FS-13, ADR-039). Investigación en
`investigacion/dmde-fase2/INV-04-btrfs.md`. Solo lectura: el origen nunca se escribe.

## Alcance

| Elemento | Estado |
|---|---|
| Superbloque principal y copias (64 KiB, 64 MiB, 256 GiB) | Soportado; elección automática o manual |
| Checksums CRC-32C, xxHash64, SHA-256 | Soportados (nodos, superbloque y datos) |
| Checksum BLAKE2b | Detectado; nada se comprueba (anomalía `checksum_unsupported`) |
| Perfiles single y DUP | Soportados, con copia alternativa por nodo y por sector |
| RAID0/1/1C3/1C4/10/5/6, varios dispositivos | Detectados e informados; solo se lee lo que está en este dispositivo |
| Árboles de raíces, chunks, fs y checksums | Soportados, con nodos verificados |
| Subvolúmenes e instantáneas | Listado, rutas, por defecto, solo lectura, instantánea de qué |
| Inodos, directorios, enlaces duros y simbólicos | Soportados |
| Extents en línea, regulares, reservados y huecos | Soportados (con y sin `NO_HOLES`) |
| Compresión zlib | Soportada (en línea y regular) |
| Compresión LZO y zstd | Pendiente: tramos `unsupported` |
| Raíces de respaldo (4 generaciones) | Soportadas como vista anterior |
| Árbol de registro, zonas, `extent-tree-v2`, `raid-stripe-tree` | Detectados; los tres últimos impiden abrir en estricto |

## Apertura

`BtrfsVolume::open(origen, OpenOptions)`:

- `mode`: `Strict` (por defecto) o `Tolerant`. En tolerante se aceptan superbloques y nodos con
  checksum o generación que no cuadran, marcados como sospechosos; nunca sectores ilegibles ni
  `bytenr`, fsid, nivel o estructura incorrectos.
- `superblock`: `Auto` (el principal si es utilizable; si no, la copia válida de mayor generación,
  anomalía `super_fallback`) o `Copy(0|1|2)`.
- `root`: `Auto` (la actual o, si no se lee, la raíz de respaldo legible más reciente, anomalía
  `root_fallback`), `Current` o `Generation(g)` (anomalía `older_generation`).
- `retries`: reintentos por sector.

Errores tipados (`BtrfsError::code`): `io`, `not_btrfs`, `super_copy_unusable`,
`root_tree_unreadable`, `generation_not_found`, `subvolume_not_found`, `inode_unavailable`,
`not_found`, `invalid_path`, `not_a_directory`, `read_too_large`, `internal`.

## Anomalías del volumen

| Código | Gravedad (ADR-022) | Significado |
|---|---|---|
| `super_fallback` | Compensada | Se usa una copia del superbloque |
| `super_copy` | Aviso | Una copia está dañada o tiene otra generación |
| `super_accepted_tolerant` | Sospechosa | Superbloque aceptado con problemas (tolerante) |
| `unsupported_features` | Sospechosa | Características incompatibles desconocidas (tolerante) |
| `checksum_unsupported` | Sospechosa | Tipo de checksum que no se calcula |
| `multi_device` | Aviso | Volumen de varios dispositivos |
| `chunk_rejected` | Sospechosa | Chunk mal formado o solapado |
| `chunk_profile_unsupported` | Sospechosa | Perfil RAID no leído |
| `chunk_missing_device` | Sospechosa | Copias en otros dispositivos |
| `chunk_tree_incomplete` | Sospechosa | Árbol de chunks no leído entero |
| `root_fallback` | Sospechosa | Se usa una raíz de respaldo |
| `older_generation` | Aviso | Se pidió una generación anterior |
| `log_tree_present` | Aviso | Árbol de registro sin reproducir |
| `csum_tree_missing` | Sospechosa | Sin árbol de checksums |
| `root_tree_incomplete` | Sospechosa | Árbol de raíces no leído entero |

Problemas de nodo en los recorridos: `node_unmapped`, `node_crosses_chunk`,
`node_unsupported_profile`, `node_missing_device`, `node_unreadable`, `node_outside_source`,
`node_io`, `node_checksum_mismatch`, `node_checksum_unsupported`, `node_bytenr_mismatch`,
`node_fsid_mismatch`, `node_level_mismatch`, `node_generation_mismatch`,
`node_parent_key_mismatch`, `node_loop` y los de estructura mal formada. Un recorrido con problemas
sigue con el resto del árbol y se informa incompleto (como mucho 1000 problemas).

## Directorios y subvolúmenes

- Las entradas salen de `DIR_INDEX` contrastado con `DIR_ITEM` (`only_in_dir_index`,
  `only_in_dir_item`); el tipo de la entrada se contrasta con el del inodo (`type_mismatch`).
- Un subvolumen cuelga de un directorio solo si su `ROOT_REF` (padre, directorio y nombre) coincide;
  si no (por ejemplo, un subvolumen anidado dentro de una instantánea) se presenta como directorio
  vacío con `subvolume_not_linked`, como Linux.
- Si el árbol de raíces no se pudo leer donde estaría la referencia, o falta la raíz del
  subvolumen, la entrada es `subvolume_unreadable` (no un directorio vacío).
- Límites: 2 097 152 entradas por directorio; profundidad 4096 y rutas de 32 KiB (en un directorio
  más profundo no se entra); 4 194 304 entradas y 512 MiB de rutas por recorrido o extracción
  (`WalkLimits`); ciclos detectados. Todo lo que se corta se cuenta en `WalkSummary`, se informa y da
  código 3.
- Un listado no es completo si faltan nodos, hay elementos no interpretables, se alcanzó un límite, se
  repite un directorio, sale de nodos sospechosos o alguna entrada no tiene su inodo o su subvolumen.

## Estados de los tramos de un fichero

| Estado | Fiable | Se escribe | Significado |
|---|---|---|---|
| `verified` | Sí | Bytes | Checksum de datos correcto |
| `data` | Sí | Bytes | Sin checksum porque el fichero es `nodatasum` (con su inodo comprobado) |
| `sparse` | Sí | Ceros | Hueco o extent reservado, según metadatos comprobados |
| `suspect` | No | Bytes o ceros | De nodos aceptados en tolerante, huecos y reservados incluidos |
| `unverified` | No | Bytes | Falta el checksum de un fichero que debe tenerlo: nodo de checksums dañado o sospechoso, elemento ausente, sin árbol de checksums o tipo no soportado |
| `possibly_overwritten` | No | Patrón salvo `include_reallocated_bytes` | Vista de una generación anterior sin verificar |
| `checksum_mismatch` | No | Patrón salvo `include_mismatched_bytes` | Checksum de datos incorrecto en todas las copias |
| `unreadable` | No | Patrón | Sectores ilegibles (con su LBA) |
| `unmapped` | No | Patrón | Sin extent y lista de extents incompleta, o sin chunk |
| `outside_source` | No | Patrón | Más allá del final del origen |
| `damaged` | No | Patrón | Extent no interpretable o compresión que no se descomprime |
| `unsupported` | No | Patrón | LZO, zstd, cifrado u otra codificación |

El patrón de relleno por defecto es `BAD!`. Sin extent, un tramo se lee como ceros solo si la lista
de extents del fichero está completa (como Linux); si no, es `unmapped`. Un elemento de extent no
interpretable (tipo desconocido, truncado, de longitud cero o que se sale del espacio de
direcciones) hace incompleta la lista (`bad_extent_item` y `extents_incomplete`), y lo que le falte a
un extent en línea respecto a su tamaño declarado es `damaged`. Un extent o una banda cuya dirección
se sale de los 64 bits es `unmapped`.

Un fichero extraído solo cuenta como fiable si todos sus tramos lo son y su disposición no tiene
problemas (`bad_extent_item`, `extent_overlap`, `too_many_extents`, `extents_incomplete`,
`extents_suspect`).

## Límites de memoria

Lectura de 16 MiB como mucho por llamada y copia por trozos de 1 MiB; caché de nodos de 32 MiB;
extents comprimidos de 4 MiB como mucho (entrada y salida). El plan de una extracción guarda por
entrada su ruta, su nombre y la posición de su directorio, dentro de los límites del recorrido; las
rutas de subvolúmenes se reconstruyen hasta 32 KiB cada una y 64 MiB en total.

## API y CLI

`mr-api`: `btrfs_open`, `btrfs_subvolumes`, `btrfs_start`, `btrfs_list_dir`, `btrfs_resolve`,
`btrfs_extract` y `start_btrfs_extract_task` (tarea con progreso y cancelación); los errores son
`BtrfsApiError` y se convierten al `ApiError` existente (sin cambios de ABI). La extracción escribe
solo ficheros regulares en una carpeta validada; enlaces simbólicos, dispositivos, FIFO y sockets se
omiten e informan.

CLI: `btrfs-info`, `btrfs-subvols`, `btrfs-ls` y `btrfs-extract` (`memrescue-cli help btrfs`).
Código de salida 0 si todo es fiable, 3 si algo no lo es o la confianza es sospechosa (en los cuatro
comandos), 1 con errores y 2 con argumentos incorrectos. `btrfs-subvols`, `btrfs-ls` y
`btrfs-extract` escriben las anomalías del volumen por la salida de errores, y el JSON de los dos
primeros lleva `anomalies` y `confidence`; `BtrfsExtractSummary` tiene los mismos campos. Los
problemas de disposición de cada fichero se escriben con su código.

## Pruebas

- Unitarias con el generador sintético `testvol` (independiente del lector): volúmenes ricos con
  varios checksums, tamaños de nodo, DUP y sin `NO_HOLES`; copias dañadas; sectores ilegibles;
  superbloques; características no soportadas; raíces de respaldo; checksums ausentes; extents no
  interpretables o cerca del límite de direcciones; ceros de nodos sospechosos; cadenas de
  directorios profundas; volúmenes al azar (fuzzing).
- Corpus (`.github/workflows/btrfs-corpus.yml`): imágenes de `mkfs.btrfs` pobladas por el
  controlador de Linux; el lector y la CLI se comparan con el controlador montado en solo lectura y
  con `btrfs restore`.
