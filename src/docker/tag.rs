//! What a Docker tag says about a version. Tags have no standard; this follows the common shape
//! `[v]numbers[build][-variant]`, as in `17.0.9_9-jdk-jammy`, `12.13-alpine` or `4.5.5-2`.

use crate::version;
use std::cmp::Ordering;

#[derive(Debug, PartialEq, Eq)]
pub struct Tag {
    /// Written with a leading `v`.
    pub v: bool,
    pub release: Vec<u64>,
    /// Numbers after the release: `_9`, `-2`, `u212-b05`.
    pub build: Vec<u64>,
    /// `rc1`, `beta.2`, ...
    pub pre: String,
    /// `alpine`, `jdk-jammy`: images built differently, which are not newer or older than one another.
    pub variant: String,
}

#[must_use]
pub fn is_tag(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
}

fn number(text: &str) -> Option<(u64, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    (end > 0).then(|| (text[..end].parse().unwrap_or(u64::MAX), &text[end..]))
}

/// `None` for a tag that does not start with a version, such as `latest` or `jdk17`.
#[must_use]
pub fn parse(text: &str) -> Option<Tag> {
    let v = text.starts_with('v') && text[1..].starts_with(|c: char| c.is_ascii_digit());
    let (first, mut rest) = number(&text[usize::from(v)..])?;
    let mut release = vec![first];
    while let Some((next, after)) = rest.strip_prefix('.').and_then(number) {
        release.push(next);
        rest = after;
    }
    let mut build = Vec::new();
    loop {
        // `_9`, `+3` and the update of an old Java version, `u212`.
        let joined = rest
            .strip_prefix(['_', '+', 'u'])
            .or_else(|| rest.strip_prefix("-b"))
            .and_then(number);
        // `-2`, when nothing but a further part follows.
        let dashed = rest
            .strip_prefix('-')
            .and_then(number)
            .filter(|(_, after)| after.is_empty() || after.starts_with(['-', '_', '.']));
        let Some((next, after)) = joined.or(dashed) else {
            break;
        };
        build.push(next);
        rest = after;
    }
    let (pre, variant): (Vec<&str>, Vec<&str>) = rest
        .split(['-', '_'])
        .map(|part| part.trim_start_matches('.'))
        .filter(|part| !part.is_empty())
        .partition(|part| version::is_prerelease(part));
    Some(Tag {
        v,
        release,
        build,
        pre: pre.join("-"),
        variant: variant.join("-"),
    })
}

fn order(a: &Tag, b: &Tag) -> Ordering {
    a.release
        .cmp(&b.release)
        .then_with(|| a.build.cmp(&b.build))
        .then_with(|| match (a.pre.is_empty(), b.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => version::compare(&a.pre, &b.pre),
        })
}

#[must_use]
pub fn compare(a: &str, b: &str) -> Ordering {
    match (parse(a), parse(b)) {
        (Some(x), Some(y)) => order(&x, &y),
        _ => version::compare(a, b),
    }
}

/// Why a tag is left as it is, if it is.
#[must_use]
pub fn unusable(text: &str) -> Option<&'static str> {
    if text.to_ascii_uppercase().ends_with("-SNAPSHOT") {
        Some("snapshot tag")
    } else if parse(text).is_none() {
        Some("not a version tag")
    } else {
        None
    }
}

/// Whether `candidate` is a newer build of the same kind of image: same variant, written with the same precision
/// (`3.18` moves to `3.21`, not to `3.21.3`).
#[must_use]
pub fn is_upgrade(current: &str, candidate: &str, allow_pre: bool) -> bool {
    let (Some(old), Some(new)) = (parse(current), parse(candidate)) else {
        return false;
    };
    // Date stamps (`20240101`) would outrank every release.
    let dated = |t: &Tag| t.release.first().is_some_and(|n| *n >= 100_000);
    old.v == new.v
        && old.release.len() == new.release.len()
        && old.build.is_empty() == new.build.is_empty()
        && old.variant == new.variant
        && order(&new, &old) == Ordering::Greater
        && (allow_pre || new.pre.is_empty() || (!old.pre.is_empty() && old.release == new.release))
        && !candidate.to_ascii_uppercase().ends_with("-SNAPSHOT")
        && (dated(&old) || !dated(&new))
}
