//! Exact coordinates, symlink containment and the derived repository root.

use super::*;

const OUTSIDE_MARKER: &str = "outside-marker-secret";

fn outside_pom(directory: &Path) {
    std::fs::create_dir_all(directory).unwrap();
    std::fs::write(
        directory.join("demo-1.0.pom"),
        format!("<project><description>{OUTSIDE_MARKER}</description></project>"),
    )
    .unwrap();
}

#[test]
fn exact_coordinates_reject_empty_dot_and_separator_segments() {
    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    outside_pom(&outside.path().join("demo/1.0"));
    let index = build_index(&root, 10, 1024);
    let absolute = outside.path().display().to_string().replace('/', ".");
    for coordinate in [
        format!("{absolute}:demo:1.0"),
        ".com.example:demo:1.0".to_owned(),
        "com.example.:demo:1.0".to_owned(),
        "com..example:demo:1.0".to_owned(),
        ".:demo:1.0".to_owned(),
        "com.example:..:1.0".to_owned(),
        "com.example:demo:..".to_owned(),
        "com/example:demo:1.0".to_owned(),
        "com\\example:demo:1.0".to_owned(),
        "com.example:de/mo:1.0".to_owned(),
        "com.example:demo:1.0/".to_owned(),
        "com.example:demo:1.0\\..\\x".to_owned(),
        "com.example:demo:1.0:../../classifier".to_owned(),
        "com.example:demo:1.0:sources".to_owned(),
    ] {
        assert!(
            validate_exact_coordinate(&coordinate).is_err(),
            "{coordinate}"
        );
        let error = index.pom_descriptor(&coordinate).expect_err(&coordinate);
        assert!(!error.to_string().contains(OUTSIDE_MARKER));
        assert!(index.artifact_health(&coordinate).is_err(), "{coordinate}");
    }
    for coordinate in [
        "org.example:demo:1.0",
        "org.example:demo:1.0-SNAPSHOT",
        "org.example-x:demo_y:1.0.0.RELEASE",
    ] {
        validate_exact_coordinate(coordinate).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn exact_artifact_lookups_do_not_follow_symlinks_outside_the_repository() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    outside_pom(&outside.path().join("demo/1.0"));
    std::fs::write(outside.path().join("demo/1.0/demo-1.0-evil.jar"), b"x").unwrap();
    let index = build_index(&root, 10, 1024);

    // Symlinked group directory.
    std::fs::create_dir_all(root.path().join("org")).unwrap();
    symlink(outside.path(), root.path().join("org/example")).unwrap();
    // Symlinked version directory.
    let linked_version = root.path().join("org/linked/demo");
    std::fs::create_dir_all(&linked_version).unwrap();
    symlink(outside.path().join("demo/1.0"), linked_version.join("1.0")).unwrap();
    // Symlinked POM file and jar inside a real artifact directory.
    let real = root.path().join("org/real/demo/1.0");
    std::fs::create_dir_all(&real).unwrap();
    symlink(
        outside.path().join("demo/1.0/demo-1.0.pom"),
        real.join("demo-1.0.pom"),
    )
    .unwrap();
    symlink(
        outside.path().join("demo/1.0/demo-1.0-evil.jar"),
        real.join("demo-1.0-evil.jar"),
    )
    .unwrap();

    for coordinate in [
        "org.example:demo:1.0",
        "org.linked:demo:1.0",
        "org.real:demo:1.0",
    ] {
        let error = index.pom_descriptor(coordinate).expect_err(coordinate);
        assert!(error.is::<ArtifactOutsideRepository>(), "{coordinate}");
        let message = error.to_string();
        assert!(!message.contains(OUTSIDE_MARKER));
        assert!(!message.contains(outside.path().to_str().unwrap()));
    }
    for coordinate in ["org.example:demo:1.0", "org.linked:demo:1.0"] {
        let error = index.artifact_health(coordinate).expect_err(coordinate);
        assert!(error.is::<ArtifactOutsideRepository>(), "{coordinate}");
    }
    // Symlinked files are never listed as artifact files.
    let health = index.artifact_health("org.real:demo:1.0").unwrap();
    assert!(health.found);
    assert!(health.files.is_empty());

    // A missing artifact below a symlinked parent is still rejected, not reported as absent.
    let error = index
        .pom_descriptor("org.example:missing:1.0")
        .expect_err("missing artifact below outward symlink");
    assert!(error.is::<ArtifactOutsideRepository>());
}

#[cfg(unix)]
#[test]
fn exact_artifact_lookups_reject_dangling_symlinks_outside_the_repository() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let index = build_index(&root, 10, 1024);
    let missing_outside = outside.path().join("missing");

    // Dangling group directory symlink.
    std::fs::create_dir_all(root.path().join("org")).unwrap();
    symlink(&missing_outside, root.path().join("org/dangling")).unwrap();
    // Dangling relative POM symlink inside a real artifact directory.
    let real = root.path().join("org/real/demo/1.0");
    std::fs::create_dir_all(&real).unwrap();
    let depth = real.canonicalize().unwrap().components().count() - 1;
    let relative_outside = std::iter::repeat_n("..", depth)
        .collect::<PathBuf>()
        .join(missing_outside.strip_prefix("/").unwrap())
        .join("demo-1.0.pom");
    symlink(&relative_outside, real.join("demo-1.0.pom")).unwrap();
    // Chained dangling symlinks: in-repository hop to an outward dangling link.
    symlink(
        root.path().join("org/dangling"),
        root.path().join("org/chained"),
    )
    .unwrap();

    for coordinate in ["org.dangling:demo:1.0", "org.chained:demo:1.0"] {
        for error in [
            index.pom_descriptor(coordinate).expect_err(coordinate),
            index.artifact_health(coordinate).expect_err(coordinate),
        ] {
            assert!(error.is::<ArtifactOutsideRepository>(), "{coordinate}");
            assert!(!error.to_string().contains(outside.path().to_str().unwrap()));
        }
    }
    let error = index
        .pom_descriptor("org.real:demo:1.0")
        .expect_err("dangling outward POM symlink");
    assert!(error.is::<ArtifactOutsideRepository>());
    assert!(!error.to_string().contains(outside.path().to_str().unwrap()));

    // A dangling symlink that stays inside the repository is still an absent artifact.
    symlink(
        root.path().join("org/nowhere"),
        root.path().join("org/inside"),
    )
    .unwrap();
    assert!(!index.pom_descriptor("org.inside:demo:1.0").unwrap().found);
    assert!(!index.artifact_health("org.inside:demo:1.0").unwrap().found);
}

#[cfg(unix)]
#[test]
fn exact_artifact_lookups_allow_symlinks_that_stay_inside_the_repository() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let real = root.path().join("org/example/demo/1.0");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("demo-1.0.pom"), "<project/>").unwrap();
    symlink(
        root.path().join("org/example"),
        root.path().join("org/alias"),
    )
    .unwrap();
    let index = build_index(&root, 10, 1024);

    assert!(index.pom_descriptor("org.alias:demo:1.0").unwrap().found);
    assert!(!index.pom_descriptor("org.alias:demo:2.0").unwrap().found);
}

fn repository_layout_jars(root: &Path) -> Vec<PathBuf> {
    let jars = [
        root.join("org/example/demo/1.0/demo-1.0.jar"),
        root.join("com/acme/lib/2.0/lib-2.0.jar"),
    ];
    for jar in &jars {
        write_jar(jar, &[("org/example/Main.class", b"x")]);
    }
    jars.to_vec()
}

fn project_with_pom() -> TempDir {
    let project = TempDir::new().unwrap();
    write_module_pom(project.path(), "parent", "3.0");
    project
}

fn index_derived_repository(project: &TempDir, classpath: &[PathBuf]) -> (PathBuf, ScopedIndex) {
    let project_root = project.path().canonicalize().unwrap();
    let root = repository_root::derive_repository_root(classpath, &project_root, None)
        .unwrap()
        .expect("a repository root");
    let scoped = build_reactor_index(Some(&root), project.path(), &["."], classpath);
    (root, scoped)
}

fn indexed_artifacts(scoped: &ScopedIndex) -> BTreeSet<(String, String, String)> {
    scoped
        .index
        .artifacts
        .iter()
        .flat_map(|((group, artifact), versions)| {
            versions
                .iter()
                .map(move |version| (group.clone(), artifact.clone(), version.clone()))
        })
        .collect()
}

fn expected_layout_artifacts() -> BTreeSet<(String, String, String)> {
    [("org.example", "demo", "1.0"), ("com.acme", "lib", "2.0")]
        .map(|(group, artifact, version)| {
            (group.to_owned(), artifact.to_owned(), version.to_owned())
        })
        .into()
}

#[test]
fn symlinked_repository_root_indexes_with_the_coordinates_of_the_real_layout() {
    use std::os::unix::fs::symlink;

    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let real = storage.path().join("store");
    repository_layout_jars(&real);
    // `~/.m2/repository -> store`, and a link whose own name says nothing.
    for link in ["home/.m2/repository", "home/.m2/link"] {
        let link = storage.path().join(link);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&real, &link).unwrap();
        let classpath = repository_layout_jars(&link);

        let (root, scoped) = index_derived_repository(&project, &classpath);

        assert_eq!(root, real.canonicalize().unwrap());
        assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
        assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
    }
}

#[test]
fn symlinked_parent_of_the_repository_root_indexes_without_unindexed_entries() {
    use std::os::unix::fs::symlink;

    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    repository_layout_jars(&storage.path().join("real/m2/repository"));
    symlink(storage.path().join("real"), storage.path().join("link")).unwrap();
    let classpath = repository_layout_jars(&storage.path().join("link/m2/repository"));

    let (_, scoped) = index_derived_repository(&project, &classpath);

    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
}

#[test]
fn repository_root_not_named_repository_is_indexed() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let classpath = repository_layout_jars(&storage.path().join("m2repo"));

    let (root, scoped) = index_derived_repository(&project, &classpath);

    assert_eq!(root, storage.path().join("m2repo").canonicalize().unwrap());
    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
}

#[test]
fn repository_directory_above_the_root_does_not_change_group_ids() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let real = storage.path().join("data/repository/m2/repository");
    let classpath = repository_layout_jars(&real);

    let (root, scoped) = index_derived_repository(&project, &classpath);

    assert_eq!(root, real.canonicalize().unwrap());
    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
}

fn repository_group_segment_jar(root: &Path) -> PathBuf {
    let jar = root.join("org/foo/repository/bar/art/1.0/art-1.0.jar");
    write_jar(&jar, &[("org/foo/repository/bar/A.class", b"x")]);
    jar
}

#[test]
fn a_group_segment_named_repository_does_not_move_the_root() {
    let storage = TempDir::new().unwrap();
    for name in ["m2/repository", "m2/m2repo"] {
        let project = project_with_pom();
        let real = storage.path().join(name);
        let mut classpath = repository_layout_jars(&real);
        classpath.push(repository_group_segment_jar(&real));

        let (root, scoped) = index_derived_repository(&project, &classpath);

        assert_eq!(root, real.canonicalize().unwrap(), "{name}");
        assert!(
            scoped.unindexed.is_empty(),
            "{name}: {:?}",
            scoped.unindexed
        );
        let mut expected = expected_layout_artifacts();
        expected.insert((
            "org.foo.repository.bar".to_owned(),
            "art".to_owned(),
            "1.0".to_owned(),
        ));
        assert_eq!(indexed_artifacts(&scoped), expected, "{name}");
    }
}

#[test]
fn entries_reported_through_a_link_and_through_the_real_path_share_one_root() {
    use std::os::unix::fs::symlink;

    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let real = storage.path().join("store/m2repo");
    let mut classpath = repository_layout_jars(&real);
    symlink(storage.path().join("store"), storage.path().join("links")).unwrap();
    let aliased = storage
        .path()
        .join("links/m2repo/org/example/demo/1.0/demo-1.0.jar");
    classpath[0] = aliased;

    let (root, scoped) = index_derived_repository(&project, &classpath);

    assert_eq!(root, real.canonicalize().unwrap());
    assert!(scoped.unindexed.is_empty(), "{:?}", scoped.unindexed);
    assert_eq!(indexed_artifacts(&scoped), expected_layout_artifacts());
}

#[test]
fn repository_named_directory_above_the_project_is_not_the_root() {
    let storage = TempDir::new().unwrap();
    let project = storage.path().join("repository/project");
    write_module_pom(&project, "parent", "3.0");
    let reactor_output = project.join("target/classes");
    write_class_directory(&reactor_output, &[("org/example/A.class", b"x")]);
    let project = project.canonicalize().unwrap();

    let root =
        repository_root::derive_repository_root(&[project.join("target/classes")], &project, None)
            .unwrap();

    assert_eq!(root, None);
}

#[test]
fn configured_repository_wins_when_an_entry_lies_below_it() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let configured = storage.path().join("configured");
    let classpath = repository_layout_jars(&configured);
    let project_root = project.path().canonicalize().unwrap();

    let root =
        repository_root::derive_repository_root(&classpath, &project_root, Some(&configured))
            .unwrap();

    assert_eq!(root, Some(configured.canonicalize().unwrap()));
}

#[test]
fn files_outside_the_repository_layout_do_not_move_the_derived_root() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let mut classpath = repository_layout_jars(&storage.path().join("m2repo"));
    let system = storage.path().join("opt/lib/system.jar");
    write_jar(&system, &[("x", b"")]);
    classpath.push(system);

    let (root, scoped) = index_derived_repository(&project, &classpath);

    assert_eq!(root, storage.path().join("m2repo").canonicalize().unwrap());
    assert_eq!(
        unindexed_reasons(&scoped),
        vec![(
            "system.jar".to_owned(),
            UnindexedReason::OutsideRepositoryAndReactor
        )]
    );
}

#[test]
fn classpath_mixing_two_local_repositories_names_the_second_root() {
    let project = project_with_pom();
    let storage = TempDir::new().unwrap();
    let first = storage.path().join("one/repository");
    let second = storage.path().join("two/repository");
    let classpath = [
        repository_layout_jars(&first).remove(0),
        repository_layout_jars(&second).remove(0),
    ];
    let project_root = project.path().canonicalize().unwrap();

    let error = repository_root::derive_repository_root(&classpath, &project_root, None)
        .expect_err("two repositories cannot share one root");

    assert_eq!(error.first, first.canonicalize().unwrap());
    assert_eq!(error.second, second.canonicalize().unwrap());
    assert!(
        error
            .to_string()
            .contains(&second.canonicalize().unwrap().display().to_string())
    );
}

#[test]
fn canonicalize_lenient_resolves_links_above_a_missing_file() {
    use std::os::unix::fs::symlink;

    let storage = TempDir::new().unwrap();
    std::fs::create_dir(storage.path().join("real")).unwrap();
    symlink(storage.path().join("real"), storage.path().join("link")).unwrap();

    assert_eq!(
        repository_root::canonicalize_lenient(&storage.path().join("link/missing/file.jar")),
        storage
            .path()
            .canonicalize()
            .unwrap()
            .join("real/missing/file.jar")
    );
    assert_eq!(
        repository_root::canonicalize_lenient(Path::new("relative/missing")),
        PathBuf::from("relative/missing")
    );
}
