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

## 5. 自动更新不会再把你拉回官方版

`scripts/dogfood.ts` 的 `dogfoodTauriConfig` 把 `plugins.updater.endpoints` 置空、
`createUpdaterArtifacts: false`：dogfood 包不会自动更新。要拿上游新版本，走 `update-dev` skill 合并后重跑本流程。

## 6. 回滚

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
