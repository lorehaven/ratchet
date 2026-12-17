//! Writes the findings on several projects as one document.

use crate::plan::{Plan, Update};
use crate::projects::{Findings, Project};
use crate::report::{self, Style};
use crate::version;
use quench_serde::{Map, Value, json};
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    Csv,
    Html,
}

impl Format {
    /// The format a file's extension asks for.
    pub fn from_path(path: &Path) -> Result<Self, String> {
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match extension.as_deref() {
            Some("txt") => Ok(Self::Text),
            Some("json") => Ok(Self::Json),
            Some("csv") => Ok(Self::Csv),
            Some("html" | "htm") => Ok(Self::Html),
            _ => Err(format!(
                "{}: the name has to end in .txt, .json, .csv or .html",
                path.display()
            )),
        }
    }
}

/// How many versions of each kind.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub ready: usize,
    pub beyond: usize,
    pub held: usize,
    pub current: usize,
    pub skipped: usize,
    pub warnings: usize,
}

impl Totals {
    #[must_use]
    pub fn of(plan: &Plan) -> Self {
        let count = |status: &str| plan.updates.iter().filter(|u| state(u) == status).count();
        Self {
            ready: count("update"),
            beyond: count("beyond-limit"),
            held: count("held"),
            current: plan.current,
            skipped: plan.skipped.len(),
            warnings: plan.warnings.len(),
        }
    }

    #[must_use]
    pub fn all(findings: &Findings) -> Self {
        let mut total = Self {
            warnings: findings.warnings.len(),
            ..Self::default()
        };
        for project in &findings.projects {
            let one = Self::of(&project.plan);
            total.ready += one.ready;
            total.beyond += one.beyond;
            total.held += one.held;
            total.current += one.current;
            total.skipped += one.skipped;
            total.warnings += one.warnings;
        }
        total
    }

    /// The counts with the names they have in the reports.
    fn columns(self) -> [(&'static str, &'static str, usize); 6] {
        [
            ("toUpdate", "To update", self.ready),
            ("beyondLimit", "Beyond limit", self.beyond),
            ("heldBack", "Held back", self.held),
            ("upToDate", "Up to date", self.current),
            ("skipped", "Skipped", self.skipped),
            ("warnings", "Warnings", self.warnings),
        ]
    }
}

fn state(update: &Update) -> &'static str {
    match (&update.target, &update.beyond) {
        (Some(_), _) => "update",
        (None, Some(_)) => "beyond-limit",
        (None, None) => "held",
    }
}

/// The directory that file names in a project's findings are relative to.
fn directory(project: &Project) -> &Path {
    if project.path.is_file() {
        project.path.parent().unwrap_or(&project.path)
    } else {
        &project.path
    }
}

fn relative(path: &Path, project: &Project) -> String {
    path.strip_prefix(directory(project))
        .unwrap_or(path)
        .display()
        .to_string()
}

#[must_use]
pub fn render(findings: &Findings, format: Format) -> String {
    match format {
        Format::Text => text(findings),
        Format::Json => as_json(findings),
        Format::Csv => csv(findings),
        Format::Html => html(findings),
    }
}

fn text(findings: &Findings) -> String {
    let total = Totals::all(findings);
    let mut out = format!(
        "ratchet report for {}\n{} project(s): {} to update, {} only beyond the size limit, {} held back, \
         {} up to date, {} skipped, {} warning(s)\n",
        findings.root.display(),
        findings.projects.len(),
        total.ready,
        total.beyond,
        total.held,
        total.current,
        total.skipped,
        total.warnings
    );
    for warning in &findings.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    for project in &findings.projects {
        let _ = writeln!(out, "\n=== {} ===\n", project.name);
        out.push_str(&report::text(
            &project.plan,
            directory(project),
            Style { colour: false },
            true,
        ));
    }
    out
}

fn as_json(findings: &Findings) -> String {
    let string = |s: &str| Value::String(s.to_string());
    let list = |items: &[String]| Value::Array(items.iter().map(|s| string(s)).collect());
    let number = |n: usize| Value::from_i64(i64::try_from(n).unwrap_or(i64::MAX));
    let projects = findings
        .projects
        .iter()
        .map(|p| {
            let mut map = Map::new();
            map.insert("project", string(&p.name));
            if let Value::Object(plan) = report::value(&p.plan, directory(p)) {
                for (key, value) in plan.iter() {
                    map.insert(key.as_str(), value.clone());
                }
            }
            Value::Object(map)
        })
        .collect();
    let mut summary = Map::new();
    summary.insert("projects", number(findings.projects.len()));
    for (key, _, count) in Totals::all(findings).columns() {
        summary.insert(key, number(count));
    }
    let mut map = Map::new();
    map.insert("root", string(&findings.root.display().to_string()));
    map.insert("summary", Value::Object(summary));
    map.insert("warnings", list(&findings.warnings));
    map.insert("projects", Value::Array(projects));
    let mut out = json::to_string_pretty(&Value::Object(map));
    out.push('\n');
    out
}

/// One CSV field. A spreadsheet would run a cell that starts like a formula, and these come from other people's
/// files, so such a cell gets a leading apostrophe.
fn field(value: &str) -> String {
    let safe = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_string()
    };
    if safe.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

/// One row per finding.
fn csv(findings: &Findings) -> String {
    let mut out = String::new();
    let mut row = |cells: [&str; 10]| {
        let line: Vec<String> = cells.iter().map(|c| field(c)).collect();
        out.push_str(&line.join(","));
        out.push_str("\r\n");
    };
    row([
        "project", "file", "status", "name", "via", "current", "target", "step", "newest", "detail",
    ]);
    for warning in &findings.warnings {
        row(["", "", "warning", "", "", "", "", "", "", warning]);
    }
    for project in &findings.projects {
        let name = &project.name;
        for u in &project.plan.updates {
            let current = &u.site.text;
            let target = u.target.as_deref();
            row([
                name,
                &relative(&u.site.file, project),
                state(u),
                &u.names.join("; "),
                u.via.as_deref().unwrap_or_default(),
                current,
                target.unwrap_or_default(),
                target.map_or("", |t| version::level(current, t).name()),
                u.beyond.as_deref().or(target).unwrap_or_default(),
                &u.notes.join("; "),
            ]);
        }
        for s in &project.plan.skipped {
            let file = relative(&s.file, project);
            row([
                name, &file, "skipped", &s.name, "", "", "", "", "", &s.reason,
            ]);
        }
        for warning in &project.plan.warnings {
            row([name, "", "warning", "", "", "", "", "", "", warning]);
        }
    }
    out
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

const STYLE: &str = "\
:root { color-scheme: light dark; --line: #8884; --dim: #777; }
body { font: 14px/1.45 system-ui, sans-serif; margin: 2rem auto; max-width: 80rem; padding: 0 1rem; }
h2 { margin-top: 2.5rem; border-bottom: 2px solid var(--line); padding-bottom: .25rem; }
.scroll { overflow-x: auto; }
table { border-collapse: collapse; width: 100%; margin: .5rem 0 1rem; }
th, td { text-align: left; vertical-align: top; padding: .3rem .7rem; border-bottom: 1px solid var(--line); }
td.version { font-family: ui-monospace, monospace; white-space: nowrap; }
.dim, .note { color: var(--dim); }
.note { font-size: 12px; }
.patch { color: #2a8a3e; } .minor { color: #b07800; } .major { color: #d13b3b; }
.warning { border-left: 4px solid #b07800; padding-left: .6rem; }
summary { cursor: pointer; }
";

/// A table with a heading row; `rows` are already HTML.
fn table(out: &mut String, headings: &[&str], rows: &str) {
    out.push_str("<div class=\"scroll\"><table>\n<tr>");
    for heading in headings {
        let _ = write!(out, "<th>{heading}</th>");
    }
    let _ = writeln!(out, "</tr>\n{rows}</table></div>");
}

fn warnings(out: &mut String, warnings: &[String]) {
    for warning in warnings {
        let _ = writeln!(out, "<p class=\"warning\">{}</p>", escape(warning));
    }
}

/// A version coloured by the size of the step to it.
fn step(current: &str, version: Option<&String>) -> String {
    version.map_or_else(
        || "<span class=\"dim\">-</span>".to_string(),
        |v| {
            let level = version::level(current, v).name();
            format!("<span class=\"{level}\">{} ({level})</span>", escape(v))
        },
    )
}

fn section(out: &mut String, index: usize, project: &Project) {
    let plan = &project.plan;
    let _ = writeln!(out, "<h2 id=\"p{index}\">{}</h2>", escape(&project.name));
    warnings(out, &plan.warnings);
    let mut rows = String::new();
    for u in &plan.updates {
        let current = &u.site.text;
        let mut names = escape(&u.names.join(", "));
        if let Some(via) = &u.via {
            let _ = write!(names, " <span class=\"dim\">[{}]</span>", escape(via));
        }
        for note in &u.notes {
            let _ = write!(names, "<div class=\"note\">{}</div>", escape(note));
        }
        let _ = writeln!(
            rows,
            "<tr><td>{names}</td><td class=\"version\">{}</td><td class=\"version\">{}</td>\
             <td class=\"version\">{}</td><td>{}</td></tr>",
            escape(current),
            step(current, u.target.as_ref()),
            step(current, u.beyond.as_ref()),
            escape(&relative(&u.site.file, project))
        );
    }
    if !rows.is_empty() {
        table(
            out,
            &["Name", "Current", "Update", "Newest beyond it", "File"],
            &rows,
        );
    } else if plan.current > 0 || plan.warnings.is_empty() {
        // With nothing read and something wrong, saying that all is well would mislead.
        out.push_str("<p class=\"dim\">No newer versions found.</p>\n");
    }
    if !plan.skipped.is_empty() {
        let rows: String = plan
            .skipped
            .iter()
            .map(|s| {
                format!(
                    "<tr><td>{}</td><td>{}</td><td>{}</td></tr>\n",
                    escape(&s.name),
                    escape(&s.reason),
                    escape(&relative(&s.file, project))
                )
            })
            .collect();
        let _ = writeln!(
            out,
            "<details><summary>{} skipped</summary>",
            plan.skipped.len()
        );
        table(out, &["Name", "Reason", "File"], &rows);
        out.push_str("</details>\n");
    }
}

/// A single page with no scripts and nothing loaded from elsewhere.
fn html(findings: &Findings) -> String {
    let root = escape(&findings.root.display().to_string());
    let mut out = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>ratchet report: {root}</title>\n<style>\n{STYLE}</style>\n</head>\n<body>\n\
         <h1>Dependency report</h1>\n<p class=\"dim\">{} project(s) under {root}</p>\n",
        findings.projects.len()
    );
    warnings(&mut out, &findings.warnings);
    let cells = |totals: Totals| -> String {
        totals
            .columns()
            .iter()
            .map(|(_, _, n)| format!("<td>{n}</td>"))
            .collect()
    };
    let mut rows = String::new();
    for (index, project) in findings.projects.iter().enumerate() {
        let _ = writeln!(
            rows,
            "<tr><td><a href=\"#p{index}\">{}</a></td>{}</tr>",
            escape(&project.name),
            cells(Totals::of(&project.plan))
        );
    }
    let _ = writeln!(
        rows,
        "<tr><th>Total</th>{}</tr>",
        cells(Totals::all(findings))
    );
    let mut headings = vec!["Project"];
    headings.extend(Totals::default().columns().map(|(_, title, _)| title));
    table(&mut out, &headings, &rows);
    for (index, project) in findings.projects.iter().enumerate() {
        section(&mut out, index, project);
    }
    out.push_str("</body>\n</html>\n");
    out
}
