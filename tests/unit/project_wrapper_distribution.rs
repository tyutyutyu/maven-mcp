use std::{fs, io::Write};

use tempfile::TempDir;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::*;

const URL: &str = "https://repo.maven.apache.org/maven2/org/apache/maven/apache-maven/3.9.9/apache-maven-3.9.9-bin.zip";

const MIRRORED_URL: &str =
    "https://mirror.example/org/apache/maven/apache-maven/3.9.9/apache-maven-3.9.9-bin.zip";

struct Wrapper {
    directory: TempDir,
}

impl Wrapper {
    fn new(script: &str, properties: &str) -> Self {
        let directory = TempDir::new().unwrap();
        let root = directory.path().join("project");
        fs::create_dir_all(root.join(".mvn/wrapper")).unwrap();
        fs::write(root.join("mvnw"), script).unwrap();
        fs::write(
            root.join(".mvn/wrapper/maven-wrapper.properties"),
            properties,
        )
        .unwrap();
        Self { directory }
    }

    fn script_only(url: &str) -> Self {
        Self::new("#!/bin/sh\n", &format!("distributionUrl={url}\n"))
    }

    /// A `maven-wrapper.jar` wrapper whose jar names the given version.
    fn jar(version: &str, properties: &str) -> Self {
        let wrapper = Self::new(
            "#!/bin/sh\njar=.mvn/wrapper/maven-wrapper.jar\n",
            properties,
        );
        let jar = File::create(wrapper.root().join(".mvn/wrapper/maven-wrapper.jar")).unwrap();
        let mut jar = ZipWriter::new(jar);
        jar.start_file(WRAPPER_JAR_VERSION, SimpleFileOptions::default())
            .unwrap();
        writeln!(jar, "version={version}").unwrap();
        jar.finish().unwrap();
        wrapper
    }

    fn root(&self) -> PathBuf {
        self.directory.path().join("project")
    }

    fn user_home(&self) -> PathBuf {
        self.directory.path().join("m2")
    }

    /// Caches the unpacked distribution of the script-only wrapper.
    fn unpack(&self, name: &str, url: &str, launcher: &str) {
        let bin = self
            .user_home()
            .join("wrapper/dists")
            .join(name)
            .join(format!("{:x}", string_hash(url)))
            .join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join(launcher), "").unwrap();
    }

    /// Stores the archive the way the wrapper jar does for `url`.
    fn store(&self, base: PathBuf, url: &str) {
        let archive = file_name(url);
        let hash = JavaUri::parse(url).unwrap().hash_code().unwrap();
        let directory = base
            .join(without_extension(archive))
            .join(format!("{hash:x}"));
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(archive), "").unwrap();
    }

    fn dists(&self) -> PathBuf {
        self.user_home().join("wrapper/dists")
    }

    fn check(&self, repository_url: Option<&str>) -> Result<()> {
        require_cached(
            &self.root(),
            &WrapperEnvironment {
                home: None,
                maven_user_home: Some(self.user_home().into()),
                repository_url: repository_url.map(str::to_owned),
            },
        )
    }

    fn error(&self, repository_url: Option<&str>) -> String {
        self.check(repository_url).unwrap_err().to_string()
    }
}

#[test]
fn string_hash_matches_the_wrapper_script() {
    // Java's "abc".hashCode() is 96354.
    assert_eq!(string_hash("abc"), 96_354);
    assert_eq!(string_hash(""), 0);
}

#[test]
fn uri_hash_matches_java() {
    // Computed with `new java.net.URI(url).hashCode()` of JDK 21.
    for (url, hash) in [
        (URL, 0x33b4_b2b4),
        (
            "HTTPS://Repo.Example.COM:8443/maven2/apache-maven-3.9.9-bin.zip",
            0x690b_9873,
        ),
        (
            "https://user:pw@mirror.example/a%2fb/apache-maven-3.9.9-bin.zip?x=%c3%a9#part",
            0x1ad7_de68,
        ),
        (
            "http://127.0.0.1:8081/apache-maven-3.9.9-bin.zip",
            0xa5bd_954e,
        ),
        ("file:///opt/maven/apache-maven-3.9.9-bin.zip", 0x331f_3bc8),
        (MIRRORED_URL, 0xad3f_c2c6),
    ] {
        assert_eq!(
            JavaUri::parse(url).unwrap().hash_code(),
            Some(hash),
            "{url}"
        );
    }
    for unverifiable in [
        "apache-maven-bin.zip",
        "file:apache-maven-bin.zip",
        "https://host/a b.zip",
        "https://host/%2",
    ] {
        assert!(JavaUri::parse(unverifiable).is_none(), "{unverifiable}");
    }
    for authority in ["[::1]", "under_score", "host:port", "1.2.3"] {
        let url = format!("https://{authority}/maven.zip");
        assert!(
            JavaUri::parse(&url).is_none_or(|url| url.hash_code().is_none()),
            "{url}"
        );
    }
}

#[test]
fn the_script_only_wrapper_needs_the_launcher_below_its_exact_url() {
    let wrapper = Wrapper::script_only(URL);
    wrapper.unpack("apache-maven-3.9.9", "another-url", "mvn");
    assert!(wrapper.error(None).contains("distribution is not cached"));

    let directory = wrapper
        .dists()
        .join("apache-maven-3.9.9")
        .join(format!("{:x}", string_hash(URL)));
    fs::create_dir(&directory).unwrap();
    assert!(wrapper.error(None).contains("has no bin/mvn"));
    wrapper.unpack("apache-maven-3.9.9", URL, "mvn");
    wrapper.check(None).unwrap();

    // A mirror changes the URL, so the wrapper would download again.
    assert!(wrapper.check(Some("https://mirror.example")).is_err());
    let mirrored = URL.replace(
        "https://repo.maven.apache.org/maven2",
        "https://mirror.example",
    );
    wrapper.unpack("apache-maven-3.9.9", &mirrored, "mvn");
    wrapper.check(Some("https://mirror.example")).unwrap();
}

#[test]
fn a_script_that_ignores_maven_user_home_is_checked_below_home() {
    let wrapper = Wrapper::new(
        "#!/bin/sh\nMAVEN_HOME=\"$HOME/.m2/wrapper/dists/x\"\n",
        &format!("distributionUrl={URL}\n"),
    );
    wrapper.unpack("apache-maven-3.9.9", URL, "mvn");

    let home = wrapper.directory.path().join("home");
    let environment = WrapperEnvironment {
        home: Some(home.clone().into()),
        maven_user_home: Some(wrapper.user_home().into()),
        repository_url: None,
    };
    assert!(require_cached(&wrapper.root(), &environment).is_err());

    fs::create_dir_all(&home).unwrap();
    fs::rename(wrapper.user_home(), home.join(".m2")).unwrap();
    require_cached(&wrapper.root(), &environment).unwrap();
}

#[test]
fn an_mvnd_distribution_is_looked_up_by_its_platform_url() {
    let wrapper = Wrapper::script_only("https://example.invalid/maven-mvnd-1.0.2-bin.zip");
    wrapper.unpack(
        "maven-mvnd-1.0.2-linux-amd64",
        "https://example.invalid/maven-mvnd-1.0.2-linux-amd64.zip",
        "mvnd.sh",
    );

    wrapper.check(None).unwrap();
}

#[test]
fn a_local_distribution_needs_the_archive_or_the_unpacked_distribution() {
    let files = TempDir::new().unwrap();
    let archive = files.path().join("maven bin.zip");
    let path = archive.display().to_string().replace(' ', "%20");
    for url in [format!("file://{path}"), format!("file:{path}")] {
        let _ = fs::remove_file(&archive);
        let wrapper = Wrapper::script_only(&url);
        assert!(wrapper.error(None).contains("distribution is not cached"));
        fs::write(&archive, "").unwrap();
        wrapper.check(None).unwrap();
        assert!(wrapper.check(Some("https://mirror.example")).is_err());

        fs::remove_file(&archive).unwrap();
        wrapper.unpack("maven%20bin", &url, "mvn");
        wrapper.check(None).unwrap();

        let jar = Wrapper::jar("3.3.4", &format!("distributionUrl={url}\n"));
        assert!(jar.check(None).is_err(), "{url}");
        fs::write(&archive, "").unwrap();
        jar.check(None).unwrap();
        assert!(jar.check(Some("https://mirror.example")).is_err());
    }
    for url in ["file://host/maven-bin.zip", "http:///maven-bin.zip"] {
        assert!(Wrapper::script_only(url).check(None).is_err(), "{url}");
    }

    let relative = Wrapper::jar("3.3.4", "distributionUrl=local-bin.zip\n");
    assert!(relative.check(None).is_err());
    fs::write(relative.root().join(".mvn/wrapper/local-bin.zip"), "").unwrap();
    relative.check(None).unwrap();
}

#[test]
fn a_jar_wrapper_needs_its_jar_and_the_archive_stored_for_its_url() {
    let wrapper = Wrapper::jar(
        "3.3.4",
        &format!("distributionUrl={}\n", URL.replace("https:", "https\\:")),
    );
    assert!(wrapper.error(None).contains("distribution is not cached"));

    // The same file name, cached for another URL.
    wrapper.store(wrapper.dists(), MIRRORED_URL);
    assert!(wrapper.error(None).contains("distribution is not cached"));
    wrapper.store(wrapper.dists(), URL);
    wrapper.check(None).unwrap();

    fs::remove_file(wrapper.root().join(".mvn/wrapper/maven-wrapper.jar")).unwrap();
    assert!(wrapper.error(None).contains("would download"));
}

#[test]
fn a_jar_wrapper_looks_for_the_mirrored_url_since_version_3_2() {
    let properties = format!("distributionUrl={URL}\n");
    let mirror = Some("https://mirror.example/");

    let current = Wrapper::jar("3.2.0", &properties);
    current.store(current.dists(), URL);
    assert!(current.check(mirror).is_err());
    current.store(current.dists(), MIRRORED_URL);
    current.check(mirror).unwrap();

    let older = Wrapper::jar("3.1.1", &properties);
    older.store(older.dists(), MIRRORED_URL);
    assert!(older.check(mirror).is_err());
    older.store(older.dists(), URL);
    older.check(mirror).unwrap();

    let unknown = Wrapper::jar("unknown", &properties);
    unknown.store(unknown.dists(), URL);
    unknown.store(unknown.dists(), MIRRORED_URL);
    assert!(unknown.error(mirror).contains("can be verified"));
}

#[test]
fn a_jar_wrapper_honors_its_store_settings() {
    let wrapper = Wrapper::jar(
        "3.3.4",
        &format!("distributionUrl={URL}\nzipStoreBase=PROJECT\nzipStorePath=dists\n"),
    );
    wrapper.store(wrapper.root().join("dists"), URL);
    wrapper.check(None).unwrap();

    let always = Wrapper::jar(
        "3.3.4",
        &format!("distributionUrl={URL}\nalwaysDownload=true\n"),
    );
    assert!(always.error(None).contains("alwaysDownload"));

    for setting in [
        "zipStoreBase=ELSEWHERE",
        "zipStorePath: dists",
        "zipStorePath=\\u0064ists",
    ] {
        let wrapper = Wrapper::jar("3.3.4", &format!("distributionUrl={URL}\n{setting}\n"));
        wrapper.store(wrapper.dists(), URL);
        assert!(wrapper.error(None).contains("can be verified"), "{setting}");
    }
}

#[test]
fn properties_without_a_distribution_url_cannot_be_verified() {
    let wrapper = Wrapper::new("#!/bin/sh\n", "distributionType=only-script\n");

    assert!(wrapper.error(None).contains("no distributionUrl"));
}

#[test]
fn the_wrapper_environment_is_that_of_the_maven_child() {
    let variables = || {
        [
            ("HOME", "/home/u"),
            ("MVNW_REPOURL", "https://mirror.example"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
    };
    let of =
        |environment: ChildEnvironment| WrapperEnvironment::of(environment.select(variables()));

    // A wrapper that does not receive the mirror downloads from its own URL.
    let reduced = of(ChildEnvironment::default());
    assert_eq!(reduced.home, Some("/home/u".into()));
    assert_eq!(reduced.repository_url, None);
    let extended = of(ChildEnvironment::Allowlist(vec!["MVNW_*".to_owned()]));
    assert_eq!(
        extended.repository_url.as_deref(),
        Some("https://mirror.example")
    );
}
