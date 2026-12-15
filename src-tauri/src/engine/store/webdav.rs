//! Placeholder: implemented separately.

use super::{Connection, Secret, Store};

pub fn open(_c: &Connection, _s: &Secret, _path: &str) -> Result<Box<dyn Store>, String> {
    Err("This connection type is not available yet".into())
}
