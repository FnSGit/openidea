//! `build.dependency-artifacts` and `build.artifact-entries`: the binary jars a project
//! resolved and the entries under them.
//!
//! The jars are the ones the IDE already resolved: the dependencies of the
//! Maven / Gradle model as they lie in the local repositories, plus the
//! packaged jars of the project's own modules. No build tool runs, and
//! nothing outside the resolved jars is read.

use super::build_graph::{BuildGraph, MavenModule};
use ide_build::{GradleDependency, MavenDependency};
use ide_core::ipc_path::to_ipc;
use ide_core::settings::Settings;
use ide_plugin::{ArtifactEntry, BuildArtifact, HostError};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Most artifacts one call lists or reads.
pub const MAX_ARTIFACTS: usize = 256;
/// Most entries one call returns, whatever the caller asks for.
const MAX_ENTRIES: usize = 10_000;
/// Most bytes of one entry read as text; bigger entries are listed without text.
const MAX_TEXT_BYTES: u64 = 16 << 20;
/// Most bytes of text one call returns, over all its entries.
const MAX_TOTAL_TEXT_BYTES: u64 = 32 << 20;

/// The binary jars the project at `root` resolved, as the IDE last resolved them:
/// the dependencies of its Maven / Gradle model as they lie in the local
/// repositories, and the packaged jars of the modules of its reactor.
///
/// Every module of the graph brings its own scope: the directory of a module is
/// relative to the root of that scope, and the repository it is looked up in is
/// the one of the settings of that scope. `root` and `settings` are the fallback
/// for a module whose scope the graph does not name.
pub fn resolve(root: &Path, graph: &BuildGraph, settings: &Settings) -> Result<Vec<BuildArtifact>, HostError> {
    let mut jars: BTreeSet<PathBuf> = BTreeSet::new();
    // The modules of the reactor, per scope: two scopes may hold a module of the
    // same name, and they are different modules.
    let modules: BTreeMap<(usize, String), &MavenModule> =
        graph.maven.iter().map(|m| ((m.scope, m.project.key()), m)).collect();
    for module in &graph.maven {
        let scope = scope_of(graph, module.scope, root, settings);
        let repo = ide_sdk::apply::maven_local_repository(&scope.root, scope.settings)
            .or_else(ide_sdk::apply::default_maven_repository);
        for dep in maven_dependencies(&module.project.dependencies) {
            if !dep.resolved() || dep.kind == "pom" || matches!(dep.scope.as_str(), "import" | "system") {
                continue;
            }
            let Some(version) = dep.version.as_deref().filter(|v| !v.is_empty() && !v.contains("${")) else {
                continue;
            };
            let classifier = classifier(dep);
            // A classifier that is not a safe part of a file name, or one of the
            // reserved attachments, names no binary jar of the dependency.
            if classifier.is_some_and(|c| !ide_sdk::libraries::valid_classifier(c)) {
                continue;
            }
            let key = format!("{}:{}", dep.group_id, dep.artifact_id);
            if let Some(reactor) = modules.get(&(module.scope, key)) {
                // A module of the reactor: its own packaged jar, with the
                // classifier the dependency asks for.
                let preferred = jar_file_name(&dep.artifact_id, version, classifier);
                let dir = scope.root.join(&reactor.project.dir);
                jars.extend(packaged_jars(&dir.join("target"), Some(&preferred)));
                continue;
            }
            let jar = repo.as_deref().and_then(|r| {
                ide_sdk::libraries::maven_binary_jar(r, &dep.group_id, &dep.artifact_id, version, classifier)
            });
            if let Some(jar) = jar {
                jars.insert(jar);
                continue;
            }
            // One module opened out of a reactor: its siblings are packaged in
            // the reactor, but not necessarily installed in the repository.
            if graph.maven.len() == 1 {
                let dir = scope.root.join(&module.project.dir);
                jars.extend(sibling_jars(&scope.root, &dir, &dep.artifact_id, version, classifier));
            }
        }
    }
    // Gradle: the dependencies of the reports the Dependency Analyzer read.
    for module in &graph.gradle {
        let scope = scope_of(graph, module.scope, root, settings);
        let gradle_home = ide_sdk::apply::setting_path(&scope.root, &scope.settings.languages.java.gradle.user_home)
            .or_else(ide_sdk::libraries::gradle_user_home);
        let repo = ide_sdk::apply::maven_local_repository(&scope.root, scope.settings)
            .or_else(ide_sdk::apply::default_maven_repository);
        for report in &module.reports {
            for dep in gradle_dependencies(&report.dependencies) {
                // A constraint is not on the classpath, and an unresolved
                // dependency has no jar at all.
                if dep.constraint || dep.unresolved {
                    continue;
                }
                if dep.project {
                    // A module of the build: its own packaged jar. A substituted
                    // project names the project that replaces it.
                    let path = dep.selected.as_deref().unwrap_or(dep.name.as_str());
                    let Some(project) = graph.gradle.iter().find(|g| g.scope == module.scope && g.path == path) else {
                        continue;
                    };
                    jars.extend(packaged_jars(&scope.root.join(&project.dir).join("build/libs"), None));
                    continue;
                }
                if dep.group.is_empty() {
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
    let mut out: Vec<BuildArtifact> = Vec::new();
    for jar in jars {
        let Some(stamp) = stamp(&jar) else { continue };
        out.push(BuildArtifact { path: to_ipc(&jar), stamp });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.truncate(MAX_ARTIFACTS);
    Ok(out)
}

/// The scope of a module: its own, else the one of the requested root.
fn scope_of<'a>(graph: &'a BuildGraph, index: usize, root: &Path, settings: &'a Settings) -> Scope<'a> {
    match graph.scopes.get(index) {
        Some(scope) => Scope { root: scope.root.clone(), settings: &scope.settings },
        None => Scope { root: root.to_path_buf(), settings },
    }
}

/// The root and the settings of a scope.
struct Scope<'a> {
    root: PathBuf,
    settings: &'a Settings,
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
    if requested.len() > MAX_ARTIFACTS {
        return Err(HostError::Invalid(format!("at most {MAX_ARTIFACTS} artifacts may be read at once")));
    }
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
///
/// The size the archive reports is checked before the entry is read, so an
/// exhausted budget costs nothing; only a text that was really decoded is
/// charged to it.
fn read_text(archive: &Path, entry: &str, size: u64, budget: &mut u64) -> Option<String> {
    if size > MAX_TEXT_BYTES || size > *budget {
        return None;
    }
    let (bytes, _) = ide_vfs::read_archive_entry(archive, entry).ok()?;
    if bytes.len() as u64 > MAX_TEXT_BYTES || bytes.len() as u64 > *budget {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    *budget -= text.len() as u64;
    Some(text)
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

/// The jars of a build output folder: the preferred one, else every binary jar
/// of the folder (a build may name its jar differently).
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
        Some(name) => match jars.iter().find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name)) {
            Some(jar) => vec![jar.clone()],
            None => jars,
        },
        None => jars,
    }
}

/// `<artifact>-<version>[-<classifier>].jar`.
fn jar_file_name(artifact: &str, version: &str, classifier: Option<&str>) -> String {
    match classifier {
        Some(classifier) => format!("{artifact}-{version}-{classifier}.jar"),
        None => format!("{artifact}-{version}.jar"),
    }
}

/// The packaged jar of a sibling of the only module of the graph: the reactor
/// root holds the other modules of the build, whose jars may not be installed.
///
/// Only a verified reactor is scanned (its root holds the pom of the build and
/// lies inside the scope), and only the jar of the artifact that was asked for
/// is taken from a sibling: the other jars of a sibling are none of the
/// plugin's business.
fn sibling_jars(
    scope_root: &Path,
    module_dir: &Path,
    artifact: &str,
    version: &str,
    classifier: Option<&str>,
) -> Vec<PathBuf> {
    let Some(reactor) = module_dir.parent() else { return Vec::new() };
    if !reactor.starts_with(scope_root) || !reactor.join("pom.xml").is_file() {
        return Vec::new();
    }
    let preferred = jar_file_name(artifact, version, classifier);
    let mut out: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(reactor).ok().into_iter().flatten().flatten() {
        let path = entry.path();
        if !path.is_dir() || path == module_dir {
            continue;
        }
        if let Some(jar) = sibling_jar(&path.join("target"), artifact, &preferred, classifier.is_some()) {
            out.push(jar);
        }
    }
    out
}

/// The jar of `artifact` in the build output folder of a sibling: the one the
/// coordinates name, or the one the build named after the artifact. The custom
/// name is not used for a classified dependency: it names no classifier.
fn sibling_jar(target: &Path, artifact: &str, preferred: &str, classified: bool) -> Option<PathBuf> {
    let mut jars: Vec<PathBuf> = std::fs::read_dir(target).ok()?.flatten().map(|e| e.path()).collect();
    jars.sort();
    if let Some(jar) = jars.iter().find(|p| p.file_name().and_then(|n| n.to_str()) == Some(preferred)) {
        return Some(jar.clone());
    }
    if classified {
        return None;
    }
    // A build that names its jar differently: the name still carries the artifact.
    jars.iter()
        .find(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(&format!("{artifact}-"))
                    && n.ends_with(".jar")
                    && !n.ends_with("-sources.jar")
                    && !n.ends_with("-javadoc.jar")
                    && !n.ends_with("-tests.jar")
            })
        })
        .cloned()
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
    use super::super::build_graph::{BuildScope, GradleModule};
    use super::*;
    use ide_build::{GradleReport, MavenProject, Omission};
    use std::io::Write;

    /// The settings of a project with its own local repository and Gradle home.
    fn settings(repo: &Path, gradle_home: &Path) -> Settings {
        let mut settings = Settings::default();
        settings.languages.java.maven.local_repository = repo.to_string_lossy().into_owned();
        settings.languages.java.gradle.user_home = gradle_home.to_string_lossy().into_owned();
        settings
    }

    /// A scope of the graph: a root with the settings of that root.
    fn scope(root: &Path, repo: &Path, gradle_home: &Path) -> BuildScope {
        BuildScope { root: root.to_path_buf(), settings: settings(repo, gradle_home) }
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

    /// A Maven module of the reactor.
    fn module(artifact: &str, version: &str, dir: &str, dependencies: Vec<MavenDependency>) -> MavenModule {
        MavenModule {
            project: MavenProject {
                group_id: "com.example".into(),
                artifact_id: artifact.into(),
                version: version.into(),
                dir: dir.into(),
                dependencies,
                ..Default::default()
            },
            scope: 0,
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
        let app = module("app", "1.0", "", vec![mapper, dependency("mapper", "1.0"), lib, dependency("core", "1.0")]);
        let core = module("core", "1.0", "core", Vec::new());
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
            gradle: vec![GradleModule { path: ":web".into(), scope: 0, dir: "web".into(), reports: vec![report] }],
            scopes: vec![scope(&root, &repo, &gradle_home)],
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
    fn the_paths_of_the_artifacts_are_ipc_paths() {
        let (_tmp, root, _repo, _gradle_home, graph, settings) = fixture();
        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let jar = root.join("core/target/core-1.0.jar");
        assert!(artifacts.iter().any(|a| a.path == to_ipc(&jar)), "{:?}", artifacts);
    }

    #[test]
    fn a_dependency_the_project_never_resolved_is_not_listed() {
        let (_tmp, root, _repo, _gradle_home, mut graph, settings) = fixture();
        graph.maven[0].project.dependencies.push(dependency("absent", "1.0"));
        let artifacts = resolve(&root, &graph, &settings).unwrap();
        assert!(!artifacts.iter().any(|a| a.path.ends_with("absent-1.0.jar")));
    }

    #[test]
    fn a_call_lists_at_most_256_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        let dependencies: Vec<MavenDependency> = (0..300)
            .map(|i| {
                file(&repo.join(format!("com/example/dep{i}/1.0/dep{i}-1.0.jar")));
                dependency(&format!("dep{i}"), "1.0")
            })
            .collect();
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "", dependencies)],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        assert_eq!(artifacts.len(), MAX_ARTIFACTS);
    }

    #[test]
    fn more_than_256_artifacts_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let allowed: Vec<BuildArtifact> = (0..MAX_ARTIFACTS + 1)
            .map(|i| BuildArtifact { path: to_ipc(&tmp.path().join(format!("a{i}.jar"))), stamp: "1:2".into() })
            .collect();
        let requested: Vec<String> = allowed.iter().map(|a| a.path.clone()).collect();

        let error = entries(tmp.path(), &allowed, &requested, "**/*.xml", 10).unwrap_err();
        assert!(matches!(error, HostError::Invalid(_)), "{error:?}");
    }

    #[test]
    fn a_reactor_dependency_keeps_its_classifier() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&root.join("core/target/core-1.0.jar"));
        file(&root.join("core/target/core-1.0-tests.jar"));
        let mut tests = dependency("core", "1.0");
        tests.classifier = Some("tests".into());
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "", vec![tests]), module("core", "1.0", "core", Vec::new())],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
        assert!(paths.iter().any(|p| p.ends_with("core-1.0-tests.jar")), "{paths:?}");
        assert!(!paths.iter().any(|p| p.ends_with("core-1.0.jar")), "{paths:?}");
    }

    #[test]
    fn a_build_that_names_its_jar_differently_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&root.join("other/target/other-custom.jar"));
        file(&root.join("other/target/other-1.0-sources.jar"));
        let graph = BuildGraph {
            maven: vec![
                module("app", "1.0", "app", vec![dependency("other", "1.0")]),
                module("other", "1.0", "other", Vec::new()),
            ],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
        assert!(paths.iter().any(|p| p.ends_with("other-custom.jar")), "{paths:?}");
        assert!(!paths.iter().any(|p| p.ends_with("-sources.jar")), "{paths:?}");
    }

    #[test]
    fn a_sibling_of_the_only_module_is_found_when_it_is_packaged() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        // The reactor of the module, and the sibling packaged in it.
        file(&root.join("pom.xml"));
        file(&root.join("sibling/target/sibling-1.0.jar"));
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "app", vec![dependency("sibling", "1.0")])],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
        assert!(paths.iter().any(|p| p.ends_with("sibling-1.0.jar")), "{paths:?}");
    }

    #[test]
    fn the_jars_of_an_unrelated_sibling_are_not_returned() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&root.join("pom.xml"));
        // One sibling holds the jar that was asked for, the other one a jar of
        // its own: that one is none of the plugin's business.
        file(&root.join("sibling/target/sibling-1.0.jar"));
        file(&root.join("other/target/other-2.0.jar"));
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "app", vec![dependency("sibling", "1.0")])],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
        assert!(paths.iter().any(|p| p.ends_with("sibling-1.0.jar")), "{paths:?}");
        assert!(!paths.iter().any(|p| p.ends_with("other-2.0.jar")), "{paths:?}");
    }

    #[test]
    fn a_classified_dependency_only_receives_a_jar_of_that_classifier() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&root.join("pom.xml"));
        // The sibling holds both the jar of the classifier that was asked for
        // and the main jar of the artifact under a name of its own.
        file(&root.join("sibling/target/sibling-1.0-tests.jar"));
        file(&root.join("sibling/target/sibling-custom.jar"));
        let mut tests = dependency("sibling", "1.0");
        tests.classifier = Some("tests".into());
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "app", vec![tests])],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
        assert!(paths.iter().any(|p| p.ends_with("sibling-1.0-tests.jar")), "{paths:?}");
        // The main jar of the sibling is not the jar of the classifier.
        assert!(!paths.iter().any(|p| p.ends_with("sibling-custom.jar")), "{paths:?}");
    }

    #[test]
    fn a_custom_named_sibling_jar_is_not_the_jar_of_a_classifier() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&root.join("pom.xml"));
        // The sibling holds only a custom-named main jar: it is not the jar of
        // the classifier that was asked for.
        file(&root.join("sibling/target/sibling-custom.jar"));
        let mut tests = dependency("sibling", "1.0");
        tests.classifier = Some("tests".into());
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "app", vec![tests])],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        assert!(artifacts.is_empty(), "{artifacts:?}");
    }

    #[test]
    fn a_module_at_the_root_of_its_scope_does_not_scan_outside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        // A jar of the artifact, outside the project: it is not the project's.
        file(&tmp.path().join("outside/target/sibling-1.0.jar"));
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "", vec![dependency("sibling", "1.0")])],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        assert!(artifacts.is_empty(), "{artifacts:?}");
    }

    #[test]
    fn a_reserved_or_invalid_classifier_of_a_reactor_module_has_no_jar() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&root.join("core/target/core-1.0.jar"));
        file(&root.join("core/target/core-1.0-sources.jar"));
        let mut sources = dependency("core", "1.0");
        sources.classifier = Some("sources".into());
        let mut evil = dependency("core", "1.0");
        evil.classifier = Some("../evil".into());
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "", vec![sources, evil]), module("core", "1.0", "core", Vec::new())],
            gradle: Vec::new(),
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        assert!(artifacts.is_empty(), "{artifacts:?}");
    }

    #[test]
    fn a_substituted_gradle_project_resolves_to_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&root.join("core/build/libs/core-1.0.jar"));
        file(&root.join("lib/build/libs/lib-1.0.jar"));
        // `project :lib` is substituted by `project :core`.
        let substituted = GradleDependency {
            project: true,
            name: ":lib".into(),
            selected: Some(":core".into()),
            ..Default::default()
        };
        let report = GradleReport {
            project: ":app".into(),
            configuration: "runtimeClasspath".into(),
            dependencies: vec![substituted],
        };
        let graph = BuildGraph {
            maven: Vec::new(),
            gradle: vec![
                GradleModule { path: ":app".into(), scope: 0, dir: "app".into(), reports: vec![report] },
                GradleModule { path: ":core".into(), scope: 0, dir: "core".into(), reports: Vec::new() },
                GradleModule { path: ":lib".into(), scope: 0, dir: "lib".into(), reports: Vec::new() },
            ],
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
        assert!(paths.iter().any(|p| p.ends_with("core-1.0.jar")), "{paths:?}");
        assert!(!paths.iter().any(|p| p.ends_with("lib-1.0.jar")), "{paths:?}");
    }

    #[test]
    fn an_unresolved_gradle_project_has_no_jar() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let repo = tmp.path().join("repo");
        let gradle_home = tmp.path().join("gradle");
        file(&root.join("core/build/libs/core-1.0.jar"));
        let failed = GradleDependency { project: true, name: ":core".into(), unresolved: true, ..Default::default() };
        let report = GradleReport {
            project: ":app".into(),
            configuration: "runtimeClasspath".into(),
            dependencies: vec![failed],
        };
        let graph = BuildGraph {
            maven: Vec::new(),
            gradle: vec![
                GradleModule { path: ":app".into(), scope: 0, dir: "app".into(), reports: vec![report] },
                GradleModule { path: ":core".into(), scope: 0, dir: "core".into(), reports: Vec::new() },
            ],
            scopes: vec![scope(&root, &repo, &gradle_home)],
        };
        let settings = settings(&repo, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        assert!(artifacts.is_empty(), "{artifacts:?}");
    }

    #[test]
    fn every_scope_keeps_its_own_root_and_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let member = tmp.path().join("member");
        let repo0 = tmp.path().join("repo0");
        let repo1 = tmp.path().join("repo1");
        let gradle_home = tmp.path().join("gradle");
        // The group root resolves its dependency in its own repository.
        file(&repo0.join("com/example/lib/1.0/lib-1.0.jar"));
        // The member resolves its dependency in its own repository.
        file(&repo1.join("com/example/other/1.0/other-1.0.jar"));
        // The reactor of the member holds its module.
        file(&member.join("core/target/core-1.0.jar"));
        // Two Gradle projects of the same path, one per scope.
        file(&root.join("c0/build/libs/core0-1.0.jar"));
        file(&member.join("c1/build/libs/core1-1.0.jar"));

        let project = GradleDependency { project: true, name: ":core".into(), ..Default::default() };
        let report = || GradleReport {
            project: ":app".into(),
            configuration: "runtimeClasspath".into(),
            dependencies: vec![project.clone()],
        };
        let mut svc = module("svc", "1.0", "svc", vec![dependency("other", "1.0"), dependency("core", "1.0")]);
        svc.scope = 1;
        let mut core = module("core", "1.0", "core", Vec::new());
        core.scope = 1;
        let graph = BuildGraph {
            maven: vec![module("app", "1.0", "", vec![dependency("lib", "1.0")]), svc, core],
            gradle: vec![
                GradleModule { path: ":app".into(), scope: 0, dir: "gapp".into(), reports: vec![report()] },
                GradleModule { path: ":core".into(), scope: 0, dir: "c0".into(), reports: Vec::new() },
                GradleModule { path: ":app".into(), scope: 1, dir: "gapp".into(), reports: vec![report()] },
                GradleModule { path: ":core".into(), scope: 1, dir: "c1".into(), reports: Vec::new() },
            ],
            scopes: vec![scope(&root, &repo0, &gradle_home), scope(&member, &repo1, &gradle_home)],
        };
        let settings = settings(&repo0, &gradle_home);

        let artifacts = resolve(&root, &graph, &settings).unwrap();
        let paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
        // The dependency of the group root, in the repository of the group root.
        assert!(paths.iter().any(|p| p.ends_with("lib-1.0.jar")), "{paths:?}");
        // The dependency of the member, in the repository of the member.
        assert!(paths.iter().any(|p| p.ends_with("other-1.0.jar")), "{paths:?}");
        // The reactor of the member, below the root of the member.
        assert!(
            paths.iter().any(|p| p.ends_with("core-1.0.jar") && p.starts_with(member.to_str().unwrap())),
            "{paths:?}"
        );
        // The Gradle project of the same path, in the scope of its own.
        assert!(paths.iter().any(|p| p.ends_with("core0-1.0.jar")), "{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("core1-1.0.jar")), "{paths:?}");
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
        let allowed = vec![BuildArtifact { path: to_ipc(&jar), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*.xml", 100).unwrap();
        let paths: Vec<&str> = found.iter().map(|e| e.entry_path.as_str()).collect();
        assert!(paths.contains(&"com/acme/UserMapper.xml"), "{paths:?}");
        // No entry path leaves the archive.
        assert!(paths.iter().all(|p| !p.starts_with('/') && !p.split('/').any(|part| part == "..")), "{paths:?}");
        let xml = found.iter().find(|e| e.entry_path == "com/acme/UserMapper.xml").unwrap();
        assert_eq!(xml.text.as_deref(), Some("<mapper/>"));
        assert_eq!(xml.artifact_path, allowed[0].path);

        // A binary entry has no text.
        let classes = entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*.class", 100).unwrap();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].text, None);
    }

    #[test]
    fn only_the_resolved_artifacts_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        std::fs::write(&jar, b"").unwrap();
        let allowed = vec![BuildArtifact { path: to_ipc(&jar), stamp: "1:2".into() }];

        let other = to_ipc(&tmp.path().join("other.jar"));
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
        let allowed = vec![BuildArtifact { path: to_ipc(&jar), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*.xml", 1).unwrap();
        assert_eq!(found.len(), 1);
        assert!(entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*.xml", 0).unwrap().is_empty());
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
        let allowed = vec![BuildArtifact { path: to_ipc(&jar), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*.xml", 10).unwrap();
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
        let allowed = vec![BuildArtifact { path: to_ipc(&jar), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*.xml", 10).unwrap();
        assert_eq!(found.len(), 3);
        assert!(found[0].text.is_some());
        assert!(found[1].text.is_some());
        assert_eq!(found[2].text, None);
        let total: usize = found.iter().filter_map(|e| e.text.as_ref().map(|t| t.len())).sum();
        assert!(total <= (32 << 20), "{total}");
    }

    #[test]
    fn a_binary_entry_does_not_spend_the_text_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        // Two binary entries of 12 MiB, then a text entry of 12 MiB: the text
        // entry still fits in the 32 MiB of the call, the binary ones spend
        // nothing.
        zip.start_file("a.bin", options).unwrap();
        zip.write_all(&vec![0xff; 12 << 20]).unwrap();
        zip.start_file("b.bin", options).unwrap();
        zip.write_all(&vec![0xff; 12 << 20]).unwrap();
        zip.start_file("c.xml", options).unwrap();
        zip.write_all(&vec![b'a'; 12 << 20]).unwrap();
        zip.finish().unwrap();
        let allowed = vec![BuildArtifact { path: to_ipc(&jar), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*", 10).unwrap();
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].text, None);
        assert_eq!(found[1].text, None);
        assert_eq!(found[2].text.as_ref().map(|t| t.len()), Some(12 << 20));
    }

    #[test]
    fn a_call_returns_at_most_ten_thousand_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("mapper.jar");
        jar_of_xml(&jar, 10_001, 0);
        let allowed = vec![BuildArtifact { path: to_ipc(&jar), stamp: "1:2".into() }];

        let found = entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*.xml", 20_000).unwrap();
        assert_eq!(found.len(), 10_000);
        // A smaller limit of the caller still wins.
        let fewer = entries(tmp.path(), &allowed, &[to_ipc(&jar)], "**/*.xml", 5).unwrap();
        assert_eq!(fewer.len(), 5);
    }
}
