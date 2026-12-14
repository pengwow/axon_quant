# 更新日志

AXON 的完整更新日志见仓库根目录的 [`CHANGELOG.md`](https://github.com/pengwow/axon_quant/blob/main/CHANGELOG.md)。

## 当前版本

- **最新稳定版:** [`v0.29.0`](https://github.com/pengwow/axon_quant/blob/main/CHANGELOG.md#0290---2026-12-14) — 统一 InstrumentId 贯通回测实盘与账务 + A 股 Equity 回测(T+1/整手/资金门禁) + 到期线性期货独立账本与成交前保证金守门 + 策略事件回调地基
- **上一版:** [`v0.28.0`](https://github.com/pengwow/axon_quant/blob/main/CHANGELOG.md#0280---2026-12-03) — 交易所能力域契约 + axon-book 订单簿增量维护器 + WS 死流看门狗(自愈 ≤90s) + BREAKING 移除 ExchangeAdapter 旧壳
- **更早:** [`v0.27.0`](https://github.com/pengwow/axon_quant/blob/main/CHANGELOG.md#0270---2026-12-01) — 仅支持 Python 3.15 的 wheels + cp315t free-threaded 构建 + PEP 810 懒加载 + 回测主循环释放 GIL
- **更早:** [`v0.25.0`](https://github.com/pengwow/axon_quant/blob/main/CHANGELOG.md#0250---2026-11-10) — OMS 命名语义统一(BREAKING)+ RL 内核回测/评估设施下沉 + registry `unpromote` + MSRV 升至 1.100.0
- **更早:** [`v0.23.0`](https://github.com/pengwow/axon_quant/blob/main/CHANGELOG.md#0230---2026-10-30) — 风控运行时热更 + live 持仓接管 + resume 对账误报修复

## 历史版本

按 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 格式组织,所有 notable changes 在 CHANGELOG.md 中详细记录:

- **Added**:新功能
- **Changed**:现有功能的变更
- **Deprecated**:即将移除的功能
- **Removed**:已移除的功能
- **Fixed**:Bug 修复
- **Security**:安全相关修复

## 升级指南

每次 major 版本升级,CHANGELOG.md 的 **BREAKING CHANGES** 段会列出所有破坏性变更和迁移步骤。应用方应:

1. 仔细阅读 BREAKING CHANGES
2. 在 staging 环境跑 `cargo test --workspace` + LLM 集成 E2E 测试
3. 按 CHANGELOG 中的迁移步骤调整代码 / 配置
4. 灰度上线,观察 metrics

## 贡献

每次 commit 应在 `CHANGELOG.md` 的 `[Unreleased]` 段加条目(参见 [贡献指南](contributing.md))。
