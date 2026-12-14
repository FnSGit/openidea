//! Native host background XML index for the dependency jars a project resolved.

use super::build_graph::BuildGraph;
use ide_core::Pos;
use ide_plugin::{BuildArtifact, HostError, TextMatch, TextQuery, TextSearch};
use ide_vfs::{EntryKind, read_archive_dir, read_archive_entry};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MAX_ARTIFACTS: usize = 256;
const MAX_ENTRIES: usize = 10_000;
const MAX_ENTRY_BYTES: u64 = 16 << 20;
const MAX_PROJECT_BYTES: usize = 32 << 20;
const MAX_RESULT_BYTES: usize = 32 << 20;
const MAX_LINE_CHARS: usize = 4096;
const CACHE_VERSION: u32 = 2;
const MAX_PROJECTS: usize = 4;
/// How long a project's jar index serves queries before a new dependency
/// analysis may look for changes.
const REFRESH_AFTER: Duration = Duration::from_secs(60);

fn artifact_key(path: &str) -> String {
    blake3::hash(path.as_bytes()).to_hex().to_string()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ArtifactStamp {
    path: String,
    stamp: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CachedEntry {
    artifact: String,
    entry: String,
    text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CachedArtifact {
    stamp: String,
    entries: Vec<CachedEntry>,
    bytes: usize,
}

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

    fn is_default(&self) -> bool {
        self.artifacts.is_empty() && self.bytes == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshState {
    Idle,
    Running,
}

struct Refresh {
    generation: u64,
    state: RefreshState,
    handle: Option<JoinHandle<()>>,
}

struct ProjectState {
    index: Arc<CachedIndex>,
    loaded: bool,
    requested: Vec<ArtifactStamp>,
    refresh: Refresh,
    generation: u64,
    last_used: u64,
}

struct Inner {
    projects: BTreeMap<PathBuf, ProjectState>,
    /// When the plugins last asked for a refresh of each project's jars: the
    /// dependency analysis behind it is too slow to run on a provider call.
    refreshed_at: BTreeMap<PathBuf, Instant>,
    cache_dir: PathBuf,
    next_generation: u64,
    next_used: u64,
    #[cfg(test)]
    read_gate: Option<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>,
}

/// Background index of XML text in the resolved dependency jars. Queries read
/// immutable snapshots; scanning and disk I/O happen off the query path.
#[derive(Clone)]
pub struct LibraryIndexer {
    inner: Arc<RwLock<Inner>>,
}

impl LibraryIndexer {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Inner {
                projects: BTreeMap::new(),
                refreshed_at: BTreeMap::new(),
                cache_dir,
                next_generation: 1,
                next_used: 1,
                #[cfg(test)]
                read_gate: None,
            })),
        }
    }

    /// Schedules a refresh from already resolved artifacts. Single-flight per
    /// project: identical stamps never start a second scan.
    pub fn refresh_artifacts(&self, root: &Path, artifacts: &[BuildArtifact]) -> Result<(), HostError> {
        if artifacts.len() > MAX_ARTIFACTS {
            return Err(HostError::Invalid(format!("too many artifacts: at most {MAX_ARTIFACTS}")));
        }
        let requested: Vec<ArtifactStamp> =
            artifacts.iter().map(|a| ArtifactStamp { path: a.path.clone(), stamp: a.stamp.clone() }).collect();
        let cache_file = self.cache_file(root);
        let generation = {
            let mut inner = self.inner.write();
            let (generation, used) = (inner.next_generation, inner.next_used);
            inner.next_generation += 1;
            inner.next_used += 1;
            let state = inner.projects.entry(root.to_path_buf()).or_insert_with(|| ProjectState {
                index: Arc::new(CachedIndex::default()),
                loaded: false,
                requested: Vec::new(),
                refresh: Refresh { generation: 0, state: RefreshState::Idle, handle: None },
                generation: 0,
                last_used: used,
            });
            state.last_used = used;
            if state.requested == requested {
                return Ok(());
            }
            state.requested = requested.clone();
            state.generation = generation;
            if let Some(handle) = state.refresh.handle.take() {
                drop(handle);
            }
            state.refresh = Refresh { generation, state: RefreshState::Running, handle: None };
            generation
        };

        let indexer = self.clone();
        let thread_root = root.to_path_buf();
        let previous = self.snapshot(root);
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
                indexer.run_refresh(thread_root, requested, previous, generation, cache_file)
            })
            .map_err(|e| {
                let mut inner = self.inner.write();
                if let Some(state) = inner.projects.get_mut(root)
                    && state.generation == generation
                {
                    state.refresh.state = RefreshState::Idle;
                    state.requested.clear();
                }
                HostError::Failed(format!("library index: {e}"))
            })?;
        let mut inner = self.inner.write();
        if let Some(state) = inner.projects.get_mut(root)
            && state.refresh.generation == generation
        {
            state.refresh.handle = Some(handle);
        }
        drop(inner);
        self.evict_if_needed();
        Ok(())
    }

    /// Resolves artifacts first, then schedules the native scan.
    pub fn refresh(
        &self,
        root: &Path,
        graph: &BuildGraph,
        settings: &ide_core::settings::Settings,
    ) -> Result<(), HostError> {
        let artifacts = super::build_artifacts::resolve(root, graph, settings)?;
        self.refresh_artifacts(root, &artifacts)
    }

    fn run_refresh(
        &self,
        root: PathBuf,
        requested: Vec<ArtifactStamp>,
        previous: Option<Arc<CachedIndex>>,
        generation: u64,
        cache_file: PathBuf,
    ) {
        if self.is_superseded(&root, generation) {
            self.finish_refresh(&root, generation);
            return;
        }
        // Loading and scanning happen on the worker, off the data lock.
        let cache_loaded = load_index(&cache_file, &root).map(Arc::new);
        let previous = cache_loaded.or(previous);
        let result = build_index(&root, &requested, previous.as_deref());
        if self.is_superseded(&root, generation) {
            self.finish_refresh(&root, generation);
            return;
        }
        let index = match result {
            Ok(index) => Arc::new(index),
            Err(_) => {
                self.finish_refresh(&root, generation);
                return;
            }
        };
        // Serialization and disk I/O must not hold the data lock.
        if fs::create_dir_all(cache_file.parent().unwrap_or(Path::new("."))).is_ok() {
            let _ = write_index(&cache_file, &index);
        }
        let project_closed = {
            let mut inner = self.inner.write();
            match inner.projects.get_mut(&root) {
                Some(state) if state.generation == generation => {
                    state.index = index;
                    state.loaded = true;
                    state.refresh.state = RefreshState::Idle;
                    state.refresh.handle = None;
                    false
                }
                Some(_) => false, // superseded by a newer generation: keep its cache
                None => true,     // closed: remove the cache we just wrote
            }
        };
        if project_closed {
            let _ = fs::remove_file(&cache_file);
        }
    }

    fn is_superseded(&self, root: &Path, generation: u64) -> bool {
        self.inner.read().projects.get(root).is_none_or(|s| s.generation != generation)
    }

    fn finish_refresh(&self, root: &Path, generation: u64) {
        let mut inner = self.inner.write();
        if let Some(state) = inner.projects.get_mut(root)
            && state.generation == generation
        {
            state.refresh.state = RefreshState::Idle;
            state.refresh.handle = None;
        }
    }

    fn cache_file(&self, root: &Path) -> PathBuf {
        self.inner.read().cache_dir.join(format!("{}.json", artifact_key(&root.to_string_lossy())))
    }

    /// Returns a cloned immutable snapshot. A never-synced project has no
    /// entry, so a query returns empty and schedules a load asynchronously.
    fn snapshot(&self, root: &Path) -> Option<Arc<CachedIndex>> {
        let mut inner = self.inner.write();
        if !inner.projects.contains_key(root) {
            let used = inner.next_used;
            inner.next_used += 1;
            inner.projects.insert(
                root.to_path_buf(),
                ProjectState {
                    index: Arc::new(CachedIndex::default()),
                    loaded: false,
                    requested: Vec::new(),
                    refresh: Refresh { generation: 0, state: RefreshState::Idle, handle: None },
                    generation: 0,
                    last_used: used,
                },
            );
        }
        let used = inner.next_used;
        inner.next_used += 1;
        let state = inner.projects.get_mut(root)?;
        state.last_used = used;
        let index = state.index.clone();
        drop(inner);
        self.evict_if_needed();
        Some(index)
    }

    /// Searches the last completed snapshot. Resolving the project's jars to
    /// keep it fresh is the caller's business, off the query path: that
    /// analysis outlasts a provider call.
    pub fn search_classpath_text(&self, root: &Path, query: &TextQuery, limit: u32) -> Result<TextSearch, HostError> {
        if limit == 0 {
            return Ok(TextSearch::default());
        }
        let matcher = Matcher::new(query)?;
        let index = self.snapshot(root).unwrap_or_default();
        let (matches, hit) = match_index(&index, &matcher, limit);
        Ok(TextSearch { matches, limit_hit: hit })
    }

    /// Whether a refresh of `root` may be computed now: once per
    /// `REFRESH_AFTER`. The caller then resolves the artifacts and calls
    /// [`Self::refresh_artifacts`] in the background.
    pub fn take_refresh_slot(&self, root: &Path) -> bool {
        let mut inner = self.inner.write();
        let now = Instant::now();
        match inner.refreshed_at.get(root) {
            Some(at) if at.elapsed() < REFRESH_AFTER => false,
            _ => {
                inner.refreshed_at.insert(root.to_path_buf(), now);
                true
            }
        }
    }

    /// A project closed: drop its in-memory index and cache file.
    pub fn project_closed(&self, root: &Path) {
        let file = {
            let mut inner = self.inner.write();
            if let Some(state) = inner.projects.remove(root)
                && state.refresh.state == RefreshState::Running
                && let Some(handle) = state.refresh.handle
            {
                drop(handle);
            }
            inner.cache_dir.join(format!("{}.json", artifact_key(&root.to_string_lossy())))
        };
        let _ = fs::remove_file(file);
    }

    /// Releases the data lock, then evicts least-recently-used projects and
    /// persists their completed snapshots.
    fn evict_if_needed(&self) {
        let victims: Vec<(PathBuf, Arc<CachedIndex>, bool)> = {
            let mut inner = self.inner.write();
            if inner.projects.len() <= MAX_PROJECTS {
                return;
            }
            let mut keys: Vec<(u64, PathBuf)> =
                inner.projects.iter().map(|(root, state)| (state.last_used, root.clone())).collect();
            keys.sort_unstable_by_key(|(used, _)| *used);
            keys.into_iter()
                .take(inner.projects.len() - MAX_PROJECTS)
                .filter_map(|(_, root)| {
                    let state = inner.projects.get(&root)?;
                    if state.refresh.state == RefreshState::Running {
                        return None;
                    }
                    let loaded = state.loaded;
                    inner.projects.remove(&root).map(|state| (root, state.index, loaded))
                })
                .collect()
        };
        if victims.is_empty() {
            return;
        }
        let indexer = self.clone();
        let _ = std::thread::Builder::new().name("plugin-library-index-evict".into()).spawn(move || {
            for (root, index, loaded) in victims {
                if !loaded || index.is_default() {
                    continue;
                }
                let file = indexer.cache_file(&root);
                let _ = write_index(&file, &index);
            }
        });
    }
}

impl std::fmt::Debug for LibraryIndexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LibraryIndexer")
    }
}

fn load_index(path: &Path, root: &Path) -> Option<CachedIndex> {
    let text = fs::read_to_string(path).ok()?;
    let index: CachedIndex = serde_json::from_str(&text).ok()?;
    index.is_valid(root).then_some(index)
}

fn write_index(path: &Path, index: &CachedIndex) -> io::Result<()> {
    let text = serde_json::to_string(index).map_err(io::Error::other)?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

/// Builds a complete index, reusing artifacts whose stamp is unchanged and
/// dropping artifacts no longer resolved.
fn build_index(
    root: &Path,
    requested: &[ArtifactStamp],
    previous: Option<&CachedIndex>,
) -> Result<CachedIndex, HostError> {
    let mut index = CachedIndex {
        version: CACHE_VERSION,
        root: root.to_string_lossy().into_owned(),
        artifacts: BTreeMap::new(),
        bytes: 0,
    };
    let allowed: BTreeSet<&str> = requested.iter().map(|a| a.path.as_str()).collect();
    for artifact in requested {
        let key = artifact_key(&artifact.path);
        if let Some(old) = previous.and_then(|p| p.artifacts.get(&key)).filter(|old| old.stamp == artifact.stamp) {
            index.bytes = index.bytes.saturating_add(old.bytes);
            index.artifacts.insert(key, old.clone());
            continue;
        }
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
                if !child.ends_with(".xml") || entry.size > MAX_ENTRY_BYTES || !allowed.contains(artifact.path.as_str())
                {
                    continue;
                }
                if entries >= MAX_ENTRIES || cached.bytes >= MAX_PROJECT_BYTES {
                    break;
                }
                let (bytes, _) = read_archive_entry(path, &child).map_err(|e| HostError::Failed(e.message))?;
                if bytes.len() as u64 > MAX_ENTRY_BYTES {
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else { continue };
                if cached.bytes + text.len() > MAX_PROJECT_BYTES {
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
        index.artifacts.insert(key, cached);
    }
    Ok(index)
}

fn usable_entry(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.split('/').any(|part| part == "..")
}

enum Matcher {
    Literal { needle: String, case_sensitive: bool, whole_word: bool },
    Regex(regex_lite::Regex),
}

fn is_flag_only_prefix(pattern: &str) -> bool {
    let Some(body) = pattern.strip_prefix("(?") else { return false };
    let Some(end) = body.find(')') else { return false };
    let flags = &body[..end];
    !flags.is_empty() && flags.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'+')
}

impl Matcher {
    fn new(query: &TextQuery) -> Result<Self, HostError> {
        if query.regex {
            let mut pattern = query.pattern.clone();
            if query.whole_word {
                // Only a leading flag-only group such as `(?i)` or `(?i-m)`
                // may be hoisted. Groups like `(?:foo|bar)` and `(?i:foo)`
                // must be wrapped whole, keeping the leading word boundary.
                let (flags, body) = if is_flag_only_prefix(&pattern) {
                    let end = pattern.find(')').unwrap();
                    (pattern[..=end].to_owned(), pattern[end + 1..].to_owned())
                } else {
                    (String::new(), pattern.clone())
                };
                pattern = format!(r"{flags}\b(?:{body})\b");
            }
            if !query.case_sensitive
                && !pattern.starts_with("(?i)")
                && !pattern.starts_with("(?i:")
                && !pattern.starts_with("(?i-")
            {
                pattern = format!("(?i){pattern}");
            }
            let re = regex_lite::Regex::new(&pattern).map_err(|e| HostError::Invalid(format!("invalid regex: {e}")))?;
            Ok(Self::Regex(re))
        } else {
            let needle = if query.case_sensitive { query.pattern.clone() } else { query.pattern.to_ascii_lowercase() };
            if needle.is_empty() {
                return Err(HostError::Invalid("empty query".into()));
            }
            Ok(Self::Literal { needle, case_sensitive: query.case_sensitive, whole_word: query.whole_word })
        }
    }

    fn matches(&self, line: &str) -> Vec<(usize, usize)> {
        match self {
            Self::Literal { needle, case_sensitive, whole_word } => {
                let haystack = if *case_sensitive { line.to_owned() } else { line.to_ascii_lowercase() };
                let mut out = Vec::new();
                let mut from = 0;
                while let Some(rel) = haystack[from..].find(needle) {
                    let start = from + rel;
                    let end = start + needle.len();
                    if !*whole_word || is_word_boundary(&haystack, start, end) {
                        out.push((start, end));
                    }
                    from = if end > start { end } else { end + 1 };
                }
                out
            }
            Self::Regex(re) => re.find_iter(line).map(|m| (m.start(), m.end())).collect(),
        }
    }
}

fn is_word_boundary(line: &str, start: usize, end: usize) -> bool {
    let before = line[..start].chars().next_back();
    let after = line[end..].chars().next();
    !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
}

fn match_index(index: &CachedIndex, matcher: &Matcher, limit: u32) -> (Vec<TextMatch>, bool) {
    let mut out = Vec::new();
    let mut bytes = 0;
    for artifact in index.artifacts.values() {
        for entry in &artifact.entries {
            for (line_no, line) in entry.text.lines().enumerate() {
                for (start, end) in matcher.matches(line) {
                    if out.len() >= limit as usize || bytes + line.len() > MAX_RESULT_BYTES {
                        return (out, true);
                    }
                    bytes += line.len();
                    out.push(TextMatch {
                        location: ide_plugin::Location {
                            path: PathBuf::from(format!("{}!/{}", entry.artifact, entry.entry)),
                            range: ide_core::Range::new(
                                Pos::new(line_no as u32, utf16_col(line, start)),
                                Pos::new(line_no as u32, utf16_col(line, end)),
                            ),
                        },
                        line: clip_line(line),
                    });
                }
            }
        }
    }
    (out, false)
}

fn clip_line(line: &str) -> String {
    if line.chars().count() <= MAX_LINE_CHARS {
        return line.to_owned();
    }
    line.chars().take(MAX_LINE_CHARS).collect()
}

fn utf16_col(line: &str, byte_offset: usize) -> u32 {
    u32::try_from(line[..byte_offset.min(line.len())].chars().map(|c| c.len_utf16()).sum::<usize>()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::time::{Duration, Instant, UNIX_EPOCH};

    fn query(text: &str) -> TextQuery {
        TextQuery { pattern: text.into(), ..TextQuery::default() }
    }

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
        let stamp =
            format!("{}:{}", meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_millis(), meta.len());
        BuildArtifact { path: path.to_string_lossy().into_owned(), stamp }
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
        indexer.refresh_artifacts(&root, std::slice::from_ref(&artifact)).unwrap();
        wait_until(&indexer, &root, true);

        // A query made while the scanner is blocked returns at once, empty.
        let started = Instant::now();
        let pending = indexer.search_classpath_text(&root, &query("com.acme.UserMapper"), 10).unwrap();
        assert!(pending.matches.is_empty());
        assert!(started.elapsed() < Duration::from_millis(500), "query waited for the background scan");

        *gate.0.lock().unwrap() = true;
        gate.1.notify_one();
        wait_until(&indexer, &root, false);

        let found = indexer.search_classpath_text(&root, &query("com.acme.UserMapper"), 10).unwrap();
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
        let missing =
            BuildArtifact { path: tmp.path().join("missing.jar").to_string_lossy().into_owned(), stamp: "9:9".into() };
        indexer.refresh_artifacts(&root, &[missing]).unwrap();
        wait_until(&indexer, &root, false);
        let found = indexer.search_classpath_text(&root, &query("good"), 10).unwrap();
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
        first.refresh_artifacts(&root, std::slice::from_ref(&artifact)).unwrap();
        wait_until(&first, &root, false);
        let second = LibraryIndexer::new(cache);
        let pending = second.search_classpath_text(&root, &query("cached"), 10).unwrap();
        assert!(pending.matches.is_empty(), "the first query does not block on a disk load");
        let cache_file = second.cache_file(&root);
        let previous = second.snapshot(&root);
        {
            let mut inner = second.inner.write();
            let state = inner.projects.get_mut(&root).unwrap();
            state.generation = 1;
            state.requested.push(ArtifactStamp { path: artifact.path.clone(), stamp: artifact.stamp.clone() });
        }
        second.run_refresh(
            root.clone(),
            vec![ArtifactStamp { path: artifact.path, stamp: artifact.stamp }],
            previous,
            1,
            cache_file,
        );
        let found = second.search_classpath_text(&root, &query("cached"), 10).unwrap();
        assert_eq!(found.matches.len(), 1);
    }

    #[test]
    fn a_background_refresh_does_not_block_a_query() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let old = jar(tmp.path(), "mapper.jar", &[("a.xml", "<mapper namespace=\"old\"/>")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, std::slice::from_ref(&old)).unwrap();
        wait_until(&indexer, &root, false);

        // The caller resolved fresh artifacts and started the scan: queries keep
        // serving the completed snapshot until it lands.
        let new = jar(tmp.path(), "mapper.jar", &[("a.xml", "<mapper namespace=\"new\"/>")]);
        let gate = Arc::new((StdMutex::new(false), Condvar::new()));
        indexer.inner.write().read_gate = Some(gate.clone());
        indexer.refresh_artifacts(&root, std::slice::from_ref(&new)).unwrap();
        let started = Instant::now();
        let pending = indexer.search_classpath_text(&root, &query("old"), 10).unwrap();
        assert!(started.elapsed() < Duration::from_millis(500), "query waited for the scheduled scan");
        assert_eq!(pending.matches.len(), 1, "the previous index is served while the scan runs");
        wait_until(&indexer, &root, true);

        *gate.0.lock().unwrap() = true;
        gate.1.notify_one();
        wait_until(&indexer, &root, false);
        let found = indexer.search_classpath_text(&root, &query("new"), 10).unwrap();
        assert_eq!(found.matches.len(), 1);
        let _ = new;
    }
    #[test]
    fn unchanged_artifacts_are_reused_and_deleted_artifacts_drop_from_the_index() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let a = jar(tmp.path(), "a.jar", &[("a.xml", "<mapper namespace=\"alpha\"/>")]);
        let b = jar(tmp.path(), "b.jar", &[("b.xml", "<mapper namespace=\"beta\"/>")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[a.clone(), b.clone()]).unwrap();
        wait_until(&indexer, &root, false);
        let mut a_new = a.clone();
        a_new.stamp = "999999:1".into();
        indexer.refresh_artifacts(&root, &[a_new]).unwrap();
        wait_until(&indexer, &root, false);
        let hits = indexer.search_classpath_text(&root, &query("beta"), 10).unwrap();
        assert!(hits.matches.is_empty(), "b is deleted with a changed: its entries are removed");

        // A new b with the original stamp must be read again; its text is still found.
        indexer.refresh_artifacts(&root, &[a.clone(), b.clone()]).unwrap();
        wait_until(&indexer, &root, false);
        let hits = indexer.search_classpath_text(&root, &query("beta"), 10).unwrap();
        assert_eq!(hits.matches.len(), 1);
    }

    #[test]
    fn a_line_with_two_matches_yields_two_hits_and_whole_word_is_honored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "order order mountain\n")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, std::slice::from_ref(&artifact)).unwrap();
        wait_until(&indexer, &root, false);
        let many = indexer.search_classpath_text(&root, &query("order"), 10).unwrap();
        assert_eq!(many.matches.len(), 2, "both matches on one line are returned");
        let whole = indexer
            .search_classpath_text(
                &root,
                &TextQuery { pattern: "order".into(), whole_word: true, ..TextQuery::default() },
                10,
            )
            .unwrap();
        assert_eq!(whole.matches.len(), 2);
        let prefix = indexer
            .search_classpath_text(
                &root,
                &TextQuery { pattern: "mount".into(), whole_word: true, ..TextQuery::default() },
                10,
            )
            .unwrap();
        assert!(prefix.matches.is_empty(), "whole_word does not match a prefix");
    }

    #[test]
    fn a_long_match_range_refers_to_the_original_line() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let long = format!("{}needle\n", "x".repeat(5000));
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", &long)]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[artifact]).unwrap();
        wait_until(&indexer, &root, false);
        let hits = indexer.search_classpath_text(&root, &query("needle"), 10).unwrap();
        assert_eq!(hits.matches.len(), 1);
        assert_eq!(hits.matches[0].location.range.start.col, 5000);
        assert!(hits.matches[0].line.chars().count() <= 4096, "preview is clipped");
    }
}

#[cfg(test)]
mod fix_round_two_tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    fn query(text: &str) -> TextQuery {
        TextQuery { pattern: text.into(), ..TextQuery::default() }
    }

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
        let stamp =
            format!("{}:{}", meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_millis(), meta.len());
        BuildArtifact { path: path.to_string_lossy().into_owned(), stamp }
    }

    #[test]
    fn first_query_never_loads_the_cache_file_under_the_global_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let cache = root.join(".cache/plugins");
        fs::create_dir_all(&cache).unwrap();
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "<mapper namespace=\"cached\"/>")]);
        let first = LibraryIndexer::new(cache.clone());
        first.refresh_artifacts(&root, std::slice::from_ref(&artifact)).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while first.inner.read().projects.get(&root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until, "refresh did not finish within 10s");
            std::thread::sleep(Duration::from_millis(5));
        }
        let second = LibraryIndexer::new(cache);
        let started = Instant::now();
        let found = second.search_classpath_text(&root, &query("cached"), 10).unwrap();
        assert!(found.matches.is_empty(), "a never-loaded project returns empty immediately");
        assert!(started.elapsed() < Duration::from_millis(500), "first query waited for disk I/O");
    }

    #[test]
    fn an_unchanged_artifact_is_reused_when_another_artifact_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let a = jar(tmp.path(), "a.jar", &[("a.xml", "<mapper namespace=\"alpha\"/>")]);
        let b = jar(tmp.path(), "b.jar", &[("b.xml", "<mapper namespace=\"beta-old\"/>")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[a.clone(), b.clone()]).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while indexer.inner.read().projects.get(&root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until, "refresh did not finish within 10s");
            std::thread::sleep(Duration::from_millis(5));
        }
        let b_new = jar(tmp.path(), "b.jar", &[("b.xml", "<mapper namespace=\"beta-new\"/>")]);
        indexer.refresh_artifacts(&root, &[a.clone(), b_new]).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while indexer.inner.read().projects.get(&root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until, "refresh did not finish within 10s");
            std::thread::sleep(Duration::from_millis(5));
        }
        let old = indexer.search_classpath_text(&root, &query("beta-old"), 10).unwrap();
        assert!(old.matches.is_empty());
        let new = indexer.search_classpath_text(&root, &query("beta-new"), 10).unwrap();
        assert_eq!(new.matches.len(), 1);
        let reused = indexer.search_classpath_text(&root, &query("alpha"), 10).unwrap();
        assert_eq!(reused.matches.len(), 1, "unchanged a.jar is reused, not re-read");
    }

    #[test]
    fn invalid_regex_is_an_error_and_whole_word_wraps_inline_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "FOO foo bar\n")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[artifact]).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while indexer.inner.read().projects.get(&root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until, "refresh did not finish within 10s");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            indexer
                .search_classpath_text(
                    &root,
                    &TextQuery { pattern: "[".into(), regex: true, ..TextQuery::default() },
                    10,
                )
                .is_err()
        );
        let regex = TextQuery { pattern: "(?i)foo".into(), regex: true, whole_word: true, ..TextQuery::default() };
        let hits = indexer.search_classpath_text(&root, &regex, 10).unwrap();
        assert_eq!(hits.matches.len(), 2, "inline flags still work with whole_word");
    }

    #[test]
    fn an_empty_artifact_set_clears_cached_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "<mapper namespace=\"gone\"/>")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[artifact]).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while indexer.inner.read().projects.get(&root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until, "refresh did not finish within 10s");
            std::thread::sleep(Duration::from_millis(5));
        }
        indexer.refresh_artifacts(&root, &[]).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while indexer.inner.read().projects.get(&root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until, "refresh did not finish within 10s");
            std::thread::sleep(Duration::from_millis(5));
        }
        let hits = indexer.search_classpath_text(&root, &query("gone"), 10).unwrap();
        assert!(hits.matches.is_empty());
    }
}

#[cfg(test)]
mod fix_round_two_more_tests {
    use super::*;
    use std::io::Write;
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
        let stamp =
            format!("{}:{}", meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_millis(), meta.len());
        BuildArtifact { path: path.to_string_lossy().into_owned(), stamp }
    }

    fn idle(indexer: &LibraryIndexer, root: &Path) {
        let until = Instant::now() + Duration::from_secs(10);
        while indexer.inner.read().projects.get(root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn lru_evicts_old_projects_and_project_closed_removes_the_cache_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache/library-index");
        let indexer = LibraryIndexer::new(cache.clone());
        let mut roots = Vec::new();
        for i in 0..5 {
            let root = tmp.path().join(format!("p{i}"));
            fs::create_dir_all(&root).unwrap();
            let artifact = jar(tmp.path(), &format!("a{i}.jar"), &[("a.xml", "<mapper/>")]);
            indexer.refresh_artifacts(&root, &[artifact]).unwrap();
            idle(&indexer, &root);
            roots.push(root);
        }
        assert!(indexer.inner.read().projects.len() <= 4, "LRU keeps at most four projects in memory");
        let root = &roots[4];
        let file = cache.join(format!("{}.json", artifact_key(&root.to_string_lossy())));
        assert!(file.exists(), "the newest project's cache file exists");
        indexer.project_closed(root);
        assert!(!file.exists(), "closing a project removes its cache file");
        assert!(!indexer.inner.read().projects.contains_key(root));
    }

    #[test]
    fn result_budget_truncation_sets_limit_hit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "needle needle\n")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[artifact]).unwrap();
        idle(&indexer, &root);
        let found = indexer
            .search_classpath_text(&root, &TextQuery { pattern: "needle".into(), ..TextQuery::default() }, 1)
            .unwrap();
        assert!(found.limit_hit, "a one-match limit over two matches reports limit_hit");
    }
}

#[cfg(test)]
mod fix_round_three_tests {
    use super::*;
    use std::io::Write;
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
        let stamp =
            format!("{}:{}", meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_millis(), meta.len());
        BuildArtifact { path: path.to_string_lossy().into_owned(), stamp }
    }

    fn idle(indexer: &LibraryIndexer, root: &Path) {
        let until = Instant::now() + Duration::from_secs(10);
        while indexer.inner.read().projects.get(root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until, "refresh did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn regex_whole_word_wraps_groups_but_hoists_flag_only_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "foo barfoobar bar FOOBAR\n")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[artifact]).unwrap();
        idle(&indexer, &root);
        let case = |pattern: &str, word: bool| TextQuery {
            pattern: pattern.into(),
            regex: true,
            whole_word: word,
            case_sensitive: true,
            ..TextQuery::default()
        };
        let hits = indexer.search_classpath_text(&root, &case(r"(?:foo|bar)", true), 10).unwrap();
        assert_eq!(hits.matches.len(), 2, "non-capturing group is wrapped as a whole");
        let hits = indexer.search_classpath_text(&root, &case(r"(?i:foo)", true), 10).unwrap();
        assert_eq!(hits.matches.len(), 1, "scoped flag group is wrapped as a whole");
        let hits = indexer.search_classpath_text(&root, &case("(?i)foo", true), 10).unwrap();
        assert_eq!(hits.matches.len(), 1, "flag-only prefix is hoisted and remains case-insensitive");
    }
}

#[cfg(test)]
mod fix_round_four_tests {
    use super::*;
    use std::io::Write;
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
        let stamp =
            format!("{}:{}", meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_millis(), meta.len());
        BuildArtifact { path: path.to_string_lossy().into_owned(), stamp }
    }

    fn query(text: &str) -> TextQuery {
        TextQuery { pattern: text.into(), ..TextQuery::default() }
    }

    fn idle(indexer: &LibraryIndexer, root: &Path) {
        let until = Instant::now() + Duration::from_secs(10);
        while indexer.inner.read().projects.get(root).is_some_and(|s| s.refresh.state == RefreshState::Running) {
            assert!(Instant::now() < until, "refresh did not finish within 10s");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_unchanged_jar_is_reused_even_when_its_file_is_renamed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let a = jar(tmp.path(), "a.jar", &[("a.xml", "<mapper namespace=\"alpha\"/>")]);
        let b = jar(tmp.path(), "b.jar", &[("b.xml", "<mapper namespace=\"beta\"/>")]);
        let indexer = LibraryIndexer::new(root.join(".cache/plugins"));
        indexer.refresh_artifacts(&root, &[a.clone(), b.clone()]).unwrap();
        idle(&indexer, &root);
        // The unchanged jar becomes unreadable, yet its stamp is still sent.
        fs::rename(tmp.path().join("a.jar"), tmp.path().join("a.jar.moved")).unwrap();
        let b_changed = jar(tmp.path(), "b.jar", &[("b.xml", "<mapper namespace=\"beta-new\"/>")]);
        indexer.refresh_artifacts(&root, &[a, b_changed]).unwrap();
        idle(&indexer, &root);
        let reused = indexer.search_classpath_text(&root, &query("alpha"), 10).unwrap();
        assert_eq!(reused.matches.len(), 1, "unchanged a.jar text is reused without rereading its file");
        let changed = indexer.search_classpath_text(&root, &query("beta-new"), 10).unwrap();
        assert_eq!(changed.matches.len(), 1, "the changed jar's new text is indexed");
        let old = indexer.search_classpath_text(&root, &query("namespace=\"beta\""), 10).unwrap();
        assert!(old.matches.is_empty(), "the changed jar's old text is gone");
    }

    #[test]
    fn a_restart_reuses_the_index_through_the_public_refresh_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "<mapper namespace=\"restart\"/>")]);
        let cache = root.join(".cache/plugins");
        let first = LibraryIndexer::new(cache.clone());
        first.refresh_artifacts(&root, std::slice::from_ref(&artifact)).unwrap();
        idle(&first, &root);
        let cache_file = first.cache_file(&root);
        assert!(cache_file.exists(), "the first index was persisted");
        // A restart reuses the recorded stamp even though the jar is gone.
        fs::remove_file(&artifact.path).unwrap();
        let second = LibraryIndexer::new(cache);
        second.refresh_artifacts(&root, &[artifact]).unwrap();
        idle(&second, &root);
        let hits = second.search_classpath_text(&root, &query("restart"), 10).unwrap();
        assert_eq!(hits.matches.len(), 1, "cached XML resolves after the jar is removed");
    }

    #[test]
    fn lru_evicts_unloaded_entries_and_persists_only_loaded_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("library-index");
        let indexer = LibraryIndexer::new(cache.clone());
        let artifact = jar(tmp.path(), "a.jar", &[("a.xml", "<mapper/>")]);
        let mut roots = Vec::new();
        for i in 0..5 {
            let root = tmp.path().join(format!("p{i}"));
            fs::create_dir_all(&root).unwrap();
            indexer.search_classpath_text(&root, &query("none"), 10).unwrap();
            roots.push(root);
        }
        assert!(indexer.inner.read().projects.len() <= MAX_PROJECTS, "LRU bounds even unloaded projects");
        let file = cache.join(format!("{}.json", artifact_key(&roots[0].to_string_lossy())));
        assert!(!file.exists(), "an unloaded default index is never persisted");
        let loaded = tmp.path().join("loaded");
        fs::create_dir_all(&loaded).unwrap();
        indexer.refresh_artifacts(&loaded, &[artifact]).unwrap();
        idle(&indexer, &loaded);
        let loaded_file = cache.join(format!("{}.json", artifact_key(&loaded.to_string_lossy())));
        assert!(loaded_file.exists());
    }
}
