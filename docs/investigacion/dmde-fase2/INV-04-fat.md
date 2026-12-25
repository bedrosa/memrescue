# INV-04 · FAT12/16/32: arranque, tablas FAT, directorios, nombres largos y borrados

Fecha: 2026-12-03 · Issue #85 (hito M8 · Otros sistemas de archivos) · Alimenta `mr-fs-fat` (FS-07,
SC-10) y deja preparado el terreno de SC-06 (escáner de fragmentos FAT) y FS-15 (páginas de código).

> Sala limpia (ADR-001): en esta investigación **no** se ha ejecutado DMDE ni se ha analizado su binario
> (ni decompilación, ni desensamblado, ni cadenas, ni herramientas de ingeniería inversa). El punto de
> partida que cita `ROADMAP.md` para INV-04 (rangos del documento F1-03) **no** se ha consultado. Las
> fuentes son la especificación pública de Microsoft, la documentación pública de dosfstools, mtools y
> The Sleuth Kit, el resumen del manual público de DMDE ya versionado
> (`investigacion/dmde-manual-oficial.md`) y el código de este repositorio. El diseño de §8 es propio de
> MemRescue.

Leyenda (la misma que INV-03):

- **OBS** = observado en la documentación pública de DMDE (se indica la página).
- **REPO** = consta en un documento o en el código de este repositorio (se indica dónde).
- **SPEC** = especificación o documentación pública de terceros (se indica la fuente y la sección).
- **INF** = inferencia propia, razonada a partir de lo anterior.
- **DESC** = desconocido: no se puede afirmar con las fuentes permitidas.

## 1. Fuentes consultadas

| Fuente | URL | Uso |
|---|---|---|
| Microsoft, *Microsoft Extensible Firmware Initiative FAT32 File System Specification. FAT: General Overview of On-Disk Format*, versión 1.03 (fatgen103) | <https://download.microsoft.com/download/1/6/1/161ba512-40e2-4cc9-843a-923143f3456c/fatgen103.doc> | *Boot Sector and BPB*, *FAT Type Determination*, *FAT Data Structure*, *FAT32 FSInfo Sector Structure and Backup Boot Sector*, *FAT Directory Structure*, *FAT Long Directory Entries*, *Name Matching In Short & Long Names* |
| Manual de DMDE: *Virtual Reconstruction* | <https://dmde.com/manual/reconstruction.html> | Opciones FAT: FAT1, FAT2 o ninguna, y «no usar sectores malos» (resumen en `dmde-manual-oficial.md`) |
| Manual de DMDE: *Full Scan* | <https://dmde.com/manual/fullscan.html> | Indicadores B/C, F (tabla FAT y copia) y R (raíz) de los volúmenes FAT encontrados |
| Manual de DMDE: *File Panel*, *Data Recovery*, *About* | <https://dmde.com/manual/filepanel.html>, <https://dmde.com/manual/datarecovery.html>, <https://dmde.com/manual/about.html> | Marcas de borrado, nombres nacionales, FAT12/16/32 soportados |
| dosfstools, `mkfs.fat(8)` | <https://man7.org/linux/man-pages/man8/mkfs.fat.8.html> | Opciones del generador del corpus (`-F`, `-S`, `-s`, `-r`, `-f`, `-R`, `-b`, `-i`, `--invariant`, `--codepage`) y valores por defecto |
| dosfstools, `fsck.fat(8)` | <https://man7.org/linux/man-pages/man8/fsck.fat.8.html> | Elección de la tabla FAT (`-F`, «primera tabla no dañada»), deshacer borrados (`-u`, cadena contigua desde el clúster inicial) |
| GNU mtools, manual | <https://www.gnu.org/software/mtools/manual/mtools.html> | Escritura de ficheros, directorios y borrados en las imágenes del corpus sin montar nada |
| The Sleuth Kit, *File System Concepts* | <https://www.sleuthkit.org/sleuthkit/docs/api-docs/4.12.1/fspage.html> | Direcciones de FAT en sectores; ficheros virtuales `$MBR`, `$FAT1`, `$FAT2`; `$OrphanFiles` |
| Documentos y código del repositorio | `formatos/ntfs.md`, `formatos/mapa-de-validez.md`, `formatos/busqueda-particiones.md`, `formatos/recuperacion.md`, `DECISIONES.md` (ADR-001, ADR-019, ADR-020, ADR-022 a ADR-029), `core/mr-part/src/search/fs.rs`, `core/mr-part/src/sector.rs`, `core/mr-api` | Contexto, restricciones y piezas existentes |

## 2. Lo que dice el manual de DMDE (comportamiento visible)

| # | Afirmación | Etiqueta y fuente |
|---|---|---|
| E1 | DMDE lee FAT12, FAT16 y FAT32 (además de exFAT y otros). | OBS: about.html; `dmde-manual-oficial.md`, *Capacidades generales* |
| E2 | En la reconstrucción virtual de un volumen FAT se puede elegir la tabla: FAT1, FAT2 o ninguna; por defecto se prueban y se elige automáticamente. | OBS: reconstruction.html; `dmde-manual-oficial.md`, *Reconstrucción* |
| E3 | Hay una opción «no usar sectores malos» en la reconstrucción FAT. | OBS: reconstruction.html |
| E4 | En exFAT la única tabla FAT no se puede comprobar bien (contraste con FAT12/16/32, que tienen dos). | OBS: reconstruction.html; INV-03 E18 |
| E5 | En la lista de volúmenes del escaneo completo, para FAT hay indicadores de tabla FAT y su copia (F) y de directorio raíz (R), además de arranque y copia (B/C). | OBS: fullscan.html; INV-03 E10 |
| E6 | El panel de ficheros marca los borrados (x) y los encontrados; los directorios y ficheros llevan marcadores de estado. | OBS: filepanel.html; `dmde-manual-oficial.md`, *Panel de ficheros* |
| E7 | Se admiten nombres nacionales (Unicode, transliteración) al recuperar. | OBS: datarecovery.html; `dmde-manual-oficial.md`, *Recuperación* |
| E8 | El manual no describe cómo se reconstruye la cadena de clústeres de un fichero FAT borrado, qué pasa con los clústeres ya asignados a otro fichero, cómo se puntúan las dos tablas ni qué página de código se usa por defecto para los nombres cortos. | OBS (por ausencia): reconstruction.html, filepanel.html |

## 3. La especificación (fatgen103)

### 3.1 Sector de arranque y BPB

| Campo | Desplazamiento | Tamaño | Regla de la especificación |
|---|---|---|---|
| `BS_jmpBoot` | 0x00 | 3 | `EB xx 90` o `E9 xx xx` |
| `BS_OEMName` | 0x03 | 8 | Solo informativo («MSWIN4.1» recomendado); no se usa para decidir nada |
| `BPB_BytsPerSec` | 0x0B | 2 | 512, 1024, 2048 o 4096 |
| `BPB_SecPerClus` | 0x0D | 1 | Potencia de 2 de 1 a 128; `BytsPerSec × SecPerClus` no debe superar 32 KiB (valores mayores «no son válidos», aunque algunas versiones los admiten) |
| `BPB_RsvdSecCnt` | 0x0E | 2 | Nunca 0; 1 en FAT12/16, normalmente 32 en FAT32 |
| `BPB_NumFATs` | 0x10 | 1 | Debe ser 2 por compatibilidad; 1 se admite |
| `BPB_RootEntCnt` | 0x11 | 2 | Entradas del directorio raíz fijo en FAT12/16 (múltiplo de `BytsPerSec / 32` recomendado); 0 en FAT32 |
| `BPB_TotSec16` | 0x13 | 2 | Si es 0, el total está en `BPB_TotSec32`; 0 en FAT32 |
| `BPB_Media` | 0x15 | 1 | 0xF0 o de 0xF8 a 0xFF; el mismo valor va en el byte bajo de `FAT[0]` |
| `BPB_FATSz16` | 0x16 | 2 | Sectores de cada FAT en FAT12/16; 0 en FAT32 |
| `BPB_SecPerTrk`, `BPB_NumHeads` | 0x18, 0x1A | 2, 2 | Geometría (solo informativa) |
| `BPB_HiddSec` | 0x1C | 4 | Sectores antes del volumen (informativo) |
| `BPB_TotSec32` | 0x20 | 4 | Total si `TotSec16` es 0 |
| FAT12/16: `BS_DrvNum`, `BS_BootSig` (0x29), `BS_VolID`, `BS_VolLab`, `BS_FilSysType` | 0x24, 0x26, 0x27, 0x2B, 0x36 | 1, 1, 4, 11, 8 | Si `BootSig` = 0x29, los tres campos siguientes existen |
| FAT32: `BPB_FATSz32`, `BPB_ExtFlags`, `BPB_FSVer`, `BPB_RootClus`, `BPB_FSInfo`, `BPB_BkBootSec` | 0x24, 0x28, 0x2A, 0x2C, 0x30, 0x32 | 4, 2, 2, 4, 2, 2 | `ExtFlags`: bits 0-3 FAT activa, bit 7 = 1 desactiva el reflejo (solo se usa la activa); `FSVer` 0:0; `RootClus` normalmente 2; `FSInfo` normalmente 1; `BkBootSec` 0 o 6 (se recomienda 6 y ningún otro valor) |
| FAT32: `BS_DrvNum`, `BS_BootSig`, `BS_VolID`, `BS_VolLab`, `BS_FilSysType` | 0x40, 0x42, 0x43, 0x47, 0x52 | 1, 1, 4, 11, 8 | Como en FAT12/16, desplazados |
| Firma | 0x1FE | 2 | `55 AA` (en sectores mayores de 512 B, en el byte 510, no al final) |

- SPEC (*Boot Sector and BPB*): `BS_FilSysType` («FAT12   », «FAT16   », «FAT32   ») es **solo
  informativo**: no determina el tipo de FAT.
- SPEC (*FAT Data Structure*): `RootDirSectors = ⌈RootEntCnt × 32 / BytsPerSec⌉`;
  `FirstDataSector = RsvdSecCnt + NumFATs × FATSz + RootDirSectors`; el primer sector del clúster `N`
  es `(N − 2) × SecPerClus + FirstDataSector`.

### 3.2 Tipo de FAT: solo por el número de clústeres

SPEC (*FAT Type Determination*): `DataSec = TotSec − FirstDataSector`,
`CountofClusters = ⌊DataSec / SecPerClus⌋`; si `CountofClusters < 4085` es FAT12, si `< 65525` es
FAT16, y si no, FAT32. La especificación insiste en que esta es **la única** forma de determinar el
tipo, y en que los valores 4085 y 65525 son exactos (los formateadores evitan quedarse cerca del
límite). El clúster válido más alto es `CountofClusters + 1`; una FAT debe tener sitio para
`CountofClusters + 2` entradas.

### 3.3 Entradas de la FAT

| Valor (FAT12 / FAT16 / FAT32, en FAT32 solo los 28 bits bajos) | Significado |
|---|---|
| `0x000` / `0x0000` / `0x0000000` | Clúster libre |
| `0x002` … máximo | Siguiente clúster de la cadena |
| `0xFF7` / `0xFFF7` / `0x0FFFFFF7` | Clúster defectuoso |
| `≥ 0xFF8` / `≥ 0xFFF8` / `≥ 0x0FFFFFF8` | Fin de cadena (EOC) |
| `0x001` y valores entre el máximo y el valor de defectuoso | Reservados: no deben aparecer en una cadena |

- SPEC: `FAT[0]` contiene el byte de medio en sus 8 bits bajos y el resto a unos; `FAT[1]` es un EOC
  (en FAT16 y FAT32 sus dos bits altos pueden indicar «volumen sucio» y «errores de E/S»).
- SPEC: en FAT12 cada entrada ocupa 12 bits y **puede cruzar un límite de sector**; en FAT32 los
  4 bits altos están reservados y se conservan al escribir, pero no forman parte del número.
- SPEC (*FAT32 ExtFlags*): con el reflejo activo (bit 7 a 0) todas las copias se mantienen iguales;
  con el bit 7 a 1 solo la FAT indicada en los bits 0-3 está en uso y las demás pueden estar
  obsoletas.
- SPEC: los sectores de la FAT más allá de la entrada `CountofClusters + 1` no forman parte de la
  tabla y su contenido no está definido.

### 3.4 Copia del arranque y FSInfo (FAT32)

- SPEC (*FAT32 FSInfo Sector Structure and Backup Boot Sector*): `BkBootSec` (normalmente 6) señala la
  copia de la **región de arranque** completa (sector de arranque, FSInfo y, en volúmenes con sector
  de arranque de 3 sectores, el tercero). La especificación dice que, si el arranque principal está
  dañado, se busca la copia **en el sector 6**, porque el campo que la sitúa estaría en el sector
  dañado; por eso recomienda no usar otro valor.
- SPEC: FSInfo: `FSI_LeadSig` = 0x41615252 en 0, `FSI_StrucSig` = 0x61417272 en 484,
  `FSI_Free_Count` en 488, `FSI_Nxt_Free` en 492 y `FSI_TrailSig` = 0xAA550000 en 508. Los dos
  contadores son **indicaciones** (0xFFFFFFFF = desconocido) que pueden no estar al día: un
  controlador debe comprobarlos antes de fiarse.

### 3.5 Directorios

- SPEC (*FAT Directory Structure*): entradas de 32 bytes. `DIR_Name` (11 bytes, 8 + 3 con espacios),
  `DIR_Attr` (0x01 solo lectura, 0x02 oculto, 0x04 sistema, 0x08 etiqueta, 0x10 directorio, 0x20
  archivo; 0x0F = entrada de nombre largo), `DIR_NTRes` (0x0C), `DIR_CrtTimeTenth` (0x0D, 0 a 199
  centésimas pares), `DIR_CrtTime` (0x0E), `DIR_CrtDate` (0x10), `DIR_LstAccDate` (0x12),
  `DIR_FstClusHI` (0x14, solo FAT32), `DIR_WrtTime` (0x16), `DIR_WrtDate` (0x18), `DIR_FstClusLO`
  (0x1A) y `DIR_FileSize` (0x1C).
- SPEC: `DIR_Name[0]` = 0xE5 entrada libre (borrada); 0x00 libre y **todas las siguientes también**
  (fin del directorio); 0x05 significa que el primer carácter real es 0xE5 (KANJI).
- SPEC: caracteres no válidos en nombres cortos: menores que 0x20 (salvo el 0x05 inicial) y
  `" * + , . / : ; < = > ? [ \ ] |`; el nombre corto se guarda en mayúsculas en la página de código OEM.
- SPEC: el directorio raíz de FAT12/16 es una región fija de `RootEntCnt` entradas tras las FAT; el
  de FAT32 es una cadena de clústeres desde `RootClus`. Todo directorio que no es la raíz empieza con
  las entradas `.` (su propio clúster) y `..` (el clúster del padre, 0 si el padre es la raíz). Un
  directorio no puede tener más de 65 536 entradas de 32 bytes (2 MiB).
- SPEC: fechas `((año − 1980) << 9) | (mes << 5) | día`; horas `(hora << 11) | (minuto << 5) |
  (segundos / 2)`. Son hora **local**, sin zona; la fecha de acceso no tiene hora.
- SPEC: el tamaño de un directorio es 0 en `DIR_FileSize`; su longitud la da la cadena.
- INF: `DIR_NTRes` lo usan Windows NT y sucesores (bit 3: nombre base en minúsculas, bit 4: extensión
  en minúsculas) para nombres 8.3 en minúsculas sin entradas de nombre largo; no lo define fatgen103
  pero sí lo respetan mtools y el controlador de Linux. Se trata como indicación de presentación.

### 3.6 Nombres largos (LFN)

- SPEC (*FAT Long Directory Entries*): `LDIR_Ord` (0x00; bit 0x40 = última entrada lógica, que se
  guarda **primero**), `LDIR_Name1` (0x01, 5 caracteres UTF-16), `LDIR_Attr` = 0x0F, `LDIR_Type` = 0
  (0x0C), `LDIR_Chksum` (0x0D), `LDIR_Name2` (0x0E, 6 caracteres), `LDIR_FstClusLO` = 0 (0x1A) y
  `LDIR_Name3` (0x1C, 2 caracteres). El nombre termina en 0x0000 si no llena la última entrada y el
  resto se rellena con 0xFFFF. Como mucho 255 caracteres (20 entradas).
- SPEC: las entradas de nombre largo van **inmediatamente antes** de la entrada corta, en orden
  descendente (N | 0x40, N − 1, …, 1), todas con la misma suma. La suma se calcula sobre los 11 bytes
  del nombre corto: `sum = ((sum & 1) << 7) + (sum >> 1) + byte` (8 bits). Si la suma o el orden no
  coinciden, el nombre largo es huérfano y no se usa.
- INF: la suma es una **biyección** del primer byte del nombre corto: el valor inicial de `sum` es
  ese byte y cada paso posterior (rotación de 8 bits y suma de una constante módulo 256) es
  invertible. Con los otros 10 bytes conocidos, **exactamente un** primer byte reproduce una suma
  dada. Por eso, en una entrada borrada (primer byte sustituido por 0xE5) con su nombre largo
  intacto, la suma del nombre largo permite recuperar el primer carácter del nombre corto sin
  adivinar.

### 3.7 Borrado

- SPEC: borrar un fichero marca su entrada corta y sus entradas de nombre largo con 0xE5 en el primer
  byte y libera sus clústeres en la FAT (entradas a 0). La especificación no exige nada más.
- INF (de lo anterior): tras un borrado quedan el nombre corto sin su primer carácter, el nombre largo
  sin sus ordinales (el byte 0 de cada entrada larga era el ordinal), los atributos, las fechas, el
  tamaño y el **clúster inicial**; la **cadena se pierde** porque sus entradas de la FAT valen 0.
- DESC: si `DIR_FstClusHI` se conserva al borrar en todas las implementaciones de FAT32 (la
  especificación no lo dice; se sabe de forma no documentada que algunas lo ponen a 0). El diseño lo
  trata como dato dudoso: si el clúster resultante no es plausible, se informa, y si la palabra alta es 0
  en un volumen con clústeres por encima de 0xFFFF, ningún byte se da por fiable
  (`start_high_word_missing`, `formatos/fat.md`).

## 4. Práctica de herramientas libres

| # | Hecho | Fuente |
|---|---|---|
| G1 | `fsck.fat` elige por defecto la **primera tabla FAT no dañada** («no dañada» = primer clúster válido) y con `-F N` se elige otra; después copia la elegida a las demás (MemRescue nunca escribe). | SPEC: `fsck.fat(8)`, opción `-F` |
| G2 | `fsck.fat -u` deshace un borrado **asignando una cadena de clústeres contiguos libres desde el clúster inicial**; la propia página reconoce que haría falta un algoritmo mejor. | SPEC: `fsck.fat(8)`, opción `-u` |
| G3 | `fsck.fat` corrige, entre otros: números de clúster no válidos (pasan a EOC), bucles en cadenas (se cortan), ficheros que comparten clústeres (se truncan todos menos uno) y cadenas huérfanas (se liberan o se salvan como ficheros). | SPEC: `fsck.fat(8)` |
| G4 | `mkfs.fat`: 2 FAT por defecto, 1 sector reservado en FAT12/16 y 32 en FAT32, copia del arranque normalmente en el sector 6 (FSInfo de la copia en el 7), número de serie fijado con `-i`, `--invariant` para resultados repetibles (serie y fecha constantes), página de código 850 por defecto para la etiqueta. | SPEC: `mkfs.fat(8)` |
| G5 | The Sleuth Kit direcciona FAT en sectores (la región de datos no empieza en el sector 0), expone `$MBR`, `$FAT1` y `$FAT2` como ficheros virtuales y pone los metadatos sin nombre en `$OrphanFiles`. | SPEC: TSK *File System Concepts* |
| G6 | mtools manipula imágenes FAT sin montarlas (`mformat`, `mcopy`, `mmd`, `mdel`, `mrd`, `mattrib`), con nombres largos y página de código configurable. | SPEC: manual de mtools |

INF: la práctica pública coincide en tres ideas que el diseño adopta: (1) elegir una tabla FAT por su
coherencia y no fiarse de la otra a ciegas; (2) sin cadena, el único dato es el clúster inicial y la
hipótesis estándar es la contigüidad; (3) los conflictos (bucles, clústeres compartidos, cadenas
cortas) se informan, no se resuelven en silencio.

## 5. Lo que ya existe en el repositorio

- REPO (`core/mr-part/src/search/fs.rs`, ADR-023): el reconocedor FAT de la búsqueda exprés ya valida el
  BPB (salto, firma, bytes por sector, sectores por clúster, reservados, número de FAT, medio), decide el
  tipo por el número de clústeres, exige la disposición coherente con el tipo y que la FAT tenga sitio
  para todos los clústeres, compara la copia FAT32 por los bytes 0x0B..0x5A y comprueba `FAT[0]` contra el
  byte de medio. Es un reconocedor (sí/no), no un lector: no da anomalías ni modo tolerante. `mr-fs-fat`
  no depende de él (las reglas se reescriben con anomalías tipadas; misma semántica).
- REPO (`core/mr-part/src/sector.rs`, ADR-019): `read_trusted` entrega solo sectores fiables; un sector
  ilegible o saltado nunca se interpreta. `mr-fs-ntfs` lo envuelve en `read_span` (bytes con sus
  sectores no fiables).
- REPO (ADR-025 a ADR-028, `formatos/ntfs.md`): modelo de lector: arranque principal o copia situada por
  su propio total (corrección informada), anomalías con código y gravedad, estado por tramo de los
  flujos (`data`, `unreadable`, `unmapped`, `outside_source`, `possibly_overwritten`), recuperabilidad
  conservadora de borrados, límites de memoria explícitos.
- REPO (ADR-026 y su adenda de #76, `formatos/recuperacion.md`): `check_output_path` y `create_output`
  (nunca el origen ni un dispositivo, temporal y publicación sin sustituir), `ApiSink` y
  `mr_recover::dest::prepare_root` (carpeta de destino que no es ni está dentro del origen) y
  `mr_recover::names::dest_name` (nombres válidos en Windows).

## 6. Inferencias sobre DMDE

| # | Inferencia | Base |
|---|---|---|
| I1 | DMDE trata las dos tablas FAT como fuentes alternativas de la asignación y elige una por su calidad cuando no se le indica (E2); «ninguna» implica reconstruir sin cadenas, con la hipótesis de contigüidad (G2). | INF de E2 y G2 |
| I2 | «No usar sectores malos» (E3) sugiere que los clústeres marcados como defectuosos (0xFF7) se saltan al suponer contigüidad. | INF de E3 y §3.3 |
| I3 | Los indicadores F y R (E5) implican que la presencia y coherencia de las dos FAT y del directorio raíz se comprueban por separado del arranque. | INF de E5 |
| I4 | La reconstrucción de los borrados de DMDE debe partir del clúster inicial y del tamaño de la entrada borrada, como cualquier herramienta (§3.7). | INF de §3.7 y G2 |

## 7. Desconocido

- DESC: la puntuación exacta con que DMDE elige FAT1 o FAT2 y si lo hace por volumen o por entrada.
- DESC: si DMDE salta los clústeres asignados al reconstruir un borrado o corta el fichero en el
  primero que encuentra, y qué marca pone a los bytes posiblemente sobrescritos.
- DESC: cómo presenta DMDE el primer carácter perdido de un nombre corto borrado y si usa la suma del
  nombre largo para recuperarlo.
- DESC: la página de código OEM por defecto de DMDE para los nombres cortos (FS-15, aparte).

## 8. Diseño propio para MemRescue (`mr-fs-fat`)

### 8.1 Invariantes

1. Solo lectura; toda lectura por `read_trusted`: un sector ilegible o saltado **nunca** se interpreta
   (ni como BPB, ni como entrada de FAT, ni como entrada de directorio) ni se entrega como datos.
2. Ningún pánico con datos del origen; aritmética comprobada; límites de memoria explícitos.
3. Lo que no se sabe se informa (anomalía tipada con código estable y gravedad de ADR-022) en vez de
   adivinarse; las hipótesis (contigüidad) se marcan en cada tramo de bytes que producen.

### 8.2 Arranque: estricto por defecto, tolerante por petición

Como ADR-020: **estricto** por defecto, **tolerante** solo si se pide.

- **Siempre exigido** (sin esto no hay geometría interpretable): bytes por sector en {512, 1024, 2048,
  4096}; sectores por clúster potencia de 2 de 1 a 128; reservados > 0; al menos una FAT; tamaño de FAT y
  total no nulos; `FirstDataSector < TotSec`; al menos un clúster; la FAT con sitio para
  `CountofClusters + 2` entradas; disposición coherente con el tipo por número de clústeres (FAT32:
  `RootEntCnt` = 0 y `FATSz16` = 0; FAT12/16: `RootEntCnt` > 0 y `FATSz16` > 0); en FAT32, `RootClus`
  dentro de los clústeres y aritmética sin desbordamiento.
- **Exigido solo en modo estricto** (en tolerante se acepta y queda como anomalía): salto x86, firma
  `55 AA`, byte de medio válido, como mucho 2 FAT, clúster de 32 KiB como máximo (tolerante: hasta
  256 KiB), `TotSec16` y `TotSec32` no ambos distintos de cero con valores diferentes (tolerante: regla
  de la especificación, `TotSec16` si no es 0), `FSVer` = 0 en FAT32, `RootEntCnt × 32` múltiplo de
  `BytsPerSec`, `TotSec16` = 0 en FAT32.
- **Solo informativo** (anomalía de nivel aviso): `BS_FilSysType` que no coincide con el tipo calculado,
  OEM, sector del origen distinto del del BPB, volumen mayor que el origen (lo que falta se lee
  `outside_source`).

### 8.3 Copia del arranque (FAT32) y FSInfo

- Con el principal válido, la copia se lee en `BkBootSec` (si es 0 o no cabe en la región reservada, se
  informa «sin copia») y se compara por el BPB (bytes 0x0B..0x5A); estado `matches`, `differs`,
  `invalid`, `unreadable`, `absent`.
- Con el principal no válido o ilegible, se prueba **solo el sector 6** (§3.4) y se acepta si es un
  arranque FAT32 válido en el modo pedido y su propio `BkBootSec` es 6 (se sitúa a sí mismo, como la
  copia NTFS de ADR-025). Usarla es una corrección informada (`ValidWithFixes`, gravedad compensada).
- FSInfo se lee y se valida (firmas), pero sus contadores **nunca** se usan para decidir nada: la
  comparación de tablas (§8.4) calcula los libres reales y una diferencia con `FSI_Free_Count` es un
  aviso.

### 8.4 Tablas FAT: selección y comparación (SC-10)

- **Selección**: `auto` (por defecto), `fat N` (una copia concreta) o `none` (sin tablas: todo fichero
  se lee como contiguo desde su clúster inicial, con todos sus tramos marcados como supuestos).
- **`auto`** al abrir: en FAT32 con el reflejo desactivado, la FAT activa; si no, FAT1 salvo que su
  cabecera (`FAT[0]` con el byte de medio, `FAT[1]` EOC) sea ilegible o incoherente y la de FAT2 no.
  Además, **por entrada**: si el sector de la entrada en la copia elegida no es fiable, se usa la misma
  entrada de otra copia legible (corrección compensada, contada). Nunca se mezclan copias cuando ambas
  son legibles.
- **`fat N`**: solo esa copia; un sector ilegible deja la entrada ilegible (la cadena se corta ahí).
- **Comparación** (bajo petición, tarea con progreso): recorre todas las copias página a página con
  memoria acotada; por copia, sectores ilegibles, entradas con valores reservados o fuera de rango y
  cabecera; entre copias, número de entradas distintas y las primeras diferencias; libres según la
  tabla elegida (contrastados con FSInfo).

### 8.5 Cadenas de ficheros vivos

- Se siguen `⌈tamaño / clúster⌉` enlaces desde el clúster inicial con detección de bucles de memoria
  constante (algoritmo de Brent). Un enlace libre, defectuoso, reservado, fuera de rango, ilegible, un
  EOC prematuro o un bucle **cortan** la cadena: lo que falta se lee `unmapped` (patrón, nunca datos) y
  se informa con su motivo. Una cadena más larga que el tamaño es un aviso.
- Los clústeres más allá del final del origen se leen `outside_source`.
- Los directorios siguen su cadena hasta EOC con el límite de 2 MiB de la especificación.

### 8.6 Borrados: reconstrucción heurística de la cadena

- **Hipótesis por defecto (contigua)**, como `fsck.fat -u` (G2): `⌈tamaño / clúster⌉` clústeres
  consecutivos desde el clúster inicial. **Alternativa (saltar asignados)**, opción explícita: los
  siguientes clústeres **libres** desde el inicial.
- **Estado por clúster** según la tabla elegida: libre → el primero es `data` (su posición la da la
  entrada) y los demás `assumed` (bytes del disco, posición supuesta: no fiables, sin patrón); asignado
  (siguiente, EOC, defectuoso o reservado) → `possibly_overwritten` (bytes del disco, no fiables); entrada
  de FAT ilegible → `possibly_overwritten` (asignación desconocida); fuera de los clústeres del volumen →
  `unmapped`; fuera del origen → `outside_source`.
- **Recuperabilidad**: `full` (vacío, o un solo clúster libre), `likely` (todos libres, más de uno:
  contigüidad supuesta), `partial` (alguno libre), `none` (clúster inicial no válido con tamaño > 0, o
  ninguno libre). Nunca se presenta un borrado como íntegro verificado.
- **Directorios borrados**: se listan si su primer clúster es libre y empieza por `.` (que apunta a ese
  clúster) y `..`; se siguen clústeres contiguos libres mientras todas sus entradas sean plausibles y no
  aparezca el fin de directorio, con el límite de 2 MiB. Sus entradas se marcan como procedentes de un
  directorio borrado.

### 8.7 Nombres

- Nombre largo solo si el conjunto es completo y coherente (§3.6); si no, se informa (`lfn_orphan`,
  `lfn_checksum`, `lfn_order`, `lfn_malformed`) y se usa el nombre corto.
- **Borrados**: las entradas largas borradas inmediatamente anteriores con la misma suma se toman en
  orden inverso; el primer byte del nombre corto se recupera con la suma (§3.6, único) si es un carácter
  válido; si no hay nombre largo, el primer carácter se presenta como `_` y se marca como desconocido.
- Nombres cortos en la página de código **850** por defecto (la de `mkfs.fat` y mtools en el corpus;
  Europa occidental), con el 0x05 inicial como 0xE5 y las marcas de minúsculas de `DIR_NTRes`. La
  elección de página de código es FS-15 (aparte).
- Comparación de rutas sin distinguir mayúsculas, con el nombre largo o el corto.

### 8.8 Memoria y límites

Páginas de FAT de 64 KiB con caché acotada; 65 536 entradas por directorio; profundidad de árbol 256;
extensiones por fichero limitadas; lecturas de como mucho 16 MiB por petición; copia por trozos de 1 MiB.

### 8.9 API, CLI y extracción

- `mr-api`: abrir, listar, resolver, comparar tablas (tarea) y **extraer** un subárbol a una carpeta
  (tarea con progreso y cancelación). La carpeta se valida con `prepare_root` y `ApiSink` (nunca el origen
  ni dentro de él) y cada fichero se escribe con `create_output` (`check_output_path`, temporal y
  publicación sin sustituir).
- CLI: `fat-info`, `fat-ls` y `fat-extract`, con código 3 si algún byte no es fiable.

## 9. Correspondencia con la matriz de paridad

| ID | Qué cubre este diseño | Qué queda |
|---|---|---|
| FS-07 | Arranque y copia, FAT1/FAT2, directorios, LFN, borrados, lectura con estado por tramo | Integración en `mr-vfs`/`mr-recover`, FFI e interfaz |
| SC-10 | FAT1, FAT2 o ninguna; comparación; selección automática; clústeres defectuosos nunca en una cadena supuesta salvo como `possibly_overwritten` | «No usar sectores malos» del soporte físico (mapa de sectores) en la reconstrucción |
| SC-06 | Nada (escáner de fragmentos FAT: issue posterior) | Todo |
| FS-15 | Página 850 por defecto | Elección de página de código y transliteración |
| PT-08 | Detección de la copia del arranque | Restaurar (escritura, M12) |

## 10. Plan de pruebas

1. **Corpus generado** en un ejecutor Linux desechable (workflow propio): `mkfs.fat` (FAT12, FAT16,
   FAT32; sectores de 512 y 4096; varios tamaños de clúster) y mtools (ficheros, directorios anidados,
   nombres largos y no ASCII, fragmentación provocada, borrados), con The Sleuth Kit (`fls`, `icat`,
   `istat`) como **lector independiente**: rutas, tamaños, SHA-256 de vivos y de borrados contiguos.
2. **Imágenes sintéticas corruptas** generadas en las pruebas de Rust por un generador escrito aparte del
   lector: arranque dañado con copia, FAT1 ilegible o distinta, cadenas cortas, con bucles o fuera de
   rango, sectores ilegibles en directorios y datos, LFN con suma o orden incorrectos, borrados con
   clústeres reasignados, volumen truncado; y fuzzing acotado (bytes al azar sobre volúmenes válidos sin
   pánicos ni bucles).

## 11. Preguntas abiertas para el propietario

1. Presentación del primer carácter desconocido de un nombre corto borrado sin nombre largo: `_` (como
   hace TSK) o un carácter visible distinto.
2. Política por defecto para los borrados: contigua (como `fsck.fat -u`) o saltando asignados.
3. Página de código por defecto de los nombres cortos (850 propuesta) hasta FS-15.
4. Si `auto` debe poder mezclar copias por entrada también cuando ambas son legibles y difieren
   (hoy: no, se informa la diferencia).
