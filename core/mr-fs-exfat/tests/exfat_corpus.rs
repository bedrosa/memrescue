//! Lector exFAT contra el corpus de exfatprogs y el controlador de Linux (#86, ADR-035).
//!
//! El corpus solo existe en el ejecutor desechable del workflow `exfat-corpus.yml`
//! (`tests/generators/exfat/exfat_corpus.py`), que deja las imágenes y los manifiestos en
//! `MR_EXFAT_CORPUS` (`images/*.img`, `manifests/*.tsv`). Los manifiestos salen del controlador
//! del núcleo montado en solo lectura (vivos) y de la intención del generador (borrados), y The
//! Sleuth Kit los contrasta antes; aquí se exige que MemRescue vea exactamente lo mismo.
//!
//! `cargo test -p mr-fs-exfat --test exfat_corpus -- --ignored`

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use mr_common::{HashAlgorithm, MultiHasher};
use mr_fs_exfat::{
    DirEntry, ExfatVolume, OpenOptions, RangeState, Recoverability, Target, TreeOptions, TreeStatus,
};
use mr_io::{BlockDevice, ImageFile};

fn corpus() -> PathBuf {
    PathBuf::from(std::env::var_os("MR_EXFAT_CORPUS").expect("MR_EXFAT_CORPUS"))
}

fn sha256(v: &ExfatVolume, e: &DirEntry) -> (String, mr_fs_exfat::CopyReport) {
    struct H(MultiHasher);
    impl std::io::Write for H {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.update(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut h = H(MultiHasher::new(&[HashAlgorithm::Sha256]));
    let r = v.content(e).unwrap().copy_to(&mut h).unwrap();
    (h.0.finish().pop().unwrap().1, r)
}

struct Manifest {
    label: String,
    cluster: u64,
    dirs: Vec<String>,
    files: BTreeMap<String, (u64, String)>,
    deleted: BTreeMap<String, (u64, String, String, String)>,
}

fn manifest(text: &str) -> Manifest {
    let mut m = Manifest {
        label: String::new(),
        cluster: 0,
        dirs: Vec::new(),
        files: BTreeMap::new(),
        deleted: BTreeMap::new(),
    };
    for line in text.lines().filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        match f[0] {
            "volume" => {
                m.label = f[1].into();
                m.cluster = f[2].parse().unwrap();
            }
            "dir" => m.dirs.push(f[1].into()),
            "file" => {
                m.files
                    .insert(f[1].into(), (f[2].parse().unwrap(), f[3].into()));
            }
            "deleted" => {
                m.deleted.insert(
                    f[1].into(),
                    (f[2].parse().unwrap(), f[3].into(), f[4].into(), f[5].into()),
                );
            }
            other => panic!("línea desconocida {other}"),
        }
    }
    m
}

#[test]
#[ignore = "necesita el corpus exFAT del workflow exfat-corpus.yml (MR_EXFAT_CORPUS)"]
fn reader_matches_the_kernel_and_the_generator() {
    let dir = corpus();
    let mut checked = 0;
    let mut names: Vec<_> = std::fs::read_dir(dir.join("manifests"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    assert!(!names.is_empty(), "sin manifiestos");
    for mp in names {
        let name = mp.file_stem().unwrap().to_string_lossy().into_owned();
        let m = manifest(&std::fs::read_to_string(&mp).unwrap());
        let img = dir.join("images").join(format!("{name}.img"));
        let dev: Arc<dyn BlockDevice> = Arc::new(ImageFile::open(&img, 512).unwrap());
        let v = ExfatVolume::open(dev, OpenOptions::default()).unwrap();
        let i = v.info();
        assert_eq!(i.label.as_deref(), Some(m.label.as_str()), "{name}");
        assert_eq!(i.boot.cluster_size(), m.cluster, "{name}");
        assert!(i.upcase_from_volume && v.has_bitmap(), "{name}");
        assert!(
            i.anomalies.is_empty(),
            "{name}: anomalías en un volumen sano: {:?}",
            i.anomalies
        );
        let opts = TreeOptions {
            include_deleted: true,
            ..TreeOptions::default()
        };
        let t = v.walk(&Target::Root, "/", &opts, &()).unwrap();
        assert_eq!(t.status, TreeStatus::Complete, "{name}");
        // Vivos: exactamente los del núcleo, con su tamaño y SHA-256.
        let mut live_dirs = Vec::new();
        let mut live_files = BTreeMap::new();
        let mut deleted: BTreeMap<String, Vec<DirEntry>> = BTreeMap::new();
        for it in &t.items {
            if it.entry.deleted_context() {
                deleted
                    .entry(it.path.clone())
                    .or_default()
                    .push(it.entry.clone());
            } else if it.entry.is_dir() {
                live_dirs.push(it.path.clone());
            } else {
                live_files.insert(it.path.clone(), it.entry.clone());
            }
        }
        live_dirs.sort();
        assert_eq!(live_dirs, m.dirs, "{name}: directorios");
        assert_eq!(
            live_files.keys().collect::<Vec<_>>(),
            m.files.keys().collect::<Vec<_>>(),
            "{name}: ficheros vivos"
        );
        for (p, (size, hash)) in &m.files {
            let e = &live_files[p];
            assert_eq!(e.data_length, *size, "{name}{p}");
            assert_eq!(e.checksum, mr_fs_exfat::SetChecksum::Ok, "{name}{p}");
            assert!(e.issues.is_empty(), "{name}{p}: {:?}", e.issues);
            let (h, r) = sha256(&v, e);
            assert_eq!(&h, hash, "{name}{p}");
            assert_eq!(r.untrusted_bytes(), 0, "{name}{p}");
            assert_eq!(
                r.count(RangeState::Data) + r.beyond_valid_bytes(),
                *size,
                "{name}{p}"
            );
            if e.valid_data_length < e.data_length {
                eprintln!(
                    "{name}{p}: ValidDataLength {} < DataLength {} ({} ceros del formato)",
                    e.valid_data_length,
                    e.data_length,
                    r.beyond_valid_bytes()
                );
            }
            checked += 1;
        }
        // Borrados: cada uno de la intención aparece borrado con su contenido original si sus
        // clústeres siguen libres.
        for (p, (size, hash, layout, state)) in &m.deleted {
            let found = deleted.get(p).unwrap_or_else(|| {
                panic!("{name}{p}: borrado no encontrado ({:?})", deleted.keys())
            });
            let e = found
                .iter()
                .find(|e| !e.is_dir() && e.data_length == *size)
                .unwrap_or_else(|| panic!("{name}{p}: ningún borrado de {size} bytes"));
            assert!(e.checksum.is_ok(), "{name}{p}: {:?}", e.checksum);
            let a = v.assess(e).unwrap();
            let (h, r) = sha256(&v, e);
            eprintln!(
                "{name}{p}: {layout}, {state}, NoFatChain {}, recuperabilidad {:?}, estados {:?}",
                e.no_fat_chain, a.recoverability, r.counts
            );
            if state == "overwritten" {
                assert!(
                    matches!(
                        a.recoverability,
                        Some(Recoverability::None | Recoverability::Partial)
                    ),
                    "{name}{p}"
                );
                assert!(r.count(RangeState::PossiblyOverwritten) > 0, "{name}{p}");
                continue;
            }
            assert_eq!(&h, hash, "{name}{p}: contenido del borrado");
            if layout == "contiguous" {
                assert_eq!(a.recoverability, Some(Recoverability::Full), "{name}{p}");
                assert_eq!(r.untrusted_bytes(), 0, "{name}{p}");
            } else {
                assert!(!e.no_fat_chain, "{name}{p}: debería tener cadena FAT");
                assert_eq!(
                    a.recoverability,
                    Some(Recoverability::Probable),
                    "{name}{p}"
                );
                assert!(r.count(RangeState::Unverified) > 0, "{name}{p}");
            }
            checked += 1;
        }
    }
    eprintln!("{checked} ficheros comprobados");
    assert!(checked > 100);
}
