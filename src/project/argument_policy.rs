//! The arguments `run_maven` refuses unless the host allows arbitrary execution: options that
//! change the resolution roots and goals that run programs or publish artifacts.
//!
//! The command line is read the way Maven reads it, so attached values (`-fpom.xml`), bundled
//! flags (`-Xf`), single-hyphen and abbreviated long options and surrounding quotes do not
//! slip through. The policy is not a sandbox: other plugins can still run programs.

/// Long options that replace the POM, the settings or the toolchains, including the Maven 4
/// ones, and `at-file`, by which Maven 4 reads further options from a file. Every unambiguous abbreviation of them is refused too.
const DENIED_LONG_OPTIONS: [&str; 9] = [
    "file",
    "settings",
    "global-settings",
    "toolchains",
    "global-toolchains",
    "project-settings",
    "install-settings",
    "install-toolchains",
    "at-file",
];
/// Short options of Maven with several letters that start like a refused option or like a
/// bundle of flags.
const ALLOWED_SHORT_OPTIONS: [&str; 20] = [
    "am", "amd", "cpu", "canf", "ep", "emp", "fae", "ff", "fn", "itr", "llr", "npr", "npu", "nsu",
    "ntp", "offline", "pl", "rf", "sadp", "up",
];
/// One-letter options without a value, which Maven accepts bundled before another option.
const FLAG_LETTERS: [char; 12] = ['B', 'C', 'c', 'e', 'h', 'N', 'o', 'q', 'U', 'V', 'v', 'X'];
/// Options whose value is the next argument, which therefore is not a goal.
const VALUE_OPTIONS: [&str; 12] = [
    "-P",
    "--activate-profiles",
    "-pl",
    "--projects",
    "-rf",
    "--resume-from",
    "-T",
    "--threads",
    "-l",
    "--log-file",
    "-b",
    "--builder",
];

#[derive(Debug, PartialEq, Eq)]
enum OptionKind<'a> {
    Allowed,
    Denied,
    /// A property definition; `None` when the property is the next argument.
    Define(Option<&'a str>),
}

/// The first argument that restricted execution refuses.
pub(super) fn denied_argument(arguments: &[String]) -> Option<&str> {
    // Maven strips these quotes and joins the quoted arguments before it reads any option.
    if let Some(quoted) = arguments
        .iter()
        .find(|argument| argument.starts_with('"') || argument.ends_with('"'))
    {
        return Some(quoted);
    }
    let mut remaining = arguments.iter().map(String::as_str).peekable();
    let mut options_ended = false;
    while let Some(argument) = remaining.next() {
        if options_ended || !argument.starts_with('-') {
            if denied_goal(argument) {
                return Some(argument);
            }
        } else if argument == "--" {
            options_ended = true;
        } else if VALUE_OPTIONS.contains(&argument) {
            remaining.next_if(|value| !value.starts_with('-'));
        } else {
            match option_kind(argument) {
                OptionKind::Allowed => {}
                OptionKind::Denied => return Some(argument),
                OptionKind::Define(Some(property)) => {
                    if denied_property(property) {
                        return Some(argument);
                    }
                }
                OptionKind::Define(None) => {
                    if let Some(property) = remaining.next_if(|value| !value.starts_with('-'))
                        && denied_property(property)
                    {
                        return Some(property);
                    }
                }
            }
        }
    }
    None
}

fn option_kind(argument: &str) -> OptionKind<'_> {
    if let Some(long) = argument.strip_prefix("--") {
        let (name, value) = split_value(long);
        // The Maven Wrapper's own parser also reads these two as a property definition.
        if matches!(name, "D" | "system-prop") {
            return OptionKind::Define(value);
        }
        return long_option_kind(name, value).unwrap_or(OptionKind::Allowed);
    }
    let body = argument.strip_prefix('-').unwrap_or(argument);
    let (name, value) = split_value(body);
    if ALLOWED_SHORT_OPTIONS.contains(&name) {
        return OptionKind::Allowed;
    }
    if matches!(name, "is" | "it" | "ps")
        || ["af", "gs", "gt"]
            .iter()
            .any(|option| name.starts_with(option))
    {
        return OptionKind::Denied;
    }
    // Maven also accepts a long option after one hyphen, with its value attached.
    if name.len() > 1 {
        if let Some(kind) = long_option_kind(name, value) {
            return kind;
        }
        if let Some(property) = body.strip_prefix("define") {
            return define(property);
        }
        if DENIED_LONG_OPTIONS
            .iter()
            .any(|option| name.starts_with(option))
        {
            return OptionKind::Denied;
        }
    }
    let bundled = body.trim_start_matches(FLAG_LETTERS);
    match bundled.chars().next() {
        Some('f' | 's' | 't') => OptionKind::Denied,
        Some('D') => define(&bundled[1..]),
        _ => OptionKind::Allowed,
    }
}

fn split_value(option: &str) -> (&str, Option<&str>) {
    match option.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (option, None),
    }
}

fn long_option_kind<'a>(name: &str, value: Option<&'a str>) -> Option<OptionKind<'a>> {
    if name.is_empty() {
        None
    } else if "define".starts_with(name) {
        Some(OptionKind::Define(value))
    } else {
        DENIED_LONG_OPTIONS
            .iter()
            .any(|option| option.starts_with(name))
            .then_some(OptionKind::Denied)
    }
}

/// The property attached to a define option, if any.
fn define(attached: &str) -> OptionKind<'_> {
    let property = attached.strip_prefix('=').unwrap_or(attached);
    OptionKind::Define((!property.is_empty()).then_some(property))
}

/// Properties that move the local repository or add code to Maven itself, and those by which
/// the Maven Wrapper locates its distribution after the offline check.
fn denied_property(property: &str) -> bool {
    let name = split_value(property).0.trim();
    matches!(
        name,
        "maven.ext.class.path" | "maven.repo.local" | "maven.user.home" | "user.dir"
    ) || name.starts_with("maven.repo.local.")
}

/// Phases and goals starting with `deploy`, and goals of the plugins that run programs, install
/// arbitrary files or deploy, named by prefix or by coordinate.
fn denied_goal(argument: &str) -> bool {
    // An execution ID may contain colons, so it is cut off before the goal is split.
    let goal = argument
        .split_once('@')
        .map_or(argument, |(goal, _id)| goal);
    // Maven ignores empty segments of a goal, so `exec::exec` is `exec:exec`.
    let parts: Vec<&str> = goal.split(':').filter(|part| !part.is_empty()).collect();
    if parts.first().is_some_and(|part| part.starts_with("deploy")) {
        return true;
    }
    let (plugin, goal) = match parts.as_slice() {
        [] => return false,
        [phase] => return *phase == "site-deploy",
        [prefix, goal] => (*prefix, *goal),
        // Since Maven 3.9.0 this is `prefix:version:goal` unless it starts with a group ID.
        [prefix, _version, goal] if !prefix.contains('.') => (*prefix, *goal),
        [_group, artifact, goal] | [_group, artifact, _, goal, ..] => (*artifact, *goal),
    };
    match plugin {
        "exec"
        | "exec-maven-plugin"
        | "antrun"
        | "maven-antrun-plugin"
        | "deploy"
        | "maven-deploy-plugin" => true,
        "install" | "maven-install-plugin" => goal == "install-file",
        _ => false,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/project_argument_policy.rs"]
mod tests;
