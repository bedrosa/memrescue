# FAT12/16/32 (`mr-fs-fat`)

Lector de solo lectura de volúmenes FAT12, FAT16 y FAT32 (issue #85, FS-07 y SC-10, ADR-034). Fuente:
Microsoft, *FAT32 File System Specification* 1.03 (fatgen103); investigación y decisiones en
`investigacion/dmde-fase2/INV-04-fat.md`. Código en `core/mr-fs-fat`; API en `core/mr-api/src/fat.rs`;
CLI en `cli/src/fat.rs`.

## Contrato

- Toda lectura pasa por `mr_part::sector::read_trusted` (`read.rs`): un sector ilegible, saltado o
  fuera del origen **nunca** se interpreta (BPB, FSInfo, entrada de la FAT, ranura de directorio) ni se
  entrega como datos.
- Ningún pánico con datos del origen (aritmética comprobada, fuzzing acotado en las pruebas).
- Lo que no se sabe se informa con un código estable; las hipótesis se marcan en cada tramo.

## Apertura (`FatVolume::open`, `OpenOptions`)

| Opción | Valores | Por defecto |
|---|---|---|
| `mode` | `Strict`, `Tolerant` | `Strict` |
| `fat` | `Auto`, `Copy(n)` (desde 0), `None` | `Auto` |
| `deleted` | `Contiguous`, `SkipAllocated` | `Contiguous` |
| `codepage` | `Cp850` | `Cp850` |
| `retries` | reintentos por sector | 1 |

### Arranque (`boot.rs`)

- **Siempre exigido**: bytes por sector 512/1024/2048/4096; sectores por clúster potencia de 2 de 1 a
  128; clúster de 256 KiB como mucho; reservados, número de FAT, tamaño de FAT y total no nulos; datos
  después de las regiones de sistema y al menos un clúster; como mucho 0x0FFFFFF5 clústeres; tipo **por
  el número de clústeres** (< 4085 FAT12, < 65525 FAT16, si no FAT32) con la disposición coherente
  (FAT32: sin raíz fija ni `FATSz16`; FAT12/16: con raíz fija y `FATSz16`); FAT con sitio para
  `clústeres + 2` entradas; raíz FAT32 dentro de los clústeres (error `BootError`, código estable).
- **Solo estricto** (en tolerante es una `BootNote` y una anomalía sospechosa): salto x86
  (`boot_no_jump`), firma 55 AA (`boot_no_signature`), byte de medio (`boot_media`), más de 2 FAT
  (`boot_many_fats`), clúster de más de 32 KiB (`boot_large_cluster`), totales de 16 y 32 bits en
  conflicto (`boot_total_sectors_conflict`, se usa el de 16 bits), versión FAT32 distinta de 0
  (`boot_fat32_version`), raíz no alineada a sectores (`boot_root_entries_unaligned`), FAT32 con total
  de 16 bits (`boot_fat32_totsec16`).
- **Informativo**: `boot_type_label_mismatch` (la etiqueta «FATxx» del BPB no coincide con el tipo).

### Copia del arranque y FSInfo (FAT32)

- Principal válido: la copia de `BkBootSec` (0, 0xFFFF o fuera de la región reservada → `absent`) se
  compara por el BPB (bytes 0x0B..0x5A): `matches`, `differs`, `invalid`, `unreadable`,
  `outside_source`. Un `BkBootSec` distinto de 6 es un aviso (`boot_backup_non_standard`).
- Principal no válido o ilegible: se prueba **solo el sector 6** con cada tamaño de sector posible (el del
  origen primero) y se acepta si es un arranque FAT32 válido en el modo pedido con `BkBootSec` = 6 y ese
  mismo tamaño de sector. Se informa `boot_primary_invalid` o `boot_primary_unreadable` (compensadas:
  confianza `ValidWithFixes`). FAT12/16 no tienen copia: sin principal, `FatError::NotFat`.
- FSInfo: firmas 0x41615252, 0x61417272 y 0xAA550000; los contadores (libres, siguiente libre) son solo
  informativos y `fat-info` avisa si los libres no coinciden con la tabla usada.

### Anomalías del volumen (`FatAnomaly`)

| Código | Gravedad |
|---|---|
| `boot_primary_invalid`, `boot_primary_unreadable`, `boot_backup_invalid`, `boot_backup_unreadable`, `boot_backup_differs`, `fat_head`, `fat_preferred` | compensada |
| `volume_truncated`, `no_fat_selected`, notas del arranque que el modo estricto rechaza | sospechosa |
| `boot_backup_absent`, `boot_backup_non_standard`, `boot_backup_outside_source`, `boot_type_label_mismatch`, `sector_size_mismatch`, `fsinfo_invalid`, `fsinfo_unreadable` | aviso |

## Tablas FAT (`table.rs`)

- Entradas leídas por páginas de 64 KiB con una caché de 64 páginas (4 MiB). En FAT12 una entrada puede
  cruzar un sector o una página: si alguno de sus bytes no es fiable, la entrada es ilegible.
- Valores (`FatEntry`): `free`, `next`, `eoc` (≥ 0x?FF8), `bad` (0x?FF7), `reserved` (1 y de 0x?FF0 a
  0x?FF6), `out_of_range` (mayor que el último clúster). En FAT32 se ignoran los 4 bits altos.
- Cabecera (`HeadState`): `FAT[0]` con el byte de medio y el resto a unos, `FAT[1]` fin de cadena (sin
  los bits de volumen sucio y errores de E/S).
- **Selección**:
  - `auto`: en FAT32 con el reflejo desactivado (`ExtFlags` bit 7), la FAT activa; si no, FAT1 salvo que
    su cabecera no sea `ok` y la de otra copia sí (`fat_preferred`). Por entrada, si el sector de la
    preferida no es fiable se lee la misma entrada de otra copia legible (aviso `fat_fallback_copy` en la
    disposición del fichero), pero **solo** de una copia con la cabecera `ok` y con el reflejo activado:
    con el reflejo desactivado las demás copias están anticuadas. Si no hay ninguna, la entrada es
    ilegible y la cadena se corta (`--fat N` permite usar otra copia a petición). Nunca se mezclan copias
    legibles que difieren.
  - `Copy(n)`: solo esa copia; una entrada ilegible corta la cadena.
  - `None`: sin cadenas (`no_fat_selected`); todo se lee como contiguo desde el clúster inicial.
- **Comparación** (`compare`, tarea `start_fat_compare_task`): por copia, entradas ilegibles con sus
  LBA, reservadas, fuera de rango, defectuosas y libres; entre copias, entradas distintas (las 1000
  primeras con sus valores) y entradas ilegibles en alguna copia; libres según la preferida (si es
  legible entera).

## Directorios (`dir.rs`, `FatVolume::list_dir`)

- Raíz fija (FAT12/16), cadena hasta el fin de cadena (raíz FAT32 y subdirectorios, 2 MiB como mucho:
  `directory_too_large`) o, en directorios **borrados** y sin FAT, clústeres contiguos desde el primero:
  el primero debe estar libre (`first_cluster_allocated`, `first_cluster_unknown`) y empezar por `.`
  (apuntando a sí mismo) y `..` (`no_dot_entries`); los siguientes, libres y con todas sus ranuras
  plausibles, hasta la entrada 0x00. Si se acaban antes de encontrarla, `directory_end_not_found`: puede
  haber más entradas.
- **Clúster inicial**: la palabra alta (bytes 20-21) solo se usa en FAT32; en FAT12/16 esos bytes tienen
  otros usos (OS/2 y Windows NT guardan ahí los atributos extendidos) y se ignoran, también en `.`.
- Ranuras de 32 bytes con su posición; 0x00 termina el directorio. Una ranura no fiable no se interpreta
  (`slot_unreadable` con su LBA) y corta el nombre largo en curso (`lfn_interrupted`).
- Entradas vivas no válidas (atributos 0x40/0x80, caracteres prohibidos, espacio inicial) no se listan
  (`invalid_entry`). Los espacios internos se admiten (`EA DATA. SF`, `WP ROOT. SF`), vivos y borrados;
  solo la regla que decide si un clúster sin cadena parece un directorio los rechaza. Directorio con tamaño distinto de 0: `directory_with_size` (se lista). Fecha u hora
  fuera de rango: `invalid_time` (se presenta sin ella).
- Nombre largo válido: ordinales N | 0x40 ... 1, misma suma, tipo 0, clúster 0, terminador 0x0000 solo en
  la última parte seguido de 0xFFFF y suma igual a la del nombre corto; si no, `lfn_checksum`,
  `lfn_order`, `lfn_malformed` u `lfn_orphan` y se usa el nombre corto.
- **Problemas acotados**: las ranuras seguidas con el mismo problema (ilegibles del mismo sector, no
  válidas por lo mismo) se agrupan; un listado guarda 1000 como mucho y `slot_counts` da los recuentos
  exactos y los omitidos.
- **Borradas** (0xE5): entradas largas borradas inmediatamente anteriores con la misma suma, en orden
  inverso; el primer byte del nombre corto se recupera con la suma (biyección, INV-04 §3.6) si es un
  carácter válido (`first_char_recovered`). Sin nombre largo, el primer carácter es `_`
  (`first_char_unknown`). Las entradas de un directorio borrado llevan `in_deleted_dir` y se tratan
  como borradas.
- Nombres cortos en la página 850 con las marcas de minúsculas de `DIR_NTRes` y el 0x05 inicial como
  0xE5; etiqueta de la raíz (atributo 0x08) aparte.
- Fechas locales sin zona: creación (con centésimas), modificación y acceso (solo fecha).
- Rutas (`resolve`): absolutas, `/` o `\`, sin distinguir mayúsculas, por nombre largo o corto, solo
  entradas vivas; `.` y `..` no se admiten.
- Recorrido (`walk`): con borrados a petición. Los directorios **vivos se recorren antes que los
  borrados**: una entrada borrada con el clúster de un directorio vivo (renombrado o movido) nunca lo
  oculta, y ella queda como `first_cluster_allocated`. Un directorio al que se vuelve a llegar no se sigue
  (`cycles`, `directory_already_listed`); uno sin clúster inicial válido se informa (`start_invalid`).
- Límites del recorrido: profundidad 256, 4 Mi entradas, 512 MiB de rutas y 4 GiB de directorios leídos
  (`truncated`); 10 000 problemas guardados y 64 MiB de sus rutas (`problems_omitted`, con `lost` y
  `unreadable_slots` exactos). `is_complete()` es falso si puede faltar alguna entrada.

## Ficheros (`file.rs`)

### Disposición

- **Vivos**: se siguen `⌈tamaño / clúster⌉` enlaces con detección exacta de bucles (lista para cadenas
  cortas, mapa de bits del volumen para las largas). Inicio no válido (`start_invalid`), enlace a libre,
  defectuoso, reservado o fuera del volumen (`chain_bad_link`), entrada ilegible
  (`fat_entry_unreadable`), fin prematuro (`chain_ends_early`) o bucle (`chain_loop`) cortan la cadena:
  lo que falta es `unmapped`. Cadena más larga que el tamaño: `chain_longer_than_size` (aviso). Como
  mucho 1 Mi tramos (`too_many_extents`).
- **Borrados** (y cualquier fichero con la selección `None`): `⌈tamaño / clúster⌉` clústeres desde el
  inicial, contiguos o saltando los asignados (`clusters_skipped`). Por clúster: libre → el primero
  `data` y los demás `assumed`; asignado → `possibly_overwritten` (`clusters_allocated`); entrada ilegible
  → `possibly_overwritten` (`allocation_unknown`); fuera del volumen → `unmapped` (`beyond_volume`).
- **Inicio dudoso** (`start_high_word_missing`): algunos sistemas ponen a cero la palabra alta del clúster al
  borrar en FAT32. Si el volumen tiene clústeres por encima de 0xFFFF y la entrada borrada tiene esa
  palabra a cero, el inicio real puede ser otro: ningún clúster es `data` (el primero también es `assumed`)
  y la recuperabilidad es `unknown`, aunque el fichero estuviera de verdad por debajo de 0x10000 (no se
  puede distinguir). Un directorio borrado así solo se lista si su `.` apunta al mismo clúster, y con el
  aviso.
- **Recuperabilidad** de un borrado: `full` (vacío o un solo clúster libre), `likely` (todos libres, más de
  uno), `partial`, `none`, `unknown` (sin FAT o con el inicio dudoso).

### Estados de los tramos

| Estado | Bytes | Fiable | Al copiar |
|---|---|---|---|
| `data` | del disco, posición conocida | sí | tal cual |
| `assumed` | del disco, posición supuesta | no | tal cual (se informa) |
| `possibly_overwritten` | del disco, clúster asignado o desconocido | no | patrón salvo `include_reallocated_bytes` |
| `unreadable` | sector ilegible (con su LBA) | no | patrón |
| `unmapped` | sin clúster conocido | no | patrón |
| `outside_source` | más allá del final del origen | no | patrón |

El patrón es `BAD!` alineado al desplazamiento del fichero. Lecturas de 16 MiB como mucho; copia por
trozos de 1 MiB; informe con bytes por estado y los 10 000 primeros tramos no fiables.

## API (`mr-api`) y CLI

- `fat_open`, `fat_list_dir`, `fat_resolve`, `fat_compare` / `start_fat_compare_task`, `fat_extract` /
  `start_fat_extract_task` (progreso en bytes, cancelación). Errores: `FatApiError` (`Fat` o `Api`, con
  código estable); en las tareas se convierten a `ApiError` (los del lector como `InvalidArgument` con
  el código en el mensaje) para no cambiar `ApiError` ni la ABI.
- Extracción: carpeta validada con `mr_recover::dest::prepare_root` y `ApiSink` (nunca el origen ni
  dentro de él); cada fichero con `create_output` (`check_output_path`, temporal y publicación sin
  sustituir); nombres con `mr_recover::names::dest_name`; conflictos ` (2)`, ` (borrado)`; directorios
  comprobados con `check_contained`. Se escribe primero lo vivo y después lo borrado, y cada directorio
  del volumen tiene su propia carpeta: dos con el mismo nombre nunca se mezclan. El resumen lleva los
  problemas de directorio, los omitidos, las entradas perdidas (`lost_entries`) y `truncated`.
- CLI: `fat-info`, `fat-ls`, `fat-extract` con `--fat auto|1|2|none`, `--boot-tolerant`,
  `--skip-allocated` (ayuda: `memrescue-cli help fat`). Códigos: 0 correcto; 3 si alguna FAT tiene
  sectores ilegibles (`fat-info`), puede faltar alguna entrada (`fat-ls` y `fat-extract`: ranura ilegible
  o no válida, directorio con la cadena rota, demasiado grande, sin inicio válido, repetido, con `.`
  incoherente o borrado no verificable, o límite del recorrido) o algún fichero extraído no es íntegro o es
  un borrado (`fat-extract`); 1 error; 2 uso. Los problemas que no quitan entradas (nombres largos, fechas,
  directorio con tamaño) no cambian el código. `fat-ls --json` añade `complete`, `truncated` y
  `problems_omitted`.

## Pruebas

- Unitarias y de volumen (`core/mr-fs-fat/src`): generador sintético `testvol` escrito aparte del lector
  (característica `test-support`), FAT12/16/32, nombres largos y no ASCII, fragmentación, borrados
  (contiguos, reutilizados, saltando asignados, directorios borrados), FAT1 ilegible o distinta, cabecera
  dañada, copia del arranque, estricto y tolerante, cadenas rotas y bucles, sectores ilegibles de datos y
  de directorio, nombres largos dañados, volumen truncado, sin FAT, ciclos de directorios y fuzzing.
- `mr-api` (`fat.rs`) y CLI (`cli/tests/fat.rs`): extracción a una carpeta, borrados, conflictos, destino
  dentro del origen rechazado, cancelación, códigos de salida y origen sin cambios.
- Corpus (`.github/workflows/fat-corpus.yml`): `mkfs.fat` y mtools en un ejecutor Ubuntu desechable
  (`tests/generators/fat/generate.sh`); The Sleuth Kit construye los manifiestos
  (`build_manifests.py`); la prueba `core/mr-fs-fat/tests/fat_corpus.rs` (`--ignored`) y `fat-extract`
  (`check_extract.py`) se comparan con ellos y con el intent del generador.

## Pendiente

- Integración en `mr-vfs` y `mr-recover`, FFI e interfaz; escáner de fragmentos FAT (SC-06);
  elección de página de código (FS-15); «no usar sectores malos» del mapa de sectores en la
  reconstrucción (SC-10).
- `read.rs` y el patrón de estados por tramo duplican ayudantes de `mr-fs-ntfs` a propósito (sin
  abstracción común con exFAT mientras se desarrollan en paralelo): refactorizar a un módulo común
  cuando estén los dos.
