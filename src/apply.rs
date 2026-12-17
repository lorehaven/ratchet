//! Writes new versions over old ones. Nothing but those bytes changes.

use crate::model::Site;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Replaces each site in `content`, after checking that it still reads as it did.
pub fn rewrite(content: &[u8], mut edits: Vec<(&Site, &str)>) -> Result<Vec<u8>, String> {
    edits.sort_by_key(|(site, _)| site.start);
    let mut out = Vec::with_capacity(content.len());
    let mut at = 0;
    for (site, new) in edits {
        if site.start < at || content.get(site.start..site.end) != Some(site.text.as_bytes()) {
            return Err(format!(
                "{} changed since it was read (expected `{}`)",
                site.file.display(),
                site.text
            ));
        }
        out.extend_from_slice(&content[at..site.start]);
        out.extend_from_slice(new.as_bytes());
        at = site.end;
    }
    out.extend_from_slice(&content[at..]);
    Ok(out)
}

fn replace(path: &Path, content: &[u8]) -> std::io::Result<()> {
    // Through a symlink to the file itself, so that the link survives.
    let path = path.canonicalize()?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".ratchet-tmp");
    let temporary = path.with_file_name(name);
    let written = std::fs::write(&temporary, content)
        .and_then(|()| {
            std::fs::set_permissions(&temporary, std::fs::metadata(&path)?.permissions())
        })
        .and_then(|()| std::fs::rename(&temporary, &path));
    if written.is_err() {
        std::fs::remove_file(&temporary).ok();
    }
    written
}

/// Applies every edit. All files are prepared before the first one is written.
pub fn apply(edits: &[(Site, String)]) -> Result<Vec<PathBuf>, String> {
    let mut files: BTreeMap<&Path, Vec<(&Site, &str)>> = BTreeMap::new();
    for (site, new) in edits {
        files.entry(&site.file).or_default().push((site, new));
    }
    let mut prepared = Vec::new();
    for (path, edits) in files {
        let content = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        prepared.push((path.to_path_buf(), rewrite(&content, edits)?));
    }
    for (path, content) in &prepared {
        replace(path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(prepared.into_iter().map(|(path, _)| path).collect())
}
