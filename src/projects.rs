//! Finds the separate projects below a directory and checks each one on its own.

use crate::fetch::Cache;
use crate::plan::{self, Options, Plan};
use crate::repo::Settings;
use crate::scan;
use std::path::{Path, PathBuf};

/// One project and what was found in it.
#[derive(Debug)]
pub struct Project {
    /// Where it is, relative to the directory searched; `.` for that directory itself.
    pub name: String,
    /// Its directory, or the build file when it is a lone one.
    pub path: PathBuf,
    pub plan: Plan,
}

#[derive(Debug, Default)]
pub struct Findings {
    /// The directory that was searched.
    pub root: PathBuf,
    pub projects: Vec<Project>,
    /// What went wrong outside any one project.
    pub warnings: Vec<String>,
}

/// Returns whether a build project was found at or below `dir`.
fn walk(dir: &Path, docker: bool, found: &mut Vec<PathBuf>, warnings: &mut Vec<String>) -> bool {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            warnings.push(format!("{}: {e}", dir.display()));
            return false;
        }
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    let mut directories = Vec::new();
    let mut loose = Vec::new();
    let mut images = Vec::new();
    let mut repository = false;
    for entry in entries {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        repository |= name == ".git";
        if kind.is_dir() {
            if !name.starts_with('.') && !scan::is_output(&name) {
                directories.push(entry.path());
            }
        } else if kind.is_file() {
            if scan::marks_project(&name) {
                found.push(dir.to_path_buf());
                return true;
            }
            if name.ends_with(".gradle") || name.ends_with(".gradle.kts") {
                loose.push(entry.path());
            } else if docker && (scan::is_dockerfile(&name) || scan::is_compose(&name)) {
                images.push(entry.path());
            }
        }
    }
    // Build files that live one level down but belong to this directory.
    if dir.join(".mvn/extensions.xml").is_file() || has_catalog(&dir.join("gradle")) {
        found.push(dir.to_path_buf());
        return true;
    }
    // A script on its own is reported, but does not claim the projects next to it.
    found.append(&mut loose);
    let before = found.len();
    let mut built = false;
    for directory in directories {
        built |= walk(&directory, docker, found, warnings);
    }
    // A repository without a build, such as one of charts, is checked as a whole for its images. Outside a
    // repository, Dockerfiles and Compose files are listed one by one.
    if docker && repository && !built {
        found.truncate(before);
        found.push(dir.to_path_buf());
    } else {
        found.append(&mut images);
    }
    built
}

fn has_catalog(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".versions.toml"))
    })
}

/// The projects below `root`: the outermost directories holding a POM, a Gradle build or settings script or a
/// version catalog. Everything beneath such a directory belongs to it. A build file given as `root` is its own
/// project. With `docker`, repositories without a build and lone Dockerfiles count too.
#[must_use]
pub fn discover(root: &Path, docker: bool, warnings: &mut Vec<String>) -> Vec<PathBuf> {
    if root.is_file() {
        return vec![root.to_path_buf()];
    }
    let mut found = Vec::new();
    walk(root, docker, &mut found, warnings);
    found.sort();
    found
}

/// Told the project being checked, its number and how many there are, and how many of its lookups are done.
pub type Progress<'a> = dyn Fn(&str, (usize, usize), (usize, usize)) + Sync + 'a;

/// Checks every project under `root`. Libraries that several projects use are looked up once.
pub fn check(
    root: &Path,
    settings: &Settings,
    options: &Options,
    progress: &Progress<'_>,
) -> Result<Findings, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("{}: {e}", root.display()))?;
    let base = if root.is_file() {
        root.parent().unwrap_or(&root)
    } else {
        &root
    };
    let mut findings = Findings {
        root: base.to_path_buf(),
        ..Findings::default()
    };
    let paths = discover(&root, options.docker, &mut findings.warnings);
    let mut cache = Cache::new();
    for (index, path) in paths.iter().enumerate() {
        let name = match path.strip_prefix(base) {
            Ok(p) if p.as_os_str().is_empty() => ".".to_string(),
            Ok(p) => p.display().to_string(),
            Err(_) => path.display().to_string(),
        };
        let position = (index + 1, paths.len());
        progress(&name, position, (0, 0));
        // Renovate configuration is looked for up to the directory searched, as `check` does.
        let plan = scan::scan_with(path, options.docker).and_then(|found| {
            if found.files == 0 {
                return Ok(None);
            }
            plan::plan_cached(&found, base, settings, options, &mut cache, &|done, all| {
                progress(&name, position, (done, all))
            })
            .map(Some)
        });
        // One project that cannot be checked does not cost the report on the others.
        let plan = match plan {
            Ok(Some(plan)) => plan,
            Ok(None) => continue,
            Err(e) => Plan {
                warnings: vec![format!("not checked: {e}")],
                ..Plan::default()
            },
        };
        findings.projects.push(Project {
            name,
            path: path.clone(),
            plan,
        });
    }
    Ok(findings)
}
