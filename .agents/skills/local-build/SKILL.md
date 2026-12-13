---
name: local-build
description: >-
  用当前 checkout 的本地构建替换日常使用的已安装 OpenIDEA（macOS，dogfood 变体）。Use when the user says
  本地构建 / 本地升级 / 装个本地版 / 换成自己改的版本 / 重新构建 macOS 版 / 拉取 fork 分支并本地部署, or when the
  已安装的发版版落后于 `blunt/dev` 且需要用源码版本替代它。
---

# 本地构建 → 替换已安装的使用入口（macOS）

工作仓库：`/Users/fengshuai/IDE/openidea`。

| 项                | 值                                                                                 |
| ----------------- | ---------------------------------------------------------------------------------- |
| remote `origin`   | `git@github.com:FnSGit/openidea.git`（自己的 fork，工作分支的宿主）                |
| remote `upstream` | `git@github.com:l0ng-ai/openidea.git`（上游；合并在 `pr` / `update-dev` 流程里做） |
| 工作分支          | `blunt/dev`，跟踪 `origin/blunt/dev`                                               |
| 已安装发版        | `/Applications/OpenIDEA.app`，**本流程不碰它**（回滚入口）                         |
| 本地构建产物      | `/Applications/openidea_dogfood.app`（灰色图标，`productName=openidea_dogfood`）   |
| app 数据          | `~/Library/Application Support/ai.l0ng.openidea`（两个包共用 → 单实例互斥）        |
| 日志              | `~/Library/Logs/ai.l0ng.openidea/openidea.<date>.log`                              |

两包 `CFBundleIdentifier` 都是 `ai.l0ng.openidea`，所以同一时刻只能运行一个：启动新包前先退出另一个。
「替代发版」= 日常从 `openidea_dogfood.app` 启动；官方包留在 `/Applications` 随时可回滚。

## 0. 前置事实（2026-12-13 实测）

- Node ≥ 22.22.2；系统 `pnpm` 10.17.1 能跑 scripts，但 `install --frozen-lockfile` 会报
  `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`（`pnpm-workspace.yaml` 的 `patchedDependencies`）。install 一律走仓库钉住的版本：
  `npx -y pnpm@11.28.12 install --frozen-lockfile`。
- 本机没有 `mise`；不要依赖 `mise run …`。
- Rust stable（≥1.96，edition 2024）可用；release 冷构建本机约 **20 分钟**，`target/` 约 4 GB。

## 1. 取到要装的代码

```bash
cd /Users/fengshuai/IDE/openidea
git status --short                 # 非空先问：谁在改
git fetch origin upstream --prune
git switch blunt/dev
git merge --ff-only origin/blunt/dev
```

`blunt/dev` 落后上游时的合并、插件 API 重编号、组件重建属于 `update-dev` skill 的职责；本 skill 只负责
「当前 HEAD → 已安装的本地包」。

## 2. 依赖

```bash
cd /Users/fengshuai/IDE/openidea
npx -y pnpm@11.28.12 install --frozen-lockfile   # node_modules 缺失或 lockfile 变更后
```

## 3. 构建并安装

```bash
cd /Users/fengshuai/IDE/openidea
mkdir -p .build-logs                            # 已被 .gitignore 的 *.log 覆盖
nohup pnpm dogfood:local > .build-logs/dogfood-local-$(date +%Y%m%d-%H%M%S).log 2>&1 &
```

`pnpm dogfood:local` 内部依次：`generateDogfoodIcons`（灰图标，缓存按 SVG 哈希）→
`tauri build --bundles app`（`CARGO_PROFILE_RELEASE_LTO=off`、`codegen-units=16`，比正式发版快）→
`cp -R` 到 `/Applications`、`xattr -cr`、`lsregister -f`。

`--build-only` 只构建不安装（产物留在 `target/release/bundle/macos/openidea_dogfood.app`）。

进度看日志尾部（构建期间只在换阶段时前进，不要据此判断卡死；`pgrep -c rustc` > 0 即在编译）：

```bash
ls -t .build-logs/*.log | head -1 | xargs tail -5
```

## 4. 验证（必做）

```bash
# 1) 装的确实是这次构建：版本 = 当前 HEAD 的版本，进程 Path 不是 target/release
jq -r .version /Users/fengshuai/IDE/openidea/package.json
defaults read /Applications/openidea_dogfood.app/Contents/Info.plist CFBundleShortVersionString
defaults read /Applications/openidea_dogfood.app/Contents/Info.plist CFBundleIdentifier   # ai.l0ng.openidea

# 2) 先退出另一个包，再启动
osascript -e 'tell application "System Events" to get name of every process whose bundle identifier is "ai.l0ng.openidea"'
open -a /Applications/openidea_dogfood.app

# 3) 启动成功有日志证据（首行 data_dir，之后 first IPC / web server）
sleep 15; tail -5 ~/Library/Logs/ai.l0ng.openidea/openidea.$(date +%F).log
pgrep -fl 'openidea_dogfood.app/Contents/MacOS/openidea'
osascript -e 'tell application "System Events" to get count of windows of (every process whose bundle identifier is "ai.l0ng.openidea")'
```

通过判据：进程 Path 指向 `/Applications/openidea_dogfood.app/Contents/MacOS/openidea`，日志有
`startup: first IPC`，窗口数 ≥ 1。

## 5. 装上 IDE 的 MCP server（agent 能直接读 IDE 的项目视图）

IDE 内建 MCP server 默认**关闭**（`McpServerSettings::default().enabled == false`，`crates/ide-core/src/settings.rs`），
所以新装的本地版必须显式打开，否则 agent 拿不到 `read_file` / `search_symbol` / `find_references` 等 64 个工具。

### 5.1 启用，并让后台项目生效

全局配置文件：`~/Library/Application Support/ai.l0ng.openidea/settings.toml`（`SettingsStore` 的 global 层）。
`mcpServer` 是 **user-only** 键（`USER_ONLY` 在 `crates/ide-workspace/src/settings.rs`），写进项目的
`.openidea/settings.toml` 会被整层忽略。改文件后**必须重启 app**：设置文件没有 watcher，只有 app 内改设置才会热应用。

```bash
osascript -e 'quit app id "ai.l0ng.openidea"'     # 先退出（单实例）
cat >> ~/Library/Application\ Support/ai.l0ng.openidea/settings.toml <<'EOF'

[mcpServer]
enabled = true
backgroundProjects = "trusted"    # off | trusted | listed
EOF
open -a /Applications/openidea_dogfood.app
```

`backgroundProjects = "trusted"` 让没开窗口的**受信**目录也能被服务（`crates/ide-host/src/mcp/background/policy.rs`）：
受信项目、`recent.json` 里的项目、受信 location 下的带项目标记目录。`off` 只服务窗口里打开的项目。

### 5.2 验证服务在跑

```bash
cat ~/Library/Application\ Support/ai.l0ng.openidea/mcp/server.json   # address/port/token/pid/version
lsof -nP -iTCP:26371 -sTCP:LISTEN                                     # 固定端口，默认 26371
tail -3 ~/Library/Logs/ai.l0ng.openidea/openidea.$(date +%F).log      # ide_mcp::server: MCP server on 127.0.0.1:26371
```

### 5.3 注册给 agent（omp）

`~/.omp/agent/mcp.json` 由 `omp-config` 仓库托管，**不要手改**（`scripts/sync.sh` 会覆盖）。
本机专属条目写机器层覆盖：`~/IDE/ai-agent/omp-config/machine/mac/mcp.json`（`agent/mcp.json` 的完整副本 + 本机条目），
然后 `bash scripts/sync.sh`。条目用 stdio（免 token，跟着 app 生命周期）：

```json
"openidea": {
  "type": "stdio",
  "command": "/Applications/openidea_dogfood.app/Contents/MacOS/openidea",
  "args": ["--mcp-stdio"]
}
```

`--mcp-stdio`（`ide_mcp::STDIO_FLAG`）走 `src-tauri/src/lib.rs` 的 bridge：它从 discovery 文件找运行中的 app 并转发 JSON-RPC，
所以 app 没跑时会报 `-32001 … MCP server is not running`。传 `--project <path>` 可固定项目（`stdio_command()` 的形态），
不传则每次调用必须带 `projectPath`。

验证：`omp mcp list` 应显示 `openidea … stdio connected 64 tools`；当前会话要**重启**才加载新配置
（或用 `o2ctl mcp mount openidea -- <command> --mcp-stdio` 临时挂载，本会话就是这么验的）。

### 5.4 「不是打开的项目」＝ 信任问题

对一个既没开窗口、也不在受信范围的目录调用工具，会返回：

```
MCP error -32001: this folder isn't open in OpenIDEA and isn't served in the background …
```

两条解法：在 IDE 里打开该项目（窗口内即服务），或把它加入 `~/Library/Application Support/ai.l0ng.openidea/project-trust.json`
的 `projects`（`locations` 是「整目录信任」）。信任文件同样只在启动时读，改完重启 app。

### 5.5 语言服务器的安装：MCP 没有这个能力

64 个 MCP 工具里**没有**任何安装/下载类工具（`crates/ide-host/src/mcp/mod.rs` 的 `tools()` 只有
files/search/editors/check/debug/symbols/edit/run/vcs/http/database/devcontainer/automations）。
`check_files` 报的 `status: missing` 只能告诉你缺什么，装不了。三条真实路径：

1. **IDE 内一键安装**（推荐）：`check_files` 报 missing 时 IDE 会弹「X is not installed — Install」通知
   （`src/features/tools/missing.ts`），或 Settings › Languages & Frameworks › Language Servers 里点 Install。
   它调 `tools_install` → `ide_tools::Tools::install`，装进 `<app-data>/tools`
   （npm 工具落在 `tools/node_modules/.bin`，release 工具落在 `tools/<name>/bin`），
   装完自动 `lsp_restart_named`，**不用重启 app**。
2. **手工照抄同一条 npm 命令**（无 GUI 时）。`install_npm` 的实际命令是
   `npm install --no-fund --no-audit --prefix <app-data>/tools <pkg>@latest`，并保证那里有
   `package.json`：

   ```bash
   T="$HOME/Library/Application Support/ai.l0ng.openidea/tools"
   test -f "$T/package.json" || printf '{\n  "name": "openidea-tools",\n  "private": true\n}\n' > "$T/package.json"
   (cd "$T" && npm install --no-fund --no-audit --prefix "$PWD" @vtsls/language-server@latest oxlint@latest)
   "$T/node_modules/.bin/vtsls" --version      # 0.3.0 = 装好了
   ```

   然后**重启 app**（或点 ServerStatus 里那个「Check for X again」，走 `lsp_restart`，同样重解析二进制）。
   PATH 不是原因：`extend_process_path` 启动时就把 `tools/node_modules/.bin`、`tools/*/bin`
   全部加进去，**目录不存在也加**。过期的是 server 的 `Missing` 状态，只在启动/重启时重解析。
   实测（dockerfile-language-server）：装完不重启仍 `missing`，重启后 `ready`。

3. **系统级安装**（`npm i -g …`、`brew install`）：只在 `languages/*.toml` 的 `install-hint` 里作为提示，
   走的是 app 启动时从登录 shell 读来的 PATH；改了 PATH 要重启 app（PATH 有缓存，
   `crates/ide-host/src/shell_env.rs`）。

TypeScript/Lint 项目要一起装两个，因为 `languages/typescript.toml` 与 `languages/javascript.toml`
把 `oxlint` 也声明成 language server：

```bash
(cd "$T" && npm install --no-fund --no-audit --prefix "$PWD" @vtsls/language-server@latest oxlint@latest)
```

验证判据：`check_files` 里这两个 server 从 `{"status":"missing","checked":false}` 变成
`{"status":"ready","checked":true}`；大项目首次分析可能仍是 `"incomplete": true`（还在索引），加大 `timeout` 再看。

完整的安装 / 排错参考（85 个注册表条目、`typescript@6` 依赖、root-marker 陷阱、非 OpenIDEA 场景）
在用户级 skill `openidea-lsp-install`（`~/.agents/skills/openidea-lsp-install`）。

## 6. 自动更新不会再把你拉回官方版

`scripts/dogfood.ts` 的 `dogfoodTauriConfig` 把 `plugins.updater.endpoints` 置空、
`createUpdaterArtifacts: false`：dogfood 包不会自动更新。要拿上游新版本，走 `update-dev` skill 合并后重跑本流程。

## 7. 回滚

```bash
osascript -e 'quit app id "ai.l0ng.openidea"'      # 或手动退出
rm -rf /Applications/openidea_dogfood.app
open -a /Applications/OpenIDEA.app                 # 回到官方发版
```

## 坑

- 两个包共用数据目录与单实例：dogfood 写入的较新设置可能让较旧官方包忽略整个设置文件（`SHARED_DATA_NOTES`）。
- `open -a` 后立刻 `pgrep` 会抓不到进程；给 10–15 秒。
- 只改前端时不必重跑本流程，`pnpm tauri dev`（worktree 隔离身份）更快；本流程用于「装成日常入口」。
- 构建日志落在 `.build-logs/`，别把 `*.log` 单独 add 进提交。
- `settings.toml` 的 `mcpServer` 段由旧版本写入不会自动消失：回到官方 0.1.57 时它同样开着 MCP server，端口会被它占用。
- `omp mcp list` 的 `connected N tools` 是**子进程真实握手**的结果；只改配置不重启会话时，当前会话看到的仍是旧列表。
- `check_files` 的 `status: incomplete` 是「等超时了还在分析」，不是失败；`serverUnavailable` 才是没 server，按 5.5 装。
