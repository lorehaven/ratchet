//! Reads Gradle builds without running them: version catalogs, Groovy and Kotlin build scripts, `buildSrc`
//! constants and `gradle.properties`.

mod catalog;
pub(crate) mod lexer;
mod script;

use crate::model::{Build, ProjectRepo, Scan, Site, Skipped, Usage};
use crate::scan::Files;
use script::{Definition, Script, Version};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const PLUGIN_MARKER: &str = ".gradle.plugin";

/// The directory of the build a file belongs to: the nearest one with a settings script, looking past `buildSrc`
/// and `build-logic` to the build that uses them.
fn project_root(file: &Path, base: &Path) -> PathBuf {
    let start = file.parent().unwrap_or(base);
    let has_settings =
        |d: &Path| d.join("settings.gradle").is_file() || d.join("settings.gradle.kts").is_file();
    let logic = start
        .ancestors()
        .take_while(|d| d.starts_with(base))
        .find(|d| d.ends_with("buildSrc") || d.ends_with("build-logic"));
    let from = logic
        .and_then(Path::parent)
        .filter(|d| d.starts_with(base))
        .unwrap_or(start);
    from.ancestors()
        .take_while(|d| d.starts_with(base))
        .find(|d| has_settings(d))
        .or_else(|| {
            // No settings script: the highest directory holding a build script is the root.
            from.ancestors()
                .take_while(|d| d.starts_with(base))
                .filter(|d| {
                    d.join("build.gradle").is_file() || d.join("build.gradle.kts").is_file()
                })
                .last()
        })
        .unwrap_or(from)
        .to_path_buf()
}

pub(crate) fn plugin_usage(id: &str, site: Site, via: Option<String>) -> Usage {
    Usage {
        group: id.to_string(),
        artifact: format!("{id}{PLUGIN_MARKER}"),
        build: Build::Gradle,
        plugin_id: Some(id.to_string()),
        declared_in: site.file.clone(),
        site,
        via,
        image: None,
    }
}

struct Project {
    definitions: BTreeMap<PathBuf, Vec<Definition>>,
}

impl Project {
    /// The single place `name` is given a value, preferring the file that refers to it.
    fn lookup(&self, name: &str, from: &Path, depth: u8) -> Option<Result<(Site, String), String>> {
        let (qualifier, short) = name
            .rsplit_once('.')
            .map_or((None, name), |(q, s)| (Some(q), s));
        let matches = |d: &&Definition| {
            d.name == short
                && qualifier.is_none_or(|q| {
                    d.scope.as_deref().is_some_and(|s| {
                        s == q || s.ends_with(&format!(".{q}")) || q.ends_with(&format!(".{s}"))
                    })
                })
        };
        let literal = |d: &&Definition| match &d.value {
            script::Value::Literal(site) => Some(site.clone()),
            script::Value::Alias(_) => None,
        };
        let mut sites: Vec<Site> = self
            .definitions
            .get(from)
            .into_iter()
            .flatten()
            .filter(matches)
            .filter_map(|d| literal(&d))
            .collect();
        if sites.is_empty() {
            sites = self
                .definitions
                .values()
                .flatten()
                .filter(matches)
                .filter_map(|d| literal(&d))
                .collect();
        }
        match sites.as_slice() {
            [site] => Some(Ok((site.clone(), name.to_string()))),
            [] => {
                // `val x = extra["y"]`: go on with `y`. A name aliasing itself (`by project`) was already searched
                // for everywhere.
                let (other, file) = self
                    .definitions
                    .values()
                    .flatten()
                    .filter(matches)
                    .find_map(|d| match &d.value {
                        script::Value::Alias(other) if other != name => Some((other, &d.file)),
                        _ => None,
                    })?;
                (depth < 5)
                    .then(|| self.lookup(other, file, depth + 1))
                    .flatten()
            }
            many => Some(Err(format!("`{name}` is set in {} places", many.len()))),
        }
    }
}

pub fn scan(base: &Path, files: &Files, scan: &mut Scan) {
    let mut scripts: Vec<(PathBuf, Script)> = Vec::new();
    let mut projects: BTreeMap<PathBuf, Project> = BTreeMap::new();
    for (path, is_properties) in files
        .scripts
        .iter()
        .map(|p| (p, false))
        .chain(files.properties.iter().map(|p| (p, true)))
    {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                scan.warnings.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        let parsed = if is_properties {
            script::properties(path, &text)
        } else {
            script::parse(path, &text)
        };
        let root = project_root(path, base);
        for url in &parsed.repositories {
            scan.repos.push(ProjectRepo {
                id: None,
                url: url.clone(),
                scope: root.clone(),
            });
        }
        projects
            .entry(root)
            .or_insert_with(|| Project {
                definitions: BTreeMap::new(),
            })
            .definitions
            .insert(path.clone(), parsed.definitions.clone());
        scripts.push((path.clone(), parsed));
    }

    for (path, parsed) in scripts {
        let root = project_root(&path, base);
        for declaration in parsed.declarations {
            let name = declaration.plugin.clone().map_or_else(
                || format!("{}:{}", declaration.group, declaration.artifact),
                |id| format!("plugin {id}"),
            );
            let skip = |reason: String| Skipped {
                file: path.clone(),
                name: name.clone(),
                reason,
            };
            let (site, via) = match declaration.version {
                Version::Literal(site) => (site, None),
                Version::Reference(reference) => {
                    // The catalog is read on its own; a reference into it needs nothing more here.
                    if reference.starts_with("libs.") {
                        continue;
                    }
                    // The build the file belongs to first, then any build around it.
                    let found = root
                        .ancestors()
                        .filter_map(|r| projects.get(r))
                        .find_map(|p| p.lookup(&reference, &path, 0));
                    match found {
                        Some(Ok((site, via))) => (site, Some(via)),
                        Some(Err(reason)) => {
                            scan.skipped.push(skip(reason));
                            continue;
                        }
                        None => {
                            scan.skipped
                                .push(skip(format!("no literal value found for `{reference}`")));
                            continue;
                        }
                    }
                }
                Version::Unsupported(reason) => {
                    scan.skipped.push(skip(reason));
                    continue;
                }
            };
            let usage = match declaration.plugin {
                Some(id) => Usage {
                    declared_in: path.clone(),
                    ..plugin_usage(&id, site, via)
                },
                None => Usage {
                    group: declaration.group,
                    artifact: declaration.artifact,
                    build: Build::Gradle,
                    plugin_id: None,
                    declared_in: path.clone(),
                    site,
                    via,
                    image: None,
                },
            };
            scan.usages.push(usage);
        }
    }

    for path in &files.catalogs {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                if let Err(e) = catalog::read(path, &text, scan) {
                    scan.warnings.push(format!("{}: {e}", path.display()));
                }
            }
            Err(e) => scan.warnings.push(format!("{}: {e}", path.display())),
        }
    }
}
