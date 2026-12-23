//! Pruebas del oráculo GNU ddrescue / ddrescuelog (ADR-040). Se ejecutan solo en el workflow
//! `clone-ddrescue.yml`, en un ejecutor Linux desechable, con la variable `MR_CLONE_ORACLE_DIR`
//! apuntando a la carpeta de trabajo que prepara `tests/generators/clone/make_source.py`:
//!
//! - `oracle_produce`: clona `source.img` simulando ilegibles los sectores de `bad.txt` y deja
//!   imágenes y registros (`ours-*.img`, `ours-*.mapfile`) que el workflow valida con
//!   ddrescuelog y compara con lo que produce GNU ddrescue sobre un dispositivo device-mapper con
//!   esos mismos sectores en error. `ours-cut.*` es un clonado cancelado a mitad, que el workflow
//!   reanuda con GNU ddrescue usando el registro como mapfile.
//! - `oracle_import`: importa cada mapfile de GNU ddrescue de `import/` y escribe, por cada tipo
//!   de bloque, la lista de sectores (`<mapfile>.<código>.txt`) que el workflow compara con
//!   `ddrescuelog --list-blocks`.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mr_clone::{
    run, CloneJob, CloneObserver, CloneOptions, CloneProgress, DestMeta, Direction, Geometry,
    LogStore, PartedFiles, RunOptions, SourceMeta, Status,
};
use mr_io::{BlockDevice, FaultyDevice, ImageFile};

fn dir() -> PathBuf {
    PathBuf::from(std::env::var("MR_CLONE_ORACLE_DIR").expect("MR_CLONE_ORACLE_DIR"))
}

struct FileLog(PathBuf);

impl LogStore for FileLog {
    fn save(&mut self, text: &str) -> io::Result<()> {
        use std::io::Write as _;
        let tmp = self.0.with_extension("mapfile.tmp");
        let mut f = File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &self.0)
    }
}

struct CancelAfter(AtomicU64, u64);

impl CloneObserver for CancelAfter {
    fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed) >= self.1
    }
    fn progress(&self, _: &CloneProgress) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn clone_to(
    src: &dyn BlockDevice,
    name: &str,
    opts: CloneOptions,
    obs: &dyn CloneObserver,
) -> CloneJob {
    let d = dir();
    let img = d.join(format!("ours-{name}.img"));
    let mut job = CloneJob::new(
        mr_clone::log::new_id(),
        0,
        Geometry {
            size: src.size(),
            sector_size: src.sector_size(),
        },
        SourceMeta {
            path: "source.img".into(),
            description: "oráculo".into(),
            range: None,
        },
        DestMeta {
            path: img.to_string_lossy().into_owned(),
            part_size: 0,
            parts: 1,
        },
        opts,
    )
    .unwrap();
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&img)
        .unwrap();
    let mut target = PartedFiles::new(vec![f], 0).unwrap();
    let mut log = FileLog(d.join(format!("ours-{name}.mapfile")));
    run(
        &mut job,
        src,
        &mut target,
        &mut log,
        obs,
        &RunOptions::default(),
    )
    .unwrap();
    job
}

#[test]
#[ignore = "oráculo GNU ddrescue: solo en el workflow clone-ddrescue.yml"]
fn oracle_produce() {
    let d = dir();
    let bad: Vec<u64> = std::fs::read_to_string(d.join("bad.txt"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim().parse().unwrap())
        .collect();
    let src = FaultyDevice::new(ImageFile::open_as_raw(d.join("source.img"), 512).unwrap())
        .with_bad(bad.iter().copied());
    let base = CloneOptions::for_sector_size(512);
    let configs = [
        ("fwd", base.clone()),
        (
            "rev",
            CloneOptions {
                direction: Direction::Reverse,
                ..base.clone()
            },
        ),
        (
            "jump",
            CloneOptions {
                block_sectors: 128,
                jump_sectors: 1024,
                retry_passes: 2,
                ..base.clone()
            },
        ),
    ];
    for (name, o) in configs {
        let job = clone_to(&src, name, o, &mr_clone::NoObserver);
        assert!(job.is_finished());
        let got: Vec<u64> = job
            .log()
            .map
            .runs()
            .filter(|r| r.2 == Status::Bad)
            .flat_map(|r| r.0..r.1)
            .collect();
        assert_eq!(got, bad, "{name}");
        std::fs::write(
            d.join(format!("ours-{name}.clean.mapfile")),
            job.render(0, false),
        )
        .unwrap();
    }
    // Clonado cancelado a mitad de la primera pasada (para reanudarlo con GNU ddrescue).
    let cut = clone_to(
        &src,
        "cut",
        CloneOptions {
            block_sectors: 128,
            jump_sectors: 512,
            ..base
        },
        &CancelAfter(AtomicU64::new(0), 40),
    );
    assert!(!cut.is_finished());
    assert!(cut.log().map.count(Status::NonTried) > 0);
}

#[test]
#[ignore = "oráculo GNU ddrescue: solo en el workflow clone-ddrescue.yml"]
fn oracle_import() {
    let d = dir().join("import");
    let mut n = 0;
    for e in std::fs::read_dir(&d).unwrap() {
        let p = e.unwrap().path();
        if p.extension().and_then(|x| x.to_str()) != Some("mapfile") {
            continue;
        }
        let text = std::fs::read_to_string(&p).unwrap();
        let m = mr_clone::mapfile::parse(&text).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        for st in Status::ALL {
            let mut out = String::new();
            for (first, count) in m.sector_runs(&[st], 512) {
                for s in first..first + count {
                    out.push_str(&format!("{s}\n"));
                }
            }
            write_list(&p, st, &out);
        }
        n += 1;
    }
    assert!(n > 0, "no hay mapfiles que importar en {d:?}");
}

fn write_list(p: &Path, st: Status, text: &str) {
    let name = format!(
        "{}.{}.txt",
        p.file_name().unwrap().to_string_lossy(),
        st.code()
    );
    std::fs::write(p.with_file_name(name), text).unwrap();
}
