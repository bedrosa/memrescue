//! Pruebas del algoritmo de clonado con `FaultyDevice`: errores permanentes e intermitentes,
//! regiones dispersas, sentidos, saltos, reintentos desde el registro y, sobre todo, cortes a
//! mitad de copia (cancelación cooperativa y cortes bruscos del destino o del registro) seguidos
//! de reanudación, que deben dar exactamente el mismo destino y el mismo mapa que una copia sin
//! cortes.

use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mr_clone::engine::validate_options;
use mr_clone::{
    run, CloneError, CloneJob, CloneLog, CloneObserver, CloneOptions, CloneProgress, DestMeta,
    Direction, Geometry, LogStore, MemLog, MemTarget, NoObserver, Phase, RunOptions, RunStatus,
    SourceMeta, Status,
};
use mr_io::{BlockDevice, FaultyDevice, MemDevice};

/// Tramo del mapa `(inicio, fin, estado)`.
type Run = (u64, u64, Status);

/// Generador determinista (xorshift64*).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Contenido del origen: bytes pseudoaleatorios que nunca forman un patrón de relleno.
fn content(size: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    (0..size).map(|_| (r.next() >> 33) as u8 | 0x80).collect()
}

#[derive(Clone, Default)]
struct Faults {
    bad: BTreeSet<u64>,
    /// (LBA, fallos antes de leerse bien)
    flaky: Vec<(u64, u32)>,
    /// (LBA, sectores)
    sparse: Vec<(u64, u64)>,
}

fn device(data: &[u8], ss: u32, f: &Faults) -> FaultyDevice<MemDevice> {
    let mut d = FaultyDevice::new(MemDevice::new(data.to_vec(), ss).unwrap())
        .with_bad(f.bad.iter().copied());
    for &(l, n) in &f.flaky {
        d = d.with_flaky(l, n);
    }
    for &(l, n) in &f.sparse {
        d = d.with_sparse(l, n);
    }
    d
}

fn new_job(dev: &dyn BlockDevice, opts: CloneOptions) -> CloneJob {
    CloneJob::new(
        "prueba".into(),
        0,
        Geometry {
            size: dev.size(),
            sector_size: dev.sector_size(),
        },
        SourceMeta {
            path: "origen.img".into(),
            description: "prueba".into(),
            range: None,
        },
        DestMeta {
            path: "destino.img".into(),
            part_size: 0,
            parts: 1,
        },
        opts,
    )
    .unwrap()
}

/// Imagen que debe quedar según el mapa: datos donde está copiado (ceros en lo disperso), relleno
/// de ilegibles y de saltados donde corresponde y ceros en lo no intentado.
fn expected(data: &[u8], ss: u32, f: &Faults, log: &CloneLog) -> Vec<u8> {
    let ss = ss as usize;
    let mut out = vec![0u8; data.len()];
    for (s, e, st) in log.map.runs() {
        for u in s..e {
            let a = u as usize * ss;
            let b = (a + ss).min(data.len());
            let sparse = f.sparse.iter().any(|&(l, n)| u >= l && u < l + n);
            match st {
                Status::Finished if !sparse => out[a..b].copy_from_slice(&data[a..b]),
                Status::Finished | Status::NonTried => {}
                Status::Bad => fill(&mut out[a..b], log.options.bad_fill),
                Status::NonTrimmed | Status::NonScraped => {
                    fill(&mut out[a..b], log.options.skip_fill)
                }
            }
        }
    }
    out
}

fn fill(buf: &mut [u8], p: [u8; 4]) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = p[i % 4];
    }
}

/// Registro que, además de guardar, comprueba en cada guardado que es un mapfile y un registro
/// válidos y que todo lo que declara copiado ya está en el destino (el registro nunca se adelanta
/// al destino).
struct CheckingLog {
    inner: MemLog,
    target: Arc<Mutex<Vec<u8>>>,
    data: Vec<u8>,
    faults: Faults,
    ss: u32,
}

impl LogStore for CheckingLog {
    fn save(&mut self, text: &str) -> io::Result<()> {
        mr_clone::mapfile::parse(text).expect("el registro es un mapfile válido");
        let log = CloneLog::parse(text).expect("el registro se puede releer");
        let img = self.target.lock().unwrap().clone();
        let want = expected(&self.data, self.ss, &self.faults, &log);
        for (s, e, st) in log.map.runs() {
            if st == Status::NonTried {
                continue;
            }
            let (a, n) = log.geometry.span(s, e);
            let (a, b) = (a as usize, (a + n) as usize);
            let mut got = img.get(a..b.min(img.len())).unwrap_or(&[]).to_vec();
            got.resize(b - a, 0);
            assert_eq!(
                got,
                want[a..b],
                "tramo {s}..{e} {st:?} no está en el destino"
            );
        }
        self.inner.save(text)
    }
}

struct CancelAfter {
    steps: AtomicU64,
    limit: u64,
}

impl CloneObserver for CancelAfter {
    fn cancelled(&self) -> bool {
        self.steps.load(Ordering::Relaxed) >= self.limit
    }
    fn progress(&self, _p: &CloneProgress) {
        self.steps.fetch_add(1, Ordering::Relaxed);
    }
}

/// Copia sin cortes: destino y registro final.
fn clone_once(
    data: &[u8],
    ss: u32,
    f: &Faults,
    opts: &CloneOptions,
    threads: u8,
) -> (Vec<u8>, CloneLog, mr_clone::CloneSummary) {
    let dev = device(data, ss, f);
    let mut job = new_job(&dev, opts.clone());
    let mut target = MemTarget::default();
    let mut log = CheckingLog {
        inner: MemLog::default(),
        target: Arc::clone(&target.data),
        data: data.to_vec(),
        faults: f.clone(),
        ss,
    };
    let s = run(
        &mut job,
        &dev,
        &mut target,
        &mut log,
        &NoObserver,
        &RunOptions {
            threads,
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(s.status, RunStatus::Completed);
    let text = log.inner.last().unwrap();
    let parsed = CloneLog::parse(&text).unwrap();
    assert_eq!(&parsed, job.log());
    (target.bytes(), parsed, s)
}

fn opts(ss: u32) -> CloneOptions {
    CloneOptions::for_sector_size(ss)
}

#[test]
fn healthy_sources_are_copied_byte_for_byte_with_any_size() {
    for (ss, size) in [
        (512u32, 512 * 300),
        (512, 512 * 300 + 77),
        (4096, 4096 * 9 + 1),
    ] {
        let data = content(size, 7);
        for dir in [Direction::Forward, Direction::Reverse] {
            for threads in [1, 2] {
                let o = CloneOptions {
                    direction: dir,
                    block_sectors: 16,
                    ..opts(ss)
                };
                let (img, log, s) = clone_once(&data, ss, &Faults::default(), &o, threads);
                assert_eq!(img, data);
                assert!(s.complete());
                assert_eq!(log.map.run_count(), 1);
                assert_eq!(log.position.phase, Phase::Finished);
                assert_eq!(s.progress.read_errors, 0);
            }
        }
    }
}

#[test]
fn permanent_bad_sectors_end_exactly_as_bad_in_every_mode() {
    let ss = 512;
    let data = content(512 * 500, 3);
    let f = Faults {
        bad: [0u64, 5, 6, 7, 100, 101, 255, 256, 257, 300, 499]
            .into_iter()
            .chain(400..420)
            .collect(),
        ..Faults::default()
    };
    let mut reference: Option<(Vec<u8>, Vec<Run>)> = None;
    for dir in [Direction::Forward, Direction::Reverse] {
        for block in [1u32, 8, 64, 2048] {
            for jump in [0u64, 3, 50] {
                for threads in [1, 2] {
                    let o = CloneOptions {
                        direction: dir,
                        block_sectors: block,
                        jump_sectors: jump,
                        retry_passes: 2,
                        ..opts(ss)
                    };
                    let (img, log, s) = clone_once(&data, ss, &f, &o, threads);
                    let bad: BTreeSet<u64> = log
                        .map
                        .runs()
                        .filter(|r| r.2 == Status::Bad)
                        .flat_map(|r| r.0..r.1)
                        .collect();
                    assert_eq!(bad, f.bad, "{dir:?} {block} {jump}");
                    assert_eq!(log.map.count(Status::Finished), 500 - f.bad.len() as u64);
                    assert!(!s.complete());
                    assert_eq!(img, expected(&data, ss, &f, &log));
                    let runs: Vec<_> = log.map.runs().collect();
                    match &reference {
                        Some((ri, rr)) => {
                            assert_eq!(&img, ri);
                            assert_eq!(&runs, rr);
                        }
                        None => reference = Some((img, runs)),
                    }
                }
            }
        }
    }
}

#[test]
fn flaky_sectors_are_recovered_by_trimming_scraping_or_retries() {
    let ss = 512;
    let data = content(512 * 64, 11);
    // La lectura por bloques consume un fallo de cada sector intermitente del bloque. Después:
    // el 10 (1 fallo) lo lee el recorte; el 21 (2) y el 40 (4) fallan en el recorte (bordes) y
    // quedan ilegibles; el 21 se lee en el primer reintento y el 40 en el tercero.
    let f = Faults {
        flaky: vec![(10, 1), (21, 2), (40, 4)],
        ..Faults::default()
    };
    let o = CloneOptions {
        block_sectors: 64,
        retry_passes: 0,
        ..opts(ss)
    };
    let (_, log, _) = clone_once(&data, ss, &f, &o, 1);
    assert_eq!(log.map.status_at(10), Some(Status::Finished));
    assert_eq!(log.map.status_at(21), Some(Status::Bad));
    assert_eq!(log.map.status_at(40), Some(Status::Bad));
    assert_eq!(log.map.count(Status::Bad), 2);
    let o = CloneOptions {
        retry_passes: 3,
        ..o
    };
    let (img, log, s) = clone_once(&data, ss, &f, &o, 2);
    assert_eq!(log.map.count(Status::Bad), 0);
    assert_eq!(img, data);
    assert!(s.progress.recovered_sectors >= 3);
}

#[test]
fn sparse_regions_are_neither_read_nor_written() {
    let ss = 512;
    let data = content(512 * 128, 5);
    let f = Faults {
        sparse: vec![(16, 32), (100, 28)],
        bad: [10u64].into_iter().collect(),
        ..Faults::default()
    };
    let dev = device(&data, ss, &f);
    let mut job = new_job(
        &dev,
        CloneOptions {
            block_sectors: 8,
            ..opts(ss)
        },
    );
    let mut target = MemTarget::default();
    run(
        &mut job,
        &dev,
        &mut target,
        &mut MemLog::default(),
        &NoObserver,
        &RunOptions::default(),
    )
    .unwrap();
    assert!(dev.sectors_touched(16..48).is_empty());
    assert!(dev.sectors_touched(100..128).is_empty());
    let img = target.bytes();
    assert!(img[16 * 512..48 * 512].iter().all(|&b| b == 0));
    assert_eq!(img, expected(&data, ss, &f, job.log()));
}

/// Opciones, fallos y corte aleatorios para la prueba de propiedades.
fn random_case(r: &mut Rng, allow_flaky: bool) -> (u32, Vec<u8>, Faults, CloneOptions, u8) {
    let ss = if r.below(4) == 0 { 4096 } else { 512 };
    let sectors = 20 + r.below(300);
    let tail = if r.below(3) == 0 {
        r.below(u64::from(ss) - 1) + 1
    } else {
        0
    };
    let data = content((sectors * u64::from(ss) + tail) as usize, r.next());
    let units = sectors + u64::from(tail > 0);
    let mut f = Faults::default();
    for _ in 0..r.below(6) {
        let start = r.below(sectors);
        let len = 1 + r.below(12);
        f.bad.extend(start..(start + len).min(sectors));
    }
    if allow_flaky {
        for _ in 0..r.below(4) {
            let l = r.below(sectors);
            if !f.bad.contains(&l) && !f.flaky.iter().any(|x| x.0 == l) {
                f.flaky.push((l, 1 + r.below(4) as u32));
            }
        }
    }
    if r.below(3) == 0 {
        let s = r.below(sectors);
        let n = 1 + r.below((sectors - s).min(40));
        if !(s..s + n).any(|l| f.bad.contains(&l) || f.flaky.iter().any(|x| x.0 == l)) {
            f.sparse.push((s, n));
        }
    }
    let o = CloneOptions {
        direction: if r.below(2) == 0 {
            Direction::Forward
        } else {
            Direction::Reverse
        },
        block_sectors: [1u32, 4, 16, 64][r.below(4) as usize],
        jump_sectors: [0u64, 2, 10, 100][r.below(4) as usize],
        retry_passes: r.below(3) as u32,
        ..opts(ss)
    };
    assert!(units > 0);
    (ss, data, f, o, 1 + r.below(2) as u8)
}

/// Propiedad central (reanudación exacta, cancelación cooperativa): cortar la copia tras un número
/// aleatorio de pasos, varias veces, y reanudar desde el texto del registro da el mismo destino y
/// el mismo mapa que copiar sin cortes, también con sectores intermitentes.
#[test]
fn cooperative_cuts_at_random_points_resume_to_identical_output_and_map() {
    let mut r = Rng(0x5EED_0001);
    for case in 0..120 {
        let (ss, data, f, o, threads) = random_case(&mut r, true);
        let (want_img, want_log, _) = clone_once(&data, ss, &f, &o, threads);

        let dev = device(&data, ss, &f);
        let mut target = MemTarget::default();
        let mut log = MemLog::default();
        let mut job = new_job(&dev, o.clone());
        let mut resumes = 0;
        loop {
            let obs = CancelAfter {
                steps: AtomicU64::new(0),
                limit: 1 + r.below(40),
            };
            let run_opts = RunOptions {
                threads: 1 + r.below(2) as u8,
                checkpoint_steps: r.below(5),
                ..RunOptions::default()
            };
            let s = run(&mut job, &dev, &mut target, &mut log, &obs, &run_opts).unwrap();
            if s.status == RunStatus::Completed {
                break;
            }
            resumes += 1;
            // Reanudación: solo el texto del registro y el destino sobreviven.
            job = CloneJob::parse(&log.last().unwrap()).unwrap();
        }
        let final_log = CloneLog::parse(&log.last().unwrap()).unwrap();
        assert_eq!(target.bytes(), want_img, "caso {case} ({resumes} cortes)");
        assert_eq!(
            final_log.map.runs().collect::<Vec<_>>(),
            want_log.map.runs().collect::<Vec<_>>(),
            "caso {case}"
        );
        assert_eq!(final_log.position, want_log.position);
    }
}

/// Cortes bruscos: el destino o el registro fallan a mitad (como un apagado) y se reanuda desde el
/// último registro guardado; lo hecho después de ese registro se repite. Con errores permanentes
/// el resultado es idéntico al de una copia sin cortes.
#[test]
fn abrupt_cuts_resume_from_the_last_saved_log_to_identical_output_and_map() {
    let mut r = Rng(0x5EED_0002);
    for case in 0..120 {
        let (ss, data, f, o, threads) = random_case(&mut r, false);
        let (want_img, want_log, _) = clone_once(&data, ss, &f, &o, threads);

        let dev = device(&data, ss, &f);
        let shared = MemTarget::default();
        let mut log = MemLog::default();
        let mut job = new_job(&dev, o.clone());
        // El clonado empieza con un registro guardado (lo hace mr-api antes de leer).
        log.save(&job.render(0, true)).unwrap();
        let mut cuts = 0;
        loop {
            let mut target = MemTarget {
                data: Arc::clone(&shared.data),
                fail_after_writes: (r.below(2) == 0).then(|| r.below(30)),
                writes: 0,
            };
            log.fail_after_saves = (r.below(2) == 0).then(|| log.saves + r.below(4));
            let run_opts = RunOptions {
                threads: 1 + r.below(2) as u8,
                checkpoint_steps: 1 + r.below(6),
                ..RunOptions::default()
            };
            match run(
                &mut job,
                &dev,
                &mut target,
                &mut log,
                &NoObserver,
                &run_opts,
            ) {
                Ok(s) => {
                    assert_eq!(s.status, RunStatus::Completed);
                    break;
                }
                Err(CloneError::Target(_) | CloneError::LogSave(_)) => {
                    cuts += 1;
                    assert!(cuts < 1000, "caso {case}: no avanza");
                    job = CloneJob::parse(&log.last().unwrap()).unwrap();
                }
                Err(e) => panic!("caso {case}: {e}"),
            }
        }
        let final_log = CloneLog::parse(&log.last().unwrap()).unwrap();
        assert_eq!(shared.bytes(), want_img, "caso {case} ({cuts} cortes)");
        assert_eq!(
            final_log.map.runs().collect::<Vec<_>>(),
            want_log.map.runs().collect::<Vec<_>>()
        );
    }
}

/// CL-05: un clonado terminado con ilegibles se reanuda desde su registro con más reintentos; los
/// sectores que ahora se leen pasan a copiados con sus datos reales.
#[test]
fn bad_sectors_are_retried_from_a_finished_log() {
    let ss = 512;
    let data = content(512 * 64, 9);
    let f = Faults {
        // Falla en la lectura por bloques y en el recorte; se lee en el primer reintento.
        flaky: vec![(30, 2)],
        bad: [50u64].into_iter().collect(),
        ..Faults::default()
    };
    let dev = device(&data, ss, &f);
    let mut job = new_job(
        &dev,
        CloneOptions {
            retry_passes: 0,
            block_sectors: 8,
            ..opts(ss)
        },
    );
    let mut target = MemTarget::default();
    let mut log = MemLog::default();
    run(
        &mut job,
        &dev,
        &mut target,
        &mut log,
        &NoObserver,
        &RunOptions::default(),
    )
    .unwrap();
    assert_eq!(job.log().map.status_at(30), Some(Status::Bad));
    assert_eq!(&target.bytes()[30 * 512..30 * 512 + 4], b"BAD!");

    let mut job = CloneJob::parse(&log.last().unwrap()).unwrap();
    assert!(job.is_finished());
    job.set_retry_passes(1).unwrap();
    assert_eq!(job.log().position.phase, Phase::Retrying);
    let s = run(
        &mut job,
        &dev,
        &mut target,
        &mut log,
        &NoObserver,
        &RunOptions::default(),
    )
    .unwrap();
    assert_eq!(s.progress.recovered_sectors, 1);
    assert_eq!(job.log().map.status_at(30), Some(Status::Finished));
    assert_eq!(job.log().map.status_at(50), Some(Status::Bad));
    assert_eq!(target.bytes(), expected(&data, ss, &f, job.log()));
    assert_eq!(dev.reads_of(30), 3);
}

#[test]
fn invalid_options_and_foreign_sources_are_typed_errors() {
    let ss = 512;
    for o in [
        CloneOptions {
            block_sectors: 0,
            ..opts(ss)
        },
        CloneOptions {
            block_sectors: 1 << 20,
            ..opts(ss)
        },
        CloneOptions {
            bad_fill: [0; 4],
            ..opts(ss)
        },
        CloneOptions {
            skip_fill: *b"BAD!",
            ..opts(ss)
        },
        CloneOptions {
            retry_passes: 101,
            ..opts(ss)
        },
    ] {
        assert!(matches!(
            validate_options(&o, ss),
            Err(CloneError::InvalidOptions(_))
        ));
    }
    let data = content(512 * 8, 1);
    let dev = device(&data, ss, &Faults::default());
    let mut job = new_job(&dev, opts(ss));
    let other = device(&data[..512 * 7], ss, &Faults::default());
    let r = run(
        &mut job,
        &other,
        &mut MemTarget::default(),
        &mut MemLog::default(),
        &NoObserver,
        &RunOptions::default(),
    );
    assert!(matches!(r, Err(CloneError::Mismatch(_))));
    let r = run(
        &mut job,
        &dev,
        &mut MemTarget::default(),
        &mut MemLog::default(),
        &NoObserver,
        &RunOptions {
            threads: 3,
            ..RunOptions::default()
        },
    );
    assert!(matches!(r, Err(CloneError::InvalidOptions(_))));
}

/// La exportación de rangos no copiados y el mapa de validez cuentan lo mismo que el mapa.
#[test]
fn exports_agree_with_the_map() {
    let ss = 512;
    let data = content(512 * 100, 2);
    let f = Faults {
        bad: (40..45).chain([90]).collect(),
        ..Faults::default()
    };
    let (_, log, _) = clone_once(&data, ss, &f, &opts(ss), 1);
    let v = log.map.validity_map();
    assert_eq!(v.count(mr_io::SectorState::Unreadable), 6);
    assert_eq!(v.count(mr_io::SectorState::Read), 94);
    let text = mr_clone::ranges::render(&log);
    assert!(text.contains("40;5;20480;2560;ilegible;40\r\n"));
    assert!(text.contains("90;1;46080;512;ilegible;90\r\n"));
    let mf = mr_clone::mapfile::parse(&log.render(0, false)).unwrap();
    assert_eq!(mf.bytes(Status::Bad), 6 * 512);
    assert_eq!(mf.sector_runs(&[Status::Bad], 512), vec![(40, 5), (90, 1)]);
}
