//! El modo de solo lectura está activado al iniciar el proceso (ADR-006, ADR-045): sin
//! desactivarlo explícitamente, ninguna operación de escritura de la capa de cambios se ejecuta.

use std::sync::Arc;

use mr_changes::{ChangeError, ChangeLayer, Limits, WriteOp};
use mr_io::{BlockDevice, MemDevice};

#[test]
fn read_only_is_on_by_default_and_blocks_edits() {
    assert!(mr_changes::is_read_only());
    let src: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(vec![7; 4096], 512).unwrap());
    let mut l = ChangeLayer::new(src, "", Limits::default()).unwrap();
    assert!(matches!(
        l.write(0, &[1], "x"),
        Err(ChangeError::ReadOnly(WriteOp::Edit))
    ));
    assert!(!l.is_modified());
    assert!(mr_changes::set_read_only(false));
    l.write(0, &[1], "x").unwrap();
    assert!(!mr_changes::set_read_only(true));
    assert!(mr_changes::ensure_writable(WriteOp::Export).is_err());
    let mut b = [0u8; 2];
    l.read_at(0, &mut b).unwrap();
    assert_eq!(b, [1, 7]);
}
