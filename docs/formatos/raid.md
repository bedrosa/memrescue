# RAID virtual de solo lectura (`mr-raid`)

Módulos: `core/mr-raid` (dispositivo, tabla de rotación, GF(2^8), verificación, configuración),
`core/mr-api/src/raid.rs` (apertura de miembros, exportación y verificación como tareas) y
`cli/src/raid.rs` (orden `raid`). Diseño en `docs/investigacion/dmde-fase2/INV-03b-raid.md` §6 y §7;
decisiones en ADR-031. Issue #82 (M5). La detección automática de parámetros (INV-03b §8, RD-09)
no forma parte de esta entrega.

## Modelo

Un `RaidDevice` compone `n` miembros (imágenes abiertas por el motor: RAW, VHD, VHDX, VMDK, imagen
dividida u otro RAID) en un `BlockDevice` de solo lectura. Ningún miembro se escribe nunca.

| Nivel (`level`) | Mapeo | Redundancia en lectura | Tamaño lógico |
|---|---|---|---|
| `raid0` | Tabla de 1 fila, `n` datos | Ninguna: un borrado es ilegible | Datos de las filas completas |
| `raid1` | Copias idénticas | Primera copia fiable de cada sector | Miembro más pequeño |
| `raid4` | `parity-last` (por defecto en la CLI) o `parity-first` | XOR con P | Datos de las filas completas |
| `raid5` | 6 disposiciones y `delay` | XOR con P | Datos de las filas completas |
| `raid6` | 6 disposiciones y `delay`, Q de md o posicional | P y Q: hasta dos borrados por fila | Datos de las filas completas |
| `jbod` | Concatenación en orden | Ninguna | Suma de los miembros |
| `custom` | Tabla del fichero | P (y Q si la fila la tiene) | Datos de las filas completas |

### Tabla de rotación compilada (INV-03b §6.1)

Toda disposición con bloques se compila a una tabla de `R` filas × `n` miembros con celdas `Dato(j)`,
`P`, `Q` o sin uso. El bloque lógico `L` (bytes `L·c .. (L+1)·c`) está en el periodo `L / K` y es la
celda de datos `j = L mod K`; si `j` está en la fila `i` del miembro `m`, su bloque físico es
`(L / K)·R + i` y su byte en el miembro `offset_m + ((L / K)·R + i)·c + (x mod c)`.

Disposiciones estándar (fórmulas públicas de md; equivalencias de nombres de otras herramientas):

| `layout` | Otros nombres | Paridad en la fila de rotación `t` | Dato `d` (RAID-5) |
|---|---|---|---|
| `left-asymmetric` | backward | `n−1−(t mod n)` | `d` si `d < p`, si no `d+1` |
| `right-asymmetric` | forward | `t mod n` | `d` si `d < p`, si no `d+1` |
| `left-symmetric` | backward dynamic («bkdyn»; Linux md y Windows) | `n−1−(t mod n)` | `(p+1+d) mod n` |
| `right-symmetric` | forward dynamic | `t mod n` | `(p+1+d) mod n` |
| `parity-first` | | `0` | `d+1` |
| `parity-last` | RAID-4 clásico | `n−1` | `d` |

RAID-6 usa las fórmulas de md de INV-03b §3.3 (`q = p+1` en las simétricas; en las asimétricas
`q = p+1` salvo `p = n−1`, que da `q = 0`; `parity-first` P,Q = 0,1; `parity-last` P,Q = n−2,n−1).

**Delay**: con `delay = D` la tabla tiene `R = n·D` filas y la fila `i` usa la rotación `t = ⌊i/D⌋`:
la paridad se queda `D` filas seguidas en el mismo miembro antes de rotar (interpretación I2 de
INV-03b). `D = 1` es md. Otras variantes de delay se expresan como tabla personalizada.

**Q**: `q_order = "md"` (por defecto) numera los datos recorriendo los miembros desde el siguiente a
Q de forma cíclica (`raid6_d0`/`raid6_idx_to_slot` de md) y usa `g^i`; `q_order = "position"` usa la
posición física del miembro `g^m` (DDF). GF(2^8) con 0x11D y `g = {02}`.

**Límites**: hasta 64 miembros (256 en JBOD), tabla de hasta 2^20 celdas (con 64 miembros, delay
≤ 256), bloque múltiplo de 512 y del sector, de 512 bytes a 64 MiB, como mucho 255 datos en una fila
con Q.

### Miembros: desplazamiento, tamaño, ausentes y truncados

- `offset_sectors`: los datos del miembro empiezan en ese sector de su imagen (vista `RangeView`:
  nunca se lee fuera).
- `size_sectors`: sectores del miembro que pertenecen al array (por defecto, hasta el final). Las
  filas útiles salen del miembro más pequeño (`⌊min / c⌋`); solo se exponen filas completas y, en
  el último periodo, sus filas completas (INV-03b §6.2).
- Miembro ausente (`missing = true`, «NULL»): **borrado**, nunca ceros. No se modela con
  `NullDevice`, que declara sus sectores dispersos (ceros fiables). En JBOD necesita su tamaño.
- Miembro **truncado**: si `size_sectors` es mayor que lo que tiene la imagen, la parte que falta es
  un borrado (se reconstruye si hay redundancia; si no, es ilegible) y la descripción del origen lo
  dice. Sin `size_sectors`, un miembro más corto acorta el array (nunca se inventa lo que falta).
- Todos los miembros presentes deben tener el mismo tamaño de sector lógico.

## Lectura y mapa de validez (INV-03b §7)

1. La petición se parte en segmentos que no cruzan un bloque, de como mucho
   `min(1 MiB, 16 MiB / n)` (`MAX_SEGMENT_BYTES`, `MAX_WORKING_BYTES`).
2. Vía rápida: se lee el segmento del miembro del dato.
3. Si el miembro está ausente, truncado o la lectura falla (`IoError::Read`/`Io`), se leen los
   sectores homólogos de todas las celdas de la fila que intervienen (datos, P, Q; las sin uso no),
   cada miembro en bloque y, si falla, sector a sector para saber exactamente qué sectores son
   borrados. Sin reintentos propios: los decide la política de lectura sobre la lectura lógica.
4. Por sector: si el dato es legible se entrega; si no, se reconstruye **solo** con entradas
   legibles: un borrado (o el dato y Q) con XOR de P; el dato y P con Q; dos datos con P y Q
   (`Dx = (Qd ⊕ b·Pd)/(a ⊕ b)`). RAID-1 toma la primera copia legible. Con más borrados que
   redundancia, o en RAID-0/JBOD, la lectura falla con `IoError::Read`.
5. El lector tolerante (`mr_io::resilient`) relee entonces sector a sector y marca `Unreadable` con
   el patrón de relleno solo los sectores irrecuperables; las lecturas estrictas y los hashes fallan.
   Un relleno nunca entra en un XOR ni en una ecuación de Q.
6. `allocation`: `Sparse` solo donde el miembro del dato está presente, el tramo está disponible y
   el propio miembro lo declara disperso; un ausente, un truncado o una consulta que falla son `Data`.
7. Un sector reconstruido llega como `Read`; `RaidDevice::stats()` cuenta sectores reconstruidos,
   irrecuperables y lecturas de miembros fallidas (cada lectura cuenta, también las relecturas), y
   `describe()` los muestra. Advertencia: la reconstrucción solo es correcta si la paridad estaba al
   día (un apagado con escrituras a medias, *write hole*, da datos reconstruidos erróneos que RAID-5
   no puede detectar).

## Verificación de paridad (diagnóstico, INV-03b §7.4)

`verify_parity(dev, ParityOptions { start_row, rows, max_issues }, progreso)` recorre filas físicas
(en RAID-1, ventanas de 64 KiB) y cuenta filas coherentes, incoherentes, sin verificar (un miembro
que interviene ausente, truncado o con algún sector ilegible: un borrado nunca es evidencia) y sin
paridad (tablas personalizadas). Cada incidencia (como mucho `max_issues`, 1000 por defecto; los
recuentos son exactos) lleva fila, primer sector, sectores discrepantes, si fallan P y/o Q y, con Q,
el miembro sospechoso (Anvin §4: solo P* ≠ 0 → P; solo Q* ≠ 0 → Q; ambos → el dato con
`g^e = Q*/P*`; si los bytes no coinciden, «no localizable»). Nunca corrige nada ni cambia lo que
entrega la lectura. RAID-0 y JBOD: error (sin redundancia).

## Fichero de configuración (RD-10)

TOML 1.0 en UTF-8, versión 1. `mr-raid` lee un subconjunto estricto (sin dependencias): claves
simples, `[[member]]`, enteros decimales, booleanos, cadenas básicas y literales de una línea y
arrays (también multilínea). Todo lo demás (tablas `[t]`, claves con punto o entre comillas, tablas
en línea, cadenas multilínea, números con base o decimales, fechas), las claves desconocidas o
repetidas, los tipos incorrectos y otra versión o formato son errores con la línea del problema.
Máximo 1 MiB.

```toml
# RAID virtual de MemRescue (docs/formatos/raid.md)
format = "memrescue-raid"      # obligatorio
version = 1                    # obligatorio
level = "raid5"                # raid0 | raid1 | raid4 | raid5 | raid6 | jbod | custom
layout = "left-symmetric"      # obligatorio en raid4/5/6; prohibido en los demás
chunk_bytes = 65536            # obligatorio en raid0/4/5/6/custom; prohibido en raid1 y jbod
delay = 1                      # opcional (1); solo raid5/6 con paridad rotatoria
q_order = "md"                 # opcional ("md"); "position" solo si hay Q
sector_size = 512              # opcional (el nativo de cada imagen)
custom_table = [               # solo custom: filas × miembros; dato ≥ 0, -1 P, -2 sin uso, -3 Q
  [0, 1, -1],
  [-1, 2, 3],
]

[[member]]                     # uno por miembro, en el orden de los discos
path = "disco0.img"            # relativa al directorio de este fichero, o absoluta
offset_sectors = 2048          # opcional (0)
size_sectors = 976771072       # opcional (hasta el final); obligatorio para un ausente en jbod

[[member]]
missing = true                 # miembro ausente (NULL); no lleva path
```

Tabla personalizada: cada número de dato aparece una vez (`0..K−1`), cada fila tiene como mucho una
P y una Q, Q solo con P, y la numeración crece de una fila a la siguiente (los datos de la fila `i`
son exactamente los siguientes a los de la fila `i−1`; dentro de la fila, en cualquier orden), para
que un periodo incompleto aporte un prefijo contiguo del espacio lógico.

La configuración se valida al cargarla y al guardarla (`raid_save_config`, con la política de
`create_output`: nunca sobre un miembro, atómica, sin sustituir sin `overwrite`).

## API (`mr-api`)

- `raid_load_config(ruta)`, `raid_save_config(&cfg, salida, overwrite)`.
- `raid_open(&cfg, dir_base, ruta_config, RaidOpenOptions { sector_size })` y
  `raid_open_file(ruta, opts)` → `OpenedRaid { source, raid, member_paths }`. Los miembros se abren
  con la detección de formato del motor y la política de rutas; el origen protege la configuración
  y todos los ficheros de los miembros (y sus segmentos y padres) frente a cualquier extracción.
  El origen sirve para `partitions`, `ntfs_open`, `read_sectors_mapped`, hashes, etc.
- `raid_export_range(&src, lba, count, salida, overwrite, &ctx)` / `start_raid_export_task`:
  lectura tolerante a un fichero por `create_output`; `RangeExport { path, bytes, report, sha256 }`
  con SHA-256 solo si todo es fiable.
- `raid_verify_parity(&raid, &opts, &ctx)` / `start_raid_verify_task`.

## CLI

```
memrescue-cli raid create -o CONFIG.toml --level NIVEL --member RUTA|null ... [--layout D]
                          [--chunk N] [--delay N] [--q-order md|position] [--table FILAS]
                          [--offset I=SECTORES] [--size I=SECTORES] [--sector-size N] [--overwrite]
memrescue-cli raid info CONFIG.toml [--json]
memrescue-cli raid partitions CONFIG.toml [--json]
memrescue-cli raid export CONFIG.toml --lba N --count M -o SALIDA [--overwrite]
memrescue-cli raid verify CONFIG.toml [--start-row N] [--rows M] [--json]
```

Códigos de salida: 0 correcto; 1 error de operación; 2 uso incorrecto (también salida existente sin
`--overwrite`); 3 sectores no fiables en `export` o filas sin verificar en `verify`; 4 filas con la
paridad incoherente en `verify`.

## Pruebas

- Unitarias (`mr-raid`): GF(2^8) contra la multiplicación por desplazamientos y los valores
  publicados; rejillas de las disposiciones, delay, orden de Q, biyección del mapeo; validación de
  tablas; lector TOML (subconjunto y rechazos con línea); configuración (ida y vuelta, validación).
- Integración (`core/mr-raid/tests`) con un generador independiente (`tests/common`: fórmulas por
  fila evaluadas directamente, P por XOR y Q por Horner con `xtime`, sin tablas de logaritmos):
  matriz de 4 niveles × disposiciones × `n` × delay × orden de Q; todos los miembros ausentes uno a
  uno y, en RAID-6, por pares; lecturas no alineadas; tablas personalizadas; desplazamientos,
  tamaños distintos y fila parcial; RAID-1, JBOD y anidados (RAID-10, RAID-50); sectores ilegibles
  (`FaultyDevice`) en varios miembros con el conjunto exacto de `Unreadable`; truncados; ausente
  frente a `NullDevice`; asignación; verificación de paridad con localización.
- Oráculo md (`.github/workflows/raid-md-oracle.yml`, `tests/generators/raid/make_md_arrays.sh`,
  `core/mr-raid/tests/md_oracle.rs`): 50 arrays creados por `mdadm` en un ejecutor Ubuntu desechable
  (RAID-0, 1, 4, las 6 disposiciones de RAID-5 y RAID-6 con 3 a 7 miembros, bloques de 4 a 512 KiB,
  metadatos 1.2 y 1.0, linear); la configuración sale de sysfs. `mr-raid` debe leer el SHA-256 que
  devuelve md, también sin cada miembro y, en RAID-6, sin cada par; la paridad debe ser coherente
  en todas las filas; y el generador independiente debe reproducir byte a byte los miembros de md.
  md no crea arrays con delay ni con Q posicional: esos casos se comprueban solo con el generador.
- `mr-api` (2) y CLI (`cli/tests/raid.rs`, 3): configuración, particiones, exportación con
  reconstrucción y con relleno, protección de miembros y configuración, verificación y códigos de
  salida.
