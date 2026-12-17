//! Reads POMs: parents, dependencies, plugins and extensions, following properties to where they are defined,
//! including up the chain of parent POMs that are part of the same tree.

use crate::docker;
use crate::model::{Build, ProjectRepo, Scan, Site, Skipped, Usage};
use crate::scan::Files;
use crate::xml::Document;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const DEFAULT_PLUGIN_GROUP: &str = "org.apache.maven.plugins";

#[derive(Debug, Clone)]
struct Declared {
    group: String,
    artifact: String,
    /// The raw `<version>` and where it is.
    version: String,
    span: std::ops::Range<usize>,
    /// The `<profile>` element the declaration is in.
    profile: Option<usize>,
    is_parent: bool,
}

/// An image named in the configuration of a Docker plugin.
#[derive(Debug, Clone)]
struct DeclaredImage {
    reference: String,
    span: std::ops::Range<usize>,
    profile: Option<usize>,
}

/// `<parent>`: coordinates and, when written, `<relativePath>`.
#[derive(Debug)]
struct Parent {
    group: String,
    artifact: String,
    version: String,
    relative: Option<String>,
}

#[derive(Debug)]
struct Pom {
    path: PathBuf,
    doc: Document,
    group: String,
    artifact: String,
    version: String,
    parent: Option<Parent>,
    declared: Vec<Declared>,
    images: Vec<DeclaredImage>,
}

/// `${name}` and nothing else.
fn reference(value: &str) -> Option<&str> {
    let name = value.strip_prefix("${")?.strip_suffix('}')?;
    (!name.contains(['$', '{', '}'])).then_some(name)
}

fn read(path: &Path) -> Result<Document, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Document::parse(bytes)
}

fn declarations(doc: &Document) -> Vec<Declared> {
    let mut found = Vec::new();
    for (index, element) in doc.elements.iter().enumerate() {
        let within = doc.parent_name(index);
        let default_group = match (element.name.as_str(), within) {
            ("parent", Some("project"))
            | ("dependency", Some("dependencies"))
            | ("extension", Some("extensions")) => "",
            ("plugin", Some("plugins")) => DEFAULT_PLUGIN_GROUP,
            ("path" | "annotationProcessorPath", Some("annotationProcessorPaths")) => "",
            _ => continue,
        };
        let Some(version_element) = doc.child(index, "version") else {
            continue;
        };
        let (Some(span), Some(version)) = (
            doc.elements[version_element].text.clone(),
            doc.value(version_element),
        ) else {
            continue;
        };
        let Some(artifact) = doc.child_value(index, "artifactId") else {
            continue;
        };
        let group = doc
            .child_value(index, "groupId")
            .unwrap_or_else(|| default_group.to_string());
        if group.is_empty() {
            continue;
        }
        found.push(Declared {
            group,
            artifact,
            version,
            span,
            profile: doc.enclosing(index, "profile"),
            is_parent: element.name == "parent",
        });
    }
    found
}

/// Base images: `<from>` of the fabric8 and JKube plugins, `<from><image>` of Jib.
fn image_declarations(doc: &Document) -> Vec<DeclaredImage> {
    let mut found = Vec::new();
    for (index, element) in doc.elements.iter().enumerate() {
        let jib = element.name == "image" && doc.parent_name(index) == Some("from");
        if !(element.name == "from" || jib) {
            continue;
        }
        let plugin = doc
            .enclosing(index, "plugin")
            .and_then(|p| doc.child_value(p, "artifactId"));
        // Other plugins have a `<from>` of their own, such as a sender address.
        let builds_images = plugin.is_some_and(|a| {
            ["docker", "jib", "kubernetes", "openshift"]
                .iter()
                .any(|n| a.contains(n))
        });
        if builds_images
            && let (Some(span), Some(reference)) = (element.text.clone(), doc.value(index))
        {
            found.push(DeclaredImage {
                reference,
                span,
                profile: doc.enclosing(index, "profile"),
            });
        }
    }
    found
}

fn load(path: &Path) -> Result<Pom, String> {
    let doc = read(path)?;
    if doc.elements[0].name != "project" {
        return Err("not a Maven project file".to_string());
    }
    let parent = doc.child(0, "parent").map(|p| {
        let get = |name: &str| doc.child_value(p, name).unwrap_or_default();
        Parent {
            group: get("groupId"),
            artifact: get("artifactId"),
            version: get("version"),
            relative: doc
                .child(p, "relativePath")
                .map(|r| doc.value(r).unwrap_or_default()),
        }
    });
    Ok(Pom {
        path: path.to_path_buf(),
        group: doc
            .child_value(0, "groupId")
            .or_else(|| parent.as_ref().map(|p| p.group.clone()))
            .unwrap_or_default(),
        artifact: doc.child_value(0, "artifactId").unwrap_or_default(),
        version: doc
            .child_value(0, "version")
            .or_else(|| parent.as_ref().map(|p| p.version.clone()))
            .unwrap_or_default(),
        declared: declarations(&doc),
        images: image_declarations(&doc),
        parent,
        doc,
    })
}

/// The index of the POM in this tree that Maven would use as the parent of `child`.
fn local_parent(poms: &[Pom], child: usize) -> Option<usize> {
    let parent = poms[child].parent.as_ref()?;
    let (group, artifact, version) = (&parent.group, &parent.artifact, &parent.version);
    let matches = |p: &Pom| {
        p.group == *group
            && p.artifact == *artifact
            && (p.version == *version || p.version.contains("${"))
    };
    let relative = parent.relative.as_deref().unwrap_or("../pom.xml");
    if !relative.is_empty() {
        let mut path = poms[child].path.parent()?.join(relative);
        if path.is_dir() {
            path.push("pom.xml");
        }
        if let Ok(path) = path.canonicalize()
            && let Some(found) = poms.iter().position(|p| p.path == path && matches(p))
        {
            return Some(found);
        }
    }
    poms.iter()
        .position(|p| p.group == *group && p.artifact == *artifact && p.version == *version)
        .filter(|&found| found != child)
}

/// The element defining property `name` as `pom` itself sees it.
fn own_property(pom: &Pom, name: &str, profile: Option<usize>) -> Option<usize> {
    let doc = &pom.doc;
    let in_block = |owner: usize| {
        doc.child(owner, "properties")
            .and_then(|p| doc.child(p, name))
    };
    if let Some(found) = profile.and_then(in_block).or_else(|| in_block(0)) {
        return Some(found);
    }
    // Defined only in profiles: usable when there is no doubt which one.
    let profiles = doc.child(0, "profiles")?;
    let mut found = doc.children(profiles, "profile").filter_map(in_block);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

enum Resolved {
    Site(Site, Option<String>),
    Skip(String),
    Undefined(String),
}

/// Follows a version to the bytes that spell it, looking properties up along `chain` (the POM first, then its
/// parents).
fn resolve(poms: &[Pom], chain: &[usize], declared_in: usize, declared: &Declared) -> Resolved {
    let mut value = declared.version.clone();
    let mut site = Site::new(
        poms[declared_in].path.clone(),
        declared.span.clone(),
        value.clone(),
    );
    let mut via = None;
    for _ in 0..10 {
        if !value.contains("${") {
            return Resolved::Site(site, via);
        }
        let Some(name) = reference(&value) else {
            return Resolved::Skip(format!("composed version `{value}`"));
        };
        if name.starts_with("project.") || name.starts_with("pom.") || name == "revision" {
            return Resolved::Skip(format!("follows the project's own version (`{value}`)"));
        }
        let found = chain.iter().find_map(|&p| {
            let profile = (p == declared_in).then_some(declared.profile).flatten();
            own_property(&poms[p], name, profile).map(|e| (p, e))
        });
        let Some((owner, element)) = found else {
            return Resolved::Undefined(format!("property `{name}` is not defined in this tree"));
        };
        let doc = &poms[owner].doc;
        let (Some(span), Some(next)) = (doc.elements[element].text.clone(), doc.value(element))
        else {
            return Resolved::Skip(format!("property `{name}` has no plain value"));
        };
        via = Some(format!("${{{name}}}"));
        value = next;
        site = Site::new(poms[owner].path.clone(), span, value.clone());
    }
    Resolved::Skip("property references loop".to_string())
}

fn interpolate(poms: &[Pom], chain: &[usize], value: &str) -> Option<String> {
    let Some(name) = reference(value) else {
        return (!value.contains("${")).then(|| value.to_string());
    };
    match name {
        "project.groupId" | "pom.groupId" | "groupId" => Some(poms[chain[0]].group.clone()),
        _ => chain.iter().find_map(|&p| {
            let element = own_property(&poms[p], name, None)?;
            poms[p].doc.value(element).filter(|v| !v.contains("${"))
        }),
    }
}

fn repositories(pom: &Pom, scan: &mut Scan) {
    let doc = &pom.doc;
    let Some(scope) = pom.path.parent() else {
        return;
    };
    for (index, element) in doc.elements.iter().enumerate() {
        if matches!(element.name.as_str(), "repository" | "pluginRepository")
            && matches!(
                doc.parent_name(index),
                Some("repositories" | "pluginRepositories")
            )
            && doc.enclosing(index, "distributionManagement").is_none()
            && let Some(url) = doc.child_value(index, "url")
            && url.starts_with("http")
            && !url.contains("${")
        {
            scan.repos.push(ProjectRepo {
                id: doc.child_value(index, "id"),
                url,
                scope: scope.to_path_buf(),
            });
        }
    }
}

fn extensions(path: &Path, scan: &mut Scan) {
    let doc = match read(path) {
        Ok(doc) => doc,
        Err(e) => return scan.warnings.push(format!("{}: {e}", path.display())),
    };
    for index in doc.children(0, "extension") {
        if let (Some(group), Some(artifact), Some(version)) = (
            doc.child_value(index, "groupId"),
            doc.child_value(index, "artifactId"),
            doc.child(index, "version"),
        ) && let (Some(span), Some(text)) =
            (doc.elements[version].text.clone(), doc.value(version))
        {
            scan.usages.push(Usage {
                group,
                artifact,
                build: Build::Maven,
                plugin_id: None,
                declared_in: path.to_path_buf(),
                site: Site::new(path.to_path_buf(), span, text),
                via: None,
                image: None,
            });
        }
    }
}

/// Follows a base image, or just its tag, through properties and records what it comes to.
fn image(poms: &[Pom], chain: &[usize], owner: usize, declared: &DeclaredImage, found: &mut Scan) {
    let raw = &declared.reference;
    let tag = docker::split(raw)
        .tag
        .filter(|(_, t)| reference(t).is_some() && !raw[..raw.len() - t.len()].contains('$'));
    // `postgres:${postgres.version}` follows the tag; `${base.image}` the whole reference.
    let (value, offset) = tag.map_or((raw.as_str(), 0), |(offset, t)| (t, offset));
    let version = Declared {
        group: String::new(),
        artifact: String::new(),
        version: value.to_string(),
        span: declared.span.start + offset..declared.span.start + offset + value.len(),
        profile: declared.profile,
        is_parent: false,
    };
    let skip = |reason: String| Skipped {
        file: poms[owner].path.clone(),
        name: format!("image {raw}"),
        reason,
    };
    match resolve(poms, chain, owner, &version) {
        Resolved::Site(site, via) => {
            let before = found.usages.len();
            if tag.is_some() {
                let name = &raw[..offset - 1];
                if docker::is_name(name) && docker::tag::is_tag(&site.text) {
                    found
                        .usages
                        .push(docker::usage(name, site, ("", ""), "maven"));
                }
            } else {
                docker::declare(&site.file, site.start, &site.text, "maven", true, found);
            }
            for usage in &mut found.usages[before..] {
                usage.via.clone_from(&via);
            }
        }
        Resolved::Skip(reason) | Resolved::Undefined(reason) => found.skipped.push(skip(reason)),
    }
}

pub fn scan(files: &Files, scan: &mut Scan) {
    let mut poms = Vec::new();
    for path in &files.poms {
        match load(path) {
            Ok(pom) => poms.push(pom),
            Err(e) => scan.warnings.push(format!("{}: {e}", path.display())),
        }
    }
    // The modules of this tree, so that they are not looked up as if they were third-party releases.
    let modules: BTreeSet<(String, String, String)> = poms
        .iter()
        .map(|p| (p.group.clone(), p.artifact.clone(), p.version.clone()))
        .collect();

    let mut seen: BTreeSet<(String, String, Site)> = BTreeSet::new();
    // Declarations by owner and position: those some POM could resolve, and those one could not.
    let mut resolved: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut undefined: BTreeMap<(usize, usize), Skipped> = BTreeMap::new();
    for context in 0..poms.len() {
        let mut chain = vec![context];
        while let Some(parent) = local_parent(&poms, chain[chain.len() - 1]) {
            if chain.contains(&parent) {
                break;
            }
            chain.push(parent);
        }
        for &owner in &chain {
            for declared in &poms[owner].images {
                image(&poms, &chain, owner, declared, scan);
            }
        }
        // A declaration inherited from a parent is resolved again here: this POM may override its property.
        for (depth, &owner) in chain.iter().enumerate() {
            for (position, declared) in poms[owner].declared.iter().enumerate() {
                if declared.is_parent && depth > 0 {
                    continue;
                }
                let (Some(group), Some(artifact)) = (
                    interpolate(&poms, &chain, &declared.group),
                    interpolate(&poms, &chain, &declared.artifact),
                ) else {
                    continue;
                };
                let own_module = modules.iter().any(|(g, a, v)| {
                    *g == group
                        && *a == artifact
                        && (declared.version == *v || declared.version.contains("project."))
                }) || (declared.is_parent && local_parent(&poms, owner).is_some());
                if own_module {
                    continue;
                }
                let skipped = |reason: String| Skipped {
                    file: poms[owner].path.clone(),
                    name: format!("{group}:{artifact}"),
                    reason,
                };
                match resolve(&poms, &chain, owner, declared) {
                    Resolved::Site(site, via) => {
                        resolved.insert((owner, position));
                        if seen.insert((group.clone(), artifact.clone(), site.clone())) {
                            scan.usages.push(Usage {
                                group,
                                artifact,
                                build: Build::Maven,
                                plugin_id: None,
                                declared_in: poms[owner].path.clone(),
                                site,
                                via,
                                image: None,
                            });
                        }
                    }
                    Resolved::Skip(reason) => scan.skipped.push(skipped(reason)),
                    Resolved::Undefined(reason) => {
                        undefined.insert((owner, position), skipped(reason));
                    }
                }
            }
        }
    }
    // A parent's image is met again from each of its modules.
    let mut images = BTreeSet::new();
    scan.usages
        .retain(|u| u.image.is_none() || images.insert((u.group.clone(), u.site.clone())));
    // A property only a child defines is fine; report the ones nobody does.
    undefined.retain(|declaration, _| !resolved.contains(declaration));
    scan.skipped.extend(undefined.into_values());
    for pom in &poms {
        repositories(pom, scan);
    }
    for path in &files.extensions {
        extensions(path, scan);
    }
}
