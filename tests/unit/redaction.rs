use std::collections::BTreeMap;

use super::*;

const MARKER: &str = "synthetic-review-value";

fn redacted(text: &str) -> (String, usize) {
    let (output, count) = redact_sensitive_values(text);
    assert!(!output.contains(MARKER), "{output}");
    (output, count)
}

#[test]
fn removes_the_complete_authorization_value_with_scheme_and_whitespace_variants() {
    for input in [
        "Authorization: Bearer synthetic-review-value",
        "authorization:Bearer synthetic-review-value",
        "AUTHORIZATION =  basic synthetic-review-value trailing",
        "Proxy-Authorization:\tBasic synthetic-review-value",
        r#"{"Authorization": "Bearer synthetic-review-value"}"#,
        "Authorization: Digest username=\"u\", response=synthetic-review-value",
    ] {
        let (output, count) = redacted(input);
        assert!(count >= 1, "{input} -> {output}");
        assert!(output.contains("<redacted>"), "{output}");
        assert!(!output.to_lowercase().contains("bearer"), "{output}");
        assert!(!output.to_lowercase().contains("basic"), "{output}");
    }
    assert_eq!(
        redacted("Authorization: Bearer synthetic-review-value\nnext line"),
        ("Authorization: <redacted>\nnext line".to_owned(), 1)
    );
}

#[test]
fn redacts_key_values_urls_xml_elements_and_known_tokens() {
    let cases = [
        ("password=synthetic-review-value", "password=<redacted>"),
        (
            "-Dgpg.passphrase=synthetic-review-value -X",
            "-Dgpg.passphrase=<redacted> -X",
        ),
        (
            "Invalid TOKEN: synthetic-review-value",
            "Invalid TOKEN: <redacted>",
        ),
        (
            "client_secret = 'synthetic-review-value'",
            "client_secret = <redacted>",
        ),
        (
            r#"{"password":"synthetic review value"}"#,
            r#"{"password":<redacted>}"#,
        ),
        (
            r#"{"apiKey": "synthetic-review-value"}"#,
            r#"{"apiKey": <redacted>}"#,
        ),
        (
            "expected secret: <synthetic-review-value> but",
            "expected secret: <redacted> but",
        ),
        (
            "<db.password>synthetic-review-value</db.password>",
            "<db.password><redacted></db.password>",
        ),
        (
            "https://user:synthetic-review-value@repo.example/x",
            "https://<credentials>@repo.example/x",
        ),
        (
            "https://user:p@ss-synthetic-review-value@repo.example",
            "https://<credentials>@repo.example",
        ),
        ("use ghp_syntheticreviewvalue now", "use <redacted> now"),
    ];
    for (input, expected) in cases {
        let (output, count) = redact_sensitive_values(input);
        assert_eq!(output, expected, "{input}");
        assert_eq!(count, 1, "{input}");
    }
}

#[test]
fn unquoted_values_with_punctuation_are_redacted_through_the_next_whitespace() {
    let cases = [
        (
            "-Dpassword=;synthetic-review-value -X",
            "-Dpassword=<redacted> -X",
        ),
        (
            "password=[REDACTED];synthetic-review-value",
            "password=<redacted>",
        ),
        (
            "token=a,synthetic-review-value next",
            "token=<redacted> next",
        ),
        ("secret=a&synthetic-review-value", "secret=<redacted>"),
        ("token=a)synthetic-review-value", "token=<redacted>"),
        (
            "fails[password=a;synthetic-review-value]",
            "fails[password=<redacted>]",
        ),
        (
            "Config{secret=a}synthetic-review-value} next",
            "Config{secret=<redacted>} next",
        ),
        ("(token=<a>;synthetic-review-value)", "(token=<redacted>)"),
    ];
    for (input, expected) in cases {
        let (output, count) = redacted(input);
        assert_eq!(output, expected, "{input}");
        assert_eq!(count, 1, "{input}");
        assert_eq!(redact_sensitive_values(&output), (output.clone(), 0));
    }
    assert_eq!(
        redact_sensitive_values("(password=)"),
        ("(password=)".to_owned(), 0)
    );
}

#[test]
fn quoted_values_with_escaped_quotes_and_backslashes_are_redacted_completely() {
    let cases = [
        (
            r#"{"password":"prefix\"synthetic-review-value"}"#,
            r#"{"password":<redacted>}"#,
        ),
        (
            r#"{"token": "a\\\"synthetic-review-value", "user": "u"}"#,
            r#"{"token": <redacted>, "user": "u"}"#,
        ),
        (
            r"secret='a\'synthetic-review-value' next",
            "secret=<redacted> next",
        ),
        (
            r#"password = "a\\" synthetic"#,
            "password = <redacted> synthetic",
        ),
    ];
    for (input, expected) in cases {
        let (output, count) = redact_sensitive_values(input);
        assert!(!output.contains(MARKER), "{output}");
        assert_eq!(output, expected, "{input}");
        assert_eq!(count, 1, "{input}");
    }
}

#[test]
fn unicode_input_never_panics_and_keeps_surrounding_text() {
    for input in [
        "İİİ password=synthetic-review-value ő",
        "ﬀ Authorization: Bearer synthetic-review-value",
        "ǅ TOKEN=ﬀsynthetic-review-value",
        "κ https://ü:synthetic-review-value@例え.jp/",
        "password=",
        "Authorization:",
        "İ",
    ] {
        redacted(input);
    }
    assert_eq!(
        redact_sensitive_values("İ password=é ő"),
        ("İ password=<redacted> ő".to_owned(), 1)
    );
}

#[test]
fn counts_only_actual_replacements_and_is_idempotent() {
    let input = "token=synthetic-review-value Authorization: Basic synthetic-review-value";
    let (once, count) = redacted(input);
    assert_eq!(count, 2, "{once}");
    let (twice, second_count) = redact_sensitive_values(&once);
    assert_eq!(twice, once);
    assert_eq!(second_count, 0);
    assert_eq!(redact_sensitive_values("nothing to hide").1, 0);
}

#[test]
fn keeps_diagnostics_that_only_mention_sensitive_words() {
    for input in [
        "[ERROR]   PasswordEncoderTest.encodes:42 expected: <1> but was: <2>",
        "java.lang.IllegalStateException: token expired",
        "Tests run: 3, Failures: 1, Errors: 0, Skipped: 0",
        "Downloading from central: https://repo.maven.apache.org/maven2/x.pom",
    ] {
        assert_eq!(redact_sensitive_values(input), (input.to_owned(), 0));
    }
}

#[test]
fn masks_sensitive_property_values_without_touching_other_properties() {
    let properties = BTreeMap::from([
        ("db.password".to_owned(), MARKER.to_owned()),
        ("gpg_PassPhrase".to_owned(), MARKER.to_owned()),
        ("sonar.login.token".to_owned(), MARKER.to_owned()),
        ("empty.secret".to_owned(), String::new()),
        (
            "repository.url".to_owned(),
            format!("https://deploy:{MARKER}@repo.example/releases"),
        ),
        ("java.version".to_owned(), "21".to_owned()),
        (
            "project.build.sourceEncoding".to_owned(),
            "UTF-8".to_owned(),
        ),
    ]);
    let redacted = redact_properties(properties);
    assert_eq!(redacted["db.password"], REDACTED);
    assert_eq!(redacted["gpg_PassPhrase"], REDACTED);
    assert_eq!(redacted["sonar.login.token"], REDACTED);
    assert_eq!(redacted["empty.secret"], "");
    assert_eq!(
        redacted["repository.url"],
        "https://<credentials>@repo.example/releases"
    );
    assert_eq!(redacted["java.version"], "21");
    assert_eq!(redacted["project.build.sourceEncoding"], "UTF-8");
    assert!(is_sensitive_name("X-API-Key"));
    assert!(!is_sensitive_name("maven.compiler.release"));
}

/// Synthetic values in the listed token formats, assembled so that no literal looks real.
fn planted_tokens() -> Vec<String> {
    let body = "0123456789abcdefghijklmnopqrstuvwxyz";
    let mut tokens = vec![
        format!("sk_live_{body}"),
        format!("sk_test_{body}"),
        format!("AIza{body}"),
        format!("AIza{body}-"),
        format!("npm_{body}"),
        format!("glpat-{body}"),
        format!("glpat-{body}-"),
        format!("glpat-{body}.01.abc"),
    ];
    tokens.extend(
        "abprs"
            .chars()
            .map(|kind| format!("xox{kind}-12345-{body}")),
    );
    tokens
}

fn pem(label: &str) -> String {
    format!(
        "-----BEGIN {label}-----\nProc-Type: 4,ENCRYPTED\n\n{MARKER}{MARKER}\n{MARKER}\n-----END {label}-----"
    )
}

/// Every secret form as `(text, secret)`; the secret must not survive redaction.
fn planted_lines() -> Vec<(String, String)> {
    let mut lines = Vec::new();
    for token in planted_tokens() {
        lines.push((format!("use {token} now"), token));
    }
    for label in [
        "PRIVATE KEY",
        "RSA PRIVATE KEY",
        "EC PRIVATE KEY",
        "OPENSSH PRIVATE KEY",
        "ENCRYPTED PRIVATE KEY",
        "PGP PRIVATE KEY BLOCK",
    ] {
        lines.push((pem(label), MARKER.to_owned()));
    }
    for header in [
        "Authorization: ",
        "Authorization: \"",
        "Proxy-Authorization: Bearer ",
    ] {
        lines.push((format!("{header}{}", pem("PRIVATE KEY")), MARKER.to_owned()));
    }
    for flag in [
        "--password ",
        "--token ",
        "--secret  ",
        "--client-secret\t",
        "--api-key ",
        "-storepass-password ",
        "--password \"two words ",
        "--password '",
        "--password -p ",
        "--password-stdin -u ci -p ",
        "--password=x -p ",
        "--credential ",
        "--credentials ",
        "--password-stdin -p first -p ",
        "--password-stdin -p first -u ci -p '",
    ] {
        lines.push((format!("run {flag}{MARKER} now"), MARKER.to_owned()));
    }
    for url in [
        "https://hooks.slack.com/services/T000/B000/",
        "https://discord.com/api/webhooks/1234/",
        "https://example.webhook.office.com/webhookb2/abc@def/IncomingWebhook/",
    ] {
        lines.push((format!("POST {url}{MARKER} failed"), MARKER.to_owned()));
    }
    lines
}

#[test]
fn planted_secrets_never_survive_and_redaction_is_idempotent() {
    let lines = planted_lines();
    let together = lines
        .iter()
        .map(|(line, _)| format!("[INFO] {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (output, _) = redact_sensitive_values(&together);
    for (input, secret) in &lines {
        assert!(!output.contains(secret.as_str()), "{input} -> {output}");
        for text in [input.clone(), format!("[ERROR] ({input})\nnext line")] {
            let (once, count) = redact_sensitive_values(&text);
            assert!(!once.contains(secret.as_str()), "{text} -> {once}");
            assert!(count >= 1, "{text}");
            assert_eq!(redact_sensitive_values(&once), (once.clone(), 0), "{text}");
        }
    }
    assert_eq!(redact_sensitive_values(&output), (output.clone(), 0));
}

#[test]
fn private_key_blocks_are_replaced_whole() {
    let key = pem("RSA PRIVATE KEY");
    for (input, expected) in [
        (format!("before\n{key}\nafter"), "before\n<redacted>\nafter"),
        (format!("private_key: {key}"), "private_key: <redacted>"),
        (
            format!("-----BEGIN PRIVATE KEY-----\\n{MARKER}\\n-----END PRIVATE KEY----- x"),
            "<redacted> x",
        ),
        // Output that was cut before the end marker.
        (
            "-----BEGIN PRIVATE KEY-----\nsyntheticreviewline\n[INFO] syntheticreviewline\nsyn"
                .to_owned(),
            "<redacted>",
        ),
        // A message that only quotes the marker does not hide the lines after it.
        (
            "no -----BEGIN PRIVATE KEY----- found\n[INFO] BUILD FAILURE".to_owned(),
            "no <redacted> found\n[INFO] BUILD FAILURE",
        ),
    ] {
        assert_eq!(
            redact_sensitive_values(&input),
            (expected.to_owned(), 1),
            "{input}"
        );
    }
    let certificate = "-----BEGIN CERTIFICATE-----\nMIIsynthetic\n-----END CERTIFICATE-----";
    assert_eq!(redact_sensitive_values(certificate).1, 0);
}

#[test]
fn a_private_key_in_an_authorization_header_leaves_no_key_lines() {
    let line = "syntheticreviewline";
    for input in [
        format!("Authorization: {}", pem("PRIVATE KEY")),
        format!("Authorization: -----BEGIN PRIVATE KEY-----\n{line}\n{line}"),
    ] {
        let (output, _) = redact_sensitive_values(&input);
        assert_eq!(output, "Authorization: <redacted>", "{input}");
        assert_eq!(redact_sensitive_values(&output), (output.clone(), 0));
    }
    let (output, _) = redacted("Authorization: \"Bearer synthetic-review-value\"");
    assert_eq!(output, "Authorization: \"<redacted>");
    assert_eq!(redact_sensitive_values(&output), (output.clone(), 0));
}

#[test]
fn every_short_password_flag_after_a_password_flag_is_redacted() {
    for (input, expected, count) in [
        (
            "--password-stdin -p first -p second\nmvn -p profile",
            "--password-stdin -p <redacted> -p <redacted>\nmvn -p profile",
            2,
        ),
        (
            "mvn -p profile --password-stdin (ci -p first) -p second",
            "mvn -p profile --password-stdin (ci -p <redacted>) -p <redacted>",
            2,
        ),
    ] {
        let output = redact_sensitive_values(input);
        assert_eq!(output, (expected.to_owned(), count), "{input}");
        assert_eq!(redact_sensitive_values(&output.0), (output.0.clone(), 0));
    }
}

#[test]
fn flags_without_a_secret_keep_their_values() {
    for input in [
        "mvn -p profile verify",
        "mvn -P release -pl core --password-file /run/key",
        "login --password --verbose",
        "- token expired",
        "see npm_config_registry and the xox- prefix",
    ] {
        assert_eq!(redact_sensitive_values(input), (input.to_owned(), 0));
    }
    assert_eq!(
        redact_sensitive_values("[--token synthetic-review-value] next").0,
        "[--token <redacted>] next"
    );
    let (output, _) = redacted("--token password: synthetic-review-value");
    assert_eq!(output, "--token <redacted> <redacted>");
}

#[test]
fn a_cut_start_hides_the_rest_of_a_multi_line_secret() {
    for (input, expected) in [
        (
            format!("{MARKER}\n-----END PRIVATE KEY-----\nrest"),
            "<redacted>\nrest",
        ),
        (
            format!("{MARKER}\n</db.password>\nrest"),
            "<redacted></db.password>\nrest",
        ),
    ] {
        let (output, count) = redact_cut_start(&input);
        assert_eq!((output.as_str(), count), (expected, 1), "{input}");
        assert_eq!(redact_cut_start(&output), (output.clone(), 0));
    }
    for input in [
        "rest </name>".to_owned(),
        format!("{}\nrest", pem("PRIVATE KEY")),
    ] {
        assert_eq!(redact_cut_start(&input), (input.clone(), 0));
    }
}

fn replaced(text: &str, home: &str) -> (String, usize) {
    let mut output = text.to_owned();
    let count = replace_home_path(&mut output, home);
    (output, count)
}

#[test]
fn a_home_with_fewer_than_two_components_leaves_output_intact() {
    let text = "/home/user2/a.java:1 file:///root/x and / alone";
    for home in ["", "/", "//", "/root", "/root/"] {
        assert_eq!(replaced(text, home), (text.to_owned(), 0), "{home:?}");
    }
}

#[test]
fn the_home_directory_is_replaced_only_at_path_component_boundaries() {
    for home in ["/home/u", "/home/u/"] {
        for unrelated in [
            "/home/user2/a",
            "/home/u-old",
            "/home/u.bak",
            "/home/u@corp",
            "/home/u./file",
            "/home/u../file",
            "/home/u#2/file",
            "/home/u!other/file",
            "/home/u(2)/file",
            "/home/u=old",
            "user@/home/u",
            "/mnt/home/u",
            "./home/u",
        ] {
            assert_eq!(
                replaced(unrelated, home),
                (unrelated.to_owned(), 0),
                "{home} {unrelated}"
            );
        }
        for (input, expected) in [
            ("/home/u", "<HOME>"),
            ("in /home/u.", "in <HOME>."),
            ("(/home/u.) [/home/u]; next", "(<HOME>.) [<HOME>]; next"),
            ("<dir>/home/u</dir>", "<dir><HOME></dir>"),
            ("\"/home/u\\n\"", "\"<HOME>\\n\""),
            ("javac @/home/u/args", "javac @<HOME>/args"),
            ("@/home/u/args '@/home/u'", "@<HOME>/args '@<HOME>'"),
            ("/home/u/.m2 /home/u:/home/u", "<HOME>/.m2 <HOME>:<HOME>"),
            ("-Dx=/home/u, '/home/u'", "-Dx=<HOME>, '<HOME>'"),
            ("-s/home/u/settings.xml", "-s<HOME>/settings.xml"),
            ("\u{1b}[1m/home/u\u{1b}[m", "\u{1b}[1m<HOME>\u{1b}[m"),
            ("jar:file:///home/u/a.jar!/", "jar:file://<HOME>/a.jar!/"),
        ] {
            assert_eq!(replaced(input, home).0, expected, "{home} {input}");
        }
    }
}

#[test]
fn a_second_pass_keeps_what_follows_a_masked_quoted_value() {
    for (input, expected) in [
        (
            r#"password: "synthetic-review-value", user: ci"#,
            "password: <redacted>, user: ci",
        ),
        (
            r#"--token "synthetic-review-value"; next"#,
            "--token <redacted>; next",
        ),
        (
            r#"<server password="synthetic-review-value"/>"#,
            "<server password=<redacted>/>",
        ),
        (
            r#"password="synthetic-review-value"suffix"#,
            "password=<redacted>",
        ),
        (
            "<url>https://synthetic-review-value@repo.example.invalid</url>",
            "<url>https://<credentials>@repo.example.invalid</url>",
        ),
    ] {
        let (output, count) = redacted(input);
        assert_eq!((output.as_str(), count), (expected, 1), "{input}");
        assert_eq!(redacted(&output), (output.clone(), 0), "{input}");
    }
}

#[test]
fn hides_the_whole_line_that_starts_like_key_material_after_a_begin_marker() {
    let (output, _) = redacted(
        "-----BEGIN PRIVATE KEY-----\n\npassword=abcdefgh12345678!synthetic-review-value\ndone.",
    );
    assert_eq!(output, "<redacted>\ndone.");
}

#[test]
fn a_placeholder_followed_by_a_delimiter_and_more_text_is_redacted_whole() {
    for (input, expected) in [
        (
            "password=<redacted>;synthetic-review-value",
            "password=<redacted>",
        ),
        (
            "token=<redacted>,synthetic-review-value next",
            "token=<redacted> next",
        ),
        (
            "secret: <redacted>&synthetic-review-value",
            "secret: <redacted>",
        ),
        (
            "mvn --password <redacted>;synthetic-review-value deploy",
            "mvn --password <redacted> deploy",
        ),
        (
            "mvn --token <redacted>&synthetic-review-value deploy",
            "mvn --token <redacted> deploy",
        ),
        (
            "--password-stdin -p <redacted>,synthetic-review-value",
            "--password-stdin -p <redacted>",
        ),
        (
            "password:<redacted>synthetic-review-value",
            "password:<redacted>",
        ),
    ] {
        let (output, count) = redacted(input);
        assert_eq!((output.as_str(), count), (expected, 1), "{input}");
        assert_eq!(redacted(&output), (output.clone(), 0), "{input}");
    }
}

#[test]
fn text_attached_to_a_placeholder_by_an_earlier_step_is_redacted_in_the_same_call() {
    for (input, expected) in [
        // A known token after a colon without a space is found by its format only.
        ("password:ghp_syntheticreview-suffix", "password:<redacted>"),
        (
            r#"password: "synthetic-review-value",user=ci next"#,
            "password: <redacted> next",
        ),
    ] {
        let (output, count) = redacted(input);
        assert_eq!((output.as_str(), count), (expected, 1), "{input}");
        assert_eq!(redacted(&output), (output.clone(), 0), "{input}");
    }
    // Compact JSON keeps its other members.
    let (output, _) = redacted(r#"{"password":"synthetic-review-value","user":"ci"}"#);
    assert_eq!(output, r#"{"password":<redacted>,"user":"ci"}"#);
    // A closing quote around the assignment does not take what follows it.
    let (output, _) = redacted(r#"'-Dpassword="synthetic-review-value"' failed for 'x'"#);
    assert_eq!(output, "'-Dpassword=<redacted>' failed for 'x'");
}

#[test]
fn adjacent_quoted_assignments_leave_no_value() {
    let value = MARKER;
    for input in [
        format!(r#"password="{value}"token="{value}""#),
        format!("password='{value}'token='{value}'"),
        format!(r#"-Dpassword="{value}"-Dtoken="{value}""#),
        format!(r#"-Dgpg.passphrase="{value}"-Dserver.token="{value}""#),
        format!(r#"password="{value}"token: "{value}""#),
        format!(r#"password="{value}",token: {value}"#),
        format!(r#"password:"{value}"token="two words {value}""#),
        format!(r#"password="{value}""two words {value}""#),
        format!(r#"mvn --password "{value}"token="two words {value}""#),
    ] {
        let (output, count) = redacted(&input);
        assert!(count >= 1, "{input}");
        assert!(!output.contains("two words"), "{input} -> {output}");
        assert_eq!(redacted(&output), (output.clone(), 0), "{input}");
    }
}
