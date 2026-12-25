# HFS+ y HFSX (`mr-fs-hfsplus`)

Lector de solo lectura de volúmenes HFS+ (firma `H+`, versión 4) y HFSX (firma `HX`, versión 5), con
o sin envoltorio HFS (issue #93, FS-10, ADR-037). Fuente: Apple, *Technical Note TN1150: HFS Plus
Volume Format*; investigación y decisiones en `investigacion/dmde-fase2/INV-04-hfsplus.md`. Código en
`core/mr-fs-hfsplus`; API en `core/mr-api/src/hfsplus.rs`; CLI en `cli/src/hfsplus.rs`.

## Contrato

- Toda lectura pasa por `read.rs` (`read_span`): un sector ilegible, saltado o fuera del origen
  **nunca** se interpreta (cabecera, nodo de un árbol B, mapa de asignación, atributo) ni se entrega
  como datos; en los ficheros queda como tramo `unreadable` u `outside_source` con el patrón `BAD!`.
- Ningún pánico con datos del origen: aritmética comprobada, longitudes del disco acotadas antes de
  reservar memoria y fuzzing de nodos, registros y volúmenes enteros en las pruebas.
- Memoria acotada: lecturas de 16 MiB como mucho, copia por trozos de 1 MiB, caché de 1024 nodos
  índice, como mucho 1 048 576 extensiones por fork, entradas por listado y borrados, 2^26 nodos por
  árbol y 10 000 nodos ilegibles enumerados (el recuento es exacto).
- Una entrada cuyo contenido no se conoce nunca se presenta como un fichero vacío: es un error
  (`hard_link_unresolved`) o un comprimido con tamaño desconocido (`Content::unavailable`).
- Lo que no se sabe se informa con un código estable (`code()`) y una gravedad (`Severity`).

## Apertura (`HfsVolume::open`, `OpenOptions`)

| Opción | Valores | Por defecto |
|---|---|---|
| `mode` | `Strict`, `Tolerant` | `Strict` |
| `header` | `Auto`, `Primary`, `Alternate` | `Auto` |
| `retries` | reintentos por sector | 1 |

### Cabecera del volumen (`header.rs`)

- Principal en el byte 1024 y alternativa a 1024 bytes del final (TN1150, *Volume Header*). Con firma
  `BD` en el byte 1024 se busca el volumen incrustado (`drEmbedSigWord` = `H+`, `drEmbedExtent`,
  `drAlBlkSiz`, `drAlBlSt`) y se informa `hfs_wrapper`.
- **Siempre exigido**: firma `H+`/`HX`, tamaño de bloque potencia de 2 de 512 a 64 KiB (aviso por
  encima), bloques totales no nulos, fork del catálogo con extensiones y forks especiales dentro del
  volumen.
- **Solo en estricto** (en tolerante son anomalías): versión que no corresponde a la firma, bloques
  libres mayores que los totales, extensiones especiales fuera del volumen, tamaño lógico que no cabe
  en los bloques asignados, fork especial que declara más bloques que el volumen
  (`header_special_blocks`) y fichero de asignación demasiado pequeño.
- `Auto`: la principal si es válida; si no, la alternativa (anomalía `header_primary_*`, gravedad
  compensada). Se compara siempre con la otra copia: `header_alternate_differs` solo cuando difieren
  campos que no cambian con el uso normal (firma, bloque, totales, forks especiales).

### Anomalías del volumen (`HfsAnomaly`)

Cabecera (`header_*`), envoltorio (`hfs_wrapper`), notas de los árboles (`tree_*`), árbol opcional
inutilizable (`tree_unusable`), fork especial con problemas (`special_fork`), imagen más corta que el
volumen (`volume_truncated`), diario activo (`journaled`, `journal_not_replayed`: el diario no se
reproduce), volumen no desmontado (`not_unmounted`), marcado como inconsistente (`inconsistent`) y
bloques en el fichero de bloques malos (`bad_blocks`).

## Árboles B (`btree.rs`)

- Nodo de cabecera (nodo 0): tamaño de nodo 512 a 32 768 potencia de 2, profundidad hasta 16, raíz y
  hojas dentro del árbol; en estricto, además, atributos `kBTBigKeysMask` y `kBTVariableIndexKeysMask`
  en el catálogo, longitud máxima de clave y nodos libres coherentes.
- Cada nodo se comprueba antes de usarlo: descriptor (tipo, altura), tabla de desplazamientos
  creciente dentro del nodo y sin solaparse con ella misma. Un nodo con sectores ilegibles es
  `node_unreadable` y no se interpreta.
- Búsqueda: descenso desde la raíz comparando solo la parte numérica de la clave (padre, fichero y
  tipo de fork, identificador de atributo) y recorrido de la cadena de hojas. Los bucles en el
  descenso o en la cadena se detectan de forma exacta (`tree_descent_loop`, `tree_chain_loop`).
- **Índice de hojas**: si el descenso falla, lleva a una hoja muy anterior a la buscada
  (`tree_descent_misplaced`) o la cadena se rompe, entra en un bucle o llega a un nodo que no es hoja,
  se recorre **una sola vez** la cadena desde la primera hoja y, si está rota, las demás hojas en uso
  según el mapa del árbol. Se guardan la menor y la mayor clave de cada hoja y las búsquedas
  siguientes solo leen las hojas que pueden tener lo buscado. Los nodos que fallan se recuerdan y no
  se releen, y la cancelación se mira en cada nodo. Los problemas del índice se añaden a toda búsqueda
  que lo use (no se sabe de qué carpeta eran los registros perdidos).
- **Número de nodos**: el declarado se recorta a los que tienen bloques conocidos dentro del origen
  (y a 2^26). Los que quedan fuera se informan (`tree_nodes_unreachable`, también en estricto, donde no
  impide abrir) y cuentan como búsqueda de borrados incompleta.

## Catálogo (`catalog.rs`) y nombres (`unicode.rs`)

- Registros de carpeta (88 bytes), fichero (248 bytes) e hilo; clave con padre y nombre UTF-16.
- Comparación de nombres al resolver rutas: descomposición canónica de las dos partes con la tabla
  de `decomp_table.rs` (generada, ver ADR-037) y, en HFS+ y en HFSX insensible, minúsculas simples;
  en HFSX sensible (`keyCompareType` = `0xBC`) comparación binaria. Para mostrar, `/` del nombre se
  presenta como `:` y viceversa; el nombre se entrega descompuesto como está en el disco.
- **Enlaces duros**: fichero `hlnk`/`hfs+` cuyo `iNodeNum` apunta a `iNode<n>` en la carpeta privada
  `\0\0\0\0HFS+ Private Data`; el listado da el contenido del nodo. **Enlaces de carpeta**: `fdrp`/`MACS`
  hacia `dir_<n>` en `.HFS+ Private Directory Data\r`; el recorrido no los sigue dos veces (ciclos).
  Un enlace sin su nodo (`hard_link_unresolved`) no tiene contenido: no se da el fork vacío de su
  registro. **Enlaces simbólicos**: `slnk`/`rhap` o modo `S_IFLNK`; el destino es el fork de datos. Las carpetas
  privadas no se listan.

## Ficheros (`fork.rs`, `decmpfs.rs`)

### Disposición

- Ocho extensiones en el registro y el resto en el árbol de desbordamiento (clave fichero, tipo de
  fork, bloque inicial); se exige continuidad. Problemas: `extent_outside_volume`, `extents_short`,
  `overflow_unavailable`, `overflow_gap`, `too_many_extents`.
- Un tamaño lógico mayor que el volumen (un fork de HFS+ no puede ser disperso) es `size_above_volume`:
  se da solo lo que cubren las extensiones, sin relleno, y el fichero no es íntegro.
- Forks de datos y de recursos (`ForkKind::Data`, `ForkKind::Resource`).
- **Comprimidos** (`UF_COMPRESSED` y atributo `com.apple.decmpfs`, magia `cmpf`): tipo 1 (en el
  atributo, sin comprimir), tipo 3 (en el atributo, zlib, o sin comprimir si el nibble bajo del primer
  byte es `0xF`) y tipo 4 (zlib en el fork de recursos, bloques de 64 KiB con tabla). Otros tipos
  (LZVN, LZFSE...) se detectan y su contenido es `undecodable`. Un bloque comprimido con un sector
  ilegible es entero `unreadable`: nunca se descomprime a medias. Se distingue el atributo que no está
  (`decmpfs_attribute_missing`) del que no se pudo leer (`decmpfs_attribute_unreadable`: árbol
  inutilizable, nodo ilegible, valor dañado); en los dos casos, con la cabecera no válida o con un
  tamaño mayor que el volumen sin datos que lo confirmen (`decmpfs_size_implausible`), el tamaño no se
  conoce y no hay contenido que entregar.

### Estados de los tramos

| Estado | Significado | Al copiar |
|---|---|---|
| `data` | bytes leídos de bloques del fichero | bytes |
| `possibly_overwritten` | borrado cuyo bloque está asignado hoy o se desconoce | patrón salvo `include_reallocated_bytes` |
| `unreadable` | sector ilegible | patrón |
| `unmapped` | sin extensión que lo cubra | patrón |
| `outside_source` | más allá del final de la imagen | patrón |
| `undecodable` | comprimido con un método no soportado o datos que no descomprimen | patrón |

Recuperabilidad de un borrado: `full` (sin bloques que leer), `likely` (todos sus bloques libres hoy),
`partial` (algunos), `none` (ninguno); un vivo no tiene recuperabilidad.

## Borrados (`HfsVolume::deleted`)

- Se buscan registros de fichero y carpeta completos y plausibles (fechas, CNID, extensiones dentro
  del volumen) en tres orígenes: nodos libres del catálogo (`free_node`), espacio sin usar de las hojas
  en uso (`node_slack`) y nodos dañados (`damaged_node`).
- Se descartan los que tienen el mismo CNID que un registro vivo (copias viejas que deja el
  controlador al mover registros) y los duplicados (se queda el más reciente). En un **nodo dañado**
  no basta con que haya un hilo vivo (suele estar en otra hoja sana): solo se descarta si el registro
  vivo se puede leer en su carpeta.
- Un registro de un nodo dañado cuyo hilo vivo da el mismo padre y nombre es una entrada **viva**
  rescatada (`live_thread`; `RESCATADO` en la CLI): se lee como viva (desbordamiento, enlaces y
  decmpfs incluidos) y sus bloques asignados son suyos. Sin hilo legible no se puede distinguir de un
  borrado: sus bloques asignados quedan `possibly_overwritten`.
- `DeletedScan::incomplete` dice si la búsqueda no vio todo el catálogo (nodos ilegibles o sin bloques,
  mapa dañado, lista cortada); los listados y la extracción con borrados lo informan.
- El padre se clasifica como vivo, borrado o desconocido; los de padre desconocido cuelgan de la carpeta
  sintética `[Borrados sin carpeta]` en la raíz.
- Solo las ocho extensiones del registro: las del árbol de desbordamiento de un borrado ya no existen
  (`deleted_overflow_lost`); un fork que necesitaba más bloques queda `unmapped` al final.
- Un borrado nunca es íntegro verificado; un comprimido borrado no tiene su atributo (`undecodable`).

## API (`mr-api`) y CLI

Funciones `hfs_open`, `hfs_list_dir`, `hfs_resolve`, `hfs_deleted`, `hfs_extract` y tareas
`start_hfs_deleted_task` y `start_hfs_extract_task` (progreso y cancelación como el resto). Errores
`HfsApiError` convertidos a `ApiError` existente: sin cambios en la ABI. La extracción escribe solo en
una carpeta validada (`prepare_root`, `create_output`); el fork de recursos va a `nombre.rsrc` (salvo
en los comprimidos que se descomprimen enteros, donde es el contenido; si no, se escribe en crudo para
no perder los datos); los enlaces simbólicos no se crean. Lo que no tiene contenido conocido va a
`failed` y no se escribe. Un segundo enlace duro a una carpeta se crea vacío y se avisa de la ruta
donde está su contenido (`not_followed`); una carpeta repetida que no es un enlace, o a más de 4096
niveles, es un problema del catálogo.

```text
memrescue-cli hfsplus-info <imagen> [--deleted] [--json]
memrescue-cli hfsplus-ls <imagen> [RUTA] [-r] [--deleted] [--json]
memrescue-cli hfsplus-extract <imagen> RUTA... --to <carpeta> [--deleted] [--no-rsrc]
                              [--include-reallocated-bytes]
opciones comunes: --header auto|primary|alternate, --tolerant-hfs
```

Códigos de salida: 0 todo íntegro; 3 algo no lo es o puede faltar (borrados, tramos no fiables,
problemas de disposición o de compresión, problemas del catálogo en `ls` y en `extract`, contenido
desconocido en `ls`, destino ilegible de un enlace simbólico, búsqueda de borrados incompleta); 1 error
o alguna entrada sin escribir. El aviso de una carpeta con varios enlaces no cambia el código.

## Pruebas

- Unitarias por módulo: cabecera, nodos (20 000 mutaciones aleatorias), catálogo, decmpfs, Unicode.
- Volúmenes sintéticos (`testvol.rs`, característica `test-support`): HFS+ y HFSX, envoltorio HFS,
  bloques de 512, extensiones desbordadas, forks de recursos, enlaces de los tres tipos, comprimidos
  tipos 1, 3, 4 y no soportado, borrados en nodos libres, en huecos y con bloques reutilizados, nodos
  ilegibles, bucles en la cadena y en el descenso, y 300 volúmenes corrompidos al azar.
- Daños: atributos ilegibles, enlaces duros sin nodo, hojas del catálogo dañadas (rescate con su
  contenido), número de lecturas con la raíz o una hoja ilegibles, número de nodos y tamaños inflados,
  cancelación dentro de las búsquedas, y los códigos de salida de la CLI en cada caso.
- Corpus en `hfsplus-corpus.yml`: `mkfs.hfsplus` (bloques de 512, 4096 y 8192 y HFSX sensible),
  rellenado con el controlador hfsplus de Linux y comparado con The Sleuth Kit (`fls`, `icat`) y con
  la intención del generador (`tests/generators/hfsplus`).

## Pendiente

- Reproducir el diario (hoy solo se informa).
- Comparación de nombres completa de TN1150 (caracteres ignorables y tabla de minúsculas de Apple).
- Compresión LZVN/LZFSE y atributos extendidos en general.
- Búsqueda de registros fuera del catálogo (escaneo de nodos del árbol en todo el disco).
