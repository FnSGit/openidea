//! `build.artifacts` and `build.artifact-entries`: the binary jars a project
//! resolved and the entries under them.
//!
//! The jars are the ones the IDE already resolved: the dependencies of the
//! Maven / Gradle model as they lie in the local repositories, plus the
//! packaged jars of the project's own modules. No build tool runs, and
//! nothing outside the resolved jars is read.

use super::build_graph::{BuildGraph, GradleModule};
use ide_build::{GradleDependency, MavenDependency, MavenProject};
use ide_core::settings::Settings;
use ide_plugin::{ArtifactEntry, BuildArtifact, HostError};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Most entries one call returns, whatever the caller asks for.
const MAX_ENTRIES: usize = 10_000;
/// Most bytes of one entry read as text; bigger entries are listed without text.
const MAX_TEXT_BYTES: u64 = 16 << 20;
/// Most bytes of text one call returns, over all its entries.
const MAX_TOTAL_TEXT_BYTES: u64 = 32 << 20;

/// The binary jars the project at `root` resolved, as the IDE last resolved them:
/// the dependencies of its Maven / Gradle model as they lie in the local
/// repositories, and the packaged jars of the modules of its reactor.
pub fn resolve(root: &Path, graph: &BuildGraph, settings: &Settings) -> Result<Vec<BuildArtifact>, HostError> {
    let repo = ide_sdk::apply::maven_local_repository(root, settings).or_else(ide_sdk::apply::default_maven_repository);
    let gradle_home = ide_sdk::apply::setting_path(root, &settings.languages.java.gradle.user_home)
        .or_else(ide_sdk::libraries::gradle_user_home);
    let modules: BTreeMap<String, &MavenProject> = graph.maven.iter().map(|p| (p.key(), p)).collect();
    let mut jars: BTreeSet<PathBuf> = BTreeSet::new();
    // The modules of the reactor the project depends on: their own packaged jar.
    let mut reactor: BTreeSet<&str> = BTreeSet::new();
    for project in &graph.maven {
        for dep in maven_dependencies(&project.dependencies) {
            if !dep.resolved() || dep.kind == "pom" || matches!(dep.scope.as_str(), "import" | "system") {
                continue;
            }
            let Some(version) = dep.version.as_deref().filter(|v| !v.is_empty() && !v.contains("${")) else {
                continue;
            };
            let key = format!("{}:{}", dep.group_id, dep.artifact_id);
            if let Some(module) = modules.get(&key) {
                reactor.insert(module.dir.as_str());
                continue;
            }
            let Some(jar) = repo.as_deref().and_then(|r| {
                ide_sdk::libraries::maven_binary_jar(r, &dep.group_id, &dep.artifact_id, version, classifier(dep))
            }) else {
                continue;
            };
            jars.insert(jar);
        }
    }
    for project in &graph.maven {
        if !reactor.contains(project.dir.as_str()) {
            continue;
        }
        let preferred = format!("{}-{}.jar", project.artifact_id, project.version);
        jars.extend(packaged_jars(&root.join(&project.dir).join("target"), Some(preferred.as_str())));
    }
    // Gradle: the dependencies of the reports the Dependency Analyzer read.
    let gradle_modules: BTreeMap<&str, &GradleModule> = graph.gradle.iter().map(|m| (m.path.as_str(), m)).collect();
    let mut gradle_reactor: BTreeSet<&str> = BTreeSet::new();
    for module in &graph.gradle {
        for report in &module.reports {
            for dep in gradle_dependencies(&report.dependencies) {
                if dep.project {
                    // A module of the build: its own packaged jar, not the cache's.
                    if let Some(project) = gradle_modules.get(dep.name.as_str()) {
                        gradle_reactor.insert(project.dir.as_str());
                    }
                    continue;
                }
                if dep.unresolved || dep.constraint || dep.group.is_empty() {
                    continue;
                }
                let Some(version) = dep.selected.as_deref().or(dep.requested.as_deref()) else { continue };
                let jar = gradle_home
                    .as_deref()
                    .and_then(|h| ide_sdk::libraries::gradle_binary_jar(h, &dep.group, &dep.name, version, None))
                    .or_else(|| {
                        repo.as_deref()
                            .and_then(|r| ide_sdk::libraries::maven_binary_jar(r, &dep.group, &dep.name, version, None))
                    });
                if let Some(jar) = jar {
                    jars.insert(jar);
                }
            }
        }
    }
    for module in &graph.gradle {
        if !gradle_reactor.contains(module.dir.as_str()) {
            continue;
        }
        jars.extend(packaged_jars(&root.join(&module.dir).join("build/libs"), None));
    }
    let mut out: Vec<BuildArtifact> = Vec::new();
    for jar in jars {
        let Some(stamp) = stamp(&jar) else { continue };
        out.push(BuildArtifact { path: jar.to_string_lossy().into_owned(), stamp });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// The entries under the requested artifacts whose entry path matches `glob`,
/// at most `limit` of them. Only the artifacts of `allowed` — the ones the
/// project resolved — may be read.
pub fn entries(
    root: &Path,
    allowed: &[BuildArtifact],
    requested: &[String],
    glob: &str,
    limit: usize,
) -> Result<Vec<ArtifactEntry>, HostError> {
    let matcher = globset::GlobBuilder::new(glob)
        .literal_separator(true)
        .build()
        .map_err(|e| HostError::Invalid(format!("{glob:?}: {e}")))?
        .compile_matcher();
    let limit = limit.min(MAX_ENTRIES);
    let mut out: Vec<ArtifactEntry> = Vec::new();
    let mut text_budget = MAX_TOTAL_TEXT_BYTES;
    for artifact in wanted(root, allowed, requested)? {
        let archive = Path::new(&artifact.path);
        let mut found: Vec<(String, u64)> = Vec::new();
        collect(archive, "", &matcher, limit - out.len(), &mut found)?;
        for (entry_path, size) in found {
            let text = read_text(archive, &entry_path, size, &mut text_budget);
            out.push(ArtifactEntry { artifact_path: artifact.path.clone(), entry_path, text });
        }
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// The requested artifacts, as they were resolved: a path the project never
/// resolved is refused.
fn wanted<'a>(
    root: &Path,
    allowed: &'a [BuildArtifact],
    requested: &[String],
) -> Result<Vec<&'a BuildArtifact>, HostError> {
    let mut out: Vec<&BuildArtifact> = Vec::new();
    for asked in requested {
        let path = Path::new(asked);
        let absolute = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };
        let Some(artifact) = allowed.iter().find(|a| same_file(&a.path, &absolute)) else {
            return Err(HostError::Invalid(format!("{asked:?} is not a resolved artifact of this project")));
        };
        if !out.iter().any(|a| a.path == artifact.path) {
            out.push(artifact);
        }
    }
    Ok(out)
}

/// Whether two paths name the same file, as spelled or once the links are resolved.
fn same_file(a: &str, b: &Path) -> bool {
    if Path::new(a) == b {
        return true;
    }
    match (dunce::canonicalize(a), dunce::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The files under `dir` of the archive whose path matches, with their size.
fn collect(
    archive: &Path,
    dir: &str,
    matcher: &globset::GlobMatcher,
    limit: usize,
    out: &mut Vec<(String, u64)>,
) -> Result<(), HostError> {
    let entries = ide_vfs::read_archive_dir(archive, dir).map_err(|e| HostError::Failed(e.message))?;
    for entry in entries {
        let path = if dir.is_empty() { entry.name.clone() } else { format!("{dir}/{}", entry.name) };
        if !usable_entry(&path) {
            continue;
        }
        match entry.kind {
            ide_vfs::EntryKind::Dir => {
                if out.len() < limit {
                    collect(archive, &path, matcher, limit, out)?;
                }
            }
            _ => {
                if out.len() >= limit {
                    break;
                }
                if matcher.is_match(&path) {
                    out.push((path, entry.size));
                }
            }
        }
    }
    Ok(())
}

/// An entry path a plugin may read: relative, inside the archive, and named.
fn usable_entry(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.split('/').any(|part| part == "..")
}

/// The text of an entry, when it is UTF-8, small enough on its own, and still
/// within the text budget of the call.
fn read_text(archive: &Path, entry: &str, size: u64, budget: &mut u64) -> Option<String> {
    if size > MAX_TEXT_BYTES {
        return None;
    }
    let (bytes, _) = ide_vfs::read_archive_entry(archive, entry).ok()?;
    if bytes.len() as u64 > MAX_TEXT_BYTES || bytes.len() as u64 > *budget {
        return None;
    }
    *budget -= bytes.len() as u64;
    String::from_utf8(bytes).ok()
}

/// The dependencies of a module and the transitive ones below them.
fn maven_dependencies(deps: &[MavenDependency]) -> Vec<&MavenDependency> {
    let mut out: Vec<&MavenDependency> = Vec::new();
    let mut stack: Vec<&MavenDependency> = deps.iter().collect();
    while let Some(dep) = stack.pop() {
        stack.extend(&dep.children);
        out.push(dep);
    }
    out
}

/// The dependencies of a Gradle report and the transitive ones below them.
fn gradle_dependencies(deps: &[GradleDependency]) -> Vec<&GradleDependency> {
    let mut out: Vec<&GradleDependency> = Vec::new();
    let mut stack: Vec<&GradleDependency> = deps.iter().collect();
    while let Some(dep) = stack.pop() {
        stack.extend(&dep.children);
        out.push(dep);
    }
    out
}

/// The classifier of a dependency's jar (`tests` for a `test-jar`).
fn classifier(dep: &MavenDependency) -> Option<&str> {
    dep.classifier.as_deref().or(match dep.kind.as_str() {
        "test-jar" => Some("tests"),
        _ => None,
    })
}

/// The jars of a build output folder: the preferred one, else all the binary jars.
fn packaged_jars(dir: &Path, preferred: Option<&str>) -> Vec<PathBuf> {
    let mut jars: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".jar") && !n.ends_with("-sources.jar") && !n.ends_with("-javadoc.jar"))
        })
        .collect();
    jars.sort();
    match preferred {
        Some(name) => {
            jars.iter().find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name)).cloned().into_iter().collect()
        }
        None => jars,
    }
}

/// The freshness fingerprint of a jar: `<mtime-ms>:<len>`.
fn stamp(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime =
        meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis()).unwrap_or(0);
    Some(format!("{mtime}:{}", meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ide_build::{GradleReport, Omission};
    use std::io::Write;

    /// The settings of a project with its own local repository and Gradle home.
    fn settings(repo: &Path, gradle_home: &Path) -> Settings {
        let mut settings = Settings::default();
        settings.languages.java.maven.local_repository = repo.to_string_lossy().into_owned();
        settings.languages.java.gradle.user_home = gradle_home.to_string_lossy().into_owned();
        settings
    }

    /// An empty file at `path` (its parents are created).
    fn file(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
    }

    /// A Maven dependency of `artifact` at `version`.
    fn dependency(artifact: &str, version: &str) -> MavenDependency {
        MavenDependency {
            group_id: "com.example".into(),
            artifact_id: artifact.into(),
            version: Some(version.into()),
            kind: "jar".into(),
            scope: "compile".into(),
            ..Default::default()
        }
    }

    /// The project of the tests: a Maven reactor, a Gradle build and the
    /// repositories their dependencies lie in.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, BuildGraph, Settings) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&repo.join("com/example/mapper/1.0/mapper-1.0.jar"));
        file(&repo.join("com/example/mapper/1.0/mapper-1.0-tests.jar"));
        file(&repo.join("com/example/mapper/1.0/mapper-1.0-sources.jar"));
        file(&repo.join("com/example/lib/1.0-SNAPSHOT/lib-1.0-SNAPSHOT.jar"));
        file(&gradle_home.join("caches/modules-2/files-2.1/org.yaml/snakeyaml/2.2/abcdef/snakeyaml-2.2.jar"));
        file(&root.join("core/target/core-1.0.jar"));
        file(&root.join("core/target/core-1.0-sources.jar"));

        let mut mapper = dependency("mapper", "1.0");
        mapper.classifier = Some("tests".into());
        let mut lib = dependency("lib", "1.0-SNAPSHOT");
        lib.children = vec![MavenDependency { omitted: Some(Omission::Conflict), ..dependency("omitted", "1.0") }];
        let app = MavenProject {
            group_id: "com.example".into(),
            artifact_id: "app".into(),
            version: "1.0".into(),
            dir: String::new(),
            dependencies: vec![mapper, dependency("mapper", "1.0"), lib, dependency("core", "1.0")],
            ..Default::default()
        };
        let core = MavenProject {
            group_id: "com.example".into(),
            artifact_id: "core".into(),
            version: "1.0".into(),
            dir: "core".into(),
            ..Default::default()
        };
        let snakeyaml = GradleDependency {
            group: "org.yaml".into(),
            name: "snakeyaml".into(),
            requested: Some("2.2".into()),
            ..Default::default()
        };
        let report = GradleReport {
            project: ":web".into(),
            configuration: "runtimeClasspath".into(),
            dependencies: vec![snakeyaml],
        };
        let graph = BuildGraph {
            maven: vec![app, core],
            gradle: vec![GradleModule { path: ":web".into(), dir: "web".into(), reports: vec![report] }],
        };
        let settings = settings(&repo, &gradle_home);
        (tmp, root, repo, gradle_home, graph, settings)
    }

    #[test]
    fn the_resolved_jars_are_listed_with_their_stamp() {
        let (_tmp, root, _repo, _gradle_home, graph, settings) = fixture();
        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
        assert!(paths.iter().any(|p| p.ends_with("mapper-1.0.jar")), "{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("mapper-1.0-tests.jar")), "{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("lib-1.0-SNAPSHOT.jar")), "{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("snakeyaml-2.2.jar")), "{paths:?}");
        // The packaged jar of the module of the reactor.
        assert!(paths.iter().any(|p| p.ends_with("core-1.0.jar")), "{paths:?}");
        // Sources jars are not dependencies.
        assert!(!paths.iter().any(|p| p.ends_with("-sources.jar")), "{paths:?}");
        assert!(artifacts.iter().all(|a| !a.stamp.is_empty()));
    }

    #[test]
    fn a_dependency_the_project_never_resolved_is_not_listed() {
        let (_tmp, root, _repo, _gradle_home, mut graph, settings) = fixture();
        graph.maven[0].dependencies.push(dependency("absent", "1.0"));
        let artifacts = resolve(&root, &graph, &settings).unwrap();
        assert!(!artifacts.iter().any(|a| a.path.ends_with("absent-1.0.jar")));
    }

    #[test]
    fn the_entries_of_a_jar_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, bytes) in [
            ("com/acme/UserMapper.xml", b"<mapper/>".as_slice()),
            ("com/acme/UserMapper.class", &[0xca, 0xfe, 0xba, 0xbe][..]),
            ("../escape.xml", b"<escape/>".as_slice()),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
        let allowed = vec![BuildArtifact { path: jar.to_string_lossy().into_owned(), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[jar.to_string_lossy().into_owned()], "**/*.xml", 100).unwrap();
        let paths: Vec<&str> = found.iter().map(|e| e.entry_path.as_str()).collect();
        assert!(paths.contains(&"com/acme/UserMapper.xml"), "{paths:?}");
        // No entry path leaves the archive.
        assert!(paths.iter().all(|p| !p.starts_with('/') && !p.split('/').any(|part| part == "..")), "{paths:?}");
        let xml = found.iter().find(|e| e.entry_path == "com/acme/UserMapper.xml").unwrap();
        assert_eq!(xml.text.as_deref(), Some("<mapper/>"));
        assert_eq!(xml.artifact_path, allowed[0].path);

        // A binary entry has no text.
        let classes = entries(tmp.path(), &allowed, &[jar.to_string_lossy().into_owned()], "**/*.class", 100).unwrap();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].text, None);
    }

    #[test]
    fn only_the_resolved_artifacts_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        std::fs::write(&jar, b"").unwrap();
        let allowed = vec![BuildArtifact { path: jar.to_string_lossy().into_owned(), stamp: "1:2".into() }];

        let other = tmp.path().join("other.jar").to_string_lossy().into_owned();
        let error = entries(tmp.path(), &allowed, &[other], "**/*.xml", 100).unwrap_err();
        assert!(matches!(error, HostError::Invalid(_)), "{error:?}");
    }

    #[test]
    fn the_limit_caps_the_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for name in ["com/acme/A.xml", "com/acme/B.xml"] {
            zip.start_file(name, options).unwrap();
            zip.write_all(b"<mapper/>").unwrap();
        }
        zip.finish().unwrap();
        let allowed = vec![BuildArtifact { path: jar.to_string_lossy().into_owned(), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[jar.to_string_lossy().into_owned()], "**/*.xml", 1).unwrap();
        assert_eq!(found.len(), 1);
        assert!(
            entries(tmp.path(), &allowed, &[jar.to_string_lossy().into_owned()], "**/*.xml", 0).unwrap().is_empty()
        );
    }

    /// A jar whose entries are `count` XML files of `size` bytes each.
    fn jar_of_xml(jar: &Path, count: usize, size: usize) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(jar).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        let body = vec![b'a'; size];
        for i in 0..count {
            zip.start_file(format!("e{i:05}.xml"), options).unwrap();
            zip.write_all(&body).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn an_entry_beyond_the_text_limit_has_no_text() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        // One byte more than the 16 MiB one entry may carry.
        jar_of_xml(&jar, 1, (16 << 20) + 1);
        let allowed = vec![BuildArtifact { path: jar.to_string_lossy().into_owned(), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[jar.to_string_lossy().into_owned()], "**/*.xml", 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, None);
    }

    #[test]
    fn the_text_of_a_call_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        // Three entries of 12 MiB: the first two fit in the 32 MiB of the call,
        // the third does not.
        jar_of_xml(&jar, 3, 12 << 20);
        let allowed = vec![BuildArtifact { path: jar.to_string_lossy().into_owned(), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[jar.to_string_lossy().into_owned()], "**/*.xml", 10).unwrap();
        assert_eq!(found.len(), 3);
        assert!(found[0].text.is_some());
        assert!(found[1].text.is_some());
        assert_eq!(found[2].text, None);
        let total: usize = found.iter().filter_map(|e| e.text.as_ref().map(|t| t.len())).sum();
        assert!(total <= (32 << 20), "{total}");
    }

    #[test]
    fn a_call_returns_at_most_ten_thousand_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        jar_of_xml(&jar, 10_001, 0);
        let allowed = vec![BuildArtifact { path: jar.to_string_lossy().into_owned(), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[jar.to_string_lossy().into_owned()], "**/*.xml", 20_000).unwrap();
        assert_eq!(found.len(), 10_000);
        // A smaller limit of the caller still wins.
        let fewer = entries(tmp.path(), &allowed, &[jar.to_string_lossy().into_owned()], "**/*.xml", 5).unwrap();
        assert_eq!(fewer.len(), 5);
    }
}
