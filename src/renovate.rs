//! The part of Renovate's configuration that decides what may be updated: `enabled`, `ignoreDeps`,
//! `ignorePaths`, `includePaths`, and `packageRules` with `enabled` and `allowedVersions`.

use crate::model::{Build, Usage};
use crate::version::{self, Level};
use quench_regex::Regex;
use quench_serde::Value;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const FILES: [&str; 6] = [
    "renovate.json5",
    "renovate.json",
    ".renovaterc",
    ".renovaterc.json",
    ".github/renovate.json5",
    ".github/renovate.json",
];

/// Rewrites JSON5 (comments, bare keys, single quotes, trailing commas) as JSON.
#[must_use]
pub fn json5_to_json(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    // A comma is only written once something other than a closing bracket follows it.
    let mut comma = false;
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            while chars.next().is_some_and(|c| c != '\n') {}
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut previous = ' ';
            for c in chars.by_ref() {
                if previous == '*' && c == '/' {
                    break;
                }
                previous = c;
            }
            continue;
        }
        if c == ',' {
            comma = true;
            continue;
        }
        if comma && !matches!(c, '}' | ']') {
            out.push(',');
        }
        comma = false;
        if c == '"' || c == '\'' {
            out.push('"');
            while let Some(next) = chars.next() {
                match next {
                    '\\' => match chars.next() {
                        Some('\'') => out.push('\''),
                        Some('\n') => {}
                        Some(escaped) => {
                            out.push('\\');
                            out.push(escaped);
                        }
                        None => break,
                    },
                    n if n == c => break,
                    '"' => out.push_str("\\\""),
                    n => out.push(n),
                }
            }
            out.push('"');
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let mut word = c.to_string();
            while let Some(&n) = chars.peek() {
                if !(n.is_alphanumeric() || n == '_' || n == '$') {
                    break;
                }
                word.push(n);
                chars.next();
            }
            if matches!(word.as_str(), "true" | "false" | "null") {
                out.push_str(&word);
            } else {
                out.push('"');
                out.push_str(&word);
                out.push('"');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `*` matches any run of characters.
#[must_use]
pub fn glob(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut i, mut j) = (0, 0);
    let mut star = None;
    while j < t.len() {
        if i < p.len() && p[i] == b'*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && p[i] == t[j] {
            i += 1;
            j += 1;
        } else if let Some((s, matched)) = star {
            i = s + 1;
            j = matched + 1;
            star = Some((s, matched + 1));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == b'*')
}

#[derive(Debug)]
enum Matcher {
    Exact(String),
    Prefix(String),
    Glob(String),
    Regex(Regex),
}

impl Matcher {
    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Exact(e) => e == name,
            Self::Prefix(p) => name.starts_with(p.as_str()),
            Self::Glob(g) => glob(g, name),
            Self::Regex(r) => r.is_match(name),
        }
    }
}

/// `/expr/` or `/expr/i`.
fn slashed(text: &str) -> Option<Result<Regex, String>> {
    let body = text.strip_prefix('/')?;
    let (body, insensitive) = body
        .strip_suffix("/i")
        .map(|b| (b, true))
        .or_else(|| body.strip_suffix('/').map(|b| (b, false)))?;
    let pattern = if insensitive {
        format!("(?i){body}")
    } else {
        body.to_string()
    };
    Some(Regex::new(&pattern).map_err(|e| e.to_string()))
}

fn name_matcher(text: &str) -> Result<(bool, Matcher), String> {
    let (negated, text) = text.strip_prefix('!').map_or((false, text), |t| (true, t));
    let matcher = match slashed(text) {
        Some(regex) => Matcher::Regex(regex?),
        None if text.contains('*') => Matcher::Glob(text.to_string()),
        None => Matcher::Exact(text.to_string()),
    };
    Ok((negated, matcher))
}

#[derive(Debug)]
pub enum Constraint {
    Regex(Regex, bool),
    /// Alternatives, each a list of comparisons that must all hold.
    Ranges(Vec<Vec<(Vec<Ordering>, String)>>),
}

impl Constraint {
    /// `<3.0.0`, `>=1 <2`, `[1.0,2.0)`, `3.x`, `/regex/` and `!/regex/`.
    pub fn parse(text: &str) -> Result<Self, String> {
        use Ordering::{Equal, Greater, Less};
        let text = text.trim();
        let (negated, body) = text.strip_prefix('!').map_or((false, text), |t| (true, t));
        if let Some(regex) = slashed(body) {
            return Ok(Self::Regex(regex?, negated));
        }
        let unknown = || format!("allowedVersions `{text}` is not understood");
        if text.starts_with(['[', '(']) {
            let inner = &text[1..text.len().saturating_sub(1)];
            if !text.ends_with([']', ')']) || inner.contains(['[', '(']) {
                return Err(unknown());
            }
            let mut all = Vec::new();
            match inner.split_once(',') {
                None => all.push((vec![Equal], inner.trim().to_string())),
                Some((low, high)) => {
                    if !low.trim().is_empty() {
                        let ops = if text.starts_with('[') {
                            vec![Greater, Equal]
                        } else {
                            vec![Greater]
                        };
                        all.push((ops, low.trim().to_string()));
                    }
                    if !high.trim().is_empty() {
                        let ops = if text.ends_with(']') {
                            vec![Less, Equal]
                        } else {
                            vec![Less]
                        };
                        all.push((ops, high.trim().to_string()));
                    }
                }
            }
            return Ok(Self::Ranges(vec![all]));
        }
        let mut alternatives = Vec::new();
        for alternative in text.split("||") {
            let mut all = Vec::new();
            let mut pending: Option<Vec<Ordering>> = None;
            for word in alternative.split([' ', ',']).filter(|w| !w.is_empty()) {
                let value = word.trim_start_matches(['<', '>', '=']);
                let ops = match &word[..word.len() - value.len()] {
                    "" => None,
                    "<" => Some(vec![Less]),
                    "<=" => Some(vec![Less, Equal]),
                    ">" => Some(vec![Greater]),
                    ">=" => Some(vec![Greater, Equal]),
                    "=" | "==" => Some(vec![Equal]),
                    _ => return Err(unknown()),
                };
                if value.is_empty() {
                    pending = ops;
                    continue;
                }
                if !value.starts_with(|c: char| c.is_ascii_digit()) {
                    return Err(unknown());
                }
                let ops = ops.or_else(|| pending.take());
                if let Some(prefix) = value
                    .strip_suffix(".x")
                    .or_else(|| value.strip_suffix(".*"))
                {
                    let last: u64 = prefix
                        .rsplit('.')
                        .next()
                        .and_then(|n| n.parse().ok())
                        .ok_or_else(unknown)?;
                    let head = prefix
                        .rsplit_once('.')
                        .map_or(String::new(), |(h, _)| format!("{h}."));
                    if ops.is_some() {
                        return Err(unknown());
                    }
                    all.push((vec![Greater, Equal], prefix.to_string()));
                    all.push((vec![Less], format!("{head}{}-alpha", last + 1)));
                } else {
                    all.push((ops.unwrap_or_else(|| vec![Equal]), value.to_string()));
                }
            }
            if all.is_empty() || pending.is_some() {
                return Err(unknown());
            }
            alternatives.push(all);
        }
        Ok(Self::Ranges(alternatives))
    }

    #[must_use]
    pub fn allows(&self, candidate: &str) -> bool {
        match self {
            Self::Regex(regex, negated) => regex.is_match(candidate) != *negated,
            Self::Ranges(alternatives) => alternatives.iter().any(|all| {
                all.iter()
                    .all(|(ops, bound)| ops.contains(&version::compare(candidate, bound)))
            }),
        }
    }
}

#[derive(Debug, Default)]
struct Rule {
    /// Name conditions; a package matching any of them (and none negated) matches.
    names: Vec<(bool, Matcher)>,
    update_types: Vec<String>,
    managers: Vec<String>,
    datasources: Vec<String>,
    enabled: Option<bool>,
    allowed: Option<Constraint>,
}

impl Rule {
    fn covers(&self, usage: &Usage, level: Level) -> bool {
        let (manager, datasource) = match usage.build {
            Build::Maven => ("maven", "maven"),
            Build::Gradle => ("gradle", "maven"),
            Build::Docker => (
                usage.image.as_ref().map_or("dockerfile", |i| i.manager),
                "docker",
            ),
        };
        if !self.managers.is_empty() && !self.managers.iter().any(|m| m == manager) {
            return false;
        }
        if !self.datasources.is_empty() && !self.datasources.iter().any(|d| d == datasource) {
            return false;
        }
        if !self.update_types.is_empty() && !self.update_types.iter().any(|t| t == level.name()) {
            return false;
        }
        if self.names.is_empty() {
            return true;
        }
        let mut names = vec![usage.coordinate()];
        names.extend(usage.plugin_id.clone());
        let hit = |m: &Matcher| names.iter().any(|n| m.matches(n));
        if self.names.iter().any(|(negated, m)| *negated && hit(m)) {
            return false;
        }
        let mut positive = self.names.iter().filter(|(negated, _)| !negated).peekable();
        positive.peek().is_none() || positive.any(|(_, m)| hit(m))
    }
}

#[derive(Debug, Default)]
pub struct Config {
    /// The directory the configuration belongs to.
    pub dir: PathBuf,
    pub file: PathBuf,
    disabled: bool,
    ignored: Vec<String>,
    ignore_paths: Vec<String>,
    include_paths: Vec<String>,
    rules: Vec<Rule>,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn path_matches(pattern: &str, path: &str) -> bool {
    glob(pattern, path)
        || pattern.strip_prefix("**/").is_some_and(|p| glob(p, path))
        // A bare directory covers what is in it.
        || path.strip_prefix(pattern.trim_end_matches('/')).is_some_and(|rest| rest.starts_with('/'))
}

fn rule(value: &Value, file: &Path, warnings: &mut BTreeSet<String>) -> Option<Rule> {
    let object = value.as_object()?;
    let mut rule = Rule {
        enabled: object.get("enabled").and_then(Value::as_bool),
        update_types: strings(object.get("matchUpdateTypes")),
        managers: strings(object.get("matchManagers")),
        ..Rule::default()
    };
    let allowed = object.get("allowedVersions").and_then(Value::as_str);
    // Rules that only group or schedule updates change nothing here.
    if rule.enabled.is_none() && allowed.is_none() {
        return None;
    }
    let mut warn = |message: String| {
        warnings.insert(format!("{}: {message}", file.display()));
    };
    for key in object.keys() {
        let supported = matches!(
            key.as_str(),
            "matchPackageNames"
                | "matchDepNames"
                | "matchPackagePrefixes"
                | "matchPackagePatterns"
                | "matchUpdateTypes"
                | "matchManagers"
                | "matchDatasources"
        );
        if (key.starts_with("match") || key.starts_with("exclude")) && !supported {
            warn(format!("rule ignored, `{key}` is not supported"));
            return None;
        }
    }
    rule.datasources = strings(object.get("matchDatasources"));
    for key in ["matchPackageNames", "matchDepNames"] {
        for name in strings(object.get(key)) {
            match name_matcher(&name) {
                Ok(m) => rule.names.push(m),
                Err(e) => warn(e),
            }
        }
    }
    for prefix in strings(object.get("matchPackagePrefixes")) {
        rule.names.push((false, Matcher::Prefix(prefix)));
    }
    for pattern in strings(object.get("matchPackagePatterns")) {
        if pattern == "*" {
            rule.names.push((false, Matcher::Glob(pattern)));
        } else {
            match Regex::new(&pattern) {
                Ok(r) => rule.names.push((false, Matcher::Regex(r))),
                Err(e) => warn(e.to_string()),
            }
        }
    }
    if let Some(text) = allowed {
        match Constraint::parse(text) {
            Ok(c) => rule.allowed = Some(c),
            // Better to hold the packages back than to cross a limit that could not be read.
            Err(e) => {
                warn(format!("{e}; matching packages are not updated"));
                rule.enabled = Some(false);
            }
        }
    }
    Some(rule)
}

impl Config {
    fn merge(
        &mut self,
        file: &Path,
        presets: Option<&Path>,
        depth: u8,
        warnings: &mut BTreeSet<String>,
    ) {
        let value = std::fs::read_to_string(file)
            .map_err(|e| e.to_string())
            .and_then(|text| {
                quench_serde::json::parse(&json5_to_json(&text)).map_err(|e| e.to_string())
            });
        let value = match value {
            Ok(value) => value,
            Err(e) => {
                warnings.insert(format!("{}: {e}", file.display()));
                return;
            }
        };
        // Presets first, so that the file extending them has the last word.
        for preset in strings(value.get("extends")) {
            let Some(local) = preset.strip_prefix("local>") else {
                continue;
            };
            let name = local.split_once(':').map_or("default", |(_, n)| n);
            let found = presets.and_then(|dir| {
                [
                    format!("{name}.json5"),
                    format!("{name}.json"),
                    name.to_string(),
                ]
                .into_iter()
                .map(|n| dir.join(n))
                .find(|p| p.is_file())
            });
            match found {
                Some(path) if depth < 5 => self.merge(&path, presets, depth + 1, warnings),
                _ => {
                    warnings.insert(format!(
                        "preset `{preset}` not loaded; point --preset-dir at a checkout that has it"
                    ));
                }
            }
        }
        if let Some(enabled) = value.get("enabled").and_then(Value::as_bool) {
            self.disabled = !enabled;
        }
        self.ignored.extend(strings(value.get("ignoreDeps")));
        self.ignore_paths.extend(strings(value.get("ignorePaths")));
        self.include_paths
            .extend(strings(value.get("includePaths")));
        if let Some(rules) = value.get("packageRules").and_then(Value::as_array) {
            self.rules
                .extend(rules.iter().filter_map(|r| rule(r, file, warnings)));
        }
    }

    #[must_use]
    pub fn load(
        file: &Path,
        dir: &Path,
        presets: Option<&Path>,
        warnings: &mut BTreeSet<String>,
    ) -> Self {
        let mut config = Self {
            dir: dir.to_path_buf(),
            file: file.to_path_buf(),
            ..Self::default()
        };
        config.merge(file, presets, 0, warnings);
        config
    }

    /// Why `usage` must be left alone whatever the version, if it must.
    #[must_use]
    pub fn excluded(&self, usage: &Usage) -> Option<&'static str> {
        if self.disabled {
            return Some("`enabled` is false");
        }
        let path = usage
            .declared_in
            .strip_prefix(&self.dir)
            .unwrap_or(&usage.declared_in);
        let path = path.to_string_lossy();
        if self.ignore_paths.iter().any(|p| path_matches(p, &path)) {
            return Some("in `ignorePaths`");
        }
        if !self.include_paths.is_empty()
            && !self.include_paths.iter().any(|p| path_matches(p, &path))
        {
            return Some("outside `includePaths`");
        }
        let named = |n: &String| *n == usage.coordinate() || Some(n) == usage.plugin_id.as_ref();
        self.ignored.iter().any(named).then_some("in `ignoreDeps`")
    }

    /// Whether the package rules let `usage` move to `candidate`, a step of size `level`.
    #[must_use]
    pub fn allows(&self, usage: &Usage, candidate: &str, level: Level) -> bool {
        // A limit such as `<17` is about the number, not the `-alpine` after it; a pattern sees the whole tag.
        let number = usage.image.as_ref().map(|_| {
            let end = candidate
                .trim_start_matches('v')
                .find(|c: char| !(c.is_ascii_digit() || c == '.'));
            let skipped = candidate.len() - candidate.trim_start_matches('v').len();
            &candidate[skipped..end.map_or(candidate.len(), |e| e + skipped)]
        });
        let mut enabled = true;
        let mut allowed = None;
        for rule in self.rules.iter().filter(|r| r.covers(usage, level)) {
            enabled = rule.enabled.unwrap_or(enabled);
            allowed = rule.allowed.as_ref().or(allowed);
        }
        enabled
            && allowed.is_none_or(|c| match (c, number) {
                (Constraint::Ranges(_), Some(number)) => c.allows(number),
                _ => c.allows(candidate),
            })
    }
}

/// The configuration governing files in `dir`: the closest one, looking no further than the repository root (or
/// `base`, outside a repository).
#[must_use]
pub fn find(dir: &Path, base: &Path) -> Option<(PathBuf, PathBuf)> {
    let boundary = base
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(base);
    for at in dir.ancestors() {
        if let Some(file) = FILES.iter().map(|f| at.join(f)).find(|f| f.is_file()) {
            return Some((file, at.to_path_buf()));
        }
        if at.join(".git").exists() || at == boundary {
            break;
        }
    }
    None
}
