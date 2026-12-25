//! `verify` sobre imágenes EWF-E01 cuyos errores de adquisición no se conocen: código 3 y campo en
//! el JSON (nunca se dan por buenos los datos que pueden ser relleno del adquirente).

use mr_api::ewf::parse::adler32;
use std::path::Path;
use std::process::Command;

fn with_sum(mut b: Vec<u8>) -> Vec<u8> {
    let s = adler32(&b);
    b.extend_from_slice(&s.to_le_bytes());
    b
}

fn section(f: &mut Vec<u8>, kind: &str, data: &[u8], last: bool) {
    let off = f.len() as u64;
    let size = 76 + data.len() as u64;
    let mut d = vec![0u8; 72];
    d[..kind.len()].copy_from_slice(kind.as_bytes());
    d[16..24].copy_from_slice(&(if last { off } else { off + size }).to_le_bytes());
    d[24..32].copy_from_slice(&(if last { 0 } else { size }).to_le_bytes());
    f.extend_from_slice(&with_sum(d));
    f.extend_from_slice(data);
}

/// E01 de un trozo de 4 KiB sin comprimir con error2 (sector 2) y el MD5 de `media`.
fn image(media: &[u8; 4096], md5: &[u8]) -> Vec<u8> {
    let mut f = b"EVF\x09\x0d\x0a\xff\x00\x01\x01\x00\x00\x00".to_vec();
    let mut v = vec![0u8; 1048];
    v[0] = 1;
    v[4] = 1; // trozos
    v[8] = 8; // sectores por trozo
    v[12..16].copy_from_slice(&512u32.to_le_bytes());
    v[16] = 8; // sectores
    section(&mut f, "volume", &with_sum(v), false);
    let base = f.len() as u64;
    section(&mut f, "sectors", &with_sum(media.to_vec()), false);
    let mut t = vec![0u8; 20];
    t[0] = 1;
    t[8..16].copy_from_slice(&base.to_le_bytes());
    let mut t = with_sum(t);
    t.extend_from_slice(&with_sum(76u32.to_le_bytes().to_vec()));
    section(&mut f, "table", &t, false);
    section(&mut f, "table2", &t, false);
    let mut h = vec![0u8; 516];
    h[0] = 1;
    let mut e = with_sum(h);
    e.extend_from_slice(&with_sum(vec![2, 0, 0, 0, 1, 0, 0, 0]));
    section(&mut f, "error2", &e, false);
    let mut h = md5.to_vec();
    h.resize(32, 0);
    section(&mut f, "hash", &with_sum(h), false);
    section(&mut f, "done", &[], true);
    f
}

fn run(p: &Path, args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_memrescue-cli"))
        .arg(args[0])
        .arg(p)
        .args(&args[1..])
        .output()
        .unwrap();
    (
        o.status.code().unwrap(),
        String::from_utf8(o.stdout).unwrap(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn unknown_acquisition_errors_reach_the_exit_code_and_the_json() {
    let dir = tempfile::tempdir().unwrap();
    let media = [0u8; 4096];
    let mut h = mr_common::MultiHasher::new(&[mr_common::HashAlgorithm::Md5]);
    h.update(&media);
    let text = h.finish()[0].1.clone();
    let md5: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    let good = image(&media, &md5);
    let p = dir.path().join("a.E01");
    std::fs::write(&p, &good).unwrap();
    let (code, out, err) = run(&p, &["verify", "--stored-hashes", "--json"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        out.contains("\"acquisition_error_sectors\":1,\"acquisition_errors_unknown\":false"),
        "{out}"
    );
    // El sector que el adquirente no leyó es ilegible.
    let (code, out, _) = run(&p, &["verify", "--json"]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("\"bad_ranges\":[[2,1]]"), "{out}");
    assert!(
        out.contains("\"acquisition_errors_unknown\":false"),
        "{out}"
    );

    // error2 dañada: el MD5 coincide y todos los trozos se leen, pero uno es relleno.
    let mut bad = good;
    let at = bad.windows(6).position(|w| w == b"error2").unwrap() + 76;
    bad[at] ^= 0x40;
    std::fs::write(&p, &bad).unwrap();
    for args in [
        &["verify", "--tolerant", "--stored-hashes", "--json"][..],
        &["verify", "--tolerant", "--json"],
        &["hash", "--tolerant"],
        &["verify", "--tolerant", "--range", "0:2", "--json"],
    ] {
        let (code, out, err) = run(&p, args);
        assert_eq!(code, 3, "{args:?}: {out}{err}");
        assert!(err.contains("errores de adquisición"), "{args:?}: {err}");
        if args.contains(&"--json") {
            assert!(
                out.contains("\"acquisition_errors_unknown\":true"),
                "{args:?}: {out}"
            );
        }
    }
}
