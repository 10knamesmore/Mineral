//! Filesystem facts collected by the blocking scanner.

use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use crate::error::{Error, Result};
use crate::metadata::{self, Metadata};

/// One scan's immutable input after traversal and metadata probing finish.
pub(crate) struct ScanContext {
    /// Metadata for the files successfully probed during this scan.
    pub(super) probes: FxHashMap<PathBuf, Metadata>,

    /// Extracted artwork directory.
    pub(super) cover_dir: PathBuf,
}

impl ScanContext {
    /// Skip files rejected by the audio parser. Opening the file and storing artwork can fail the scan.
    pub fn probe(&mut self, path: &Path) -> Result<()> {
        match metadata::probe(path, &self.cover_dir) {
            Ok(metadata) => {
                self.probes.insert(path.to_owned(), metadata);
            }
            Err(Error::Probe { path, source }) => {
                mineral_log::warn!(
                    target: "local_library",
                    path = %path.display(),
                    error = mineral_log::chain(&source),
                    "skipping local audio file after metadata probe failed"
                );
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

/// Expand and canonicalize roots, keeping only the shallowest configured directories.
pub(super) fn roots(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::<PathBuf>::new();
    for path in paths {
        let path = if let Ok(relative) = path.strip_prefix("~") {
            PathBuf::from(
                std::env::var_os("HOME")
                    .ok_or_else(|| Error::HomeUnavailable { path: path.clone() })?,
            )
            .join(relative)
        } else {
            path.clone()
        };
        if !path.is_absolute() {
            return Err(Error::RelativeRoot { path });
        }
        let path = path.canonicalize().map_err(|source| Error::File {
            operation: "canonicalize local root",
            path: path.clone(),
            source,
        })?;
        if !path.is_dir() {
            return Err(Error::RootNotDirectory { path });
        }
        if roots.iter().any(|root| path.starts_with(root)) {
            continue;
        }
        roots.retain(|root| !root.starts_with(&path));
        roots.push(path);
    }
    Ok(roots)
}
