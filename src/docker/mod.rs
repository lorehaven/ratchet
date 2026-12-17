//! Docker images: the references a project makes to them, and what a registry has newer.

mod files;
pub mod registry;
pub mod tag;

pub use files::{read_code, read_dockerfile, read_properties, read_yaml};

use crate::model::{Build, Image, Scan, Site, Skipped, Usage};
use std::path::Path;

pub const DOCKER_HUB: &str = "docker.io";

/// An image reference taken apart. Offsets are into the text it was read from.
#[derive(Debug, PartialEq, Eq)]
pub struct Reference<'a> {
    pub name: &'a str,
    pub tag: Option<(usize, &'a str)>,
    pub digest: bool,
}

/// Splits `[registry/]path[:tag][@digest]`, keeping `${...}` in one piece.
#[must_use]
pub fn split(text: &str) -> Reference<'_> {
    let (body, digest) = text
        .split_once('@')
        .map_or((text, false), |(body, _)| (body, true));
    let mut depth = 0_usize;
    let mut colon = None;
    for (i, c) in body.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => colon = None,
            ':' if depth == 0 && colon.is_none() => colon = Some(i),
            _ => {}
        }
    }
    Reference {
        name: colon.map_or(body, |c| &body[..c]),
        tag: colon.map(|c| (c + 1, &body[c + 1..])),
        digest,
    }
}

/// The registry host and the repository within it, as the registry knows them.
#[must_use]
pub fn locate(name: &str) -> (String, String) {
    match name.split_once('/') {
        Some((host, path)) if host.contains(['.', ':']) || host == "localhost" => {
            let host = match host {
                "index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" => {
                    DOCKER_HUB
                }
                other => other,
            };
            let path = if host == DOCKER_HUB && !path.contains('/') {
                format!("library/{path}")
            } else {
                path.to_string()
            };
            (host.to_string(), path)
        }
        Some(_) => (DOCKER_HUB.to_string(), name.to_string()),
        None => (DOCKER_HUB.to_string(), format!("library/{name}")),
    }
}

/// Whether a text can be an image name: lowercase path components, optionally behind a host.
#[must_use]
pub fn is_name(name: &str) -> bool {
    let (host, path) = match name.split_once('/') {
        Some((host, path)) if host.contains(['.', ':']) || host == "localhost" => {
            (Some(host), path)
        }
        // A host on its own is no image, and must not be taken for one on Docker Hub.
        None if name.contains('.') => return false,
        _ => (None, name),
    };
    let host_ok = host.is_none_or(|h| {
        h.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c))
    });
    host_ok
        && path.split('/').all(|part| {
            part.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
        })
}

/// Text that some tool fills in before Docker sees it.
#[must_use]
pub fn is_template(text: &str) -> bool {
    ["{{", "<<", "${", "$(", "@@"]
        .iter()
        .any(|marker| text.contains(marker))
        || text.starts_with('$')
}

/// A usage of image `name`, whose tag is `prefix` + the text at `site` + `suffix`.
#[must_use]
pub fn usage(name: &str, site: Site, affix: (&str, &str), manager: &'static str) -> Usage {
    Usage {
        group: name.to_string(),
        artifact: name.rsplit('/').next().unwrap_or(name).to_string(),
        build: Build::Docker,
        plugin_id: None,
        declared_in: site.file.clone(),
        site,
        via: None,
        image: Some(Image {
            manager,
            prefix: affix.0.to_string(),
            suffix: affix.1.to_string(),
        }),
    }
}

/// `${NAME:-default}` somewhere in a tag: what is before it, the default and its offset, and what is after.
fn defaulted(tag: &str) -> Option<(&str, usize, &str, &str)> {
    let start = tag.find("${")?;
    let end = start + tag[start..].find('}')?;
    let inner = &tag[start + 2..end];
    let operator = inner.find('-')?;
    let default = &inner[operator + 1..];
    let (prefix, suffix) = (&tag[..start], &tag[end + 1..]);
    (!default.is_empty() && !is_template(prefix) && !is_template(suffix) && !is_template(default))
        .then_some((prefix, start + 2 + operator + 1, default, suffix))
}

/// Records the reference `text`, found `at` that byte of `file`. `untagged` says whether a reference without a tag
/// is worth mentioning: in a Dockerfile it is a choice to follow `latest`, elsewhere it may not be an image at all.
pub(crate) fn declare(
    file: &Path,
    at: usize,
    text: &str,
    manager: &'static str,
    untagged: bool,
    scan: &mut Scan,
) {
    let reference = split(text);
    let skip = |scan: &mut Scan, reason: &str| {
        scan.skipped.push(Skipped {
            file: file.to_path_buf(),
            name: format!("image {text}"),
            reason: reason.to_string(),
        });
    };
    if !is_name(reference.name) {
        // `{{ .Values.image }}` and the like are filled in from values that are read themselves.
        if reference.name.contains("${") && untagged {
            skip(scan, "the image name comes from a variable");
        }
        return;
    }
    if reference.digest {
        return skip(scan, "pinned by digest");
    }
    let Some((offset, tag)) = reference.tag else {
        if untagged {
            skip(scan, "no tag, so it follows `latest`");
        }
        return;
    };
    let (prefix, from, value, suffix) = if let Some(found) = defaulted(tag) {
        found
    } else if is_template(tag) {
        return skip(scan, "the tag comes from a variable or placeholder");
    } else {
        ("", 0, tag, "")
    };
    if !tag::is_tag(value) {
        return;
    }
    let start = at + offset + from;
    let site = Site::new(file.to_path_buf(), start..start + value.len(), value);
    scan.usages
        .push(usage(reference.name, site, (prefix, suffix), manager));
}
