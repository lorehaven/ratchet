//! Picks dependency declarations, version variables and repositories out of a script's tokens.

use super::lexer::{Token, tokenize};
use crate::model::Site;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum Version {
    Literal(Site),
    /// A variable, constant or property, by its name without `$`, `ext.` and the like.
    Reference(String),
    Unsupported(String),
}

#[derive(Debug, Clone)]
pub struct Declaration {
    pub group: String,
    pub artifact: String,
    pub plugin: Option<String>,
    pub version: Version,
}

#[derive(Debug, Clone)]
pub enum Value {
    Literal(Site),
    /// The variable takes its value from another name, e.g. `by project`.
    Alias(String),
}

#[derive(Debug, Clone)]
pub struct Definition {
    pub name: String,
    /// The enclosing `object`s, e.g. `Versions`.
    pub scope: Option<String>,
    pub file: PathBuf,
    pub value: Value,
}

#[derive(Debug, Default)]
pub struct Script {
    pub declarations: Vec<Declaration>,
    pub definitions: Vec<Definition>,
    pub repositories: Vec<String>,
}

fn looks_like_version(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_+".contains(c))
}

fn is_coordinate_part(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_alphabetic())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
}

/// `rootProject.ext.kotlinVersion`, `property("kotlinVersion")` and `kotlinVersion` all name the same thing.
fn reference_name(expression: &str) -> Option<String> {
    let mut text = expression.trim();
    if let Some(open) = text.find(['(', '[']) {
        let head = &text[..open];
        let accessor = head.rsplit('.').next().unwrap_or(head);
        if matches!(
            accessor,
            "property" | "findProperty" | "extra" | "ext" | "properties"
        ) {
            let quoted = &text[open + 1..];
            return quoted.split(['"', '\'']).nth(1).map(str::to_string);
        }
        text = head;
    }
    for prefix in [
        "rootProject.",
        "project.",
        "ext.",
        "extra.",
        "rootProject.",
        "ext.",
    ] {
        text = text.strip_prefix(prefix).unwrap_or(text);
    }
    let name = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    name.then(|| text.to_string())
}

fn version_of(file: &Path, start: usize, text: &str) -> Version {
    if let Some(expression) = text.strip_prefix('$') {
        let inner = expression
            .strip_prefix('{')
            .map_or(Some(expression), |e| e.strip_suffix('}'));
        return inner.and_then(reference_name).map_or_else(
            || Version::Unsupported(format!("composed version `{text}`")),
            Version::Reference,
        );
    }
    if text.ends_with('+') || text.starts_with(['[', '(']) || text.starts_with("latest.") {
        return Version::Unsupported(format!("dynamic version `{text}`"));
    }
    if looks_like_version(text) {
        Version::Literal(Site::new(
            file.to_path_buf(),
            start..start + text.len(),
            text,
        ))
    } else {
        Version::Unsupported(format!("unrecognised version `{text}`"))
    }
}

/// `group:artifact:version[:classifier][@type]` inside a string literal.
fn coordinate(file: &Path, start: usize, text: &str) -> Option<Declaration> {
    let mut parts = text.splitn(3, ':');
    let (group, artifact, rest) = (parts.next()?, parts.next()?, parts.next()?);
    if !is_coordinate_part(group) || !is_coordinate_part(artifact) {
        return None;
    }
    let end = if rest.starts_with("${") {
        rest.find('}')? + 1
    } else {
        rest.find([':', '@']).unwrap_or(rest.len())
    };
    let raw = &rest[..end];
    if !raw.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '$' | '[' | '(')) {
        return None;
    }
    // `db:admin:5432` is not a library, and its name must not be sent anywhere.
    if !raw.starts_with(['$', '[', '(']) && !raw.contains('.') && !group.contains('.') {
        return None;
    }
    let tail = &rest[end..];
    if !tail.is_empty() && !tail.starts_with([':', '@']) {
        return Some(Declaration {
            group: group.to_string(),
            artifact: artifact.to_string(),
            plugin: None,
            version: Version::Unsupported(format!("composed version `{rest}`")),
        });
    }
    let offset = start + group.len() + artifact.len() + 2;
    Some(Declaration {
        group: group.to_string(),
        artifact: artifact.to_string(),
        plugin: None,
        version: version_of(file, offset, raw),
    })
}

struct Reader<'a> {
    file: &'a Path,
    tokens: &'a [Token],
}

impl Reader<'_> {
    fn punct(&self, at: usize, c: char) -> bool {
        self.tokens.get(at) == Some(&Token::Punct(c))
    }

    fn word(&self, at: usize) -> Option<&str> {
        match self.tokens.get(at) {
            Some(Token::Word(w)) => Some(w),
            _ => None,
        }
    }

    fn string(&self, at: usize) -> Option<(usize, &str)> {
        match self.tokens.get(at) {
            Some(Token::Str { span, text }) => Some((span.start, text)),
            _ => None,
        }
    }

    /// A dotted name, optionally ending in a call or index with one string, starting at `at`.
    fn expression(&self, mut at: usize) -> Option<(String, usize)> {
        let mut text = self.word(at)?.to_string();
        at += 1;
        loop {
            if self.punct(at, '.') && self.word(at + 1).is_some() {
                text.push('.');
                text.push_str(self.word(at + 1)?);
                at += 2;
            } else if (self.punct(at, '(') || self.punct(at, '[')) && self.string(at + 1).is_some()
            {
                text.push_str(&format!("(\"{}\")", self.string(at + 1)?.1));
                at += 3;
            } else {
                return Some((text, at));
            }
        }
    }

    /// The version written at `at`: a string or a reference.
    fn version_at(&self, at: usize) -> Option<Version> {
        if let Some((start, text)) = self.string(at) {
            return Some(version_of(self.file, start, text));
        }
        let (expression, _) = self.expression(at)?;
        reference_name(&expression).map(Version::Reference)
    }

    /// `id("x") version "1"`, `id 'x' version '1'` and `kotlin("jvm") version "1"`.
    fn plugin(&self, at: usize) -> Option<Declaration> {
        let keyword = self.word(at)?;
        if keyword != "id" && keyword != "kotlin" {
            return None;
        }
        let mut i = at + 1;
        let parenthesis = self.punct(i, '(');
        i += usize::from(parenthesis);
        let (_, name) = self.string(i)?;
        i += 1;
        if parenthesis {
            if !self.punct(i, ')') {
                return None;
            }
            i += 1;
        }
        i += usize::from(self.punct(i, '.'));
        if self.word(i)? != "version" {
            return None;
        }
        i += 1;
        i += usize::from(self.punct(i, '('));
        let id = if keyword == "kotlin" {
            format!("org.jetbrains.kotlin.{name}")
        } else {
            name.to_string()
        };
        Some(Declaration {
            group: id.clone(),
            artifact: format!("{id}{}", super::PLUGIN_MARKER),
            plugin: Some(id),
            version: self.version_at(i)?,
        })
    }

    /// `group: 'g', name: 'a', version: 'v'` and its Kotlin spelling with `=`.
    fn map_notation(&self, at: usize) -> Option<Declaration> {
        let mut i = at;
        let mut parts = Vec::new();
        for (index, key) in ["group", "name", "version"].into_iter().enumerate() {
            if self.word(i)? != key || !(self.punct(i + 1, ':') || self.punct(i + 1, '=')) {
                return None;
            }
            i += 2;
            if index == 2 {
                break;
            }
            parts.push(self.string(i)?.1.to_string());
            i += 1;
            while self.punct(i, ',') || self.tokens.get(i) == Some(&Token::Newline) {
                i += 1;
            }
        }
        Some(Declaration {
            group: parts.first()?.clone(),
            artifact: parts.get(1)?.clone(),
            plugin: None,
            version: self.version_at(i)?,
        })
    }

    /// The value assigned to the variable whose name is the word at `at`.
    fn assignment(&self, at: usize) -> Option<(String, Value)> {
        let name = self.word(at)?;
        let literal = |i: usize| {
            let (start, text) = self.string(i)?;
            looks_like_version(text).then(|| {
                Value::Literal(Site::new(
                    self.file.to_path_buf(),
                    start..start + text.len(),
                    text,
                ))
            })
        };
        // set("name", "1.0")
        if name == "set" && self.punct(at + 1, '(') && self.punct(at + 3, ',') {
            let key = self.string(at + 2)?.1.to_string();
            return literal(at + 4).map(|v| (key, v));
        }
        // extra["name"] = "1.0"
        if matches!(name, "extra" | "ext")
            && self.punct(at + 1, '[')
            && self.punct(at + 3, ']')
            && self.punct(at + 4, '=')
        {
            let key = self.string(at + 2)?.1.to_string();
            return literal(at + 5).map(|v| (key, v));
        }
        let mut i = at + 1;
        // A Kotlin type annotation.
        if self.punct(i, ':') && self.word(i + 1).is_some() {
            i += 2;
        }
        if self.word(i) == Some("by") {
            // val x by extra("1.0") / val x: String by project
            if matches!(self.word(i + 1), Some("extra")) && self.punct(i + 2, '(') {
                return literal(i + 3).map(|v| (name.to_string(), v));
            }
            let delegated = matches!(
                self.word(i + 1),
                Some("project" | "settings" | "rootProject" | "extra")
            );
            return delegated.then(|| (name.to_string(), Value::Alias(name.to_string())));
        }
        if !self.punct(i, '=') || self.punct(i + 1, '=') {
            return None;
        }
        if let Some(value) = literal(i + 1) {
            return Some((name.to_string(), value));
        }
        // val x = extra["y"] as String
        let (expression, _) = self.expression(i + 1)?;
        if !expression.contains('(') {
            return None;
        }
        reference_name(&expression).map(|other| (name.to_string(), Value::Alias(other)))
    }
}

pub fn parse(file: &Path, source: &str) -> Script {
    let tokens = tokenize(source);
    let reader = Reader {
        file,
        tokens: &tokens,
    };
    let mut script = Script::default();
    let mut depth = 0_usize;
    let mut objects: Vec<(usize, String)> = Vec::new();
    let mut pending_object = None;
    for (i, token) in tokens.iter().enumerate() {
        match token {
            Token::Punct('{') => {
                depth += 1;
                if let Some(name) = pending_object.take() {
                    objects.push((depth, name));
                }
            }
            Token::Punct('}') => {
                objects.retain(|(d, _)| *d < depth);
                depth = depth.saturating_sub(1);
            }
            Token::Str { span, text } => {
                let after_url = (1..=4).filter_map(|back| i.checked_sub(back)).any(|j| {
                    matches!(
                        reader.word(j),
                        Some("url" | "setUrl" | "maven" | "artifactUrl")
                    )
                });
                if after_url && text.starts_with("http") {
                    if !text.contains('$') {
                        script.repositories.push(text.clone());
                    }
                } else {
                    script
                        .declarations
                        .extend(coordinate(file, span.start, text));
                }
            }
            Token::Word(word) => {
                if word == "object" {
                    pending_object = reader.word(i + 1).map(str::to_string);
                }
                script.declarations.extend(reader.plugin(i));
                script.declarations.extend(reader.map_notation(i));
                // Not a member access (`project.version = ...`), except through `ext`.
                let member = i > 0 && reader.punct(i - 1, '.');
                let through_ext =
                    member && i > 1 && matches!(reader.word(i - 2), Some("ext" | "extra"));
                // `group` and `version` are the project's own coordinates, not variables.
                if (!member || through_ext)
                    && !matches!(word.as_str(), "version" | "group")
                    && let Some((name, value)) = reader.assignment(i)
                {
                    let scope = objects
                        .iter()
                        .map(|(_, n)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    script.definitions.push(Definition {
                        name,
                        scope: (!scope.is_empty()).then_some(scope),
                        file: file.to_path_buf(),
                        value,
                    });
                }
            }
            _ => {}
        }
    }
    for (name, url) in [
        ("mavenCentral", "https://repo.maven.apache.org/maven2/"),
        ("google", "https://dl.google.com/dl/android/maven2/"),
        ("gradlePluginPortal", "https://plugins.gradle.org/m2/"),
    ] {
        let called =
            (0..tokens.len()).any(|i| reader.word(i) == Some(name) && reader.punct(i + 1, '('));
        if called {
            script.repositories.push(url.to_string());
        }
    }
    script
}

/// The `key=value` lines of `gradle.properties`.
pub fn properties(file: &Path, source: &str) -> Script {
    let mut script = Script::default();
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if !trimmed.starts_with(['#', '!'])
            && let Some(separator) = line.find(['=', ':'])
        {
            let name = line[..separator].trim();
            let raw = &line[separator + 1..];
            let value = raw.trim();
            if looks_like_version(value) {
                let start = offset + separator + 1 + (raw.len() - raw.trim_start().len());
                script.definitions.push(Definition {
                    name: name.to_string(),
                    scope: None,
                    file: file.to_path_buf(),
                    value: Value::Literal(Site::new(
                        file.to_path_buf(),
                        start..start + value.len(),
                        value,
                    )),
                });
            }
        }
        offset += line.len();
    }
    script
}
