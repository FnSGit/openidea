# MyBatis Mapper/XML 与依赖 JAR 跳转设计

- 日期：2026-12-02
- 状态：待评审
- 范围：OpenIDEA MyBatis 插件 + 插件宿主 API

## 1. 意图

解决两类导航问题：

1. MyBatis Mapper 接口、Repository/DaoSupport 包装方法与 Mapper XML statement 的双向跳转。
2. Mapper XML 位于 Maven/Gradle 依赖 JAR 内时，仍能按 XML `namespace` 找到并打开对应 statement。

本轮不迁移 MyBatisX 的代码生成、SQL 重构、SQL 控制台等功能；这些能力在导航稳定后再单独评估。

## 2. 现状与证据

### 2.1 现有插件

`plugins/official/mybatis` 当前版本 0.4.2，已实现：

- Mapper 接口 ↔ XML 双向跳转。
- `namespace`、statement、`resultMap`、`extends`、`<include refid>` 跳转。
- 注解 SQL、参数与 statement id 补全。
- 行侧栏跳转箭头。

限制：`parse_java` 只识别 `interface`，不解析 Repository 类方法体，也不解析 `DaoSupport` 的字符串 statement 表达式。

### 2.2 具体失败案例

调用位置：

`uccb-isp-application-batch/src/main/java/cn/com/uccb/isp/batch/step/segmentstep/online/IspOrgRevamegMigrateStep.java:84`

```java
ispSignBusiInfoRepository.updateAfairByPkNo(info);
```

`IspSignBusiInfoRepository.updateAfairByPkNo` 的实际实现：

```java
daoSupport.update(
    IspSignBusiInfo.class.getName().concat(".updateByPkNo"),
    ispSignBusiInfo
);
```

因此真实 statement 全名是：

```text
com.dcits.cisp.entity.IspSignBusiInfo.updateByPkNo
```

XML 当前位于：

`uccb-isp-application-business/src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml:448`

并已打包进：

`uccb-isp-application-business-1.0-SNAPSHOT.jar!/mapper/IspSignBusiInfoMapper_ext.xml`

结论：当前失败不只是 JAR 问题，现有插件没有解析 Repository → DaoSupport → XML 的间接映射。

### 2.3 宿主能力

- 插件 provider 返回 `Location { path: "/abs/lib.jar!/mapper/X.xml" }` 时，现有 `definition` / `line-markers` 链路可以打开并定位归档条目。
- `Project::read_file` / `read_bytes` 不支持归档条目，也不能读取项目外依赖 JAR。
- `build.dependencies` 只返回 Maven/Gradle 坐标，不返回 JAR 路径。
- `ide-sdk::libraries` 已具备 Maven 本地仓库、Gradle 缓存和 External Libraries 的 JAR 路径解析能力，可复用。
- `documentIndexers` 的文件发现不枚举 JAR entry，因此本轮不扩展索引型导航，继续使用 provider。

## 3. 目标

- 以 `namespace + "." + statement id` 为唯一导航键，不依赖 Java 方法名或 XML 文件名。
- 支持标准 Mapper 接口调用。
- 支持 Repository 方法体中的常见 DaoSupport/SqlSession statement 表达式。
- 支持项目源码 XML 与依赖 JAR 内 XML。
- XML → Java 方向：标准 Mapper 接口在项目源码存在时跳转到方法；仅有依赖字节码时跳转到 JAR 内 class。Repository/实体 namespace 的反向跳转要求 Java 源码可解析。
- 不要求用户授予 `fs.read:~/.m2` 或 `fs.read:~/.gradle` 高风险权限。
- 保持现有 Mapper 接口导航行为兼容。

## 4. 非目标

- 完整复刻 MyBatisX。
- SQL 生成、SQL 重构、表结构分析、代码生成、SQL 控制台。
- 反编译任意 Repository 字节码并恢复其 statement 字符串。
- 编辑 JAR 内 XML；JAR entry 保持只读。
- 支持所有自定义 ORM 抽象；首版覆盖常见模式，未知模式安全降级为无结果。

## 5. 约束

- 插件 provider 编辑路径预算约 50 ms，不能每次跳转都扫描全部 classpath。
- 插件 API 1.19 已发布冻结；新增宿主接口随 API 1.20 发布。
- 归档读取必须限制在本项目已解析的依赖 artifact，不能成为任意文件读取接口。
- 所有位置使用 UTF-16 行列；路径使用 IPC 分隔符。
- 远程项目中，artifact 路径和归档读取发生在项目所在 server。

## 6. 方案选择

| 方案 | 做法 | 取舍 |
| --- | --- | --- |
| A. 插件 + 宿主 artifact API（采用） | 宿主暴露已解析依赖 JAR 与受控归档条目读取；插件负责 Java 语句解析和 XML 索引 | 权限模型干净，兼容 Maven/Gradle/自定义本地仓库；需要改 OpenIDEA 核心并升 API 1.20 |
| B. 仅插件扫描 Maven/Gradle 缓存 | 插件申请 `fs.read`，自行拼路径、扫描 JAR | 无需改宿主；高风险权限，自定义仓库和 Gradle 缓存兼容差，扫描成本高 |
| C. 迁移 MyBatisX | 复用 IntelliJ PSI 插件代码 | MyBatisX 深度依赖 IntelliJ 平台，实际是重写；范围过大，本轮不做 |

采用方案 A。

## 7. 详细设计

### 7.1 导航键

MyBatis statement 的规范键：

```text
<namespace>.<id>
```

Java 方法名只用于标准 Mapper 接口的直接映射；Repository 包装方法必须从方法体解析出真实 statement 键。

### 7.2 新增宿主 API（API 1.20）

在 `wit/workspace.wit` 的 `build` interface 增加：

```wit
record build-artifact {
    path: string,
    /// Cheap freshness fingerprint, currently "<mtime-ms>:<len>".
    stamp: string,
}

record artifact-entry {
    artifact-path: string,
    entry-path: string,
    /// UTF-8 text when readable and within limits; none for binary/oversized entries.
    text: option<string>,
}

/// Resolved binary dependency jars and their freshness fingerprints. No build tool runs.
artifacts: func(project: borrow<project>) -> result<list<build-artifact>, error>;

/// Searches the host-maintained background index of dependency archive text.
search-classpath-text: func(
    project: borrow<project>,
    query: text-query,
    limit: u32
) -> result<text-search, error>;

/// Entries under the given resolved artifacts whose entry path matches glob.
artifact-entries: func(
    project: borrow<project>,
    artifacts: list<string>,
    glob: string,
    limit: u32
) -> result<list<artifact-entry>, error>;
```

语义：

- `artifacts` 返回打开项目内所有 Maven/Gradle 模块的二进制依赖 JAR 绝对路径、`stamp` 指纹，去重，只返回存在文件。
- 覆盖 compile/runtime 并集；可包含已打包的 reactor 模块 `target/*.jar`，不返回 POM、classes 输出目录或 sources JAR。
- `stamp` 使用 `mtime-ms + len`，用于宿主判断 JAR 是否变化；不读取 JAR 内容，不运行构建工具。
- `artifact-entries` 只接受 `artifacts` 当前返回过的路径；重新解析并 canonicalize 后校验，防止任意路径读取。
- `glob` 匹配 JAR 内 entry 路径，例如 `**/*.xml`、`**/com/acme/UserMapper.class`。
- `text` 为 `some` 时按 UTF-8 解码；class 等二进制或超限条目为 `none`。
- 上限：单次 256 个 artifact、10,000 个 entry、单条目 16 MiB、总文本 32 MiB。
- `search-classpath-text` 在宿主后台维护的依赖 JAR 文本索引中执行 `text-query`，返回 `jar!/entry` 位置；索引未就绪时返回空结果，不阻塞 provider。
- 需要 `build.read` 与 trusted project；不新增 capability。远程插件直接在 server 上执行相同实现。

### 7.3 宿主实现

主要改动：

- `wit/plugin.wit`、`wit/workspace.wit`：API 1.20.0。
- `crates/ide-extension/src/manifest.rs`：`ENGINE_VERSION = 1.20.0`。
- `crates/ide-plugin/src/runtime.rs`、`types.rs`、`wit_host.rs`：新增类型、`HostApi` 方法和 WIT 绑定。
- `sdk/rust/openidea-plugin/src/{types,host,mock}.rs`：SDK 包装与 mock。
- `sdk/rust/openidea-plugin/wit/`：同步宿主 WIT。
- `crates/ide-host/src/plugins/`：新增 artifact 解析、归档条目读取、原生后台依赖 JAR 文本索引与查询实现。
- 文档：`plugins/README.md`、`docs/{en,zh}/plugins/*`。

实现复用：

- `ide_build::dependency_coordinates` 获取 Maven/Gradle 依赖坐标。
- `ide_sdk::libraries::dependency_groups` 获取已解析 JAR 路径。
- `ide_vfs::{read_archive_dir, read_archive_entry, split_archive_path}` 枚举和读取归档条目。
- 归档 entry 必须拒绝空路径、绝对路径和 `..`。
- 读取前检查 entry 大小，避免 zip bomb。
- 后台索引使用原生线程/tokio blocking task，按 artifact stamp 增量刷新，缓存保存在项目 cache 目录；插件 actor 不执行扫描。

需要补强的现有路径解析：

- Maven installed SNAPSHOT。
- Maven classifier JAR（如 `*-mapper.jar`、`test-jar`）。
- Gradle `modules-2/files-2.1` hash 目录。
- 自定义 Maven local repository。

### 7.4 插件 Java 语句解析

在现有 `parse_java` 基础上增加类/方法级解析，保留现有 Mapper 接口逻辑。

新增概念：

- `JavaClass`：包名、类名、import、字段/局部变量类型、方法。
- `JavaMethod`：方法名、方法体范围、statement 引用。
- `StatementRef`：完整 statement 键及其在 Java 源码中的范围。

调用点解析流程：

1. 识别光标所在方法调用 `receiver.method(...)`。
2. 从 import、字段声明或局部变量声明解析 `receiver` 的类型。
3. 用 `Project::find_files("**/<Type>.java")` 定位类型源码。
4. 解析该方法的方法体。
5. 提取 statement 表达式。
6. 用 `namespace.id` 查找项目 XML 或 classpath XML。

首版只把已知 DAO 接收者（字段类型为 `DaoSupport` / `SqlSession`，或变量名为 `daoSupport` / `sqlSession`）的方法调用作为 statement 来源；不扫描方法体内任意字符串。任意类只要包含这类调用都参与解析，不限制类名必须以 `Repository` 结尾。

首版支持的表达式：

```java
IspSignBusiInfo.class.getName().concat(".updateByPkNo")
"com.acme.Mapper.selectById"
namespace + "." + id
sqlSession.selectOne("com.acme.Mapper.selectById", param)
```

未知变量拼接或不安全动态字符串不猜测，返回无结果。

### 7.5 XML 索引

项目 XML：

- 保留现有文件名快速路径，但必须校验 `namespace` 和目标 statement id。
- 快速路径未命中时，用 `namespace` 文本搜索项目 XML；同一 `namespace` 可对应多个文件。
- 在项目候选中选择包含目标 id 的文件；未保存内容优先于磁盘。

Classpath XML：

- 宿主在项目构建模型可用时启动原生后台索引，只扫描已解析依赖 JAR 中的 XML 文本；插件不持有 classpath 索引状态。
- 宿主按 artifact `stamp` 增量刷新，并将已完成索引缓存到插件 cache 目录（按项目 key，LRU 4 个项目，项目关闭时清理）；IDE 重启后优先复用未变化条目。
- 插件通过 `search-classpath-text` 按 `namespace` 查询依赖 JAR XML，再通过 `artifact-entries` 读取命中 XML 解析 statement id/range。
- 后台索引未就绪时查询返回空结果，项目 XML 导航立即可用；后续查询命中缓存。
- 索引刷新、持久化和清理都在原生宿主后台执行，provider 只做快速查询。

同一 `namespace` 多个候选：

- 按 statement 级优先：先返回项目 XML 中包含目标 id 的候选，再回退到 classpath。
- 同一层级多个依赖 JAR 同时命中时返回多个 target，由宿主 chooser 处理。

### 7.6 导航行为

Java → XML：

- 标准 Mapper 接口：`namespace + method name`。
- Repository/DaoSupport：方法体解析出的 `namespace.id`。
- `definition` 与 `line-markers` 返回相同 target。

XML → Java：

- 标准 Mapper 接口：项目源码存在时跳转到方法；否则通过 `artifact-entries` 按 namespace 对应 class 路径查找 JAR，返回 `jar!/<namespace as path>.class`，复用现有 `lsp_resolve_class_file` / JDT 打开流程。
- Repository：按 statement 键反查项目 Java 源码中的 DAO 表达式，跳转到包含该方法体的 Repository 方法声明；查询结果缓存。
- Repository 或实体 namespace 在项目源码不存在时不返回反向目标，不把实体类误当 Repository 方法。

JAR XML 文档：

- provider 收到 `jar!/entry` 文档时，按 `namespace` 在所有打开项目中查找 Java 源码。
- 不要求 JAR 路径位于项目 root 内。

### 7.7 性能与缓存

- 宿主后台线程按项目懒加载，只处理新增或指纹变化的依赖 JAR；插件激活和 provider 请求不触发同步扫描。
- 已完成索引缓存在插件 cache 目录，按 artifact stamp 校验；未变化 JAR 不重新解析。
- 后台任务可取消，刷新失败保留上一份有效索引；插件查询永远不等扫描。
- Java 类型源码、Repository 方法和项目 XML 查询结果使用有界 TTL 缓存；不修改 `documentIndexers`。

### 7.8 安全

- 仅 `build.read` + trusted project 可访问 artifact API 和 classpath 文本索引。
- 索引缓存由宿主写入插件 cache 目录（按项目 key，LRU 4，项目关闭清理），插件不需要 `storage`、`events` 或外部路径 watch。
- artifact 路径必须属于当前项目已解析依赖集合。
- 归档 entry 不允许路径逃逸。
- 读取受大小、数量、总文本限制；宿主索引缓存受项目 cache 配额限制。
- 不授予 `fs.read` 高风险权限；JAR XML 以只读文档打开。

### 7.9 插件清单

- 版本提升到 0.5.0，`engines.openidea = "^1.20"`。
- 需要 `project.read`、`build.read`。
- 激活事件：`on-language:java`、`on-language:xml`；插件不订阅文件或 caret 事件。
- classpath 索引由宿主维护，插件只查询宿主 API。

## 8. 边界情况

- Java 方法名与 XML id 不同：以方法体 statement 为准。
- XML 文件名与 Mapper 类名不同：以 `namespace` 为准。
- 多模块项目：验收以仓库根为项目，聚合所有模块依赖并按路径去重；只打开单模块时，兄弟模块源码不可见，回退到已安装或已打包的 reactor JAR。
- 项目 XML 与 JAR XML 同名：按 statement id 选择项目候选；项目候选不含该 id 时回退到 JAR。
- 快照版本：使用本地 installed SNAPSHOT；时间戳快照需从 metadata/已解析 classpath 解析。
- classifier JAR：路径解析保留 classifier。
- XML 只在 sources JAR：首版不支持，binary JAR 应包含 MyBatis resource。
- Repository 源码不在项目内：不做字节码推断，安全降级。
- JAR 更新：通过 artifact `stamp` 发现变化，只重建对应 JAR 的索引；删除的 JAR 同步删除持久化条目。
- 未保存 XML：项目内继续使用编辑器内容；JAR 只读。

## 9. 测试与验收

插件测试：

- 解析 `Class.getName().concat(".id")`。
- 解析字面量 `namespace.id`。
- 从字段类型解析 Repository 调用点。
- 方法名与 statement id 不同仍能跳转。
- 项目 XML 按 statement id 优先于 JAR XML。
- JAR XML 返回 `jar!/entry` 路径。
- XML → 项目 Java 与 JAR class 跳转。
- 持久化索引在重启/空闲回收后恢复，不重新扫描未变化 JAR。
- 多项目打开时只索引事件所属项目，内存 LRU 与 storage 预算生效。
- 现有 Mapper 接口测试保持通过。

宿主测试：

- `build.artifacts` 需要 `build.read` 和 trust，并返回稳定 stamp。
- Maven/Gradle/自定义仓库路径解析。
- `artifact-entries` 拒绝非当前项目 artifact。
- 归档 XML 文本读取、class 二进制返回 `none`。
- 非法 entry、超大 entry、数量限制。
- 远程路径在 server 上解析。

端到端验收：

- 验收时 OpenIDEA 打开 `uccb-isp/isp-org-closure-merger` 仓库根，从 `IspOrgRevamegMigrateStep.java:84` 跳转到 `uccb-isp-application-business/src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml:448`。
- 使用仅在依赖 JAR 中的 Mapper XML fixture 验证正向跳转；标准 Mapper 接口验证反向 class 跳转。
- 不申请 `fs.read` 权限。

## 10. 实施顺序

1. API 1.20 WIT、SDK、HostApi、artifact stamp 与宿主归档读取。
2. 插件 Repository/DaoSupport 解析与项目 XML 导航。
3. 持久化 classpath XML 索引、增量刷新、JAR 导航与资源限制。
4. 重建受 WIT 变化影响的官方插件组件。
5. 运行针对性测试与真实项目验收。

## 11. 留给实施者的决定

- storage 预算、内存 LRU 项目数和索引 TTL 的最终数值。
- 是否增加“重新索引 MyBatis 依赖”命令。
- Maven 时间戳快照的 metadata 解析是否复用现有源码附件逻辑。

## 12. 上游版本演进

- 改动按“通用宿主 API → MyBatis 插件 → 测试与文档”拆分为独立提交，便于分别提交 PR 或 rebase。
- 优先向上游提交通用 artifact API；MyBatis 插件作为第二个 PR。
- 若上游先发布新版本，rebase 到新 tag，并将新增 API 版本号调整为“上游最新版本 + 1”；插件 `engines.openidea` 同步更新。
- 不修改已发布的 WIT 记录字段或函数签名，只新增接口，保证旧插件兼容。
- 若上游不接受，保留下游补丁分支并定期 rebase；预期冲突集中在 WIT 版本、SDK 绑定、文档和官方插件 dist 重建。
