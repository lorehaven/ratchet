//! Decides, for every version written in the project, what it may become.

use crate::docker;
use crate::fetch::{self, Cache, Outcome, Request};
use crate::model::{Build, Scan, Site, Skipped, Usage};
use crate::renovate::{self, Config};
use crate::repo::{self, Settings};
use crate::version::{self, Level};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Options {
    /// The largest step to take.
    pub limit: Level,
    pub pre: bool,
    /// Only these (any, when empty).
    pub select: Vec<String>,
    pub exclude: Vec<String>,
    /// Libraries whose names are never sent to public repositories.
    pub private: Vec<String>,
    pub renovate: bool,
    pub preset_dir: Option<PathBuf>,
    /// Ask Maven Central (and, for Gradle, Google and the plugin portal) besides the configured repositories.
    pub public: bool,
    pub jobs: usize,
    pub timeout: Duration,
    /// Look at Docker images too.
    pub docker: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            limit: Level::Minor,
            pre: false,
            select: Vec::new(),
            exclude: Vec::new(),
            private: Vec::new(),
            renovate: true,
            preset_dir: None,
            public: true,
            jobs: 16,
            timeout: Duration::from_secs(20),
            docker: true,
        }
    }
}

/// One version in one file that has something newer.
#[derive(Debug, Clone)]
pub struct Update {
    pub site: Site,
    /// The libraries and plugins whose version this is.
    pub names: Vec<String>,
    pub via: Option<String>,
    /// What an upgrade writes, within the size limit.
    pub target: Option<String>,
    /// The newest version there is, when it is beyond `target`.
    pub beyond: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub updates: Vec<Update>,
    pub current: usize,
    pub skipped: Vec<Skipped>,
    pub warnings: Vec<String>,
}

/// `-p` and `--exclude` take `group:artifact`, a bare artifact or group, a plugin id, an image name (or its last
/// part) or a property name; `*` stands for anything.
fn selected(patterns: &[String], usage: &Usage) -> bool {
    let via = usage
        .via
        .as_deref()
        .map(|v| v.trim_start_matches("${").trim_end_matches('}'));
    let coordinate = usage.coordinate();
    let names = [
        Some(coordinate.as_str()),
        Some(usage.group.as_str()),
        Some(usage.artifact.as_str()),
        usage.plugin_id.as_deref(),
        via,
    ];
    patterns
        .iter()
        .any(|p| names.iter().flatten().any(|n| renovate::glob(p, n)))
}

fn unusable(version: &str) -> Option<&'static str> {
    if version.to_ascii_uppercase().ends_with("-SNAPSHOT") {
        Some("snapshot version")
    } else if version.starts_with(['[', '(']) || version.ends_with('+') {
        Some("version range")
    } else if !version.contains(|c: char| c.is_ascii_digit()) {
        Some("not a version number")
    } else {
        None
    }
}

/// Whether `--private` covers `name`: a pattern, or a prefix such as `com.example` for what is below it.
fn is_private(patterns: &[String], name: &str) -> bool {
    patterns.iter().any(|p| {
        renovate::glob(p, name)
            || name
                .strip_prefix(p.as_str())
                .is_some_and(|r| r.starts_with(['.', '/']))
    })
}

const PUBLIC_REGISTRIES: [&str; 8] = [
    docker::DOCKER_HUB,
    "docker.elastic.co",
    "gcr.io",
    "ghcr.io",
    "mcr.microsoft.com",
    "public.ecr.aws",
    "quay.io",
    "registry.k8s.io",
];

/// The registry to ask about an image, or why it is not asked.
fn registry_request(usage: &Usage, options: &Options) -> Result<Request, &'static str> {
    let (host, path) = docker::locate(&usage.group);
    if PUBLIC_REGISTRIES.contains(&host.as_str()) {
        if !options.public {
            return Err("on a public registry (--no-public)");
        }
        if is_private(&options.private, &usage.group) {
            return Err("private, so not looked up on a public registry");
        }
    }
    Ok(Request {
        repository: format!("{}{host}/", fetch::REGISTRY),
        group: path,
        artifact: String::new(),
    })
}

/// What tells two usages apart when their versions are looked up.
fn key_of(usage: &Usage) -> String {
    usage.image.as_ref().map_or_else(
        || usage.display_name(),
        |i| format!("{} {}*{}", usage.display_name(), i.prefix, i.suffix),
    )
}

struct Group<'a> {
    site: Site,
    usages: Vec<(&'a Usage, Option<usize>)>,
}

/// Docker tags and Maven versions are ordered differently.
#[derive(Debug, Clone, Copy)]
struct Scheme(Build);

impl Scheme {
    fn compare(self, a: &str, b: &str) -> Ordering {
        match self.0 {
            Build::Docker => docker::tag::compare(a, b),
            Build::Maven | Build::Gradle => version::compare(a, b),
        }
    }

    fn newest<'a>(self, versions: impl Iterator<Item = &'a String>) -> Option<&'a String> {
        versions.max_by(|a, b| self.compare(a, b))
    }
}

/// Whether `usage`, now at `current`, may be moved to `candidate`.
fn is_upgrade(usage: &Usage, current: &str, candidate: &str, pre: bool) -> bool {
    usage.image.as_ref().map_or_else(
        || version::is_upgrade(current, candidate, pre),
        |i| {
            let whole = |part: &str| format!("{}{part}{}", i.prefix, i.suffix);
            docker::tag::is_upgrade(&whole(current), &whole(candidate), pre)
        },
    )
}

fn evaluate(
    group: &Group<'_>,
    configs: &[Config],
    available: &BTreeMap<String, BTreeSet<String>>,
    options: &Options,
) -> Option<Update> {
    let current = group.site.text.as_str();
    let scheme = Scheme(group.usages.first()?.0.build);
    let mut shared: Option<BTreeSet<&String>> = None;
    let mut newest_of: BTreeMap<String, &String> = BTreeMap::new();
    let mut held: BTreeSet<&String> = BTreeSet::new();
    // The same library declared twice (in two modules, say) is judged under each declaration's rules.
    for (usage, config) in &group.usages {
        let name = usage.display_name();
        let mut usable = BTreeSet::new();
        for candidate in available.get(&key_of(usage)).into_iter().flatten() {
            if !is_upgrade(usage, current, candidate, options.pre) {
                continue;
            }
            let level = version::level(current, candidate);
            if config.is_none_or(|c| configs[c].allows(usage, candidate, level)) {
                usable.insert(candidate);
            } else {
                held.insert(candidate);
            }
        }
        if let Some(best) = scheme.newest(usable.iter().copied()) {
            newest_of.insert(name, best);
        }
        shared = Some(match shared {
            None => usable,
            Some(so_far) => so_far.intersection(&usable).copied().collect(),
        });
    }
    let shared = shared.unwrap_or_default();
    let latest = scheme.newest(shared.iter().copied());
    let target = scheme.newest(
        shared
            .iter()
            .copied()
            .filter(|c| version::level(current, c) <= options.limit),
    );
    let mut notes = Vec::new();
    // Libraries on one property move together, so the slowest decides.
    if let Some((ahead, best)) = newest_of
        .iter()
        .max_by(|a, b| scheme.compare(a.1, b.1))
        .filter(|(_, best)| latest.is_none_or(|l| scheme.compare(best, l).is_gt()))
    {
        notes.push(format!(
            "{ahead} has {best}, but not every library sharing this version does"
        ));
    }
    let reachable = target.or(latest);
    if let Some(blocked) = scheme
        .newest(held.iter().copied())
        .filter(|b| reachable.is_none_or(|r| scheme.compare(b, r).is_gt()))
    {
        notes.push(format!("{blocked} is held back by Renovate rules"));
    }
    if latest.is_none() && notes.is_empty() {
        return None;
    }
    let names: BTreeSet<String> = group.usages.iter().map(|(u, _)| u.display_name()).collect();
    Some(Update {
        site: group.site.clone(),
        names: names.into_iter().collect(),
        via: group.usages.iter().find_map(|(u, _)| u.via.clone()),
        target: target.cloned(),
        beyond: latest.filter(|l| Some(*l) != target).cloned(),
        notes,
    })
}

/// Looks up everything `scan` found and works out the updates.
pub fn plan(
    scan: &Scan,
    base: &Path,
    settings: &Settings,
    options: &Options,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<Plan, String> {
    plan_cached(scan, base, settings, options, &mut Cache::new(), progress)
}

/// `plan`, asking only what `cache` does not answer yet and adding the new answers to it.
pub fn plan_cached(
    scan: &Scan,
    base: &Path,
    settings: &Settings,
    options: &Options,
    cache: &mut Cache,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<Plan, String> {
    let mut result = Plan {
        skipped: scan.skipped.clone(),
        ..Plan::default()
    };
    let mut warnings: BTreeSet<String> = scan
        .warnings
        .iter()
        .chain(&settings.warnings)
        .cloned()
        .collect();
    if scan.usages.iter().any(|u| u.image.is_some()) {
        warnings.extend(settings.docker.warnings.iter().cloned());
    }

    let mut configs: Vec<Config> = Vec::new();
    let mut config_for = |usage: &Usage, warnings: &mut BTreeSet<String>| -> Option<usize> {
        if !options.renovate {
            return None;
        }
        let (file, dir) = renovate::find(usage.declared_in.parent()?, base)?;
        Some(
            configs
                .iter()
                .position(|c| c.file == file)
                .unwrap_or_else(|| {
                    configs.push(Config::load(
                        &file,
                        &dir,
                        options.preset_dir.as_deref(),
                        warnings,
                    ));
                    configs.len() - 1
                }),
        )
    };

    let mut by_site: BTreeMap<&Site, Vec<&Usage>> = BTreeMap::new();
    for usage in &scan.usages {
        by_site.entry(&usage.site).or_default().push(usage);
    }
    let mut groups = Vec::new();
    for (site, usages) in by_site {
        if !options.select.is_empty() && !usages.iter().any(|u| selected(&options.select, u)) {
            continue;
        }
        let usages: Vec<_> = usages
            .into_iter()
            .map(|u| (u, config_for(u, &mut warnings)))
            .collect();
        groups.push(Group {
            site: site.clone(),
            usages,
        });
    }
    // Moving a shared version moves all its users, so one that must stay holds the rest.
    groups.retain(|group| {
        let reason = group.usages.iter().find_map(|(u, c)| {
            if selected(&options.exclude, u) {
                return Some((*u, "excluded on the command line".to_string()));
            }
            let why = configs[(*c)?].excluded(u)?;
            Some((*u, format!("Renovate configuration: {why}")))
        });
        let reason = reason.or_else(|| {
            let (usage, _) = group.usages.first()?;
            let why = usage.image.as_ref().map_or_else(
                || unusable(&group.site.text),
                |i| docker::tag::unusable(&format!("{}{}{}", i.prefix, group.site.text, i.suffix)),
            )?;
            Some((*usage, format!("{why} `{}`", group.site.text)))
        });
        let reason = reason.or_else(|| {
            group.usages.iter().find_map(|(u, _)| {
                let why = u.image.as_ref().and(registry_request(u, options).err())?;
                Some((*u, why.to_string()))
            })
        });
        let Some((usage, reason)) = reason else {
            return true;
        };
        result.skipped.push(Skipped {
            file: usage.declared_in.clone(),
            name: usage.display_name(),
            reason,
        });
        false
    });

    let mut requests: BTreeMap<Request, Option<String>> = BTreeMap::new();
    let mut wanted: Vec<BTreeMap<String, Vec<Request>>> = Vec::new();
    for group in &groups {
        let mut per_name: BTreeMap<String, Vec<Request>> = BTreeMap::new();
        for (usage, _) in &group.usages {
            let found: Vec<(Request, Option<String>)> = if usage.image.is_some() {
                registry_request(usage, options)
                    .into_iter()
                    .map(|r| (r, None))
                    .collect()
            } else {
                let private = is_private(&options.private, &usage.group);
                let repositories =
                    repo::repositories_for(usage, settings, &scan.repos, options.public, private);
                fetch::requests_for(&usage.group, &usage.artifact, &repositories).collect()
            };
            for (request, id) in found {
                let asked = per_name.entry(key_of(usage)).or_default();
                if !asked.contains(&request) {
                    asked.push(request.clone());
                }
                requests.entry(request).or_insert(id);
            }
        }
        wanted.push(per_name);
    }
    let key = |request: &Request, id: &Option<String>| (request.clone(), id.clone());
    let unknown: BTreeMap<Request, Option<String>> = requests
        .iter()
        .filter(|(request, id)| !cache.contains_key(&key(request, id)))
        .map(|(request, id)| key(request, id))
        .collect();
    for (request, outcome) in
        fetch::fetch_all(&unknown, settings, options.jobs, options.timeout, progress)?
    {
        let id = unknown.get(&request).cloned().flatten();
        cache.insert((request, id), outcome);
    }
    let outcomes: BTreeMap<Request, Outcome> = requests
        .iter()
        .filter_map(|(request, id)| {
            let outcome = cache.get(&key(request, id))?;
            Some((request.clone(), outcome.clone()))
        })
        .collect();
    warnings.extend(fetch::failures(&outcomes));

    for (group, per_name) in groups.iter().zip(wanted) {
        let mut available: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut problem = None;
        for (usage, _) in &group.usages {
            let name = key_of(usage);
            let asked = per_name.get(&name).map(Vec::as_slice).unwrap_or_default();
            let mut versions = BTreeSet::new();
            let mut failed = None;
            for request in asked {
                match outcomes.get(request) {
                    Some(Outcome::Found(found)) => versions.extend(found.iter().cloned()),
                    Some(Outcome::Failed(reason)) => failed = Some(reason.clone()),
                    _ => {}
                }
            }
            let none = versions.is_empty();
            // Of the tags, those shaped like this one, cut down to the part that is written at the site.
            if let Some(image) = &usage.image {
                versions = versions
                    .iter()
                    .filter_map(|t| t.strip_prefix(&image.prefix)?.strip_suffix(&image.suffix))
                    .map(str::to_string)
                    .collect();
            }
            if none {
                let reason = failed.map_or_else(
                    || match usage.image {
                        Some(_) => "not found in its registry".to_string(),
                        None => format!("not found in any of {} repositories", asked.len()),
                    },
                    |e| format!("lookup failed: {e}"),
                );
                problem = Some((*usage, reason));
            }
            available.insert(name, versions);
        }
        if let Some((usage, reason)) = problem {
            result.skipped.push(Skipped {
                file: usage.declared_in.clone(),
                name: usage.display_name(),
                reason,
            });
            continue;
        }
        match evaluate(group, &configs, &available, options) {
            Some(update) => result.updates.push(update),
            None => result.current += 1,
        }
    }
    result.skipped.sort();
    result.skipped.dedup();
    result.warnings = warnings.into_iter().collect();
    Ok(result)
}
