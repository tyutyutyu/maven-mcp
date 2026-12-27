//! The classpath files of one `dependency:build-classpath` run. Through them the classpath of
//! a large reactor does not pass Maven's bounded stdout.

use std::{
    ffi::OsString,
    fs::{DirBuilder, File},
    io::Read,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};

use super::{MavenRunner, ProjectOutput, is_in_place};

const FILE_SUFFIX: &str = ".txt";
/// Maven expands the properties for every module that it runs the goal on.
const MODULE_NAME: &str = "${project.groupId}-${project.artifactId}";
/// Bytes that are read at most from all classpath files of one run.
const MAX_CLASSPATH_FILES_BYTES: u64 = 64 * 1024 * 1024;

/// The files of one run, in `target/maven-mcp` of the project root or, for an index build, in
/// a private temporary directory of the run, so that nothing is written into the project.
/// Created and dropped while the global Maven permit is held. Another server process may run
/// Maven in the same project, so the names are unique to the run and no other file is read or
/// deleted. The files are only written, read or deleted while the directory is still in place:
/// the project's one inside the project.
pub(super) struct ClasspathOutput<'a> {
    runner: &'a MavenRunner,
    directory: PathBuf,
    /// Start of the name of every file of this run.
    prefix: String,
    /// The directory was created for this run and is removed with it.
    private: bool,
}

/// What the run wrote.
#[derive(Default)]
pub(super) struct ClasspathFiles {
    /// The content of every readable file, in file name order.
    pub(super) contents: Vec<String>,
    /// Number of classpath files, readable or not.
    pub(super) count: usize,
    /// A file is not a readable regular file within the size limit, or the directory is no
    /// longer in place.
    pub(super) unreadable: bool,
}

impl<'a> ClasspathOutput<'a> {
    /// The files go into `target/maven-mcp`. Fails when that cannot be used inside the
    /// project.
    pub(super) fn in_project(runner: &'a MavenRunner) -> Result<Self> {
        let directory = runner.maven_output_directory("classpath")?;
        let prefix = run_prefix()?;
        // An existing directory may be read-only, such as one that another user's build left.
        let probe = directory.join(format!("{prefix}probe"));
        File::create_new(&probe).context("cannot write classpath output")?;
        std::fs::remove_file(&probe).context("cannot write classpath output")?;
        Ok(Self {
            runner,
            directory,
            prefix,
            private: false,
        })
    }

    /// The files go into a new temporary directory that only the user can access.
    pub(super) fn private(runner: &'a MavenRunner) -> Result<Self> {
        let prefix = run_prefix()?;
        let directory = std::env::temp_dir().join(format!("maven-mcp-{prefix}files"));
        // Creating fails on an existing entry, so a planted link is never used.
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .context("cannot prepare classpath output directory")?;
        // Maven resolves a relative path against every module.
        let directory = directory
            .canonicalize()
            .context("cannot prepare classpath output directory")?;
        Ok(Self {
            runner,
            directory,
            prefix,
            private: true,
        })
    }

    /// The `dependency:build-classpath` property that makes every module write its own file.
    pub(super) fn argument(&self) -> OsString {
        let mut argument = OsString::from("-Dmdep.outputFile=");
        argument.push(
            self.directory
                .join(format!("{}{MODULE_NAME}{FILE_SUFFIX}", self.prefix)),
        );
        argument
    }

    pub(super) fn read(&self) -> ClasspathFiles {
        let mut files = ClasspathFiles::default();
        let Ok(paths) = self.files() else {
            files.unreadable = true;
            return files;
        };
        let mut remaining = MAX_CLASSPATH_FILES_BYTES;
        for path in paths {
            files.count += 1;
            match read_regular_file(&path, remaining) {
                Some(content) => {
                    remaining = remaining.saturating_sub(content.len() as u64);
                    files.contents.push(content);
                }
                None => files.unreadable = true,
            }
        }
        files
    }

    fn files(&self) -> Result<Vec<PathBuf>> {
        self.require_contained()?;
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&self.directory).context("cannot list classpath output")? {
            let entry = entry.context("cannot list classpath output")?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&self.prefix) && name.ends_with(FILE_SUFFIX) {
                paths.push(entry.path());
            }
        }
        paths.sort();
        Ok(paths)
    }
}

impl ProjectOutput for ClasspathOutput<'_> {
    fn require_contained(&self) -> Result<()> {
        self.runner.require_unchanged_root()?;
        if !is_in_place(&self.directory) {
            if self.private {
                bail!("classpath output directory was replaced");
            }
            bail!("classpath output escaped project root");
        }
        Ok(())
    }
}

impl Drop for ClasspathOutput<'_> {
    fn drop(&mut self) {
        for path in self.files().unwrap_or_default() {
            let _ = std::fs::remove_file(path);
        }
        if self.private {
            let _ = std::fs::remove_dir(&self.directory);
        }
    }
}

/// Start of the file names of a run, unique to it.
fn run_prefix() -> Result<String> {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system time is before the Unix epoch")?;
    Ok(format!(
        "classpath-{}-{}-",
        std::process::id(),
        started.as_nanos()
    ))
}

/// The text of `path` when it is a regular file, not a link, of at most `limit` bytes.
fn read_regular_file(path: &Path, limit: u64) -> Option<String> {
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut content = String::new();
    File::open(path)
        .ok()?
        .take(limit.saturating_add(1))
        .read_to_string(&mut content)
        .ok()?;
    (content.len() as u64 <= limit).then_some(content)
}

/// The number of modules that Maven's output shows as having run the goal, without those that
/// skipped it. Each of them writes one file.
pub(super) fn executed_modules(stdout: &str) -> usize {
    let mut executed = 0;
    let mut in_goal = false;
    for line in stdout.lines().map(str::trim_end) {
        if let Some(header) = line.strip_prefix("[INFO] --- ") {
            let mut mojo = header.split_whitespace().next().unwrap_or("").split(':');
            in_goal = matches!(mojo.next(), Some("dependency" | "maven-dependency-plugin"))
                && mojo.next_back() == Some("build-classpath");
            executed += usize::from(in_goal);
        } else if in_goal && line == "[INFO] Skipping plugin execution" {
            executed -= 1;
            in_goal = false;
        }
    }
    executed
}
