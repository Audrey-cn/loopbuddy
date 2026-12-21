# LoopBuddy

> 把本机 WorkBuddy 桌面端的账号能力，桥接成一个只在 `127.0.0.1` 监听的 OpenAI 兼容本地 API。

LoopBuddy 是一个轻量的 macOS 菜单栏应用（Rust + Axum + Tauri v2），并附带无头命令行工具 `loopbuddy-cli`。它**只读**读取本机 WorkBuddy 桌面端的登录凭证，在本地起一个带 Bearer Key 鉴权的 HTTP 服务，供 Dispatch、Claude Code 或本地脚本直接调用。

[第一次贡献](CONTRIBUTING.md#first-pr) · [可认领任务](https://github.com/Audrey-cn/loopbuddy/issues?q=is%3Aissue%20is%3Aopen%20label%3A%22good%20first%20issue%22)　发布附件名称正确，内容却是目录或链接时，检查应该拒绝它。无需登录 WorkBuddy、签名或打包。

## 特性

- **只在本机回环监听**（`127.0.0.1`），带 DNS 重绑定防护与 `Host`/`Origin` 校验
- **本地 Bearer Key 鉴权**（`wb_<48 hex>`，常数时间比较，保存在 `0600` 权限的配置文件里）
- **严格只读**：从不修改 WorkBuddy 自身的任何文件；刷新后的 Token 只写入 LoopBuddy 自己的 `0600` 缓存
- **OpenAI 兼容接口**：`GET /v1/models`、`POST /v1/chat/completions`（支持流式 SSE 与非流式聚合）
- **模型列表带倍率与优惠标签**：显示 `0.29x` 这类积分倍率、夜间折扣 / 限时免费 / 订阅优先等官方标签，折扣生效时显示折后价并划掉原价
- **额度实时读取**：剩余积分、套餐明细
- **极简面板**：原生毛玻璃，亮/暗跟随系统；一键开关、复制地址与密钥、轮换密钥、切换国内版 / 国际版、搜索模型、点击复制模型 ID
- **应用内自动更新**：面板底部和菜单栏都可一键检查更新，发现新版本后可直接在应用内下载、校验签名并重启生效（无需手动重装）
- **无头 CLI**：`status` / `models` / `quota` / `serve` / `rotate-key`

## 安装

### 从 Release 下载

在 [Releases](../../releases) 页面下载对应平台的桌面安装包（macOS DMG、Windows MSI/EXE、Linux DEB/AppImage）。macOS 最低版本为 12。

从 [v0.1.2](https://github.com/Audrey-cn/loopbuddy/releases/tag/v0.1.2) 起，每种原生架构都有独立的 CLI：

| 平台 | CLI 发行文件（`<version>` 为实际版本号） |
| --- | --- |
| macOS Apple Silicon | `loopbuddy-cli-<version>-macos-arm64` |
| macOS Intel | `loopbuddy-cli-<version>-macos-x64` |
| Linux x64 | `loopbuddy-cli-<version>-linux-x64` |
| Windows x64 | `loopbuddy-cli-<version>-windows-x64.exe` |

macOS 和 Linux 下载后需要授予执行权限（`chmod +x <文件名>`），可改名为 `loopbuddy-cli` 后调用。旧版 v0.1.1 的无平台后缀 `loopbuddy-cli` 经复核是 macOS ARM64 二进制，Windows 有单独的 `loopbuddy-cli.exe`。旧版其他平台可从源码构建；v0.1.2 起可下载对应架构的 CLI。

### 从源码构建

需要 Rust 工具链（stable）和 Node.js（用于 Tauri CLI）。

```bash
# 构建菜单栏应用
cd src-tauri
npx -y @tauri-apps/cli@2 build

# 或者只构建命令行工具
cargo build --release -p loopbuddy-cli
```

## 使用

1. 打开 LoopBuddy（菜单栏会出现一个插头图标），服务会自动在 `http://127.0.0.1:18766/v1` 启动。
2. 点击菜单栏图标打开面板，复制 **地址** 和 **密钥**。
3. 在 Dispatch / Claude Code / 本地脚本里这样配置：

```text
Base URL : http://127.0.0.1:18766/v1
API Key  : <config.json 里的 api_key，或面板里点复制>
```

配置文件位于 `~/.config/loopbuddy/config.json`（Windows 为 `%APPDATA%\loopbuddy\config.json`），权限 `0600`。

### 命令行

```bash
loopbuddy-cli status        # 查看配置与账号状态（密钥已脱敏）
loopbuddy-cli models        # 列出可用模型、倍率与优惠标签
loopbuddy-cli quota         # 查看剩余积分
loopbuddy-cli serve         # 前台运行本地服务（Ctrl+C 停止）
loopbuddy-cli rotate-key    # 轮换本地 API 密钥
```

### 环境变量

| 变量 | 作用 |
|---|---|
| `WORKBUDDY_AUTH_FILE` | 覆盖国内版桌面凭证路径 |
| `WORKBUDDY_AI_AUTH_FILE` | 覆盖国际版桌面凭证路径 |
| `LOOPBUDDY_CONFIG_DIR` | 覆盖配置目录 |
| `WORKBUDDY_ELECTRON_BIN` | 覆盖 WorkBuddy Electron 可执行文件路径（加密凭证解密用） |
| `LOOPBUDDY_SHOW_WINDOW=1` | 启动时直接弹出面板（调试用） |

## API

所有 `/v1/*` 接口都需要 `Authorization: Bearer <api_key>`。`/health` 与 `/status` 无需鉴权。

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/health` | 健康检查，返回 `{"ok":true,"service":"loopbuddy","version":"..."}` |
| `GET` | `/status` | 当前端口、版本与请求统计 |
| `GET` | `/v1/models` | 模型列表（含 `rate`、`effective_rate`、`discount_active`、`badges`、`description`） |
| `POST` | `/v1/chat/completions` | OpenAI 兼容对话接口，支持 `stream: true/false` |

示例：

```bash
curl http://127.0.0.1:18766/v1/models \
  -H "Authorization: Bearer $LOOPBUDDY_KEY"
```

```bash
curl http://127.0.0.1:18766/v1/chat/completions \
  -H "Authorization: Bearer $LOOPBUDDY_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"hy4flash-free","stream":false,"messages":[{"role":"user","content":"Reply with OK"}]}'
```

## 安全边界

- 服务**只**监听 `127.0.0.1`，拒绝非回环 `Host`/`Origin` 请求，防止浏览器侧 DNS 重绑定
- 本地 API 密钥使用常数时间比较；日志、错误信息与调试输出均不包含密钥或 Token
- 对 WorkBuddy 桌面端的凭证文件**严格只读**；刷新后的 Token 只保存在 LoopBuddy 自己的 `0600` 缓存文件中
- 本项目与 WorkBuddy / Tencent 官方无关，仅读取本机已登录桌面端的本地数据

## 应用内更新

- 面板右上角显示当前版本号；点击面板底部 **检查更新**（或菜单栏里的 **检查更新**）即可手动检查 GitHub Releases 上的 `latest.json`。
- 发现新版本后，面板顶部会出现更新卡片，点击 **下载并重启更新** 会自动下载更新包、校验 minisign 签名、替换应用并重启。
- 更新程序使用 CI 签名的更新包和内置公钥，并验证签名中绑定的版本。私钥由既有 GitHub Actions Secrets 提供，无需提交凭据。
- 新版发布流程在生成 `latest.json` 前验证四个平台的 CLI 架构、全部签名更新包及其版本，拒绝篡改后的内容，同时生成发行资产的 `SHA256SUMS.txt`。
- 维护者可手动运行 GitHub Actions 的 Release 工作流，在发布前取得经过验收的四平台测试产物；只有版本标签的推送才会创建正式 Release。

## 项目结构

```text
crates/
  loopbuddy-core/   # 凭证读取、上游客户端、OpenAI 兼容 HTTP 服务
  loopbuddy-cli/    # 无头命令行工具
src-tauri/          # Tauri v2 菜单栏应用
ui/                 # 极简控制面板（纯静态 HTML/CSS/JS）
```

## 维护者立场与许可

我支持开放研究，反对 [Anthropic 对语言模型预训练研究采取的内外差别政策](https://www.anthropic.com/news/expanding-safeguards-ai-research)。从下一版 Opus 开始，公开模型将限制这类研究，内部研究模型却不受同样限制。

本次变更起，LoopBuddy 中有权重新授权的自有部分采用 [MIT + NO CLAUDE 1.0](LICENSE)（MITNC-1.0），源码可见，许可不符合 OSI 开源定义。独立用户选用 Claude Code 等工具仍须遵守第 2 条。详见[许可边界与旧版授权](LICENSE-SCOPE.md)。
