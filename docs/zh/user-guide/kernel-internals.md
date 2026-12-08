# Kernel 深度解读：九步编排与策略契约

> 适用版本：AXON v0.22.1+ ── 读者：策略开发者 / 平台集成者
> 前置阅读：[架构总览](architecture.md)（总览概要）、[策略研发全流程](strategy-development.md)（上手）

## 本文回答的三个问题

**① 九步编排是什么？**
每收到一批收市 bar，内核并不是"算信号 → 下单"两步走，而是固定走完九步（快照 → 决策 → 预算 → 执行 → 资金费 → 保证金检查……）。一句话回答：九步编排是内核 `BarLifecycle::on_bar_closed` 的 per-bar 主回路骨架，步序本身就是语义，展开见 **§2**。

**② 订单生命周期归谁管？**
策略产出意图之后，订单的登记、撮合入账与状态流转都不归策略管。一句话回答：订单生命周期由 `ExecutionSink` 及其背后的执行 / 账务层接管，策略只持有意图，详见 **§3 / §4**。

**③ "事件驱动"的准确含义是什么？**
不是轮询，也不是策略回调里直接操作订单/账务。一句话回答："事件驱动"指主回路由 `EventQueue` 推进；收市 bar 触发主决策，实时 tick/quote 与订单/成交回报可触发可选回调，但所有意图仍统一经内核与 sink 提交，精确含义见 **§5**。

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

Python 侧的宿主契约很薄：自定义策略**无需继承任何基类**，实现 `decide(bar)` 或 `on_bar(bar)` 方法、返回含 `action_type`（`"buy"` / `"sell"` / `"hold"`）/ `confidence` / `target_position` 的 dict 即可；注册口为 `kernel.add_strategy(strategy, name=None, instrument_id=None)`。

```python
from axon_quant import worker

class DualMAStrategy:
    """最小宿主策略：收市 bar 进、意图出；不持有订单，也不实现可选回调。"""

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
kernel.add_strategy(DualMAStrategy(), name="dual_ma", instrument_id="BTCUSDT.BINANCE")
# bars_by_instrument_id 构造示例见 modules.md 的 axon-worker 章节；states_by_instrument_id 注入同口径
result = kernel.run(bars_by_instrument_id={"BTCUSDT.BINANCE": bars})
# 本例未实现 on_fill：下一次 on_bar 拿到的 bar 与内核回填的账面(持仓/权益)即最新事实
```

本示例与 [strategy-development.md](strategy-development.md) 的示例视点不同——那里讲怎么写策略，这里强调**宿主契约面**：只产意图、不持有订单；可选回调在本例中均未实现（默认空实现）。示例刻意保持最小，更复杂的用法（RL / LLM 宿主）见 [modules.md](modules.md) 的 `axon-worker` 与 `axon-strategy` 章节。

## 订单生命周期由内核托管

### StrategyHost 契约面

策略与内核的全部交互收敛在 `StrategyHost` 一个 trait 上（源码 `crates/axon-kernel/src/host.rs`）。头注释开宗明义（原话）："对内核而言，规则策略、RL 推理、LLM 信号策略都是同一种东西：**收到收市 bar 后同步吐出一组 `OrderIntent`**"。

契约面上的三个类型，从句柄往上看：

- **`OrderId = u64`**：内核侧订单号只是裸 `u64`。注释原话："不持有订单状态机，只需要一个能回指意图的句柄"——内核不需要订单对象，需要的是把成交结果指回某个意图的最小凭据。
- **`OrderSpec`**（下单规格）：品种、方向、数量、可选限价。注释原话："刻意不复用 `axon_core::Order`：那是账务/撮合层的数据结构（含订单类型、有效期、状态机字段），而这里只表达「策略想下什么单」"——类型的切分线就是这条：策略侧不出现任何账务 / 撮合状态。
- **`OrderIntent`**（策略输出的全部可能），三种意图：

| 意图 | 载荷 | 语义 |
|------|------|------|
| `Submit(OrderSpec)` | 完整下单规格 | 指定数量下单（限价可省，省略即为市价，由 sink 按自身撮合口径解释） |
| `Cancel(OrderId)` | 内核侧订单号 | 撤单 |
| `SetTarget { instrument, target_ratio }` | 品种 + 目标权益占比 | 调仓至目标权益占比（`∈ [-1, 1]`）；占比→数量的换算是 sink 唯一职责 |

trait 签名本身（与源码逐字一致）：

```rust
pub trait StrategyHost: Send {
    /// Host 名称（日志 / 诊断用）
    fn name(&self) -> &str;

    /// 收市事件决策入口（必需）
    fn on_event(&mut self, ev: &BarClosedEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent>;

    // 以下均为默认空实现（0.28+ 事件地基），现有 bar 策略无需改动：
    // fn on_trade(&mut self, ev: &TradeEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent>;
    // fn on_quote(&mut self, ev: &QuoteEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent>;
    // fn on_order(&mut self, ev: &OrderEventView, ctx: &HostCtx) -> Vec<OrderIntent>;
    // fn on_fill(&mut self, ev: &FillEventView, ctx: &HostCtx) -> Vec<OrderIntent>;
}
```

这个签名透露两件事：

- **bar 决策输入只有收市 bar 事件与只读账面快照**：`&BarClosedEvent` 是 `on_event` 的触发器，`&HostCtx`（持仓 / 权益 / 最新价 / 盘口快照 / 事件时间）是决策上下文；tick/quote 与订单回报走独立的可选回调，不改变 bar 主路径。
- **bar 主路径的纪律不变**：返回值是 `Vec<OrderIntent>`（往下游塞意图）；trait 文档写死"`on_event` 只在**收市**事件被调用，一 bar 一次"与"返回**空 `Vec<OrderIntent>` 表示「维持上次生效的目标」**，不是平仓"。新增的 `on_trade` / `on_quote` / `on_order` / `on_fill` 均为默认空实现：行情回调仅在非重演期且品种可归因时触发；Order/Fill 在账务入账后回调，重演期不触发；回调返回的意图复用同一 sink 提交与计数口径，`SetTarget` 仍等到 bar 末 `finish_bar` 才落地。

### 生命周期五段归属

把一笔订单从"想法"到"入账"拆开，五段归属如下：

| 生命周期段 | 归属 | 说明 |
|------------|------|------|
| 目标→数量换算 | sink | 唯一换算点：`SetTarget` 占比→绝对数量，全链路只允许此一处 |
| 下单 | 内核 | 第 6 步 `finish_bar` 一次落地（`SetTarget` 在 submit 时只登记目标，bar 末统一 rebalance） |
| 撮合 | sink（`BacktestSink` / `PaperSink` / `LiveSink`） | 模式差异全部隔离在实现里 |
| 记账（持仓 / 权益） | `KernelCore` 内部 engine | 策略侧不可见 |
| 告知策略 | bar 快照回填 + 可选事件回调 | `on_event` 仍由下一 bar 驱动；Order/Fill 在入账后另走 `on_order`/`on_fill`（默认空实现） |

撮合段与记账段不是文档口径，而是源码写明的边界：sink 模块注释（`crates/axon-kernel/src/sink.rs`）原话——"`ExecutionSink` 是「意图 → 成交/回报」的唯一出口：回测 / paper / live 三档撮合精度的差异全部收敛在实现里，主回路不感知"；`KernelCore`（`crates/axon-kernel/src/core.rs`）是"内核侧的 `BacktestEngine` 代理"，模块注释原话——"内核自己**不记账**——撮合、现金、持仓、保证金、资金费全部复用 `BacktestEngine`"，内核补的只有三样编排状态：前向填充的最新价、最终生效目标、强平品种快照。

这张归属表可以直接从 API 面验证。扫 `core.rs` 的公开 API（31 个 `pub fn`），按名字归类：九步编排的推进面（`begin_bar_multi` / `push_funding` / `check_margin` / `step` / `run` 等）、时钟（`set_clock` / `frame_ts`）、账面只读视图（`equity` / `positions` / `get_position` / `last_price` 系列）、生效目标的登记与缩放（`set_effective_target` / `scale_effective_targets` / `resolve_hold` / `apply_effective_targets`）、强平快照（`snapshot_liquidated` / `liquidated_before`）、成交流水回查（`fills_since` / `trades_since`，配 `fills_len` / `trades_len` 游标）。**没有 query order / modify order 之类的订单操作入口**。成交流水可以查——但那是**已落地事实**的只读回查（供调用方组装成交明细），不是订单状态机的操作面。

### 对照：订单事件回调式范式

另一种常见交易引擎范式把订单对象交给策略持有：引擎把回执事件（已提交 / 部分成交 / 全部成交 / 已拒绝）作为回调推给策略，订单状态机由策略自记自管，执行细节因此成为策略代码的一部分。本内核选择的是意图式契约：策略表达目标，内核答账——理由见 §4。

## 为什么以 bar 决策为主、回调只做辅助

### 理由一：AI 策略不是订单事件的消费者

三类宿主策略的心智模型里都没有"订单"这个概念。规则策略算的是指标与目标仓位；RL 策略的推理是纯函数——观测进、目标出（`add_rl_strategy` 以 SB3 `predict` 回调产出 target_ratio，见 modules.md）；LLM 信号策略的一次决策是单次昂贵的推理调用，被"部分成交"这类异步执行细节打断只会让上下文管理失控。订单回执是执行层细节，推给任何一类策略都等于强迫它自带一份执行簿记；"收市 bar 进、意图出"才是三类策略唯一能统一的形态（host.rs 头注释原话见 §3.1）。设计文档 4.4 还给同步签名补了性能注脚：`on_event` 注释原话——"同步调用：故意不用 async，避免每 bar 一次 runtime 切换"。

### 理由二：确定性重演要求订单状态机单点

0.22.0 起内核走事件溯源：append-only JSONL journal + RunManifest + 带状态重演，resume 对账的成立前提是"同一份事件流重放出同一份账"（CHANGELOG 0.22.0 原文：`resume_replay` "重演后与整跑逐字段相等"）。这句话要成立，订单状态转移必须只有**一个**所有者：若状态机分散在各策略里——各记各的挂单、各算各的部分成交——journal 重演只能恢复内核的账，恢复不了策略侧的记忆，对账永远对不齐。修 resume 对账时的实锤恰在这里：CHANGELOG 0.23.0 记录的对账误报修复（重演成交烧结 `add_fill_replay` 扩容订单镜像、未验证挂单集合跳过差集比对、fill 对账窗口起点），三处全是内核侧订单 / 成交状态的准确性问题。状态机收口内核单点后，重演正确性由 §2 已介绍的三层守护兜底：内核单测（含 Hold 双分支用例）、canonical golden 指纹回归（0.26.0）、`crates/axon-worker/tests/kernel_parity.rs` 的统一内核 ↔ legacy `BacktestRunner` 逐字段对拍（无 `#[ignore]`，随全量测试常跑）。

### 理由三：回测 / paper / live 一次编写零差异

三模式共用同一主回路（§2），差异只压在两处：数据泵与 `ExecutionSink`。历史回测由 `build_frames` 把 bar 序列直接灌成 `BarClosed` 事件（`crates/axon-kernel/src/pump.rs`），实时路径走 `KernelPump` 接 WS 行情；执行侧差异按 sink.rs 原话"三档撮合精度的差异全部收敛在实现里，主回路不感知"。对策略这是一个硬承诺：同一个 `StrategyHost`，回测里怎么跑，paper / live 就怎么跑。

反过来想：若策略订阅回执回调，三处必须逐一对齐——回执**时序**（实时回报天然乱序，回测里当帧已知）、**部分成交粒度**（三档撮合精度不同）、**拒绝原因格式**（真实柜台与本地撮合无法同构）。每条都得为三种模式各适配一遍，等于每个策略做三份执行适配；意图式契约下这份适配只存在于 sink，改一处三模式同时生效。

### 理由四：错误面收缩

挂单、撤单、部分成交是策略 bug 的重灾区：强平后忘了撤旧挂单（孤儿挂单）、同一信号重复下单、Hold 语义漂移动了不该动的仓位。执行收口后，这些逻辑只存在一份——在内核与 sink 里——由内核单测与 §2 的三条一致性契约覆盖；策略层没有机会写出第二份状态机与第一份打架。

收缩也有类型层面的证据：策略可表达的行为被收窄为 `OrderIntent` 三种意图的有穷集合（下单 / 撤单 / 调仓目标），没有"直接改仓位""直接改现金"这类后门——§3.2 扫过的 API 面就是证明。写错的空间被架构移除，而不是靠 review 兜住。

### 代价与边界

这个取舍不是免费的：bar 决策仍是主路径，但内核已提供可选的 `on_trade` / `on_quote` / `on_order` / `on_fill` 只读事件回调，默认空实现，重演期不触发；回调返回的意图仍走同一提交与风控口，`SetTarget` 延迟到 bar 末执行。做市追价、盘口特征、成交后反应因此可以在不接管订单状态机的前提下实现。边界是：回调里不能持有/修改订单对象、不能自记第二份 OMS，也不能绕过内核直接改仓；tick/quote 回调只在实时/paper 路径提供，历史回测的逐笔回放不在当前范围。

- **bar 周期 = 决策周期**（本仓库默认形态）时，bar 目标决策的代价约等于零——决策本来就发生在收市 bar 之后；
- **bar 内触发**（tick 级追价、盘口事件驱动）走上述可选回调，但订单与账务仍由内核/sink 单点托管。需要多档历史簿、L3 逐笔撮合或回调内同步 rebalance 的策略，仍超出当前契约。

## "事件驱动"的分层语义

### 说法 ↔ 实现层映射

"事件驱动交易引擎"是仓库多处自我定位的表述。逐字核对后，它与三层实现的关系如下：

| 说法出处 | 内容 | 实现落点 |
|----------|------|----------|
| README / README_CN 引言 | "面向量化交易与强化学习的事件驱动交易引擎"（README 英文版同句："An event-driven trading engine…"） | 架构哲学层：事件、确定性、可重演 |
| docs index（`docs/zh/index.md`） | AXON 品牌定位句："…是面向量化交易与强化学习的事件驱动交易引擎" | 同上（品牌名语义） |
| ADR 0001（`docs/zh/adr/0001-rust-as-core-language.md`） | "AXON 是一个事件驱动的交易引擎，对延迟、吞吐和内存安全有极高要求" | 同上 |
| — | **调度层 ✔** | `EventQueue` 二叉堆按时间戳驱动（攒齐 `GridFrame` 才触发一轮生命周期）+ journal 确定性重演 + resume 对账 |
| — | **撮合层 ✔** | `crates/axon-backtest` 的 `BacktestEngine` 订单事件主循环（`order_submitted` / `order_cancelled` / `order_modified` / `fill`） |
| — | **策略层 = 有意取舍** | bar 级目标决策为主（`on_bar → OrderIntent`），可选 tick/quote/order/fill 只读回调；订单状态机仍由内核托管，理由见 §4 |

这个映射与 README 引言的策略范式说明一致：事件驱动体现在调度层（EventQueue 主回路 + journal 确定性重演）与撮合层（`BacktestEngine` 订单事件）；订单生命周期与账务由内核统一托管，策略侧只接收只读事件视图并返回意图。与 §3 / §4 是同一口径。

### 与自身演进路线的关系

时间线上这也不是"改主意"，而是一以贯之：

- 0.22.0（2026-10-26）引入 `axon-kernel` 时即声明九步 per-bar 编排复刻 `BacktestRunner` 语义（§2 已引原文）——bar 级目标决策从 `BacktestRunner` 时代就是行为基线，`StrategyHost` 契约是既有行为的收口，不是新发明；
- "真·事件引擎"从未废弃：`BacktestEngine` 不但仍在维护，还是 `KernelCore` 的账务本体（§3.2：撮合、现金、持仓、保证金、资金费全部复用它）。两条路径在仓库内并存，0.27.0 还让三个回测入口（`BacktestEngine.run` / `BacktestRunner.run` / `Kernel.run_history`）同一批释放 GIL——它们是同一谱系里并行维护、同受优化的成员，不是新旧替代关系。

结论：README 的"事件驱动"是一句分层成立的话——调度层与撮合层是**事实**，策略层是**取舍承诺**（README 范式说明白纸黑字）。逐层读它，得到的是分层落地，不是路线偏航。
