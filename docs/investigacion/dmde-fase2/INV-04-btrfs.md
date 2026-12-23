# INV-04 · Btrfs de un dispositivo con subvolúmenes

Fecha: 2026-12-23 · Issue #95 (FS-13, M8) · Solo fuentes públicas.

> Sala limpia (ADR-001): este documento se basa **solo** en documentación pública del formato y en el
> comportamiento observable de las herramientas de Linux ejecutadas en ejecutores desechables. No se
> ha analizado ningún binario de DMDE ni se ha leído código de btrfs-progs ni del controlador de Linux
> (ambos GPL): de ellos solo se usa la documentación y su salida como oráculo independiente. El
> diseño de MemRescue (§4) se valida con el corpus propio.

Leyenda: **SPEC** = documentación pública del formato · **DOC** = manual de una herramienta ·
**OBS** = observado ejecutando la herramienta en el corpus · **INF** = inferencia · **DESC** = decisión
de diseño de MemRescue.

## 1. Fuentes

| Fuente | Uso |
|---|---|
| Documentación de Btrfs, página *On-disk format* (btrfs.readthedocs.io) | Superbloque, cabecera de nodo, claves, elementos de los árboles, chunks, raíces, inodos, directorios, extents |
| Documentación de Btrfs, páginas *Compression*, *Subvolumes*, *Checksumming*, *Trees* | Algoritmos de compresión, semántica de subvolúmenes e instantáneas, tipos de checksum |
| Manuales `mkfs.btrfs(8)`, `btrfs-subvolume(8)`, `btrfs-restore(8)`, `btrfs-inspect-internal(8)` | Opciones del corpus, perfiles por defecto, oráculos (`subvolume list`, `restore`, `dump-super`) |
| Manual público de DMDE (sección de sistemas de archivos soportados) | Alcance funcional que se espera de FS-13 (no se analiza el programa) |

## 2. Formato (SPEC)

- **Superbloque** de 4096 bytes en 64 KiB, con copias en 64 MiB y 256 GiB si caben. El checksum cubre
  desde el byte 0x20 hasta el final; el tipo (`csum_type`) es CRC-32C (0), xxHash64 (1), SHA-256 (2)
  o BLAKE2b-256 (3). Contiene la matriz de chunks del sistema (`sys_chunk_array`, hasta 2048 bytes),
  las raíces del árbol de raíces y del de chunks con su nivel y cuatro **raíces de respaldo** (ring de
  las últimas transacciones confirmadas: raíces de los árboles de raíces, chunks, extents, fs, dev y
  checksums con su generación y nivel).
- **Direcciones lógicas**: todo lo que no es el superbloque se direcciona en un espacio lógico que los
  chunks traducen a (dispositivo, desplazamiento). Perfiles: single, DUP (dos copias en el mismo
  dispositivo), RAID0/1/1C3/1C4/10/5/6 (varios dispositivos).
- **Nodos** de `nodesize` bytes: cabecera de 101 bytes (checksum, fsid, `bytenr` propio, banderas,
  uuid del árbol de chunks, generación, propietario, número de elementos, nivel). Hojas: tabla de
  elementos de 25 bytes (clave de 17 bytes, desplazamiento relativo al final de la cabecera, tamaño)
  con los datos al final del nodo. Nodos internos: punteros de 33 bytes (clave, `blockptr`,
  generación). Las claves (`objectid`, `type`, `offset`) están ordenadas.
- **Árbol de raíces**: `ROOT_ITEM` por árbol (fs de cada subvolumen, extents, checksums...), con la
  dirección, generación y nivel de su raíz, el directorio raíz (`root_dirid`), banderas (solo
  lectura), uuid, `parent_uuid` (instantáneas) y número de referencias. `ROOT_REF`/`ROOT_BACKREF`
  enlazan cada subvolumen con el directorio y el nombre por los que cuelga de su padre. El directorio
  del árbol de raíces contiene la entrada `default` con el subvolumen por defecto.
- **Árboles fs**: `INODE_ITEM` (160 bytes), `INODE_REF`/`INODE_EXTREF` (nombres y padres),
  `DIR_ITEM` (por hash del nombre) y `DIR_INDEX` (por orden de creación), `XATTR_ITEM` y
  `EXTENT_DATA`. Un `DIR_ITEM` cuya clave de destino es un `ROOT_ITEM` es un subvolumen enlazado.
- **Extents de fichero**: cabecera de 21 bytes (generación, `ram_bytes`, compresión, cifrado, otra
  codificación, tipo). En línea: los datos siguen a la cabecera (posiblemente comprimidos). Regular o
  reservado (`prealloc`): dirección lógica y tamaño del extent en disco, desplazamiento dentro de él y
  bytes que cubre. Dirección 0 = hueco explícito. Sin la característica `NO_HOLES`, los huecos tienen
  extent explícito; con ella, la ausencia de extent es un hueco.
- **Checksums de datos**: árbol de checksums con elementos `EXTENT_CSUM` (clave con la dirección
  lógica) que contienen un checksum por sector. Los ficheros `nodatasum` (o `nodatacow`) no tienen.
- **Compresión** (página *Compression*): zlib, LZO y zstd por extent; el formato de LZO y zstd dentro
  del extent no se describe con detalle en la página de formato (**pendiente**).

## 3. Comportamiento de las herramientas (DOC, OBS)

- `mkfs.btrfs` crea por defecto metadatos DUP en un solo dispositivo (DOC); `--csum`, `-n`, `-m`, `-d` y
  `-O ^no-holes` permiten variar checksum, tamaño de nodo, perfiles y huecos explícitos.
- El controlador de Linux monta cualquier subvolumen; desde el de nivel superior (5) muestra los
  subvolúmenes como directorios. Un subvolumen anidado que existía al hacer una instantánea aparece
  en ella como **directorio vacío** (la instantánea no incluye subvolúmenes anidados) (DOC, OBS).
- `btrfs subvolume list -p -q` da id, padre, `parent_uuid` y ruta desde el nivel superior;
  `-r` filtra los de solo lectura; `get-default` da el subvolumen por defecto (DOC).
- `btrfs restore` lee un volumen sin montarlo y puede usar raíces anteriores (`-t`, `-u`), lo que
  confirma que las raíces de respaldo son útiles para recuperar versiones anteriores (DOC).
- `btrfs restore` de btrfs-progs 6.6 (Ubuntu 24.04) no restaura los extents en línea de un volumen
  montado con `compress=zlib` («zlib inflate failed»), que el controlador de Linux sí lee; en el
  corpus solo se usa como contraste en la imagen sin compresión (OBS).
- DMDE anuncia en su manual soporte de Btrfs (lectura de subvolúmenes y recuperación); se toma solo
  como referencia de alcance, sin detalle de implementación.

## 4. Diseño de MemRescue (DESC)

1. Lector propio `mr-fs-btrfs` escrito a partir de la especificación, con un generador sintético
   independiente (`testvol`) para las pruebas unitarias y un corpus en Linux como oráculo.
2. Superbloque: principal o, si no es utilizable, la copia válida más reciente (informado); copias
   elegibles a mano. Estricto por defecto; tolerante acepta checksum o generación que no cuadran
   como sospechosos, nunca sectores ilegibles ni estructuras rotas.
3. Chunks: single y DUP (con copia alternativa por nodo y por sector); los demás perfiles y los
   volúmenes de varios dispositivos se detectan e informan (solo se lee lo que está en este).
4. Nodos verificados (checksum, `bytenr`, fsid, nivel, generación y primera clave esperadas,
   bucles); caché acotada; recorridos que siguen ante nodos dañados e informan.
5. Subvolúmenes enlazados solo si su `ROOT_REF` coincide (como Linux con los anidados en
   instantáneas); lista con rutas, por defecto, solo lectura e instantánea de qué.
6. Ficheros: extents en línea, regulares, reservados y huecos; zlib; checksums de datos por sector;
   estados de tramo para no presentar nunca sectores ilegibles como datos.
7. Raíces de respaldo como vista de una generación anterior, con datos no verificados marcados como
   posiblemente sobrescritos.
8. Pendiente: LZO, zstd, BLAKE2b, RAID y varios dispositivos, árbol de registro, búsqueda de raíces
   antiguas más allá de las cuatro de respaldo y de nodos sueltos.

## 5. Preguntas abiertas

- ¿Buscar nodos huérfanos por toda la zona de metadatos (como `btrfs-find-root`) para generaciones
  anteriores a las cuatro de respaldo? Útil para borrados antiguos; coste de escaneo y riesgo de
  presentar árboles parciales. Se propone como issue posterior.
- ¿Reproducir el árbol de registro (`log_root`)? Hoy se informa su presencia (los últimos `fsync` no
  se ven), como hace un montaje con `nologreplay`.
