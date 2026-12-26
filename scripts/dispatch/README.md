# Dispatch 本机兼容测试

GitHub Actions 的 **Dispatch compatibility (synthetic)** 只接受手动触发。测试独立于 LoopBuddy 的常规构建和发行流程，不需要账号、密钥或发布权限。使用 Node.js 24、Rust stable 和 Dispatch 固定提交 `c165de4`（1.0.15）与 `4a6b166`（1.0.16）。首次准备依赖需要联网。

在 LoopBuddy 根目录使用 bash 执行。用完后可以删除本次新建的临时目录。

```bash
set -eu
T=$(mktemp -d)
T=$(cd "$T" && pwd)
mkdir "$T/home" "$T/dispatch"
git -C ../agent-dispatch archive c165de4fb9746b7ad2d7b0bc53ec26dfe197245e | tar -xf - -C "$T/dispatch"
(cd "$T/dispatch" && npm ci --ignore-scripts)
cargo build --locked -p loopbuddy-cli --target-dir "$T/fixture-target"
cp scripts/dispatch/pair.ts "$T/dispatch/loopbuddy-test.ts"
(cd "$T/dispatch" && env -i PATH="$PATH" HOME="$T/home" TMPDIR="$T/home" node --import tsx loopbuddy-test.ts "$T/fixture-target/debug/loopbuddy-cli")
```

使用标准 CLI 的 `serve --local-model-port` 连接合成上游。测试在独立 HOME 中运行 Dispatch 和 LoopBuddy 的 HTTP 服务，模拟上游只监听随机回环端口。不会调用真实模型或工具，也不覆盖 WorkBuddy 专用请求转换、实际计费或桌面应用。

- 对比结构化文本导入候选数。1.0.15 对回环地址返回 0，1.0.16 返回 1（复测时改用对应提交，并在命令末尾追加参数 `1`），对仅作字符串解析的 `https://example.com/v1` 返回 1。
- 显式保存 OpenAI Chat 供应商与路由，另建 BridgeStore 从磁盘回读。直接向 LoopBuddy 请求 Messages、Responses 时应返回 404，Chat Completions 的非流式文本和工具调用应成功。
- 通过 Dispatch 检查 Chat Completions、Messages、Responses 三种协议。文本和工具调用分别验证流式、非流式，共 12 项。每项应命中模拟上游一次，并核对请求、内容或工具参数、结束标记。
- 使用收到的 Chat Completions 调用 ID 回填静态工具结果，验证下一次请求保留调用和结果的关联。
