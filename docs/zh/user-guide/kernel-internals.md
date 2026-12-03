# Kernel 深度解读：九步编排与策略契约

> 适用版本：AXON v0.22.1+ ── 读者：策略开发者 / 平台集成者
> 前置阅读：[架构总览](architecture.md)（总览概要）、[策略研发全流程](strategy-development.md)（上手）

## 本文回答的三个问题

**① 九步编排是什么？**
每收到一批收市 bar，内核并不是"算信号 → 下单"两步走，而是固定走完九步（快照 → 决策 → 预算 → 执行 → 资金费 → 保证金检查……）。一句话回答：九步编排是内核 `BarLifecycle::on_bar_closed` 的 per-bar 主回路骨架，步序本身就是语义，展开见 **§2**。

**② 订单生命周期归谁管？**
策略产出意图之后，订单的登记、撮合入账与状态流转都不归策略管。一句话回答：订单生命周期由 `ExecutionSink` 及其背后的执行 / 账务层接管，策略只持有意图，详见 **§3 / §4**。

**③ "事件驱动"的准确含义是什么？**
不是轮询，也不是策略回调里直接下单。一句话回答："事件驱动"指主回路由 `EventQueue` 按"bar 收市"事件推进，Host 只对已收市的 bar 产出意图，精确含义见 **§5**。

## 主回路与九步编排

### 主回路中的位置

外层 `Kernel::run()` 的事件流水如下：`EventQueue`（二叉堆）按时间戳升序取出事件 → journal 事件溯源落盘 → `BarGridBarrier` 把同一网格点上所有**有真实 bar** 的品种攒齐成一个 `GridFrame` → 交给 `BarLifecycle::on_bar_closed` 做九步编排（源码 `crates/axon-kernel/src/lifecycle.rs`）→ 编排结果经 `ExecutionSink` 流回内核。

```text
EventQueue（二叉堆，按时间戳取事件）
      │
      ▼
Journal（事件溯源落盘）
      │
      ▼
BarGridBarrier ── 同一网格点所有有真实 bar 的品种 ──► GridFrame
      │
      ▼
BarLifecycle::on_bar_closed（一轮九步处理一帧，见下方「九步总览」）
      │
      ▼
ExecutionSink（登记 / 撮合 / 入账）── 结果流回内核
```

`on_bar_closed` 的六参数签名 `(frame, config, core, ctx, hosts, sink)` 是设计文档 4.8 编排签名的直接映射。源码处带有 `#[allow(clippy::too_many_arguments)]`，注释写明了理由：拆成结构体只会把同一组依赖再包一层，不降低耦合，故保留长参数列表。

`HostCtx` 在第 3 步之后按账务核心回填 `equity / positions / last_price`，供 Host 决策使用——决策看到的是**本 bar 处理后**的账务视图，而非上一帧残留状态。

### 九步总览

九步逐行对照（摘自 `lifecycle.rs` 头注释）：

| 步 | 阶段 | 做什么 |
|----|------|--------|
| 1 | pre_bar | set_clock(frame_ts) + 更新 last_price(无 bar 品种前向填充) |
| 2 | pre_bar | 快照 liquidated_symbols |
| 3 | pre_bar | begin_bar_multi(seed + 自动 rebalance + funding 调度 + NAV 采样) |
| 4 | decide | 逐 BarClosed 逐 Host → OrderIntent |
| 5 | allocate | budget 同比例缩减 effective_targets(仅未启用保证金时) |
| 6 | execute | 目标交 sink 登记 → finish_bar 一次 set_target + rebalance |
| 7 | post_bar | push_funding + 排空引擎队列 |
| 8 | post_bar | check_margin(强平) |
| 9 | post_bar | sample_bar_nav(第 3 步内部已完成,不要重复) |

> 注：每"步"的处理对象是一帧（`GridFrame`，构成见「主回路中的位置」），不是单个品种的 bar。

### 顺序即语义：四处因果设计

九步的排列不是流程描述，而是因果约束——颠倒了就是 bug。四处关键顺序：

**② 先于 ③**：强平快照必须先于 `begin_bar_multi` 的自动 rebalance。否则刚被强平的品种会在同一帧内被自动再平衡重新配置仓位，等于强平白做（`lifecycle.rs` 步 2 注释原话："强平快照必须在 begin_bar_multi 的自动 rebalance 之前取"）。

**③ 之后回填**：决策（步 4）开始前，把 `equity / positions / last_price` 写入 `HostCtx`。保证 Host 看到的账务视图包含本帧 seed / rebalance / 资金费调度之后的最新状态。

**⑦ 先于 ⑧**：资金费结算在 `check_margin` 之前。先把资金费按 mark 价入账、再计算权益，强平判定的权益口径才是完整的——权益少记一分，该强平的仓位就可能漏强平（`lifecycle.rs` 步 7-8 注释原话："保证金检查与强平(放在资金费之后,权益口径才完整)"）。

**⑨ 是幂等备注**：`sample_bar_nav` 已在第 3 步 `begin_bar_multi` 内部完成，第 9 步**不重复调用**。注释专门提醒后续维护者：此处列出只是为了编号完整，重复采样会产生双倍 NAV 序列。

### Hold 的真实语义：resolve_hold

本帧有真实 bar、但没有任何 Host 给出 `SetTarget` 的品种，走 `resolve_hold` 收尾，两种结局：

- **未命中强平快照**：沿用该品种当前的 `effective_targets`——即"什么都不做"，上一帧的目标就是本帧的目标（这是显式决策，不是遗漏）；
- **命中强平快照**：目标清零。否则一个 Hold 就会把刚被强平的仓位"复活"，与步 2/步 8 的强平语义直接冲突。

上述语义（`lifecycle.rs` 步 4 后注释大意）由内核单测守护：`test_hold_keeps_previous_effective_target` / `test_hold_after_liquidation_resolves_to_zero`。

### 执行细节

- **目标换算单点**：`target_ratio`（权益占比）→ 绝对数量的换算**唯一**发生在 sink。内核与 Host 都不做数量换算，防止多处换算口径漂移。

- **budget 缩放的启用条件**：仅当 `margin_specs` 为空且 `capital_budget` 存在时生效。总名义敞口超出 budget 时，`scale_effective_targets(budget / total_notional)` 把全部目标同比例缩减。启用保证金时强制停用——杠杆就是靠目标数量放大的，缩放会把杠杆抵消（`lifecycle.rs` 步 5 注释原话）。

- **资金费查表防漏结算**：`lookup_funding` 按三种 key 写法依次尝试——原名、去 `/`、`/`→`-`。原因：历史数据链路的表用交易所原始 symbol（如 `BTCUSDT`），而内核内部统一用 `BTC/USDT`，两侧归一化口径不一致会导致资金费**静默漏结算**。mark 价格缺数据时，用该品种最近 close 兜底（对齐 `BacktestRunner`）。

- **多品种广播**：每帧的每个 `BarClosedEvent` 都会调用**全部** Host，Host 必须按 `ev.instrument` 自行过滤（`on_bar_closed` 文档注释原话："Host 必须按 ev.instrument 自行过滤(固定 symbol 的适配器天然如此)"）。

### 三条一致性契约

CHANGELOG 0.22.0（2026-10-26）引入 axon-kernel 时即声明：九步 per-bar 编排复刻 `BacktestRunner` 语义；0.26.0 起又建了 canonical golden 指纹回归，把固定负载的数值结果锁为基线（细节见下）。落实到行为，是三条契约：

1. **Hold 沿用上次生效目标**；
2. **强平后 Hold 归零**——两条 Hold 结局的机制与守护用例见上文「Hold 的真实语义」，此处不赘述；
3. **多品种按帧对齐**（每帧只决策本帧有真实 bar 的品种）。

这三条由多层守护兜底：上文点名的内核单测、canonical golden 指纹回归（五个固定负载各跑一遍 `Kernel` + `BacktestSink`，把 `RunResult` 与落盘指纹逐字段比对，源码 `crates/axon-integration-tests/src/canonical.rs`），以及 `crates/axon-worker/tests/kernel_parity.rs` 对统一内核与 legacy `BacktestRunner` 的逐字段对拍。改九步的任何一步，都必须先过这些守护再合入。

### Python 最小示例：意图式宿主

Python 侧的宿主契约很薄：自定义策略**无需继承任何基类**，实现 `decide(bar)` 或 `on_bar(bar)` 方法、返回含 `action_type`（`"buy"` / `"sell"` / `"hold"`）/ `confidence` / `target_position` 的 dict 即可；注册口为 `kernel.add_strategy(strategy, name=None, symbol=None)`。

```python
from axon_quant import worker

class DualMAStrategy:
    """最小宿主策略：收市 bar 进、意图出。无订单对象、无回调。"""

    def __init__(self, fast=10, slow=30):
        self.fast, self.slow = fast, slow
        self.closes = []

    def on_bar(self, bar: dict):
        self.closes.append(bar["close"])
        if len(self.closes) < self.slow:
            return {"action_type": "hold", "confidence": 0.0, "target_position": 0.0}

        fast_ma = sum(self.closes[-self.fast:]) / self.fast
        slow_ma = sum(self.closes[-self.slow:]) / self.slow
        if fast_ma > slow_ma:
            # 意图三要素：方向 + 置信度 + 目标权益占比(由 sink 唯一换算为绝对数量)
            return {"action_type": "buy", "confidence": 0.8, "target_position": 0.5}
        return {"action_type": "sell", "confidence": 0.8, "target_position": 0.0}

kernel = worker.Kernel(initial_cash=100_000.0)
kernel.add_strategy(DualMAStrategy(), name="dual_ma", symbol="BTC/USDT")
# bars_by_symbol 构造示例见 modules.md 的 axon-worker 章节；states_by_symbol 注入同口径
result = kernel.run(bars_by_symbol={"BTC/USDT": bars})
# 成交结果不经回调送达：下一次 on_bar 拿到的 bar 与内核回填的账面(持仓/权益)即最新事实
```

本示例与 [strategy-development.md](strategy-development.md) 的示例视点不同——那里讲怎么写策略，这里强调**宿主契约面**：只产意图、不持有订单、无回调。示例刻意保持最小，更复杂的用法（RL / LLM 宿主）可在用户指南其余章节找到。
