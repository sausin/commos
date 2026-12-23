//! Files nobody else on this computer may read.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Create `path` afresh, readable by us alone.
pub fn create_private(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

/// Write `path` in one go: whoever reads it finds the old contents or the new, never half.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let part = path.with_extension("part");
    let mut f = create_private(&part)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(part, path)
}
