# INV-11 · Imágenes EWF (E01): formato, alcance y oráculo

Fecha: 2026-12-23 · Issue #97 (hito M9) · Decisión en ADR-041 · Detalle técnico en
[`formatos/ewf.md`](../../formatos/ewf.md).

> Sala limpia (ADR-001): en esta fase **no** se ha ejecutado DMDE ni se ha analizado su binario (ni
> decompilación, ni desensamblado, ni herramientas de ingeniería inversa). Las fuentes son el manual
> público de DMDE, la documentación pública del formato EWF publicada por el proyecto libewf y las
> salidas de las herramientas `ewf-tools` usadas como oráculo en un runner desechable. No se ha leído
> ni copiado código de libewf (LGPL).

Leyenda:

- **OBS** = observado en la documentación pública de DMDE (se indica URL).
- **SPEC** = documentación pública del formato (se indica URL y apartado).
- **ORA** = observado en las imágenes y salidas de `ewf-tools` del corpus (workflow `EWF corpus`).
- **INF** = inferencia propia, razonada a partir de lo anterior.
- **DESC** = desconocido: no se puede afirmar con las fuentes permitidas.

## 1. Fuentes consultadas

| Fuente | URL | Uso |
|---|---|---|
| Manual de DMDE: *Disk / Task Selection* | <https://dmde.com/manual/devices.html> | Alcance de DMDE con imágenes |
| *Expert Witness Compression Format (EWF)*, proyecto libewf (GFDL) | <https://github.com/libyal/libewf/blob/main/documentation/Expert%20Witness%20Compression%20Format%20(EWF).asciidoc> | Estructuras, secciones, nombres de segmento |
| RFC 1950 (zlib) | <https://www.rfc-editor.org/rfc/rfc1950> | Adler-32 y flujo zlib |
| Paquete `ewf-tools` 20140814-1build3 de Ubuntu 24.04 | <https://packages.ubuntu.com/noble/ewf-tools> | Oráculo: `ewfacquire`, `ewfinfo`, `ewfverify`, `ewfexport` |

## 2. Qué hace DMDE

- **OBS**: «Besides standard sector-wise images, VHD / VHDX and VMDK formats are supported (without
  compression / encryption / write support). Professional Edition also supports E01 / Smart images
  (with compression).» Es decir, E01 es una función de la edición profesional (fila IM-06 de
  `PARIDAD_DMDE_PRO.md`).
- **DESC**: cómo trata DMDE los trozos dañados, los segmentos que faltan, `table2`, los hashes
  almacenados o los metadatos del caso; el manual no lo dice. MemRescue no intenta imitarlo: aplica
  sus propias reglas (mapa de validez, ADR-019; estricto y tolerante, ADR-020).

## 3. Lo que establece la documentación del formato

- **SPEC** (*File header*, *Section descriptor*): cabecera de 13 bytes con número de segmento;
  secciones encadenadas con descriptores de 76 bytes protegidos por Adler-32; `next` y `done`
  cierran el segmento.
- **SPEC** (*header2*, *header*): metadatos del caso comprimidos con zlib, UTF-16 o ASCII.
- **SPEC** (*volume*, *disk*, *data*): geometría del medio (trozos, sectores por trozo, bytes por
  sector, sectores) y GUID del conjunto.
- **SPEC** (*sectors*, *table*, *table2*): trozos almacenados; tabla de desplazamientos relativos a una
  base con el bit 31 como indicador de compresión; `table2` es una copia de la tabla.
- **SPEC** (*hash*, *digest*, *error2*): MD5 y SHA-1 del medio; sectores no leídos al adquirir.
- **SPEC** (*Segment file naming*): `.E01`-`.E99`, `.EAA`-`.EZZ` y siguientes.
- **SPEC**: las variantes L01 (pruebas lógicas, `ltree`), EWF2 (Ex01/Lx01) y las disposiciones de
  EnCase 1 y SMART existen pero quedan fuera de #97.

## 4. Observaciones del corpus (ORA)

Corpus del workflow `EWF corpus` (15 imágenes y 8 variantes dañadas, `tests/generators/ewf/`):

1. Con formato EnCase 6 la base de la tabla es el descriptor de `sectors`; con EnCase 2 es 0. El lector
   no depende de ello: usa la base declarada y comprueba que cada trozo cae dentro de `sectors`.
2. Disposición del primer segmento: `header2`, `header2`, `header`, `volume`, `sectors`, `table`,
   `table2`, `data`, `digest`, `hash`, `done`; los segmentos siguientes empiezan con `data`.
3. El último trozo es más corto (resto del medio); sin comprimir lleva también su Adler-32.
4. `ewfverify` acepta segmentos con los nombres intercambiados (los ordena por el número de la
   cabecera). **INF**: un conjunto así se ha renombrado o mezclado; MemRescue lo rechaza
   (`ExternalMismatch`) para que el usuario lo revise.
5. `ewfverify` falla con `table` dañada aunque `table2` esté intacta. **INF**: `table2` existe para
   esto; MemRescue la usa y lo informa como anomalía compensada.
6. `ewfexport -f raw` deja además un fichero `.info` junto al RAW; no forma parte de los datos.
7. `ewfacquire` guarda siempre el MD5 y, con `-d sha1`, también el SHA-1.

## 5. Conclusiones para MemRescue

1. Lector propio de E01 en `mr-image` (sin dependencias nuevas; zlib con `miniz_oxide`), detectado
   por la firma como los demás contenedores.
2. Los trozos que no superan su Adler-32, no se inflan al tamaño exacto o no tienen una entrada de
   tabla válida son ilegibles en el mapa de validez; los sectores de `error2`, también.
3. Los conjuntos se abren solo cuando el usuario los pide (`--split`, como las imágenes divididas);
   orden y enlace comprobados.
4. Los hashes almacenados se verifican bajo petición y nunca sobre relleno.
5. El oráculo (`ewf-tools`, LGPL) se usa solo en runners desechables de GitHub Actions; nunca se
   distribuye ni se incluye en el repositorio.

## 6. Preguntas abiertas

- Mostrar los metadatos del caso y la verificación de hashes en la interfaz (requiere ABI).
- L01 y Ex01/Lx01, si el propietario los prioriza.
