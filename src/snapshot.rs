//! Packing database snapshots (see `AppState::snapshot`).

use std::io::Write;

/// xz preset: 6 is xz's default, a good size/speed balance.
const XZ_LEVEL: u32 = 6;

/// A `.tar.xz` archive holding one file, `name`, with the given contents
/// and modification time (Unix seconds).
pub fn tar_xz(name: &str, contents: &[u8], mtime: u64) -> std::io::Result<Vec<u8>> {
    let xz = liblzma::write::XzEncoder::new(Vec::new(), XZ_LEVEL);
    let mut tar = tar::Builder::new(xz);
    let mut header = tar::Header::new_gnu();
    header.set_size(contents.len() as u64);
    header.set_mode(0o600); // the database holds every guest's link
    header.set_mtime(mtime);
    header.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut header, name, contents)?;
    let mut xz = tar.into_inner()?;
    xz.flush()?;
    xz.finish()
}
