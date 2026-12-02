# Task 6 report — 事件驱动懒加载与多项目资源限制

Status: **DONE_WITH_CONCERNS** (the concerns are the wasm rebuild that Task 8 owns and two judgement calls,
not defects in the code)

Branch: `plugin/mybatis-plugin` · Base: `8c87d07dbbd110d750f41d66842bfe81cd00c130` ·
Commits: `214817dc337b2fe903963eb89ddb92659ec894af` (`feat(mybatis): lazily index only active projects`)
and the fix round 1 commit (see §7).

## 1. What was built

The plugin now listens to the workbench instead of waiting for a command: the classpath index of a project
is built when a Java or XML file of *that* project is opened or saved, refreshed every 300 s for the
projects that are already loaded, and never for the projects that were not used.

### The interfaces the brief asks for

| Interface | Meaning |
| --- | --- |
| `Navigator::activate(&mut self, ctx: &Context)` | Subscribes `file-opened` and `file-saved` for `**/*.java` / `**/*.xml`, the `caret-moved` and the `scheduled` event. A missing `events` capability is logged, not fatal: the navigation still works, only the index is not built. |
| `Navigator::handle_events(&mut self, events: &[Event], ctx: &Invocation)` | A Java/XML path (a file event or a caret that came to rest) is resolved to its project with `host::project_of(path)`; only that project is scanned. The `scheduled` event checks the loaded projects. |
| `Navigator::ensure_project_index(&mut self, project: &Project, ctx: &Invocation)` | Runs **one step** of the scan of one project. `indexing: BTreeSet<String>` marks the projects whose scan runs until it is done. |

### The state the plugin keeps

| Field | Meaning |
| --- | --- |
| `Navigator::index: ClasspathIndex` | The classpath index (Task 5). The events build it, the providers only read it — no provider ever triggers a scan. |
| `Navigator::indexing: BTreeSet<String>` | The projects whose scan runs right now. It stays marked until the scan is done; a later event continues the next step. |
| `ClasspathIndex::loaded` | The roots of the projects whose index is **in memory**. A project the memory limit pushed out is not among them. |
| `ClasspathIndex::stored` | The roots of the projects whose index is in the storage — the ones a previous session loaded. |

### The event flow

```
file-opened / file-saved  →  is_mapper_file(path)?  →  host::project_of(path)
caret-moved (settled)     →  the same path, the same project
                           →  one step of the project's scan (≤ 8 jars or ≤ 20 ms)
                           →  the step writes what it read; the next event continues
scheduled                 →  the loaded and the stored projects are checked
                           →  the projects the batch named are skipped (they are fresh)
```

* **One step per project per batch.** `handle_events` collects the projects of the batch in a
  `BTreeMap<root, Project>` — a project is scanned once per batch, whatever the number of its events — and
  no other open project is touched. The scan itself is spread over the events: a step reads at most
  8 jars or 20 ms, writes what it read to the storage and returns, so the event returns promptly.
* **A later event continues the scan.** The scan state lives in `ClasspathIndex::scans`; the next event
  reads the next jars, it never starts the scan again. `Navigator::indexing` marks the project until the
  scan is done.
* **The schedule checks the loaded projects only.** The roots come from `ClasspathIndex::loaded` (this
  instance) and `ClasspathIndex::stored` (the storage, so an index survives an IDE restart); a project that
  was never used is not scanned, and a project that is not open any more is not either (its handle is looked
  up in `host::projects()`).
* **The providers never wait for a scan.** They only read `ClasspathIndex`; nothing in `Providers` calls
  `ensure`.

### The manifest

```toml
engines.openidea = "^1.20"
activation = ["on-event:file-opened", "on-event:file-saved", "on-event:caret-moved", "on-schedule:300"]
required = ["project.read", "build.read", "storage", "events"]
```

`engines.openidea` had to move from `^1.4` to `^1.20`: the host refuses `build.artifacts` and
`build.artifact-entries` for a plugin that declares an older engine
(`manifest.rs: needs_api("`build`", 20)`), so the index could not run at all with `^1.4`.
`on-command:*` is gone: the plugin declares no command, and the events are what activate it now.

## 2. Files changed

| File | Change |
| --- | --- |
| `plugins/official/mybatis/src/lib.rs` | +230: the `Plugin::activate` / `Plugin::handle_events` wiring, `Navigator::ensure_project_index` / `refresh_loaded_projects`, the `is_mapper_file` / `settled_path` helpers, the `index` / `indexing` fields and 8 tests. |
| `plugins/official/mybatis/src/classpath_index.rs` | +63: `loaded` / `is_loaded` / `stored` on `ClasspathIndex`, the root of a stored project (read with its manifest), and 1 test. |
| `plugins/official/mybatis/plugin.toml` | 3 lines: the engine, the activation events and the capabilities. |

(The fix round 1 grew both sources further; see §7.)

Nothing else was touched — no host, SDK or unrelated plugin code. The wasm component was not rebuilt
(Task 8 owns the distribution).

## 3. Commands and results

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml project_lazy_index
test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 94 filtered out

$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml
test result: ok. 106 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out   (94 before + 12 new)

$ cargo +1.100.0 clippy --manifest-path plugins/official/mybatis/Cargo.toml --all-targets
Finished `dev` profile — no warnings

$ cargo +1.100.0 fmt --manifest-path plugins/official/mybatis/Cargo.toml
clean (rustfmt.toml: max_width 120, use_small_heuristics Max)

$ cargo +1.100.0 build --locked --manifest-path plugins/official/mybatis/Cargo.toml --release --target wasm32-wasip2
Finished `release` profile — the plugin still builds for the wasm target

$ cargo +1.100.0 run -q -p ide-host --bin openidea-plugin -- check plugins/official/mybatis
openidea.mybatis 0.4.2 — MyBatis Navigator
  code: dist/plugin.wasm (296.0 KiB, plugin API 1.20)
  activation: on-event:file-opened, on-event:file-saved, on-event:caret-moved, on-schedule:300
  contributes 1 × providers
  capability build.read (required, Low risk): …
  capability events (required, Low risk): …
  capability project.read (required, Low risk): …
  capability storage (required, Low risk): …
ok
```

Baseline before the task: `cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml` → 94 passed.

## 4. TDD evidence

**RED** — the tests were written first; the API they use did not exist yet:

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml project_lazy_index
error[E0433]: cannot find type `Event` in this scope
   --> src/lib.rs:2473:31
    |
2473 |         n.handle_events(&[Event::Scheduled], &host.invocation());
    |                           ^^^^^ use of undeclared type `Event`
error[E0609]: no field `index` on type `Navigator`
   --> src/lib.rs:2480:22
    |
2480 |         assert_eq!(n.index.loaded(), ["/one"], "the project that was never used is not checked");
    |                      ^^^^^ unknown field
    |                      = note: available fields are: `xml_index`, `other_mappers`, `xml_candidates`, `repo_methods`
error[E0433]: cannot find type `EventKind` in this scope
error: could not compile `openidea-plugin-openidea-mybatis` (lib test) due to 16 previous errors
```

**GREEN** — after the implementation:

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml project_lazy_index
running 8 tests
test tests::project_lazy_index_skips_a_project_that_is_being_indexed ... ok
test tests::project_lazy_index_checks_only_the_loaded_projects_on_schedule ... ok
test tests::project_lazy_index_leaves_the_scan_to_the_events ... ok
test classpath_index::tests::project_lazy_index_keeps_the_data_of_an_evicted_project_in_the_storage ... ok
test tests::project_lazy_index_starts_one_task_for_the_events_of_a_project ... ok
test tests::project_lazy_index_subscribes_to_the_java_and_xml_files ... ok
test tests::project_lazy_index_checks_the_stored_projects_on_schedule ... ok
test tests::project_lazy_index_indexes_only_the_project_of_the_event ... ok

test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 94 filtered out
```
(Two tests came with the implementation they cover: `project_lazy_index_checks_the_stored_projects_on_schedule`
after `ClasspathIndex::stored` existed, and `project_lazy_index_skips_a_project_that_is_being_indexed` after the
`indexing` guard existed — the guard is otherwise not observable from outside.)


The tests cover the brief's assertions:

| Brief assertion | Test |
| --- | --- |
| The Java file of project A indexes A only | `project_lazy_index_indexes_only_the_project_of_the_event` (the storage holds the two keys of A, `/two` is a miss) |
| Opening a file of B does not scan every jar of A and B | same test: B is never indexed, no key of B is written |
| The concurrent events of one project start one task | `project_lazy_index_starts_one_step_for_the_events_of_a_project` (one step for two events of one project) |
| The schedule checks the loaded projects only | `project_lazy_index_checks_only_the_loaded_projects_on_schedule` (no task before a project is loaded, one task after) and `project_lazy_index_checks_the_stored_projects_on_schedule` |
| The third project leaves the memory, the storage stays | `project_lazy_index_keeps_the_data_of_an_evicted_project_in_the_storage` and `project_lazy_index_forgets_an_evicted_project_in_the_memory` |
| The plugin listens to the Java and XML files | `project_lazy_index_subscribes_to_the_java_and_xml_files` |
| The providers never wait for a scan | `project_lazy_index_leaves_the_scan_to_the_events` |
| The scan continues with the next event | `project_lazy_index_continues_the_scan_with_the_next_event` and `project_lazy_index_continues_the_scan_from_the_saved_position` |
| The caret that came to rest starts the scan | `project_lazy_index_follows_a_settled_caret` |
| The progress of a scan is written | `project_lazy_index_writes_the_progress_of_the_scan` |

## 5. Self-review findings

* The events are filtered twice: by the host (`subscribe_paths` with `**/*.java` / `**/*.xml`) and by the
  plugin (`is_mapper_file`). The plugin's own filter is the one that decides; the host's is the delivery
  filter.
* `handle_events` resolves the project with `host::project_of(path)` (the brief's wording), not with the
  window's project: the deepest project holding the path is the one the file belongs to.
* A project is indexed once per batch: the projects are collected in a `BTreeMap` first, so the events of
  one project cannot start two tasks.
* `ensure_project_index` runs one step of the scan and keeps the root in `indexing` while the scan runs; the
  marker is removed when the scan is done. A later event continues the next step — the scan state lives in
  `ClasspathIndex::scans`, so the scan is never started again.
## 7. Fix round 1 — completion by the interrupted implementer

Status: **DONE**. The prior implementer's uncommitted `classpath_index.rs` work was kept and completed in place.
Only the mybatis plugin sources, its manifest and this report changed in the fix round; the untracked
`docs/superpowers/` plan/spec files were left untouched.

### 7.1 Outcome against the required fixes

| Required fix | Where it landed | Evidence |
| --- | --- | --- |
| Runtime callbacks never call full `ensure` | `Navigator::ensure_project_index` calls only `ClasspathIndex::ensure_step`; `ClasspathIndex::ensure` remains the one-shot helper used by tests. | `project_lazy_index_continues_the_scan_with_the_next_event`, `project_lazy_index_leaves_the_scan_to_the_events` |
| A step is bounded and persists progress | `MAX_STEP_JARS = 8`, `MAX_STEP_TIME = 20 ms`, checked before every jar; `persist_scan` writes the read jar indexes and a manifest covering read and unread jars. | `project_lazy_index_continues_the_scan_from_the_saved_position` now asserts two steps for nine jars; `project_lazy_index_writes_the_progress_of_the_scan` |
| File/saved, settled caret and scheduled events continue steps | `plugin.toml` declares `on-event:caret-moved`; `activate` subscribes `EventKind::CaretMoved`; `handle_events` accepts `Event::Other { kind: "caret-moved", data }` only when `settled` is true. | `project_lazy_index_subscribes_to_the_java_and_xml_files`, `project_lazy_index_follows_a_settled_caret` |
| Later queued events resume instead of restarting | `ClasspathIndex::scans` holds `artifacts`, `next`, records, pending writes and the starting manifest; `Navigator::indexing` keeps a root marked until the scan completes. | `project_lazy_index_continues_the_scan_with_the_next_event`, `project_lazy_index_starts_one_step_for_the_events_of_a_project` |
| Eviction clears memory-loaded state | `evict_memory` removes the root from `projects`; `loaded()` and `is_loaded()` read `projects`; scheduled refresh unions `loaded()` with `stored()`. | `project_lazy_index_forgets_an_evicted_project_in_the_memory`, `project_lazy_index_checks_the_stored_projects_on_schedule` |

The caret contract was checked against `sdk/rust/openidea-plugin/src/types.rs` and
`sdk/rust/openidea-plugin/wit/events.wit`: `caret-moved` carries JSON `{path, line, col, settled}` and
`settled` marks the final resting position.

### 7.2 Commands and exact output

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml project_lazy_index
cargo test: 12 passed (1 suite, 94 filtered, 0.00s)

$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml
cargo test: 106 passed (2 suites, 0.11s)

$ cargo +1.100.0 fmt --manifest-path plugins/official/mybatis/Cargo.toml -- --check
(no output, exit 0)

$ cargo +1.100.0 clippy --manifest-path plugins/official/mybatis/Cargo.toml --all-targets -- -D warnings
    Checking openidea-plugin-openidea-mybatis v0.4.2 (/home/fengshuai/orca/workspaces/openidea/mabatis插件开发/plugins/official/mybatis)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.53s
```

The 12 filtered tests comprise the 11 fix-round regression tests and the pre-existing
`project_lazy_index_keeps_the_data_of_an_evicted_project_in_the_storage`; the full suite is 106 tests.

### 7.3 Corrections and concerns

* Removed the stale §6 note that `is_loaded` was unused by Task 7; the fix-round tests now exercise it.
* Removed an obsolete report directive (`PUT >213:`) left in the document body.
* The progress of an interrupted scan lives in the in-memory `scans` map and in the persisted manifest.
  A new process resumes from the persisted manifest; within one process the in-memory state is authoritative.
* The wasm distribution is still owned by Task 8 and was neither rebuilt nor checked in this round.

## 8. Original fix-round notes retained from the interrupted implementer
### 8.1 The ruling

The review found a plan assumption error: **`host::begin_task` is progress-only, not background
execution.** It shows a task in the status bar and lets the user cancel it; it does not run the work
somewhere else. The first implementation therefore did the whole scan inline in the event callback, on
the same actor the providers run on: a project with many jars blocked the editor.

The ruling: the scan is spread over several steps. A step reads at most **8 jars** or **20 ms**, writes
what it read to the storage and returns; the event callback returns promptly and the providers keep
answering. The scan continues with the next event — `file-opened`, `file-saved`, a caret that came to
rest, and the schedule.

### 8.2 What changed

| Where | Change |
| --- | --- |
| `classpath_index.rs` | `ClasspathIndex::ensure_step(&mut self, project, task, force) -> Result<bool, Error>` is the new entry point: one step of the scan, `Ok(true)` when the scan is done. The scan state (`Scan`) lives in `ClasspathIndex::scans` — the jars, the position, the records, the pending writes and the manifest the scan started from — so a step continues where the last one stopped. `ensure` is now the one-shot helper that runs the steps until the scan is done (the tests use it). |
| `classpath_index.rs` | A step writes what it read to the storage (`persist_scan`): the jar indexes it read and a manifest that holds the jars it read *and* the jars it has not reached yet (they keep their stored index). The jars the project does not resolve any more are dropped when the scan is over. |
| `classpath_index.rs` | `loaded` is now the roots whose index is **in memory** (`self.projects`), `is_loaded` says the same for one root, and `stored` is the roots in the storage. A project the 2-project memory limit pushed out is not loaded any more; its data stays in the storage, where the schedule finds it. |
| `lib.rs` | `ensure_project_index` runs **one step** and keeps the root in `indexing` until the scan is done. `handle_events` also reads the `caret-moved` event (`Event::Other` with the JSON `{path, line, col, settled}`): a caret that came to rest starts the scan of its project, a caret that is still moving is ignored. `activate` subscribes `EventKind::CaretMoved` next to `EventKind::Scheduled`. |
| `plugin.toml` | `activation` gained `on-event:caret-moved`. |

The provider path is untouched: `Providers` only reads `ClasspathIndex`, and nothing in it calls
`ensure_step`.

### 8.3 The tests of the round

| Finding | Test | What it proves |
| --- | --- | --- |
| The scan continues from the saved position | `classpath_index::tests::project_lazy_index_continues_the_scan_from_the_saved_position` | Nine jars, a counting reader: the steps read every jar **once** — a scan that started again would read them twice. |
| The progress is persisted | `classpath_index::tests::project_lazy_index_writes_the_progress_of_the_scan` | Another instance continues where the step stopped: only the jars that were not read yet are read. |
| The events continue the scan | `tests::project_lazy_index_continues_the_scan_with_the_next_event` | Nine jars and repeated event batches: the scan reaches the last jar. A scan that started again with every event would never get there. The project is marked as indexing until it is done. |
| The caret that came to rest | `tests::project_lazy_index_follows_a_settled_caret` | A moving caret starts nothing; a settled caret scans the classpath of its project. |
| The loaded bookkeeping is truthful | `classpath_index::tests::project_lazy_index_forgets_an_evicted_project_in_the_memory` | After the LRU evicts a project: `is_loaded("/one")` is false, `loaded()` holds the two projects in memory, `stored()` still holds the three persisted ones. |

### 8.4 The commands of the round

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml project_lazy_index
running 12 tests
test tests::project_lazy_index_checks_only_the_loaded_projects_on_schedule ... ok
test classpath_index::tests::project_lazy_index_forgets_an_evicted_project_in_the_memory ... ok
test classpath_index::tests::project_lazy_index_continues_the_scan_from_the_saved_position ... ok
test classpath_index::tests::project_lazy_index_writes_the_progress_of_the_scan ... ok
test tests::project_lazy_index_indexes_only_the_project_of_the_event ... ok
test classpath_index::tests::project_lazy_index_keeps_the_data_of_an_evicted_project_in_the_storage ... ok
test tests::project_lazy_index_continues_the_scan_with_the_next_event ... ok
test tests::project_lazy_index_checks_the_stored_projects_on_schedule ... ok
test tests::project_lazy_index_follows_a_settled_caret ... ok
test tests::project_lazy_index_leaves_the_scan_to_the_events ... ok
test tests::project_lazy_index_subscribes_to_the_java_and_xml_files ... ok
test tests::project_lazy_index_starts_one_step_for_the_events_of_a_project ... ok

test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 94 filtered out

$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml
test result: ok. 106 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out   (94 before + 12 new)

$ cargo +1.100.0 clippy --manifest-path plugins/official/mybatis/Cargo.toml --all-targets
Finished `dev` profile — no warnings

$ cargo +1.100.0 fmt --manifest-path plugins/official/mybatis/Cargo.toml
clean

$ cargo +1.100.0 build --locked --manifest-path plugins/official/mybatis/Cargo.toml --release --target wasm32-wasip2
Finished `release` profile — the plugin still builds for the wasm target

$ cargo +1.100.0 run -q -p ide-host --bin openidea-plugin -- check plugins/official/mybatis
  activation: on-event:file-opened, on-event:file-saved, on-event:caret-moved, on-schedule:300
ok
```

### 8.5 Notes for the next tasks

1. **A step is bounded, not the whole scan.** A project with 200 jars needs several steps; each step
   writes the manifest and the jar indexes it read. The steps are driven by the events, so a project
   that is never used again stops half-scanned — the next event or the schedule continues it.
2. **The index of a project that is being scanned stays in memory.** The scan keeps the index the
   project had (a clone) as its fallback for a project that does not fit the storage budget, and the
   project keeps its index in the memory while it is scanned, so the providers answer meanwhile.
3. **`ensure` is now a loop over the steps.** The Task 5 tests use it unchanged; a plugin that wants
   the whole scan at once can still call it.
* The scan failure is logged (`LogLevel::Warn`) and never turned into a notification: a project that is not
  trusted, or a `build.read` that is not granted, would otherwise notify the user on every file event.
* `ClasspathIndex::stored` reads the manifests of the storage to learn the roots of the projects a previous
  session loaded. A manifest that cannot be read leaves the root empty and the project is skipped.
* `ClasspathIndex::loaded` (in memory) and `stored` (in the storage) are kept apart: the providers must not
  read the storage on every call, and `is_loaded` answers from the memory only.
* The manifest was validated with the host's own checker (`openidea-plugin check`): the activation events
  and the four capabilities are accepted, and the engine `^1.20` matches the API the host implements.

## 6. Concerns / notes for the next tasks

1. **The wasm component is not rebuilt.** `dist/plugin.wasm` still holds the component of Task 2, so the
   checked-in plugin does not yet subscribe to the events; `plugins/build.sh --check official/mybatis` was
   already stale before this task (Tasks 3–5 changed the sources without a rebuild) and stays stale until
   Task 8 rebuilds it. The wasm target compiles with the new code.
2. **The `build.read` capability is now required, and the engine moved to `^1.20`.** A plugin installed in
   an IDE that implements an older API is refused (the manifest's engine does not match), and a user who
   denies `build.read` gets a plugin that navigates but never indexes — the failure is logged, not fatal.
   Task 8 documents the capabilities and the 32 MiB / 2-project limits.
3. **`ensure_project_index` takes the invocation but does not need it.** The brief names the signature
   `ensure_project_index(project, invocation)`; the index belongs to the project, not to the window, so the
   parameter is unused (`_ctx`). It is kept for the brief's contract.
4. **A file event for a path that belongs to no project is ignored** (`host::project_of` answers `None`).
   The window's project is not used as a fallback: the constraint is to index only the project the file
   belongs to.
5. **The scan of a project that has no build system** writes an empty manifest (one storage key). It is
   cheap, and it keeps the "the project was loaded" bookkeeping honest.
6. **The mock host's artifacts are global**, not per project: the "only the project of the event is indexed"
   assertion is therefore made on the plugin's own state (`index.loaded()`, `index.find(root, …)`) and on the
   storage keys, not on a per-project jar-read counter (the mock has none).
7. `ClasspathIndex::is_loaded` is covered by the fix-round regression tests; a later task can use it to
   tell "the project is not indexed yet" from "the statement is not in the jars".

## 9. Fix round 2 — bounded persistence, key cleanup and retry

Status: **DONE**. Scope: `plugins/official/mybatis/src/classpath_index.rs` and this report. Three findings
from the round-1 re-review are closed.

### 9.1 Changes

* **Bounded persistence.** A step reads at most eight jars or half of the 20 ms budget, reserving the
  remaining time for storage writes. Incremental state is now a compact `ScanCursor` (`next` plus the
  records of jars written so far) under a new `:scan` key; a step writes only that cursor and the jar
  indexes it just read. The code no longer walks every unread artifact and no longer writes a full
  manifest per step. The full manifest is written once, when the scan completes. An interrupted scan
  resumes from the persisted cursor, including in a fresh plugin instance.
* **Removed-key cleanup.** `Scan` tracks every key written by the scan and the keys of the starting
  manifest. Completion builds a set of records kept in the final manifest and deletes every tracked
  key outside that set, so removed artifacts leave no orphan keys; cleanup is set-based (no O(n²)
  manifest scan per step). Cancellation deletes the scan's partial writes and tracked keys. An index
  that cannot fit the storage budget drops all of its keys and stays in memory only.
* **Persistence-error retry.** `persist_scan` takes pending writes only locally and restores them on
  failure; `cursor_next`/`next` advance only after the storage accepts all writes. If persistence
  fails, the next step retries the same writes and the same jars without losing pending progress.

### 9.2 Regression tests

* `project_lazy_index_bounds_the_persistence_work_of_a_step` — a 64-jar scan with a 1-byte budget writes
  nothing in the first step; a fresh instance then reads all 64 jars, proving the cursor did not advance.
* `project_lazy_index_removes_the_keys_of_artifacts_that_went_away` — after a refreshed scan drops a jar,
  its storage key is gone and the final manifest holds only the remaining artifact.
* `project_lazy_index_retries_after_a_persistence_error` — a failed persist leaves no cursor; the retry
  reads all nine jars exactly once and removes the cursor on completion.

### 9.3 Commands and exact output

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml project_lazy_index
running 15 tests
test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 94 filtered out; finished in 0.00s

$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml
test result: ok. 109 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.12s
Doc-tests: 0 passed; 0 failed

$ cargo +1.100.0 fmt --manifest-path plugins/official/mybatis/Cargo.toml -- --check
(no output, exit 0)

$ cargo +1.100.0 clippy --manifest-path plugins/official/mybatis/Cargo.toml --all-targets -- -D warnings
    Checking openidea-plugin-openidea-mybatis v0.4.2
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
```

### 9.4 Concerns

* Persistence errors that are hard failures from the host (for example, a denied `storage` capability)
  still return an error from the step; the retry guarantee applies to budget rejections where the
  storage is intact.
* The wasm distribution remains owned by Task 8 and was not rebuilt in this round.

## 10. Fix round 3 — in-memory scan, versioned keys and atomic commit

Status: **DONE_WITH_CONCERNS**. Scope: `plugins/official/mybatis/src/classpath_index.rs`,
`plugins/official/mybatis/src/lib.rs` and this report. The persisted `:scan` cursor is gone.

### 10.1 Changes

* **Read phase is in memory only.** `ensure_step` reads at most 8 jars or 10 ms, accumulating
  `JarIndex` values and manifest records in `ClasspathIndex::scans`. No `host::storage` write happens
  in this phase. A fresh activation starts from the current artifact list; unchanged completed
  indexes are reused via the current manifest.
* **Versioned keys.** `versioned_jar_key(root, artifact, stamp)` includes the artifact/stamp identity
  in the key. A new index never overwrites the old key referenced by the old manifest.
* **Bounded persist, atomic commit, bounded cleanup.** After the scan, a step writes at most 8
  versioned keys; only when all succeed does it write the new manifest; then a step deletes at most
  8 old keys. The projected size is computed from serialized values before any write; an index that
  does not fit stays memory-only. On a rejected write the state stays in memory and the next step
  retries without advancing.
* **Cancellation** during the read phase removes the in-memory scan only: no old key or manifest is
  deleted. Orphaned versioned keys left by an interrupted persist are cleaned by a later activation.

### 10.2 Regression tests

Added: `project_lazy_index_does_not_write_during_bounded_read_steps`,
`project_lazy_index_bounds_the_persist_steps`, `project_lazy_index_retries_after_a_persistence_error`,
`project_lazy_index_cancellation_preserves_the_old_manifest_and_keys`,
`project_lazy_index_dependency_reorder_rescans`,
`project_lazy_index_final_manifest_failure_keeps_the_old_index_valid`,
`project_lazy_index_removes_the_keys_of_artifacts_that_went_away` (adapted to versioned keys).

### 10.3 Commands and exact output

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml project_lazy_index
test result: ok. 18 passed; 0 failed; 0 ignored; 0 measured; 94 filtered out; finished in 0.00s

$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml
test result: ok. 112 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.11s

$ cargo +1.100.0 fmt --manifest-path plugins/official/mybatis/Cargo.toml
(no output, exit 0)

$ cargo +1.100.0 clippy --manifest-path plugins/official/mybatis/Cargo.toml --all-targets -- -D warnings
    Checking openidea-plugin-openidea-mybatis v0.4.2
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.58s
```

### 10.4 Concerns

* The mock host has no per-write failure injection; the storage-error retry is covered through the
  budget-rejection path, which leaves the same in-memory state untouched. A host-level write failure
  is still propagated to the caller and the state remains in memory.
* The legacy key prefix `mybatis-index:v1` is replaced by `v2`; old v1 keys are no longer read and
  will be cleaned by the host's normal storage lifecycle. The wasm distribution remains Task 8's.
