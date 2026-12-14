# Rust 开发、验收与发布

## 目录与依赖

- `crates/core`：下载队列、固定处理计划、SQLite、本地明文凭据、进程监督、FFmpeg 与封面。
- `crates/mcp`：复用核心的 Streamable HTTP MCP 协议服务和 stdio 桥接程序；桌面与 Docker 只保留一个服务开关。
- `src-tauri`：桌面窗口、受控文件访问、通知、更新和退出保存。
- `crates/server`：认证网页、SSE、受控下载与一次性远程浏览器。
- `frontend`：两个宿主共用的 React 界面；`languages` 保存中英文语言包。
- `scripts` 和 `.github/workflows`：工具版本、版本同步、发行产物与发布。

构建和 CI 使用 [Node.js 26 LTS](https://nodejs.org/en/about/previous-releases) 和 Rust stable。Windows 需要 Visual Studio C++ Build Tools 和 WebView2。Ubuntu 桌面构建需要 `libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf libssl-dev build-essential`。Docker 构建阶段使用 [Node 26](https://raw.githubusercontent.com/docker-library/official-images/master/library/node) 和 [Rust 1.100](https://raw.githubusercontent.com/docker-library/official-images/master/library/rust) 的 Bookworm 镜像。

Windows 桌面端的 `windows` 依赖需和 [webview2-com 0.39.1](https://docs.rs/crate/webview2-com/0.39.1) 使用的 COM 接口类型一致。目前共同使用 0.62 系列。升级时一起检查原生登录和窗口回调。`windows-sys` 是独立依赖。

## 本机运行

在仓库根目录执行：

```sh
npm ci --prefix frontend
node scripts/acquire-rust-tools.mjs
npm --prefix frontend run tauri -- dev
```

工具按 `runtime-tool-lock.json` 固定版本和 SHA-256 校验。本地 `runtime-tools` 与编译产物不提交。开发时可用 `HUIFA_DATA_DIR`、`HUIFA_DOWNLOAD_DIR` 指定隔离数据目录。

加入任务时把完整工具集合保存到数据目录的 `tools/frozen/<内容哈希>/`，任务始终使用该副本并验证校验值。应用或容器升级不会让已有任务改用新工具。备份和恢复处理中任务时，应同时保留这个目录与原始媒体输入。

网页本机运行先构建前端，再给 `huifa-server` 设置 `HUIFA_DATA_DIR`、`HUIFA_DOWNLOAD_DIR`、`HUIFA_FRONTEND_DIR`、`HUIFA_TOOL_DIR`、`HUIFA_ACCOUNT`、`HUIFA_PASSWORD` 和 `HUIFA_PUBLIC_ORIGIN`。生产部署见 [Docker 文档](../docker/README.md)。

## 验收

```sh
npm run check --prefix frontend
npm test --prefix frontend
npm run build --prefix frontend
node --test tests/*.test.mjs
node scripts/acquire-rust-tools.mjs --self-test
python -m pip install --only-binary=:all: -r tests/requirements.txt
python tests/prove_invariants.py
cargo fmt --all --check
cargo test --locked --release -p huifa-core -p huifa-mcp -p huifa-server -- --include-ignored --test-threads=1
cargo clippy --locked -p huifa-core -p huifa-mcp -p huifa-server --all-targets -- -D warnings
cargo test --locked -p huifa-mcp -p huifa-server
node scripts/prepare-mcp-bridge.mjs --debug
cargo test --locked -p huifa-desktop
```

真实媒体测试需要已下载的官方工具；`HUIFA_TEST_TOOLS` 可指定其目录。完整的 `--include-ignored` 验收还会下载兼容归档并查询上游 FFmpeg 标签，需要互联网。使用发布构建运行验收，使大型冻结工具的校验耗时与发行程序一致。测试覆盖分离音视频、队列预算、处理失败离线恢复、发布日志恢复、多音轨、字幕重定时、章节切片、封面片头及音频输出。

建议在独立 Python 环境中运行证明脚本。[不变量与回归映射](INVARIANTS.md)包含模型前提、反例、历史修复以及目录和任务队列基准。旧版测量方法见 [2026-10-16 性能审计](PERFORMANCE_AUDIT.md)。

容器执行 `node scripts/check-rust-container.mjs` 和 `node docker/check-browser.mjs`，用 `HUIFA_IMAGE`、`HUIFA_PLATFORM` 指定镜像。它们创建并清理独立测试容器和数据卷。

### 复测下载和中断恢复

[传输测试](../crates/core/src/tests/transfers.rs)在本机回环地址提供确定内容。每条连接设为 4 MiB/s，单任务并发设为 4。用发布模式运行，关闭其他占用磁盘和 CPU 的构建任务。下面的 PowerShell 命令额外启用测速，普通测试不会自动连续测速。

```powershell
$env:HUIFA_TEST_TOOLS = (Resolve-Path -LiteralPath runtime-tools).Path
$env:HUIFA_TRANSFER_BENCH = '5'
cargo test --locked --release -p huifa-core --lib transfer_tests::transfer_throughput -- --ignored --nocapture --test-threads=1
Remove-Item Env:HUIFA_TRANSFER_BENCH
```

每个 `TRANSFER` 记录含输入大小、请求次数、最大同时传输连接数、耗时。前四组从选定格式开始，到生成来源清单结束，随后逐字节核对结果。最后一组从 `tasks.add` 到 `completed`，包括本地解析、下载、处理和保存，再用 FFmpeg 解码检查。不同检出目录比较时要使用独立构建产物，确认代码和测试二进制一一对应。数据及测量边界见[传输基准](INVARIANTS.md#文件传输与续传)。

完整验收还会验证 HLS 中间缺片时不发布残片，恢复该片后可点重试并解码全部帧。直链测试包含传输中断、缓存损坏、限流、内容版本变化、区间错误和服务器忽略分段等情况。

## GitHub Actions 正式发布

从默认分支运行 **Release**，填写尚未发布的 `version` 和 Markdown `release_notes`。仓库需要非空的 `TAURI_SIGNING_PRIVATE_KEY`，并按私钥设置 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`；Tauri 配置的公钥必须对应。私钥不可提交到 Git。

将示例中的 `X.Y.Z` 替换为新版本号，并准备对应的发行说明文件：

```sh
gh workflow run release.yml --ref main -f version=X.Y.Z -F release_notes=@release-notes/X.Y.Z.md
```

工作流验证版本与说明，生成包含版本、锁文件和工具版本的一个提交；共享前端只构建一次。Windows、Linux、macOS 各自的 x64 / ARM64 桌面版，以及原生 amd64 / ARM64 容器，基于同一提交构建并验收。锁文件刷新保留人工审核过的 FFmpeg 兼容构建，不会自动改用最新 FFmpeg。

全部成功后才生成版本标签和 GitHub Release，发布 Windows 安装包与便携 ZIP、Linux AppImage、macOS DMG 与 `.app.tar.gz` 更新包、各桌面更新签名、`rust-updates.json`、`SHA256SUMS`，并发布 Docker 多架构版本及 `latest`。Tauri 更新签名不等于操作系统发布者签名：Windows 当前没有 Authenticode 证书，macOS 使用 ad-hoc 签名且未经 Apple 公证，最低要求 macOS 15。已发布版本不可覆盖。中断时使用 **Re-run failed jobs** 恢复同一个构建；另发版本时重新填写版本号和说明。

Windows 构建通过 `scripts/package-windows-portable.ps1` 打包原生程序、MCP 桥接程序及校验过的全部工具，执行隔离启动检查，再用同一 Tauri 密钥签名 ZIP。`portable.flag` 选择便携版更新目标；便携版沿用系统用户数据目录，通过下载签名 ZIP 后重启替换程序更新。更新清单保留原有六个平台，并增加 `windows-x86_64-portable`、`windows-aarch64-portable`。发布门禁要求八个目标完整且均有签名，安装包和便携 ZIP 均进入 `SHA256SUMS`。便携版辅助进程在退出后验证 ZIP、替换固定程序文件和 `tools`，通过 `.huifa-update` 记录恢复文件替换中断；不要手动删除未完成替换的备份。

为已有发行版补 Windows x64 便携包时，在 **Release** 勾选 `portable_only`，填写当前源码一致的版本号和原有说明。此模式目前仅构建 x64，只增加 ZIP、签名和独立的 `.zip.sha256` 校验清单，保留原有产物、更新清单和标签；ZIP 内的说明记录实际构建提交。

旧 Python 实现可从 Git 基线 `bf79d1a` 找回。当前源码、检查和发布以 Rust 为准。
