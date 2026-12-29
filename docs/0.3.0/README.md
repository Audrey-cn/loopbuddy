# LoopBuddy 0.3.0 本地验收

范围为 macOS Apple Silicon。本机以独立配置、空账号路径运行桌面程序。其余界面使用仓库面板和模拟 IPC，在 Edge 检查浅色、深色及 320 像素窄屏。模拟数值仅供布局与交互验收。

## 原生窗口

- [未登录](mac.png) 400×210，进入[设置](mac-settings.png)后为 400×760。窗口高度同时受工作区限制。
- 用 macOS 辅助功能按下图钉，切换至另一应用后仍可见。重新激活、取消固定并切回另一应用后，窗口从屏幕列表消失。
- 托盘可组合余额和服务状态。自动化检查四种标题，macOS 原生设置页核对服务状态开关。

## 界面与流程

| 场景 | 结果 |
| --- | --- |
| 首次进入、回访 | [首次选择](first.png)，[浅色首页](home.png)，[深色首页](dark.png) |
| 接入 | [直连](home-connect.png)集中展示三个字段，[Dispatch](home-dispatch.png)标明供应商和网关方向 |
| 模型 | [比较](home-compare.png)、[窄屏长 ID](stress-compare.png)、[详情](stress-detail.png)。103 个模拟模型，键盘搜索、↓、Enter 复制完整 ID |
| 统计 | [纯额度](home-quota.png)，[七日请求](home-usage.png)。空缺与零分开显示 |
| 视觉 | [图标](brand.png)包含 16 和 32 像素预览。系统托盘模板保留 |

## 空状态

[未登录](mac.png)只提示登录和重新检测。[零余额](zero.png)保留数值。[额度读取失败](failed.png)清除旧余额，模型列表仍可独立使用。

## 状态与费用

本机服务、账号记录、目录与指定模型回复分别展示。自检不调用模型。直连验证需确认可能消耗积分，验证过程中禁止重复发送。更换模型会丢弃旧结果。实测使用本地模拟 SSE 上游和真实 Chat 路由，验证非空及空白回复和本机计量。未调用真实付费模型。

## 自动化复核

- Rust 工作区 56 项通过，含配置冲突时恢复原监听器、时间边界、历史统计和验证路由。
- Node 31 项通过，Python 发布资产测试 7 项通过。CLI 生命周期使用临时目录和回环服务。
- 发布前仍需 Windows、Linux 原生联测和签名流程。本轮未发布，未覆盖系统已安装版本。

```sh
cargo test --locked --workspace --all-targets
node --test scripts/test_panel.cjs scripts/test_models.cjs scripts/test_history.cjs scripts/test_popup.cjs
python3 -B -m unittest discover -s scripts -p 'test_*.py'
cargo build --locked --release -p loopbuddy-cli
python3 -B scripts/check_cli.py target/release/loopbuddy-cli
```
