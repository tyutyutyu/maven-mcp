use std::collections::BTreeMap;

use proptest::{prelude::*, sample::select};

use super::*;
use crate::property_config::config;

/// Pieces of which the redaction patterns are made.
const FRAGMENTS: &[&str] = &[
    "password",
    "Passphrase",
    "token",
    "secret",
    "credentials",
    "api_key",
    "authorization",
    "proxy-",
    "Bearer ",
    "=",
    ":",
    " ",
    "\t",
    "\n",
    "\r\n",
    "\\n",
    "\"",
    "'",
    "\\",
    "<",
    ">",
    "</",
    "-",
    "--",
    " -p ",
    "://",
    "https://",
    "hooks.slack.com/services/",
    "@",
    "/",
    ".",
    "!/",
    "[",
    "]",
    "(",
    ")",
    "{",
    "}",
    "-----BEGIN ",
    "-----END ",
    "PRIVATE KEY-----",
    "ghp_",
    "sk-",
    "glpat-",
    "eyJ",
    "AKIA",
    "[INFO] ",
    "Comment:",
    "<redacted>",
    "<credentials>",
    "\u{1b}[31m",
    "a",
    "Ab1+",
    "abcdefgh01234567",
    "é",
    "\u{10400}",
];

fn text_soup() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        8 => select(FRAGMENTS).prop_map(str::to_owned),
        1 => any::<char>().prop_map(String::from),
    ];
    prop::collection::vec(piece, 0..48).prop_map(|pieces| pieces.concat())
}

/// Arbitrary Unicode, or a soup that reaches the patterns.
fn any_text() -> impl Strategy<Value = String> {
    prop_oneof![1 => any::<String>(), 3 => text_soup()]
}

/// A place that carries a secret; `{s}` is the secret.
const CONTEXTS: &[&str] = &[
    "password={s}",
    "password = {s}",
    "client_secret: {s}",
    "\"token\": \"{s}\"",
    "'apiKey':'{s}'",
    "-Dgpg.passphrase={s}",
    "mvn --password {s} deploy",
    "--client-secret \"{s}\"",
    "login --password-stdin -p {s}",
    "Authorization: Bearer {s}",
    "proxy-authorization=Basic {s}",
    "<password>{s}</password>",
    "<privateKey>{s}</privateKey>",
    "https://user:{s}@repo.example.invalid/maven2",
    "https://hooks.slack.com/services/T000/{s}",
    "password=<redacted>;{s}",
    "token: <redacted>,{s}",
    "-Dsecret=<redacted>&{s}",
    "mvn --password <redacted>;{s} deploy",
    "login --password-stdin -p <redacted>,{s}",
];

/// Two assignments without anything between them; `{a}` and `{b}` are the secrets.
const ADJACENT: &[&str] = &[
    r#"password="{a}"token="{b}""#,
    "password='{a}'token='{b}'",
    r#"-Dpassword="{a}"-Dtoken="{b}""#,
    r#"password="{a}"token: {b}"#,
    r#"password:"{a}"token: "{b}""#,
    r#"password="{a}","token": "{b}""#,
];

/// Private-key blocks, complete and cut off before the end marker; `{s}` is the base64 body.
const KEY_BLOCKS: &[&str] = &[
    "-----BEGIN RSA PRIVATE KEY-----\n{s}\n-----END RSA PRIVATE KEY-----",
    "-----BEGIN OPENSSH PRIVATE KEY-----\n{s}",
    "[INFO] -----BEGIN PGP PRIVATE KEY BLOCK-----\n[INFO] {s}",
    "{\"key\": \"-----BEGIN PRIVATE KEY-----\\n{s}\\n-----END PRIVATE KEY-----\\n\"}",
];

/// Token formats that are secret without a key; `{s}` is the variable part.
const TOKENS: &[&str] = &[
    "ghp_{s}",
    "github_pat_{s}",
    "sk-{s}",
    "sk_live_{s}",
    "npm_{s}0123456789",
    "glpat-{s}",
    "xoxb-{s}",
    "eyJ{s}.payload.signature",
];

/// Two random halves that no generated noise contains by chance.
fn secret_halves() -> impl Strategy<Value = (String, String)> {
    ("Zq[0-9A-Za-z]{14}", "Qz[0-9A-Za-z]{14}")
}

/// Text on its own lines before and after `middle`.
fn surrounded(before: &str, middle: &str, after: &str) -> String {
    format!("{before}\n\n{middle}\n\n{after}")
}

fn assert_gone(output: &str, (first, second): &(String, String)) -> Result<(), TestCaseError> {
    prop_assert!(
        !output.contains(first.as_str()) && !output.contains(second.as_str()),
        "{output:?}"
    );
    Ok(())
}

proptest! {
    #![proptest_config(config(256))]

    #[test]
    fn no_input_panics(text in any_text(), other in any_text()) {
        let _ = redact_sensitive_values(&text);
        let _ = redact_cut_start(&text);
        let _ = is_sensitive_name(&text);
        let _ = redact_properties(BTreeMap::from([(other.clone(), text.clone())]));
        let mut output = text.clone();
        replace_path(&mut output, &other, "<PROJECT>");
        replace_home_path(&mut output, &format!("/home/{other}"));
    }

    #[test]
    fn redacting_redacted_text_changes_and_counts_nothing(text in any_text()) {
        let (once, _) = redact_sensitive_values(&text);
        let (twice, count) = redact_sensitive_values(&once);
        prop_assert_eq!(&twice, &once, "{:?}", text);
        prop_assert_eq!(count, 0, "{:?}", text);
    }

    #[test]
    fn a_planted_secret_never_survives(
        secret in secret_halves(),
        punctuation in select(&["", "!", "%", "&", "*", "+", ",", ";", "=", "^", "|", "~"][..]),
        context in select(CONTEXTS),
        before in any_text(),
        after in any_text(),
    ) {
        let value = format!("{}{punctuation}{}", secret.0, secret.1);
        let text = surrounded(&before, &context.replace("{s}", &value), &after);
        let (output, count) = redact_sensitive_values(&text);
        prop_assert!(count >= 1);
        assert_gone(&output, &secret)?;
    }

    #[test]
    fn adjacent_planted_secrets_never_survive(
        first in secret_halves(),
        second in secret_halves(),
        context in select(ADJACENT),
        before in any_text(),
        after in any_text(),
    ) {
        let values = [&first, &second].map(|secret| format!("{}{}", secret.0, secret.1));
        let line = context.replace("{a}", &values[0]).replace("{b}", &values[1]);
        let (output, count) = redact_sensitive_values(&surrounded(&before, &line, &after));
        prop_assert!(count >= 1);
        assert_gone(&output, &first)?;
        assert_gone(&output, &second)?;
        prop_assert_eq!(redact_sensitive_values(&output), (output.clone(), 0));
    }

    #[test]
    fn a_planted_private_key_never_survives(
        secret in secret_halves(),
        separator in select(&["", "+", "/", "\n"][..]),
        block in select(KEY_BLOCKS),
        before in any_text(),
        after in any_text(),
    ) {
        let body = format!("{}{separator}{}", secret.0, secret.1);
        let text = surrounded(&before, &block.replace("{s}", &body), &after);
        let (output, count) = redact_sensitive_values(&text);
        prop_assert!(count >= 1);
        assert_gone(&output, &secret)?;
    }

    #[test]
    fn a_planted_token_never_survives(
        secret in secret_halves(),
        token in select(TOKENS),
        before in any_text(),
        after in any_text(),
    ) {
        let token = token.replace("{s}", &format!("{}{}", secret.0, secret.1));
        let text = surrounded(&before, &format!("using {token} now"), &after);
        let (output, count) = redact_sensitive_values(&text);
        prop_assert!(count >= 1);
        assert_gone(&output, &secret)?;
    }

    /// Truncated output: the start of a block or an element that spans lines is missing.
    #[test]
    fn a_secret_whose_beginning_was_cut_off_never_survives(
        secret in secret_halves(),
        context in select(&[
            "{a}\n{b}\n-----END PRIVATE KEY-----",
            "{a}\n{b}</password>",
        ][..]),
        after in any_text(),
    ) {
        let cut = context.replace("{a}", &secret.0).replace("{b}", &secret.1);
        let (output, count) = redact_cut_start(&format!("{cut}\n\n{after}"));
        prop_assert_eq!(count, 1);
        assert_gone(&redact_sensitive_values(&output).0, &secret)?;
    }

    #[test]
    fn a_property_with_a_sensitive_name_loses_its_value(
        secret in secret_halves(),
        name in select(&["password", "server.client-secret", "API_KEY", "gpg.passphrase"][..]),
        value in any_text(),
    ) {
        let value = format!("{}{value}{}", secret.0, secret.1);
        let redacted = redact_properties(BTreeMap::from([(name.to_owned(), value)]));
        prop_assert_eq!(redacted[name].as_str(), REDACTED);
    }
}
