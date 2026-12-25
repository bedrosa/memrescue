# Roadmap de MemRescue

Organizado en **hitos** (orden de construcción) y **módulos**. Cada hito termina con pruebas que
mueven filas de `PARIDAD_DMDE_PRO.md` a "Probado". Las tareas de investigación (INV) se ejecutan
**una a una**, justo antes del hito que las necesita, con consultas acotadas.

Seguimiento operativo: GitHub Issues, con un milestone por hito (M1 a M12). Este documento describe los
hitos; `PROGRESO.md` recoge los resultados verificados y `PARIDAD_DMDE_PRO.md` la paridad (ver
`CONTRIBUTING.md`).

## Prioridades del propietario y cómo se reflejan

| Prioridad indicada | Dónde se aborda | Nota de dependencia |
|---|---|---|
| 1. Motor de recuperación | M4 (NTFS) y se amplía en M6–M8 | Necesita E/S, imágenes y al menos un FS (M1–M3) |
| 2. RAW | M7 | Necesita escaneo (M6) |
| 3. RAID y paridad | M5 | Solo necesita la capa de bloques (M1) |
| 4. FS distintos de NTFS | M8 | Necesita VFS (M4) |
| 5. Escaneo y particiones perdidas | M2 (exprés) y M6 (completo) | |
| 6. Errores de lectura | M1 (simulado) y M9 (dispositivos reales) | |
| 7. Clonado avanzado | M9 | |
| 8. Herramientas profesionales | M10–M11 | |

El orden de construcción respeta las dependencias técnicas; las prioridades se usan para ordenar
dentro de cada hito y para no retrasar la investigación de los temas 1–3.

---

## M0 · Fundaciones (sin funcionalidad de usuario): **TERMINADO 2026-10-17**

Resultado en `PROGRESO.md` (etapa 3). Pendiente heredado: oráculo de terceros para el corpus (WSL/VM).

- ~~Confirmar ADR-003/004/005/007/008/010.~~ Hecho (WPF en lugar de WinUI 3; ADR-007 sigue propuesta para M9).
- Repositorio git, workspace Rust, solución .NET, CI local (build + tests + clippy + fmt).
- `mr-common`: tipos LBA/rangos, `Confidence`, errores, hashes (CRC-32, MD5, SHA-1, SHA-256 vía crates auditados).
- **Generadores de imágenes sintéticas** y manifiesto del corpus (ver `PRUEBAS.md`).
- Esqueleto de `mr-api` (tareas, progreso, cancelación) y `memrescue-cli`.
- **Salida**: build reproducible; primeras imágenes del corpus con hashes.

## M1 · Capa de bloques e imágenes (solo lectura): **TERMINADO 2026-10-18**

Cerrado por el propietario tras la validación de cierre (`PROGRESO.md`, etapa 7). Las variantes adicionales
de contenedor pasan a M1.5 y no bloquean M2 a M4.

Hecho en la iteración 1 (detalle en `PROGRESO.md`, etapa 4):
- ✔ Revisión técnica previa con 25 correcciones y pruebas de regresión (`REVISION_TECNICA_M1.md`).
- ✔ `ImageFile` endurecido (política de rutas), tamaños de sector 512/1024/2048/4096, `read_sectors` estricto,
  límite de 64 MiB por petición.
- ✔ Lector tolerante (`resilient`): bloques → sector a sector, reintentos, relleno, informe de rangos,
  progreso y cancelación; `FaultyDevice` (simulador de sectores permanentes e intermitentes).
- ✔ Detección de contenedores (VHD, VHDX, VMDK, EWF, QCOW, VDI, DMG) como punto de extensión.
- ✔ ABI 2, CLI (`probe`, `sectors`, `verify`), interfaz WPF: visor de sectores, navegación, comprobación de legibilidad.

Hecho en la iteración 2 (detalle en `PROGRESO.md`, etapa 5):
- ✔ qemu-img 11.1.2 portable con procedencia verificada (firmas MSYS2) como referencia independiente,
  fuera de Git y del producto (`HERRAMIENTAS_TERCEROS.md`).
- ✔ VHD fijo y dinámico, VHDX fijo y dinámico, VMDK monolithicSparse (`mr-image`), probados byte a byte
  contra qemu-img; diferenciales, padres y extensiones externas → `ExternalReference` (nunca se abren).
- ✔ Mapa de validez por sector (leído / recuperado / ilegible / saltado / disperso) en todo el motor, la
  ABI 3, la CLI y el visor; el relleno nunca se presenta como dato.
- ✔ Salto sobre sectores malos y lectura hacia atrás (IO-07), relleno distinto para saltados (IO-08).
- ✔ Rango de sectores como dispositivo (`RangeView`), imágenes divididas (IM-02, lectura), adaptador de
  tamaño de sector para contenedores.
- ✔ Prueba automática de la interfaz (UI Automation, 9 pruebas), barra de posición para imágenes grandes.

Completado en M1 por issues:
- ✔ `NullDevice` (ceros, asignación dispersa) y `PatternDevice` (patrón constante).
- ✔ Omitir errores por código y modo «ignorar todo» (IO-09): sin reintentos para los códigos elegidos, sectores siempre `Unreadable`.
- ✔ Tablas de asignación parcialmente dañadas en VHD/VHDX/VMDK (issue #4, ADR-020): modo estricto por
  defecto y modo tolerante solo por activación explícita (API, ABI `MR_OPEN_TOLERANT`, CLI `--tolerant`,
  confirmación y aviso en la interfaz); los bloques descartados se entregan como ilegibles.
- ✔ Patrones de relleno configurables desde la interfaz (preferencias por usuario) y colores por estado
  dentro del volcado (issue #7, ADR-021): `mr_source_read_mapped_ex` sin cambiar la ABI 3, CLI
  `sectors --bad-fill/--skip-fill`, leyenda y estados por sector accesibles.

- ✔ Revisión de robustez de cierre: memoria acotada al validar tablas de asignación (#38), metadatos de
  asignación ilegibles tratados como datos en lugar de abortar (#39), endurecimiento y pruebas de corrupción
  (#40).

- **Paridad objetivo**: IM-01, IM-02, IM-03, IM-04, IM-05, IO-06…IO-09 (simulados).

## M1.5 · Variantes adicionales de contenedores: **TERMINADO 2026-10-25**

Milestone propio para no retrasar particiones y sistemas de archivos. Exigen abrir otros ficheros con
confirmación explícita del usuario o descomprimir; hoy se rechazan con errores tipados
(`ExternalReference`, `UnsupportedFeature`).
- ✔ VHD/VHDX diferenciales con selección explícita del padre (#8): indicaciones sin abrir el padre,
  cadena elegida y confirmada por el usuario (`ApprovedFiles` con papeles `parent:N`, ADR-018 addendum), vínculo, ciclos y
  profundidad validados, lectura por sector a través de la cadena; API, FFI, CLI (`--parent`) e
  interfaz (`formatos/vhdx.md`).
- ✔ VMDK streamOptimized (#9): granos comprimidos con marcadores, GD en la cabecera o en el pie,
  descompresión acotada y granos dañados como ilegibles (`formatos/vmdk.md`, ADR-017, addendum).
- ✔ Reproducción en memoria del registro pendiente de VHDX (#10): validación de entradas y descriptores,
  secuencia activa, superposición sin escribir el fichero, contrastada con qemu-img (`formatos/vhdx.md`).
- ✔ VMDK multiextensión y flat con confirmación explícita (#11): descriptor separado listado sin abrir
  nada, cada extensión aprobada por el usuario (`ApprovedFiles`), nombres con ruta rechazados, NOACCESS
  ilegible y ZERO disperso, contrastado con qemu-img (`formatos/vmdk.md`, ADR-018, addendum).

## M2 · Particiones: **TERMINADO 2026-10-18** (plan técnico en `PLAN_M2.md`)

Cerrado por el propietario (`PROGRESO.md`, etapa 8). APM y la copia del particionado pasan a M2.5.

- INV-05 (acotada) → MBR/EBR, GPT con copia y tolerancias, APM.
  - **MBR/EBR: hecho (#12)**: parser con confianza y anomalías tipadas, API, ABI 3 ampliada, CLI
    `partitions` / `--partition N` y pestaña «Particiones» en la interfaz (ADR-022).
  - **GPT con copia y tolerancias: hecho (#13)** e **integrado (#12)**: particiones GPT, copia de respaldo
    en uso y desplazamiento en API, ABI, CLI (`--apply-shift`) e interfaz (ADR-022, adenda).
  - APM: #17, hecho en M2.5.
- **Búsqueda exprés de particiones perdidas: hecha (#15)**: candidatos por niveles con presupuesto
  acotado, NTFS/FAT/exFAT con sus copias, tablas encontradas, hipótesis de desplazamiento, API, ABI 3
  ampliada, CLI `find-partitions` / `--found N` y acción en la pestaña «Particiones» (ADR-023).
- **Indicadores de estructuras: hechos (#15)**: E, P, C, S, U, A con estado «no verificable»
  (`formatos/busqueda-particiones.md`).
- **Paridad objetivo**: PT-01…PT-06, PT-10 (lectura/guardar).

## M2.5 · Funciones adicionales de particiones: **TERMINADO 2026-10-24**

Milestone propio para no retrasar NTFS y la recuperación.
- **Apple Partition Map: hecho (#17, PT-04)**: lector `mr-part::apm` con DDM, entradas, límites y anomalías
  tipadas, esquema `Apm` en API, ABI 3 ampliada (`MR_SCHEME_APM`, `MR_ORIGIN_APM`, códigos 400-414), CLI e
  interfaz; corpus con 3 imágenes APM (`formatos/apm.md`).
- **Guardar y cargar una copia del particionado en formato propio: hecho (#18, PT-10)**: formato
  versionado `memrescue-partition-backup` (`formatos/copia-particionado.md`) con el particionado
  interpretado y los bytes de los sectores de tabla, ida y vuelta sin pérdidas con todo el corpus,
  validación estricta y comparación con un origen de solo lectura; API y CLI (`partitions
  --save-backup`, `partition-backup-check`). Restaurar en disco llega con M12; FFI e interfaz pendientes.

## M3 · NTFS lectura: **TERMINADO 2026-10-25**

Validación de cierre en `PROGRESO.md`, etapa 9: primera recuperación real verificada (ficheros borrados de
`ntfs_deleted` recuperados con la CLI Release con el SHA-256 del manifiesto e imagen intacta).

- Corpus NTFS (#19) generado en un runner Linux desechable de GitHub Actions con mkntfs y ntfs-3g y
  validado con The Sleuth Kit como oráculo independiente (decisión del propietario, 2026-10-18).

- `mr-fs-ntfs`: boot, MFT, fixups, atributos, runs, índices, LZNT1, sparse, ADS, $LogFile (lectura).
  - **Hecho (#20, ADR-025)**: arranque (estricto, con copia del último sector), localización de
    `$MFT`, registros FILE con fixups, cabeceras de atributo, lectura y enumeración de registros con
    estado, `$MFTMirr`; `mr_api::ntfs_open` y CLI `ntfs-info`; pruebas contra el corpus NTFS en la CI
    (job `ntfs`). FFI e interfaz: con el árbol (#22, hecho).
  - **Hecho (#21, ADR-026)**: atributos tipados, `$ATTRIBUTE_LIST` (también de `$MFT`), runs de
    cualquier atributo, flujos residentes, no residentes, dispersos, con tamaño inicializado menor y
    comprimidos LZNT1 (oráculo de Windows), ADS; lectura con estado por tramo; `mr_api::ntfs_file`,
    `ntfs_read_stream`, `ntfs_copy_stream`; CLI `ntfs-stat` y `ntfs-cat`; SHA-256 de 439 flujos del
    corpus. FFI e interfaz: con el árbol (#22, hecho).
  - **Hecho (#22, ADR-028)**: índices `$I30` (raíz e `INDX` con fixups, VCN, límites, `$BITMAP`,
    ciclos; nodos dañados tipados que no bloquean el resto), directorios contrastados con la MFT
    (entradas reutilizadas o libres nunca como vivas), nombres DOS, enlaces duros, Unicode,
    `$UpCase`, rutas y huérfanos; `mr_api::ntfs_list_dir`/`ntfs_resolve`/`ntfs_path_of`/árbol como
    tarea; FFI (`mr_ntfs_*`), C# (`NtfsVolume`), CLI `ntfs-ls` y `ntfs-cat RUTA`; interfaz: pestaña
    «Sistema de archivos» con árbol, lista, visor y «Guardar como…».
  - **Hecho (#23, ADR-027 y su adenda)**: ficheros borrados (registros MFT no en uso, entradas `INDX`
    residuales del espacio libre de los nodos, de los nodos libres, de los índices de directorios
    borrados y caducadas) combinados en una entrada por fichero, con recuperabilidad conservadora
    por clúster y recuperación con el tramo `possibly_overwritten`; API, FFI, C#, CLI
    `ntfs-deleted`/`ntfs-recover` e interfaz («Mostrar borrados», «Recuperar…»).
- Ficheros borrados (registros MFT no en uso, entradas INDX residuales): **hecho (#23)**.
- **Paridad objetivo**: FS-01…FS-04.

## M4 · VFS + motor de recuperación v1  *(prioridad 1)*

- INV-01 → `mr-vfs` (árbol, estados, carpetas sintéticas) y `mr-recover` (copiado, filtros,
  categorías, conflictos, errores, rutas largas, división, fechas).
  - `mr-vfs` (#25, ADR-029, `formatos/vfs.md`): **hecho** para NTFS. Árbol unificado de vivos,
    borrados (bajo su padre con la misma secuencia), huérfanos (`[Huérfanos]`,
    `[Borrados sin carpeta]`, `[Registro N]`) y metadatos (`[Metadatos]`), con categoría, origen del
    nombre, estado de los datos (`integro` ... `cifrado`), nombres UTF-16 sin pérdida, orden
    determinista, límites tipados y filtros; tarea cancelable en `mr-api`, ABI (`mr_vfs_*`), C#
    (`VirtualFileSystem`) y CLI `vfs-ls`. Pendiente: uso en la interfaz (panel de recuperación de
    #26) y flujos alternativos por nodo. Las entradas `INDX` residuales de #23 ya entran en el
    árbol (nombre `residual`, indicador `from_index`).
  - `mr-recover` (#26, adenda de ADR-029, `formatos/recuperacion.md`): **hecho** para NTFS. Selección
    y filtro del árbol virtual a un destino validado (nunca el origen, sus segmentos o ficheros
    externos ni un dispositivo), política por estado (`parcial` con relleno y `.mrbad`, `sobrescrito`
    omitido salvo opción, bytes reasignados como relleno salvo opción), nombres válidos en Windows con
    el original en el diario, rutas largas, conflictos con ` (2)`/` (borrado)`, omitir si es idéntico
    (reanudar) y sustitución confirmada, flujos alternativos como flujos o ficheros hermanos, división
    para FAT32, fechas y solo lectura, cancelación, memoria acotada y diario JSON Lines
    (`formatos/diario-recuperacion.md`); tarea en `mr-api`, ABI (`mr_recover_*`), C# (`RecoverTask`),
    CLI `recover` y pestaña «Recuperación» de la interfaz. Pendiente: exportación EFS en bruto (FS-05)
    y el mismo disco físico (M9).
- `mr-report` (#27, ADR-030, `formatos/informes.md`): **hecho**. Informes derivados del diario (leído como
  entrada no confiable): informe TXT, lista de texto, CSV, HTML autónomo, lista de sectores por extensiones
  en disco, tramos no fiables, índice por LBA, mapa de ddrescue y búsqueda inversa por LBA; hashes
  CRC-32/MD5/SHA-1/SHA-256 siempre separados por ámbito (el hash sobre relleno nunca figura como de
  contenido); `mr-api`, ABI (`mr_report_*`) y CLI (`report`, `recover --report-dir`). Pendiente: envoltorio
  C# y pestaña de la interfaz, filtro de la lista de sectores por rango de LBA.
- CLI: `recover` de extremo a extremo sobre imágenes NTFS (**hecho**, #26).
- **Paridad objetivo**: RC-01…RC-13, FS-05 (lectura raw EFS).

## M5 · RAID virtual  *(prioridad 3)*

- INV-03b → RAID 0/1/4/5 (4 rotaciones + delay)/6, rotación personalizada, JBOD, NULL, offsets.
- Reconstrucción de paridad XOR (RAID 4/5) y P+Q (RAID 6) en lectura.
- Cálculo automático de parámetros (diseño propio, estadístico).
- `mr-raid` (#82, ADR-031, `formatos/raid.md`): **hecho** en lectura. RAID 0/1/4/5/6, JBOD, rotación
  personalizada y delay (interpretación I2) por tabla de rotación compilada, offset y tamaño por miembro,
  miembros NULL y truncados como borrados (nunca ceros), reconstrucción en lectura (P y P+Q, hasta dos
  borrados por fila en RAID 6), verificación de paridad como diagnóstico, configuración TOML validada,
  tareas en `mr-api` y orden `raid` de la CLI; oráculo md con 50 arrays de mdadm en un workflow propio.
  Pendiente: cálculo automático (RD-09), metadatos md/DDF, read-ahead, FFI e interfaz, y `--raid` como
  origen de las demás órdenes.
- **Paridad objetivo**: RD-01…RD-10.

## M6 · Escaneo completo y reconstrucción

- INV-03 → `mr-scan` (a saltos, persistencia SQLite, pausa/reanudación), escáner NTFS
  (FILE/INDX), candidatos de volumen con calidad, versiones, grupos de fragmentos.
- Modos de reconstrucción y Más/Menos; opciones NTFS avanzadas.
- `mr-scan` (#83, ADR-032, `formatos/escaneo.md`): **hecho** para NTFS. Planificador lineal o a saltos con
  expansión local, clasificador de arranques, registros FILE e INDX que nunca interpreta sectores no
  fiables, corridas por anclaje, base de escaneo persistente en `mr-store` v2 con pausa, cancelación y
  continuación tras cierre abrupto, candidatos de volumen con enlaces, indicadores `P C M m R G`, confianza
  por reglas y versiones; tarea en `mr-api` y CLI `scan`/`scan-results`. Pendiente: reconstrucción desde lo
  encontrado (SC-07 a SC-09), clasificadores de otros FS (SC-06), geometría sin arranque ni registro 0,
  fusión con la búsqueda exprés, ABI e interfaz.
- **Paridad objetivo**: SC-01…SC-11.

## M7 · RAW por firmas  *(prioridad 2)*

- INV-02 → biblioteca de firmas propia, matcher (comodines, máscaras, offsets), EOF, límites,
  calculadores de tamaño por formato, filtrado con mapa de clusters, asistente de firmas.
- Investigación propia sobre recuperación de fragmentados (RW-08, mejora opcional).
- Primera entrega (#84, ADR-033, `formatos/raw.md`): **hecha** (`mr-raw`). Sintaxis de firmas con errores
  por línea y columna, matcher con comodines, máscaras y offset variable, firmas de fin y límites de tamaño,
  calculadores para JPEG, PNG, GIF, PDF, ZIP/OOXML/ODF, OLE2, MP4/MOV y RIFF con fin verificado, tamaño
  estimado o sin fin; barrido por byte, sector o clúster que respeta el mapa de validez, con progreso y
  cancelación; tarea `mr-api` y CLI `raw-scan` con exportación segura; corpus sintético con el manifiesto del
  generador como oráculo. Pendiente: integración en el escaneo completo y persistencia (RW-01), filtrado con
  mapa de clústeres (RW-05), asistente de firmas (RW-06), contenedores, más calculadores, FFI e interfaz.
- **Paridad objetivo**: RW-01…RW-07, SC-12.

## M8 · Otros sistemas de archivos  *(prioridad 4)*

Orden propuesto por uso real y disponibilidad de especificación:
FAT → exFAT → Ext2/3/4 → HFS+ → APFS → Btrfs → ReFS → ISO9660.
Cada FS: lector + escáner de fragmentos + reconstrucción (INV-04 por FS, una cada vez).
- **Paridad objetivo**: FS-07…FS-15, SC-06, SC-10.

## M9 · Dispositivos reales y clonado  *(prioridades 6 y 7)*

- `mr-io-win`: enumeración, solo lectura, IOCTLs, SCSI/ATA pass-through, SMART/NVMe, bloqueo.
  Pruebas en VM con discos virtuales antes de cualquier disco físico.
- INV-06 → política de errores en hardware real.
- `mr-clone`: copia de sectores, inversa, doble hilo, log/reanudar, reintentos, mapfile ddrescue,
  división, exportación de rangos. Destino: solo ficheros de imagen.
- E01 (IM-06).
- **Paridad objetivo**: IO-01…IO-14, CL-01…CL-09.

## M10 · Interfaz completa

- Ventanas: selector, particiones, principal (árbol/panel/editor), escaneo, reconstrucción,
  recuperación, RAID, clonado, informes, ajustes; tema oscuro; ES/EN.
- INV-12 → revisión de la organización de menús y paneles de DMDE con el manual completo.
- Idiomas y temas (#99, ADR-043, `formatos/interfaz-idiomas-temas.md`): **hecho**. Interfaz en español
  (idioma neutro) e inglés con recursos `.resx` y cambio en caliente; temas claro y oscuro propios que siguen
  a Windows por defecto y respetan el contraste alto; preferencias `language`, `theme` y `show_hints`; pistas
  breves en cada pestaña. Pruebas de claves iguales en ambos idiomas, sin textos escritos a mano, contraste
  WCAG de los colores de estado y carga de todas las ventanas en 2 idiomas × 2 temas. Pendiente: los textos
  que devuelve el motor siguen en español.
- **Paridad objetivo**: UX-01…UX-09.

## M11 · Editor hex y herramientas profesionales  *(prioridad 8)*

- `mr-hex`: vistas, plantillas integradas y lenguaje propio de plantillas, navegación, búsqueda,
  `mr-changes` (deshacer, rollback, aplicar solo sobre imágenes).
- INV-07 → script de manejo de E/S (IO-11).
- Mapa de clusters y su informe.
- `mr-changes` (#101, ADR-045, `formatos/cambios.md`): **hecho en el núcleo**. Capa de cambios diferidos
  que nunca escribe en el origen: lectura combinada exacta con el mapa de validez conservado (un sector
  sobrescrito entero es dato modificado; una escritura parcial sobre uno ilegible sigue siendo no fiable),
  deshacer/rehacer, puntos de restauración, comparación, memoria acotada con desbordamiento solo a una
  carpeta validada, fichero `MRCHANGE` v1 con CRC-32 y SHA-256 y exportación a una imagen nueva. Modo
  global de solo lectura activado por defecto; `mr-api` y CLI `changes`. Pendiente: ABI e interfaz;
  aplicar los cambios en el origen queda para M12.
- **Paridad objetivo**: HX-01…HX-07, IO-11, SC-12.

## M12 · Escritura segura (último)

- Activar escritura sobre dispositivos físicos tras auditoría: edición de particiones, editor,
  rellenar sectores, clonado a disco, herramientas NTFS (NT-01).
- **Paridad objetivo**: PT-07…PT-09, CL-10, CL-11, NT-01, RD-07 (escritura).

---

## Investigaciones adicionales necesarias

Cada INV: alcance cerrado, fuentes en este orden: (1) especificación pública, (2) manual oficial,
(3) REA sobre `dmde.exe` con consultas acotadas a funciones concretas. Resultado: un documento
`docs/investigacion/dmde-faseN/INV-xx-*.md` con OBSERVADO/INFERIDO y evidencias.

| ID | Tema | Origen | Antes de | Pregunta concreta | Punto de partida |
|---|---|---|---|---|---|
| INV-01 | Motor de recuperación | Área pendiente "arranque/recuperación" | M4 | **Hecha** (2026-10-18, solo fuentes públicas): `investigacion/dmde-fase2/INV-01-motor-de-recuperacion.md`, con propuesta propia de `mr-vfs`, `mr-recover` y `mr-report` y preguntas abiertas | Cadenas 0x833310–0x83fce8 (F1-08) |
| INV-02 | Algoritmos RAW | Área "RAID/RAW" | M7 | **Hecha** (2026-10-24, solo fuentes públicas): `investigacion/dmde-fase2/INV-02-busqueda-raw.md`, con propuesta propia de `mr-raw` (sintaxis de firmas, granularidad, tamaño por formato) y preguntas abiertas | Tabla 0x6d2167…, claves 0x6d9534 |
| INV-03 | Puntuación de volúmenes candidatos | Pendiente NTFS | M6 | **Hecha** (2026-10-24, solo fuentes públicas): `investigacion/dmde-fase2/INV-03-escaneo-completo.md`, con propuesta propia de `mr-scan` (corridas, base de escaneo, geometría y puntuación por enlaces) y preguntas abiertas | `FUN_006a6d80`, `FUN_006a89b0`, `FUN_006a8c50` |
| INV-03b | RAID: mapeo, delay, cálculo automático | Área "RAID/RAW" | M5 | **Hecha** (2026-10-24, solo fuentes públicas): `investigacion/dmde-fase2/INV-03b-raid.md`, con fórmulas de md y DDF, interpretación del delay, propuesta propia de `mr-raid` y de la detección, plan de corpus con md como oráculo y preguntas abiertas | Cadenas 0x6c1d64, 0x677594 (no consultadas); manual RAID |
| INV-04 | FS no NTFS (uno por sesión) | Área "otros FS" | M8 | Validadores y escáneres de FAT, exFAT, HFS+, ReFS, Btrfs | Rangos del doc F1-03 |
| INV-05 | MBR/EBR y búsqueda exprés de particiones | Área "otros FS" | M2 | **Hecha** (2026-10-17): `investigacion/dmde-fase2/INV-05-…md`. Bucle de candidatos: INV-05b (2026-10-18, `investigacion/dmde-fase2/INV-05b-…md`, propuesta propia) | 0x608b00–0x613300 |
| INV-06 | Bucle de lectura con errores, CDB SCSI/ATA | Área "E/S" | M9 | Secuencia de reintentos/saltos/retroceso; opcodes | 0x4d6b00, 0x4d7730, 0x4d7f20, 0x4d9870 |
| INV-07 | Script de manejo de E/S | Área "arranque/scripts" | M11 | Gramática y semántica | `deviohsc.txt`, 0x4c3e80 |
| INV-08 | Escritura NTFS sin driver | Nueva | M12 | Qué estructuras actualiza al crear/borrar | Mensajes 1780–1823 |
| INV-09 | Vistas de estructura del editor | Nueva | M11 | Lista completa de vistas integradas | 0x7566f0–0x765400, manual Mode |
| INV-10 | Formato APFS/ReFS: disponibilidad de imágenes de prueba | Nueva | M8 | ¿Cómo generar imágenes APFS y ReFS reproducibles en este entorno? | - |
| INV-11 | E01 | Nueva | M9 | Especificación EWF y herramientas libres para generar corpus | Documentación libewf |
| INV-12 | Organización completa de la UI | Nueva | M10 | Submenús Windows/Editor/Mode/Edit, columnas de listas, disposición | Páginas del manual aún no consultadas |
