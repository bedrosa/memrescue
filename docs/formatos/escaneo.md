# Escaneo completo (`mr-scan`)

Issue #83 (M6; SC-02, SC-03, SC-04 y SC-05), ADR-032. Implementación propia del diseño de
[INV-03](../investigacion/dmde-fase2/INV-03-escaneo-completo.md) §8 (sala limpia, ADR-001): solo
especificaciones públicas del formato NTFS y las reglas de `mr-fs-ntfs` (ADR-025). La reconstrucción
de un volumen desde lo encontrado (INV-03 §8.9, SC-07 a SC-09) y los clasificadores de otros sistemas
de archivos (SC-06) quedan para issues posteriores.

## Qué hace

Recorre un área del origen (por defecto entero) en **tramos** y busca en cada posición múltiplo de
512 bytes sectores de arranque NTFS, registros `FILE`/`BAAD` e índices `INDX`. Lo encontrado se guarda
en la base de trabajo (SQLite, `mr-store`) compactado en **corridas** y estructuras únicas, por lotes
atómicos con punto de control, de modo que el escaneo se puede pausar, cancelar o interrumpir y
consultar o continuar después. Con lo encontrado calcula **candidatos de volumen** agrupados por
geometría, con enlaces comprobados, indicadores, confianza por reglas y puntuación que solo ordena.

Invariantes (INV-03 §8.1): solo lectura; un sector no fiable nunca es evidencia; memoria acotada e
independiente del tamaño del origen; reanudable sin repetir trabajo confirmado; determinista (mismos
hallazgos y candidatos en lineal y a saltos, con o sin interrupciones); explicable (cada candidato
lleva sus referencias, sus enlaces y los motivos de su confianza).

## Planificador (SC-02)

| Concepto | Valor |
|---|---|
| Tramo | 1 MiB por defecto (`--chunk-kib`), múltiplo del sector y de 512, como mucho 32 MiB; crece solo si el mapa de bits de cobertura superase 16 MiB |
| Modo lineal | Tramos en orden ascendente |
| Modo a saltos (por defecto) | Índice de la secuencia con sus `⌈log2 n⌉` bits invertidos (van der Corput), descartando los tramos `≥ n`: cada prefijo cubre el área de forma uniforme y la secuencia completa visita cada tramo una vez |
| Expansión local (a saltos) | Si un registro `FILE` válido toca el borde de un tramo se encolan los vecinos; la cola (≤ 4096, orden por posición) va antes que la secuencia |
| Lectura | Tramo + solape de 64 KiB (para completar estructuras que empiezan en el tramo) con la lectura tolerante (`FillAndContinue`, reintentos configurables). Un tramo entero disperso (`allocation`) se da por cubierto sin leer |
| Cobertura | Mapa de bits de tramos en memoria; en la base, la posición de la secuencia (punto de control) más los tramos cubiertos por expansión |

## Clasificador NTFS (SC-05)

| Estructura | Firma | Validación (reglas de `mr-fs-ntfs`, sin relajarlas) | Se guarda |
|---|---|---|---|
| Arranque | `NTFS    ` en 3 | `parse_boot` | Posición, sector, clúster, total, LCN de `$MFT` y `$MFTMirr`, tamaños de registro e índice, número de serie |
| Registro | `FILE`/`BAAD` en 0 | Tamaño asignado (0x1C) potencia de dos entre 512 y 65536, número propio (NTFS 3.1, USA en 0x30 o después), `FileRecord::parse` (fixups sin tolerancia) | Válido: en la corrida de su anclaje; dañado (fixups, `BAAD`, cabecera): en una corrida `file_bad`. Los números 0 a 15 además uno a uno con la primera extensión de su `$DATA` no residente sin nombre (VCN, tamaños y runs) |
| Índice | `INDX` en 0 | Tamaño `(USA − 1) × 512` válido, `parse_block` con su VCN y tamaño asignado del nodo coherente | Posición, tamaño, VCN, dueño (padre citado por la primera entrada con nombre) y entradas |

Un hallazgo cuya ventana contiene un sector `Unreadable` o `Skipped` no se emite: si la firma está en
un sector fiable se cuenta como «no verificable»; si la propia firma está en un sector no fiable es
relleno y se ignora. Los sectores no fiables propios de cada tramo se guardan como tramos `(lba,
sectores, estado)` (como mucho 100 000 filas; los recuentos exactos van aparte). Nunca se guardan
bytes del origen.

## Corridas (INV-03 §8.5)

Clave `(clase, tamaño de registro, anclaje = posición − número × tamaño)`; en un tramo contiguo de la
MFT el anclaje es constante. Dos registros o corridas con la misma clave se funden si entre sus
números quedan como mucho 16 huecos. Cada corrida guarda primer y último número, recuentos (válidos, en
uso, directorios) y rango de LSN; la fusión es asociativa y conmutativa, así que las corridas finales
no dependen del orden de los tramos. Una MFT contigua de un millón de registros es una fila.

## Base de escaneo (SC-03, `mr-store` esquema v2)

El escaneo es un trabajo `full_scan` de `mr-store` (progreso en tramos). La migración a la versión 2
añade, todas con `job_id` y borrado en cascada:

| Tabla | Contenido |
|---|---|
| `scan_area` | Área, tramo, modo, familias, reintentos, lote, límites, huella del origen (ruta, tamaño, sector) y contadores confirmados |
| `scan_coverage` | Tramos cubiertos por expansión, fusionados |
| `scan_queue` | Cola de expansión del último punto de control |
| `scan_unreliable` | Tramos de sectores ilegibles o saltados |
| `scan_runs` | Corridas `file` y `file_bad` |
| `scan_boots`, `scan_mft_meta`, `scan_indx` | Estructuras únicas: arranques, registros 0 a 15, nodos `INDX` |
| `scan_candidates`, `scan_links` | Candidatos calculados (derivados: se recalculan cuando se pide) y sus enlaces por clase |

Cada lote (32 tramos por defecto) se confirma en **una** transacción con su punto de control
(`checkpoint_in`: posición de la secuencia y tramos cubiertos). Tras un cierre abrupto el trabajo queda
`interrupted` al abrir la base (ADR-016) y continuar repite como mucho el lote en curso. Pausa y
cancelación se atienden antes de cada lectura: se confirma el lote y el trabajo pasa a `paused` (se
continúa con `--resume`) o `cancelled` (definitivo); en los dos casos los candidatos se calculan con lo
cubierto. Continuar exige un origen con el mismo tamaño y sector (si no, error y los resultados siguen
legibles con `scan-results`) y usa las opciones guardadas.

Límites de filas: 10 millones de corridas y un millón de estructuras únicas; al alcanzarlos se deja de
añadir filas nuevas y el escaneo lo indica (`limit_reached`).

## Candidatos (SC-04)

**Hipótesis** `(inicio, clúster c, tamaño de registro rs)`, agrupadas sin tolerancia:

- arranque en `p`: principal `inicio = p`; copia `inicio = p − total × S` y la variante
  `p − (total + 1) × S`;
- registro 0 de `$MFT` en el anclaje `a` cuyo `$DATA` empieza en el VCN 0 del LCN `l0` con
  `asignado / (último VCN + 1)` exacto y potencia de dos entre 512 B y 2 MiB: ese es `c` e
  `inicio = a − l0 × c`.

**Atribución.** Los fragmentos de la MFT salen de los runs del registro 0 del candidato (o, sin él,
del LCN de `$MFT` del arranque, con longitud desconocida); el fragmento `i` espera el anclaje
`inicio + (LCN_i − VCN_i) × c` y los números que caben en él. Las corridas con ese anclaje son
propias; las de otro anclaje cuyos registros caen dentro de la extensión esperada son enlaces de
posición incorrectos.

**Enlaces comprobados** (lecturas tolerantes, deterministas; un sector no fiable deja el enlace sin
comprobar):

| Clase | Correcto |
|---|---|
| `position` | El registro en la posición del número `n` dice ser el `n` (todos los propios frente a los ajenos dentro de la MFT esperada) |
| `parent` | El `$FILE_NAME` de un registro base en uso cita un directorio en uso con la misma secuencia (muestreo por paso fijo, como mucho `--max-links`, 4096 por defecto) |
| `index` | Un `INDX` dentro del candidato está donde dicen los runs de `$INDEX_ALLOCATION` `$I30` de su directorio (como mucho `--max-links`) |

**Indicadores** (`+ x ? o -` como la búsqueda exprés; `?` = sector no fiable o aún sin escanear,
distinto de `x`): `P` arranque principal, `C` copia, `M` MFT en su posición, `m` `$MFTMirr` (registros
0 a 3) en su posición, `R` raíz (registro 5, directorio en uso), `G` geometría deducida sin arranque.

**Referencias** independientes: `boot` (P o C), `record0` (registro 0 en su posición), `mirror` (m).

**Columnas**: enlaces correctos/comprobados, coherencia (porcentaje), ocupado mínimo (bytes de los
registros propios), cobertura (fracción del rango del candidato ya escaneada; lo que cae fuera del área
no está escaneado), registros propios y dañados, tamaño (del arranque, `(total + 1) × S`; sin arranque,
estimado por `$Bitmap` o por lo atribuido, marcado `~`).

**Confianza** (umbrales provisionales, ADR-032):

- `Valid`: al menos 64 enlaces comprobados, coherencia ≥ 95 % y principal más copia o dos referencias
  de distinta clase.
- No presentado: una sola referencia sin enlaces correctos, sin registros propios y una sola
  referencia, coherencia < 50 %, o una sola referencia cuyas corridas ya explica un candidato mejor con
  dos o más referencias (p. ej. la hipótesis que sale de la copia del registro 0 en `$MFTMirr`).
- `Suspicious` con motivos: `geometry_without_boot`, `single_reference`, `few_links`, `low_coherence`,
  `partial_coverage`, `unreliable_metadata` (`M` o `m` no verificables, o `P` no verificable sin
  copia), `serial_conflict`, `version` (mismo número de serie que otro candidato mejor, otra
  geometría) y `overlaps_valid` (solapa con un candidato válido de otra identidad).

**Orden**: confianza, puntuación (`10 000 × bits(enlaces correctos) + 100 × bits(ocupado / 512) +
10 × indicadores `+`) y, a igualdad, inicio. La puntuación nunca decide la confianza.

## Memoria

Búfer de tramo + 64 KiB, mapa de bits de cobertura (≤ 16 MiB), cola de expansión (≤ 4096), corridas
abiertas del lote (≤ 4096; al superarlas se confirma antes), caché de 4096 registros en la
verificación y una consulta por grupo de hipótesis (≤ 4096 grupos). Nada crece con el tamaño del
origen salvo el mapa de bits, acotado.

## Interfaces

- `mr-api`: `scan` (síncrona), `start_scan_task` (`ScanTask`: progreso, `pause`, `cancel`, `wait`),
  `scan_summary` (lo guardado, sin el origen) y `scan_recompute` (candidatos de nuevo con lo
  confirmado). Los errores de `mr_scan` se convierten a `Store`, `Io` o `InvalidArgument`.
- CLI: `scan <imagen> --db F [--resume N] [--mode jump|linear] [--chunk-kib N] [--pause-after N]
  [--max-links N] [ORIGEN] [--json]` y `scan-results <trabajo.mrdb> [--job N] [--json]`. Código de
  salida 3 si hay sectores no fiables en el área.

## Limitaciones conocidas

- Solo NTFS; los arranques de FAT y exFAT de la búsqueda exprés todavía no se buscan en el escaneo.
- Sin registro 0 en su posición y sin ningún arranque no se propone geometría (la deducción de `c` por
  corridas e `INDX` de INV-03 §8.7 queda pendiente); tampoco se usa el método de dos fragmentos de la
  MFT cuando el tamaño asignado del registro 0 no permite deducir `c`.
- Los volúmenes de la búsqueda exprés no se cargan como estructuras de partida ni se fusionan con los
  candidatos; los candidatos no se recalculan periódicamente durante el escaneo (sí al pausar, cancelar,
  terminar o a petición).
- Continuar con otras opciones (otro tramo, modo o área) no está admitido: se usan las guardadas.
- «Guardar como» y exportación JSON del registro de escaneo: la base de trabajo es el registro; la CLI
  da JSON de los resultados.
- La memoria máxima no se mide en pruebas (el asignador que cuenta solo puede vivir en `mr-ffi`).
