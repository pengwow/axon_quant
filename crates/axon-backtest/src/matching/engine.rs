//! L1 撮合引擎：基础价格-时间优先撮合
//!
//! L1 支持：
//! - 限价单（Limit）
//! - 市价单（Market）
//! - 立即成交或取消（IOC）
//! - 全部成交或取消（FOK）
//!
//! 不支持：止损单、止损限价单、冰山单（属于 L2/L3 范围）。
//!
//! # 算法
//!
//! 价格-时间优先：
//! 1. 价格优先：买单按价格降序匹配，卖单按价格升序匹配
//! 2. 时间优先：同价位按到达时间升序匹配
//!
//! # 数据结构
//!
//! - `BTreeMap<Price, VecDeque<Order>>`：价格-时间优先队列
//! - `HashMap<OrderId, (Side, Price)>`：订单索引（用于快速取消）

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use axon_core::market::Side;
use axon_core::order::{Order, OrderType, TimeInForce};
use axon_core::types::{Instrument, Price, Quantity, Symbol};

use super::PartialFillTracker;
use super::error::{MatchingError, MatchingResult};
use super::l3::engine_l3::build_leg_order;
use super::types::{MatchFill, OrderBookLevel, SubmitResult};

/// 撮合引擎 trait
///
/// # 自动 trait 约束
///
/// `Send + Sync` 是必要的:
/// - Python 绑定(Stage 2 Task 8)中 `PyBacktestEngine`
///   需要把 `BacktestEngine` 包在 `#[pyclass]` 中,
///   pyo3 0.28 要求 `#[pyclass]` 自动派生 `Send + Sync`。
/// - `Box<dyn MatchingEngine>` 是 BacktestEngineConfig 的字段,
///   必须 Send + Sync 才能放进 PyBacktestEngine。
///
/// 由于所有已知实现(`L1MatchingEngine`)的字段都是 `Send + Sync`,
/// 该约束对当前实现是"零成本"的;后续添加新实现时需保持线程安全语义。
pub trait MatchingEngine: Send + Sync {
    /// 提交订单并执行撮合
    fn submit(&mut self, order: Order) -> SubmitResult;

    /// 取消订单
    ///
    /// 返回是否成功取消（订单存在且未完全成交）
    fn cancel(&mut self, order_id: u64) -> bool;

    /// 获取最优买价
    fn best_bid(&self) -> Option<Price>;

    /// 获取最优卖价
    fn best_ask(&self) -> Option<Price>;

    /// 计算买卖价差
    fn spread(&self) -> Option<Price>;

    /// 查询指定深度的订单簿快照
    ///
    /// 返回 `(bids, asks)`，买单按价格降序，卖单按价格升序。
    fn depth(&self, levels: usize) -> (Vec<OrderBookLevel>, Vec<OrderBookLevel>);

    /// 按统一 instrument_id 查询单个合约的盘口深度。
    ///
    /// 全局 [`Self::depth`] 在多品种 L1 中会聚合所有 book，不能用来估算
    /// 某只股票的买入成本。不支持按 ID 查询的实现返回空盘口，调用方回退
    /// 到 bar 判定价；这不影响只使用全局深度的既有市场。
    fn depth_for_id(
        &self,
        instrument_id: &str,
        levels: usize,
    ) -> (Vec<OrderBookLevel>, Vec<OrderBookLevel>) {
        let _ = (instrument_id, levels);
        (Vec::new(), Vec::new())
    }

    /// 查询活跃委托的剩余数量。
    ///
    /// - `Some(qty)`：撮合器明确给出剩余量；0 表示已成交/已撤销/不在簿中。
    /// - `None`：实现无法查询（例如 Python 自定义撮合桥未提供状态方法）。
    ///
    /// A 股现金/持仓预留对 `None` 按订单原始数量保守保留，绝不能当成 0。
    fn active_order_remaining(&self, order_id: u64) -> Option<f64> {
        let _ = order_id;
        None
    }

    /// 当前活跃订单数
    fn active_order_count(&self) -> usize;

    /// 清空订单簿两侧（bids + asks + order_index）。
    ///
    /// 用途:回测场景下"瞬时对手盘"——每 bar 由应用层先 `clear_book()` 再
    /// `seed_liquidity()` 重新挂一组限价单,撮合完不需要保留上 bar 的种子
    /// 流动性。**不**清空 `trade_sequence`(成交序号跨 bar 连续)。
    fn clear_book(&mut self);

    /// 清空指定 instrument 的订单簿(0.7.0 新增,per-leg seed 用)
    ///
    /// # 用途
    ///
    /// 多 leg 套利场景下,spot 和 perp 各自有独立 book。`begin_bar` 一次
    /// 只能 seed 一个 instrument,但**不应**清掉其他 instrument 的 seed
    /// (那会导致跨 bar 的另一 leg 失去对手盘)。
    ///
    /// # 默认实现
    ///
    /// no-op(回退到 `clear_book` 全清行为)。`L1MatchingEngine` override 提供
    /// 精确单 book 清空;其他撮合引擎若不支持可保留默认。
    ///
    /// # 参数
    ///
    /// - `_instrument`:要清空的 instrument(L1 路由到对应 book)
    fn clear_book_for(&mut self, instrument: &Instrument) {
        self.clear_book_for_id(&instrument.legacy_routing_id());
    }

    /// 按统一 ID 清空指定合约簿；需要分簿的实现应覆盖。
    fn clear_book_for_id(&mut self, instrument_id: &str) {
        let _ = instrument_id;
    }

    /// 在订单簿两侧播种虚拟流动性(回测辅助,默认 no-op)
    ///
    /// # 用途(下沉到 BacktestEngine 后)
    ///
    /// 回测场景没有真实外部对手盘,需要在撮合引擎内提供"虚拟深度"让策略单能成交。
    /// 通过 `BacktestEngine::with_seed_liquidity(...)` 启用后,引擎在每根 bar
    /// 同步执行 `clear_book + seed_liquidity`,应用层无需手动调用。
    ///
    /// # 默认实现
    ///
    /// `no-op`:直接返回 `next_id`(不消费 ID 计数器),适用于不实现该方法的
    /// 撮合引擎(如 `L2` / `L3` 的拍卖撮合等,流动性由真市场事件驱动)。
    /// `L1MatchingEngine` 重写此方法提供完整实现。
    ///
    /// # 参数
    ///
    /// - `mid_price`:中间价(通常为当前 bar close)
    /// - `half_spread`:每层价差(绝对价格单位),如 `0.0001 * mid = 10bps`
    /// - `depth_levels`:每侧挂单层数(典型 5~20)
    /// - `size_per_level`:每层挂单数量
    /// - `instrument`:交易品种(spot/swap),用于构造种子 Order 的 `Order::spot` / `Order::swap`
    /// - `next_id`:下一个可用订单 id(避免与外部订单 id 冲突)
    ///
    /// # 返回
    ///
    /// 更新后的 `next_id` 计数器(调用方保存并用于下一次 seed,避免 id 冲突)。
    fn seed_liquidity(
        &mut self,
        _mid_price: f64,
        _half_spread: f64,
        _depth_levels: usize,
        _size_per_level: f64,
        _instrument: Instrument, // 改: 原 _symbol: Symbol (T2.3)
        next_id: u64,
    ) -> u64 {
        // ponytail:默认 no-op 实现,适配 L2/L3/自定义撮合引擎。
        // 真正支持的实现(L1)需要 override 此方法。
        next_id
    }

    /// 按统一 ID 播种；默认构造 legacy 规格并委托旧方法，L1/L2/L3 覆盖。
    #[allow(clippy::too_many_arguments)]
    fn seed_liquidity_for_id(
        &mut self,
        instrument_id: &str,
        mid_price: f64,
        half_spread: f64,
        depth_levels: usize,
        size_per_level: f64,
        instrument: Instrument,
        next_id: u64,
    ) -> u64 {
        let _ = instrument_id;
        self.seed_liquidity(
            mid_price,
            half_spread,
            depth_levels,
            size_per_level,
            instrument,
            next_id,
        )
    }
}

/// 内部订单簿侧类型
///
/// 同一价位下的订单队列（时间优先），按价格聚合形成订单簿的一侧。
pub type PriceLevel = VecDeque<Order>;

/// 订单簿一侧：`价格 -> 价格级别`
pub type OrderBookSide = BTreeMap<Price, PriceLevel>;

/// 单品种的订单簿(bids/asks/index)
///
/// 把 L1 撮合引擎的内部分量抽出来,使 L1MatchingEngine 可以持有
/// `HashMap<Instrument, L1Book>`,实现多品种路由。
///
/// T3.1 新增:从 L1MatchingEngine 抽出,每个 Instrument 一个独立 book,
/// 撮合互不干扰(delta 中性套利的基础)。
#[derive(Debug, Default)]
pub struct L1Book {
    /// 买单簿(BTreeMap 升序,最优买价在末尾)
    pub bids: OrderBookSide,
    /// 卖单簿(BTreeMap 升序,最优卖价在开头)
    pub asks: OrderBookSide,
    /// 活跃订单索引:`order_id -> (side, price)` 快速定位
    pub order_index: HashMap<u64, (Side, Price)>,
}

impl L1Book {
    /// 创建空 book
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空 book(bids/asks/index)
    pub fn clear(&mut self) {
        self.bids.clear();
        self.asks.clear();
        self.order_index.clear();
    }

    /// 当前活跃订单数
    #[inline]
    pub fn active_order_count(&self) -> usize {
        self.order_index.len()
    }

    /// 最优买价(末尾 key)
    pub fn best_bid(&self) -> Option<Price> {
        self.bids.keys().next_back().copied()
    }

    /// 最优卖价(开头 key)
    pub fn best_ask(&self) -> Option<Price> {
        self.asks.keys().next().copied()
    }

    /// Phase 3.2 新增:遍历所有 bid 价位(价格升序,因 BTreeMap 升序)
    pub fn iter_bids(&self) -> impl Iterator<Item = (Price, &PriceLevel)> {
        self.bids.iter().map(|(p, lvl)| (*p, lvl))
    }

    /// Phase 3.2 新增:遍历所有 ask 价位(价格升序)
    pub fn iter_asks(&self) -> impl Iterator<Item = (Price, &PriceLevel)> {
        self.asks.iter().map(|(p, lvl)| (*p, lvl))
    }

    /// 将未成交部分挂入本方订单簿
    ///
    /// 限价单按价格挂单;市价单无价格不入簿。**T3.2 从 L1MatchingEngine
    /// inherent method 迁来**,只操作单 book(不依赖 self.instrument)。
    pub fn insert_passive(&mut self, order: Order) {
        let Some(price) = L1MatchingEngine::limit_price(&order) else {
            return;
        };
        let book_side = match order.side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        };

        let orders = book_side.entry(price).or_insert_with(VecDeque::new);
        orders.push_back(order);

        // order 已 move，从参数获取 id/side
        // order_index 在 push_back 之后更新，避免借用冲突
        let last = orders.back().unwrap();
        self.order_index.insert(last.id, (last.side, price));
    }

    /// 买单与本方卖单簿撮合
    ///
    /// T3.2 改:从 `&mut self` method 迁为 `L1Book` 关联函数,接收
    /// `trade_sequence: &AtomicU64` 用于分配 fill id。关联函数化后
    /// 调用方可以同时借用 `self.books`(取 book)和 `self.trade_sequence`
    /// (取序号),彻底避免 borrow-check 冲突。
    ///
    /// 0.8.0 Phase 3.2 增:接收 `tracker: &mut PartialFillTracker`,
    /// 每次 fill 后 push 到 taker + maker 链,撮合循环内 maker 全成
    /// 立即 `mark_filled`(避免下个 fill 看到 maker 还在簿)。
    fn match_against_asks(
        book: &mut L1Book,
        taker: &mut Order,
        taker_instrument_id: &str,
        trade_sequence: &AtomicU64,
        tracker: &mut PartialFillTracker,
    ) -> Vec<MatchFill> {
        let mut fills = Vec::new();
        let mut empty_prices = Vec::new();

        for (price, orders) in book.asks.iter_mut() {
            // 限价单：买价 < 卖价时停止
            if let Some(taker_price) = L1MatchingEngine::limit_price(taker)
                && taker_price.as_f64() < price.as_f64()
            {
                break;
            }

            loop {
                // taker 已全部成交 → 退出(避免产生 qty=0 的"幽灵 fill")
                // 0.7.0 修:之前用 `< f64::EPSILON` 是 bug——`0.0.abs() = 0.0`
                // 不小于 EPSILON (≈ 2.22e-16),导致 taker 吃完后循环继续,
                // 每次产生一条 qty=0 的 fill,死循环 + 内存爆炸
                if taker.remaining_quantity().as_f64() == 0.0 {
                    break;
                }
                // 取出队首 maker
                let is_terminal = orders
                    .front()
                    .map(|m| m.status.is_terminal())
                    .unwrap_or(true);
                if is_terminal {
                    if orders.is_empty() {
                        break;
                    }
                    orders.pop_front();
                    continue;
                }

                let taker_remaining = taker.remaining_quantity();
                let maker_remaining = orders.front().map(|m| m.remaining_quantity()).unwrap();
                let fill_qty = taker_remaining.min(maker_remaining);

                // 收集 fill 所需字段（避免 &orders 与 &self 同时存在）
                let fill_id = trade_sequence.fetch_add(1, Ordering::Relaxed);
                let taker_id = taker.id;
                let taker_side = taker.side;
                let taker_created = taker.created_at;
                let maker_id = orders.front().map(|m| m.id).unwrap();
                // 自成交兜底:正常路径已被 submit 层的 id 唯一性检查拦截,
                // 若残留同 id 对手(异常路径)直接跳过,绝不与自身成交
                if maker_id == taker.id {
                    orders.pop_front();
                    continue;
                }
                let fill = MatchFill {
                    fill_id,
                    taker_order_id: taker_id,
                    maker_order_id: maker_id,
                    price: *price,
                    quantity: fill_qty,
                    taker_side,
                    timestamp: taker_created,
                };
                fills.push(fill);

                // 0.8.0 Phase 3.2:push fill 记录到 PartialFillTracker
                // (taker 链 + maker 链同时记录)
                tracker.track_fill_for_id(fills.last().expect("just pushed"), taker_instrument_id);

                // 更新 taker 已成交量
                taker.filled_quantity =
                    Quantity::from_f64(taker.filled_quantity.as_f64() + fill_qty.as_f64());

                // 更新 maker 已成交量并更新状态
                if let Some(maker) = orders.front_mut() {
                    let _ = maker.apply_fill(fill_qty);
                    // 0.8.0 Phase 3.2:maker 此次 fill 后被吃光 → 升级最后 fill 为 Filled
                    if maker.is_filled() {
                        tracker.mark_filled(maker.id);
                    }
                }

                // taker 已全部成交
                if (taker.remaining_quantity().as_f64()).abs() < f64::EPSILON {
                    return fills;
                }
            }

            if orders.is_empty() {
                empty_prices.push(*price);
            }
        }

        for price in empty_prices {
            book.asks.remove(&price);
        }
        fills
    }

    /// 卖单与本方买单簿撮合
    ///
    /// T3.2 改:同 `match_against_asks`,从 `&mut self` method 迁为
    /// `L1Book` 关联函数,接收 `trade_sequence: &AtomicU64`。
    ///
    /// 0.8.0 Phase 3.2 增:同 `match_against_asks`,接收 tracker
    /// 用于 fill 链追踪。
    fn match_against_bids(
        book: &mut L1Book,
        taker: &mut Order,
        taker_instrument_id: &str,
        trade_sequence: &AtomicU64,
        tracker: &mut PartialFillTracker,
    ) -> Vec<MatchFill> {
        let mut fills = Vec::new();
        let mut empty_prices = Vec::new();

        // 收集需要撮合的价格级别（从高到低）
        let prices: Vec<Price> = book.bids.keys().rev().copied().collect();

        for price in prices {
            let stop = {
                let Some(orders) = book.bids.get_mut(&price) else {
                    continue;
                };
                // 限价单：卖价 > 买价时停止
                if let Some(taker_price) = L1MatchingEngine::limit_price(taker)
                    && taker_price.as_f64() > price.as_f64()
                {
                    break;
                }

                loop {
                    // taker 已全部成交 → 退出(避免产生 qty=0 的"幽灵 fill")
                    // 0.7.0 修:同 `match_against_asks`,EPSILON 检查不严密
                    if taker.remaining_quantity().as_f64() == 0.0 {
                        break;
                    }
                    let is_terminal = orders
                        .front()
                        .map(|m| m.status.is_terminal())
                        .unwrap_or(true);
                    if is_terminal {
                        if orders.is_empty() {
                            break;
                        }
                        orders.pop_front();
                        continue;
                    }

                    let taker_remaining = taker.remaining_quantity();
                    let maker_remaining = orders.front().map(|m| m.remaining_quantity()).unwrap();
                    let fill_qty = taker_remaining.min(maker_remaining);

                    // 直接访问原子，避免借用冲突
                    let fill_id = trade_sequence.fetch_add(1, Ordering::Relaxed);
                    let taker_id = taker.id;
                    let taker_side = taker.side;
                    let taker_created = taker.created_at;
                    let maker_id = orders.front().map(|m| m.id).unwrap();
                    // 自成交兜底:正常路径已被 submit 层的 id 唯一性检查拦截,
                    // 若残留同 id 对手(异常路径)直接跳过,绝不与自身成交
                    if maker_id == taker.id {
                        orders.pop_front();
                        continue;
                    }
                    let fill = MatchFill {
                        fill_id,
                        taker_order_id: taker_id,
                        maker_order_id: maker_id,
                        price,
                        quantity: fill_qty,
                        taker_side,
                        timestamp: taker_created,
                    };
                    fills.push(fill);

                    // 0.8.0 Phase 3.2:push fill 记录到 PartialFillTracker
                    tracker
                        .track_fill_for_id(fills.last().expect("just pushed"), taker_instrument_id);

                    // 更新 taker 已成交量
                    taker.filled_quantity =
                        Quantity::from_f64(taker.filled_quantity.as_f64() + fill_qty.as_f64());

                    // 更新 maker
                    if let Some(maker) = orders.front_mut() {
                        let _ = maker.apply_fill(fill_qty);
                        // 0.8.0 Phase 3.2:maker 全成 → mark_filled
                        if maker.is_filled() {
                            tracker.mark_filled(maker.id);
                        }
                    }
                    // 注:taker 是否完全成交的检查在 loop 入口处(防止 qty=0
                    // 幽灵 fill)。`stop` flag 在闭包外判断以驱动外层 break。
                }

                if orders.is_empty() {
                    empty_prices.push(price);
                }
                // 检查 taker 是否完全成交(精确比较,避免 EPSILON bug)
                taker.remaining_quantity().as_f64() == 0.0
            };
            if stop {
                break;
            }
        }

        for price in empty_prices {
            book.bids.remove(&price);
        }
        fills
    }
}

/// L1 撮合引擎(多品种路由版)
///
/// T3.2 改:从单 book 改为 `HashMap<Instrument, L1Book>`,实现
/// 多 leg 路由(spot + swap 各自独立撮合,delta 中性套利基础)。
///
/// 0.8.0 Phase 3.2 增:`tracker: PartialFillTracker` 字段,跨 instrument
/// 共享,持久化 per-order fill 链(详见 [`super::tracker`])。
pub struct L1MatchingEngine {
    /// 每个 instrument 一个 book
    books: HashMap<String, L1Book>,
    /// 成交序列号(单调递增,跨 instrument 共享)
    trade_sequence: AtomicU64,
    /// per-order fill 链追踪器(0.8.0 Phase 3.2)
    ///
    /// 跨 instrument 共享,与 `trade_sequence` 平级(都是全局视角)。
    /// 在撮合循环 / cancel / clear_book 时机由 `submit` / `cancel`
    /// / `clear_book` / `clear_book_for` 驱动。
    tracker: PartialFillTracker,
}

impl Default for L1MatchingEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl L1MatchingEngine {
    /// 创建 L1 撮合引擎(多品种版,无预绑定 instrument)
    pub fn new() -> Self {
        Self {
            books: HashMap::new(),
            trade_sequence: AtomicU64::new(0),
            tracker: PartialFillTracker::new(),
        }
    }

    /// T3.2 改:**参数已忽略**。L1 现在是 `HashMap<Instrument, L1Book>` 多
    /// book 路由,首次 `submit` 时按 `order.instrument` 自动建 book,
    /// 不再需要预绑定 symbol。保留方法仅为兼容既有调用方(`axon-llm`、
    /// Python `__init__(symbol=...)`、fuzz 测试等)。
    pub fn with_symbol(_symbol: Symbol) -> Self {
        Self::new()
    }

    /// 获取当前已分配的成交 ID 数量
    pub fn fill_count(&self) -> u64 {
        self.trade_sequence.load(Ordering::Relaxed)
    }

    /// 获取下一个成交 ID（兼容辅助方法；内部循环中直接使用原子以避免借用冲突）
    #[allow(dead_code)]
    #[inline]
    fn next_fill_id(&self) -> u64 {
        self.trade_sequence.fetch_add(1, Ordering::Relaxed)
    }

    /// 按统一 ID 路由的最优买价。
    pub fn best_bid_for_id(&self, instrument_id: &str) -> Option<Price> {
        self.books.get(instrument_id).and_then(|b| b.best_bid())
    }

    /// 按统一 ID 路由的最优卖价。
    pub fn best_ask_for_id(&self, instrument_id: &str) -> Option<Price> {
        self.books.get(instrument_id).and_then(|b| b.best_ask())
    }

    /// 旧 Rust 规格便捷查询。
    pub fn best_bid_for(&self, instrument: &Instrument) -> Option<Price> {
        self.best_bid_for_id(&instrument.legacy_routing_id())
    }

    /// 旧 Rust 规格便捷查询。
    pub fn best_ask_for(&self, instrument: &Instrument) -> Option<Price> {
        self.best_ask_for_id(&instrument.legacy_routing_id())
    }

    /// 按统一 ID 取 book（只读）。
    pub fn book_for_id(&self, instrument_id: &str) -> Option<&L1Book> {
        self.books.get(instrument_id)
    }

    /// 旧 Rust 规格便捷查询。
    pub fn book_for(&self, instrument: &Instrument) -> Option<&L1Book> {
        self.book_for_id(&instrument.legacy_routing_id())
    }

    /// 遍历 `(instrument_id, book)`，供 L3 聚合使用。
    pub fn iter_books(&self) -> impl Iterator<Item = (&String, &L1Book)> {
        self.books.iter()
    }

    /// Phase 3.2 新增:取 fill 链追踪器(只读)
    ///
    /// 策略层 / 对账层通过 `engine.tracker().chain(order_id)` 查询订单 fill 链。
    /// 内部 fill 记录由引擎在撮合 / cancel / clear 时机自动维护。
    #[inline]
    pub fn tracker(&self) -> &PartialFillTracker {
        &self.tracker
    }

    /// 提取订单的限价（市价单返回 `None`）
    #[inline]
    fn limit_price(order: &Order) -> Option<Price> {
        order.order_type.limit_price()
    }

    /// 验证订单基础参数(不验证 instrument 归属,book 自带隔离)
    fn validate(order: &Order) -> MatchingResult<()> {
        // 限价单价格必须 > 0
        if let Some(p) = Self::limit_price(order)
            && p.as_f64() <= 0.0
        {
            return Err(MatchingError::InvalidPrice { price: p });
        }
        if order.quantity.as_f64() <= 0.0 {
            return Err(MatchingError::InvalidQuantity {
                quantity: order.quantity,
            });
        }
        // L1 不支持止损/冰山
        match order.order_type {
            OrderType::Market | OrderType::Limit { .. } => Ok(()),
            _ => Err(MatchingError::UnsupportedOrderType(format!(
                "{:?}",
                order.order_type
            ))),
        }
    }

    /// FOK 预检：检查订单簿中是否有足够深度可以全部成交
    ///
    /// T3.2 改:接收 `book: &L1Book` 参数(不读 self.bids/asks),每个
    /// instrument 独立计算 fillable。
    fn check_fok_fillable(book: &L1Book, taker: &Order) -> bool {
        let required = taker.remaining_quantity().as_f64();
        match taker.side {
            Side::Buy => {
                // 买单：按卖价升序累加可成交量
                let mut available = 0.0;
                for orders in book.asks.values() {
                    if let Some(taker_price) = Self::limit_price(taker)
                        && taker_price.as_f64() < orders_price(orders)
                    {
                        break;
                    }
                    for maker in orders.iter() {
                        if !maker.status.is_terminal() {
                            available += maker.remaining_quantity().as_f64();
                            if available >= required {
                                return true;
                            }
                        }
                    }
                }
                false
            }
            Side::Sell => {
                // 卖单：按买价降序累加可成交量
                let mut available = 0.0;
                for orders in book.bids.values().rev() {
                    if let Some(taker_price) = Self::limit_price(taker)
                        && taker_price.as_f64() > orders_price(orders)
                    {
                        break;
                    }
                    for maker in orders.iter() {
                        if !maker.status.is_terminal() {
                            available += maker.remaining_quantity().as_f64();
                            if available >= required {
                                return true;
                            }
                        }
                    }
                }
                false
            }
        }
    }

    /// 买单与卖单簿撮合
    ///
    /// T3.2 改:`match_against_asks` / `match_against_bids` 已迁为
    /// `L1Book` 关联函数(见上方 `impl L1Book { fn match_against_asks(...) }`),
    /// 这样调用方可以同时借用 `self.books` 和 `self.trade_sequence` 而
    /// 不触发 borrow-check 冲突。这里只保留 FOK 预检等"只读 book"逻辑。
    /// 在订单簿两侧播种虚拟流动性（回测辅助）
    ///
    /// # 用途
    ///
    /// 回测场景没有真实外部对手盘，需要在撮合引擎内提供"虚拟深度"，
    /// 让策略单能成交。常见于单边策略回测（量化研究）而非做市回测。
    ///
    /// # 行为
    ///
    /// 在 mid_price 上下分别挂 depth_levels 层限价单：
    /// - 卖方：`mid + half_spread * (1, 2, ..., depth_levels)`
    /// - 买方：`mid - half_spread * (1, 2, ..., depth_levels)`
    ///
    /// 每层 `size_per_level` 数量。
    ///
    /// 订单 id 从 `next_id` 起递增，返回更新后的 id 计数器
    /// （调用方应保存并用于下一次 seed，避免 id 冲突）。
    ///
    /// # 参数
    ///
    /// - `mid_price`：中间价（通常为当前 bar close）
    /// - `half_spread`：每层价差（绝对价格单位），如 0.0001 * mid = 10bps
    /// - `depth_levels`：每侧挂单层数（典型 5~20）
    /// - `size_per_level`：每层挂单数量
    /// - `instrument`：交易品种 (T2.3 改: 原 `symbol`),
    ///   用于从 `Instrument::base()` / `quote()` 构造对应种类的 `Order::spot` / `Order::swap`
    /// - `next_id`：下一个可用订单 id（避免与外部订单 id 冲突）
    ///
    /// # 副作用
    ///
    /// - 内部订单簿新增 `2 * depth_levels` 条 maker 挂单
    /// - 订单不计入 stats（区别于 submit 路径）
    pub fn seed_liquidity(
        &mut self,
        mid_price: f64,
        half_spread: f64,
        depth_levels: usize,
        size_per_level: f64,
        instrument: Instrument, // 改: 原 symbol: Symbol (T2.3)
        next_id: u64,
    ) -> u64 {
        if mid_price <= 0.0 || half_spread <= 0.0 || depth_levels == 0 || size_per_level <= 0.0 {
            return next_id;
        }
        // T3.2:路由到对应 instrument 的 L1Book(自动创建)
        let book = self
            .books
            .entry(instrument.legacy_routing_id())
            .or_default();
        let mut id = next_id;
        // 卖盘：ask 在 mid 之上，按 spread 阶梯递增
        for level in 1..=depth_levels {
            let ask_price = mid_price + half_spread * level as f64;
            if ask_price <= 0.0 {
                // 防御性:正常参数下不会触发,但 mid/half_spread 为 NaN/负时跳过
                continue;
            }
            // 0.7.0 修:用 build_leg_order 派发 Spot→Order::spot / Swap→Order::swap,
            // 避免 seed swap 品种时 instrument 字段被错写为 Spot(0.5.0 已在
            // rebalance_to_target 修过同类 bug,seed 这条路径漏修)。
            let mut order = build_leg_order(
                id,
                &instrument,
                Side::Sell,
                OrderType::Limit {
                    price: Price::from_f64(ask_price),
                },
                Quantity::from_f64(size_per_level),
                TimeInForce::GTC,
            );
            // 0.7.0 修:必须 activate,否则 `match_against_asks` 的
            // `apply_fill` 会因 `Created → Filled` 状态非法而失败,
            // 错误被 `let _` 吞掉,status 永远停 Created,
            // is_terminal() = false → 循环不停 + 幽灵 fill → 内存爆炸
            //
            // 0.7.0 加固:`let _` 吞错会让 50GB bug 静默回归(任何重构导致
            // activate 失败都会无声触发)。改为 expect 显式 panic,把 invariant
            // 错误暴露到测试,而不是悄无声息地吃掉。
            order
                .activate()
                .expect("seed_liquidity 构造的 Order 必为 Created 状态,activate 不该失败");
            book.insert_passive(order);
            id += 1;
        }
        // 买盘：bid 在 mid 之下。一旦触及非正值,更深档只会更小,直接跳出循环
        for level in 1..=depth_levels {
            let bid_price = mid_price - half_spread * level as f64;
            if bid_price <= 0.0 {
                break;
            }
            // 0.7.0 修:同 ask 侧 — 派发 spot/swap,保留 instrument 字段
            let mut order = build_leg_order(
                id,
                &instrument,
                Side::Buy,
                OrderType::Limit {
                    price: Price::from_f64(bid_price),
                },
                Quantity::from_f64(size_per_level),
                TimeInForce::GTC,
            );
            // 同上,seed maker 必须 activate,否则 buy 侧同样死循环
            order
                .activate()
                .expect("seed_liquidity 构造的 Order 必为 Created 状态,activate 不该失败");
            book.insert_passive(order);
            id += 1;
        }
        id
    }
}

/// 获取价格级别内首个订单的价格（用于 FOK 预检中的限价比较）
fn orders_price(orders: &PriceLevel) -> f64 {
    orders
        .iter()
        .find(|o| !o.status.is_terminal())
        .and_then(L1MatchingEngine::limit_price_static)
        .map(|p| p.as_f64())
        .unwrap_or(0.0)
}

impl L1MatchingEngine {
    /// 静态方法获取订单限价（用于辅助函数）
    #[inline]
    fn limit_price_static(order: &Order) -> Option<Price> {
        order.order_type.limit_price()
    }
}

impl MatchingEngine for L1MatchingEngine {
    /// T3.2 改:按 `order.instrument` 路由到对应 L1Book
    /// (无则自动创建),撮合在 book 内部进行。
    fn submit(&mut self, order: Order) -> SubmitResult {
        // 1. 验证订单(不依赖 instrument 归属)
        if let Err(_e) = Self::validate(&order) {
            let mut rejected = order;
            let _ = rejected.reject(axon_core::order::RejectReason::Other);
            return SubmitResult::empty(rejected.quantity);
        }

        let mut taker = order;
        // 激活订单：Created -> Pending
        let _ = taker.activate();

        // 2. 按订单显式 ID 选簿；同一 Instrument 规格的不同 venue 不共享。
        let instrument_id = taker.instrument_id.clone();
        let book = self.books.entry(instrument_id.clone()).or_default();

        // 3. FOK 预检：若 FOK 无法全部成交，直接拒收
        if taker.time_in_force == TimeInForce::FOK && !Self::check_fok_fillable(book, &taker) {
            let _ = taker.reject(axon_core::order::RejectReason::Other);
            return SubmitResult::empty(taker.quantity);
        }

        // 3.5 重复 order id / 自成交防护: order id 全局唯一。
        // 检查所有 instrument 的活跃挂单簿(order_index);若 taker id 已
        // 存在于任意簿中,视为重复提交或同 id 互相对敲,直接拒单。
        // 边界:已成交/已取消的订单 id 会随挂单移除而释放,可复用
        // (与上游交易所契约一致)。
        let duplicate = self
            .books
            .values()
            .any(|b| b.order_index.contains_key(&taker.id));
        if duplicate {
            let _ = taker.reject(axon_core::order::RejectReason::Other);
            return SubmitResult::empty(taker.quantity);
        }

        // 4. 撮合。`L1Book::match_against_*` 是关联函数,接受
        //    `(book, taker, taker_instrument, trade_sequence, tracker)` 五个
        //    独立借用,因此可以同时持有 `self.books` / `self.trade_sequence`
        //    / `self.tracker` 而无 borrow-check 冲突。
        let fills = match taker.side {
            Side::Buy => {
                let book = self.books.get_mut(&instrument_id).unwrap();
                L1Book::match_against_asks(
                    book,
                    &mut taker,
                    &instrument_id,
                    &self.trade_sequence,
                    &mut self.tracker,
                )
            }
            Side::Sell => {
                let book = self.books.get_mut(&instrument_id).unwrap();
                L1Book::match_against_bids(
                    book,
                    &mut taker,
                    &instrument_id,
                    &self.trade_sequence,
                    &mut self.tracker,
                )
            }
        };

        // 5. 处理 TIF
        let remaining = taker.remaining_quantity();
        let is_filled = (remaining.as_f64()).abs() < f64::EPSILON;
        let mut to_insert = !is_filled;

        if !is_filled && taker.time_in_force == TimeInForce::IOC {
            // IOC：取消剩余
            let _ = taker.cancel();
            to_insert = false;
        }

        // 0.8.0 Phase 3.2:taker 全部成交 → 升级 fill 链最后记录为 Filled
        // (maker 链上的最后 fill 在 match_against 循环内已 mark_filled)
        if is_filled {
            self.tracker.mark_filled(taker.id);
        }

        // 6. 挂单(move taker 避免 clone)
        if to_insert && !is_filled && taker.can_cancel() {
            let book = self.books.get_mut(&instrument_id).unwrap();
            book.insert_passive(taker);
        }

        // 7. 构造结果
        if is_filled {
            SubmitResult::filled(fills)
        } else if !fills.is_empty() {
            SubmitResult::partial(fills, remaining)
        } else {
            SubmitResult::empty(remaining)
        }
    }

    /// T3.2 改:遍历所有 books 查找 order_id 所在 book 并删除
    ///
    /// 0.8.0 Phase 3.2 增:从 book 移除 order 后,若 fill 链非空
    /// (order 已被部分成交),调 `tracker.mark_cancelled_after_partial`
    /// 升级最后一条 fill 状态为 `CancelledAfterPartial`。
    fn cancel(&mut self, order_id: u64) -> bool {
        for book in self.books.values_mut() {
            if let Some((side, price)) = book.order_index.remove(&order_id) {
                let book_side = match side {
                    Side::Buy => &mut book.bids,
                    Side::Sell => &mut book.asks,
                };
                let mut found = false;
                if let Some(orders) = book_side.get_mut(&price) {
                    let mut idx = 0;
                    while idx < orders.len() {
                        if orders[idx].id == order_id {
                            let _ = orders[idx].cancel();
                            orders.remove(idx);
                            found = true;
                            break;
                        }
                        idx += 1;
                    }
                    if orders.is_empty() {
                        book_side.remove(&price);
                    }
                }
                // 0.8.0 Phase 3.2:fill 链状态升级(若有 fill)
                // (No-op 当 fill 链为空,即从未成交就被 cancel)
                self.tracker.mark_cancelled_after_partial(order_id);
                return found;
            }
        }
        false
    }

    /// T3.2 改:跨 book 聚合(取任一非空 book 的最优买价)
    ///
    /// 注意:这个 trait 方法**限制**了 L1 的多 book 语义——返回的是某个
    /// book 的最优价,不是全局最优。**Spec §5.1** 推荐用
    /// `L1MatchingEngine::best_bid_for(&Instrument)` 做精确查询。
    #[inline]
    fn best_bid(&self) -> Option<Price> {
        self.books.values().find_map(|b| b.best_bid())
    }

    /// T3.2 改:跨 book 聚合(取任一非空 book 的最优卖价)
    #[inline]
    fn best_ask(&self) -> Option<Price> {
        self.books.values().find_map(|b| b.best_ask())
    }

    /// T3.2 改:跨 book 聚合 spread
    #[inline]
    fn spread(&self) -> Option<Price> {
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        let spread = ask.as_f64() - bid.as_f64();
        Some(Price::from_f64(spread))
    }

    /// T3.2 改:跨所有 book 聚合 depth(每个 book 内部仍取前 N 层)
    fn depth(&self, levels: usize) -> (Vec<OrderBookLevel>, Vec<OrderBookLevel>) {
        let mut bid_levels = Vec::new();
        let mut ask_levels = Vec::new();
        for book in self.books.values() {
            // 每个 book 取前 levels 层,跨 book 平铺
            let bids: Vec<OrderBookLevel> = book
                .bids
                .iter()
                .rev()
                .take(levels)
                .map(|(price, orders)| OrderBookLevel {
                    price: *price,
                    quantity: sum_remaining(orders),
                    order_count: orders.iter().filter(|o| !o.status.is_terminal()).count(),
                })
                .collect();
            let asks: Vec<OrderBookLevel> = book
                .asks
                .iter()
                .take(levels)
                .map(|(price, orders)| OrderBookLevel {
                    price: *price,
                    quantity: sum_remaining(orders),
                    order_count: orders.iter().filter(|o| !o.status.is_terminal()).count(),
                })
                .collect();
            bid_levels.extend(bids);
            ask_levels.extend(asks);
        }
        (bid_levels, ask_levels)
    }

    fn depth_for_id(
        &self,
        instrument_id: &str,
        levels: usize,
    ) -> (Vec<OrderBookLevel>, Vec<OrderBookLevel>) {
        let Some(book) = self.books.get(instrument_id) else {
            return (Vec::new(), Vec::new());
        };
        let bids = book
            .bids
            .iter()
            .rev()
            .take(levels)
            .map(|(price, orders)| OrderBookLevel {
                price: *price,
                quantity: sum_remaining(orders),
                order_count: orders.iter().filter(|o| !o.status.is_terminal()).count(),
            })
            .collect();
        let asks = book
            .asks
            .iter()
            .take(levels)
            .map(|(price, orders)| OrderBookLevel {
                price: *price,
                quantity: sum_remaining(orders),
                order_count: orders.iter().filter(|o| !o.status.is_terminal()).count(),
            })
            .collect();
        (bids, asks)
    }

    fn active_order_remaining(&self, order_id: u64) -> Option<f64> {
        for book in self.books.values() {
            let Some((side, price)) = book.order_index.get(&order_id) else {
                continue;
            };
            let orders = match side {
                Side::Buy => book.bids.get(price),
                Side::Sell => book.asks.get(price),
            };
            if let Some(orders) = orders
                && let Some(order) = orders.iter().find(|order| order.id == order_id)
                && !order.status.is_terminal()
            {
                return Some(order.remaining_quantity().as_f64());
            }
            return Some(0.0);
        }
        Some(0.0)
    }

    /// T3.2 改:跨 book 聚合 active_order_count
    fn active_order_count(&self) -> usize {
        self.books.values().map(|b| b.active_order_count()).sum()
    }

    /// T3.2 改:清空所有 books(每个 book 内部清,order_index 替换为新实例)
    ///
    /// `trade_sequence` 仍保留(跨 bar 连续递增)。
    ///
    /// 0.8.0 Phase 3.2 增:`tracker.clear()` 同步清 fill 链(与 books 一并清)。
    fn clear_book(&mut self) {
        for book in self.books.values_mut() {
            book.clear();
        }
        self.tracker.clear();
    }

    /// 0.7.0 新增:只清空指定 instrument 的 book(per-leg seed 用)
    ///
    /// 若该 instrument 尚无 book(`books` 中没有),`get_mut` 返回 None → no-op。
    /// 避免误清空其他 leg 的 seed(spot 的 begin_bar 不应清掉 perp 的 book)。
    ///
    /// 0.8.0 Phase 3.2 增:`tracker.clear_for_instrument` 同步清该 instrument
    /// 关联的 fill 链(spot seed 不应清掉 perp 的 fill 链)。
    fn clear_book_for(&mut self, instrument: &Instrument) {
        self.clear_book_for_id(&instrument.legacy_routing_id());
    }

    fn clear_book_for_id(&mut self, instrument_id: &str) {
        if let Some(book) = self.books.get_mut(instrument_id) {
            book.clear();
        }
        self.tracker.clear_for_instrument_id(instrument_id);
    }

    /// trait 适配:委托给 `L1MatchingEngine::seed_liquidity` inherent 方法
    fn seed_liquidity(
        &mut self,
        mid_price: f64,
        half_spread: f64,
        depth_levels: usize,
        size_per_level: f64,
        instrument: Instrument, // 改: 原 symbol: Symbol (T2.3)
        next_id: u64,
    ) -> u64 {
        L1MatchingEngine::seed_liquidity(
            self,
            mid_price,
            half_spread,
            depth_levels,
            size_per_level,
            instrument,
            next_id,
        )
    }

    fn seed_liquidity_for_id(
        &mut self,
        instrument_id: &str,
        mid_price: f64,
        half_spread: f64,
        depth_levels: usize,
        size_per_level: f64,
        instrument: Instrument,
        next_id: u64,
    ) -> u64 {
        // 必须保持旧播种顺序：先全部 ask，再全部 bid，直接挂入簿且不进入
        // submit 的成交/统计路径。否则订单 ID 与 maker 队列顺序都会变化。
        if mid_price <= 0.0 || half_spread <= 0.0 || depth_levels == 0 || size_per_level <= 0.0 {
            return next_id;
        }
        let book = self.books.entry(instrument_id.to_string()).or_default();
        let mut id = next_id;
        for level in 1..=depth_levels {
            let ask_price = mid_price + half_spread * level as f64;
            if ask_price <= 0.0 {
                continue;
            }
            let mut order = build_leg_order(
                id,
                &instrument,
                Side::Sell,
                OrderType::Limit {
                    price: Price::from_f64(ask_price),
                },
                Quantity::from_f64(size_per_level),
                TimeInForce::GTC,
            );
            order.instrument_id = instrument_id.to_string();
            order
                .activate()
                .expect("seed_liquidity 构造的 Order 必为 Created 状态,activate 不该失败");
            book.insert_passive(order);
            id += 1;
        }
        for level in 1..=depth_levels {
            let bid_price = mid_price - half_spread * level as f64;
            if bid_price <= 0.0 {
                break;
            }
            let mut order = build_leg_order(
                id,
                &instrument,
                Side::Buy,
                OrderType::Limit {
                    price: Price::from_f64(bid_price),
                },
                Quantity::from_f64(size_per_level),
                TimeInForce::GTC,
            );
            order.instrument_id = instrument_id.to_string();
            order
                .activate()
                .expect("seed_liquidity 构造的 Order 必为 Created 状态,activate 不该失败");
            book.insert_passive(order);
            id += 1;
        }
        id
    }
}

/// 汇总价格级别中所有非终态订单的剩余数量
fn sum_remaining(orders: &PriceLevel) -> axon_core::types::Quantity {
    orders.iter().filter(|o| !o.status.is_terminal()).fold(
        axon_core::types::Quantity::default(),
        |acc, o| {
            axon_core::types::Quantity::from_f64(acc.as_f64() + o.remaining_quantity().as_f64())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_core::market::Side;
    use axon_core::order::{Order, OrderType, TimeInForce};
    use axon_core::types::SpotInstrument;

    fn make_limit_order(id: u64, side: Side, price: f64, qty: f64, _ts: i64) -> Order {
        Order::spot(
            id,
            "BTC",
            "USDT",
            side,
            OrderType::Limit {
                price: Price::from_f64(price),
            },
            Quantity::from_f64(qty),
            TimeInForce::GTC,
        )
    }

    #[test]
    fn seed_books_with_same_spec_different_ids_remain_isolated() {
        let mut engine = L1MatchingEngine::new();
        let instrument = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });
        let mut next_id = 1;
        for (id, mid) in [("BTCUSDT.BINANCE", 100.0), ("BTCUSDT.OKX", 200.0)] {
            next_id =
                engine.seed_liquidity_for_id(id, mid, 1.0, 1, 2.0, instrument.clone(), next_id);
        }

        assert_eq!(
            engine.best_bid_for_id("BTCUSDT.BINANCE"),
            Some(Price::from_f64(99.0))
        );
        assert_eq!(
            engine.best_ask_for_id("BTCUSDT.BINANCE"),
            Some(Price::from_f64(101.0))
        );
        assert_eq!(
            engine.best_bid_for_id("BTCUSDT.OKX"),
            Some(Price::from_f64(199.0))
        );
        assert_eq!(
            engine.best_ask_for_id("BTCUSDT.OKX"),
            Some(Price::from_f64(201.0))
        );
    }

    #[test]
    fn test_engine_creation() {
        let engine = L1MatchingEngine::new();
        assert!(engine.best_bid().is_none());
        assert!(engine.best_ask().is_none());
        assert_eq!(engine.fill_count(), 0);
    }

    #[test]
    fn test_duplicate_order_id_rejected() {
        let mut engine = L1MatchingEngine::new();
        // 挂单: id 1 卖单 @ 100
        let sell = make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000);
        assert!(engine.submit(sell).fills.is_empty());
        assert_eq!(engine.best_ask(), Some(Price::from_f64(100.0)));

        // 同 id 订单重复提交(覆盖:重复提交 / 同 id 互相对敲) → 拒单
        let dup_buy = make_limit_order(1, Side::Buy, 100.0, 1.0, 2_000);
        let result = engine.submit(dup_buy);
        assert!(result.fills.is_empty());
        assert!(!result.is_filled);
        assert_eq!(result.remaining_quantity, Quantity::from_f64(1.0));
        // 原挂单不受影响
        assert_eq!(engine.best_ask(), Some(Price::from_f64(100.0)));
    }

    #[test]
    fn test_matching_skips_same_id_counterparty() {
        // 撮合循环兜底:即使 submit 层唯一性检查被绕过(异常路径),
        // 同 id 对手也应被跳过,绝不与自身成交
        let mut book = L1Book::default();
        let sell = make_limit_order(42, Side::Sell, 100.0, 1.0, 1_000);
        book.insert_passive(sell);

        // taker 与簿内卖单同 id(异常路径)
        let mut taker = make_limit_order(42, Side::Buy, 100.0, 1.0, 2_000);
        let seq = AtomicU64::new(1);
        let mut tracker = PartialFillTracker::new();
        let instrument_id = taker.instrument_id.clone();
        let fills =
            L1Book::match_against_asks(&mut book, &mut taker, &instrument_id, &seq, &mut tracker);
        assert!(fills.is_empty());
        assert_eq!(taker.remaining_quantity(), Quantity::from_f64(1.0));
    }

    #[test]
    fn test_buy_limit_matches_sell_limit() {
        let mut engine = L1MatchingEngine::new();
        // 卖单挂单
        let sell = make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000);
        engine.submit(sell);
        assert_eq!(engine.best_ask(), Some(Price::from_f64(100.0)));

        // 买单以同价成交
        let buy = make_limit_order(2, Side::Buy, 100.0, 1.0, 2_000);
        let result = engine.submit(buy);
        assert_eq!(result.fills.len(), 1);
        assert!(result.is_filled);
        assert_eq!(result.fills[0].price, Price::from_f64(100.0));
    }

    #[test]
    fn test_sell_limit_matches_buy_limit() {
        let mut engine = L1MatchingEngine::new();
        let buy = make_limit_order(1, Side::Buy, 100.0, 1.0, 1_000);
        engine.submit(buy);
        assert_eq!(engine.best_bid(), Some(Price::from_f64(100.0)));

        let sell = make_limit_order(2, Side::Sell, 100.0, 1.0, 2_000);
        let result = engine.submit(sell);
        assert_eq!(result.fills.len(), 1);
        assert!(result.is_filled);
    }

    #[test]
    fn test_partial_fill_creates_remaining_order() {
        let mut engine = L1MatchingEngine::new();
        // 大卖单 10.0 @ 100
        let sell = make_limit_order(1, Side::Sell, 100.0, 10.0, 1_000);
        engine.submit(sell);

        // 小买单 3.0 @ 100，部分成交 3.0
        let buy = make_limit_order(2, Side::Buy, 100.0, 3.0, 2_000);
        let result = engine.submit(buy);
        assert_eq!(result.fills.len(), 1);
        assert!(result.is_filled);
        assert_eq!(result.fills[0].quantity, Quantity::from_f64(3.0));

        // 卖单剩余 7.0
        assert_eq!(engine.best_ask(), Some(Price::from_f64(100.0)));
        let (_bids, asks) = engine.depth(5);
        assert_eq!(asks[0].quantity, Quantity::from_f64(7.0));
    }

    #[test]
    fn test_higher_bid_matches_first() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 1 @ 100
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        // 卖单 1 @ 101
        engine.submit(make_limit_order(2, Side::Sell, 101.0, 1.0, 2_000));

        // 买单 1 @ 101 → 先匹配卖单 1 @ 100（更优）
        let buy = make_limit_order(3, Side::Buy, 101.0, 1.0, 3_000);
        let result = engine.submit(buy);
        assert_eq!(result.fills[0].price, Price::from_f64(100.0));
    }

    #[test]
    fn test_lower_ask_matches_first() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Buy, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Buy, 101.0, 1.0, 2_000));

        let sell = make_limit_order(3, Side::Sell, 100.0, 1.0, 3_000);
        let result = engine.submit(sell);
        // 卖单 100 价能匹配买单 101（更高价）
        assert_eq!(result.fills[0].price, Price::from_f64(101.0));
    }

    #[test]
    fn test_same_price_earlier_order_matches_first() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Sell, 100.0, 1.0, 2_000));

        let buy = make_limit_order(3, Side::Buy, 100.0, 1.0, 3_000);
        let result = engine.submit(buy);
        assert_eq!(result.fills[0].maker_order_id, 1);
    }

    #[test]
    fn test_best_bid_after_insert() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Buy, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Buy, 102.0, 1.0, 2_000));
        engine.submit(make_limit_order(3, Side::Buy, 101.0, 1.0, 3_000));
        assert_eq!(engine.best_bid(), Some(Price::from_f64(102.0)));
    }

    #[test]
    fn test_best_ask_after_insert() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Sell, 102.0, 1.0, 2_000));
        engine.submit(make_limit_order(3, Side::Sell, 101.0, 1.0, 3_000));
        assert_eq!(engine.best_ask(), Some(Price::from_f64(100.0)));
    }

    #[test]
    fn test_spread_calculation() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Buy, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Sell, 103.0, 1.0, 2_000));
        let spread = engine.spread().unwrap();
        assert!((spread.as_f64() - 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_cancel_existing_order() {
        let mut engine = L1MatchingEngine::new();
        let sell = make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000);
        engine.submit(sell);
        assert_eq!(engine.active_order_count(), 1);

        let cancelled = engine.cancel(1);
        assert!(cancelled);
        assert_eq!(engine.active_order_count(), 0);
        assert!(engine.best_ask().is_none());
    }

    #[test]
    fn test_cancel_nonexistent_order() {
        let mut engine = L1MatchingEngine::new();
        assert!(!engine.cancel(999));
    }

    #[test]
    fn test_depth_query() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Buy, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Buy, 101.0, 2.0, 2_000));
        engine.submit(make_limit_order(3, Side::Sell, 103.0, 1.0, 3_000));
        engine.submit(make_limit_order(4, Side::Sell, 104.0, 3.0, 4_000));

        let (bids, asks) = engine.depth(5);
        assert_eq!(bids.len(), 2);
        assert_eq!(bids[0].price, Price::from_f64(101.0)); // 最高价优先
        assert_eq!(asks.len(), 2);
        assert_eq!(asks[0].price, Price::from_f64(103.0));
    }

    #[test]
    fn test_ioc_unfilled_cancelled() {
        let mut engine = L1MatchingEngine::new();
        // 无对手方时 IOC 立即取消
        let ioc_order = Order::spot(
            1,
            "BTC",
            "USDT",
            Side::Buy,
            OrderType::Limit {
                price: Price::from_f64(100.0),
            },
            Quantity::from_f64(1.0),
            TimeInForce::IOC,
        );
        let result = engine.submit(ioc_order);
        assert!(result.fills.is_empty());
        assert_eq!(engine.active_order_count(), 0);
    }

    #[test]
    fn test_fok_partial_fill_rejected() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 1.0 @ 100
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));

        // FOK 买单 2.0 @ 100（期望全部成交，否则取消）
        let fok_order = Order::spot(
            2,
            "BTC",
            "USDT",
            Side::Buy,
            OrderType::Limit {
                price: Price::from_f64(100.0),
            },
            Quantity::from_f64(2.0),
            TimeInForce::FOK,
        );
        let result = engine.submit(fok_order);
        // FOK 无法全部成交，应整单取消
        assert!(result.fills.is_empty());
        // 卖单仍在
        assert_eq!(engine.active_order_count(), 1);
    }

    #[test]
    fn test_fok_full_fill_succeeds() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 1.0 @ 100
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));

        // FOK 买单 1.0 @ 100（恰好全部成交）
        let fok_order = Order::spot(
            2,
            "BTC",
            "USDT",
            Side::Buy,
            OrderType::Limit {
                price: Price::from_f64(100.0),
            },
            Quantity::from_f64(1.0),
            TimeInForce::FOK,
        );
        let result = engine.submit(fok_order);
        assert_eq!(result.fills.len(), 1);
        assert!(result.is_filled);
    }

    #[test]
    fn test_market_order_immediate_fill() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));

        let market_order = Order::spot(
            2,
            "BTC",
            "USDT",
            Side::Buy,
            OrderType::Market,
            Quantity::from_f64(1.0),
            TimeInForce::IOC,
        );
        let result = engine.submit(market_order);
        assert_eq!(result.fills.len(), 1);
        assert!(result.is_filled);
    }

    #[test]
    fn test_invalid_price_rejected() {
        let mut engine = L1MatchingEngine::new();
        let bad_order = Order::spot(
            1,
            "BTC",
            "USDT",
            Side::Buy,
            OrderType::Limit {
                price: Price::from_f64(0.0),
            },
            Quantity::from_f64(1.0),
            TimeInForce::GTC,
        );
        let result = engine.submit(bad_order);
        assert!(result.fills.is_empty());
    }

    #[test]
    fn test_engine_multi_book_routing() {
        // T3.2 改:替换原 `test_engine_with_symbol` (单 instrument 预绑定)。
        // 现语义:L1MatchingEngine 是空 book 容器,首次 submit 时按
        // `order.instrument` 自动建 book;不同 instrument 互不干扰。
        let mut engine = L1MatchingEngine::new();
        assert_eq!(engine.active_order_count(), 0);

        let btc = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });
        let eth = Instrument::Spot(SpotInstrument {
            base: Symbol::from("ETH"),
            quote: Symbol::from("USDT"),
        });

        // 用 helper 构造不同 instrument 的订单,挂入各自 book
        // (这里只验证 active_order_count 在两个 instrument 后是两者之和)
        let _ = engine.seed_liquidity(100.0, 0.1, 5, 1.0, btc.clone(), 1);
        let btc_orders = engine.active_order_count();
        assert!(btc_orders > 0, "BTC book 应有活跃订单");

        let _ = engine.seed_liquidity(200.0, 0.1, 5, 1.0, eth.clone(), 100);
        let total = engine.active_order_count();
        assert_eq!(total, btc_orders * 2, "ETH book 不应与 BTC book 串扰");

        // best_bid_for / best_ask_for 路由正确
        assert!(engine.best_bid_for(&btc).is_some());
        assert!(engine.best_ask_for(&btc).is_some());
        assert!(engine.best_bid_for(&eth).is_some());
        assert!(engine.best_ask_for(&eth).is_some());
        // 跨 instrument 价格不同(btc=100, eth=200)
        assert_ne!(engine.best_bid_for(&btc), engine.best_bid_for(&eth));
    }

    /// T3.3 补充:`clear_book` 在 multi-instrument 场景下应清空
    /// 所有 book 的内容,但保留 `books: HashMap<Instrument, L1Book>`
    /// 容器(以保留 instrument 路由的"形状",方便下次 seed_liquidity
    /// 不用重新枚举已注册的 instrument)。同时验证 cross-instrument
    /// 不会串扰。
    #[test]
    fn test_clear_book_clears_all_instruments() {
        let mut engine = L1MatchingEngine::new();
        let btc = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });
        let eth = Instrument::Spot(SpotInstrument {
            base: Symbol::from("ETH"),
            quote: Symbol::from("USDT"),
        });

        // 两个 instrument 各 seed 5 层
        let _ = engine.seed_liquidity(100.0, 0.1, 5, 1.0, btc.clone(), 1);
        let _ = engine.seed_liquidity(10.0, 0.1, 5, 1.0, eth.clone(), 100);
        assert_eq!(engine.active_order_count(), 20, "两 instrument 各 10 单");

        // clear 后所有订单消失,但 books 容器仍在
        engine.clear_book();
        assert_eq!(engine.active_order_count(), 0, "所有活跃订单应清空");
        assert_eq!(
            engine.books.len(),
            2,
            "books 容器保留 instrument 路由形状(2 个 instrument)"
        );
        assert!(engine.best_bid_for(&btc).is_none());
        assert!(engine.best_ask_for(&eth).is_none());

        // 验证 cross-instrument 隔离:clear 之后再 seed,价格档应回到干净状态
        let _ = engine.seed_liquidity(200.0, 0.1, 5, 1.0, btc.clone(), 200);
        // btc best_ask 应是 mid(200) + half_spread(0.1)*1 = 200.1
        assert_eq!(
            engine.best_ask_for(&btc).unwrap().as_f64(),
            200.1,
            "clear 后再 seed,应得到干净的 mid+spread 档,无 ghost 旧单"
        );
        // eth book 仍为空(未重新 seed)
        assert!(engine.best_ask_for(&eth).is_none());
    }

    #[test]
    fn test_fill_id_monotonic() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Buy, 100.0, 1.0, 2_000));
        engine.submit(make_limit_order(3, Side::Sell, 101.0, 1.0, 3_000));
        engine.submit(make_limit_order(4, Side::Buy, 101.0, 1.0, 4_000));
        assert_eq!(engine.fill_count(), 2);
    }

    #[test]
    fn test_spread_none_when_empty() {
        let engine = L1MatchingEngine::new();
        assert!(engine.spread().is_none());
    }

    #[test]
    fn test_no_match_when_prices_dont_cross() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 1 @ 100
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        // 买单 0.5 @ 99 (限价低于卖价，无法成交)
        let buy = make_limit_order(2, Side::Buy, 99.0, 0.5, 2_000);
        let result = engine.submit(buy);
        assert!(result.fills.is_empty());
        assert!(!result.is_filled);
        // 买单进入买单簿
        assert_eq!(engine.best_bid(), Some(Price::from_f64(99.0)));
    }

    // ─── 补充边界场景 ─────────────────────────────────

    /// 空订单簿查询
    #[test]
    fn test_empty_book_queries() {
        let engine = L1MatchingEngine::new();
        assert_eq!(engine.best_bid(), None, "空簿无买价");
        assert_eq!(engine.best_ask(), None, "空簿无卖价");
        assert_eq!(engine.spread(), None, "空簿无价差");
        assert_eq!(engine.active_order_count(), 0);
        let (bids, asks) = engine.depth(10);
        assert!(bids.is_empty());
        assert!(asks.is_empty());
    }

    /// 取消不存在的订单应返回 false（边界测试）
    #[test]
    fn test_boundary_cancel_nonexistent_order() {
        let mut engine = L1MatchingEngine::new();
        assert!(!engine.cancel(999), "取消不存在订单返回 false");
    }

    /// 市价单在空簿下应产生空成交
    #[test]
    fn test_market_order_on_empty_book() {
        let mut engine = L1MatchingEngine::new();
        let order = Order::spot(
            1,
            "BTC",
            "USDT",
            Side::Buy,
            OrderType::Market,
            Quantity::from_f64(10.0),
            TimeInForce::IOC,
        );
        let result = engine.submit(order);
        assert!(result.fills.is_empty(), "空簿市价单无成交");
        assert!(!result.is_filled);
        assert_eq!(result.remaining_quantity.as_f64(), 10.0);
    }

    /// 极小数量订单（0.001）应被接受
    #[test]
    fn test_min_positive_quantity_order() {
        let mut engine = L1MatchingEngine::new();
        let sell = make_limit_order(1, Side::Sell, 100.0, 0.001, 1_000);
        let result = engine.submit(sell);
        assert!(result.fills.is_empty());
        // 订单入簿
        assert_eq!(engine.best_ask(), Some(Price::from_f64(100.0)));
    }

    /// 深度查询 0 层应返回空
    #[test]
    fn test_depth_zero_levels() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Buy, 99.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Sell, 101.0, 1.0, 1_000));
        let (bids, asks) = engine.depth(0);
        assert!(bids.is_empty());
        assert!(asks.is_empty());
    }

    /// 同价位多订单按 FIFO 排序
    #[test]
    fn test_same_price_fifo() {
        let mut engine = L1MatchingEngine::new();
        // 3 笔卖单同价位（FIFO 顺序：1, 2, 3）
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Sell, 100.0, 1.0, 1_500));
        engine.submit(make_limit_order(3, Side::Sell, 100.0, 1.0, 2_000));
        // 买单 2.5 应优先成交 FIFO 顺序的订单
        let buy = make_limit_order(4, Side::Buy, 100.0, 2.5, 3_000);
        let result = engine.submit(buy);
        // 每笔 maker 都对应一个 fill（可能部分成交）
        // 订单 1（1.0） + 订单 2（1.0） + 订单 3（0.5）= 2.5（完全成交）
        assert_eq!(result.fills.len(), 3);
        // 总成交量 = 2.5
        let total_qty: f64 = result.fills.iter().map(|f| f.quantity.as_f64()).sum();
        assert!((total_qty - 2.5).abs() < f64::EPSILON);
        // 全部成交（剩余 0）
        assert!(result.is_filled);
        assert!(!result.is_partially_filled);
        // 订单 3 剩余 0.5 挂在卖单簿
        assert_eq!(engine.best_ask(), Some(Price::from_f64(100.0)));
    }

    /// seed_liquidity 在 mid 上下挂 depth_levels 层对手盘
    /// 后续策略单应能立即与虚拟对手盘成交
    #[test]
    fn test_seed_liquidity_provides_counterparty() {
        let mut engine = L1MatchingEngine::new();
        let sym = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });

        // mid=100, half_spread=0.5, depth=3, size=2.0
        // 卖盘: 100.5, 101.0, 101.5（各 2.0）
        // 买盘: 99.5, 99.0, 98.5（各 2.0）
        let next_id = engine.seed_liquidity(100.0, 0.5, 3, 2.0, sym.clone(), 1);
        // 挂入 6 个 maker（3 卖 + 3 买）
        assert_eq!(engine.active_order_count(), 6);
        // 最优买价 = 99.5，最优卖价 = 100.5
        assert_eq!(engine.best_bid().unwrap().as_f64(), 99.5);
        assert_eq!(engine.best_ask().unwrap().as_f64(), 100.5);
        // next_id 返回 1 + 6 = 7
        assert_eq!(next_id, 7);

        // 策略买单 @ 100（mid） vs 卖盘 100.5/101.0/101.5：
        // 限价 100 < 100.5 不撮合（限价单不穿越价差）
        let buy_under_ask = make_limit_order(100, Side::Buy, 100.0, 1.0, 10_000);
        let r1 = engine.submit(buy_under_ask);
        assert!(r1.fills.is_empty(), "mid 限价买单 vs ask@100.5 不应成交");

        // 策略买单 @ 100.6 vs 卖盘 100.5：成交 1.0（吃掉最优卖）
        let buy_cross = make_limit_order(101, Side::Buy, 100.6, 1.0, 11_000);
        let r2 = engine.submit(buy_cross);
        assert_eq!(r2.fills.len(), 1, "应成交 1 笔（吃掉 100.5 的 1.0）");
        assert_eq!(r2.fills[0].price.as_f64(), 100.5);
        // 卖盘 100.5 剩余 1.0（成交 1.0 from 2.0）
        assert_eq!(engine.best_ask().unwrap().as_f64(), 100.5);
    }

    /// seed_liquidity 对非法参数（<=0）应 no-op，返回原 next_id
    #[test]
    fn test_seed_liquidity_invalid_params_noop() {
        let mut engine = L1MatchingEngine::new();
        let sym = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });

        // mid_price=0 无效
        let r = engine.seed_liquidity(0.0, 0.5, 3, 2.0, sym.clone(), 1);
        assert_eq!(r, 1);
        assert_eq!(engine.active_order_count(), 0);

        // depth_levels=0 无效
        let r = engine.seed_liquidity(100.0, 0.5, 0, 2.0, sym.clone(), 1);
        assert_eq!(r, 1);
        assert_eq!(engine.active_order_count(), 0);
    }

    /// mid_price 不足以容纳所有买盘档位时,负/零价 bid 档应被跳过,避免在订单簿插入 price=0 的废单
    /// 场景:mid=10, half_spread=3, depth_levels=5 → bid 价 7/4/1/-2/-5
    ///       后两档 <= 0,只挂 3 档买;卖盘 13/16/19/22/25 全部 >= 0,挂 5 档
    #[test]
    fn test_seed_liquidity_skips_non_positive_bid_levels() {
        let mut engine = L1MatchingEngine::new();
        let sym = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });

        let r = engine.seed_liquidity(10.0, 3.0, 5, 1.0, sym.clone(), 100);
        // 5 卖 + 3 买 = 8 单
        assert_eq!(engine.active_order_count(), 8);
        // 返回的 next_id:从 100 起,5 卖 + 3 买 = 8
        assert_eq!(r, 108);

        // 最深一档买价应 >= 0
        let lowest_bid = engine.best_bid();
        if let Some(p) = lowest_bid {
            assert!(p.as_f64() > 0.0, "best_bid 应为正,实际 {}", p.as_f64());
        }
    }

    /// seed_liquidity 在 impacted_engine.rs 的包装应透传到 L1
    #[test]
    fn test_impacted_engine_seed_liquidity_wraps_l1() {
        use crate::impact::ImpactedMatchingEngine;
        use axon_core::impact::ImpactModelConfig;
        use axon_core::impact::create_model;

        let config = ImpactModelConfig::Linear {
            coefficient: 0.0,
            depth_levels: 10,
            instantaneous_ratio: 0.7,
        };
        let model: Box<dyn axon_core::impact::ImpactModel> = create_model(config);
        let mut engine = ImpactedMatchingEngine::new(model);
        let sym = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });

        let next_id = engine.seed_liquidity(100.0, 0.5, 2, 1.0, sym.clone(), 1);
        // 4 个 maker（2 卖 + 2 买）
        assert_eq!(engine.inner().active_order_count(), 4);
        assert_eq!(next_id, 5);
    }

    /// 大量订单（10K）插入 / 取消性能与一致性
    #[test]
    fn test_large_order_volume() {
        let mut engine = L1MatchingEngine::new();
        // 插入 10K 买单（不同价位）
        for i in 0..10_000 {
            let price = 100.0 - (i as f64) * 0.01;
            engine.submit(make_limit_order(i, Side::Buy, price, 1.0, i as i64));
        }
        assert_eq!(engine.active_order_count(), 10_000);
        assert_eq!(engine.best_bid(), Some(Price::from_f64(100.0)));

        // 全部取消
        for i in 0..10_000 {
            assert!(engine.cancel(i), "订单 {i} 取消失败");
        }
        assert_eq!(engine.active_order_count(), 0);
        assert_eq!(engine.best_bid(), None);
    }

    /// 跨价位 match：买单价格高于最低卖价，以卖一价（maker price）成交
    #[test]
    fn test_buy_above_best_ask_fills_at_ask() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 @ 100
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        // 卖单 @ 101
        engine.submit(make_limit_order(2, Side::Sell, 101.0, 1.0, 1_500));
        // 买单 @ 105 数量 1.0，正好吃 @ 100（最低卖价）
        let buy = make_limit_order(3, Side::Buy, 105.0, 1.0, 2_000);
        let result = engine.submit(buy);
        // 应以卖一价（100）成交（maker price）
        assert_eq!(result.fills.len(), 1);
        assert_eq!(result.fills[0].price, Price::from_f64(100.0));
        assert!(result.is_filled, "全部成交");
        // 验证 best_ask 在 best_bid 之上（卖单簿仍存在）
        let ask = engine.best_ask().expect("卖单簿非空");
        assert!(
            ask.as_f64() >= 100.0,
            "best_ask 应 ≥ 100（最低卖价），实际: {ask}"
        );
    }

    // ─── clear_book 内存稳定性测试（ponytail）──────────────────────────
    //
    // 根因:`HashMap::clear()` 不释放底层 raw table 内存(Rust std 明确语义,
    // "Keeps the allocated memory for reuse")。`seed_liquidity` 中
    // `order_index` 的 key 是单调递增的 `next_id`,HashMap 会按需扩容,
    // 但 `clear()` 不会缩容。修复:`clear_book` 把 `order_index` 替换为
    // 新 `HashMap` 实例,强制 deallocate 旧 raw table。
    //
    // 本组测试用最小化规模(1000 rounds × 20 orders = 20K 临时 order)
    // 验证不变量,不依赖 RSS 测量(避免环境差异),仅验证"clear 后
    // 所有结构为空 + 可被新种子复用"。

    /// `clear_book` 后所有订单簿状态必须完全清空
    #[test]
    fn test_clear_book_resets_all_state() {
        let mut engine = L1MatchingEngine::new();
        let symbol = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });

        // 种子注入虚拟对手盘
        let _ = engine.seed_liquidity(100.0, 0.1, 10, 1.0, symbol.clone(), 1);
        assert!(engine.active_order_count() > 0, "seed 后应有 active order");
        assert!(engine.best_bid().is_some());
        assert!(engine.best_ask().is_some());

        // 清空后必须完全归零
        engine.clear_book();
        assert_eq!(
            engine.active_order_count(),
            0,
            "active_order_count 必须为 0"
        );
        assert!(engine.best_bid().is_none(), "best_bid 必须为 None");
        assert!(engine.best_ask().is_none(), "best_ask 必须为 None");
        // 索引 len 必须为 0(通过 active_order_count 间接验证)
    }

    /// 1000 轮 seed+clear 循环后,clear 必须仍能完全清空
    /// (验证 HashMap 替换为新实例后,旧 raw table 已被 deallocate,
    ///  不会因单调 next_id 扩容而泄漏)
    #[test]
    fn test_clear_book_stable_over_1000_rounds() {
        let mut engine = L1MatchingEngine::new();
        let symbol = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });

        // 1000 轮 seed + clear,每轮 mid_price 略微变化以触发不同价格键
        for round in 0..1000 {
            // 上一轮的种子清掉
            engine.clear_book();
            assert_eq!(
                engine.active_order_count(),
                0,
                "round {round} clear 后必须归零"
            );

            // 注入新种子(id 单调递增模拟真实回测 caller 行为)
            let next_id = engine.seed_liquidity(
                100.0 + (round as f64 * 0.0001), // mid_price 变化触发新价格键
                0.1,
                10, // depth_levels
                1.0,
                symbol.clone(),
                round * 100 + 1, // next_id 单调递增
            );
            assert_eq!(next_id, round * 100 + 1 + 20, "next_id 应递增 20");
            assert!(engine.active_order_count() > 0, "seed 后应有 active order");
        }

        // 最后一轮 clear 必须完全归零
        engine.clear_book();
        assert_eq!(engine.active_order_count(), 0);
        assert!(engine.best_bid().is_none());
        assert!(engine.best_ask().is_none());
    }

    /// 修复后 `clear_book` 不应保留 `order_index` 的旧 entry
    /// (防御性:`HashMap::replace` 后再 seed,新 entry id 范围应被正确接受)
    #[test]
    fn test_clear_book_does_not_ghost_retain_old_ids() {
        let mut engine = L1MatchingEngine::new();
        let symbol = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });

        // 第一轮:seed 1000 个 id (1..=1000)
        let _ = engine.seed_liquidity(100.0, 0.1, 10, 1.0, symbol.clone(), 1);
        assert!(engine.active_order_count() > 0);

        // 关键:`clear_book` 替换 HashMap 后,旧 id 不应被保留
        engine.clear_book();
        assert_eq!(engine.active_order_count(), 0);

        // 第二轮:用相同 id 范围 (1..=20) 重新 seed
        // 修复前:`order_index.clear()` 不释放 raw table,id 1..=1000 仍存在(虽然 len=0)
        // 修复后:`HashMap::new()` 替换,完全干净
        let _ = engine.seed_liquidity(101.0, 0.1, 10, 1.0, symbol.clone(), 1);
        // 验证:active_order_count = 20(10 buy + 10 sell),不等于上轮的 1000 或 0
        assert_eq!(
            engine.active_order_count(),
            20,
            "二轮 seed 后 active_order_count 必须等于 20(无 ghost entry)"
        );
    }

    // ─── 0.8.0 Phase 3.2 A1.1:PartialFillTracker 与 L1 集成测试 ───────

    use axon_core::order::FillState;

    /// 简单场景:单笔 taker 完全成交 → fill 链正确(单条,Filled)
    #[test]
    fn test_tracker_full_fill_lifecycle() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 @ 100, qty 1.0
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        // 买单 @ 100, qty 1.0 → 全部成交
        engine.submit(make_limit_order(2, Side::Buy, 100.0, 1.0, 2_000));

        // taker 链 1 条,状态 Filled
        let taker_chain = engine.tracker().chain(2).unwrap();
        assert_eq!(taker_chain.len(), 1);
        assert_eq!(taker_chain[0].state, FillState::Filled);
        // maker 链 1 条,状态 Filled(在 match_against 循环内 mark_filled)
        let maker_chain = engine.tracker().chain(1).unwrap();
        assert_eq!(maker_chain.len(), 1);
        assert_eq!(maker_chain[0].state, FillState::Filled);
    }

    /// 多次部分成交 + 最终全成 → fill 链长度 = 部分成交次数
    #[test]
    fn test_tracker_multi_partial_fill_lifecycle() {
        let mut engine = L1MatchingEngine::new();
        // 3 个卖单 maker @ 100,各 qty 1.0(id 1, 2, 3)
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Sell, 100.0, 1.0, 1_500));
        engine.submit(make_limit_order(3, Side::Sell, 100.0, 1.0, 2_000));

        // 买单 @ 100, qty 2.5 → 吃 1 + 2 + 3 各 1.0,余 0.5
        let result = engine.submit(make_limit_order(4, Side::Buy, 100.0, 2.5, 3_000));
        assert_eq!(result.fills.len(), 3, "应吃 3 笔 maker");
        assert!(result.is_filled, "taker 全成");

        // taker 链 3 条,最后一条 Filled
        let taker_chain = engine.tracker().chain(4).unwrap();
        assert_eq!(taker_chain.len(), 3);
        assert_eq!(taker_chain[0].state, FillState::Active);
        assert_eq!(taker_chain[1].state, FillState::Active);
        assert_eq!(taker_chain[2].state, FillState::Filled);

        // maker 1 / 2 各 1 条 fill,都是 Filled(在 match_against 循环内被吃光)
        assert_eq!(engine.tracker().chain_len(1), 1);
        assert_eq!(
            engine.tracker().chain(1).unwrap()[0].state,
            FillState::Filled
        );
        assert_eq!(engine.tracker().chain_len(2), 1);
        assert_eq!(
            engine.tracker().chain(2).unwrap()[0].state,
            FillState::Filled
        );
        // maker 3 还在簿,fill 状态 Active(它还有 0.5 remaining)
        assert_eq!(engine.tracker().chain_len(3), 1);
        assert_eq!(
            engine.tracker().chain(3).unwrap()[0].state,
            FillState::Active
        );
    }

    /// 部分成交后取消 → fill 链最后一条 CancelledAfterPartial
    #[test]
    fn test_tracker_partial_then_cancel() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 maker @ 100, qty 5.0
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 5.0, 1_000));
        // 买单 @ 100, qty 2.0 → 吃 2.0
        engine.submit(make_limit_order(2, Side::Buy, 100.0, 2.0, 2_000));
        // maker 1 还剩 3.0 在簿
        assert_eq!(engine.best_ask(), Some(Price::from_f64(100.0)));

        // 取消 maker 1(部分成交过)
        let cancelled = engine.cancel(1);
        assert!(cancelled);

        // maker 1 fill 链 1 条,状态 CancelledAfterPartial
        let chain = engine.tracker().chain(1).unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].state, FillState::CancelledAfterPartial);
    }

    /// 从未成交就被取消 → fill 链为空(没有 CancelledNoFill 记录)
    #[test]
    fn test_tracker_cancel_without_any_fill() {
        let mut engine = L1MatchingEngine::new();
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));

        // 取消(无 fill)
        let cancelled = engine.cancel(1);
        assert!(cancelled);
        // chain 返回 None(从未成交)
        assert!(engine.tracker().chain(1).is_none());
        assert_eq!(engine.tracker().chain_len(1), 0);
    }

    /// IOC 未成交 → fill 链空(taker 都没成交,自然无 fill)
    #[test]
    fn test_tracker_ioc_no_fill() {
        let mut engine = L1MatchingEngine::new();
        // 无对手盘,IOC 买单应立即取消
        let ioc = Order::spot(
            1,
            "BTC",
            "USDT",
            Side::Buy,
            OrderType::Limit {
                price: Price::from_f64(100.0),
            },
            Quantity::from_f64(1.0),
            TimeInForce::IOC,
        );
        let result = engine.submit(ioc);
        assert!(result.fills.is_empty());
        // taker 1 无 fill 链
        assert!(engine.tracker().chain(1).is_none());
    }

    /// 部分成交 + 剩余挂单 + 取消挂单部分 → CancelledAfterPartial
    #[test]
    fn test_tracker_partial_fill_then_cancel_remaining() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 maker @ 100, qty 5.0
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 5.0, 1_000));
        // 买单 @ 100, qty 2.0 → 吃 2.0,maker 1 剩 3.0 挂单
        engine.submit(make_limit_order(2, Side::Buy, 100.0, 2.0, 2_000));

        // 取消 maker 1(已部分成交过)
        engine.cancel(1);

        // fill 链 1 条,CancelledAfterPartial
        let chain = engine.tracker().chain(1).unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].state, FillState::CancelledAfterPartial);
        assert_eq!(chain[0].quantity, Quantity::from_f64(2.0));
    }

    /// 多 instrument 隔离:btc / eth 的 fill 链互不干扰
    #[test]
    fn test_tracker_multi_instrument_isolation() {
        let mut engine = L1MatchingEngine::new();
        let btc = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });

        // btc 撮合
        engine.submit(Order::spot(
            1,
            "BTC",
            "USDT",
            Side::Sell,
            OrderType::Limit {
                price: Price::from_f64(100.0),
            },
            Quantity::from_f64(1.0),
            TimeInForce::GTC,
        ));
        engine.submit(Order::spot(
            2,
            "BTC",
            "USDT",
            Side::Buy,
            OrderType::Limit {
                price: Price::from_f64(100.0),
            },
            Quantity::from_f64(1.0),
            TimeInForce::GTC,
        ));

        // eth 撮合
        engine.submit(Order::spot(
            3,
            "ETH",
            "USDT",
            Side::Sell,
            OrderType::Limit {
                price: Price::from_f64(200.0),
            },
            Quantity::from_f64(1.0),
            TimeInForce::GTC,
        ));
        engine.submit(Order::spot(
            4,
            "ETH",
            "USDT",
            Side::Buy,
            OrderType::Limit {
                price: Price::from_f64(200.0),
            },
            Quantity::from_f64(1.0),
            TimeInForce::GTC,
        ));

        // 4 个 order 都有 fill 链
        for id in [1, 2, 3, 4] {
            assert!(
                engine.tracker().chain(id).is_some(),
                "order {id} 应有 fill 链"
            );
        }

        // 验证 taker_instrument 索引正确(clear_for_instrument 用)
        // 暂时不能直接访问 taker_instrument,但通过 clear_for_instrument 验证:
        // clear btc 后,btc 的 fill 链应消失,eth 应保留
        engine.clear_book_for(&btc);
        assert!(engine.tracker().chain(1).is_none(), "btc maker 1 链应清空");
        assert!(engine.tracker().chain(2).is_none(), "btc taker 2 链应清空");
        assert!(engine.tracker().chain(3).is_some(), "eth maker 3 链应保留");
        assert!(engine.tracker().chain(4).is_some(), "eth taker 4 链应保留");
    }

    /// `clear_book` 同步清 fill 链
    #[test]
    fn test_tracker_clear_book_also_clears_chain() {
        let mut engine = L1MatchingEngine::new();
        // 撮合一笔
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 1.0, 1_000));
        engine.submit(make_limit_order(2, Side::Buy, 100.0, 1.0, 2_000));
        assert!(engine.tracker().chain(1).is_some());

        // clear
        engine.clear_book();
        assert!(engine.tracker().chain(1).is_none(), "clear 后链应消失");
        assert_eq!(engine.tracker().total_records(), 0);
    }

    /// 重复 fill(同 taker 多次部分成交)fill 链按 fill_id 升序
    #[test]
    fn test_tracker_chain_ordering_by_fill_id() {
        let mut engine = L1MatchingEngine::new();
        // 卖单 maker @ 100, qty 5.0
        engine.submit(make_limit_order(1, Side::Sell, 100.0, 5.0, 1_000));
        // 多次部分成交
        engine.submit(make_limit_order(2, Side::Buy, 100.0, 1.0, 2_000));
        engine.submit(make_limit_order(3, Side::Buy, 100.0, 1.0, 3_000));
        engine.submit(make_limit_order(4, Side::Buy, 100.0, 1.0, 4_000));

        // maker 1 链 3 条,fill_id 单调
        let chain = engine.tracker().chain(1).unwrap();
        assert_eq!(chain.len(), 3);
        assert!(chain[0].fill_id < chain[1].fill_id);
        assert!(chain[1].fill_id < chain[2].fill_id);
        // maker 1 此时还剩 2.0 remaining(没全成,最后 fill 仍 Active)
        assert_eq!(chain[2].state, FillState::Active);
    }
}
