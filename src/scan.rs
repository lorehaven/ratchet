//! Finds the build files below a directory and hands them to the Maven and Gradle readers.

use crate::model::Scan;
use crate::{docker, gradle, maven};
use std::path::{Component, Path, PathBuf};

const IGNORED_DIRS: [&str; 5] = ["target", "build", "node_modules", "out", "bin"];

#[derive(Debug, Default)]
pub struct Files {
    pub poms: Vec<PathBuf>,
    pub extensions: Vec<PathBuf>,
    pub scripts: Vec<PathBuf>,
    pub properties: Vec<PathBuf>,
    pub catalogs: Vec<PathBuf>,
    pub dockerfiles: Vec<PathBuf>,
    pub yaml: Vec<PathBuf>,
    /// `testcontainers.properties`.
    pub containers: Vec<PathBuf>,
    /// Sources that may start containers.
    pub code: Vec<PathBuf>,
}

/// Larger files are data, not configuration or code.
const MAX_SOURCE: u64 = 1 << 20;

/// Whether a directory of this name holds build output rather than sources.
pub(crate) fn is_output(name: &str) -> bool {
    IGNORED_DIRS.contains(&name)
}

/// Whether a file of this name makes its directory a project.
pub(crate) fn marks_project(name: &str) -> bool {
    matches!(
        name,
        "pom.xml" | "settings.gradle" | "settings.gradle.kts" | "build.gradle" | "build.gradle.kts"
    ) || name.ends_with(".versions.toml")
}

pub(crate) fn is_dockerfile(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "dockerfile"
        || lower == "containerfile"
        || lower.starts_with("dockerfile.")
        || lower.ends_with(".dockerfile")
}

pub(crate) fn is_compose(name: &str) -> bool {
    (name.starts_with("compose") || name.starts_with("docker-compose"))
        && (name.ends_with(".yml") || name.ends_with(".yaml"))
}

/// Sorts the files that can name Docker images. Unlike build files, they live under `src` as often as not.
fn classify_images(path: &Path, name: &str, files: &mut Files) -> bool {
    let list = if is_dockerfile(name) {
        &mut files.dockerfiles
    } else if name.ends_with(".yml") || name.ends_with(".yaml") {
        &mut files.yaml
    } else if name == "testcontainers.properties" {
        &mut files.containers
    } else if name.ends_with(".java") || name.ends_with(".groovy") || name.ends_with(".kt") {
        &mut files.code
    } else {
        return false;
    };
    list.push(path.to_path_buf());
    true
}

fn inside(path: &Path, names: &[&str]) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(n) if names.iter().any(|name| n == *name)))
}

fn classify(root: &Path, path: PathBuf, images: bool, files: &mut Files) {
    let relative = path.strip_prefix(root).unwrap_or(&path);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let build_logic = inside(relative, &["buildSrc", "build-logic"]);
    // A `.kt` file of the build logic is read both for versions and for images.
    if images && classify_images(&path, name, files) && !(build_logic && name.ends_with(".kt")) {
        return;
    }
    // Sources and test fixtures hold sample build files that are not part of the project.
    if inside(relative, &["src"]) && !build_logic {
        return;
    }
    if name == "pom.xml" {
        files.poms.push(path);
    } else if name == "extensions.xml"
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|d| d == ".mvn")
    {
        files.extensions.push(path);
    } else if name.ends_with(".versions.toml") {
        files.catalogs.push(path);
    } else if name == "gradle.properties" {
        files.properties.push(path);
    } else if name.ends_with(".gradle")
        || name.ends_with(".gradle.kts")
        || (build_logic && name.ends_with(".kt"))
    {
        files.scripts.push(path);
    }
}

fn walk(root: &Path, dir: &Path, images: bool, files: &mut Files, warnings: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            warnings.push(format!("{}: {e}", dir.display()));
            return;
        }
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind.is_dir() {
            // `build` and friends are output directories, unless they are a package inside build logic.
            let output = IGNORED_DIRS.contains(&name.as_ref()) && !inside(dir, &["src"]);
            if !output && (!name.starts_with('.') || name == ".mvn") {
                walk(root, &entry.path(), images, files, warnings);
            }
        } else if kind.is_file() {
            classify(root, entry.path(), images, files);
        }
    }
}

type Reader = fn(&Path, &str, &mut Scan);

/// Reads the files that name images. Only those that do are counted.
fn images(files: &Files, scan: &mut Scan) {
    let kinds: [(&[PathBuf], Reader); 4] = [
        (&files.dockerfiles, docker::read_dockerfile),
        (&files.yaml, docker::read_yaml),
        (&files.containers, docker::read_properties),
        (&files.code, docker::read_code),
    ];
    for (paths, read) in kinds {
        for path in paths {
            if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_SOURCE) {
                continue;
            }
            let bytes = match std::fs::read(path) {
                Ok(bytes) => bytes,
                Err(e) => {
                    scan.warnings.push(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            // Offsets have to be those of the file, so one that is not UTF-8 cannot be read loosely.
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let before = (scan.usages.len(), scan.skipped.len());
            read(path, &text, scan);
            if (scan.usages.len(), scan.skipped.len()) != before {
                scan.files += 1;
            }
        }
    }
}

/// Reads every build file under `root` (a directory, or one file), Docker images included.
pub fn scan(root: &Path) -> Result<Scan, String> {
    scan_with(root, true)
}

/// `scan`, looking for Docker images only if `docker` is set.
pub fn scan_with(root: &Path, docker: bool) -> Result<Scan, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("{}: {e}", root.display()))?;
    let mut files = Files::default();
    let mut result = Scan::default();
    let base = if root.is_file() {
        let base = root.parent().unwrap_or(&root).to_path_buf();
        classify(&base, root.clone(), docker, &mut files);
        base
    } else {
        walk(&root, &root, docker, &mut files, &mut result.warnings);
        root
    };
    result.files = files.poms.len()
        + files.extensions.len()
        + files.scripts.len()
        + files.properties.len()
        + files.catalogs.len();
    maven::scan(&files, &mut result);
    gradle::scan(&base, &files, &mut result);
    if docker {
        images(&files, &mut result);
    } else {
        result.usages.retain(|u| u.image.is_none());
    }
    result.skipped.sort();
    result.skipped.dedup();
    Ok(result)
}
