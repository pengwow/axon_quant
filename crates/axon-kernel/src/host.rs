//! 策略 Host 与订单意图
//!
//! 对内核而言，规则策略、RL 推理、LLM 信号策略都是同一种东西：**收到收市
//! bar 后同步吐出一组 `OrderIntent`**。因此 trait 故意设计成同步的，不做 async
//! （每 bar 一次 runtime 切换的开销不值得，见设计文档 4.4）。

use std::collections::HashMap;

use axon_core::{Instrument, Price, Quantity, Side};

use crate::event::BarClosedEvent;

/// 内核侧订单号（M0 用裸 `u64`）
///
/// M0 不持有订单状态机，只需要一个能回指意图的句柄。M5 接入 live 时替换为
/// `axon_oms::OrderId`（带幂等语义），届时本别名删除，不做并行保留。
pub type OrderId = u64;

/// 下单规格（最小自定义结构）
///
/// 刻意不复用 `axon_core::Order`：那是账务/撮合层的数据结构（含订单类型、
/// 有效期、状态机字段），而这里只表达「策略想下什么单」，由 sink 负责翻译。
#[derive(Debug, Clone, PartialEq)]
pub struct OrderSpec {
    /// 统一合约身份；由策略宿主从当前 BarClosedEvent 显式填入。
    pub instrument_id: String,
    /// 合约规格
    pub instrument: Instrument,
    /// 买卖方向
    pub side: Side,
    /// 数量（正数，方向由 `side` 表达）
    pub quantity: Quantity,
    /// 限价；`None` 表示市价（由 sink 按自己的撮合口径解释）
    pub price: Option<Price>,
}

/// 策略输出意图
#[derive(Debug, Clone, PartialEq)]
pub enum OrderIntent {
    /// 指定数量下单
    Submit(OrderSpec),
    /// 撤单（按内核侧订单号）
    Cancel(OrderId),
    /// 目标仓位调仓
    ///
    /// `target_ratio` 是**权益占比**，取值 `[-1, 1]`（`1.0` = 满仓多头，
    /// `-1.0` = 满仓空头，`0.0` = 平仓）。从占比换算成绝对数量是 sink 的
    /// 唯一职责，全链路只允许这一个换算点。
    SetTarget {
        /// 统一合约身份
        instrument_id: String,
        /// 合约规格
        instrument: Instrument,
        /// 目标权益占比 `∈ [-1, 1]`
        target_ratio: f64,
    },
    /// 挂出一张平仓型 OCO（止损/止盈二选一）条件单。
    ///
    /// 同一 `instrument_id` 最多保留一张，后提交的替换先提交的；仅回测
    /// `BacktestSink` 支持（Qorcell 后续的模拟盘接入另做）。
    SubmitOco(crate::conditional::OcoOrderSpec),
    /// 撤销某品种当前挂出的 OCO 条件单；不存在时为 no-op。
    CancelOco {
        /// 统一合约身份
        instrument_id: String,
    },
}

/// Host 决策上下文（只读视图）
///
/// 账户字段由账务本体在 per-bar 编排中回填；盘口快照由 worker 装配层在事件
/// 循环中更新（回测/无实时簿时为空）。新增字段均有 `Default`，旧构造点用
/// `..Default::default()` 即可兼容。
#[derive(Debug, Clone, Default)]
pub struct HostCtx {
    /// 当前持仓，键为完整 `instrument_id`（旧 Rust 路径为 `"BASE/QUOTE"`）。
    pub positions: HashMap<String, f64>,
    /// 账户权益（计价币）
    pub equity: f64,
    /// 最新盯市价，键为完整 `instrument_id`。
    pub last_price: HashMap<String, f64>,
    /// 最新盘口快照，键为统一 `instrument_id`（仅实时/paper 提供）。
    pub books: HashMap<String, BookSnapshot>,
    /// ID 对应的合约规格；仅用于风控构造持仓/订单，不用于反查身份。
    pub instrument_specs: HashMap<String, Instrument>,
    /// 当前事件时间戳（纳秒；0 = 尚未设置）。
    pub event_time_ns: i64,
}

impl HostCtx {
    /// 按统一 ID 查持仓。
    pub fn position(&self, instrument_id: &str) -> Option<f64> {
        self.positions.get(instrument_id).copied()
    }

    /// 按统一 ID 查最新价。
    pub fn price(&self, instrument_id: &str) -> Option<f64> {
        self.last_price.get(instrument_id).copied()
    }

    /// 按统一 ID 查盘口。
    pub fn book(&self, instrument_id: &str) -> Option<&BookSnapshot> {
        self.books.get(instrument_id)
    }

    /// 按 ID 获取合约规格。
    pub fn instrument_spec(&self, instrument_id: &str) -> Option<&Instrument> {
        self.instrument_specs.get(instrument_id)
    }

    /// 旧 Rust 策略的规格便捷查询；键必须与旧构造路径的 deterministic ID 一致。
    pub fn position_for(&self, instrument: &Instrument) -> Option<f64> {
        self.position(&instrument.legacy_routing_id())
    }

    /// 旧 Rust 策略的规格便捷查询；新策略应直接使用 BarClosedEvent.instrument_id。
    pub fn instrument_id_for(&self, instrument: &Instrument) -> String {
        instrument.legacy_routing_id()
    }

    /// 旧 Rust 策略的规格便捷查询。
    pub fn price_for(&self, instrument: &Instrument) -> Option<f64> {
        self.price(&instrument.legacy_routing_id())
    }

    /// 旧 Rust 策略的规格便捷查询。
    pub fn book_for(&self, instrument: &Instrument) -> Option<&BookSnapshot> {
        self.book(&instrument.legacy_routing_id())
    }
}

/// 盘口只读快照（供策略在决策上下文中读取）
///
/// 与 `axon_core::OrderBookSnapshot` 的区别：本类型是 kernel 侧的**限档值对象**，
/// 不依赖交易所实现，也不要求策略持锁。由 worker 装配层从实时簿转换后注入
/// `HostCtx.books`；回测/无簿时为空 map。
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct BookSnapshot {
    /// 快照时间戳（纳秒，交易所事件时间；回放文件中即记录 ts）
    #[serde(default)]
    pub timestamp: i64,
    /// 买盘前 N 档，价格降序
    #[serde(default)]
    pub bids: Vec<BookLevel>,
    /// 卖盘前 N 档，价格升序
    #[serde(default)]
    pub asks: Vec<BookLevel>,
    /// 源簿序列号（交易所 depthUpdate 的最后更新序号；无则 None）
    #[serde(default)]
    pub sequence: Option<u64>,
}

/// 盘口单档
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BookLevel {
    /// 价格
    pub price: f64,
    /// 数量（正数）
    pub quantity: f64,
}

impl BookSnapshot {
    /// 最优买价
    pub fn best_bid(&self) -> Option<f64> {
        self.bids.first().map(|level| level.price)
    }

    /// 最优卖价
    pub fn best_ask(&self) -> Option<f64> {
        self.asks.first().map(|level| level.price)
    }

    /// 中间价（双边都存在时）
    pub fn mid_price(&self) -> Option<f64> {
        Some((self.best_bid()? + self.best_ask()?) / 2.0)
    }
}

/// 策略宿主
///
/// 契约（必须遵守）：
///
/// - `on_event` 只在**收市**事件被调用，一 bar 一次；进行中 tick / 未收市 bar
///   不会触发它。tick/quote 与订单回报分别走 `on_trade` / `on_quote` /
///   `on_order` / `on_fill` 的默认空实现；
/// - 返回**空 `Vec<OrderIntent>` 表示「维持上次生效的目标」**，不是平仓；
///   平仓必须显式返回 `OrderIntent::SetTarget { target_ratio: 0.0 }`。
/// - 新回调均为同步调用：实现内不得阻塞、不得重入 `Kernel`（会造成借用冲突或
///   打乱事件顺序），耗时工作应交给策略自己的工作线程。
///
/// Send 约束：pyo3 的 pyclass 强制 Send+Sync（`PyLiveDriver` 组装
/// `Vec<Box<dyn StrategyHost>>` 跨线程交给内核），全部实现者已逐一核实为
/// 事实 Send（内部只持 `Arc<dyn Strategy>` / `Box<dyn InferenceBackend>`，
/// 两者均已声明 Send）。
pub trait StrategyHost: Send {
    /// Host 名称（日志 / 诊断用）
    fn name(&self) -> &str;

    /// 收市事件决策入口
    ///
    /// 同步调用：故意不用 async，避免每 bar 一次 runtime 切换（设计文档 4.4）。
    fn on_event(&mut self, ev: &BarClosedEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent>;

    /// 逐笔成交回调（仅实时/纸盘路径；回测 tick 回放不在本阶段范围）
    ///
    /// 默认空实现，现有 bar 策略无需改动。
    fn on_trade(&mut self, ev: &TradeEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent> {
        let _ = (ev, ctx);
        Vec::new()
    }

    /// 盘口快照回调（实时 depth；`ctx.books` 同步包含同一品种的最新快照）
    fn on_quote(&mut self, ev: &QuoteEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent> {
        let _ = (ev, ctx);
        Vec::new()
    }

    /// 订单状态回调（Submitted/Cancelled/Modified/Rejected）
    ///
    /// 在账务入账之后调用；重演期不触发（避免恢复过程产生策略副作用）。
    fn on_order(&mut self, ev: &OrderEventView, ctx: &HostCtx) -> Vec<OrderIntent> {
        let _ = (ev, ctx);
        Vec::new()
    }

    /// 成交回报回调（逐笔成交；在账务入账之后调用，重演期不触发）
    fn on_fill(&mut self, ev: &FillEventView, ctx: &HostCtx) -> Vec<OrderIntent> {
        let _ = (ev, ctx);
        Vec::new()
    }
}

/// 逐笔成交事件视图（品种已由 pump 可靠归因）
#[derive(Debug, Clone, Copy)]
pub struct TradeEvent<'a> {
    /// 结构化合约规格（仅元数据；路由使用 `instrument_id`）
    pub instrument: &'a Instrument,
    /// 统一身份，禁止由 `instrument` 反查或拼接。
    pub instrument_id: &'a str,
    /// 事件时间戳（纳秒）
    pub ts: i64,
    /// 成交价
    pub price: f64,
    /// 成交量（正数）
    pub quantity: f64,
    /// 主动方向：`true` = 买方主动
    pub is_buy: bool,
}

/// 盘口快照事件视图
#[derive(Debug, Clone)]
pub struct QuoteEvent<'a> {
    /// 结构化合约规格（仅元数据；路由使用 `instrument_id`）
    pub instrument: &'a Instrument,
    /// 统一身份，与 `ctx.books` 的键一致。
    pub instrument_id: &'a str,
    /// 事件时间戳（纳秒）
    pub ts: i64,
    /// 本次盘口快照（限档；与 `ctx.books[instrument]` 同源）
    pub book: &'a BookSnapshot,
}

/// 订单状态事件视图（复用 core 的 OrderAction，避免重复建模）
#[derive(Debug, Clone)]
pub struct OrderEventView {
    /// 内核订单号（与提交意图对应）
    pub order_id: u64,
    /// 事件时间戳（纳秒）
    pub ts: i64,
    /// 订单动作/状态（克隆自事件；订单事件频率远低于行情，克隆成本可接受）
    pub action: axon_core::OrderAction,
    /// 统一身份；无法确认时为 None，Python 绑定不得猜测后广播。
    pub instrument_id: Option<String>,
    /// 结构化合约规格，仅作元数据。
    pub instrument: Option<Instrument>,
}

/// 成交事件视图（从 `axon_core::Trade` 投影）
///
/// 内核无法从 Trade 判断本策略是买方还是卖方，因此同时给出两个订单号，
/// 由策略与自己提交的 order_id 比对；`quantity` 为正数，方向需结合订单/
/// 持仓变化判断（与 core Trade 口径一致，不在视图里伪造符号）。
#[derive(Debug, Clone)]
pub struct FillEventView {
    /// 事件时间戳（纳秒）
    pub ts: i64,
    /// 成交价
    pub price: f64,
    /// 成交数量（正数）
    pub quantity: f64,
    /// 买方订单号（0 表示非本方订单/未知）
    pub buyer_order_id: u64,
    /// 卖方订单号（0 表示非本方订单/未知）
    pub seller_order_id: u64,
    /// 统一身份；无法确认时为 None。
    pub instrument_id: Option<String>,
    /// 结构化合约规格，仅作元数据。
    pub instrument: Option<Instrument>,
    /// 账务成交 ID；外部 live 回报没有该 ID 时为 None。
    pub fill_id: Option<u32>,
    /// 本方订单方向；无法从订单归因确认时为 None。
    pub side: Option<Side>,
    /// 主动方订单号（账务成交记录才有）。
    pub taker_order_id: Option<u64>,
    /// 被动方订单号（账务成交记录才有）。
    pub maker_order_id: Option<u64>,
}
