//! 能力会话 `ExchangeSession`（`axon_exchange::ability::session`）→ sync
//! [`LiveOrderGateway`] 桥接（M0 切换态）
//!
//! 内核主回路是同步的（见 [`crate::live_sink`] 模块文档），而
//! [`axon_exchange::ability::session::ExchangeSession`] 的域接口多为 async。
//! 本模块用一个内部 tokio Runtime + `block_on` 把内核需要的三件事桥成同步：
//! 下单、撤单、拉回报。
//!
//! # 两条必须知道的约束
//!
//! 1. **只在同步上下文使用**：`place` / `cancel` / `poll_updates` 内部走
//!    `block_on` + 会话对象锁的 `blocking_lock`，在 async 任务里调用会 panic。
//!    构造函数同理，必须在 runtime 之外调用（它会创建自己的 Runtime，并在此时
//!    取走 session 的单消费者行情通道 —— 需先 `blocking_lock` 会话对象才能
//!    调 `market_data().take_market_rx`，放在 async 任务里同样 panic）。
//! 2. **累计量要转成增量**：交易所回报的是**累计**成交量，而
//!    [`VenueUpdate::fill_quantity`] 要求**本次增量**。转换状态存在 `last_filled`
//!    里，按 OMS 订单号累积；累计量没有增长的回报（重复投递、撤单回报）直接跳过。
//!
//! # 已知缺口（testnet 冒烟会暴露，接线前必须补）
//!
//! - 桥接期 session 的 `SubmitAck` 拿不到交易所侧 orderId（会话执行域的
//!   send_order 只回 agent 自生成的 client order id），所以 [`GatewayAck::venue_order_id`] 填的是 client
//!   order id；
//! - 回报的手续费来自 Binance 合约回报的 `n` 字段（本笔增量），
//!   [`VenueUpdate::fee`] 直接透传；现货 `executionReport` 因返佣币可能是 BNB，
//!   桥接层填 0，现货影子账本仍会少记手续费；
//! - 「网关独占行情通道」已由 [`ExchangeGateway::with_market_data_fanout`] 解决：live 主
//!   回路接上 fan-out 通道后，`poll_updates` 把行情类消息转发给 [`crate::KernelPump`]，
//!   网关只留下回报；未接 fan-out（paper 等独立使用）时行情直接丢弃。
//!
//! 崩溃恢复编排（[`crate::live_driver`]）还需要拿 REST 快照对账，本模块把
//! `account().positions` / `account().account_view` / `execution().my_trades`
//! 包成了同步方法；REST 快照与 WS 回报流共享同一个 session
//! （[`ExchangeGateway::shared`]），不会多建连接。
//!
//! Binance 合约的 user data stream（`ORDER_TRADE_UPDATE`）由 `BinanceSession`
//! 的 user 域实现并桥接，回报与行情共用同一条通道，因此上面的「单消费者」约束仍然成立。
//!
//! # 下单 ACK 超时兜底
//!
//! [`ExchangeGateway::place`] 拿到 `SubmitAck` 后登记一条待确认记录（截止时刻 =
//! 现在 + [`crate::exchange_gateway::ACK_TIMEOUT_MS`]）。之后通道 / 统一事件口出现该 cid 的状态回报即视为
//! ACK 到达、记录完成（正常路径零额外请求）；超过截止时刻仍无任何回报，则按 cid
//! 调一次 `fetch_order` 强拉，以拉到的状态收敛本地订单（含 REJECTED 等终态），
//! 交易所查无此单（-2013）时标记为悬单。铁律：兜底只做状态收敛，**绝不重新下单**
//! （交易所超时不代表没收到单，重下会双单），每条记录最多触发一次强拉。

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axon_core::{Bar, Price, Quantity, Timestamp};
use axon_exchange::ability::session::ExchangeSession;
use axon_exchange::ability::types::{AccountView, OrderRef, OrderSpec};
use axon_exchange::error::ExchangeError;
use axon_exchange::types::{
    AccountInfo, Kline, OpenInterest, OrderId as ExchangeOrderId,
    OrderStatus as ExchangeOrderStatus, OrderType as ExchangeOrderType, Position,
    Side as ExchangeSide, Symbol as ExchangeSymbol, Ticker, TimeInForce, UserTrade, WsMessage,
};
use axon_oms::{
    Order as OmsOrder, OrderId as OmsOrderId, OrderRecord as OmsOrderRecord,
    OrderStatus as OmsOrderStatus, OrderType as OmsOrderType, Side as OmsSide,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use tokio::runtime::Runtime;
use tokio::sync::{Mutex, mpsc};

use crate::live_sink::{GatewayAck, LiveOrderGateway, VenueUpdate};

/// 下单后等待首个状态回报的时限（毫秒），超过即按 client order id 强拉一次订单状态
///
/// 正常路径下交易所会在毫秒级推来 `NEW` 回报；用户流断流 / 回报丢失时订单会
/// 永远停在本地「已确认」，策略基于陈旧状态决策。5s 取「远大于正常回报延迟、
/// 远小于 bar 周期」的经验值，可经 [`ExchangeGateway::with_ack_timeout_ms`] 调整。
pub const ACK_TIMEOUT_MS: i64 = 5_000;

/// Binance「订单不存在」错误码（按 origClientOrderId 查单查不到时返回）
const ORDER_NOT_FOUND_CODE: i32 = -2013;

/// 可注入的毫秒时钟：ACK 截止时刻的时间源。生产取系统时间；测试用可控时钟
/// 推进时间，不必真等 5 秒。
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// 一条待确认的下单 ACK（`place` 拿到 `SubmitAck` 后登记）
struct PendingAck {
    /// 查单用的交易所 symbol（与下单 `OrderSpec` 同口径）
    symbol: ExchangeSymbol,
    /// 截止时刻（毫秒）：超过仍未收到任何状态回报即强拉一次
    deadline_ms: i64,
    /// 是否已触发过强拉——每条记录最多拉一次，成败都不再重试
    fetched: bool,
}

/// 把能力会话（`ExchangeSession`）桥成内核要的同步网关
pub struct ExchangeGateway {
    session: Arc<Mutex<Box<dyn ExchangeSession>>>,
    runtime: Runtime,
    /// session 唯一的行情 / 回报通道（构造时取走，之后只在这里 drain）
    updates: Option<mpsc::Receiver<WsMessage>>,
    /// 行情 fan-out 通道（`with_market_data_fanout` 接上；KernelPump 在另一端消费）
    market_data_tx: Option<mpsc::Sender<WsMessage>>,
    /// OMS 订单号 → 已回报的**累计**成交量（累计 → 增量的转换状态）
    last_filled: HashMap<String, Decimal>,
    /// 下单后待确认的 ACK 记录（key = client order id）
    pending_acks: HashMap<ExchangeOrderId, PendingAck>,
    /// 悬单（client order id 升序）：ACK 超时且交易所按 cid 查无此单的订单
    dangling: BTreeSet<String>,
    /// ACK 超时时限（毫秒）
    ack_timeout_ms: i64,
    /// 时间源（毫秒）
    clock: Clock,
    /// 统一 ID→交易所 raw symbol；空表仅用于旧 Rust 调用。
    instrument_ids: axon_kernel::InstrumentRegistry,
}

fn system_now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl ExchangeGateway {
    /// 创建网关
    ///
    /// 必须在 runtime 之外调用：内部会创建 Runtime，并取走 session 的
    /// `take_market_rx`（单消费者通道；取前须 `blocking_lock` 会话对象）。
    pub fn new(session: Box<dyn ExchangeSession>) -> Result<Self, String> {
        Self::shared(Arc::new(Mutex::new(session)))
    }

    /// 从已有 session Arc 创建网关
    ///
    /// 崩溃恢复编排（`live_driver`）要同时拿 WS 回报流（本网关）和 REST 快照
    /// （对账），两者必须共享同一个 session，所以支持从外部传入 Arc。
    /// 同样必须在 runtime 之外调用（`blocking_lock` + 创建 Runtime）。
    pub fn shared(session: Arc<Mutex<Box<dyn ExchangeSession>>>) -> Result<Self, String> {
        let runtime = Self::build_runtime()?;
        // 同步上下文取通道：取通道前要 `blocking_lock` 会话对象，
        // 在 async 任务里调用会 panic，所以只能在这里取一次。
        let updates = session
            .blocking_lock()
            .market_data()
            .take_market_rx()
            .map_err(|e| format!("session take_market_rx: {e}"))?;
        Ok(Self::assemble(session, runtime, Some(updates)))
    }

    /// 从已存在 session Arc 创建仅 REST 的网关（断线缺口补灌专用）
    ///
    /// 与 [`Self::shared`] 的差别：不取 session 的 `take_market_rx`
    /// 单消费者通道（主网关已持有它，第二个 `shared` 实例会在此把通道取走
    /// 或失败）。本网关只出 REST 请求（如 live_driver 的历史 bar 补拉），
    /// 从不 `poll_updates`。同样必须在 runtime 之外调用（创建 Runtime）。
    pub fn shared_rest_only(session: Arc<Mutex<Box<dyn ExchangeSession>>>) -> Result<Self, String> {
        let runtime = Self::build_runtime()?;
        Ok(Self::assemble(session, runtime, None))
    }

    fn build_runtime() -> Result<Runtime, String> {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("构建 tokio 运行时失败: {e}"))
    }

    fn assemble(
        session: Arc<Mutex<Box<dyn ExchangeSession>>>,
        runtime: Runtime,
        updates: Option<mpsc::Receiver<WsMessage>>,
    ) -> Self {
        Self {
            session,
            runtime,
            updates,
            market_data_tx: None,
            last_filled: HashMap::new(),
            pending_acks: HashMap::new(),
            dangling: BTreeSet::new(),
            ack_timeout_ms: ACK_TIMEOUT_MS,
            clock: Arc::new(system_now_ms),
            instrument_ids: axon_kernel::InstrumentRegistry::default(),
        }
    }

    /// 设置 ACK 超时时限（毫秒；默认 [`ACK_TIMEOUT_MS`]）
    pub fn with_ack_timeout_ms(mut self, timeout_ms: i64) -> Self {
        self.ack_timeout_ms = timeout_ms;
        self
    }

    /// 注入统一身份表；下单协议边界据此把完整 ID 转回交易所 raw symbol。
    pub fn with_instrument_ids(mut self, registry: axon_kernel::InstrumentRegistry) -> Self {
        self.instrument_ids = registry;
        self
    }

    /// 注入时间源（毫秒）：测试用可控时钟推进 ACK 截止时刻，生产无需调用
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// 接上行情 fan-out 通道（live 主回路必用）
    ///
    /// 接上后 `poll_updates` 会把行情类消息（Kline / Trade / Depth 等）转到
    /// 该通道，由 [`crate::KernelPump`] 消费；网关只保留回报。不接则行情直接
    /// 丢弃（paper 等独立使用网关的场景）。
    pub fn with_market_data_fanout(mut self, tx: mpsc::Sender<WsMessage>) -> Self {
        self.market_data_tx = Some(tx);
        self
    }

    /// 崩溃恢复时，从 journal 重演出的 OMS 订单历史重建累计→增量转换状态
    ///
    /// `last_filled` 只在内存里，重启即空；不重建的话，恢复后同一订单的
    /// 下一笔回报会把「交易所累计 − 0」当增量，把重演已恢复的成交重复记账
    /// （部分成交订单的超量部分还会被 OMS 超量钳制截走，账面悄悄多记）。
    /// OMS 每笔 fill 的 quantity 是单次增量（全仓带符号），绝对值累加即
    /// 交易所侧已回报的累计成交量。
    pub fn restore_last_filled(&mut self, history: &[OmsOrderRecord]) {
        for record in history {
            let total: Decimal = record.fills.iter().map(|f| f.quantity.abs()).sum();
            if !total.is_zero() {
                self.last_filled.insert(record.order.id.to_string(), total);
            }
        }
    }

    /// 建立交易所连接（REST 探活 + 启动 WS 监督任务）
    ///
    /// `async` 是为了在已有 runtime 里直接复用 session 的连接逻辑；本模块的其它
    /// 方法都是同步的（内部 `block_on`）。
    pub async fn connect(&mut self) -> Result<(), String> {
        let mut session = self.session.lock().await;
        session
            .connect()
            .await
            .map_err(|e| format!("session connect: {e}"))
    }

    /// [`Self::connect`] 的同步包装（LiveDriver 等同步编排器在无 tokio
    /// 上下文的线程上调用）
    ///
    /// 不能直接 `block_on(self.connect())`：`connect` 的 future 借 `&mut self`，
    /// 而 `self.runtime` 位于 `&self` 字段上——receiver 双重借用整体冲突。先取
    /// guard 把字段投影抽出来，与 [`Self::subscribe`] 同型。
    pub fn connect_sync(&mut self) -> Result<(), String> {
        let mut session = self.session.blocking_lock();
        self.runtime
            .block_on(session.connect())
            .map_err(|e| format!("session connect: {e}"))
    }

    /// 订阅行情（WS 建立后才有实际效果；ticker / 成交推送依赖它）
    ///
    /// `interval` 是订阅粒度；Binance 会话装配期经 `set_kline_interval`
    /// 归入会话（粒度由装配期参数化），mock 同样忽略。
    pub fn subscribe(&mut self, symbols: &[ExchangeSymbol], interval: &str) -> Result<(), String> {
        let session = self.session.blocking_lock();
        for symbol in symbols {
            self.runtime
                .block_on(session.market_data().subscribe(symbol.clone(), interval))
                .map_err(|e| format!("session subscribe {symbol}: {e}"))?;
        }
        Ok(())
    }

    /// 订阅某品种的完整增量簿并返回共享句柄（内部走 session 的
    /// `subscribe_book`：REST 快照 + WS 增量 + 断链自愈）。
    ///
    /// 不支持簿订阅的交易所返回 Err，调用方按"无策略簿视图"降级即可，
    /// 不应阻断启动。
    pub fn subscribe_book(
        &self,
        symbol: &ExchangeSymbol,
    ) -> Result<Arc<tokio::sync::RwLock<axon_book::Book>>, String> {
        let session = self.session.blocking_lock();
        self.runtime
            .block_on(session.market_data().subscribe_book(symbol.clone()))
            .map_err(|e| format!("session subscribe_book {symbol}: {e}"))
    }

    /// 最新报价（读 session 桥接的 WS ticker 缓存；未订阅或尚未收到推送时为 `None`）
    pub fn ticker(&self, symbol: &ExchangeSymbol) -> Option<Ticker> {
        self.session
            .blocking_lock()
            .market_data()
            .ticker_snapshot(symbol)
    }

    /// 历史 K 线（同步包装 `market_data().fetch_ohlcv`；契约 Kline 在此转回内核 Bar）
    pub fn fetch_ohlcv(
        &self,
        symbol: &ExchangeSymbol,
        interval: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, String> {
        let session = self.session.blocking_lock();
        let klines = self
            .runtime
            .block_on(session.market_data().fetch_ohlcv(
                &symbol.0,
                interval,
                limit as u32,
                None,
                None,
            ))
            .map_err(|e| format!("session fetch_ohlcv: {e}"))?;
        Ok(klines.iter().map(kline_to_bar).collect())
    }

    /// 全部持仓快照（崩溃恢复对账用）
    pub fn positions(&self) -> Result<Vec<Position>, String> {
        let session = self.session.blocking_lock();
        self.runtime
            .block_on(session.account().positions())
            .map_err(|e| format!("session positions: {e}"))
    }

    /// 账户信息快照（钱包口径现金对账用；`cash = total_balance - unrealized_pnl`）
    pub fn account_info(&self) -> Result<AccountInfo, String> {
        Ok(self.account_view()?.info)
    }

    /// 账户富集快照（M4 三源合一：余额面 + 逐品种保证金占用明细）
    pub fn account_view(&self) -> Result<AccountView, String> {
        let session = self.session.blocking_lock();
        self.runtime
            .block_on(session.account().account_view())
            .map_err(|e| format!("session account_view: {e}"))
    }

    /// 账户成交明细（成交对账用；对应 `fill_ids` 差异核对）
    pub fn fetch_my_trades(
        &self,
        symbol: &ExchangeSymbol,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UserTrade>, String> {
        let session = self.session.blocking_lock();
        self.runtime
            .block_on(
                session
                    .execution()
                    .my_trades(&symbol.0, since_ms, None, limit),
            )
            .map_err(|e| format!("session my_trades: {e}"))
    }

    /// 未平仓合约量（M5 OI 轮询池的 REST 单点拉取）
    pub fn open_interest(&self, symbol: &ExchangeSymbol) -> Result<OpenInterest, String> {
        let session = self.session.blocking_lock();
        self.runtime
            .block_on(session.derivatives().open_interest(&symbol.0))
            .map_err(|e| format!("session open_interest: {e}"))
    }

    /// 行情消息转入 fan-out 通道（poll_updates 用）
    ///
    /// 通道满 / 接收端已关闭直接丢弃：行情是时效信息，下一根 bar 会再来，
    /// 丢消息远好于阻塞 session 读循环。未接 fan-out 时不处理（独立网关用法）。
    fn forward_market_data(&mut self, message: WsMessage) {
        if let Some(tx) = self.market_data_tx.as_ref() {
            // Full / Closed 都按丢消息处理（Full = 下游没排空，Closed = 下游已撤）。
            let _ = tx.try_send(message);
        }
    }

    /// 对已过截止时刻的待确认 ACK 各发一次 `fetch_order`（持 session 锁期间只发请求，
    /// 拉取结果在锁释放后回填 fetched——无论成败都要改 `pending_acks`）
    fn fetch_overdue_acks(
        &mut self,
    ) -> Vec<(
        ExchangeOrderId,
        Result<axon_exchange::OrderUpdate, ExchangeError>,
    )> {
        let now_ms = (self.clock)();
        let due: Vec<(ExchangeOrderId, ExchangeSymbol)> = self
            .pending_acks
            .iter_mut()
            .filter(|(_, ack)| !ack.fetched && now_ms >= ack.deadline_ms)
            .map(|(cid, ack)| (*cid, ack.symbol.clone()))
            .collect();
        if due.is_empty() {
            return Vec::new();
        }
        let session = self.session.blocking_lock();
        let results: Vec<_> = due
            .into_iter()
            .map(|(cid, symbol)| {
                let result = self.runtime.block_on(
                    session
                        .execution()
                        .fetch_order(OrderRef::by_client(symbol, cid)),
                );
                (cid, result)
            })
            .collect();
        drop(session);
        // 回填 fetched：拿到明确结果（含 -2013 查无此单）才消耗这次强拉机会；
        // 网络类错误不消耗——下一轮 poll 还能重试，不让一次抖动把强拉机会烧掉
        // 后就此静默（悬单标记只能由真实 -2013 产生，否则对账面失真）。
        // ponytail: 重试无退避，交易所持续不可达时每 tick 对每条记录发一次请求；
        // 升级路径 = PendingAck 记 attempt 次数 + 指数退避封顶。
        for (cid, result) in &results {
            let confirmed = match result {
                Ok(_) => true,
                Err(err) => is_order_not_found(err),
            };
            // 记录可能已被 convert_tracked 提前摘除（回报先到），get 不到属正常竞态
            if let (true, Some(ack)) = (confirmed, self.pending_acks.get_mut(cid)) {
                ack.fetched = true;
            }
        }
        results
    }

    /// 交易所回报 → [`VenueUpdate`]（累计转增量），同时完成该 cid 的 ACK 待确认记录
    ///
    /// 通道回报与统一事件口回报共用：任一路径出现该 cid 的状态更新即视为 ACK
    /// 已到达（正常路径零额外请求）。曾被标为悬单的 cid 后来又出现回报（交易所
    /// 迟到的推送）时同步摘掉悬单标记——标记只反映「交易所查无此单」的最新事实。
    fn convert_tracked(&mut self, update: axon_exchange::OrderUpdate) -> Option<VenueUpdate> {
        let cid = update.client_order_id;
        self.pending_acks.remove(&cid);
        self.dangling.remove(&cid.to_string());
        convert(&mut self.last_filled, update)
    }
}

/// 「订单不存在」判定：Binance 查无此单返回 `ApiError(-2013)`；`OrderNotFound`
/// 留给按该变体归错的交易所，两者同义
fn is_order_not_found(err: &ExchangeError) -> bool {
    matches!(
        err,
        ExchangeError::ApiError {
            code: ORDER_NOT_FOUND_CODE,
            ..
        } | ExchangeError::OrderNotFound(_)
    )
}

impl LiveOrderGateway for ExchangeGateway {
    fn place(&mut self, order: &OmsOrder) -> Result<GatewayAck, String> {
        let spec = to_order_spec(order, &self.instrument_ids)?;
        let symbol = spec.symbol.clone();
        let cid = spec.client_order_id;
        let ack = {
            let session = self.session.blocking_lock();
            self.runtime
                .block_on(session.execution().submit_order(spec))
                .map_err(|e| format!("session submit_order: {e}"))
        };
        // 下单请求失败 ≠ 交易所没受理：连接被重置 / 响应超时等 response-loss
        // 场景下订单可能已在交易所落地。失败路径若完全不登记，对应 cid 的 WS
        // 成交回报无人认领，影子账本与交易所漂移只能靠每 bar 纠错单硬拉。
        // 按「命运未知」挂进同一 ACK 收敛闭环：超时强拉 → 查到 → 正常簿记；
        // 查无（-2013）→ 悬单标记交对账。重试用同一 cid 再进本函数，insert
        // 覆盖刷新截止时刻，语义自洽。
        let ack = match ack {
            Ok(ack) => ack,
            Err(err) => {
                tracing::warn!(
                    cid = %cid,
                    error = %err,
                    "place 响应失败（命运未知）：按 ACK 收敛闭环登记，等超时强拉收敛"
                );
                self.pending_acks.insert(
                    cid,
                    PendingAck {
                        symbol,
                        deadline_ms: (self.clock)() + self.ack_timeout_ms,
                        fetched: false,
                    },
                );
                return Err(err);
            }
        };
        // 登记 ACK 待确认记录：截止时刻前收到该 cid 的状态回报即完成；超过仍无
        // 回报由 poll_ack_timeouts 按 cid 强拉一次。
        self.pending_acks.insert(
            ack.client_order_id,
            PendingAck {
                symbol,
                deadline_ms: (self.clock)() + self.ack_timeout_ms,
                fetched: false,
            },
        );
        Ok(GatewayAck {
            // 桥接期 session 拿不到交易所侧 orderId（冻结层把响应吞了），见模块文档。
            venue_order_id: ack.client_order_id.to_string(),
            // REST 已受理，但桥接丢掉了响应里的初始状态，只能按「已确认」记账。
            status: OmsOrderStatus::Acknowledged,
        })
    }

    fn cancel(&mut self, id: &OmsOrderId) -> Result<(), String> {
        // OMS 订单号就是下单时用的 client order id，撤单直接按它反查。
        // locate.symbol 沿 client-id 委托路径的交易所（Binance 桥 / mock）都不
        // 消费它（冻结层内部维护 client→symbol 映射），用空 symbol 占位；将来
        // 接 venue-id 反查型交易所时必须携带真实 symbol（ability 契约）。
        let session = self.session.blocking_lock();
        let report = self
            .runtime
            .block_on(session.execution().cancel_order(OrderRef::by_client(
                ExchangeSymbol::new(String::new()),
                ExchangeOrderId(id.0),
            )))
            .map_err(|e| format!("session cancel_order: {e}"))?;
        if report.ok {
            Ok(())
        } else {
            Err(format!(
                "session cancel_order: {}",
                report.error.unwrap_or_else(|| "unknown error".into())
            ))
        }
    }

    fn poll_updates(&mut self) -> Result<Vec<VenueUpdate>, String> {
        // 先把通道 drain 到本地，再逐条分发：转发行情要再借 self（fan-out 通道），
        // 直接在 drain 循环里调方法会撞上首个 &mut 借用（单 tick 至多 4096 条）。
        let mut messages = Vec::new();
        if let Some(updates) = self.updates.as_mut() {
            while let Ok(message) = updates.try_recv() {
                messages.push(message);
            }
        }
        let mut out = Vec::new();
        for message in messages {
            match message {
                WsMessage::OrderUpdate(update) => {
                    if let Some(venue_update) = self.convert_tracked(update) {
                        out.push(venue_update);
                    }
                }
                // 行情类消息归 KernelPump（fan-out 通道），网关不消费。
                other => self.forward_market_data(other),
            }
        }
        Ok(out)
    }

    fn poll_ack_timeouts(&mut self) -> Vec<VenueUpdate> {
        let mut out = Vec::new();
        for (cid, result) in self.fetch_overdue_acks() {
            match result {
                // 拉到：与通道回报同一套「累计→增量」转换，交给 sink 走既有两段式
                // 落盘 + 簿记；迟到的 WS 回报因累计量未增长而增量为 0，不会重复记账
                Ok(update) => {
                    tracing::warn!(
                        order_id = %cid,
                        status = ?update.status,
                        "exchange gateway: 下单 ACK 超时，已按 REST 查单结果收敛订单状态"
                    );
                    out.extend(self.convert_tracked(update));
                }
                Err(err) if is_order_not_found(&err) => {
                    self.pending_acks.remove(&cid);
                    self.dangling.insert(cid.to_string());
                    tracing::warn!(
                        order_id = %cid,
                        "exchange gateway: 下单 ACK 超时且交易所查无此单（-2013），标记为悬单；不自动重试下单，请人工核对"
                    );
                }
                // 网络等错误：状态未知，既不算成功也不算失败——保留记录（迟到的
                // 回报仍可完成它），fetched 未置位，下一轮 poll 继续重试直到收敛
                Err(err) => tracing::warn!(
                    order_id = %cid,
                    error = %err,
                    "exchange gateway: 下单 ACK 超时且 REST 查单失败，订单状态未知（保留待确认记录，不重试下单）"
                ),
            }
        }
        out
    }

    fn dangling_orders(&self) -> Vec<String> {
        self.dangling.iter().cloned().collect()
    }

    fn ingest_order_update(&mut self, update: axon_exchange::OrderUpdate) -> Option<VenueUpdate> {
        // 统一事件口（`ExchangeEvent::Order`）的回报与 WS 回报共用同一份
        // `last_filled`「累计→增量」转换状态：两条入口交错到达时增量基准
        // 不漂移，簿记路径与 `poll_updates` 产出的 VenueUpdate 完全一致。
        self.convert_tracked(update)
    }

    fn disconnect(&mut self) -> Result<(), String> {
        let mut session = self.session.blocking_lock();
        self.runtime
            .block_on(session.disconnect())
            .map_err(|e| format!("session disconnect: {e}"))
    }
}

/// 交易所回报 → [`VenueUpdate`]，累计成交量转成增量
///
/// `trade_id` 优先透传 adapter 归一后的原生成交编号；回报不带成交号的交易所
/// 用 `订单号:纳秒时间戳:本次增量` 合成：而 `LiveSink` 靠 `trade_id` 去重。
/// 这个三元组在「同一订单 + 同一纳秒 + 同一增量」上唯一 —— 重复投递得到
/// 完全相同的键，会被 sink 丢弃；代价是同一订单在同一纳秒内两笔等量成交会被
/// 误判为重复，方向是**宁可漏记不重复记账**，与 [`crate::live_sink`] 的硬约束
/// 一致。
fn convert(
    last_filled: &mut HashMap<String, Decimal>,
    update: axon_exchange::OrderUpdate,
) -> Option<VenueUpdate> {
    // client_order_id 解析失败时 adapter 会回落成 nil uuid，无法归因到 OMS 订单。
    if update.client_order_id.0.is_nil() {
        tracing::warn!("exchange gateway: 回报缺 client_order_id，丢弃");
        return None;
    }
    let order_id = OmsOrderId(update.client_order_id.0);
    let key = order_id.to_string();
    let previous = last_filled.get(&key).copied().unwrap_or(Decimal::ZERO);
    let delta = update.filled_qty - previous;
    let fill_quantity = if delta > Decimal::ZERO {
        last_filled.insert(key, update.filled_qty);
        delta
    } else {
        Decimal::ZERO
    };
    // types 中立化后 OrderUpdate 不再携带 DateTime<Utc>，直接毫秒→纳秒换算，
    // 快路径免构造 DateTime
    let timestamp = Timestamp {
        nanos: update.timestamp_ms * 1_000_000,
    };
    let trade_id = (fill_quantity > Decimal::ZERO).then(|| {
        // adapter 透出的原生成交号（如 Binance 合约 `binfut:{symbol}:{id}`）优先：
        // 与 REST userTrades 侧同源，成交对账两侧天然得到同一个键。回报不带
        // 成交号的交易所回退到旧合成格式。
        update
            .trade_id
            .clone()
            .unwrap_or_else(|| format!("{order_id}:{}:{fill_quantity}", timestamp.nanos))
    });
    let fill_price = update.avg_price.unwrap_or(Decimal::ZERO);
    if fill_quantity > Decimal::ZERO && fill_price == Decimal::ZERO {
        // 有成交量却缺均价：正常 Binance/OKX 成交回报必带价格，走到这说明
        // adapter 解析出问题（比如字段改名），按 0 记账会污染盈亏，先告警暴露。
        tracing::warn!(
            order_id = %order_id,
            fill_quantity = %fill_quantity,
            "exchange gateway: 成交回报缺 avg_price，fill_price 落 0（需排查 adapter）"
        );
    }
    Some(VenueUpdate {
        order_id,
        status: map_status(update.status),
        fill_quantity,
        // 交易所只给累计均价；单订单内价格差异通常极小，按均价记本次成交。
        fill_price,
        // `n` 已由 adapter 归一成「本笔增量」的手续费，可直接进钱包口径账本。
        fee: update.fee,
        trade_id,
        timestamp,
    })
}

/// OMS 订单 → 能力会话 OrderSpec
///
/// 完整 ID（如 `BTCUSDT.BINANCE` / `BTCUSDT-PERP.BINANCE`）必须经 registry
/// 正向查询交易所 raw symbol；只有旧 `"BTC/USDT"` OMS 调用保留去 `/` 兼容，
/// 未注册的完整 ID 直接拒绝，禁止猜测 venue/class 或改写 `-PERP` 后缀。
fn to_order_spec(
    order: &OmsOrder,
    registry: &axon_kernel::InstrumentRegistry,
) -> Result<OrderSpec, String> {
    let symbol = match registry.raw_symbol(&order.instrument_id) {
        Some(raw) => raw.to_string(),
        None if order.instrument_id.contains('.') => {
            return Err(format!(
                "订单 {} 的 instrument_id {} 未注册，无法取得交易所 raw symbol",
                order.id, order.instrument_id
            ));
        }
        // 旧 Rust OMS 调用只保存 BASE/QUOTE，保留原协议转换；完整 ID 禁止猜测。
        None => order.instrument_id.replace('/', ""),
    };
    if symbol.is_empty() {
        return Err(format!("订单 {} 缺 instrument_id", order.id));
    }
    let side = match order.side {
        OmsSide::Buy => ExchangeSide::Buy,
        OmsSide::Sell => ExchangeSide::Sell,
    };
    let order_type = match order.order_type {
        OmsOrderType::Limit => ExchangeOrderType::Limit,
        OmsOrderType::Market => ExchangeOrderType::Market,
        OmsOrderType::StopLoss => ExchangeOrderType::StopLoss,
        OmsOrderType::StopLimit => ExchangeOrderType::StopLimit,
    };
    // 市价单不能带价格：OMS 记录里的价格只是参考收盘价。
    let price = match order.order_type {
        OmsOrderType::Market => None,
        _ => Some(order.price),
    };
    Ok(OrderSpec {
        // OMS 订单号直接当 client order id：撤单 / 回报归因都靠它。
        client_order_id: ExchangeOrderId(order.id.0),
        symbol: ExchangeSymbol::new(symbol),
        side,
        order_type,
        quantity: order.quantity,
        price,
        // M5 口径延续：只挂不撤（GTC），post-only / reduce-only 未启用
        time_in_force: Some(TimeInForce::Gtc),
        reduce_only: false,
        post_only: false,
        // 触发类参数（stopPrice/callbackRate/workingType）尚未进入 OMS 订单模型，
        // 触发单经 worker 通道下单属于后续任务；此处显式 None 保持契约完整
        stop_price: None,
        callback_rate: None,
        working_type: None,
    })
}

/// 契约 Kline → 内核 Bar（session 域返回 Decimal + 毫秒时间戳，内核要 f64 + Bar）
fn kline_to_bar(kline: &Kline) -> Bar {
    Bar {
        // 契约时间戳已是 i64 毫秒，乘 1e6 提升为纳秒即可
        timestamp: Timestamp {
            nanos: kline.timestamp_ms * 1_000_000,
        },
        open: Price::from_f64(kline.open.to_f64().unwrap_or_default()),
        high: Price::from_f64(kline.high.to_f64().unwrap_or_default()),
        low: Price::from_f64(kline.low.to_f64().unwrap_or_default()),
        close: Price::from_f64(kline.close.to_f64().unwrap_or_default()),
        volume: Quantity::from_f64(kline.volume.to_f64().unwrap_or_default()),
    }
}

/// 交易所订单状态 → OMS 订单状态
fn map_status(status: ExchangeOrderStatus) -> OmsOrderStatus {
    match status {
        // `Pending` / `Sent` 都没进 OMS 的可见状态，按已提交处理。
        ExchangeOrderStatus::Pending | ExchangeOrderStatus::Sent => OmsOrderStatus::Submitted,
        ExchangeOrderStatus::Acknowledged => OmsOrderStatus::Acknowledged,
        ExchangeOrderStatus::PartiallyFilled {
            filled_qty,
            avg_price,
        } => OmsOrderStatus::PartiallyFilled {
            filled_qty,
            avg_price,
        },
        ExchangeOrderStatus::Filled {
            filled_qty,
            avg_price,
        } => OmsOrderStatus::Filled {
            filled_qty,
            avg_price,
        },
        ExchangeOrderStatus::Cancelled { filled_qty } => OmsOrderStatus::Cancelled { filled_qty },
        ExchangeOrderStatus::Rejected { reason } => OmsOrderStatus::Rejected { reason },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;
    use crate::test_support::{FetchOrderReply, mock_session};
    use axon_exchange::types::{ExchangeId, Kline, OrderUpdate as ExchangeOrderUpdate};
    use axon_kernel::{InstrumentMode, InstrumentRegistry};
    use axon_oms::{OrderType as OmsOrderType, Side as OmsOrderSide};

    fn sample_kline() -> WsMessage {
        WsMessage::Kline(Kline {
            symbol: ExchangeSymbol::new("BTCUSDT"),
            interval: "1m".into(),
            open: Decimal::from(100),
            high: Decimal::from(101),
            low: Decimal::from(99),
            close: Decimal::from(100),
            volume: Decimal::from(1),
            // 中立化契约：毫秒 i64 直填，不再构造 DateTime
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            is_closed: true,
        })
    }

    fn sample_fill(order_id: ExchangeOrderId, filled_qty: i64) -> WsMessage {
        WsMessage::OrderUpdate(ExchangeOrderUpdate {
            order_id: "venue-1".into(),
            client_order_id: order_id,
            status: ExchangeOrderStatus::Filled {
                filled_qty: Decimal::from(filled_qty),
                avg_price: Decimal::from(100),
            },
            filled_qty: Decimal::from(filled_qty),
            avg_price: Some(Decimal::from(100)),
            fee: Decimal::ZERO,
            trade_id: Some(format!("binfut:BTCUSDT:{filled_qty}")),
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
        })
    }

    fn oms_order_for_identity(instrument_id: &str) -> OmsOrder {
        OmsOrder::new(
            instrument_id.to_string(),
            OmsOrderSide::Buy,
            OmsOrderType::Limit,
            Decimal::from(1),
            Decimal::from(100),
        )
    }

    #[test]
    fn order_spec_maps_full_spot_id_to_raw_symbol_without_changing_oms_id() {
        let mut registry = InstrumentRegistry::new();
        registry
            .resolve_and_register("BTCUSDT.BINANCE", InstrumentMode::Spot)
            .unwrap();
        let order = oms_order_for_identity("BTCUSDT.BINANCE");

        let spec = to_order_spec(&order, &registry).unwrap();

        assert_eq!(spec.symbol.0, "BTCUSDT");
        assert_eq!(order.instrument_id, "BTCUSDT.BINANCE");
    }

    #[test]
    fn order_spec_maps_full_perp_id_to_raw_symbol_without_changing_oms_id() {
        let mut registry = InstrumentRegistry::new();
        registry
            .resolve_and_register(
                "BTCUSDT-PERP.BINANCE",
                InstrumentMode::Swap {
                    settle: axon_core::types::instrument::SwapSettle::UsdMargin,
                    contract_size: 1.0,
                },
            )
            .unwrap();
        let order = oms_order_for_identity("BTCUSDT-PERP.BINANCE");

        let spec = to_order_spec(&order, &registry).unwrap();

        assert_eq!(spec.symbol.0, "BTCUSDT");
        assert_eq!(order.instrument_id, "BTCUSDT-PERP.BINANCE");
    }

    #[test]
    fn order_spec_rejects_unregistered_full_id() {
        let registry = InstrumentRegistry::new();
        let order = oms_order_for_identity("BTCUSDT-PERP.BINANCE");

        let error = to_order_spec(&order, &registry).unwrap_err();

        assert!(error.contains("未注册"), "{error}");
        assert!(error.contains("BTCUSDT-PERP.BINANCE"), "{error}");
        assert_eq!(order.instrument_id, "BTCUSDT-PERP.BINANCE");
    }

    #[test]
    fn fanout_gives_market_data_to_pump_keeps_fills() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let (tx, mut rx) = mpsc::channel(16);
        let mut gateway = ExchangeGateway::shared(session)
            .unwrap()
            .with_market_data_fanout(tx);

        handle.push_message(sample_kline());
        handle.push_message(sample_fill(ExchangeOrderId::new(), 2));
        handle.push_message(WsMessage::Ping);

        let updates = gateway.poll_updates().unwrap();
        // 回报归网关，行情两条（Kline + Ping）进 fan-out 通道。
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].fill_quantity, Decimal::from(2));
        assert!(matches!(rx.try_recv().unwrap(), WsMessage::Kline(_)));
        assert!(matches!(rx.try_recv().unwrap(), WsMessage::Ping));
    }

    #[test]
    fn without_fanout_market_data_is_dropped() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let mut gateway = ExchangeGateway::shared(session).unwrap();

        handle.push_message(sample_kline());
        handle.push_message(sample_fill(ExchangeOrderId::new(), 1));

        let updates = gateway.poll_updates().unwrap();
        assert_eq!(updates.len(), 1);
        // 再 drain 一轮：行情已被丢弃，不残留。
        assert!(gateway.poll_updates().unwrap().is_empty());
    }

    #[test]
    fn rest_snapshots_read_shared_session() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let gateway = ExchangeGateway::shared(session).unwrap();
        let symbol = ExchangeSymbol::new("BTCUSDT");

        {
            let mut state = handle.state();
            state.positions.push(Position {
                symbol: symbol.clone(),
                side: ExchangeSide::Buy,
                quantity: Decimal::from(3),
                avg_entry_price: Decimal::from(100),
                unrealized_pnl: Decimal::from(5),
                leverage: None,
                mark_price: None,
                liquidation_price: None,
                break_even_price: None,
                initial_margin: None,
            });
            state.account.total_balance = Decimal::from(12_345);
            state.trades.push(UserTrade {
                trade_id: "binfut:BTCUSDT:373270969".into(),
                symbol: "BTCUSDT".into(),
                order_id: "venue-1".into(),
                side: ExchangeSide::Buy,
                price: Decimal::from(100),
                qty: Decimal::from(3),
                quote_qty: Decimal::from(300),
                commission: Decimal::ZERO,
                commission_asset: "USDT".into(),
                realized_pnl: Decimal::ZERO,
                client_order_id: String::new(),
                position_side: None,
                order_type: None,
                time_ms: 0,
            });
        }

        let positions = gateway.positions().unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Decimal::from(3));
        assert_eq!(
            gateway.account_info().unwrap().total_balance,
            Decimal::from(12_345)
        );
        let trades = gateway.fetch_my_trades(&symbol, None, 1000).unwrap();
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].trade_id, "binfut:BTCUSDT:373270969");
    }

    #[test]
    fn restored_last_filled_prevents_double_counting_on_resume() {
        // 恢复场景：journal 重演已把「累计 30」入账（卖单 fill 增量 -30）。
        // restore 预填 last_filled 后，交易所累计 40 的回报增量必须为
        // 40 − 30 = 10，而不是空状态算出的 40（把重演部分重复记账）。
        use axon_oms::Fill as OmsFill;

        let (session, handle) = mock_session(ExchangeId::Binance);
        let mut gateway = ExchangeGateway::shared(session).unwrap();

        let order = OmsOrder::new(
            "BTC-USDT".into(),
            OmsSide::Sell,
            OmsOrderType::Limit,
            Decimal::from(90),
            Decimal::from(100),
        );
        let record = OmsOrderRecord {
            order: order.clone(),
            fills: vec![OmsFill {
                fill_id: "t-1".into(),
                instrument_id: "BTC-USDT".into(),
                instrument: None,
                price: Decimal::from(100),
                quantity: Decimal::from(-30),
                fee: Decimal::ZERO,
                timestamp: chrono::Utc::now(),
            }],
            created_at: chrono::Utc::now(),
            completed_at: None,
        };
        gateway.restore_last_filled(&[record]);

        handle.push_message(sample_fill(ExchangeOrderId(order.id.0), 40));
        let updates = gateway.poll_updates().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates[0].fill_quantity,
            Decimal::from(10),
            "增量应扣除重演已恢复的 30"
        );
    }

    // ── 下单 ACK 超时兜底 ──

    /// 可控毫秒时钟：注入网关的时间源 + 测试侧的推进句柄（不必真等 5 秒）
    fn mock_clock(start_ms: i64) -> (Clock, Arc<AtomicI64>) {
        let now = Arc::new(AtomicI64::new(start_ms));
        let shared = Arc::clone(&now);
        (Arc::new(move || shared.load(Ordering::SeqCst)), now)
    }

    /// 市价买单 5 张，返回 mock 记录的下单 client order id（= OMS 订单号）
    fn place_one(
        gateway: &mut ExchangeGateway,
        handle: &crate::test_support::MockHandle,
    ) -> ExchangeOrderId {
        gateway
            .place(&OmsOrder::new(
                "BTC-USDT".into(),
                OmsSide::Buy,
                OmsOrderType::Market,
                Decimal::from(5),
                Decimal::from(100),
            ))
            .expect("下单应成功");
        handle
            .state()
            .sent_orders
            .last()
            .expect("已下单")
            .client_order_id
    }

    /// REST 查单的状态行：已成交 5 张，不带均价 / 成交号 / 手续费（与 Binance
    /// `GET /fapi/v1/order` 返回同形——均价以订单流为准）
    fn rest_filled_row(cid: ExchangeOrderId) -> ExchangeOrderUpdate {
        ExchangeOrderUpdate {
            order_id: "venue-1".into(),
            client_order_id: cid,
            status: ExchangeOrderStatus::Filled {
                filled_qty: Decimal::from(5),
                avg_price: Decimal::ZERO,
            },
            filled_qty: Decimal::from(5),
            avg_price: None,
            fee: Decimal::ZERO,
            trade_id: None,
            timestamp_ms: 1_006_000,
        }
    }

    /// ACK 迟到 6 秒：截止前不拉单；超时后按 cid 强拉恰好一次并以拉到的状态收敛；
    /// 迟到的 WS 回报不会重复记账；绝不重新下单
    #[test]
    fn ack_timeout_fetches_order_once_and_never_resubmits() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let (clock, now) = mock_clock(1_000_000);
        let mut gateway = ExchangeGateway::shared(session).unwrap().with_clock(clock);
        let cid = place_one(&mut gateway, &handle);
        handle.state().fetch_order_reply = FetchOrderReply::Found(rest_filled_row(cid));

        // 4s：未到截止时刻，不拉单
        now.store(1_004_000, Ordering::SeqCst);
        assert!(gateway.poll_ack_timeouts().is_empty());
        assert_eq!(handle.state().fetch_order_calls.len(), 0);

        // 6s：超时 → 以拉到的终态产出回报（累计量从 0 起，增量即全部成交）
        now.store(1_006_000, Ordering::SeqCst);
        let updates = gateway.poll_ack_timeouts();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].order_id.0, cid.0);
        assert_eq!(
            updates[0].status,
            OmsOrderStatus::Filled {
                filled_qty: Decimal::from(5),
                avg_price: Decimal::ZERO
            }
        );
        assert_eq!(updates[0].fill_quantity, Decimal::from(5));
        let calls = handle.state().fetch_order_calls.clone();
        assert_eq!(calls.len(), 1, "每条待确认记录最多触发一次 fetch_order");
        assert_eq!(
            calls[0].client_order_id,
            Some(cid),
            "必须按 client order id 精确查单"
        );

        // 再过 6s 也不会再拉（记录已了结）
        now.store(1_012_000, Ordering::SeqCst);
        assert!(gateway.poll_ack_timeouts().is_empty());
        assert_eq!(handle.state().fetch_order_calls.len(), 1);

        // 迟到 6 秒的 WS 成交回报：累计量未增长 → 增量 0，不二次记账
        handle.push_message(sample_fill(cid, 5));
        let updates = gateway.poll_updates().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates[0].fill_quantity,
            Decimal::ZERO,
            "REST 已收敛的成交不得被迟到回报重复记账"
        );

        // 铁律：兜底只做状态收敛，绝不重新下单（交易所超时不代表没收到单）
        assert_eq!(
            handle.state().sent_orders.len(),
            1,
            "不得因 ACK 超时重新下单（防双单）"
        );
    }

    /// 时限内（4s）收到状态更新：待确认记录完成，之后即使远超截止也不拉单
    #[test]
    fn ack_within_timeout_completes_without_fetch() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let (clock, now) = mock_clock(1_000_000);
        let mut gateway = ExchangeGateway::shared(session).unwrap().with_clock(clock);
        let cid = place_one(&mut gateway, &handle);

        now.store(1_004_000, Ordering::SeqCst);
        handle.push_message(sample_fill(cid, 5));
        assert_eq!(gateway.poll_updates().unwrap().len(), 1);

        now.store(1_020_000, Ordering::SeqCst);
        assert!(gateway.poll_ack_timeouts().is_empty());
        assert_eq!(
            handle.state().fetch_order_calls.len(),
            0,
            "时限内收到状态更新不得调用 fetch_order（正常路径零额外请求）"
        );
        assert_eq!(handle.state().sent_orders.len(), 1);
    }

    /// 超时且交易所查无此单（-2013）：cid 标为悬单、不臆造回报、不重新下单；
    /// 迟到的回报到达后摘掉悬单标记
    #[test]
    fn ack_timeout_unknown_order_marks_dangling_without_resubmitting() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let (clock, now) = mock_clock(1_000_000);
        let mut gateway = ExchangeGateway::shared(session).unwrap().with_clock(clock);
        let cid = place_one(&mut gateway, &handle);
        // mock 默认应答即「订单不存在」（-2013）

        now.store(1_006_000, Ordering::SeqCst);
        assert!(
            gateway.poll_ack_timeouts().is_empty(),
            "查无此单不产出回报（不臆造成功或失败）"
        );
        assert_eq!(handle.state().fetch_order_calls.len(), 1);
        assert_eq!(
            gateway.dangling_orders(),
            vec![cid.to_string()],
            "查无此单的 cid 应被标为悬单"
        );
        assert_eq!(handle.state().sent_orders.len(), 1, "悬单不得触发重新下单");

        // 记录已了结：后续 tick 不再反复拉单
        now.store(1_030_000, Ordering::SeqCst);
        assert!(gateway.poll_ack_timeouts().is_empty());
        assert_eq!(handle.state().fetch_order_calls.len(), 1);

        // 交易所迟到的回报到达：悬单标记只反映「查无此单」的最新事实，同步摘除
        handle.push_message(sample_fill(cid, 5));
        gateway.poll_updates().unwrap();
        assert!(gateway.dangling_orders().is_empty());
    }

    /// place 响应失败（连接重置 / 响应超时等命运未知场景）：0.28.0 审查 #6——
    /// 失败也必须登记 ACK 待确认记录（订单可能已在交易所落地），超时强拉查到
    /// 成交时正常簿记闭环；失败臂自身绝不重新下单
    #[test]
    fn place_submit_failure_still_registers_pending_ack_for_convergence() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let (clock, now) = mock_clock(1_000_000);
        let mut gateway = ExchangeGateway::shared(session).unwrap().with_clock(clock);

        handle.state().fail_submit = true;
        let order = OmsOrder::new(
            "BTC-USDT".into(),
            OmsSide::Buy,
            OmsOrderType::Limit,
            Decimal::from(5),
            Decimal::from(100),
        );
        assert!(gateway.place(&order).is_err(), "submit 失败应向上报错");

        // 失败路径登记了命运未知的 ACK，等超时强拉收敛
        let cid = ExchangeOrderId(order.id.0);
        let ack = gateway
            .pending_acks
            .get(&cid)
            .expect("place 失败（命运未知）也必须登记 ACK 待确认记录");
        assert!(!ack.fetched);

        // 超过截止时刻强拉：交易所实际已受理并成交 → 正常簿记闭环
        handle.state().fail_submit = false;
        handle.state().fetch_order_reply = FetchOrderReply::Found(rest_filled_row(cid));
        now.store(1_006_000, Ordering::SeqCst);
        let updates = gateway.poll_ack_timeouts();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].fill_quantity, Decimal::from(5));
        assert!(gateway.pending_acks.is_empty(), "查到回报即收敛");
        assert_eq!(
            handle.state().fetch_order_calls.len(),
            1,
            "超时强拉恰好一次"
        );
        assert!(
            handle.state().sent_orders.is_empty(),
            "失败臂自身绝不重新下单"
        );
    }

    /// 超时但查单遇网络错误：状态未知——不标悬单、不产出回报、绝不重新下单；
    /// 强拉机会不被网络抖动烧掉，网络恢复后下一轮即按拉到的状态收敛
    /// （0.28.0 审查 #8：旧语义「错误也消耗唯一机会」会让响应丢失 + 抖动的
    /// 订单永远无法经 REST 收敛，只能等每 bar 纠错单）
    #[test]
    fn ack_timeout_network_error_is_retryable_until_resolved() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let (clock, now) = mock_clock(1_000_000);
        let mut gateway = ExchangeGateway::shared(session).unwrap().with_clock(clock);
        let cid = place_one(&mut gateway, &handle);
        handle.state().fetch_order_reply = FetchOrderReply::NetworkError;

        now.store(1_006_000, Ordering::SeqCst);
        assert!(gateway.poll_ack_timeouts().is_empty());
        assert!(
            gateway.dangling_orders().is_empty(),
            "网络错误不等于查无此单，不得标悬单"
        );
        assert_eq!(handle.state().fetch_order_calls.len(), 1);

        // 网络仍不可达：下一轮继续重试（机会未被消耗）
        now.store(1_007_000, Ordering::SeqCst);
        assert!(gateway.poll_ack_timeouts().is_empty());
        assert_eq!(handle.state().fetch_order_calls.len(), 2);

        // 网络恢复：同一待确认记录按拉到的终态收敛，之后不再拉
        handle.state().fetch_order_reply = FetchOrderReply::Found(rest_filled_row(cid));
        now.store(1_008_000, Ordering::SeqCst);
        let updates = gateway.poll_ack_timeouts();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].fill_quantity, Decimal::from(5));
        now.store(1_030_000, Ordering::SeqCst);
        assert!(gateway.poll_ack_timeouts().is_empty());
        assert_eq!(handle.state().fetch_order_calls.len(), 3);

        assert_eq!(
            handle.state().sent_orders.len(),
            1,
            "网络抖动不得触发重新下单（防双单）"
        );
        // 迟到的回报：累计量未增长 → 增量 0，不重复记账
        handle.push_message(sample_fill(cid, 5));
        assert_eq!(
            gateway.poll_updates().unwrap()[0].fill_quantity,
            Decimal::ZERO
        );
    }
}
