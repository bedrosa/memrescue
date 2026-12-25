# Copia de sectores (clonado), registro y mapfile

Crate: `core/mr-clone`. Issue #96 (M9), decisiones en ADR-040. Paridad: CL-01 a CL-07 y CL-09 de
`PARIDAD_DMDE_PRO.md`. El mapfile sigue el capítulo «Mapfile structure» del manual público de GNU
ddrescue; la implementación es propia (ADR-001) y GNU ddrescue y ddrescuelog solo se usan como
oráculos en un ejecutor desechable (workflow `clone-ddrescue.yml`).

El clonado copia un **origen de bloques** (imagen RAW, contenedor admitido, imagen dividida,
partición, volumen encontrado o rango) sector a sector en un **fichero de imagen nuevo**, o en
partes, con un registro que permite reanudar exactamente, reintentar los ilegibles más tarde y
exportar el mapa a GNU ddrescue. Los dispositivos físicos (`mr-io-win`) quedan fuera: hoy los
orígenes son ficheros y el destino es siempre un fichero.

## Invariantes

1. **El origen nunca se escribe.** El destino, cada parte, el registro y las exportaciones pasan
   por `check_output_path` (no son el origen, ni uno de sus segmentos o ficheros externos, ni una
   ruta de dispositivo `\\.\`, `\\?\GLOBALROOT`..., ni un directorio, ADR-014). Una reanudación es
   el único caso en que se abre para escribir un fichero que ya existe, así que comprueba además,
   con los ficheros abiertos y antes de escribir, que ninguno sea el origen con otro nombre (enlace
   duro): dispositivo e inodo en Unix; en Windows, los modos de uso compartido, que son del fichero
   y no del nombre (con los destinos abiertos para escribir, cada fichero del origen se abre sin
   compartir la escritura: si falla, es uno de ellos u otro programa lo está modificando). Si no se
   puede averiguar, se rechaza.
2. **Destino nuevo o propio.** Un clonado nuevo exige que no exista ninguna de sus salidas y crea
   las partes en exclusiva (`create_new`). Una reanudación solo abre, sin truncar, los ficheros
   que nombra el registro, que deben existir, ser ficheros normales, tener el tamaño que implica el
   registro y pertenecer a un registro que describe el mismo origen (ruta canónica, tamaño, sector
   y rango). Tamaño: exacto en cada parte si el destino ya se finalizó (`destino.finalizado=si`:
   terminó o se canceló); tras un corte abrupto, al menos hasta el último byte que el registro da
   por escrito (sin contar lo disperso del origen) y nunca más de lo previsto. Un destino truncado
   se rechaza: al terminar se alargaría con ceros que el mapa daría por copiados.
3. **Lo ilegible nunca pasa por dato** (ADR-019): cada sector tiene su estado en el mapa; en el
   destino, los ilegibles llevan el relleno de ilegibles y los saltados el de saltados (ADR-021).
4. **Reanudación exacta**: el siguiente paso depende solo del registro; una copia cortada en
   cualquier punto (cancelación, error del destino, apagado) y reanudada da el mismo destino y el
   mismo mapa que una copia sin cortes, para un origen determinista.
5. **El registro nunca se adelanta al destino**: antes de cada guardado se sincroniza lo escrito.
6. **Memoria acotada**: un bloque de lectura (como mucho 64 MiB), una cola de dos bloques con el
   hilo de escritura y un mapa de como mucho 1 000 000 de tramos (si un origen muy dañado lo
   superase, el clonado se detiene con un error tipado y el registro sigue siendo válido).
7. Un solo clonado escribe en un destino: el primer fichero se bloquea en exclusiva. Una
   reanudación vuelve a leer el registro con el bloqueo tomado y se niega a seguir si cambió (otro
   clonado avanzó entretanto).

## Unidades y estados

El mapa está en **sectores del origen**; si el tamaño no es múltiplo del sector, la última unidad
es parcial y se copia igual (el mapfile la describe en bytes exactos). Estados, con el carácter del
mapfile de GNU ddrescue y el estado de validez equivalente:

| Estado | Carácter | Código | Contenido en el destino | Validez (ADR-019) |
|---|---|---|---|---|
| No intentado | `?` | `no_intentado` | No escrito (ceros en un fichero nuevo) | Sin equivalente |
| Sin recortar | `*` | `sin_recortar` | Relleno de saltados (`SKIP`) | `Skipped` |
| Sin raspar | `/` | `sin_raspar` | Relleno de saltados (`SKIP`) | `Skipped` |
| Ilegible | `-` | `ilegible` | Relleno de ilegibles (`BAD!`) | `Unreadable` |
| Copiado | `+` | `copiado` | Datos del origen (ceros en lo disperso) | `Read` |

Las regiones **dispersas** del origen (`Allocation::Sparse`: bloques no asignados de VHD, VHDX,
VMDK) cuentan como copiadas sin leerlas ni escribirlas: el destino es un fichero nuevo y son ceros
por definición del formato. Si la consulta de asignación falla, todo se trata como datos.

## Algoritmo

Las fases van en el sentido elegido (directo: de la LBA 0 al final; inverso: al revés) salvo donde
se indica. Todos los bloques se alinean a una rejilla absoluta de su tamaño.

1. **Copia** (`?`).
   - Pasada 1: bloques de `bloque` sectores (1 MiB por defecto). Un bloque que falla queda **sin
     recortar** con el relleno de saltados y, con `salto` > 0, los `salto` sectores siguientes se
     dejan sin intentar (se aleja de la zona dañada).
   - Pasada 2, en **sentido contrario** y con bloques 16 veces menores (tamaño adaptable): lo que
     quedó sin intentar. Así se lee el borde lejano de cada zona dañada desde el otro lado.
2. **Recorte** (`*`): por cada tramo sin recortar, si no lo precede un ilegible se lee sector a
   sector desde su borde inicial hasta el primer error; después, si no lo sigue un ilegible, desde
   su borde final hacia atrás. Cada sector leído pasa a copiado y el primero que falla a ilegible.
   Lo que queda entre dos ilegibles pasa a **sin raspar** sin leerlo.
3. **Raspado** (`/`): cada sector sin raspar se lee una vez: copiado o ilegible.
4. **Reintentos** (`-`): `reintentos` pasadas (1 por defecto) sobre los ilegibles, alternando el
   sentido; un sector que se lee pasa a copiado con sus datos.
5. **Terminado** (`+`).

Cada sector se intenta como mucho dos veces antes de los reintentos: una dentro de una lectura por
bloques y otra individual. El siguiente paso se decide solo con el mapa, la fase, la pasada y la
posición, que están en el registro: no hay contadores ni tiempos que se pierdan al cortar.

**Reintentar desde el registro (CL-05).** Reanudar un clonado terminado con `--retry-passes N`
(`CloneRequest::retry_passes`) vuelve a la fase de reintentos y lee otra vez los ilegibles del
registro; los que se lean se escriben con sus datos. Los demás estados no cambian.

## Registro (`.mrclone`)

Por defecto `<destino>.mrclone` junto al destino (`--log F` para otra ubicación). Es **un mapfile
de GNU ddrescue válido** con los metadatos de MemRescue en comentarios `#@ clave=valor`, de modo que
ddrescuelog lo lee tal cual y GNU ddrescue puede continuar con él. Texto UTF-8, líneas LF. Se
guarda completo y se sustituye de forma atómica (temporal y renombrado de `create_output`) cada 5 s
como mucho, en cada cambio de fase o pasada, al cancelar y al terminar, siempre después de
sincronizar el destino.

```
# Mapfile. Created by MemRescue 0.2.0
# Command line: memrescue-cli clone (MemRescue clone log, docs/formatos/clonado.md)
# Start time:   2026-12-23 21:08:12
# Current time: 2026-12-23 21:08:15
# Copying non-tried blocks... Pass 1 (forwards)
#@ formato=memrescue-clonado
#@ version=1
#@ id=44e46fe3889af2c5
...
# current_pos  current_status  current_pass
0x00340000     ?               1
#      pos        size  status
0x00000000  0x00010000  *
0x00010000  0x00040000  ?
0x00050000  0x00020000  +
```

Claves (los valores escapan `%`, controles y `DEL` como `%XX`; un lector ignora las claves que no
conoce):

| Clave | Contenido |
|---|---|
| `formato`, `version` | `memrescue-clonado` y `1` |
| `id`, `motor`, `creado` | Identificador (16 dígitos hexadecimales), versión del motor y creación (segundos desde 1970, UTC) |
| `origen.ruta`, `origen.descripcion` | Ruta canónica del origen y descripción |
| `origen.tamano`, `origen.tamano_sector` | Tamaño en bytes y sector del origen clonado |
| `origen.rango` | `LBA:SECTORES` si el origen es un rango, partición o volumen de otro (en sectores del padre); vacío si no |
| `destino.ruta`, `destino.tamano_parte`, `destino.partes` | Ruta absoluta del destino (o base de las partes), tamaño de parte (0 = sin dividir) y número de partes |
| `destino.finalizado` | `si` si el destino ya se llevó a su tamaño final (al terminar o al cancelar); `no` si aún no. Si falta, se supone `si` en un registro terminado y `no` en los demás |
| `opciones.direccion`, `opciones.bloque`, `opciones.salto`, `opciones.reintentos` | `directa` o `inversa`, sectores por bloque, sectores de salto y pasadas de reintento |
| `opciones.relleno_ilegible`, `opciones.relleno_saltado` | Patrones de relleno (8 dígitos hexadecimales) |

Las posiciones del mapfile son **bytes desde el inicio del origen clonado** (para un rango o una
partición, desde su primer sector; `origen.rango` da el desplazamiento en el padre). La línea de
estado da la posición en curso (inicio del bloque en una pasada directa, fin en una inversa), la
fase (`?`, `*`, `/`, `-`, `+`) y la pasada. Al leerlo se exige: metadatos completos y coherentes,
bloques contiguos sin solapes que cubren exactamente el origen, alineados al sector (salvo el final)
y opciones válidas. Las opciones que determinan el resultado se toman siempre del registro; al
reanudar solo cambian los reintentos, los hilos y la frecuencia de guardado.

## Mapfile de GNU ddrescue

**Exportación** (`--mapfile F`): el mismo contenido sin las líneas `#@`, escrito al terminar o al
cancelar, sin sustituir nunca un fichero existente. Números hexadecimales con 8 cifras como mínimo
(`0x%08X`), estados de bloque `?*/-+` y de fase `?*/-+`.

**Importación** (`clone-map`, `mr_api::read_mapfile`): solo lectura, para examinar un rescate de
GNU ddrescue o un registro. Se aceptan los comentarios (`#` al principio de línea o tras un
espacio), la línea de estado con o sin pasada (versiones antiguas) y las fases `?*%/-FG+`; números
con la sintaxis de enteros de C++ (decimal, `0x` hexadecimal, `0` octal) salvo la pasada, decimal.
Se rechazan con error tipado: falta de línea de estado, campos de más o de menos, estados
desconocidos, tamaños 0, desbordamientos, bloques no contiguos o solapados y más de 1 000 000 de
bloques; el fichero no puede superar 256 MiB. Un mapfile importado no se usa para escribir en una
imagen de GNU ddrescue: el destino de MemRescue siempre es suyo (ADR-040).

`clone-map --list TIPOS` imprime los sectores (512 B por defecto, `--sector-size`) que tocan algún
bloque de esos tipos, uno por línea, como `ddrescuelog --list-blocks`.

## Lista de rangos no copiados (`--bad-ranges`)

Texto UTF-8 con líneas CRLF: comentarios `#` con el identificador, el origen, el tamaño, el sector,
el desplazamiento de las LBA y los bytes por estado; la cabecera
`lba;sectores;desplazamiento;bytes;estado;lba_origen`; y una línea por tramo que no está copiado
(ilegible, sin recortar, sin raspar o no intentado). `lba` es relativa al origen clonado y
`lba_origen` al origen padre (rango o partición). Sirve para situar los ficheros afectados (#27).

## División del destino (CL-07)

Con `--part-size N` (múltiplo del sector) el destino son las partes `destino.001`, `destino.002`...
(tres cifras como mínimo; más si hay más de 999, hasta 10 000), que se abren como imagen dividida
(`--split`). Cada parte se crea en exclusiva al empezar y mide `N` bytes al terminar (la última, el
resto).

## Doble hilo (CL-03)

Con `--threads 2` las escrituras van a un hilo aparte por una cola de dos bloques; la lectura no
espera a la escritura. Cada guardado del registro espera a que el hilo de escritura vacíe y
sincronice todo (barrera), así que la reanudación no cambia. El primer error de escritura se
informa en la siguiente barrera.

## Errores, cancelación y progreso

- Cualquier error de lectura cuenta como fallo del bloque o del sector (se reintenta según las
  fases). Errores del destino o del guardado del registro detienen el clonado; el último registro
  guardado es el punto de reanudación.
- La **cancelación** se atiende entre pasos: se fija el tamaño final del destino, se guarda el
  registro y el resultado es `cancelado` (la tarea termina en `Cancelled` con resultado).
- **Progreso**: fase, pasada, posición, bytes por estado, lecturas, lecturas fallidas y sectores
  recuperados tras un error (`CloneTask::progress`); en `Task::progress`, bytes copiados más
  ilegibles sobre el total.

## Interfaces

- **Rust**: `mr_clone::run(job, origen, destino, registro, observador, opciones)`, `CloneJob`
  (`new`, `parse`, `set_retry_passes`), `CloneLog`, `mapfile`, `ranges`; `mr_api::clone_source`,
  `start_clone_task` (`CloneRequest`, `CloneResult`, `CloneTask`), `read_mapfile`,
  `read_clone_log`.
- **CLI**:

```
memrescue-cli clone <imagen> --to DESTINO [--log F] [--resume] [--retry-passes N] [--reverse]
                    [--block N] [--jump N] [--part-size N] [--threads 1|2] [--mapfile F]
                    [--bad-ranges F] [--bad-fill P] [--skip-fill P] [--json] [ORIGEN]
memrescue-cli clone-map <mapfile> [--sector-size N] [--list TIPOS] [--json]
```

Códigos de salida de `clone`: **0** todo copiado; **3** quedan sectores ilegibles, saltados o sin
intentar; **1** error o cancelación; **2** uso incorrecto.

## Oráculo (workflow `clone-ddrescue.yml`)

En un ejecutor Ubuntu 24.04 desechable con el paquete `gddrescue` (GNU ddrescue y ddrescuelog 1.27);
la lectura de device-mapper es directa (`-d`, `O_DIRECT`) para que la caché de páginas no extienda
los errores a sectores vecinos:

1. `make_source.py` crea un origen determinista de 16 MiB y 360 sectores ilegibles en grupos de 8
   alineados (también al principio y al final), y la tabla de device-mapper equivalente.
2. mr-clone clona en directo, inverso y con saltos (`FaultyDevice` sobre la imagen) y deja además
   un clonado cancelado a mitad.
3. ddrescuelog acepta cada registro y mapfile (`-t`), lista exactamente los ilegibles (`-l-`), no
   lista nada pendiente (`-l?*/`) y no lo da por terminado (`-D`); `compare_images.py` (analizador
   independiente) comprueba datos y rellenos.
4. GNU ddrescue clona el mismo origen por device-mapper con esos sectores en error; su mapfile y el
   de MemRescue tienen los mismos bloques (`ddrescuelog -p`) y los datos copiados coinciden.
5. GNU ddrescue **reanuda el clonado cancelado de MemRescue** usando su registro como mapfile y
   termina con el mismo mapa.
6. Mapfiles de GNU ddrescue con los cinco tipos de bloque (sin recorte, sin raspado, parcial,
   completo) se importan y cada lista de sectores por tipo coincide con `ddrescuelog -l`.

## Limitaciones conocidas

- Orígenes solo de ficheros (imágenes y contenedores); los discos físicos, el bloqueo del origen
  (CL-08) y el clonado a disco (CL-11) quedan para M9 con `mr-io-win` y la escritura segura.
- Sin fase de barrido (`%`) ni crecimiento exponencial del salto: la pasada 2 en sentido contrario
  lee todo lo saltado. No hay detección de zonas lentas.
- La identidad del destino en una reanudación se comprueba por ruta, tipo y tamaño, no por
  contenido: modificar a mano la imagen entre dos ejecuciones sin cambiar su tamaño no se detecta.
- En Windows, una reanudación se rechaza mientras otro programa tenga el origen abierto para
  escribir (no se distingue de un enlace duro al origen) o si el sistema de ficheros del destino no
  aplica los modos de uso compartido.
- La importación de un mapfile de GNU ddrescue es de consulta: no continúa un rescate de GNU
  ddrescue sobre su imagen.
- El mismo disco físico como origen y destino no se detecta (hoy los orígenes son imágenes).
