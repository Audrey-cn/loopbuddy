# LoopBuddy 0.3.0

## P0 · 使用路径
- [x] 01 首次启动与日常使用采用不同布局 · [验收](docs/0.3.0/first.png)
- [x] 02 统一地址、密钥、模型 ID 三项接入配置 · [验收](docs/0.3.0/home-connect.png)
- [x] 03 区分服务运行、账号登录、模型可用状态 · [验收](docs/0.3.0/README.md#状态与费用)
- [x] 04 余额主卡片与到期信息重构 · [验收](docs/0.3.0/home.png)
- [x] 05 临时固定窗口 · [验收](docs/0.3.0/mac-settings.png)
- [x] 06 分离未登录、无余额、读取失败页面 · [验收](docs/0.3.0/README.md#空状态)

## P1 · 精品化与效率
- [x] 07 重建字号、间距和颜色层级 · [验收](docs/0.3.0/dark.png)
- [x] 08 窗口高度自适应 · [验收](docs/0.3.0/README.md#原生窗口)
- [x] 09 精简模型行并可展开能力详情 · [验收](docs/0.3.0/stress-detail.png)
- [x] 10 收藏置顶、最近使用、组合筛选 · [验收](scripts/test_models.cjs)
- [x] 11 复制反馈就地显示 · [验收](scripts/test_panel.cjs)
- [x] 12 Dispatch 接入可视化 · [验收](docs/0.3.0/home-dispatch.png)
- [x] 13 自检结果提供针对性处理建议 · [验收](ui/app.js)
- [x] 14 图标和品牌视觉精修 · [验收](docs/0.3.0/brand.png)
- [x] 15 键盘操作与快捷搜索优化 · [验收](scripts/test_panel.cjs)

## P2 · 产品差异化
- [x] 16 独立的纯额度模式 · [验收](docs/0.3.0/home-quota.png)
- [x] 17 模型快速对比 · [验收](docs/0.3.0/home-compare.png)
- [x] 18 优惠结束时间提醒 · [验收](crates/loopbuddy-core/src/upstream.rs)
- [x] 19 本地历史用量趋势，明确数据保存范围 · [验收](docs/0.3.0/home-usage.png)
- [x] 20 菜单栏展示内容自定义 · [验收](src-tauri/src/lib.rs)
- [x] 21 用户主动触发的模型可用性验证 · [验收](crates/loopbuddy-core/src/verify.rs)
