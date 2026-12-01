//! Optional plain-data UI sidecars of locally assembled mod packages.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use super::LoadedPackage;

pub(super) const UI_DESCRIPTOR_FILE: &str = "ui.json";
pub(super) const MAX_UI_DESCRIPTOR_BYTES: u64 = 64 * 1024;

/// One active package's plain-text UI sidecar and declared action names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveModUi {
    /// Package id, matching the mod payload table's mod_id.
    pub id: String,
    /// UTF-8 text of the sidecar; the client is responsible for parsing and validation.
    pub descriptor: String,
    /// This mod's action names, to be looked up in the assembled action table.
    pub actions: Vec<String>,
}

/// Snapshot sidecars only for the same packages that reached local assembly.
pub(crate) fn collect_active_mod_ui(packages: &[&LoadedPackage]) -> Vec<ActiveModUi> {
    let mut rows = Vec::new();
    for pkg in packages {
        match read_descriptor(&pkg.source) {
            Ok(Some(descriptor)) => {
                let mut actions = pkg.manifest.actions.clone();
                actions.sort_unstable();
                rows.push(ActiveModUi {
                    id: pkg.id().to_owned(),
                    descriptor,
                    actions,
                });
            }
            Ok(None) => {}
            Err(error) => {
                // The embedded backend does not install a Bevy LogPlugin.
                let _ = writeln!(
                    io::stderr().lock(),
                    "mod UI: skipping {} {UI_DESCRIPTOR_FILE}: {error}",
                    pkg.id()
                );
            }
        }
    }
    rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    rows
}

/// The filename is fixed; neither the manifest nor the descriptor supplies a path.
pub(super) fn read_descriptor(root: &Path) -> io::Result<Option<String>> {
    let path = root.join(UI_DESCRIPTOR_FILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) => check_metadata(&meta)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let file = open_descriptor(&path)?;
    // Re-check the opened file, not just the directory entry, in case it was replaced.
    check_metadata(&file.metadata()?)?;
    let mut bytes = Vec::new();
    file.take(MAX_UI_DESCRIPTOR_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_UI_DESCRIPTOR_BYTES {
        return Err(too_large());
    }
    // A raw NUL can truncate a Godot String rather than reaching the JSON validator.
    if bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "contains a NUL byte",
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn check_metadata(meta: &Metadata) -> io::Result<()> {
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "is a reparse point",
            ));
        }
    }
    if meta.len() > MAX_UI_DESCRIPTOR_BYTES {
        return Err(too_large());
    }
    Ok(())
}

fn too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("exceeds {MAX_UI_DESCRIPTOR_BYTES} bytes"),
    )
}

fn open_descriptor(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Do not follow a substituted symlink or block opening a substituted FIFO.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}
