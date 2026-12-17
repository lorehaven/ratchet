//! Which repositories to ask, and what to authenticate with: Maven's `settings.xml`, the repositories the
//! project names, and the public ones.
//!
//! A password only ever travels to an origin (scheme, host and port) that the user's own configuration ties to
//! it. A project file naming a server id cannot send that server's password somewhere else.

use crate::model::{Build, ProjectRepo, Usage};
use crate::xml::Document;
use std::collections::BTreeMap;
use std::path::Path;

pub const CENTRAL: &str = "https://repo.maven.apache.org/maven2/";
pub const GOOGLE: &str = "https://dl.google.com/dl/android/maven2/";
pub const PLUGIN_PORTAL: &str = "https://plugins.gradle.org/m2/";

#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    pub server: String,
    pub username: String,
    password: String,
}

impl Credential {
    #[must_use]
    pub fn password(&self) -> &str {
        &self.password
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
struct Mirror {
    of: String,
    id: String,
    url: String,
}

#[derive(Debug, Default)]
pub struct Settings {
    servers: BTreeMap<String, Credential>,
    /// Origin to the server ids the user's configuration uses there.
    origins: BTreeMap<String, Vec<String>>,
    mirrors: Vec<Mirror>,
    /// `(id, url)` of the repositories in active profiles.
    repositories: Vec<(String, String)>,
    pub warnings: Vec<String>,
    /// Registry logins from Docker's `config.json`.
    pub docker: crate::docker::registry::Auth,
}

/// `scheme://host:port` of an http(s) URL, lowercased, with default ports removed.
#[must_use]
pub fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "https" => ":443",
        "http" => ":80",
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    // A login or a backslash in the address invites two parsers to disagree about the host: no origin, so no
    // password.
    if authority.contains(['@', '\\']) {
        return None;
    }
    let host = authority.to_ascii_lowercase();
    let host = host.strip_suffix(default).unwrap_or(&host);
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

fn normalized(url: &str) -> String {
    format!("{}/", url.trim().trim_end_matches('/'))
}

fn expand(value: &str) -> String {
    let mut result = value.to_string();
    while let Some(start) = result.find("${") {
        let Some(length) = result[start..].find('}') else {
            break;
        };
        let name = &result[start + 2..start + length];
        let replacement = if name == "user.home" {
            std::env::var("HOME").ok()
        } else {
            name.strip_prefix("env.")
                .and_then(|n| std::env::var(n).ok())
        };
        let Some(replacement) = replacement else {
            break;
        };
        result.replace_range(start..=start + length, &replacement);
    }
    result
}

impl Mirror {
    fn covers(&self, id: &str, url: &str) -> bool {
        let patterns: Vec<&str> = self.of.split(',').map(str::trim).collect();
        if patterns.iter().any(|p| p.strip_prefix('!') == Some(id)) {
            return false;
        }
        let external = !url.starts_with("file:")
            && !url.contains("//localhost")
            && !url.contains("//127.0.0.1");
        patterns.iter().any(|&p| {
            p == "*"
                || p == id
                || (p == "external:*" && external)
                || (p == "external:http:*" && url.starts_with("http:"))
        })
    }
}

impl Settings {
    /// Reads a `settings.xml`.
    pub fn load(path: &Path) -> Result<Self, String> {
        let source = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let doc = Document::parse(source).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut settings = Self::default();
        let value = |e: usize, name: &str| doc.child_value(e, name).map(|v| expand(&v));
        if let Some(servers) = doc.child(0, "servers") {
            for server in doc.children(servers, "server") {
                let (Some(id), Some(username), Some(password)) = (
                    value(server, "id"),
                    value(server, "username"),
                    value(server, "password"),
                ) else {
                    continue;
                };
                if password.starts_with('{') && password.ends_with('}') {
                    settings.warnings.push(format!(
                        "server `{id}`: encrypted Maven passwords are not supported"
                    ));
                    continue;
                }
                settings.servers.insert(
                    id.clone(),
                    Credential {
                        server: id,
                        username,
                        password,
                    },
                );
            }
        }
        if let Some(mirrors) = doc.child(0, "mirrors") {
            for mirror in doc.children(mirrors, "mirror") {
                if let (Some(of), Some(url)) = (value(mirror, "mirrorOf"), value(mirror, "url")) {
                    let id = value(mirror, "id").unwrap_or_default();
                    settings.bind(&id, &url);
                    settings.mirrors.push(Mirror { of, id, url });
                }
            }
        }
        let listed: Vec<String> = doc
            .child(0, "activeProfiles")
            .map(|a| {
                doc.children(a, "activeProfile")
                    .filter_map(|p| doc.value(p))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(profiles) = doc.child(0, "profiles") {
            for profile in doc.children(profiles, "profile") {
                let active = value(profile, "id").is_some_and(|id| listed.contains(&id))
                    || doc
                        .descend(profile, &["activation", "activeByDefault"])
                        .and_then(|e| doc.value(e))
                        .is_some_and(|v| v == "true");
                for (list, entry) in [
                    ("repositories", "repository"),
                    ("pluginRepositories", "pluginRepository"),
                ] {
                    let Some(list) = doc.child(profile, list) else {
                        continue;
                    };
                    for repository in doc.children(list, entry) {
                        let (Some(id), Some(url)) =
                            (value(repository, "id"), value(repository, "url"))
                        else {
                            continue;
                        };
                        settings.bind(&id, &url);
                        if active {
                            settings.repositories.push((id, url));
                        }
                    }
                }
            }
        }
        Ok(settings)
    }

    /// Records that the user uses server `id` at the origin of `url`.
    pub fn bind(&mut self, id: &str, url: &str) {
        let Some(origin) = origin(url) else { return };
        let ids = self.origins.entry(origin).or_default();
        if !ids.iter().any(|i| i == id) {
            ids.push(id.to_string());
        }
    }

    /// A repository given on the command line, as `url` or `server-id=url`.
    pub fn add_repository(&mut self, spec: &str) {
        let (id, url) = match spec.split_once('=') {
            Some((id, url)) if !id.contains("://") => (id, url),
            _ => ("command-line", spec),
        };
        self.bind(id, url);
        self.repositories.push((id.to_string(), url.to_string()));
    }

    /// The credentials to try at `url`, the one named like the repository first.
    #[must_use]
    pub fn credentials(&self, id: Option<&str>, url: &str) -> Vec<Credential> {
        let Some(ids) = origin(url).and_then(|o| self.origins.get(&o)) else {
            return Vec::new();
        };
        let mut found: Vec<Credential> = ids
            .iter()
            .filter_map(|i| self.servers.get(i))
            .cloned()
            .collect();
        found.sort_by_key(|c| Some(c.server.as_str()) != id);
        // Several ids often hold the same login.
        let mut unique: Vec<Credential> = Vec::new();
        for credential in found {
            if !unique
                .iter()
                .any(|u| u.username == credential.username && u.password == credential.password)
            {
                unique.push(credential);
            }
        }
        unique
    }

    fn mirrored(&self, id: &str, url: &str) -> (String, String) {
        self.mirrors.iter().find(|m| m.covers(id, url)).map_or_else(
            || (id.to_string(), url.to_string()),
            |m| (m.id.clone(), m.url.clone()),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub id: Option<String>,
    pub url: String,
}

const PUBLIC_HOSTS: [&str; 6] = [
    "https://repo.maven.apache.org",
    "https://repo1.maven.org",
    "https://dl.google.com",
    "https://maven.google.com",
    "https://plugins.gradle.org",
    "https://jitpack.io",
];

/// The repositories that can serve `usage`, in the order they should be asked. A `private` library is never
/// asked of a public one, wherever that one was declared.
#[must_use]
pub fn repositories_for(
    usage: &Usage,
    settings: &Settings,
    project: &[ProjectRepo],
    public: bool,
    private: bool,
) -> Vec<Repository> {
    let mut found: Vec<Repository> = Vec::new();
    let mut add = |id: Option<&str>, url: &str| {
        // Maven mirrors apply to Maven builds only.
        let (id, url) = match usage.build {
            Build::Maven => {
                let (i, u) = settings.mirrored(id.unwrap_or_default(), url);
                ((!i.is_empty()).then_some(i), u)
            }
            Build::Gradle | Build::Docker => (id.map(str::to_string), url.to_string()),
        };
        let url = normalized(&url);
        let repeated = found.iter().any(|r| r.url == url);
        let leaks = private && origin(&url).is_some_and(|o| PUBLIC_HOSTS.contains(&o.as_str()));
        if url.starts_with("http") && !repeated && !leaks {
            found.push(Repository { id, url });
        }
    };
    for repo in project
        .iter()
        .filter(|r| usage.declared_in.starts_with(&r.scope))
    {
        add(repo.id.as_deref(), &repo.url);
    }
    for (id, url) in &settings.repositories {
        add(Some(id), url);
    }
    if public {
        add(Some("central"), CENTRAL);
        if usage.build == Build::Gradle {
            add(None, GOOGLE);
            add(None, PLUGIN_PORTAL);
        }
    }
    found
}
