# INV-04 · Ext2/3/4: superbloque, grupos, inodos, extents, directorios, diario y borrados

Fecha: 2026-12-23 · Issue #92 (hito M8 · Otros sistemas de archivos) · Alimenta `mr-fs-ext` (FS-09).

> Sala limpia (ADR-001): en esta investigación **no** se ha ejecutado DMDE ni se ha analizado su binario
> (ni decompilación, ni desensamblado, ni cadenas, ni herramientas de ingeniería inversa). Las fuentes
> son la documentación pública del núcleo Linux sobre ext4 y jbd2, las páginas de manual públicas de
> e2fsprogs y The Sleuth Kit, literatura forense publicada, el resumen del manual público de DMDE ya
> versionado (`investigacion/dmde-manual-oficial.md`) y el código de este repositorio. No se ha copiado
> código de proyectos GPL: e2fsprogs y The Sleuth Kit solo se usan como lectores independientes en un
> ejecutor desechable de GitHub Actions y nunca se distribuyen. El diseño de §8 es propio de MemRescue.

Leyenda (la misma que INV-03):

- **OBS** = observado en la documentación pública de DMDE (se indica la página).
- **REPO** = consta en un documento o en el código de este repositorio (se indica dónde).
- **SPEC** = especificación o documentación pública de terceros (se indica la fuente y la sección).
- **INF** = inferencia propia, razonada a partir de lo anterior.
- **DESC** = desconocido: no se puede afirmar con las fuentes permitidas.

## 1. Fuentes consultadas

| Fuente | URL | Uso |
|---|---|---|
| Linux kernel, *ext4 Data Structures and Algorithms* | <https://docs.kernel.org/filesystems/ext4/index.html> | *Super Block*, *Block Group Descriptors*, *Index Nodes*, *The Contents of inode.i_block*, *Directory Entries*, *Hash Tree Directories*, *Extended Attributes*, *Inline Data*, *Checksums*, *Flexible Block Groups*, *Meta Block Groups*, *Lazy Block Group Initialization*, *Special inodes*, *Bigalloc* |
| Linux kernel, *Journal (jbd2)* | <https://docs.kernel.org/filesystems/ext4/journal.html> | Superbloque del diario (big-endian, firma `0xC03B3998`), `s_start`, versiones y funciones |
| e2fsprogs, `mke2fs(8)`, `mke2fs.conf(5)`, `ext4(5)` | <https://man7.org/linux/man-pages/man8/mke2fs.8.html>, <https://man7.org/linux/man-pages/man5/ext4.5.html> | Funciones por defecto, `-d`, `-E hash_seed`, `-U`, tamaños de bloque e inodo |
| e2fsprogs, `debugfs(8)`, `e2fsck(8)` | <https://man7.org/linux/man-pages/man8/debugfs.8.html>, <https://man7.org/linux/man-pages/man8/e2fsck.8.html> | `rm`, `rmdir`, `write`, `lsdel`; `e2fsck -fD` (indexar directorios) |
| The Sleuth Kit, `fls`, `icat`, `fsstat` | <https://www.sleuthkit.org/sleuthkit/man/fls.html>, <https://www.sleuthkit.org/sleuthkit/man/icat.html> | Lector independiente del corpus (formato `-m`, `(deleted)`, `(deleted-realloc)`) |
| B. Carrier, *File System Forensic Analysis*, Addison-Wesley, 2005, capítulos 14 y 15 | (libro) | Borrado en Ext2 y Ext3: el Ext3 del núcleo pone a cero los punteros; nombres borrados en el hueco de la entrada anterior |
| K. Fairbanks, *An analysis of Ext4 for digital forensics*, DFRWS 2012 | <https://dfrws.org/presentation/an-analysis-of-ext4-for-digital-forensics/> | Borrado en Ext4: el núcleo pone a cero el árbol de extents del inodo; restos en el diario |
| Manual de DMDE (resumen versionado) | `investigacion/dmde-manual-oficial.md` | Ext2/3/4 entre los sistemas soportados |

## 2. Lo que dice el manual de DMDE (comportamiento visible)

- **OBS** (`dmde-manual-oficial.md`, *Capacidades generales*): Ext2/3/4 figura entre los sistemas de
  archivos soportados, con escaneo completo por sistema de archivos y reconstrucción.
- **DESC**: cómo trata DMDE un superbloque o un descriptor dañado, si reproduce el diario, cómo
  presenta los inodos borrados de ext4 con el árbol de extents a cero y qué codificación aplica a los
  nombres. No se puede afirmar con las fuentes permitidas.

## 3. La especificación

### 3.1 Superbloque y copias

- **SPEC** (*Super Block*): 1024 bytes en el desplazamiento 1024, firma `0xEF53` en 0x38; tamaño de
  bloque `1024 << s_log_block_size`; con `sparse_super`, copias en los grupos 0, 1 y potencias de 3,
  5 y 7; con `sparse_super2`, solo en los dos grupos de `s_backup_bgs`. Cada copia lleva su número
  de grupo en `s_block_group_nr`.
- **SPEC** (*Checksums*): con `metadata_csum`, crc32c de los bytes anteriores a `s_checksum`
  (0x3FC); semilla de las demás sumas: `s_checksum_seed` con `metadata_csum_seed` o crc32c del UUID.
- **SPEC**: funciones compatibles, incompatibles y de solo lectura; un lector debe negarse a montar con
  funciones incompatibles desconocidas.

### 3.2 Grupos y descriptores

- **SPEC** (*Block Group Descriptors*): 32 bytes o `s_desc_size` (64) con `64bit`; tras el
  superbloque, o repartidos por metagrupos con `meta_bg`. Suma de 16 bits: crc32c recortado
  (`metadata_csum`) o crc16 (`gdt_csum`) sobre UUID, número de grupo y descriptor.
- **SPEC** (*Lazy Block Group Initialization*): `INODE_UNINIT`, `BLOCK_UNINIT` e `itable_unused`
  dicen qué parte de las tablas no está inicializada.
- **SPEC** (*Flexible Block Groups*): con `flex_bg`, mapas y tablas de inodos de varios grupos van
  juntos; su posición no se deduce de la geometría.

### 3.3 Inodos

- **SPEC** (*Index Nodes*): tamaño `s_inode_size`; área extendida con `i_extra_isize`, bits de época
  y nanosegundos de los tiempos, `i_crtime`; suma crc32c (semilla, número, generación, inodo) en dos
  mitades de 16 bits. `i_dtime` marca el borrado.
- **SPEC** (*The Contents of inode.i_block*): punteros (12 directos, indirecto simple, doble y
  triple), árbol de extents (cabecera `0xF30A`, profundidad, extents con longitud > 32768 = no
  escritos, cola con suma en los bloques del árbol), datos en línea y destino de enlace simbólico
  rápido.
- **SPEC** (*Inline Data*, *Extended Attributes*): con `inline_data`, los primeros 60 bytes en
  `i_block` y el resto en el atributo `system.data` (índice 7) del área extendida.

### 3.4 Directorios

- **SPEC** (*Directory Entries*): entradas encadenadas por `rec_len`; con `filetype`, el tipo en la
  entrada; con `metadata_csum`, entrada ficticia de cola con la suma del bloque.
- **SPEC** (*Hash Tree Directories*): `dx_root` en el bloque 0 disfrazado de entradas `.` y `..`,
  nodos internos y hojas que son bloques lineales.

### 3.5 Diario

- **SPEC** (*Journal*): el inodo 8 (o un dispositivo externo) contiene el diario jbd2, en big-endian;
  `s_start` = 0 indica un diario vacío; `needs_recovery` en el superbloque indica que hay que
  reproducirlo antes de confiar en los metadatos.

### 3.6 Borrado

- **SPEC** (*Directory Entries*) e **INF** (Carrier, cap. 14): al quitar una entrada, su espacio se suma
  al `rec_len` de la anterior; si es la primera del bloque, su inodo se pone a 0. El nombre sigue en el
  hueco hasta que se reutiliza.
- Carrier (cap. 15) y Fairbanks: el Ext3 del núcleo pone a cero los punteros del inodo y el Ext4 el
  árbol de extents (cabecera con 0 entradas) al liberarlo; el Ext2 los conserva. Los mapas de bits se
  liberan en todos los casos.

## 4. Práctica de herramientas libres

- **SPEC** (`debugfs(8)`): `rm` desenlaza, pone `dtime`, libera los bloques en el mapa de bits y el
  inodo, pero no toca el mapa del inodo; `lsdel` lista inodos borrados.
- **SPEC** (`fls(1)`): marca `(deleted)` y `(deleted-realloc)` (inodo reutilizado); añade
  `$OrphanFiles` con inodos sin nombre.
- **SPEC** (`e2fsck(8)`): `-D` optimiza e indexa los directorios.

## 5. Lo que ya existe en el repositorio

- **REPO** `mr-part::sector::read_trusted`, mapa de validez y relleno `BAD!` (ADR-019).
- **REPO** escala de severidad `Severity` (ADR-022) y superbloque estricto o tolerante (ADR-020).
- **REPO** estado de tramo `possibly_overwritten` (ADR-027) y opción de incluir bytes reasignados en la
  recuperación (ADR-029).
- **REPO** destino validado de la recuperación (`mr-recover::dest`, ADR-029 y su adenda).

## 6. Inferencias sobre DMDE

- **INF**: dado que DMDE anuncia escaneo completo y reconstrucción también para Ext, es probable que
  busque superbloques y tablas de inodos sin depender del principal. MemRescue cubre aquí la parte de
  lectura con copia del grupo 1 y descriptores de la copia; la búsqueda por todo el disco es del
  escáner (SC-*).

## 7. Desconocido

- **DESC**: la política de DMDE con el diario (si lo reproduce, en qué casos) y con inodos ext4 de
  árbol vacío.
- **DESC**: qué codificación supone DMDE para nombres que no son UTF-8.

## 8. Diseño propio para MemRescue (`mr-fs-ext`)

### 8.1 Invariantes

Toda lectura con el mapa de validez; un sector no fiable nunca se interpreta; memoria acotada
(límites en `formatos/ext.md`); anomalías tipadas con severidad; ningún pánico con datos del origen.

### 8.2 Superbloque: estricto por defecto, tolerante por petición

Se exige siempre lo necesario para una geometría interpretable; las rarezas que solo indican un
superbloque poco fiable (revisión, totales, suma, funciones incompatibles desconocidas) rechazan en
estricto y son anomalías en tolerante. Estado no limpio, errores, huérfanos, cifrado, `casefold` y
MMP siempre se informan.

### 8.3 Copias

Sin principal utilizable se prueba la copia del grupo 1, que solo se acepta si se sitúa a sí misma.
Con principal, la copia se compara campo a campo. Los descriptores se toman de la copia si el
principal es ilegible o falla su suma; un grupo sin descriptor válido es inutilizable.

### 8.4 Mapas de bloques

Extents y punteros sin adivinar: un bloque del mapa no fiable corta la rama y lo no cubierto es
`unmapped`. Huecos (`sparse`) y extents no escritos (`unwritten`) son ceros fiables.

### 8.5 Borrados

Entradas borradas del hueco de cada entrada y examen de inodos libres con `dtime`. Un borrado se
interpreta solo con su inodo libre y del mismo tipo; los bloques asignados hoy son
`possibly_overwritten`. Recuperabilidad `full`, `partial`, `none` (mapa borrado) y `unknown`.

### 8.6 Diario

Se valida y se informa; no se reproduce (ADR-036 §7).

### 8.7 Nombres

Bytes sin pérdida: UTF-8 cuando lo son; los bytes no válidos como `0xDC00 + byte` en `name_units` y
`U+FFFD` en el nombre visible. La elección de otra codificación queda para FS-15.

### 8.8 API, CLI y extracción

`ExtApiError` sin tocar la ABI; tareas cancelables; extracción a carpeta validada; CLI `ext-info`,
`ext-ls` y `ext-extract`.

## 9. Correspondencia con la matriz de paridad

| Fila | Alcance cubierto | Pendiente |
|---|---|---|
| FS-09 | Superbloque y copias, grupos (32/64 bytes, `meta_bg`, `flex_bg`), inodos con sumas, extents, punteros, datos en línea, `htree`, diario (validación), borrados por entrada y por inodo, nombres sin pérdida | Reproducción del diario, extents borrados del ext4, codificaciones (FS-15), integración en `mr-vfs` y la interfaz |

## 10. Plan de pruebas

1. Unitarias: sumas con valores de control, superbloque estricto y tolerante, copias.
2. Volúmenes sintéticos (`testvol`): ext2 con punteros, ext4 con extents, sumas, diario, `htree`,
   datos en línea; borrados con mapa conservado, borrado y reutilizado; daños y sectores ilegibles;
   fuzzing.
3. Corpus en Actions (`ext-corpus.yml`): `mke2fs -d`, `e2fsck -fD` y `debugfs` para ext2, ext3 y
   ext4 con varias geometrías; The Sleuth Kit y `debugfs lsdel` como oráculos; lector y CLI
   comparados en el mismo job.

## 11. Preguntas abiertas para el propietario

1. ¿Se quiere en un issue posterior la reconstrucción de extents borrados del ext4 a partir de copias
   de bloques de inodos en el diario?
2. ¿Se debe ofrecer la reproducción del diario en memoria como opción explícita?
3. ¿Qué codificación alternativa (si alguna) se ofrece para nombres no UTF-8 en FS-15?
