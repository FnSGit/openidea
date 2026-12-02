//! The classpath XML index: the mapper XMLs a project's dependency jars
//! hold.
//!
//! The index lives in the plugin's storage: one key per jar and one
//! manifest per project. A jar is read again only when its fingerprint
//! changed, and the XML text is never stored — only the namespaces, the
//! statement ids and where they are written.

use crate::parse_xml;
use openidea_plugin::{ArtifactEntry, BuildArtifact, Error, Location, LogLevel, Position, Project, Range, host};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The prefix of every key this plugin writes.
const KEY_PREFIX: &str = "mybatis-index:v1";
/// The projects kept in memory at once; the others leave the memory (their
/// data stays in the storage).
const MAX_PROJECTS: usize = 2;
/// The bytes the index may take in the plugin's storage.
const STORAGE_BUDGET: usize = 32 << 20;
/// The entries read from one jar.
const MAX_ENTRIES: u32 = 10_000;
/// The glob the entries of a jar are read with.
const ENTRY_GLOB: &str = "**/*.xml";
/// The jars one step of a scan reads at most.
const MAX_STEP_JARS: usize = 8;
/// The time one step of a scan takes at most.
const MAX_STEP_TIME: Duration = Duration::from_millis(20);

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

/// The key of a jar's index inside a project.
fn jar_key(root: &str, artifact: &str) -> String {
    format!("{KEY_PREFIX}:{}:jar:{:016x}", project_hash(root), hash(artifact))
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
#[derive(Clone, Debug, Serialize, Deserialize)]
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

/// The scan of a project: the jars it read and where it stands.
///
/// The scan is spread over several steps: every step reads a few jars,
/// writes what it read to the storage and returns, so the event that
/// started it returns promptly and the providers keep answering.
struct Scan {
    /// The jars of the project, in the order they are read.
    artifacts: Vec<BuildArtifact>,
    /// The index of the next jar to read.
    next: usize,
    /// The index of the jars that were read.
    jars: BTreeMap<String, JarIndex>,
    /// The records of the jars that were read.
    records: Vec<ManifestArtifact>,
    /// The jar indexes that are not written to the storage yet.
    pending: Vec<(String, String)>,
    /// The manifest the scan started from.
    old: Manifest,
    /// The index the project had in memory when the scan started: a project
    /// that is not persisted keeps its index in the memory only.
    previous: Option<ProjectIndex>,
    /// Read every jar again.
    force: bool,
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
        while !self.ensure_step_with(project, task, force, budget, reader)? {}
        Ok(())
    }

    /// One step of the scan of `project`: at most [`MAX_STEP_JARS`] jars or
    /// [`MAX_STEP_TIME`] of work.
    ///
    /// What the step read is written to the storage, so the next step — or
    /// the next session — continues where this one stopped instead of
    /// reading the jars again. `Ok(true)` says the scan is done.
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
            let artifacts = project.build_artifacts()?;
            let old = load_manifest(&root).unwrap_or(Manifest { root: root.clone(), ..Manifest::default() });
            // The index the project had in memory: it is the fallback when
            // the project is not persisted (it does not fit the budget).
            // The project keeps it while it is scanned, so the providers
            // keep answering.
            let previous = self.projects.get(&root).cloned();
            self.scans.insert(
                root.clone(),
                Scan {
                    artifacts,
                    next: 0,
                    jars: BTreeMap::new(),
                    records: Vec::new(),
                    pending: Vec::new(),
                    old,
                    previous,
                    force,
                },
            );
        }
        let started = Instant::now();
        let mut cancelled = false;
        let done;
        {
            let scan = self.scans.get_mut(&root).expect("the scan was just started");
            let total = scan.artifacts.len() as u32;
            let mut read = 0usize;
            while scan.next < scan.artifacts.len() {
                if task.is_cancelled() {
                    cancelled = true;
                    break;
                }
                if read >= MAX_STEP_JARS || started.elapsed() >= MAX_STEP_TIME {
                    break;
                }
                let artifact = scan.artifacts[scan.next].clone();
                task.report(scan.next as u32, Some(total), Some(&artifact.path));
                read += 1;
                scan.next += 1;
                read_artifact(scan, &root, project, &artifact, reader)?;
            }
            done = scan.next >= scan.artifacts.len();
        }
        if cancelled {
            // The scan stops: what was read is kept, the rest is read by the
            // next call.
            self.finish_scan(&root, budget)?;
            return Err(Error::Cancelled);
        }
        if done {
            self.finish_scan(&root, budget)?;
        } else {
            // The progress is written, so the next step continues where this
            // one stopped.
            self.persist_scan(&root, budget, false)?;
        }
        Ok(done)
    }

    /// The scan is over: the index of the project goes into the memory and
    /// the scan state is dropped.
    fn finish_scan(&mut self, root: &str, budget: usize) -> Result<(), Error> {
        let persisted = self.persist_scan(root, budget, true)?;
        let Some(scan) = self.scans.remove(root) else { return Ok(()) };
        // The project is in memory now; the oldest one leaves it.
        self.projects.insert(root.to_owned(), ProjectIndex { jars: scan.jars, last_used: now(), persisted });
        self.evict_memory(root);
        Ok(())
    }

    /// Writes what the scan read to the storage, so the next step continues
    /// where this one stopped.
    ///
    /// The jars the scan has not reached keep their stored index: their
    /// record stays in the manifest. `Ok(false)` says the project's data
    /// does not fit the budget: it stays in the memory only.
    fn persist_scan(&mut self, root: &str, budget: usize, over: bool) -> Result<bool, Error> {
        let Some(scan) = self.scans.get_mut(root) else { return Ok(false) };
        let now = now();
        let mut records = scan.records.clone();
        let mut project_bytes = 0usize;
        for record in &records {
            project_bytes += record.key.len() + record.bytes;
        }
        let mut writes = std::mem::take(&mut scan.pending);
        // The jars the scan has not reached keep the index they have.
        for artifact in &scan.artifacts[scan.next..] {
            let stored = scan.old.artifacts.iter().find(|record| record.path == artifact.path);
            let in_memory = scan.previous.as_ref().and_then(|project| project.jars.get(&artifact.path));
            match (stored, in_memory) {
                (Some(record), _) => {
                    project_bytes += record.key.len() + record.bytes;
                    records.push(record.clone());
                }
                (None, Some(index)) => {
                    // The project is not persisted: its index is in the
                    // memory and is written again.
                    let key = jar_key(root, &artifact.path);
                    let value = to_json(index)?;
                    project_bytes += key.len() + value.len();
                    records.push(ManifestArtifact {
                        path: artifact.path.clone(),
                        stamp: index.stamp.clone(),
                        key: key.clone(),
                        bytes: value.len(),
                        last_used: now,
                    });
                    writes.push((key, value));
                }
                (None, None) => {}
            }
            if let Some(index) = in_memory {
                scan.jars.insert(artifact.path.clone(), index.clone());
            }
        }
        // The jars the project does not resolve any more are dropped when
        // the scan is over: the ones the manifest still holds stay.
        let dropped: Vec<String> = if over {
            scan.old
                .artifacts
                .iter()
                .filter(|a| !records.iter().any(|r| r.path == a.path))
                .map(|a| a.key.clone())
                .collect()
        } else {
            Vec::new()
        };
        let manifest = Manifest { root: root.to_owned(), artifacts: records, last_used: now };
        persist(&manifest, &scan.old, writes, &dropped, project_bytes, budget)
    }

    /// The places the statement `id` of `namespace` is written in the
    /// project's dependency jars.
    ///
    /// The project must have been indexed: an index that is not in memory
    /// is a miss (the caller asks for one first).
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
    /// dependency jars: the class path of the namespace in every jar.
    ///
    /// The jar holding the class is not known from the XML index, so every
    /// jar is a candidate and the caller checks the entry.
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
    let key = jar_key(root, &artifact.path);
    let stored = scan.old.artifacts.iter().find(|a| a.path == artifact.path);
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
    // The index of the jar: the stored one when its fingerprint did not
    // change, else it is read again.
    let mut index = None;
    let mut bytes = 0;
    if !changed {
        if let Some((stored_index, stored_bytes)) = load_jar(&key) {
            index = Some(stored_index);
            bytes = stored_bytes;
        } else if let Some(memory_index) = in_memory {
            // The project is not persisted: its index is in the memory, the
            // jar is not read again.
            let value = to_json(memory_index)?;
            bytes = value.len();
            scan.pending.push((key.clone(), value));
            index = Some(memory_index.clone());
        }
    }
    let index = match index {
        Some(index) => index,
        None => match reader(project, artifact) {
            Ok(index) => {
                let value = to_json(&index)?;
                bytes = value.len();
                scan.pending.push((key.clone(), value));
                index
            }
            Err(error) => {
                // A jar that cannot be read does not stop the others.
                host::log(LogLevel::Warn, &format!("the jar {} is not indexed: {error}", artifact.path));
                return Ok(());
            }
        },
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

/// Writes the index of a project to the storage, keeping the storage
/// inside the budget.
///
/// The projects that do not fit are dropped, oldest first. An index that
/// does not fit the budget itself is not written at all: it stays in the
/// memory, its stored keys are dropped and the next activation reads the
/// jars again. `Ok(false)` says the project was not written.
fn persist(
    manifest: &Manifest,
    old: &Manifest,
    jar_writes: Vec<(String, String)>,
    dropped: &[String],
    project_bytes: usize,
    budget: usize,
) -> Result<bool, Error> {
    let manifest_value = to_json(manifest)?;
    let manifest_key = manifest_key(&manifest.root);
    let mut writes = jar_writes;
    writes.push((manifest_key.clone(), manifest_value.clone()));
    // The bytes the project takes in the storage.
    let project_bytes = project_bytes + manifest_key.len() + manifest_value.len();
    if project_bytes > budget {
        // The project does not fit: its stored keys are dropped, so the next
        // activation reads the jars again.
        let mut projected = storage_bytes(KEY_PREFIX)?;
        let keys = old
            .artifacts
            .iter()
            .map(|artifact| artifact.key.clone())
            .chain(std::iter::once(manifest_key.clone()))
            .chain(dropped.iter().cloned());
        for key in keys {
            if let Some(value) = host::storage::get(&key)? {
                projected = projected.saturating_sub(key.len() + value.len());
            }
            host::storage::delete(&key)?;
        }
        // The other projects may still fill the storage: the oldest ones go.
        free_space(&mut projected, &project_hash(&manifest.root), budget)?;
        return Ok(false);
    }
    // The storage must hold the new data.
    let mut projected = projected_bytes(&writes, dropped)?;
    free_space(&mut projected, &project_hash(&manifest.root), budget)?;
    for (key, value) in writes {
        host::storage::set(&key, &value)?;
    }
    for key in dropped {
        host::storage::delete(key)?;
    }
    Ok(true)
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

    /// The keys this plugin wrote.
    fn keys() -> Vec<String> {
        host::storage::keys(KEY_PREFIX).unwrap()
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
        assert!(keys().iter().any(|key| key.ends_with(&format!(":jar:{:016x}", hash("/m2/a.jar")))));

        host.set_build_artifacts(vec![artifact("/m2/b.jar", "2:200")]);
        index.ensure(&project("/project"), &task(), false).unwrap();

        assert!(index.find("/project", "com.acme.UserMapper", "findById").is_empty());
        assert!(!keys().iter().any(|key| key.ends_with(&format!(":jar:{:016x}", hash("/m2/a.jar")))));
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
                key: jar_key("/old", "/m2/old.jar"),
                bytes: 0,
                last_used: 1,
            }],
            last_used: 1,
        };
        host::storage::set(&manifest_key("/old"), &serde_json::to_string(&old_manifest).unwrap()).unwrap();
        host::storage::set(&jar_key("/old", "/m2/old.jar"), &"x".repeat(STORAGE_BUDGET + 1)).unwrap();

        let mut index = ClasspathIndex::default();
        index.ensure(&project("/project"), &task(), false).unwrap();

        // The old project's data is gone, the current one is there.
        assert!(!keys().iter().any(|key| key.contains(&format!(":jar:{:016x}", hash("/m2/old.jar")))));
        assert!(!keys().iter().any(|key| key.ends_with(&format!(":{:016x}:manifest", hash("/old")))));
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
        index.ensure_with(&project("/project"), &task(), false, 64, &read_jar).unwrap();

        // Its stored keys are gone: the next activation reads the jars again.
        assert!(keys().is_empty());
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
        let key = jar_key("/project", "/m2/a.jar");
        assert!(host::storage::get(&key).unwrap().is_some());
        // The manifest still resolves it.
        let raw = host::storage::get(&manifest_key("/project")).unwrap().unwrap();
        let manifest: Manifest = serde_json::from_str(&raw).unwrap();
        assert!(manifest.artifacts.iter().any(|artifact| artifact.path == "/m2/a.jar" && artifact.key == key));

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
        assert!(host::storage::get(&jar_key("/one", "/m2/a.jar")).unwrap().is_some());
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
        }
        steps += 1;
        assert_eq!(steps, 2, "the scan finishes in two steps");
        assert_eq!(reads.get(), 9, "every jar is read once");
    }

    /// The progress of a scan is written: another instance continues where
    /// it stopped instead of reading the jars again.
    #[test]
    fn project_lazy_index_writes_the_progress_of_the_scan() {
        let host = MockHost::install();
        nine_jars(&host);
        let mut index = ClasspathIndex::default();
        let task = task();
        let reads = Cell::new(0);
        let reader = |project: &Project, artifact: &BuildArtifact| {
            reads.set(reads.get() + 1);
            read_jar(project, artifact)
        };

        // The first step reads the jars it can.
        index.ensure_step_with(&project("/project"), &task, false, STORAGE_BUDGET, &reader).unwrap();
        let read = reads.get();
        assert!(read > 0, "the step reads a jar");

        // Another instance continues where the step stopped: the jars that
        // were read are in the storage, they are not read again.
        let mut fresh = ClasspathIndex::default();
        let reads = Cell::new(0);
        let reader = |project: &Project, artifact: &BuildArtifact| {
            reads.set(reads.get() + 1);
            read_jar(project, artifact)
        };
        while !fresh.ensure_step_with(&project("/project"), &task, false, STORAGE_BUDGET, &reader).unwrap() {}
        assert_eq!(reads.get(), 9 - read, "the jars that were read are not read again");
    }
}
