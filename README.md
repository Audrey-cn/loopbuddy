# LoopBuddy

LoopBuddy 是独立的菜单栏应用和无头 CLI。它读取本机 WorkBuddy 桌面端的登录状态，提供模型目录、额度面板和仅在 `127.0.0.1` 监听的 OpenAI Chat Completions 接口。只看额度时可以关闭本机服务。

| 使用方式 | 连接位置 |
| --- | --- |
| OpenAI Chat Completions 客户端或脚本 | 直连 LoopBuddy，默认地址 `http://127.0.0.1:18766/v1` |
| Anthropic Messages 或 OpenAI Responses 客户端 | 连接可选的 [Dispatch](https://github.com/Audrey-cn/agent-dispatch) 等适配器。LoopBuddy 没有这两个路由 |
| 查看余额、筛选模型、诊断本机 | 单独打开面板或运行 CLI，无需安装网关 |

本文对应当前源码。已发布版本的功能以各自的发行说明为准。

[第一次贡献](CONTRIBUTING.md#first-pr) · [可认领任务](https://github.com/Audrey-cn/loopbuddy/issues?q=is%3Aissue%20is%3Aopen%20label%3A%22good%20first%20issue%22)

## 面板

0.3.0 首次登录后可选择查看额度、查找模型或接入客户端。首页随内容调整高度，最长 760 逻辑像素。图钉可在切换窗口时保留面板，失焦仍会遮住密钥，隐藏后解除固定。

- **纯额度模式**　在设置中勾选并保存，关闭当前桌面服务，暂停桌面自动启动和模型目录请求。退出后如需立即使用请手动开启服务。独立 CLI 不受影响。
- **模型对比**　按 `/` 或 `Cmd/Ctrl + K` 搜索，按 ↓ 定位首项，Enter 复制。组合筛选取交集，可对比 2–3 款模型。优惠截止时间仅在能确定当前优惠结束时显示。
- **最近使用**　仅在内存中记录本次桌面服务已完成对话的最近 3 个目录模型，检测到账号或地区变更后清空。暂无记录时显示本次会话最近复制的模型。收藏按地区置顶。

- **额度与周期**　区分余额未知、余额为零和不限量。展开套餐可看分包、预留、赠送、重置及到期时间。分包中只累计未到期的积分，不合并其他单位，不重复加赠送金额。最近到期金额只包含该时刻失效且有已知正余额的积分。缺少可信时间时省略日期。国际版个人资源查询当前读取第一页，最多 100 条，更多明细请以官方账单为准。
- **面板提醒**　默认剩余不超过 100 积分或距到期不超过 3 天时提醒。设置为 0 可分别关闭。提醒依据最近成功读取的快照，不发送系统通知。
- **一键自检**　检查本机监听器和当前地区的本地账号记录。可查看当前配置目录今天最近的成功、失败时间。自检不会发送推理请求。服务在线、目录可读、账号记录有效均不能证明模型能成功回答。
- **找模型**　按名称或 ID 搜索，按生效倍率或上下文排序，可筛选免费、折扣、128K 以上输入、工具调用、视觉、推理。能力筛选只接受明确声明。用 Tab 定位到模型，按 Enter 复制 ID。收藏只在此设备的 WebView 本地存储，按国内版和国际版分开。
- **今日用量**　点击底部统计查看完成、失败、取消、已知 Token 和缺少用量的请求。按本地自然日展示近 7 天的请求趋势。下次写入时清除超过 7 天的汇总，历史只保留日期、请求次数、已知 Token、未知用量次数和完整性标记，所有账号和地区合计，不记录问题、回答或密钥。每日统计按对话请求结束时间计入，异步保存可能稍有延迟。异常退出或持续写入失败可能漏记，检测到不完整时会提示。不能用来换算账单扣分。
- **菜单栏显示**　余额和服务状态可以分别开启，默认都关闭。macOS 在图标旁显示余额，其他系统可从托盘菜单查看。面板隐藏时，只有开启余额才会每 5 分钟刷新一次额度。刷新失败时清空托盘数值。

面板打开时每 10 秒读取本机状态。保持打开时，额度与模型约每分钟分别刷新。60 秒内重开可复用快照，到达已知优惠或套餐边界时重新获取。读取失败后暂停该项自动刷新，清空对应内容并提示重试。切换地区或账号后丢弃旧请求结果。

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

使用 Rust stable。构建桌面端还需要 Node.js、Tauri 平台依赖，Linux 包清单见 [CI](.github/workflows/ci.yml)。

```bash
cargo build --locked --release -p loopbuddy-cli
(cd src-tauri && npx -y @tauri-apps/cli@2.13.1 build --no-sign --config '{"bundle":{"createUpdaterArtifacts":false}}' -- --locked)
```

上述桌面打包示例使用 macOS 默认的 app 目标。Linux 在 `build` 后加 `--bundles deb,appimage`，Windows 加 `--bundles nsis,msi`，各平台命令见[发布工作流](.github/workflows/release.yml)。

## 使用

1. 在对应版本的 WorkBuddy 中登录。打开 LoopBuddy，选择国内版或国际版。默认启动本机服务。顶部开关仅控制本次运行，设置中的「打开 LoopBuddy 时启动服务」控制下次启动。
2. 展开「客户端接入 → OpenAI Chat」，依次复制地址、本地密钥和模型 ID。向使用 Chat Completions 的客户端分别填入这三项。更换端口或轮换密钥后同步更新客户端设置。
3. 先点「自检」。需要测试当前模型时，点直连配置下的「验证模型」，核对模型后确认「发送一次」。这会通过进程内的 Chat 路由发送 `Reply OK.`，可能消耗积分并计入用量。验证仅检查能否收到文字，外部客户端连接仍需单独核对。

### 通过 Dispatch 使用其他协议

```text
客户端 → Dispatch（网关默认端口 18765）→ LoopBuddy（默认端口 18766）
```

1. 在 LoopBuddy 的「客户端接入 → Dispatch」中分别复制地址、密钥和模型 ID。在 Dispatch 添加 **OpenAI Chat** 供应商，手动填入并保存。使用「WorkBuddy 客户端接管」会建立相反方向的连接。
2. 在 Dispatch 将一个槽位的目标设置为该供应商和模型。使用 Messages 的 Claude Code 或使用 Responses 的客户端连接 Dispatch 的实际网关地址，使用网关自己的密钥及槽位名。
3. LoopBuddy 不读取、写入或接管 Dispatch 的配置。多协议转换、路由、备援和客户端管理由 Dispatch 负责。开发版 Vite 也可能使用 18766，此时给开发服务器另选端口，或在 LoopBuddy 设置中修改端口。

[隔离联测](scripts/dispatch/README.md)使用真实的本地 HTTP 路由与模拟上游。Dispatch 1.0.14、1.0.15 的智能粘贴可能忽略回环地址，1.0.16 能识别该地址。手动填写适用于这三个版本。模拟测试不代表真实 WorkBuddy、Claude Code 或 Codex 客户端的端到端兼容性。

### 命令行

```bash
loopbuddy-cli status --json       # 核对目标端口上的实例、地区、版本和运行统计
loopbuddy-cli doctor --json       # 本机自检
loopbuddy-cli usage --json        # 当天的本机对话汇总
loopbuddy-cli models --variant cn # 读取目录、倍率和优惠
loopbuddy-cli quota --json        # 读取余额和套餐
loopbuddy-cli serve               # 前台运行，Ctrl+C 停止
loopbuddy-cli serve --port 18768 --local-model-port 8080  # 临时连接本机模型
loopbuddy-cli rotate-key          # 轮换本地密钥，已启动的其他进程需重启
```

`serve --port 18768 --variant global` 的覆盖仅对该进程有效。另一终端使用 `status --port 18768` 或 `doctor --port 18768`。状态查询区分 `online`、`offline`、`occupied` 和 `unknown`，未确认在线时不伪造运行计数。自检退出码 0 表示本机检查正常，2 表示有待处理项，1 表示初始化或执行失败。模型对话在自检中始终标为未验证。

本机模型模式仅适用于本次 CLI 服务。先启动可信的本地推理服务，确认它在 `127.0.0.1:8080` 提供无需认证的 `/v1/models` 和支持 SSE 的 `/v1/chat/completions`，再按示例启动 LoopBuddy。两端端口须不同，模型端口范围为 1024–65535。客户端仍需 LoopBuddy 密钥。LoopBuddy 不转发该密钥、跟随重定向或回退到云端。此模式与 `--variant` 互斥，退出后不保留模型端口。在线实例的 `status` 和 `doctor` 显示模型端口，独立的 `models` 和 `quota` 命令仍针对 WorkBuddy。

配置默认位于用户主目录下的 `.config/loopbuddy/config.json`，包括 Windows 的 `%USERPROFILE%\.config\loopbuddy\config.json`。使用 `status --json` 的 `config_path` 核对实际路径。同目录的 `usage.json` 只保存本机汇总。首次运行会初始化配置，旧配置缺少的偏好采用默认值。若其他进程已更新配置，旧进程会拒绝覆盖它，请重启以载入新设置。

### 环境变量

| 变量 | 作用 |
|---|---|
| `WORKBUDDY_AUTH_FILE` | 覆盖国内版桌面凭证路径 |
| `WORKBUDDY_AI_AUTH_FILE` | 覆盖国际版桌面凭证路径 |
| `LOOPBUDDY_CONFIG_DIR` | 覆盖配置目录 |
| `WORKBUDDY_ELECTRON_BIN` | 覆盖 WorkBuddy Electron 可执行文件路径（加密凭证解密用） |
| `LOOPBUDDY_SHOW_WINDOW=1` | 启动时直接弹出面板（调试用） |

## API

`/v1/*` 需要 `Authorization: Bearer <api_key>`，使用 LoopBuddy 生成的本地密钥。以下两个只读探针无须密钥。

| 方法 | 路径 | 含义 |
|---|---|---|
| GET | `/health` | 服务标识、版本与进程存活信息 |
| GET | `/status` | 端口、地区、版本、本进程的模型目录与对话处理计数。健康探针和进入处理器之前的鉴权拒绝不计入 |
| GET | `/v1/models` | 目录、输入输出限制、基础与生效倍率、能力、优惠及下一次变更时间 |
| POST | `/v1/chat/completions` | OpenAI Chat Completions，支持流式和非流式 |

用环境变量 `LOOPBUDDY_KEY` 提供本地密钥。以下命令只读取目录。

```bash
curl http://127.0.0.1:18766/v1/models -H "Authorization: Bearer $LOOPBUDDY_KEY"
```

对话向上游请求 SSE。根据协议将 developer 角色映射为 system，规范化工具选择，移除不支持的 off 推理选项。国际版缺少首条系统消息时添加默认系统消息。保留用户已有文本与历史。只保留原有的 401 认证刷新路径，不因渠道拒绝或已开始输出而自动重放对话。

单个 SSE 事件上限 1 MiB，待拼接工具数据上限 4 MiB，非流式聚合上限 32 MiB。等待上游响应和连续两次读取之间的空闲上限各为 120 秒。空流、损坏事件或缺少有效结束信息会失败。流式响应头发出后，客户端仍需处理错误事件或连接中断。服务停止或切换端口时给旧请求最多约 3 秒收尾。

## 使用范围

LoopBuddy 与 WorkBuddy 或腾讯官方无隶属关系。仅用于本人有权使用的账号、客户端和上游功能。桌面端已登录并不意味着获得通用 API 转供许可。请按所属地区和套餐核实允许范围，遵守服务限制。

服务仅监听 `127.0.0.1`，校验回环 Host 和 Origin。应用只读 WorkBuddy 的本地文件，刷新缓存保存在 LoopBuddy 自己的目录。读取不到当前桌面登录记录时，旧缓存不能单独维持登录状态。Unix 系统写入配置与缓存文件时使用 `0600`。不要分享配置、缓存或剪贴板里的密钥。

## 应用内更新

首次打开面板会检查 GitHub Releases，也可手动检查。安装前核对更新说明并再次确认。下载前重新检查版本，若版本改变则重新展示。无法确认安装格式或更新包不匹配时，改从发布页手动下载。下载和签名验证成功后才停止本机服务，安装失败会尝试恢复原监听器。

发布流程按安装格式选择更新包，验证签名与版本并生成 `SHA256SUMS.txt`。更新说明读取 `scripts/release-notes/v<版本>.txt`，附该版本发布页。手动 Release 工作流只生成验证产物，推送版本标签才创建发布。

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
