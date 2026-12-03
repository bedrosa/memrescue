# INV-04 · exFAT: estructuras, validación, borrados y fiabilidad de los datos

Fecha: 2026-12-03 · Issue #86 (hito M8 · Otros sistemas de archivos) · Alimenta `mr-fs-exfat`
(FS-08) y, más adelante, el escáner de fragmentos exFAT (SC-06) y su integración en `mr-vfs` y
`mr-recover`.

> Sala limpia (ADR-001): **no** se ha ejecutado DMDE ni se ha analizado su binario (ni decompilación,
> ni desensamblado, ni cadenas, ni herramientas de ingeniería inversa). Las fuentes son la
> especificación pública de Microsoft, la documentación pública de exfatprogs y de The Sleuth Kit, el
> resumen del manual público de DMDE de este repositorio (`docs/investigacion/dmde-manual-oficial.md`)
> y los documentos y el código de este repositorio. El diseño de §8 es propio de MemRescue.

Leyenda:

- **OBS** = observado en la documentación pública de DMDE (se indica dónde).
- **REPO** = consta en un documento o en el código de este repositorio.
- **SPEC** = especificación o documentación pública de terceros (se indica la sección).
- **INF** = inferencia propia, razonada a partir de lo anterior.
- **VER** = inferencia comprobada con el corpus de este issue (controlador exFAT de Linux,
  `.github/workflows/exfat-corpus.yml`).
- **DESC** = desconocido: no se puede afirmar con las fuentes permitidas.

## 1. Fuentes consultadas

| Fuente | URL | Uso |
|---|---|---|
| Microsoft, *exFAT file system specification* | <https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification> | §2 (estructura del volumen), §3 (regiones de arranque y suma), §4.1 (FAT), §6 (plantillas de entradas, `InUse`, `SetChecksum`, `NoFatChain`), §7.1 a §7.9 (entradas), §8.2 (entradas no reconocidas), §9 (límites) |
| exfatprogs (mkfs.exfat, fsck.exfat, dump.exfat) | <https://github.com/exfatprogs/exfatprogs> (README y páginas de manual) | Generación del corpus, opciones `-c` (clúster) y `-L` (etiqueta), comprobación con `fsck.exfat -n` |
| The Sleuth Kit, `fls` e `icat` | <https://www.sleuthkit.org/sleuthkit/man/fls.html>, <https://www.sleuthkit.org/sleuthkit/man/icat.html> | Oráculo independiente: rutas vivas y borradas (`*`) de un volumen exFAT |
| Documentación del controlador exfat de Linux | <https://docs.kernel.org/filesystems/index.html> | Práctica general; el comportamiento al borrar se comprueba con el corpus, no se toma del código |
| Manual de DMDE (resumen) | `docs/investigacion/dmde-manual-oficial.md` | FS soportados, escaneo completo, panel de ficheros |
| Repositorio | `formatos/mapa-de-validez.md`, `formatos/ntfs.md`, `formatos/recuperacion.md`, ADR-019, ADR-020, ADR-022, ADR-025 a ADR-029, `core/mr-part/src/search/fs.rs` | Contrato de validez, modelos de lector y de borrados, reconocedor exFAT de la búsqueda exprés |

## 2. Lo que dice el manual de DMDE

| # | Afirmación | Etiqueta |
|---|---|---|
| D1 | DMDE lee exFAT entre los FS soportados. | OBS: manual-oficial, «Capacidades generales» |
| D2 | En el escaneo completo, NTFS, exFAT y HFS se contrastan con ficheros hallados por firma (columnas «%» y «Check»). | OBS: manual-oficial, «Full Scan» |
| D3 | Los indicadores de volumen distinguen arranque y copia (B/C); en FAT, la tabla FAT y la raíz (F, R). | OBS: manual-oficial, «Full Scan» |
| D4 | El panel de ficheros marca los borrados (`x`) y los encontrados (`f`) y usa carpetas virtuales. | OBS: manual-oficial, «Panel de ficheros» |
| D5 | Cómo decide DMDE la fiabilidad del contenido de un borrado exFAT (contiguo frente a cadena FAT) **no** consta en el manual. | DESC |
| D6 | Si DMDE usa la copia de la región de arranque o acepta sumas incorrectas tampoco consta. | DESC |

Consecuencia: el comportamiento de MemRescue se define desde la especificación y se valida con
imágenes de herramientas independientes (ADR-002); no hay paridad fina que copiar.

## 3. Región de arranque principal y copia (SPEC §3)

| # | Hecho | Etiqueta |
|---|---|---|
| B1 | La región principal ocupa los sectores 0 a 11 y la copia los 12 a 23, en sectores de 2^`BytesPerSectorShift` bytes (512 a 4096). | SPEC §2, §3 |
| B2 | Sector 0: `JumpBoot` `EB 76 90`, `FileSystemName` «EXFAT   », `MustBeZero` (bytes 11 a 63, donde FAT tiene su BPB), `PartitionOffset`, `VolumeLength`, `FatOffset`, `FatLength`, `ClusterHeapOffset`, `ClusterCount`, `FirstClusterOfRootDirectory`, `VolumeSerialNumber`, `FileSystemRevision` (1.00), `VolumeFlags`, `BytesPerSectorShift` (9 a 12), `SectorsPerClusterShift` (clúster de hasta 32 MiB), `NumberOfFats`, `DriveSelect`, `PercentInUse` y `BootSignature` `55 AA`. | SPEC §3.1.1 a §3.1.20 |
| B3 | Restricciones: `VolumeLength` al menos 1 MiB; `FatOffset` ≥ 24; las FAT antes del montículo; `FatLength` suficiente para `ClusterCount` + 2 entradas de 4 bytes; `ClusterCount` cabe en el volumen y es como mucho 2^32 - 11; la raíz dentro del montículo. | SPEC §3.1.5 a §3.1.10 |
| B4 | Sectores 1 a 8: código de arranque extendido terminado en `AA550000h`. Sector 9: parámetros OEM. Sector 10: reservado. | SPEC §3.2.2, §3.3 |
| B5 | Sector 11: la suma de 32 bits (rotación a la derecha más cada byte) de los sectores 0 a 10 sin los bytes 106, 107 (`VolumeFlags`) y 112 (`PercentInUse`), repetida en todo el sector. Esos tres bytes cambian en uso normal sin rehacer la suma. | SPEC §3.4 |
| B6 | `VolumeFlags`: `ActiveFat` (bit 0), `VolumeDirty` (1), `MediaFailure` (2), `ClearToZero` (3). | SPEC §3.1.13 |
| B7 | `NumberOfFats` = 2 solo en TexFAT: segunda FAT y segundo bitmap, con `ActiveFat` eligiendo cuál está activo; los usa Windows CE para transacciones. | SPEC §1.5, §3.1.13.1, §3.1.16, §7.1.2 |
| B8 | La copia debe coincidir con la principal; una región principal dañada con copia sana es el caso que la copia existe para cubrir. | INF desde SPEC §3 |

## 4. FAT, bitmap de asignación y tabla de mayúsculas

| # | Hecho | Etiqueta |
|---|---|---|
| F1 | La FAT tiene una entrada de 32 bits por clúster: siguiente clúster (2 .. `ClusterCount` + 1), `FFFFFFF7h` defectuoso, `FFFFFFFFh` fin de cadena; las entradas 0 y 1 son fijas. | SPEC §4.1.1 a §4.1.3 |
| F2 | La asignación la dice el **bitmap** (un bit por clúster, bit 0 = clúster 2), no la FAT. La FAT solo describe cadenas. | SPEC §7.1.5 |
| F3 | Con `NoFatChain` = 1 los clústeres son contiguos y las entradas de la FAT de esa asignación no son válidas y no se deben interpretar; con 0, se siguen. | SPEC §6.3.4.2, §7.6.2 |
| F4 | Qué valor tienen las entradas de la FAT de un clúster **libre** no lo fija la especificación. | SPEC (silencio), DESC para cada implementación |
| F5 | El bitmap y la tabla de mayúsculas son entradas primarias críticas de la raíz (`81h`, `82h`); con TexFAT hay una entrada de bitmap por FAT (`BitmapFlags` bit 0). | SPEC §6.3.1.2.1, §7.1, §7.2 |
| F6 | Tabla de mayúsculas: palabras de 16 bits comprimidas (`FFFFh` seguido de un número de caracteres que se representan a sí mismos); `TableChecksum` con la misma rotación de 32 bits sobre todos sus bytes. Se exige una tabla completa. | SPEC §7.2.2, §7.2.5 |
| F7 | Los nombres se comparan sin distinguir mayúsculas con esa tabla; el `NameHash` de la extensión de flujo se calcula sobre el nombre en mayúsculas. | SPEC §7.6.4 |

## 5. Conjuntos de entradas de directorio

| # | Hecho | Etiqueta |
|---|---|---|
| E1 | Entradas de 32 bytes. `EntryType` = `TypeCode` (bits 0-4), `TypeImportance` (5: 0 crítica, 1 benigna), `TypeCategory` (6: 0 primaria, 1 secundaria) e `InUse` (7). | SPEC §6.2.1 |
| E2 | `00h` marca el final del directorio (lo que sigue también lo es); `01h` a `7Fh` son entradas sin uso; dentro de un conjunto solo valen `81h` a `FFh`. | SPEC §6.2.1 |
| E3 | Conjunto de fichero: primaria `85h` con `SecondaryCount` (2 a 18), `SetChecksum`, atributos y marcas de tiempo; extensión de flujo `C0h`; `ceil(NameLength / 15)` entradas de nombre `C1h` (15 caracteres UTF-16 cada una, `NameLength` 1 a 255); secundarias benignas opcionales (`E0h`, `E1h`). | SPEC §7.4, §7.6, §7.7, §7.8, §7.9 |
| E4 | `SetChecksum`: rotación de 16 bits sobre todos los bytes del conjunto salvo los bytes 2 y 3 de la primaria. | SPEC §6.3.3 |
| E5 | Extensión de flujo: `GeneralSecondaryFlags` (`AllocationPossible`, `NoFatChain`), `NameLength`, `NameHash`, `ValidDataLength`, `FirstCluster`, `DataLength`. | SPEC §7.6 |
| E6 | `ValidDataLength` ≤ `DataLength`; los lectores deben devolver ceros más allá de `ValidDataLength`, y lo que haya en el disco en esa zona no está definido. En directorios, `ValidDataLength` = `DataLength`. | SPEC §7.6.5 |
| E7 | Marcas de tiempo: 32 bits tipo DOS (segundos dobles, minuto, hora, día, mes, año desde 1980), `10msIncrement` (0 a 199) para creación y modificación, y `UtcOffset` (bit 7 `OffsetValid`, bits 0-6 con signo en intervalos de 15 minutos; sin `OffsetValid` es hora local desconocida). | SPEC §7.4.8 a §7.4.10 |
| E8 | Etiqueta `83h` (hasta 11 caracteres) y GUID del volumen `A0h` (primaria benigna sin secundarias, con `SetChecksum`). | SPEC §7.3, §7.5 |
| E9 | Una entrada primaria crítica no reconocida impide entender el directorio; una benigna se puede ignorar. | SPEC §8.2 |
| E10 | Tamaño máximo de un directorio: 256 MiB. | SPEC §9.5 |

## 6. Borrados: qué queda y qué es fiable

| # | Hecho | Etiqueta |
|---|---|---|
| R1 | La especificación no define el borrado como operación: solo dice que una entrada con `InUse` = 0 no está en uso. | SPEC §6.2.1.4 |
| R2 | Al borrar, el controlador de Linux pone a 0 el bit `InUse` de **cada** entrada del conjunto (`85h`→`05h`, `C0h`→`40h`, `C1h`→`41h`) y deja el resto igual; la `SetChecksum` coincide al restaurar el bit. | INF, VER (corpus) |
| R3 | El mismo borrado libera los bits del bitmap y deja la cadena de la FAT tal como estaba. | INF, VER (corpus: los borrados fragmentados se reconstruyen siguiendo la FAT) |
| R4 | Lo que hace Windows al borrar (si también conserva la FAT) no se ha observado. | DESC (pendiente: imágenes de Windows) |
| R5 | Con `NoFatChain` = 1 la posición de **todo** el contenido está en la propia entrada (primer clúster y tamaño): mientras los clústeres sigan libres en el bitmap, el contenido es el original salvo escrituras sin asignar, que nada registra. | INF desde F3 y E5 |
| R6 | Con cadena FAT solo el primer clúster sale de la entrada; los siguientes dependen de entradas de la FAT de clústeres liberados, que nada obliga a conservar (F4) y que otro fichero pudo reescribir y liberar después. Es contenido probable, no verificable. | INF desde F2, F4 |
| R7 | Un clúster de un borrado que el bitmap da por asignado pertenece hoy a otro fichero (o el bitmap está dañado): sus bytes pueden no ser los originales. Sin bitmap utilizable no se sabe nada de ningún clúster. | INF |
| R8 | El contenido de un directorio borrado (sus entradas, normalmente también borradas) sigue en sus clústeres con las mismas reglas que un fichero. | INF, VER (corpus) |
| R9 | Las entradas posteriores al final (`00h`) no se reutilizan ni se consultan: se ignoran. | SPEC §6.2.1, decisión de §8 |

## 7. Lo que no se cubre

- TexFAT (dos FAT y dos bitmaps): se detecta y no se admite (§8.1). No hay forma de generar
  volúmenes TexFAT reproducibles con las herramientas libres disponibles (DESC).
- Escáner de fragmentos exFAT para el escaneo completo (SC-06), integración en `mr-vfs` y en
  `mr-recover`, y restaurar la región de arranque desde la copia (PT-08): issues posteriores.
- Conjuntos borrados después de la marca de final y conjuntos parcialmente pisados: no se
  reconstruyen (se informan como conjuntos incompletos, nunca se presentan como ficheros).
- Marcas de tiempo en la salida de la extracción y atributos: pendiente.

## 8. Diseño propio de MemRescue (resultado de esta investigación)

1. **Región de arranque**: se usa la principal si su sector de arranque es válido (todas las
   restricciones de B2 y B3) y su suma coincide; si no, la copia con las mismas reglas (corrección
   informada). **Estricto por defecto** (como ADR-020): sin ninguna región con la suma correcta, el
   volumen no se abre y el error dice si el modo tolerante podría hacerlo. El **modo tolerante**
   (petición explícita) acepta un sector de arranque válido con la suma incorrecta o no
   comprobable (confianza `Suspicious`). La copia se compara por su suma.
2. **TexFAT**: error tipado `texfat_unsupported` en ambos modos.
3. **Estructuras críticas**: en modo estricto, sin bitmap o sin tabla de mayúsculas utilizables
   (ilegible, tamaño, cadena o suma) el volumen no se abre; en modo tolerante se abre con la
   asignación desconocida (ningún dato de un borrado se da por original) o con un plegado de
   mayúsculas de reserva, y se informa.
4. **Mapa de validez por tramo** (extensión de ADR-019, como ADR-026 para NTFS): `data`,
   `beyond_valid_data` (ceros del formato, nunca leídos y contados aparte, nunca como datos
   recuperados), `unverified` (enlaces FAT de un borrado o conjunto con la suma incorrecta),
   `possibly_overwritten` (clúster de un borrado asignado o de asignación desconocida), y con
   patrón de relleno `unreadable`, `unmapped` y `outside_source`.
5. **Cadenas**: se siguen con detección exacta de clústeres repetidos (ciclos y cruces) y un máximo
   de tramos; una cadena rota deja el resto `unmapped`.
6. **Borrados**: conjunto completo con `InUse` a 0 en todas sus entradas; suma comprobada tal cual
   y con el bit restaurado; recuperabilidad `full` (posición exacta y libres), `probable` (libres
   pero con enlaces FAT), `partial` o `none`, calculada sin leer datos.
7. **Directorios**: solo se interpretan entradas cuyos 32 bytes son `data`; los conjuntos
   incompletos se informan; los directorios borrados se listan con las reglas de los borrados.
8. **Memoria**: FAT y bitmap por páginas de 64 KiB (64 por tabla), directorios en ventanas de
   64 KiB, listados de como mucho 2^20 entradas y árbol con límites de elementos y profundidad.

## 9. Preguntas abiertas

1. ¿Conserva Windows la cadena de la FAT de un fichero borrado? (Pendiente de imágenes de Windows
   en una máquina virtual desechable; hasta entonces, `probable`.)
2. ¿Debe el modo tolerante aceptar también conjuntos con la suma incorrecta como ficheros vivos
   normales? Hoy se listan con la anomalía y su contenido es `unverified`.
3. ¿Conviene un modo que suponga contigüidad para los borrados con cadena FAT cuando la FAT se ha
   puesto a cero (comportamiento observado en otras herramientas para FAT)? Requiere una prueba
   con imágenes de Windows antes de decidir.
