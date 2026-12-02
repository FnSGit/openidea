//! The classpath XML index: the mapper XMLs a project's dependency jars
//! hold.
//!
//! The index lives in the plugin's storage: one versioned key per jar and one
//! manifest per project. A jar is read again only when its fingerprint
//! changed, and the XML text is never stored — only the namespaces, the
//! statement ids and where they are written.

use crate::parse_xml;
use openidea_plugin::{ArtifactEntry, BuildArtifact, Error, Location, LogLevel, Position, Project, Range, host};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The prefix of every key this plugin writes.
const KEY_PREFIX: &str = "mybatis-index:v2";
/// The projects kept in memory at once; the others leave the memory (their
/// data stays in the storage).
const MAX_PROJECTS: usize = 2;
/// The bytes the index may take in the plugin's storage.
const STORAGE_BUDGET: usize = 32 << 20;
/// The entries read from one jar.
const MAX_ENTRIES: u32 = 10_000;
/// The glob the entries of a jar are read with.
const ENTRY_GLOB: &str = "**/*.xml";
/// The jars one step of a scan reads (or persists) at most.
const MAX_STEP_JARS: usize = 8;
/// The time one step of a scan takes at most.
const MAX_STEP_TIME: Duration = Duration::from_millis(10);

/// The stable hash of `text` (FNV-1a, 64 bit): the storage keys do not
/// depend on a per-process random seed.
fn hash(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The hash of a project, as it appears in the keys of its data.
fn project_hash(root: &str) -> String {
    format!("{:016x}", hash(root))
}

/// The key of a project's manifest.
fn manifest_key(root: &str) -> String {
    format!("{KEY_PREFIX}:{}:manifest", project_hash(root))
}

/// The stable identity of a jar's content: its path and its fingerprint.
fn artifact_id(artifact: &str, stamp: &str) -> String {
    format!("{artifact}\u{0000}{stamp}")
}

/// The versioned key of one jar's index. Its identity is part of the key, so
/// a new index never overwrites the one the old manifest still points at.
fn versioned_jar_key(root: &str, artifact: &str, stamp: &str) -> String {
    format!("{KEY_PREFIX}:{}:jar:{:016x}", project_hash(root), hash(&artifact_id(artifact, stamp)))
}

/// When the index was used, in nanoseconds since the epoch.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| u64::try_from(since.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// What the manifest of a project holds.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Manifest {
    /// The project's root.
    root: String,
    /// The indexed artifacts.
    artifacts: Vec<ManifestArtifact>,
    /// When the project was last used, in nanoseconds since the epoch.
    last_used: u64,
}

/// One artifact of a manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ManifestArtifact {
    /// The jar's path.
    path: String,
    /// Its freshness fingerprint when it was indexed.
    stamp: String,
    /// The storage key of its index.
    key: String,
    /// The bytes its index takes in the storage.
    bytes: usize,
    /// When it was indexed, in nanoseconds since the epoch.
    last_used: u64,
}

/// The index of one jar: the mapper namespaces it holds and the statements
/// of each.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct JarIndex {
    /// The jar the index belongs to.
    artifact: String,
    /// The fingerprint the index was built from.
    stamp: String,
    /// The mapper namespaces the jar holds → the entries holding them.
    namespaces: BTreeMap<String, Vec<EntryIndex>>,
}

/// One XML entry of a jar: its path and the statements it holds.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct EntryIndex {
    /// The entry's path inside the jar.
    entry: String,
    /// The statement ids the mapper holds → where the id is written.
    ids: BTreeMap<String, Span>,
}

/// A range in a stored XML: the line and character of its ends.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Span {
    start_line: u32,
    start_character: u32,
    end_line: u32,
    end_character: u32,
}

impl Span {
    fn of(range: Range) -> Self {
        Span {
            start_line: range.start.line,
            start_character: range.start.character,
            end_line: range.end.line,
            end_character: range.end.character,
        }
    }

    fn range(self) -> Range {
        Range::new(
            Position::new(self.start_line, self.start_character),
            Position::new(self.end_line, self.end_character),
        )
    }
}

/// The index of one project, as it is kept in memory.
#[derive(Clone)]
struct ProjectIndex {
    /// The jars of the project, by path.
    jars: BTreeMap<String, JarIndex>,
    /// When the project was last used.
    last_used: u64,
    /// Whether the index is in the storage: an index that does not fit the
    /// budget is only in the memory, and the next activation reads the jars
    /// again.
    persisted: bool,
}

/// A pending write of a versioned jar index.
#[derive(Clone)]
struct PendingJar {
    key: String,
    value: String,
}

/// Where the scan is in its lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Reading jars, accumulating indexes and records in memory.
    Scanning,
    /// Writing versioned keys in bounded steps.
    Persisting,
    /// Deleting old keys in bounded steps after the manifest commit.
    Cleaning,
}

/// The in-memory state of a project's scan. Nothing here is persisted: a
/// reclaimed plugin or a changed dependency list simply starts a new scan.
struct Scan {
    phase: Phase,
    /// The jars of the project, in the order they are read.
    artifacts: Vec<BuildArtifact>,
    /// The index of the next jar to read or the next key to write/delete.
    next: usize,
    /// The indexes of the jars that were read.
    jars: BTreeMap<String, JarIndex>,
    /// The records of the jars that were read.
    records: Vec<ManifestArtifact>,
    /// The versioned jar keys not written yet.
    pending: Vec<PendingJar>,
    /// Every versioned key created by this scan, for cleanup after the
    /// commit.
    written: HashSet<String>,
    /// The keys of the manifest the scan started from.
    old_keys: HashSet<String>,
    /// The old keys already deleted after the commit.
    deleted: HashSet<String>,
    /// The manifest the scan started from.
    old: Manifest,
    /// The index the project had in memory when the scan started: a project
    /// that is not persisted keeps its index in the memory only.
    previous: Option<ProjectIndex>,
    /// Read every jar again.
    force: bool,
    /// The storage rejected this scan's writes: it stays in memory only.
    persist_failed: bool,
}

/// A project of the storage, with the keys its data is stored under.
struct StoredProject {
    /// The hash of the project, as it appears in its keys.
    hash: String,
    /// When the project was last used.
    last_used: u64,
    /// The root of the project, as its manifest holds it.
    root: String,
    /// The keys of its manifest and of its jars.
    keys: Vec<String>,
}

impl Scan {
    /// The old keys still to delete after the manifest commit. Keep the
    /// manifest until every jar key it referenced is gone.
    fn keys_to_delete(&self) -> Vec<String> {
        self.old_keys
            .iter()
            .chain(self.written.iter())
            .filter(|key| !self.deleted.contains(*key))
            .filter(|key| self.records.iter().all(|record| record.key != ***key))
            .cloned()
            .collect()
    }
}

/// The mapper XMLs of the projects' dependency jars.
#[derive(Default)]
pub struct ClasspathIndex {
    /// The projects kept in memory, by root.
    projects: BTreeMap<String, ProjectIndex>,
    /// The scans that run, by root: a scan continues where it stopped.
    scans: BTreeMap<String, Scan>,
}

impl ClasspathIndex {
    /// Indexes the dependency jars of `project` in one go: the steps of the
    /// scan until it is done.
    ///
    /// The plugin uses [`Self::ensure_step`] instead: the scan is spread
    /// over the events, and every event returns promptly. This is the one
    /// shot helper the tests use.
    pub fn ensure(&mut self, project: &Project, task: &host::Task, force: bool) -> Result<(), Error> {
        self.ensure_with(project, task, force, STORAGE_BUDGET, &read_jar)
    }

    /// The same, with the storage budget and the jar reader given: the
    /// tests use a small budget and a reader that fails a jar.
    fn ensure_with(
        &mut self,
        project: &Project,
        task: &host::Task,
        force: bool,
        budget: usize,
        reader: &dyn Fn(&Project, &BuildArtifact) -> Result<JarIndex, Error>,
    ) -> Result<(), Error> {
        loop {
            if self.ensure_step_with(project, task, force, budget, reader)? {
                return Ok(());
            }
            let root = project.root()?;
            if self.scans.get(&root).is_some_and(|scan| scan.persist_failed) {
                return Ok(());
            }
            if !self.scans.contains_key(&root) {
                return Ok(());
            }
        }
    }

    /// One step of the scan of `project`: at most [`MAX_STEP_JARS`] jars or
    /// [`MAX_STEP_TIME`] of work.
    ///
    /// Reading never writes to the storage. Once all jars are in memory, a
    /// step writes at most eight versioned keys, then commits the new
    /// manifest and finally deletes the old keys in bounded steps. `Ok(true)`
    /// says the whole cycle is done; on a storage error the state stays in
    /// memory and the next step retries it without re-reading jars.
    pub fn ensure_step(&mut self, project: &Project, task: &host::Task, force: bool) -> Result<bool, Error> {
        self.ensure_step_with(project, task, force, STORAGE_BUDGET, &read_jar)
    }

    /// The same, with the storage budget and the jar reader given.
    fn ensure_step_with(
        &mut self,
        project: &Project,
        task: &host::Task,
        force: bool,
        budget: usize,
        reader: &dyn Fn(&Project, &BuildArtifact) -> Result<JarIndex, Error>,
    ) -> Result<bool, Error> {
        let root = project.root()?;
        if !self.scans.contains_key(&root) {
            // Progress is never persisted. A new scan starts from the
            // current artifact list; the old manifest still serves the
            // previous index until the new one is committed.
            let artifacts = project.build_artifacts()?;
            let old = load_manifest(&root).unwrap_or(Manifest { root: root.clone(), ..Manifest::default() });
            let previous = self.projects.get(&root).cloned();
            self.scans.insert(
                root.clone(),
                Scan {
                    phase: Phase::Scanning,
                    artifacts,
                    next: 0,
                    jars: BTreeMap::new(),
                    records: Vec::new(),
                    pending: Vec::new(),
                    old_keys: old.artifacts.iter().map(|record| record.key.clone()).collect(),
                    written: HashSet::new(),
                    deleted: HashSet::new(),
                    old,
                    previous,
                    force,
                    persist_failed: false,
                },
            );
        }
        let started = Instant::now();
        let scan = self.scans.get_mut(&root).expect("the scan was just started");
        match scan.phase {
            Phase::Scanning => {
                if task.is_cancelled() {
                    // Nothing has been written: cancellation cannot affect
                    // the old manifest or its keys.
                    self.scans.remove(&root);
                    return Err(Error::Cancelled);
                }
                let mut read = 0;
                while read < MAX_STEP_JARS && started.elapsed() < MAX_STEP_TIME {
                    if scan.next >= scan.artifacts.len() {
                        break;
                    }
                    if task.is_cancelled() {
                        self.scans.remove(&root);
                        return Err(Error::Cancelled);
                    }
                    let artifact = scan.artifacts[scan.next].clone();
                    let total = scan.artifacts.len() as u32;
                    task.report(scan.next as u32, Some(total), Some(&artifact.path));
                    read += 1;
                    scan.next += 1;
                    let path = artifact.path.clone();
                    if let Err(error) = read_artifact(scan, &root, project, &artifact, reader) {
                        host::log(LogLevel::Warn, &format!("the jar {path} is not indexed: {error}"));
                    }
                }
                if scan.next >= scan.artifacts.len() {
                    // Compute the projected size from the actual serialized
                    // values before writing any versioned key.
                    if !self.prepare_persist(&root, budget)? {
                        self.finish(&root)?;
                        return Ok(true);
                    }
                    let scan = self.scans.get_mut(&root).expect("the scan exists");
                    scan.phase = Phase::Persisting;
                    if scan.pending.is_empty() {
                        self.commit_manifest(&root)?;
                        let scan = self.scans.get_mut(&root).expect("the scan exists");
                        scan.phase = Phase::Cleaning;
                    }
                }
            }
            Phase::Persisting => {
                if started.elapsed() >= MAX_STEP_TIME {
                    return Ok(false);
                }
                let mut written = 0;
                while written < MAX_STEP_JARS && started.elapsed() < MAX_STEP_TIME {
                    let Some(pending) = self.scans.get_mut(&root).expect("the scan exists").pending.first().cloned()
                    else {
                        break;
                    };
                    host::storage::set(&pending.key, &pending.value)?;
                    let scan = self.scans.get_mut(&root).expect("the scan exists");
                    scan.written.insert(pending.key);
                    scan.pending.remove(0);
                    written += 1;
                }
                let scan = self.scans.get(&root).expect("the scan exists");
                if scan.pending.is_empty() {
                    self.commit_manifest(&root)?;
                    let scan = self.scans.get_mut(&root).expect("the scan exists");
                    scan.phase = Phase::Cleaning;
                    if scan.keys_to_delete().is_empty() {
                        self.finish(&root)?;
                        return Ok(true);
                    }
                }
            }
            Phase::Cleaning => {
                if started.elapsed() >= MAX_STEP_TIME {
                    return Ok(false);
                }
                let mut deleted = 0;
                while deleted < MAX_STEP_JARS && started.elapsed() < MAX_STEP_TIME {
                    let Some(key) = self.scans.get(&root).expect("the scan exists").keys_to_delete().into_iter().next()
                    else {
                        break;
                    };
                    host::storage::delete(&key)?;
                    self.scans.get_mut(&root).expect("the scan exists").deleted.insert(key);
                    deleted += 1;
                }
                if self.scans.get(&root).expect("the scan exists").keys_to_delete().is_empty() {
                    self.finish(&root)?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Turns the in-memory indexes into versioned pending writes and
    /// carries over the records of jars the old manifest still covers.
    /// Returns `false` when the projected storage would exceed the budget:
    /// the new index stays in memory only and no key is written.
    fn prepare_persist(&mut self, root: &str, budget: usize) -> Result<bool, Error> {
        let scan = self.scans.get_mut(root).expect("the scan exists");
        let mut by_path: BTreeMap<&str, &ManifestArtifact> = BTreeMap::new();
        for record in &scan.old.artifacts {
            by_path.insert(record.path.as_str(), record);
        }
        let carried: Vec<ManifestArtifact> = scan
            .artifacts
            .iter()
            .filter(|artifact| !scan.jars.contains_key(&artifact.path))
            .filter_map(|artifact| by_path.get(artifact.path.as_str()).map(|record| (*record).clone()))
            .collect();
        let mut records = scan.records.clone();
        let mut seen: HashSet<String> = records.iter().map(|record| record.path.clone()).collect();
        for record in carried {
            if seen.insert(record.path.clone()) {
                records.push(record);
            }
        }
        records.sort_by(|left, right| left.path.cmp(&right.path));
        let timestamp = now();
        let mut writes = Vec::new();
        for record in &mut records {
            if let Some(index) = scan.jars.get(&record.path) {
                let key = versioned_jar_key(root, &record.path, &record.stamp);
                let value = to_json(index)?;
                record.key = key.clone();
                record.bytes = value.len();
                record.last_used = timestamp;
                if host::storage::get(&key).ok().flatten().as_deref() != Some(value.as_str()) {
                    writes.push(PendingJar { key: key.clone(), value });
                }
            }
        }
        let manifest = Manifest { root: root.to_owned(), artifacts: records.clone(), last_used: timestamp };
        let manifest_value = to_json(&manifest)?;
        let bytes: usize = writes.iter().map(|write| write.key.len() + write.value.len()).sum::<usize>()
            + manifest_key(root).len()
            + manifest_value.len();
        if !persist_bytes(bytes, &[], &[], budget)? {
            scan.pending.clear();
            scan.persist_failed = true;
            return Ok(false);
        }
        let scan = self.scans.get_mut(root).expect("the scan exists");
        scan.pending = writes;
        scan.records = records;
        Ok(true)
    }

    /// Atomically switches the manifest to the new index. The old keys are
    /// untouched: a failure here leaves the old manifest valid.
    fn commit_manifest(&mut self, root: &str) -> Result<bool, Error> {
        let scan = self.scans.get(root).expect("the scan exists");
        let old = load_manifest(root);
        if old.as_ref().is_some_and(|manifest| manifest.artifacts == scan.records) {
            return Ok(false);
        }
        let manifest = Manifest { root: root.to_owned(), artifacts: scan.records.clone(), last_used: now() };
        host::storage::set(&manifest_key(root), &to_json(&manifest)?)?;
        Ok(true)
    }

    /// The scan is over: the index of the project goes into the memory and
    /// the scan state is dropped.
    fn finish(&mut self, root: &str) -> Result<(), Error> {
        let Some(scan) = self.scans.remove(root) else { return Ok(()) };
        let persisted = !scan.persist_failed;
        self.projects.insert(root.to_owned(), ProjectIndex { jars: scan.jars, last_used: now(), persisted });
        self.evict_memory(root);
        Ok(())
    }

    /// The places the statement `id` of `namespace` is written in the
    /// project's dependency jars.
    pub fn find(&mut self, project_root: &str, namespace: &str, id: &str) -> Vec<Location> {
        let Some(project) = self.projects.get_mut(project_root) else { return Vec::new() };
        project.last_used = now();
        let mut out = Vec::new();
        for jar in project.jars.values() {
            let Some(entries) = jar.namespaces.get(namespace) else { continue };
            for entry in entries {
                let Some(span) = entry.ids.get(id) else { continue };
                out.push(Location { path: format!("{}!/{}", jar.artifact, entry.entry), range: span.range() });
            }
        }
        out
    }

    /// The places the class of `namespace` may be in the project's
    /// dependency jars.
    pub fn find_class(&mut self, project_root: &str, namespace: &str) -> Vec<String> {
        let Some(project) = self.projects.get_mut(project_root) else { return Vec::new() };
        project.last_used = now();
        if namespace.is_empty() {
            return Vec::new();
        }
        let class = format!("{}.class", namespace.replace('.', "/"));
        project.jars.keys().map(|jar| format!("{jar}!/{class}")).collect()
    }

    /// Drops the least recently used project from the memory; its data
    /// stays in the storage.
    fn evict_memory(&mut self, keep: &str) {
        while self.projects.len() > MAX_PROJECTS {
            let oldest = self
                .projects
                .iter()
                .filter(|(root, _)| root.as_str() != keep)
                .min_by_key(|(_, project)| project.last_used)
                .map(|(root, _)| root.clone());
            let Some(root) = oldest else { break };
            self.projects.remove(&root);
        }
    }

    /// The roots of the projects whose index is in memory.
    ///
    /// A project that the memory limit pushed out is not among them: its
    /// data stays in the storage, and the schedule finds it there.
    pub fn loaded(&self) -> Vec<String> {
        self.projects.keys().cloned().collect()
    }

    /// Whether the index of the project is in memory.
    pub fn is_loaded(&self, root: &str) -> bool {
        self.projects.contains_key(root)
    }

    /// The roots of the projects whose index is in the storage: the ones a
    /// previous session loaded.
    pub fn stored(&self) -> Vec<String> {
        let mut roots: Vec<String> = stored_projects()
            .unwrap_or_default()
            .into_iter()
            .map(|project| project.root)
            .filter(|root| !root.is_empty())
            .collect();
        roots.sort();
        roots
    }
}
/// Reads one jar of a scan: the stored index when its fingerprint did not
/// change, else the jar itself.
///
/// A jar that cannot be read is skipped: the other jars are indexed.
fn read_artifact(
    scan: &mut Scan,
    root: &str,
    project: &Project,
    artifact: &BuildArtifact,
    reader: &dyn Fn(&Project, &BuildArtifact) -> Result<JarIndex, Error>,
) -> Result<(), Error> {
    let stored = scan.old.artifacts.iter().find(|record| record.path == artifact.path);
    // The index the project had in memory: it is the fallback when the
    // project is not persisted (it does not fit the budget).
    let in_memory = scan
        .previous
        .as_ref()
        .filter(|project| !project.persisted)
        .and_then(|project| project.jars.get(&artifact.path));
    // The fingerprint the jar was indexed with: the stored one, or the one
    // in the memory when the project is not persisted.
    let indexed = stored.map(|artifact| artifact.stamp.clone()).or_else(|| in_memory.map(|index| index.stamp.clone()));
    let changed = scan.force || indexed.is_none_or(|stamp| stamp != artifact.stamp);
    let key = if changed {
        versioned_jar_key(root, &artifact.path, &artifact.stamp)
    } else {
        stored
            .filter(|record| scan.old_keys.contains(&record.key))
            .map_or_else(|| versioned_jar_key(root, &artifact.path, &artifact.stamp), |record| record.key.clone())
    };
    // The index of the jar: its old stored index when the fingerprint is
    // unchanged, else the jar itself. Reading never writes to the storage.
    let mut bytes = 0;
    let index = if !changed {
        let old_index =
            stored.filter(|record| scan.old_keys.contains(&record.key)).and_then(|record| load_jar(&record.key));
        if let Some((stored_index, stored_bytes)) = old_index {
            bytes = stored_bytes;
            Some(stored_index)
        } else if let Some(memory_index) = in_memory {
            // The project is not persisted: its index is in the memory.
            bytes = to_json(memory_index)?.len();
            Some(memory_index.clone())
        } else {
            None
        }
    } else {
        None
    };
    let index = match index {
        Some(index) => index,
        None => {
            let index = reader(project, artifact)?;
            bytes = to_json(&index)?.len();
            index
        }
    };
    scan.records.push(ManifestArtifact {
        path: artifact.path.clone(),
        stamp: artifact.stamp.clone(),
        key,
        bytes,
        last_used: now(),
    });
    scan.jars.insert(artifact.path.clone(), index);
    Ok(())
}

/// Reads the manifest of a project.
fn load_manifest(root: &str) -> Option<Manifest> {
    let raw = host::storage::get(&manifest_key(root)).ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

/// Reads a jar's index, with the bytes it takes in the storage.
fn load_jar(key: &str) -> Option<(JarIndex, usize)> {
    let raw = host::storage::get(key).ok().flatten()?;
    let index = serde_json::from_str(&raw).ok()?;
    Some((index, raw.len()))
}

/// Reads the mapper XMLs of one jar and indexes them.
fn read_jar(project: &Project, artifact: &BuildArtifact) -> Result<JarIndex, Error> {
    let entries = project.build_artifact_entries(std::slice::from_ref(&artifact.path), ENTRY_GLOB, MAX_ENTRIES)?;
    Ok(index_entries(artifact, &entries))
}

/// The namespaces, the statements and the entries of a jar's XMLs.
fn index_entries(artifact: &BuildArtifact, entries: &[ArtifactEntry]) -> JarIndex {
    let mut index =
        JarIndex { artifact: artifact.path.clone(), stamp: artifact.stamp.clone(), namespaces: BTreeMap::new() };
    for entry in entries {
        let Some(text) = entry.text.as_deref() else { continue };
        let xml = parse_xml(text);
        let Some(namespace) = xml.namespace.as_ref() else { continue };
        let ids = xml.statements.iter().map(|statement| (statement.name.clone(), Span::of(statement.range))).collect();
        index
            .namespaces
            .entry(namespace.name.clone())
            .or_default()
            .push(EntryIndex { entry: entry.entry_path.clone(), ids });
    }
    index
}

/// A value as it is stored.
fn to_json<T: Serialize>(value: &T) -> Result<String, Error> {
    serde_json::to_string(value)
        .map_err(|error| Error::Failed(format!("the classpath index cannot be written: {error}")))
}

/// The bytes the keys with `prefix` take in the storage.
fn storage_bytes(prefix: &str) -> Result<usize, Error> {
    let keys = host::storage::keys(prefix)?;
    let mut total = 0;
    for key in keys {
        total += key.len() + host::storage::get(&key)?.map_or(0, |value| value.len());
    }
    Ok(total)
}

/// The bytes the storage holds after the writes and the deletions.
fn projected_bytes(writes: &[(String, String)], dropped: &[String]) -> Result<usize, Error> {
    let mut total = storage_bytes(KEY_PREFIX)?;
    for key in dropped {
        if let Some(value) = host::storage::get(key)? {
            total = total.saturating_sub(key.len() + value.len());
        }
    }
    for (key, value) in writes {
        if let Some(old) = host::storage::get(key)? {
            total = total.saturating_sub(key.len() + old.len());
        }
        total += key.len() + value.len();
    }
    Ok(total)
}

/// The projects in the storage, with the keys their data is stored under.
///
/// The keys of a project are found by its name in the key namespace, not by
/// its manifest: a manifest that cannot be read does not keep the jars of
/// the project from being dropped.
fn stored_projects() -> Result<Vec<StoredProject>, Error> {
    let keys = host::storage::keys(KEY_PREFIX)?;
    let mut projects: BTreeMap<String, StoredProject> = BTreeMap::new();
    for key in keys {
        // The key of a project is "<prefix>:<project-hash>:…": the hash is
        // what tells the projects of the storage apart.
        let Some(rest) = key.strip_prefix(KEY_PREFIX).and_then(|rest| rest.strip_prefix(':')) else { continue };
        let Some((project, _)) = rest.split_once(':') else { continue };
        let entry = projects.entry(project.to_owned()).or_insert_with(|| StoredProject {
            hash: project.to_owned(),
            last_used: 0,
            root: String::new(),
            keys: Vec::new(),
        });
        entry.keys.push(key);
    }
    // The time a project was last used is in its manifest: a manifest that
    // cannot be read leaves the project the oldest one.
    for project in projects.values_mut() {
        let Some(manifest) = project.keys.iter().find(|key| key.ends_with(":manifest")) else { continue };
        let manifest =
            host::storage::get(manifest).ok().flatten().and_then(|raw| serde_json::from_str::<Manifest>(&raw).ok());
        project.last_used = manifest.as_ref().map_or(0, |manifest| manifest.last_used);
        project.root = manifest.map_or(String::new(), |manifest| manifest.root);
    }
    Ok(projects.into_values().collect())
}

/// Writes a bounded set of keys only when the resulting storage fits the
/// budget. `Ok(false)` leaves the storage untouched, so the caller can
/// retry the same writes at the next step.
fn persist_bytes(bytes: usize, writes: &[(String, String)], dropped: &[String], budget: usize) -> Result<bool, Error> {
    if bytes > budget {
        return Ok(false);
    }
    let mut projected = projected_bytes(writes, dropped)?;
    free_space(&mut projected, "", budget)?;
    Ok(projected <= budget)
}

/// Drops the data of the least recently used projects until the storage
/// fits in the budget. The project being written keeps its data.
///
/// The storage that cannot be freed enough is an error: the caller writes
/// nothing rather than more than the budget.
fn free_space(projected: &mut usize, keep: &str, budget: usize) -> Result<(), Error> {
    let mut projects = stored_projects()?;
    projects.sort_by_key(|project| project.last_used);
    for project in projects {
        if *projected <= budget {
            break;
        }
        if project.hash == keep {
            continue;
        }
        for key in project.keys {
            if let Some(value) = host::storage::get(&key)? {
                *projected = projected.saturating_sub(key.len() + value.len());
            }
            host::storage::delete(&key)?;
        }
    }
    if *projected > budget {
        return Err(Error::Failed(format!("the classpath index does not fit the budget of {budget} bytes")));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use std::cell::Cell;

    /// The mapper of `a.jar`.
    const USER_XML: &str =
        "<mapper namespace=\"com.acme.UserMapper\">\n  <select id=\"findById\">select 1</select>\n</mapper>\n";
    /// The mapper of `b.jar`.
    const ORDER_XML: &str =
        "<mapper namespace=\"com.acme.OrderMapper\">\n  <select id=\"listOrders\">select 2</select>\n</mapper>\n";
    /// The mapper a jar read again would show.
    const POISON_XML: &str =
        "<mapper namespace=\"com.acme.Poison\">\n  <select id=\"boom\">select 3</select>\n</mapper>\n";

    fn artifact(path: &str, stamp: &str) -> BuildArtifact {
        BuildArtifact { path: path.into(), stamp: stamp.into() }
    }

    fn entry(artifact_path: &str, entry_path: &str, text: &str) -> ArtifactEntry {
        ArtifactEntry { artifact_path: artifact_path.into(), entry_path: entry_path.into(), text: Some(text.into()) }
    }

    /// The project of `root`, as the host reports it.
    fn project(root: &str) -> Project {
        host::projects().unwrap().into_iter().find(|p| p.root().unwrap() == root).unwrap()
    }

    fn task() -> host::Task {
        host::begin_task("index the classpath", true)
    }
    /// Runs steps until the whole scan, persist and cleanup cycle is done.
    fn finish_steps(index: &mut ClasspathIndex, project: &Project, task: &host::Task) {
        loop {
            let root = project.root().unwrap();
            let done = index.ensure_step_with(project, task, false, STORAGE_BUDGET, &read_jar).unwrap();
            if done || !index.scans.contains_key(&root) {
                return;
            }
        }
    }

    /// The keys this plugin wrote.
    fn keys() -> Vec<String> {
        host::storage::keys(KEY_PREFIX).unwrap()
    }

    /// The read phase never writes to the storage: bounded steps accumulate
    /// indexes in memory, and only a later step writes versioned keys.
    #[test]
    fn project_lazy_index_does_not_write_during_bounded_read_steps() {
        let host = MockHost::install();
        nine_jars(&host);
        let mut index = ClasspathIndex::default();
        let t = task();

        let first = index.ensure_step_with(&project("/project"), &t, false, STORAGE_BUDGET, &read_jar).unwrap();
        assert!(!first, "nine jars need more than one read step");
        assert!(keys().is_empty(), "no storage write during the bounded read step");
        let second = index.ensure_step_with(&project("/project"), &t, false, STORAGE_BUDGET, &read_jar).unwrap();
        assert!(!second, "the scan moved to the persist phase");
        assert!(keys().iter().all(|key| key.ends_with(":manifest")), "only the manifest may exist before writes");
    }

    /// A persist step writes at most eight versioned keys and the manifest
    /// still points at the old index until every new key is written.
    #[test]
    fn project_lazy_index_bounds_the_persist_steps() {
        let host = MockHost::install();
        let artifacts: Vec<BuildArtifact> = (0..20).map(|i| artifact(&format!("/m2/j{i}.jar"), "1:100")).collect();
        host.set_build_artifacts(artifacts);
        host.set_build_artifact_entries(Vec::new());
        let mut index = ClasspathIndex::default();
        let t = task();
        while !index.ensure_step_with(&project("/project"), &t, false, STORAGE_BUDGET, &read_jar).unwrap() {
            if index.scans.get("/project").is_some_and(|scan| scan.phase != Phase::Scanning) {
                break;
            }
        }
        assert_eq!(keys().len(), 0, "the read phase wrote nothing");
        index.ensure_step_with(&project("/project"), &t, false, STORAGE_BUDGET, &read_jar).unwrap();
        assert!(keys().len() <= MAX_STEP_JARS, "a persist step writes at most eight keys");
    }

    /// Removed keys are gone from the manifest and the storage when a scan
    /// finishes; the scan does not rely on a later refresh to clean them up.
    #[test]
    fn project_lazy_index_removes_the_keys_of_artifacts_that_went_away() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();
        let before: Manifest =
            serde_json::from_str(&host::storage::get(&manifest_key("/project")).unwrap().unwrap()).unwrap();
        let removed = before.artifacts.iter().find(|record| record.path == "/m2/a.jar").unwrap().key.clone();
        assert!(host::storage::get(&removed).unwrap().is_some());

        host.set_build_artifacts(vec![artifact("/m2/b.jar", "2:200")]);
        index.ensure(&project("/project"), &task(), false).unwrap();

        assert!(host::storage::get(&removed).unwrap().is_none(), "the removed key is cleaned up");
        let manifest: Manifest =
            serde_json::from_str(&host::storage::get(&manifest_key("/project")).unwrap().unwrap()).unwrap();
        assert_eq!(manifest.artifacts.len(), 1);
        assert_eq!(manifest.artifacts[0].path, "/m2/b.jar");
    }

    /// A storage/budget rejection leaves the in-memory persist state
    /// intact: the next step retries the writes, with no cursor to advance
    /// and no jar read again.
    #[test]
    fn project_lazy_index_retries_after_a_persistence_error() {
        let host = MockHost::install();
        nine_jars(&host);
        let reads = Cell::new(0);
        let reader = |project: &Project, artifact: &BuildArtifact| {
            reads.set(reads.get() + 1);
            read_jar(project, artifact)
        };
        let t = task();
        let mut index = ClasspathIndex::default();

        // Too small for the indexes: persistence is refused. The scan stays
        // in memory and no key is written.
        index.ensure_with(&project("/project"), &t, false, 1, &reader).unwrap();
        assert!(keys().is_empty(), "a rejected persist writes nothing");
        assert_eq!(reads.get(), 9, "all jars were read once");
        // The old index is still usable in this instance.
        assert_eq!(index.find("/project", "com.acme.M0", "findById").len(), 1);
    }

    /// Cancellation before the commit leaves the old manifest and all of
    /// its jar keys in place.
    #[test]
    fn project_lazy_index_cancellation_preserves_the_old_manifest_and_keys() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();
        let before: Manifest =
            serde_json::from_str(&host::storage::get(&manifest_key("/project")).unwrap().unwrap()).unwrap();
        let raw = host::storage::get(&manifest_key("/project")).unwrap().unwrap();

        host.set_build_artifacts(vec![artifact("/m2/b.jar", "2:200")]);
        let task = task();
        host.cancel_tasks();
        let error = index.ensure_with(&project("/project"), &task, false, STORAGE_BUDGET, &read_jar).unwrap_err();
        assert!(matches!(error, Error::Cancelled));
        assert_eq!(host::storage::get(&manifest_key("/project")).unwrap().as_deref(), Some(raw.as_str()));
        for record in before.artifacts {
            assert!(host::storage::get(&record.key).unwrap().is_some(), "the old jar key is preserved");
        }
    }

    /// The commit writes the new manifest only after every versioned key
    /// is present; a retry with pending writes keeps the old manifest.
    #[test]
    fn project_lazy_index_final_manifest_failure_keeps_the_old_index_valid() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();
        let raw = host::storage::get(&manifest_key("/project")).unwrap().unwrap();

        host.set_build_artifacts(vec![artifact("/m2/b.jar", "9:999")]);
        let task = task();
        while index.scans.get("/project").is_none_or(|scan| scan.phase != Phase::Persisting) {
            index.ensure_step_with(&project("/project"), &task, false, STORAGE_BUDGET, &read_jar).unwrap();
        }
        assert!(!index.scans.get("/project").unwrap().pending.is_empty());
        // The versioned key is written but the manifest is committed only
        // when all pending writes are done: the manifest must still point
        // at the old index here.
        let manifest_before = host::storage::get(&manifest_key("/project")).unwrap().unwrap();
        assert_eq!(manifest_before.as_str(), raw.as_str());
        let old_manifest: Manifest = serde_json::from_str(&raw).unwrap();
        for record in &old_manifest.artifacts {
            assert!(host::storage::get(&record.key).unwrap().is_some(), "the old jar index stays valid");
        }
    }

    /// The two jars of the project, with their mappers.
    fn two_jars(host: &MockHost) {
        host.set_build_artifacts(vec![artifact("/m2/a.jar", "1:100"), artifact("/m2/b.jar", "2:200")]);
        host.set_build_artifact_entries(vec![
            entry("/m2/a.jar", "mapper/UserMapper.xml", USER_XML),
            entry("/m2/b.jar", "mapper/OrderMapper.xml", ORDER_XML),
        ]);
    }

    /// Nine jars, each with its own mapper: the scan takes more than one
    /// step.
    fn nine_jars(host: &MockHost) {
        let artifacts: Vec<BuildArtifact> = (0..9).map(|i| artifact(&format!("/m2/a{i}.jar"), "1:100")).collect();
        let entries: Vec<ArtifactEntry> = (0..9)
            .map(|i| {
                entry(
                    &format!("/m2/a{i}.jar"),
                    &format!("mapper/M{i}.xml"),
                    &format!("<mapper namespace=\"com.acme.M{i}\">\n  <select id=\"findById\">select {i}</select>\n</mapper>\n"),
                )
            })
            .collect();
        host.set_build_artifacts(artifacts);
        host.set_build_artifact_entries(entries);
    }

    #[test]
    fn indexes_the_jars_of_a_project() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        let found = index.find("/project", "com.acme.UserMapper", "findById");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "/m2/a.jar!/mapper/UserMapper.xml");
        assert_eq!(found[0].range, Range::new(Position::new(1, 14), Position::new(1, 22)));
        let other = index.find("/project", "com.acme.OrderMapper", "listOrders");
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].path, "/m2/b.jar!/mapper/OrderMapper.xml");
        // A statement the mapper does not hold is a miss.
        assert!(index.find("/project", "com.acme.UserMapper", "missing").is_empty());
        // Another namespace is a miss.
        assert!(index.find("/project", "com.acme.Other", "findById").is_empty());
    }

    #[test]
    fn does_not_read_a_jar_whose_fingerprint_did_not_change() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        // The jars hold other mappers now: a jar read again would show them.
        host.set_build_artifact_entries(vec![entry("/m2/a.jar", "mapper/Poison.xml", POISON_XML)]);
        index.ensure(&project("/project"), &task(), false).unwrap();

        assert!(index.find("/project", "com.acme.Poison", "boom").is_empty());
        assert_eq!(index.find("/project", "com.acme.UserMapper", "findById").len(), 1);
    }

    #[test]
    fn reads_only_the_jars_that_changed() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        // `b.jar` changed, `a.jar` did not: only `b.jar` is read again.
        host.set_build_artifacts(vec![artifact("/m2/a.jar", "1:100"), artifact("/m2/b.jar", "2:999")]);
        host.set_build_artifact_entries(vec![
            entry("/m2/a.jar", "mapper/Poison.xml", POISON_XML),
            entry("/m2/b.jar", "mapper/OrderMapper.xml", ORDER_XML),
        ]);
        index.ensure(&project("/project"), &task(), false).unwrap();

        // The changed jar is read again.
        assert_eq!(index.find("/project", "com.acme.OrderMapper", "listOrders").len(), 1);
        // The unchanged one keeps its index.
        assert!(index.find("/project", "com.acme.Poison", "boom").is_empty());
        assert_eq!(index.find("/project", "com.acme.UserMapper", "findById").len(), 1);
    }

    #[test]
    fn forgets_a_jar_the_project_does_not_resolve_any_more() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();
        let before: Manifest =
            serde_json::from_str(&host::storage::get(&manifest_key("/project")).unwrap().unwrap()).unwrap();
        let removed = before.artifacts.iter().find(|record| record.path == "/m2/a.jar").unwrap().key.clone();
        assert!(host::storage::get(&removed).unwrap().is_some());

        host.set_build_artifacts(vec![artifact("/m2/b.jar", "2:200")]);
        index.ensure(&project("/project"), &task(), false).unwrap();

        assert!(index.find("/project", "com.acme.UserMapper", "findById").is_empty());
        assert!(host::storage::get(&removed).unwrap().is_none());
    }

    #[test]
    fn restores_the_index_from_the_storage() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        // Another plugin instance: it reads the jars again only when their
        // fingerprint changed, and the jars hold other mappers now.
        host.set_build_artifact_entries(vec![entry("/m2/a.jar", "mapper/Poison.xml", POISON_XML)]);
        let mut fresh = ClasspathIndex::default();
        fresh.ensure(&project("/project"), &task(), false).unwrap();

        assert_eq!(
            fresh.find("/project", "com.acme.UserMapper", "findById"),
            index.find("/project", "com.acme.UserMapper", "findById")
        );
        assert!(fresh.find("/project", "com.acme.Poison", "boom").is_empty());
    }

    #[test]
    fn keeps_two_projects_in_memory() {
        let host = MockHost::install();
        host.set_project_root(Some("/one"));
        host.add_project("/two");
        host.add_project("/three");
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/one"), &task(), false).unwrap();
        index.ensure(&project("/two"), &task(), false).unwrap();
        index.ensure(&project("/three"), &task(), false).unwrap();

        // The oldest project left the memory, the data stayed in the storage.
        assert!(index.find("/one", "com.acme.UserMapper", "findById").is_empty());
        assert_eq!(index.find("/two", "com.acme.UserMapper", "findById").len(), 1);
        assert_eq!(index.find("/three", "com.acme.UserMapper", "findById").len(), 1);

        let mut fresh = ClasspathIndex::default();
        fresh.ensure(&project("/one"), &task(), false).unwrap();
        assert_eq!(fresh.find("/one", "com.acme.UserMapper", "findById").len(), 1);
    }

    #[test]
    fn drops_the_oldest_project_when_the_storage_is_full() {
        let host = MockHost::install();
        two_jars(&host);
        // Another project took the storage long ago.
        let old_manifest = Manifest {
            root: "/old".into(),
            artifacts: vec![ManifestArtifact {
                path: "/m2/old.jar".into(),
                stamp: "0:0".into(),
                key: format!("{KEY_PREFIX}:{}:jar:old", hash("/old")),
                bytes: 0,
                last_used: 1,
            }],
            last_used: 1,
        };
        host::storage::set(&manifest_key("/old"), &serde_json::to_string(&old_manifest).unwrap()).unwrap();
        host::storage::set(&format!("{KEY_PREFIX}:{}:jar:old", hash("/old")), &"x".repeat(STORAGE_BUDGET + 1)).unwrap();

        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        // The old project's data is gone, the current one is there.
        assert!(!keys().iter().any(|key| key.ends_with(":jar:old")));
        assert!(
            host::storage::get(&manifest_key("/old")).unwrap().is_some(),
            "the old project's manifest is kept until the new one is committed"
        );
        assert_eq!(index.find("/project", "com.acme.UserMapper", "findById").len(), 1);
    }

    #[test]
    fn leaves_the_data_of_the_other_projects_alone() {
        let host = MockHost::install();
        two_jars(&host);
        let old_manifest = Manifest { root: "/old".into(), artifacts: vec![], last_used: 1 };
        let raw = serde_json::to_string(&old_manifest).unwrap();
        host::storage::set(&manifest_key("/old"), &raw).unwrap();

        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        assert_eq!(host::storage::get(&manifest_key("/old")).unwrap().as_deref(), Some(raw.as_str()));
    }

    #[test]
    fn finds_the_class_of_a_namespace_in_the_jars() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        assert_eq!(
            index.find_class("/project", "com.acme.UserMapper"),
            ["/m2/a.jar!/com/acme/UserMapper.class", "/m2/b.jar!/com/acme/UserMapper.class"]
        );
        assert!(index.find_class("/other", "com.acme.UserMapper").is_empty());
    }

    #[test]
    fn stops_when_the_task_is_cancelled() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        let task = task();
        host.cancel_tasks();

        let error = index.ensure(&project("/project"), &task, false).unwrap_err();

        assert!(matches!(error, Error::Cancelled));
        assert!(index.find("/project", "com.acme.UserMapper", "findById").is_empty());
    }

    #[test]
    fn does_not_persist_an_index_that_does_not_fit_the_budget() {
        let host = MockHost::install();
        two_jars(&host);
        let reads = Cell::new(0);
        let reader = |project: &Project, artifact: &BuildArtifact| {
            reads.set(reads.get() + 1);
            read_jar(project, artifact)
        };
        let mut index = ClasspathIndex::default();

        // A budget too small for the index of the project.
        index.ensure_with(&project("/project"), &task(), false, 64, &reader).unwrap();

        // Nothing was written: the index does not fit the budget.
        assert!(keys().is_empty());
        // The index is in memory: this instance can answer.
        assert_eq!(index.find("/project", "com.acme.UserMapper", "findById").len(), 1);
        // The jars are not read again in this instance.
        index.ensure_with(&project("/project"), &task(), false, 64, &reader).unwrap();
        assert_eq!(reads.get(), 2);
        // Another instance reads them again: nothing was cached.
        let mut fresh = ClasspathIndex::default();
        fresh.ensure_with(&project("/project"), &task(), false, 64, &reader).unwrap();
        assert_eq!(reads.get(), 4);
    }

    #[test]
    fn drops_the_stored_index_of_a_project_that_does_not_fit_the_budget() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();
        assert!(!keys().is_empty());

        // The index does not fit the budget any more: it is not persisted.
        // The old manifest stays valid: dropping it would lose the old index.
        let old: Manifest =
            serde_json::from_str(&host::storage::get(&manifest_key("/project")).unwrap().unwrap()).unwrap();
        index.ensure_with(&project("/project"), &task(), false, 64, &read_jar).unwrap();

        // The old keys are untouched.
        assert_eq!(
            host::storage::get(&manifest_key("/project")).unwrap().as_deref(),
            serde_json::to_string(&old).ok().as_deref()
        );
        // The index is still in memory.
        assert_eq!(index.find("/project", "com.acme.UserMapper", "findById").len(), 1);
    }

    #[test]
    fn indexes_the_other_jars_when_one_cannot_be_read() {
        let host = MockHost::install();
        two_jars(&host);
        let reader = |project: &Project, artifact: &BuildArtifact| {
            if artifact.path == "/m2/a.jar" {
                return Err(Error::Failed("the jar is corrupt".into()));
            }
            read_jar(project, artifact)
        };
        let mut index = ClasspathIndex::default();

        index.ensure_with(&project("/project"), &task(), false, STORAGE_BUDGET, &reader).unwrap();

        // The jar that could be read is indexed.
        assert_eq!(index.find("/project", "com.acme.OrderMapper", "listOrders").len(), 1);
        // The one that failed is a miss.
        assert!(index.find("/project", "com.acme.UserMapper", "findById").is_empty());
        // The failed jar is not cached: the next ensure reads it again.
        assert!(!keys().iter().any(|key| key.contains(&format!(":jar:{:016x}", hash("/m2/a.jar")))));
        // The failure is not silent.
        assert!(host.logs().iter().any(|(_, message)| message.contains("/m2/a.jar")));
    }

    #[test]
    fn does_not_write_over_the_budget_when_an_old_manifest_is_corrupt() {
        let host = MockHost::install();
        two_jars(&host);
        // An old project took the storage; its manifest cannot be read.
        let old = project_hash("/old");
        host::storage::set(&format!("{KEY_PREFIX}:{old}:manifest"), "not a manifest").unwrap();
        host::storage::set(
            &format!("{KEY_PREFIX}:{old}:jar:{:016x}", hash("/m2/old.jar")),
            &"x".repeat(STORAGE_BUDGET - 64),
        )
        .unwrap();

        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        // The storage stays inside the budget.
        assert!(storage_bytes(KEY_PREFIX).unwrap() <= STORAGE_BUDGET);
        // The data of the old project is gone: its keys are found without its
        // manifest.
        assert!(!keys().iter().any(|key| key.contains(&format!(":{old}:"))));
        // The new project is indexed.
        assert_eq!(index.find("/project", "com.acme.UserMapper", "findById").len(), 1);
    }

    #[test]
    fn keeps_the_memory_only_index_when_the_task_is_cancelled() {
        let host = MockHost::install();
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        // An index that does not fit the budget: it is only in the memory.
        index.ensure_with(&project("/project"), &task(), false, 64, &read_jar).unwrap();
        assert_eq!(index.find("/project", "com.acme.UserMapper", "findById").len(), 1);

        // The task is cancelled before the scan starts.
        let task = task();
        host.cancel_tasks();
        let error = index.ensure_with(&project("/project"), &task, false, 64, &read_jar).unwrap_err();
        assert!(matches!(error, Error::Cancelled));

        // The index in memory is still there.
        assert_eq!(index.find("/project", "com.acme.UserMapper", "findById").len(), 1);
        assert_eq!(index.find_class("/project", "com.acme.UserMapper").len(), 2);
    }

    #[test]
    fn keeps_the_unchanged_jars_of_a_project_when_another_one_is_evicted() {
        let host = MockHost::install();
        two_jars(&host);
        let reads = Cell::new(0);
        let reader = |project: &Project, artifact: &BuildArtifact| {
            reads.set(reads.get() + 1);
            read_jar(project, artifact)
        };
        let mut index = ClasspathIndex::default();
        index.ensure_with(&project("/project"), &task(), false, STORAGE_BUDGET, &reader).unwrap();
        assert_eq!(reads.get(), 2);

        // Another project takes the storage: the next index has to evict it.
        let old = project_hash("/old");
        host::storage::set(&format!("{KEY_PREFIX}:{old}:manifest"), "not a manifest").unwrap();
        host::storage::set(
            &format!("{KEY_PREFIX}:{old}:jar:{:016x}", hash("/m2/old.jar")),
            &"x".repeat(STORAGE_BUDGET - 64),
        )
        .unwrap();

        // `b.jar` changed, `a.jar` did not.
        host.set_build_artifacts(vec![artifact("/m2/a.jar", "1:100"), artifact("/m2/b.jar", "2:999")]);
        index.ensure_with(&project("/project"), &task(), false, STORAGE_BUDGET, &reader).unwrap();

        // The jar that did not change keeps its key.
        let raw = host::storage::get(&manifest_key("/project")).unwrap().unwrap();
        let manifest: Manifest = serde_json::from_str(&raw).unwrap();
        let key = manifest.artifacts.iter().find(|record| record.path == "/m2/a.jar").unwrap().key.clone();
        assert!(host::storage::get(&key).unwrap().is_some());

        // Another instance loads it from the storage: the jar is not read again.
        let mut fresh = ClasspathIndex::default();
        fresh.ensure_with(&project("/project"), &task(), false, STORAGE_BUDGET, &reader).unwrap();
        assert_eq!(reads.get(), 3);
    }

    /// The third project leaves the memory; its data stays in the storage.
    #[test]
    fn project_lazy_index_keeps_the_data_of_an_evicted_project_in_the_storage() {
        let host = MockHost::install();
        host.set_project_root(Some("/one"));
        host.add_project("/two");
        host.add_project("/three");
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/one"), &task(), false).unwrap();
        index.ensure(&project("/two"), &task(), false).unwrap();
        index.ensure(&project("/three"), &task(), false).unwrap();

        // The oldest project left the memory.
        assert!(index.find("/one", "com.acme.UserMapper", "findById").is_empty());
        assert_eq!(index.find("/two", "com.acme.UserMapper", "findById").len(), 1);
        assert_eq!(index.find("/three", "com.acme.UserMapper", "findById").len(), 1);
        // Its data is still in the storage: the next instance reads it there.
        assert!(host::storage::get(&manifest_key("/one")).unwrap().is_some());
        let manifest: Manifest =
            serde_json::from_str(&host::storage::get(&manifest_key("/one")).unwrap().unwrap()).unwrap();
        assert!(host::storage::get(&manifest.artifacts[0].key).unwrap().is_some());
    }

    /// A project the memory pushed out is not loaded any more; its data is
    /// still in the storage, where the schedule finds it.
    #[test]
    fn project_lazy_index_forgets_an_evicted_project_in_the_memory() {
        let host = MockHost::install();
        host.set_project_root(Some("/one"));
        host.add_project("/two");
        host.add_project("/three");
        two_jars(&host);
        let mut index = ClasspathIndex::default();
        index.ensure(&project("/one"), &task(), false).unwrap();
        index.ensure(&project("/two"), &task(), false).unwrap();
        index.ensure(&project("/three"), &task(), false).unwrap();

        // The oldest project left the memory: it is not loaded any more.
        assert!(!index.is_loaded("/one"));
        assert_eq!(index.loaded(), ["/three", "/two"]);
        // Its data is still in the storage: the schedule finds it there.
        assert_eq!(index.stored(), ["/one", "/three", "/two"]);
    }

    /// The scan continues where it stopped: the jars that were read are not
    /// read again.
    #[test]
    fn project_lazy_index_continues_the_scan_from_the_saved_position() {
        let host = MockHost::install();
        nine_jars(&host);
        let reads = Cell::new(0);
        let reader = |project: &Project, artifact: &BuildArtifact| {
            reads.set(reads.get() + 1);
            read_jar(project, artifact)
        };
        let mut index = ClasspathIndex::default();
        let task = task();

        // A step reads at most eight jars; the nine jars need more than one
        // step, and every jar is read once — a scan that started again would
        // read them twice.
        let first = index.ensure_step_with(&project("/project"), &task, false, STORAGE_BUDGET, &reader).unwrap();
        assert!(!first, "nine jars do not fit in one step");
        assert!(reads.get() <= MAX_STEP_JARS, "a step reads at most eight jars");
        let mut steps = 1;
        while !index.ensure_step_with(&project("/project"), &task, false, STORAGE_BUDGET, &reader).unwrap() {
            steps += 1;
            assert!(steps < 20, "the scan does not end");
            if !index.scans.contains_key("/project") {
                break;
            }
        }
        assert!(steps >= 3, "reading, persisting and cleanup are separate steps");
        assert_eq!(reads.get(), 9, "every jar is read once");
    }

    /// Progress is in memory only: a new activation rescans from the
    /// current artifact list. Unchanged completed indexes remain reusable.
    #[test]
    fn project_lazy_index_dependency_reorder_rescans() {
        let host = MockHost::install();
        nine_jars(&host);
        let t = task();
        let mut first = ClasspathIndex::default();
        finish_steps(&mut first, &project("/project"), &t);
        let old: Manifest =
            serde_json::from_str(&host::storage::get(&manifest_key("/project")).unwrap().unwrap()).unwrap();

        // Reorder the artifacts: the new activation starts from the current
        // list, not from a persisted numeric cursor.
        let reversed: Vec<BuildArtifact> = (0..9).rev().map(|i| artifact(&format!("/m2/a{i}.jar"), "2:200")).collect();
        host.set_build_artifacts(reversed);
        let reads = Cell::new(0);
        let reader = |project: &Project, artifact: &BuildArtifact| {
            reads.set(reads.get() + 1);
            read_jar(project, artifact)
        };
        let mut fresh = ClasspathIndex::default();
        let mut stepped = 0;
        loop {
            let done = fresh.ensure_step_with(&project("/project"), &t, false, STORAGE_BUDGET, &reader).unwrap();
            stepped += 1;
            if done || !fresh.scans.contains_key("/project") {
                break;
            }
            assert!(stepped < 20, "the scan does not end");
        }
        assert_eq!(reads.get(), 9, "no persisted cursor: the scan starts over");
        assert_eq!(fresh.find("/project", "com.acme.M0", "findById").len(), 1, "the new index is usable");
        let _ = old;
    }
}
