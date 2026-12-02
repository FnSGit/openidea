//! API 1.20: the controlled artifact access of the `build` interface.
//!
//! `build.artifacts` lists the resolved binary dependency jars of a project
//! with a freshness fingerprint; `build.artifact-entries` reads the entries
//! under those jars whose path matches a glob. Both need `build.read` and a
//! trusted project.

use openidea_plugin::mock::MockHost;
use openidea_plugin::{ArtifactEntry, BuildArtifact};

/// The project's jar, as the host would answer `build.artifacts`.
fn artifact(path: &str) -> BuildArtifact {
    BuildArtifact { path: path.into(), stamp: "1735689600000:1024".into() }
}

/// The project's jar, as the host would answer `build.artifact-entries`.
fn entry(artifact_path: &str, entry_path: &str, text: Option<&str>) -> ArtifactEntry {
    ArtifactEntry { artifact_path: artifact_path.into(), entry_path: entry_path.into(), text: text.map(str::to_owned) }
}

/// The one open project of the mock host.
fn project() -> openidea_plugin::Project {
    openidea_plugin::host::projects().unwrap().into_iter().next().expect("the mock project")
}

/// The SDK's own API version must match the WIT it ships, or a plugin built
/// with it asks for functions the host does not have.
#[test]
fn the_sdk_targets_the_api_of_its_own_wit() {
    let wit = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/wit/plugin.wit")).unwrap();
    let package = wit
        .lines()
        .find_map(|l| l.trim().strip_prefix("package openidea:plugin@"))
        .expect("the SDK's wit declares no package version");
    let minor = package.trim_end_matches(';').split('.').take(2).collect::<Vec<_>>().join(".");
    assert_eq!(openidea_plugin::API_VERSION, minor, "the SDK targets a different plugin API than its wit");
}

#[test]
fn a_project_lists_its_resolved_artifacts() {
    let mock = MockHost::install().with_capabilities(&["project.read", "build.read"]);
    mock.set_project_root(Some("/p"));
    mock.set_build_artifacts(vec![artifact("/m2/a.jar"), artifact("/m2/b.jar")]);

    let artifacts = project().build_artifacts().unwrap();
    assert_eq!(artifacts.len(), 2);
    assert_eq!(artifacts[0].path, "/m2/a.jar");
    assert_eq!(artifacts[0].stamp, "1735689600000:1024");
}

#[test]
fn a_project_without_artifacts_gets_an_empty_list() {
    let mock = MockHost::install().with_capabilities(&["project.read", "build.read"]);
    mock.set_project_root(Some("/p"));

    assert!(project().build_artifacts().unwrap().is_empty());
}

#[test]
fn artifact_entries_carry_their_text() {
    let mock = MockHost::install().with_capabilities(&["project.read", "build.read"]);
    mock.set_project_root(Some("/p"));
    mock.set_build_artifacts(vec![artifact("/m2/a.jar")]);
    mock.set_build_artifact_entries(vec![
        entry("/m2/a.jar", "com/acme/UserMapper.xml", Some("<mapper/>")),
        entry("/m2/a.jar", "com/acme/UserMapper.class", None),
    ]);

    let entries = project().build_artifact_entries(&["/m2/a.jar".into()], "**/*.xml", 100).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].artifact_path, "/m2/a.jar");
    assert_eq!(entries[0].entry_path, "com/acme/UserMapper.xml");
    assert_eq!(entries[0].text.as_deref(), Some("<mapper/>"));

    // A binary entry has no text.
    let classes = project().build_artifact_entries(&["/m2/a.jar".into()], "**/*.class", 100).unwrap();
    assert_eq!(classes.len(), 1);
    assert_eq!(classes[0].entry_path, "com/acme/UserMapper.class");
    assert_eq!(classes[0].text, None);
}

#[test]
fn only_the_asked_artifacts_are_read() {
    let mock = MockHost::install().with_capabilities(&["project.read", "build.read"]);
    mock.set_project_root(Some("/p"));
    mock.set_build_artifacts(vec![artifact("/m2/a.jar"), artifact("/m2/b.jar")]);
    mock.set_build_artifact_entries(vec![
        entry("/m2/a.jar", "com/acme/A.xml", Some("<a/>")),
        entry("/m2/b.jar", "com/acme/B.xml", Some("<b/>")),
    ]);

    let entries = project().build_artifact_entries(&["/m2/b.jar".into()], "**/*.xml", 100).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].artifact_path, "/m2/b.jar");
    assert_eq!(entries[0].entry_path, "com/acme/B.xml");
}

#[test]
fn an_unresolved_artifact_is_never_read() {
    let mock = MockHost::install().with_capabilities(&["project.read", "build.read"]);
    mock.set_project_root(Some("/p"));
    mock.set_build_artifacts(vec![artifact("/m2/a.jar")]);
    mock.set_build_artifact_entries(vec![
        entry("/m2/a.jar", "com/acme/A.xml", Some("<a/>")),
        entry("/m2/other.jar", "com/acme/Other.xml", Some("<other/>")),
    ]);

    // The host only reads the artifacts it resolved: asking for another path
    // yields no entry of it, not the stored one.
    let entries = project().build_artifact_entries(&["/m2/other.jar".into()], "**/*.xml", 100).unwrap();
    assert!(entries.is_empty());
}

#[test]
fn the_limit_caps_the_entries() {
    let mock = MockHost::install().with_capabilities(&["project.read", "build.read"]);
    mock.set_project_root(Some("/p"));
    mock.set_build_artifacts(vec![artifact("/m2/a.jar")]);
    mock.set_build_artifact_entries(vec![
        entry("/m2/a.jar", "com/acme/A.xml", Some("<a/>")),
        entry("/m2/a.jar", "com/acme/B.xml", Some("<b/>")),
    ]);

    let entries = project().build_artifact_entries(&["/m2/a.jar".into()], "**/*.xml", 1).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].entry_path, "com/acme/A.xml");
    assert!(project().build_artifact_entries(&["/m2/a.jar".into()], "**/*.xml", 0).unwrap().is_empty());
}

#[test]
fn the_artifact_api_needs_the_grant_and_a_trusted_project() {
    let mock = MockHost::install().with_capabilities(&["project.read"]);
    mock.set_project_root(Some("/p"));
    assert!(matches!(project().build_artifacts(), Err(openidea_plugin::Error::Denied(_))));

    let mock = MockHost::install().with_capabilities(&["project.read", "build.read"]);
    mock.set_project_root(Some("/p"));
    mock.set_restricted(true);
    assert!(matches!(project().build_artifacts(), Err(openidea_plugin::Error::Denied(_))));
}
