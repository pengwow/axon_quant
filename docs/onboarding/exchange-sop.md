# 交易所接入 SOP

> 适用范围：向 axon-exchange 接入一个新交易所（现货/USDⓈ-M 合约），参照架构 = Binance 会话装配
> （`crates/axon-exchange/src/session/binance/`，M1~M5 已按此 SOP 落地完毕）。
> 本文是实操手册：每一步给「做什么 + 判据」；踩坑实录见 §8，全部为 testnet 实测所得，不要跳步。
> 实施计划模板：`docs/superpowers/plans/2026-12-02-exchange-integration-implementation.md`（本地文件）。

## 0. 架构心智模型

```
Session（品牌装配，如 BinanceSession）
 ├─ rest.rs        HMAC 签名 / 时钟校准 / 限流归一（全部 REST 出口）
 ├─ config.rs      品牌端点集（现货/合约基址、user-stream WS…）
 ├─ market.rs      行情 WS 监督任务（重连/退避/ping 保活）+ 单连接多路流
 ├─ user.rs        用户事件 WS（listenKey 生命周期维持）
 ├─ user_events.rs 用户事件分类 → 统一 ExchangeEvent
 ├─ book.rs        盘口（独立 WS：增量 diff + REST 快照衔接 + 断链自愈）
 ├─ exec.rs        下单/撤单/批撤/全撤/amend/精确查单（LOT_SIZE 量化在出口）
 ├─ account.rs     资产/持仓/账户信息/income 流水
 ├─ derivatives.rs 杠杆/保证金模式/资金费/OI
 ├─ deri_stream.rs markPrice 推流识别分流（复用行情 WS 连接）
 └─ domain/        ability 四域 trait 落地（brand-neutral 的 ability 面直调会话方法）
```

worker 侧（`crates/axon-worker/`）：`exchange_gateway.rs` 把 async session 包成同步方法；
`live_driver.rs` 是泵线程（tick → 行情/账户/订单/衍生四路消费 → 事件出队）。

三条不变式：
1. **能力披露先行**：一个能力没写进 `CapabilitySet` 之前，worker/前端不能假设它存在。
2. **数值一律 Decimal**，WS/REST 原始载荷在交易所层不换算不聚合，原样透传（解析留给消费方）。
3. **事件通道满即弃**（`try_send`，Full 时 debug 日志丢弃）：时效行情哲学，不背压、不攒队列。

## 1. 领域类型映射（`crates/axon-exchange/src/types.rs` + `ability/types.rs`）

- 盘点新交易所的类型差异，映射到统一领域类型：`Symbol`（BASE/QUOTE 归一）、`Ticker`、
  `DepthSnapshot`、`OrderRef`/`OrderStatus`/`OrderDetail`、`OpenInterest`、`FundingRate`、
  `AccountInfo`（M4 起 Default 可增量填充）、`Balance`/`Position`。
- 统一事件流变体在 `ability/types.rs::ExchangeEvent`（serde tag snake_case）：
  Ticker/Depth/Kline/Trade/Order/Balance + M5 `MarkPrice`/`FundingRate`（预留）。
  ⚠️ `MarkPrice.payload` 是**原样 JSON**（单品种流=对象、全市场流=数组，两形态解析都要兜）。
- 写 roundtrip serde 测试（学 `ability/types.rs` 现有测试，每个变体一条断言）。
- symbol 归一自由函数（Binance 侧 = `binance_stream_symbol`）放在品牌 mod.rs，订阅名/REST 参数统一走它。

**判据**：`cargo test -p axon-exchange --lib` 过；roundtrip 含全部事件变体。

## 2. 端点与配置（`session/<brand>/config.rs`）

- 品牌端点集下沉成一个结构（照 `BinanceEndpoints`）：现货/合约 REST 基址、user-stream WS、
  持仓路径、公开端点清单。**合约域判定只看 `endpoints.futures_rest` 是否配置**，不要散落 is_futures 判断。
- `ExchangeConfig` 不新增品牌字段；环境差异（主网/testnet）由 base URL 表达。
- 全部端点先手工 curl 验通（含代理妆容），再写代码——testnet 与主网行为差异见 §8。

## 3. REST 身份层（`rest.rs`）

- HMAC 签名、时间戳、recvWindow、限流错误归一（`ExchangeError`）。
- **时钟校准**：启动时对服务器时间取一次偏差，后续签名时间戳统一加偏移。
- 公开端点（premiumIndex/openInterest/K线）不签名，与签名路径分开成 `*_get_public` / `signed_get`
  两个方法族。

**判据**：curl 复刻签名请求成功；错误路径（错 key/错时钟）返回结构化 `ExchangeError`。

## 4. 交易执行域（`exec.rs`）

按最小可用序实现：市价单 → 限价单（POST）→ 单撤 → 批撤（分片上限照品牌走）→ 全撤 →
原位改单 amend（期货专属能力，可选披露）→ 精确查单（双键定位：orderId + clientOrderId）。
- LOT_SIZE 量化在**出口**做：下单前把 qty/price 量化到步长（缓存 `lot_steps`）。
- 一切量是 `Decimal`；float 禁止入签名参数。
- 每个方法在 domain/ 对应 trait 落地并写单测（mock HTTP 或纯解析单测）。

**判据**：exec 单测过；testnet 下单/撤单真链路通（对应 E2E 步骤 5~17）。

## 5. 账户域 + 衍生 REST（`account.rs` / `derivatives.rs`）

- 资产快照、持仓（含 side/qty/avgEntry/未实现盈亏）、income 流水。
- M4 `AccountView` 三源合一：REST 直拉 + 用户事件缓存 + 对账（reconcile）——新交易所直接照
  `domain/account.rs` 的形态实现，别只做 REST 单源。
- derivatives REST：杠杆/保证金模式/OI/资金费率。
  ⚠️ **OI 字段实测**：Binance 返回带小数字符串（如 "519233853.0972"），直接 parse u64 静默返 0
  ——一律 Decimal 解析再截断/保留。

**判据**：testnet curl/代码双验；`positions()`/`balances()` 与交易所网页对得上。

## 6. 行情 WS（`market.rs`）+ 盘口（`book.rs`）

- 监督任务四件套：connect → 订阅恢复（断线重连后按 `subscribed_symbols` 重发 SUBSCRIBE）→
  ping/pong 保活 → 退避重连。锁的原则：`MutexGuard` 不得活过 await（监督任务 future 必须 Send）。
- 单连接多路流：`build_streams(symbols, interval, include_deri)` 每品种 depth@100ms + ticker +
  trade + kline（+ markPrice，见 §7）。**Binance 允许同一连接多次 SUBSCRIBE 追加**——订阅即
  追加，不重开连接。
- 盘口走**独立连接**（book.rs）：增量 diff 事件 + REST 快照衔接 + 断链自愈，事件不并入行情流。
  join 后的第一帧校验 U/D 序，乱序即重拉快照。
- 解析器失败策略：无法识别的帧 debug 日志后**忽略**（交易所随时加新消息类型，不能让一行
  新格式打崩读循环）。

**判据**：订阅任一品种后 depth/ticker/trade/kline 四路事件持续流出；断网 30s 自动恢复并重订。

## 7. 衍生推流（`deri_stream.rs`，M5 形态）

- 订阅**单品种流** `<sym>@markPrice@1s`（随品种落在行情 WS 上）。
  ⚠️ **不要用全市场流做主源**：testnet 实测 `!markPrice@arr@1s` 每批 42 条长期不含 BTCUSDT
  （用户订单相关的 `_arr` 流可靠性另说，反正品种定向流 1 条/秒，流量可忽略）。
- 消息**原样透传**为 `ExchangeEvent::MarkPrice { payload, timestamp_ms }`——`r` 字段=实时资金费、
  `T`=下次结算时间，数值解析留给消费方。不产出独立 FundingRate 事件（同源信息，避免双条目）。
- worker 侧 `live_driver.rs`：tick 消费 MarkPrice → `SessionEventState.funding` 最近值缓存
  （仅受管品种）；OI 走 REST 轮询池（5min 粒度，失败保留上一轮）；`deri_view()` 给绑定层出口，
  **独立通道不并入对账快照**。

**判据**：E2E 步骤 26~28（推流计数 / OI>0 / funding 交叉 <1e-9）。

## 8. 用户事件 WS（`user.rs` / `user_events.rs`）

- listenKey 生命周期：connect 时 POST 创建 → 30min 心跳续期（提前 5min）→ 断开时 DELETE。
- 就绪信号用 `watch` channel（`user_stream_ready`），worker 泵等就绪再消费。
- 事件分类：ORDER_TRADE_UPDATE 的状态机映射成 `OrderStatus`（NEW/PARTIALLY_FILLED/FILLED/
  CANCELED/…），ACCOUNT_UPDATE 映射成 `Balance` 事件；解析不了就 debug 忽略不 panic。

**判据**：testnet 真下单后 2s 内事件口出 Order 事件（E2E 步骤 19~20，含 FILLS 汇总口径）。

## 9. 能力披露 + worker 装配 + 绑定层

- `mod.rs`::`STAGE1_CAPABILITIES`（CapabilitySet 九布尔）：user_events / amend / cancel_batch /
  cancel_all / fetch_order / order_book / mark_price_stream / derivatives_data / account_view。
  **做成常量 + 配套披露测试**（能力与实现同 commit，披露测试即文档）。
- `axon-worker/exchange_gateway.rs`：给每个 session 能力包一个同步透传方法
  （`session.blocking_lock()` + `runtime.block_on(...)` + `map_err` 归一 String）。
- `axon-worker/live_driver.rs`：泵线程 tick 逐段推进（行情 poll → 事件消费 → 账户缓存 →
  衍生轮询 → 对账）。borrowing 模式看 `consume_session_events`/`poll_open_interest` 的自由函数拆分。
- `axon-worker/python.rs`：出口三惯例——
  ① Decimal → `.to_string()`（Python 侧 Decimal）；② `kernel_lock` 的 guard **先 let 绑定再用**
  （同语句链式调用 E0716：guard 临时值立即释放，borrow 崩）；③ 每个 py 方法 docstring 写清
  语义（哪些是快照、哪些是最近值缓存、缺品种意味着什么）。

**判据**：`cargo check -p axon-worker --features python` 过（见 §10 门禁第 3 条）。

## 10. 验收：E2E 契约 + 门禁全绿

### E2E（`crates/axon-worker/tests/testnet_smoke.rs`，28 步）

新交易所照抄步骤骨架与判据（参数换成品牌 testnet）：

| 段 | 步骤 | 要点 |
|----|------|------|
| 连通 | 1~4 | REST 连通、premiumIndex 公开位、交易规则（LOT_SIZE）、K线 REST |
| 交易 | 5~18 | 限价挂单（回执 Acknowledged）→ 成交回报（订单事件流渠道）→ 市价持仓 → 批撤精确查单 |
| 账户 | 19~25 | 用户事件、余额事件、账户总览三源一致性 |
| 衍生 | 26~28 | markPrice 推流计数 ≥1、OI>0、funding r/T 交叉 <1e-9 |

**判据硬线**：
- `nextFundingTime`（REST=推流）**整数相等**；rate 绝对差 < 1e-9（失败先怀疑读视图滞后/流种，
  实证修订判据要注释依据，fix/test 分 commit）。
- 查询类步骤（持仓/查单）**必须轮询等待终态**（500ms 间隔 + deadline），不许单次即判——
  testnet 读视图复制滞后于回执是常态（2026-12-02/03 实证）。判据本身永不放松，等待窗口可以放长。

### 门禁（一次不落，直接看 exit code）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --locked -- -D warnings          # 主路径
cargo clippy --workspace --all-targets --features python --locked -- -D warnings   # 绑定层
cargo check -p axon-worker --features python --locked                   # python 真实构建路径
cargo test --workspace --locked
# QuantCell 侧
cd QuantCell/backend && uv sync --frozen --reinstall-package axon-quant
uv run pytest tests/conformance/ -q    # 11 passed 预期
```

commit 铁律（照 AGENTS.md）：中文 message、feat/fix/test 前缀、fix 与 test 分 commit、
精确 `git add <file>` + `--no-verify`（门禁已手动全绿为前提）。

## 11. 踩坑实录（testnet 实测，每逢新交易所再对一遍）

| # | 现象 | 根因 | 处置 |
|---|------|------|------|
| 1 | 持仓/查单读不到刚成交/刚撤的订单 | testnet 读视图复制滞后于回执（10s+） | 轮询等待终态，判据不变 |
| 2 | `!markPrice@arr@1s` 收流正常但无 BTCUSDT | testnet 全市场流覆盖不全 | 单品种流做主源，数组形态解析兜底 |
| 3 | openInterest 恒为 0 | 返回带小数字符串，直接 parse u64 失败 | Decimal 解析 + trunc |
| 4 | maturin 构建挂 E0277（Decimal 不 IntoPyObject） | 绑定层 Decimal 直接 set_item | `.to_string()` 惯例出口 |
| 5 | maturin 构建挂 E0716 | guard 与 borrow 同语句，临时值即释 | guard 先 let 绑定 |
| 6 | clippy「绿」构建却挂 | 管道 `cmd | grep; echo $?` 的 exit 码是 grep 的 | 无管道直验 `cmd > log; echo exit=$?` |
| 7 | 事件通道抽干出「0 条」而实际在推 | 订阅从未发出（空 symbols 分支不发订阅） | 补订阅；E2E 里显式 subscribe 后再加判据 |
| 8 | testnet REST 偶发连续传输失败 | 代理/网络抖动，与代码无关 | 重跑整轮，勿为抖动改判据 |
| 9 | WS 死连接（无 FIN 不报错） | 中间盒静默吞连接 | 已修复（M6）：StallWatch 看门狗——每 30s 发协议层 Ping，对端栈自动回 Pong 刷新入站时钟；90s（3 个 ping 周期）无任何入站帧即判死流，主动断开走既有重连。见 `session/binance/mod.rs` |
| 10 | uv 对 maturin path 依赖不感知 .rs 变化 | 构建缓存 + 无新鲜度比对 | 同步必带 `--reinstall-package axon-quant` |

## 12. 里程碑节奏模板

M1 骨架连通（connect/disconnect/config/capabilities）→ M2 交易链（下单/撤单/批撤/amend/查单 +
E2E 交易段）→ M3 盘口（book 装配 + 一致性判据）→ M4 账户三源合一（账户视图 + E2E 步骤 25）→
M5 衍生数据（markPrice 流 + OI 池 + funding 交叉）。每里程碑：实现 → E2E 步骤 → 门禁 → commit →
.so 同步 + conformance。宁可里程碑小而完整，不要大而未验。
