//! A small XML reader that remembers where every text value sits, so it can be replaced byte for byte.

use std::ops::Range;

#[derive(Debug)]
pub struct Element {
    /// Local name, without a namespace prefix.
    pub name: String,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// The trimmed text, when the element holds exactly one run of text and nothing else.
    pub text: Option<Range<usize>>,
    chunks: usize,
}

#[derive(Debug)]
pub struct Document {
    source: Vec<u8>,
    /// Elements in document order; the first is the root.
    pub elements: Vec<Element>,
}

fn find(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

fn decode(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

impl Document {
    pub fn parse(source: Vec<u8>) -> Result<Self, String> {
        let mut elements: Vec<Element> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        let mut i = 0;
        let unterminated = |what: &str| format!("unterminated {what}");
        while i < source.len() {
            if source[i] != b'<' {
                let end = find(&source, i, b"<").unwrap_or(source.len());
                if let Some(&top) = open.last() {
                    let lead = source[i..end]
                        .iter()
                        .take_while(|b| b.is_ascii_whitespace())
                        .count();
                    if lead < end - i {
                        let tail = source[i..end]
                            .iter()
                            .rev()
                            .take_while(|b| b.is_ascii_whitespace())
                            .count();
                        let element = &mut elements[top];
                        element.chunks += 1;
                        element.text = Some(i + lead..end - tail);
                    }
                }
                i = end;
                continue;
            }
            let rest = &source[i..];
            if rest.starts_with(b"<!--") {
                i = find(&source, i + 4, b"-->").ok_or_else(|| unterminated("comment"))? + 3;
            } else if rest.starts_with(b"<![CDATA[") {
                if let Some(&top) = open.last() {
                    // Never edited, so it only has to make the element's text unusable.
                    elements[top].chunks += 2;
                }
                i = find(&source, i + 9, b"]]>").ok_or_else(|| unterminated("CDATA section"))? + 3;
            } else if rest.starts_with(b"<?") {
                i = find(&source, i + 2, b"?>")
                    .ok_or_else(|| unterminated("processing instruction"))?
                    + 2;
            } else if rest.starts_with(b"<!") {
                i = find(&source, i + 2, b">").ok_or_else(|| unterminated("declaration"))? + 1;
            } else {
                let closing = rest.starts_with(b"</");
                let name_start = i + if closing { 2 } else { 1 };
                let mut end = name_start;
                let mut quote = None;
                while end < source.len() {
                    match (quote, source[end]) {
                        (None, b'>') => break,
                        (None, q @ (b'"' | b'\'')) => quote = Some(q),
                        (Some(q), c) if c == q => quote = None,
                        _ => {}
                    }
                    end += 1;
                }
                if end == source.len() {
                    return Err(unterminated("tag"));
                }
                let inner = &source[name_start..end];
                let name_len = inner
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || *b == b'/')
                    .unwrap_or(inner.len());
                let full = String::from_utf8_lossy(&inner[..name_len]);
                let name = full.rsplit(':').next().unwrap_or_default().to_string();
                if closing {
                    let top = open.pop().ok_or_else(|| format!("stray </{name}>"))?;
                    if elements[top].name != name {
                        return Err(format!("<{}> closed by </{name}>", elements[top].name));
                    }
                    let element = &mut elements[top];
                    if element.chunks != 1 || !element.children.is_empty() {
                        element.text = None;
                    }
                } else {
                    let index = elements.len();
                    let parent = open.last().copied();
                    if let Some(p) = parent {
                        elements[p].children.push(index);
                    }
                    elements.push(Element {
                        name,
                        parent,
                        children: Vec::new(),
                        text: None,
                        chunks: 0,
                    });
                    if !inner.ends_with(b"/") {
                        open.push(index);
                    }
                }
                i = end + 1;
            }
        }
        if let Some(&top) = open.last() {
            return Err(format!("<{}> is never closed", elements[top].name));
        }
        if elements.is_empty() {
            return Err("no root element".to_string());
        }
        Ok(Self { source, elements })
    }

    #[must_use]
    pub fn child(&self, of: usize, name: &str) -> Option<usize> {
        self.elements[of]
            .children
            .iter()
            .copied()
            .find(|&c| self.elements[c].name == name)
    }

    pub fn children<'a>(&'a self, of: usize, name: &'a str) -> impl Iterator<Item = usize> + 'a {
        self.elements[of]
            .children
            .iter()
            .copied()
            .filter(move |&c| self.elements[c].name == name)
    }

    /// The decoded text of an element, if it is a plain value.
    #[must_use]
    pub fn value(&self, of: usize) -> Option<String> {
        let span = self.elements[of].text.clone()?;
        Some(decode(&String::from_utf8_lossy(&self.source[span])))
    }

    #[must_use]
    pub fn child_value(&self, of: usize, name: &str) -> Option<String> {
        self.child(of, name).and_then(|c| self.value(c))
    }

    /// The first element reached by following `path` down from `of`.
    #[must_use]
    pub fn descend(&self, of: usize, path: &[&str]) -> Option<usize> {
        path.iter().try_fold(of, |at, name| self.child(at, name))
    }

    #[must_use]
    pub fn parent_name(&self, of: usize) -> Option<&str> {
        self.elements[of]
            .parent
            .map(|p| self.elements[p].name.as_str())
    }

    /// The nearest ancestor (or the element itself) called `name`.
    #[must_use]
    pub fn enclosing(&self, of: usize, name: &str) -> Option<usize> {
        std::iter::successors(Some(of), |&e| self.elements[e].parent)
            .find(|&e| self.elements[e].name == name)
    }
}
