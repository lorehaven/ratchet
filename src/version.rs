//! Maven version ordering (the rules of `ComparableVersion`) and the judgements an updater needs on top of it:
//! is this a pre-release, which variant (`-jre`, `-android`, ...) is it, and how big is the step to another one.

use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    /// Digits without leading zeros; empty means zero. Kept as text so timestamps cannot overflow.
    Number(String),
    Word(String),
    List(Vec<Item>),
}

const QUALIFIERS: [&str; 7] = ["alpha", "beta", "milestone", "rc", "snapshot", "", "sp"];
const RELEASE_RANK: &str = "5";

fn rank(word: &str) -> String {
    QUALIFIERS
        .iter()
        .position(|q| *q == word)
        .map_or_else(|| format!("{}-{word}", QUALIFIERS.len()), |i| i.to_string())
}

fn word_item(text: &str, followed_by_digit: bool) -> Item {
    let expanded = match text {
        "a" if followed_by_digit => "alpha",
        "b" if followed_by_digit => "beta",
        "m" if followed_by_digit => "milestone",
        "ga" | "final" | "release" => "",
        "cr" => "rc",
        other => other,
    };
    Item::Word(expanded.to_string())
}

fn number_item(text: &str) -> Item {
    Item::Number(text.trim_start_matches('0').to_string())
}

fn item(digits: bool, text: &str) -> Item {
    if digits {
        number_item(text)
    } else {
        word_item(text, false)
    }
}

impl Item {
    fn is_null(&self) -> bool {
        match self {
            Self::Number(n) => n.is_empty(),
            Self::Word(w) => w.is_empty(),
            Self::List(l) => l.is_empty(),
        }
    }

    fn compare(&self, other: Option<&Self>) -> Ordering {
        match (self, other) {
            (Self::Number(n), None) => {
                if n.is_empty() {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }
            }
            (Self::Number(a), Some(Self::Number(b))) => {
                a.len().cmp(&b.len()).then_with(|| a.cmp(b))
            }
            (Self::Number(_), Some(_)) => Ordering::Greater,
            (Self::Word(w), None) => rank(w).as_str().cmp(RELEASE_RANK),
            (Self::Word(a), Some(Self::Word(b))) => rank(a).cmp(&rank(b)),
            (Self::Word(_), Some(_)) => Ordering::Less,
            (Self::List(l), None) => l
                .iter()
                .map(|i| i.compare(None))
                .find(|o| *o != Ordering::Equal)
                .unwrap_or(Ordering::Equal),
            (Self::List(_), Some(Self::Number(_))) => Ordering::Less,
            (Self::List(_), Some(Self::Word(_))) => Ordering::Greater,
            (Self::List(a), Some(Self::List(b))) => (0..a.len().max(b.len()))
                .map(|i| match (a.get(i), b.get(i)) {
                    (Some(x), y) => x.compare(y),
                    (None, Some(y)) => y.compare(None).reverse(),
                    (None, None) => Ordering::Equal,
                })
                .find(|o| *o != Ordering::Equal)
                .unwrap_or(Ordering::Equal),
        }
    }
}

/// Drops the trailing "nothing" items of a list: zeros, release words and empty sublists.
fn normalize(list: &mut Vec<Item>) {
    let mut i = list.len();
    while i > 0 {
        i -= 1;
        if list[i].is_null() {
            list.remove(i);
        } else if !matches!(list[i], Item::List(_)) {
            break;
        }
    }
}

fn parse(version: &str) -> Item {
    let text = version.to_lowercase();
    // The open lists, outermost first. Every new one is the last child of the one before it.
    let mut stack: Vec<Vec<Item>> = vec![Vec::new()];
    let mut digits = false;
    let mut start = 0;
    let push = |stack: &mut Vec<Vec<Item>>, value: Item| {
        if let Some(top) = stack.last_mut() {
            top.push(value);
        }
    };
    for (i, c) in text.char_indices() {
        if c == '.' || c == '-' {
            let value = if i == start {
                Item::Number(String::new())
            } else {
                item(digits, &text[start..i])
            };
            push(&mut stack, value);
            start = i + 1;
            if c == '-' {
                stack.push(Vec::new());
            }
        } else if c.is_ascii_digit() {
            if !digits && i > start {
                if stack.last().is_some_and(|l| !l.is_empty()) {
                    stack.push(Vec::new());
                }
                push(&mut stack, word_item(&text[start..i], true));
                start = i;
                stack.push(Vec::new());
            }
            digits = true;
        } else {
            if digits && i > start {
                push(&mut stack, number_item(&text[start..i]));
                start = i;
                stack.push(Vec::new());
            }
            digits = false;
        }
    }
    if text.len() > start {
        if !digits && stack.last().is_some_and(|l| !l.is_empty()) {
            stack.push(Vec::new());
        }
        let value = item(digits, &text[start..]);
        push(&mut stack, value);
    }
    let mut list = stack.pop().unwrap_or_default();
    loop {
        normalize(&mut list);
        let Some(mut parent) = stack.pop() else { break };
        parent.push(Item::List(list));
        list = parent;
    }
    Item::List(list)
}

/// Orders two versions the way Maven does.
#[must_use]
pub fn compare(a: &str, b: &str) -> Ordering {
    parse(a).compare(Some(&parse(b)))
}

const RELEASE_WORDS: [&str; 4] = ["final", "ga", "release", "sr"];
const PATCH_WORDS: [&str; 9] = ["sp", "r", "p", "patch", "build", "sec", "rev", "u", "v"];
const PRE_WORDS: [&str; 13] = [
    "alpha",
    "beta",
    "milestone",
    "rc",
    "cr",
    "snapshot",
    "preview",
    "pre",
    "dev",
    "ea",
    "eap",
    "nightly",
    "canary",
];

fn leading_word(token: &str) -> String {
    token
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase()
}

fn is_pre_token(token: &str) -> bool {
    let word = leading_word(token);
    if PRE_WORDS.contains(&word.as_str()) {
        return true;
    }
    // `M1`, `b05`, `a2`: a single letter only means a pre-release when a number follows it.
    matches!(word.as_str(), "m" | "a" | "b")
        && token.len() > 1
        && token[1..].chars().all(|c| c.is_ascii_digit())
}

fn tokens(version: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    version
        .split_inclusive(['.', '-', '_', '+'])
        .map(move |part| {
            let at = offset;
            offset += part.len();
            (at, part.trim_end_matches(['.', '-', '_', '+']))
        })
}

#[must_use]
pub fn is_prerelease(version: &str) -> bool {
    tokens(version).any(|(_, t)| is_pre_token(t))
}

/// The variant a version belongs to: `jre` for `33.0.0-jre`, `groovy-4.0` for `2.4-groovy-4.0`, empty for a plain
/// release. Updates stay within one variant.
#[must_use]
pub fn flavor(version: &str) -> String {
    if !version.starts_with(|c: char| c.is_ascii_digit()) {
        // Names such as `Hoxton.SR12` or `v3-rev1-2.0.0`: the leading word is the variant.
        return leading_word(version);
    }
    for (at, token) in tokens(version) {
        let word = leading_word(token);
        if word.is_empty()
            || is_pre_token(token)
            || RELEASE_WORDS.contains(&word.as_str())
            || PATCH_WORDS.contains(&word.as_str())
        {
            continue;
        }
        let rest = &version[at..];
        // A pre-release marker after the variant (`1.0-jre-rc1`) is not part of it.
        let end = tokens(rest)
            .find(|(_, t)| is_pre_token(t))
            .map_or(rest.len(), |(i, _)| i);
        return rest[..end]
            .trim_end_matches(['.', '-', '_', '+'])
            .to_ascii_lowercase();
    }
    String::new()
}

/// The leading dot-separated numbers: `[2, 4]` for `2.4-groovy-4.0`.
#[must_use]
pub fn release_numbers(version: &str) -> Vec<u64> {
    let mut numbers = Vec::new();
    for part in version.split('.') {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            break;
        }
        numbers.push(digits.parse().unwrap_or(u64::MAX));
        if digits.len() != part.len() {
            break;
        }
    }
    numbers
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Patch,
    Minor,
    Major,
}

impl Level {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Minor => "minor",
            Self::Major => "major",
        }
    }
}

/// How big the step from `from` to `to` is, judged by the first release number that differs.
#[must_use]
pub fn level(from: &str, to: &str) -> Level {
    // `v1.2.0` to `v1.3.0` is a minor step.
    let bare = |v: &'_ str| -> String { v.strip_prefix('v').unwrap_or(v).to_string() };
    let (a, b) = (release_numbers(&bare(from)), release_numbers(&bare(to)));
    if a.is_empty() || b.is_empty() {
        return Level::Major;
    }
    match (0..a.len().max(b.len())).find(|&i| a.get(i).unwrap_or(&0) != b.get(i).unwrap_or(&0)) {
        Some(0) => Level::Major,
        Some(1) => Level::Minor,
        _ => Level::Patch,
    }
}

/// Whether `candidate` is something `current` may be moved to, before any size limit or rule. Snapshots never are:
/// they are builds in progress, not releases.
#[must_use]
pub fn is_upgrade(current: &str, candidate: &str, allow_pre: bool) -> bool {
    if compare(candidate, current) != Ordering::Greater
        || flavor(candidate) != flavor(current)
        || candidate.to_ascii_uppercase().ends_with("-SNAPSHOT")
    {
        return false;
    }
    if !allow_pre
        && is_prerelease(candidate)
        && !(is_prerelease(current) && release_numbers(current) == release_numbers(candidate))
    {
        return false;
    }
    // Old artifacts carry date stamps (`20040616`) that would outrank every real release.
    let dated = |v: &str| release_numbers(v).first().is_some_and(|n| *n >= 10_000_000);
    dated(current) || !dated(candidate)
}
