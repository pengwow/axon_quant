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

use std::collections::HashMap;
use std::sync::Arc;

use axon_core::{Bar, Price, Quantity, Timestamp};
use axon_exchange::ability::execution::SubmitAck;
use axon_exchange::ability::session::ExchangeSession;
use axon_exchange::ability::types::{OrderRef, OrderSpec};
use axon_exchange::types::{
    AccountInfo, Kline, OrderId as ExchangeOrderId, OrderStatus as ExchangeOrderStatus,
    OrderType as ExchangeOrderType, Position, Side as ExchangeSide, Symbol as ExchangeSymbol,
    Ticker, TimeInForce, UserTrade, WsMessage,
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
        }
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
}

impl LiveOrderGateway for ExchangeGateway {
    fn place(&mut self, order: &OmsOrder) -> Result<GatewayAck, String> {
        let spec = to_order_spec(order)?;
        let session = self.session.blocking_lock();
        let ack: SubmitAck = self
            .runtime
            .block_on(session.execution().submit_order(spec))
            .map_err(|e| format!("session submit_order: {e}"))?;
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
                    if let Some(venue_update) = convert(&mut self.last_filled, update) {
                        out.push(venue_update);
                    }
                }
                // 行情类消息归 KernelPump（fan-out 通道），网关不消费。
                other => self.forward_market_data(other),
            }
        }
        Ok(out)
    }

    fn ingest_order_update(&mut self, update: axon_exchange::OrderUpdate) -> Option<VenueUpdate> {
        // 统一事件口（`ExchangeEvent::Order`）的回报与 WS 回报共用同一份
        // `last_filled`「累计→增量」转换状态：两条入口交错到达时增量基准
        // 不漂移，簿记路径与 `poll_updates` 产出的 VenueUpdate 完全一致。
        convert(&mut self.last_filled, update)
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
/// 现货口径：`instrument_id` 是 `"BTC/USDT"`，去掉 `/` 得到 Binance 的
/// `"BTCUSDT"`；合约 / OKX 的 symbol 口径不同，等接第二个交易所时再抽象。
fn to_order_spec(order: &OmsOrder) -> Result<OrderSpec, String> {
    let symbol = order.instrument_id.replace('/', "");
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
    use super::*;
    use crate::test_support::mock_session;
    use axon_exchange::types::{ExchangeId, Kline, OrderUpdate as ExchangeOrderUpdate};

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
}
