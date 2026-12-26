//! Shared credential redaction for Maven output, structured diagnostics and MCP errors.
//!
//! Every pattern matches the original UTF-8 text through `regex`, so replacement ranges are
//! always character boundaries and arbitrary Unicode input cannot panic. The key and flag
//! forms are applied until nothing is left to replace, so redacting already redacted text is a
//! no-op that counts nothing.
//!
//! The module also replaces local paths with placeholders, only at path-component boundaries.

use regex::{Captures, Regex};
use std::{collections::BTreeMap, path::Component, path::Path, sync::LazyLock};

pub const REDACTED: &str = "<redacted>";
pub const CREDENTIALS: &str = "<credentials>";

/// Name fragments of secret-carrying keys, compared after removing separators and case.
const SENSITIVE_NAME_PARTS: [&str; 10] = [
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "credential",
    "apikey",
    "accesskey",
    "privatekey",
    "authorization",
];

const SENSITIVE_KEY: &str = r"[\w.-]*(?:password|passwd|passphrase|secret|token|credentials?|api[_-]?key|access[_-]?key|private[_-]?key)[\w.-]*";

// A quoted value. A quoted part that follows it without a delimiter, as in `"a""b"` or
// `"a"token="b"`, belongs to it, as a shell would read it. Such a part starts with neither
// whitespace nor a delimiter, which tells it apart from an enclosing quote that closes.
const QUOTED_VALUE: &str = concat!(
    r#"(?:"(?:[^"\\\r\n]|\\.)*"?|'(?:[^'\\\r\n]|\\.)*'?)"#,
    r#"(?:[^\s,;.:&|/?)\]}\\<>"'`]*"#,
    r#"(?:"(?:[^\s,;.:&|/?)\]}\\<>"'`](?:[^"\\\r\n]|\\.)*)?""#,
    r#"|'(?:[^\s,;.:&|/?)\]}\\<>"'`](?:[^'\\\r\n]|\\.)*)?'))*"#,
);
// Characters that can follow a masked value without belonging to it, as in JSON or XML. A
// placeholder with any other text up to the next whitespace is redacted with that text.
const VALUE_DELIMITERS: &str = ",;.:&|/?)]}\\<>\"'`";
// A value of a space-separated command-line flag. A following short or long flag is not a value.
const FLAG_VALUE: &str = r#"<[^>\r\n]*>?\S*|[^\s"'<-]\S*|-[^\s-]\S+"#;
const PEM_LABEL: &str = r"[A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?";

// A complete private-key block.
static PEM_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?s)-----BEGIN {PEM_LABEL}-----.*?-----END {PEM_LABEL}-----"
    ))
    .expect("constant private key block expression")
});
// A block without its end marker, such as in output that was cut: the begin marker and the key
// lines that follow it, so that a message that only quotes the marker does not hide the rest
// of the text. Separate from the complete block, which keeps matching linear in the text.
static PEM_OPEN_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    // A line break, raw or escaped as in JSON, and an optional Maven log level.
    const LINE: &str = r"(?:\r?\n|(?:\\r)?\\n)[ \t]*(?:\[[A-Z]+\][ \t]+)?";
    // A line that starts like key material is hidden completely: part of it would otherwise
    // remain, such as the end of a value after a key whose name was taken for base64.
    const KEY_LINE: &str = r"(?:(?:Proc-Type|DEK-Info|Version|Comment):[^\r\n\\]*|[A-Za-z0-9+/=]{16,}[^\r\n\\]*|[A-Za-z0-9+/=]+\z)";
    Regex::new(&format!(
        r"-----BEGIN {PEM_LABEL}-----(?:(?:{LINE})+{KEY_LINE})*"
    ))
    .expect("constant open private key block expression")
});
static PEM_BEGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("-----BEGIN {PEM_LABEL}-----")).expect("constant begin marker expression")
});
static PEM_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("-----END {PEM_LABEL}-----")).expect("constant end marker expression")
});
// The value of a sensitive XML element whose opening tag was cut off the start of the text.
static CUT_XML_ELEMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\A[^<]*[^<\s][^<]*</({SENSITIVE_KEY})>"))
        .expect("constant cut XML element expression")
});
// `--password value`, `--client-secret value`, `-token value` and the other sensitive flags.
static SECRET_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)((?:^|[\s"'\[(])--?[\w.-]*(?:password|passwd|passphrase|secret|token|credentials?|api[_-]?key|access[_-]?key|private[_-]?key)[ \t]+)({QUOTED_VALUE}|{FLAG_VALUE})"#
    ))
    .expect("constant sensitive flag expression")
});
// `-p value` is a password only after a password flag on the same line: `-p` alone is common.
static PASSWORD_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|[\s"'\[(])--?[\w.-]*(?i:password|passwd|passphrase)"#)
        .expect("constant password flag expression")
});
static SHORT_PASSWORD_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r#"([ \t]-p[ \t]+)({QUOTED_VALUE}|{FLAG_VALUE})"#))
        .expect("constant short password flag expression")
});
// The path, and for some services the query, of an incoming webhook URL is its credential.
static WEBHOOK_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(https://(?:hooks\.slack\.com/(?:services|workflows|triggers)/|(?:[\w-]+\.)?discord(?:app)?\.com/api/webhooks/|[\w-]+\.webhook\.office\.com/webhookb2/|outlook\.office(?:365)?\.com/webhook/))[^\s"'<>]+"#)
        .expect("constant webhook URL expression")
});
// The end of an ANSI color sequence, an attached short option or the `@` of an argument file,
// after which a path starts.
static PATH_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:\x1b\[[0-9;]*m|(?:^|[\s"'=])(?:-[A-Za-z]|@))$"#)
        .expect("constant path prefix expression")
});

// The complete header value is sensitive: the scheme (`Bearer`, `Basic`, `Digest`, ...) and
// every credential parameter through the end of the line, including quoted ones.
static AUTHORIZATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b((?:proxy-)?authorization["']?[ \t]*[:=][ \t]*["']?)[^\s<][^\r\n]*"#)
        .expect("constant authorization expression")
});
static XML_ELEMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)<({SENSITIVE_KEY})>[^<]+</"))
        .expect("constant sensitive XML element expression")
});
// `key=value`, `key = value`, `key: value` and quoted `"key":"value"`. A colon directly
// followed by an unquoted word is not a separator, so `PasswordTest.checks:42` stays intact.
// Quoted values honour backslash escapes; unquoted values run through the next whitespace,
// because punctuation such as `;`, `,` or `&` can be part of the secret. After a colon without
// a space, only a quoted value or a placeholder with attached text is a value.
static KEY_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    const VALUE: &str = r"<[^>\r\n]*>?\S*|\S+";
    Regex::new(&format!(
        r#"(?i)({SENSITIVE_KEY}["']?(?:[ \t]*=[ \t]*|[ \t]*:[ \t]+))({QUOTED_VALUE}|{VALUE})|({SENSITIVE_KEY}["']?[ \t]*:)({QUOTED_VALUE}|<redacted>[^\s,;.:&|/?)\]}}\\<>"'`]+)"#
    ))
    .expect("constant sensitive key-value expression")
});
static URL_CREDENTIALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/?#'"<>]+@"#)
        .expect("constant URL credentials expression")
});
/// Self-identifying token formats that are secret wherever they appear: GitHub, `sk-`,
/// Stripe, npm, AWS access key, JWT, Slack, Google API key and GitLab.
pub(crate) static KNOWN_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    // The second group can end in `-`, after which no word boundary follows.
    Regex::new(r"\b(?:(?:gh[pousr]_[A-Za-z0-9_]+|github_pat_[A-Za-z0-9_]+|sk-[A-Za-z0-9_-]{8,}|sk_(?:live|test)_[A-Za-z0-9]{8,}|npm_[A-Za-z0-9]{20,}|AKIA[A-Z0-9]{16}|eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)\b|xox[abprs]-[A-Za-z0-9-]{8,}|AIza[A-Za-z0-9_-]{35,}|glpat-[A-Za-z0-9_-]{16,}(?:\.[A-Za-z0-9_-]+)*)")
        .expect("constant token expression")
});

/// Redacts credential values in free text and returns the number of actual replacements.
pub fn redact_sensitive_values(text: &str) -> (String, usize) {
    let mut count = 0;
    // Before the header, key and flag forms, which would take the begin marker or only the
    // first word of a block and leave the key lines.
    let mut text = text.to_owned();
    for block in [&PEM_BLOCK, &PEM_OPEN_BLOCK] {
        text = block
            .replace_all(&text, |_: &Captures| {
                count += 1;
                REDACTED
            })
            .into_owned();
    }
    let text = AUTHORIZATION.replace_all(&text, |captures: &Captures| {
        // An opening quote and the placeholder are what an earlier pass left of a quoted value.
        if captures[0][captures[1].len()..].strip_prefix(['"', '\'']) == Some(REDACTED) {
            return captures[0].to_owned();
        }
        count += 1;
        format!("{}{REDACTED}", &captures[1])
    });
    let text = XML_ELEMENT.replace_all(&text, |captures: &Captures| {
        // `://<credentials>@` is what an earlier pass left of URL user information, not an
        // opening tag.
        let start = captures.get_match().start();
        let after_name = captures[0].strip_prefix(CREDENTIALS);
        if after_name.is_some_and(|rest| rest.starts_with('@')) && text[..start].ends_with("://") {
            return captures[0].to_owned();
        }
        count += 1;
        format!("<{}>{REDACTED}</", &captures[1])
    });
    let text = redact_keyed_values(&text, &mut count);
    let text = WEBHOOK_URL.replace_all(&text, |captures: &Captures| {
        count += 1;
        format!("{}{REDACTED}", &captures[1])
    });
    let text = URL_CREDENTIALS.replace_all(&text, |captures: &Captures| {
        count += 1;
        format!("{}{CREDENTIALS}@", &captures[1])
    });
    let text = KNOWN_TOKEN.replace_all(&text, |_: &Captures| {
        count += 1;
        REDACTED
    });
    // A placeholder can be left with text attached to it, such as after `"a"b` or a token
    // behind `password:`. Another redaction would take both for a value, so they are redacted
    // now, as part of a replacement that is already counted.
    let mut text = text.into_owned();
    let mut attached = count;
    while attached > 0 {
        attached = 0;
        text = redact_keyed_values(&text, &mut attached);
    }
    (text, count)
}

/// Redacts the values of sensitive keys and command-line flags.
fn redact_keyed_values(text: &str, count: &mut usize) -> String {
    let text = KEY_VALUE.replace_all(text, |captures: &Captures| {
        let (key, value) = match (captures.get(1), captures.get(2)) {
            (Some(key), Some(value)) => (key, value.as_str()),
            _ => (captures.get(3).expect("key group"), &captures[4]),
        };
        let before = &text[..key.start()];
        masked(captures, key.as_str(), value, before, count)
    });
    // After the key forms, so that a flag cannot take the key of a following value.
    let text = SECRET_FLAG.replace_all(&text, |captures: &Captures| {
        let value = captures.get(2).expect("value group");
        let before = &text[..value.start()];
        masked(captures, &captures[1], value.as_str(), before, count)
    });
    redact_short_password_flags(&text, count)
}

/// Redacts the value of every `-p` that follows a password flag on the same line.
fn redact_short_password_flags(text: &str, count: &mut usize) -> String {
    let mut output = String::with_capacity(text.len());
    for line in text.split_inclusive(['\r', '\n']) {
        let flag_end = PASSWORD_FLAG
            .find(line)
            .map_or(line.len(), |flag| flag.end());
        let (head, tail) = line.split_at(flag_end);
        output.push_str(head);
        output.push_str(
            &SHORT_PASSWORD_FLAG.replace_all(tail, |captures: &Captures| {
                let value = captures.get(2).expect("value group");
                let before = [head, &tail[..value.start()]].concat();
                masked(captures, &captures[1], value.as_str(), &before, count)
            }),
        );
    }
    output
}

/// The match with `value` replaced after `key`, keeping the brackets that close ones opened
/// in `before`; the unchanged match when no secret is left to replace.
fn masked(captures: &Captures, key: &str, value: &str, before: &str, count: &mut usize) -> String {
    let closing = closing_brackets(before, value);
    let secret = &value[..value.len() - closing.len()];
    let is_masked = secret.strip_prefix(REDACTED).is_some_and(|rest| {
        rest.chars()
            .all(|character| VALUE_DELIMITERS.contains(character))
    });
    if secret.is_empty() || is_masked {
        return captures[0].to_owned();
    }
    *count += 1;
    format!("{key}{REDACTED}{closing}")
}

/// Redacts what a cut at the start of `text` left of a secret that spans lines: a private-key
/// block or a sensitive XML element whose beginning is missing. Only for truncated output,
/// which is redacted with [`redact_sensitive_values`] afterwards.
pub(crate) fn redact_cut_start(text: &str) -> (String, usize) {
    let mut count = 0;
    let mut text = text.to_owned();
    if let Some(end) = PEM_END.find(&text)
        && !PEM_BEGIN.is_match(&text[..end.start()])
    {
        text.replace_range(..end.end(), REDACTED);
        count += 1;
    }
    let text = CUT_XML_ELEMENT.replace(&text, |captures: &Captures| {
        count += 1;
        format!("{REDACTED}</{}>", &captures[1])
    });
    (text.into_owned(), count)
}

/// Replaces `path` with `placeholder` where it stands as whole path components, so that
/// `/home/u` changes neither `/home/user2` nor `/mnt/home/u`; returns the replacements.
pub(crate) fn replace_path(output: &mut String, path: &str, placeholder: &str) -> usize {
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return 0;
    }
    let mut replaced = String::new();
    let mut copied = 0;
    let mut count = 0;
    for (start, _) in output.match_indices(path) {
        let end = start + path.len();
        if !starts_path(&output[..start]) || !ends_component(&output[end..]) {
            continue;
        }
        replaced.push_str(&output[copied..start]);
        replaced.push_str(placeholder);
        copied = end;
        count += 1;
    }
    if count > 0 {
        replaced.push_str(&output[copied..]);
        *output = replaced;
    }
    count
}

/// Replaces the home directory with `<HOME>`. A home with fewer than two components, such as
/// `/`, names too little to be replaced without corrupting unrelated paths.
pub(crate) fn replace_home_path(output: &mut String, home: &str) -> usize {
    let components = Path::new(home)
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    if components < 2 {
        return 0;
    }
    replace_path(output, home, "<HOME>")
}

fn is_component_character(character: char) -> bool {
    character.is_alphanumeric() || "_-~+@%$".contains(character)
}

fn starts_path(before: &str) -> bool {
    before
        .chars()
        .next_back()
        .is_none_or(|last| last != '.' && !is_component_character(last))
        || PATH_PREFIX.is_match(before)
}

/// Whether the last component of a path ends before `after`: at `/`, at the `!/` of an archive
/// URL, at a delimiter or at the end of the text. Dots before a delimiter or the end of the text
/// end a sentence. Any other character belongs to the name of another file or directory.
fn ends_component(after: &str) -> bool {
    after.starts_with('/')
        || after.starts_with("!/")
        || after
            .trim_start_matches('.')
            .chars()
            .next()
            .is_none_or(is_path_delimiter)
}

/// Whitespace, quotes, list separators, closing brackets, XML tags, escape sequences (`\n` in
/// quoted text) and ANSI color sequences.
fn is_path_delimiter(character: char) -> bool {
    character.is_whitespace() || "\"'`:;,)]}<>\\\u{1b}".contains(character)
}

/// The trailing `)`, `]` and `}` of an unquoted value that close brackets opened earlier on
/// the same line, such as in `fails[password=value]`. They are kept instead of redacted.
fn closing_brackets<'a>(before: &str, value: &'a str) -> &'a str {
    if value.starts_with(['"', '\'']) {
        return "";
    }
    let line = before.rsplit(['\r', '\n']).next().unwrap_or_default();
    let mut open = [('(', ')'), ('[', ']'), ('{', '}')].map(|(opener, closer)| {
        let depth = |text: &str, bracket| text.matches(bracket).count();
        let unclosed = depth(line, opener).saturating_sub(depth(line, closer));
        (closer, unclosed)
    });
    let mut kept = value.len();
    while let Some(last) = value[..kept].chars().next_back() {
        let Some((_, unclosed)) = open
            .iter_mut()
            .find(|(closer, unclosed)| *closer == last && *unclosed > 0)
        else {
            break;
        };
        *unclosed -= 1;
        kept -= last.len_utf8();
    }
    &value[kept..]
}

/// Whether a property, header or option name normally carries a secret value.
pub fn is_sensitive_name(name: &str) -> bool {
    let normalized = name
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    SENSITIVE_NAME_PARTS
        .iter()
        .any(|part| normalized.contains(part))
}

/// Masks the values of secret-carrying properties and redacts embedded credentials, such as
/// URL user information, in every other value. Names and non-sensitive text stay unchanged.
pub fn redact_properties(properties: BTreeMap<String, String>) -> BTreeMap<String, String> {
    properties
        .into_iter()
        .map(|(name, value)| {
            let value = if value.is_empty() {
                value
            } else if is_sensitive_name(&name) {
                REDACTED.to_owned()
            } else {
                redact_sensitive_values(&value).0
            };
            (name, value)
        })
        .collect()
}

#[cfg(test)]
#[path = "../tests/unit/redaction.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/redaction_properties.rs"]
mod property_tests;
