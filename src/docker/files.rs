//! Where images are named: Dockerfiles, YAML (Compose, Kubernetes, Helm values), `testcontainers.properties` and
//! the sources of tests that start containers.

use super::{declare, is_name, is_template, split, tag, usage};
use crate::gradle::lexer::{Token, tokenize};
use crate::model::{Scan, Site, Skipped};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

/// The words of `line` with their byte offsets in the file.
fn words(line: &str, offset: usize) -> impl Iterator<Item = (usize, &str)> {
    line.split_ascii_whitespace()
        .map(move |w| (offset + (w.as_ptr() as usize - line.as_ptr() as usize), w))
}

fn unquote(at: usize, text: &str) -> (usize, &str) {
    for quote in ['"', '\''] {
        if let Some(inner) = text.strip_prefix(quote).and_then(|t| t.strip_suffix(quote)) {
            return (at + 1, inner);
        }
    }
    (at, text)
}

/// `$NAME` or `${NAME}` in `text`: its range and the name.
fn variable(text: &str) -> Option<(Range<usize>, &str)> {
    let start = text.find('$')?;
    let rest = &text[start + 1..];
    if let Some(braced) = rest.strip_prefix('{') {
        let end = braced.find('}')?;
        let name = &braced[..end];
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
            .then_some((start..start + end + 3, name))
    } else {
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        (end > 0).then(|| (start..start + end + 1, &rest[..end]))
    }
}

/// A `FROM` (or `COPY --from`) reference, following the `ARG` defaults declared above the first stage.
fn from(
    file: &Path,
    at: usize,
    text: &str,
    arguments: &BTreeMap<&str, (usize, &str)>,
    scan: &mut Scan,
) {
    if !text.contains('$') {
        return declare(file, at, text, "dockerfile", true, scan);
    }
    // `FROM $BASE`: the argument holds the whole reference.
    if let Some((range, name)) = variable(text)
        && range == (0..text.len())
        && let Some(&(at, value)) = arguments.get(name)
        && !value.contains('$')
    {
        let before = scan.usages.len();
        declare(file, at, value, "dockerfile", true, scan);
        for found in &mut scan.usages[before..] {
            found.via = Some(format!("ARG {name}"));
        }
        return;
    }
    let reference = split(text);
    // `FROM ${REGISTRY}/alpine:3.18`
    let mut image = reference.name.to_string();
    while let Some((range, name)) = variable(&image) {
        let Some(&(_, value)) = arguments.get(name).filter(|(_, v)| !v.contains('$')) else {
            break;
        };
        image.replace_range(range, value);
    }
    let resolved = reference.tag.and_then(|(offset, written)| {
        let Some((range, name)) = variable(written) else {
            let site = Site::new(
                file.to_path_buf(),
                at + offset..at + offset + written.len(),
                written,
            );
            return Some((site, "", "", None));
        };
        let &(value_at, value) = arguments.get(name)?;
        let (prefix, suffix) = (&written[..range.start], &written[range.end..]);
        let site = Site::new(file.to_path_buf(), value_at..value_at + value.len(), value);
        (!prefix.contains('$') && !suffix.contains('$'))
            .then(|| (site, prefix, suffix, Some(format!("ARG {name}"))))
    });
    match resolved {
        Some((site, prefix, suffix, via))
            if is_name(&image) && !reference.digest && tag::is_tag(&site.text) =>
        {
            let mut found = usage(&image, site, (prefix, suffix), "dockerfile");
            found.via = via;
            scan.usages.push(found);
        }
        _ => scan.skipped.push(Skipped {
            file: file.to_path_buf(),
            name: format!("image {text}"),
            reason: "set by a build argument without a usable default".to_string(),
        }),
    }
}

pub fn read_dockerfile(file: &Path, source: &str, scan: &mut Scan) {
    let mut arguments: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
    let mut stages: BTreeSet<String> = BTreeSet::new();
    let mut offset = 0;
    let mut continued = false;
    for line in source.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        // The rest of a `RUN` is a shell script, whatever its words look like.
        let belongs_above = continued;
        continued = trimmed.ends_with('\\');
        if belongs_above {
            continue;
        }
        let mut words = words(line, start);
        let Some((_, instruction)) = words.next() else {
            continue;
        };
        match instruction.to_ascii_uppercase().as_str() {
            "ARG" if stages.is_empty() => {
                for (at, word) in words {
                    if let Some((name, value)) = word.split_once('=') {
                        arguments.insert(name, unquote(at + name.len() + 1, value));
                    }
                }
            }
            "FROM" => {
                let mut rest = words.filter(|(_, w)| !w.starts_with("--"));
                let Some((at, image)) = rest.next() else {
                    continue;
                };
                if image != "scratch" && !stages.contains(&image.to_ascii_lowercase()) {
                    from(file, at, image, &arguments, scan);
                }
                // Every stage counts, named or not, so that later `ARG`s are known to be inside one.
                let name = match (rest.next(), rest.next()) {
                    (Some((_, keyword)), Some((_, name))) if keyword.eq_ignore_ascii_case("as") => {
                        name.to_ascii_lowercase()
                    }
                    _ => String::new(),
                };
                stages.insert(name);
            }
            "COPY" => {
                for (at, word) in words {
                    if let Some(image) = word.strip_prefix("--from=")
                        && !stages.contains(&image.to_ascii_lowercase())
                        && image.contains([':', '/'])
                    {
                        from(file, at + "--from=".len(), image, &arguments, scan);
                    }
                }
            }
            _ => {}
        }
    }
}

/// A scalar value and the offset of its text.
type Scalar<'a> = (usize, &'a str);

/// `key: value` of one line: the column of the key, the key, the value if there is one on the line.
fn entry(line: &str, offset: usize) -> Option<(usize, bool, &str, Option<Scalar<'_>>)> {
    let mut body = line.trim_end();
    let mut column = body.len() - body.trim_start().len();
    body = body.trim_start();
    let mut item = false;
    while let Some(rest) = body.strip_prefix("- ") {
        item = true;
        column += body.len() - rest.trim_start().len();
        body = rest.trim_start();
    }
    if body.starts_with('#') {
        return None;
    }
    let colon = body
        .find(": ")
        .or_else(|| body.strip_suffix(':').map(str::len))?;
    let key = body[..colon].trim_matches(['"', '\'']);
    let after = &body[colon + 1..];
    let value = after.trim_start();
    let at = offset + (value.as_ptr() as usize - line.as_ptr() as usize);
    let scalar = match value.chars().next() {
        None | Some('#') => None,
        Some(quote @ ('"' | '\'')) => value[1..].find(quote).map(|end| (at + 1, &value[1..=end])),
        Some(_) => {
            let end = value.find(" #").unwrap_or(value.len());
            Some((at, value[..end].trim_end()))
        }
    };
    Some((column, item, key, scalar))
}

/// The keys of one YAML mapping that can describe an image.
#[derive(Default)]
struct Mapping<'a> {
    column: usize,
    keys: BTreeMap<&'a str, Scalar<'a>>,
}

/// Helm's way: `repository:` and `tag:` side by side, sometimes with `registry:` or a name to append.
fn pair(file: &Path, mapping: &Mapping<'_>, scan: &mut Scan) {
    let value = |key: &str| {
        mapping
            .keys
            .get(key)
            .copied()
            .filter(|(_, v)| !v.is_empty())
    };
    let (Some((_, repository)), Some((at, written))) = (value("repository"), value("tag")) else {
        return;
    };
    let mut name = value("registry").map_or_else(
        || repository.to_string(),
        |(_, registry)| format!("{}/{repository}", registry.trim_end_matches('/')),
    );
    if name.ends_with('/')
        && let Some((_, suffix)) = value("appName")
    {
        name.push_str(suffix);
    }
    if is_template(&name) || is_template(written) {
        scan.skipped.push(Skipped {
            file: file.to_path_buf(),
            name: format!("image {name}:{written}"),
            reason: "filled in from a variable or placeholder".to_string(),
        });
    } else if is_name(&name) && tag::is_tag(written) {
        let site = Site::new(file.to_path_buf(), at..at + written.len(), written);
        scan.usages
            .push(usage(&name, site, ("", ""), "helm-values"));
    }
}

pub fn read_yaml(file: &Path, source: &str, scan: &mut Scan) {
    let compose = file
        .file_name()
        .is_some_and(|n| n.to_string_lossy().contains("compose"));
    let manager = if compose {
        "docker-compose"
    } else {
        "kubernetes"
    };
    let mut open: Vec<Mapping<'_>> = Vec::new();
    let mut block = None;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let indent = line.len() - line.trim_start().len();
        // The lines of a `|` or `>` block are text, not YAML.
        if block.is_some_and(|b| indent > b || line.trim().is_empty()) {
            continue;
        }
        block = None;
        let document = line.starts_with("---");
        let parsed = entry(line, start);
        let new_item = line.trim_start().starts_with('-');
        if parsed.is_none() && !document && !new_item {
            continue;
        }
        let column = parsed.map_or(if document { 0 } else { indent + 1 }, |p| p.0);
        while open
            .last()
            .is_some_and(|m| document || m.column > column || (new_item && m.column >= column))
        {
            if let Some(done) = open.pop() {
                pair(file, &done, scan);
            }
        }
        let Some((column, _, key, value)) = parsed else {
            continue;
        };
        if value.is_some_and(|(_, v)| v.starts_with(['|', '>'])) {
            block = Some(column);
            continue;
        }
        if open.last().is_none_or(|m| m.column < column) {
            open.push(Mapping {
                column,
                ..Mapping::default()
            });
        }
        let Some(value) = value else { continue };
        if key == "image" {
            declare(file, value.0, value.1, manager, compose, scan);
        } else if let Some(mapping) = open.last_mut() {
            mapping.keys.insert(key, value);
        }
    }
    for done in open.iter().rev() {
        pair(file, done, scan);
    }
}

/// `testcontainers.properties`: `ryuk.container.image=...` and its relatives.
pub fn read_properties(file: &Path, source: &str, scan: &mut Scan) {
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        if line.trim_start().starts_with(['#', '!']) {
            continue;
        }
        if let Some((key, rest)) = line.split_once('=')
            && key.trim().ends_with("image")
        {
            let value = rest.trim();
            let at = start + key.len() + 1 + (rest.len() - rest.trim_start().len());
            declare(file, at, value, "testcontainers", true, scan);
        }
    }
}

/// Image names handed to Testcontainers in Java, Kotlin or Groovy sources: `DockerImageName.parse("...")`, a
/// `...Container("...")` constructor, or a constant whose name says it is an image.
pub fn read_code(file: &Path, source: &str, scan: &mut Scan) {
    if !source.contains("testcontainers") && !source.contains("DockerImageName") {
        return;
    }
    let tokens: Vec<Token> = tokenize(source)
        .into_iter()
        .filter(|t| *t != Token::Newline)
        .collect();
    let word = |i: usize| match tokens.get(i) {
        Some(Token::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    let punct = |i: usize, c: char| tokens.get(i) == Some(&Token::Punct(c));
    for (i, token) in tokens.iter().enumerate() {
        let Token::Str { span, text } = token else {
            continue;
        };
        let Some(before) = i.checked_sub(1) else {
            continue;
        };
        let argument = punct(before, '(') && before >= 1 && {
            let mut callee = before - 1;
            // Over `<>` or `<?>` between a class name and its arguments.
            if punct(callee, '>') {
                while callee > 0 && !punct(callee, '<') {
                    callee -= 1;
                }
                callee = callee.saturating_sub(1);
            }
            word(callee).is_some_and(|name| {
                name.ends_with("Container")
                    || name == "DockerImageName"
                    || (matches!(name, "parse" | "of")
                        && callee >= 2
                        && word(callee - 2) == Some("DockerImageName"))
            })
        };
        let constant = punct(before, '=')
            && before >= 1
            && word(before - 1).is_some_and(|n| n.to_ascii_lowercase().contains("image"));
        if (argument || constant) && split(text).tag.is_some() {
            declare(file, span.start, text, "testcontainers", false, scan);
        }
    }
}
