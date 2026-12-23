//! Diarios sintéticos válidos (versión 1, con `resumen_sha256` y `extensiones`) para las pruebas
//! de escala y de memoria: se escriben en flujo sin recuperar nada. Cada fichero `i` tiene un flujo
//! principal de 4096 bytes en una extensión en la LBA del volumen `8 (files - 1 - i)` (en disco en
//! orden inverso; el volumen empieza en la LBA 2048); con `ranges_per_file > 0`, ese número de
//! tramos `unreadable` de 512 bytes con LBA (estado `parcial`, ámbito `escrito_con_relleno`); si
//! no, `integro` con ámbito `contenido`.

use std::io::Write;

use mr_common::{HashAlgorithm, MultiHasher};

/// Escribe un diario de `files` ficheros (más la cabecera y `fin`) con estado final `status`
/// (`completa`, `cancelada` o `fallida`). Devuelve el número de líneas.
pub fn write_journal(
    w: &mut dyn Write,
    files: u64,
    ranges_per_file: u32,
    status: &str,
) -> std::io::Result<u64> {
    let mut h = MultiHasher::new(&[HashAlgorithm::Sha256]);
    let mut lines = 0u64;
    let mut emit = |w: &mut dyn Write, s: &str, h: &mut MultiHasher| -> std::io::Result<()> {
        let mut b = Vec::with_capacity(s.len() + 1);
        b.extend_from_slice(s.as_bytes());
        b.push(b'\n');
        w.write_all(&b)?;
        h.update(&b);
        lines += 1;
        Ok(())
    };
    emit(
        w,
        &format!(
            "{{\"tipo\":\"cabecera\",\"version\":1,\"motor\":\"0.0.0\",\"id\":\"0\",\
             \"inicio\":\"2026-01-01T00:00:00Z\",\"origen\":{{\"ruta\":\"\",\"descripcion\":\
             \"sintético\",\"tamano\":{},\"tamano_sector\":512,\"lba_volumen\":2048,\
             \"sistema_archivos\":\"ntfs\",\"tamano_cluster\":4096}},\"destino\":{{\"raiz\":\
             \"D:\\\\r\",\"flujos_con_nombre\":true,\"distingue_mayusculas\":false,\
             \"tamano_maximo_fichero\":null,\"capacidades\":\"opciones\"}},\"opciones\":{{\
             \"conflictos\":\"renombrar\",\"estados_escritos\":[\"integro\",\
             \"integro_no_verificable\",\"parcial\"],\"incluir_bytes_reasignados\":false,\
             \"relleno\":\"42414421\",\"flujos_alternativos\":true,\"fechas\":true,\
             \"atributos\":true,\"marcar_incompletos\":true,\"division\":\"auto\",\
             \"limite_renombrados\":1000,\"crear_directorios_vacios\":false}},\
             \"seleccion\":[{{\"nodo\":0,\"ruta\":\"/\"}}],\"filtro\":{{\"categorias\":[],\
             \"estados\":[],\"solo_borrados\":false,\"reglas\":\"\",\"tamano_min\":null,\
             \"tamano_max\":null,\"campo_fecha\":\"modificacion\",\"fecha_min\":null,\
             \"fecha_max\":null}},\"plan\":{{\"ficheros\":{files},\"directorios\":0,\
             \"bytes\":{}}}}}",
            (files * 8 + 4096) * 512,
            files * 4096
        ),
        &mut h,
    )?;
    let n = u64::from(ranges_per_file.min(8));
    for i in 0..files {
        let bad = n * 512;
        let ranges: Vec<String> = (0..n)
            .map(|k| {
                let lba = (files - 1 - i) * 8 + k;
                format!(
                    "{{\"desplazamiento\":{},\"longitud\":512,\"estado\":\"unreadable\",\
                     \"relleno\":true,\"lba\":{lba},\"lba_origen\":{},\"sectores\":1}}",
                    k * 512,
                    lba + 2048
                )
            })
            .collect();
        let (state, scope) = if n > 0 {
            ("parcial", "escrito_con_relleno")
        } else {
            ("integro", "contenido")
        };
        let line = format!(
            "{{\"tipo\":\"fichero\",\"nodo\":{node},\"ruta_virtual\":\"/d{d}/f{i}.bin\",\
             \"nombre\":\"f{i}.bin\",\"nombre_utf16\":null,\"nombre_cambiado\":false,\
             \"nombre_recortado\":false,\"categoria\":\"vivo\",\"borrado\":false,\
             \"origen_nombre\":\"estructura\",\"indicadores\":[],\"registro\":{node},\
             \"secuencia\":1,\"tamano\":4096,\"tiempos\":{{\"creacion_filetime\":0,\
             \"creacion\":null,\"modificacion_filetime\":0,\"modificacion\":null,\
             \"cambio_filetime\":0,\"cambio\":null,\"acceso_filetime\":0,\"acceso\":null}},\
             \"atributos\":32,\"destino\":\"d{d}/f{i}.bin\",\"ruta_larga\":false,\
             \"estado_inicial\":\"{state}\",\"estado\":\"{state}\",\"accion\":\"escrito\",\
             \"conflicto\":null,\"flujos\":[{{\"nombre\":\"\",\"destino\":\"d{d}/f{i}.bin\",\
             \"forma\":\"principal\",\"tamano\":4096,\"bytes_escritos\":4096,\
             \"bytes_por_estado\":{{\"data\":{data},\"sparse\":0,\"uninitialized\":0,\
             \"unreadable\":{bad},\"unmapped\":0,\"outside_source\":0,\"corrupt\":0,\
             \"possibly_overwritten\":0}},\"bytes_no_fiables\":{bad},\"bytes_relleno\":{bad},\
             \"tramos_no_fiables\":[{ranges}],\"tramos_truncados\":false,\"hashes\":{{\
             \"ambito\":\"{scope}\",\"crc32\":\"{i:08x}\",\"md5\":\"{i:032x}\",\
             \"sha1\":\"{i:040x}\",\"sha256\":\"{i:064x}\"}},\"partes\":null,\"error\":null,\
             \"extensiones\":[{{\"desplazamiento\":0,\"longitud\":4096,\"lba\":{x},\
             \"lba_origen\":{xs},\"sectores\":8}}],\"extensiones_truncadas\":false}}],\
             \"marca_incompleto\":null,\"fechas_aplicadas\":true,\"error\":null}}",
            x = (files - 1 - i) * 8,
            xs = (files - 1 - i) * 8 + 2048,
            node = i + 1,
            d = i / 1000,
            data = 4096 - bad,
            ranges = ranges.join(","),
        );
        emit(w, &line, &mut h)?;
    }
    let digest = h
        .finish()
        .into_iter()
        .next()
        .map(|(_, x)| x)
        .unwrap_or_default();
    let total = lines + 1;
    let end = format!(
        "{{\"tipo\":\"fin\",\"estado\":\"{status}\",\"fin\":\"2026-01-01T00:00:01Z\",\
         \"motivo\":null,\"totales\":{{\"ficheros_planificados\":{files},\
         \"ficheros_escritos\":{files},\"escritos_por_estado\":{{}}}},\"lineas\":{total},\
         \"resumen_sha256\":\"{digest}\"}}\n"
    );
    w.write_all(end.as_bytes())?;
    Ok(total)
}
