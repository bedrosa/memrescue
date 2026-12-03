# exFAT: región de arranque, FAT, bitmap, conjuntos de entradas, borrados y datos

Lector de solo lectura `core/mr-fs-exfat` (issue #86, ADR-035). Investigación previa:
`investigacion/dmde-fase2/INV-04-exfat.md`. Expuesto en `mr-api` (`exfat_*`) y en la CLI
(`exfat-info`, `exfat-ls`, `exfat-extract`); la FFI, la interfaz, `mr-vfs` y `mr-recover` llegarán en
issues posteriores.

## Especificación usada

Microsoft, *exFAT file system specification* (§3 regiones de arranque, §4.1 FAT, §6 plantillas de
entradas, §7.1 a §7.9 entradas, §8.2 entradas no reconocidas, §9 límites). No se usa ningún otro
lector como fuente; exfatprogs, el controlador de Linux y The Sleuth Kit solo generan y comprueban el
corpus.

## Interfaz

| Elemento | Qué hace |
|---|---|
| `ExfatVolume::open(dev, OpenOptions { mode, retries })` | Región de arranque, FAT activa, raíz, bitmap, tabla de mayúsculas, etiqueta y GUID; `VolumeInfo` con anomalías tipadas y `confidence()` |
| `list_root`, `list_dir(&DirEntry)`, `list(&Target)` | `DirListing`: entradas vivas y borradas (`DirEntry`) y `DirAnomaly` |
| `resolve(ruta, include_deleted)` | `Target::Root` o `Target::Entry`; sin distinguir mayúsculas con la tabla del volumen |
| `walk(&Target, ruta, &TreeOptions, &dyn TreeObserver)` | Árbol con límites (elementos, profundidad), ciclos y cancelación |
| `content(&DirEntry)` → `FileContent` | `read(offset, len)` (máximo 16 MiB) y `copy_to(writer)` con `CopyReport` |
| `assess(&DirEntry)` | Clústeres con contenido clasificados y recuperabilidad de un borrado, sin leer datos |
| `layout_of(&DirEntry)` | Tramos de clústeres (`Extent`, `ExtentKind::Exact`/`Stale`) y `ChainIssue` |
| `testimg` (característica `test-support`) | Generador sintético de las pruebas |

## Lectura con el mapa de validez

Toda lectura pasa por `mr_part::sector::read_trusted` (copia local de `read_span`): un sector
ilegible o saltado nunca se interpreta como estructura ni se entrega como dato.

## Región de arranque

- Sector de arranque válido: `EXFAT   `, `55 AA`, `MustBeZero` a cero, `BytesPerSectorShift` 9 a 12,
  clúster de hasta 32 MiB, `NumberOfFats` 1 o 2, revisión 1.x, `VolumeLength` ≥ 1 MiB sin
  desbordamiento, `FatOffset` ≥ 24, FAT dentro del volumen y suficiente para `ClusterCount` + 2,
  montículo tras las FAT, `ClusterCount` entre 1 y 2^32 - 11 y que cabe, raíz en el montículo.
  Avisos (`BootNote`): salto distinto de `EB 76 90`, `PercentInUse` fuera de rango, `ActiveFat` sin
  segunda FAT, `VolumeDirty`, `MediaFailure`.
- Examen de cada región (`RegionProbe`): `valid`, `checksum_mismatch`, `checksum_unverifiable`
  (algún sector de la región ilegible o fuera del origen), `invalid`, `unreadable`,
  `outside_source`. La copia se busca en el sector 12 del tamaño que declara la principal; si la
  principal no dice nada, en los cuatro tamaños posibles con el mismo tamaño declarado.
- Elección: principal válida; si no, copia válida (`main_boot_region_unusable`, `Compensated`); en
  modo **tolerante**, un sector de arranque válido con la suma mal o no comprobable
  (`boot_checksum_ignored`, `Suspicious`). Si no, `ExfatError::NotExfat` con
  `tolerant_possible`. Con la principal en uso, la copia se compara por su suma
  (`backup_boot_region_differs`) o se informa (`backup_boot_region_unusable`).
- Sectores extendidos sin `AA550000h`: aviso (`extended_boot_signature`).
- `NumberOfFats` = 2 (TexFAT): `ExfatError::TexFatUnsupported`.

## FAT, bitmap y tabla de mayúsculas

- FAT activa (la primera): `FatEntry` = `Next`, `EndOfChain`, `Bad`, `Zero`, `Invalid` o
  `Unreadable`. Bitmap: `Alloc` = `Allocated`, `Free`, `Unknown`. Ambas tablas se leen por páginas
  de 64 KiB con 64 páginas en memoria; el bitmap puede estar en varios tramos (su propia cadena
  FAT) y lo que ningún tramo describe es `Unknown`.
- Raíz: cadena FAT hasta su fin (como mucho 256 MiB). Entradas críticas: primer bitmap (`81h`,
  `BitmapFlags` bit 0 a 0; uno de más es `bitmap_extra`), tabla de mayúsculas (`82h`), etiqueta
  (`83h`, hasta 11 caracteres) y GUID (`A0h`, con su suma). Una primaria crítica desconocida es
  `unknown_critical_entry`.
- Bitmap no utilizable (`bitmap_missing`, `bitmap_invalid`: primer clúster, tamaño menor que
  `ceil(ClusterCount / 8)` o cadena incompleta) y tabla no utilizable (`upcase_missing`,
  `upcase_invalid`: primer clúster, tamaño 1 a 128 KiB, cadena, sectores ilegibles, suma o
  contenido): en modo **estricto**, `ExfatError::CriticalStructure`; en modo tolerante, asignación
  desconocida o plegado de reserva, con la anomalía (`Suspicious`).

## Cadenas de clústeres (`layout`)

- `NoFatChain` = 1: un tramo contiguo desde `FirstCluster` (la FAT no se lee); si se sale del
  montículo, `beyond_heap`.
- `NoFatChain` = 0: la FAT clúster a clúster hasta cubrir `ceil(DataLength / clúster)` (en
  directorios, como mucho 256 MiB). Detección **exacta** de repeticiones (ciclo o cruce con
  cualquier tramo anterior, con un árbol de tramos): `chain_repeated_cluster`. Otros cortes:
  `first_cluster_invalid`, `chain_early_end`, `chain_zero_link`, `chain_bad_cluster`,
  `chain_invalid_link`, `chain_unreadable_link`, `chain_too_fragmented` (más de 2^20 tramos). Lo que
  queda tras un corte no tiene mapa.
- En un borrado (o dentro de un directorio borrado) con cadena FAT, el primer clúster es `Exact` y
  los demás `Stale`.

## Conjuntos de entradas

- Se interpretan solo entradas de 32 bytes enteras en estado `data`; las demás forman zonas
  `untrusted_entries`. `00h` termina el directorio.
- Vivo: `85h` con `SecondaryCount` 2 a 18, `C0h` y secundarias en uso. Borrado: `05h` con `40h` y
  secundarias sin uso (`InUse` = 0). Cualquier otra combinación es `broken_set` /
  `broken_deleted_set` y nunca se presenta como fichero.
- `SetChecksum` (`ok`, `ok_in_use_restored` para borrados, `mismatch`). Problemas de la entrada
  (`EntryIssue`): `set_checksum`, `name_hash`, `name_incomplete`, `empty_name`,
  `valid_length_exceeds_data` (se usa `DataLength`), `allocation_inconsistent` (se trata como
  vacío), `directory_length`, `size_exceeds_heap` (el contenido no se lee),
  `unknown_critical_secondary`.
- Marcas de tiempo (`Timestamp::iso`): `AAAA-MM-DDTHH:MM:SS.cc` con `±HH:MM` si `OffsetValid`;
  `None` si algún campo está fuera de rango.

## Contenido (`data`)

| Estado | Bytes | Fiable | En la extracción |
|---|---|---|---|
| `data` | del disco, posición exacta (y en un borrado, clúster libre) | sí | datos |
| `beyond_valid_data` | ceros de `ValidDataLength` a `DataLength`, nunca leídos | sí (formato) | ceros, contados aparte, no son datos recuperados |
| `unverified` | del disco, posición por enlaces FAT de un borrado o conjunto con la suma mal | no | bytes del disco, marcados |
| `possibly_overwritten` | del disco, clúster de un borrado asignado o con asignación desconocida | no | bytes del disco, marcados |
| `unreadable` | sector ilegible (con su LBA) | no | patrón `BAD!` |
| `unmapped` | sin posición (cadena rota) | no | patrón |
| `outside_source` | más allá del origen | no | patrón |

Recuperabilidad de un borrado (sobre los clústeres que cubren `[0, ValidDataLength)`): `full`
(posición exacta y libres), `probable` (libres, alguno por enlaces FAT), `partial`, `none`. Un vivo
con clústeres libres en el bitmap lo cuenta (`live_marked_free`) sin cambiar la lectura.

## API y CLI

- `mr_api::exfat_open(src, mode)`, `exfat_list`, `exfat_tree` / `start_exfat_tree_task`,
  `exfat_extract` / `start_exfat_extract_task` (`ExfatExtractRequest`, `ExfatExtractReport`). Los
  errores propios son `ExfatApiError` (sin variante nueva en `ApiError`, que la ABI enumera).
- Extracción: destino validado con `mr_recover::dest::prepare_root` sobre `ApiSink` (nunca el origen
  ni dentro de él, ni un dispositivo, ni un punto de reanálisis), directorios con
  `check_contained`, ficheros con `create_output` (y por tanto `check_output_path`), nombres con
  `mr_recover::names::dest_name` y conflictos renombrados (` (2)`, ` (borrado)`), sin sustituir nunca.
- CLI: `exfat-info` (`--json`), `exfat-ls [RUTA] [-r] [--deleted] [--json]`,
  `exfat-extract [RUTA...] --to DIR [--deleted] [--json]`; `--exfat-tolerant` en los tres; opciones
  de origen comunes. Códigos: 0 íntegro, 3 algo no íntegro (borrados, tramos no fiables, zonas de
  directorio ilegibles en `exfat-ls`), 1 error, 2 uso.

## Pruebas

- Unitarias (`cargo test -p mr-fs-exfat`): campos del arranque, suma, FAT y bitmap con sectores
  ilegibles y tramos, cadenas rotas y cruzadas, tabla de mayúsculas y `NameHash`, marcas de tiempo,
  volumen sintético completo (vivos, fragmentados, `ValidDataLength`, borrados contiguos y
  fragmentados, directorio borrado, clústeres reutilizados, FAT a cero), región principal dañada o
  ilegible, sumas dañadas en las dos regiones, TexFAT, bitmap y tabla ausentes o dañados, sectores
  ilegibles en datos y directorios, conjuntos dañados, origen truncado, árbol con cancelación y
  límites, sectores de 4096 B y fuzzing de los metadatos.
- `mr-api` (3) y CLI (`cli/tests/exfat.rs`, 3): extracción con destino validado, conflictos,
  rechazo del destino dentro del origen, códigos de salida y origen sin cambios.
- Corpus (`.github/workflows/exfat-corpus.yml`, `tests/generators/exfat/exfat_corpus.py`,
  `core/mr-fs-exfat/tests/exfat_corpus.rs`): mkfs.exfat crea cuatro volúmenes (clústeres de 512 B,
  4 KiB y 32 KiB), el controlador de Linux los puebla, `fsck.exfat -n` los acepta, el núcleo en solo
  lectura y `fls` dan la verdad y el lector debe coincidir: rutas, tamaños, SHA-256, borrados con su
  contenido original (contiguos `full`, fragmentados `probable`) y un borrado sobrescrito al llenar
  el volumen (`possibly_overwritten`).

## Limitaciones

- TexFAT no se admite. Sin imágenes de Windows (el corpus es del controlador de Linux).
- Ni marcas de tiempo ni atributos en los ficheros extraídos; sin diario de la extracción.
- Sin FFI, interfaz, integración en `mr-vfs`/`mr-recover` ni escáner de fragmentos (SC-06).
