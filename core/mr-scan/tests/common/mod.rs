//! Volúmenes NTFS sintéticos para las pruebas del escaneo completo, construidos con la
//! disposición pública del formato (`mr_fs_ntfs::testvol`). Solo contienen lo que el escaneo
//! examina: arranque y copia, MFT contigua, `$MFTMirr`, `$Bitmap`, raíz con un nodo `INDX` y un
//! árbol pequeño de directorios y ficheros cuyos `$FILE_NAME` citan a su padre.

#![allow(dead_code)]

use mr_fs_ntfs::record::flags::{DIRECTORY, IN_USE};
use mr_fs_ntfs::testvol::{
    boot_sector, encode_runs, file_name, fref, index_entry, index_root_value, indx_block,
    named_entry, non_resident, record, res, with_id,
};

/// Geometría del volumen sintético.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub cluster: u64,
    pub record_size: u64,
    pub records: u64,
    /// Bytes del volumen sin el sector de la copia del arranque.
    pub bytes: u64,
    pub mft_lcn: u64,
    pub mirr_lcn: u64,
    pub bitmap_lcn: u64,
    pub root_indx_lcn: u64,
    pub serial: u64,
}

impl Spec {
    pub fn new(serial: u64) -> Self {
        Spec {
            cluster: 4096,
            record_size: 1024,
            records: 256,
            bytes: 8 * 1024 * 1024 - 512,
            mft_lcn: 256,
            mirr_lcn: 1024,
            bitmap_lcn: 1090,
            root_indx_lcn: 1100,
            serial,
        }
    }

    pub fn total_sectors(&self) -> u64 {
        self.bytes / 512
    }

    /// Bytes del volumen con la copia del arranque.
    pub fn len(&self) -> u64 {
        self.bytes + 512
    }

    pub fn clusters(&self) -> u64 {
        self.total_sectors() * 512 / self.cluster
    }

    /// Byte (relativo al volumen) del registro `n`.
    pub fn record_at(&self, n: u64) -> u64 {
        self.mft_lcn * self.cluster + n * self.record_size
    }

    pub fn mirror_at(&self) -> u64 {
        self.mirr_lcn * self.cluster
    }
}

fn si() -> Vec<u8> {
    res(0x10, "", &[0x10; 72], 0)
}

fn fname(parent: u64, name: &str, dir: bool) -> Vec<u8> {
    let attrs = if dir { 0x1000_0000 } else { 0x20 };
    res(0x30, "", &file_name(parent, name, 1, attrs, 0), 1)
}

/// Registro `n` del volumen.
pub fn build_record(s: &Spec, n: u64) -> Vec<u8> {
    let rs = s.record_size as usize;
    let c = s.cluster;
    let root = fref(5, 5);
    let n32 = n as u32;
    match n {
        0 => {
            let cl = s.records * s.record_size / c;
            record(
                0,
                1,
                IN_USE,
                &[
                    si(),
                    fname(root, "$MFT", false),
                    with_id(
                        non_resident(
                            0x80,
                            "",
                            0,
                            cl - 1,
                            &encode_runs(&[(Some(s.mft_lcn), cl)]),
                            cl * c,
                            s.records * s.record_size,
                            s.records * s.record_size,
                        ),
                        2,
                    ),
                ],
                rs,
            )
        }
        1 => record(
            1,
            1,
            IN_USE,
            &[
                si(),
                fname(root, "$MFTMirr", false),
                with_id(
                    non_resident(
                        0x80,
                        "",
                        0,
                        0,
                        &encode_runs(&[(Some(s.mirr_lcn), 1)]),
                        c,
                        4 * s.record_size,
                        4 * s.record_size,
                    ),
                    2,
                ),
            ],
            rs,
        ),
        5 => record(
            5,
            5,
            IN_USE | DIRECTORY,
            &[
                si(),
                fname(root, ".", true),
                res(
                    0x90,
                    "$I30",
                    &index_root_value(&[index_entry(0, None, Some(0))], c as u32, true),
                    2,
                ),
                with_id(
                    non_resident(
                        0xA0,
                        "$I30",
                        0,
                        0,
                        &encode_runs(&[(Some(s.root_indx_lcn), 1)]),
                        c,
                        c,
                        c,
                    ),
                    3,
                ),
                res(0xB0, "$I30", &[1, 0, 0, 0, 0, 0, 0, 0], 4),
            ],
            rs,
        ),
        6 => {
            let bytes = s.clusters().div_ceil(8).div_ceil(8) * 8;
            record(
                6,
                6,
                IN_USE,
                &[
                    si(),
                    fname(root, "$Bitmap", false),
                    with_id(
                        non_resident(
                            0x80,
                            "",
                            0,
                            0,
                            &encode_runs(&[(Some(s.bitmap_lcn), 1)]),
                            c,
                            bytes,
                            bytes,
                        ),
                        2,
                    ),
                ],
                rs,
            )
        }
        2..=15 => record(
            n32,
            n as u16,
            IN_USE,
            &[si(), fname(root, "$Meta", false)],
            rs,
        ),
        16 => record(
            16,
            1,
            IN_USE | DIRECTORY,
            &[si(), fname(root, "Docs", true)],
            rs,
        ),
        n if n % 7 == 0 => record(
            n32,
            1,
            IN_USE | DIRECTORY,
            &[si(), fname(root, &format!("dir{n}"), true)],
            rs,
        ),
        n => {
            let parent = if n % 2 == 0 { fref(16, 1) } else { root };
            record(
                n32,
                1,
                IN_USE,
                &[si(), fname(parent, &format!("f{n}.txt"), false)],
                rs,
            )
        }
    }
}

/// Imagen del volumen (`spec.len()` bytes).
pub fn volume(s: &Spec) -> Vec<u8> {
    let mut img = vec![0u8; s.len() as usize];
    let spc = (s.cluster / 512) as u8;
    let boot = boot_sector(
        512,
        spc,
        s.total_sectors(),
        s.mft_lcn,
        s.mirr_lcn,
        0xF6,
        0xF4,
        s.serial,
    );
    img[..512].copy_from_slice(&boot);
    let last = s.bytes as usize;
    img[last..last + 512].copy_from_slice(&boot);
    for n in 0..s.records {
        let r = build_record(s, n);
        let at = s.record_at(n) as usize;
        img[at..at + r.len()].copy_from_slice(&r);
        if n < 4 {
            let m = (s.mirror_at() + n * s.record_size) as usize;
            img[m..m + r.len()].copy_from_slice(&r);
        }
    }
    let root = fref(5, 5);
    let node = indx_block(
        0,
        &[
            named_entry(fref(16, 1), root, "Docs", 1, None),
            named_entry(fref(17, 1), root, "f17.txt", 1, None),
            named_entry(fref(19, 1), root, "f19.txt", 1, None),
            index_entry(0, None, None),
        ],
        s.cluster as usize,
        false,
    );
    let at = (s.root_indx_lcn * s.cluster) as usize;
    img[at..at + node.len()].copy_from_slice(&node);
    img
}

/// Imagen de `size` bytes con los volúmenes dados en sus posiciones (sin tabla de particiones).
pub fn image(size: usize, vols: &[(u64, &Spec)]) -> Vec<u8> {
    let mut img = vec![0u8; size];
    for (at, s) in vols {
        let v = volume(s);
        img[*at as usize..*at as usize + v.len()].copy_from_slice(&v);
    }
    img
}

/// Escribe en la imagen el contenido `fill` sobre `len` bytes desde `at`.
pub fn overwrite(img: &mut [u8], at: u64, len: u64, fill: u8) {
    img[at as usize..(at + len) as usize].fill(fill);
}
