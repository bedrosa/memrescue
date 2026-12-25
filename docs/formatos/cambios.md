# Cambios diferidos y fichero de cambios (`MRCHANGE`, versión 1)

Issue #101 (IM-07, IM-08; base de HX-05, PT-07 y M12), ADR-045. Implementación en
`core/mr-changes` (`layer.rs`, `store.rs`, `format.rs`, `export.rs`, `mode.rs`), API en `mr-api`
(`changes.rs`) y CLI (`memrescue-cli changes`).

## Qué es

Una **capa de cambios diferidos** (`ChangeLayer`) superpone sectores modificados a un origen de solo
lectura. Nada se escribe nunca en el origen: los cambios viven en memoria, en una carpeta de trabajo
o en el fichero de cambios, y la única forma de materializarlos en M11 es **exportar a una imagen
nueva**. Aplicar los cambios sobre el propio dispositivo o imagen queda para M12, tras auditoría.

## Modelo

- **Versión de sector**: contenido completo del sector y, si no se ha escrito entero, una **máscara**
  de bytes escritos (`tamaño de sector / 8` bytes; bit `i` del byte `i / 8`, del menos significativo
  al más). Una versión cuya máscara se completa pasa a ser completa (sin máscara).
- **Estado actual**: mapa `sector → versión`. Los bytes no escritos de un sector parcial se toman del
  origen **en el momento de leer**, con su estado de validez.
- **Historial lineal**: cada escritura es un paso con, por sector tocado, `(sector, antes, después)`.
  Deshacer y rehacer solo cambian el mapa. Escribir tras deshacer descarta lo que se podía rehacer
  (y libera sus versiones) y los puntos de restauración posteriores a la posición actual.
- **Puntos de restauración**: nombre (1 a 128 bytes UTF-8, únicos, como mucho 1024) y posición del
  historial. Restaurar = deshacer o rehacer hasta esa posición.
- **Consolidar** (`flatten`): el estado actual pasa a ser un único paso; se liberan las versiones
  intermedias, lo que se podía rehacer y los puntos. **Descartar** (`discard`): se borra todo.
- **Comparación**: tramos modificados respecto al origen con bytes escritos, bytes distintos de un
  original fiable y sectores cuyo original no es fiable (`compare_with_source`); y tramos cuya
  versión difiere entre dos posiciones del historial (`diff`).

## Lectura combinada y mapa de validez

`ChangeLayer` implementa `BlockDevice`: `read_at` es exacta byte a byte en cualquier desplazamiento y
longitud (cruza límites de sector y de bloque) y `allocation` devuelve la del origen con los sectores
modificados como `Data`. `read_mapped(lba, nº, política)` entrega además un estado por sector
(`CombinedState`):

| Estado | Contenido | ¿Fiable? |
|---|---|---|
| `Source(estado)` | Sector sin cambios: el estado del origen (`Read`, `Recovered`, `Unreadable`, `Skipped`, `Sparse`) | El del origen |
| `Modified` | Sector modificado: escrito por completo, o escrito en parte sobre un sector fiable del origen | Sí |
| `ModifiedOverFill(estado)` | Escrito en parte sobre un sector **no fiable** del origen: los bytes no escritos son el patrón de relleno | **No** |

**Regla**: un sector ilegible o saltado que el usuario sobrescribe **por completo** pasa a ser
«datos modificados» (`Modified`, fiable): sus bytes son los que escribió el usuario, no relleno. Si
solo lo sobrescribe en parte, conserva la no fiabilidad de los bytes que vienen del origen
(`ModifiedOverFill`). Como dispositivo (`read_at`), leer bytes no escritos de un sector ilegible
falla igual que en el origen, así que el lector tolerante (`mr_io::resilient`) lo marca `Unreadable`;
un sector sobrescrito por completo se lee sin error. Solo se leen del origen los sectores que hacen
falta (los escritos por completo no se leen).

Solo se pueden modificar sectores completos del origen; los bytes finales que no completan un sector
se leen y se exportan, pero no se editan. Una escritura mide como mucho 64 MiB.

## Memoria acotada (`Limits`)

| Límite | Por defecto | Al superarlo |
|---|---|---|
| `mem_budget` (datos de versiones en memoria) | 64 MiB | Las versiones nuevas van al fichero de desbordamiento de `spill_dir`; sin carpeta, `MemoryBudgetExceeded` y nada cambia |
| `max_versions` (versiones vivas, unos 80 B de índice cada una) | 1 048 576 (máximo absoluto 2^28) | `LimitExceeded` y nada cambia |
| `max_steps` | 100 000 | `LimitExceeded` |

El fichero de desbordamiento (`.mrchanges-<pid>-<n>.mrspill`) se crea en exclusiva en la carpeta
indicada (en `mr-api`, validada con `check_output_path`: nunca el origen ni un dispositivo) y se
borra al cerrar la capa. Tras **guardar** o **cargar**, los datos de todas las versiones se leen del
fichero de cambios y la memoria y el desbordamiento se liberan. Toda operación es atómica: si falla
(límite, memoria, E/S), la capa no cambia.

## Modo global de solo lectura (IM-08)

Un único interruptor por proceso (`mr_changes::mode`, en `mr-api` `read_only_mode` y
`set_read_only_mode`), **activado al iniciar**. Mientras está activado fallan con
`ChangeError::ReadOnly(operación)`, antes de tocar nada, todas las operaciones de este crate que
modifican un conjunto de cambios o escriben un fichero: escribir, deshacer, rehacer, ir a una
posición o punto, crear o borrar puntos, consolidar, descartar, guardar, exportar y desbordar. Leer,
comparar y cargar están siempre permitidos. `mr-api` lo comprueba también antes de crear el fichero
de salida, y la exportación lo vuelve a comprobar en cada bloque (si se activa a mitad, se detiene y
no publica nada). Desactivarlo nunca permite escribir en un origen. En `mr-api`, un `ChangeError`
se convierte en `ApiError::InvalidArgument` con el texto (salvo E/S y cancelación).

## Salidas

Solo hay dos, ambas con `create_output` (nunca el origen, sus segmentos ni sus ficheros externos,
nunca un dispositivo ni un directorio; temporal en el mismo directorio y publicación atómica):

1. **Fichero de cambios** (`changes_save`): si existe, solo se sustituye con `overwrite` y si empieza
   por la firma `MRCHANGE`; cualquier otro fichero se rechaza.
2. **Exportación** (`changes_export`, `start_changes_export_task`): imagen RAW **nueva** del tamaño del
   origen; nunca sustituye un fichero existente. Por defecto los sectores ilegibles del origen se
   escriben con el patrón de relleno y se informan (`ExportReport`: recuentos por estado, tramos no
   fiables, bytes finales no fiables y SHA-256 de lo escrito, que incluye el relleno si lo hay); con
   `OnError::Fail`, el primer ilegible detiene la exportación. Progreso en sectores y cancelable.

`changes_source` presenta la vista combinada como origen de solo lectura (visor, NTFS) y conserva las
rutas del origen, así que ninguna salida validada contra ella puede ser el origen.

## Formato del fichero

Binario, little-endian, escrito en secuencia: cabecera, `V` versiones, `S` pasos, `R` puntos y cola.
Cada registro termina con su **CRC-32** (IEEE, `crc32fast`) calculado sobre el registro sin el CRC, y
la cola lleva el **SHA-256** de todo lo anterior.

### Cabecera

| Despl. | Tamaño | Campo |
|---|---|---|
| 0 | 8 | Firma `MRCHANGE` |
| 8 | 2 | Versión del formato: **1** (otra se rechaza) |
| 10 | 2 | Indicadores: 0 (otro valor se rechaza) |
| 12 | 4 | Tamaño de sector del origen (potencia de 2 entre 512 y 65536) |
| 16 | 8 | Tamaño del origen en bytes |
| 24 | 8 | Sectores completos (= tamaño / sector) |
| 32 | 1 | Tipo de huella: 0 sin huella (los 32 bytes siguientes a cero), 1 SHA-256 |
| 33 | 32 | Huella: SHA-256 del tamaño (u64), del sector (u32) y de los 16 primeros sectores leídos en modo estricto |
| 65 | 8 | `V`, número de versiones |
| 73 | 8 | `S`, número de pasos |
| 81 | 8 | Posición actual (pasos aplicados, ≤ `S`) |
| 89 | 4 | `R`, número de puntos (≤ 1024) |
| 93 | 2 | Longitud de la descripción (≤ 4096) |
| 95 | n | Descripción del origen, UTF-8 (informativa) |
| 95+n | 4 | CRC-32 de la cabecera |

### Registros

| Registro | Contenido |
|---|---|
| Versión | `'V'`, sector (u64, < sectores), indicadores (u8: bit 0 = parcial; otros bits, rechazo), datos (sector bytes), máscara (sector/8 bytes, solo si es parcial; no puede estar vacía ni completa), CRC-32 |
| Paso | `'S'`, longitud de la etiqueta (u16, ≤ 256), etiqueta UTF-8, número de cambios (u32, 1 a `V`), cambios `(sector u64, antes u64 o FFFF FFFF FFFF FFFF, después u64)` con sectores **estrictamente crecientes**, CRC-32 |
| Punto | `'P'`, posición (u64, ≤ `S`), longitud del nombre (u8, 1 a 128), nombre UTF-8 (único), CRC-32 |
| Cola | `MRCHGEND`, longitud total del fichero (u64), SHA-256 de todos los bytes anteriores (32) |

Las versiones se escriben en el orden de los pasos; las del paso `k` son las «después» de sus
cambios.

### Validación al cargar

Se valida **todo** el fichero antes de usar nada, con memoria proporcional al número de versiones y
nunca a los datos: firma (`NotAChangeSet`), versión (`UnsupportedVersion`), indicadores, tamaño de
sector y número de sectores, recuentos dentro de los límites, UTF-8, CRC de cada registro y SHA-256
final (`Checksum`), datos que faltan (`Truncated`) o que sobran (`TrailingData`), máscaras canónicas,
sectores dentro del origen. **Solapes** (`Overlap`): un paso que repite o desordena un sector. Y la
coherencia del historial (`Invalid`): cada versión pertenece exactamente a un cambio y a su sector, el
«antes» de cada cambio es exactamente la versión que dejan los pasos anteriores, ninguna versión queda
sin paso, los puntos están dentro del historial y no se repiten.

Al cargar para un origen se comprueba además que corresponde (`SourceMismatch`): mismo tamaño y
sector, y, si el fichero tiene huella, la misma huella; si los primeros sectores del origen ya no se
pueden leer, también se rechaza (no se puede comprobar). Un fichero sin huella (origen con algún
ilegible entre los 16 primeros sectores al crearlo) solo se comprueba por tamaño y sector.

## CLI (`memrescue-cli changes`)

`changes ORDEN <imagen> --changes F [ORIGEN]`. Solo leen: `show [--json]`, `read --lba N [--count M]`
(código 3 si algún sector no es fiable) y `diff [--json] [--from-step A --to-step B]`. Modifican F o
escriben un fichero y necesitan `--allow-changes` (que desactiva el modo de solo lectura solo para esa
orden; sin ella, código 2): `write (--offset N | --lba N) (--hex BYTES | --data FICHERO) [--label T]`
(crea F si no existe), `undo` y `redo [--steps N]`, `point --name P`, `restore --name P`,
`flatten [--label T]`, `discard` y `export -o SALIDA` (código 3 si la imagen exportada tiene sectores
no fiables). Tras cada orden que modifica, F se vuelve a guardar. `--spill-dir DIR` indica la carpeta
de trabajo.

## Pruebas

Datos sintéticos en memoria y en directorios temporales; nunca un dispositivo.

| Prueba | Qué demuestra |
|---|---|
| `random_sequences_match_a_simple_model` | 12 semillas × 300 operaciones aleatorias (escrituras cortas y largas, deshacer, rehacer, puntos, restaurar, consolidar, descartar, `diff`, guardar y recargar, volver a guardar sobre el fichero abierto) contra un modelo de instantáneas por byte: lecturas exactas en desplazamientos aleatorios (y fallo exacto donde hay bytes no escritos de un ilegible), estados y datos de `read_mapped`, recuentos, posición, puntos |
| `random_sequences_with_spill_keep_memory_bounded` | Lo mismo con 2 KiB de memoria y desbordamiento: la memoria residente nunca supera el presupuesto y los desbordamientos se borran |
| `combined_reads_are_exact_across_sector_boundaries` | Escritura que cruza 4 sectores desde la mitad de uno; lecturas en los bordes; parcial que se completa; límites de escritura; bytes finales |
| `unreadable_sectors_follow_the_documented_rule` | Ilegible sobrescrito por completo → `Modified`; en parte → `ModifiedOverFill` con relleno; `read_at` y lector tolerante coherentes |
| `allocation_marks_modified_sparse_sectors_as_data` | Disperso modificado como `Data`, el resto disperso |
| `read_only_mode_blocks_every_write_path` | Cada operación de escritura falla con su `WriteOp`; ni la capa ni los ficheros cambian; leer, comparar y cargar siguen; la exportación se detiene si el modo se activa a mitad |
| `spill_is_a_write_path_too`, `memory_budget_without_spill_dir_fails_atomically`, `version_and_step_limits` | Desbordamiento con fichero que se borra; presupuesto sin carpeta atómico; tras guardar, memoria a cero; límites de versiones y pasos |
| `restore_points_and_history_branches`, `compare_with_source_counts_changed_bytes` | Puntos descartados con una rama nueva; `diff`; recuentos de la comparación |
| `saved_file_round_trips_and_is_bound_to_its_source` | Ida y vuelta; otro tamaño, otra huella, huella no comprobable, límites más estrictos y fichero ajeno se rechazan |
| `fuzz_truncated_and_corrupted_files_are_rejected` | Truncado en **cada** longitud, un byte de más, 3000 ficheros con 1 a 4 bits cambiados, 2000 basuras y prefijos con basura: siempre un error, nunca un pánico |
| `structurally_invalid_files_with_valid_checksums_are_rejected` | Ficheros con sumas correctas y contenido no válido: versión 0 y 2, registros solapados y desordenados, versión de dos cambios, inexistente, de otro sector o sin paso, «antes» incoherente, posición, sectores y tamaño de sector, máscaras no canónicas, puntos fuera o repetidos, paso vacío |
| `fuzz_random_structures_never_panic` | 1500 estructuras mutadas al azar y codificadas con sumas correctas |
| `export_writes_the_combined_view_and_reports_untrusted_sectors` | Exportación igual a la vista combinada (con bytes finales), recuentos, tramos no fiables, SHA-256, modo estricto, cancelación |
| `tests/default_mode.rs` | En un proceso nuevo el modo está activado y bloquea la edición |
| `mr-api` (`changes::tests`, 3) | Crear, guardar (nunca sobre el origen ni sobre un fichero ajeno; `OutputExists`), cargar, exportar como tarea (nunca sobre un fichero existente ni el origen), vista como origen que protege las rutas; modo de solo lectura antes de crear ficheros; carpeta de trabajo validada; el origen no cambia |
| CLI (`cli/tests/changes.rs`) | Todas las órdenes de extremo a extremo, código 2 sin `--allow-changes` sin crear nada, exportación exacta, destinos prohibidos con código 1; la imagen no cambia |
