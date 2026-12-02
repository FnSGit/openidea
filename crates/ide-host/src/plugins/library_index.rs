//! Native host background XML index for the dependency jars a project resolved.

use super::build_graph::BuildGraph;
use ide_core::Pos;
use ide_plugin::{BuildArtifact, HostError, TextMatch, TextQuery, TextSearch};
use ide_vfs::{read_archive_dir, read_archive_entry, EntryKind};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Most artifacts one refresh indexes.
const MAX_ARTIFACTS: usize = 256;
/// Most XML entries one artifact contributes.
const MAX_ENTRIES: usize = 10_000;
/// Largest XML entry read into the cache.
const MAX_ENTRY_BYTES: u64 = 1 << 20;
/// Most XML bytes of one artifact kept in the cache.
const MAX_ARTIFACT_BYTES: usize = 16 << 20;
/// Most XML bytes kept in memory for one project.
const MAX_PROJECT_BYTES: usize = 64 << 20;
/// Most matches one query returns, matching the other text-search API.
const MAX_MATCHES: u32 = 10_000;
/// Most characters of a displayed matching line.
const MAX_LINE_CHARS: usize = 4096;
/// Most projects kept in memory; the others stay on disk until used again.
const MAX_PROJECTS: usize = 4;

/// Version of the cache format; a change invalidates old files.
const CACHE_VERSION: u32 = 1;

/// A stable, encoding-safe identity of an artifact path for file names and keys.
fn artifact_key(path: &str) -> String {
    blake3::hash(path.as_bytes()).to_hex().to_string()
}

/// An artifact and its fingerprint, as the index needs them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ArtifactStamp {
    path: String,
    stamp: String,
}

/// A completed XML entry: where it came from and its text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CachedEntry {
    artifact: String,
    entry: String,
    text: String,
}

/// One artifact's indexed XML, valid only for its stamp.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CachedArtifact {
    stamp: String,
    entries: Vec<CachedEntry>,
    bytes: usize,
}

/// The completed index of one project.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CachedIndex {
    version: u32,
    root: String,
    artifacts: BTreeMap<String, CachedArtifact>,
    bytes: usize,
}

impl CachedIndex {
    fn is_valid(&self, root: &Path) -> bool {
        self.version == CACHE_VERSION && self.root == root.to_string_lossy()
    }
}

/// What a refresh is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshState {
    Idle,
    Running,
}

/// A background refresh: its generation distinguishes it from newer requests.
struct Refresh {
    generation: u64,
    state: RefreshState,
    handle: Option<JoinHandle<()>>,
}

/// One project's in-memory index and its background refresh.
struct ProjectState {
    index: CachedIndex,
    /// Stamp of each artifact when the refresh started.
    requested: Vec<ArtifactStamp>,
    refresh: Refresh,
    generation: u64,
    last_used: u64,
}

struct Inner {
    /// Project root → its state, most recently used last.
    projects: BTreeMap<PathBuf, ProjectState>,
    /// Where the completed indexes are stored, one file per project.
    cache_dir: PathBuf,
    next_generation: u64,
    next_used: u64,
    /// Test hook: gates the background reader to observe non-blocking queries.
    #[cfg(test)]
    read_gate: Option<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>,
}


/// Background XML index of resolved dependency jars.
///
/// Queries read only the completed in-memory index: they never start a scan
/// or wait for one. A refresh runs on a native thread and replaces the index
/// only after all artifacts were read successfully; a failure keeps the last
/// valid index.
#[derive(Clone)]
pub struct LibraryIndexer {
    inner: Arc<RwLock<Inner>>,
}

impl LibraryIndexer {
    /// Creates the index with completed indexes stored under `cache_dir`.
    pub fn new(cache_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Inner {
                projects: BTreeMap::new(),
                cache_dir,
                next_generation: 1,
                next_used: 1,
                #[cfg(test)]
                read_gate: None,
            })),
        }
    }

    /// Schedules a refresh from artifacts the host already resolved. Only
    /// artifact paths and stamps cross into the background thread.
    pub fn refresh_artifacts(&self, root: &Path, artifacts: &[BuildArtifact]) -> Result<(), HostError> {
        if artifacts.len() > MAX_ARTIFACTS {
            return Err(HostError::Invalid(format!("too many artifacts: at most {MAX_ARTIFACTS}")));
        }
        let requested: Vec<ArtifactStamp> = artifacts
            .iter()
            .map(|a| ArtifactStamp { path: a.path.clone(), stamp: a.stamp.clone() })
            .collect();
        let cache_file = self.cache_file(root);
        let generation = {
            let mut inner = self.inner.write();
            let (generation, used) = {
                let generation = inner.next_generation;
                let used = inner.next_used;
                inner.next_generation += 1;
                inner.next_used += 1;
                (generation, used)
            };
            let state = inner.projects.entry(root.to_path_buf()).or_insert_with(|| {
                let index = load_index(&cache_file, root).unwrap_or_default();
                ProjectState {
                    index,
                    requested: Vec::new(),
                    refresh: Refresh { generation: 0, state: RefreshState::Idle, handle: None },
                    generation: 0,
                    last_used: used,
                }
            });
            state.last_used = used;
            if state.requested == requested && state.refresh.state == RefreshState::Idle {
                return Ok(());
            }
            state.requested = requested.clone();
            state.generation = generation;
            if let Some(handle) = state.refresh.handle.take() {
                drop(handle);
            }
            state.refresh = Refresh { generation, state: RefreshState::Running, handle: None };
            inner.trim_projects();
            generation
        };

        let indexer = self.clone();
        let thread_root = root.to_path_buf();
        #[cfg(test)]
        let read_gate = self.inner.read().read_gate.clone();
        let handle = std::thread::Builder::new()
            .name("plugin-library-index".into())
            .spawn(move || {
                #[cfg(test)]
                if let Some(gate) = read_gate {
                    let (lock, condvar) = &*gate;
                    let mut opened = lock.lock().unwrap();
                    while !*opened {
                        opened = condvar.wait(opened).unwrap();
                    }
                }
                indexer.run_refresh(thread_root, requested, generation, cache_file)
            })
            .map_err(|e| HostError::Failed(format!("library index: {e}")))?;
        let mut inner = self.inner.write();
        if let Some(state) = inner.projects.get_mut(root)
            && state.refresh.generation == generation
        {
            state.refresh.handle = Some(handle);
        }
        Ok(())
    }

    /// Schedules a refresh by resolving the artifacts of `root` first. The
    /// resolution uses the IDE's build model; no build tool runs.
    pub fn refresh(
        &self,
        root: &Path,
        graph: &BuildGraph,
        settings: &ide_core::settings::Settings,
    ) -> Result<(), HostError> {
        let artifacts = super::build_artifacts::resolve(root, graph, settings)?;
        self.refresh_artifacts(root, &artifacts)
    }

    /// The thread body: read all artifacts, then publish the complete index.
    /// Every failure is local to this generation and leaves the last index in place.
    fn run_refresh(&self, root: PathBuf, requested: Vec<ArtifactStamp>, generation: u64, cache_file: PathBuf) {
        let result = build_index(&root, &requested);
        let mut inner = self.inner.write();
        let Some(state) = inner.projects.get_mut(&root) else { return };
        if state.generation != generation {
            return;
        }
        state.refresh.state = RefreshState::Idle;
        state.refresh.handle = None;
        if let Ok(index) = result {
            let _ = fs::create_dir_all(cache_file.parent().unwrap_or(Path::new(".")));
            let _ = write_index(&cache_file, &index);
            state.index = index;
        }
    }

    /// Returns the cache file of a project.
    fn cache_file(&self, root: &Path) -> PathBuf {
        self.inner.read().cache_dir.join(format!("{}.json", artifact_key(&root.to_string_lossy())))
    }

    /// Searches the last completed index without waiting for a scan. A cheap
    /// resolution pass compares artifact stamps with the ones the last refresh
    /// started from; a change schedules a background refresh, but the current
    /// in-memory index is returned immediately.
    pub fn search_classpath_text(
        &self,
        root: &Path,
        query: &TextQuery,
        limit: u32,
        current_artifacts: impl FnOnce() -> Option<Vec<BuildArtifact>>,
    ) -> TextSearch {
        if limit == 0 {
            return TextSearch::default();
        }
        let limit = limit.min(MAX_MATCHES);
        let matcher = Matcher::new(query);
        let matches = {
            let mut inner = self.inner.write();
            if !inner.projects.contains_key(root) {
                let cache_file = inner.cache_dir.join(format!("{}.json", artifact_key(&root.to_string_lossy())));
                let index = load_index(&cache_file, root).unwrap_or_default();
                let used = inner.next_used;
                inner.next_used += 1;
                inner.projects.insert(
                    root.to_path_buf(),
                    ProjectState {
                        index,
                        requested: Vec::new(),
                        refresh: Refresh { generation: 0, state: RefreshState::Idle, handle: None },
                        generation: 0,
                        last_used: used,
                    },
                );
            }
            let used = inner.next_used;
            inner.next_used += 1;
            let Some(state) = inner.projects.get_mut(root) else { return TextSearch::default() };
            state.last_used = used;
            let index = state.index.clone();
            let matches = match_index(&index, matcher.as_ref(), limit);
            drop(inner);
            if let Some(artifacts) = current_artifacts()
                && self.stamps_changed(root, &artifacts)
            {
                let _ = self.refresh_artifacts(root, &artifacts);
            }
            matches
        };
        let limit_hit = matches.len() >= limit as usize;
        TextSearch { matches, limit_hit }
    }

    /// Cheap comparison of the current artifact stamps against the last refresh.
    fn stamps_changed(&self, root: &Path, artifacts: &[BuildArtifact]) -> bool {
        let current: Vec<ArtifactStamp> = artifacts
            .iter()
            .map(|a| ArtifactStamp { path: a.path.clone(), stamp: a.stamp.clone() })
            .collect();
        self.inner.read().projects.get(root).is_some_and(|s| s.requested != current)
    }
}

impl std::fmt::Debug for LibraryIndexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LibraryIndexer")
    }
}

impl Inner {
    /// Keeps only the most recently used indexes in memory; the rest stay on disk.
    fn trim_projects(&mut self) {
        while self.projects.len() > MAX_PROJECTS {
            let oldest = self
                .projects
                .iter()
                .min_by_key(|(_, state)| state.last_used)
                .map(|(root, _)| root.clone());
            let Some(root) = oldest else { break };
            if let Some(state) = self.projects.remove(&root)
                && state.refresh.state == RefreshState::Idle
            {
                let file = self.cache_dir.join(format!("{}.json", artifact_key(&root.to_string_lossy())));
                let _ = write_index(&file, &state.index);
            }
        }
    }
}

/// Reads a completed index from disk, validating its version and root.
fn load_index(path: &Path, root: &Path) -> Option<CachedIndex> {
    let text = fs::read_to_string(path).ok()?;
    let index: CachedIndex = serde_json::from_str(&text).ok()?;
    index.is_valid(root).then_some(index)
}

/// Writes an index atomically enough for a restart: a reader either sees the
/// previous file or the complete new one.
fn write_index(path: &Path, index: &CachedIndex) -> io::Result<()> {
    let text = serde_json::to_string(index).map_err(io::Error::other)?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

/// Builds a complete index from every resolved artifact.
fn build_index(root: &Path, requested: &[ArtifactStamp]) -> Result<CachedIndex, HostError> {
    let mut index = CachedIndex {
        version: CACHE_VERSION,
        root: root.to_string_lossy().into_owned(),
        artifacts: BTreeMap::new(),
        bytes: 0,
    };
    let allowed: BTreeSet<&str> = requested.iter().map(|a| a.path.as_str()).collect();
    for artifact in requested {
        let mut cached = CachedArtifact { stamp: artifact.stamp.clone(), entries: Vec::new(), bytes: 0 };
        let path = Path::new(&artifact.path);
        if !path.is_absolute() || !path.is_file() {
            return Err(HostError::Invalid(format!("{} is not a resolved artifact", artifact.path)));
        }
        let mut seen = HashSet::new();
        let mut pending = vec![String::new()];
        let mut entries = 0;
        while let Some(dir) = pending.pop() {
            for entry in read_archive_dir(path, &dir).map_err(|e| HostError::Failed(e.message))? {
                let name = entry.name.clone();
                let child = if dir.is_empty() { name } else { format!("{dir}/{name}") };
                if !usable_entry(&child) || !seen.insert(child.clone()) {
                    continue;
                }
                if matches!(entry.kind, EntryKind::Dir) {
                    pending.push(child);
                    continue;
                }
                if !child.ends_with(".xml") || entry.size > MAX_ENTRY_BYTES || !allowed.contains(artifact.path.as_str()) {
                    continue;
                }
                if entries >= MAX_ENTRIES || cached.bytes >= MAX_ARTIFACT_BYTES {
                    break;
                }
                let (bytes, _) = read_archive_entry(path, &child).map_err(|e| HostError::Failed(e.message))?;
                if bytes.len() as u64 > MAX_ENTRY_BYTES {
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else { continue };
                if cached.bytes + text.len() > MAX_ARTIFACT_BYTES {
                    break;
                }
                cached.bytes += text.len();
                cached.entries.push(CachedEntry { artifact: artifact.path.clone(), entry: child, text });
                entries += 1;
            }
        }
        index.bytes = index.bytes.saturating_add(cached.bytes);
        if index.bytes > MAX_PROJECT_BYTES {
            return Err(HostError::Invalid("the dependency XML index is too large".into()));
        }
        index.artifacts.insert(artifact_key(&artifact.path), cached);
    }
    Ok(index)
}

/// Entry names accepted from an archive: relative and without `..`.
fn usable_entry(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.split('/').any(|part| part == "..")
}

/// A matcher for the text search query, using the same flag names as
/// `workspace.search-text`.
enum Matcher {
    Literal { needle: String, case_sensitive: bool },
    Regex(regex_lite::Regex),
}

impl Matcher {
    fn new(query: &TextQuery) -> Option<Self> {
        if query.regex {
            let mut pattern = query.pattern.clone();
            if !query.case_sensitive {
                pattern = format!("(?i){pattern}");
            }
            regex_lite::Regex::new(&pattern).ok().map(Self::Regex)
        } else {
            let needle = if query.case_sensitive { query.pattern.clone() } else { query.pattern.to_ascii_lowercase() };
            (!needle.is_empty()).then(|| Self::Literal { needle, case_sensitive: query.case_sensitive })
        }
    }

    fn find(&self, line: &str) -> Option<(usize, usize)> {
        match self {
            Self::Literal { needle, case_sensitive } => {
                let haystack = if *case_sensitive { line.to_owned() } else { line.to_ascii_lowercase() };
                haystack.find(needle).map(|start| (start, start + needle.len()))
            }
            Self::Regex(re) => re.find(line).map(|m| (m.start(), m.end())),
        }
    }
}

/// Searches only the completed in-memory entries.
fn match_index(index: &CachedIndex, matcher: Option<&Matcher>, limit: u32) -> Vec<TextMatch> {
    let Some(matcher) = matcher else { return Vec::new() };
    let mut out = Vec::new();
    for artifact in index.artifacts.values() {
        for entry in &artifact.entries {
            for (line_no, line) in entry.text.lines().enumerate() {
                let Some((start, end)) = matcher.find(line) else { continue };
                let line = clip_line(line);
                out.push(TextMatch {
                    location: ide_plugin::Location {
                        path: PathBuf::from(format!("{}!/{}", entry.artifact, entry.entry)),
                        range: ide_core::Range::new(
                            Pos::new(line_no as u32, utf16_col(&line, start)),
                            Pos::new(line_no as u32, utf16_col(&line, end)),
                        ),
                    },
                    line,
                });
                if out.len() >= limit as usize {
                    return out;
                }
            }
        }
    }
    out
}

/// Clips an overlong displayed line without changing its coordinate base.
fn clip_line(line: &str) -> String {
    if line.chars().count() <= MAX_LINE_CHARS {
        return line.to_owned();
    }
    line.chars().take(MAX_LINE_CHARS).collect()
}

/// UTF-16 column of a UTF-8 byte offset in `line`.
fn utf16_col(line: &str, byte_offset: usize) -> u32 {
    u32::try_from(line[..byte_offset.min(line.len())].chars().map(|c| c.len_utf16()).sum::<usize>()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::time::{Duration, Instant, UNIX_EPOCH};

    fn jar(dir: &Path, name: &str, entries: &[(&str, &str)]) -> BuildArtifact {
        let path = dir.join(name);
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, text) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let meta = fs::metadata(&path).unwrap();
        let stamp = format!(
            "{}:{}",
            meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_millis(),
            meta.len()
        );
        BuildArtifact { path: path.to_string_lossy().into_owned(), stamp }
    }

    fn query(text: &str) -> TextQuery {
        TextQuery { pattern: text.into(), ..TextQuery::default() }
    }

    fn wait_until(indexer: &LibraryIndexer, root: &Path, refreshing: bool) {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let state = indexer.inner.read().projects.get(root).unwrap().refresh.state;
            if (state == RefreshState::Running) == refreshing {
                return;
            }
            assert!(Instant::now() < until, "refresh state did not change: {state:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_background_refresh_indexes_a_resolved_jar_and_queries_find_its_namespace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let artifact = jar(
            tmp.path(),
            "mapper.jar",
            &[
                ("com/acme/UserMapper.xml", "<mapper namespace=\"com.acme.UserMapper\">\n</mapper>"),
                ("com/acme/UserMapper.class", "\u{0}binary"),
            ],
        );
        let gate = Arc::new((StdMutex::new(false), Condvar::new()));
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.inner.write().read_gate = Some(gate.clone());
        indexer.refresh_artifacts(&root, &[artifact.clone()]).unwrap();
        wait_until(&indexer, &root, true);

        // A query made while the scanner is blocked returns at once, empty.
        let started = Instant::now();
        let pending = indexer.search_classpath_text(&root, &query("com.acme.UserMapper"), 10, || None);
        assert!(pending.matches.is_empty());
        assert!(started.elapsed() < Duration::from_millis(500), "query waited for the background scan");

        *gate.0.lock().unwrap() = true;
        gate.1.notify_one();
        wait_until(&indexer, &root, false);

        let found = indexer.search_classpath_text(&root, &query("com.acme.UserMapper"), 10, || None);
        assert_eq!(found.matches.len(), 1);
        assert_eq!(
            found.matches[0].location.path,
            PathBuf::from(format!("{}!/com/acme/UserMapper.xml", artifact.path))
        );
        assert_eq!(found.matches[0].line, "<mapper namespace=\"com.acme.UserMapper\">");
    }

    #[test]
    fn a_failed_refresh_keeps_the_previous_valid_index() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let good = jar(tmp.path(), "good.jar", &[("a.xml", "<mapper namespace=\"good\"/>")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[good]).unwrap();
        wait_until(&indexer, &root, false);
        let missing = BuildArtifact {
            path: tmp.path().join("missing.jar").to_string_lossy().into_owned(),
            stamp: "9:9".into(),
        };
        indexer.refresh_artifacts(&root, &[missing]).unwrap();
        wait_until(&indexer, &root, false);
        let found = indexer.search_classpath_text(&root, &query("good"), 10, || None);
        assert_eq!(found.matches.len(), 1);
    }

    #[test]
    fn a_completed_index_is_reused_from_the_project_cache_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "<mapper namespace=\"cached\"/>")]);
        let cache = root.join(".cache/plugins");
        let first = LibraryIndexer::new(cache.clone());
        first.refresh_artifacts(&root, &[artifact.clone()]).unwrap();
        wait_until(&first, &root, false);
        let second = LibraryIndexer::new(cache);
        let found = second.search_classpath_text(&root, &query("cached"), 10, || None);
        assert_eq!(found.matches.len(), 1);
    }

    #[test]
    fn a_changed_artifact_stamp_refreshes_on_query_without_blocking_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let old = jar(tmp.path(), "mapper.jar", &[("a.xml", "<mapper namespace=\"old\"/>")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[old.clone()]).unwrap();
        wait_until(&indexer, &root, false);

        // Replace the jar with new XML but keep the old stamp in the index;
        // the next query supplies the fresh stamp and starts a background scan.
        let new = jar(tmp.path(), "mapper.jar", &[("a.xml", "<mapper namespace=\"new\"/>")]);
        let gate = Arc::new((StdMutex::new(false), Condvar::new()));
        indexer.inner.write().read_gate = Some(gate.clone());
        let started = Instant::now();
        let pending = indexer.search_classpath_text(&root, &query("old"), 10, || Some(vec![new.clone()]));
        assert!(started.elapsed() < Duration::from_millis(500), "query waited for the scheduled scan");
        assert_eq!(pending.matches.len(), 1, "the previous index is served while the scan runs");
        wait_until(&indexer, &root, true);

        *gate.0.lock().unwrap() = true;
        gate.1.notify_one();
        wait_until(&indexer, &root, false);
        let found = indexer.search_classpath_text(&root, &query("new"), 10, || Some(vec![new.clone()]));
        assert_eq!(found.matches.len(), 1);
        let _ = new;
    }
}
