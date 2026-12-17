//! Downloads `maven-metadata.xml` for many artifacts, and tag lists for many images, at once.

use crate::docker::registry;
use crate::repo::{Credential, Repository, Settings};
use crate::xml::Document;
use quench_client::blocking::Client;
use quench_client::transport::Error;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// A repository is given up on after this many failures without a single answer.
const GIVE_UP_AFTER: u32 = 3;

/// Marks a request's `repository` as a Docker registry; its `group` is then the image's path there.
pub const REGISTRY: &str = "docker://";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Request {
    pub repository: String,
    pub group: String,
    pub artifact: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Found(Vec<String>),
    Missing,
    Failed(String),
}

/// Answers already had, by request and the server id its credentials were chosen with.
pub type Cache = BTreeMap<(Request, Option<String>), Outcome>;

#[derive(Debug, Default, Clone, Copy)]
struct Health {
    answered: bool,
    failures: u32,
}

fn safe(part: &str) -> bool {
    !part.is_empty()
        && !part.contains("..")
        && !part.starts_with('.')
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
}

#[must_use]
pub fn metadata_url(request: &Request) -> String {
    format!(
        "{}{}/{}/maven-metadata.xml",
        request.repository,
        request.group.replace('.', "/"),
        request.artifact
    )
}

/// The versions a metadata document lists.
pub fn parse_metadata(body: Vec<u8>) -> Result<Vec<String>, String> {
    let doc = Document::parse(body).map_err(|e| format!("bad metadata: {e}"))?;
    if doc.elements[0].name != "metadata" {
        return Err("the answer is not repository metadata".to_string());
    }
    Ok(doc
        .descend(0, &["versioning", "versions"])
        .map(|list| {
            doc.children(list, "version")
                .filter_map(|v| doc.value(v))
                .collect()
        })
        .unwrap_or_default())
}

fn get(client: &Client, url: &str, credentials: &[Credential]) -> Outcome {
    let attempts: Vec<Option<&Credential>> = if credentials.is_empty() {
        vec![None]
    } else {
        credentials.iter().map(Some).collect()
    };
    let mut last = Outcome::Missing;
    for credential in attempts {
        let send = || {
            let request = client.get(url);
            match credential {
                Some(c) => request.basic_auth(&c.username, Some(c.password())),
                None => request,
            }
            .send()
        };
        // One more try for a dropped connection or a busy server. A timeout has had its wait.
        let response = match send() {
            Ok(r) if r.status().as_u16() != 429 && r.status().as_u16() < 500 => Ok(r),
            Err(e @ Error::Timeout) => Err(e),
            _ => {
                std::thread::sleep(Duration::from_millis(500));
                send()
            }
        };
        let response = match response {
            Ok(response) => response,
            Err(e) => return Outcome::Failed(e.to_string()),
        };
        match response.status().as_u16() {
            200 => {
                return match response
                    .bytes()
                    .map_err(|e| e.to_string())
                    .and_then(|b| parse_metadata(b.to_vec()))
                {
                    Ok(versions) => Outcome::Found(versions),
                    Err(e) => Outcome::Failed(e),
                };
            }
            404 | 410 => return Outcome::Missing,
            status @ (401 | 403) => {
                last = Outcome::Failed(format!("HTTP {status}: not authorised"))
            }
            status => return Outcome::Failed(format!("HTTP {status}")),
        }
    }
    last
}

fn client(timeout: Duration) -> Result<Client, String> {
    Client::builder()
        .timeout(timeout)
        .user_agent(concat!("ratchet/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}

/// Asks for every request, `jobs` at a time.
pub fn fetch_all(
    requests: &BTreeMap<Request, Option<String>>,
    settings: &Settings,
    jobs: usize,
    timeout: Duration,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<BTreeMap<Request, Outcome>, String> {
    let mut queue: Vec<(&Request, &Option<String>)> = requests.iter().collect();
    // By library, not by repository, so that a repository that hangs does not occupy every worker at once.
    queue.sort_by_key(|(r, _)| (&r.group, &r.artifact));
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let health: Mutex<BTreeMap<&str, Health>> = Mutex::default();
    let results: Mutex<BTreeMap<Request, Outcome>> = Mutex::default();
    let clients: Vec<Client> = (0..jobs.clamp(1, queue.len().max(1)))
        .map(|_| client(timeout))
        .collect::<Result<_, _>>()?;
    std::thread::scope(|scope| {
        for client in clients {
            let (queue, next, done, health, results) = (&queue, &next, &done, &health, &results);
            scope.spawn(move || {
                while let Some(&(request, id)) = queue.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let repository = request.repository.as_str();
                    let dead = health
                        .lock()
                        .expect("no worker panics while holding the lock")
                        .get(repository)
                        .is_some_and(|h| !h.answered && h.failures >= GIVE_UP_AFTER);
                    let host = repository
                        .strip_prefix(REGISTRY)
                        .map(|h| h.trim_end_matches('/'));
                    let valid = match host {
                        Some(_) => request.group.split('/').all(safe),
                        None => safe(&request.group) && safe(&request.artifact),
                    };
                    let outcome = if !valid {
                        Outcome::Failed("invalid coordinates".to_string())
                    } else if dead {
                        Outcome::Failed("repository skipped after repeated failures".to_string())
                    } else {
                        let outcome = match host {
                            Some(host) => {
                                registry::tags(&client, host, &request.group, &settings.docker)
                            }
                            None => {
                                let credentials = settings.credentials(id.as_deref(), repository);
                                get(&client, &metadata_url(request), &credentials)
                            }
                        };
                        let mut health = health
                            .lock()
                            .expect("no worker panics while holding the lock");
                        let entry = health.entry(repository).or_default();
                        match &outcome {
                            // A registry refuses image by image (Docker Hub does for one that does not exist),
                            // which says nothing about the others.
                            Outcome::Failed(reason)
                                if host.is_none() || !reason.contains("not authorised") =>
                            {
                                entry.failures += 1;
                            }
                            _ => entry.answered = true,
                        }
                        outcome
                    };
                    results
                        .lock()
                        .expect("no worker panics while holding the lock")
                        .insert(request.clone(), outcome);
                    progress(done.fetch_add(1, Ordering::Relaxed) + 1, queue.len());
                }
            });
        }
    });
    results.into_inner().map_err(|e| e.to_string())
}

/// One line per repository that failed, with how often and one reason.
#[must_use]
pub fn failures(results: &BTreeMap<Request, Outcome>) -> Vec<String> {
    let mut seen: BTreeMap<&str, (usize, BTreeSet<&str>)> = BTreeMap::new();
    for (request, outcome) in results {
        if let Outcome::Failed(reason) = outcome {
            let entry = seen.entry(&request.repository).or_default();
            entry.0 += 1;
            if !reason.starts_with("repository skipped") {
                entry.1.insert(reason);
            }
        }
    }
    seen.into_iter()
        .map(|(url, (count, reasons))| {
            let reason = reasons.into_iter().next().unwrap_or("unknown error");
            let hint = match url.strip_prefix(REGISTRY) {
                _ if !reason.contains("not authorised") => String::new(),
                Some(host) => format!("; run `docker login {}`", host.trim_end_matches('/')),
                None => "; if a settings.xml <server> holds the login, pass --repo SERVER_ID=URL"
                    .to_string(),
            };
            format!("{url}: {count} lookup(s) failed ({reason}{hint})")
        })
        .collect()
}

/// A request per repository for one artifact.
pub fn requests_for<'a>(
    group: &'a str,
    artifact: &'a str,
    repositories: &'a [Repository],
) -> impl Iterator<Item = (Request, Option<String>)> + 'a {
    repositories.iter().map(move |r| {
        (
            Request {
                repository: r.url.clone(),
                group: group.to_string(),
                artifact: artifact.to_string(),
            },
            r.id.clone(),
        )
    })
}
