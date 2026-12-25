# Mapa de clústeres: quién ocupa cada clúster del volumen

Crate: `core/mr-vfs` (`mr_vfs::clusters`, origen NTFS en `mr_vfs::clusters_ntfs`). Issue #100 (M11,
paridad SC-12), decisiones en ADR-044. Solo lee metadatos: no lee el contenido de los ficheros ni
escribe nada. Servirá después para filtrar el escaneo RAW (RW-05: no buscar firmas en clústeres de
ficheros vivos).

## Modelo

El motor no conoce ningún sistema de archivos. Un **origen** (`ClaimSource`) le da tres cosas:

| Qué | Contenido | NTFS |
|---|---|---|
| Reclamaciones | Tramo `[inicio, fin)` de clústeres, objeto dueño y tipo (`vivo`, `metadatos`, `defectuoso`, `borrado`), en una pasada completa por los metadatos | Runs de **todos** los atributos no residentes de cada registro de la MFT leído e interpretado, atribuidos a su registro base |
| Asignación | Libre, asignado o desconocida por tramo, de la estructura de asignación del propio sistema de archivos | `$Bitmap` leído por páginas a través del mapa de validez |
| Tramos de un objeto | Para la consulta por nodo | Runs de los atributos no residentes del fichero (base y extensiones de su `$ATTRIBUTE_LIST`) |

FAT, exFAT y los demás sistemas podrán añadirse con otro origen (cadenas de la FAT, mapa de bits de
exFAT...) sin cambiar el motor, las clases ni los informes.

### Tipos de reclamación en NTFS

| Tipo | Registros |
|---|---|
| `metadatos` | Registro base en uso del sistema: 0 a 15 salvo la raíz (5), y el contenido de `$Extend` (recorrido de su índice, como mucho 65 536 registros y 16 niveles; si no se completa, aviso `extend_incomplete`) |
| `defectuoso` | Atributo `$Bad` de `$BadClus` (registro 8): clústeres que el sistema de archivos marcó como defectuosos |
| `vivo` | Cualquier otro registro base en uso (también la raíz y los directorios: sus índices `$INDEX_ALLOCATION` y `$BITMAP`) |
| `borrado` | Registro no en uso que conserva atributos no residentes (su lista de clústeres puede ser antigua) |

Un registro de extensión reclama para su registro base. Los registros ilegibles, dañados, fuera del
origen o sin run que los cubra **no reclaman nada** y se cuentan como avisos (`records_unreadable`,
`records_damaged`, `records_outside_source`, `records_unmapped`), igual que los atributos de registros
en uso con runs no válidos (`invalid_runs`) o un atributo mal formado (`attribute_errors`).

## Clases

Cada tramo de clústeres contiguos con la misma situación recibe una clase:

| Dueños en uso | Asignación | Borrados | Clase | Significado |
|---|---|---|---|---|
| 2 o más | cualquiera | cualquiera | `conflicto_varios_duenos` | Clústeres cruzados entre objetos en uso |
| 1 | libre | cualquiera | `conflicto_dueno_libre` | Un objeto en uso lo reclama pero el mapa dice libre |
| 1 | asignado o desconocida | cualquiera | `vivo`, `metadatos` o `defectuoso` | Dueño único, del tipo de su reclamación |
| 0 | asignado | cualquiera | `asignado_sin_dueno` | Asignado sin dueño conocido (registro ilegible, runs no válidos, fuga) |
| 0 | desconocida | cualquiera | `desconocido` | No se pudo leer la asignación |
| 0 | libre | 0 | `libre` | |
| 0 | libre | 1 | `borrado` | Libre y reclamado por un borrado: candidato a recuperación |
| 0 | libre | 2 o más | `conflicto_varios_borrados` | No se sabe cuál de los borrados lo escribió el último |
| (límite) | | | `conflicto_limite` | Se descartaron reclamaciones de ese clúster por el límite de memoria |

Reglas de seguridad:

- **Nada ilegible da un dueño.** Un registro que no se pudo leer e interpretar no reclama nada (sus
  clústeres asignados quedan `asignado_sin_dueno`); un bit ilegible de `$Bitmap`, un mapa corto o
  inutilizable dan `desconocido`, nunca `libre`. Un dueño leído con asignación desconocida sigue
  siendo dueño, con `asignacion = desconocida` en el tramo.
- **Los avisos se dicen siempre**: con registros sin leer, un clúster con dueño podría estar
  reclamado también por ellos (el aviso lo explica).
- **El límite nunca inventa**: si un clúster tiene más reclamaciones de las que caben, es
  `conflicto_limite`, no la clase de las que quedaron.
- Un borrado que reclama un clúster con dueño vivo no cambia la clase (`vivo`), pero el tramo lo
  cuenta (`borrado`, `borrados`): es el caso del fichero borrado sobrescrito.

Cada tramo lleva: primer clúster, clústeres, clase, asignación, dueño en uso (el menor si hay varios)
y número de dueños en uso, borrado (el menor) y número de borrados. Los tramos contiguos con los
mismos valores se unen.

## Memoria acotada

El volumen se recorre por **ventanas** `[lo, hi)`. En cada pasada por la MFT solo se guardan las
reclamaciones que cortan la ventana (y los tramos pedidos). Si superan `max_claims` (2 000 000 por
defecto, 32 B cada una: 64 MiB), la ventana se reduce a la mediana de los inicios guardados, se
descartan las que quedan fuera y la pasada sigue; la pasada siguiente empieza en `hi`. La asignación
se pide por trozos de `chunk_clusters` (1 Mi clústeres) a `$Bitmap`, que a su vez guarda como mucho
64 páginas de 64 KiB. Los tramos se entregan en orden de clúster a un receptor y no se guardan. La
memoria depende de `max_claims` y del receptor, no del tamaño del volumen; el precio es una pasada
por la MFT por ventana (una sola si caben todas las reclamaciones). El resultado es idéntico con
cualquier `max_claims` y `chunk_clusters` (comprobado en las pruebas con límites de 2 a 16).

Cancelación cooperativa en cada pasada (cada 256 registros) y en el barrido (cada 65 536 tramos);
progreso en clústeres de los tramos pedidos, monótono.

## Consultas

| Consulta | Resultado |
|---|---|
| `scan` (mapa completo o tramos) | Tramos al receptor y resumen (clústeres por clase, tramos, pasadas, máximo de reclamaciones en memoria, avisos) |
| `map_page(desde, máximo)` | Resumen de **todo** el volumen y como mucho `máximo` tramos desde el clúster `desde`, con `next` para la página siguiente (cada página es un recorrido completo) |
| `query(tramos, máximo)` | Por clúster: tramos clasificados y **todas** las reclamaciones que los cortan (dueños en uso y borrados), recortadas y sin repetir (como mucho `max_claims`; si no caben, `claims_truncated`). El máximo solo limita la lista de tramos: las reclamaciones y el resumen son siempre de todos los clústeres consultados |
| `query_object(objeto, generación, máximo)` | Por nodo: los tramos del objeto, clasificados, y quién más los reclama |

En la consulta por nodo, la **generación** es la secuencia de la referencia NTFS del nodo. El registro
solo da los tramos si conserva esa secuencia, o la siguiente si no está en uso (NTFS la incrementa al
liberarlo; de 65535 pasa a 1). Si no, el registro es de otro fichero y el resultado no tiene tramos.
Lo que no se sabe va en `object_issues` y en los avisos del resumen (código 3 en la CLI):

| Aviso | Significado |
|---|---|
| `record_reused` | El registro es de otro fichero: no se sabe qué clústeres ocupaba este |
| `record_unusable` | El registro es ilegible o está dañado |
| `object_incomplete` | Falta algún atributo o registro de extensión: los tramos pueden no estar todos |
| `object_invalid_runs` | Los runs de un atributo no son válidos: faltan sus tramos |

`OwnerIndex` traduce un dueño a un nodo del árbol virtual: una reclamación en uso solo a un nodo no
borrado de ese registro y una de un borrado solo al nodo borrado que sale de la MFT, no a una entrada
de índice residual, que puede ser de una generación anterior del registro (nunca se nombra a un fichero vivo
como dueño de la reclamación de un borrado que reutilizó el mismo número de registro).

## Informes

Texto (`write_summary`): clústeres y porcentaje por clase, tramos, pasadas, conflictos y avisos.

CSV (`CSV_HEADER`, `csv_row`), una fila por tramo:

```
lcn,clusteres,clase,asignacion,dueno,duenos,borrado,borrados,ruta
0,16,metadatos,asignado,7,1,,0,/[Metadatos]/$Boot
4608,1,vivo,asignado,74,1,,0,/LEEME.txt
5000,8,borrado,libre,,0,93,1,/Docs/viejo.bin
```

`ruta` es la del dueño en uso o, si no hay, la del borrado; los campos con `,`, `"` o saltos de línea
van entre comillas con las comillas dobladas.

## Interfaces

- Rust: `mr_vfs::clusters::{ClaimSource, scan, map_page, query, query_object, ClusterExtent,
  ClusterClass, ConflictKind, ClusterSummary, OwnerIndex, csv_row, write_summary}`,
  `mr_vfs::clusters_ntfs::NtfsClaims`; `mr_api::{cluster_map_ntfs, start_cluster_map_task,
  cluster_map_ntfs_scan, cluster_query_ntfs, start_cluster_query_task, ClusterTarget}`.
- CLI: `cluster-map <imagen> [--list [--from LCN]] [--csv] [--cluster LCN [--count N]] [--node RUTA]
  [--max-extents N] [--max-claims N] [--json] [ORIGEN]`. Sin opciones, el resumen; `--list`, los
  tramos (10 000 por página); `--csv`, el mapa completo por la salida estándar (el resumen va a la
  salida de errores); `--cluster` y `--node`, la consulta. Código de salida 3 si hay conflictos o
  avisos (el mapa no es completamente fiable) o si la lista de dueños de una consulta es incompleta.
- ABI e interfaz gráfica: pendientes.

## Validación

- Unitarias con un origen simulado: todas las clases y conflictos, el mismo mapa con ventanas de 2 a
  5 reclamaciones y trozos de 1 a 2^20 clústeres, `conflicto_limite`, páginas, consultas, cancelación
  y progreso, informes. Sobre el volumen NTFS sintético: metadatos, índices vivos, clústeres cruzados,
  borrado bajo un vivo, asignación desconocida sin `$Bitmap` y registro dañado como aviso.
- Corpus NTFS (`core/mr-vfs/tests/vfs_corpus.rs`, CI de Windows): los runs de los 10 manifiestos (verdad
  de TSK): cada clúster de un fichero vivo es `vivo` de su registro; los de registros dañados, sin
  dueño; los de los borrados íntegros, `borrado` de su registro; los sobrescritos tienen tantos
  clústeres con dueño vivo como dice el manifiesto; sin conflictos ni `desconocido`; el mismo mapa con
  `max_claims = 16`; consultas por nodo.
- The Sleuth Kit (`core/mr-vfs/tests/cluster_map_tsk.rs`, workflow `NTFS corpus` en Linux): la
  asignación de cada clúster coincide con `blkls -e -l`; para cada registro base en uso, todos los
  clústeres que lista `istat` son suyos en el mapa y los demás que el mapa le da están en la **cola
  asignada** de sus atributos, más allá del tamaño de los datos (`istat` solo lista hasta ese tamaño;
  `$Bitmap` marca la cola asignada y el mapa la da a su dueño, p. ej. los 3 últimos clústeres del
  `$DATA` de `$MFT`); cada clúster que `istat` lista para un registro no en uso tiene una reclamación
  de borrado.
