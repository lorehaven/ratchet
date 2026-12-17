//! Gradle version catalogs. A small TOML reader that keeps the position of every string.

use super::plugin_usage;
use crate::model::{Build, Scan, Site, Skipped, Usage};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;

#[derive(Debug)]
enum Node {
    Text(Range<usize>, String),
    Table(BTreeMap<String, Node>),
    /// Numbers, booleans and arrays: nothing a version is read from.
    Other,
}

impl Node {
    fn table(&self) -> Option<&BTreeMap<String, Self>> {
        match self {
            Self::Table(t) => Some(t),
            _ => None,
        }
    }

    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(_, t) => Some(t),
            _ => None,
        }
    }
}

struct Parser<'a> {
    source: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.source[self.at..].chars().next()
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.peek() == Some(c);
        if found {
            self.at += c.len_utf8();
        }
        found
    }

    /// Skips blanks and comments, and line breaks too when `lines` is set.
    fn skip(&mut self, lines: bool) {
        while let Some(c) = self.peek() {
            if c == '#' {
                self.at += self.source[self.at..]
                    .find('\n')
                    .unwrap_or(self.source.len() - self.at);
            } else if c == ' ' || c == '\t' || (lines && (c == '\n' || c == '\r')) {
                self.at += 1;
            } else {
                break;
            }
        }
    }

    fn error(&self, what: &str) -> String {
        let line = self.source[..self.at].matches('\n').count() + 1;
        format!("line {line}: {what}")
    }

    fn string(&mut self) -> Result<(Range<usize>, String), String> {
        let rest = &self.source[self.at..];
        let quote = rest
            .chars()
            .next()
            .ok_or_else(|| self.error("expected a string"))?;
        let triple: String = std::iter::repeat_n(quote, 3).collect();
        let delimiter = if rest.starts_with(&triple) {
            triple
        } else {
            quote.to_string()
        };
        let start = self.at + delimiter.len();
        let mut end = start;
        loop {
            let tail = &self.source[end..];
            if tail.starts_with(&delimiter) {
                break;
            }
            let mut chars = tail.chars();
            let c = chars
                .next()
                .ok_or_else(|| self.error("unterminated string"))?;
            end += c.len_utf8();
            if c == '\\' && quote == '"' {
                end += chars.next().map_or(0, char::len_utf8);
            }
        }
        self.at = end + delimiter.len();
        Ok((start..end, self.source[start..end].to_string()))
    }

    fn key(&mut self) -> Result<Vec<String>, String> {
        let mut path = Vec::new();
        loop {
            self.skip(false);
            if matches!(self.peek(), Some('"' | '\'')) {
                path.push(self.string()?.1);
            } else {
                let length = self.source[self.at..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                    .unwrap_or(self.source.len() - self.at);
                if length == 0 {
                    return Err(self.error("expected a key"));
                }
                path.push(self.source[self.at..self.at + length].to_string());
                self.at += length;
            }
            self.skip(false);
            if !self.eat('.') {
                return Ok(path);
            }
        }
    }

    fn value(&mut self) -> Result<Node, String> {
        self.skip(false);
        match self.peek() {
            Some('"' | '\'') => {
                let (span, text) = self.string()?;
                Ok(Node::Text(span, text))
            }
            Some('{') => {
                self.at += 1;
                let mut table = BTreeMap::new();
                loop {
                    self.skip(true);
                    if self.eat('}') {
                        return Ok(Node::Table(table));
                    }
                    let path = self.key()?;
                    if !self.eat('=') {
                        return Err(self.error("expected `=`"));
                    }
                    let value = self.value()?;
                    insert(&mut table, &path, value);
                    self.skip(true);
                    self.eat(',');
                }
            }
            Some('[') => {
                self.at += 1;
                loop {
                    self.skip(true);
                    if self.eat(']') {
                        return Ok(Node::Other);
                    }
                    self.value()?;
                    self.skip(true);
                    self.eat(',');
                }
            }
            _ => {
                let length = self.source[self.at..]
                    .find([',', '}', ']', '\n', '#'])
                    .unwrap_or(self.source.len() - self.at);
                if length == 0 {
                    return Err(self.error("expected a value"));
                }
                self.at += length;
                Ok(Node::Other)
            }
        }
    }

    fn document(mut self) -> Result<BTreeMap<String, Node>, String> {
        let mut root = BTreeMap::new();
        let mut table = Vec::new();
        loop {
            self.skip(true);
            if self.peek().is_none() {
                return Ok(root);
            }
            if self.eat('[') {
                table = self.key()?;
                if !self.eat(']') {
                    return Err(self.error("expected `]`"));
                }
                continue;
            }
            let mut path = table.clone();
            path.extend(self.key()?);
            if !self.eat('=') {
                return Err(self.error("expected `=`"));
            }
            let value = self.value()?;
            insert(&mut root, &path, value);
        }
    }
}

fn insert(table: &mut BTreeMap<String, Node>, path: &[String], value: Node) {
    match path {
        [] => {}
        [last] => {
            table.insert(last.clone(), value);
        }
        [first, rest @ ..] => {
            let child = table
                .entry(first.clone())
                .or_insert_with(|| Node::Table(BTreeMap::new()));
            if let Node::Table(child) = child {
                insert(child, rest, value);
            }
        }
    }
}

/// The one string a version node stands for: itself, or the single `strictly` / `require` / `prefer` inside it.
fn literal<'a>(file: &Path, node: &'a Node) -> Result<(Site, &'a str), String> {
    let (span, text) = match node {
        Node::Text(span, text) => (span, text),
        Node::Table(rich) => {
            let found: Vec<&Node> = ["strictly", "require", "prefer"]
                .iter()
                .filter_map(|k| rich.get(*k))
                .collect();
            match found.as_slice() {
                [Node::Text(span, text)] => (span, text),
                _ => return Err("rich version with several constraints".to_string()),
            }
        }
        Node::Other => return Err("version is not a string".to_string()),
    };
    if text.starts_with(['[', '('])
        || text.ends_with('+')
        || text.contains('$')
        || text.contains("!!")
    {
        return Err(format!("dynamic or constrained version `{text}`"));
    }
    Ok((
        Site::new(file.to_path_buf(), span.clone(), text.clone()),
        text,
    ))
}

pub fn read(file: &Path, source: &str, scan: &mut Scan) -> Result<(), String> {
    let root = Parser { source, at: 0 }.document()?;
    let section = |name: &str| root.get(name).and_then(Node::table);
    let versions = section("versions");

    // A table entry's version: literal, or a pointer into `[versions]`.
    let version_of =
        |entry: &BTreeMap<String, Node>| -> Option<Result<(Site, Option<String>), String>> {
            let version = entry.get("version")?;
            if let Some(name) = version
                .table()
                .and_then(|t| t.get("ref"))
                .and_then(Node::text)
            {
                return Some(
                    versions
                        .and_then(|v| v.get(name))
                        .ok_or_else(|| format!("version.ref `{name}` does not exist"))
                        .and_then(|node| literal(file, node))
                        .map(|(site, _)| (site, Some(name.to_string()))),
                );
            }
            Some(literal(file, version).map(|(site, _)| (site, None)))
        };

    for (alias, node) in section("libraries").into_iter().flatten() {
        let mut skip = |name: String, reason: String| {
            scan.skipped.push(Skipped {
                file: file.to_path_buf(),
                name,
                reason,
            });
        };
        let parsed = match node {
            Node::Text(span, text) => {
                let parts: Vec<&str> = text.split(':').collect();
                let [group, artifact, version] = parts.as_slice() else {
                    continue;
                };
                let start = span.start + group.len() + artifact.len() + 2;
                let site = Site::new(file.to_path_buf(), start..start + version.len(), *version);
                Some((
                    (*group).to_string(),
                    (*artifact).to_string(),
                    Ok((site, None)),
                ))
            }
            Node::Table(entry) => {
                let get = |k: &str| entry.get(k).and_then(Node::text);
                let coordinate = get("module")
                    .and_then(|m| m.split_once(':'))
                    .or_else(|| Some((get("group")?, get("name")?)));
                coordinate
                    .and_then(|(g, a)| version_of(entry).map(|v| (g.to_string(), a.to_string(), v)))
            }
            Node::Other => {
                skip(alias.clone(), "unrecognised library entry".to_string());
                None
            }
        };
        let Some((group, artifact, version)) = parsed else {
            continue;
        };
        match version {
            Ok((site, via)) => scan.usages.push(Usage {
                group,
                artifact,
                build: Build::Gradle,
                plugin_id: None,
                declared_in: file.to_path_buf(),
                site,
                via,
                image: None,
            }),
            Err(reason) => skip(format!("{group}:{artifact}"), reason),
        }
    }

    for node in section("plugins").into_iter().flatten().map(|(_, n)| n) {
        let parsed = match node {
            Node::Text(span, text) => text.split_once(':').map(|(id, version)| {
                let start = span.start + id.len() + 1;
                let site = Site::new(file.to_path_buf(), start..start + version.len(), version);
                (id.to_string(), Ok((site, None)))
            }),
            Node::Table(entry) => entry
                .get("id")
                .and_then(Node::text)
                .and_then(|id| version_of(entry).map(|v| (id.to_string(), v))),
            Node::Other => None,
        };
        match parsed {
            Some((id, Ok((site, via)))) => scan.usages.push(plugin_usage(&id, site, via)),
            Some((id, Err(reason))) => scan.skipped.push(Skipped {
                file: file.to_path_buf(),
                name: format!("plugin {id}"),
                reason,
            }),
            None => {}
        }
    }
    Ok(())
}
