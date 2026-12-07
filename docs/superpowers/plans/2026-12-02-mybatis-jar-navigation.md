# MyBatis Mapper/XML 与依赖 JAR 跳转实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 OpenIDEA 能按 MyBatis XML `namespace + statement id` 在 Mapper/Repository Java 与项目 XML、依赖 JAR XML 之间双向跳转，并通过持久化增量索引控制多项目资源开销。

**Architecture:** 在插件宿主新增 API 1.20 的受控 artifact 列表与归档条目读取；MyBatis 插件增加 Repository/DaoSupport 语句解析、项目 XML statement 级查找、持久化 classpath XML 增量索引。导航继续使用现有 `definition` / `line-markers` provider，直接返回 `jar!/entry` 路径。

**Tech Stack:** Rust、WIT Component Model、wasmtime、OpenIDEA Rust Plugin SDK、serde/serde_json、ide-vfs、Maven/Gradle build model、Vitest/Playwright（仅端到端验证）。

**Spec:** `docs/superpowers/specs/2026-12-02-mybatis-jar-navigation-design.md`

## Global Constraints

- 新增宿主接口随 API 1.20.0 发布；不修改 API 1.19 已发布记录字段或函数签名。
- 插件版本提升到 0.5.0，`engines.openidea = "^1.20"`。
- artifact API 需要 `build.read` 与 trusted project；不申请 `fs.read`。
- 插件只需要 `project.read`、`build.read`；不申请 `storage`、`events` 或 `fs.read`。
- classpath 文本索引由原生宿主后台按项目懒加载，首次只扫描新增或指纹变化的 JAR。
- 已完成索引缓存到插件 cache 目录（按项目 key，LRU 4，项目关闭清理）；插件查询不等待后台扫描，刷新失败保留上一份有效索引。
- JAR entry 路径必须拒绝空路径、绝对路径和 `..`；单条目最多 16 MiB，单次总文本最多 32 MiB。
- 所有位置使用 UTF-16 行列；路径使用 IPC 分隔符。
- 官方插件组件受 WIT 变化影响，最终需重建并更新 `dist/plugin.wasm.sources`。

## Review Focus

- 同一 namespace 的项目 XML 缺少目标 statement id 时必须回退 JAR，不能因 namespace 命中而提前返回。测试归 Task 4。
- Repository 方法名与 XML id 不同时，以方法体 statement 表达式为准。测试归 Task 3。
- 多项目同时打开时，宿主只索引当前项目；插件查询必须非阻塞。测试归 Task 5。
- JAR 新增、更新、删除后，宿主缓存只增量更新对应 artifact。测试归 Task 5。
- XML 仅在依赖 JAR、Mapper class 在另一个 JAR 时，反向跳转仍能找到 class。测试归 Task 7。

---

### Task 1: API 1.20 WIT、SDK 类型与 MockHost

**Files:**
- Modify: `wit/plugin.wit`
- Modify: `wit/workspace.wit`
- Modify: `crates/ide-extension/src/manifest.rs`
- Modify: `crates/ide-plugin/src/runtime.rs`
- Modify: `crates/ide-plugin/src/types.rs`
- Modify: `crates/ide-plugin/src/wit_host.rs`
- Modify: `sdk/rust/openidea-plugin/src/lib.rs`
- Modify: `sdk/rust/openidea-plugin/src/types.rs`
- Modify: `sdk/rust/openidea-plugin/src/host.rs`
- Modify: `sdk/rust/openidea-plugin/src/mock.rs`
- Modify: `sdk/rust/openidea-plugin/wit/*.wit`
- Test: `crates/ide-plugin/tests/api_compat.rs`
- Test: `sdk/rust/openidea-plugin/tests/`

**Interfaces:**
- Produces:
  - `openidea_plugin::BuildArtifact { path: String, stamp: String }`
  - `openidea_plugin::ArtifactEntry { artifact_path: String, entry_path: String, text: Option<String> }`
  - `Project::build_artifacts(&self) -> Result<Vec<BuildArtifact>, Error>`
  - `Project::build_artifact_entries(&self, artifacts: &[String], glob: &str, limit: u32) -> Result<Vec<ArtifactEntry>, Error>`
  - `MockHost::set_build_artifacts(...)`、`MockHost::set_build_artifact_entries(...)`

- [ ] **Step 1: 写 WIT/API 版本失败测试**

在 `crates/ide-plugin/tests/api_compat.rs` 增加断言：`API_VERSION == "1.20"`、WIT package 为 `openidea:plugin@1.20.0`，并检查 `build-artifact`、`artifact-entry`、`artifacts`、`artifact-entries` 存在。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p ide-plugin --test api_compat`
Expected: FAIL，版本仍为 1.19 且新接口不存在。

- [ ] **Step 3: 更新 WIT 与版本常量**

- `wit/plugin.wit` 与 `wit/workspace.wit` 的 package 改为 `@1.20.0`。
- 在 `build` interface 增加设计文档中的 `build-artifact`、`artifact-entry`、`artifacts`、`artifact-entries`。
- `ENGINE_VERSION = "1.20.0"`，`API_VERSION = "1.20"`。
- 同步 `sdk/rust/openidea-plugin/wit/`。

- [ ] **Step 4: 增加 Rust/SDK 类型和 HostApi 方法**

在 `ide-plugin` 与 SDK 中增加 `BuildArtifact`、`ArtifactEntry`。`HostApi` 增加：

```rust
fn build_artifacts(&self, root: &Path) -> Result<Vec<BuildArtifact>, HostError>;
fn build_artifact_entries(
    &self,
    root: &Path,
    artifacts: &[String],
    glob: &str,
    limit: usize,
) -> Result<Vec<ArtifactEntry>, HostError>;
```

`wit_host.rs` 的 `build::Host` 实现要求 `Capability::BuildRead` 并委托 `HostApi`。`HostApi` 新方法提供默认空实现；`PluginApi` 的 `require_api("`build`", 20)` 与 trust 检查在 Task 2 接入。

- [ ] **Step 5: 实现 SDK 包装与 MockHost**

`Project` 方法调用 WIT；`MockHost` 保存 artifact 与 entry 数据，并提供 setter。未设置时返回空列表。

- [ ] **Step 6: 运行 API/SDK 测试**

Run: `cargo test -p ide-plugin --test api_compat`
Run: `cargo test --manifest-path sdk/rust/openidea-plugin/Cargo.toml`
Expected: PASS。

- [ ] **Step 7: Commit**

Commit: `feat(plugin-api): add resolved build artifact access`

---

### Task 2: 宿主 artifact 路径解析与归档读取

**Files:**
- Create: `crates/ide-host/src/plugins/build_artifacts.rs`
- Modify: `crates/ide-host/src/plugins/mod.rs`
- Modify: `crates/ide-host/src/plugins/api.rs`
- Modify: `crates/ide-host/src/plugins/build_graph.rs`
- Modify: `crates/ide-host/src/ops/build.rs`（仅增加 Gradle reactor 模块目录字段）
- Modify: `crates/ide-sdk/src/libraries.rs`
- Test: `crates/ide-host/src/plugins/build_artifacts.rs`
- Test: `crates/ide-host/tests/plugins.rs`

**Interfaces:**
- Consumes: Task 1 的 `BuildArtifact`、`ArtifactEntry`。
- Produces:
  - `PluginWorkspace::build_artifacts(root) -> Result<Vec<BuildArtifact>, HostError>`
  - `PluginWorkspace::build_artifact_entries(root, artifacts, glob, limit) -> Result<Vec<ArtifactEntry>, HostError>`
  - `build_artifacts::resolve(root: &Path, graph: &BuildGraph, settings: &Settings) -> Result<Vec<BuildArtifact>, HostError>`
  - `build_artifacts::entries(root: &Path, allowed: &[BuildArtifact], requested: &[String], glob: &str, limit: usize) -> Result<Vec<ArtifactEntry>, HostError>`

- [ ] **Step 1: 写宿主解析失败测试**

新增单元测试，使用临时 Maven/Gradle 仓库布局验证：

```rust
let artifacts = resolve(&root, &graph, &settings).unwrap();
assert!(artifacts.iter().any(|a| a.path.ends_with("mapper-1.0.jar")));
assert!(artifacts.iter().all(|a| !a.stamp.is_empty()));
```

覆盖 installed SNAPSHOT、classifier JAR、Gradle hash 目录、reactor `target/*.jar` / `build/libs/*.jar`。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p ide-host plugins::build_artifacts`
Expected: FAIL，模块不存在。

- [ ] **Step 3: 实现 artifact 解析**

- 从 `PluginWorkspace::build_graph(root)` 获取 Maven/Gradle 依赖，并加载项目 effective settings。
- 复用/补强 `ide_sdk::libraries` 的 Maven/Gradle 路径解析。
- 加入已打包 reactor 模块 JAR。
- 去重、过滤 sources/javadoc/POM、检查文件存在。
- 用 `metadata.len()` 与 `modified()` 生成 `<mtime-ms>:<len>` stamp。

- [ ] **Step 4: 写归档读取失败测试**

测试 `artifact-entries`：

- 接受当前项目 artifact 路径。
- 拒绝非 artifact 的任意绝对路径。
- `**/*.xml` 返回 UTF-8 文本。
- `**/*.class` 返回 `text: None`。
- 拒绝 `../`、绝对 entry、空 entry。
- 遵守 entry 数量与大小限制。

- [ ] **Step 5: 实现归档枚举与读取**

使用 `ide_vfs::read_archive_dir` 递归枚举，`read_archive_entry` 读取，`globset` 匹配 entry。读取前检查大小；文本解码复用 `ide_vfs::load_text` 或等价 UTF-8 解码。

- [ ] **Step 6: 接入 PluginWorkspace/HostApi**

`PluginWorkspace` 增加默认空实现；`HostWorkspace` 使用真实 `Project` 实现。`PluginApi` 在新 API 上执行 `require_api("`build`", 20)` 和 trust 检查后委托 workspace。

- [ ] **Step 7: 运行宿主测试**

Run: `cargo test -p ide-host plugins::build_artifacts`
Run: `cargo test -p ide-host --test plugins build_artifacts`
Expected: PASS。

- [ ] **Step 8: Commit**

Commit: `feat(plugin-host): read resolved dependency jar entries`

---

### Task 3: 插件 Repository/DaoSupport Java 解析器

**Files:**
- Create: `plugins/official/mybatis/src/java_repository.rs`
- Modify: `plugins/official/mybatis/src/lib.rs`
- Test: `plugins/official/mybatis/src/java_repository.rs`

**Interfaces:**
- Consumes: 现有 `Named`、`Range`、`Position`、`Project`。
- Produces:
  - `JavaClass { name: Option<String>, imports: BTreeMap<String, String>, methods: Vec<JavaMethod> }`
  - `JavaMethod { name: Named, body: Range, statements: Vec<StatementRef> }`
  - `StatementRef { namespace: String, id: String, range: Range }`
  - `parse_class(text: &str) -> JavaClass`
  - `resolve_receiver_type(text: &str, receiver: &str) -> Option<String>`
  - `statement_refs(text: &str, method_name: &str) -> Vec<StatementRef>`

- [ ] **Step 1: 写具体案例失败测试**

测试源码包含：

```java
public class IspSignBusiInfoRepository {
    private DaoSupport daoSupport;
    public void updateAfairByPkNo(IspSignBusiInfo info) {
        daoSupport.update(IspSignBusiInfo.class.getName().concat(".updateByPkNo"), info);
    }
}
```

断言 `statement_refs(... "updateAfairByPkNo")` 返回：

```rust
StatementRef {
    namespace: "com.dcits.cisp.entity.IspSignBusiInfo".into(),
    id: "updateByPkNo".into(),
    ..
}
```

同时覆盖 `"com.acme.Mapper.selectById"` 与 `sqlSession.selectOne(...)`。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test --manifest-path plugins/official/mybatis/Cargo.toml java_repository`
Expected: FAIL，模块/函数不存在。

- [ ] **Step 3: 实现轻量类/方法解析**

- 解析 package、import、类名、字段/局部变量类型。
- 复用现有字符串/注释跳过逻辑。
- 只从 `DaoSupport` / `SqlSession` 接收者调用中提取 statement。
- 支持 `Class.getName().concat(".id")`、完整字面量、简单字符串拼接。
- 不猜测未知动态变量。

- [ ] **Step 4: 运行解析器测试**

Run: `cargo test --manifest-path plugins/official/mybatis/Cargo.toml java_repository`
Expected: PASS。

- [ ] **Step 5: Commit**

Commit: `feat(mybatis): parse repository dao statements`

---

### Task 4: 项目 XML statement 级导航

**Files:**
- Modify: `plugins/official/mybatis/src/lib.rs`
- Modify: `plugins/official/mybatis/src/java_repository.rs`（仅允许新增只读调用点辅助函数）
- Test: `plugins/official/mybatis/src/lib.rs`

**Interfaces:**
- Consumes: Task 3 的 `StatementRef`、`resolve_receiver_type`、`statement_refs`。
- Produces:
  - `Navigator::xml_for_statement(project, namespace, id) -> Vec<(String, MapperXml, Range)>`
  - `Navigator::repository_links(doc) -> Vec<(Named, Location, String)>`
  - `Navigator::definition` 支持 Repository 调用点。

- [ ] **Step 1: 写项目导航失败测试**

MockHost 放入：

- `IspOrgRevamegMigrateStep.java`：字段 `IspSignBusiInfoRepository ispSignBusiInfoRepository;` 和调用。
- `IspSignBusiInfoRepository.java`：Task 3 的方法体。
- batch 7 行 stub XML：同 namespace，无 `updateByPkNo`。
- business 完整 XML：含 `updateByPkNo`。

断言从调用点返回 business XML 的 `updateByPkNo` range，而不是 stub，也不是空结果。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test --manifest-path plugins/official/mybatis/Cargo.toml navigates_repository_statement`
Expected: FAIL。

- [ ] **Step 3: 实现调用点与 XML 查找**

- 识别 `receiver.method(...)`，解析 receiver 类型。
- `find_files("**/<Type>.java")` 读取类型源码并提取 method statement。
- XML 查找保留文件名快速路径，但校验 namespace + id；未命中时按 namespace 搜索项目 XML。
- 只返回包含目标 id 的项目候选；多个候选由宿主 chooser 处理。

- [ ] **Step 4: 增加行侧栏与 XML → Repository 反向测试**

- Repository 方法声明和调用点生成 marker。
- 从 XML `updateByPkNo` 反查项目 Java DAO 表达式，返回 Repository 方法声明。
- 反向查询使用 `Project::search_text` 并缓存。

- [ ] **Step 5: 运行插件测试**

Run: `cargo test --manifest-path plugins/official/mybatis/Cargo.toml`
Expected: PASS，现有 Mapper 接口测试保持通过。

- [ ] **Step 6: Commit**

Commit: `feat(mybatis): navigate repository statements to project xml`

---

### Task 5: 宿主原生后台依赖 JAR XML 文本索引

**Files:**
- Modify: `wit/workspace.wit`
- Modify: `crates/ide-plugin/src/runtime.rs`
- Modify: `crates/ide-plugin/src/types.rs`
- Modify: `crates/ide-plugin/src/wit_host.rs`
- Modify: `sdk/rust/openidea-plugin/src/{types,host,mock}.rs`
- Modify: `sdk/rust/openidea-plugin/wit/*.wit`
- Create: `crates/ide-host/src/plugins/library_index.rs`
- Modify: `crates/ide-host/src/plugins/{mod,api}.rs`
- Test: `crates/ide-host/src/plugins/library_index.rs`
- Test: `crates/ide-host/tests/plugins.rs`
- Test: `crates/ide-plugin/tests/api_compat.rs`
- Test: `sdk/rust/openidea-plugin/tests/`

**Interfaces:**
- Consumes: Task 1–2 的 `BuildArtifact`、artifact 解析与 VFS 归档读取。
- Produces:
  - WIT `build.search-classpath-text(project, query, limit) -> text-search`
  - `Project::search_classpath_text(&self, query: &TextQuery, limit: u32) -> Result<TextSearch, Error>`
  - 原生后台 `LibraryIndexer`：按项目 root + artifact stamp 增量刷新，缓存写入插件 cache 目录（按项目 key，LRU 4，项目关闭清理），查询不等待扫描。

- [ ] **Step 1: 写宿主后台索引失败测试**

构造临时 Maven/Gradle artifact 与 JAR XML，断言后台索引完成后 `search_classpath_text(namespace_query, limit)` 返回 `jar!/entry` 位置；索引未就绪时返回空结果而不阻塞。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo +1.100.0 test -p ide-host plugins::library_index`
Expected: FAIL，模块/API 不存在。

- [ ] **Step 3: 增加 WIT、HostApi 与 SDK 查询接口**

- 在 `build` interface 增加 `search-classpath-text`，复用 `text-query` / `text-search`。
- `HostApi` 增加 `search_classpath_text(root, query, limit)`，默认空结果。
- `PluginApi` 执行 `require_api("`build`", 20)` 与 trust 检查。
- SDK 增加 `Project::search_classpath_text` 与 MockHost 实现。

- [ ] **Step 4: 实现原生后台索引**

- 使用原生线程或 tokio blocking task 扫描已解析 artifact 的 XML entry。
- 以 artifact `stamp` 为缓存 key，未变化 JAR 不重新解析。
- 已完成索引写入插件 cache 目录（按项目 key，LRU 4，项目关闭清理）；重启后按 stamp 校验复用。
- 刷新失败保留上一份有效索引；查询只读内存缓存，不等待后台任务。
- 限制缓存大小与 entry 数量，禁止路径逃逸。

- [ ] **Step 5: 运行宿主与 SDK 测试**

Run: `cargo +1.100.0 test -p ide-host plugins::library_index`
Run: `cargo +1.100.0 test -p ide-host --test plugins`
Run: `cargo +1.100.0 test -p ide-plugin --test api_compat`
Run: `cargo +1.100.0 test --manifest-path sdk/rust/openidea-plugin/Cargo.toml`
Expected: PASS。

- [ ] **Step 6: Commit**

Commit: `feat(plugin-host): index dependency jar text in the background`

---

### Task 6: 移除插件 classpath 索引并接入宿主查询

**Files:**
- Delete: `plugins/official/mybatis/src/classpath_index.rs`
- Modify: `plugins/official/mybatis/src/lib.rs`
- Modify: `plugins/official/mybatis/Cargo.toml`
- Modify: `plugins/official/mybatis/Cargo.lock`
- Modify: `plugins/official/mybatis/plugin.toml`
- Test: `plugins/official/mybatis/src/lib.rs`

**Interfaces:**
- Consumes: Task 4 的项目 XML 导航、Task 5 的 `Project::search_classpath_text`、Task 1 的 `build_artifact_entries`。
- Produces:
  - `Navigator::classpath_xml_for_statement(project, namespace, id) -> Vec<(String, MapperXml, Range)>`
  - 插件不再包含 classpath 扫描、持久化游标、`storage` / `events` / caret 逻辑。

- [ ] **Step 1: 写宿主查询回退失败测试**

MockHost 预置 classpath 文本搜索结果与 artifact entries，断言项目 XML miss 后能读到 JAR XML 并解析目标 statement。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml classpath_query`
Expected: FAIL。

- [ ] **Step 3: 删除插件索引并接入宿主查询**

- 删除 `classpath_index.rs` 及 `lib.rs` 中的索引/事件/caret 状态。
- 移除 `serde` / `serde_json` 依赖与 `storage` / `events` capability。
- `plugin.toml` 仅保留 `project.read`、`build.read`，激活改为 `on-language:java` / `on-language:xml`。
- 项目 XML miss 时调用 `search_classpath_text`，再用 `build_artifact_entries` 读取命中 XML。

- [ ] **Step 4: 运行插件测试**

Run: `cargo +1.100.0 test --manifest-path plugins/official/mybatis/Cargo.toml`
Expected: PASS。

- [ ] **Step 5: Commit**

Commit: `refactor(mybatis): query the host classpath index`

---


### Task 7: JAR XML 与 class 双向导航

**Files:**
- Modify: `plugins/official/mybatis/src/lib.rs`
- Test: `plugins/official/mybatis/src/lib.rs`

**Interfaces:**
- Consumes: Task 4 的项目导航、Task 6 的宿主 classpath 查询、Task 1 的 artifact entry API。
- Produces:
  - Java → `jar!/entry.xml` 的 `Location`。
  - JAR XML → 项目 Java 或 `jar!/<namespace path>.class` 的 `Location`。

- [ ] **Step 1: 写 JAR 导航失败测试**

MockHost 预置：

- artifact `/m2/mapper.jar!/mapper/UserMapper.xml`，namespace `com.acme.UserMapper`，含 `selectById`。
- artifact `/m2/model.jar!/com/acme/UserMapper.class`。

断言：

- 项目 Java 调用返回 `/m2/mapper.jar!/mapper/UserMapper.xml`。
- JAR XML 的 `selectById` 返回 `/m2/model.jar!/com/acme/UserMapper.class`。
- 项目源码存在时优先项目 Java，而不是 class。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test --manifest-path plugins/official/mybatis/Cargo.toml navigates_jar_entries`
Expected: FAIL。

- [ ] **Step 3: 接入宿主 classpath 查询**

- `xml_for_statement` 项目候选为空时调用 `classpath_xml_for_statement`。
- 返回 `format!("{artifact_path}!/{entry_path}")`。
- JAR XML provider 通过 namespace 查找所有打开项目中的 Java 源码。
- 标准 Mapper 无项目源码时调用 `build_artifact_entries` 查找 class entry。

- [ ] **Step 4: 运行 JAR 导航测试**

Run: `cargo test --manifest-path plugins/official/mybatis/Cargo.toml navigates_jar_entries`
Expected: PASS。

- [ ] **Step 5: Commit**

Commit: `feat(mybatis): navigate mapper xml inside dependency jars`

---

### Task 8: Fixture、文档、组件重建与真实项目验收

**Files:**
- Modify: `crates/ide-plugin/tests/fixtures/build-graph/src/lib.rs`
- Modify: `crates/ide-plugin/tests/fixtures/build-graph/plugin.toml`
- Modify: `crates/ide-plugin/tests/fixtures/build-graph/dist/*`
- Modify: `plugins/official/mybatis/plugin.toml`
- Modify: `plugins/official/mybatis/dist/*`
- Modify: `plugins/README.md`
- Modify: `docs/en/plugins/versioning.mdx`
- Modify: `docs/zh/plugins/versioning.mdx`
- Modify: `docs/en/plugins/api/index.mdx`
- Modify: `docs/zh/plugins/api/index.mdx`
- Modify: `docs/en/plugins/capabilities.mdx`
- Modify: `docs/zh/plugins/capabilities.mdx`
- Modify: `plugins/official/mybatis/src/lib.rs`（版本与 change notes）
- Rebuild: `plugins/official/*/dist/*`（WIT fingerprint 变化）

**Interfaces:**
- Consumes: Task 1–7 的完整功能。
- Produces: 可安装的本地宿主/插件、更新的 API 文档与可复现验收结果。

- [ ] **Step 1: 扩展 build-graph fixture**

增加 `artifacts` 与 `artifact-entries` 命令，`engines.openidea = "^1.20"`，用于真实 Wasm host 测试。

- [ ] **Step 2: 增加 host 端到端测试**

在 `crates/ide-host/tests/plugins.rs` 增加：

- `build_artifacts_need_the_grant_and_a_trusted_project`
- `artifact_entries_read_only_resolved_jars`
- 远程 server 路径解析测试（若现有 remote fixture 可复用）。

- [ ] **Step 3: 更新文档与清单**

- API 1.20 版本表与 `build.artifacts` / `build.artifact-entries` 文档。
- MyBatis 插件版本 0.5.0、change notes、capabilities、activation。
- 说明持久化索引、32 MiB storage 预算、2 项目内存 LRU、300 秒刷新。

- [ ] **Step 4: 重建组件**

Run: `plugins/build.sh crates/ide-plugin/tests/fixtures/build-graph`
Run: `plugins/build.sh official/mybatis`
Run: `plugins/build.sh`（重建所有受 WIT fingerprint 影响的官方插件）
Expected: 全部成功，`dist/plugin.wasm.sources` 更新。

- [ ] **Step 5: 运行针对性验证**

Run: `cargo test -p ide-plugin --test api_compat`
Run: `cargo test -p ide-host --test plugins build_artifacts`
Run: `cargo test --manifest-path plugins/official/mybatis/Cargo.toml`
Run: `plugins/build.sh --check official/mybatis`
Expected: PASS。

- [ ] **Step 6: 真实项目验收**

使用本地构建宿主打开 `/home/fengshuai/orca/workspaces/uccb-isp/isp-org-closure-merger`：

- 从 `IspOrgRevamegMigrateStep.java:84` 跳转到 `IspSignBusiInfoMapper_ext.xml:448`。
- 从 XML 反向跳回 Repository 方法。
- 使用仅在依赖 JAR 中的 Mapper XML fixture 验证 JAR 正向/反向跳转。
- 确认插件权限不包含 `fs.read`。

- [ ] **Step 7: Commit**

Commit: `docs(plugins): document mybatis jar navigation and rebuild components`

---

## 完成标准

- API 1.20 与 SDK 测试通过。
- 宿主 artifact API 权限、路径、归档读取测试通过。
- MyBatis 插件全部单元测试通过。
- 官方插件组件 fingerprint 检查通过。
- 真实项目中的 Repository/DaoSupport → XML 跳转成功。
- 依赖 JAR XML 与 class 双向跳转成功。
- 多项目懒加载、持久化恢复、增量刷新和资源预算测试通过。
