use super::*;

fn denied(arguments: &[&str]) -> Option<String> {
    let arguments: Vec<String> = arguments
        .iter()
        .map(|&argument| argument.to_owned())
        .collect();
    denied_argument(&arguments).map(str::to_owned)
}

#[test]
fn every_way_maven_reads_a_refused_option_is_refused() {
    for argument in [
        // Separate, attached and `=` values.
        "-f",
        "-fother/pom.xml",
        "-f=other/pom.xml",
        "--file",
        "--file=other/pom.xml",
        "-s",
        "-s/tmp/settings.xml",
        "--settings=settings.xml",
        "-gs",
        "-gs=settings.xml",
        "--global-settings",
        "-t",
        "-t/tmp/toolchains.xml",
        "--toolchains=toolchains.xml",
        "-gt",
        "--global-toolchains",
        "-ps",
        "-is",
        "-it",
        "--project-settings",
        "--install-settings",
        "--install-toolchains",
        // A Maven 4 file of further options.
        "-af",
        "-af=options.txt",
        "-afoptions.txt",
        "--at-file",
        "--at-file=options.txt",
        "--at",
        "--at-f=options.txt",
        "-at-file",
        "-at-file=options.txt",
        "-at-fileoptions.txt",
        // Abbreviated and single-hyphen long options.
        "--fil",
        "--sett",
        "--global-s",
        "--tool",
        "-file",
        "-settings",
        "-settings/tmp/settings.xml",
        "-toolchains",
        "-global-settings",
        // Bundled behind flags.
        "-Xf",
        "-Xfother/pom.xml",
        "-qs/tmp/settings.xml",
        "-Bet",
        // Properties.
        "-Dmaven.repo.local",
        "-Dmaven.repo.local=/tmp/other",
        "-Dmaven.repo.local.tail=/tmp/other",
        "-D=maven.repo.local=/tmp/other",
        "-XDmaven.repo.local=/tmp/other",
        "-D maven.repo.local =/tmp/other",
        "--define=maven.repo.local=/tmp/other",
        "-define=maven.repo.local=/tmp/other",
        "-definemaven.repo.local=/tmp/other",
        "-Dmaven.ext.class.path=extension.jar",
        // Where the Maven Wrapper looks for its distribution, also as only it reads them.
        "-Dmaven.user.home=/tmp/empty",
        "-D=maven.user.home=/tmp/empty",
        "-Duser.dir=/tmp/empty",
        "--D=maven.user.home=/tmp/empty",
        "--system-prop=maven.user.home=/tmp/empty",
        "--system-prop=user.dir=/tmp/empty",
    ] {
        assert_eq!(denied(&[argument]).as_deref(), Some(argument));
    }
    for option in ["-D", "--define", "--def", "-define", "--D", "--system-prop"] {
        for property in [
            "maven.repo.local=/tmp/other",
            "maven.user.home=/tmp/empty",
            "user.dir=/tmp/empty",
        ] {
            assert_eq!(
                denied(&[option, property]).as_deref(),
                Some(property),
                "{option}"
            );
        }
    }
}

#[test]
fn goals_that_run_programs_or_publish_are_refused_by_prefix_and_coordinate() {
    for goal in [
        "exec:exec",
        "exec:java@id",
        "exec::exec",
        "org.codehaus.mojo:exec-maven-plugin:exec",
        "org.codehaus.mojo:exec-maven-plugin:3.5.0:java",
        "antrun:run",
        "org.apache.maven.plugins:maven-antrun-plugin:3.1.0:run",
        "install:install-file",
        "install:install-file@id",
        "org.apache.maven.plugins:maven-install-plugin:3.1.1:install-file",
        "deploy",
        "deploy:deploy-file",
        "org.apache.maven.plugins:maven-deploy-plugin:3.1.1:deploy",
        "site-deploy",
        // Since Maven 3.9.0, `prefix:version:goal`.
        "exec:3.5.0:exec",
        "antrun:3.1.0:run",
        "install:3.1.1:install-file",
        "deploy:3.1.1:deploy-file",
        // An execution ID with colons.
        "exec:exec@a:b",
        "install:install-file@a:b",
        "org.apache.maven.plugins:maven-install-plugin:3.1.1:install-file@a:b",
        // Any goal that starts with `deploy`.
        "deploy-custom:publish",
        "deployer:3.0:publish",
    ] {
        assert_eq!(denied(&["clean", goal]).as_deref(), Some(goal));
    }
    // After `--` every argument is a goal.
    assert_eq!(
        denied(&["--", "-pl", "exec:exec"]).as_deref(),
        Some("exec:exec")
    );
}

#[test]
fn quoted_arguments_are_refused_because_maven_strips_and_joins_them() {
    for argument in ["\"-f\"", "\"--offline", "exec:exec\""] {
        assert_eq!(denied(&["clean", argument]).as_deref(), Some(argument));
    }
}

#[test]
fn ordinary_builds_stay_allowed() {
    for arguments in [
        &[][..],
        &[""],
        &["-"],
        &["clean", "install", "verify", "site"],
        &[
            "install:install",
            "install:3.1.1:install",
            "help:3.5.1:describe@id:with:colons",
            "dependency:go-offline",
            "help:effective-pom",
        ],
        &["org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree"],
        &[
            "--offline",
            "-o",
            "-offline",
            "-B",
            "-ntp",
            "-U",
            "-X",
            "-e",
            "-q",
            "-V",
            "-v",
        ],
        &[
            "--fail-at-end",
            "-fae",
            "-ff",
            "-fn",
            "--strict-checksums",
            "--show-version",
        ],
        &[
            "-am", "-amd", "-nsu", "-npu", "-npr", "-up", "-llr", "-cpu", "-ep", "-emp", "-itr",
        ],
        &[
            "-pl",
            "deploy-tools",
            "-rf",
            ":deploy-api",
            "--projects",
            "exec:module",
        ],
        &[
            "-P",
            "deploy",
            "-Pdeploy",
            "-T",
            "4",
            "-T1C",
            "-l",
            "deploy.log",
            "-b",
            "smart",
        ],
        &[
            "-DskipTests",
            "-Dfile.encoding=UTF-8",
            "-Dsettings=x",
            "-Dmaven.test.skip=true",
        ],
        &["-D", "deploy.skip=true", "--define", "exec.skip=a:b"],
        &[
            "-Dmessage=hello world",
            "-Dgoal=exec:exec",
            "--also-make",
            "--also-make-dependents",
            "--activate-profiles=ci",
            "--debug",
        ],
    ] {
        assert_eq!(denied(arguments), None, "{arguments:?}");
    }
}
