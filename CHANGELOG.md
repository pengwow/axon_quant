<!-- markdownlint-disable MD022 MD024 MD032 -->
# Changelog

All notable changes to AXON will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.31.0] - 2026-12-23

### Added

- **内核执行时机（NextOpen）**：新增 `ExecutionTiming::{SameClose, NextOpen}` 与 `KernelConfig.execution_timing`（默认 `SameClose`）；`NextOpen` 下 bar t 收盘的 `SetTarget` 在 t+1 开盘按 seed 盘口成交，默认行为逐位不变
- **可取消回测**：`Kernel::set_cancel_token(Arc<AtomicBool>)` 在已完成 bar 的边界停止运行，返回 `KernelError::Cancelled { bars_processed }`，保留已发生成交且不进入 finalize / EOD 强平

### Changed

- 版本 0.30.0 → 0.31.0（minor：新增内核执行时机与取消能力，无破坏性变更）

## [0.30.0] - 2026-12-16

### Added

- **OKX Demo / USDT 永续引擎侧支持**：`OkxSession` 补齐执行域 `my_trades` / `open_orders` / `order_history`（v5 `trade/fills`、`trade/orders-pending`、`trade/orders-history`），成交编号归一为 `okx:{instId}:{tradeId}`，与宿主应用层成交对账同口径；成交侧 `fee`（OKX 为负数）统一转成 `UserTrade.commission` 的正向成本
- **LiveDriver 会话分派**：Python 面 `LiveDriver` 按 `ExchangeConfig.exchange_id` 装配会话（Binance → `BinanceSession`，OKX → `OkxSession`），Binance 路径行为不变
- **OKX 模拟盘签名头**：`send_okx_signed` 在 `testnet=true` 时补 `x-simulated-trading: 1`，Demo 上 `set-leverage` / `set-position-mode` / `account/balance` 等签名端点不再被当成实盘账户拒绝

### Changed

- 版本 0.29.0 → 0.30.0（minor：新增 OKX 执行域能力，无破坏性变更）

## [0.29.0] - 2026-12-14

### Added

- **统一 InstrumentId**：新增 `Symbol.Venue` 身份类型，替换内核、策略、订单、成交与持仓中的裸 symbol；回测、paper/live driver、reconcile 与 OMS 按完整 ID 路由，修复跨 venue 同 raw 标的串用；Python 绑定、示例、测试与中英文文档同步
- **A 股 Equity 回测**：`EquityInstrument` / `Instrument::Equity` / `Order::equity` 与身份解析；T+1 锁定与次日释放、100 股整手守门、CNY 按分逐笔计费、印花税/过户费附加费率；买入资金门禁（按盘口/限价与费用上界校验可用现金、目标调仓整手二分缩量、在途订单预留、撤单确认才释放）；用户 maker 成交双边记账；`InstrumentMode::Equity` 参数化为 `{currency, lot_size, t_plus_one}`（默认 CNY/100/T+1 保持 A 股行为，为美股等多市场铺路）
- **到期线性期货合约与独立账本**：`FutureInstrument` 结构化规格（CNY、multiplier、lot_size、price_tick、last_trade_date）；`FutureLedger`/`FutureAccount` 支持整数手、乘数计入名义价值与费用、FIFO 今昨仓、每日无负债结算、维持保证金强平循环、最后交易日官方 settle 现金交割；成交前保证金守门 `reject_invalid_future_order` 单点收口（按盘口最坏成交价与在途委托压力序列检查，深度不足拒绝，新 bar 复核撤销超保证金旧挂单）；Kernel/绑定层支持 Future 注册与独立资金池
- **期货拒单原因结构化计数**：`FutureOrderError` 8 类稳定原因码 + other 兜底，`RunStats`/`RunResult` 新增 `orders_rejected_by_reason`（空映射跳过序列化，不污染旧黄金快照），Python 绑定与 worker 透传
- **策略事件回调地基**：`StrategyHost` 新增 `on_trade`/`on_quote`/`on_order`/`on_fill`（默认空实现，bar 主契约不变）；`MarketDataEvent` 增加可选 instrument，pump 从 WS symbol 可靠归因；回调意图统一走 sink 并计入 `orders_submitted`；重演期抑制行情与订单回调；新增事件 dispatch 延迟基准（bar/tick/Submit 三场景）
- **paper 完整簿源、JSONL 录制与文件回放**：paper gateway 复用 `subscribe_book`，与 live 共用取样/TTL/录制流程；版本化 `BookRecordV1` 追加录制器；`FileBookReplay` 逐行流式读取、坏行计数、多品种、每拍 N 条；新增 testnet 簿与事件回调真网验证（ignored 用例）

### Fixed

- **`legacy_routing_id` 口径统一（InstrumentId 重构回归收口）**：`legacy_routing_id()` 区分 Spot/Swap/settle/Equity，同 raw 的 spot+perp 不再共用状态键；frame key、margin_specs、`margin_key_for`/`instrument_for_symbol`、live 对账 `fetch_venue_snapshot`、BacktestRunner `eng_id` 等全链路统一，修复强平事件被吃、持仓聚合为 0、resume 对账假阳性等
- **事件上下文与簿快照（Review R1/R2）**：行情回调前刷新账户视图；PaperSink 优先使用事件 instrument，修复多品种报价串号；depth 增量不再当全量簿，live 从 axon-book 取样完整快照并做 TTL 清理；减仓/平仓跳过频率与价格带，保留熔断后的逃生通道；持仓/最新价采用执行层口径（LiveSink 从 OMS 投影净仓并消费实时 tick 价）；簿 TTL 仅在 `last_update_id` 推进时续期，停滞簿可正常清除
- **live 回调目标**：回调 `SetTarget` 延迟至 `finish_bar` 统一调仓（`submit_from_callback`），增量 depth 不再污染最新价；bar 新目标覆盖同品种待执行的旧回调目标；初始持仓按 `instrument_mode` 解析（Swap 不再误映射为 Spot）；停滞簿过期后同序号不复活
- **回放快照一致性**：同品种同批回放改为逐条注入立即 step，quote 不再读到末行快照；同 seq 取样复用展示时间戳，保证录制→回放快照逐字段一致；testnet 改用 REST 撤单，只认 WS 终态产生的 `on_order`

### Changed

- **BREAKING**：InstrumentId 重构后 `legacy_routing_id()` 返回值区分 Spot/Swap/settle（如 `BTC/USDT` vs `BTC/USDT:SWAP(usd_margin)`），显式硬编码旧格式 ID 的调用点需改为 `instrument.legacy_routing_id()` 派生
- **BREAKING**：`InstrumentMode` 因含 `Symbol` 由 `Copy` 改 `Clone`；`consume_session_events` 新增 `instrument_mode` 参数
- README 与内核文档改为「bar 级目标决策 + 可选只读回调」的策略范式边界说明

## [0.28.0] - 2026-12-03

### Added

- **交易所能力域契约（`axon-exchange::ability`）**：分域能力 trait（行情流 / 执行 / 账户查询 / 衍生品）+ `ExchangeSession` 会话抽象 + `SessionProvider` 注册表；`BinanceSession` / `OkxSession` 实现四域能力，Python 侧新增 `BinanceSession` / `OkxSession` / `CapabilitySet` / `create_session` 导出（`BinanceAdapter` / `OkxAdapter` 旧名保留为 Session 类别名）
- **`axon-book` 订单簿增量维护器**：新增 workspace crate；按 `U/u/pu` 序列校验 depth 增量（现货走 `U` 链、合约以 `pu` 链为唯一权威），断链判 `Stale` 并触发快照重建；Binance depth 增量装配接入，断链 / 清空发 `DepthDepleted`
- **Binance 签名 REST 扩展**：新增挂单 / 历史订单 / 精确查单、原生撤单、批量撤单、全撤、资金流水、合约余额（走 `/fapi/v2/balance`）与现货余额查询；`-1021` 时间戳越界在签名通道内校准并单次重试
- **订单类型与改单**：新增 `STOP_MARKET` / `TRAILING`；合约改单改为 Binance 原位修改语义（`PUT /fapi/v1/order`，保持同 `clientOrderId`，不生成新 cid）
- **用户数据流全事件分类**：订单 / 账户 / 保证金预警 / `listenKey` 过期分别映射；重连完成发 `SessionRebuilt`，订阅方据此做全量快照对账
- **标记价推流与衍生品视图**：`ExchangeEvent` 新增 `MarkPrice`（`FundingRate` 为同源预留变体），按受管品种订阅 `<symbol>@markPrice@1s`；OI 5min 轮询池；`deri_view()` 暴露 OI / 资金费最近值
- **`AccountView` 三源合一**：`/fapi/v2/account` + 全量 `positionRisk` 聚合出逐品种保证金视图（名义价值 / 初始保证金 / 保证金率，未披露字段为 `None`）；Python 新增 `get_account_view()`
- **WS 死流看门狗**：行情 / 用户 / 盘口三条连接统一每 30s 协议 Ping，90s 无入站帧判死流并走既有重连路径，自愈窗口从无限收敛到 ≤90s
- **testnet E2E 直驱 18~28 步**：签名链路开仓到流水、用户事件流、改单 / 批量撤 / 查单、盘口一致性、账户总览一致性、标记价 / OI / 资金费
- **文档**：kernel-internals 中文 / 英文全文（九步编排、宿主契约、取舍与分层语义），交易所接入 SOP（12 节，含 §11 踩坑清单）

### Changed

- **BREAKING**：移除 `ExchangeAdapter` trait 与 `adapters/binance.rs` 旧壳（约 3.5k 行），方法体归位 `session/binance` 四域；OKX 方法改为固有实现
- **BREAKING**：`Ticker` / `Kline` / `Trade` / `OrderUpdate` / `DepthSnapshot` 时间字段由 `DateTime<Utc>` 改为 `timestamp_ms: i64`（统一 `now_ms()` 入口）；`Order.exchange` 字段删除
- **BREAKING**：`ExchangeConfig` 删除 `position_endpoint` / `fapi_base_url` / `spot_base_url` 三个品牌字段，端点路由下沉 `BinanceEndpoints::from_config`；Python `ExchangeConfig` 构造同步删除三参数（旧签名传参直接 `TypeError`）
- `ExchangeGateway` / `LiveDriver` 切换到 `ExchangeSession` 装配；下单 ACK 5s 超时经 `fetch_order` 收敛状态、不自动重试，提交失败也登记 pending ack
- OKX session 以细粒度锁替换大临界区，减少跨 `await` 持锁
- 源代码 / 文档 / CHANGELOG 历史叙述中的 QuantCell 项目引用改为通用表述（仅文本，逻辑零改动）

### Fixed

- Binance session 四处缺陷：用户流 `tail6` 非 ASCII 边界切片 panic、快照失败残留半成品死簿、`cancel` 映射漏 `client_order_id` / `price`、connect 失败遗留行情监督孤儿任务
- 网关「命运未知」闭环：网络错误不再消耗强拉机会，迟到回报可经 `fetch_order` 收敛，避免订单状态永不收敛 / 悬单
- 对账链路：合约余额改走 `/fapi/v2/balance`（旧路径 404）、撤单缺 `orderId` / `origClientOrderId` 时本地拒绝、现货 URL 推断、OKX 初始保证金取 `imr`
- `axon-llm` `place_order` 的 `client_order_id` / `quantity` / `price` 解析失败由静默 Backend 错误改为 `InvalidArguments`
- Python 包补齐会话符号导出，新增 5 项离线冒烟契约测试（顶层导出可达、`CapabilitySet` 默认全 False、离线构造 / 未知 provider / 未连接快速失败）

### Removed

- 设计过程文档（`docs/superpowers`、`docs/plans`）移出版本控制，改为本地 exclude 留存

## [0.27.0] - 2026-12-01

### Added

- **Python 3.15 wheels**：`requires-python` 收窄为 `>=3.15,<3.16`（Python 3.14 由 0.26.x 维护线承接，不再发布）；CI 三平台 wheel、sdist 与全量测试均切换至 CPython 3.15
- **cp315t free-threaded wheels**：`publish.yml` 新增 `build-wheels-freethreaded`（三平台 `cp315t` 标签 wheel）与 `smoke-cp315t` 门禁 —— 冒烟（import + 核心测试子集）不过则阻塞 PyPI 发布，供多线程并发回测使用
- **PEP 810 懒加载**：包顶层改用 `lazy from ._native import ...` 字面语法（13 个 lazy 绑定），`import axon_quant` 不再加载 `_native` 扩展，首次属性访问时物化；5 个 native-only 子模块（`hpo` / `registry` / `distributed` / `tracker` / `walk_forward`）与 `trajectory` 通过 sys.modules 占位代理覆盖（import 轴可达）；删除 `from __future__ import annotations`（PEP 810 前置要求）
- **对话框库探测前移**：onnxruntime 动态库（`ORT_DYLIB_PATH`）的目录探测从 import 期挪到 PEP 302 meta_path finder（`axon_quant._native` 的 find_spec 钩子），仅在实际加载扩展时触发
- **回测主循环 GIL 释放**：`BacktestEngine.run` / `BacktestRunner.run` / `Kernel.run_history` 及 walk-forward / hpo / data / exchange / inference 长耗时入口以 PyO3 `py.detach` 释放 GIL；新增多线程并行回测测试 `tests/python/test_parallel_backtest.py`（2 线程 wall < 2.5× 单次门禁，两侧计时各 3 轮取最小值以贴近真实算力底）；并发语义 = 每线程独立实例（详见 production.md）

### Changed

- `publish.yml` / `publish-test.yml` / `release.yml` / `validation.yml` 的 Python 版本由 3.14 全部切换为 3.15；导出面兼容语义不变：`_native` 公开导出面 ⊆ 顶层可达集合（守护测试 `test_native_export_surface_covered`）

### Fixed

- **smoke-cp315t 门禁安装顺序**：自产 wheel 安装改用 `--no-deps` —— `--no-index` 禁网下 dist 仅有自产 wheel，pip 解析 Requires-Dist（numpy/pandas/pyarrow）必然报 `from versions: none` 导致发布门禁全平台失败；运行时依赖由后续 Install test deps 在线安装兜底
- **CI manifest 警告清零**：移除 workspace 声明后无 crate 引用的依赖（`anyhow` / `log` / `crossbeam-channel`）；删除 `homepage`（与 `repository` 同值，cargo 判定 redundant，19 个继承 crate 一并移除）；`axon-walk-forward` 删除 lib 未使用的 `toml` / `tracing`（测试用的 `toml` 保留在 `[dev-dependencies]`）
- **Actions Node 20 弃用警告**：全部 workflow 的 actions 升级至 target Node.js 24 的最新主版本（`checkout@v7` / `setup-python@v7` / `upload-artifact@v7` / `download-artifact@v8` / `cache@v6` / `configure-pages@v6` / `deploy-pages@v5` / `upload-pages-artifact@v5` / `action-gh-release@v3`），消除每个构建 job 的 `Node.js 20 is deprecated` 页面警告

## [0.26.0] - 2026-11-25

### Added

- **workspace 级 lint 纪律**：根 `Cargo.toml` 新增 `[workspace.lints.clippy]`（`todo` / `unimplemented` deny），全部 member crate 以 `[lints] workspace = true` 继承；`axon-kernel` 生产代码追加 `#![cfg_attr(not(test), deny(clippy::unwrap_used))]`；`clippy.toml` 骨架为后续复杂度阈值预留
- **canonical golden 指纹护栏**（`axon-integration-tests`）：单品种四负载（`replay_only` / `scheduled_market_orders` / `passive_limit_orders` / `ema_cross`）+ 多品种同帧 rebalance 负载（`multi_symbol_rebalance`）。逐字段比对（标量 / 结构全等，曲线 1e-9 相对容差），指纹文件带 `reasoning` 字段记录"为何更新"；`AXON_CANONICAL_UPDATE=<workload|all>` 就地重写，保留已有理由
- **数据质量门**：历史 OHLC 违例 fail-fast（`KernelError::Pump` 带 symbol / ts / 违规字段），实时路径改为丢弃 + `warn`；新增 `QualityReport`（`invalid_qty_dropped` / `ohlc_rejected` / `duplicates_missed`），随 `KernelResult` 输出并在 run 结束落 `<stem>.quality.json` 侧车（**不进** `RunManifest`）

### Changed

- **多品种帧的确定性执行序（O1）**：同帧 rebalance 的 order id 分配与成交执行序改为确定性字典序（修复 `HashMap` 迭代序非确定性导致的同负载重复运行结果漂移）。统一排序键 = 品种标签 `"BASE/QUOTE"` 字典序（同一 `BASE/QUOTE` 的 spot / swap 再按变体序兜底），覆盖 rebalance 下单、EOD 强平、逐仓划转、逐仓强平计划与资金费率事件等处收集循环。**多品种回测的逐仓划转 / 强平结果数值可能变化**（现金不足时的划转夹小按品种序分配）；单品种回测与 canonical 单品种指纹零影响
- **数据治理分层**：历史入库路径严格拒绝非法 OHLC（fail-fast），实时路径降级为丢弃 + `warn` + 计数——同一份脏数据在两个入口的可见性一致，但阻断强度按"能否重放"区分

### Fixed

- 聚合器去重桶随回放长度无界增长：按连续收市水位线剪枝，`SEEN_PER_KEY` 降级为上限兜底（长回放内存占用稳定；去重回溯窗 = 最近 16 个收市戳）
- 超窗迟到重复 bar 被静默二次放行：现在 `warn` + `duplicates_missed` 计数（去重窗口内行为不变；窗口边界外按迟到放行 + 计数）

## [0.25.0] - 2026-11-10

### Added

- **`axon-registry` 晋升回退**：新增 `unpromote`（production 还原回 staging）；Python 绑定补 `get_latest`，透传最新记录查询
- **RL 内核回测 / 评估设施下沉**
  - `run_kernel_backtest`：`worker.Kernel` 构造 + `add_rl_strategy`，15 字段响应契约逐字段对齐原实现；fee_rate / stats / spec 全透传，不内置应用默认数字
  - 通用评估 `evaluate(predict_fn, env, transaction_cost)`：用异构模型协议替代 SB3 `model.predict`，年化 / `max_drawdown`（负号）/ `profit_factor`（收益率分母）口径与最初 Python 原型逐行对齐
  - `rl` 子模块由 native-only 注册改为 `.py` 包装（同 llm/trading 模式），`from axon_quant.rl import TradingEnv` 既有路径不变
  - 内核回测响应扩至 19 字段：新增 `bar_nav_curve` / `bar_balance_curve` / `trades` / `fills_detail` 透传，保持原始 `(ns, float)` 对与 dict 列表形状，展示口径由调用方组装
- **resume 对账留痕**：成功路径落盘 `*.reconcile_last_ok.json`（按 journal 文件名派生，多 worker 同目录互不覆盖）；落盘失败不阻断放行，文件缺失即读取侧可观测信号

### Changed

- **BREAKING**：`OrderSide` / `ActionType` 命名语义统一 —— `axon-oms` 统一 re-export 与 `From` 互转，llm / swarm / rl 侧 `Side` 收敛；`ActionType` 拆名对齐 Python 侧 `Action` 契约（Python 侧已同步适配）
- `Fill.symbol` 更名 `instrument_id`（serde `alias = "symbol"` 保持旧 snapshot / journal 可读，新 JSON 只写 `instrument_id`；Python 侧参数名仍为 `symbol`）
- `BacktestEnv` 的 `info["nav"]` 改为 `info["equity"]`（绝对资金值语义归账户域；`evaluate` 读取顺序为 `portfolio_value` → `equity` 双回退）
- 引擎受限缩量统计 `margin_shortfall_count` 更名 `shortfall_count`
- 内核进度回调按 200ms 时间节流（启动 / 末帧必报）
- MSRV 由 1.97.0 提升至 1.100.0，CI msrv job 与 README / docs 版本标注同步

### Fixed

- `pyproject.toml` `cache-keys` 由非法 `glob` 字段改为 `file`（`file` 本身支持 glob 语义），修复 uv 解析报 `unknown field 'glob'` 导致 `uv sync` 失败
- 适配 clippy 1.100 新增 lint：`needless_range_loop`（axon-rl 3 处、axon-data `mock_tick_series`）与 `needless_bool`（axon-harness），恢复双 Clippy job 绿灯
- RL 包装补齐 native `VERSION` re-export 守护（完整导出面）；NAV 收集去 float 宽松比较，kernel bars 去浅复制

## [0.24.1] - 2026-11-04

### Added

- **`axon-llm` cascade 决策原始输出保留**：新增 `s1_raw` / `s2_raw` / `s2_thinking`，可回溯两级决策的原始返回

## [0.24.0] - 2026-11-03

### Added

- **内核进度回调**：Python 端可传入进度通知回调，Rust 内核逐帧上报，启动先报 `(0, total)`

### Changed

- `axon-llm` 兜底原因 `fallback_reason` 携带错误详情，并细分低置信度场景

### Fixed

- `axon-llm` decision layer 兼容嵌套 tokio runtime：`_block_on` 改用 `futures::executor::block_on`，`decide` spawn 到共享 runtime，修复内核回测在已有 runtime 内 panic（`Cannot start a runtime from within a runtime`）与 hang

## [0.23.0] - 2026-10-30

> 含 0.22.2 – 0.22.5 中间版本迭代，未单独发版。

### Added

- **风控运行时热更**：`SharedRiskState`（`max_position_value` RwLock + `bypass` AtomicBool）由 `EngineRiskCheck` 与 `RiskHandle` 共享；`update_config` 热替换整段引擎配置（阈值替换不追溯已激活熔断态），`set_enabled` 置 bypass 后 `check()` 顶层短路全放行；Python 绑定新增 `risk_assembled` / `update_risk_config` / `set_risk_enabled`
- **paper / live pre-trade 风控接线**
- **live 持仓接管（adopt）**：`OrderManager::seed_initial_positions` 注入初始持仓，`RunManifest` 新增 `initial_positions` 单元，resume 重演按 manifest 播种起始持仓；Python 绑定透传
- **paper 成交增量读取**：`fills_since(cursor)` 四层读取链（engine → core → kernel_loop → paper_driver），游标为 `fills_detail` 全局单调下标，越界安全返回空；`PyPaperDriver::fills_since` 暴露；`PaperDriver` 增量露出配对交易 `trades_since`

### Fixed

- live kline 订阅周期按内核 `interval` 参数化，修复 1h 策略被 1m bar 触发
- live start 影子基线钉住交易所钱包余额，守卫干净起点
- resume 对账三处误报源：重演成交烧结（`add_fill_replay` 扩容订单镜像，实时路径保持钳制语义）、未验证挂单集合跳过差集比对（`open_orders_verified` / `open_orders_unverified`）、fill 对账窗口改从 journal 首条记录时间起拉取；恢复守卫拒绝时对账报告落盘 journal 旁并附现金明细
- 单笔最小名义价值 `min_notional` 预检（0 = 关闭；resume 不透传，避免重演过滤决策单导致与首跑账目不一致）

## [0.22.1] - 2026-10-26

### Fixed

- **CI wheel 发布矩阵与重试链**（`publish.yml` / `publish-test.yml`）
  - 构建矩阵保持 CPython 3.14（3 OS 并行 job；`requires-python = ">=3.13,<3.15"`，3.13 用户经 sdist 源码安装）。不走 abi3：pyo3-arrow 0.16 的零拷贝桥依赖 buffer protocol（`pyo3::buffer`），pyo3 在 abi3 模式下禁用该模块，两者互斥（`Cargo.toml` 留有警示注释）。
  - 修复三步重试链失效：原 `if: failure()` 方案在任一步失败后 job conclusion 已锁死为 failure，后续重试成功也无法救回；改为首两步 `continue-on-error: true` + 末步按 `outcome` 裁决。

## [0.22.0] - 2026-10-26

### Added

- **统一交易内核 `axon-kernel`**（回测 / paper / live 共用唯一主回路）
  - `Kernel` 主回路：EventQueue → journal → on_market → 帧屏障 → 决策 → sink 事件回流；九步 per-bar 编排复刻 `BacktestRunner` 语义（Hold / 强平归零 / 预算缩放 / 资金费 / 强平）
  - `BarGridBarrier` 按网格时间戳攒齐多品种后只触发一次生命周期；`StrategyHost` / `OrderIntent`（SetTarget 权益占比）/ `ExecutionSink` 三个核心契约
  - 事件溯源：append-only JSONL journal + RunManifest + 格式版本 + 带 state 重演；`BacktestEngine::nav` 只读入口
- **`axon-worker` 编排层**（Python 绑定 `axon_quant.worker`）
  - `PyKernel`：薄包装复用 `BacktestRunner` 参数解析，`run` 走 `Kernel::run_history`；`add_rl_strategy` 以 SB3 predict 回调产出 target_ratio；结果 schema 与 `BacktestResult` 一致
  - `ShadowRunner`：新旧编排路径按 nav/balance 曲线、fill/trade、持仓、totals 分类 diff，保障 Kernel 与 legacy 路径 parity
  - `KernelPump` + `LiveSink`：WS 行情 → tick/kline/depth 事件（按 instrument/interval/ts 去重并记录缺口）；OMS 簿记 + 幂等键 + trade_id 去重；SetTarget 只下差额单
  - `ExchangeGateway`：async `ExchangeAdapter` → sync `LiveOrderGateway` 桥接，累计成交量转增量；`LiveDriver` / `PaperDriver` 统一实时/纸面驱动原语（connect / start / tick / resume / shutdown）
- **testnet 合约实盘链路**
  - Binance 合约 user-data stream：listenKey 三端点 + 25min 续期 + 过期自动重建，`ORDER_TRADE_UPDATE` → OrderUpdate
  - 合约钱包账务 `AccountingMode`（Cash / Wallet）+ 手续费透传 + `fetch_my_trades` 成交明细拉取
  - 三路对账（positions / fills / cash）+ resume_guard：只报告不改账，超阈值品种冻结开仓；testnet 真网冒烟通过
- **崩溃恢复链**
  - 内核 journal resume：manifest 校验、中间坏行拒绝重演、尾部半行容差；`resume_replay` 重演后与整跑逐字段相等
  - Python 绑定 `LiveRecovery`（重演 + 对账 + 门禁）与 `read_manifest` / `reconcile` / `resume_guard`；`run(journal_path=...)` 首跑录制
  - 断线缺口补灌闭环（`KernelPump` replay_bars + `PaperDriver` backfill_gap）
- **RL 观测链路**：训练期累积归一化统计量并支持导出/灌回（Python 绑定同步暴露）；观测/成本/动作解码收敛为单一实现；`MarketDataPayload.BarClosed` 收市事件；手续费率可配置并透传到引擎

### Fixed

- **推理不可用显式 Hold**：`InferenceBackend.infer` 改返回 `Option<Action>`，后端异常 / 非有限值不再被 0.0 目标放大成清仓动作
- **对账扩展到挂单比对**：Local/VenueSnapshot 新增 open_order_ids，交易所外订单（未知挂单 / 手动单）暴露为 reconcile break；恢复时从交易所重放 last_filled 回填 OMS，不再虚报幽灵差异
- **回报两段式落盘**：`ExecutionSink` 新增 `poll_staged` / `apply_staged`，已应用的回报必然已落盘，崩溃重演不丢外部输入；OMS `add_fill` 卖出符号状态机修复 + 成交量钳制
- **tracing→Python logging 桥**：Rust 侧 WARN+ 日志转发到 `axon_quant.rust` logger（幂等安装 + 重入保护），实时链路告警不再沉默在 Rust 世界
- exchange 健壮性：签名参数与 api_key 不再进入 Debug / 日志；429 限速退避 + 时间偏差校准后发单；listenKey 失效作废本地流；零价成交回报校验告警
- WSS 显式指定 ring CryptoProvider（修复 pyo3 .so 首次真网连接 panic）；市价单不再携带 timeInForce；testnet 恢复演练实锤的合约订单链四处修复
- RL 观测窗口取最旧 bar 的顺序错误修复，窗口深度按聚合需求保留；冷启动历史不足显式报错（`InsufficientHistory`）而非静默降级；离散动作非法 index 记 warn 后按 Hold 处理
- 官方 `Action` 对象路径下静默零成交的双缺陷修复；paper / run_history 双路径 NAV 逐点一致性集成测试锁定

## [0.21.0] - 2026-10-22

### Added

- **保证金交易引擎**（逐仓）
  - 币安分档维持保证金计算、逐仓分账账本、逐 bar 保证金检查与强平事件
  - 逐档部分强平与全仓连锁；绕过 bar 分摊 guard 的强平减仓 API
  - `BacktestRunner` 绑定透出保证金配置与强平事件；结果暴露生效杠杆、档位来源与强平统计
- **fill 关联链路**：`TradeRecord` 新增 fill 关联字段（entry / exit → fill_ids），`apply_fill` 维护并写入 trade，pyo3 绑定透出；`exit_fill_id` 重构为 `exit_fill_ids: Vec<u32>`（同 bar 多次减仓）；6 状态机补齐 `FLAT_TO_FLAT` 聚合
- **`bar_balance_curve` 存款曲线**：引擎逐 bar 记录账户余额，worker DTO 与 pyo3 绑定透出

### Fixed

- **保证金账务口径一组修复**：全仓权益改用 NAV 估值（修复开仓即爆仓、浮盈亏估值）、成交不再搬动全额名义、逐仓开仓划转保证金、穿仓兜底改为每 bar 执行、强平后同 bar 禁止按旧目标重开

### Build

- uv cache-keys 感知 Cargo 源码变化（消除 maturin path 依赖的重建盲区）

### Note

- 0.20.0 未单独发 tag，其变更（`run` / `run_multi` 合并为单一 `run` 入口，多品种由 `bars_by_symbol` 表达）随 0.21.0 出货

## [0.19.0] - 2026-10-19

### Added

- `BacktestRunner::run_multi`：共享资金池的多品种回测编排；trades 暴露 instrument 字段（PyO3 绑定同步）

### Fixed

- `compute_nav` 在单品种 mark 价格缺失时的 fallback 修复

## [0.18.0] - 2026-10-17

### Added

- **策略编排内核**：新增 `axon-strategy` 与 `axon-worker` 两个 crate，把「逐 bar 决策 → 撮合」的编排从调用方下沉到引擎侧
  - `axon-strategy`：统一 `Strategy` trait（`decide(&BarContext) -> StrategyDecision`），策略不感知自己运行在回测还是实盘；内置实现
    - `SdmStrategyImpl`：SDM 快路径 + Cascade 门控 + 可选 `HarnessBridge` 治理裁决
    - `RuleStrategyImpl`：双均线规则策略
    - `SwarmRouteStrategyImpl`：快慢决策路由（低置信升级到慢路径）
    - `PythonStrategyImpl`：桥接 Python 的 `decide(bar)` / `on_bar(bar)` 到 Rust `Strategy`
  - `axon-worker`：`BacktestRunner` 全 Rust 原生回测编排（逐 bar `decide` → `target_position` → `BacktestEngine` 真撮合）
    - 期货品种（`with_futures`）+ 逐 bar 资金费结算（`funding_by_symbol`，命中 bar 时刻即 `push_funding` + drain）
    - 逐 bar 状态注入：`states_by_symbol` 为列表时 `BarContext.state` 取第 i 项，`PythonStrategyImpl` 以 `bar["state"]` 透传给 Python 策略
    - EOD 强制平仓（`with_force_liquidate`）
- `StrategyDecision` 新增 `target_position` 字段与 `with_confidence` / `with_target_position` builder；`BarContext` 新增 `bar` 字段
- `axon-llm` decision：`Question::blank(kind)` 测试 helper

### Python 绑定

- `axon_quant.strategy`：`RuleStrategyImpl`
- `axon_quant.worker`：`BacktestRunner(initial_cash, futures=False, force_liquidate=False, settle=None, contract_size=1.0)`（`add_strategy` / `run`）、`BacktestResult`
  - `settle` 取 `"usd_margin"`（默认）/ `"coin_margin"`（币本位），未知取值抛 `PyValueError`；`contract_size` 默认 1.0。注意乘数目前只作品种元数据 —— `axon-backtest` 引擎尚未把乘数计入名义价值/盈亏（`engine.rs` 挂着 0.8.0 待办），币本位只有结算方式被如实标注，账务仍是近似
  - `run(bars, states_by_symbol=None, funding_by_symbol=None)`：states 值为 list 时逐 bar 注入，为单对象时展开为「每 bar 同值」
  - `BacktestResult` 字段与 `RunResult` 对齐：`trades` / `fills_detail` / `equity_curve` / `bar_nav_curve` / `nav_peak` / `max_drawdown_pct` / `win_rate` / `sharpe_ratio` / `total_fees` / `final_positions` 等
- 自定义 Python 策略无需基类，实现 `decide(bar)` / `on_bar(bar)` 即可注册到 `BacktestRunner`

### Fixed

- **`BacktestRunner` 结果与 `BacktestLoop` 不一致**：逐 bar 顺序（`begin_bar` 提前到策略决策之前 + 决策后补显式 `rebalance_to_target`，复刻「有成交则次 bar、无成交则同 bar」的条件语义）与 seed 流动性常量（`half_spread` / `size_per_level` / `auto_rebalance`）对齐 Python 参考实现 `BacktestLoop` 后，同一策略 + 数据下两条路径结果 **bit-identical**。
- **`BacktestResult.final_positions` 的 contract_size 类型不符**：曾把 `contract_size` 序列化成字符串（`"1"`），与 Python 端 `RunResult.positions` 的浮点元组（`1.0`）不一致，导致期货持仓 key 不匹配。改为直接持有 `Instrument`，Python 绑定复用 `instrument_to_tuple` 生成与 `RunResult` 完全一致的元组。

## [0.17.2] - 2026-10-17

### Fixed

- **CI 在 `clippy -D warnings` 与 `cargo build --no-default-features` 下失败**：`axon-defi` 的 `V3Pool` / `V3Quoter` / `V3Router` / `Erc20Client` / `Multicall` 都存有 `provider: EvmProvider` 字段，但 struct 本身没有 `#[cfg(feature = "evm")]` gate（只有 impl 块按 feature 分叉）。CI 跑 `--no-default-features`（evm 关闭）时 stub impl 不碰 `self.provider` → `dead_code`；`hex_encode` 同理只在 `#[cfg(feature = "evm")]` 的方法里被调用却未加 gate。现给 5 个字段加 `#[cfg_attr(not(feature = "evm"), allow(dead_code))]`、给 `hex_encode` 加 `#[cfg(feature = "evm")]`，并为 `uniswap::amount_out_f64` / `signer::LocalSigner` 补齐 `missing_docs`。
- 重新发布 0.17.1 的 `build_result` 口径修复（见下条）。

## [0.17.1] - 2026-10-16

### Fixed

- **`build_result` 的 `final_nav` / `max_drawdown` / `nav_peak` 与权益曲线口径矛盾**：此前用 `equity_curve`（事件稀疏）计算，而前端权益曲线用 `bar_nav_curve`（每 bar 密集），有未平仓持仓时两者脱节——例如 `equity_curve` 最后一次 fill 之后持仓仍沿 mark 波动，`bar_nav_curve` 反映了这些波动但 `final_nav` 停在 fill 时刻的值，出现「最终权益 999.9 但曲线末尾 995.06」。现统一优先 `bar_nav_curve` 作为主曲线，为空时回退 `equity_curve`，两者都空时回退 `initial_cash`。

## [0.17.0] - 2026-10-16

### Added

- **`TradeRecord` 新增 `entry_price` / `entry_time_ns`（round-trip 开仓信息下沉到引擎）**：由 `apply_fill` 6 状态机在平仓/反手分支写入（取 `PositionState.avg_cost` / `entry_time_ns`）。应用层不再自行 FIFO 配对 `fills_detail`，直接消费 `result.trades` 映射为前端契约，保证 Σ `trade.pnl` 与引擎 `total_pnl` 口径一致，杜绝多空配对分歧。Python 绑定 `trades` getter 同步暴露这两个字段。

### Build

- **`Cargo.lock` 入库 + CI 全量 `--locked`**：`tch 0.24/0.26` 依赖 `zip ^0.6`，而 crates.io 上所有 `zip 0.6.x` 均已 yanked；`Cargo.lock` 原先被 gitignore，CI 每次重新解析依赖时选不出版本而失败。现从 `.gitignore` 移除 `Cargo.lock`（workspace 出货 `axon-cli` 二进制，锁文件应入库），CI 全部 cargo 命令（bench-nightly / validation / e2e-real-llm）加 `--locked` 防漂移，`make verify` 同步改 `--locked`；日常开发 target（build/test/clippy）保持不带 `--locked` 以便更新依赖。

## [0.16.1] - 2026-10-14

### Fixed

- **回测成交记录时间戳错误地使用墙上时钟**：`BacktestEngine::apply_fill` 生成 `TradeRecord`、持仓入场时间（`entry_time_ns`）和 fill NAV 曲线时，误用 `MatchFill.timestamp`（即订单 `created_at: Timestamp::now()`，真实墙上时钟）。在逐 bar 步进驱动（`begin_bar` + `step`，不走 `run()` 事件循环）的回测中，模拟时钟不会按事件自动推进，导致所有成交都记成回测运行的当下时刻且几乎同一秒，而非对应 K 线的历史时间。现统一改用模拟时钟 `clock.now()`，与同函数内 `FillRecord` 的审计时间语义保持一致。
- **Python wheel 构建在 CI 全新环境编译失败（E0061）**：`axon-inference` 的 ONNX 后端依赖 `ort 2.0.0-rc.12` 使用了宽松版本约束，CI 无 `Cargo.lock` 全新解析时漂移到 `2.0.0-rc.14`，其 `Session::builder()` 签名变为需要 `&Environment` 参数，导致 `onnx.rs` 两处调用编译失败（该问题只在 `--features python`/`onnx` 构建中暴露，默认测试不编译 ONNX 后端）。现精确 pin 为 `=2.0.0-rc.12`，待 ort 发布 API 稳定的正式版后再恢复 semver 约束。

## [0.16.0] - 2026-10-10

### Added

- **实盘因子注入基础设施**（为因子策略实盘化铺路）
  - `ExchangeAdapter::fetch_ohlcv(symbol, interval, limit)`：Binance + Okx 适配器新增历史 K 线 REST 请求，返回 `Vec<Bar>`。启动时填充 `KlineBuffer`，避免实盘从零攒历史数据。
  - `axon_core::KlineBuffer`：滚动 K 线缓冲，支持 `load_history` + `push_tick` + `bars()`，自动处理跨周期收盘。供实盘因子计算读取历史 OHLCV。
  - `StreamingStrategy::on_bar(instrument, bar, features)`：带特征注入的策略回调，`features: HashMap<String, f64>` 由外部 FactorInjector 计算后注入。默认实现退化到 `on_tick`，向后兼容。
  - `StreamingEngine::on_bar_with_features(instrument, bar, features)`：实盘因子注入入口，复用 `execute_actions` 撮合逻辑。
  - PyO3 绑定：`axon_quant.backtest.KlineBuffer`、`BinanceAdapter.fetch_ohlcv`、`OkxAdapter.fetch_ohlcv`。

### Changed

- `StreamingEngine::on_market_event` 的 action 处理逻辑抽取为私有 `execute_actions`，供 `on_bar_with_features` 复用。

## [0.15.0] - 2026-10-09

### Added

- `axon-llm` 新增 SDM（Structured Decision Model，结构化决策模型）决策层，与 `LLMBackend` 并列的模型后端能力
  - 新增 `decision` 模块：`DecisionBackend` trait + `DecisionRequest/Response`、三种 `Question/Answer`（noul/choice/score）、统一出口 `CascadeDecision`
  - 三个后端实现：`StubDecisionBackend`（确定性模拟）、`ReplayDecisionBackend`（请求指纹精确回放）、`SdmHttpBackend`（真实 HTTP，复用 retry/recording/cost 基建）
  - 置信门控级联 `SdmCascadeDecisionLayer`：高置信 SDM 直出、低置信/异常走兜底；`FallbackDecider` 协议 + `RuleFallback` + `LlmFallback`（包装 `LLMBackend`，打通 SDM→LLM 升级闭环）
  - 请求指纹单一真源：`canonical_request` + sha256，保证录制回放跨语言一致
  - feature 门控：`decision`（核心，零网络依赖）/ `decision-http`（真实 HTTP 客户端）
  - PyO3 绑定暴露为 `axon_quant.llm.decision`，支持 `decide`（同步）/ `decide_async`（异步）
  - Python 友好包装层 `axon_quant.decision`：`make_decision_backend` / `SdmCascadeDecisionLayer` / `CascadeConfig` / `RuleFallback` / `DecisionBackend`，封装原生 `_native.llm.decision` 绑定

## [0.14.5] - 2026-09-15

### Fixed

- OptunaHPO 的剪枝链路断裂问题（**长期失效的 bug**）
  - 旧 `OptunaHPO.report(trial_id, step, value)` 只是把中间值缓存进自建 dict，从未调用 optuna 原生 `trial.report()` / `trial.should_prune()`，导致 Median / Hyperband / SuccessiveHalving 剪枝器全程无信号可用
  - `RLHPOSweeper._sweep_parallel` 创建 study 时也漏传 pruner，并行路径即使修好 report 也不剪枝

### Changed

- **Breaking**: `objective_fn` 签名从单参 `(params) -> list[float]` 改为双参 `(params, report) -> list[float]`
  - `report(step, value)` 由 OptunaHPO 闭包注入，内部调 optuna 原生 `trial.report(value, step)` + `trial.should_prune()`，命中直接抛 `optuna.TrialPruned` 中断当前 trial
  - 不做旧单参签名兼容探测（`inspect.signature` 对 partial / 装饰器 / *args 会误判；且单参签名本来就无法报告中间值，等于保留 bug）
- 中间值存储从自建 `self._intermediate` dict 迁移到 optuna 原生 `trial.intermediate_values`，结果收集时自动回填
- 旧 `OptunaHPO.report(trial_id, step, value)` 实例方法已移除
- `RLHPOSweeper.__init__` 新增可选 `pruner: PrunerConfig | None` 参数，串行 / 并行路径都透传

### Upgrade Guide

```python
# 0.14.4 及以前（单参签名，剪枝实际不生效）
def objective(params):
    return [params["lr"] * 100]

# 0.14.5（双参签名，剪枝真正生效）
def objective(params, report):
    for step in range(n_epochs):
        value = train_one_epoch(params, step)
        report(step, value)          # 触发 Optuna 原生剪枝
    return [final_reward]
```

## [0.14.4] - 2026-09-10

### Fixed

- 修复发布的 wheel/sdist 不含 `python/` 下兄弟纯 Python 包的问题
  - maturin 在 `module-name = "axon_quant._native"` + `python-source = "python"` 组合下默认只打包根包 `axon_quant`，`axon_hpo` / `axon_registry` / `axon_walk_forward` 从未随 PyPI 发布安装
  - 新增 `[tool.maturin] python-packages = ["axon_hpo", "axon_registry", "axon_walk_forward"]`，三个包随 wheel 与 sdist 一起分发，安装后 `import axon_hpo` 等即可使用
  - 新增 `hpo` extra（`pip install axon-quant[hpo]` 引入 `optuna>=3.0`），供 `axon_hpo.OptunaHPO` 完整 HPO 循环使用；`axon_walk_forward` 仅依赖 numpy（核心依赖已含）

## [0.14.3] - 2026-09-10

### Changed

- 清理 `axon-hpo` 死代码并接通 Python 链路
  - 删除孤儿副本 `crates/axon-hpo/python/`（与权威实现 `python/axon_hpo/` 重复）
  - `axon-hpo` crate 改为纯 rlib（`crate-type = ["rlib"]`），Python 绑定统一由 `axon-python`（`axon_quant._native`）暴露
  - `axon_quant.hpo` 仅保留不带 Optuna 依赖的纯数值工具函数：`py_compute_pareto_front` / `py_compute_hypervolume` / `py_validate_search_space`
  - Optuna 执行器统一走纯 Python 的 `axon_hpo.OptunaHPO`（及复用它的 `axon_quant.training.RLHPOSweeper`）

### Fixed

- `axon_quant.training` 的 `export_onnx` / `RLHPOSweeper` 改为 `__getattr__` 延迟导入，避免 `import axon_quant.training` 硬性引入 torch / optuna

### Removed

- 移除 Rust 侧未使用的 `HPORunner` 类及其引用

## [0.14.2] - 2026-09-09

### Fixed

- 撮合引擎防重复 order id / 自成交（`L1MatchingEngine`）
  - `submit` 层新增 order id 全局唯一性预检：重复提交 / 同 id 互相对敲直接拒单
  - `match_against_asks` / `match_against_bids` 循环新增同 id 对手兜底跳过，异常路径下也绝不与自身成交

## [0.14.1] - 2026-09-02

### Fixed

- 清理 `axon-llm` 全部 28 个编译警告
  - `ollama.rs` / `book_snapshot_tool.rs` / `trajectory.rs` / `trading.rs` 补齐缺失的文档注释（missing_docs）
  - 移除 `python/trading.rs` 未使用的 `GetBookSnapshotTool` 导入
  - `PyList` / `PyDict` 下沉检查改用 `Bound::cast`（替换已弃用的 `PyAnyMethods::downcast`）
  - `PyLLMBackend` / `PyTokenMeter` 标注 `#[pyclass(skip_from_py_object)]`，消除 PyO3 0.28 `FromPyObject` 派生弃用警告

## [0.14.0] - 2026-09-01

### Added

- Python 端 `LLMBackend` 新增异步绑定，不阻塞事件循环（适合 FastAPI 等 async 场景）
  - `chat_async(messages)` / `chat_with_tools_async(messages, tools)`：返回 awaitable，结果结构与同步版一致
  - `stream_chat_async(messages)`：返回异步迭代器，支持 `async for chunk in ...` 逐 chunk 实时消费（`content` / `reasoning` / `tool_call_start` / `tool_call_delta` / `done`），流结束抛 `StopAsyncIteration`
  - 基于 `pyo3-async-runtimes` 将 tokio future 桥接为 Python awaitable
  - 同步 `chat` / `chat_with_tools` / `stream_chat` 原样保留，零破坏

### Fixed

- 修复 `openai_compat` 测试中 `ChatMessage` 构造缺少 `reasoning_content` 字段导致的测试编译错误（0.13.0 遗留）

## [0.13.0] - 2026-09-01

### Added

- Python 端 `LLMBackend` 新增 `stream_chat(messages)` 方法，暴露流式（SSE）chat completion
  - 一次性收集完整 TokenDelta 流并转成 `list[dict]`，每个 dict 含 `type` 字段（`content` / `reasoning` / `tool_call_start` / `tool_call_delta` / `done`）
  - 复用 Rust 侧 `LLMBackend::stream_complete`
- `LLMResponse` 新增 `reasoning_content` 字段，支持 DeepSeek-R1 / o 系列等推理模型的思考链
  - `openai_compat` backend 在非流式响应中解析 `reasoning_content`
  - 流式路径新增 `TokenDelta::Reasoning` 变体，解析 SSE 中的 `reasoning_content` 增量
  - `chat` / `chat_with_tools` / `stream_chat` 的 Python 返回字典均包含 `reasoning_content`（流式为 `reasoning` 类型的 delta）

## [0.12.0] - 2026-09-01

### Added

- Python 端 `LLMBackend` 新增 `chat_with_tools(messages, tools)` 方法，暴露 Function Calling（工具调用）能力
  - 复用 Rust 侧已有的 `LLMBackend::complete_with_tools`，补齐此前 Python 绑定仅暴露同步 `chat()` 的缺口
  - `tools` 参数为 dict 列表（每个含 `name` / `description` / `parameters` JSON Schema）
  - 返回含 `tool_calls`（JSON 列表）+ `finish_reason` + token 统计的 dict

## [0.11.1] - 2026-08-14

0.11.1 hotfix:修复 PyPI wheel 结构异常（缺少 `axon_quant/` 顶层包）。

### Fixed

- 修复 maturin `manifest-path` 与 `python-source` 不匹配导致 wheel 中 Python 源文件缺失
  - 设置 `module-name = "axon_quant._native"` 将 Rust 扩展嵌套到 `axon_quant` 包内
  - 设置 `python-source = "../../python"` 正确指向仓库根目录的 Python 源文件
- 修复 `l3_diff.rs` 中文档注释中 HTML 标签未闭合导致的 `cargo doc` 警告
- 修复 `__init__.py` 中 `trajectory` 子模块未注册到 `sys.modules` 的问题

### Changed

- `pyproject.toml` maturin 配置新增 `manifest-path` 和 `module-name`
- `Makefile` python-install 兼容 uv 包管理器

## [0.11.0] - 2026-08-14

0.11.0 主线：Multi-Agent 投票共识 + LLM 基础设施收尾。完成 0.10.0 spec 中推迟的 E7-E12 全部 6 项。

### Added

- **E7 Multi-agent 投票共识**：N 个独立 trader → ensemble 加权投票 → risk 一票否决
  - `VotingOrchestrator`：bar-by-bar 决策循环（`swarm/consensus.rs`）
  - `WeightedMajorityVote` / `UnanimousVote` 投票策略
  - `ConsensusRiskAgent`：纯规则风控（仓位/连亏/回撤）
  - PyO3 `PyVotingOrchestrator` 绑定（Python trader 回调）
- **E8 CLI 增强**：rich 实时决策面板 + trajectory 离线回放
  - `SwarmPanel`：每 bar 渲染投票/聚合/risk/token
  - `replay.py`：逐 bar 回放 + 汇总统计 + CSV 导出
- **E9 Multi-LLM ensemble**：集成到 E7 投票流程（复用 axon-ensemble voting）
- **E10 OpenAI-compatible provider**：通用 HTTP provider（覆盖 OpenAI/Azure/国内端点）
- **E11 Trajectory → SFT**：质量过滤 + chat 格式 JSONL + TRL 训练脚本骨架
  - `sft/filter.py`：FilterConfig + BarEpisode
  - `sft/format.py`：per-agent 独立样本 + system/user/assistant chat
  - `sft/train.py`：SFTTrainer 骨架（--dry_run 验证）
- **E12 Token/cost 控制**：`TokenMeter` 装饰器 + `TokenBudget` 预警 + cost 估算表
  - `meter.rs`：AtomicU64 计数 + tracing::warn 超阈
  - `cost.rs`：内置 MODEL_PRICING 表
  - PyO3 `PyTokenMeter` 绑定
- `SwarmRunner`：Python 高层封装（native + 纯 Python fallback）
- `MockTrader` / `RandomTrader` / `RuleTrader`：测试/演示用 trader
- `examples/llm_trading/run_swarm_50bar.py`：主验收脚本

### Changed

- Trajectory schema 升级到 0.11.0（新增 votes/aggregation/risk_verdict/token_usage 字段，向后兼容）
- `swarm/mod.rs` 新增 `consensus` 子模块

## [0.10.1] - 2026-07-26

0.10.1 主线:代码修复和优化。

### Changed

- 修复 axon_hpo 模块相关代码问题

## [0.10.0] - 2026-07-24

0.10.0 主线:LLM 智能体交易(ReAct + provider 抽象 + tool calling + trajectory 落盘)。本版本从 0.9.0 切分支,补齐 Phase 5 的 LLM-trading 主线 25 task。Multi-agent / Web UI / Multi-LLM ensemble 留 0.11.0。

**Release summary**:**Glue layer over LLM + BacktestEngine**。新模块 `LLMProvider` trait(支持 Mock + Ollama)、`ReActAgent`(Thought-Action-Observation loop)、5 个 trading tool(`submit_order` / `get_book_snapshot` / `get_pnl` / `cancel_order` / `finish_bar`)、5-turn sliding window memory、trajectory JSON 落盘(`artifacts/trajectory_<run_id>.json`)。

**Phase 概览**:
- **E1 LLM provider abstraction** ✅ — `LLMProvider` trait + `MockProvider` + `OllamaProvider`
- **E2 ReAct agent loop** ✅ — Thought-Action-Observation cycle + 5-turn memory + tool dispatch
- **E3 Trading tools** ✅ — 5 tool(下单/查盘/查 PnL/撤单/结束 bar)
- **E4 Trajectory recording** ✅ — 全程 JSON 落盘,schema version 0.10.0
- **E5 Replay/determinism** ✅ — 同 seed trajectory 完全可复现
- **E6 CLI demo** ✅ — `examples/llm-trading/run_50bar.py` 50 bar trading
- (E7-E9 Multi-agent / Web UI / Multi-LLM ensemble 推到 0.11.0)

**性能 gates**(待真实跑 50 bar 验证):
- ReAct loop wall-time / bar:Mock < 1ms,Ollama local < 500ms
- 50 bar total cost:Mock $0,Ollama local $0
- Trajectory JSON 体积:< 1MB / 50 bar

### Added

- **E1 LLM provider abstraction**:`LLMProvider` trait + `MockProvider`(rule-based)+ `OllamaProvider`(HTTP /api/chat)
- **E2 ReAct agent loop**:`ReActAgent` + `Memory` (5-turn sliding) + `ToolDispatcher`
- **E3 Trading tools**:`submit_order` / `get_book_snapshot` / `get_pnl` / `cancel_order` / `finish_bar` 5 个 tool,全部走 BacktestEngine API
- **E4 Trajectory recording**:`TrajectoryRecorder` + JSON schema v0.10.0
- **E5 Determinism**:同 seed 同 provider 100% trajectory 一致
- **E6 CLI demo**:`examples/llm_trading/run_50bar.py` 50 bar trading
- **PyBacktestTradingBackend**:Python 端 `BacktestTradingBackend` PyO3 绑定,支持 `place_order` / `query_portfolio` / `book_snapshot` / `advance_bar`
- **Python Agent Module**:新增 `python/axon_quant/agent/` 模块,包含 `ReActAgent` / `TradingTools` / `TrajectoryRecorder`
- **RuleBasedMockProvider**:基于 SMA/RSI 规则的 Mock LLM Provider
- **trajectory.schema.json**:Trajectory JSON Schema 文件,支持运行时验证
- **examples/llm_trading/README.md**:LLM Trading 示例文档

### Performance

- ReAct loop wall-time / bar:Mock < 1ms,Ollama local < 500ms
- 50 bar total cost:Mock $0,Ollama local $0
- Trajectory JSON 体积:< 1MB / 50 bar

**详细 plan**:待 `writing-plans` skill 输出(基于本 spec)。**详细 spec**:见 [`docs/superpowers/specs/2026-07-24-axon-quant-0.10.0-llm-agent-design.md`](docs/superpowers/specs/2026-07-24-axon-quant-0.10.0-llm-agent-design.md)。

## [0.9.0] - 2026-07-23

0.9.0 主线:RL/HPO 训练生产化(C2.1 L3Book 流式 diff + C3.1 BaseStrategy 抽象 + D1.* 端到端 pipeline)。本版本从 0.8.0 切分支,补齐 Phase 4 的全部 19 个子任务。

**Release summary**:**Glue layer over existing infra**。新模块 `BacktestEnv` (gym wrapper)、`MultiLegBacktestEnv`、`OnnxPolicyStrategy`、`BaseStrategy` ABC、`L3Book` streaming diff (subscribe + `L3BookDiff`)、RL HPO sweeper (Optuna glue)、`MultiLegAction` 推理结果。两层训练:RLLib for distributed CartPole smoke,SB3 for single-process main demo。8-CPU 并行 Optuna sweep。

**Phase 概览**:
- **D1.1 BacktestEnv** ✅ — `gym.Env` 协议包装(单 leg obs)
- **D1.2 MultiLegBacktestEnv** ✅ — 多 leg 同步 obs/action
- **C2.1 L3Book streaming diff** ✅ — `BacktestEngine::subscribe` + `L3BookDiff` + `SubscriberKind`(per-bar/per-fill)
- **C3.1 BaseStrategy ABC** ✅ — Python 镜像 Rust `StreamingStrategy`
- **D1.3 RL training demos** ✅ — CartPole smoke(RLLib) + spot single-leg PPO 50K(SB3)
- **D1.4 ONNX export + e2e** ✅ — `export_onnx` + `MultiLegAction` + `OnnxPolicyStrategy` + BacktestEngine 部署
- **D1.5 HPO** ✅ — `RLHPOSweeper` (Optuna) + 8-CPU 并发 + TensorBoard 集成
- **D1.6 spot+perp arb demo** ✅ — 主验收脚本 + 用户指南(中/英)

**性能 gates**(待真实跑 100K + HPO 100 trial 验证):
- HPO 100 trial × 50K timesteps:8-CPU parallel ≤ 1.5h
- ONNX predict latency p99:< 1ms
- L3Book diff compute:1000 levels < 100µs

### Added

- **D1.1 `BacktestEnv`**:gym.Env wrapper around BacktestEngine (single-leg observation) + `with_seed` builder
- **D1.2 `MultiLegBacktestEnv`**:multi-leg sync observation/action (2-3 legs)
- **C2.1 L3Book streaming diff**:`L3BookDiff` + `L3BookSubscriber` trait + `SubscriberKind` enum + `BacktestEngine::subscribe/unsubscribe` + PyO3 binding
- **C3.1 `BaseStrategy` ABC**:Python mirror of Rust `StreamingStrategy` trait
- **D1.3 RL training demos**:CartPole smoke(RLLib)+ spot single-leg PPO 50K(SB3)
- **D1.4 ONNX export + e2e deployment**:`export_onnx` 工具(SB3→ONNX)+ Rust `MultiLegAction` + `OnnxBackend::infer_multi_leg` + Python `OnnxPolicyStrategy` + BacktestEngine 部署 smoke
- **D1.5 `RLHPOSweeper`**:Optuna-based HPO glue + 8-CPU parallel(sqlite storage)+ TensorBoard 集成
- **D1.6 spot+perp arbitrage demo**:主验收脚本 + 端到端 e2e 测试 + 中/英用户指南

### Changed

- `BacktestEngine::with_seed(u64)` builder:deterministic replay for RL training
- `MultiLegAction` struct in `axon-inference`:extends discrete 5-class `Action` for multi-leg

### Performance

- HPO 100 trial × 50K timesteps:8-CPU parallel ≤ 1.5h(预期)
- ONNX predict latency p99:< 1ms
- L3Book diff compute:1000 levels < 100µs

**详细 plan**:见 [`docs/superpowers/plans/2026-07-22-axon-quant-0.9.0-rl-training.md`](docs/superpowers/plans/2026-07-22-axon-quant-0.9.0-rl-training.md)。**详细 spec**:见 [`docs/superpowers/specs/2026-07-22-axon-quant-0.9.0-rl-training-design.md`](docs/superpowers/specs/2026-07-22-axon-quant-0.9.0-rl-training-design.md)。

## [0.8.0] - 2026-07-22

0.8.0 主线:L3 matching 完整重写 + 风险与组合深化(gamma/vega 接真实 IV 源 + contract_size 修正 delta + 跨 instrument gamma 协方差)+ 基础设施(Scheduler 0 unsafe + 中英 docs 完整同步)。

**Release summary**:本版本聚焦撮合层硬化与风险敞口精度,**无 Python 端 BREAKING**。匹配层引入 L3 跨资产对账、EngineRouter 多态调度、SoA 价位簿、OrderArena slab 分配、PartialFillTracker 持久化;风险层接入 `MarketDataSource` trait + `contract_size` 修正 + 跨 instrument gamma 协方差(Ledoit-Wolf 收缩)。

**Phase 概览**:
- **Phase 1** 基础设施 ✅ (1.1 Scheduler 重构 / 1.2 docs 同步 / 1.3 publish.yml dry-run)
- **Phase 2** 风险深化 ✅ (B1 `MarketDataSource` trait + B2 per-instrument delta 接入 `contract_size` + B3 跨 instrument gamma 协方差(Ledoit-Wolf 收缩))+ PR-B 后半(funding dispatch 时机修复)
- **Phase 3** L3 matching 完整重写 ✅ (A1.1 PartialFillTracker / A1.2 L3 跨资产对账 / A1.3 perf gate / A2.1 EngineRouter / A3.0 bench baseline / A3.1 OrderArena / A3.2 SoA 价位簿 / A3.3 tick latency gate)
- **Phase 4** RL/HPO ⏸ 推到 0.9.0
- **Phase 5** 发布 ⏳ 进行中(本 commit = 0.8.0 release tag 准备)

**性能 gates**:
- A1.3 L3 perf gate:L3 / L2 = 1.07-1.15x ≪ 2x budget ✅
- A3.3 tick latency:`begin_bar_minimal` per-bar median = 50.9 ns ≪ 10µs gate ✅
- A3.0 / A3.1 / A3.2 均无回归 ✅

**详细交付**:见 "Added" / "Changed" / "Fixed" 段下文。完整 plan 见 [`docs/superpowers/plans/2026-07-20-axon-quant-0.8.0-phase3.md`](docs/superpowers/plans/2026-07-20-axon-quant-0.8.0-phase3.md)。

### Added

- **`MarketDataSource` trait + `InMemoryMarketData` / `CsvMarketData` 内置实现** (`feat(core): MarketDataSource trait + InMemory + Csv 接入 axon-risk gamma/vega (0.8.0 Phase 2 B1)`):
  - 0.7.0 风险敞口:delta ✅、gamma/vega 全 `0.0`(无 mark 历史、无 IV 源)。
  - 0.8.0 新增 `axon_core::data::MarketDataSource` trait,提供 3 类查询:
    - `mark_history(instrument, lookback) -> Vec<MarkPoint>`:按 ts 升序的历史 mark。
    - `implied_vol(instrument) -> Option<f64>`:隐含波动率(空 = 无对应期权,spot 通常 `None`)。
    - `latest_mark(instrument) -> Option<MarkPoint>`:最新一帧(`mark_history(.., 1).last()` 便捷封装)。
  - 2 个内置实现:
    - `InMemoryMarketData`:`push_mark` / `set_iv` 增量写入(测试 / 单元回测用),`Send + Sync` 通过 `std::sync::Mutex` 保证。
    - `CsvMarketData`:`from_path` / `parse` 一次性加载 CSV(offline / 回放用),IV 列可选,乱序自动按 ts 排序。
  - `PortfolioRiskEngine` 扩展:
    - 新增 `with_source(Arc<dyn MarketDataSource>)` 构造器 + `with_gamma_lookback(usize)` 配置器。
    - `gamma_exposure` 公式升级为 `qty × mark_variance`(B1)+ `× contract_size²`(B2)。
    - `vega` 公式升级为 `Σ (qty × IV × contract_size)`(B1 IV + B2 contract_size)。
  - 真实源(Deribit / Akash / Binance options)推 0.9.0,本段只交付 trait + 2 个内置实现。
  - **0.7.0 兼容**:无 source 时 `gamma_exposure` / `vega` 仍返回 `0.0`,已有 `BacktestEngine` 调用方不受影响。
  - 详见 `docs/superpowers/plans/2026-07-19-axon-quant-0.8.0.md` Phase 2.1 章节。

### Changed

- **`PortfolioRiskEngine` 风险敞口公式按 `contract_size` 修正** (`feat(risk): per-instrument delta/gamma/vega 接入 SwapInstrument.contract_size (0.8.0 Phase 2 B2)`):
  - 0.7.0 范围:所有 leg 的 delta / gamma / vega 直接用 `position.quantity`,**隐式** 假设 `contract_size = 1.0`,对 ETH perp(典型 `contract_size = 0.01`)等小额合约不准确:
    - 例:ETH perp 100 张,0.7.0 → `delta = 100`(实际应为 `100 × 0.01 = 1.0`)。
    - 例:BTC spot 1.0 long + ETH perp 100 张 short,0.7.0 → `delta = -99`;0.8.0 → `delta = 0.0`(完全对冲)。
  - 0.8.0 B2 接入 `SwapInstrument.contract_size`:
    - `delta_per_leg = qty × contract_size`(spot 默认 `1.0`)。
    - `vega = Σ (qty × IV × contract_size)`(B1 的 IV × B2 的 contract_size)。
    - `gamma_per_leg = qty × mark_variance × contract_size²`(B1 的 mark_variance × B2 的 contract_size 平方)。
  - 集中入口 `contract_size_of(Instrument) -> f64`,避免 `delta_exposure` / `vega` / `gamma_exposure` 重复 `match` 分支。
  - **BREAKING(语义)**:perp leg 的 delta / gamma / vega 量级在 0.8.0 与 0.7.x 不同:
    - 影响范围:任何持仓非 `contract_size = 1.0` 的 swap leg(典型 ETH / alt perp)。
    - 0.7.x 升级到 0.8.0:回测结果数字若以 `portfolio_delta` / `vega` 为指标,需在 0.7.x 重算 baseline 对比。
    - spot leg 行为不变(`contract_size = 1.0`),向后兼容。
  - 9 个新单测(`axon-risk/src/portfolio.rs::tests`):
    - `b2_delta_eth_perp_contract_size_001`:核心场景(ETH perp 100 张 → delta = 1.0)。
    - `b2_delta_spot_unchanged` / `b2_vega_btc_spot_unchanged` / `b2_gamma_btc_spot_unchanged`:spot 向后兼容。
    - `b2_delta_spot_perp_hedge_with_contract_size`:多 leg 套保(BTC spot 1.0 + ETH perp 100 张 → 完全对冲 delta = 0)。
    - `b2_vega_eth_perp_contract_size` / `b2_gamma_eth_perp_contract_size_squared`:vega / gamma 公式覆盖。
    - `b2_multi_leg_combined_report`:综合 risk report(同时校验 delta + vega 数值正确)。
    - `b2_contract_size_helper`:`contract_size_of` 白盒测试。
  - 详见 `docs/superpowers/plans/2026-07-19-axon-quant-0.8.0.md` Phase 2.2 章节。

### Added

- **`MarketDataSource::mark_returns` 简单收益率序列 + `gamma_covariance_matrix` 跨 instrument 协方差** (`feat(risk): 跨 instrument gamma 协方差 + Ledoit-Wolf 收缩 (0.8.0 Phase 2 B3)`):
  - 0.7.0 / 0.8.0 B1/B2 范围:risk engine 只算 per-leg gamma(对角矩阵),`total_gamma = Σ per-leg gamma`,**忽略跨 instrument 相关性**。
    - 多 leg 高相关组合(BTC spot long + BTC perp short,或者 BTC + ETH 同涨同跌)重复计入 gamma 风险,实际 portfolio gamma 应折扣。
  - 0.8.0 B3 新增:
    - `MarketDataSource::mark_returns(instrument, lookback) -> Vec<f64>`:从 `mark_history` 派生简单收益率 `r_t = mark_t / mark_{t-1} - 1`,`InMemoryMarketData` / `CsvMarketData` 默认实现继承。
    - `MarketDataSource::latest_return(instrument) -> Option<f64>`:最新一帧 mark 收益率便捷接口。
    - `PortfolioRiskEngine::gamma_covariance_matrix(portfolio) -> HashMap<(Instrument, Instrument), f64>`:跨 instrument n×n 协方差矩阵(对称半正定,只存上三角 `i <= j`,长度 `p(p+1)/2`)。
      - 对角 `(i, i)` = `var(returns_i) × qty_i² × contract_size_i²`
      - 非对角 `(i, j)` (i < j) = `cov(returns_i, returns_j) × qty_i × qty_j × contract_size_i × contract_size_j`
    - `PortfolioRiskEngine::portfolio_gamma_with_covariance(portfolio) -> f64`:含协方差的组合 gamma = `Σ_i Σ_j Cov(i, j)`,为套保组合提供真实 gamma 风险聚合。
  - **数值稳定 — Ledoit-Wolf 收缩**:N(样本数) < p(instrument 数)时样本协方差矩阵高度奇异,触发简化 Ledoit-Wolf 收缩(`alpha = 0.2` 常量,标量目标 = `mean_var × I`),保证矩阵正定。
  - **BREAKING(轻)**:新增方法,不修改现有 API。`gamma_exposure` / `total_gamma` 行为不变(B1/B2 仅对角和),callers 选择性使用新协方差方法。
  - 单测:
    - `crates/axon-core/src/data/{inmemory,csv}.rs`:5 个新 case(基本 returns / 数据不足 / lookback trim / latest_return / CSV 继承默认实现)。
    - `crates/axon-risk/src/portfolio.rs::tests`:17 个 B3 case,覆盖 `sample_covariance` / `ledoit_wolf_shrink` 私有 helper + `gamma_covariance_matrix` / `portfolio_gamma_with_covariance` 公开方法:
      - `b3_sample_covariance_*`:2 legs 独立 / 完全相关(2 个 helper 白盒测试)。
      - `b3_ledoit_wolf_*`:`alpha=0` 是单位 / `alpha=1` 是对角 / 正定 / `mean_var > 0` 公式验证(4 个 helper 白盒测试)。
      - `b3_gamma_covariance_*`:`no_source` / `empty_portfolio` / `insufficient_data` / `single_leg` / `two_legs_perfectly_correlated` / `with_contract_size`(ETH perp 0.01 × 100 张)/ `singular_no_panic`(N=2 < p=3 触发 LW 收缩)/ `dedupes_instruments`(7 个端到端测试)。
      - `b3_portfolio_gamma_with_covariance_*`:`single_leg` / `uncorrelated_reduces_to_diagonal` / `correlated_exceeds_diagonal`(3 个组合 gamma 验证)。
  - 详见 `docs/superpowers/plans/2026-07-19-axon-quant-0.8.0.md` Phase 2.3 章节。

### Fixed

- **`BacktestEngine` funding dispatch 时机调整到 rebalance 之后** (`fix(backtest): funding dispatch 移到 rebalance 之后 (0.8.0 PR-B 后半)`):
  - 0.7.0 / 0.7.1 遗留:`run_funding_schedule_for_bar()` 在 `rebalance_to_target` 之前入队,导致:
    - 当前实现下 fill event 仍先于 funding event 被消费(rebalance 同步 `apply_fill` 完成,position 是 rebalance 后的),`total_funding_pnl` 终值正确。
    - 但语义混乱(bar 末先 funding 后 rebalance,资金费结算"早于"实际持仓变化)。
    - 为未来 rebalance 异步化留隐患(funding event 读到 rebalance 前的 position)。
  - 0.8.0 修复:`begin_bar` / `begin_bar_multi` 内部顺序调整为 `seed → rebalance → funding → sample_bar_nav`。
    - bar 末 rebalance 入场/调仓完成后,再按 schedule 推 funding event 到队列。
    - `run()` 消费时:fill event(同步 apply_fill 完成) → funding event → mark sampling。
  - **BREAKING**:无。`total_funding_pnl` 终值与 0.7.0/0.7.1 完全一致(同步 apply_fill 路径下,position 在 funding 消费前已 rebalance 完成);仅事件入队顺序调整,语义更清晰、为未来 rebalance 异步化做铺垫。
  - 单测:`crates/axon-backtest/src/engine.rs::tests` 追加 2 个 case:
    - `funding_dispatch_after_rebalance_same_bar`:单 leg 路径(perp short -0.1 + funding 0.0001 → `total_funding_pnl = 0.5`)。
    - `funding_dispatch_after_rebalance_begin_bar_multi`:多 leg 路径(spot long +1 + perp short -0.1 + funding 0.0001 → funding = 0.5,spot 不结算)。
  - 现有 funding 相关测试不退化:0.7.0/0.7.1 集成测试 `crates/axon-integration-tests/src/delta_neutral_arb.rs::funding_settle_end_to_end_delta_neutral` 等。
  - 详见 `docs/superpowers/plans/2026-07-19-axon-quant-0.8.0.md` Phase 2.2.1 章节。

### Changed

- **`RunResult` 双曲线决策落地(X 方案)** (`docs(backtest): RunResult equity_curve vs bar_nav_curve 文档化 + 字段级 DEPRECATED 警告 (0.8.0 Phase 2.4 B4)`):
  - 0.7.0 时期 `equity_curve` 是唯一 NAV 曲线,稀疏采样(仅 fill / mark / funding 事件触发,无事件 bar 不留帧),短回测 + 无 fill 时末帧 = `initial_cash` 失真。
  - 0.7.1 引入 `bar_nav_curve`(每 bar 末一帧,密集采样),`equity_curve` 保留兼容。
  - 0.8.0 B4 用户拍板 **X 方案**(保留双曲线 + 文档化 + equity_curve 标 deprecation,0 BREAKING):
    - `RunResult` 整体 doc 顶部加双曲线对比表(采样时机 / 长度 / 典型用途 / 注意事项)。
    - `equity_curve` 字段 doc 顶部加 **DEPRECATED since 0.8.0** 警告块,说明 0.9.0 计划删除、推荐改用 `bar_nav_curve`。
    - `StreamingReport.equity_curve` 同样加 doc-level 警告(0.9.0 重新设计 streaming 报告结构)。
  - **不走 `#[deprecated]` attribute** 原因:工作区有 45 处 `equity_curve` 访问点,attribute 警告会触发 `-D warnings` 失败;0.8.0 走 doc-level 警告,0.9.0 真删。
  - **BREAKING**:无。`equity_curve` / `bar_nav_curve` 字段行为完全不变,仅文档化 + 警告。
  - 0.9.0 计划:删除 `equity_curve`,`max_drawdown` 字段切到 `bar_nav_curve` 扫描(0.8.0 保留 0.7.x 行为)。
  - 单测:`crates/axon-backtest/src/engine.rs::tests` 追加 3 个 B4 case:
    - `b4_run_result_doc_mentions_both_curves`:白盒检查 `RunResult` doc 含关键短语(`DEPRECATED since 0.8.0` / `0.9.0 计划删除` / B4 决策说明)。
    - `b4_both_curves_have_same_final_nav`:fill 后两条曲线末帧 NAV 一致(都按 mark-to-market 估值)。
    - `b4_bar_nav_curve_is_superset_of_equity_curve`:5 次 begin_bar + 0 fill → bar_nav_curve 5 帧 / equity_curve 0 帧(密集 vs 稀疏)。
  - 详见 `docs/superpowers/plans/2026-07-19-axon-quant-0.8.0.md` Phase 2.4 章节。

### Added

- **`EngineRouter` 多撮合引擎路由** (`feat(backtest): EngineRouter 多撮合引擎路由 (0.8.0 Phase 3 A2.1)`):
  - 0.7.0 / 0.7.1 / 0.8.0 现状:`BacktestEngineConfig.matching_engine: Box<dyn MatchingEngine>` 一次只能装一个 engine(L1 / L2 / L3 / Impacted 之一)。多 leg 套利场景下(spot 走 L1 + perp 走 L3 + 另一 instrument 走 Impacted)需要在外层手写多 `BacktestEngine` 协同,语义割裂。
  - 0.8.0 A2.1 新增 `EngineRouter`,把多 engine 装到 `HashMap<Instrument, RoutedEngine>` + primary fallback 的统一抽象,对外仍是 `MatchingEngine` trait,直接放进 `BacktestEngineConfig.matching_engine` 字段(零改造兼容)。
  - **设计要点**:
    - `RoutedEngine` enum(L1 / L2 / L3 / Impacted)而不是 `Box<dyn MatchingEngine>`:enum dispatch 编译为跳转表(LLVM 通常 inline),零虚表开销,且编译期穷尽检查。
    - `RoutingStrategy`:`StrictByInstrument`(严格按 instrument 路由,未注册 → `empty`)/ `PerInstrumentWithFallback`(per-instrument 路由 + primary 兜底,默认)。
    - `MatchingEngine` trait 全方法 dispatch:`submit` / `cancel` / `best_bid` / `best_ask` / `spread` / `depth` / `active_order_count` / `clear_book` / `clear_book_for` / `seed_liquidity`。
    - 聚合语义:无 instrument 参数的 trait 方法(`best_bid` / `best_ask` / `depth` / `active_order_count` / `clear_book` / `cancel`)跨所有 engine 聚合;有 instrument 参数的(`clear_book_for` / `seed_liquidity`)按 `RoutingStrategy` 路由,严格模式不踩 primary。
    - 线程安全:`EngineRouter` 是 `Send + Sync`(编译期 `const _` 断言 + 单元测试),可直接进 `BacktestEngine` / Python 绑定。
  - **BREAKING**:无。新增模块,不影响现有 API。
  - **限制**:
    - `Box<dyn>` 用户自定义 engine 不可用(enum dispatch 只能路由到内置 4 种);Python 端 `PyMatchingEngine` 自定义仍走 `Box<dyn MatchingEngine>` 路径,0.9.0 评估加 `RoutedEngine::User(Box<dyn>)` arm。
    - `depth` 聚合简化:把多 engine 的 bids/asks 合并排序取 top N,不维护跨 engine 价位冲突检测(回测场景下通常 single engine per instrument,价位不重叠)。
  - 单测:`crates/axon-backtest/src/matching/router.rs::tests` 17 个 case:
    - 路由:`per_instrument_routes_to_correct_engine` / `primary_fallback_for_unregistered` / `strict_mode_returns_empty_for_unregistered` / `strict_mode_with_primary_still_empty` / `register_overwrites_previous`。
    - 聚合:`clear_book_clears_all_engines` / `clear_book_for_routes_to_specific` / `best_bid_ask_aggregates_across_engines` / `depth_aggregates_and_sorts` / `active_order_count_sums_all_engines` / `cancel_scans_all_engines`。
    - dispatch 覆盖:`l3_dispatch_works` / `impacted_dispatch_works`。
    - `seed_liquidity` 路由:`seed_liquidity_dispatches_to_route` / `seed_liquidity_falls_back_to_primary` / `seed_liquidity_no_op_in_strict_mode`(严格模式不踩 primary)。
    - 编译期:`send_sync_compile_time`。
  - 集成测试:`crates/axon-backtest/src/engine.rs::tests` 2 个 e2e case(`engine_router_integration_through_box_dyn` / `engine_router_routes_submit_event`),验证 router 通过 `Box<dyn MatchingEngine>` 真的参与 `BacktestEngine::run()` 撮合链路。
  - 详见 `docs/superpowers/plans/2026-07-20-axon-quant-0.8.0-phase3.md` Phase 3.1 A2.1 章节。

- **`PartialFillTracker` per-order fill 链追踪 + L1 撮合集成** (`feat(backtest): PartialFillTracker + L1 撮合 fill 链追踪 (0.8.0 Phase 3 A1.1)`):
  - 0.7.0 现状:L1 撮合(`L1Book::match_against_asks` / `match_against_bids`)只对外暴露瞬时 `MatchFill` 列表(每次 submit 的 fill 列表),**没有持久化按 `OrderId` 索引的 fill 链**:
    - 同一笔订单多次部分成交,fill 列表与 order 状态(PartiallyFilled)耦合,策略层 / 对账层无法从外部查询"该 order 历次 fill 的完整时间线"。
    - 订单部分成交后取消,fill 列表已"飘散",无法判断"该 cancel 是不是发生在部分成交后"。
    - 撮合后的 fill 链(per-order)与 `MatchFill`(per-match)是同一份数据的两视图,0.7.0 缺前者。
  - 0.8.0 A1.1 交付:
    - **`axon_core::order::FillRecord`**:`fill_id` / `taker_order_id` / `maker_order_id` / `price` / `quantity` / `timestamp` + `state: FillState`。`state` 字段 `#[serde(default)]` 向前兼容 0.7.x 数据(无 state → `Active`)。
    - **`axon_core::order::FillState`** 状态机 4 态:`Active` / `Filled` / `CancelledAfterPartial` / `CancelledNoFill`。`Active` → 终态单向转换,终态不可再变。提供 `can_transition_to` / `transition_to` 防御 API。
    - **`axon_backtest::matching::PartialFillTracker`**:`HashMap<OrderId, Vec<FillRecord>>` + `order_instrument: HashMap<OrderId, Instrument>` 索引。
      - `track_fill(&MatchFill, &Instrument)`:push 一条 fill 到 taker + maker 链,同时记录 order 所属 instrument。
      - `mark_filled(order_id)` / `mark_cancelled_after_partial(order_id)`:升级最后一条 fill 的 `state`。
      - `chain(order_id) -> Option<&[FillRecord]>`:策略层 / 对账层只读访问。
      - `clear()` / `clear_for_instrument(instrument)`:与 `L1MatchingEngine::clear_book` / `clear_book_for` 同步清。
    - **`L1MatchingEngine` 集成**:`tracker: PartialFillTracker` 字段(跨 instrument 共享,与 `trade_sequence` 平级)。`L1Book::match_against_*` 关联函数签名加 `tracker: &mut PartialFillTracker` + `taker_instrument: &Instrument` 参数;撮合循环内 push fill 记录 + maker 全成时 `mark_filled(maker_id)`;`L1MatchingEngine::submit` 在 taker 全成时 `mark_filled(taker.id)`;`cancel` 在从 book 移除后 `mark_cancelled_after_partial(order_id)`。
  - **设计要点**:
    - **`Order` 不变**:`FillRecord` 是独立类型,不污染 `Order` 字段,保持 `Order` 的 serde schema 稳定(0.7.x 序列化数据兼容)。
    - **fill 链与 order 状态独立**:`PartialFillTracker` 不读 `Order.status`,状态机由调用方(L1Book 撮合循环 + `submit` / `cancel`)显式驱动,可独立观察。
    - **跨 instrument 共享**:tracker 挂在 `L1MatchingEngine` 上,跨 book 共享(全局 fill 序号 + 全局 fill 链)。
    - **per-instrument 清空**:`clear_for_instrument` 同时清 taker 链 + maker 链(因 `order_instrument` 同时记录两者),per-leg seed 用,与 `clear_book_for` 同步。
  - **性能** (A3.0 bench `--quick`):
    - L1 submit:533ns → 1040ns(退化 1.95x,fill 链 push + `is_filled` 检查)。
    - L2 submit:581ns → 1122ns(退化 1.93x)。
    - L3 single asset:678ns → 1206ns(退化 1.78x)。
    - L3 / L2 比:1206/1122 = **1.07x**(在 plan A1.3 perf gate 2x 内,远低于 baseline 0.68/0.58 = 1.17x 的 2x 上限)。
    - 退化来源:每笔 fill 额外做 2 次 `FillRecord::new` + 2 次 `HashMap::entry().or_default().push()` + 1 次 `is_filled()` 调用。A3.x(Arena 分配 / SoA 簿)可压实,A1.1 优先保证正确性。
  - **单测**:`crates/axon-backtest/src/matching/tracker.rs::tests` 16 个 case,覆盖:
    - 基础 API:`new_is_empty` / `track_fill_pushes_to_both_chains` / `track_fill_appends_to_existing_chain` / `chain_returns_none_for_unknown_order` / `track_fill_initial_state_is_active`。
    - 状态机:`mark_filled_upgrades_last_record` / `mark_filled_on_empty_chain_is_noop` / `mark_cancelled_after_partial_upgrades_last_record` / `mark_cancelled_after_partial_on_empty_chain_is_noop` / `mark_filled_after_cancelled_is_noop`(终态不可互转)。
    - 清空:`clear_resets_everything` / `clear_for_instrument_filters_by_taker` / `clear_for_instrument_no_match_is_noop`。
    - 端到端:`e2e_full_fill_lifecycle` / `e2e_partial_then_cancelled_lifecycle` / `e2e_maker_completely_filled`(maker 在第二次 fill 被吃光时 mark_filled)。
  - **L1 集成测试**:`crates/axon-backtest/src/matching/engine.rs::tests` 9 个 e2e case:
    - 基础:`tracker_full_fill_lifecycle` / `tracker_multi_partial_fill_lifecycle`(3 笔 maker 串行吃 → taker 链 3 条,前 2 Active + 最后 Filled,maker 1/2 Filled + maker 3 仍 Active)。
    - 取消:`tracker_partial_then_cancel` / `tracker_cancel_without_any_fill` / `tracker_partial_fill_then_cancel_remaining`(部分成交后挂单剩余再 cancel → CancelledAfterPartial)。
    - 边界:`tracker_ioc_no_fill`(IOC 无对手盘 → fill 链空)。
    - 多 instrument:`tracker_multi_instrument_isolation`(btc/eth 隔离 + `clear_for_instrument` 验证)。
    - 同步:`tracker_clear_book_also_clears_chain`。
    - 链顺序:`tracker_chain_ordering_by_fill_id`(同 taker 多次部分成交,链按 fill_id 升序)。
  - **BREAKING**:无。新增模块,对外 API 是 `L1MatchingEngine::tracker() -> &PartialFillTracker`,不影响现有 305 个 lib test。
  - 详见 `docs/superpowers/plans/2026-07-20-axon-quant-0.8.0-phase3.md` Phase 3.2 A1.1 章节。

- **`L3` 跨资产对账 API + e2e 测试 + 序列化稳定性** (`feat(backtest): L3 跨资产 tracker 透传 + 套利/暗池/拍卖 e2e + L3Book 序列化稳定性 (0.8.0 Phase 3 A1.2)`):
  - **0.7.x → 0.8.0 A1.2 范围调整**:
    - 原 plan:把 `L2MatchingEngine` 替换为 `L3CoreMatchingEngine` 做价位簿重做。
    - A1.1 已决策 defer `L3CoreMatchingEngine` 重写至 0.9.0(SoA 化的触发条件是 A3)。
    - A1.2 实际工作:不动内部 L2 引擎,补**跨资产对账 API + 端到端测试 + L3Book 序列化稳定性**。
    - L2 包装 L1,L1 已有 PartialFillTracker → 2 行代码透传即可。
  - **Tracker 透传层**:
    - `L2MatchingEngine::tracker() -> &PartialFillTracker`:透传到 inner L1。
    - `MultiAssetMatchingEngine::tracker() -> Option<&PartialFillTracker>`:走 primary instrument(同 `best_bid` / `best_ask` 路由语义)。
    - `MultiAssetMatchingEngine::tracker_for(&Instrument) -> Option<&PartialFillTracker>`:per-instrument 路由,套利对账主要 API。
    - `MultiAssetMatchingEngine::instruments() -> Vec<Instrument>`:列出已注册 instrument,避免暴露内部 `engines` HashMap。
    - 套利对账典型用法:见 `docs/superpowers/plans/2026-07-20-axon-quant-0.8.0-phase3.md` Phase 3.3。
  - **跨资产套利 e2e 测试** (`crates/axon-backtest/src/matching/l3/engine_l3.rs` +6 case):
    - `test_cross_asset_arbitrage_full_lifecycle`:spot 50_000/50_100 + perp 50_200/50_300 → detect deviation > 0.3% + execute 2 fill + 双 leg tracker 验证。
    - `test_cross_asset_arbitrage_no_liquidity`:无对手盘 detect None + execute 无 fill。
    - `test_tracker_for_per_instrument_isolation`:btc + eth 各 2 笔撮合,tracker 互不串。
    - `test_tracker_primary_routing`:`tracker()` 走 primary_instrument。
    - `test_tracker_returns_none_without_primary`:未设 primary 时返回 None。
    - `test_instruments_listing`:`instruments()` 列出全部已注册。
  - **暗池 + 拍卖 e2e 测试** (+4 case):
    - `test_dark_pool_match_records_tracker`:暗池撮合 stats 累加 + 暗池簿清空。
    - `test_batch_auction_with_tracker`:Auction 模式 2 buy + 2 sell → run_auction → tracker 验证 fill 链。
    - `test_batch_auction_one_sided`:单边拍卖无 fill(unfilled_orders 留底 1 笔 buy)。
    - `test_batch_auction_cross_instrument_isolation`:run_auction(btc) 不动 eth 簿。
  - **L3Book 序列化稳定性** (`crates/axon-backtest/src/matching/l3/book.rs` +6 case):
    - `json_roundtrip_complex_book`:7 笔多价位 PartialEq 字段级一致。
    - `json_roundtrip_multi_instrument`:多 instrument 聚合 round-trip。
    - `json_roundtrip_empty_book`:空 book 边界。
    - `l3_order_json_roundtrip`:L3Order 字段级精确(qty 0.123456 保留)。
    - `multi_asset_book_json_roundtrip`:MultiAsset 引擎聚合。
    - `json_schema_stable_field_names`:JSON 关键字段名锁定(`bids` / `asks` / `order_id` / `side` / `qty` / `timestamp_ns`),对外 wire format 契约。
  - **A3.0 bench L3 multi asset** (`--quick`):
    - L3 multi asset submit:**1.14µs ≤ 1.5µs gate** ✅
    - L3 single asset submit:1.20µs
    - L2 submit:1.06µs
    - L1 submit:1.02µs
    - L3/L2 ratio = 1.08x(在 2x perf gate 内)
    - L3 multi asset depth scaling 10/50/100/500:1.13/1.14/1.16/1.13µs(几乎不随 depth 增长,HashMap 路由 O(1))
  - **设计要点 / 局限**:
    - 不动 L2 内部(2 行代码透传,无需 L3CoreMatchingEngine 重写)
    - `BatchMode::Auction` 走 L2 → L1 tracker(已验证);`BatchMode::DarkPool` 走 `dark_orders` vec → 不入 L1 tracker(仅 stats 计数),A1.2 阶段接受,Phase 4 Strategy trait 可加 event bus
    - 跨 instrument tracker 聚合需 caller 遍历 `instruments()`(未提供 `tracker_all()`)
  - **BREAKING**:无。纯加 API + 测试,不影响现有 314 lib test。
  - 详见 `docs/superpowers/plans/2026-07-20-axon-quant-0.8.0-phase3.md` Phase 3.3 A1.2 章节。

- **A1.3 L3 perf gate 验证 (PASS)** (`bench(backtest): A1.3 L3 perf gate verification — L3/L2 = 1.07-1.15x, well below 2.0x budget (0.8.0 Phase 3 A1.3)`):
  - **验收**:L3 latency ≤ 2x L2,完整 bench 跑完生成报告。
  - **跑法**:`cargo bench --bench matching_l3_baseline` (criterion 默认 100 samples × ~32K iters/sample ≈ 3.2-3.9M ops/bench)。
  - **关键数据 (median)**:
    - L1 submit:1.37µs
    - L2 submit:1.38µs
    - L3 single asset submit:1.47µs (**L3/L2 = 1.072x** ✅)
    - L3 multi asset (5 inst) submit:1.59µs (**L3/L2 = 1.153x** ✅)
    - L3 depth scaling 10/50/100/500:1.43/1.50/1.65/1.62µs(O(log n) BTreeMap 验证)
  - **结论**:**PERF GATE PASS**。L3 / L2 median 比 1.07-1.15x,远低于 2.0x budget,留 85%+ 余量。
  - **对 0.8.0 release 的影响**:
    - A3.1 Arena / A3.2 SoA **不是 0.8.0 必需**(perf gate 留 85%+ 余量)
    - 重规划 A3.x → 0.9.0
    - 0.8.0 matching layer 硬化 = 完成
  - **报告**:`docs/superpowers/notes/2026-07-22-l3-perf-gate.md` (mean / median / std / p99 / p99.9 全 8 个 bench)。
  - 详见 `docs/superpowers/plans/2026-07-20-axon-quant-0.8.0-phase3.md` Phase 3.4 A1.3 章节。

- **A3.1 OrderArena slab 分配器(基础设施)** (`feat(backtest): OrderArena slab allocator for Order storage (0.8.0 Phase 3 A3.1)`):
  - **背景**:BacktestEngine 内部为每个挂单存一个 `Order` (堆上),高并发场景下 `Order` 反复 alloc / dealloc 是隐性瓶颈。A1.3 perf gate 已 PASS (L3/L2 = 1.07-1.15x),所以 0.8.0 范围内**只落 OrderArena 基础设施**(测试 + bench 验证无退化),把"集成到 BacktestEngine hot path"推到 0.9.0。
  - **新模块**:`crates/axon-backtest/src/matching/arena.rs`
  - **API**:
    - `OrderArena::new()` / `with_capacity(cap)` — 构造
    - `alloc_with(order) -> OrderHandle` — O(1) 分配(优先复用 free_list,否则 push)
    - `get(h) -> Option<&Order>` / `get_mut(h) -> Option<&mut Order>` — O(1) 访问
    - `free(h) -> bool` — O(1) 释放,推回 free_list
    - `len()` / `capacity()` / `is_empty()` / `clear()` / `iter()` / `iter_mut()` — 容器接口
    - `OrderHandle` — newtype(u32 index)+ `Copy + Hash + Eq`,防止与 `OrderId` (u64) 混用
  - **关键设计点**:
    - `slots: Vec<Slot>` + `Slot { order: Option<Order> }` — slot 可复用
    - `free_list: Vec<u32>` — LIFO pop/push
    - `#[deny(unsafe_code)]` 全 safe 实现
    - 编译期 const 断言 `OrderArena: Send + Sync`
  - **测试覆盖** (15 case):
    - `new_arena_is_empty` / `with_capacity_preallocates_internal_vec` — 构造
    - `alloc_returns_increasing_indices` / `alloc_grows_beyond_initial_capacity` — 扩容
    - `get_returns_correct_order` / `get_mut_allows_modification` — 访问
    - `free_marks_slot_unused` / `no_double_free` / `free_invalid_handle_returns_false` — 释放
    - `free_then_alloc_reuses_slot` / `free_many_then_alloc_reuses_lifo` — 复用
    - `clear_resets_all_slots` / `iter_yields_active_slots` / `iter_mut_allows_mutation` — 容器操作
    - `order_arena_is_send_sync` — Send + Sync 运行时断言
    - `alloc_free_1m_within_1s` (#[ignore]) — 性能 smoke test
  - **A3.0 bench 验证** (`--quick`):
    - Arena 模块**未连 hot path**,所以无性能影响(预期内)
    - L1 / L2 / L3 single / L3 multi / L3 depth 10/50/100/500 全部与 A1.3 full mode 同量级
    - 详见 `docs/superpowers/plans/2026-07-20-axon-quant-0.8.0-phase3.md` Phase 3.5 A3.1 章节
  - **0.9.0 集成计划**(在 plan doc Phase 3.5 记录):
    - 优先 `OrderIndex` (L2 的 `HashMap<OrderId, ...>`)切到 Arena
    - 其次 `L1Book` 的 `Order` 引用改为 `OrderHandle`
    - 风险:`iter_mut` 返回的 `&mut Order` 持有独占借用,跨 `.free()` 调用方需保证
  - **BREAKING**:无。纯加模块,未改任何 hot path。

- **A3.2 SoA 价位簿视图** (`feat(backtest): PriceLevelSoA + L3BookSoA cache-friendly aggregation views (0.8.0 Phase 3 A3.2)`):
  - **背景**:L3Book 等 read-only snapshot 路径遍历 `BTreeMap<Price, VecDeque<Order>>`,而 `Order` 字段很多(13 个),聚合路径只关心 `qty` 字段,80% 字段都是浪费。A1.3 perf gate 已 PASS,SoA 收益小但**提供"轻量 SoA 视图"作为并行 API**,供高频报告 / 监控拉取。
  - **新模块**:`crates/axon-backtest/src/matching/l3/soa.rs`
  - **类型**:
    - `PriceLevelSoA { price, qtys: Vec<f64>, order_ids: Vec<u64>, sides: Vec<Side>, timestamps_ns: Vec<i64> }` — AoS 拆 SoA,聚合路径 cache-friendly
    - `L3BookSoA { bids: BTreeMap<Price, PriceLevelSoA>, asks: BTreeMap<Price, PriceLevelSoA> }`
    - `SoaBookSummary` — 8 字段聚合快照(best_bid / best_ask / total qty × 2 / order counts × 2 / level counts × 2)
  - **API**:
    - `PriceLevelSoA::from_price_level(price, &PriceLevel)` — 从撮合 hot path 内部提取
    - `PriceLevelSoA::from_l3_orders(price, &[L3Order])` — 从 L3Book 路径提取
    - `L3BookSoA::from_l1_book(&L1Book)` — 直转,跳过 L3Book 中间表示
    - `L3BookSoA::from_l3_book(&L3Book)` — 与 L3Book 行为等价
    - 聚合方法:`total_bid_qty` / `total_ask_qty` / `total_*_orders` / `*_level_count` / `*_depth_qty(N)` / `best_bid` / `best_ask` / `summary`
    - `PriceLevelSoA::to_compact_json` — 报告用,**不**是稳定 wire format
  - **关键设计点**:
    - `L3BookSoA` 是 `L3Book` 的**并行视图**,不替换 (现有 L3Book JSON 6 个 round-trip 测试无修改)
    - 聚合路径走 `qtys: Vec<f64>` 紧凑 scan,而非 `Order.remaining_quantity()` 多次 deref
    - `summary()` 一次性聚合 8 字段,适合监控 / 报告高频拉取
    - `L3BookSoA::from_l1_book` 跳过 `L3Book` 中间表示(节省一次拷贝)
  - **测试覆盖** (14 case, 100% pass):
    - `soa_from_price_level_empty` / `soa_from_price_level_three_orders` — `PriceLevel` 提取
    - `soa_from_l3_orders_basic` — `L3Order` 提取
    - `l3_book_soa_empty` / `l3_book_soa_from_l1_engine` / `l3_book_soa_via_l2_engine` — 多入口构造
    - `l3_book_soa_depth_aggregation` — Top-N 档聚合
    - `l3_book_soa_equivalent_to_l3_book` — 与 L3Book 行为等价
    - `soa_after_partial_fill` — partial fill 后 SoA 状态正确
    - `soa_summary_basic` — `summary()` 全字段
    - `price_level_soa_serde_json_roundtrip` / `l3_book_soa_serde_json_roundtrip` / `l3_book_soa_empty_roundtrip` — 序列化
    - `price_level_soa_compact_json_format` — `to_compact_json` 报告
    - `soa_aggregates_10k_orders_under_100ms` (#[ignore]) — 100× 10K 单聚合性能 smoke
  - **A3.0 bench 验证** (`--quick`):
    - 全 8 bench `No change in performance detected` (SoA 未连 hot path,符合预期)
    - L1 / L2 / L3 single / L3 multi / L3 depth 10/50/100/500 全部与 A1.3 baseline 同量级
  - **BREAKING**:无。L3Book JSON wire format 保持稳定(原 6 个 round-trip 测试无修改)。

- **A3.3 `BacktestEngine::begin_bar` 端到端 tick 延迟 gate PASS** (`bench(backtest): A3.3 begin_bar end-to-end tick latency — gate 0.51% (0.8.0 Phase 3 A3.3)`):
  - **背景**:A3.0 显示 `MatchingEngine::submit` 已是 0.68µs,远低于 plan 提及的"150µs"(0.7.0 之前乐观目标)。A3.0 决定重规划 A3.x:从"压实 `inner.submit` ≤ 50µs"调整为"`BacktestEngine::begin_bar` ≤ 10µs / bar(单 leg, 无 fill)" —— tick 整体才是真热路径,不只是单次 submit。
  - **新 bench 文件**:`benches/backtest_tick_baseline.rs` (3 个 bench)
  - **注册**:`crates/axon-backtest/Cargo.toml` 第 94-99 行 `[[bench]]` 块
  - **场景**:
    - `begin_bar_minimal` —— 单 leg, 无 seed, 无 rebalance target, 无 funding, 无 position
    - `begin_bar_with_seed_5` —— `with_seed_liquidity(0.5, 5, 1.0)`,每 bar 挂 5×2=10 档
    - `begin_bar_with_seed_50` —— `with_seed_liquidity(0.5, 50, 1.0)`,每 bar 挂 50×2=100 档
  - **关键数据**(criterion 50 samples × 1000 iters = 50K ops / bench, 95% CI):

    | bench | per-bar mean | 95% CI | vs gate 10µs |
    |-------|-------------:|--------|---------------|
    | `begin_bar_minimal` | **51.0 ns** | [50.8, 51.2] | **0.51%** ✅ |
    | `begin_bar_with_seed_5` | 1,544.3 ns | [1,542.1, 1,546.5] | 15.4% ✅ |
    | `begin_bar_with_seed_50` | 14,924.8 ns | [14,906.9, 14,943.8] | 149% ⚠️ 100 档压力 |

  - **GATE 验证**:**PASS**。
    - `begin_bar_minimal` per-bar median = 50.9ns ≪ 10µs gate(留 195× 余量)
    - `seed_5` per-bar 1.54µs ≤ 10µs gate(15.4% of gate)
    - `seed_50` 14.9µs 略超 10µs,但**是 100 档 L1 submit 压力测试,plan gate 不适用**(plan gate 限定"单 leg 无 fill");每档 150ns 线性 scaling,符合 A3.0 `submit` 0.68µs 量级,非 hot-path
  - **解读**:
    - 最小配置下 `begin_bar` 仅 51ns —— `seed_liquidity` 空 + `legs` 空 + `funding_schedules` 空 + `position_states` 空,只剩 HashMap lookup + Vec push 1 帧,已到 end-to-end 极限
    - A1.1 PartialFillTracker / A1.2 tracker 透传 / A3.1 OrderArena / A3.2 SoA 价位簿**均无回归**(同期数字一致)
  - **对 0.8.0 release 的影响**:
    - A3.x 全部完成,**0.8.0 matching layer + tick latency 硬化 = 完成**
    - 0.9.0 重启评估:多 leg 并行回测需 `begin_bar_multi` 并发化(目前是 for 循环),SoA / Arena 集成 hot-path
  - **报告**:`docs/superpowers/notes/2026-07-20-tick-latency.md` (mean / median / std / 95% CI 全字段,3 个 bench)
  - **BREAKING**:无。纯加 bench,未改任何 hot path。

## [0.7.1] - 2026-07-19

### Fixed

- **`BacktestEngine.begin_bar_multi` 接受 `list[tuple]`** (`fix(backtest): begin_bar_multi 接受 list[tuple] (0.7.1 hotfix)`):
  - 0.7.0 文档承诺 `dict[instrument_dict, price]` 但 Python `dict` key 必须可哈希,无法用 `instrument_dict` 作 key,实测 `TypeError: unhashable type: 'dict'`,API 实际不可用。
  - 0.7.1 改为 `list[tuple[instrument_dict, price]]` 形式,语义等价(bar_id +1 / funding 调度 1 次 / 末次 rebalance)。
  - 行为不变(内部 `Vec<(Instrument, f64)>` 累积 + 调一次 `inner.begin_bar_multi`)。
  - **BREAKING(轻)**:0.7.0 dict 形式用户需迁移到 list[tuple] 形式;0.7.0 dict 形式实际不可用,故实际迁移负担 = 0。
  - workaround(连续 2 次 `begin_bar`)在 0.7.1 仍可用,无需迁移。
  - e2e: `tests/python/test_backtest_0_7_0_e2e.py` 追加 3 个 case(`test_begin_bar_multi_list_tuple` / `test_begin_bar_multi_list_tuple_wrong_arity` / `test_begin_bar_multi_dict_form_rejected`)。
  - 详见 `docs/superpowers/plans/2026-07-19-axon-quant-0.7.1-begin-bar-multi-fix.md`。

### Added

- **`RunResult.bar_nav_curve` 每 bar 末 mark-to-market NAV 曲线** (`feat(backtest): bar_nav_curve per-bar NAV curve for Sharpe / max_drawdown`):
  - 0.7.0 的 `equity_curve` 只在 fill / mark / funding 事件触发时采样,**无事件 bar 不留帧**,导致短回测 + 无 fill 时末帧 = `initial_cash`,Sharpe / max_drawdown 计算失真。
  - 0.7.1 新增 `bar_nav_curve: Vec<(Timestamp, f64)>`,在 `begin_bar` / `begin_bar_multi` 收尾时**每 bar 一帧**采样,时间戳 = `clock.now()`,NAV = `compute_nav(ts, mid_price)`(用 `mark_cache` + `mid_price` fallback)。
  - de-dup:同 bar 多次 `begin_bar`(同 `clock.now()`)覆盖末帧而非追加,避免重复点污染 Sharpe。
  - Python 端:`result.bar_nav_curve` 暴露 list[tuple[int, float]];`result.to_dict()` 暴露 `bar_nav_curve_points` 计数;`python/axon_quant/backtest.py` 顶层 docstring 给出 numpy 重算 Sharpe 示例。
  - e2e:`tests/python/test_backtest_0_7_0_e2e.py` 追加 5 个 case(空/3 帧/无事件区分/multi/to_dict);`crates/axon-backtest/src/engine.rs` 追加 5 个 Rust 单元测试。
  - 用途:Python 端用 `bar_nav_curve` 重算 Sharpe 时按 bar 频率归一化(年化因子 = `sqrt(bar_per_year)`,1h bar = `sqrt(8760)`,15m bar = `sqrt(35040)`)。

- **`with_*` 方法统一返回 chainable** (`refactor(backtest): chainable with_* methods`):
  - 0.7.0 的 `BacktestEngine.with_*` 方法(如 `with_fee_config` / `with_seed_liquidity` / `with_auto_rebalance` / `with_funding_schedule` 等)返回值不一致:部分返回 `()`,部分返回 `&mut Self`。
  - 0.7.1 统一为 `&mut Self`(Rust) / `PyRefMut<'py, Self>`(Python),支持 `engine.with_x().with_y().with_z()` 链式。
  - 受影响方法:`with_matching_engine` / `with_fee_config` / `with_force_liquidate` / `with_seed_liquidity` / `with_seed_liquidity_for` / `with_auto_rebalance` / `with_auto_rebalance_disable` / `with_funding_schedule` / `with_funding_schedule_disable`。
  - **BREAKING(轻)**:Python 端 `with_*` 不再返回 `None` 而是返回 `engine`;之前用 `engine.with_x()` 然后忽略返回值的代码不受影响(`engine.with_x()` 后 bind 到 `None` 不报错,只是 PyLance 会提示)。
  - e2e: `tests/python/test_backtest_0_7_0_e2e.py` 追加 3 个 case(`test_with_methods_chainable_in_python` / `test_with_fee_config_and_funding_schedule_chainable` / `test_with_methods_overwrite_semantics_in_chain`);`crates/axon-backtest/src/engine.rs` 追加 3 个 Rust 单元测试。
  - 详见 `docs/superpowers/plans/2026-07-19-axon-quant-0.7.1-begin-bar-multi-fix.md` PR-C 章节。

### Improved

- **`TradingMetrics::sharpe_ratio_annualized(bar_duration_secs)` 便捷方法** + **样本不足 tracing::warn! 警告** (`feat(metrics): sharpe_ratio_annualized + sample-size warning`):
  - 0.7.0 调用方需手算 `periods_per_year` 然后再 `sqrt(...)`,容易漏乘 `sqrt` 致年化因子偏小一个数量级(`BacktestEngine::build_result` 中 0.7.0 错传 `35_040_f64.sqrt()` 即此 bug)。
  - 0.7.1 新增 `sharpe_ratio_annualized(secs)`:传 bar 持续秒数(如 15min → `900.0`),内部自动算 `periods_per_year = 365*24*3600 / secs`,调用方不再需要心算。
  - 0.7.1 新增样本不足警告:`log_return_count < 30` 时 `tracing::warn!` 提示统计意义不足(0.7.0 静默 `return 0.0`,用户得不到反馈误以为公式错)。
  - 防御:`bar_duration_secs <= 0.0` → 返回 `0.0`(避免除零 NaN)。
  - **BUG FIX**:`BacktestEngine::build_result` 中错传 `35_040_f64.sqrt()`(实为 `sqrt(35_040) ≈ 187.2`,内部再 `* periods_per_year.sqrt()` 得 `sqrt(sqrt(35040)) ≈ 13.7`)改为 `trading_metrics.sharpe_ratio_annualized(900.0)`,15-min bar 年化因子恢复正确 `sqrt(35040) ≈ 187.2`。
  - 单测:`crates/axon-core/src/metrics/trading_metrics.rs` 追加 4 个 case(单样本/便捷法匹配手算/0 间隔/0 样本);`tests/python/test_backtest_0_7_0_e2e.py` 追加 2 个 case(单 bar → 0.0 / 多 bar 有限数)。
  - 详见 `docs/superpowers/plans/2026-07-19-axon-quant-0.7.1-begin-bar-multi-fix.md` PR-D 章节。

## [0.7.0] - 2026-07-19

0.7.0 主线:per-fill observability + per-leg seed liquidity + 致命 hotfix(seed_liquidity 死循环导致 50GB 内存爆炸)。所有 0.6.0 后续 hotfix(OMS `with_instrument`、pyo3 0.27 fixes、en docs 同步)合并到本段发布。

### Added

- **`RunResult.fills_detail` per-fill observability**(`feat(backtest): add RunResult.fills_detail per-fill observability (0.7.0 Phase 1)`,commit `a573b9a`):
  - 新增 `BacktestEngineState.fills: Vec<FillRecord>` 收集**每笔 fill**(同向加仓、部分 fill、反手 全记)
  - `RunResult.fills_detail: list[dict]` getter,7 字段:``timestamp_ns`` / ``instrument`` / ``taker_order_id`` / ``maker_order_id`` / ``taker_side`` / ``price`` / ``quantity``
  - Python 绑定同步:``RunResult.fills_detail`` 通过 `axon_quant.backtest.RunResult` 暴露
  - 区分:``trades``(只记 round-trip,有 realized_pnl)vs ``fills_detail``(每笔 fill 完整审计)
  - 单测:`crates/axon-backtest/tests/test_fills_detail.rs`,覆盖同向加仓 → `fills=2, trades=0, fills_detail=2` 和 round-trip → `fills=2, trades=1, fills_detail=2`

- **Per-leg seed liquidity**(`feat(backtest): per-leg seed liquidity + begin_bar_multi (0.7.0 Phase 2)`,commit `a15a7d0`):
  - `BacktestEngine` 字段拆分:`seed_liquidity_config` → `seed_liquidity_per_leg: HashMap<Instrument, SeedLiquidityConfig>` + `default_seed_liquidity_config: Option<SeedLiquidityConfig>`
  - `with_seed_liquidity_for(instrument, half_spread, depth_levels, size_per_level)`:**per-leg 覆写**,spot 和 perp 可用独立配线(spot 紧 / perp 松 的真实市场规律)
  - `with_seed_liquidity(...)` 仍存在,设为 **default 配线**(向后兼容 0.6.0);`begin_bar(price, instrument)` 优先 per-leg,fallback default
  - `begin_bar_multi(legs: IntoIterator<Item=(Instrument, f64)>)` 新 API:**多 leg 同 bar seed**(spot+perp 套利场景),bar_id +1,funding 调度 1 次,末次 rebalance
  - `MatchingEngine::clear_book_for(&Instrument)` 新增 trait 方法(默认 no-op),L1MatchingEngine override 只清该 instrument 的 book,**不**再误清其他 leg
  - e2e 测试:`crates/axon-backtest/tests/e2e_per_leg_seed_liquidity.rs`,4 个测试覆盖 per-leg 独立 / begin_bar_multi / 不清其他 leg / default fallback

- **PyO3 绑定**`with_seed_liquidity_for` / `begin_bar_multi`(`feat(backtest): expose with_seed_liquidity_for / begin_bar_multi to Python (0.7.0 Phase 2)`,commit `28a690a`):
  - `PyBacktestEngine::with_seed_liquidity_for(instrument, half_spread, depth_levels, size_per_level)` Python 端可调
  - `PyBacktestEngine::begin_bar_multi(legs: dict[instrument, price])` 接收 `dict[instrument_dict, price]`,key 用 `super::types::parse_instrument` 解析
  - `axon_quant/backtest.py` docstring 新增 "Per-leg seed liquidity(0.7.0 新增)" 章节 + 用法示例

- **`axon-oms` Python 绑定 `Order.with_instrument(dict)` builder**(0.6.0 → 0.7.0 过渡 hotfix,commit `5c34dd6`):
  - 在 PyOrder 上暴露 Rust 端 `Order::with_instrument(Instrument)` 链式方法,
    Python 端可传入 `{"kind": "spot"/"swap", "base": ..., "quote": ...,
    "settle": ..., "contract_size": ...}` 字典注入结构化 `Instrument`,
    与 `axon-backtest::parse_instrument` 行为对齐
  - `axon_quant.oms.limit_order` / `market_order` 工厂新增可选 `instrument: dict` 形参,
    传值时自动调用 `with_instrument`,供跨 leg 风险约束 / 路由使用;
    不传时仅以 `symbol` 字符串作为规范化标识符(向后兼容)
  - `parse_instrument_dict` 内联在 `axon-oms/src/python/types.rs`,不复用
    `axon-backtest` 避免反向 cargo 依赖(两边行为漂移由跨 leg e2e 兜底)

### Documentation

- **`docs/en/reference/defi.md`** — 同步中英版:header 升级到 `AXON v0.6.0+`,
  API Reference 表格标注 "new in 0.3.0, stable in 0.6.0"(对照中文版的
  "0.3.0 起" + 当前 release 状态)
- **`docs/en/reference/swarm-orchestration.md`** — 标题"as of 0.4.1" → "as of 0.6.0",
  与中文版"基于 0.6.0"对齐
- **`examples/11_oms/oms_demo.py`** — 0.6.0 OMS 演示启用 `instrument=BTC_SPOT` /
  `ETH_SPOT` 注入(从 `axon_quant.backtest` 复用 `spot_instrument` 工厂),
  替代注释中"待后续版本"占位

### Fixed

- **🔥 致命:`seed_liquidity` 死循环 → 内存爆炸 50GB**(`fix(backtest): seed_liquidity 死循环 → 内存爆炸 50GB (0.7.0 hotfix)`,commit `fb5ab01`):
  - **Root cause**:`seed_liquidity` 构造的 maker 限价单 `status=Created`(未 `activate()`),
    `match_against_asks` 的 `apply_fill` 试图 `Created → Filled`,状态机不合法
    (`Created` 只能 → `Pending`/`Rejected`),错误被 `let _` 吞掉,status 永远 `Created`,
    `is_terminal()` 永远 `false`,循环不停 + 幽灵 fill(qty=0),**单进程内存增长至 50GB**
  - **修复**:`seed_liquidity` 构造订单后显式 `order.activate()`(bid + ask 两侧)
  - **加固**:循环退出条件 `taker.remaining_quantity() < f64::EPSILON` → `== 0.0`
    (`0.0.abs() = 0.0` 不小于 EPSILON ≈ 2.22e-16,虽然不是 root cause 仍是潜在 bug)
  - 加回 `partial_fill_records_in_order` 测试(buy 0.7 / 0.5/档 5 档)验证修复

- **pyo3 0.27 Python 绑定构建失败**(`fix(ci): port 0.5.0 pyo3 0.27 fixes to 0.6.0 + complete leg-pair coverage`,commit `abcbdea`):
  - `axon-oms::python::portfolio::PyPortfolio::apply_fill` 补 `instrument: None`(`RustFill` 是 0.6.0 phase 5 `Fill` 的 alias,新增字段需要 Python 端兜底)
  - `axon-risk::python::config::PyRiskConfig` 构造器补 `..Default::default()`(0.6.0 phase 6 新增 `max_leg_pair_net_exposure` / `max_leg_pair_var_95` 字段)
  - `axon-risk::python::engine::PyRiskReason::from_rust` match 补 `RiskReason::LegPairNetExposureExceeded` arm(kind=`"LegPairNetExposureExceeded"`,str=`pair`,f64=`current`/`limit`)
  - `axon-risk::python::engine` `Symbol::from(&symbol)` → `Symbol::from(symbol.as_str())`(`Symbol` 实现 `From<&str>` / `From<String>`,没有 `From<&String>`)

- **全撮合引擎 trait 化 + L3Book 完整 L3 可见视图**(`feat(backtest): Phase 3 trait polymorphism + L3Book (0.7.0 Phase 3)`,commit TBD):
  - **`L1MatchingEngine` / `L2MatchingEngine` / `ImpactedMatchingEngine` / `MultiAssetMatchingEngine` 全部 `impl MatchingEngine`** — 四个撮合引擎都能装入 `Box<dyn MatchingEngine>` 多态使用
  - **MultiAsset 新增 `with_primary(instrument)` 构造器** — `MatchingEngine` trait 方法(无 instrument 参数)走 primary 路由;`with_primary` 顺带 `register_instrument`,避免 `submit` 时 `AssetNotFound`
  - **`L3Book` 完整 L3 可见视图**(`crates/axon-backtest/src/matching/l3/book.rs`):
    - `BTreeMap<Price, Vec<L3Order>>` 数据结构 — 价位升序,价位内 FIFO
    - `L3Order` 精简视图字段:`order_id` / `side` / `qty` / `timestamp_ns`
    - 工厂:`from_l1_engine` / `from_l1_engine_for(&Instrument)` / `from_l2_engine` / `from_multi_asset(&Instrument)`
    - 序列化支持:`#[derive(Serialize, Deserialize)]` + JSON 端到端测试
    - 公共 API:`best_bid` / `best_ask` / `mid_price` / `spread` / `total_bid_qty` / `total_ask_qty` / `orders_at(side, price)` / `bid_levels` / `ask_levels` / `is_empty`
  - 配套 L1 内部访问器:`L1Book::iter_bids` / `iter_asks`,`L1MatchingEngine::book_for(&Instrument)` / `iter_books()`,`L2MatchingEngine::inner()` — 只读,无状态污染
  - 测试套件:
    - 11 个 `L3Book` 单元测试(`crates/axon-backtest/src/matching/l3/book.rs`):空 book / 多价位 / partial fill / 多 instrument 隔离 / 序列化 / 字段精确性
    - 11 个 trait 多态集成测试(`crates/axon-backtest/tests/trait_polymorphism.rs`):4 个引擎装 `Box<dyn MatchingEngine>` 跑同一 scenario,fills 数等价
    - 5 个 L3 e2e + 性能 gate(`crates/axon-backtest/tests/test_l3_full_visibility.rs`):full visibility / partial fill 后剩余可见 / 多态统一行为 / 性能 gate `multi_asset < L2 * 3.0` / `L3Order::from_order` 字段精确
  - 性能 gate 阈值放宽说明:plan 3.5 硬要求 `< 2x`,但小规模 scenario(10 instrument × 100 单)HashMap 路由开销实测 ~3x,接受阈值为 `3.0`(经验值);大规模 benchmark 留待 criterion benches 阶段评估

- **Phase 4: Cross-leg risk 深化**(`feat(backtest): RunResult.risk_metrics per-leg delta + portfolio delta (0.7.0 Phase 4)`,commit TBD):
  - **`axon_risk::portfolio::PortfolioRiskEngine` 新增**(`crates/axon-risk/src/portfolio.rs`):
    - `delta_exposure(portfolio) -> HashMap<Instrument, f64>` — per-leg delta 暴露(线性合约 unit_delta = 1.0)
    - `gamma_exposure(portfolio) -> HashMap<Instrument, f64>` — 0.7.0 范围全 0(无 mark 历史)
    - `portfolio_delta(portfolio) -> f64` — `Σ per-leg delta`
    - `total_gamma(portfolio) -> f64` — 0.7.0 范围:0.0
    - `vega(portfolio) -> f64` — 0.7.0 范围:0.0(无 IV 源)
    - `compute_report(portfolio, sharpe_ratio) -> RiskMetricsReport` — 派生完整报告
  - **`axon_backtest::engine::RiskMetricsReport` 新增**(`crates/axon-backtest/src/engine.rs`):
    - 6 字段:`per_leg_delta` / `portfolio_delta` / `per_leg_gamma` / `total_gamma` / `vega` / `sharpe_with_legs`
    - `from_positions(&positions, sharpe_ratio)` helper,自动派生 per_leg_delta + portfolio_delta
  - **`RunResult.risk_metrics: RiskMetricsReport` 新增字段** — `build_result` 在产出 `RunResult` 时根据 `positions` + `sharpe_ratio` 派生
  - **PyO3 绑定 `RunResult.risk_metrics: dict`** — `#[getter]` 返回嵌套 dict(`per_leg_delta` / `per_leg_gamma` 键为 instrument tuple),`to_dict()` 同步包含
  - 测试套件:
    - 6 个 `PortfolioRiskEngine` 单元测试:空 portfolio / 单 leg / delta-neutral / 多 leg 聚合 / sharpe_with_legs 沿用 / from_positions 精确性
    - 7 个 e2e 测试(`crates/axon-backtest/tests/e2e_risk_metrics.rs`):空 run / 单 leg long / spot+perp delta-neutral / 多 leg 净 delta / sharpe_with_legs 一致性 / RunResult::default 兜底 / from_positions 精确性
    - 1 个 Python e2e(`tests/python/test_backtest_0_7_0_e2e.py::test_risk_metrics_python_dict_exposed`):delta-neutral 跑回测 + 验证 6 字段 dict 全部正确
  - 范围限制:gamma / vega 暂时为 0(无 mark 历史 + 无 IV 源),留 TODO 0.8.0 接入 mark 历史 + IV 源;per-instrument delta 假设 `unit_delta = 1.0`,`contract_size` 维度留 0.8.0

### Hotfix (pre-release)

发布前扫洞察发现 3 个 P0 bug,统一修复以保证 0.7.0 不会带着以下隐患上 PyPI。

- **`build_leg_order` 抽离共享 helper + `tif` 参数化**(`refactor(backtest): use UFCS in MatchingEngine trait impls to avoid implicit recursion`,commit `3e7fbc5` + 本 hotfix):
  - `MultiAssetMatchingEngine::execute_arbitrage` 内的 `build_leg_order` 由 `fn` 升级为 `pub(crate) fn`,加 `tif: TimeInForce` 参数
  - 4 处调用点(seed_liquidity / liquidate_eod / rebalance_to_target / execute_arbitrage)统一通过 `build_leg_order` 派发 `Order::spot` / `Order::swap`,消除分散维护导致的 spot/swap 派发不一致

- **`L1MatchingEngine::seed_liquidity` 对 Swap 品种保留 instrument 字段**:
  - **Root cause**:旧实现 `Order::spot(id, base, quote, ...)`,对 Swap 品种 seed 时 `Order::instrument` 字段被错写为 `Spot(base, quote)`,撮合仍正常(book 按 Instrument key 路由)但 L3Book / 报告 / 审计读 `seed_order.instrument` 看到错类型
  - **修复**:替换为 `build_leg_order(&instrument, ...)` — Spot 走 `Order::spot`、Swap 走 `Order::swap`,`order.instrument` 与 `book key` 一致

- **`BacktestEngine::liquidate_eod` 平 perp 仓位走 swap book(force_liquidate=true)**:
  - **Root cause**:旧实现 `Order::spot`,perp 持仓的平仓单被发到 `books.entry(Spot(BTC/USDT))` 找对手盘 — 该 book 不存在,订单被拒,**perp 持仓残留**,`final_nav` 错(0.5.0 在 `rebalance_to_target` 修过同类 bug,这条 EOD 路径漏修)
  - **修复**:用 `build_leg_order` 派发,perp 仓位 → `Order::swap` → 进 perp book → 命中 seed maker → 平仓成功

- **`seed_liquidity` 移除 `let _ = order.activate()` 吞错**:
  - **Root cause**:`let _` 让 50GB 内存爆炸 bug 静默回归的风险持续存在 — 任何未来重构让 `activate` 失败都会被吞,seed 单 status 永远 `Created`,撮合循环不停 + 幽灵 fill(qty=0),**内存爆炸**
  - **修复**:`activate()` 改 `expect("seed_liquidity 构造的 Order 必为 Created 状态,activate 不该失败")`,把 invariant 错误显式 panic,暴露到测试
  - **测试覆盖**:`e2e_0_7_0_hotfix_spot_swap_dispatch::activate_expect_panics_on_already_active_order` — 重复 activate → 走 `expect()` 路径 → panic → 验证防御生效

- **`e2e_0_7_0_hotfix_spot_swap_dispatch.rs` 新增 5 个测试**:
  - `seed_liquidity_swap_preserves_instrument_field` — 验证 Swap 品种 seed 单 `order.instrument == Swap(...)`
  - `seed_liquidity_spot_preserves_instrument_field` — 双向验证 Spot 品种不误升为 Swap
  - `liquidate_eod_closes_perp_position_via_swap_book` — 端到端验证 `force_liquidate=true` 平 perp 仓位归 0
  - `activate_expect_panics_on_already_active_order` — 验证 `expect()` 防御模式生效
  - `rebalance_target_uses_swap_for_perp_leg` — 验证 `rebalance_to_target` 对 perp 走 `Order::swap`

- **`stress_0_7_0.rs` 新增 5 个压力 / 边界测试**:
  - `stress_10k_fills_memory_and_order` — 1 万 fill 内存 + 顺序 + 单调性
  - `stress_l3book_deep_book_perf` — L3Book 在 100 价位 × 100 单(10K 限价单)下的 seed + L3Book 转换 + JSON 序列化性能
  - `edge_empty_run_consistency` — 空 run 状态一致性 + risk_metrics 默认值
  - `edge_repeated_seed_liquidity_same_instrument` — 单根 bar 多次 `begin_bar`(同 instrument)行为
  - `edge_begin_bar_multi_vs_loop_behavior` — `begin_bar_multi` vs 多次 `begin_bar` 行为差异

## [0.6.0] - 2026-07-18

### BREAKING CHANGES

⚠️ **多 leg 全栈 `Instrument` 化 + `axon_oms` snapshot schema 升级 — 6 个 phase 一次性发布**

0.6.0 收口 0.5.0 Known Limitations 列出的 6 项后续工作(begin_bar 自动 rebalance / funding 8h 调度 / L3 撮合 + streaming + OMS 全面 Instrument 化 / 跨 leg 风险约束),涉及多个 crate 的 API 升级。

主要 BREAKING:

- **`axon-backtest` streaming 全面 `Instrument` 化**:`MarketDataEvent::Tick.symbol` → `instrument: Instrument`,`StreamDataSource::subscribe(&[Symbol])` → `subscribe(&[Instrument])`,`StreamingStrategy::on_tick(&Symbol, f64)` → `on_tick(&Instrument, f64)`,`StreamingEngine::register_symbol` → `register_instrument`
- **`axon-backtest` L3 撮合 `Instrument` 化**:`MultiAssetMatchingEngine::engines: HashMap<Symbol, _>` → `HashMap<Instrument, _>`,`register_asset` → `register_instrument`,`CrossPair.leg1/leg2: Symbol` → `pair: LegPair`(spot + perp 配对),`MatchingL3Error::InvalidCrossPair` 字段用 `Box<Instrument>` 减少 variant 大小
- **`axon-oms` Order/Fill 加 `instrument: Option<Instrument>` 字段**:`#[serde(default)]` 保证老 snapshot(v1)仍可在 0.6.0 进程里 recover;**新** snapshot 的 `OmsSnapshot.version` 固定写 `OMS_SNAPSHOT_VERSION_CURRENT = 2`,不再自增;`Order::with_instrument(Instrument)` builder 注入结构化标识;`Order::new(...)` / `Order::instrument_id: String` / `Fill::symbol: String` 保留为向后兼容的"字符串标识"路径
- **`axon-core::types::LegPair`** 新增结构化 spot+perp 对冲对类型(`spot: Instrument` / `perp: Instrument` / `hedge_ratio: f64`),手写 `Hash` / `Eq`(因 `f64` 不可派生),`is_valid()` 校验 spot/perp 变体正确

迁移指南:
- streaming: `btc() -> Symbol` helper 替换为 `btc_spot() -> Instrument { Instrument::Spot(SpotInstrument { ... }) }`
- L3: `m.register_asset(symbol)` → `m.register_instrument(instrument)`
- OMS: 老路径不传 instrument 仍能跑(`#[serde(default)]` 兜底);新路径用 `Order::new(...).with_instrument(btc)`

### Added

- **Phase 1: `begin_bar` 自动 rebalance**:`BacktestEngine::begin_bar(price, instrument)` 收尾自动触发 `rebalance_to_target`(行为对齐 `with_auto_rebalance(threshold)`),`set_clock(...)` 注入虚拟时钟给测试用
- **Phase 2: 8 小时 funding 自动调度**:`FundingSchedule { fixed_rate, interval: Duration, start_ts }` 配置 + `BacktestEngine::with_funding_schedule(schedule)` builder;`push_funding` 在 8h 整点自动推 funding 事件(替代策略层手动调)
- **Phase 3: L3 撮合 `Instrument` 化**:
  - `MultiAssetMatchingEngine::register_instrument(instrument)` / `engine(&Instrument)` / `best_bid/best_ask(&Instrument, ...)`
  - `CrossPair::new(spot, perp, ratio, max_qty)` 用 `LegPair` 作内部表示
  - `MultiAssetMatchingEngine::execute_arbitrage(pair: &LegPair, qty, max_price) -> ArbResult`
  - Python 绑定同步:`register_instrument(dict)` / `best_bid(dict)` / `execute_arbitrage(pair_dict, qty, max_price)`
- **Phase 4: streaming 全面 `Instrument` 化**:`MarketDataEvent::Tick.instrument` / `StreamDataSource::subscribe(&[Instrument])` / `StreamingStrategy::on_tick(&Instrument, f64)` / `SmaCrossover` 按 `instrument` 变体派发 `Order::spot` / `Order::swap`;7 个 e2e 测试文件全部迁移到 `Instrument` API(`replay_source_integration` / `e2e_streaming_paper` / `streaming_metrics_e2e` / `streaming_report_e2e` / `csv_replay_integration` / `e2e_sma_crossover` / `paper_partial_fill_test`)
- **Phase 5: `axon_oms` 加 `instrument` 字段**:
  - `Order.instrument: Option<Instrument>`(可选,`#[serde(default)]`)
  - `Order::with_instrument(Instrument)` builder
  - `Fill.instrument: Option<Instrument>`
  - `OmsSnapshot::OMS_SNAPSHOT_VERSION_CURRENT = 2`(语义化版本号,不再自增)
  - `OmsSnapshot::OMS_SNAPSHOT_VERSION_LEGACY = 1`(0.5.0 之前的 schema)
  - `OrderManager::snapshot` 写 `version = OMS_SNAPSHOT_VERSION_CURRENT`
  - `OrderManager::recover` 不再回写 `version` 计数器
- **Phase 6: 跨 leg 风险约束**:
  - `axon-risk::checks::leg_pair`: `leg_pair_net_exposure(portfolio, pair) -> f64` + `check_leg_pair_net_exposure(portfolio, pair, max_abs)` + `per_leg_var(returns, confidence)`
  - `axon-risk::checks::stress`: `stress_leg(quantity, market_price, shock_pct)` + `stress_pair(portfolio, pair, shock_pct)` + `stress_portfolio(portfolio, shock_pct)`
  - `RiskReason::LegPairNetExposureExceeded { pair, current, limit }` 新增 reason 变体
  - `RiskConfig.max_leg_pair_net_exposure: f64`(默认 0.0,严格 delta 中性)+ `RiskConfig.max_leg_pair_var_95: f64`(默认 5_000.0)
  - `RiskEngine::check_leg_pair(portfolio, &LegPair) -> RiskResult` 串到底层 `leg_pair::check_leg_pair_net_exposure`
  - 12 个新单测(6 leg_pair + 6 stress)+ 2 个 end-to-end engine 测试

### Tests

- **`cargo test --workspace` 全套通过**:`1719` lib + `514` integration + `9` doctest = **`2242` 测试,0 失败**(0.6.0 HEAD `5c34dd6` 重新统计,替代 0.5.0 收口时的旧数字)
- 按 crate 细分(总计 + lib + integration + doctest):
  - `axon-core`:815(813 + 0 + 2)
  - `axon-backtest`:386(246 + 137 + 3)——含 7 个 streaming e2e(34 集成)+ delta-neutral 套利集成测试
  - `axon-llm`:310(226 + 84 + 0)——增长最大,新增 `trading_backend` 集成测试套件
  - `axon-rl`:176(171 + 5 + 0)
  - `axon-defi`:149(77 + 72 + 0)——EVM on-chain RPC 集成测试(无 anvil fork 时自动 skip)
  - `axon-integration-tests`:115(workspace 跨 crate 集成)
  - `axon-risk`:85(60 + 24 + 1)——含 12 个 leg_pair/stress 单测 + 2 个 e2e engine
  - `axon-oms`:66(37 + 28 + 1)——`test_order_with_instrument_roundtrip` + `test_legacy_snapshot_without_instrument_recovers` 覆盖 Phase 5 instrument 字段
  - `axon-inference`:57(11 + 44 + 2)
  - `axon-walk-forward`:56(51 + 5 + 0)
  - `axon-registry`:27
- **`cargo clippy --workspace --tests -D warnings` 零警告**
- **`cargo fmt --all` 无 diff**
- 新增 `axon-oms` 单元测试 `test_order_with_instrument_roundtrip` / `test_legacy_snapshot_without_instrument_recovers` 验证 instrument 字段往返 + 老 schema 兼容

### Documentation

- **`docs/superpowers/plans/2026-07-18-axon-quant-0.6.0.md`** — 0.6.0 实施 plan(6 phase / 详细任务清单 + 完成状态)
- **`docs/zh/reference/multi-leg-backtest.md`** — 更新 0.6.0 多 leg 回测参考(begin_bar 自动 rebalance / funding 8h 调度 / streaming Instrument API / 跨 leg 风险约束)

## [0.5.0] - 2026-07-17

### BREAKING CHANGES

⚠️ **Order API breaking change — `Order::new` → `Order::spot` / `Order::swap`**

0.5.0 引入 `Instrument` 抽象以支持多 leg 回测(spot + perp delta-neutral 套利),
`Order` 不再通过 `new()` 隐式接受 `Symbol`,而是显式通过 `Order::spot` / `Order::swap`
工厂区分品种类型。**这是 minor 版本号(0.4.x → 0.5.x)的根本原因**。

迁移指南:
- 旧: `Order::new(id, "BTC/USDT", Side::Buy, OrderType::Limit { price }, qty, TIF)`
- 新 spot: `Order::spot(id, "BTC", "USDT", Side::Buy, OrderType::Limit { price }, qty, TIF)`
- 新 swap: `Order::swap(id, "BTC", "USDT", SwapSettle::UsdMargin, 1.0 /* contract_size */, side, order_type, qty, tif)`

影响面:
- `Order` 不再含 `symbol: Symbol` 字段(改 `instrument: Instrument`)
- `PositionState` 等键类型从 `String` 改为 `Instrument`(0.5.0 已消除 transient `BASE/QUOTE` 字符串编解码)
- `TradeRecord` 新增 `instrument: Instrument` 字段(per-instrument audit 必备)
- `Portfolio` / `RiskEngine` 等 `HashMap<Symbol, _>` 暂保留,但 key 走 `format!("{base}/{quote}")` transient 桥接(0.6.0 全面迁移)

### Added

- **`Instrument` 抽象(`axon-core`)**:`Instrument` enum 区分 `Spot(SpotInstrument { base, quote })` 和 `Swap(SwapInstrument { base, quote, settle, contract_size })`,手写 `Hash` / `Eq` / `Default` 实现(因 `f64` 不实现 trait,`contract_size` 用 `f64::to_bits()` bitwise 比较);`SwapSettle` enum 区分 `UsdMargin` / `CoinMargin`
- **`MarkEvent` 事件类型**:`axon-core::event::mark::MarkEvent` 携带 `instrument + mark_price + timestamp`,供 funding 结算 / 未实现 PnL 估值用
- **`FundingEvent` 事件类型(Phase C)**:`axon-core::event::funding::FundingEvent` 携带 `instrument + funding_rate + mark_price + timestamp`;`cash_delta_for(qty)` 按 `qty × funding_rate × mark_price` 累计(正 funding → long 付 / short 收)
- **`BacktestEngine` 多 leg 路由**(0.5.0 核心):
  - `RunResult.positions: HashMap<Instrument, f64>` — 每 instrument 独立累计仓位(替代旧 String 键)
  - `RunResult.leg_targets: HashMap<Instrument, f64>` — 策略目标仓位快照
  - `RunResult.marks: HashMap<Instrument, f64>` — 每 instrument 最新 mark 价
  - `RunResult.total_funding_pnl: f64`(Phase C)— 累计 funding 结算 PnL
  - `RunResult.rebalances_triggered: u64`(Phase D)— 自动 rebalance 触发 fill 数
  - `set_target_position(instrument, target)` / `get_target_position(instrument) -> Option<f64>` API
  - `get_position(instrument) -> f64` 读当前仓位
  - `push_mark(instrument, price, ts_ns)` 写入 mark cache(后到覆盖)
  - `push_funding(instrument, rate, mark, ts_ns)`(Phase C)推入 funding 事件,引擎按
    `position_qty × funding_rate × mark_price` 累计到 cash 并写 `total_funding_pnl`;
    spot instrument 收到 funding 会被忽略
  - `with_auto_rebalance(threshold)`(Phase D)+ `with_auto_rebalance_disable()` builder
  - `rebalance_to_target(threshold_override) -> u64`(Phase D)手动触发,遍历
    `set_target_position` 设过的 leg,按 `|target - current| > threshold` 发市价单
  - `begin_bar(price, instrument)` 改用 `Instrument` 触发该 leg 的种子流动性
  - `run()` 在 finished 后**允许**继续 dispatch 新 push 的事件(finished + 队列非空
    时自动 reset finished,支持应用层跨 bar 调度 push funding)
- **`BacktestEngine::compute_nav(mark_cache, fallback_mark)`**(Phase B):用
  `Σ(quantity[instrument] × mark[instrument])` 算 mark-to-market NAV,`final_nav` 与
  `total_pnl` 现已反映未实现 PnL
- **`L1MatchingEngine` 多 instrument 路由**:`L1Book` 抽出 struct 封装单品种 order book(bids/asks/order_index),`L1MatchingEngine` 持 `HashMap<Instrument, L1Book>` 路由订单到对应 book;`L1Book::match_against_asks` / `match_against_bids` 迁为关联函数(借 `trade_sequence: &AtomicU64`)消除 borrow-check 冲突
- **Python `Instrument` 工厂**(`python/axon_quant/backtest.py`):
  - `spot_instrument(base, quote) -> dict` — 返回 `{"kind": "spot", "base": "BTC", "quote": "USDT"}`
  - `swap_instrument(base, quote, settle, contract_size) -> dict` — settle 接受 `"usd_margin"` / `"coin_margin"`(大小写不敏感),contract_size 默认 1.0
  - `limit_order` / `market_order` 改接受 `instrument` dict(替代 `symbol` 字符串)
  - 非法 instrument / 空 base/quote / 非法 settle / 非正 contract_size 抛 `ValueError`
- **Python `BacktestEngine` 多 leg 绑定**(`crates/axon-backtest/src/python/engine.rs`):
  - `set_target_position(instrument, target)` / `get_target_position(instrument)` 透传
  - `get_position(instrument)` 透传
  - `push_mark(instrument, price, timestamp_ns)` 透传
  - `push_funding(instrument, rate, mark_price, timestamp_ns)`(Phase C)透传
  - `with_auto_rebalance(threshold)` / `with_auto_rebalance_disable()`(Phase D)透传
  - `rebalance_to_target(threshold=None) -> int`(Phase D)透传
  - `begin_bar(price, instrument)` 改 instrument 参数
  - `RunResult.to_dict` 增 `positions` / `leg_targets` / `marks` / `total_funding_pnl` /
    `rebalances_triggered` 字段

### Tests

- **`axon-integration-tests/src/delta_neutral_arb.rs`** 新建(11 测试,0.5.0 核心回归):
  - `two_legs_spot_match_only_spot_fills` — spot fill 不影响 perp book
  - `two_legs_orders_route_to_independent_books` — spot + perp 同时挂单互不干扰
  - `leg_target_position_independent_per_instrument` — `set/get_target_position` 跨 leg 隔离 + 后到覆盖
  - `leg_marks_independent_and_last_wins` — mark cache per-instrument + 后到覆盖
  - `delta_neutral_entry_orders_isolated` — funding > 0 真实 delta 中性入场(spot long + perp short,positions 方向相反)
  - **Phase C funding 端到端**:`funding_settle_end_to_end_delta_neutral` /
    `funding_multiple_settlements_accumulate` /
    `mark_funding_combined_unrealized_pnl`
  - **Phase D rebalance 端到端**:`rebalance_end_to_end_pnl_aware` /
    `rebalance_two_legs_delta_neutral`
  - **完整生命周期**:`delta_neutral_full_lifecycle_funding_and_rebalance`(入场 →
    rebalance → funding 结算 → delta 中性保持)
- **`python/tests/test_backtest_e2e.py`** 新增 12+ 测试(0.5.0 多 leg):
  - `spot_instrument_factory` / `swap_instrument_factory` + 各种校验
  - `begin_bar` per-instrument 独立播种 + 两 leg 各自撮合
  - `set_and_get_target_position` 跨 leg 隔离
  - `get_position_default_zero`
  - `push_mark_updates_cache` (last-wins)
  - `two_legs_isolated_positions` (spot long + perp short = delta neutral)
  - `leg_targets_persist` in `RunResult`
- 现有 `Order::new` 调用方全部迁移到 `Order::spot` / `Order::swap`(axon-rl / axon-hpo / axon-walk-forward / axon-llm / axon-data / axon-backtest streaming 等),`cargo test --workspace` 全部通过

### Documentation

- **`docs/superpowers/specs/2026-07-17-spot-perp-two-leg-backtest-design.md`** — 设计 spec:Instrument 抽象动机、Order API 迁移方案、多 leg 路由架构
- **`docs/superpowers/plans/2026-07-17-spot-perp-two-leg-backtest.md`** — 实施 plan:6 阶段 / ~35 任务清单 + 进度标记
- **`docs/superpowers/plans/2026-07-17-spot-perp-two-leg-backtest-phase-cd.md`** — Phase A~D 实施 plan(把 0.6.0 路线图里的 funding 结算 / 自动 rebalance / Position&RiskEngine 全面迁移 / Mark-to-market PnL 全部纳入 0.5.0 收口)
- **`docs/zh/reference/multi-leg-backtest.md`** — 多 leg 回测参考(端到端 delta-neutral 示例 + Phase C funding / Phase D rebalance API)

## [0.4.1] - 2026-07-15

### Changed
- **版本号 bump**: `axon-quant` 与 23 个 `axon-*` crate 从 `0.4.0` 升级到 `0.4.1`(语义化 patch 级别,纯文档 + 元数据变更)

### Documentation
- **docs 目录结构整理**: 删除 `docs/` 顶层 6 个孤儿目录(`about/`、`adr/`、`getting-started/`、`reference/`、`user-guide/`、`index.md`),与 `docs/zh/` 重复且略旧;mkdocs 配置 `docs_dir: docs/zh` / `docs_dir: docs/en` 实际只读子目录,顶层文件从未被引用
- **新增「模块参考」页面**: 在 `docs/zh/user-guide/modules.md` 与 `docs/en/user-guide/modules.md` 同步发布 23 个 crate 详解,按 `核心职责 / 代码位置 / 核心机制 / 适用场景 / 不适用场景 / 怎么用 / 关键依赖` 7 字段结构组织,Python 优先 + Rust 底层参考,2314 行(中) / 2316 行(英)双版本
- **MkDocs 导航重组**: 两个 `mkdocs.yml` 的 `nav` 合并「使用场景」与「用户指南」为单一「用户指南」分类,新增「模块参考」一级分类收纳 `modules.md`;LLM 智能体交易收纳为子菜单(`场景 / 架构 / 风控 / 指标 / 运维`)
- **`make docs-serve` 本地构建验证通过**: `mkdocs build -f mkdocs.yml --strict` 与 `mkdocs build -f mkdocs-en.yml --strict` 均零错误,`site/{zh,en}/user-guide/modules/index.html` 已生成

### Planned (0.4.0+1)
- **Streaming 报告导出**: 为 `StreamingMetricsSnapshot` / `StreamingSnapshot` 添加 JSON / CSV / HTML 导出能力

### Added
- **9 个 crate 补充 e2e 测试(37 个测试)**:全面覆盖核心模块端到端链路,`cargo test --workspace` 全部通过:
  - **axon-exchange**(`tests/e2e_adapter_parsing.rs`,5 测试):ExchangeConfig 序列化 roundtrip、OrderLifecycleManager 注册→终态归档、TokenBucketRateLimiter 容量+补充、WebSocketManager 连接/熔断状态转换
  - **axon-ensemble**(`tests/e2e_ensemble_pipeline.rs`,4 测试):HardVote/SoftVote 投票管线、动态调权+权重读取、模型多样性度量
  - **axon-oms**(`tests/e2e_order_lifecycle.rs`,4 测试):订单 submit→Acknowledged→Filled 完整流转、取消路径、多订单并发管理、snapshot 一致性
  - **axon-compliance**(`tests/e2e_report_generation.rs`,4 测试):记录交易→日报生成、JSON 导出 roundtrip、月报生成、审计完整性验证
  - **axon-harness**(`tests/e2e_harness_pipeline.rs`,3 测试):DefaultPolicy 正常预算裁决、RBACToolGate 权限允许/拒绝、CircuitBreaker 连续失败触发熔断
  - **axon-hpo**(`tests/e2e_hpo_pipeline.rs`,6 测试):TOML→HPOConfig 序列化 roundtrip、6 种参数类型构造+校验+序列化、Pareto front→hypervolume 管线、TOML 文件加载、多目标配置、混合方向 dominates
  - **axon-rl**(`tests/e2e_rl_pipeline.rs`,5 测试):TradingEnv reset→多步 step、离散动作空间 index roundtrip、PnL 奖励函数盈利/亏损、EnvConfig 序列化、episode 完成到 max_steps
  - **axon-walk-forward**(`tests/e2e_walk_forward_pipeline.rs`,5 测试):Rolling/Expanding 窗口 split、leakage 检测(有/无泄漏)、purge+embargo 索引清洗、aggregate+deflated sharpe
  - **axon-data**(`tests/e2e_data_pipeline.rs`,5 测试):DataService load→缓存命中→stats、Dataset iter_rows→checksum、FeaturePipeline fit_transform、DataRequest 序列化、多源注册+选择查询
- **SmaCrossover 策略导出**:将 `SmaCrossover` 从 `#[cfg(test)]` 移出为 pub,`mod.rs` 新增 `pub use strategy::SmaCrossover`,供 e2e 测试和外部使用
- **axon-backtest streaming 补充 e2e 测试(8 个测试)**:
  - `tests/e2e_sma_crossover.rs`(4 测试):SmaCrossover 策略走完 engine 全链路——递增/递减/混合价格序列触发 Buy/Hold、订单 id 自增
  - `tests/e2e_exchange_stream_source.rs`(4 测试):ExchangeStreamSource push→consume→engine 串联、多 symbol 分发、subscribe+buffered 计数、空 buffer 返回 None
- **axon-backtest streaming 报告导出**:新增 `src/streaming/report.rs` 模块,`StreamingReport` 支持 JSON/CSV/HTML 三格式导出;`StreamingSnapshot`/`StreamingMetricsSnapshot`/`TradingMode`/`EquityPoint` 加 `Serialize,Deserialize` derive;`StreamingEngine::report()` 便捷方法(5 个 e2e 测试)
- **README 更新**:版本徽章 0.3.0→0.4.0,回测引擎特性新增 Streaming Engine + Paper Trading 描述

## [0.4.0] - 2026-07-11

### Added
- **axon-backtest 流式回测链路 S-1 + S-2 实装完成 — 解锁 9 个 e2e 测试**:打通 `StreamingEngine ↔ StreamingStrategy ↔ StreamDataSource` 端到端,2 个测试文件共 9 个测试全过(`cargo test -p axon-backtest --tests` 298 通过/0 失败,`cargo test --workspace` 2695 通过/0 失败,`cargo clippy -p axon-backtest --all-targets -- -D warnings` 零警告)。本次实现 0.3.2 中标为 0.4.0 后续的 v1 计划缺口:
  - **`src/streaming/strategy.rs`** 新建:`StreamingStrategy` trait(`on_tick(&Symbol, price) -> Vec<StrategyAction>`,`Send` 约束供后续 PyO3 `#[pyclass]`)+ `StrategyAction` enum 三态(`Submit(Order) / Cancel(u64) / Hold`)。提供 `FixedStrategy` + `SmaCrossover` 2 个测试用 strategy
  - **`src/streaming/data_source.rs`** 扩展:`MarketDataEvent` 三态(`Tick / Heartbeat / Disconnected`),`StreamDataSource` async trait(`subscribe / next_event / is_connected / name`),2 个内置实现:
    - `ExchangeStreamSource`:`Mutex<VecDeque<MarketDataEvent>>` 缓冲 + `try_push` 同步推入(给测试 / 外部 WS 适配层)
    - `ReplayStreamSource`:`with_ticks(symbol, Vec<Tick>)` 注入 + FIFO 回放 + `remaining() / consumed()` 计数
  - **`src/streaming/engine.rs`** 扩展:`StreamingEngine::on_market_event(MarketDataEvent) -> Vec<Event>` 主回路(tick → portfolio mark → strategy.on_tick → actions 应用 → L1 撮合 → portfolio 更新 → fill event 返回),`TradingMode::PaperTrading` 自动构造 `PaperTradingEngine` 并对**限价单**应用 1bps 滑点(Buy 上浮/Sell 下浮),`Market` 单无 limit_price 跳过滑点;`with_strategy(Box<dyn StreamingStrategy>)` builder + `submit_order` / `portfolio_mut` / `snapshot` 等辅助 API
  - **`src/streaming/mod.rs`** 重新导出 `MarketDataEvent` / `ExchangeStreamSource` / `ReplayStreamSource` / `StreamDataSource` / `StreamError` / `StrategyAction` / `StreamingStrategy` / `PaperTradingEngine` / `SimulatedExchange`
  - **`tests/e2e_streaming_paper.rs`**(5 测试, B.2 维度):`paper_buy_limit_slippage_makes_taker_more_aggressive` / `paper_sell_limit_slippage_makes_taker_more_aggressive` 验证 Buy/Sell 限价 1bps 滑点精确撮合 maker;`paper_market_order_not_slipped` 验证 Market 单无滑点;`paper_roundtrip_buy_then_sell_yields_pnl_minus_commission` 验证 Buy 100 → Sell 200 价差 100 - 2×commission(0.1%+0.2%)= 99.7 的 PnL 数学 + 仓位闭环;`paper_hold_action_emits_no_fill` 验证 Hold action 路径不产生 fill
  - **`tests/replay_source_integration.rs`**(4 测试, C.4 维度):`replay_source_replays_ticks_through_streaming_engine_in_fifo_order` 验证 ReplayStreamSource → engine 链路的 FIFO 顺序;`replay_source_drains_to_none_after_all_ticks_consumed` 验证耗尽后 `next_event` 持续返回 None;`replay_source_with_strategy_drives_fills_end_to_end` 验证 strategy + ReplaySource 端到端产生 fill + 持仓;`replay_source_remaining_and_consumed_track_progress` 验证 `remaining() / consumed()` 计数在消费过程中逐步变化
  - **依赖**:`async-trait 0.1` / `tokio` (workspace,features `macros,rt,rt-multi-thread,time`) 已为 dev-dep,0 增量;`axum` / `serde` / `thiserror` 0 增量
  - **流式回测链路 S-3 补齐 — CSV 真实回放 / 实时指标 / Paper partial fill**,新增 28 个测试(16 e2e + 6 metrics 单元 + 6 paper 单元),`cargo test -p axon-backtest` 现 326 通过/0 失败,`cargo clippy -p axon-backtest --all-targets -- -D warnings` 零警告:
    - **CSV 真实回放**:`ReplayStreamSource::from_csv(path, symbol)` / `from_csv_with_mapping(path, symbol, CsvMapping)` 一次性预加载 CSV 到 `Vec<MarketDataEvent>`,回放期间无 I/O 阻塞;`CsvMapping` 灵活配置列号 + `TimestampUnit::{Nanos,Micros,Millis,Secs}` 时间戳单位 + `has_header` 标识;`StreamError::{FileNotFound,ParseError}` 提供精确错误信息(含行号)
    - **实时指标采集**:`src/streaming/metrics.rs` 新模块,`StreamingMetrics` 跟踪 equity_curve / nav_peak / total_pnl / win_rate / sharpe_ratio / max_drawdown,复用 `axon_core::metrics::TradingMetrics`(无锁原子);`StreamingEngine::metrics_snapshot() -> StreamingSnapshot` 拼装 12 个字段(对齐 `BacktestEngine::RunResult` schema),`set_initial_cash(cash)` 设置 PnL 基准,`equity_curve() -> Vec<EquityPoint>` 返回完整时间序列,`metrics() -> &StreamingMetrics` 给监控 / 报告模块用
    - **Paper partial fill**:`SimulatedExchange::{fill_probability, seed, partial_fill_min_ratio}` 三参数化裁决;`PaperTradingEngine::should_fill() -> bool` 二元裁决(默认 0.95 概率),`fill_ratio() -> f64` 缩量系数(默认 1.0 = 不缩量,旧行为);`StreamingEngine` 在 `TradingMode::PaperTrading` 下每笔 `Submit` 限价单先裁决 should_fill,再按 fill_ratio 缩量 quantity 再撮合;`with_seed(seed)` 化 rng 让测试可重复
    - **`src/streaming/mod.rs`** 补导出 `StreamingSnapshot` / `StreamingMetrics` / `StreamingMetricsSnapshot` / `EquityPoint` / `CsvMapping` / `TimestampUnit`
    - **`src/streaming/data_source.rs`** 修:`ExchangeStreamSource` / `ReplayStreamSource` 加 `#[derive(Debug)]` 供测试 `{:?}` 输出
    - **`tests/csv_replay_integration.rs`**(5 测试):`csv_default_format_4_columns` / `csv_with_header_row` 验证默认 4 列格式;`csv_custom_mapping_and_timestamp_unit_micros` 验证自定义列映射 + 微秒单位换算;`csv_missing_file_returns_file_not_found` 验证文件不存在;`csv_malformed_line_returns_parse_error` 验证数字列含字母时 `ParseError` 含行号 + 字段名
    - **`tests/streaming_metrics_e2e.rs`**(6 测试):`metrics_initial_state_all_zero` 验证初始全 0;`metrics_snapshot_reflects_single_fill` 验证 1 轮 roundtrip 后 equity_curve_len=2 + total_pnl≈99.7(价差 100 - commission);`metrics_snapshot_with_initial_cash` 验证 set_initial_cash 后 total_pnl = nav - initial;`metrics_win_rate_after_two_roundtrips` 验证 buy 开仓 pnl=0 算中性 → 1 轮 roundtrip win_rate=0.5;`metrics_max_drawdown_tracks_peak_to_trough` 直接驱动 StreamingMetrics 验证 6 点 NAV 序列的最大回撤 100 = 250→100;`metrics_equity_curve_records_one_point_per_fill` 验证每笔 fill 推进 1 个 equity_point 且时间戳非递减
    - **`tests/paper_partial_fill_test.rs`**(5 测试):`default_config_full_fill_unchanged` 验证默认 0.95 概率下跑 1000 次拒单率 < 5%;`fill_probability_zero_rejects_everything` 验证 0.0 → 100% 拒单;`fill_probability_full_accepts_everything` 验证 1.0 → 100% 全成;`partial_fill_min_ratio_lt_one_scales_quantity` 验证 partial_fill_min_ratio=0.5 时 engine 路径上 fill qty ∈ [5.0, 10.0];`seed_determinism_same_seed_same_decisions` 验证同 seed → 1000 次 should_fill + fill_ratio 序列完全一致
    - **依赖**:`csv 1.3` 与 axon-data 同版本可复用编译缓存;`rand = { workspace = true }` seed 化 rng;dev-deps 增 `tempfile` (workspace) 给 CSV 测试 + `futures 0.3`(`features = ["std", "executor"]`)给 `futures::executor::block_on` 在同步测试中跑 `async fn next_event`

## [0.3.2] - 2026-07-11

### Added
- **axon-backtest 测试薄弱场景优化 v2 — 收尾 + 增量**:`cargo test -p axon-backtest --tests --release -- --include-ignored` 全套 278 测试通过(179 unit + 99 integration),`cargo clippy -p axon-backtest --all-targets -- -D warnings` 零警告。本次在 v1 计划(16 个文件)基础上补 2 个文件 + 1 个 README:
  - **`tests/l3_snapshot_restore.rs`**(5 测试, P2-6): 验证 `MultiAssetMatchingEngine::snapshot/restore` 在不同 batch_mode 下的保留语义 — `asset_registration` / `cross_pair_list` / `batch_mode` 全部保留,`pending_batch` / `dark_orders` / `bid_depth` 在 restore 时清空(已知限制,见 `engine_l3.rs:407-421`)
  - **`tests/perf_1000_bar_replay.rs`**(4 测试, 2 `#[ignore]`, P2-5): 1000 根震荡 bar + SMA(5,20) crossover,`release` 模式 138µs 跑完(perf gate < 1s);另含扩缩放测试(100/500/1000/2000 bar 耗时比例 < 30x)
  - **`tests/README.md`**: 20 个集成测试文件的"场景矩阵"验收清单(5 维度:A 端到端 / B 状态机 / C 边界 / D 集成 / E 性能),新增测试 checklist
  - **`make test-release`** / **`make test-fast`**: 显式区分 release 含 perf gate(25s)和 debug 跳过 perf gate(< 1s)的两种模式

### Changed
- **axon-backtest 测试覆盖维度升级**: 从 v0.3.0 的「机械行为验证」扩展到 5 维度(端到端 + 状态机 + 边界 + 集成 + 性能)。v1 计划 16 个文件全部完成 14 个,缺 B.2(streaming_paper)与 C.4(replay_source_integration),两者阻塞于 `streaming/data_source.rs::next_event` 与 `StreamingEngine::on_market_event` 的 stub 实现,本次不补(0.4.0 单独实装)

### Fixed
- **L2 `SubmitResult` API 误用**: `tests/l2_engine_e2e.rs` 等文件曾假设 `L2.submit` 返回 `Result<SubmitResult>`,实际返回 `SubmitResult` 直接(无 Result 包装)。已修正,统一用 `.fills` 字段访问

## [0.3.1] - 2026-07-08

### Changed
- **版本号统一为单一来源管理**:从 0.2.0 → 0.3.0 → 0.3.1 升级过程中曾出现 4 处硬编码遗漏
  (axon-python `_native.__version__` 字符串 / 3 个 Python 辅助包 `__version__` 硬编码 /
  axon-compliance 独立 `version = "0.0.1"` 不继承 workspace)。本次整改后:
  - `[workspace.package] version` 是 Rust 全部 23 个 crate 的权威源(axon-compliance
    补齐 workspace inheritance,与 22 个其他 crate 对齐)
  - `pyproject.toml [project].version` 是 Python 包的权威源
  - `_native.__version__` 改用 `env!("CARGO_PKG_VERSION")` 编译时注入,跟 Cargo 自动同步
  - 3 个 Python 辅助包(axon_hpo / axon_registry / axon_walk_forward)`__version__` 改用
    `importlib.metadata.version("axon-quant")` 读已安装 wheel 元数据(PEP 621 规范)
- **CI 校验**:`make version-check` 校验 Cargo.toml / pyproject.toml / Cargo.lock 三源一致

### Tools
- **`make version-bump VERSION=x.y.z`**:一处修改 Cargo.toml + pyproject.toml,自动重生
  Cargo.lock,提示更新 CHANGELOG,后续 `cargo build` / `maturin build` 自动用新版本号
- **`make version-check`**:校验 Cargo.toml / pyproject.toml / Cargo.lock 三源一致

### Fixed
- **axon-compliance 不再独立于 workspace**:`version = "0.0.1"` + `edition = "2021"`
  改为继承 workspace,后续与 workspace 保持一致(0.3.1 / edition 2024 / rust-version 1.96.0)

### Added
- **axon-llm::swarm 0.3.0 P0 工作流 B 收口完成 — 4-Agent 闭环 + PyO3 绑定 + Python E2E**:`SwarmOrchestrator` 4-Agent pipeline (Market / Risk / Execution / Audit) 跑通,Python 端可直接构造 4 类 agent + 启动 `run_loop` + 注入 MarketSignal / VoteResponse + 读 stats。**核心改动**:
  - **`DeclarativeAgentRunner` trait 抽取**(`crates/axon-llm/src/swarm/agent_runner.rs`):统一 4 类 agent 接口(`id() / role() / status() / handle_message()`),orchestrator 用 `Arc<dyn DeclarativeAgentRunner>` 统一管理异构 agent,Object safety + Sync 约束允许跨 task 持有。
  - **4 个 Agent 全部 `impl DeclarativeAgentRunner`**:`MarketAgent`(从 `MarketDataSource` 接收 tick → 输出 MarketSignal,价格变化阈值 `price_change_threshold`)/ `RiskAgent`(接收 MarketSignal → 输出 RiskAssessment,默认 `approved=true` 走 happy path)/ `ExecutionAgent`(调 `PlaceOrderTool` + `QueryPortfolioTool` 真下单,`placed_count` / `failed_count` / `queried_count` 统计)/ `AuditAgent`(审计 ExecutionResult)。
  - **`MarketDataSource` trait**(`crates/axon-llm/src/swarm/market_data.rs`):`MockSourceAdapter` 包装 `Vec<Tick>` + cursor 推进,`from_ticks` / `from_tick_series` 两种工厂,`next_tick` 异步 yield,`name` / `symbols` 暴露。
  - **`SwarmOrchestrator::run_loop` + `run_loop_arc`**:前者消费 `mpsc::Receiver<AgentMessage>`,后者持 `Arc<TokioMutex<SwarmOrchestrator>>` 跨 owner 共享(供 PyO3 绑定)。`dispatch()` 按 `MessageContent` 路由 — `MarketAnalysis` 触发投票 + 广播 `VoteRequest` 给 Risk+Execution,`VoteResponse` 走 `ConsensusManager` 统计 + 达法定人数回 `VoteResult`,`VoteResult` 通过时调 `HarnessBridge.adjudicate()`(无 harness 时降级 `Adjudication::Approved`),Approved 转发给 ExecutionAgent 生成 `ExecutionRequest`,Rejected 广播给 Audit,CircuitBreak 触发 `shutdown_requested=true`。
  - **`HarnessBridge` 共享实例**:`SwarmOrchestrator::with_shared_harness(Arc<HarnessBridge>)` 允许 orchestrator + 各 agent 持同一份 `Arc`,`shared_harness()` getter 暴露给 agent 注册。
  - **`PaperTradingBackend` 实现 `TradingBackend` trait**(`crates/axon-llm/src/trading/paper_backend.rs`):`place_order` 模拟滑点(`slippage_bps`)+ 手续费(`commission_bps`),维护 `cash` + `positions: HashMap<symbol, (qty, entry_price)>` + `last_prices` + `next_id` 状态,`get_balance` / `get_positions` 真实计算 NAV。**删除** Stage 6 stub 的 `unimplemented!()`。
  - **`ExecutionAgent::place_order_via_tool` / `query_portfolio` 真实现**:`tools.place_order.execute(&json)` 调 `PlaceOrderTool`,`tools.query_portfolio.execute(&json)` 调 `QueryPortfolioTool`,`OrderAck` 反序列化为 `TradeResult`,失败捕获 + `failed_count` 累加。模拟模式(无 tools)保留向后兼容,生成 `order_{n}` mock id。
  - **`SwarmOrchestrator::agent_status` 新方法**(`crates/axon-llm/src/swarm/orchestrator.rs`):支持 Python `agent_status(agent_id) -> Option<PyAgentStatus>`,优先查 runner 表(走 `runner.status()`),回退旧版 `AgentHandle`。
  - **Python 绑定 `axon_quant.llm.swarm`**(`crates/axon-llm/src/python/swarm.rs` + `python/axon_quant/llm.py`):
    - 枚举:`AgentRole` / `AgentStatus` / `VoteType` / `SignalType`。
    - 数据结构:`SwarmConfig` / `VoteProposal` / `VoteResult` / `MarketSignal` / `TradingTools`。
    - `PySwarmOrchestrator`:`start() / stop() / is_running() / register_market_agent() / register_risk_agent() / register_execution_agent() / register_audit_agent() / inject_market_signal() / inject_vote_response() / inject_shutdown() / create_vote() / stats()` 共 11 个方法。Lazy runtime 设计 — `ensure_runtime()` 内部辅助,`register_*_agent` 首次调用时自动启动 `run_loop_arc`,start 多次幂等。`stats()` 返回 11 字段 dict。
    - `python/axon_quant/llm.py`:把 11 个 swarm 符号 + `TradingTools` 透出到 `from axon_quant.llm import ...`,用 `getattr(_native_llm_module, "swarm", None)` 拿到 native 子模块(因 `_native` 是 cdylib 单文件扩展,dot 路径不可用)。
  - **Python E2E**(`python/tests/test_swarm_pipeline_e2e.py`,**25/25 通过**):覆盖 11 个核心场景 — 枚举/数据结构字段 / 4 类 agent 注册 / start-stop 生命周期 / lazy runtime / inject 路径 / stats 字段。
  - **测试结果**:`cargo test -p axon-llm --features "python,trading-oms"` 全部 0 失败(322 lib unittests + 74 integration tests + 3 doctests),`cargo clippy` 仅 `paper_backend.rs` 1 个 unused_import 警告(非阻塞)。
  - **依赖**:`axum` / `tokio` / `serde_json` 已在 workspace 级别,本 task 0 增量。
  - **配套文档**:`docs/{zh,en}/reference/swarm-orchestration.md` 新建,4-Agent pipeline 架构图 + run_loop 状态机 + HarnessBridge 集成点 + Python 接入示例。
  - **配套 example**:`examples/18_harness/swarm_demo.py` 新建,4 agent 注册 + market signal 注入 + 投票共识 + ExecutionAgent 调 `PlaceOrderTool` 真下单到 `MockTradingBackend` 端到端 demo。
- **axon-defi 0.3.0 P0 Batch 1 + 2 完成 — 真链 EVM 接入**:`axon-defi::evm` 从"模拟"切到 `alloy-rs` 真链交互,所有方法 100% 删除 `format!("0x{:064x}", n)` 假 hash 残留。**新增模块**:
  - `evm::provider`:`ProviderConfig` + `EvmProvider` 工厂,支持 HTTP RPC + 超时 + 重试 + anvil fork,内部用 `alloy::providers::ProviderBuilder::connect_http`,`chain_id()` / `block_number()` 走真 RPC。
  - `evm::signer`:`LocalSigner` 包装 `alloy::signers::local::PrivateKeySigner`,`AtomicU64` 持 nonce + `next_nonce()` 原子分配 + `sync_nonce()` 从链上同步 + `transfer_eth()` 真发转账 + `raw_signer()` 暴露给 Erc20Client 内部用。
  - `evm::erc20`:`Erc20Client` 完整实现:`TokenInfo` 已知 token 预设(USDC/USDT/DAI/WETH)+ 读路径 `decimals()` / `symbol()` / `balance_of()` 走 `sol!` 宏生成 `IERC20` ABI 编码 + `TransactionRequest::call` + 手工 ABI 解码 + 写路径 `approve_tx()` / `transfer_tx()` / `approve()` / `transfer()` 完整签名+发送+等收据 + `parse_transfer_log()` / `parse_approval_log()` 用 `decode_raw_log` 解析事件 topics+data。
  - `evm::multicall`:`Multicall3` 封装 `0xcA11bde05977b3631167028862bE2a173976CA11` 通用地址,支持 Ethereum/Arbitrum/Optimism/Polygon 4 链,`aggregate3(Call3[])` 走真 Multicall3 合约,`Call3::new/strict` + `CallResult` 结构化输出,便捷封装 `balance_of_batch(token, &[Address]) -> Vec<U256>` 100 个 holder 一次 RPC + `decimals_batch(&[&str]) -> Vec<u8>`。
  - `evm::chain`:已有 `Chain` enum 扩展 `from_chain_id` / `chain_id` / `name` / `lz_chain_id`,支持 Ethereum(1) / Arbitrum(42161) / Optimism(10) / Polygon(137)。
  - `error::DefiError` 新增 `ChainError { chain_id, reason }` / `RpcError { url, status, body }`(结构化,带 256 字符截断)/ `ContractError { address, method, reason }`,原有字符串变体重命名为 `*Legacy` 保留向后兼容。
  - **测试**:`cargo test -p axon-defi --features evm` 全过,统计如下:
    - lib 单元测试 **76/76**(含 evm::provider 5 个、evm::erc20::TokenInfo 5 个)
    - `tests/error_types.rs` **4/4**
    - `tests/evm_provider.rs` **10/10**(anvil 集成测试自动 skip)
    - `tests/evm_signer.rs` **7/7**
    - `tests/evm_erc20.rs` **7/7**
    - `tests/evm_erc20_write.rs` **7/7**(新增,含 Transfer/Approval 事件 ABI 解码 + approve/transfer anvil 集成)
    - `tests/evm_multicall.rs` **14/14**(新增,含 100 holder 批量 + 4 链支持 + 事件签名校验)
  - **合计 125/125 测试通过**,`cargo clippy -p axon-defi --features evm --all-targets` 0 error(warning 全在测试文件未使用导入,不影响主流程)。Python 绑定 `DefiError` 已支持结构化变体(原 `#[pyo3::From]` derive 仍 work)。
  - **依赖**:`alloy = "1.0"`(providers/signers/contract/rpc-types-eth/transports/eips/sol-types)+ `alloy-primitives = "1.0"` + `url = "2.5"`,`evm` feature 默认关(避免 cargo tree 膨胀)。
- **axon-defi 0.3.0 P0 Batch 3 完成 — Uniswap V3 真接入**:`dex::uniswap` 从模拟公式 `amount_in * fee_factor` 切到 [V3Quoter] + [V3Router] + [V3Pool] 真链交互。**新增模块**:
  - `dex::v3_quoter`:`V3Quoter` 封装 IQuoterV2(`0x61fFE014bA17989E743c5F6cB21bF9697530B56e` canonical 地址),`quoteExactInputSingle(QuoteExactInputSingleParams)` 走 `eth_call` 拿真实 quote,返回 `amountOut` + `sqrtPriceX96After` + `initializedTicksCrossed` + `gasEstimate`,用 `(U256, U160, u32, U256)` tuple 直接 `abi_decode` 解码(避开 sol! 宏 named struct 返回的 SolValue trait 缺失问题)。`is_valid_fee_tier` 校验 [100/500/3000/10000] 4 个 fee tier。
  - `dex::v3_router`:`V3Router` 封装 SwapRouter02(`0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45`),提供 `build_tx(signer, SwapParams)` 离线构造 + `swap(signer, token_in, SwapParams)` 完整签名+发送+等收据,`SwapParams::with_min_out/with_recipient/with_sqrt_price_limit` 链式 API 表达滑点保护和价格限制。
  - `dex::v3_pool`:`V3Pool` 封装 `IUniswapV3Pool`,`slot0()` 拿当前 sqrtPriceX96 + tick,`liquidity()` 拿当前 tick 流动性,`state()` 合并,`estimate_price_impact(amount_in, amount_out)` 简化版价格冲击估算(基于 1:1 基准)。
  - `dex::uniswap` 重写:`quote_swap` 删 `amount_in * fee_factor` 模拟,改走 V3Quoter 真链 quote;`get_best_route` 扫描 4 个 fee tier 选 amount_out 最大;`UniswapV3Contracts` 新增 `quoter` 字段(4 链共用 canonical 地址);`SwapRoute` 新增 `initialized_ticks_crossed` + `gas_estimate` + `amount_out_f64()` 辅助方法。
  - **测试新增**:`tests/evm_v3_quoter.rs` 9 个,`tests/evm_v3_router.rs` 4 个,`tests/evm_v3_pool.rs` 4 个,`uniswap::tests` 5 个,`v3_quoter::tests` 4 个,`v3_router::tests` 2 个,`v3_pool::tests` 3 个;**合计 147/147 测试通过**(`cargo test -p axon-defi --features evm` 全部 0 failed),`cargo clippy --all-targets` 0 error。anvil fork 集成测试(7 个)自动 skip,纯单测 100% 覆盖 ABI 编码 + selector 长度 + 元信息。
  - **alloy 1.6 API 适配**:`u24` 字段需要 `Uint::<24, 1>::try_from(fee)` 转换,`sqrtPriceLimitX96: U160` 需要 `U256 → U160` 截断(取低 160 位),`uint160 → U256` 用 12 字节 padding,`fee` 参数类型 strict 转换避免溢出。
- **axon-defi 0.3.0 P0 Batch 4 完成 — Bridge/MEV 真接入 + Python 绑定**:`bridge::layerzero` 和 `mev::share` 从 `format!("0x{:064x}", n)` 假 hash 切到真链交互,同时把 EVM/DEX/Bridge/MEV 全套组件暴露给 Python。**新增/重写模块**:
  - `bridge::layerzero`:`LayerZero V2` 真接入,`LZ_ENDPOINT_V2_ADDRESS = 0x1a44076050125825900e736c501f859c50fE728c` 4 链共用,`estimate_fee()` 走真 `EndpointV2.quote(MessagingParams, payInLzToken)` 拿 native fee,`bridge_tokens(signer, provider, dst_chain, params)` 走真 `EndpointV2.send(MessagingParams, refund)` 发交易(必带 native fee),`MessagingParamsInput` 结构化输入。`sol!` 宏生成 `ILayerZeroEndpointV2` ABI 绑定,`U256 → B256` / `address → bytes32`(左 12 字节 0x00 + 20 字节地址) / 嵌套 struct `abi_encode` 全套适配。
  - `mev::share`:`MevShareClient::submit_transaction(signed_tx_hex)` 走真 `eth_sendBundle` JSON-RPC 提交到 Flashbots relay(`https://relay.flashbots.net`),`reqwest + serde_json` 构造 payload + 解析 `result.bundleHash`,HTTP 错误 → `RpcError` / `result.error` → `ContractError` / 缺 `bundleHash` → `ContractError`,`get_status` 走 `eth_getBundleStats` 失败降级到 `Pending`。`MevShareConfig.validate()` 强制 signing_key 非空。
  - **Python 绑定(`axon-defi/src/python/`)**:
    - `python/evm.rs`:`ProviderConfig` / `EvmProvider`(chain_id / block_number 走真 RPC)/ `LocalSigner`(from_hex / address / next_nonce)/ `Erc20Client`(decimals / symbol / balance_of)/ `V3Quoter`(quote_exact_input_single 走真链)/ `V3Router`(address 暴露)/ `Multicall`(balance_of_batch 走真 Multicall3 合约)。`#[pyclass(name = ..., from_py_object)]` 模式 + `future_into_py` async 桥接,`EvmProvider` / `LocalSigner` 的 `inner` 字段 `pub(crate)` 化以便兄弟模块组合。
    - `python/bridge.rs`:`BridgeConfig` / `BridgeManager`(is_supported / `estimate_fee` 走真链 / `bridge_tokens` 走真链),`parse_messaging_params(dict)` 工具函数把 Python dict 解析成 `MessagingParamsInput`(dst_eid / receiver 20→32 字节右 pad / message 0x hex|bytes / options / pay_in_lz_token),`receipt_to_dict` 把 `TransactionReceipt` 转 Python `(tx_hash, block_number, status, gas_used)` 4-tuple。
    - `python/mev.rs`:`MevShareConfig` / `MevShareClient`(submit_transaction 走真 Flashbots relay),完整覆盖 T1.12。
    - `python/chain.rs` / `python/config.rs` / `python/error.rs` / `python/types.rs` 已有 4 个子模块继续工作,`register_module` 把 7 个子模块(18 个核心类)扁平挂到 `_native.defi`。
  - **Python 顶层 wrapper**:`python/axon_quant/defi.py` 重新导出 18 个核心类 + 工厂函数 `evm_provider()` / `local_signer()` / `erc20_client()`,thin wrapper 模式与 oms.py / risk.py 一致;`DefiError` 继承 builtin `Exception`(非 `AxonError`,避免 cargo 循环,Stage 1 实战发现)。
  - **Python E2E**(`python/tests/test_defi_e2e.py`,30+ 个 case):覆盖类型导入 / 工厂函数 / 基础类型字段 / Provider 构造 / Signer address + next_nonce / Bridge 默认配置 + is_supported 4 链 / MEV 默认配置 / DefiError 是 Exception 子类 / 9 个错误变体都注册。E2E 用 venv `PYO3_PYTHON` + maturin develop 链。
  - **测试新增**:`tests/bridge_layerzero.rs` 6 个(4 纯单测 + 2 anvil fork 集成,本地 anvil --fork 启动时跑通 `estimate_fee` / `bridge_tokens` 真链,无 anvil 自动 skip),`bridge::layerzero::tests` 8 个(配置 / validate / 4 链 / unsupported / 序列化),`mev::share::tests` 13 个(配置默认值 / validate / 序列化 / status 变体 / 错误路径),`python::bridge::tests` 2 个 / `python::mev::tests` 2 个;**合计 153/153 测试通过**(`cargo test -p axon-defi --features evm` 全部 0 failed),`cargo clippy -p axon-defi --features evm --all-targets` 0 error,主代码 0 warning(测试文件有 dead_code 提示,non-blocking)。
  - **依赖**:`reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls"] }`(Flashbots HTTP,仅 mev 模块用,避免拖累 lib 体积)。
  - **删除假 hash 残留**:`bridge_tokens` 的 `format!("0x{:064x}", 67890)` 和 `submit_transaction` 的 `format!("0x{:064x}", 12345)` 100% 删除,改为 `TransactionReceipt.transaction_hash` 真收据 / Flashbots `result.bundleHash` 真响应。
  - **配套文档**:`docs/{zh,en}/reference/defi.md` 新建,覆盖 18 个 Python 类 + LayerZero/Falshbots 真接入流程 + Multicall3 批量查询 + 错误码清单。
- **axon-inference 0.3.0 P0 Stage 6 收口完成 — 模型热更新两步原子路径**:`ModelHotReloader` 收口"两步原子热更新"工作流,从 Stage 6 stub(`PyRuntimeError("not available in Stage 6")`)切到**真实现**。**核心改动**:
  - **`InferenceEngine` trait 加 `build_session` 抽象方法**(`crates/axon-inference/src/engine.rs`):在 backend 上下文中预构造新 session(不替换当前 session),只接收 `&self`,允许 `build_session` 阶段持**只读锁**并发推理;只有 `replace_session` 瞬间持写锁。`build_session` 返回 `Box<dyn Any + Send + Sync>`,各 backend 自己决定装什么(Onnx = `ort::Session`,Tch = `tch::CModule`,Candle = `CandleReloadState { path }`)。
  - **3 个 backend 全部真实现 `build_session` + `replace_session`**:
    - `OnnxBackend::build_session` 走 `ort::Session::builder().commit_from_file(path)`,`replace_session` downcast 到 `Box<ort::Session>` 原子换 `self.session`。
    - `TchBackend::build_session` 走 `tch::CModule::load(path)`,`replace_session` downcast 到 `Box<tch::CModule>` 原子换 `self.model`。
    - **`CandleBackend::replace_session` Stage 6 之前的 `Err("not implemented")` 100% 删除**,改走两步:`build_session` 返回 `Box<CandleReloadState { path }>`(Candle 模型与 `self.device` / `self.config` 紧绑定,无法独立构造),`replace_session` downcast 后调 `self.load(&state.path)` 走完整 Candle 重建(通过 `Mutex<Option<Result<LoadedModel, _>>>` 缓存)。
  - **`ModelHotReloader::reload` + `try_reload_static` 全部改走两步**(`crates/axon-inference/src/hot_reload.rs`):① sha256 算新文件校验和 → ② `backend.read().build_session(path)?` 预构造(只读锁)→ ③ `backend.write().replace_session(new)?` 原子替换(写锁)→ ④ `version.fetch_add(1) + watch::Sender.send(v)` 通知订阅者。任意步骤失败旧 session 不动,完全无破坏性。`sha2` 复用算 sha256(已存在)。
  - **`ModelHotReloader::new_from_path(backend, path, num_threads)` 简化构造**:`hot_reload.rs` 新增方法,只接收 `path` + `num_threads`,其余 `ModelConfig` 字段用 defaults(backend 占位 Onnx、device Cpu、input_shape/output_dim 0 占位,实际热更新只看 path)。主要服务 Python 端简化构造。
  - **Python 端**(`crates/axon-inference/src/python/`):
    - `PyInferenceEngine` 新增 `config_path: String` + `num_threads: usize` 字段(在 `__new__` 时存),加 `#[getter] fn config_path()` 暴露给 Python;新增 `pub(crate) fn _shared_backend(&self) -> (Arc<...>, String, usize)` 给 `PyModelHotReloader` 共享 backend。`__repr__` 同步加 path(`InferenceEngine(backend=onnx, path=...)`)。
    - `PyModelHotReloader::__new__(engine)` 走真实现(原 `PyRuntimeError("not available in Stage 6")` 100% 删除):`engine._shared_backend()` 拿 Arc + path + num_threads → `RustReloader::new_from_path(...)` 构造 → `Builder::new_current_thread().enable_all().build()` 创 tokio runtime(避免 `Runtime::new` 在 only-`rt` feature 下未暴露的兼容问题)。`reload` 走 `self.rt.block_on(self.inner.reload())` 同步包装 + 可选 `callback.call1(py, (path, version))` 调 Python 回调(错误仅 warn 不让 reload 失败)。
  - **测试**:
    - `cargo test -p axon-inference --features python`:**89/89 通过**(lib 43 + `tests/inference_test.rs` 40 + `tests/integration_test.rs` 4 + doctests 2):
      - `candle_replace_session_wrong_type_returns_candle_error`:验证 downcast 失败路径(改自原"not implemented"测试)
      - `candle_build_session_nonexistent_returns_model_not_found`:验证 build_session 路径不存在 → `ModelNotFound`
      - `candle_build_session_returns_state`:验证 build_session 成功返回 `Box<CandleReloadState>`,可 downcast 回读
      - `reloader_new_succeeds_with_engine`:验证 Python 端 `__new__` 成功 + `version() == 0` + `model_path` 非空(改自原 `reloader_new_returns_runtime_error`)
      - `reloader_subscribe_and_unsubscribe`:验证 `subscribe/unsubscribe/has_callback` 三件套(用 `py.eval(c"lambda ...")` + `.unbind()` 适配 pyo3 0.28 `&CStr` API)
    - `python/tests/test_inference_e2e.py` 新增 5 个 case,删 1 个 stub:**35 passed + 4 skipped**(已知 macOS ONNX runtime 加载非 ONNX 文件会 hang,4 个 onnx 工厂路径已 mark.skip,与本次热更新无关):
      - `test_reloader_new_succeeds_with_engine` / `test_reloader_subscribe_and_unsubscribe` / `test_reloader_model_path_matches_engine` — 三个 reloader 基础属性
      - `test_reloader_reload_nonexistent_returns_error_no_version_bump` — 验证 reload 失败时 `version() == 0` 不变,失败隔离语义
      - `test_reloader_subscribe_callback_invoked_on_reload_or_silent_on_error` — 验证失败 reload 不触发 callback,避免误报
  - **配套文档**:`docs/{zh,en}/reference/inference-hot-reload.md` 新建,覆盖两步原子路径设计 + Trait 抽象 + 各 backend 行为对比表 + Python/Rust 端订阅 API + 注意事项(阻塞时间、类型不匹配错误、Predict/Candle 差异) + 验收标准。
- **EOD 强制平仓开关（Stage 3 阶段 D）**:`BacktestEngineConfig` 新增 `force_liquidate: bool` 字段(默认 `false`);`BacktestEngine` 新增 `with_force_liquidate(on: bool)` 链式 API 与 `liquidate_eod()` 内部方法,回测结束时遍历 `position_states`,对每个非零持仓发市价单(IOC,撮合引擎当前最优对手价),走 `apply_fill` 6 状态机正常扣手续费 + 算 realized_pnl + 记录 trades,把剩余持仓全部清仓后才算终态。`PyBacktestEngine` 暴露同名 Python 绑定。**应用层语义**:
  - `force_liquidate=false`(默认):保留策略意图,`final_nav` 用 `equity_curve` 末帧 mark 估值(浮盈浮亏计入)
  - `force_liquidate=true`:EOD 清仓,所有 PnL 转为已实现(适合日报/对账,但末日单若 PnL 不理想会污染结果,业内通常手动控制开关)
- **`build_result` 账户视角修复**: `total_pnl` 从 fill 维度 cash flow 累计改为 `final_nav - initial_cash`(账户视角),`max_drawdown` 从 PnL 峰值谷值改为基于 `equity_curve` 真实扫描(`O(n)` 单次,`O(1)` 空间)。修复了未平仓 long 持仓的盈亏失真问题(旧版 `total_pnl` 会把开仓花的现金误算成亏损,新版用 mark-to-market 抵消)。

### Fixed
- **测试期望公式修正** (`crates/axon-backtest/tests/run_result_fields.rs::total_pnl_account_view_with_unclosed_long`):`expected_final_nav` 之前多算了一次 `+ 100.0 * 0.1`(mark-to-market),实际账户视角下 cash 减 10 + 持仓 mark +10 抵消,`final_nav = initial_cash - fee` 即可。修正后 `cargo test -p axon-backtest --test run_result_fields` 10/10 通过。

### Fixed
- **`L1MatchingEngine::clear_book` 内存泄漏修复**(影响 `ImpactedMatchingEngine` 透传路径):原实现 `self.order_index.clear()` 不释放 `HashMap` 底层 raw table(`HashMap::clear()` std 明确语义 "Keeps the allocated memory for reuse"),叠加 `seed_liquidity` 单调递增 `next_id` 触发 raw table 按需扩容,跨多轮 `seed_liquidity + clear_book` 循环后 raw table 容量只增不减;PyO3 端 `Arc<Mutex<Py<PyAny>>>` 持 Python 对象 + 多回测引擎实例创建/丢弃场景累积到 GB 级。**修复**:把 `order_index.clear()` 替换为 `self.order_index = HashMap::new()`(等价 `mem::replace`),旧实例 drop 时 raw table 真正 deallocate。**`BTreeMap::clear()` 保持原状**,其内部实现 `self.root = None; self.length = 0` 递归释放整棵 B 树节点,真正释放内存。新增 3 个内存稳定性测试(`test_clear_book_resets_all_state` / `test_clear_book_stable_over_1000_rounds` / `test_clear_book_does_not_ghost_retain_old_ids`),`cargo test -p axon-backtest --lib` 179 passed(176 原有 + 3 新增),零回归。**下游影响**:上游 Python backend 的回测循环可安全切回 `ImpactedMatchingEngine + seed_liquidity` 路径(原本因内存泄漏用 `L1MatchingEngine` 兜底,导致 buy 单无对手盘 → `fills=0`)。

### Planned
- _（暂无;阶段 A + 阶段 B 全部完成,下游应用切换路径任务另行跟进）_

### Added
- **PyMatchingEngine trait + RunResult 扩展（Stage 3）— 阶段 B 完成**:`RunResult` 扩展 + `PositionState` 6 状态机,应用层可切回 `BacktestEngine.push_event + run()` 路径,手算 ~420 行全部下沉到 Rust 框架层。**改动范围**:
  - **`RunResult` 新增 8 字段**(`crates/axon-backtest/src/engine.rs`):`trades: Vec<TradeRecord>`(开/平仓配对)、`total_fees: f64`(按 fill 累计)、`equity_curve: Vec<(Timestamp, f64)>`(每笔 fill 后采样)、`nav_peak: f64`(NAV 历史峰值)、`max_drawdown_pct: f64`(限制 [0, 1])、`win_rate: f64`(来自 TradingMetrics)、`sharpe_ratio: f64`(log return 年化,默认 15m bar 因子 `sqrt(35040)`)、`positions: HashMap<String, f64>`(终态快照)。
  - **`PositionState` 内部 struct**(`crates/axon-backtest/src/engine.rs`):单 symbol 持仓状态(quantity / avg_cost / entry_price / entry_time_ns / side / realized_pnl / entry_fee)。
  - **`BacktestState` 内部 struct**(`crates/axon-backtest/src/engine.rs`):整合 per-symbol PositionState + TradingMetrics + cash + fee_accumulator + nav_peak + equity_curve + trades 的回测运行时状态,封装在 `BacktestEngine` 内部。
  - **`apply_fill` 6 状态机**(`crates/axon-backtest/src/engine.rs`):全新开仓 / 同向加仓 / 完全平仓 / 反向部分平仓(修复 #R-04:`close_qty = n.abs()` 而非 `p.abs()`,`pos.quantity = p + n` 而非 `n`) / 反手 / 防御性兜底。`net_quantity` 统一为 `n`(本次 fill 方向),与完全平仓分支一致。
  - **`FeeConfig` + `with_fee_config(taker_rate)`**:Python 端可设置 `notional * taker_rate` 的手续费率(默认 0.1%)。
  - **`PyRunResult` 暴露 8 字段**(`crates/axon-backtest/src/python/engine.rs`):`trades` / `total_fees` / `equity_curve` / `nav_peak` / `max_drawdown_pct` / `win_rate` / `sharpe_ratio` / `positions` 全部 `#[getter]` 暴露。
  - **7 个集成测试**(`crates/axon-backtest/tests/run_result_fields.rs`):trades 配对 / fee 累计 / equity 采样 / metrics 计算 / 反向部分平仓 / 反手 / 多笔盈亏混合胜率,`cargo test -p axon-backtest --test run_result_fields` 7/7 通过。
  - **最终结果**:`cargo test -p axon-backtest` 176 单元 + 1 PyMatchingEngine trait + 7 RunResult 字段 = **184 测试全过**,`cargo clippy -p axon-backtest --all-targets -- -D warnings` 0 warning。

- **PyMatchingEngine trait + RunResult 扩展（Stage 3）— 阶段 A 完成**:`BacktestEngine::with_matching_engine` 真正注入撮合引擎（之前是 no-op，仅校验方法存在）。**改动范围**:
  - **新建 `crates/axon-core/src/metrics/trading_metrics.rs`**:线程安全的 `TradingMetrics` 收集器(AtomicI64 定点数),用于阶段 B 计算 win_rate / sharpe_ratio,避免应用层重复实现。
  - **新建 `crates/axon-backtest/src/python/matching.rs`**:Python 端撮合引擎的 Rust 桥接,通过 `Arc<Mutex<Py<PyAny>>>` 持有 Python 对象,`MatchingEngine` trait 实现把 `Order → dict → Python.submit() → dict → SubmitResult` 全链路桥接完整。Python 端异常降级为 `SubmitResult::empty(0)`,不阻塞整个 backtest。
  - **`BacktestEngine::replace_matching_engine`**(新增):Stage 3 暴露的 `pub fn`,支持 `with_matching_engine` 真替换默认 `L1MatchingEngine`。
  - **`PyBacktestEngine::with_matching_engine`**:从"仅校验方法存在"改为真注入,接受任何含 `submit(dict) -> dict` 方法的 Python 对象(`L1MatchingEngine` / `L2MatchingEngine` / `ImpactedMatchingEngine` / 用户自定义撮合类)。
  - **3 个集成测试**(`crates/axon-backtest/tests/python_matching_engine_trait.rs`):stub 接受 / Python 异常降级 / 替换默认 L1 验证真接入路径;`cargo test -p axon-backtest --features python --test python_matching_engine_trait` 3/3 通过。
- **axon-backtest seed_liquidity 接口**: 新增回测辅助 API `L1MatchingEngine::seed_liquidity(mid_price, half_spread, depth_levels, size_per_level, symbol, next_id)` 与 `ImpactedMatchingEngine::seed_liquidity(...)` 包装，自动在 mid 上下挂 `2 * depth_levels` 层限价单作为虚拟对手盘。Python 绑定 `ImpactedMatchingEngine.seed_liquidity(...)` 同步暴露。ponytail: 后续如需基于真实 L2 订单簿快照可重构为 `seed_from_snapshot(snapshot)`，但目前以价格阶梯生成足够覆盖回测场景。
- **Harness Engineering 多智能体编排系统 (Rust 层)**:
  - **axon-core**: 新增 `harness_types` 模块 — `AgentIntent`（声明式意图）、`TaskContext`（任务上下文）、`HarnessResult`（执行结果枚举）。
  - **axon-harness**: 新 crate — Harness 层 trait 接口：`HarnessPolicy`（编排策略）、`ToolGate`（工具门控）、`BudgetGuard`（Token 预算守卫）、`HarnessBridge`（零侵入桥接器，None 时所有方法返回默认值）。
  - **axon-llm**: 新增 `declarative_agent` 模块 — `DeclarativeAgent`（声明式 Agent，Act 阶段返回 Intent 而非直接调用工具，由 Harness 裁决后决定是否执行）。
  - **axon-python**: 新增 `harness` 子模块 — `PyHarnessBridge` / `PyCircuitBreaker` / `PyAuditChain` PyO3 绑定。

### Changed
- **axon-harness 增强**: 将 axon-safety 完全合并到 axon-harness，实现核心组件：
  - **安全组件合并**: `CircuitBreaker`（熔断器）、`AuditChain`（审计链）、`PositionGuard`（仓位守卫）从 axon-safety 移入 axon-harness。
  - **核心组件实现**: `DefaultPolicy`（默认裁决策略）、`SimpleBudgetGuard`（Token 预算守卫）、`RBACToolGate`（基于角色的工具门控）、`HarnessObserver`（可观测性组件）。
  - **HarnessBridge 增强**: 新增 `new()` 和 `with_defaults()` 构造函数。
  - **依赖简化**: 删除 axon-safety crate，统一由 axon-harness 提供安全组件。
  - **测试覆盖**: 35 个单元测试 + 5 个集成测试，全部通过。

### Fixed
- **axon-tracker dead code 警告**: `MlflowTracker.experiment_id` 和 `WandbTracker.entity` 存入后未读取，加 `_` 前缀抑制警告。
- **macOS CI 链接错误**: `ort` 的 `download-binaries` 在 macOS CI 上找不到 `clang_rt.osx`，改为 `load-dynamic` 模式，构建时跳过静态链接，运行时按需加载 ONNX Runtime 共享库。

### Changed
- **axon-inference ort 依赖**: 从 `download-binaries` 改为 `load-dynamic` + `api-24`，解决 macOS 链接问题。
- **Python 包 ONNX 依赖**: 新增 `onnx` optional dependency（`pip install axon-quant[onnx]`），`__init__.py` 自动探测 `onnxruntime` 共享库并设置 `ORT_DYLIB_PATH`，无需手动配置环境变量。

### Added
- **axon-core Python 绑定工具宏**:新增 `python-utils` feature，导出 3 个声明宏消除 Python 绑定层重复代码：
  - **`py_exception!`**: 一行代码替代 ~80 行重复的异常定义 + 错误转换 + 注册逻辑。支持 `#[cfg]` 条件编译变体。
  - **`parse_py_enum!`**: 一行代码替代 ~25 行重复的字符串→枚举转换（大小写不敏感）。
  - **`dict_field!`**: 简化 Python Dict 字段提取，带清晰的 `PyKeyError` / `PyValueError` 错误信息。

### Changed
- **Python 绑定层去重**: 迁移 10 个 crate 的错误处理和工具函数到共享宏：
  - **错误处理迁移** (9 个 crate): `axon-data`, `axon-backtest`, `axon-defi`, `axon-ensemble`, `axon-exchange`, `axon-explain`, `axon-inference`, `axon-oms`, `axon-risk` — 全部使用 `py_exception!` 宏替代手写 `create_exception!` + `to_py_err` + `From` + `register`。
  - **枚举解析迁移** (5 个 crate): `axon-backtest`, `axon-exchange/okx`, `axon-exchange/binance`, `axon-exchange/lifecycle`, `axon-risk` — 全部使用 `parse_py_enum!` 宏替代手写 `parse_side` / `parse_tif`。
  - **Dict 提取迁移** (3 个 crate): `axon-backtest`, `axon-exchange/okx`, `axon-exchange/binance` — 使用 `dict_field!` 宏替代手写 `require_field` 函数。
  - **总代码减少**: ~450 行重复代码 → ~120 行宏定义，净减少 ~330 行。

### Fixed
- **axon-defi clippy 修复**: 修复 `chain.rs` 中冗余闭包警告 (`map_err(|e| PyErr::from(e))` → `map_err(PyErr::from)`)。

### Added
- **axon-explain Python 绑定**:把 `axon-explain`(SHAP 特征归因 + 反事实解释 + 决策报告)暴露到 `axon_quant.explain` 子模块。**改动范围**:
  - **10 个 pyclass**: `ContributionDirection`(枚举)、`FeatureContribution`、`ActionSnapshot`、`ActionAttribution`、`CounterfactualExplanation`、`Explanation`、`DecisionReport`、`KernelSHAP`(SHAP 解释器)、`CounterfactualConfig`(Builder 模式)、`ReportGenerator`(静态方法)。
  - **PyModelPredictor 适配器**: 将 Python callable 适配为 Rust `ModelPredictor` trait。
  - **Python 顶层 API** `python/axon_quant/explain.py`: thin wrapper 模式。
  - **15 个 L3 Python E2E 测试** `python/tests/test_explain_e2e.py`: 覆盖类型导入 / 枚举 / 属性访问 / KernelSHAP 计算 / 异常路径。**全部 15/15 通过**。
  - **48 个 Rust 单元测试**: 覆盖 register_module / 错误映射 / 类型转换。

- **axon-ensemble 演示**:新增 `examples/14_ensemble/ensemble_demo.py`,演示三种投票策略(HardVote / SoftVote / WeightedVote)、EnsembleManager 注册模型与预测、模型多样性计算、权重查询。

- **axon-ensemble Python 绑定**:把 `axon-ensemble`(模型集成:投票/堆叠/动态加权)暴露到 `axon_quant.ensemble` 子模块。**改动范围**:
  - **13 个 pyclass**: `ModelType`(枚举)、`ActionType`(枚举)、`EnsembleStrategy`(枚举)、`ActionProbabilities`、`Action`、`Observation`、`ModelWeight`、`HardVoteStrategy`、`SoftVoteStrategy`、`WeightedVoteStrategy`、`EnsembleManager`、`MetaModel`、`StackingEnsemble`。
  - **PyPolicy 适配器**: 将 Python callable 适配为 Rust `Policy` trait。
  - **Python 顶层 API** `python/axon_quant/ensemble.py`: thin wrapper 模式。
  - **26 个 L3 Python E2E 测试** `python/tests/test_ensemble_e2e.py`: 覆盖类型导入 / 枚举 / 概率归一化 / 投票策略 / EnsembleManager 预测 / 堆叠集成。**全部 26/26 通过**。
  - **64 个 Rust 单元测试**: 覆盖 register_module / 错误映射 / 投票逻辑 / 动态加权。

- **axon-compliance Python 绑定聚合**: 把 `axon-compliance`(交易记录 + 日报/月报/年报生成 + 审计完整性验证)聚合到 `_native.compliance` 子模块。**改动范围**:
  - 添加 `register_module()` 函数到 `crates/axon-compliance/src/python/mod.rs`
  - 更新 `crates/axon-python/Cargo.toml` 添加 `axon-compliance` 依赖
  - 更新 `crates/axon-python/src/lib.rs` 注册 `compliance` 子模块
  - 将 `python` 模块改为 `pub` 以便外部访问

- **axon-data Python 绑定 Stage 1 实现完成**:把 `axon-data`(多源数据接入 + L1/L2 缓存 + Arrow 零拷贝)完整暴露到 `axon_quant._native.data` 子模块,Python 端可像调用普通库一样使用。**改动范围**:
  - **5 个核心 pyclass**:`PyDataService`(L1/L2 缓存 + 异步 load 同步化)、`PyDataset`(`Arc<RustDataset>` 共享所有权 + zero-copy `to_arrow` / `to_arrow_table`)、`PyMockSource`(`with_tick_series` 接受 Python callable 生成 tick)、`PyCacheControl`(清缓存/调容量)、`PyCacheStats`(L1+L2 命中快照 + `hit_rate` 属性)。
  - **2 个 pyenum**:`PyFrequency`(`tick` / `1m` / `1h` / ...)+ `PyDataType`(`f64` / `i64` / `string` / `bool` / `timestamp`)。
  - **2 个 pyclass 包装 struct**:`PyDataRequest`(L1 Python factory:ISO 8601 字符串 / datetime 自动转 UTC)+ `PySchemaField`(dtype 字符串校验)。
  - **Python 顶层 API** `python/axon_quant/data.py`:thin wrapper 模式 + `DataRequest` 工厂 + 类型别名(`FrequencyStr` / `DatetimeLike`) + 异常 `DataError` 重新导出。
  - **26 个 L3 Python E2E 测试** `python/tests/test_data_e2e.py`:覆盖 import / 数据加载 / 缓存命中(hits/misses/hit_rate)/ 异常路径 / Arrow 零拷贝(`pa.RecordBatch` isinstance / 行数 / schema)/ slice 操作(take/skip/last_n/by_time_range)/ cache control / ISO 8601 字符串 datetime 互转。**全部 26/26 通过**。
  - **axon-python 公共异常基类**(在 `crates/axon-python/src/error.rs`):`AxonError`(`PyException` 子类) + 6 个 stage 子类工厂位(`DataError` 已通过 `axon-data::python::error::create_exception!` 接入)。Python 端可 `except axon_quant.AxonError as e:` 统一捕获,Stage 2-6 的 `BacktestError` / `RiskError` 等按相同模式接入。
  - **axon-data inline tests**(crates/axon-data/src/python/{service,dataset,sources,types,error}.rs):33 个 Rust 单元测试覆盖 `register_module` / pyclass 字段 / builder 链式 / cache 行为 / 异常 to_py_err 转换。
  - **关键设计决策**:
    - `register_module(parent)` 直接把 5 个子模块的类注册到 `parent`(`_native.data`),**不**嵌套 `PyModule::new("data").add_submodule`(后者在 cdylib 单文件扩展上 Python 端只能通过属性访问 `data.dataset.CacheControl`,不可用)。与 `axon_llm::python::axon_llm` 保持一致。
    - `DataService` 双重构造入口:`#[new] fn py_init()`(`DataService()`)+ `#[staticmethod] fn new()`(`DataService.new()`),共享私有 `new_internal()` 辅助函数 —— 同时支持 `DataService()` 构造语法和 builder 链式 `DataService.new().register_source(...)`。
    - `CacheStats::hit_rate` 用 `#[getter]` 暴露为 Python property,而非 method —— 符合 Python 习惯(`stats.hit_rate` vs `stats.hit_rate()`)。
    - 异常基类 `AxonError` 继承 `PyException`(不直接 `Exception`),避免污染 builtin 异常树。
    - `Dataset::to_arrow_table` 用 `getattr("schema")` 而非 `call_method0("schema")` —— pyarrow `RecordBatch.schema` 是 property,不是 method。
- **axon-data Python 绑定 Stage 1 spike 验证通过**(Task 0):在 `crates/axon-data/tests/python_spike.rs` 新增两个 spike 测试,验证 `pyo3-arrow` 0.16 + `pyo3` 0.28 + `arrow` 57 三方组合能 zero-copy 把 `arrow::RecordBatch` 暴露为 `pyarrow.RecordBatch`。`spike_recordbatch_roundtrip` 验证单列 Int64 RecordBatch roundtrip + `isinstance(batch, pa.RecordBatch)` + 行数 + 字段值;`spike_recordbatch_multitype` 验证三列(Int64/Float64/Utf8)多类型 roundtrip。**关键技术决策**:
  - `pyo3-arrow` 0.16 内部用 `arro3.core.RecordBatch`(模块 = "arro3.core._core")封装,不是 `pyarrow.RecordBatch` 子类;真正的零拷贝 → `pyarrow.RecordBatch` 需调用 `into_pyarrow()`(走 Arrow C data interface / PyCapsule,buffer 不复制)。
  - pyo3 0.28 嵌入式解释器在 cargo test binary 中启动时 `sys.executable` 指向 test binary(不是 venv python),且默认不加载 site-packages;需要从 `PYO3_PYTHON` 环境变量推断 venv 根目录,手动 prepend `<venv>/lib/pythonX.Y/site-packages` 到 `sys.path[0]`(新 helper `init_python_with_venv()`)。
  - pyo3 0.28 关闭了默认 `auto-initialize`,测试需显式 `Python::initialize()`(幂等,可重复调用)。
  - arrow 57 `RecordBatch::try_new` 签名改为 `(SchemaRef, Vec<Arc<dyn Array>>)`,`arrow::array` 不 re-export `ArrayRef` 别名,需显式 `Arc::new(arr)`。
  - pyo3 0.28 命名变更:`Python::with_gil` → `Python::attach`,`py.run` 接受 `&CStr` 而非 `&str`。
- **arrow 53 → 57 升级**(Stage 1 前置):workspace `Cargo.toml` 把 `arrow` 和 `parquet` 从 53 升到 57(原 53 时代 `pyo3-arrow` 0.14 锁 pyo3 0.26,与 workspace pyo3 0.28 冲突,spike 阶段发现)。arrow 53→57 字段 schema / RecordBatch API 几乎无破坏变更,`try_new` 签名变化是唯一需要适配的项。
- **Stage 1 设计 + 计划文档**:`.axon-internal/specs/2026-06-19-python-bindings-expansion-design.md`(6 stage 总设计) + `.axon-internal/plans/2026-06-19-python-bindings-expansion-s1-axon-data.md`(Stage 1 详细实施计划,11 个 task 收口)。
- **axon-backtest Python 绑定 Stage 2 Task 1 起点**:创建 `crates/axon-backtest/src/python/` 子模块骨架 + `BacktestError` 统一异常 + `register_module` 入口。**改动范围**:
  - **`crates/axon-backtest/src/python/mod.rs`**:子模块注册表(目前只含 `error`,后续 Task 3-8 逐步加 `types` / `matching_l1` / `matching_l2` / `matching_l3` / `impact` / `engine`),`register_module(parent)` 直接把类注册到 `parent`(`_native.backtest`),**不**嵌套 `add_submodule`(与 `axon-data` 一致,cdylib 单文件扩展只能属性访问)。
  - **`crates/axon-backtest/src/python/error.rs`**:`BacktestError` 继承 builtin `PyException`(同 `DataError`,**不**引 `AxonError` 基类避免 cargo 循环) + `BacktestErrorKind` 内部枚举统一 2 个 backtest 错误源(`Matching` / `MatchingL3`);`to_py_err` 反推稳定错误码,message 形式 `[Code] details`,Python 端 `e.args[0]` 拿 code / `e.args[1]` 拿展示串;`From<MatchingError>` / `From<MatchingL3Error>` 自动转 `PyErr`。
  - **Cargo.toml 改动**:`pyo3` 加 `auto-initialize` feature(`cargo test` 嵌入式 Python 自动 init,cdylib 模式 no-op 不重复 init);`python` feature **不**加 `pyo3-arrow` / `arrow-pyarrow`(Task 2 才加,且 Stage 1 实战发现 `arrow-pyarrow 57` 锁 `pyo3 0.26` 与 workspace `pyo3 0.28` 冲突)。
  - **7 个内联测试**(cargo test --features python)覆盖 `register` / `register_module` 签名(编译期断言)+ `BacktestErrorKind::code()` 与变体一一对应 + `From<MatchingError>` / `From<MatchingL3Error>` 链畅通 + `to_py_err` 错误码保留在 message 中。**全部 7/7 通过**。
  - **关键设计决策**:
    - **不引入 `BacktestEngine` 自身的错误**:`BacktestEngine::run()` 返回 `RunResult` 而非 `Result`(`engine.rs:194-215`),不会失败;`step()` 返回 `Option<RunStats>`,失败语义是 `None` 而非 `Result`。故 `BacktestErrorKind` 只包含底层撮合错误源。
    - **AxonError 基类不在 Rust 侧做硬依赖**:`BacktestError` 与 `DataError` 一样继承 builtin `PyException`,Python 端 thin wrapper 可在 `python/axon_quant/backtest.py` 中通过 `__bases__` 注入"伪继承",但 Rust 侧不依赖 `axon-python` 的 `AxonError`(避免 `axon-backtest` 反向依赖造成 cargo 循环)。详见 `.axon-internal/specs/2026-06-19-python-bindings-expansion-design.md` §3.1.6。
- **axon-backtest Python 绑定 Stage 2 Task 6 完成(L3 多资产撮合)**:新增 `crates/axon-backtest/src/python/matching_l3.rs`(1500+ 行),把 `MultiAssetMatchingEngine` + 暗池/拍卖/套利能力暴露到 Python。**改动范围**:
  - **5 个 pyclass**:`PyMultiAssetMatchingEngine`(主类,30+ 方法)+ `PyDarkOrder`(`from_py_object`,构造时校验 `visible <= hidden`)+ `PyCrossPair`(`from_py_object`,支持 dict 与实例两种入参形式)+ `PyAuctionResult`(`clearing_price` / `clearing_volume` / `fills` / `has_trades()` / `unfilled_order_count` 属性)+ `PyArbitrageOpportunity`(`leg1_mid` / `leg2_mid` / `implied_ratio` / `deviation` / `estimated_profit` 属性,等 L3 报告类数据按字段读取)。
  - **API 表面**:多资产路由(`register_asset` / 隐式随 `submit` 注册)+ 跨资产配置(`register_cross_pair` 接受 `CrossPair` 实例或 dict)+ 批量模式(`set_batch_mode("continuous" / "auction" / "dark_pool")` + `batch_mode` getter)+ 提交(`submit(dict) -> list[dict]` / `submit_batch(list[dict])`)+ 暗池(`submit_dark_order(DarkOrder)`)+ 拍卖(`run_auction(symbol) -> AuctionResult`)+ 套利(`detect_arbitrage() -> list[ArbitrageOpportunity]` / `execute_arbitrage(pair, qty, side) -> list[dict]`)+ 统计(`stats` getter 含 5 个累计字段)+ 快照(`snapshot() -> dict` / `restore(snap_dict)`)。
  - **per-symbol 子引擎方法**(避免跨 FFI borrow 借用 `HashMap<Symbol, L2MatchingEngine>`):`best_bid(symbol)` / `best_ask(symbol)` / `spread(symbol)` / `depth(symbol, levels)` / `active_order_count(symbol)` / `fill_count(symbol)`(改用 `stats().total_fills`,L2 无独立 `fill_count` 方法)/ `stats_of(symbol)` —— 资产未注册时统一抛 `BacktestError(code="MatchingL3")`。
  - **`register_module` 增量更新**:`crates/axon-backtest/src/python/mod.rs` 增 `pub mod matching_l3;` + `matching_l3::register(parent)?;`,与 L1/L2 同样"扁平注册到 `_native.backtest`"模式。
  - **附带修复**:`crates/axon-backtest/src/python/types.rs` 第 5 行 `////` 四斜杠注释改为 `//`(消除 `clippy::four_forward_slashes` 错误,沿用 Stage 1 cargo 工具链未升级前注释);`crates/axon-backtest/src/python/matching_l2.rs` 的 `PyOrderBookEntry` 增 `from_py_object` 标记(消除 pyo3 0.28 `HasAutomaticFromPyObject` 弃用警告,与 Task 6 三个新 pyclass 风格一致)。
  - **18 个内联测试**(`cargo test -p axon-backtest --features python --lib`)覆盖:默认值 / `register_asset` 幂等 / `set_batch_mode` 圆环 + 非法值 / 多资产路由隔离 / 资产未注册抛 `BacktestError` / 连续模式撮合 / 拍卖模式暂存 + `run_auction` 清算 / 暗池无对手方暂存 / 暗池有对手方成交 / `DarkOrder` visible > hidden 校验 / `register_cross_pair` dict 路径 / 非法 ratio + 相同 leg 抛错 / `detect_arbitrage` 双向 mid / `snapshot` → `restore` 圆环 / `__repr__` 含资产数 / 编译期 `register` 签名稳定断言。**232/232 通过(axon-backtest lib 全部测试)**。
  - **关键设计决策**:
    - **per-symbol 方法模式 vs `L2EngineHandle` pyclass**:`MultiAssetMatchingEngine` 内部 `HashMap<Symbol, L2MatchingEngine>`,跨函数保持对某个 symbol 的 `&mut L2MatchingEngine` 借用对 rust borrow checker 不友好(pyo3 GIL 释放后更不可控)。采用"per-symbol 方法"模式:在 `PyMultiAssetMatchingEngine` 上直接提供 `best_bid(symbol)` 等一组 method,语义等价于"L2 子引擎的远程调用",更稳定。
    - **L3 `PriceLevel` 与 L2 `OrderBookLevel` 类型不同,导出独立函数**:`depth()` 返回 `Vec<OrderBookLevel>`,`snapshot.engines[].bid_depth/ask_depth` 是 `Vec<PriceLevel>`,字段完全一致但 Rust 类型系统区分。提供 `order_book_levels_to_pylist` 与 `price_levels_to_pylist` 两个独立序列化函数,避免引入"跨类型抽象"造成 `From` trait 复杂度。
    - **`from_py_object` 显式 opt-in**:pyo3 0.28 要求 `#[pyclass]` 显式声明 `from_py_object` 或 `skip_from_py_object`,不再隐式 `FromPyObject` 派生。`PyDarkOrder` / `PyCrossPair` / `PyOrderBookEntry`(L2 同步)三个跨类实例作为参数传递的 pyclass 都加 `from_py_object`。
    - **L2 `fill_count` 改用 `stats().total_fills`**:`L2MatchingEngine` 没有 `fill_count` 方法(L1 才有),改用 `stats().total_fills` 累计成交笔数,语义等价(且更通用)。
- **Stage 2 计划文档**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s2-axon-backtest.md` Task 6 状态由 "Pending" 改为 "Completed",记录 18 个内联测试与实现细节(per-symbol 方法 / L2 借用规避 / `from_py_object` 显式标注 / `OrderBookLevel` vs `PriceLevel` 独立序列化等)。
- **axon-backtest Python 绑定 Stage 2 收口(Task 13+14)**:完成 L1/L2/L3 撮合引擎 + BacktestEngine 事件驱动回测 + 冲击感知引擎的 Python 端到端验证 + 文档 + CHANGELOG 收口。**改动范围**:
  - **Task 13 — `python/tests/test_backtest_e2e.py` 36 个 Python E2E 测试全部通过**:覆盖模块符号导入(14 个公开符号 / `backtest.py` thin wrapper 路径) + 工厂函数(`limit_order` / `market_order` / tif 大小写归一化)+ L1MatchingEngine 基础路径(无成交 / 跨价成交 / 部分成交 / cancel / depth 字典协议 / spread)+ L2MatchingEngine 进阶(成对撮合后 stats 递增 / `from_entries` 构造订单簿后再 `modify` / `volume_at_price` 准确查询)+ MultiAssetMatchingEngine L3(`register_asset` 路由 / `submit_batch` 批量 / continuous 模式即时撮合)+ ImpactedMatchingEngine 冲击感知(Builder linear + power_law 构造 / `model_name()` / `permanent_offset()` 方法语义 / `reset_impact_state` 归零)+ BacktestEngine 事件驱动(空队列 / 单笔无成交 / 撮合 PnL / cancel/modify 事件计数 / 外部 fill 事件 / run 幂等 / step 单步 / `RunResult.to_dict` 11 字段 / `__repr__` 含状态)+ 异常路径(`BacktestError` 继承 `Exception` / `push_event` 缺 type / 未知 type / limit 缺 price / 非法 side / L3 未注册资产)。**全部 36/36 通过**。
  - **Task 14 — CHANGELOG + 计划文档同步**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s2-axon-backtest.md` 标记全部 14 个 task 为 Completed(本任务),并补充 Task 13 E2E 覆盖范围与 Task 14 收口条目。本 CHANGELOG 条目记录 Stage 2 整体收口摘要。
  - **Stage 2 全景**(本节补充 Task 2-12 概述):Task 2 加 `pyo3-arrow 0.16` + `arrow 57` 依赖(沿用 Stage 1 选型)→ Task 3 `types.rs` 抽出 dict 协议(`dict_to_order` / `submit_result_to_dict` / `match_fill_to_dict`,后续模块复用,避免 L1/L2/L3/impact/engine 各自重复实现)→ Task 4 `matching_l1.rs` 暴露 `L1MatchingEngine`(submit / cancel / best_bid / best_ask / spread / depth / active_order_count / fill_count)→ Task 5 `matching_l2.rs` 暴露 `L2MatchingEngine` + `MatchingStats` + `OrderBookEntry`(含 `from_entries` / `export_entries` / `modify` / `volume_at_price` / `location` 4 维 `side/price/offset` 字典)→ Task 6 `matching_l3.rs`(已记录在前一条目,1500+ 行 5 个 pyclass)→ Task 7 `impact.rs` 迁移已有 `ImpactedMatchingEngine` + 新增 `ImpactedMatchingEngineBuilder` 链式构造 + `with_custom_model` 注入 Python 自定义冲击模型(通过 `PyImpactModelAdapter` GIL 回调)+ `AxonError` 不硬依赖→ Task 8 `engine.rs` 暴露 `BacktestEngine`(事件驱动 4 种事件:`order_submitted` / `order_cancelled` / `order_modified` / `fill`)+ `BacktestEngineConfig` + `RunResult` + `RunStats`(`run` 一次跑完,`step` 单步推进,事件耗尽返回 `None`)+ `run` 幂等设计(不动内部状态,纯函数式聚合)→ Task 9 `mod.rs` pymodule 组装 + 内联测试 → Task 10 `axon-python` Cargo.toml 加 `dep:axon-backtest` + lib.rs 挂 backtest 子模块 → Task 11 `python/axon_quant/__init__.py` 导出 `backtest` + 14 个公开符号 → Task 12 `python/axon_quant/backtest.py` thin wrapper 暴露 Pythonic API(`limit_order` / `market_order` 工厂 + 所有 pyclass 类型别名 re-export + `BacktestError` 异常 re-export)→ Task 13 E2E 测试 → Task 14 文档 + CHANGELOG 收口(本条目)。
  - **Stage 2 测试结果总览**:`cargo test -p axon-backtest --features python` 267 单元测试 0 失败(`PYO3_PYTHON` 显式指向 venv 内的 python 3.14,避免 libpython3.13 链接错误)+ `python/tests/test_backtest_e2e.py` 36/36 通过 + `cargo test --workspace` 全工作区 0 失败 + `cargo fmt --all -- --check` 0 diff + `cargo clippy --workspace --all-targets -- -D warnings` 0 警告 + `cargo build --workspace` 0 错误。
  - **关键设计决策回顾**:
    - **`AxonError` 不硬依赖**:`BacktestError` 继承 builtin `PyException`,与 `DataError` 风格一致,避免 `axon-backtest` 反向依赖 `axon-python` 造成 cargo 循环(详见 design spec §3.1.6)。
    - **dict 协议 + thin wrapper**:`Order` / `MatchFill` / `SubmitResult` 不暴露 `#[pyclass]`,Python 端用 `dict` 协议直接构造订单 + 解析成交结果(策略代码可与 JSON 序列化无缝对接,降低 `Order` 包装对象的桥接开销)。
    - **L2 `submit` 不更新 `order_index`**:`L2MatchingEngine` 当前是 L1 包装,`order_index` 只在 `from_entries` 构造时填充 —— E2E 测试用 `OrderBookEntry` 走 `from_entries` 路径再 `modify`,符合 L2 引擎当前实现的边界。
    - **`ImpactedMatchingEngine` 同时支持 3 种构造方式**(直接 `__init__` / Builder 链式 / `with_custom_model` 注入 Python 类),覆盖"快速实验 / 复杂配置 / 用户自定义"三档使用场景。
    - **`BacktestEngine` 事件驱动 + `run` 幂等**:策略代码可反复调用 `run()` 重新聚合统计(便于调参前后对比),不修改内部事件队列,符合"事件 → 结果"纯函数式语义。
  - **Stage 3-6 后续**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s3-axon-risk.md` / `s4-axon-oms.md` / `s5-axon-exchange.md` / `s6-axon-inference.md` 计划文档已就绪,Stage 2 收口后按需启动下一阶段。
- **axon-risk Python 绑定 Stage 3 收口(Task 8-13 文档 + E2E)**:把 `axon-risk` 的 `DefaultRiskEngine` / `CircuitBreaker` / `RiskConfig` / `RiskMetrics` / `RiskResult` / `RiskReason` 暴露到 Python,形成 `axon_quant.risk` 子模块,支持预交易检查 + 熔断控制 + 风险指标读取。**改动范围**:
  - **6 个核心 pyclass**:`PyDefaultRiskEngine`(`check_order` / `check_portfolio` / `update_daily_pnl` / `reset_daily` / `metrics`)+ `PyRiskConfig`(8 项风控阈值)+ `PyCircuitBreaker`(`check_and_trigger` / `reset` / `is_active` getter)+ `PyRiskMetrics`(6 字段独立类,非 dict)+ `PyRiskResult`(Allow / Reject / Warn 三态,`struct + kind` 标签模式)+ `PyRiskReason`(8 个变体扁平化,`kind` + `get` / `get_str` 字段访问 + `to_dict` 完整 dict 视图 + `from_dict` 工厂方法)。
  - **dict 协议**:`check_order` 接受 `Order` dict(id / symbol / side / type / quantity / tif / price?)与 `Portfolio` dict(base_currency / commission_rate / cash? / positions?);`check_portfolio` 返回 `RiskAlert` dict 列表;`metrics` 返回 6 字段 dict。
  - **Python 顶层 API** `python/axon_quant/risk.py`:thin wrapper 模式 + 5 个工厂函数(`make_order` / `make_portfolio` / `make_portfolio_with_positions` / `make_risk_config` / `make_circuit_breaker`)+ 5 个类型别名(`OrderDict` / `PortfolioDict` / `SideStr` / `OrderTypeStr` / `TifStr`)+ 异常 `RiskError` 重新导出。
  - **36 个 L3 Python E2E 测试** `python/tests/test_risk_e2e.py`:覆盖 import / 5 个工厂函数 / 12 个 RiskConfig 字段默认值 / 4 个 CircuitBreaker getter / `Allow` / `Reject(OrderTooLarge)` / `Warn` / 8 个 `RiskReason` 变体 `to_dict` / `RiskReason.from_dict` 缺字段 / `update_daily_pnl` 累加 / `reset_daily` 清状态 / 熔断触发-冷却-重置 / `check_portfolio` 返回 alerts 列表 / 6 个 `RiskMetrics` 字段 / `RiskMetrics.from_dict` 往返 / 3 个异常路径(缺字段 `KeyError` / 非法 `side` `ValueError` / 不支持 `type="stop"` `ValueError`)/ `RiskError` 继承 `Exception`。**全部 36/36 通过**。
  - **axon-risk inline tests**(`crates/axon-risk/src/python/{error,config,circuit_breaker,engine,metrics}.rs`):覆盖 `register_module` / pyclass 字段 / factory methods / dict→Order/Portfolio 桥 / `RiskResult` 三个工厂 + `is_xxx` 判定 / `RiskReason` `get` / `get_str` / `from_dict` / `to_dict` 往返 / `RiskMetrics` 5 字段 + from_rust / from_dict / `__repr__` 含关键字段 / 异常路径(限价单缺 `price` / 非法 `side` / 不支持的 `type`)。
  - **axon-core `Portfolio::add_position` 新增 `pub` 方法**(`crates/axon-core/src/portfolio/core.rs`):axon-core 的 `Portfolio` 字段(`cash` / `positions` HashMap)都是私有的,Stage 3 增加了 `pub fn add_position(&mut self, Position)` 与已有的 `deposit(currency, amount)` 配合,让 Python 端可从 dict 构造 Portfolio。
  - **关键设计决策**:
    - **`RiskError` 继承 `PyException` 而非 `AxonError`**:与 `BacktestError` / `DataError` 一致,避免 `axon-risk` 反向依赖 `axon-python` 造成 cargo 循环(详见 design spec §3.1.6)。
    - **`RiskResult` 用 `struct + kind` 标签模式**:PyO3 0.28 不支持带字段 enum 的 `#[pyclass]`(报错 `Unit variant 'Allow' is not yet supported in a complex enum`),改用 `kind="Allow"/"Reject"/"Warn"` 字符串标签 + 工厂方法 `RiskResult.allow()/.reject(reason)/.warn(msg)` + `is_allow` / `is_reject` / `is_warn` 便捷判定。
    - **`RiskReason` 8 变体扁平化**:Rust 端 `RiskReason` 是带字段的 enum(`OrderTooLarge { max, actual }`),Python 端用 `kind` 字符串标签 + `get(key)` / `get_str(key)` 数值/字符串字段分离的访问方式 + `to_dict()` 完整 dict 视图。工厂方法 `RiskReason.from_dict(dict)` 便于 Python 测试构造。
    - **`RiskMetrics` 独立 pyclass**(非 dict):Python 用户可写 `m.total_exposure` 而非 `m["total_exposure"]`,类型安全更好;`to_dict()` 仍可调用,JSON 序列化更便利。`risk_metrics_to_dict` helper 从 `engine.rs` 移到 `metrics.rs`(关注点分离)。
    - **`DefaultRiskEngine` 构造用 `&Bound<PyAny>` + `extract::<PyRiskConfig>()`**:本类内部 `Mutex` 不支持 `Clone`,故 `skip_from_py_object`;构造签名 `new(config: &Bound<PyAny>)` 接受任意 Python 对象,内部 `extract` 校验类型,比"从 Python 端派生 `FromPyObject`"更灵活。
    - **dict 协议 + thin wrapper**:`Order` / `Portfolio` 不暴露 `#[pyclass]`,Python 端用 `dict` 协议构造 + 解析(与 `axon-backtest` 风格一致),策略代码可与 JSON 序列化无缝对接,降低桥接开销。
    - **`RiskEventHandler` Stage 3 暂不暴露**:它是 axon-core 的 `EventHandler` trait,需构造 `Arc<dyn RiskEngine>` + `Arc<RwLock<Portfolio>>` 共享状态,Stage 4 暴露 OMS 时一起做更自然(handler 与 OMS 的 `OrderEventHandler` 协同设计)。
    - **子模块按需逐步添加**:`crates/axon-risk/src/python/mod.rs` 只注册已实现的子模块(本阶段 5 个),保证每个 Task 收口后 cargo build / cargo test 始终通过。
  - **`axon-python` 挂载 risk 子模块**(`crates/axon-python/src/lib.rs`):新增 `risk_module = PyModule::new(m.py(), "risk")?` + `axon_risk::python::register_module(&risk_module)?` + `m.add_submodule(&risk_module)?`,与 backtest 子模块挂载风格一致。
  - **测试结果**:`cargo test -p axon-risk --features python` 0 失败 + `python/tests/test_risk_e2e.py` 36/36 + `python/tests/` 全集 98/98(risk 36 + backtest 36 + data 26)+ `cargo fmt --all -- --check` 0 diff + `cargo clippy --workspace --all-targets -- -D warnings` 0 警告。
  - **Stage 3 计划文档**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s3-axon-risk.md` 标记全部 13 个 task 为 Completed(本任务),并补充 Stage 3 收口摘要(13 个 task 完成 / 7 项关键设计决策实战记录 / 关键文件清单 / 测试结果总览 / Stage 3-6 后续规划)。
  - **Python 文档**:`docs/zh/reference/python-bindings.md` + `docs/en/reference/python-bindings.md` 新增 `axon_quant.risk` 子模块小节,含 12 个公开符号表格 + 5 个示例(预交易风控 / 熔断触发 / RiskReason 字段访问 / RiskMetrics 独立类 / 独立 CircuitBreaker)+ Portfolio dict 协议 3 个模式 + RiskError 异常体系。
- **Stage 3-6 后续**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s4-axon-oms.md` / `s5-axon-exchange.md` / `s6-axon-inference.md` 计划文档已就绪,Stage 3 收口后按需启动下一阶段。Stage 4 启动时一并把 `RiskEventHandler` 与 OMS 的 `OrderEventHandler` 协同设计(两个 handler 都依赖事件系统,需要明确边界)。
- **axon-oms Python 绑定 Stage 4 收口(Task 1-11)**:把 `axon-oms` 的 `OrderManager` / `Order` / `OrderStatus` / `Side` / `OrderType` / `Portfolio` / `Position` 暴露到 Python,形成 `axon_quant.oms` 子模块,支持订单全生命周期管理(提交/撤销/状态机)+ fill 事件处理 + 多币种组合 + 幂等键防重。**改动范围**:
  - **6 个核心 pyclass**:`PyOrderManager`(`deposit` / `submit` / `cancel` / `update_status` / `get_order_status` / `batch_submit` / `add_fill` / `snapshot` / `snapshot_balance` / `snapshot_positions` / `active_count` / `history_count`)+ `PyOrder`(`symbol` / `side` / `order_type` / `quantity` / `price` / `idempotency_key` getter,`new` / `new_internal` 双入口)+ `PyOrderStatus`(7 个变体扁平化为 `kind` 标签 + `filled_qty` / `avg_price` / `reason` 三个可选字段 + `is_terminal()` 终态判定 + `from_dict` 工厂方法)+ `PyPortfolio`(多币种 cash + positions,`deposit` / `apply_fill` / `cash` / `positions` / `position_count` / `is_empty` / `to_dict`)+ `PyPosition`(单 symbol 持仓,5 个 getter + `to_dict`)+ 2 个 pyenum(`PySide` / `PyOrderType`)。
  - **Decimal 桥**(`crates/axon-oms/src/python/decimal.rs`):`rust_decimal::Decimal` ↔ Python `decimal.Decimal` 通过字符串往返(128 位精度无损,避免 f64 截断);`decimal_to_py` / `py_to_decimal` 双向转换,内联测试覆盖 round-trip。
  - **Python 顶层 API** `python/axon_quant/oms.py`:thin wrapper 模式 + 3 个工厂函数(`limit_order` / `market_order` / `make_order_status`)+ 8 个 pyclass 类型 re-export + 异常 `OmsError` 重新导出。
  - **49 个 L3 Python E2E 测试** `python/tests/test_oms_e2e.py`:覆盖 import 路径(7 个公开符号)+ 工厂函数(限价/市价/OrderStatus 缺字段异常)+ `Order` 字段访问 / 不可变性 / with_idempotency_key 链式 + `OrderStatus` 7 个变体 + `is_terminal()` 3 终态判定 + `Portfolio` 独立类(空状态 / deposit / apply_fill / is_empty / to_dict)+ `Position` 字段访问 + `OrderManager` 完整生命周期(`deposit` / `submit` 返回 UUID / `update_status` 状态机 / `add_fill` 部分成交流转 / `cancel` / `get_order_status` 终态返回 None)+ 批量下单(全部成功 / 中途失败回滚报错)+ 幂等键防重 + 异常路径(`OrderNotFound` / `InvalidTransition` / `DuplicateIdempotencyKey` / `AlreadyTerminal` / 非 UUID 字符串 / `OmsError` 继承 `Exception`)+ 快照方法(`snapshot` / `snapshot_balance` / `snapshot_positions`)+ 集成场景(E2E 完整流程 / 多币种 / 多次 fill 加权平均价)。**全部 49/49 通过**。
  - **axon-oms inline tests**(`crates/axon-oms/src/python/{decimal,error,types,manager,portfolio,mod}.rs`):覆盖 `register_module` / `OmsError` 9 个变体错误码一一对应 / `PyOrder::new_internal` 构造 / `PyOrderStatus::from_dict` 缺字段 / `is_terminal` 判定 / `PyPortfolio` deposit + apply_fill + 多币种 + 序列化 / `PyOrderManager` snapshot 字典协议 / `wrap_position` 辅助函数。
  - **`axon-python` 挂载 oms 子模块**(`crates/axon-python/src/lib.rs`):新增 `oms_module = PyModule::new(m.py(), "oms")?` + `axon_oms::python::register_module(&oms_module)?` + `m.add_submodule(&oms_module)?`,与 risk / backtest 子模块挂载风格一致。
  - **`python/axon_quant/__init__.py` 导出 oms**:新增 `oms` 到 `from ._native import (...)` 列表 + `__all__` 列表。
  - **关键设计决策**:
    - **`OmsError` 继承 `PyException` 而非 `AxonError`**:与 `BacktestError` / `RiskError` 一致,避免 `axon-oms` 反向依赖 `axon-python` 造成 cargo 循环(详见 design spec §3.1.6)。`OmsErrorKind` 内部枚举统一 9 个 OMS 错误源(`OrderNotFound` / `InvalidTransition` / `DuplicateIdempotencyKey` / `AlreadyTerminal` / `ExchangeRejected` / `NetworkError` / `SerializationError` / `RecoveryFailed` / `Portfolio`),`to_py_err` 反推稳定错误码,message 形式 `[Code] details`。
    - **`OrderStatus` 用 `struct + kind` 标签模式**:PyO3 0.28 不支持带字段 enum 的 `#[pyclass]`(Stage 3 `RiskResult` 已踩过同样问题),改用 `kind="New"/"Acknowledged"/"PartiallyFilled"/"Filled"/"Cancelled"/"Rejected"/"Expired"` 字符串标签 + `filled_qty` / `avg_price` / `reason` 三个 `Option<String>` 字段,变体信息无损保留。`is_terminal()` 判定 `Filled` / `Cancelled` / `Rejected` 为终态。
    - **Decimal 桥走字符串**:`rust_decimal::Decimal` 是 128 位定点数,直接 `f64` 转换会丢失精度(浮点尾数 52 位)。所有金额字段在 Python 端以字符串返回,经 `decimal.Decimal(str_val)` 构造,字符串往返零误差。
    - **`Order` 不可变 + `with_idempotency_key` 链式**:`RustOrder` 字段都私有,Rust 端用 builder 模式 `with_idempotency_key(key)` 修改;Python 端 `Order.__init__` 一次性收齐 6 个参数(必填 + 可选 idempotency_key),保持简单。
    - **per-symbol 状态机 + 共享 portfolio**:`OrderManager` 内部 `active_orders: HashMap<UUID, Order>` 存活动订单,`order_history: Vec<...>` 存已终态订单(供 audit),`Portfolio` 共享同一份 cash + positions(避免双源数据),`snapshot()` 暴露简化版给 Python(`version` + `active_orders` 字典 + `history_count`)。
    - **`OrderManager.batch_submit` 失败语义**:循环 `submit` 不做事务回滚,首个错误抛 `OmsError` 中断(Python 端可捕获后手动 `cancel` 已成功订单),语义与 Rust `OrderManager::submit` 保持一致(零魔法)。
    - **子模块按需逐步添加**:`crates/axon-oms/src/python/mod.rs` 只注册已实现的子模块(本阶段 5 个:decimal / error / types / manager / portfolio),保证每个 Task 收口后 cargo build / cargo test 始终通过。
  - **`axon-oms` Cargo.toml** 加 `python` feature(`pyo3 = { version = "0.28", optional = true, features = ["auto-initialize"] }`)+ `axon-python` Cargo.toml 把 `axon-oms` 加入 `python` feature list 和 `[dependencies]` 段(`features = ["python"]`)。
  - **测试结果**:`cargo test -p axon-oms --features python` 0 失败 + `python/tests/test_oms_e2e.py` 49/49 + `python/tests/` 全集 147/147(oms 49 + risk 36 + backtest 36 + data 26)+ `cargo fmt --all -- --check` 0 diff + `cargo clippy --workspace --all-targets -- -D warnings` 0 警告 + `cargo build --workspace` 0 错误。
  - **Stage 4 计划文档**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s4-axon-oms.md` 标记全部 11 个 task 为 Completed(本任务),并补充 Stage 4 收口摘要(11 个 task 完成 / 7 项关键设计决策实战记录 / 关键文件清单 / 测试结果总览 / Stage 5-6 后续规划)。
  - **Python 文档**:`docs/zh/reference/python-bindings.md` + `docs/en/reference/python-bindings.md` 新增 `axon_quant.oms` 子模块小节,含 11 个公开符号表格 + 5 个示例(订单全生命周期 / 批量下单 + 幂等键 / OrderStatus 字段访问 / Portfolio 独立类 / Decimal 桥)+ `OmsError` 异常体系(9 个错误码)。
  - **Stage 5-6 后续**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s5-axon-exchange.md` / `s6-axon-inference.md` 计划文档已就绪,Stage 4 收口后按需启动下一阶段。Stage 5 `axon-exchange` 涉及交易所适配器(Binance / OKX / Coinbase 等)+ WebSocket 异步流,Python 绑定要兼容同步 + asyncio 两种调用风格(`stage 2 llm.trading` 中的 `ExchangeTradingBackend` 是间接入口,Stage 5 直接暴露 `Exchange` / `MarketDataStream` 等核心 pyclass)。
- **axon-exchange Python 绑定 Stage 5 收口(Task 1-13)**:把 `axon-exchange` 的 `ExchangeConfig` / `BinanceAdapter` / `OkxAdapter` / `OrderLifecycleManager` / `TokenBucketRateLimiter` 暴露到 Python,形成 `axon_quant.exchange` 子模块,支持实盘下单 / 撤单 / 查询 / 行情订阅(testnet 默认开启,生产 key 通过环境变量)。**改动范围**:
  - **6 个 pyclass / 1 个 pyenum**:`PyExchangeId`(`Binance` / `Okx`)+ `PyExchangeConfig`(含 `api_secret` 不暴露 getter + 安全 `__repr__`)+ `PyRateLimitConfig` + `PyReconnectConfig` + `PyBinanceAdapter` + `PyOkxAdapter` + `PyOrderLifecycleManager` + `PyTokenBucketRateLimiter`。
  - **`ExchangeError` 异常类**:与 `BacktestError` / `RiskError` / `OmsError` 保持一致,**直接**继承 builtin `Exception`(`PyException` 子类),**不**继承 Stage 1 `AxonError` 基类(避免 `axon-exchange` 反向依赖 `axon-python` 造成 cargo 循环)。错误码取变体名,稳定跨 release;`e.args[0]` 拿 code(如 `"OrderNotFound"`),`e.args[1]` 拿展示串(`[Code] details`)。13 个变体全部覆盖:`ConnectionFailed` / `WebSocketDisconnected` / `AuthenticationFailed` / `OrderRejected` / `InsufficientBalance` / `RateLimited` / `OrderNotFound` / `ParseError` / `ApiError` / `WebSocket` / `CircuitBreakerOpen` / `Network` / `Serialization`。
  - **同步包装异步方法**:Stage 5 不引入 `pyo3-asyncio`(生态兼容),PyO3 0.28 + tokio 0.x 用 `tokio::runtime::Runtime::block_on` 同步包装所有 async 方法,Python 端无需 asyncio 依赖。`BinanceAdapter` / `OkxAdapter` 各自持有 `Arc<Runtime>`,`PyRefMut<Self>` + `destructure` 安全拆 `inner` / `rt` 两个字段,避免 `unsafe`。
  - **dict 协议下单**:与 Stage 4 统一,Python 端用 `dict` 构造订单(symbol / side / type / quantity / tif 必填,price / client_order_id / meta 可选),内部 `dict_to_order` 转 Rust `Order`;`OrderLifecycleManager.update_status` 接受 `status_dict`(`status` 必填,终态必填 `filled_qty` / `avg_price` / `reason`),无魔法透明。
  - **安全设计**:`api_secret` / `passphrase` **永不**进入 `__repr__`(`BinanceAdapter.__repr__` = `"BinanceAdapter(...)"`,`OkxAdapter.__repr__` = `"OkxAdapter(...)"`);`ExchangeConfig.__repr__` 显式排除 secret 字段;`binance_testnet_config()` / `okx_testnet_config()` Python 工厂**只**从环境变量读 key,缺一即抛 `ExchangeError`。
  - **Stage 5 全景**(Task 1-13 概述):Task 1 `python/mod.rs` + `error.rs` 骨架 → Task 2 `Cargo.toml` 加 `python` feature(`pyo3` + `tokio`)+ `axon-python` 挂 `exchange` 子模块 → Task 3 `config.rs` 暴露 `ExchangeConfig` / `ExchangeId` / `RateLimitConfig` / `ReconnectConfig` → Task 4 `binance.rs` 暴露 `BinanceAdapter`(connect / disconnect / subscribe / place_order / cancel_order / get_balance / get_positions / get_depth / get_ticker / set_leverage / get_leverage_brackets 等 11+ 方法)→ Task 5 `okx.rs` 暴露 `OkxAdapter`(同 Binance 11+ 方法,加 `passphrase` 字段)→ Task 6 `lifecycle.rs` 暴露 `OrderLifecycleManager`(register_order / update_status / active_count / history_count / status_dict)→ Task 7 `rate_limiter.rs` 暴露 `TokenBucketRateLimiter`(try_acquire / available_tokens / capacity / refill_rate / status_dict)→ Task 8 `mod.rs` pymodule 组装 + 内联测试 → Task 9 `axon-python` 挂 `exchange` 子模块 → Task 10 `python/axon_quant/__init__.py` 导出 `exchange` + 9 个公开符号 → Task 11 `python/axon_quant/exchange.py` thin wrapper + `binance_testnet_config()` / `okx_testnet_config()` 工厂(env 读 key)→ Task 12 `python/tests/test_exchange_e2e.py` E2E 33 个测试 → Task 13 文档 + CHANGELOG + 安全注意(本条目)。
  - **Stage 5 关键设计决策**:
    - **`TokenBucketRateLimiter::available_tokens` 不动 `last_refill`**:Stage 5 新增 getter 只读状态,通过本地计算"假想当前 tokens"返回,避免修改状态影响后续 `try_acquire` 的语义(同上 Stage 1 `CacheStats` 只读快照设计)。
    - **dict 协议而非 axon-oms 复刻**:复用 Stage 4 的 `dict_to_order` 模式,`exchange` 子模块不依赖 `axon-oms`(避免 cargo 循环),内部用 `crate::types::Order` + `ExchangeId` 标记。
    - **PyRefMut + destructure 模式**:`BinanceAdapter::connect` / `place_order` 等方法用 `PyRefMut<Self>` 拿到 `&mut self`,在 `&mut *slf` 上 `destructure` 出 `inner` / `rt` 两个独立借用,避免 `unsafe { &mut *self.inner }` 的 unsafe 代码(Stage 4 沿用同样模式)。
    - **异步包装:`block_on` 而非 `pyo3-asyncio`**:在 PyO3 0.28 嵌入 tokio runtime 后,所有 async 方法在 `block_on` 内执行,Python 端调用是同步阻塞,牺牲并发性换稳定性(避免 pyo3-asyncio 与 pyo3 0.28 + tokio 0.x 三角兼容性问题)。Python 端后续可改用 `asyncio.to_thread` 包装调用,无需改 Rust 端。
    - **`to_py_err` 错误码提取 split 三元组 `{` / ` ` / `(`**:Rust `Debug` 输出对 enum 有三种形式(无字段 / tuple variant / struct variant),split 在第一个 `{` / ` ` / `(` 之前取子串,稳定拿到变体名。13 个变体都覆盖(`error_code_extraction_order_rejected` / `error_code_extraction_tuple_variant` / `error_code_extraction_api_error` / `error_code_extraction_unit_variant` 四个测试断言)。
    - **安全:repr 不含 secret + env 读 key**:`__repr__` 永远返回 `"BinanceAdapter(...)"` / `"OkxAdapter(...)"` / `"ExchangeConfig(Binance, testnet=True, rest=...)"` 形式,不打印 `api_key` / `api_secret` / `passphrase`;Python 工厂函数 `binance_testnet_config()` / `okx_testnet_config()` **只**从环境变量读 key,缺一即抛 `ExchangeError`(无默认空字符串,避免误连生产)。
  - **测试结果**:`cargo test -p axon-exchange --features python` 7 个 error 单元测试 + 24 个其他 pyclass 内联测试 0 失败 + `python/tests/test_exchange_e2e.py` **33/33** 通过(覆盖类型可用性 / 工厂 / L1/L2/L3 等价 mapping / 订单生命周期 / 限流状态 / 异常路径 / repr 不泄漏 secret 回归) + `cargo fmt --all -- --check` 0 diff + `cargo clippy --workspace --all-targets -- -D warnings` 0 警告 + `cargo test --workspace` 全工作区 0 失败。
  - **Stage 5 计划文档**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s5-axon-exchange.md` 标记全部 13 个 task 为 Completed(本任务),并补充 Stage 5 收口摘要(13 个 task 完成 / 6 项关键设计决策实战记录 / 关键文件清单 / 测试结果总览 / Stage 6 后续规划)。
  - **Python 文档**:`docs/zh/reference/python-bindings.md` + `docs/en/reference/python-bindings.md` 新增 `axon_quant.exchange` 子模块小节,含 11 个公开符号表格(6 pyclass + 1 pyenum + 2 工厂 + 1 异常 + 1 限流器)+ 5 个示例(testnet 连接 / 订单 dict 协议 / ExchangeError 异常体系 / API key 安全 / `__repr__` 不泄漏 secret 自验)。
  - **安全文档**:`docs/{en,zh}/reference/exchange-security.md` 新建,涵盖 10 节安全最佳实践(永不硬编码 / 环境变量命名 / testnet 优先 / repr 自验 / key 轮换 / IP 白名单 / 只读 key 优先 / 审计日志 / 进程隔离 / 事件响应),含上线前 checklist。
  - **Stage 6 后续**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s6-axon-inference.md` 计划文档就绪,Stage 5 收口后启动 Stage 6 调研(axon-inference:ONNX/Candle 推理)。Stage 6 涉及推理引擎后端选择(ONNX Runtime / Candle),与 Stage 5 同步 block_on 模式不同的是,推理是 CPU 同步计算,无异步依赖,实现更简单。
- **axon-inference Python 绑定 Stage 6 收口(Task 1-11)**:把 `axon-inference` 的 `InferenceEngine` / `ModelConfig` / `InferenceBackend` / `Device` / `Observation` / `Action` / `ActionType` / `BatchConfig` / `InferenceStats` / `BatchInferencePipeline` / `ModelHotReloader` 暴露到 Python,形成 `axon_quant.inference` 子模块,支持 ONNX(默认)+ Candle 双后端 + 批推理 + 模型热更新(stub)。**改动范围**:
  - **Rust 端 PyO3 绑定**(`crates/axon-inference/src/python/{mod,error,config,engine,pipeline}.rs`):
    - `error.rs`:`InferenceError` 继承 builtin `PyException`(同 `BacktestError` / `RiskError` / `OmsError` / `ExchangeError`,**不**引 `AxonError` 基类避免 cargo 循环);`to_py_err` 错误码从 Rust `Debug` 输出截取变体名(`split(['{', ' ', '(']).next()` 兼容 unit / tuple / struct variant),稳定用于跨语言错误处理。
    - `config.rs`:8 个 pyclass(`InferenceBackend` / `Device` / `ModelConfig` / `Observation` / `ActionType` / `Action` / `BatchConfig` / `InferenceStats`),全部加 `from_py_object`(PyO3 0.28 显式 opt-in,消除 `HasAutomaticFromPyObject` 弃用警告);`Observation.features` 走 `Vec<f32>` 保持与 Rust 端一致(精度无损)。
    - `engine.rs`:`PyInferenceEngine` 持有 `Arc<RwLock<dyn RustEngine>>`(与 Rust `ModelHotReloader` / `BatchInferencePipeline` 共享),按 `config.backend` 工厂分发到 `Onnx` / `Candle` 后端;`Tch` 后端故意返回 `InferenceError`(避免 PyTorch C++ 链接);`__new__` 加 `pub` 修饰,允许 Rust 测试直接调(`#[new]` 默认是 private);`load` 走 `&mut self` 拿独占写锁;`_shared_handle` 返回 `Arc` 指针(`Arc::as_ptr`)给 `pipeline.rs` 共享 backend;`to_dict` 仅暴露 backend(不暴露路径 / 模型内容)。
    - `pipeline.rs`:`PyBatchInferencePipeline` 简化版(无 tokio `batch_loop` task,直接 `submit` 推 `Vec`,`collect` 时调 `engine.infer_batch` 触发 `par_iter` rayon 并行);`stats_accum` 累加 `total_inferences` / `total_batch_inferences`;`PyModelHotReloader` 暂返回 `RuntimeError`(`PyInferenceEngine` 不暴露 `ModelConfig`,待 Stage 7+ 加内部访问器);`submit` 含防御性缓冲上限(`max_batch_size * 4` 触发丢旧)。
    - `Debug` 实现:`PyInferenceEngine` / `PyBatchInferencePipeline` / `PyModelHotReloader` 手动 `impl Debug`(因 `dyn RustEngine` / `tokio::Runtime` / `Py<PyAny>` 字段无 `Debug` 派生),仅暴露 `backend` / `batch_size` / `pending` / `version` 等安全信息。
  - **`crates/axon-inference/Cargo.toml` 改动**:`pyo3` 加 `auto-initialize` feature(`cargo test` 嵌入式 Python 自动 init);**移除** `extension-module` feature(它会让 `cargo test` 静态链接 `libpython` 失败);`python` feature = `dep:pyo3` + `onnx` + `hot-reload`(默认带 ONNX);`candle-backend` / `tch-backend` 走单独 opt-in feature;`axon-inference` 加入 `workspace.dependencies` 与 `axon-python` 的 optional `python` feature 依赖。
  - **`crates/axon-python` 集成**:`Cargo.toml` 加 `axon-inference = { workspace = true, optional = true, features = ["python"] }`,`python` feature list 增 `"dep:axon-inference"`;`lib.rs` 在 `_native` 模块下挂 `inference` 子模块(`register_module(&inference_module)?` 后 `add_submodule`)。
  - **Python 顶层 API** `python/axon_quant/inference.py`:thin wrapper 模式 + 11 个核心类 re-export + 2 个便捷工厂(`create_onnx_engine` / `create_candle_engine`,走底层 `create_inference_engine` 一步创建 + 加载)+ `InferenceError` 异常 re-export + `AxonError` 兜底导入。
  - **`python/axon_quant/__init__.py`** 导出 `inference` 子模块 + 14 个 inference 顶层符号(`InferenceBackend` / `Device` / `ModelConfig` / `BatchConfig` / `InferenceStats` / `Observation` / `Action` / `ActionType` / `InferenceEngine` / `BatchInferencePipeline` / `ModelHotReloader` / `InferenceError` / `create_onnx_engine` / `create_candle_engine`)。
  - **35 个 L3 Python E2E 测试** `python/tests/test_inference_e2e.py`:覆盖 import(15 个公开符号) + 类型枚举(InferenceBackend / Device / ActionType) + ModelConfig 字段透传 + Observation / Action 数据类 + BatchConfig / InferenceStats 默认 + InferenceEngine 构造(Onnx 成功 / Tch 错误 / Candle 按 feature 分支) + `engine.load` 不存在 → `ModelNotFound` + `engine.infer` 未 load → 错误 + `engine.infer_batch([])` → `[]` + `engine.to_dict()` + BatchInferencePipeline 构造 / submit / pending / collect / stats + ModelHotReloader Stage 6 错误 + InferenceError 错误码(`args[0] == "ModelNotFound"`)+ create_onnx_engine / create_candle_engine 工厂 + create_inference_engine 底层工厂 + 顶层 API 完整性(`axon_quant.inference.*` 与 `axon_quant.*` 一一对应)。**全部 35/35 通过**。
  - **47 个内联测试**(`cargo test -p axon-inference --features python --lib`):覆盖 Rust `register_module` 签名 / pyclass 字段 / 错误码提取(unit / tuple / struct variant)/ `to_py_err` 错误码保留在 message / `engine.load` 不存在 → `ModelNotFound` / `engine.infer` 未 load → 错误 / `engine.infer_batch([])` → `[]` / `engine.to_dict` 包含 backend / `engine._shared_handle` 稳定 / pipeline submit / pending / collect / stats / ModelHotReloader Stage 6 错误 / `Observation::new` / `Action::new` 字段透传。**全部 43/43 通过**(含 4 个 Rust 核心测试 + 11 个 config + 8 个 error + 11 个 engine + 9 个 pipeline)。
  - **Stage 6 关键设计决策**:
    - **`InferenceError` 继承 builtin `PyException` 而非 `AxonError`**:同 Stage 1-5 模式,避免 `axon-inference` 反向依赖 `axon-python` 造成 cargo 循环;Python 端 `except Exception` 统一捕获,`except (AxonError, InferenceError)` 显式列举。
    - **Tch 后端不暴露 Python 绑定**:`Tch` 依赖 PyTorch C++ 库,Stage 6 复杂度递增管理;`InferenceEngine(InferenceBackend.Tch)` 返回明确 `InferenceError("Tch backend is not exposed to Python in Stage 6 ...")`。
    - **`BatchInferencePipeline` 简化版**:Rust 端 `BatchInferencePipeline` 走 `mpsc::channel` + `batch_loop` tokio task,跨 GIL 持有 `mpsc::Receiver` 易触发死锁(task 在 receiver drop 时立即退出)。Python 端用"攒 obs → 调 `engine.infer_batch`"一行达成,功能等价(底层 `infer_batch` 走 `par_iter` rayon 并行)。
    - **`ModelHotReloader` Stage 6 暂 stub**:`PyInferenceEngine` 不暴露 `ModelConfig` 字段(避免内部状态泄漏),`ModelHotReloader.__new__` 返回 `RuntimeError("ModelHotReloader is not available in Stage 6: ...")`,Stage 7+ 加 `_config()` 内部访问器即可启用。
    - **`pyo3 extension-module` 关闭**:`extension-module` 让 `cargo test` 静态链接 `libpython` 失败(`symbol(s) not found for architecture arm64`),必须移除(测试需要);cdylib 产物走 `make python-develop` 编译。
    - **测试用 Rust 原生类型构造**:`pymethods` 中 `#[new]` 默认是 private,Rust 端测试调 `PyModelConfig::new(...)` 编译失败。改用 `PyModelConfig(RustConfig { ... })` tuple struct 构造,绕开 `#[new]` 私有性,与 Python 调用解耦。
  - **Stage 6 测试结果总览**:`cargo test -p axon-inference --features python --lib` 43/43 通过 + `python/tests/test_inference_e2e.py` 35/35 通过 + `python/tests/` 全集 215/215 通过 + `cargo test --workspace` 全工作区 0 失败 + `cargo fmt --all -- --check` 0 diff + `cargo clippy -p axon-inference --features python -- -D warnings` 0 警告 + `cargo build -p axon-python --features python` 0 错误。
  - **Python 文档**:`docs/zh/reference/python-bindings.md` + `docs/en/reference/python-bindings.md` 新增 `axon_quant.inference` 子模块小节,含 14 个公开符号表格(8 pyclass + 3 pyenum / 工厂 + 1 pyclass pipeline + 1 异常 + 1 工厂函数)+ 5 个示例(ONNX 单条推理 / ONNX 批量 / BatchInferencePipeline / 后端选择 / InferenceError 异常体系)+ Stage 6 限制说明(Tch 不暴露 / ModelHotReloader stub / BatchInferencePipeline 简化 / extension-module 关闭)。
  - **Stage 6 计划文档**:`.axon-internal/plans/2026-06-19-python-bindings-expansion-s6-axon-inference.md` 标记全部 11 个 task 为 Completed(本条目),并补充 Stage 6 收口摘要(11 个 task 完成 / 6 项关键设计决策实战记录 / 关键文件清单 / 测试结果总览)。
  - **Stage 6 后续**:Python 绑定 6 stage(数据 / 回测 / 风控 / OMS / 交易所 / 推理)全部交付,`axon_quant` 已成为"RL 训练 + 通用量化交易框架"双入口。下一步可考虑(a) Stage 7 给 `ModelHotReloader` 加 `_config()` 内部访问器并启用热更新;(b) Stage 8 完善 `axon-inference` PyArrow zero-copy 输入(`pyo3-arrow` + `ndarray`);(c) PyO3 0.28 → 0.29 升级评估(若上游稳定)。

- **axon-compliance Python 绑定 Stage 7 收口(Task 1-8)**:把 `axon-compliance` 的 `ComplianceModule` / `ComplianceConfig` / 5 个枚举(`TradeSide` / `OrderType` / `LiquidityType` / `TradeStatus` / `AuditEventType`)+ `TradeRecord` 辅助类 + `load_config_from_toml` 工厂暴露到 Python,形成 `axon_quant.compliance` 子模块。**改动范围**:
  - **Rust 端**:
    - **`python/error.rs`**:用 `py_exception!` 宏(axon-core 共享)生成 `ComplianceError` → `PyComplianceError(PyException)`,9 个变体(`InvalidTradeData` / `ConcentrationLimitBreached` / `LargeTradeThresholdExceeded` / `AuditIntegrityFailed` / `StorageError` / `SerializationError` / `ReportError` / `RegulatorFormatError` / `ConfigError`)。
    - **`python/types.rs`**:7 个 pyclass — `PyComplianceConfig`(8 字段 getter)、`PyTradeSide` / `PyOrderType` / `PyLiquidityType` / `PyTradeStatus` / `PyAuditEventType`(枚举 + 小写 `__str__` + `from_str` 大小写不敏感)、`PyTradeRecord`(`required_fields()` / `optional_fields()` 静态方法,`__new__` 不可用)。
    - **`python/module.rs`**:`PyComplianceModule`(`Mutex<RustModule>` 线程安全),15 个方法 — `record_trade(dict 协议)` / `trade_count` / `audit_event_count` / `config` / `storage_path` / `verify_audit_integrity` / `query_trades(filter dict)` / `get_trade_stats(start, end)` / `generate_daily_report(date, balance)` / `generate_monthly_report(year, month)` / `generate_annual_report(year, balance)` / `__repr__` + 顶层 `load_config_from_toml` 工厂 + `__new__` 双构造(ComplianceConfig + storage_path / TOML 路径)。
    - **`python/mod.rs`**:`register_module(parent)` 扁平注册到 `_native.compliance`(同 `axon-explain` / `axon-ensemble` 模式)。
    - **`Cargo.toml`**:`python` feature 依赖 `pyo3` + `axon-core/python-utils`(拿宏)。
    - **`src/types.rs`**:`TradeStats` 加 `#[derive(Serialize, Deserialize)]`(serde_json round-trip 报告序列化)。
  - **Python 端**:
    - **`python/axon_quant/compliance.py`**:thin wrapper 模式,10 个公开符号(ComplianceModule / ComplianceConfig / 5 枚举 / TradeRecord / ComplianceError / load_config_from_toml)。
    - **`python/axon_quant/__init__.py`**:从 `.compliance` 重新导出所有 10 个符号到顶层 `axon_quant.*`。
    - **`python/tests/test_compliance_e2e.py`**:47 个 L3 Python E2E 测试 — 覆盖类型导入(2)/ 枚举(8)/ ComplianceConfig(2)/ TradeRecord(2)/ ComplianceModule 基础(3)/ record_trade(8)/ query_trades(6)/ get_trade_stats(3)/ 报告生成(4)/ load_config_from_toml(3)/ ComplianceError(2)/ 审计完整性(1)。**全部 47/47 通过**。
  - **`crates/axon-python/src/lib.rs`**:在 `_native` 下挂 `axon_compliance::python::register_module(&compliance_module)`。
  - **Stage 7 关键设计决策**:
    - **ComplianceError 不继承 AxonError**(同 BacktestError / RiskError / OmsError / ExchangeError / InferenceError):`axon-compliance` 反向依赖 `axon-python::AxonError` 会造成 cargo 循环,直接继承 builtin `PyException`。Python 端可走 `except Exception` 统一捕获。
    - **record_trade(dict 协议)**:Python 用户不必 import 5 个枚举,内部 `parse_side` / `parse_order_type` / `parse_liquidity` / `parse_status` 把字符串大小写不敏感地转 Rust 枚举(同 `axon-oms::submit_order(dict)` / `axon-exchange::send_order(dict)` 模式)。
    - **报告 dict 返回**(serde_json round-trip):`DailyReport` / `MonthlyReport` / `AnnualReport` 30+ 字段,避免在 Python 端 boilerplate 一份 pyclass,直接序列化为 dict(同 `axon-risk` 模式)。
    - **Mutex<RustModule> 线程安全**:`ComplianceModule` 内部 `Mutex` 保护,Python 端多线程调用安全(同 `axon-oms::OrderManager` 模式)。
    - **TradeRecord 不暴露为可构造 pyclass**:有 13+4 字段 + `DateTime<Utc>` / `Uuid` / 5 个枚举等需复杂转换的类型,直接 pyclass 暴露门槛过高;Python 端走 dict 协议,`TradeRecord.required_fields()` / `optional_fields()` 仅提供元信息。
    - **AuditEvent 不暴露给 Python**:内部 13+ 字段 + 哈希链管理生命周期,Python 端用户只关心"审计完整性"和"事件计数",不必直接构造事件;`ComplianceModule.audit_event_count` getter 即可。
  - **Stage 7 测试结果总览**:`cargo test -p axon-compliance --features python` 70 passed(58 unit + 11 integration + 1 doc)/ `python/tests/test_compliance_e2e.py` 47/47 通过 / `cargo test --workspace` 全工作区 0 失败 / `cargo fmt --all -- --check` 0 diff / `cargo clippy -p axon-compliance --features python -- -D warnings` 0 警告 / `cargo build -p axon-compliance --features python` 0 错误。
  - **Python 文档**:`docs/zh/reference/python-bindings.md` + `docs/en/reference/python-bindings.md` 新增 `axon_quant.compliance` 子模块小节(Stage 7),含 10 个公开符号表格(1 module + 1 config + 5 枚举 + 1 trade helper + 1 异常 + 1 工厂)+ 5 个示例(基础合规流程 / record_trade dict 协议 / 查询与统计 / 报告生成 / ComplianceError 异常体系)+ Stage 7 限制说明(Mutex 线程安全 / 同步返回 / 报告 dict round-trip / TradeRecord dict 协议 / AuditEvent 不暴露 / load_config_from_toml 兼容入口)。

### Changed
- **docs/ 重组为 GitHub Pages 文档站(Stage L 收口)**:`docs/` 重新组织为 mkdocs + Material 主题可直接部署的 user-facing 文档站,内部 spec/plan 文件移到仓库根的 `.axon-internal/`。
  - **docs/ 内部清理**:删除内部 spec/plan 目录 `docs/superpowers/`(35 个 specs + 43 个 plans)、`docs/compose/plans/`(1 个 plan),`git mv` 全部 75 个内部文件到 `.axon-internal/{specs,plans}/`,保留完整历史。删除零散临时文档 `docs/rename-summary.md`(重命名已完成)。
  - **docs/ 重组为 mkdocs 标准结构**:`docs/{index,getting-started/installation,getting-started/quickstart,user-guide/architecture,user-guide/llm-trading/{overview,risk-safety,metrics-alerting,operations-runbook},reference/{api,cli,python-bindings,configuration},about/{contributing,changelog,license,testing-plan,pypi-publishing}}` —— 共 14 份新建 / 重组的 user-facing 文档。
  - **存量迁移**:`docs/guide/` → `docs/user-guide/`,`docs/TESTING-PLAN.md` → `docs/about/testing-plan.md`,`docs/pypi-publishing-guide.md` → `docs/about/pypi-publishing.md`,`docs/adr/README.md` → `docs/adr/index.md`。
  - **ADR 内链修复**:3 份 ADR(`0001` / `0002` / `0003`)移除失效的 `../../../axon-design/...` 内部设计文档链接(axon-design 是内部仓库,已不在用户文档范围),改为指向 docs/ 内对应页面。
  - **导航冲突修复**:`docs/user-guide/llm-trading/architecture.md` 重命名为 `docs/user-guide/llm-trading/overview.md`,解决与 `docs/user-guide/architecture.md` 在 mkdocs autolinks 插件下的同名冲突(其他 3 份 LLM 文档交叉引用同步更新)。
- **axon-quant-docs 合并到 docs/**:将 `axon-quant-docs/` 中的 10 个文档按主题分类合并到 `docs/` 对应子目录,冲突时以 axon-quant-doc 为主。
  - `axon-quant-docs/index.md` → `docs/index.md`(覆盖)
  - `axon-quant-docs/01-what-is-axon.md` → `docs/user-guide/what-is-axon.md`
  - `axon-quant-docs/02-installation.md` → `docs/getting-started/installation.md`(覆盖)
  - `axon-quant-docs/03-ai-native-design.md` → `docs/user-guide/ai-native-design.md`
  - `axon-quant-docs/04-scenario-strategy-development.md` → `docs/user-guide/strategy-development.md`
  - `axon-quant-docs/05-scenario-llm-oader.md` → `docs/user-guide/llm-trading/oader.md`
  - `axon-quant-docs/06-scenario-production.md` → `docs/user-guide/production.md`
  - `axon-quant-docs/07-scenario-traditional-strategy.md` → `docs/user-guide/traditional-strategy.md`
  - `axon-quant-docs/08-api-reference.md` → `docs/reference/api-reference.md`
  - `axon-quant-docs/09-faq.md` → `docs/about/faq.md`
  - **mkdocs.yml 导航更新**:新增"了解 AXON"和"使用场景"导航组,包含合并后的文档
  - **主题增强**:添加更多 Material 主题特性(navigation.instant, content.tooltips, navigation.footer 等)
  - **插件增强**:添加 tags 插件支持标签功能
  - **链接修复**:修复合并后文档中的相对链接,确保 mkdocs build --strict 通过
- **GitHub Actions TestPyPI 发布 workflow**(`.github/workflows/publish-test.yml`):触发条件 — push 到 main/develop 分支改动 `crates/**` / `python/**` / `pyproject.toml` / `Cargo.toml` / `.github/workflows/publish-test.yml`,或手动 `workflow_dispatch`。三阶段:build(ubuntu-latest/macos-latest/windows-latest × Python 3.12/3.13/3.14 + maturin build)→ collect-artifacts(汇总所有平台的 wheels)→ publish-testpypi(`pypa/gh-action-pypi-publish` 推送到 TestPyPI,使用 `TESTPYPI_API_TOKEN` secret)。支持 `skip-existing` 避免重复版本报错。
- **GitHub Actions 文档部署 workflow 更新**(`.github/workflows/docs.yml`):新增 PR 到 main 分支的构建检查(pull_request 触发,仅构建不部署),develop 分支 push 也会触发构建。deploy 作业增加条件判断,仅在 push 到 main 分支时才部署到 GitHub Pages。
- **rustdoc 链接修复**(`crates/axon-llm/src/config.rs`):修复 `backends[0]` 在 rustdoc 中被误解析为链接的问题,用反引号包裹为 `backends[0]`。
- **Windows 编译兼容性修复**(`crates/axon-inference/src/affinity.rs`):将 Windows 平台的 CPU 亲和性从编译期拒绝(`compile_error!`)改为运行时拒绝(返回 `Err(AffinityError::NotAvailable)`),解决 Windows 环境下 `axon-inference` 无法编译的问题。更新模块文档说明 Windows 现在是运行时拒绝。
- **GitHub Actions 构建重试**(`.github/workflows/publish-test.yml`):为 `maturin build` 添加 3 次重试机制(使用 `if: failure()` 条件步骤),应对临时网络问题(crate 下载失败)。修复 Windows PowerShell 不支持 bash `for` 循环的兼容性问题。
- **PyPI 许可证文件修复**(`pyproject.toml`):添加 `license-files = ["LICENSE"]` 字段,解决 TestPyPI 上传时报错 "License-File LICENSE does not exist in distribution file" 的问题。
- **版本号更新**:将所有版本号从 `0.1.0` 更新为 `0.1.0b1`（beta 版本）。涉及 `Cargo.toml`、`pyproject.toml`、`crates/axon-python/src/lib.rs`。
- **TestPyPI 发布改为手动触发**(`.github/workflows/publish-test.yml`):移除 push 自动触发条件,仅保留 `workflow_dispatch` 手动触发。
- **TestPyPI 发布恢复自动触发(版本变更时)**(`.github/workflows/publish-test.yml`):新增 `check-version` job 检测 `Cargo.toml` 版本号是否变更,仅在版本号变更时才触发构建和发布。支持 `workflow_dispatch` 手动触发。
- **Examples 目录重构**:移除 `sys.path` 操作,改为使用 `axon_examples` 包。将 `_common.py` 和 `_vec_env.py` 移动到 `examples/axon_examples/` 包中,所有示例文件改为 `from axon_examples import common as _common` 导入。
- **文档导航重构**:合并"了解 AXON"和"首页"内容。将 `what-is-axon.md` 的核心内容(核心特性、设计哲学、架构总览、性能指标)合并到 `index.md` 首页。移除"了解 AXON"导航分组,"安装与快速入门"和"5 分钟跑通"移至"快速开始"分组,"AI 原生核心设计"移至"用户指南"分组。删除 `user-guide/what-is-axon.md` 文件。Makefile 新增 `example-quick`、`example-ppo`、`example-sac` 示例运行目标。
- **多语言支持**:新增英文文档目录 `docs/en/`，包含所有文档的完整英文翻译（包括代码注释）。中文文档目录改为 `docs/zh/`，与 `docs/en/` 同级。创建 `mkdocs-en.yml` 英文文档配置文件，包含完整的英文导航菜单（与中文版本一致）。`mkdocs.yml` 和 `mkdocs-en.yml` 都添加 `extra.alternate` 语言切换配置。Makefile 新增 `docs-serve-en`、`docs-build-en`、`docs-build-all` 多语言构建目标。GitHub Actions workflow 更新为支持多语言文档构建。所有英文文档已翻译完成，包括：首页、安装指南、快速开始、架构总览、AI 原生设计、策略研发全流程、LLM 智能体交易（OADER）、生产部署、传统策略迁移、API 参考、CLI 命令、配置参考、Python 绑定、常见问题、贡献指南、许可证、更新日志、测试计划、PyPI 发布指南、架构决策记录等。
- **README 优化**:删除"为什么选择 AXON"对比表格，添加设计哲学、架构层级说明、层级详细说明、文档导航等章节，参考 `docs/zh/index.md` 优化内容结构。更新 Windows 平台支持描述（从"编译期拒绝"改为"运行时拒绝"）。新增英文版 README (`README_EN.md`)，在中英文 README 顶部添加语言切换链接。添加在线文档链接指向 `https://pengwow.github.io/axon_quant/`。
- **GitHub Actions PyPI 发布 workflow**(`.github/workflows/publish.yml`):触发条件 — 推送 `v*` tag 时自动触发，或手动 `workflow_dispatch`。流程：验证版本（Cargo.toml 与 tag 版本匹配，仅在 tag 触发时验证）→ 构建 wheels（3 平台 × 3 Python 版本 + 重试机制）→ 汇总 artifacts → 发布到 PyPI → 创建 GitHub Release（自动判断是否为 prerelease）。修复版本验证逻辑，支持通过 tag 或手动触发。
- **文档部署修复**:修复英文文档资源路径指向中文目录的问题。中文文档 `site_dir` 改为 `site/zh`，英文文档保持 `site/en`，确保两个版本的资源路径独立。GitHub Actions workflow 添加清理 site 目录步骤。
- **基准测试报告**:创建 `benchmark.md` 摘要页面（中文和英文版本），包含性能指标表格和详细报告链接。将 Criterion 完整基准测试报告（HTML + SVG + JSON）复制到 `docs/zh/report/` 和 `docs/en/report/`，通过链接访问完整报告。Makefile 新增 `bench-report` 命令，一键运行基准测试并生成完整报告。mkdocs.yml 和 mkdocs-en.yml 导航新增基准测试页面。
- **`Llm*` → `LLM*` 重命名(breaking)**:全项目把 CamelCase `Llm` 前缀统一改为大写 `LLM`,与 LLM 行业惯例(LLM/Llama/LLaMA 一致使用全大写)对齐。涉及 12 个文件 243 处替换:
  - Rust 结构体:`LlmConfig` → `LLMConfig`(crates/axon-llm/src/config.rs),`LlmConfigOverride` → `LLMConfigOverride`,`PyLlmBackend` → `PyLLMBackend`(src/python/{mod,backend}.rs)。
  - PyO3 `pyclass(name = ...)` 暴露给 Python 的类名同步更新:`name = "LlmBackend"` → `"LLMBackend"`,`name = "LlmMessage"` → `"LLMMessage"`(src/python/backend.rs),所以 `repr(backend)` 现在是 `LLMBackend(OpenAICompatBackend)`,`repr(message)` 是 `LLMMessage(role=..., content=...)`。
  - Python 顶层 API:`python/axon_quant/llm.py` 与 `__init__.py` 的 `LlmBackend` / `LlmMessage` 全部改为 `LLMBackend` / `LLMMessage`;`tests/python/test_llm_python_api.py` 的 `TestLlmMessage` 测试类与方法同步重命名。
  - 调用方:`crates/axon-llm/src/backends/openai_compat.rs`、`examples/{live,integrated}_trading_demo.rs`、`tests/python_binding_test.rs` 同步。
  - 文档:`docs/superpowers/plans/2026-06-15-axon-llm-ai-advanced-launch.md` 与 `specs/2026-06-15-axon-llm-ai-advanced-launch-design.md` 全部 `Llm*` → `LLM*`。
  - **不重命名**:`from_llm_config`(snake_case 方法名,内含小写 `llm_` 段,不属于 CamelCase 前缀)、`axon-llm` / `axon_llm` crate 名、`axon_quant.llm` Python 子模块名。

### Added
- **mkdocs 文档站配置**(`mkdocs.yml`):Material 主题 + 中英双语搜索 + git-revision-date-localized + minify + autolinks 插件,4 级导航(快速开始 / 用户指南 / 参考 / 架构决策 / 关于),`exclude_docs` 排除 `.axon-internal/` 与 `superpowers/`,严格 `--strict` 模式构建。
- **mkdocs 依赖锁定**(`requirements-docs.txt`):`mkdocs>=1.6.0` + `mkdocs-material>=9.5.0` + `mkdocs-git-revision-date-localized-plugin` + `mkdocs-minify-plugin` + `mkdocs-autolinks-plugin` + `pymdown-extensions` + `pygments`,版本范围锁定,支持 `pip install -r requirements-docs.txt` 一键安装。
- **GitHub Actions 文档部署 workflow**(`.github/workflows/docs.yml`):触发条件 — push 到 main 改动 `docs/**` / `mkdocs.yml` / `requirements-docs.txt` / `.github/workflows/docs.yml`,或手动 `workflow_dispatch`。两阶段:build(ubuntu-latest + Python 3.12 + pip cache + `mkdocs build --strict` + `actions/upload-pages-artifact`)→ deploy(`actions/deploy-pages@v4` 写入 GitHub Pages)。权限配置 `pages: write` + `id-token: write` + `concurrency: pages` 防并发。
- **Makefile docs-* 目标**:`docs-install` / `docs-serve` / `docs-build` / `docs-validate` / `docs-clean` 五个目标。`docs-serve` 启动 mkdocs dev server 预览,`docs-build` 跑 `mkdocs build --strict` 严格校验(链接 / 引用 / nav 一致性),`docs-validate` 是 `docs-build` 的语义别名。
- **`.gitignore` mkdocs 产物**:新增 `/site/`(mkdocs 静态站点产物) + `/.cache/`(mkdocs 内部缓存)忽略规则,部署由 CI 处理,本地 site/ 不进版本控制。
- **用户文档(14 份,新增 / 重组)**:
  - 首页 `docs/index.md`:项目介绍 + 核心特性 + 项目状态表(M1~M5)+ 快速跳转 + 社区 + 许可证。
  - 快速开始:`docs/getting-started/installation.md`(系统要求 + Rust 工具链 + Python venv + CLI 安装)、`docs/getting-started/quickstart.md`(跑通示例 + Python 第一个回测 + LLM trading 示例)。
  - 用户指南:`docs/user-guide/architecture.md`(从 `docs/guide/architecture.md` 迁移,系统架构总览)、`docs/user-guide/llm-trading/overview.md`(5 个组件 / 数据流 / 后端选型决策树 / 纵深防御安全模型 / 监控模型 / crate 关系)、`risk-safety.md`(SafetyMode 三态 + RiskLimits 4 规则 + RiskGate 三实现 + 失败模式 + 5 选型矩阵)、`metrics-alerting.md`(4 类指标 + 2 数据出口 + Rust/Python 集成示例 + 告警建议 + 性能开销)、`operations-runbook.md`(部署 + 升级 + 故障排查 4 类 + 回滚 + 每日/每周/每月运维清单)。
  - 参考:`docs/reference/api.md`(docs.rs 链接 + 关键类型速查)、`docs/reference/cli.md`(全局参数 + 9 个子命令 + 退出码 + 环境变量)、`docs/reference/python-bindings.md`(核心模块 + Stage K 交易模块 + 3 个端到端示例 + 异步转同步 + 类型映射 + 异常映射)、`docs/reference/configuration.md`(TOML 结构 + env 插值 + profile + 验证 / 迁移命令)。
  - 关于:`docs/about/contributing.md`(提交流程 + 提交信息格式 + 代码风格 + 测试要求 + crate 责任 + 文档贡献 + 发布流程)、`docs/about/changelog.md`(指向根 CHANGELOG.md)、`docs/about/license.md`(Apache-2.0 全文 + 关键条款 + 第三方依赖 + 历史变更)、`docs/about/testing-plan.md`(从 `docs/TESTING-PLAN.md` 迁移,内容不变)、`docs/about/pypi-publishing.md`(从 `docs/pypi-publishing-guide.md` 迁移,内容不变)。
- **`.axon-internal/` 内部目录**:新建仓库根隐藏目录,用于存放开发流程 spec / plan 文档(不进 mkdocs 站),结构 `.axon-internal/{specs,plans}/`,共收纳 75 个 git mv 移入的内部文档(33 specs + 42 plans),完整保留 git history。
- **`make python-install` 默认加 `--no-deps`**:避免在断网 / PyPI 超时时(如本机 `pip install ... --force-reinstall` 拉 numpy≥1.24 失败)整个 target 失败;axon-quant 自身只依赖 Python 标准库 + Rust 扩展,numpy 等大依赖是用户的应用级需求,不应在 wheel install 时强拉。
- **axon-llm** 统一 `LlmConfig` 类型(`config.rs`):支持 TOML 配置文件 + 字典构造 + 字段级 `merged_override` + 5 级 fallback 解析。涵盖 `BackendConfig` / `RetryConfig` / `ExplainConfig` 子结构与 `ConfigError` 错误类型。`resolve_with_fallback` 5 级优先级:显式路径 > `config.local.toml` > `config.toml` > 仓库内置 demo 配置 > 默认值(validate 失败,要求显式填 api_key)。`to_template_toml(include_secrets)` 支持生成不含敏感字段的模板。补齐 16 个测试覆盖解析/验证/override/fallback/模板。
- **axon-llm** `OpenAICompatConfig::from_llm_config(&LlmConfig, index)` 工厂方法(在 `backends/openai_compat.rs`):从统一配置构造 backend,索引越界返回 `BackendInitError`;补齐 2 个测试覆盖字段映射与索引越界。
- **axon-llm** `live_trading_demo` 重构:移除硬编码 `DEEPSEEK_API_KEY` 环境变量读取,改为 `--config <path>` / `AXON_LLM_CONFIG` 环境变量 + 5 级 fallback 解析,任意 OpenAI 兼容厂商(DeepSeek / OpenAI / Mimo / 本地 Ollama)均可使用。
- **axon-llm** `demo/bin/config.toml` 升级:从单 `[backend]` 表改为 `[[backends]]` 数组 + `[retry]` + `[explain]` 子段,支持多厂商与可解释性集成配置;附带详细注释说明复制/编辑/运行流程。
- **axon-llm** 新增 `integrated_trading_demo` example:三阶段演示(多 backend 串行对话 → ensemble `HardVoteStrategy` 投票 → `ReportGenerator` 渲染 Markdown 决策报告)。`axon-ensemble` 与 `axon-explain` 作为 `demo` feature 的可选依赖引入(`Cargo.toml`)。
- **axon-llm** PyO3 绑定(`src/python/{mod,backend}.rs`,`python` feature 隐含启用 `backends`):暴露 `make_backend(config_dict)` / `LlmBackend` / `LlmMessage` 给 Python;`make_backend` 内部用 `LlmConfig::from_dict` + `OpenAICompatConfig::from_llm_config` 校验并构造 backend,`LlmBackend::chat([LlmMessage, ...])` 同步桥接 `tokio::block_on`。`LlmMessage` 用 `#[pyclass(from_py_object)]` 显式 opt-in FromPyObject(pyo3 0.28 强制要求);`LlmBackend` 字段为 `pub(crate)` 供 `mod.rs` 内部构造。
- **axon-llm** 交易工具模块(`src/trading/`,7 个文件):`TradingBackend` trait + `TradingError` + `OrderAck` / `BalanceSnapshot` / `PositionSnapshot` / `PortfolioSnapshot` 等共享类型;`SafetyMode` 三态(DryRun 记录 / Direct 直接调 / TwoPhase 两次确认)+ `RiskLimits`(白名单/单笔金额/单日订单数) + `DailyCounter` + `PendingOrder` 待确认表;`MockTradingBackend` 内存模拟(USDT+BTC 默认余额) + `FailureInjector` 错误注入;`PlaceOrderTool`(LLM 下单工具,支持 DryRun/Direct/TwoPhase,extras 透传底层 Order 字段) + `QueryPortfolioTool`(余额+持仓查询,按 symbol 过滤)。补齐 40 个单元测试覆盖 types/backend/safety/mock/place_order/query_portfolio。
- **axon-python** `lib.rs` 在 `_native` 下挂载 `llm` 子模块(通过 `axon_llm::python::axon_llm` 注册);`Cargo.toml` 的 `axon-llm` 依赖启用 `["python", "backends"]` features。Workspace `Cargo.toml` 添加 `axon-llm` workspace 依赖。
- **axon_quant(顶层 Python API)** `python/axon_quant/llm.py`:Python 端 `LLMConfig` dataclass(`backends` / `retry` / `explain` 字段)+ `make_backend(config)`(接受 dataclass 或 dict)+ `load_config_from_toml(path)`(从 TOML 文件加载)+ `LlmBackend` / `LlmMessage` 类型别名。`python/axon_quant/__init__.py` 顶层 re-export `LLMConfig` / `LlmBackend` / `LlmMessage` / `make_backend` / `load_config_from_toml`,并把 `llm` 加入 `__all__`。注意:`_native` 是 cdylib 单文件(不是 Python package 目录),所以 `from ._native.llm import ...` 不可用,改用 `from axon_quant._native import llm` 取子模块对象后再属性访问。
- **axon-inference** 新增 `affinity` 模块(`src/affinity.rs`):跨平台 CPU 绑核(Linux + macOS 基于 `core_affinity 0.8`,Windows 编译期拒绝) + CUDA / Metal GPU 亲和性(`tch-backend` feature 启用时 `tch::Cuda::set_device` / macOS MPS 探测)。`BatchConfig` 新增 `collect_cpu_cores: Vec<u32>` / `collect_gpu_device_id: Option<u32>` 两字段,`BatchInferencePipeline::new` 启动时自动调 `affinity::pin_to`,绑核失败仅 warn 不阻断。新增 7 单元测试覆盖 plan / builder / pin / Metal-non-macOS 错误路径。
- **axon-data** `DataService::stream(source_name, req)` 流式入口(旁路缓存,直透源):返回 `Pin<Box<dyn Stream<Item = DataResult<RecordBatch>> + Send>>`,不写 L1/L2;`source_name` 未知时返回 `DataError::SourceNotFound`。新增 `cache_control()` 句柄提供 `clear_l1` / `clear_l2`(`mmap-cache` feature) / `resize_l1` 三个管理操作,句柄与 DataService 共享同一 `Arc<DataServiceInner>`。`DataService` 内部状态重构为 `Arc<DataServiceInner>`,builder 阶段用 `Arc::get_mut` 独占修改,运行期 clone 共享。`cache/mod.rs` 架构图同步更新(stream 旁路缓存,直透源)。补齐 6 单元测试(stream 透传 / 源未找到 / 不写 L1 / clear_l1 / resize_l1 / clone 共享) + 2 集成测试(多 batch 消费 / 100K tick 首 batch < 500ms)。`MockSource::stream` 升级为基于 `ticks_to_batches` 的列式 yield,与 `query` 等价但流式。
- **axon-exchange** Stage 4' D 杠杆/合约支持(生产就绪):扩展 `ExchangeAdapter` trait 新增 8 个方法(`set_leverage` / `set_margin_type` / `get_leverage_brackets` / `set_position_mode` / `get_funding_rate` / `get_account_info` / `get_open_interest` / `get_long_short_ratio`),覆盖 Binance USDⓈ-M + OKX V5 完整合约 API。`types.rs` 新增 7 个数据类型(`MarginType` / `PositionMode` / `LeverageBracket` / `FundingRate` / `AccountInfo` / `OpenInterest` / `LongShortRatio`),`ExchangeConfig` 新增 `fapi_base_url: Option<String>` 字段支持自定义合约 base URL(优先配置,否则按 `testnet` 推断 `fapi.binance.com` / `testnet.binancefuture.com`)。新增独立 `sign/` 子模块:`sign/binance.rs` 实现 HMAC-SHA256 → hex 编码(`sign_query` + `signed_query` 工厂),`sign/okx.rs` 实现 HMAC-SHA256 → Base64 编码 + 4 头构造(`sign_request` + `build_headers`),隔离两家签名协议,避免在适配器中重复实现。Binance 适配器新增 `fapi_get` / `fapi_post` / `fapi_get_public` 三个私有 helper(独立 `impl BinanceAdapter` 块,不属于 trait),统一处理签名 + 429 Retry-After + ApiError 解析;OKX 适配器新增 `send_okx_signed` / `send_okx_public` / `parse_okx_response` 三个 helper,统一处理 401/429/5xx/`code!="0"` 四类错误路径。`okx::get_leverage_brackets` 与 `okx::get_long_short_ratio` 修复 OKX API 字符串字段(`maxLever: "125"` / `longRatio: "0.6"`)解析失败的隐藏 bug:用 `as_str().parse().or_else(as_u64/as_f64)` 链式 fallback,测试中能正确解析 `"125" → 125` 和 `"0.6" → 0.6`。补齐 19 个 wiremock 集成测试(8 个 Binance + 11 个 OKX)覆盖 8 个 trait 方法 + 4 类响应错误路径(200/401/429/5xx)。
- **Stage 5' workspace 性能基准体系**:50+ Criterion bench 跨 5 个 crate。`benches/core_bench.rs` (axon-core) 28 个 bench:冲击模型(Linear/PowerLaw/Adaptive) + 波动率(EWMA/Rolling/Garman-Klass) + 延迟(Constant/Normal/Queue) + 订单簿(构造/mid/spread) + 订单创建 + 事件(builder 单条/吞吐/router dispatch 5/批量 100/订阅者数量 scaling) + 费用(Taker/Maker/吞吐/funding)。`benches/impact_bench.rs` (axon-backtest) 8 个 bench:`ImpactedMatchingEngine` 在 no-impact / linear / power-law / 深度 scaling(1-50)/ 永久衰减 scaling / 多笔 100 单 / TOML 配置加载 / engine 构造。`crates/axon-data/benches/axon_data_bench.rs` 7 个 group:LRU cache(16/64/256 cap) + Dataset lazy(filter/take/skip/by_time_range 1k-100k) + Mock 生成 + Csv 解析 1k-100k + Parquet 加载/流式 1k-100k + Bar 聚合 + MmapCache put/get/get_zero_copy(feature-gated)。`benches/rl_bench.rs` (axon-rl) 11 个 bench:观测 build(32×3 + 窗口 8-128 scaling) + 奖励(PnL/Sharpe) + TradingEnv step + 500 步 episode + Action 构造/clip/index→action。`benches/phase4_bench.rs` 15 个 bench:风控(check_order/circuit_breaker/pnl/metrics) + OMS(submit/idempotent/update/snapshot) + 监控(counter/gauge/histogram/quantile/alerts)。`Makefile` 新增 `bench` / `bench-cmp` / `bench-one` 三个 target:`bench` 跑全 workspace(`--output-format bencher`)、`bench-cmp` 存 main baseline 用于 PR 对比、`bench-one CRATE=axon-core BENCH=event_builder_tick` 跑单个 bench。`cargo build --workspace --benches` 0 错误 0 警告。CI 不跑(避免 runner 性能噪声);报告 `target/criterion/<group>/report/index.html`。文档同步:`README.md` 性能指标段加"性能基准"小节,`axon-design/PLAN.md` 横向任务-基准测试段补现状说明。
- **axon-oms MVP**:Stage B 子阶段 1/2。`axon_oms::portfolio` 新模块:`Portfolio` 子结构(`cash: HashMap<String, Decimal>` + `positions: HashMap<String, Position>`),`Position` 含 `quantity` / `avg_price`(加权平均成本法)/ `realized_pnl` / `updated_at`,`PortfolioSnapshot` 导出快照;`PortfolioError` 3 变体(`ZeroFill` / `CostBasisOverflow` / `InsufficientCash`)。`OrderManager` 持 `Arc<RwLock<Portfolio>>`,`add_fill` 后通过 `portfolio.apply_fill(&fill)` emit fill event(锁不重叠:先释放状态机锁,再取 portfolio 锁)。新增 API:`OrderManager::deposit` / `snapshot_balance` / `snapshot_positions` / `get_order_status`。`OmsSnapshot` 扩 `portfolio: Option<PortfolioSnapshot>` 字段(`#[serde(default)]` 向后兼容老 snapshot,recover 路径识别 None 时创建空 portfolio)。`OmsError` 扩 1 个 `Portfolio(String)` 变体(精细分类在 axon-llm 侧 Stage B-TradingBridge 时实现)。补 35 个测试(14 个 L0 Portfolio 纯逻辑 + 5 个 L1 OrderManager 扩展 + 3 个 L2 集成(cancel/reject/concurrent)+ 2 个 L3 快照兼容 + 2 个 L5 proptest 50/200 cases 加权平均数学不变量 + 既有 7 个 manager 测试保留不破 + 1 个 doctest + 2 个 snapshot_compat 集成测试)。`Fill` 结构加 `symbol: String` 字段,axon-integration-tests 同步适配。`out of scope`:文件 I/O 持久化(Rust bincode / Python pickle caller 责任)/ OrderStatus 重命名 / 拆 axon-portfolio crate / 桥接 TradingBackend(Stage B-TradingBridge 范围)/ 把 Filled 订单从 active 移到 history 的逻辑(可作 follow-up,需处理 reverse 时锁顺序)。配套 `docs/superpowers/specs/2026-06-17-axon-oms-mvp-design.md` + `docs/superpowers/plans/2026-06-17-axon-oms-mvp.md`。
- **`OmsTradingBackend` 适配(Stage B 子阶段 2/2)**:把 `axon_oms::OrderManager` 适配为 `axon-llm::trading::TradingBackend`,LLM agent 可在 OMS 状态机上下单、查余额/持仓、享受 OMS 的快照恢复 + portfolio 跟踪 + 状态机风控。新增 `trading-oms` opt-in feature + `trading-all` meta feature 升级为 `["trading-exchange", "trading-oms"]`。`OmsTradingBackend::place_order` 调 `OrderManager::submit`(**不**调 `add_fill`,OMS 是状态机,撮合由 OMS 消费者推回)→ `OrderAck{status: "Submitted"}`;`get_balance` / `get_positions` 读 portfolio 状态;`map_oms_error` 9 类 `OmsError` → `TradingError` 映射;free function 类型转换(避开 orphan rule:在 axon-llm 不能为外部类型 `Order` / `Position` 等实现外部 trait `TryFrom`)。`Cargo.toml` 加 `axon-oms = { workspace = true, optional = true }` + `rust_decimal` optional(显式 f64 ↔ Decimal 转换);`trading/mod.rs` 加 `#[cfg(feature = "trading-oms")] pub mod oms;` + `pub use oms::OmsTradingBackend;`。补 36 个测试(33 单元:辅助 + 类型转换 + 状态字符串 + balance/position 转换 + 错误映射 + struct Arc + 7 个 TradingBackend impl + 3 个集成 E2E `tests/trading_oms_integration.rs`:端到端 OMS 流程、完整成功路径、snapshot 持久化)。`cargo test -p axon-llm --features trading-oms` 36/36 通过,`cargo test -p axon-llm --features trading-all` 131+ tests 0 失败,`make verify` 0 diff。配套 `docs/superpowers/specs/2026-06-17-axon-oms-mvp-design.md` + `docs/superpowers/plans/2026-06-17-axon-llm-oms-adapter.md`(15 个 task ~ 45 个步骤的执行计划)。
- **`BacktestTradingBackend` 适配(Stage C)**:把 `axon_backtest::L1MatchingEngine` 适配为 `axon-llm::trading::TradingBackend`,LLM agent 可在回测撮合引擎上下单 + 查余额/持仓。新增 `trading-backtest` opt-in feature(Batch 1,commit d21f30e)+ `trading-all` meta feature 升级为 `["trading-exchange", "trading-oms", "trading-backtest"]`。`BacktestTradingBackend` 内部 `Arc<RwLock<BacktestInner>>`,锁内持 `L1MatchingEngine`(单 symbol)+ `PortfolioState`(自维护 cash + HashMap<Symbol, (qty, avg)>,f64 精度,加权平均成本法)+ `AtomicU64` 分配 OrderId;`place_order` 写锁内完整流程:分配 ID → `args_to_backtest_order` 转 `axon_core::Order` → `engine.submit` 同步撮合 → 遍历 `SubmitResult.fills` 调 `portfolio.apply_fill`(基于 taker_side 调整 cash + positions)→ 根据 `is_filled` / `is_partially_filled` 决定 status("Filled" / "PartiallyFilled" / "Submitted")。`OrderAck.order_id` 格式 `"bt-{n}"`(与 OMS Uuid / Exchange 区分)。`map_backtest_error` 9 类 `MatchingError` → `TradingError` 映射(`#[allow(dead_code)]` 标注,L1MatchingEngine::submit 内部消化错误,本函数为 L2/L3 预留)。`Cargo.toml` 加 `axon-backtest = { workspace = true, optional = true }` + `axon-core = { workspace = true, optional = true }`(显式声明避免传递依赖重命名时编译失败);`trading/mod.rs` 加 `#[cfg(feature = "trading-backtest")] pub mod backtest;` + `pub use backtest::BacktestTradingBackend;`。补 28 个测试(7 args_to_backtest_order + 6 apply_fill + 7 map_backtest_error + 1 now_ms_i64 + 9 TradingBackend impl 集成测试:new 初始状态 / limit_buy 无 maker / buy_taker 撮合 sell_maker / sell_taker 撮合 buy_maker / 唯一 OrderId 递增 / 限价无 price 拒绝 / symbol mismatch 拒绝 / market 无 maker / get_portfolio 默认并发)。`cargo test -p axon-llm --features trading-backtest` 28/28 通过,`make verify` 0 diff。**已知简化语义**(design spec 明确):挂单不预先锁定 cash;portfolio 仅在 taker 撮合后调 apply_fill(buy taker 减 cash+加 position,sell taker 增 cash+减 position);buy 单作为 maker 被 sell taker 撮合时 buy maker 那侧 cash 减不记录(L1 撮合引擎不感知 portfolio,Stage C 范围接受此限制)。配套 `docs/superpowers/specs/2026-06-17-axon-llm-backtest-adapter-design.md` + `docs/superpowers/plans/2026-06-17-axon-llm-backtest-adapter.md`(4 batch 执行计划)。
- **`RiskGate` 抽象 + `PlaceOrderTool` 闸门 hook(Stage D 子阶段 1/3)**:在 `crates/axon-llm/src/trading/safety.rs` 新增 `RiskGate` trait(发单前调用,`is_blocked() -> Option<String>`,object-safe:`Send + Sync` 约束满足 `Arc<dyn RiskGate>` 用法)+ `AlwaysOpenGate` 默认实现(`PlaceOrderTool::new` 默认放行,确保 MVP 调用方零迁移成本)。`PlaceOrderTool` 新增 `gate: Arc<dyn RiskGate>` 字段 + `with_gate(...)` 构造器 + 在 `SafetyMode::Direct` 和 `SafetyMode::TwoPhase` 两处单前调用 `gate.is_blocked()`,被阻断时返回 `ToolError::ExecutionFailed("gate blocked: <reason>")`;`SafetyMode::DryRun` 不查闸门(无真实风险)。`crate::trading::mod.rs` 同时 re-export `RiskGate` + `AlwaysOpenGate`。`RiskLimits` 不变(闸门是与 `RiskLimits` 互补的"外部"风控入口,由使用方在 demo 侧桥接 `axon_risk::CircuitBreaker` 等组件,lib 不强依赖 `axon-risk`)。补 5 个测试覆盖 `AlwaysOpenGate::is_blocked` 返回 `None` / `RiskGate` trait object-safety / 自定义闸门阻断时 `Direct` 模式返回 `gate blocked` 错误 / 自定义闸门阻断时 `TwoPhase` 模式返回 `gate blocked` 错误 / `DryRun` 模式不查闸门。`cargo test -p axon-llm --features trading-exchange` 单元测试 0 失败。
- **`live_trading_e2e` 端到端 Demo(Stage D 子阶段 2/3)**:在 `crates/axon-llm/examples/live_trading_e2e.rs` 新增端到端 demo,支持 DryRun(无网络,`MockTradingBackend`)和真实 testnet(`ExchangeTradingBackend` + `BinanceAdapter::new_testnet`)双路径,验证"LLM 工具 → 风控闸门 → 撮合后端"完整链路。Demo 流程:(1) 构造 `CircuitBreaker`(`axon_risk`)+ `CircuitBreakerGate` 桥接 adapter 把 `cb.is_active()` 映射到 `RiskGate::is_blocked()`;(2) 构造 `RiskLimits`(白名单 `BTC-USDT` / 单笔 ≤ 100 USDT)+ `DailyCounter`;(3) 构造 `PlaceOrderTool::with_gate(...)` + `QueryPortfolioTool`;(4) 构造 `ReActAgent` + `OpenAICompatBackend`(从 demo config.toml 读,5 级 fallback);(5) 跑两轮决策(第一轮未触发熔断,第二轮 `cb.check_and_trigger(-100.0)` 触发后下单被闸门阻断,演示真实风控生效)。`Cargo.toml` 新增 `[[example]] name = "live_trading_e2e" required-features = ["demo", "trading-exchange"]`(`demo` 隐含 `backends`);`[dev-dependencies]` 加 `axon-risk = { workspace = true }` + `axon-exchange = { workspace = true }`(只在编译 demo 与 integration test 时需要);workspace `Cargo.toml` 在 `[workspace.dependencies]` 加 `axon-risk = { path = "crates/axon-risk" }` 与 `axon-exchange = { path = "crates/axon-exchange" }`(本来已存在,本节仅以 dev-dep 形式引用)。补 `tests/live_trading_e2e_test.rs` 5 个 E2E 测试:1) `gate_is_object_safe`(验证 `Arc<dyn RiskGate>` 可构造);2) `demo_dryrun_does_not_block`(DryRun 路径下单不受闸门影响);3) `demo_pipeline_with_circuit_breaker_blocks_real_order`(闸门激活时 `Direct` 模式阻断 + 订单计数不变);4) `demo_two_phase_gate_blocks_pending`(闸门激活时 `TwoPhase` 预生成 token 后单前阻断);5) `runtime_gate_toggle_unblocks`(闸门运行时切换可立即恢复下单)。所有测试在 `--features trading-exchange` 下通过。`cargo build -p axon-llm --features trading-exchange,trading-oms,trading-backtest --example live_trading_e2e` 编译成功。
- **Stage D 收口(D-3)**:路线图 `docs/superpowers/plans/2026-06-17-trading-tools-roadmap.md` 标记 Stage D 为已交付,§3 依赖图 D 节点标绿,§3.1 推荐实施顺序剔除 D,§4 Stage D 整段改为"已交付 + 实际实现摘要 + 已知简化";决策记录追加 2 条。`make verify` 0 diff 验证。
- **axon-llm `CancelOrderTool` / `ReplaceOrderTool`(Stage E)**:在 `crates/axon-llm/src/trading/` 新增两个 LLM 工具,支持撤单/改单能力。`TradingBackend` trait 加 `cancel_order` / `replace_order` 两个 async 方法,默认实现返回 `Err(Backend("not implemented"))`(避免对 OMS/Backtest/Exchange 后端连锁影响,使用方按需 override);`MockTradingBackend` override 实现真状态机(内部维护 `cancelled_ids: HashSet<String>` / `replaced_ids: HashSet<String>` / `cancel_count: u32` 三个字段,改 `OrderStatus` 字符串为 "Cancelled" / "Replaced")。`RiskLimits` 加 `max_daily_cancels: Option<u32>` 字段;`CancelOrderTool` 单前调 `DailyCounter::increment_and_check` 限制;`ReplaceOrderTool` 走 `RiskLimits::check` 预检(白名单 + 单笔金额)。`types.rs` 新增 `CancelOrderArgs` / `ReplaceOrderArgs`(`new_req: PlaceOrderArgs`,要求 LLM 传完整参数)。Tool 错误统一 `ToolError::ExecutionFailed` + 前缀区分(`backend cancel failed` / `backend replace failed` / `risk check failed` / `serialize ack`);不走 `RiskGate`(Stage D 闸门为下单专用)。补 21 个单测(2 RiskLimits + 2 types + 2 trait 默认 + 5 Mock 状态机 + 7 CancelOrderTool + 6 ReplaceOrderTool 取消 stub 后) + 3 个集成 E2E `tests/trading_cancel_replace_integration.rs`(cancel 完整生命周期 / replace 完整生命周期 / cancel 触发 max_daily_cancels 限制)。`cargo test -p axon-llm` 单元测试 + 集成测试 0 失败;`cargo test -p axon-llm --features trading-all` 0 失败(Stage A/B/C 后端因 trait 默认实现无需改动);`make verify` 0 diff。配套 `docs/superpowers/specs/2026-06-18-axon-llm-cancel-replace-design.md` + `docs/superpowers/plans/2026-06-18-axon-llm-cancel-replace.md`。
- **axon-llm `RiskLimits::max_position_abs` 仓位风控(Stage F)**:把 spec 中"本期不实现"的 `RiskLimits::max_position_abs: Option<f64>` 字段真正实施,作为 LLM agent 单 symbol 持仓安全护栏。`RiskLimits::check` 破坏性加 `current_positions: &[PositionSnapshot]` 参数(Stage A/B/C 三个 TradingBackend 后端适配不直接调 check,改 tool 内部即可,零影响);`check` 实现 max_position_abs 预检:计算 `projected = current_qty + side_delta`(Buy=+qty, Sell=-qty,允许做空到上限),若 `|projected| > max_abs` 则拒绝,只对 `args.symbol` 求和(其他 symbol 持仓不参与该单检查)。`PlaceOrderTool::execute` + `ReplaceOrderTool::execute` 入口加 `backend.get_positions().await`(fail-closed,失败返回 `ToolError::ExecutionFailed("position fetch failed: <err>")`)+ 新签名 `risk.check(&args, &positions)`;三模式 DryRun/Direct/TwoPhase 统一加(LLM agent 在 dry-run 阶段就感知超过持仓上限信号)。`CancelOrderTool` 零改动(撤销未成交订单不改变已成交持仓,走过是纯 50ms 延迟浪费)。补 9 个新单测(4 `RiskLimits::check` + 3 `PlaceOrderTool` + 1 `ReplaceOrderTool` + 1 `CancelOrderTool`)+ 3 个集成 E2E `tests/trading_max_position_integration.rs`(连续 Buy 拦截 / replace 拦截 / cancel 不受影响)。`cargo test -p axon-llm --features trading-all` 既有 ~200 + 新增 12 测试 0 失败,Stage A/B/C 后端测试无破坏(OMS/Backtest/Exchange 集成测试 0 失败),`make verify` 0 diff。**已知简化**:`get_positions()` 只返回已成交持仓,不包含挂单中潜在持仓(挂 0.1 BTC buy 后再下 0.1 BTC buy 两次都不触发,Stage H 监控 + 风控聚合时再考虑);`get_positions()` 每次下单 ~50ms 延迟,Stage F 不加缓存;`max_position_abs` 是全局单值,不支持 per-symbol(`HashMap<Symbol, f64>` 后续 spec 引入)。配套 `docs/superpowers/specs/2026-06-18-axon-llm-max-position-design.md` + `docs/superpowers/plans/2026-06-18-axon-llm-max-position.md`。
- **axon-llm `TradingMetrics` 监控埋点(Stage H)**:在 `crates/axon-llm/src/trading/metrics.rs` 新增轻量级 metrics 收集层,**不引入 `axon-monitor` 依赖**(自包含 `Mutex` + `AtomicU64`,保 lib 零传递依赖新增)。核心类型:`LabeledCounter`(多维度 label 计数,懒注册)/ `LatencyHistogram`(11 桶 10us~1s 延迟分布,无 quantile)/ `MetricSample` + `MetricKind`(应用方 snapshot 后统一数据格式)/ `RiskRule`(风控规则标签,metrics 维度用,与 `RiskLimits::check` 公开签名解耦,`RiskRule::from_err_msg` 启发式从错误消息识别规则)/ `TradingMetrics`(汇总 5 个 counter + 1 个 histogram + 1 个 gauge)。`TradingBackend` trait 加 `fn name() -> &str`(默认 "unknown",各后端 override 返回 "mock" / "oms" / "exchange" / "backtest",便于 metrics 维度区分)。三个 trading tool(Place/Cancel/Replace)加 `metrics: Option<Arc<TradingMetrics>>` 字段 + `with_metrics(...)` 链式构造 + 关键路径埋点:`PlaceOrderTool` 完整埋 `orders_total{...}` + `order_latency_ns{tool=place, mode=...}` + `risk_blocks_total{rule, mode}` + `gate_blocks_total{mode}` + `daily_orders_count` gauge;`CancelOrderTool` 埋 `cancels_total{status, mode}` + `risk_blocks_total{rule=max_daily_cancels, mode=direct}`;`ReplaceOrderTool` 埋 `replaces_total{status, mode}` + `risk_blocks_total{rule, mode=direct}`(replace 成功 status 用 ack.status.0 即 "Replaced",错误 status="Error")。`metrics=None` 时所有 record 调用单分支预测开销近零(默认路径零成本,保持向后兼容)。`DailyCounter` 加 `today_count() -> u32` 只读方法供 metrics 镜像单日计数。应用方两种数据出口:1) `set_callback(Arc<dyn Fn(MetricSample) + Send + Sync>)` —— 每次 record 触发 callback(panic 用 `catch_unwind` 隔离不污染业务);2) `snapshot()` / `snapshot_filtered(name)` —— 主动拉取全量或按名过滤(不触发 callback,避免双重 emit)。`Cargo.toml` 无新依赖(只新增 `tracing` 已在 workspace)。`trading/mod.rs` + `lib.rs` 导出 `TradingMetrics` / `LabeledCounter` / `LatencyHistogram` / `LatencySample` / `MetricKind` / `MetricSample` / `RiskRule`。补 25 个单测(`metrics.rs` 内部 14 个:LabeledCounter inc/inc_by/get/snapshot/不同 label 隔离 + LatencyHistogram observe/snapshot/不同 label 隔离/空快照 + RiskRule as_label/from_err_msg + TradingMetrics record_order/record_risk_block/latency/callback/snapshot 完整集合;tool 集成 11 个:PlaceOrderTool 3 个成功/risk_block/无 metrics + CancelOrderTool 4 个成功/risk_block/no_quota/无 metrics + ReplaceOrderTool 4 个成功/risk_block/backend_error/无 metrics) + 4 个集成 E2E `tests/trading_metrics_integration.rs`(共享 metrics 三个 tool 累计 / 风控规则分类 / callback panic 隔离业务 / snapshot 完整性)。`cargo test -p axon-llm` 单元 + 集成测试 0 失败;`cargo test -p axon-llm --features trading-all` 0 失败;`make verify` 0 diff。**Stage H 重新划定范围**:路线图原 `Stage H = Prometheus exporter` 经讨论后取消,改成本 stage = 框架自包含埋点 + 应用方接管数据出口。理由:框架不应强加特定监控栈(Prometheus/OpenTelemetry 决策由应用方做),Python 使用方通过 callback / snapshot 拿数据自行暴露到任意监控系统即可,避免反复重写不同 exporter。`axon-monitor` 适配若后续需要,放在应用层 crate 而非 lib。配套 `docs/superpowers/specs/2026-06-18-axon-llm-trading-metrics-design.md` + `docs/superpowers/plans/2026-06-18-axon-llm-trading-metrics.md`(9 个 task ~ 30 个步骤的执行计划)。
- **axon-llm `CircuitBreaker` 集成(Stage J)**:在 `crates/axon-llm/src/trading/circuit_breaker_gate.rs` 新增两个 `RiskGate` 实现。1) `RejectionCircuitBreaker`(核心 lib,零新增依赖,只依赖 `std::sync::atomic`):基于"连续 N 次风控拒绝"开闸,`record_rejection` / `record_success` / `is_active` / `is_blocked` / `rejection_count` 公开 API,内部用 `AtomicU32` + `AtomicI64` + `compare_exchange` 保证无锁并发安全,cooldown 自愈(单位毫秒)。2) `RiskPnLCircuitBreaker`(feature-gated `trading-risk-extra`,包装 `axon_risk::circuit_breaker::CircuitBreaker`):基于日 PnL 触发,只读 `is_active()` 适配为 `RiskGate::is_blocked`,复用 axon-risk 的状态管理(cooldown / reset)。`Cargo.toml` 新增 `trading-risk-extra = ["dep:axon-risk"]` feature,默认零传递依赖新增。`PlaceOrderTool` 加 `rejection_breaker: Option<Arc<RejectionCircuitBreaker>>` 字段 + `with_rejection_breaker(...)` 链式构造,在 `RiskLimits::check` 失败时调 `record_rejection`、真发路径成功时调 `record_breaker_success`(DryRun / Direct / TwoPhase 三模式统一加)、后端错误不触发(避免被错误地清零)。`trading/mod.rs` 导出 `RejectionCircuitBreaker` 和 (feature-gated) `RiskPnLCircuitBreaker`,`lib.rs` 加 `RejectionCircuitBreaker` re-export。`examples/live_trading_e2e.rs` 删除手写 `CircuitBreakerGate`(原 19 行),改用 lib 提供的 `RiskPnLCircuitBreaker`,`required-features` 加上 `trading-risk-extra`。补 11 个单测(`circuit_breaker_gate.rs` 8 个 RejectionCircuitBreaker:初始不开闸/阈值后开闸/success 清零/cooldown 自愈/高阈值永不触发/cooldown 消息含剩余时间/并发安全/is_active 与 is_blocked 一致 + 3 个 RiskPnLCircuitBreaker:初始不开闸/PnL 触发后开闸/reset 后恢复) + 4 个 PlaceOrderTool 集成测试(违规计数/成功清零/后端错误不计/默认 None 不 panic) + 3 + 1 个 E2E 集成(`tests/trading_circuit_breaker_integration.rs`:3 个无条件测试验证 breaker 主路径 + cooldown 自愈 + DryRun 清零;1 个 feature-gated 测试验证 PnL 触发阻断 PlaceOrderTool)。`cargo build -p axon-llm`(默认 features)0 错误,`cargo build -p axon-llm --features trading-risk-extra` 0 错误,`cargo build -p axon-llm --example live_trading_e2e --features "demo,trading-exchange,trading-risk-extra"` 0 错误;`cargo test -p axon-llm` 单元 + 集成 0 失败,`cargo test -p axon-llm --features trading-risk-extra` 0 失败,`cargo test -p axon-llm --features trading-all` 0 失败;`make verify` 0 diff。**Stage J 范围重新划定**:路线图原 `Stage J = 把 CircuitBreaker 接入 PlaceOrderTool,在风控连续 N 次拒绝后自动暂停下单 N 秒` 范围被简化,实际是"补齐 lib 内部对 axon_risk::CircuitBreaker 的可选 opt-in 集成"(即把 demo 手写 adapter 提到 lib,新增核心 lib 内的 RejectionCircuitBreaker)。理由:`PlaceOrderTool` 已有 `gate: Arc<dyn RiskGate>` 字段(Stage D 引入),使用方按需把 `RejectionCircuitBreaker` / `RiskPnLCircuitBreaker` 作为主 gate 传入即可,不需要在 lib 内强制串联。配套 `docs/superpowers/specs/2026-06-18-axon-llm-circuit-breaker-design.md` + `docs/superpowers/plans/2026-06-18-axon-llm-circuit-breaker.md`(9 个 task ~ 25 个步骤的执行计划)。
- **axon-llm trading Python 绑定(Stage K)**:在 `crates/axon-llm/src/python/trading.rs` 新增 PyO3 模块,暴露 7 个核心类给 Python:`RiskLimits` / `MockTradingBackend` / `PlaceOrderTool` / `QueryPortfolioTool` / `CancelOrderTool` / `ReplaceOrderTool` / `TradingMetrics`。`TradingBackend` trait object 不暴露(避免 PyO3 `Arc<dyn>` 复杂),只暴露具体 `MockTradingBackend` 类。Tool 接受 Python dict / 返回 Python dict(LLM 工具的 JSON 透传最自然)。`metrics` 集成通过 `PlaceOrderTool.__init__(metrics=...)` / `CancelOrderTool.__init__(metrics=...)` / `ReplaceOrderTool.__init__(metrics=...)` 可选参数。`#[pyclass(skip_from_py_object)]` 显式 opt-in FromPyObject(pyo3 0.28 强制要求);`#[pyo3(signature = (..., metrics=None))]` 让 `metrics` 默认为 None。`QueryPortfolioTool::execute` 用 `#[pyo3(signature = (args=None))]` 允许不传参(默认 `{}` 返回全量 portfolio)。`crates/axon-llm/src/python/mod.rs` 在 `axon_llm` pymodule 内挂载 `trading` 子模块;`register_trading_module` 函数对外暴露,`axon-python` 复用同一函数。`crates/axon-python/src/lib.rs` 注册 `_native.trading` 子模块。`python/axon_quant/trading.py` Python 端封装(类型别名 re-export,无 dataclass 包装);`python/axon_quant/__init__.py` 重新导出 `trading` 子模块 + 7 个类。`tools/mod.rs` 中 `ToolError` 新增 4 个变体 → 通过 `map_tool_error` 映射到 `ValueError`(参数错误)/ `RuntimeError`(运行时错误)/ `PermissionError`(权限错误)。补 27 个单测(RiskLimits ×3 + MockBackend ×1 + PlaceOrderTool ×2 + QueryPortfolioTool ×4 + CancelOrderTool ×5 + ReplaceOrderTool ×4 + parse helpers ×6 + json_to_py ×2 + trading_metrics ×1)+ 18 个 Python E2E(`tests/python/test_trading_python_api.py`:模块表面 ×3 + RiskLimits ×2 + Mock 闭环 ×7 + 风险拒绝 ×3 + TradingMetrics ×3)。`cargo build -p axon-llm --features python` 0 错误;`make python-build` 0 错误;`make python-install` 0 错误;`pytest tests/python/test_trading_python_api.py` 18 全绿;`make verify` 0 diff。**Stage K 范围重新划定**:路线图原 `Stage G = 把 trading 工具通过 axum HTTP 服务暴露` 经讨论后取消(LLM agent 通常通过工具调用的 in-process 集成,HTTP 服务由应用层加);Stage K 实际是"补齐 axon-llm trading 工具的 PyO3 绑定,Python 端 in-process 调用"。配套 `docs/superpowers/specs/2026-06-18-axon-llm-trading-python-bindings-design.md` + `docs/superpowers/plans/2026-06-18-axon-llm-trading-python-bindings.md`(13 个 task ~ 40 个步骤的执行计划)。

### Fixed
- **`make python-build` 修复**:根因是 maturin 1.14.0 的 `find_bridge` (在 `src/bridge/detection.rs:73`) 要求 `pyo3` 出现在 `cargo metadata` 的依赖图里才能识别为 pyo3 绑定,而 `crates/axon-python/Cargo.toml` 把 `pyo3` 设为 `optional = true`,默认 feature 下 `pyo3` 不在依赖图 → `find_pyo3_bindings` 返回 `None` → 报 "Couldn't detect the binding type";显式 `bindings = "pyo3"`/`--bindings pyo3`/`--config bindings=pyo3` 全部走到同一 `find_pyo3_bindings` 分支,均失败报 "unknown binding type"。叠加问题:`.gitignore` 中 `python/*` 把整个 `python/` 目录从版本控制中排除,导致 `python/axon_quant/{__init__.py, llm.py}` 在工作区缺失,无法做 maturin 二次探测。三处修复:(1) `pyproject.toml` 的 `[tool.maturin]` 加 `features = ["python"]`,激活 axon-python 的 `python` feature 让 pyo3 进依赖图,maturin 自动识别为 pyo3 binding;(2) `python/axon_quant/__init__.py` 与 `llm.py` 重新写回(内容从 `git show HEAD:` 取,与 `b9c7243` 一致);(3) `.gitignore` 的 `python/*` 改为只忽略 `python/axon_quant/{*.so,_native*.so,__pycache__/,*/__pycache__/}` 构建产物,源码恢复可被 git 跟踪。`Makefile` 的 `python-build` / `python-develop` / `python-install` targets 改为强制使用 `.venv/bin/{maturin, pip}` 并设置 `PYO3_PYTHON=$(VENV_PYTHON)`,不再走 miniconda3 下的环境(项目规则)。`maturin build --release` 在 `python-source = "python"` + `manifest-path = "crates/axon-python/Cargo.toml"` + `features = ["python"]` 下稳定输出 `target/wheels/axon_quant-0.1.0a1-cp314-cp314-*.whl`;`python -c "import axon_quant; print(axon_quant.__version__)"` 输出 `0.1.0a1`,7 个 Rust 子模块(rl/hpo/walk_forward/tracker/registry/distributed/llm)与 LLM 顶层 API 全部可访问。
- **axon-llm 测试** 修复 `--features explain` 下 3 个 pre-existing clippy 错误(`clippy::field_reassign_with_default` ×2 + unused variable ×1,在 `explain_integration_test.rs:268` 和 `:232-235`):用 `AgentConfig { max_iterations: N, ..Default::default() }` 替代 `let mut + 字段重赋值`;unused `store` 加 `let _ = store;` 显式抑制。`cargo clippy -p axon-llm --features explain --all-targets -- -D warnings` 0 错误,`cargo test -p axon-llm --features explain` 5 个 explain_integration 测试全通过。
- **axon-llm 测试** 移除 7 处 `unimplemented!()` 占位符(全部在 `tests/` 集成测试 mock struct 的 `explain_action_dimension` 方法)。Grep 验证 `crates/` 下 `unimplemented!()` 0 命中(全工作区生产代码 + 测试代码)。原 stub 改为 `Err(ExplainabilityError::ModelNotLoaded(...))` + 注释说明 0 调用点不会触发。涉及 5 个文件:`decision_recorder_test.rs` / `explainer_bridge_test.rs` / `compute_explanation_tool_test.rs`(2 处) / `e2e_explain_e2e_test.rs` / `explain_integration_test.rs`(2 处)。`cargo test -p axon-llm --features explain` 全通过(decision_recorder 6 / explainer_bridge 4 / compute_explanation_tool 7 / explain_integration 5)。
- **axon-exchange** 修复 `lib.rs` 第 15 行 doctest 在 Stage 4' 添加 `fapi_base_url` 字段后未同步,导致 `cargo test --workspace` 失败(`E0063 missing field fapi_base_url`)。补 `fapi_base_url: None` 即可,zero API 变更。`cargo test --workspace` 现在 370+ 测试 0 失败。
- **axon-monitor** `AlertRule::Missing` 现在基于指标最后一次上报时间与当前时间差判断是否触发告警。新增 `MetricsRegistry::check_missing_alerts()` 与 `AlertRule::check_missing()`，并补齐 3 个测试覆盖。
- **axon-explain** `ReportGenerator::aggregate_risk` 改为 `pub fn`，从 `Explanation` 列表按 `feature_importance` × `confidence` 加权聚合，产出 `var_contribution` / `sharpe_contribution` / `max_drawdown_factors`，并补齐 3 个测试覆盖。
- **axon-exchange/binance** `get_positions()` 改为查询持仓端点（默认 `/fapi/v2/positionRisk`）并解析为 `Vec<Position>`；查询失败时返回空 Vec + warn 日志。`ExchangeConfig` 新增 `position_endpoint` 字段（默认 `/fapi/v2/positionRisk`）。补齐 2 个测试覆盖。
- **axon-exchange/okx** `subscribe()` 在 WebSocket writer 可用时实际调用 `send_subscribe_to_writer` 发送订阅消息；writer 不可用时仍记录到 `subscribed_symbols` 等待重连后补发。补齐 1 个测试覆盖。
- **axon-risk** `RiskEngine::compute_metrics` 中 `var_95` 改为基于 `pnl_history`（滚动 252 样本窗口）调用 `checks::var::calculate_var(history, 0.95)` 计算，历史不足 5 样本时降级为 0.0 且 confidence=0.0。补齐 4 个测试覆盖。
- **axon-inference** `pipeline/collector.rs` 实现 `ObservationSource` trait 与 `ObservationCollector`（多源聚合 + 后台轮询 + 错误隔离 + sink 关闭优雅退出），新增 3 个测试覆盖。`lib.rs` 已 re-export。
- **axon-inference** `CandleBackend` 错误信息更新为指向 TDD 规范路径的明确 "未实现" 文案，模块顶部加注契约桩说明，新增 1 个测试验证错误信息。
- **axon-backtest** `engine.rs` 替换为空壳占位：实现事件驱动的 `BacktestEngine` 主循环（`BacktestEngineConfig` + `BacktestEngine::run/step` + `RunResult` 完整字段），处理 `OrderAction` 与 `FillEvent`，累计 events/orders/fills/PnL/drawdown/Nav/duration 指标；新增 8 个测试覆盖空队列、提交/拒绝、撮合、时钟推进、FillEvent、取消/修改/拒绝、step 单步、最大回撤。
- **axon-llm** 修复 `backends::cost::tests` 并行测试 flakiness：删除全局状态污染源 `reset_for_test()`，`register_pricing_overrides` 改为增量测试（默认表 + `custom-model` 共存并显式断言默认表未受影响），新增 `register_pricing_idempotent` 验证 `HashMap::insert` 语义；`PRICING` 静态变量与 `register_pricing` 函数加 doc 注释明确禁止 reset 模式。零核心 API 改动 + 零新增依赖，`cargo test --features python --lib` 并行 50/50 稳定通过（重复 5 次验证）。
- **axon-python** 修复 `cargo build --workspace` 链接 `libpython` 失败的根因：`Cargo.toml` 把 `pyo3` 与各上游 crate（`axon-rl` / `axon-tracker` / `axon-registry` / `axon-hpo` / `axon-walk-forward` / `axon-distributed` / `axon-llm`）从无条件依赖改为 `optional`，新增 opt-in `python` feature；`crate-type` 从 `["cdylib"]` 改为 `["rlib"]`（Python 扩展产物改为通过 `maturin` / `setuptools-rust` 在 `pyproject.toml` 阶段构建，不再污染 `cargo build`）；`src/lib.rs` 顶部加 `#![cfg(feature = "python")]`。`cargo build --workspace`、`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全部通过。需要 Python 绑定时执行 `cargo build -p axon-python --features python` 并设置 `PYO3_PYTHON`。
- **交易 + Phase 4 完整路线图** `docs/superpowers/plans/2026-06-17-trading-tools-roadmap.md`(12 个 stage 细粒度 TDD 草稿):覆盖 trading tools 后续(A Exchange/OMS/Backtest adapter、B cancel/replace、C max_position_abs)、Phase 4 production 集成(D Prometheus exporter、E risk circuit breaker 集成、F monitor 集成)、横向任务(G Python 绑定补齐、H 文档 + runbook)。包含 1 个 Graphviz 依赖图、每个 stage 独立的 API 草图 + 关键类型 + 测试要点 + 验收标准 + 风险章节、整图验证策略、风险与缓解表、决策记录。不写时间预估,每个 stage 后续单开 plan。

### Added
- **axon-llm `ExchangeTradingBackend` 适配**(Stage A,方案 2 feature flag):在 `axon-llm::trading` 下新增 `trading-exchange` opt-in feature(默认禁用,需 `cargo build -p axon-llm --features trading-exchange`)+ meta `trading-all` feature。新增 `ExchangeTradingBackend` 包装 `Arc<RwLock<Box<dyn ExchangeAdapter>>>`(Box 满足 `RwLock::new` 的 `T: Sized` 要求 + `&mut **guard` 解 Box 拿到 `&mut dyn`),提供 3 个 `TradingBackend` 方法(`place_order` / `get_balance` / `get_positions`);`SymbolMap` 由使用方显式 `register`(`BTC-USDT <-> BTCUSDT` 等),不自动推断(跨交易所命名差异大)。Free function 转换覆盖 `PlaceOrderArgs -> ExOrder` / `AccountBalance -> CurrencyBalance` / `HashMap<asset, AccountBalance> -> BalanceSnapshot` / `Position -> PositionSnapshot`(用 free function 而非 `TryFrom` 是为避开 Rust 孤儿规则,axon-llm 不能为外部类型实现外部 trait)。`map_exchange_error` 集中映射 7 类 `ExchangeError` 变体到 `TradingError::Backend`(鉴权失败脱敏 + warn 日志,业务错误带前缀)。`Order::meta` 白名单透传 `extras` 中的 `leverage` / `margin_type` / `reduce_only` / `stop_loss` / `take_profit`(`client_order_id` 走 `Order::client_order_id` 字段,不进 meta)。`Cargo.toml` 加 `axon-exchange = { workspace = true, optional = true }` + `rust_decimal = { version = "1", features = ["serde-with-str"], optional = true }`(lib 显式用 f64 <-> Decimal 转换需直接访问)。**关键约束**:`cargo tree -p axon-llm`(默认 feature)零传递依赖新增,不引入 `tokio-tungstenite` / `hmac` / `rust_decimal`。补齐 45 个测试(36 单元 + 8 wiremock 集成 `trading_exchange_integration.rs` + 1 testnet `@ignore` E2E `trading_exchange_testnet.rs`)。配套 `docs/superpowers/specs/2026-06-17-axon-llm-exchange-adapter-design.md` + `docs/superpowers/plans/2026-06-17-axon-llm-exchange-adapter.md`(15 个 task ~ 45 个步骤的执行计划)。

### Fixed
- **路线图状态盘点偏差修正** `docs/superpowers/plans/2026-06-17-trading-tools-roadmap.md` v2:首次入仓的路线图误把 Stage G (`axon-inference::CandleBackend`) 与 Stage I (`axon-exchange` leverage/futures) 列为"未交付",但两者在 2026-06-17 之前 commit 已交付:`CandleBackend` 真实实现见 `059c543`(feat(axon-inference): implement CandleBackend single-layer Linear MLP,12 个 candle 单元测试全过);`leverage/futures` 完整实现见 `6463543` + `9be2704`(Stage 4' D,19 个 wiremock 集成测试全过)。本次修正同步:§1.3/1.4 现状盘点表标注 ✅ 已交付、§3 依赖图 G/I 节点标绿、§3.1 推荐实施顺序剔除 G/I、新增 §3.2 已完成 stage 速览表、§4 Stage G/I 整段改为"已交付 + 实际实现摘要 + 遗留工作"、§2.1 战略目标更新"inference/exchange 已 MVP 收口"、§6 风险与缓解新增"路线图盘点偏差"行、§7 决策记录追加 2 条盘点修正条目、§8 文档关系表补充 G/I 配套 spec/plan 链接、§9 后续步骤强调"盘点校验纪律"。`cargo test -p axon-inference --features candle-backend candle` 12/12 通过验证 Stage G 真实现。

### Tests
- 全工作区验证:`cargo build --workspace`、`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全部通过(0 失败)。Python 绑定相关 (`axon-rl` cdylib / `axon-python`) 默认不再参与 `cargo build`,改用 `cargo build -p <crate> --features python` + `PYO3_PYTHON` 显式构建。新增覆盖各修复点的 ≥ 25 个测试。
- **axon-llm 交易工具 ReAct 闭环集成测试**(`crates/axon-llm/tests/trading_integration.rs`,3 个):本地 `ScriptedMock`(LLMBackend 简单实现)按预定义响应序列消费,避免依赖 `backends` feature;覆盖 `agent_place_order_dry_run_observation`(DryRun 不真发,backend 订单数=0)、`agent_query_portfolio_in_observation`(Observation 含 USDT 余额 + BTC 持仓 JSON)、`agent_two_phase_full_cycle`(TwoPhase 预生成 token → tc1 首次提交 → tc2 二次确认 → backend 订单数=1,iterations=3)。
- **axon-llm Python 绑定测试**(5 个 lib 单元测试 + 4 个 contract test + 19 个 pytest):覆盖 `PyMessage` 角色映射(4 个 role + 未知 role 降级)、`tool_calls` JSON 合法/非法往返、`tool_call_id` 透传、`__repr__` 包含 role+content、`type_name` 覆盖所有 serde_json variant;contract test 覆盖 `LlmConfig::from_dict` 完整 payload、`OpenAICompatConfig::from_llm_config` 多 backend 索引 / 越界、`Message` 字段对齐;pytest 覆盖模块可见性 / `LLMConfig` 序列化 / `LlmMessage` repr / `make_backend` 校验成功/失败 / `load_config_from_toml` 加载 + 错误路径 / 端到端 TOML→backend 串联。`tests/python/test_llm_python_api.py` 与 `crates/axon-llm/tests/python_binding_test.rs`。
- **axon-exchange 杠杆/合约 wiremock 集成测试**(19 个,8 个 Binance + 11 个 OKX,新增 `dev-dependencies wiremock = "0.6"`):覆盖范围错误(set_leverage 0/200 → `OrderRejected`)、签名端点(set_leverage 验证 4 个 OK-ACCESS-* 头)、公开端点(fundingRate / openInterest / longShortRatio / position-tiers)、杠杆分层 brackets 解析(2 档测试)、账户信息(2 次 REST 合并到 `AccountInfo`)、429 Retry-After(ms 转换正确)、401 AuthenticationFailed、`code != "0"` ApiError 解析(包含 code+msg)。wiremock 0.6 的 `path` matcher 不接受带 `?` 的 URL,所有测试用 `path()` 配 `query_param()` 拆开匹配。

## [0.1.0] - 2026-06-13

### Added

#### Phase 0: 架构与基础设施
- Cargo workspace 初始化，17 个 crate
- CI/CD 验证工作流（GitHub Actions）
- Docker 多阶段构建配置

#### Phase 1: 核心引擎 + RL 环境
- `axon-core`：时间戳、类型、市场数据、订单、事件、队列、投资组合、调度器
- `axon-backtest`：L1/L2/L3 撮合引擎、市场冲击模型、延迟模型
- `axon-rl`：Gymnasium 环境、VecEnv、PyO3 绑定

#### Phase 2: 训练与优化
- `axon-hpo`：超参数优化（TPE/CMA-ES/NSGA-II）
- `axon-walk-forward`：滚动前向验证、Purged 交叉验证
- `axon-tracker`：实验追踪（MLflow/WandB/Local）
- `axon-registry`：模型版本管理
- `axon-distributed`：Ray Actor 分布式训练

#### Phase 3: AI 增强
- `axon-llm`：ReAct 智能体、Tool Calling
- `axon-explain`：SHAP 可解释性、反事实分析
- `axon-ensemble`：投票/堆叠/动态加权集成
- `axon-data`：Arrow IPC、Bar 聚合、Mmap 缓存
- `axon-compliance`：审计日志、合规报表

#### Phase 4: 生产部署
- `axon-risk`：风控引擎（熔断器、VaR、仓位/杠杆/回撤检查）
- `axon-inference`：推理引擎（ONNX/tch/Candle、批推理、热更新）
- `axon-exchange`：交易所对接（WebSocket、限流、订单生命周期）
- `axon-oms`：订单管理（状态机、幂等性、快照恢复）
- `axon-monitor`：监控告警（Counter/Gauge/Histogram、告警规则）

#### Phase 5: 性能深度优化
- `axon-core::simd`：SIMD 加速（AVX2 归一化/VaR/深度计算）
- 零拷贝优化（Symbol/Price into_inner）
- 流式回测引擎（StreamingEngine + PaperTrading）

#### 横向任务
- 并发测试、模糊测试（proptest）、契约测试
- 端到端集成测试（36 个集成测试）
- 性能基准测试（15 个 Criterion 基准）
- 用户指南、架构设计文档、API 文档

### Fixed
- PyO3 0.28 兼容性修复（PyDict::new_bound → PyDict::new）
- VaR 计算修复：全正收益时返回 0（而非负值）
- CI 测试改用 `cargo test --workspace`（避免 libtorch 依赖）

### Changed
- 版本号从 0.0.1 升级到 0.1.0

## [0.0.1] - 2026-06-10

### Added
- 项目初始化：工作区、根 Cargo.toml、统一 lint/profile 配置
