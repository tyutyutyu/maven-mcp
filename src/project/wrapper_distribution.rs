//! Whether the Maven Wrapper can start without downloading anything. The wrapper fetches its
//! distribution before Maven reads `--offline`, so with the network disabled it must not be
//! started unless everything it needs is already there.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use zip::ZipArchive;

use crate::config::ChildEnvironment;

/// Upper bound of the wrapper script and properties that are read.
const MAX_WRAPPER_FILE_BYTES: u64 = 1_048_576;
/// Only wrappers that run `maven-wrapper.jar` name it; the script-only wrapper does not.
const WRAPPER_JAR: &str = "maven-wrapper.jar";
/// The entry of `maven-wrapper.jar` that names the wrapper's version.
const WRAPPER_JAR_VERSION: &str =
    "META-INF/maven/org.apache.maven.wrapper/maven-wrapper/pom.properties";
const REMEDY: &str = "run \"./mvnw --version\" in the project once while online, or set MAVEN_EXECUTION_NETWORK=true in the MCP server environment and restart the server";

/// The variables that decide where the wrapper looks for its distribution.
pub(super) struct WrapperEnvironment {
    home: Option<OsString>,
    maven_user_home: Option<OsString>,
    repository_url: Option<String>,
}

impl WrapperEnvironment {
    /// What the wrapper sees: the environment of the Maven child, not of this server.
    pub(super) fn of_child(environment: &ChildEnvironment) -> Self {
        Self::of(environment.variables())
    }

    fn of(variables: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        let mut variables: BTreeMap<OsString, OsString> = variables.into_iter().collect();
        let maven_user_home = variables.remove(OsStr::new("MAVEN_USER_HOME"));
        let mut set = |name: &str| {
            variables
                .remove(OsStr::new(name))
                .filter(|value| !value.is_empty())
        };
        Self {
            home: set("HOME"),
            maven_user_home,
            repository_url: set("MVNW_REPOURL").map(|url| url.to_string_lossy().into_owned()),
        }
    }

    /// `user_home`, else `~/.m2`; a relative one is below the wrapper's directory.
    fn user_home(&self, root: &Path, user_home: Option<&OsStr>) -> Result<PathBuf> {
        let user_home = match (user_home, &self.home) {
            (Some(user_home), _) => PathBuf::from(user_home),
            (None, Some(home)) => PathBuf::from(home).join(".m2"),
            (None, None) => bail!("HOME is required to locate the Maven Wrapper distribution"),
        };
        Ok(root.join(user_home))
    }
}

/// Fails unless the project's wrapper starts Maven without a download.
pub(super) fn require_cached(root: &Path, environment: &WrapperEnvironment) -> Result<()> {
    let properties = read_text(&root.join(".mvn/wrapper/maven-wrapper.properties"))?;
    let url = property(&properties, "distributionUrl").with_context(|| {
        format!(
            "MAVEN_EXECUTION_NETWORK is false and maven-wrapper.properties has no distributionUrl, so the Maven Wrapper distribution cannot be verified; {REMEDY}"
        )
    })?;
    let script = read_text(&root.join("mvnw"))?;
    if script.contains(WRAPPER_JAR) {
        require_jar_wrapper_cached(root, environment, &properties, &url)
    } else {
        require_script_wrapper_cached(root, environment, &script, &url)
    }
}

/// The script-only wrapper runs the launcher in the directory named after the URL, and
/// downloads unless that directory exists.
fn require_script_wrapper_cached(
    root: &Path,
    environment: &WrapperEnvironment,
    script: &str,
    url: &str,
) -> Result<()> {
    let mut url: String = url.chars().filter(|c| !c.is_whitespace()).collect();
    let mvnd = file_name(&url).starts_with("maven-mvnd-");
    if mvnd && let Some((stem, _)) = url.rsplit_once("-bin.") {
        url = format!("{stem}-linux-amd64.zip");
    }
    if let Some(repository) = &environment.repository_url {
        let pattern = if mvnd {
            "/maven/mvnd/"
        } else {
            "/org/apache/maven/"
        };
        let path = url
            .split_once(pattern)
            .map_or(url.as_str(), |(_, path)| path);
        url = format!("{repository}{pattern}{path}");
    }
    // The scripts of wrapper 3.2.0 and 3.3.0 ignore MAVEN_USER_HOME.
    let user_home = environment
        .maven_user_home
        .as_deref()
        .filter(|value| !value.is_empty() && !script.contains("$HOME/.m2/wrapper/dists"));
    let stem = without_extension(file_name(&url));
    let distribution = environment
        .user_home(root, user_home)?
        .join("wrapper/dists")
        .join(stem.strip_suffix("-bin").unwrap_or(stem))
        .join(format!("{:x}", string_hash(&url)));
    if distribution.is_dir() {
        let launcher = if mvnd { "bin/mvnd.sh" } else { "bin/mvn" };
        if !distribution.join(launcher).is_file() {
            bail!(
                "MAVEN_EXECUTION_NETWORK is false and the Maven Wrapper distribution is not cached: its directory below wrapper/dists has no {launcher}; remove that directory, then {REMEDY}"
            );
        }
    } else if !local_path(&url).is_some_and(|source| source.is_file()) {
        bail!(not_cached());
    }
    Ok(())
}

/// A wrapper that runs `maven-wrapper.jar` downloads the jar when it is missing, and the
/// distribution unless its archive is stored in the directory named after the URL.
fn require_jar_wrapper_cached(
    root: &Path,
    environment: &WrapperEnvironment,
    properties: &str,
    url: &str,
) -> Result<()> {
    let wrapper_directory = root.join(".mvn/wrapper");
    let jar = wrapper_directory.join(WRAPPER_JAR);
    if !jar.is_file() {
        bail!(
            "MAVEN_EXECUTION_NETWORK is false and the Maven Wrapper would download .mvn/wrapper/{WRAPPER_JAR}; {REMEDY}"
        );
    }
    if !is_plain_properties(properties) {
        bail!(unverifiable());
    }
    let setting = |name| {
        property(properties, name)
            .map(|value| unescape(&value).with_context(unverifiable))
            .transpose()
    };
    if setting("alwaysDownload")?.is_some_and(|value| value.eq_ignore_ascii_case("true")) {
        bail!(
            "MAVEN_EXECUTION_NETWORK is false and the Maven Wrapper sets alwaysDownload; remove it or set MAVEN_EXECUTION_NETWORK=true"
        );
    }
    let url = unescape(url).with_context(unverifiable)?;
    // Without a scheme the URL is a file relative to the properties.
    let has_scheme = url
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|start| start.contains(':'));
    // A mirror replaces the source of the download, so a local source counts only without one.
    if environment.repository_url.is_none() {
        let source = if has_scheme {
            local_path(&url)
        } else {
            percent_decode(&url).map(|path| wrapper_directory.join(path))
        };
        if source.is_some_and(|source| source.is_file()) {
            return Ok(());
        }
    }
    if !has_scheme {
        bail!(not_cached());
    }
    let url = match &environment.repository_url {
        Some(repository) if hashes_mirror_url(&jar)? => {
            mirrored(&url, repository).with_context(unverifiable)?
        }
        _ => url,
    };
    let url = JavaUri::parse(&url).with_context(unverifiable)?;
    let hash = url.hash_code().with_context(unverifiable)?;
    let path = percent_decode(url.path).with_context(unverifiable)?;
    let archive = path
        .split('/')
        .rfind(|segment| !segment.is_empty())
        .with_context(unverifiable)?;
    let base = match setting("zipStoreBase")?.as_deref() {
        Some("PROJECT") => root.to_owned(),
        None | Some("MAVEN_USER_HOME") => {
            environment.user_home(root, environment.maven_user_home.as_deref())?
        }
        Some(_) => bail!(unverifiable()),
    };
    let stored = base
        .join(setting("zipStorePath")?.unwrap_or_else(|| "wrapper/dists".to_owned()))
        .join(without_extension(archive))
        .join(format!("{hash:x}"))
        .join(archive);
    if !stored.is_file() {
        bail!(not_cached());
    }
    Ok(())
}

/// Whether the wrapper names the cache directory after the `MVNW_REPOURL` mirror. Version 3.2.0
/// introduced that; earlier ones only download from the mirror.
fn hashes_mirror_url(jar: &Path) -> Result<bool> {
    let version = || -> Option<(u32, u32)> {
        let file = File::open(jar).ok()?;
        if file.metadata().ok()?.len() > MAX_WRAPPER_FILE_BYTES {
            return None;
        }
        let mut archive = ZipArchive::new(file).ok()?;
        let mut properties = String::new();
        archive
            .by_name(WRAPPER_JAR_VERSION)
            .ok()?
            .take(MAX_WRAPPER_FILE_BYTES)
            .read_to_string(&mut properties)
            .ok()?;
        let version = property(&properties, "version")?;
        let mut numbers = version.split('.').map(|number| number.parse().ok());
        Some((numbers.next()??, numbers.next()??))
    };
    Ok(version().with_context(unverifiable)? >= (3, 2))
}

/// The `MVNW_REPOURL` rewrite of the wrapper jar, which works on the decoded path.
fn mirrored(url: &str, repository: &str) -> Option<String> {
    let path = percent_decode(JavaUri::parse(url)?.path)?;
    let path = match path.find("org/apache/maven") {
        Some(index) if index > 1 => format!("/{}", &path[index..]),
        _ => path,
    };
    let repository = repository.strip_suffix('/').unwrap_or(repository);
    Some(format!("{repository}{path}"))
}

/// An absolute hierarchical URL, split the way `java.net.URI` splits it.
struct JavaUri<'a> {
    scheme: &'a str,
    authority: Option<&'a str>,
    path: &'a str,
    query: Option<&'a str>,
    fragment: Option<&'a str>,
}

impl<'a> JavaUri<'a> {
    /// `None` for anything that `java.net.URI` rejects, and for opaque URLs and IPv6 hosts.
    fn parse(url: &'a str) -> Option<Self> {
        let legal = |c: char| c.is_ascii_alphanumeric() || "-_.!~*'();/?:@&=+$,%#".contains(c);
        let escapes_are_complete = url.split('%').skip(1).all(|rest| {
            rest.len() >= 2 && rest.bytes().take(2).all(|byte| byte.is_ascii_hexdigit())
        });
        if !url.chars().all(legal) || !escapes_are_complete {
            return None;
        }
        let (scheme, rest) = url.split_once(':')?;
        if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            || !scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            return None;
        }
        let (rest, fragment) = match rest.split_once('#') {
            Some((rest, fragment)) => (rest, Some(fragment)),
            None => (rest, None),
        };
        if fragment.is_some_and(|fragment| fragment.contains('#')) {
            return None;
        }
        let (rest, query) = match rest.split_once('?') {
            Some((rest, query)) => (rest, Some(query)),
            None => (rest, None),
        };
        let (authority, path) = match rest.strip_prefix("//") {
            Some(rest) => {
                let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
                (Some(authority).filter(|a| !a.is_empty()), path)
            }
            None if rest.starts_with('/') => (None, rest),
            None => return None,
        };
        Some(Self {
            scheme,
            authority,
            path,
            query,
            fragment,
        })
    }

    /// `java.net.URI.hashCode`, which names the directory of the archive that the wrapper jar
    /// stores. `None` for an authority that Java would not read as a server.
    fn hash_code(&self) -> Option<u32> {
        let mut hash = add_ignoring_case(0, self.scheme);
        for part in [self.fragment, Some(self.path), self.query]
            .into_iter()
            .flatten()
        {
            hash = add_part(hash, part);
        }
        let Some(authority) = self.authority else {
            return Some(hash);
        };
        let (user, server) = match authority.split_once('@') {
            Some((user, server)) => (Some(user), server),
            None => (None, authority),
        };
        let (host, port) = match server.split_once(':') {
            Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
                (host, port.parse::<i32>().ok()?)
            }
            Some(_) => return None,
            None => (server, -1),
        };
        if !is_host(host) {
            return None;
        }
        if let Some(user) = user {
            hash = add_part(hash, user);
        }
        Some(add_ignoring_case(hash, host).wrapping_add(1949_u32.wrapping_mul(port as u32)))
    }
}

/// An IPv4 address or a host name, as `java.net.URI` accepts them.
fn is_host(host: &str) -> bool {
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    let labels: Vec<&str> = host.strip_suffix('.').unwrap_or(host).split('.').collect();
    labels.iter().all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }) && labels
        .last()
        .is_some_and(|label| label.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// One component of `URI.hashCode`; the hex digits of escapes count in upper case.
fn add_part(hash: u32, part: &str) -> u32 {
    let mut pieces = part.split('%');
    let mut normalized = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        let (digits, rest) = piece.split_at(2);
        normalized.push('%');
        normalized.push_str(&digits.to_ascii_uppercase());
        normalized.push_str(rest);
    }
    hash.wrapping_mul(127)
        .wrapping_add(string_hash(&normalized))
}

/// The case-insensitive component of `URI.hashCode`, used for the scheme and the host.
fn add_ignoring_case(hash: u32, part: &str) -> u32 {
    part.bytes().fold(hash, |hash, byte| {
        hash.wrapping_mul(31)
            .wrapping_add(u32::from(byte.to_ascii_lowercase()))
    })
}

fn percent_decode(text: &str) -> Option<String> {
    let mut pieces = text.split('%');
    let mut bytes = pieces.next().unwrap_or_default().as_bytes().to_vec();
    for piece in pieces {
        let digits = piece.get(..2)?;
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        bytes.extend_from_slice(&piece.as_bytes()[2..]);
    }
    String::from_utf8(bytes).ok()
}

/// Whether every entry has the `name=value` form that `property` reads; Java also accepts other
/// separators and continued lines.
fn is_plain_properties(properties: &str) -> bool {
    properties
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with(['#', '!']))
        .all(|line| {
            !line.ends_with('\\')
                && line.split_once('=').is_some_and(|(key, _)| {
                    key.trim()
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
                })
        })
}

/// A Java properties value without its escapes; `None` for escapes that stand for other text.
fn unescape(value: &str) -> Option<String> {
    let mut characters = value.chars();
    let mut plain = String::new();
    while let Some(character) = characters.next() {
        plain.push(match character {
            '\\' => characters.next().filter(|c| ":=#!\\".contains(*c))?,
            _ => character,
        });
    }
    Some(plain)
}

fn unverifiable() -> String {
    format!(
        "MAVEN_EXECUTION_NETWORK is false and the Maven Wrapper distribution is not cached in a layout that can be verified; {REMEDY}"
    )
}

fn not_cached() -> String {
    format!(
        "MAVEN_EXECUTION_NETWORK is false and the Maven Wrapper distribution is not cached; {REMEDY}"
    )
}

fn read_text(path: &Path) -> Result<String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_WRAPPER_FILE_BYTES).read_to_end(&mut bytes))
        .context("cannot read the Maven Wrapper files")?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last `name=value` line; the wrappers read their settings the same way.
fn property(properties: &str, name: &str) -> Option<String> {
    properties
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == name)
        .map(|(_, value)| value.trim().to_owned())
        .rfind(|value| !value.is_empty())
}

/// The path of a `file:` URL without a host, which is read from the local file system.
fn local_path(url: &str) -> Option<PathBuf> {
    let path = url.strip_prefix("file:")?;
    let path = path.strip_prefix("//").unwrap_or(path);
    if !path.starts_with('/') {
        return None;
    }
    percent_decode(path).map(PathBuf::from)
}

fn file_name(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or(url)
}

fn without_extension(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// The `hash_string` of the script-only wrapper (Java's `String.hashCode` over the bytes).
fn string_hash(text: &str) -> u32 {
    text.bytes().fold(0, |hash: u32, byte| {
        hash.wrapping_mul(31).wrapping_add(u32::from(byte))
    })
}

#[cfg(test)]
#[path = "../../tests/unit/project_wrapper_distribution.rs"]
mod tests;
