//! Pruebas de la frontera C de los informes (#27) sobre diarios sintéticos
//! (`mr_report::synth`): estructuras, formatos, política de salida, diarios retocados, opciones y
//! consulta inversa por LBA con su handle.

use super::*;

#[test]
fn report_structs_match_header() {
    assert_eq!(std::mem::size_of::<MrReportOptions>(), 24);
    assert_eq!(std::mem::size_of::<MrReportResult>(), 72);
    assert_eq!(std::mem::size_of::<MrReportHit>(), 56);
    assert_eq!(std::mem::offset_of!(MrReportOptions, generated_at), 8);
    assert_eq!(std::mem::offset_of!(MrReportResult, lines), 16);
    assert_eq!(std::mem::offset_of!(MrReportResult, truncated_lists), 64);
    assert_eq!(std::mem::offset_of!(MrReportHit, line), 8);
    assert_eq!(std::mem::offset_of!(MrReportHit, sectors), 48);
}

fn last_error() -> String {
    let mut buf = vec![0u8; 4096];
    let mut n = 0usize;
    unsafe { mr_last_error(buf.as_mut_ptr(), buf.len(), &mut n) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

fn string(f: impl Fn(*mut u8, usize, *mut usize) -> i32) -> Result<String, i32> {
    let mut n = 0usize;
    let rc = f(std::ptr::null_mut(), 0, &mut n);
    if rc != MR_ERR_BUFFER_TOO_SMALL {
        return Err(rc);
    }
    let mut buf = vec![0u8; n + 1];
    let rc = f(buf.as_mut_ptr(), buf.len(), &mut n);
    if rc != MR_OK {
        return Err(rc);
    }
    buf.truncate(n);
    Ok(String::from_utf8(buf).unwrap())
}

/// Diario sintético de 10 ficheros con 2 tramos ilegibles cada uno.
fn journal(dir: &std::path::Path) -> std::path::PathBuf {
    let p = dir.join("diario.jsonl");
    let mut f = std::fs::File::create(&p).unwrap();
    mr_api::mr_report::synth::write_journal(&mut f, 10, 2, "completa").unwrap();
    p
}

fn opts(flags: u32) -> MrReportOptions {
    MrReportOptions {
        struct_size: std::mem::size_of::<MrReportOptions>() as u32,
        flags,
        generated_at: 1_767_225_600,
        reserved: 0,
    }
}

fn generate(j: &str, format: u32, out: &str, o: Option<&MrReportOptions>) -> (i32, MrReportResult) {
    let mut r = MrReportResult {
        struct_size: std::mem::size_of::<MrReportResult>() as u32,
        ..MrReportResult::default()
    };
    let rc = unsafe {
        mr_report_generate(
            j.as_ptr(),
            j.len(),
            format,
            out.as_ptr(),
            out.len(),
            o.map_or(std::ptr::null(), |o| o as *const _),
            &mut r,
        )
    };
    (rc, r)
}

#[test]
fn every_format_through_the_abi_with_the_output_policy() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    let js = j.to_str().unwrap();
    for f in 1..=8u32 {
        let out = dir.path().join(format!("salida{f}"));
        let os = out.to_str().unwrap();
        let (rc, r) = generate(js, f, os, Some(&opts(0)));
        assert_eq!(rc, MR_OK, "{f}: {}", last_error());
        assert_eq!(r.run_status, MR_REPORT_RUN_COMPLETE);
        assert_eq!(r.integrity, MR_REPORT_INTEGRITY_VERIFIED);
        assert_eq!((r.lines, r.files, r.untrusted_ranges), (12, 10, 20));
        assert!(out.exists());
        // Sin MR_REPORT_OVERWRITE no se sustituye; con él, sí.
        assert_eq!(generate(js, f, os, Some(&opts(0))).0, MR_ERR_ALREADY_EXISTS);
        assert_eq!(
            generate(js, f, os, Some(&opts(MR_REPORT_OVERWRITE))).0,
            MR_OK
        );
    }
    // Filas: lista de sectores 10 extensiones, tramos 20; sin BOM con el indicador.
    let out = dir.path().join("s.csv");
    let (rc, r) = generate(js, MR_REPORT_FORMAT_SECTORS, out.to_str().unwrap(), None);
    assert_eq!(rc, MR_OK);
    assert_eq!(r.rows, 10);
    let out = dir.path().join("t.csv");
    let (rc, r) = generate(
        js,
        MR_REPORT_FORMAT_RANGES,
        out.to_str().unwrap(),
        Some(&opts(MR_REPORT_NO_BOM)),
    );
    assert_eq!(rc, MR_OK);
    assert_eq!(r.rows, 20);
    assert!(std::fs::read(&out).unwrap().starts_with(b"linea,"));
    // Nunca sobre el diario, ni con MR_REPORT_OVERWRITE.
    assert_ne!(
        generate(js, 1, js, Some(&opts(MR_REPORT_OVERWRITE))).0,
        MR_OK
    );
    // Diario retocado: MR_ERR_CORRUPT y sin salida; otra versión: MR_ERR_UNSUPPORTED_FORMAT.
    let raw = std::fs::read_to_string(&j).unwrap();
    let bad = dir.path().join("retocado.jsonl");
    std::fs::write(&bad, raw.replacen("\"f3.bin\"", "\"f4.bin\"", 1)).unwrap();
    let out = dir.path().join("retocado.txt");
    let (rc, _) = generate(bad.to_str().unwrap(), 1, out.to_str().unwrap(), None);
    assert_eq!(rc, MR_ERR_CORRUPT, "{}", last_error());
    assert!(!out.exists());
    std::fs::write(&bad, raw.replacen("\"version\":1", "\"version\":9", 1)).unwrap();
    let (rc, _) = generate(bad.to_str().unwrap(), 1, out.to_str().unwrap(), None);
    assert_eq!(rc, MR_ERR_UNSUPPORTED_FORMAT);
    // Argumentos no válidos.
    let os = dir.path().join("x.txt");
    let os = os.to_str().unwrap();
    assert_eq!(generate(js, 0, os, None).0, MR_ERR_INVALID_ARGUMENT);
    assert_eq!(generate(js, 9, os, None).0, MR_ERR_INVALID_ARGUMENT);
    assert_eq!(
        generate(js, 1, os, Some(&opts(64))).0,
        MR_ERR_INVALID_ARGUMENT
    );
    let mut wrong = opts(0);
    wrong.struct_size = 16;
    assert_eq!(generate(js, 1, os, Some(&wrong)).0, MR_ERR_INVALID_ARGUMENT);
    assert_eq!(generate("", 1, os, None).0, MR_ERR_INVALID_ARGUMENT);
    // Nombre por defecto.
    let name = string(|b, c, n| unsafe {
        mr_report_default_name(js.as_ptr(), js.len(), MR_REPORT_FORMAT_LIST, b, c, n)
    })
    .unwrap();
    assert_eq!(name, "diario-lista.txt");
}

#[test]
fn lba_lookup_handle() {
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    let js = j.to_str().unwrap();
    // Fichero 0: LBA del volumen 72 (orden inverso: 8 · 9), del origen 2120; ilegibles 2120, 2121.
    let mut h = 0u64;
    let rc =
        unsafe { mr_report_lba_lookup(js.as_ptr(), js.len(), 2121, 2, std::ptr::null(), &mut h) };
    assert_eq!(rc, MR_OK, "{}", last_error());
    let mut n = 0u64;
    assert_eq!(unsafe { mr_report_hits_count(h, &mut n) }, MR_OK);
    assert_eq!(n, 1);
    let mut hit = MrReportHit {
        struct_size: std::mem::size_of::<MrReportHit>() as u32,
        ..MrReportHit::default()
    };
    assert_eq!(unsafe { mr_report_hit_get(h, 0, &mut hit) }, MR_OK);
    assert_eq!((hit.lba_volume, hit.lba_source, hit.sectors), (72, 2120, 8));
    assert_eq!((hit.offset, hit.length, hit.line), (0, 4096, 2));
    assert_eq!(
        hit.flags,
        MR_REPORT_HIT_UNTRUSTED | MR_REPORT_HIT_FILLED,
        "sector ilegible"
    );
    let text = |which: u32| string(|b, c, n| unsafe { mr_report_hit_text(h, 0, which, b, c, n) });
    assert_eq!(text(MR_REPORT_HIT_TEXT_PATH).unwrap(), "/d0/f0.bin");
    assert_eq!(text(MR_REPORT_HIT_TEXT_DESTINATION).unwrap(), "d0/f0.bin");
    assert_eq!(text(MR_REPORT_HIT_TEXT_STATE).unwrap(), "unreadable");
    assert_eq!(
        text(MR_REPORT_HIT_TEXT_STREAM).unwrap(),
        "",
        "flujo principal"
    );
    assert_eq!(text(9), Err(MR_ERR_INVALID_ARGUMENT));
    assert_eq!(
        unsafe { mr_report_hit_get(h, 1, &mut hit) },
        MR_ERR_OUT_OF_RANGE
    );
    assert_eq!(mr_report_hits_free(h), MR_OK);
    assert_eq!(mr_report_hits_free(h), MR_ERR_INVALID_HANDLE);
    // Un sector fiable del mismo fichero: sin indicador de tramo no fiable.
    let rc =
        unsafe { mr_report_lba_lookup(js.as_ptr(), js.len(), 2127, 1, std::ptr::null(), &mut h) };
    assert_eq!(rc, MR_OK);
    assert_eq!(unsafe { mr_report_hit_get(h, 0, &mut hit) }, MR_OK);
    assert_eq!(hit.flags, 0);
    assert_eq!(mr_report_hits_free(h), MR_OK);
    // Recuento 0: argumento no válido.
    let rc = unsafe { mr_report_lba_lookup(js.as_ptr(), js.len(), 0, 0, std::ptr::null(), &mut h) };
    assert_eq!(rc, MR_ERR_INVALID_ARGUMENT);
}
