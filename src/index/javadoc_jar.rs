//! The class page of a Javadoc JAR as plain text, for artifacts without a sources JAR.
//!
//! This is tag stripping, not HTML rendering: scripts, styles and navigation are dropped,
//! block elements end a line, and character references are decoded.

use std::path::Path;

use anyhow::{Context, Result};

use super::{ArchiveBudget, ArchiveLimit, ClassArchive, preflight_archive};
use crate::blocking::Cancelled;

/// Elements whose content is not documentation.
const SKIPPED_ELEMENTS: [&str; 6] = ["script", "style", "noscript", "nav", "header", "footer"];

/// Elements that start on their own line.
const BLOCK_ELEMENTS: [&str; 26] = [
    "address",
    "article",
    "blockquote",
    "br",
    "caption",
    "dd",
    "div",
    "dl",
    "dt",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "li",
    "main",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tr",
    "ul",
];

/// Longest character reference that is decoded, without `&` and `;`.
const MAX_REFERENCE_LENGTH: usize = 8;

/// Directory of the HTML renderings of the sources (`-linksource`), which are no class pages.
const LINKED_SOURCES_PREFIX: &str = "src-html/";

pub(super) struct ClassPage {
    pub(super) entry: String,
    pub(super) text: String,
    pub(super) truncated: bool,
    pub(super) entry_count: usize,
}

/// Reads at most `max_bytes` of the page of the binary `class_name` from the Javadoc JAR at
/// `path` and returns at most `max_bytes` of its text; `None` when the JAR has no such page.
pub(super) fn read_class_page(
    path: &Path,
    class_name: &str,
    max_bytes: usize,
    budget: &mut ArchiveBudget,
) -> Result<Option<ClassPage>> {
    let cancel = crate::blocking::current_token();
    let file = preflight_archive(path, budget, &cancel).map_err(|error| {
        if error.is::<ArchiveLimit>() || error.is::<Cancelled>() {
            error
        } else {
            error.context("invalid Javadoc ZIP/JAR")
        }
    })?;
    let mut archive = ClassArchive::open_zip(path, file)?;
    archive.limit_to(path, budget);
    let names = archive.entry_names()?.names;
    let Some(entry) = class_page_entry(&names, class_name) else {
        return Ok(None);
    };
    let mut reader = archive
        .by_name(entry)?
        .context("listed Javadoc JAR entry is missing")?;
    let mut bytes = Vec::new();
    reader.read_bounded(max_bytes, &mut bytes)?;
    let mut truncated = bytes.len() > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
        drop_cut_character(&mut bytes);
    }
    let mut text = page_text(&String::from_utf8_lossy(&bytes));
    // Each replacement of a byte that is not UTF-8 is longer than the byte.
    if text.len() > max_bytes {
        let mut end = max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        truncated = true;
    }
    Ok(Some(ClassPage {
        entry: entry.to_owned(),
        text,
        truncated,
        entry_count: names.len(),
    }))
}

/// Removes the start of a UTF-8 character that a cut left at the end of `bytes`.
fn drop_cut_character(bytes: &mut Vec<u8>) {
    let tail = bytes
        .utf8_chunks()
        .last()
        .map_or(&[][..], |chunk| chunk.invalid());
    if std::str::from_utf8(tail).is_err_and(|error| error.error_len().is_none()) {
        let length = bytes.len() - tail.len();
        bytes.truncate(length);
    }
}

/// The page `a/b/Outer.Inner.html` of `a.b.Outer$Inner`: the exact entry, else the first one
/// below a directory, as in the Javadoc of a named module.
fn class_page_entry<'a>(names: &'a [String], class_name: &str) -> Option<&'a str> {
    let (package, simple) = class_name
        .rsplit_once('.')
        .map_or((None, class_name), |(package, simple)| {
            (Some(package), simple)
        });
    let file = format!("{}.html", simple.replace('$', "."));
    let page = match package {
        Some(package) => format!("{}/{file}", package.replace('.', "/")),
        None => file,
    };
    let exact = names.iter().find(|name| **name == page);
    let below_directory = || {
        package?;
        names.iter().find(|name| {
            !name.starts_with(LINKED_SOURCES_PREFIX)
                && name
                    .strip_suffix(&page)
                    .is_some_and(|prefix| prefix.ends_with('/'))
        })
    };
    exact.or_else(below_directory).map(String::as_str)
}

/// The text of the `main` element of a page, or of its `body`; a page that was cut within a
/// tag or a skipped element ends there.
fn page_text(html: &str) -> String {
    // ASCII lower case keeps every byte position.
    let lower = html.to_ascii_lowercase();
    let start = lower
        .find("<main")
        .or_else(|| lower.find("<body"))
        .unwrap_or(0);
    let end = lower
        .rfind("</main>")
        .or_else(|| lower.rfind("</body>"))
        .filter(|end| *end >= start)
        .unwrap_or(html.len());
    let mut text = PageText::default();
    let mut position = start;
    while position < end {
        let rest = &html[position..end];
        let Some(open) = rest.find('<') else {
            text.push(rest);
            break;
        };
        text.push(&rest[..open]);
        position += open;
        position += markup_length(&mut text, &lower[position..end]).unwrap_or_else(|| {
            text.push("<");
            1
        });
    }
    text.finish()
}

/// Handles the markup at the start of `lower`, which begins with `<`, and returns its length;
/// `None` when that `<` is text.
fn markup_length(text: &mut PageText, lower: &str) -> Option<usize> {
    if let Some(comment) = lower.strip_prefix("<!--") {
        return Some(comment_length(comment) + 4);
    }
    let next = *lower.as_bytes().get(1)?;
    if !(next.is_ascii_alphabetic() || matches!(next, b'/' | b'!' | b'?')) {
        return None;
    }
    let Some(length) = tag_length(lower) else {
        return Some(lower.len());
    };
    let is_closing = next == b'/';
    let name = lower[1 + usize::from(is_closing)..]
        .split(|character: char| !character.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default();
    if !is_closing && SKIPPED_ELEMENTS.contains(&name) && !lower[..length].ends_with("/>") {
        let closing = format!("</{name}");
        return Some(lower[length..].find(&closing).map_or(lower.len(), |found| {
            let after = length + found;
            after + tag_length(&lower[after..]).unwrap_or(lower.len() - after)
        }));
    }
    if name == "pre" {
        text.preformatted = !is_closing;
    }
    if BLOCK_ELEMENTS.contains(&name) {
        text.end_line();
    } else if matches!(name, "td" | "th") {
        text.space();
    }
    Some(length)
}

/// The length of a comment after its `<!--`. The navigation bars of Java 8 pages have no
/// element of their own, only comments around them, so they are skipped as a whole.
fn comment_length(comment: &str) -> usize {
    let length = comment.find("-->").map_or(comment.len(), |end| end + 3);
    let body = &comment[..length];
    if !(body.contains("start of") && body.contains("navbar")) {
        return length;
    }
    comment[length..]
        .find("end of")
        .and_then(|end| {
            let after = length + end;
            comment[after..].find("-->").map(|close| after + close + 3)
        })
        .unwrap_or(length)
}

/// The length of the tag at the start of `tag`, up to its `>` outside quoted values.
fn tag_length(tag: &str) -> Option<usize> {
    let mut quote = None;
    let mut after_equals = false;
    for (index, byte) in tag.bytes().enumerate() {
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if byte == b'>' => return Some(index + 1),
            None if after_equals && matches!(byte, b'"' | b'\'') => quote = Some(byte),
            None => {}
        }
        if !byte.is_ascii_whitespace() {
            after_equals = byte == b'=';
        }
    }
    None
}

/// Collects the text of a page: white space collapses outside `pre`, and no line is left
/// blank there.
#[derive(Default)]
struct PageText {
    text: String,
    preformatted: bool,
    pending_space: bool,
}

impl PageText {
    fn push(&mut self, raw: &str) {
        let mut rest = raw;
        while let Some(character) = rest.chars().next() {
            let (decoded, length) =
                decode_reference(rest).unwrap_or((character, character.len_utf8()));
            rest = &rest[length..];
            // Zero-width spaces only mark where a signature may wrap.
            if decoded == '\u{200B}' {
                continue;
            }
            if self.preformatted {
                if decoded != '\r' {
                    self.text.push(decoded);
                }
            } else if decoded.is_whitespace() {
                self.space();
            } else {
                if self.pending_space && !self.text.is_empty() && !self.text.ends_with('\n') {
                    self.text.push(' ');
                }
                self.pending_space = false;
                self.text.push(decoded);
            }
        }
    }

    fn space(&mut self) {
        self.pending_space = true;
    }

    fn end_line(&mut self) {
        self.pending_space = false;
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
    }

    fn finish(mut self) -> String {
        self.text.truncate(self.text.trim_end().len());
        self.text
    }
}

/// The character of the reference at the start of `text` and the length of the reference.
fn decode_reference(text: &str) -> Option<(char, usize)> {
    let reference = text.strip_prefix('&')?;
    let length = reference
        .bytes()
        .take(MAX_REFERENCE_LENGTH + 1)
        .position(|byte| byte == b';')?;
    let name = &reference[..length];
    let character = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hexadecimal) => u32::from_str_radix(hexadecimal, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code).filter(|character| *character != '\0')?
        }
    };
    Some((character, length + 2))
}

#[cfg(test)]
#[path = "../../tests/unit/javadoc_jar.rs"]
mod tests;
