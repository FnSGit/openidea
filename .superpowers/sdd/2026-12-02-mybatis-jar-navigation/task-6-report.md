# Task 6 report — the plugin queries the host classpath index

## Status

**DONE**. The plugin no longer scans the dependency jars itself: it asks the host's background
library index (`Project::search_classpath_text`) and reads the matching jar entry
(`Project::build_artifact_entries`). The plugin's own classpath index, its storage, its events and
its caret handling are gone.

Branch: `plugin/mybatis-plugin` · Base: `e378a1cd8` ·
Commits: `8384aba7537c12c4cc20a3f040fad80629f763ea` (`refactor(mybatis): query the host classpath
index`) and the fix round that carries this report (`fix(mybatis): narrow the classpath fallback
query`).

> This report replaces the earlier one, which described the event-driven lazy index that Task 6
> removed.

## 1. What the plugin does now

### The host-query flow

```
statement lookup (namespace, id)
   → the project's own XML: the file named like the type, then the namespace search
   → the project's candidates that hold the namespace AND the statement id   ← first answer
   → nothing?  the host's classpath index:
        search_classpath_text(namespace query)        → the jar entries that name the namespace
        build_artifact_entries(jar, entry path)       → the XML of that entry
        parse_xml(text)                               → keep the mapper of that namespace
                                                        whose statements hold the id
        → "{artifact}!/{entry}" + XML + the statement's range
```

* **The project comes first.** `xml_for_statement` returns the project's candidates untouched; the
  classpath is asked only when the project yields none. A project XML that has the namespace but
  not the statement therefore does **not** end the lookup — it falls back to the jar (the plan's
  review-focus case).
* **The query is the namespace alone.** The pattern is
  `namespace\s*=\s*["']<namespace>["']` (the namespace is regex-escaped); the statement id is *not*
  part of the query. The host counts matches, not files, so a query that also names the id could be
  cut short by the host's cap before the wanted entry. The id is applied after the XML is parsed.
* **Every candidate is checked again.** The host matches the text of a line, so an entry that names
  the namespace in a comment is found too. Each entry is parsed and kept only when its mapper is the
  wanted namespace and it holds the wanted statement.
* **A truncated search is not silently complete.** `TextSearch::limit_hit` means the host's cap cut
  the answer short; the entries that were found are still returned, and a warning is logged
  (`the classpath of <namespace> is not searched completely`).
* **The entry is read by its own path.** `build_artifact_entries` is called with the entry path as
  the glob, so one entry is read and not the whole jar; `**/*.xml` is the fallback for an entry path
  that carries a glob metacharacter of its own.

### The manifest

```toml
engines.openidea = "^1.20"
activation = ["on-language:java", "on-language:xml"]
required = ["project.read", "build.read"]
```

`storage` and `events` are gone with the index; the plugin asks the host on demand and listens to
the two languages it serves.

## 2. Files changed

| File | Change |
| --- | --- |
| `plugins/official/mybatis/src/classpath_index.rs` | **Deleted** (−1444): the plugin's jar scan, its storage manifest, its persisted cursor and its LRU eviction. |
| `plugins/official/mybatis/src/lib.rs` | −312/+159 in the refactor: the index/event/caret/storage state removed, `Navigator::classpath_xml_for_statement` added, the project candidates kept first. Fix round: the query narrowed to the namespace, `limit_hit` logged, three tests. |
| `plugins/official/mybatis/Cargo.toml` | `serde` and `serde_json` dropped (only the deleted module and the caret JSON used them). |
| `plugins/official/mybatis/Cargo.lock` | the plugin package depends on `openidea-plugin` alone. |
| `plugins/official/mybatis/plugin.toml` | `required = ["project.read", "build.read"]`, `activation = ["on-language:java", "on-language:xml"]`. |

No host, SDK or other plugin code was touched.

## 3. Commands and exact results

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml classpath_query
running 3 tests
test tests::classpath_query_logs_a_classpath_that_was_not_searched_completely ... ok
test tests::classpath_query_is_not_asked_when_the_project_holds_the_statement ... ok
test tests::classpath_query_finds_the_statement_in_a_dependency_jar ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 78 filtered out; finished in 0.00s

$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml
running 81 tests
test result: ok. 81 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.09s
running 0 tests
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

$ cargo +1.100.0 fmt --manifest-path plugins/official/mybatis/Cargo.toml -- --check
(no output, exit 0)

$ cargo +1.100.0 clippy --manifest-path plugins/official/mybatis/Cargo.toml --all-targets -- -D warnings
    Checking openidea-plugin-openidea-mybatis v0.4.2 (/home/fengshuai/orca/workspaces/openidea/mabatis插件开发/plugins/official/mybatis)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.46s

$ cargo +1.100.0 test -p ide-host --test plugins official_mybatis
running 1 test
test official_mybatis_navigates_between_interface_and_xml ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 199 filtered out; finished in 0.11s
```

Baseline before the task: the plugin suite had 112 tests (79 after the obsolete index/event/caret/
storage tests were removed, 81 with the fix round's three classpath tests).

## 4. TDD evidence

**RED — before the fallback existed** (the test was written first; the classpath was not consulted
yet, so the project's stub XML — which has the namespace but not the statement — was the only
answer and the lookup found nothing):

```
$ cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml classpath_query
running 1 test
test tests::classpath_query_finds_the_statement_in_a_dependency_jar ... FAILED

---- tests::classpath_query_finds_the_statement_in_a_dependency_jar stdout ----
thread 'tests::classpath_query_finds_the_statement_in_a_dependency_jar' panicked at src/lib.rs:2817:9:
assertion `left == right` failed: []
  left: 0
 right: 1

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 112 filtered out; finished in 0.00s
```

**RED — the negative jar candidate** (fix round: a jar entry that names the namespace in a comment
and holds the same statement id under another mapper). The first version of the fixture put the
comment after the `<mapper>` tag, and the plugin's parser — which does not skip comments — then
read the commented namespace as the mapper's own:

```
running 2 tests
test tests::classpath_query_finds_the_statement_in_a_dependency_jar ... FAILED
test tests::classpath_query_is_not_asked_when_the_project_holds_the_statement ... ok

---- tests::classpath_query_finds_the_statement_in_a_dependency_jar stdout ----
thread 'tests::classpath_query_finds_the_statement_in_a_dependency_jar' panicked at src/lib.rs:2592:9:
assertion `left == right` failed: [("/m2/mapper.jar!/mapper/IspSignBusiInfoMapper.xml", …),
 ("/m2/other.jar!/mapper/OtherMapper.xml", …)]
  left: 2
 right: 1

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 78 filtered out; finished in 0.00s
```

With the comment before the `<mapper>` tag the entry parses as the other mapper and is rejected by
the plugin's own filter — the behaviour the test pins.

**GREEN** — the three focused tests, the full suite, fmt and clippy as printed in §3.

## 5. The tests of the round

| Test | What it pins |
| --- | --- |
| `classpath_query_finds_the_statement_in_a_dependency_jar` | The project's XML holds the namespace but not the statement: the lookup falls back to the jar and resolves `/m2/mapper.jar!/mapper/IspSignBusiInfoMapper.xml` with the statement's range. The jar also holds an entry that names the namespace in a comment and holds the same id under another mapper — it is **not** an answer. The query is asserted to be a regex that names the namespace and **not** the id. |
| `classpath_query_is_not_asked_when_the_project_holds_the_statement` | When the project's XML holds the statement, the classpath search is **not** called at all (the mock counts the calls: 0) and the answer is the project's XML. |
| `classpath_query_logs_a_classpath_that_was_not_searched_completely` | A search the host cut short (`limit_hit`) returns what was found and logs the warning, so the answer is not passed off as the whole classpath. |

The definition, line-marker and completion behaviour of the plugin is unchanged: the suite's other
78 tests (mapper interface ↔ XML both ways, result maps, `<sql>`/`<include>`, annotation SQL,
`#{…}` parameters, repository statements, UTF-16 columns) pass as before.

## 6. Notes and concerns

* **The wasm component was not rebuilt** — `plugins/official/mybatis/dist/plugin.wasm` and its
  `plugin.wasm.sources` fingerprint are stale for this change (they were already stale for the
  SDK/WIT changes of Tasks 1–5). The rebuild and the fingerprint check belong to Task 8
  (`plugins/build.sh --check official/mybatis`).
* **The plugin version is still 0.4.2** and the change notes still describe 0.4.2; the version bump
  to 0.5.0 and the capability/activation documentation are Task 8's.
* **The plugin asks the host on every project miss.** The host's answer is an in-memory index query
  and the jar entry is read only for the entries the query names; the plugin keeps no classpath
  state of its own, so there is nothing to invalidate when a jar changes — the host's index does
  that.
