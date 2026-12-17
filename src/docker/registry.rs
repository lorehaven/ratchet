//! The registry side: which tags an image has (the Docker Registry HTTP API) and how to sign in, with the logins
//! `docker login` stored.

use super::DOCKER_HUB;
use crate::fetch::Outcome;
use quench_client::blocking::{Client, Response};
use quench_serde::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// More pages than any real repository has; a registry that never stops paging is cut off.
const MAX_PAGES: usize = 200;

#[derive(Clone, PartialEq, Eq)]
struct Login {
    username: String,
    password: String,
}

/// The logins of a Docker `config.json`, by registry host.
#[derive(Default)]
pub struct Auth {
    logins: BTreeMap<String, Login>,
    pub warnings: Vec<String>,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("registries", &self.logins.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0_u32, 0);
    for c in text
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
    {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// `https://index.docker.io/v1/` and `docker.io` are the same registry.
fn host_of(key: &str) -> String {
    let rest = key.split_once("://").map_or(key, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or(rest).to_ascii_lowercase();
    match host.as_str() {
        "index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" => {
            DOCKER_HUB.to_string()
        }
        _ => host,
    }
}

impl Auth {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let value = json::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut auth = Self::default();
        if value.get("credsStore").is_some() || value.get("credHelpers").is_some() {
            auth.warnings.push(format!(
                "{}: Docker credential helpers are not supported; only logins stored in the file are used",
                path.display()
            ));
        }
        let entries = value.get("auths").and_then(Value::as_object);
        for (key, entry) in entries.into_iter().flat_map(|m| m.iter()) {
            let get = |name: &str| entry.get(name).and_then(Value::as_str);
            let stored = get("auth")
                .and_then(base64)
                .and_then(|bytes| String::from_utf8(bytes).ok());
            let login = stored
                .as_deref()
                .and_then(|s| s.split_once(':'))
                .or_else(|| Some((get("username")?, get("password")?)));
            if let Some((username, password)) = login {
                auth.logins.insert(
                    host_of(key),
                    Login {
                        username: username.to_string(),
                        password: password.to_string(),
                    },
                );
            }
        }
        Ok(auth)
    }
}

/// Where a registry's API is. Like Docker, plain HTTP only on this machine.
fn base(host: &str) -> String {
    let name = host.split(':').next().unwrap_or(host);
    match host {
        DOCKER_HUB => "https://registry-1.docker.io".to_string(),
        _ if matches!(name, "localhost" | "127.0.0.1") => format!("http://{host}"),
        _ => format!("https://{host}"),
    }
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

/// The value of `name="..."` in a `WWW-Authenticate` challenge.
fn parameter<'a>(challenge: &'a str, name: &str) -> Option<&'a str> {
    let start = challenge.find(&format!("{name}=\""))? + name.len() + 2;
    let length = challenge[start..].find('"')?;
    Some(&challenge[start..start + length])
}

enum Authorization {
    None,
    Basic(Login),
    Bearer(String),
}

fn send(client: &Client, url: &str, authorization: &Authorization) -> Result<Response, String> {
    let attempt = || {
        let request = client.get(url);
        match authorization {
            Authorization::None => request,
            Authorization::Basic(l) => request.basic_auth(&l.username, Some(&l.password)),
            Authorization::Bearer(token) => request.bearer_auth(token),
        }
        .send()
    };
    match attempt() {
        Ok(r) if r.status().as_u16() != 429 && r.status().as_u16() < 500 => Ok(r),
        Err(e @ quench_client::transport::Error::Timeout) => Err(e.to_string()),
        _ => {
            std::thread::sleep(std::time::Duration::from_millis(500));
            attempt().map_err(|e| e.to_string())
        }
    }
}

/// Answers a registry's challenge: a token from the service it names, or the login itself.
fn sign_in(
    client: &Client,
    base: &str,
    repository: &str,
    challenge: &str,
    login: Option<&Login>,
) -> Result<Authorization, String> {
    let scheme = challenge
        .split_ascii_whitespace()
        .next()
        .unwrap_or_default();
    if scheme.eq_ignore_ascii_case("basic") {
        return login
            .map(|l| Authorization::Basic(l.clone()))
            .ok_or_else(|| "HTTP 401: not authorised".to_string());
    }
    let realm = parameter(challenge, "realm")
        .filter(|_| scheme.eq_ignore_ascii_case("bearer"))
        .ok_or_else(|| "HTTP 401: not authorised, and the way to sign in is unknown".to_string())?;
    // A password never goes over plain HTTP, unless the registry itself is on this machine.
    if !(realm.starts_with("https://") || (base.starts_with("http://") && realm.starts_with(base)))
    {
        return Err("the registry asks to sign in over an insecure address".to_string());
    }
    let scope = format!("repository:{repository}:pull");
    let mut query = vec![("scope", scope.as_str())];
    if let Some(service) = parameter(challenge, "service") {
        query.push(("service", service));
    }
    let request = client.get(realm).query(&query);
    let response = match login {
        Some(l) => request.basic_auth(&l.username, Some(&l.password)),
        None => request,
    }
    .send()
    .map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!("HTTP {status}: not authorised"));
    }
    let text = response.text().map_err(|e| e.to_string())?;
    let value = json::parse(&text).map_err(|e| format!("bad token answer: {e}"))?;
    ["token", "access_token"]
        .iter()
        .find_map(|k| value.get(*k).and_then(Value::as_str))
        .map(|t| Authorization::Bearer(t.to_string()))
        .ok_or_else(|| "the sign-in answer holds no token".to_string())
}

/// The next page named by a `Link: <...>; rel="next"` header, if it stays on the registry.
fn next_page(base: &str, link: &str) -> Option<String> {
    let (target, parameters) = link.strip_prefix('<')?.split_once('>')?;
    if !parameters.contains("next") {
        return None;
    }
    if target.starts_with('/') {
        Some(format!("{base}{target}"))
    } else {
        target
            .strip_prefix(base)
            .filter(|rest| rest.starts_with('/'))
            .map(|_| target.to_string())
    }
}

fn list(
    client: &Client,
    host: &str,
    repository: &str,
    auth: &Auth,
) -> Result<Option<Vec<String>>, String> {
    let base = base(host);
    let login = auth.logins.get(&host.to_ascii_lowercase());
    let mut url = format!("{base}/v2/{repository}/tags/list?n=1000");
    let mut authorization = Authorization::None;
    let mut tags = Vec::new();
    for _ in 0..MAX_PAGES {
        let mut response = send(client, &url, &authorization)?;
        if response.status().as_u16() == 401 {
            let challenge = header(&response, "www-authenticate")
                .unwrap_or_default()
                .to_string();
            authorization = sign_in(client, &base, repository, &challenge, login)?;
            response = send(client, &url, &authorization)?;
        }
        match response.status().as_u16() {
            200 => {}
            404 => return Ok(None),
            status @ (401 | 403) => return Err(format!("HTTP {status}: not authorised")),
            status => return Err(format!("HTTP {status}")),
        }
        let next = header(&response, "link").and_then(|l| next_page(&base, l));
        let text = response.text().map_err(|e| e.to_string())?;
        let value = json::parse(&text).map_err(|e| format!("bad tag list: {e}"))?;
        let page = value.get("tags").ok_or("the answer is not a tag list")?;
        tags.extend(
            page.as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(str::to_string)),
        );
        match next {
            Some(next) => url = next,
            None => return Ok(Some(tags)),
        }
    }
    Err("the tag list does not end".to_string())
}

/// Every tag of `repository` on `host`.
#[must_use]
pub fn tags(client: &Client, host: &str, repository: &str, auth: &Auth) -> Outcome {
    match list(client, host, repository, auth) {
        Ok(Some(tags)) => Outcome::Found(tags),
        Ok(None) => Outcome::Missing,
        Err(e) => Outcome::Failed(e),
    }
}
