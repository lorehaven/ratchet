//! Prints a plan.

use crate::plan::{Plan, Update};
use crate::version::{self, Level};
use quench_serde::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub colour: bool,
}

impl Style {
    fn paint(self, code: &str, text: &str) -> String {
        if self.colour {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn level(self, level: Level, text: &str) -> String {
        let code = match level {
            Level::Patch => "32",
            Level::Minor => "33",
            Level::Major => "31",
        };
        self.paint(code, text)
    }
}

/// What the version belongs to, in one line.
#[must_use]
pub fn subject(update: &Update) -> String {
    let first = update.names.first().cloned().unwrap_or_default();
    match update.names.len() {
        0 | 1 => first,
        n => format!("{first} (+{} more)", n - 1),
    }
}

fn relative<'a>(path: &'a Path, base: &Path) -> std::path::Display<'a> {
    path.strip_prefix(base).unwrap_or(path).display()
}

/// The updates, grouped by the file that would change, then what is behind and what was left out.
#[must_use]
pub fn text(plan: &Plan, base: &Path, style: Style, verbose: bool) -> String {
    let mut out = String::new();
    let mut files: BTreeMap<&Path, Vec<&Update>> = BTreeMap::new();
    for update in &plan.updates {
        files.entry(&update.site.file).or_default().push(update);
    }
    for (file, updates) in &files {
        let _ = writeln!(
            out,
            "{}",
            style.paint("1", &relative(file, base).to_string())
        );
        let width = |f: &dyn Fn(&Update) -> usize| updates.iter().map(|u| f(u)).max().unwrap_or(0);
        let names = width(&|u| subject(u).len());
        let current = width(&|u| u.site.text.len());
        let target = width(&|u| u.target.as_ref().map_or(1, String::len)).max(1);
        for update in updates {
            let old = &update.site.text;
            let new = update.target.as_ref().map_or_else(
                || format!("{:target$}", "-"),
                |t| style.level(version::level(old, t), &format!("{t:target$}")),
            );
            let kind = update
                .target
                .as_ref()
                .map_or("", |t| version::level(old, t).name());
            let mut line = format!(
                "  {:names$}  {old:current$}  ->  {new}  {kind:5}",
                subject(update)
            );
            if let Some(beyond) = &update.beyond {
                let level = version::level(old, beyond);
                let _ = write!(line, "  {}: {}", level.name(), style.level(level, beyond));
            }
            if let Some(via) = &update.via {
                let _ = write!(line, "  {}", style.paint("2", &format!("[{via}]")));
            }
            let _ = writeln!(out, "{}", line.trim_end());
            if verbose && update.names.len() > 1 {
                let _ = writeln!(out, "      {}", style.paint("2", &update.names.join(", ")));
            }
            for note in &update.notes {
                let _ = writeln!(out, "      {}", style.paint("2", &format!("note: {note}")));
            }
        }
        out.push('\n');
    }
    if verbose && !plan.skipped.is_empty() {
        let _ = writeln!(out, "{}", style.paint("1", "Skipped"));
        for skip in &plan.skipped {
            let _ = writeln!(
                out,
                "  {}  {}: {}",
                relative(&skip.file, base),
                skip.name,
                skip.reason
            );
        }
        out.push('\n');
    }
    for warning in &plan.warnings {
        let _ = writeln!(out, "{} {warning}", style.paint("33", "warning:"));
    }
    let ready = plan.updates.iter().filter(|u| u.target.is_some()).count();
    let beyond = plan
        .updates
        .iter()
        .filter(|u| u.target.is_none() && u.beyond.is_some())
        .count();
    let held = plan.updates.len() - ready - beyond;
    let _ = write!(
        out,
        "{ready} to update, {beyond} only beyond the size limit, {held} held back, {} up to date, {} skipped",
        plan.current,
        plan.skipped.len()
    );
    if !verbose && !plan.skipped.is_empty() {
        out.push_str(" (-v shows why)");
    }
    out.push('\n');
    out
}

#[must_use]
pub fn as_json(plan: &Plan, base: &Path) -> String {
    json::to_string_pretty(&value(plan, base))
}

/// The plan as a JSON object, with file names relative to `base`.
#[must_use]
pub fn value(plan: &Plan, base: &Path) -> Value {
    let object = |entries: Vec<(&str, Value)>| {
        let mut map = Map::new();
        for (key, value) in entries {
            map.insert(key, value);
        }
        Value::Object(map)
    };
    let string = |s: &str| Value::String(s.to_string());
    let optional = |s: &Option<String>| s.as_deref().map_or(Value::Null, string);
    let list = |items: &[String]| Value::Array(items.iter().map(|s| string(s)).collect());
    let updates = plan
        .updates
        .iter()
        .map(|u| {
            object(vec![
                ("file", string(&relative(&u.site.file, base).to_string())),
                ("names", list(&u.names)),
                ("via", optional(&u.via)),
                ("current", string(&u.site.text)),
                ("target", optional(&u.target)),
                ("beyond", optional(&u.beyond)),
                ("notes", list(&u.notes)),
            ])
        })
        .collect();
    let skipped = plan
        .skipped
        .iter()
        .map(|s| {
            object(vec![
                ("file", string(&relative(&s.file, base).to_string())),
                ("name", string(&s.name)),
                ("reason", string(&s.reason)),
            ])
        })
        .collect();
    object(vec![
        ("updates", Value::Array(updates)),
        ("skipped", Value::Array(skipped)),
        ("warnings", list(&plan.warnings)),
        (
            "upToDate",
            Value::from_i64(i64::try_from(plan.current).unwrap_or(i64::MAX)),
        ),
    ])
}
