# Ext2/3/4 (`mr-fs-ext`)

Lector de solo lectura de volúmenes Ext2, Ext3 y Ext4 con ficheros e inodos borrados (issue #92,
FS-09, ADR-036). Fuentes: documentación del núcleo Linux *ext4 Data Structures and Algorithms*
(`Documentation/filesystems/ext4/`), documentación de jbd2 en el mismo árbol y páginas de manual de
e2fsprogs; investigación y decisiones en `investigacion/dmde-fase2/INV-04-ext.md`. Código en
`core/mr-fs-ext`; API en `core/mr-api/src/ext.rs`; CLI en `cli/src/ext.rs`.

## Contrato

- Toda lectura pasa por `mr_part::sector::read_trusted` (`read.rs`): un sector ilegible, saltado o
  fuera del origen **nunca** se interpreta (superbloque, descriptor, mapa de bits, inodo, bloque de
  extents o de punteros, bloque de directorio) ni se entrega como datos.
- Ningún pánico con datos del origen (aritmética comprobada, fuzzing acotado en las pruebas).
- Memoria acotada: límites explícitos (tabla de límites) y lectura de ficheros por trozos.
- Lo que no se sabe se informa con un código estable; las hipótesis se marcan en cada tramo.

## Apertura (`ExtVolume::open`, `OpenOptions`)

| Opción | Valores | Por defecto |
|---|---|---|
| `mode` | `Strict`, `Tolerant` | `Strict` |
| `retries` | reintentos de lectura por sector | 1 |

1. Superbloque principal en el byte 1024. Se exige siempre: firma `0xEF53`, tamaño de bloque de 1 a
   64 KiB, tamaño de clúster coherente, bloques e inodos por grupo dentro de límites, tamaño de inodo
   potencia de dos entre 128 y el bloque, primer bloque de datos 0 o 1, al menos un bloque, como mucho
   2^20 grupos, tamaño de descriptor 32 o 64 (con `64bit`), primer inodo válido y diario no externo
   sin dispositivo (códigos `sb_*`).
2. Solo en modo estricto (`SuperNote` rechazada; en tolerante, anomalía): revisión desconocida, número
   de inodos distinto de grupos × inodos por grupo, primer bloque de datos que no corresponde al tamaño
   de bloque, funciones incompatibles desconocidas o no soportadas (compresión, `dirdata`), suma
   `metadata_csum` incorrecta y tipo de suma distinto de crc32c.
3. Siempre informativo: volumen no limpio, errores registrados, recuperación del diario pendiente,
   huérfanos pendientes, funciones de solo lectura desconocidas, cifrado, `casefold`, MMP.
4. Sin principal utilizable se prueba la copia del grupo 1 (`8 × tamaño de bloque` bloques por grupo,
   desplazamiento según el tamaño de bloque) y solo se acepta si `s_block_group_nr` = 1. Con principal
   válido la copia se compara (`BackupState`: `absent`, `matches`, `differs` con los campos,
   `invalid`, `unreadable`, `outside_source`, `in_use`).
5. Descriptores de grupo (32 o 64 bytes, `meta_bg` incluido), desde el bloque siguiente al del
   superbloque (el 2 con bloques de 1 KiB, también con `bigalloc`, cuyo primer bloque de datos es 0): suma `metadata_csum` (crc32c) o
   `gdt_csum` (crc16). Ilegible o con suma incorrecta, se toma el de la copia del primer grupo con
   superbloque de reserva (`sparse_super`; con `sparse_super2`, el menor de `s_backup_bgs`, o ninguno)
   que sea válido; sin ninguno, el grupo es inutilizable. Las marcas `INODE_UNINIT`, `BLOCK_UNINIT` e `itable_unused` solo se creen con suma
   correcta y desde el principal.
6. Diario: se lee el superbloque jbd2 del inodo de diario (firma big-endian `0xC03B3998`); con
   `s_start` distinto de 0 hay transacciones pendientes (`journal_pending`). No se reproduce.

## Sumas de comprobación

| Estructura | Suma |
|---|---|
| Superbloque | crc32c de los bytes 0..0x3FC |
| Semilla | `s_checksum_seed` con `metadata_csum_seed`; si no, crc32c del UUID |
| Descriptor | crc32c(semilla, número de grupo, descriptor con la suma a cero) & 0xFFFF, o crc16 (`gdt_csum`) |
| Inodo | crc32c(semilla, número de inodo, generación, inodo con la suma a cero), 16 o 32 bits |
| Bloque de extents | cola tras `eh_max` entradas |
| Bloque de directorio | entrada ficticia de cola (`0xDE`) |

Una suma incorrecta en un inodo o en un bloque se informa (`inode_checksum`, `extent_checksum`,
`dir_block_checksum`) y se sigue leyendo: el contenido se presenta, pero el fichero no es íntegro
(`FileLayout::is_complete` es falso, cuenta como no íntegro y la CLI termina con código 3), sus huecos
son `unmapped` y un borrado no pasa de recuperabilidad `partial`.

## Inodos y mapas de bloques

- Tiempos con los bits de época y nanosegundos del área extendida; `crtime` si cabe.
- Extents: cabecera `0xF30A`, profundidad ≤ 5, entradas ordenadas y dentro del volumen; longitud
  mayor que 32768 = no escrito (`unwritten`).
- Punteros: 12 directos, indirecto simple, doble y triple.
- Datos en línea (`inline_data`): `i_block` y el atributo `system.data` del área extendida.
- Enlaces simbólicos rápidos (destino en `i_block`) y con bloque.
- Un bloque del mapa ilegible, fuera del origen o (en un borrado) reutilizado corta esa rama
  (`map_block_unreadable`, `map_block_outside_source`, `map_block_reused`).
- Los huecos de un fichero vivo solo son `sparse` si el mapa es coherente. Con un nodo no válido o con
  la suma incorrecta, extents desordenados (los descartados no se sabe dónde iban) o fuera del volumen,
  o un límite alcanzado, todo lo que el mapa no cubre es `unmapped`.
- Cada bloque de mapa se lee una sola vez por fichero: uno repetido (ciclo) corta su rama
  (`map_block_repeated`). Al superar el límite de bloques o de tramos, el resto queda sin mapa
  (`too_many_map_blocks`, `too_many_runs`, `too_many_extents`). El recorrido se puede cancelar.
- `i_size` por encima del máximo del formato (2^32 - 1 bloques con extents; 12 + n + n² + n³ con
  punteros, n = tamaño de bloque / 4; un bloque con datos en línea) es `size_impossible`: se presenta
  solo hasta el último bloque con mapa.
- Un fichero es íntegro (`FileLayout::is_complete`) si todos sus tramos son fiables y no tiene
  **ningún** problema.

## Estados de los tramos (`RangeState`)

| Estado | Contenido | Fiable |
|---|---|---|
| `data` | bytes del disco | sí |
| `sparse` | hueco de un fichero vivo: ceros | sí |
| `unwritten` | extent no escrito: ceros | sí |
| `possibly_overwritten` | bloque de un borrado asignado hoy o de asignación desconocida | no (patrón salvo petición) |
| `unreadable` | sector ilegible | no (patrón) |
| `unmapped` | sin mapa (rama cortada o parte no cubierta de un borrado) | no (patrón) |
| `outside_source` | fuera del origen | no (patrón) |

## Directorios

- Entradas con `rec_len`; el hueco de cada entrada se examina en busca de entradas borradas
  (longitud, nombre e inodo plausibles). La primera entrada de un bloque borrada tiene inodo 0.
- `htree` (`dx_root`, `dx_node`): se valida y se recorren todos los bloques hoja como un directorio
  lineal (el índice no se necesita para listar).
- Estado de cada entrada (`EntryStatus`): `live`, `deleted` (inodo libre y del mismo tipo),
  `reused` (inodo asignado o de otro tipo), `no_inode`, `erased` (inodo a cero) y `unavailable`.
- Nombres: bytes. Si no son UTF-8, el nombre visible usa `U+FFFD` y `name_units` conserva cada byte
  no válido como `0xDC00 + byte` sin pérdida.
- Listado incompleto (`is_incomplete`): bloques ilegibles, sin mapa o dañados, sumas incorrectas, inodo
  no disponible, entradas vivas de un inodo libre o límites alcanzados. No cuentan un `htree` no válido
  (se lee de forma lineal) ni el mapa borrado o los bloques reutilizados de un directorio borrado.
- El recorrido se marca truncado (`truncated`) al llegar al límite de entradas y también al de
  profundidad.

## Borrados

- Entradas borradas de los directorios (también dentro de directorios borrados, `in_deleted_dir`).
- Examen de inodos (`deleted_inodes`): inodos libres según el mapa de bits con modo y `dtime` (o sin
  enlaces si el mapa de bits no se pudo leer, solo con `dtime`); se saltan los grupos sin inicializar
  y los inodos por encima de `itable_unused`.
- Recuperabilidad: `full` (todos los bloques libres), `partial`, `none` (tamaño 0, mapa borrado o todo
  reutilizado) y `unknown`. El ext4 y el ext3 del núcleo borran el mapa al liberar el inodo: esos
  ficheros salen `none` con `map_erased`.

## API y CLI

- `ext_open`, `ext_list_dir`, `ext_resolve`, `ext_deleted_inodes`/`start_ext_deleted_task`,
  `ext_extract`/`start_ext_extract_task` con `ExtApiError` (código estable) y tareas cancelables.
- Extracción en una carpeta validada (`prepare_root`, `ApiSink`, `create_output`); no se copian enlaces
  simbólicos ni ficheros especiales; los borrados sin nada recuperable se omiten; con `orphans`, los
  inodos borrados que ninguna entrada borrada nombra van a `[Inodos borrados sin nombre]/inodo_N`.
- Una entrada cuyo inodo no se pudo leer, o viva con un inodo sin tipo válido, nunca se escribe (ni como
  fichero vacío): va a `unreadable`. El resumen recoge además los directorios incompletos, los ciclos,
  los recorridos truncados y lo que el examen de inodos no pudo leer (`is_incomplete`).
- Cada fichero va al directorio de su entrada: uno vivo y otro borrado con el mismo nombre no se
  mezclan (el vivo conserva el nombre).
- El tamaño se reserva antes de escribir: en NTFS, un fichero que no cabe en el destino falla sin
  escribir nada y la extracción sigue. En sistemas que no reservan al fijar el tamaño, falla al
  llenarse.
- CLI: `ext-info`, `ext-ls` (`-r`, `--deleted`, `--orphans`, `--json`) y `ext-extract` (`--to`,
  `--deleted`, `--orphans`, `--include-reallocated-bytes`), con `--super-tolerant`. Detalle con
  `memrescue-cli help ext`. Códigos: 0 íntegro, 3 no íntegro, borrado o con algo que no se pudo
  leer (también en `ext-ls`: inodos ilegibles o con la suma incorrecta, listados incompletos o
  truncados), 1 error o fichero no escrito, 2 uso. En el JSON de `ext-ls`: `status`,
  `inode_checksum_ok` y `size` nulo sin inodo por entrada; `incomplete`, `unreliable_entries` y
  `unreadable_blocks` en el total.

## Límites

| Límite | Valor |
|---|---|
| Grupos | 2^20 |
| Tramos por fichero | 2^20 |
| Bloques de mapa por fichero | 2^22 |
| Problemas de mapa detallados por fichero | 1000 (el resto se cuenta) |
| Profundidad de extents | 5 |
| Entradas por directorio | 2^21 |
| Bloques por directorio | 2^20 |
| Problemas detallados por directorio | 10 000 (el resto se cuenta) |
| Entradas por recorrido | 2^22 |
| Profundidad de recorrido | 256 |
| Inodos borrados por examen | 2^20 |
| Anomalías de grupo | 1000 |
| Lectura de una vez | 16 MiB |
| Destino de enlace simbólico | 64 KiB |

## Pruebas

- Unitarias: crc32c y crc16 con valores de control, superbloque estricto y tolerante, copias
  `sparse_super`, fuzzing del superbloque.
- Volúmenes sintéticos (`testvol`, generador escrito aparte del lector): ext2 de 1 KiB con punteros e
  indirectos, ext4 de 4 KiB con extents, `64bit`, `metadata_csum`, diario, `htree` y datos en línea; borrados con mapa
  conservado y borrado, inodo reutilizado, huérfanos; superbloque y descriptores dañados, sectores
  ilegibles; 300 imágenes con bytes alterados al azar; nombres no UTF-8 sin pérdida.
- API (`mr-api`) y CLI (`cli/tests/ext.rs`) de extremo a extremo.
- Corpus (`ext-corpus.yml`): imágenes de `mke2fs -d`, `e2fsck -fD` y `debugfs` (ext2 1 KiB, ext3
  4 KiB, ext4 4 KiB, ext4 1 KiB con `gdt_csum`, ext4 2 KiB sin `flex_bg`) comparadas con The Sleuth
  Kit (`fls`, `icat`) y `debugfs lsdel`.

## Limitaciones

- No se reproduce el diario ni se reconstruyen mapas borrados (extents de ext4) a partir de él.
- `inline_data` está cubierto por las pruebas sintéticas pero no por el corpus.
- Cifrado (fscrypt), compresión y `casefold`: se informan; el contenido cifrado no se descifra.
- `bigalloc`: se lee la geometría; la asignación por clúster de los borrados no está verificada con
  corpus.
- Un inodo borrado y reutilizado por otro fichero del mismo tipo que también se borró no se distingue
  del original.
