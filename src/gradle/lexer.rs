//! Just enough of a Groovy/Kotlin tokenizer to tell code, strings and comments apart.

use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// An identifier, keyword or number.
    Word(String),
    /// A string literal: the bytes between the quotes.
    Str {
        span: Range<usize>,
        text: String,
    },
    Punct(char),
    Newline,
}

/// The end of the `${...}` whose `{` is at `open`.
fn interpolation_end(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0;
    let mut quote = None;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        match (quote, b) {
            (None, b'{') => depth += 1,
            (None, b'}') => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), c) if c == q => quote = None,
            (_, b'\n') => return i,
            _ => {}
        }
    }
    bytes.len()
}

pub fn tokenize(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let c = bytes[i];
        if rest.starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if rest.starts_with(b"/*") {
            let end = source[i + 2..]
                .find("*/")
                .map_or(bytes.len(), |p| i + 2 + p + 2);
            if source[i..end].contains('\n') {
                tokens.push(Token::Newline);
            }
            i = end;
        } else if c == b'"' || c == b'\'' {
            let triple = rest.starts_with(&[c, c, c]);
            let width = if triple { 3 } else { 1 };
            let start = i + width;
            let mut end = start;
            while end < bytes.len() {
                if bytes[end] == b'\\' {
                    end += 2;
                } else if c == b'"' && bytes[end..].starts_with(b"${") {
                    end = interpolation_end(bytes, end + 1);
                } else if (triple && bytes[end..].starts_with(&[c, c, c]))
                    || (!triple && (bytes[end] == c || bytes[end] == b'\n'))
                {
                    break;
                } else {
                    end += 1;
                }
            }
            let end = end.min(bytes.len());
            let closed = bytes.get(end) == Some(&c);
            tokens.push(Token::Str {
                span: start..end,
                text: String::from_utf8_lossy(&bytes[start..end]).into_owned(),
            });
            i = if closed { end + width } else { end };
        } else if c == b'\n' {
            tokens.push(Token::Newline);
            i += 1;
        } else if c.is_ascii_whitespace() {
            i += 1;
        } else if c.is_ascii_alphanumeric() || c == b'_' || !c.is_ascii() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || !bytes[i].is_ascii())
            {
                i += 1;
            }
            tokens.push(Token::Word(
                String::from_utf8_lossy(&bytes[start..i]).into_owned(),
            ));
        } else {
            tokens.push(Token::Punct(char::from(c)));
            i += 1;
        }
    }
    tokens
}
