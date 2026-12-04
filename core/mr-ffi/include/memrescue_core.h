/*
 * memrescue_core.h: Interfaz C del motor de MemRescue. ABI versión 3.
 *
 * Reglas (ver docs/API_FFI.md):
 *  - Todas las funciones devuelven un mr_status (int32_t); 0 = MR_OK.
 *  - Cadenas de entrada: UTF-8 con puntero + longitud en bytes (no requieren terminador),
 *    longitud máxima MR_MAX_STRING_BYTES.
 *  - Cadenas de salida: el llamador aporta (buf, cap); el motor escribe UTF-8 terminado en 0
 *    y devuelve en *out_len la longitud SIN el terminador. Si no cabe: MR_ERR_BUFFER_TOO_SMALL
 *    y *out_len = longitud necesaria.
 *  - Búferes binarios de salida (mr_source_read): el llamador aporta (buf, cap); *out_len = bytes escritos.
 *  - El motor nunca devuelve memoria que el llamador deba liberar.
 *  - Orígenes y tareas se identifican con un handle uint64_t (0 nunca es válido) guardado en un
 *    registro del motor: un handle inválido o ya liberado devuelve MR_ERR_INVALID_HANDLE.
 *  - Tras un error, mr_last_error() devuelve el mensaje del último error del hilo que llamó.
 *
 * Historial: ABI 1 (M0) → ABI 2 (M1): orígenes, lectura de sectores, verificación, detección de
 * formato, códigos 10–11; mr_image_info_get rechaza contenedores no soportados.
 * ABI 3 (M1, iteración 2): contenedores VHD/VHDX/VMDK, imágenes divididas (MR_OPEN_SPLIT,
 * mr_split_discover), rangos como origen (mr_source_open_range), lectura con estado por sector
 * (mr_source_read_mapped), verificación con salto y lectura hacia atrás e informe con todos los
 * estados (mr_verify_untrusted_range sustituye a mr_verify_bad_range), códigos 12–14,
 * sector_size = 0 (nativo) y campo format en mr_image_info.
 * Añadido sin cambiar la ABI 3: verificación extendida con política de omisión de errores
 * (mr_source_verify_start_ex, mr_verify_options, mr_verify_error_summary, mr_verify_error_code)
 * y bit MR_OPEN_TOLERANT en las opciones de mr_source_open (modo tolerante de contenedores).
 * Añadido sin cambiar la ABI 3: lectura con estado y patrones de relleno configurables
 * (mr_source_read_mapped_ex, mr_read_options). mr_source_read_mapped no cambia.
 * Añadido sin cambiar la ABI 3 (M2, issue #12): tablas de particiones por índice
 * (mr_source_partitions, mr_partitions_info, mr_partition_get, mr_partition_type_name,
 * mr_partition_anomaly, mr_partition_anomaly_text, mr_partition_open, mr_partitions_free)
 * con estructuras versionadas por struct_size; con GPT integrada: copia en uso, desplazamiento,
 * nombres y GUID (mr_partition_name, mr_partition_open_ex con MR_PARTITION_OPEN_APPLY_SHIFT).
 * Añadido sin cambiar la ABI 3 (M2, issue #15): búsqueda exprés de particiones perdidas como tarea
 * (mr_source_partition_search_start con mr_partition_search_options versionada; resultado por
 * índice: mr_partition_search_result, mr_found_volume_get, mr_found_volume_origin,
 * mr_found_volume_anomaly, mr_found_volume_anomaly_text, mr_found_table_get; apertura con
 * mr_found_volume_open). mr_task_status_get, mr_task_cancel y mr_task_free admiten la tarea.
 * Añadido sin cambiar la ABI 3 (M2.5, issue #17): Apple Partition Map (MR_SCHEME_APM,
 * MR_ORIGIN_APM, códigos 400-414 y mr_partition_apm_type).
 * Añadido sin cambiar la ABI 3 (M3, issue #22): sistema de archivos NTFS (mr_ntfs_*): volumen,
 * listado de directorios por índice, rutas, árbol como tarea, un fichero como origen y copia de
 * un fichero como tarea; códigos 15 (MR_ERR_NOT_FOUND) y 16 (MR_ERR_ALREADY_EXISTS), que solo
 * devuelven estas funciones.
 * Añadido sin cambiar la ABI 3 (M1.5, issue #11): VMDK con descriptor separado y extensiones
 * aprobadas explícitamente (mr_vmdk_extents_list, mr_vmdk_extents_info, mr_vmdk_extents_describe,
 * mr_vmdk_extents_issue, mr_vmdk_extent_get, mr_vmdk_extent_name, mr_vmdk_extent_issue,
 * mr_vmdk_extents_free y mr_source_open_vmdk con mr_approved_file versionada).
 * Añadido sin cambiar la ABI 3 (M1.5, issue #8): ficheros externos aprobados por el usuario
 * (mr_source_open_ex con mr_open_options versionada y lista de mr_str; hoy, la cadena de padres
 * de un disco diferencial VHD/VHDX), MR_OPEN_IGNORE_LINK_MISMATCH, mr_image_external_hints y el
 * código MR_ERR_EXTERNAL_MISMATCH (17).
 * Añadido sin cambiar la ABI 3 (M3, issue #23): borrados de la MFT y entradas residuales de los
 * índices como tarea (mr_ntfs_deleted_*, estados 16-19 de mr_ntfs_entry) y recuperación de un
 * borrado como tarea (mr_ntfs_recover_*).
 * Añadido sin cambiar la ABI 3 (M4, issue #25): árbol virtual (mr_vfs_*): construcción como tarea
 * desde un volumen NTFS (mr_vfs_build_start con mr_vfs_build_options versionada, opcional), el
 * árbol como handle (mr_vfs_build_result, mr_vfs_free), resumen (mr_vfs_info), nodos por
 * identificador (mr_vfs_node), hijos por índice (mr_vfs_child), nombre visible y UTF-16 original
 * (mr_vfs_node_name, mr_vfs_node_name_utf16), ruta (mr_vfs_node_path), búsqueda por ruta
 * (mr_vfs_find), notas (mr_vfs_note_text) y consultas con filtro como handle (mr_vfs_query con
 * mr_vfs_filter, mr_vfs_query_count, mr_vfs_query_get, mr_vfs_query_free). mr_task_status_get,
 * mr_task_cancel y mr_task_free admiten la tarea de construcción.
 * Añadido sin cambiar la ABI 3 (M4, issue #26): recuperación de una selección del árbol virtual a
 * una carpeta de destino como tarea (mr_recover_start con mr_recover_options versionada, opcional),
 * progreso detallado (mr_recover_progress, mr_recover_current), preguntas de conflicto por sondeo
 * (mr_recover_question, mr_recover_question_text, mr_recover_answer) e informe final
 * (mr_recover_result, mr_recover_result_text). mr_task_status_get (bytes de los flujos
 * principales), mr_task_cancel y mr_task_free admiten la tarea de recuperación.
 */
#ifndef MEMRESCUE_CORE_H
#define MEMRESCUE_CORE_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#define MR_ABI_VERSION 3u
#define MR_MAX_STRING_BYTES 65536u
#define MR_MAX_READ_BYTES (64u * 1024u * 1024u)

typedef int32_t mr_status;
#define MR_OK                      0
#define MR_ERR_INVALID_ARGUMENT    1
#define MR_ERR_IO                  2
#define MR_ERR_PATH_REJECTED       3
#define MR_ERR_STORE               4
#define MR_ERR_CANCELLED           5
#define MR_ERR_NOT_FINISHED        6
#define MR_ERR_INVALID_HANDLE      7
#define MR_ERR_BUFFER_TOO_SMALL    8
#define MR_ERR_TASK_FAILED         9
#define MR_ERR_UNSUPPORTED_FORMAT 10
#define MR_ERR_OUT_OF_RANGE       11
#define MR_ERR_CORRUPT            12   /* estructura del contenedor dañada o incoherente */
#define MR_ERR_EXTERNAL_REFERENCE 13   /* necesita otro fichero (padre, extensión) que no se abre */
#define MR_ERR_UNSUPPORTED_FEATURE 14  /* variante del formato aún no soportada */
#define MR_ERR_NOT_FOUND          15   /* ruta NTFS que no existe (#22) */
#define MR_ERR_ALREADY_EXISTS     16   /* la salida ya existe y no se pidió sustituirla (#22) */
#define MR_ERR_EXTERNAL_MISMATCH  17   /* un fichero externo indicado no corresponde (padre de otro
                                          disco, tamaño o sector distintos, ciclo, cadena > 16) */
#define MR_ERR_PANIC              99

/* Algoritmos de hash (máscara de bits para *_hash_start, valor único para mr_hash_result). */
#define MR_HASH_CRC32   1u
#define MR_HASH_MD5     2u
#define MR_HASH_SHA1    4u
#define MR_HASH_SHA256  8u

/* Estado de tarea. */
#define MR_TASK_RUNNING    1u
#define MR_TASK_COMPLETED  2u
#define MR_TASK_FAILED     3u
#define MR_TASK_CANCELLED  4u

/* Formatos de fichero (mr_image_probe). */
#define MR_FORMAT_RAW              1u
#define MR_FORMAT_VHD              2u
#define MR_FORMAT_VHDX             3u
#define MR_FORMAT_VMDK             4u
#define MR_FORMAT_VMDK_DESCRIPTOR  5u
#define MR_FORMAT_EWF              6u
#define MR_FORMAT_QCOW             7u
#define MR_FORMAT_VDI              8u
#define MR_FORMAT_DMG              9u

/* Opciones de mr_source_open. sector_size = 0: el nativo del formato (512 en RAW). */
#define MR_OPEN_DEFAULT      0u
#define MR_OPEN_FORCE_RAW    1u   /* interpretar como RAW aunque parezca un contenedor */
#define MR_OPEN_SPLIT        2u   /* abrir la imagen dividida que empieza en path (x.001 / x.000) */
#define MR_OPEN_TOLERANT     4u   /* VHD/VHDX/VMDK con tablas de asignación dañadas: los bloques con
                                     entradas inválidas o ambiguas se descartan (lectura con error,
                                     estado MR_SECTOR_UNREADABLE en las lecturas tolerantes) y
                                     mr_source_describe indica «modo tolerante» y cuántos se
                                     descartaron. Sin este bit se rechazan con MR_ERR_CORRUPT.
                                     Sin efecto en RAW e imágenes divididas. */
#define MR_OPEN_IGNORE_LINK_MISMATCH 8u /* solo mr_source_open_ex: aceptar un fichero externo cuyo
                                     vínculo de identidad no coincide (petición explícita del
                                     usuario); mr_source_describe lo advierte con «NO verificado» */
#define MR_MAX_EXTERNAL_FILES 64u  /* máximo de elementos en mr_open_options.externals */

/* Estado de cada sector (mr_source_read_mapped, mr_verify_untrusted_range). */
#define MR_SECTOR_READ        0u  /* leído al primer intento */
#define MR_SECTOR_RECOVERED   1u  /* leído tras reintentos */
#define MR_SECTOR_UNREADABLE  2u  /* ilegible: el contenido es un PATRÓN DE RELLENO, no datos */
#define MR_SECTOR_SKIPPED     3u  /* no leído (salto): PATRÓN DE RELLENO, no datos */
#define MR_SECTOR_SPARSE      4u  /* no asignado en el contenedor: ceros legítimos */

/* Opciones de mr_source_verify_start (y flags de mr_verify_options). */
#define MR_VERIFY_READ_BACK  1u   /* tras un salto, leer hacia atrás hasta el siguiente error */
/* Solo mr_source_verify_start_ex: «ignorar todo», ningún error se reintenta. */
#define MR_VERIFY_IGNORE_ALL_ERRORS 2u
#define MR_MAX_SKIP_CODES  256u   /* máximo de elementos en mr_verify_options.skip_codes */

/* Opciones de mr_source_read_mapped_ex (flags de mr_read_options). */
#define MR_READ_READ_BACK    1u   /* tras un salto, leer hacia atrás hasta el siguiente error */

typedef struct mr_image_info {   /* 32 bytes */
    uint64_t size_bytes;
    uint64_t sector_count;
    uint64_t trailing_bytes;
    uint32_t sector_size;
    uint32_t format;             /* MR_FORMAT_* con el que se interpreta */
} mr_image_info;

typedef struct mr_task_status {  /* 24 bytes */
    uint32_t state;
    uint32_t reserved;
    uint64_t done;               /* bytes (hash) o sectores (verificación) */
    uint64_t total;
} mr_task_status;

typedef struct mr_verify_report { /* 72 bytes */
    uint64_t sectors_requested;
    uint64_t sectors_read;
    uint64_t sectors_recovered;
    uint64_t sectors_unreadable;
    uint64_t sectors_skipped;
    uint64_t sectors_sparse;
    uint64_t retry_reads;
    uint64_t untrusted_range_count; /* tramos ilegibles o saltados (mr_verify_untrusted_range) */
    uint32_t ranges_truncated;      /* 1 = lista de tramos truncada; los recuentos son exactos */
    uint32_t reserved;
} mr_verify_report;

/* Opciones de mr_source_verify_start_ex (48 bytes en x64). struct_size = sizeof(mr_verify_options):
 * permite ampliar la estructura sin romper la ABI; un tamaño desconocido se rechaza.
 * Política de errores: un sector cuya lectura individual falla con un código de skip_codes (o con
 * cualquier error si MR_VERIFY_IGNORE_ALL_ERRORS) no se reintenta y queda MR_SECTOR_UNREADABLE
 * (patrón de relleno, nunca datos). El salto y la lectura hacia atrás se aplican igual. */
typedef struct mr_verify_options {
    uint32_t struct_size;
    uint32_t flags;              /* MR_VERIFY_READ_BACK | MR_VERIFY_IGNORE_ALL_ERRORS */
    uint64_t start_lba;
    uint64_t count;              /* 0 = hasta el último sector */
    uint64_t jump_sectors;       /* 0 = sin salto tras un ilegible */
    uint32_t retries;            /* 0–100 */
    uint32_t skip_code_count;    /* ≤ MR_MAX_SKIP_CODES */
    const int32_t *skip_codes;   /* códigos del sistema (> 0), p. ej. 23, 1117; NULL si count = 0 */
} mr_verify_options;

/* Opciones de mr_source_read_mapped_ex (32 bytes). struct_size = sizeof(mr_read_options); un tamaño
 * desconocido se rechaza. Patrones de relleno: 4 bytes que se repiten en todo el sector, en este orden.
 * Regla (MR_ERR_INVALID_ARGUMENT si no se cumple): ningún patrón puede tener sus cuatro bytes iguales
 * (00 00 00 00 se confundiría con sectores dispersos; FF FF FF FF y similares, con datos reales) y
 * bad_fill y skip_fill deben ser distintos. El estado de cada sector sigue siendo la única fuente de
 * verdad: el contenido de un sector MR_SECTOR_UNREADABLE o MR_SECTOR_SKIPPED nunca son datos. */
typedef struct mr_read_options {
    uint32_t struct_size;
    uint32_t flags;              /* MR_READ_READ_BACK */
    uint64_t jump_sectors;       /* 0 = sin salto tras un ilegible */
    uint32_t retries;            /* 0–100 */
    uint8_t  bad_fill[4];        /* relleno de MR_SECTOR_UNREADABLE (por defecto "BAD!") */
    uint8_t  skip_fill[4];       /* relleno de MR_SECTOR_SKIPPED (por defecto "SKIP") */
    uint32_t reserved;           /* debe ser 0 */
} mr_read_options;

/* Cadena UTF-8 de entrada (16 bytes en x64), sin terminador. */
typedef struct mr_str {
    const uint8_t *ptr;
    size_t len;
} mr_str;

/* Opciones de mr_source_open_ex (32 bytes en x64). struct_size = sizeof(mr_open_options); un
 * tamaño desconocido se rechaza. externals: ficheros externos que el usuario eligió y confirmó, en
 * orden (disco diferencial: padre inmediato primero, hasta el base). El motor nunca abre otros:
 * cada ruta pasa la política de rutas y se abre en solo lectura; si no corresponde
 * (MR_ERR_EXTERNAL_MISMATCH), si falta un padre (MR_ERR_EXTERNAL_REFERENCE) o si la imagen no usa
 * ficheros externos y la lista no está vacía (MR_ERR_EXTERNAL_MISMATCH), la apertura falla. */
typedef struct mr_open_options {
    uint32_t struct_size;
    uint32_t flags;              /* MR_OPEN_* (MR_OPEN_SPLIT no admite externals) */
    uint32_t sector_size;        /* 0 = nativo */
    uint32_t external_count;     /* ≤ MR_MAX_EXTERNAL_FILES */
    const mr_str *externals;     /* NULL si external_count = 0 */
    uint64_t reserved;           /* debe ser 0 */
} mr_open_options;

uint32_t  mr_abi_version(void);
mr_status mr_engine_version(uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_last_error(uint8_t *buf, size_t cap, size_t *out_len);

/* Ficheros sin abrir como origen */
mr_status mr_image_probe(const uint8_t *path, size_t path_len, uint32_t *out_format);
mr_status mr_image_info_get(const uint8_t *path, size_t path_len, uint32_t sector_size,
                            mr_image_info *out);

/* Orígenes (imágenes abiertas en solo lectura) */
mr_status mr_source_open(const uint8_t *path, size_t path_len, uint32_t sector_size,
                         uint32_t flags, uint64_t *out_source);
/* Apertura con opciones versionadas y ficheros externos aprobados por el usuario. */
mr_status mr_source_open_ex(const uint8_t *path, size_t path_len, const mr_open_options *options,
                            uint64_t *out_source);
/* Indicaciones del contenedor sobre los ficheros externos que necesita (padre de un disco
 * diferencial), sin abrir ningún otro fichero: una línea "clave\tvalor" por indicación; vacía si
 * no necesita ninguno. Solo para mostrarlas: nunca se usan como rutas. */
mr_status mr_image_external_hints(const uint8_t *path, size_t path_len,
                                  uint8_t *buf, size_t cap, size_t *out_len, uint32_t *out_count);
mr_status mr_source_info(uint64_t source, mr_image_info *out);
mr_status mr_source_describe(uint64_t source, uint8_t *buf, size_t cap, size_t *out_len);
/* Lectura estricta: falla ante cualquier error de lectura. */
mr_status mr_source_read(uint64_t source, uint64_t lba, uint32_t count,
                         uint8_t *buf, size_t cap, size_t *out_len);
/* Lectura tolerante: states[i] = MR_SECTOR_* de cada sector. Devuelve MR_OK aunque haya sectores
 * ilegibles; el llamador DEBE consultar states antes de presentar o usar los datos. */
mr_status mr_source_read_mapped(uint64_t source, uint64_t lba, uint32_t count, uint32_t retries,
                                uint8_t *buf, size_t cap, uint8_t *states, size_t states_cap,
                                size_t *out_len);
/* Lectura tolerante con salto, lectura hacia atrás y patrones de relleno configurables. */
mr_status mr_source_read_mapped_ex(uint64_t source, uint64_t lba, uint32_t count,
                                   const mr_read_options *options,
                                   uint8_t *buf, size_t cap, uint8_t *states, size_t states_cap,
                                   size_t *out_len);
/* Rango de sectores de un origen como origen propio (partición o rango elegido). */
mr_status mr_source_open_range(uint64_t source, uint64_t start_lba, uint64_t count,
                               uint64_t *out_source);
mr_status mr_source_close(uint64_t source);

/* Imágenes divididas: lista los segmentos (uno por línea) sin abrirlos. */
mr_status mr_split_discover(const uint8_t *path, size_t path_len,
                            uint8_t *buf, size_t cap, size_t *out_len, uint32_t *out_count);

/* Tareas. store_path puede ser NULL (store_len = 0): sin registro en base de datos. */
mr_status mr_hash_start(const uint8_t *path, size_t path_len, uint32_t sector_size,
                        uint32_t algorithms_mask,
                        const uint8_t *store_path, size_t store_len,
                        uint64_t *out_task);
mr_status mr_source_hash_start(uint64_t source, uint32_t algorithms_mask,
                               const uint8_t *store_path, size_t store_len, uint64_t *out_task);
mr_status mr_hash_result(uint64_t task, uint32_t algorithm,
                         uint8_t *buf, size_t cap, size_t *out_len);

/* count = 0: hasta el último sector. jump_sectors = 0: sin salto tras un ilegible. */
mr_status mr_source_verify_start(uint64_t source, uint64_t start_lba, uint64_t count,
                                 uint32_t retries, uint64_t jump_sectors, uint32_t flags,
                                 uint64_t *out_task);
/* Verificación con política de omisión de errores. */
mr_status mr_source_verify_start_ex(uint64_t source, const mr_verify_options *options,
                                    uint64_t *out_task);
mr_status mr_verify_result(uint64_t task, mr_verify_report *out);
/* Sectores cuyo error se omitió por la política y nº de códigos del sistema distintos registrados. */
mr_status mr_verify_error_summary(uint64_t task, uint64_t *out_omitted, uint32_t *out_code_count);
/* Código nº index (orden creciente) y nº de sectores ilegibles cuyo último intento falló con él. */
mr_status mr_verify_error_code(uint64_t task, uint32_t index, int32_t *out_code,
                               uint64_t *out_sectors);
mr_status mr_verify_untrusted_range(uint64_t task, uint64_t index, uint64_t *out_lba,
                                    uint64_t *out_count, uint32_t *out_state);

/* ---------- Particiones (añadido sin cambiar la ABI 3) ----------
 * mr_source_partitions lee la tabla del origen (MBR/EBR; MBR protector o híbrido: solo lo que ve
 * el MBR) y devuelve un handle que se consulta por índice y se libera con mr_partitions_free.
 * Lectura tolerante: un sector ilegible es una anomalía (MR_ANOMALY_UNREADABLE_SECTOR), nunca se
 * interpreta su relleno. Las estructuras de salida son versionadas: el llamador escribe
 * struct_size = sizeof(...) antes de la llamada; otro tamaño se rechaza (MR_ERR_INVALID_ARGUMENT). */
#define MR_SCHEME_NONE    0u
#define MR_SCHEME_MBR     1u
#define MR_SCHEME_GPT     2u   /* GPT (MBR protector, o firma GPT sin MBR utilizable) */
#define MR_SCHEME_HYBRID  3u   /* MBR híbrido: entradas MBR distintas de 0xEE y después las GPT */
#define MR_SCHEME_APM     4u   /* Apple Partition Map: LBA en bloques del mapa (sector_size) */

#define MR_CONFIDENCE_VALID             1u
#define MR_CONFIDENCE_VALID_WITH_FIXES  2u
#define MR_CONFIDENCE_SUSPICIOUS        3u
#define MR_CONFIDENCE_INVALID           4u

#define MR_SEVERITY_NOTICE      1u
#define MR_SEVERITY_SUSPICIOUS  2u
#define MR_SEVERITY_INVALID     3u
#define MR_SEVERITY_COMPENSATED 4u   /* daño compensado por la otra copia GPT (válida con correcciones) */

/* mr_partition_table_info.gpt_selected y gpt_flags */
#define MR_GPT_NONE     0u   /* sin GPT o ninguna copia utilizable */
#define MR_GPT_PRIMARY  1u
#define MR_GPT_BACKUP   2u   /* copia de respaldo en uso */
#define MR_GPT_PRESENT  1u   /* gpt_flags: hay lectura GPT */

/* mr_partition_open_ex: abrir una partición GPT de una imagen desplazada en LBA disco - shift. */
#define MR_PARTITION_OPEN_APPLY_SHIFT 1u

#define MR_ORIGIN_PRIMARY  1u
#define MR_ORIGIN_LOGICAL  2u
#define MR_ORIGIN_GPT      3u
#define MR_ORIGIN_APM      4u   /* slot = número de entrada del mapa (desde 1) */

#define MR_PARTITION_TABLE     0xFFFFFFFFu  /* partition_index de las anomalías de la tabla */
#define MR_ANOMALY_HAS_TARGET  1u           /* mr_partition_anomaly.flags: target_lba válido */
#define MR_ANOMALY_HAS_VALUE   2u           /* mr_partition_anomaly.flags: value válido */
#define MR_ANOMALY_VALUE_SIGNED 4u          /* value es int64_t en complemento a dos */

/* Códigos de anomalía (mr_partition_anomaly.code); el texto estable va en mr_partition_anomaly_text. */
#define MR_ANOMALY_UNREADABLE_SECTOR           1u    /* unreadable_sector */
#define MR_ANOMALY_MBR_MISSING               100u    /* mbr_missing: sin tabla reconocible */
#define MR_ANOMALY_MBR_EMPTY                 101u    /* mbr_empty: firma sin entradas */
#define MR_ANOMALY_MBR_SIGNATURE_MISSING     102u
#define MR_ANOMALY_MBR_INVALID_BOOT_INDICATOR 103u   /* value = indicador */
#define MR_ANOMALY_MBR_MULTIPLE_ACTIVE       104u
#define MR_ANOMALY_MBR_MULTIPLE_EXTENDED     105u
#define MR_ANOMALY_MBR_OUTSIDE_DISK          106u    /* value = LBA inicial */
#define MR_ANOMALY_MBR_PARTIALLY_OUTSIDE     107u    /* value = final (exclusivo) */
#define MR_ANOMALY_MBR_OVERLAP               108u
#define MR_ANOMALY_MBR_UNKNOWN_TYPE          109u    /* value = tipo */
#define MR_ANOMALY_MBR_ZERO_LENGTH           110u    /* value = tipo */
#define MR_ANOMALY_EBR_LOOP                  111u    /* target_lba = EBR repetido */
#define MR_ANOMALY_EBR_LINK_OUTSIDE_DISK     112u    /* target_lba = destino */
#define MR_ANOMALY_EBR_LINK_OUTSIDE_EXTENDED 113u    /* target_lba = destino */
#define MR_ANOMALY_EBR_CHAIN_LIMIT           114u    /* value = límite */
#define MR_ANOMALY_EBR_LOGICAL_OUTSIDE_EXT   115u
#define MR_ANOMALY_EBR_INVALID               116u
#define MR_ANOMALY_EBR_EXTRA_ENTRIES         117u
#define MR_ANOMALY_PROTECTIVE_MBR_START      118u    /* value = LBA inicial declarada */
#define MR_ANOMALY_PROTECTIVE_SIZE_MISMATCH  119u    /* value = tamaño declarado */
#define MR_ANOMALY_HYBRID_MBR                120u
#define MR_ANOMALY_SUPERFLOPPY               121u
#define MR_ANOMALY_HYBRID_MBR_MISMATCH       122u    /* entrada del híbrido sin partición GPT igual */
/* GPT (bloque 2xx): las de una copia usan el código impar para la primaria y el siguiente para la
 * de respaldo. lba = posición en la imagen; *_OUTSIDE_IMAGE: lba no válido, value = LBA del disco. */
#define MR_ANOMALY_GPT_HEADER_MISSING        201u    /* 202 respaldo */
#define MR_ANOMALY_GPT_HEADER_OUTSIDE_IMAGE  203u    /* 204 respaldo; value = LBA del disco */
#define MR_ANOMALY_GPT_HEADER_CRC            205u    /* 206 respaldo */
#define MR_ANOMALY_GPT_HEADER_SIZE           207u    /* 208 respaldo; value = tamaño */
#define MR_ANOMALY_GPT_REVISION_UNSUPPORTED  209u    /* 210 respaldo; value = revisión */
#define MR_ANOMALY_GPT_REVISION_MINOR        211u    /* 212 respaldo; value = revisión */
#define MR_ANOMALY_GPT_MY_LBA_MISMATCH       213u    /* 214 respaldo; value = MyLBA, target = esperada */
#define MR_ANOMALY_GPT_ALTERNATE_LBA         215u    /* 216 respaldo; value = AlternateLBA */
#define MR_ANOMALY_GPT_USABLE_RANGE_INVALID  217u    /* 218 respaldo */
#define MR_ANOMALY_GPT_ENTRIES_LOCATION      219u    /* 220 respaldo; value = LBA de las entradas */
#define MR_ANOMALY_GPT_ENTRY_ARRAY_LIMITS    221u    /* 222 respaldo; value = nº de entradas */
#define MR_ANOMALY_GPT_ENTRIES_CRC           223u    /* 224 respaldo */
#define MR_ANOMALY_GPT_ENTRIES_OUTSIDE_IMAGE 225u    /* 226 respaldo; value = LBA del disco */
#define MR_ANOMALY_GPT_BACKUP_IN_USE         230u
#define MR_ANOMALY_GPT_COPIES_DISAGREE       231u
#define MR_ANOMALY_IMAGE_SHIFTED             232u    /* value = desplazamiento (con signo) */
#define MR_ANOMALY_GPT_IMAGE_TRUNCATED       233u    /* value = sectores que faltan */
#define MR_ANOMALY_GPT_USABLE_OUTSIDE_IMAGE  234u
#define MR_ANOMALY_GPT_SECTOR_SIZE_MISMATCH  235u    /* value = tamaño de sector usado */
#define MR_ANOMALY_GPT_ENTRY_INVERTED        236u    /* value = índice de entrada */
#define MR_ANOMALY_GPT_ENTRY_OUTSIDE_USABLE  237u    /* value = índice de entrada */
#define MR_ANOMALY_GPT_ENTRY_OUTSIDE_IMAGE   238u    /* value = índice de entrada */
#define MR_ANOMALY_GPT_ENTRY_OVERLAP         239u    /* value = índice de entrada */
#define MR_ANOMALY_GPT_DUPLICATE_UNIQUE_GUID 240u    /* value = índice de entrada */
#define MR_ANOMALY_GPT_NAME_INVALID          241u    /* value = índice de entrada */

/* Apple Partition Map (#17): lba = sector del origen del bloque afectado; value = nº de entrada
 * salvo donde se indica. */
#define MR_ANOMALY_APM_DDM_MISSING           400u    /* bloque 0 sin firma ER */
#define MR_ANOMALY_APM_BLOCK_SIZE_INVALID    401u    /* value = sbBlkSize declarado */
#define MR_ANOMALY_APM_BLOCK_SIZE_MISMATCH   402u    /* value = sbBlkSize declarado */
#define MR_ANOMALY_APM_DISK_SIZE_MISMATCH    403u    /* value = sbBlkCount declarado */
#define MR_ANOMALY_APM_MAP_MISSING           404u    /* DDM sin entrada PM en el bloque 1 */
#define MR_ANOMALY_APM_MAP_COUNT_INVALID     405u    /* value = pmMapBlkCnt (0 o > 512) */
#define MR_ANOMALY_APM_MAP_COUNT_MISMATCH    406u    /* value = pmMapBlkCnt de la entrada */
#define MR_ANOMALY_APM_MAP_OUTSIDE_IMAGE     407u    /* sin lba; value = primera entrada que falta */
#define MR_ANOMALY_APM_ENTRY_SIGNATURE       408u    /* entrada sin firma PM (no se lista) */
#define MR_ANOMALY_APM_ENTRY_ZERO_LENGTH     409u
#define MR_ANOMALY_APM_ENTRY_OUTSIDE_DISK    410u
#define MR_ANOMALY_APM_ENTRY_PARTIALLY_OUTSIDE 411u
#define MR_ANOMALY_APM_ENTRY_OVERLAP         412u
#define MR_ANOMALY_APM_ENTRY_DATA_OUTSIDE    413u
#define MR_ANOMALY_APM_SECTOR_SIZE_MISMATCH  414u    /* sin lba; value = tamaño de bloque del mapa */

typedef struct mr_partition_table_info {  /* 80 bytes */
    uint32_t struct_size;        /* = sizeof(mr_partition_table_info), lo escribe el llamador */
    uint32_t scheme;             /* MR_SCHEME_* */
    uint32_t sector_size;        /* unidades de las LBA de las particiones */
    uint32_t confidence;         /* MR_CONFIDENCE_* del conjunto */
    uint64_t partition_count;
    uint64_t anomaly_count;      /* anomalías de la tabla (partition_index = MR_PARTITION_TABLE) */
    uint32_t gpt_selected;       /* MR_GPT_NONE / MR_GPT_PRIMARY / MR_GPT_BACKUP */
    uint32_t gpt_flags;          /* MR_GPT_PRESENT */
    int64_t  shift;              /* LBA disco = LBA imagen + shift (las particiones GPT llevan LBA del disco) */
    uint64_t trailing_sectors_missing;
    uint32_t gpt_sector_size;    /* 0 sin GPT */
    uint32_t reserved;
    uint8_t  disk_guid[16];      /* orden del disco; ceros si no hay */
} mr_partition_table_info;

typedef struct mr_partition_info {  /* 96 bytes */
    uint32_t struct_size;        /* = sizeof(mr_partition_info), lo escribe el llamador */
    uint32_t origin;             /* MR_ORIGIN_* */
    uint32_t slot;               /* entrada de su tabla (0-3), índice GPT o entrada APM (desde 1) */
    uint32_t mbr_type;           /* 0 en GPT y APM */
    uint64_t ebr_lba;            /* EBR de una lógica; 0 en las demás */
    uint64_t start_lba;
    uint64_t sector_count;
    uint32_t active;             /* 1 = indicador 0x80 */
    uint32_t confidence;         /* MR_CONFIDENCE_* */
    uint32_t anomaly_count;      /* anomalías propias (mr_partition_anomaly con su índice) */
    uint32_t reserved;
    uint8_t  gpt_type[16];       /* GUID de tipo en el orden del disco; ceros en MBR */
    uint8_t  unique_guid[16];    /* GUID único GPT en el orden del disco; ceros en MBR */
    uint64_t attributes;         /* atributos GPT; pmPartStatus en APM; 0 en MBR */
} mr_partition_info;

typedef struct mr_partition_anomaly {  /* 40 bytes */
    uint32_t struct_size;        /* = sizeof(mr_partition_anomaly), lo escribe el llamador */
    uint32_t code;               /* MR_ANOMALY_* */
    uint32_t severity;           /* MR_SEVERITY_* */
    uint32_t flags;              /* MR_ANOMALY_HAS_TARGET | MR_ANOMALY_HAS_VALUE */
    uint64_t lba;                /* sector de tabla donde se detectó */
    uint64_t target_lba;
    uint64_t value;
} mr_partition_anomaly;

mr_status mr_source_partitions(uint64_t source, uint64_t *out_table);
mr_status mr_partitions_info(uint64_t table, mr_partition_table_info *out);
mr_status mr_partition_get(uint64_t table, uint32_t index, mr_partition_info *out);
/* Nombre legible del tipo (cadena vacía si es desconocido). */
mr_status mr_partition_type_name(uint64_t table, uint32_t index,
                                 uint8_t *buf, size_t cap, size_t *out_len);
/* Nombre GPT o APM de la partición (cadena vacía en MBR). */
mr_status mr_partition_name(uint64_t table, uint32_t index,
                            uint8_t *buf, size_t cap, size_t *out_len);
/* Tipo APM tal como está en el mapa (p. ej. "Apple_HFS"); cadena vacía si no es APM. */
mr_status mr_partition_apm_type(uint64_t table, uint32_t index,
                                uint8_t *buf, size_t cap, size_t *out_len);
/* partition_index = MR_PARTITION_TABLE para las anomalías de la tabla. */
mr_status mr_partition_anomaly(uint64_t table, uint32_t partition_index, uint32_t anomaly_index,
                               mr_partition_anomaly *out);
/* "<código estable>\n<descripción en español>". */
mr_status mr_partition_anomaly_text(uint64_t table, uint32_t partition_index,
                                    uint32_t anomaly_index,
                                    uint8_t *buf, size_t cap, size_t *out_len);
/* Partición como origen (vista acotada; si termina fuera del origen se abre la parte existente y
 * mr_source_describe lo indica). Se cierra con mr_source_close. */
mr_status mr_partition_open(uint64_t table, uint32_t index, uint64_t *out_source);
/* Una partición GPT de una imagen desplazada (shift != 0) se rechaza con mr_partition_open; con
 * MR_PARTITION_OPEN_APPLY_SHIFT se abre en LBA disco - shift y mr_source_describe lo indica. Una
 * tabla interpretada con otro tamaño de sector que el del origen se rechaza siempre. */
mr_status mr_partition_open_ex(uint64_t table, uint32_t index, uint32_t flags,
                               uint64_t *out_source);
mr_status mr_partitions_free(uint64_t table);

/*
 * Búsqueda exprés de particiones perdidas (M2, issue #15, ADR-023). Solo a petición. La tarea lee
 * la tabla del origen y sondea un número acotado de posiciones candidatas (nunca recorre el disco):
 * progreso de mr_task_status_get = lecturas hechas / max_reads. Al cancelar, la tarea termina en
 * estado cancelado (4) CON resultado parcial (status = MR_SEARCH_CANCELLED). Los sectores
 * ilegibles nunca son evidencia: el indicador queda MR_CHECK_UNVERIFIABLE.
 */
#define MR_SEARCH_FAMILY_NTFS    1u
#define MR_SEARCH_FAMILY_FAT     2u   /* FAT12, FAT16 y FAT32 */
#define MR_SEARCH_FAMILY_EXFAT   4u
#define MR_SEARCH_FAMILY_MBR     8u   /* tablas MBR/EBR en posiciones candidatas (modo estricto) */
#define MR_SEARCH_FAMILY_GPT    16u   /* cabeceras GPT en posiciones candidatas */

typedef struct mr_partition_search_options {  /* 64 bytes; un campo a 0 = valor por defecto */
    uint32_t struct_size;        /* = sizeof(mr_partition_search_options) */
    uint32_t families;           /* MR_SEARCH_FAMILY_*; 0 = todas */
    uint64_t max_reads;          /* lecturas físicas máximas (4096) */
    uint64_t max_bytes;          /* bytes leídos máximos (32 MiB) */
    uint64_t start_grid_bytes;   /* ventana inicial con múltiplos de 1 MiB (64 MiB) */
    uint64_t end_grid_bytes;     /* ventana final con finales de MiB (16 MiB) */
    uint32_t max_volumes;        /* volúmenes tras los que se deja de buscar (256) */
    uint32_t probe_window;       /* bytes leídos por candidato, múltiplo de 512 (8192) */
    uint32_t cylinders;          /* límites de cilindro CHS (64) */
    uint32_t probes_per_gap;     /* candidatos por hueco sin explicar (8) */
    uint32_t flags;              /* reservado: 0 */
    uint32_t reserved;           /* 0 */
} mr_partition_search_options;

#define MR_SEARCH_COMPLETE          1u
#define MR_SEARCH_BUDGET_EXHAUSTED  2u   /* presupuesto, cupo de un nivel o max_volumes: parcial */
#define MR_SEARCH_CANCELLED         3u
#define MR_SEARCH_HAS_SHIFT         1u   /* mr_partition_search_info.flags: shift_bytes válido */
#define MR_SEARCH_VOLUME_LIMIT      2u

typedef struct mr_partition_search_info {  /* 96 bytes */
    uint32_t struct_size;        /* = sizeof(mr_partition_search_info) */
    uint32_t status;             /* MR_SEARCH_COMPLETE / _BUDGET_EXHAUSTED / _CANCELLED */
    uint32_t volume_count;
    uint32_t table_count;        /* tablas encontradas fuera de la tabla principal */
    uint32_t anomaly_count;      /* de la búsqueda: volume_index = MR_PARTITION_TABLE */
    uint32_t flags;              /* MR_SEARCH_HAS_SHIFT | MR_SEARCH_VOLUME_LIMIT */
    int64_t  shift_bytes;        /* posición en la imagen - posición en el disco */
    uint64_t reads;
    uint64_t max_reads;
    uint64_t bytes_read;
    uint64_t unverifiable_sectors;
    uint64_t probed;             /* candidatos sondeados */
    uint64_t pending;            /* candidatos sin sondear */
    uint32_t sector_size;
    uint32_t reserved;
    uint64_t sectors;
} mr_partition_search_info;

#define MR_FS_NTFS   1u
#define MR_FS_FAT12  2u
#define MR_FS_FAT16  3u
#define MR_FS_FAT32  4u
#define MR_FS_EXFAT  5u
/* Indicadores (mr_found_volume.primary ... aligned). */
#define MR_CHECK_YES            1u   /* + */
#define MR_CHECK_NO             2u   /* x: ausente o dañada */
#define MR_CHECK_UNVERIFIABLE   3u   /* ?: sector ilegible, no se interpretó */
#define MR_CHECK_OUTSIDE        4u   /* o: fuera de la imagen */
#define MR_CHECK_NOT_APPLICABLE 5u   /* -: no aplica */
#define MR_FOUND_PARTIAL        1u   /* empieza antes de la imagen: no se puede abrir */
#define MR_FOUND_LISTED         2u   /* una partición de la tabla lo describe (table_index) */
#define MR_FOUND_REQUIRES_SHIFT 4u   /* abrirlo exige MR_PARTITION_OPEN_APPLY_SHIFT */
#define MR_FOUND_HAS_BACKUP     8u   /* backup_byte válido */
#define MR_ANOMALY_LBA_SIGNED   8u   /* mr_partition_anomaly.flags: lba es int64_t */
/* Anomalías de la búsqueda (mr_found_volume_anomaly.code). */
#define MR_ANOMALY_FOUND_PRIMARY_DAMAGED      301u  /* restaurable desde la copia */
#define MR_ANOMALY_FOUND_PRIMARY_UNREADABLE   302u
#define MR_ANOMALY_FOUND_PRIMARY_OUTSIDE      303u  /* volumen parcial */
#define MR_ANOMALY_FOUND_BACKUP_MISSING       304u
#define MR_ANOMALY_FOUND_BACKUP_UNREADABLE    305u
#define MR_ANOMALY_FOUND_BACKUP_OUTSIDE       306u
#define MR_ANOMALY_FOUND_BACKUP_MISMATCH      307u
#define MR_ANOMALY_FOUND_BEYOND_IMAGE_END     308u  /* value = bytes que faltan */
#define MR_ANOMALY_FOUND_SECTOR_SIZE_MISMATCH 309u  /* value = sector del FS */
#define MR_ANOMALY_FOUND_UNALIGNED            310u
#define MR_ANOMALY_FOUND_SHIFT_DETECTED       311u  /* value = desplazamiento en bytes */
#define MR_ANOMALY_FOUND_SELF_LOCATION        312u  /* value = byte declarado */
#define MR_ANOMALY_FOUND_OVERLAP              313u
#define MR_ANOMALY_FOUND_UNCONFIRMED          314u
#define MR_ANOMALY_SEARCH_IMAGE_SHIFTED       320u  /* lba = LBA 0 del disco; value = sectores que faltan */
#define MR_ANOMALY_SEARCH_MBR_DISPLACED       321u  /* lba = tabla encontrada */

typedef struct mr_found_volume {  /* 136 bytes */
    uint32_t struct_size;        /* = sizeof(mr_found_volume) */
    uint32_t fs;                 /* MR_FS_* */
    int64_t  start_byte;         /* negativo si empieza antes de la imagen */
    uint64_t length_bytes;
    int64_t  start_lba;          /* sectores del origen, redondeo hacia abajo */
    uint64_t sector_count;
    uint32_t fs_sector_size;
    uint32_t confidence;         /* MR_CONFIDENCE_* */
    uint32_t primary;            /* MR_CHECK_*: principal (P) */
    uint32_t backup;             /* copia coherente (C) */
    uint32_t structures;         /* estructuras básicas (S) */
    uint32_t entry;              /* entrada de tabla (E) */
    uint32_t self_location;      /* inicio declarado coherente (U) */
    uint32_t aligned;            /* alineado a 1 MiB o CHS (A) */
    uint32_t tier;               /* 0-4 = P0-P4 */
    uint32_t flags;              /* MR_FOUND_* */
    uint32_t table_index;        /* partición de la tabla, o MR_PARTITION_TABLE */
    uint32_t found_table_index;  /* tabla encontrada, o MR_PARTITION_TABLE */
    uint32_t anomaly_count;
    uint32_t suggested_mbr_type;
    int64_t  primary_byte;
    int64_t  backup_byte;        /* con MR_FOUND_HAS_BACKUP */
    uint64_t declared_start;     /* inicio declarado por el FS en sus sectores (0 = no) */
    uint64_t serial;
    uint32_t score;
    uint32_t reserved;
} mr_found_volume;

#define MR_FOUND_TABLE_MBR 1u
#define MR_FOUND_TABLE_GPT 2u
typedef struct mr_found_table {  /* 32 bytes */
    uint32_t struct_size;
    uint32_t kind;               /* MR_FOUND_TABLE_* */
    uint64_t lba;
    uint64_t declared_lba;       /* MyLBA de la cabecera GPT; 0 en MBR */
    uint32_t entry_count;
    uint32_t reserved;
} mr_found_table;

/* options puede ser NULL (valores por defecto). */
mr_status mr_source_partition_search_start(uint64_t source,
                                           const mr_partition_search_options *options,
                                           uint64_t *out_task);
mr_status mr_partition_search_result(uint64_t task, mr_partition_search_info *out);
mr_status mr_found_volume_get(uint64_t task, uint32_t index, mr_found_volume *out);
/* Qué candidato propuso el volumen (texto). */
mr_status mr_found_volume_origin(uint64_t task, uint32_t index,
                                 uint8_t *buf, size_t cap, size_t *out_len);
/* volume_index = MR_PARTITION_TABLE para las anomalías de la búsqueda. */
mr_status mr_found_volume_anomaly(uint64_t task, uint32_t volume_index, uint32_t anomaly_index,
                                  mr_partition_anomaly *out);
mr_status mr_found_volume_anomaly_text(uint64_t task, uint32_t volume_index,
                                       uint32_t anomaly_index,
                                       uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_found_table_get(uint64_t task, uint32_t index, mr_found_table *out);
/* Volumen como origen. Parcial o desalineado: MR_ERR_INVALID_ARGUMENT siempre; con
 * MR_FOUND_REQUIRES_SHIFT solo con MR_PARTITION_OPEN_APPLY_SHIFT. Se cierra con mr_source_close. */
mr_status mr_found_volume_open(uint64_t task, uint32_t index, uint32_t flags,
                               uint64_t *out_source);

/*
 * Sistema de archivos NTFS (M3, issue #22). Solo lectura. Handles del mismo registro que
 * orígenes y tareas; estructuras de salida versionadas por struct_size; consultas por índice.
 * Un volumen sobrevive al cierre de su origen; los listados y tareas, a la liberación del volumen.
 * Cada entrada de directorio está contrastada con la MFT: solo MR_NTFS_ENTRY_LIVE es un fichero
 * vivo; las demás son entradas del índice cuyo registro está libre, reutilizado, ilegible o
 * dañado. Los estados 16-19 son de los borrados (mr_ntfs_deleted_entry, #23; hasta 31 reservados).
 */
#define MR_NTFS_BOOT_FROM_BACKUP    1u
#define MR_NTFS_VERSION_KNOWN       2u
#define MR_NTFS_UPCASE_FROM_VOLUME  4u   /* si no, plegado simple de mayúsculas */

typedef struct mr_ntfs_volume_info {  /* 72 bytes */
    uint32_t struct_size;        /* = sizeof(mr_ntfs_volume_info) */
    uint32_t confidence;         /* MR_CONFIDENCE_* */
    uint64_t serial;
    uint64_t record_count;       /* registros de la MFT */
    uint64_t total_clusters;
    uint32_t cluster_size;
    uint32_t record_size;
    uint32_t index_record_size;
    uint32_t bytes_per_sector;
    uint32_t version_major;      /* con MR_NTFS_VERSION_KNOWN */
    uint32_t version_minor;
    uint32_t flags;              /* MR_NTFS_BOOT_FROM_BACKUP | VERSION_KNOWN | UPCASE_FROM_VOLUME */
    uint32_t anomaly_count;      /* mr_ntfs_volume_anomaly_text */
    uint64_t mft_lcn;
} mr_ntfs_volume_info;

#define MR_NTFS_ENTRY_LIVE              1u
#define MR_NTFS_ENTRY_STALE_NOT_IN_USE  2u   /* registro libre: entrada residual */
#define MR_NTFS_ENTRY_STALE_REUSED      3u   /* registro reutilizado (otra secuencia) */
#define MR_NTFS_ENTRY_RECORD_UNUSABLE   4u   /* registro dañado, ilegible...: record_state */
#define MR_NTFS_ENTRY_INVALID_REFERENCE 5u   /* fuera de la MFT o registro de extensión */
#define MR_NTFS_ENTRY_DIRECTORY         1u   /* mr_ntfs_entry.flags */
#define MR_NTFS_ENTRY_SYSTEM            2u   /* registros 0-15 y contenido de $Extend */
#define MR_NTFS_ENTRY_NAME_LOSSY        4u   /* unidades UTF-16 sueltas sustituidas por U+FFFD */
#define MR_NTFS_ENTRY_HAS_DOS_NAME      8u
#define MR_NTFS_ENTRY_TIMES_FROM_INDEX 16u   /* fechas de la clave del índice, no del registro */

typedef struct mr_ntfs_entry {  /* 104 bytes */
    uint32_t struct_size;        /* = sizeof(mr_ntfs_entry) */
    uint32_t state;              /* MR_NTFS_ENTRY_LIVE ... */
    uint64_t record;
    uint64_t parent_record;
    uint32_t sequence;           /* de la referencia del índice */
    uint32_t parent_sequence;
    uint64_t size;               /* $DATA principal; 0 en directorios */
    uint64_t allocated_size;
    uint64_t created;            /* FILETIME UTC */
    uint64_t modified;
    uint64_t mft_modified;
    uint64_t accessed;
    uint32_t file_attributes;    /* atributos DOS */
    uint32_t flags;              /* MR_NTFS_ENTRY_DIRECTORY ... */
    uint32_t name_space;         /* 0 POSIX, 1 Win32, 2 DOS, 3 Win32 y DOS */
    uint32_t link_count;
    uint32_t record_state;       /* RECORD_UNUSABLE: 1 en uso, 2 no en uso, 3 vacío, 4 sin
                                    inicializar, 5 sin mapa, 6 fuera del origen, 7 ilegible,
                                    8 dañado */
    uint32_t found_sequence;     /* secuencia actual del registro (0 si no se leyó) */
} mr_ntfs_entry;

typedef struct mr_ntfs_listing_info {  /* 32 bytes */
    uint32_t struct_size;
    uint32_t entry_count;
    uint64_t directory_record;
    uint32_t directory_sequence;
    uint32_t anomaly_count;      /* mr_ntfs_listing_anomaly_text */
    uint32_t live_count;
    uint32_t unreadable;         /* 1 si algún nodo o registro tenía sectores no fiables */
} mr_ntfs_listing_info;

#define MR_NTFS_TREE_NO_ORPHANS   1u   /* mr_ntfs_tree_start: sin búsqueda de huérfanos */
#define MR_NTFS_TREE_COMPLETE     1u
#define MR_NTFS_TREE_LIMIT        2u
#define MR_NTFS_TREE_CANCELLED    3u
#define MR_NTFS_ROOT_PARENT       UINT64_MAX

typedef struct mr_ntfs_tree_info {  /* 40 bytes */
    uint32_t struct_size;
    uint32_t status;             /* MR_NTFS_TREE_COMPLETE / _LIMIT / _CANCELLED */
    uint64_t node_count;         /* el nodo 0 es la raíz */
    uint64_t orphan_count;
    uint32_t anomaly_count;
    uint32_t reserved;
    uint64_t directories;
} mr_ntfs_tree_info;

/* Motivo de un huérfano (registro en uso no alcanzado desde la raíz). */
#define MR_NTFS_ORPHAN_NO_NAME              1u
#define MR_NTFS_ORPHAN_PARENT_OUT_OF_RANGE  2u
#define MR_NTFS_ORPHAN_PARENT_UNUSABLE      3u
#define MR_NTFS_ORPHAN_PARENT_NOT_IN_USE    4u
#define MR_NTFS_ORPHAN_PARENT_REUSED        5u
#define MR_NTFS_ORPHAN_PARENT_NOT_DIRECTORY 6u
#define MR_NTFS_ORPHAN_NOT_INDEXED          7u
#define MR_NTFS_ORPHAN_PARENT_ORPHAN        8u
#define MR_NTFS_ORPHAN_LOOP                 9u
#define MR_NTFS_ORPHAN_TOO_DEEP            10u

typedef struct mr_ntfs_orphan {  /* 40 bytes */
    uint32_t struct_size;
    uint32_t reason;             /* MR_NTFS_ORPHAN_* */
    uint64_t record;
    uint64_t parent_record;
    uint32_t sequence;
    uint32_t parent_sequence;
    uint32_t flags;              /* MR_NTFS_ENTRY_DIRECTORY */
    uint32_t reserved;
} mr_ntfs_orphan;

#define MR_NTFS_COPY_OVERWRITE          1u   /* mr_ntfs_copy_start: sustituir la salida */
#define MR_NTFS_COPY_RANGES_TRUNCATED   1u   /* mr_ntfs_copy_report.flags */
#define MR_NTFS_COPY_RECORD_NOT_IN_USE  2u

typedef struct mr_ntfs_copy_report {  /* 56 bytes */
    uint32_t struct_size;
    uint32_t untrusted_range_count;
    uint64_t bytes;
    uint64_t untrusted_bytes;    /* no fiables: patrón de relleno BAD! o posiblemente sobrescritos */
    uint64_t sparse_bytes;
    uint64_t uninitialized_bytes;
    uint64_t possibly_overwritten_bytes; /* parte de untrusted_bytes: clústeres quizá reutilizados */
    uint32_t flags;
    uint32_t reserved;
} mr_ntfs_copy_report;

mr_status mr_ntfs_open(uint64_t source, uint64_t *out_volume);
mr_status mr_ntfs_volume_info(uint64_t volume, mr_ntfs_volume_info *out);
mr_status mr_ntfs_volume_label(uint64_t volume, uint8_t *buf, size_t cap, size_t *out_len);
/* "<código>\n<descripción>" */
mr_status mr_ntfs_volume_anomaly_text(uint64_t volume, uint32_t index,
                                      uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_ntfs_volume_free(uint64_t volume);
/* record 5 = raíz. Registro que no es un directorio: MR_ERR_INVALID_ARGUMENT. */
mr_status mr_ntfs_list_dir(uint64_t volume, uint64_t record, uint64_t *out_listing);
mr_status mr_ntfs_listing_info(uint64_t listing, mr_ntfs_listing_info *out);
mr_status mr_ntfs_listing_entry(uint64_t listing, uint32_t index, mr_ntfs_entry *out);
mr_status mr_ntfs_listing_entry_name(uint64_t listing, uint32_t index,
                                     uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_ntfs_listing_anomaly_text(uint64_t listing, uint32_t index,
                                       uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_ntfs_listing_free(uint64_t listing);
/* Ruta absoluta sin distinguir mayúsculas; no existe: MR_ERR_NOT_FOUND. */
mr_status mr_ntfs_resolve(uint64_t volume, const uint8_t *path, size_t path_len,
                          mr_ntfs_entry *out);
/* Huérfano: MR_ERR_CORRUPT con el motivo en mr_last_error. */
mr_status mr_ntfs_path_of(uint64_t volume, uint64_t record,
                          uint8_t *buf, size_t cap, size_t *out_len);
/* Tarea: progreso = entradas listadas + registros revisados; cancelada con árbol parcial. */
mr_status mr_ntfs_tree_start(uint64_t volume, uint32_t flags, uint64_t *out_task);
mr_status mr_ntfs_tree_result(uint64_t task, mr_ntfs_tree_info *out);
mr_status mr_ntfs_tree_node(uint64_t task, uint64_t index, uint64_t *out_parent,
                            uint32_t *out_depth, mr_ntfs_entry *out_entry);
mr_status mr_ntfs_tree_node_path(uint64_t task, uint64_t index,
                                 uint8_t *buf, size_t cap, size_t *out_len);
/* "<código>\n<ruta del directorio>\n<descripción>" */
mr_status mr_ntfs_tree_anomaly_text(uint64_t task, uint32_t index,
                                    uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_ntfs_tree_orphan(uint64_t task, uint32_t index, mr_ntfs_orphan *out);
/* "<código>\n<nombre>\n<descripción>" */
mr_status mr_ntfs_tree_orphan_text(uint64_t task, uint32_t index,
                                   uint8_t *buf, size_t cap, size_t *out_len);
/* Flujo $DATA (stream vacío = principal) como origen de sectores de 512 B; se cierra con
 * mr_source_close. Los tramos no fiables se leen como sectores ilegibles. */
mr_status mr_ntfs_open_stream(uint64_t volume, uint64_t record,
                              const uint8_t *stream, size_t stream_len, uint64_t *out_source);
/* Copia como tarea (progreso en bytes). Nunca el origen ni un dispositivo ni un directorio;
 * salida existente: MR_ERR_ALREADY_EXISTS salvo MR_NTFS_COPY_OVERWRITE; escritura atómica. */
mr_status mr_ntfs_copy_start(uint64_t volume, uint64_t record,
                             const uint8_t *stream, size_t stream_len,
                             const uint8_t *out_path, size_t out_path_len,
                             uint32_t flags, uint64_t *out_task);
mr_status mr_ntfs_copy_result(uint64_t task, mr_ntfs_copy_report *out);

/*
 * VMDK con descriptor separado (M1.5, issue #11, ADR-018): monolithicFlat, twoGbMaxExtentFlat,
 * twoGbMaxExtentSparse y descriptor que cita un único fichero SPARSE. mr_vmdk_extents_list
 * interpreta el descriptor SIN abrir ninguna extensión y devuelve un handle que se consulta por
 * índice y se libera con mr_vmdk_extents_free. mr_source_open_vmdk abre el disco usando SOLO los
 * ficheros de la lista files (nombre declarado en el descriptor, coincidencia exacta → ruta elegida
 * por el usuario); el motor nunca busca ni abre otros ficheros. Una extensión necesaria sin fichero
 * aprobado: MR_ERR_EXTERNAL_REFERENCE; nombre del descriptor que no es un nombre de fichero simple
 * (ruta absoluta, UNC, "..", separadores, dispositivo): MR_ERR_UNSUPPORTED_FEATURE aunque se
 * apruebe; lista mal formada (nombre repetido, dos nombres con el mismo fichero, nombre que no
 * corresponde a una extensión necesaria, el propio descriptor): MR_ERR_INVALID_ARGUMENT. Las
 * extensiones NOACCESS se leen como ilegibles; las ZERO, como dispersas.
 */
#define MR_VMDK_HAS_PARENT          1u   /* mr_vmdk_extents_info.flags */
#define MR_VMDK_OPENABLE            2u
#define MR_VMDK_ISSUE_NONE          0u   /* issue_kind */
#define MR_VMDK_ISSUE_CORRUPT       1u
#define MR_VMDK_ISSUE_UNSUPPORTED   2u
#define MR_VMDK_ISSUE_PARENT        3u   /* disco padre: fuera del alcance */
#define MR_VMDK_ACCESS_RW           1u   /* mr_vmdk_extent.access */
#define MR_VMDK_ACCESS_RDONLY       2u
#define MR_VMDK_ACCESS_NOACCESS     3u
#define MR_VMDK_EXTENT_SPARSE       1u   /* mr_vmdk_extent.kind */
#define MR_VMDK_EXTENT_FLAT         2u
#define MR_VMDK_EXTENT_ZERO         3u
#define MR_VMDK_EXTENT_VMFS         4u
#define MR_VMDK_EXTENT_VMFSSPARSE   5u
#define MR_VMDK_EXTENT_VMFSRDM      6u
#define MR_VMDK_EXTENT_VMFSRAW      7u
#define MR_VMDK_EXTENT_SESPARSE     8u
#define MR_VMDK_EXTENT_NEEDS_FILE      1u   /* mr_vmdk_extent.flags: hay que aprobar un fichero */
#define MR_VMDK_EXTENT_HAS_FILE_NAME   2u   /* la línea declara un nombre de fichero */
#define MR_MAX_APPROVED_FILES 32768u

typedef struct mr_vmdk_extents_info {  /* 32 bytes */
    uint32_t struct_size;        /* = sizeof(mr_vmdk_extents_info), lo escribe el llamador */
    uint32_t extent_count;
    uint32_t required_count;     /* extensiones para las que hay que aprobar un fichero */
    uint32_t flags;              /* MR_VMDK_HAS_PARENT | MR_VMDK_OPENABLE */
    uint64_t virtual_size;       /* bytes (suma de las extensiones) */
    uint32_t issue_kind;         /* primer problema (MR_VMDK_ISSUE_*) */
    uint32_t reserved;
} mr_vmdk_extents_info;

typedef struct mr_vmdk_extent {  /* 48 bytes */
    uint32_t struct_size;        /* = sizeof(mr_vmdk_extent), lo escribe el llamador */
    uint32_t access;             /* MR_VMDK_ACCESS_* */
    uint32_t kind;               /* MR_VMDK_EXTENT_* */
    uint32_t flags;              /* MR_VMDK_EXTENT_NEEDS_FILE | MR_VMDK_EXTENT_HAS_FILE_NAME */
    uint64_t sectors;            /* sectores de 512 bytes */
    uint64_t offset;             /* sectores dentro del fichero (FLAT) */
    uint64_t start_sector;       /* primer sector virtual */
    uint32_t issue_kind;         /* MR_VMDK_ISSUE_* de esta extensión */
    uint32_t reserved;
} mr_vmdk_extent;

typedef struct mr_approved_file {  /* 40 bytes en 64 bits */
    uint32_t struct_size;        /* = sizeof(mr_approved_file), lo escribe el llamador */
    uint32_t reserved;           /* debe ser 0 */
    const uint8_t *name;         /* nombre declarado (UTF-8, coincidencia exacta) */
    size_t name_len;
    const uint8_t *path;         /* fichero elegido por el usuario (UTF-8) */
    size_t path_len;
} mr_approved_file;

mr_status mr_vmdk_extents_list(const uint8_t *path, size_t path_len, uint64_t *out_list);
mr_status mr_vmdk_extents_info(uint64_t list, mr_vmdk_extents_info *out);
/* Tipo de disco y extensiones por tipo (texto). */
mr_status mr_vmdk_extents_describe(uint64_t list, uint8_t *buf, size_t cap, size_t *out_len);
/* Primer problema que impide abrir el disco (cadena vacía si no hay ninguno). */
mr_status mr_vmdk_extents_issue(uint64_t list, uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_vmdk_extent_get(uint64_t list, uint32_t index, mr_vmdk_extent *out);
/* Nombre exactamente como lo declara el descriptor (cadena vacía en ZERO). */
mr_status mr_vmdk_extent_name(uint64_t list, uint32_t index,
                              uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_vmdk_extent_issue(uint64_t list, uint32_t index,
                               uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_vmdk_extents_free(uint64_t list);
/* flags: 0 o MR_OPEN_TOLERANT. files puede ser NULL con count = 0. Se cierra con mr_source_close. */
mr_status mr_source_open_vmdk(const uint8_t *path, size_t path_len, uint32_t sector_size,
                              uint32_t flags, const mr_approved_file *files, uint32_t count,
                              uint64_t *out_source);

/*
 * Borrados (M3, issue #23): registros MFT no en uso con sus atributos y entradas residuales de
 * los índices $I30 (espacio libre de los nodos, nodos libres según $BITMAP, índices de
 * directorios borrados y entradas caducadas), validadas de forma estricta y combinadas: una
 * entrada por fichero con todos sus orígenes. Una entrada solo residual nunca es recuperable.
 */
#define MR_NTFS_ENTRY_DELETED            16u  /* registro MFT no en uso (con o sin índice) */
#define MR_NTFS_ENTRY_RESIDUAL_REUSED    17u  /* solo índice; registro reutilizado: es de otro */
#define MR_NTFS_ENTRY_RESIDUAL_UNUSABLE  18u  /* solo índice; registro dañado...: record_state */
#define MR_NTFS_ENTRY_RESIDUAL_FREE      19u  /* solo índice; registro libre sin $FILE_NAME */

#define MR_NTFS_ORIGIN_MFT                     1u
#define MR_NTFS_ORIGIN_INDEX_STALE             2u   /* parte en uso de un índice vivo */
#define MR_NTFS_ORIGIN_INDEX_SLACK             4u   /* espacio libre de un nodo */
#define MR_NTFS_ORIGIN_INDEX_FREE_NODE         8u   /* nodo libre según $BITMAP */
#define MR_NTFS_ORIGIN_DELETED_DIRECTORY_INDEX 16u  /* índice de un directorio borrado */

#define MR_NTFS_RECOVERABLE_NOT_APPLICABLE 0u   /* directorio o sin $DATA */
#define MR_NTFS_RECOVERABLE_FULL           1u
#define MR_NTFS_RECOVERABLE_PARTIAL        2u
#define MR_NTFS_RECOVERABLE_NONE           3u

#define MR_NTFS_PARENT_LIVE     1u
#define MR_NTFS_PARENT_DELETED  2u
#define MR_NTFS_PARENT_ORPHAN   3u

#define MR_NTFS_DELETED_ENTRIES_TRUNCATED   1u   /* mr_ntfs_deleted_info.flags */
#define MR_NTFS_DELETED_BITMAP_UNUSABLE     2u
#define MR_NTFS_DELETED_CLAIMS_TRUNCATED    4u
#define MR_NTFS_DELETED_RESIDUAL_TRUNCATED  8u
#define MR_NTFS_DELETED_INDEX_UNREADABLE   16u   /* nodos de índice ilegibles (no se interpretan) */
#define MR_NTFS_DELETED_MFT_UNREADABLE     32u

#define MR_NTFS_DELETED_TEXT_NAME     0u
#define MR_NTFS_DELETED_TEXT_PATH     1u   /* ruta o "<huérfano N>/nombre" */
#define MR_NTFS_DELETED_TEXT_SUMMARY  2u   /* motivo de la recuperabilidad o estado residual */
#define MR_NTFS_DELETED_TEXT_ORIGINS  3u

typedef struct mr_ntfs_deleted_info {  /* 88 bytes */
    uint32_t struct_size;
    uint32_t flags;              /* MR_NTFS_DELETED_* */
    uint64_t records;
    uint64_t entry_count;
    uint64_t residual_only_count;
    uint64_t problem_count;      /* registros MFT no interpretables */
    uint64_t index_directories;
    uint64_t index_nodes;
    uint64_t index_nodes_unreadable;
    uint64_t index_free_nodes;
    uint64_t residual_accepted;
    uint64_t residual_rejected;  /* restos con estructura válida y referencia imposible */
} mr_ntfs_deleted_info;

typedef struct mr_ntfs_deleted_detail {  /* 48 bytes */
    uint32_t struct_size;
    uint32_t recoverability;     /* MR_NTFS_RECOVERABLE_* (flujo principal) */
    uint32_t origins;            /* MR_NTFS_ORIGIN_* */
    uint32_t parent_state;       /* MR_NTFS_PARENT_* */
    uint32_t stream_count;
    uint32_t index_ref_count;
    uint64_t clusters;           /* flujo principal: clústeres con contenido */
    uint64_t free_clusters;
    uint64_t possibly_overwritten_clusters;
} mr_ntfs_deleted_detail;

#define MR_NTFS_RECOVER_OVERWRITE          1u   /* mr_ntfs_recover_start: sustituir la salida */
#define MR_NTFS_RECOVER_RANGES_TRUNCATED   1u   /* mr_ntfs_recover_report.flags */
#define MR_NTFS_CLUSTER_FREE                1u
#define MR_NTFS_CLUSTER_OWNED               2u   /* owner = fichero vivo */
#define MR_NTFS_CLUSTER_ALLOCATED           3u
#define MR_NTFS_CLUSTER_UNKNOWN             4u
#define MR_NTFS_CLUSTER_SHARED_WITH_DELETED 5u   /* owner = el otro borrado */
#define MR_NTFS_NO_OWNER                    UINT64_MAX

typedef struct mr_ntfs_recover_report {  /* 56 bytes */
    uint32_t struct_size;
    uint32_t flags;
    uint64_t bytes;
    uint64_t untrusted_bytes;    /* patrón de relleno + posiblemente sobrescritos */
    uint64_t possibly_overwritten_bytes;
    uint64_t filled_bytes;
    uint32_t recoverability;     /* MR_NTFS_RECOVERABLE_* del flujo evaluado */
    uint32_t suspect_count;      /* mr_ntfs_recover_suspect */
    uint32_t sequence;
    uint32_t reserved;
} mr_ntfs_recover_report;

typedef struct mr_ntfs_suspect_range {  /* 48 bytes */
    uint32_t struct_size;
    uint32_t state;              /* MR_NTFS_CLUSTER_* */
    uint64_t offset;             /* bytes del flujo */
    uint64_t length;
    uint64_t lcn;
    uint64_t clusters;
    uint64_t owner;              /* registro o MR_NTFS_NO_OWNER */
} mr_ntfs_suspect_range;

/* Tarea: progreso = registros de las dos pasadas + entradas evaluadas + directorios. */
mr_status mr_ntfs_deleted_start(uint64_t volume, uint64_t *out_task);
mr_status mr_ntfs_deleted_result(uint64_t task, mr_ntfs_deleted_info *out);
/* state MR_NTFS_ENTRY_DELETED ... RESIDUAL_FREE; en una entrada solo residual, sequence es la de
 * la referencia del índice y found_sequence la actual del registro (0 si no se pudo leer). */
mr_status mr_ntfs_deleted_entry(uint64_t task, uint64_t index, mr_ntfs_entry *out);
mr_status mr_ntfs_deleted_detail(uint64_t task, uint64_t index, mr_ntfs_deleted_detail *out);
mr_status mr_ntfs_deleted_text(uint64_t task, uint64_t index, uint32_t field,
                               uint8_t *buf, size_t cap, size_t *out_len);
/* Recuperación de un borrado como tarea. Antes de lanzarla: ruta (como mr_ntfs_copy_start) y
 * registro (no en uso, con esa secuencia y con $FILE_NAME; si no, MR_ERR_INVALID_ARGUMENT). */
mr_status mr_ntfs_recover_start(uint64_t volume, uint64_t record, uint32_t sequence,
                                const uint8_t *stream, size_t stream_len,
                                const uint8_t *out_path, size_t out_path_len,
                                uint32_t flags, uint64_t *out_task);
mr_status mr_ntfs_recover_result(uint64_t task, mr_ntfs_recover_report *out);
mr_status mr_ntfs_recover_suspect(uint64_t task, uint32_t index, mr_ntfs_suspect_range *out);
/* index = UINT32_MAX: resumen de la recuperabilidad; si no, dueño del tramo sospechoso. */
mr_status mr_ntfs_recover_text(uint64_t task, uint32_t index,
                               uint8_t *buf, size_t cap, size_t *out_len);

/* ---------- Árbol virtual (#25) ---------- */

#define MR_VFS_BUILD_NO_DELETED   1u   /* sin borrados ni entradas de índice residuales */
#define MR_VFS_BUILD_NO_ORPHANS   2u   /* sin registros en uso no alcanzables desde la raíz */
#define MR_VFS_BUILD_NO_METADATA  4u   /* sin ficheros del sistema ([Metadatos]) */

typedef struct mr_vfs_build_options {  /* 32 bytes; los límites a 0 = por defecto */
    uint32_t struct_size;        /* = sizeof(mr_vfs_build_options) */
    uint32_t flags;              /* MR_VFS_BUILD_* */
    uint32_t max_nodes;          /* por defecto 16777216 */
    uint32_t max_depth;          /* por defecto 4096 (máximo 65535) */
    uint64_t max_name_units;     /* unidades UTF-16 de nombre en total; por defecto 2^29 */
    uint64_t reserved;
} mr_vfs_build_options;

#define MR_VFS_INFO_PARTIAL       1u   /* mr_vfs_info.flags: construcción no completa */

typedef struct mr_vfs_info {  /* 176 bytes */
    uint32_t struct_size;
    uint32_t flags;              /* MR_VFS_INFO_PARTIAL */
    uint64_t node_count;         /* el nodo 0 es la raíz */
    uint64_t files;
    uint64_t directories;
    uint64_t synthetic;
    uint64_t deleted;            /* entradas con MR_VFS_NODE_DELETED */
    uint64_t live;               /* nodos por categoría */
    uint64_t deleted_category;
    uint64_t orphan;
    uint64_t metadata;
    uint64_t found;              /* reservada (M6) */
    uint64_t raw;                /* reservada (M7) */
    uint64_t integro;            /* ficheros por estado de los datos */
    uint64_t integro_no_verificable;
    uint64_t parcial;
    uint64_t sobrescrito;
    uint64_t sin_datos;
    uint64_t no_disponible;
    uint64_t cifrado;
    uint64_t memory_bytes;       /* memoria de la arena */
    uint64_t name_units;
    uint32_t note_count;         /* mr_vfs_note_text */
    uint32_t reserved;
} mr_vfs_info;

#define MR_VFS_KIND_FILE          1u
#define MR_VFS_KIND_DIRECTORY     2u
#define MR_VFS_KIND_SYNTHETIC     3u   /* carpeta propia: [Metadatos], [Huérfanos]... */

#define MR_VFS_CAT_LIVE           1u
#define MR_VFS_CAT_DELETED        2u
#define MR_VFS_CAT_ORPHAN         3u
#define MR_VFS_CAT_METADATA       4u
#define MR_VFS_CAT_FOUND          5u   /* reservada (M6) */
#define MR_VFS_CAT_RAW            6u   /* reservada (M7) */

#define MR_VFS_NAME_STRUCTURE     1u   /* índice vivo o $FILE_NAME de un registro en uso */
#define MR_VFS_NAME_RESIDUAL      2u   /* entrada de índice residual */
#define MR_VFS_NAME_RECORD        3u   /* solo $FILE_NAME de un registro no en uso */
#define MR_VFS_NAME_SYNTHETIC     4u

/* Estado de los datos (solo MR_VFS_DATA_INTEGRO se presenta como íntegro). */
#define MR_VFS_DATA_NONE                   0u  /* directorios y carpetas sintéticas */
#define MR_VFS_DATA_INTEGRO                1u
#define MR_VFS_DATA_INTEGRO_NO_VERIFICABLE 2u  /* borrado, clústeres libres: procedencia no verificable */
#define MR_VFS_DATA_PARCIAL                3u
#define MR_VFS_DATA_SOBRESCRITO            4u
#define MR_VFS_DATA_SIN_DATOS              5u
#define MR_VFS_DATA_NO_DISPONIBLE          6u  /* registro dañado o flujo con error tipado */
#define MR_VFS_DATA_CIFRADO                7u  /* EFS */

/* mr_vfs_node.flags */
#define MR_VFS_NODE_DELETED               0x0001u
#define MR_VFS_NODE_SYSTEM                0x0002u
#define MR_VFS_NODE_NAME_LOSSY            0x0004u   /* unidades UTF-16 sueltas (ver _name_utf16) */
#define MR_VFS_NODE_TIMES_FROM_INDEX      0x0008u
#define MR_VFS_NODE_FROM_INDEX            0x0010u
#define MR_VFS_NODE_FROM_MFT              0x0020u
#define MR_VFS_NODE_RECORD_DAMAGED        0x0040u
#define MR_VFS_NODE_PARENT_REUSED         0x0080u
#define MR_VFS_NODE_CYCLE_CUT             0x0100u
#define MR_VFS_NODE_DUPLICATE_NAME        0x0200u
#define MR_VFS_NODE_ANOMALIES             0x0400u
#define MR_VFS_NODE_ASSESSMENT_TRUNCATED  0x0800u
#define MR_VFS_NODE_DIR_INCOMPLETE        0x1000u
#define MR_VFS_NODE_HARD_LINK             0x2000u

#define MR_VFS_NO_PARENT          UINT32_MAX
#define MR_VFS_NO_NAMESPACE       255u

typedef struct mr_vfs_node {  /* 128 bytes */
    uint32_t struct_size;
    uint32_t id;
    uint32_t parent;             /* MR_VFS_NO_PARENT en la raíz */
    uint32_t child_count;        /* mr_vfs_child */
    uint32_t kind;               /* MR_VFS_KIND_* */
    uint32_t category;           /* MR_VFS_CAT_* */
    uint32_t name_reliability;   /* MR_VFS_NAME_* */
    uint32_t data_state;         /* MR_VFS_DATA_* */
    uint32_t flags;              /* MR_VFS_NODE_* */
    uint32_t name_space;         /* 0 POSIX, 1 Win32, 2 DOS, 3 Win32 y DOS, MR_VFS_NO_NAMESPACE */
    uint32_t depth;              /* la raíz es 0 */
    uint32_t attributes;         /* atributos DOS */
    uint64_t size;
    uint64_t allocated_size;
    uint64_t created;            /* FILETIME UTC (0 = desconocida) */
    uint64_t modified;
    uint64_t changed;            /* cambio del registro (MFT) */
    uint64_t accessed;
    uint64_t record;             /* con has_origin: registro MFT y secuencia para abrirlo */
    uint64_t parent_record;      /* padre citado por el nombre */
    uint32_t sequence;
    uint32_t parent_sequence;
    uint32_t has_origin;         /* 0 en carpetas sintéticas */
    uint32_t reserved;
} mr_vfs_node;

#define MR_VFS_QUERY_RECURSIVE    1u   /* todo el subárbol (si no, los hijos directos) */
#define MR_VFS_QUERY_DELETED_ONLY 2u
#define MR_VFS_QUERY_FILES_ONLY   4u   /* directorios solo si llevan a un fichero visible */
#define MR_VFS_TIME_MODIFIED      0u
#define MR_VFS_TIME_CREATED       1u
#define MR_VFS_TIME_CHANGED       2u
#define MR_VFS_TIME_ACCESSED      3u

typedef struct mr_vfs_filter {  /* 56 bytes */
    uint32_t struct_size;
    uint32_t flags;              /* MR_VFS_QUERY_* */
    uint32_t categories;         /* máscara de 1 << MR_VFS_CAT_* (0 = todas) */
    uint32_t data_states;        /* máscara de 1 << MR_VFS_DATA_* (0 = todos; solo ficheros) */
    uint64_t size_min;           /* incluidos; 0 y UINT64_MAX = sin límite */
    uint64_t size_max;
    uint64_t time_min;           /* FILETIME incluidos; 0 y UINT64_MAX = sin límite */
    uint64_t time_max;
    uint32_t time_field;         /* MR_VFS_TIME_* */
    uint32_t reserved;
} mr_vfs_filter;

/* Tarea (progreso en milésimas por fase, 3000 en total). options puede ser NULL. */
mr_status mr_vfs_build_start(uint64_t volume, const mr_vfs_build_options *options,
                             uint64_t *out_task);
/* Handle nuevo del árbol terminado (sobrevive a la tarea). Límite superado: la tarea falla
 * (MR_ERR_TASK_FAILED con el detalle en mr_last_error). */
mr_status mr_vfs_build_result(uint64_t task, uint64_t *out_vfs);
mr_status mr_vfs_info(uint64_t vfs, mr_vfs_info *out);
mr_status mr_vfs_node(uint64_t vfs, uint32_t node, mr_vfs_node *out);
/* Hijos en orden determinista: reales y después sintéticos, por nombre sin mayúsculas. */
mr_status mr_vfs_child(uint64_t vfs, uint32_t node, uint32_t index, uint32_t *out_child);
/* UTF-8; las unidades UTF-16 sueltas aparecen como U+FFFD. */
mr_status mr_vfs_node_name(uint64_t vfs, uint32_t node, uint8_t *buf, size_t cap, size_t *out_len);
/* Unidades UTF-16 originales, sin terminador; cap y *out_len en unidades. */
mr_status mr_vfs_node_name_utf16(uint64_t vfs, uint32_t node, uint16_t *buf, size_t cap,
                                 size_t *out_len);
/* Ruta visible con los componentes escapados (docs/formatos/vfs.md). */
mr_status mr_vfs_node_path(uint64_t vfs, uint32_t node, uint8_t *buf, size_t cap, size_t *out_len);
/* No existe: MR_ERR_NOT_FOUND. */
mr_status mr_vfs_find(uint64_t vfs, const uint8_t *path, size_t path_len, uint32_t *out_node);
/* "<código>\n<nodo o vacío>\n<descripción>" */
mr_status mr_vfs_note_text(uint64_t vfs, uint32_t index, uint8_t *buf, size_t cap, size_t *out_len);
/* masks: reglas de nombre UTF-8 "regla;regla;!exclusión" (gana la primera que coincide). */
mr_status mr_vfs_query(uint64_t vfs, uint32_t start, const mr_vfs_filter *filter,
                       const uint8_t *masks, size_t masks_len, uint64_t *out_query);
mr_status mr_vfs_query_count(uint64_t query, uint64_t *out_count);
mr_status mr_vfs_query_get(uint64_t query, uint64_t index, uint32_t *out_node);
mr_status mr_vfs_query_free(uint64_t query);
mr_status mr_vfs_free(uint64_t vfs);

/* ---------- Recuperación (#26) ---------- */

/* Política de conflictos (mr_recover_options.conflict) y respuestas (mr_recover_answer). */
#define MR_RECOVER_CONFLICT_ASK             1u  /* preguntar (mr_recover_question) */
#define MR_RECOVER_CONFLICT_RENAME          2u  /* por defecto (0 = este): "nombre (2).ext" */
#define MR_RECOVER_CONFLICT_SKIP            3u
#define MR_RECOVER_CONFLICT_SKIP_IDENTICAL  4u  /* mismo tamaño y SHA-256: omitir (reanudar) */
#define MR_RECOVER_CONFLICT_OVERWRITE       5u  /* exige MR_RECOVER_CONFIRM_OVERWRITE */
#define MR_RECOVER_ANSWER_CANCEL            6u  /* solo como respuesta: cancelar */

/* mr_recover_options.flags */
#define MR_RECOVER_INCLUDE_REALLOCATED_BYTES 1u   /* bytes del disco en tramos posiblemente sobrescritos */
#define MR_RECOVER_NO_ALTERNATE_STREAMS      2u
#define MR_RECOVER_NO_TIMES                  4u
#define MR_RECOVER_NO_ATTRIBUTES             8u   /* sin solo lectura */
#define MR_RECOVER_NO_MARK_INCOMPLETE       16u   /* sin ficheros .mrbad */
#define MR_RECOVER_CREATE_EMPTY_DIRS        32u
#define MR_RECOVER_CONFIRM_OVERWRITE        64u   /* confirmación explícita de la sustitución */
#define MR_RECOVER_DELETED_ONLY            128u   /* filtro: solo entradas borradas */

#define MR_RECOVER_SPLIT_NEVER             UINT64_MAX

typedef struct mr_recover_options {  /* 48 bytes; todo a 0 salvo struct_size = por defecto */
    uint32_t struct_size;        /* = sizeof(mr_recover_options) */
    uint32_t flags;              /* MR_RECOVER_* */
    uint32_t conflict;           /* MR_RECOVER_CONFLICT_* (0 = renombrar) */
    uint32_t write_states;       /* estados que se escriben: 1 << MR_VFS_DATA_* (0 = íntegro,
                                    íntegro no verificable y parcial) */
    uint32_t categories;         /* filtro: 1 << MR_VFS_CAT_* (0 = vivo, borrado y huérfano) */
    uint32_t data_states;        /* filtro: 1 << MR_VFS_DATA_* (0 = todos) */
    uint64_t split_size;         /* 0 = automática (FAT32), MR_RECOVER_SPLIT_NEVER o tamaño de parte */
    uint8_t  fill[4];            /* patrón de relleno (0 0 0 0 = "BAD!"; regla de ADR-021) */
    uint32_t rename_limit;       /* 0 = 1000 */
    uint64_t reserved;           /* 0 */
} mr_recover_options;

#define MR_RECOVER_PROGRESS_QUESTION  1u  /* mr_recover_progress.flags: pregunta pendiente */

typedef struct mr_recover_progress {  /* 56 bytes */
    uint32_t struct_size;
    uint32_t flags;
    uint64_t files_done;
    uint64_t files_total;
    uint64_t bytes_done;         /* flujos principales; total de los metadatos, sin leer datos */
    uint64_t bytes_total;
    uint64_t untrusted_bytes;
    uint64_t errors;
} mr_recover_progress;

#define MR_RECOVER_QUESTION_DIRECTORY        1u
#define MR_RECOVER_QUESTION_DELETED          2u
#define MR_RECOVER_QUESTION_EXISTING_IS_DIR  4u
#define MR_RECOVER_QUESTION_TEXT_REQUESTED   0u  /* ruta relativa pedida en el destino */
#define MR_RECOVER_QUESTION_TEXT_EXISTING    1u  /* ruta del objeto que ya existe */

typedef struct mr_recover_question {  /* 40 bytes */
    uint32_t struct_size;
    uint32_t flags;              /* MR_RECOVER_QUESTION_* */
    uint64_t id;                 /* para mr_recover_answer */
    uint32_t node;               /* nodo del árbol virtual */
    uint32_t reserved;
    uint64_t existing_size;      /* UINT64_MAX si es un directorio o se desconoce */
    uint64_t new_size;
} mr_recover_question;

#define MR_RECOVER_STATUS_COMPLETE   1u
#define MR_RECOVER_STATUS_CANCELLED  2u
#define MR_RECOVER_STATUS_FAILED     3u   /* destino lleno u otro error que impide seguir */
#define MR_RECOVER_CAP_NAMED_STREAMS  1u
#define MR_RECOVER_CAP_CASE_SENSITIVE 2u
#define MR_RECOVER_CAP_MAX_FILE_SIZE  4u
#define MR_RECOVER_TEXT_JOURNAL       0u
#define MR_RECOVER_TEXT_DESTINATION   1u
#define MR_RECOVER_TEXT_REASON        2u

typedef struct mr_recover_report {  /* 200 bytes */
    uint32_t struct_size;
    uint32_t status;             /* MR_RECOVER_STATUS_* */
    uint64_t files_planned;
    uint64_t dirs_planned;
    uint64_t files_written;
    uint64_t dirs_created;
    uint64_t dirs_merged;
    uint64_t bytes_written;
    uint64_t untrusted_bytes;
    uint64_t filled_bytes;
    uint64_t written_integro;    /* ficheros escritos por estado final */
    uint64_t written_integro_no_verificable;
    uint64_t written_parcial;
    uint64_t written_sobrescrito;
    uint64_t written_other;
    uint64_t skipped_state;      /* omitidos por su estado (sobrescrito, sin datos...) */
    uint64_t skipped_conflict;
    uint64_t skipped_identical;
    uint64_t unsupported;        /* p. ej. cifrados (EFS) */
    uint64_t errors;
    uint64_t renamed;
    uint64_t long_paths;         /* rutas de más de 259 caracteres */
    uint64_t marked_incomplete;  /* ficheros .mrbad */
    uint64_t cancelled_files;
    uint32_t capabilities;       /* MR_RECOVER_CAP_* del destino */
    uint32_t exit_code;          /* 0 todo íntegro, 3 algo no íntegro, 1 errores (como la CLI) */
    uint64_t max_file_size;      /* con MR_RECOVER_CAP_MAX_FILE_SIZE */
} mr_recover_report;

/* Recupera los nodos (con sus descendientes) del árbol vfs, construido desde volume, en la carpeta
 * dest (se crea). masks: reglas de nombre "regla;!exclusión" (puede ser vacía); journal: diario
 * JSON Lines (vacío = <dest>/MemRescue-registro/recuperacion-*.jsonl; nunca se sustituye). El
 * destino nunca es ni está dentro del origen, sus segmentos o sus ficheros externos
 * (MR_ERR_INVALID_ARGUMENT) ni es un dispositivo (MR_ERR_PATH_REJECTED). Progreso de la tarea en
 * bytes; cancelada con resultado parcial. options puede ser NULL. */
mr_status mr_recover_start(uint64_t volume, uint64_t vfs, const uint32_t *nodes, size_t node_count,
                           const mr_recover_options *options,
                           const uint8_t *dest, size_t dest_len,
                           const uint8_t *masks, size_t masks_len,
                           const uint8_t *journal, size_t journal_len, uint64_t *out_task);
mr_status mr_recover_progress(uint64_t task, mr_recover_progress *out);
/* Ruta relativa en curso (UTF-8). */
mr_status mr_recover_current(uint64_t task, uint8_t *buf, size_t cap, size_t *out_len);
/* Pregunta pendiente (política MR_RECOVER_CONFLICT_ASK); ninguna: MR_ERR_NOT_FOUND. */
mr_status mr_recover_question(uint64_t task, mr_recover_question *out);
mr_status mr_recover_question_text(uint64_t task, uint64_t id, uint32_t which,
                                   uint8_t *buf, size_t cap, size_t *out_len);
/* decision: MR_RECOVER_CONFLICT_RENAME/SKIP/SKIP_IDENTICAL/OVERWRITE o MR_RECOVER_ANSWER_CANCEL;
 * apply_to_all 0 o 1. Pregunta que ya no está pendiente: MR_ERR_NOT_FOUND. */
mr_status mr_recover_answer(uint64_t task, uint64_t id, uint32_t decision, uint32_t apply_to_all);
mr_status mr_recover_result(uint64_t task, mr_recover_report *out);
/* which: MR_RECOVER_TEXT_JOURNAL, _DESTINATION o _REASON. */
mr_status mr_recover_result_text(uint64_t task, uint32_t which, uint8_t *buf, size_t cap,
                                 size_t *out_len);

/* ---- Informes de la recuperación (ampliación compatible de la ABI 3, issue #27, ADR-030) ----
 * Derivados del diario JSON Lines de una recuperación sin volver a leer el origen; formatos en
 * docs/formatos/informes.md. Llamadas síncronas (el llamador las lanza en segundo plano si quiere). */
#define MR_REPORT_FORMAT_TXT        1u  /* informe de texto (RC-10) */
#define MR_REPORT_FORMAT_CSV        2u  /* lista CSV RFC 4180, una fila por flujo (RC-11) */
#define MR_REPORT_FORMAT_HTML       3u  /* informe HTML autónomo, sin scripts (RC-10, RC-12) */
#define MR_REPORT_FORMAT_SECTORS    4u  /* lista de sectores: extensiones en disco (RC-13) */
#define MR_REPORT_FORMAT_LBA_INDEX  5u  /* las extensiones ordenadas por LBA del origen */
#define MR_REPORT_FORMAT_MAPFILE    6u  /* mapa de dominio de ddrescue (clonado parcial) */
#define MR_REPORT_FORMAT_LIST       7u  /* lista de texto de ancho fijo (RC-11) */
#define MR_REPORT_FORMAT_RANGES     8u  /* tramos no fiables con su LBA */

#define MR_REPORT_OVERWRITE           1u  /* mr_report_options.flags: sustituir la salida */
#define MR_REPORT_NO_BOM              2u  /* TXT y CSV sin marca BOM */
#define MR_REPORT_ALLOW_INCOMPLETE    4u  /* aceptar un diario sin línea «fin» */
#define MR_REPORT_NO_FORMULA_GUARD    8u  /* sin apóstrofo ante textos CSV que empiezan por = + - @ */

#define MR_REPORT_RUN_COMPLETE    1u  /* mr_report_result.run_status */
#define MR_REPORT_RUN_CANCELLED   2u
#define MR_REPORT_RUN_FAILED      3u
#define MR_REPORT_RUN_INCOMPLETE  4u  /* diario sin línea «fin» */

#define MR_REPORT_INTEGRITY_VERIFIED    1u  /* número de líneas y SHA-256 de «fin» comprobados */
#define MR_REPORT_INTEGRITY_LINES_ONLY  2u  /* diario sin resumen_sha256 (anterior a #27) */
#define MR_REPORT_INTEGRITY_UNVERIFIED  3u  /* sin línea «fin» */

#define MR_REPORT_HIT_FILLED          1u  /* mr_report_hit.flags: el tramo no fiable lleva relleno */
#define MR_REPORT_HIT_LIST_TRUNCATED  2u  /* listas del flujo truncadas en el diario */
#define MR_REPORT_HIT_UNTRUSTED       4u  /* algún sector consultado es de un tramo no fiable */

#define MR_REPORT_HIT_TEXT_PATH         0u  /* ruta virtual */
#define MR_REPORT_HIT_TEXT_DESTINATION  1u  /* ruta relativa escrita (vacía si no se escribió) */
#define MR_REPORT_HIT_TEXT_STREAM       2u  /* flujo (vacío = principal) */
#define MR_REPORT_HIT_TEXT_STATE        3u  /* estado del tramo no fiable (vacío si es fiable) */

typedef struct mr_report_options {  /* 24 bytes; NULL = valores por defecto */
    uint32_t struct_size;
    uint32_t flags;                 /* MR_REPORT_* */
    uint64_t generated_at;          /* fecha de generación, segundos desde 1970 UTC; 0 = ahora */
    uint64_t reserved;              /* 0 */
} mr_report_options;

typedef struct mr_report_result {   /* 72 bytes */
    uint32_t struct_size;
    uint32_t run_status;            /* MR_REPORT_RUN_* */
    uint32_t integrity;             /* MR_REPORT_INTEGRITY_* */
    uint32_t reserved;
    uint64_t lines;                 /* líneas del diario */
    uint64_t files;
    uint64_t directories;
    uint64_t rows;                  /* filas de datos escritas (en el mapa de dominio, bloques) */
    uint64_t untrusted_ranges;
    uint64_t ranges_without_lba;
    uint64_t truncated_lists;
} mr_report_result;

typedef struct mr_report_hit {      /* 56 bytes */
    uint32_t struct_size;
    uint32_t flags;                 /* MR_REPORT_HIT_* */
    uint64_t line;                  /* línea del diario */
    uint64_t offset;                /* extensión: desplazamiento y longitud en el flujo */
    uint64_t length;
    uint64_t lba_volume;
    uint64_t lba_source;
    uint64_t sectors;
} mr_report_hit;

/* Genera el informe format del diario journal en output: escritura atómica, nunca sobre el diario,
 * el origen que cita ni un dispositivo; sin MR_REPORT_OVERWRITE una salida existente es
 * MR_ERR_ALREADY_EXISTS. Diario truncado o retocado: MR_ERR_CORRUPT; de otra versión:
 * MR_ERR_UNSUPPORTED_FORMAT; en ambos casos no queda ninguna salida. options y out_result pueden
 * ser NULL. */
mr_status mr_report_generate(const uint8_t *journal, size_t journal_len, uint32_t format,
                             const uint8_t *output, size_t output_len,
                             const mr_report_options *options, mr_report_result *out_result);
/* Nombre de fichero por defecto (sin carpeta): diario sin .jsonl + sufijo del formato. */
mr_status mr_report_default_name(const uint8_t *journal, size_t journal_len, uint32_t format,
                                 uint8_t *buf, size_t cap, size_t *out_len);
/* Ficheros cuyas extensiones en disco ocupan los sectores [lba, lba + count) del origen. Valida el
 * diario entero. Más de 1 048 576 coincidencias: MR_ERR_INVALID_ARGUMENT. Handle de resultado. */
mr_status mr_report_lba_lookup(const uint8_t *journal, size_t journal_len, uint64_t lba,
                               uint64_t count, const mr_report_options *options,
                               uint64_t *out_hits);
mr_status mr_report_hits_count(uint64_t hits, uint64_t *out_count);
mr_status mr_report_hit_get(uint64_t hits, uint64_t index, mr_report_hit *out);
mr_status mr_report_hit_text(uint64_t hits, uint64_t index, uint32_t which,
                             uint8_t *buf, size_t cap, size_t *out_len);
mr_status mr_report_hits_free(uint64_t hits);

mr_status mr_task_status_get(uint64_t task, mr_task_status *out);
mr_status mr_task_cancel(uint64_t task);
mr_status mr_task_free(uint64_t task);

#ifdef __cplusplus
}
#endif
#endif /* MEMRESCUE_CORE_H */
