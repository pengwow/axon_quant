//! Binance 会话装配（过桥形态）。
//!
//! 结构性定格（参见 exchange-integration plan Task 0.3 修订框）：本会话持冻结层
//! `BinanceAdapter`（adapters/binance.rs 零 diff），四域能力 trait 在 `domain/` 下
//! 以一行委托落地；`inner` 过桥锁是会话唯一的额外锁，Task 0.9 拆桥归位后删除。
//! 品牌词允许范围：本目录（session/binance/）与 adapters/binance.rs。

pub(crate) mod config;
mod domain;

use crate::ability::account::AccountQuery;
use crate::ability::derivatives::DerivativesData;
use crate::ability::execution::Execution;
use crate::ability::session::{CapabilitySet, ExchangeSession};
use crate::ability::stream::MarketDataStream;
use crate::ability::types::{ExchangeEvent, Result};
use crate::adapters::binance::BinanceAdapter;
use crate::traits::ExchangeAdapter;
use crate::types::{ExchangeConfig, ExchangeId};
use async_trait::async_trait;
use tokio::sync::mpsc::{Receiver, Sender};

/// Binance 会话（USDⓈ-M 合约 / 现货由 config 路由决定）。
pub struct BinanceSession {
    config: ExchangeConfig,
    /// 过桥锁：Task 0.9 之前一切域操作经此委托冻结层；除本锁外会话不新增任何锁。
    inner: tokio::sync::Mutex<BinanceAdapter>,
    /// 统一事件流生产端（用户事件流桥接在 Task 0.5 接线，此前空转）。
    event_tx: Sender<ExchangeEvent>,
    /// take_event_rx 的单次配发（Mutex<Option<_>> 支撑 &self 签名）。
    event_rx: tokio::sync::Mutex<Option<Receiver<ExchangeEvent>>>,
}

impl BinanceSession {
    pub async fn new(config: ExchangeConfig) -> Result<Self> {
        // 冻结层构造为同步、无网络副作用（http client + 内存映射）；事件通道容量
        // 与 plan 骨架一致（256）。
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(256);
        let adapter = BinanceAdapter::new(config.clone());
        Ok(Self {
            config,
            inner: tokio::sync::Mutex::new(adapter),
            event_tx,
            event_rx: tokio::sync::Mutex::new(Some(event_rx)),
        })
    }

    /// python 装配期专用：把 K 线订阅粒度钉进冻结层 adapter（语义等同
    /// `BinanceAdapter::with_kline_interval`）。
    ///
    /// 消费式 builder 是 `mut self -> Self`，无法在 tokio Mutex 锁内对 `&mut`
    /// 直接调用，故先换出 adapter 走原 builder 再换回：构造期一次性调用、
    /// 无并发窗口，占位重建的活在函数栈内不会外泄。
    pub async fn with_kline_interval(self, interval: &str) -> Result<Self> {
        let mut guard = self.inner.lock().await;
        let adapter = std::mem::replace(&mut *guard, BinanceAdapter::new(self.config.clone()));
        *guard = adapter.with_kline_interval(interval);
        drop(guard);
        Ok(self)
    }
}

#[async_trait]
impl ExchangeSession for BinanceSession {
    fn exchange(&self) -> ExchangeId {
        self.config.exchange_id
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::binance_stage1()
    }

    fn take_event_rx(&self) -> Option<Receiver<ExchangeEvent>> {
        // ponytail: mpsc 单订阅者；需要多订阅者时换 broadcast（升级路径：QuantCell
        // 前端直接订阅）。装配期 take 一次，try_lock 争用仅出现在与装配动作并发时。
        self.event_rx.try_lock().ok()?.take()
    }

    fn event_sink(&self) -> Sender<ExchangeEvent> {
        self.event_tx.clone()
    }

    async fn connect(&mut self) -> Result<()> {
        // 过桥：连接编排完整沿用冻结层（行情 WSS 先就行绪等待，用户流随后）。
        self.inner.lock().await.connect().await
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.inner.lock().await.disconnect().await
    }

    fn market_data(&self) -> &dyn MarketDataStream {
        self
    }

    fn execution(&self) -> &dyn Execution {
        self
    }

    fn account(&self) -> &dyn AccountQuery {
        self
    }

    fn derivatives(&self) -> &dyn DerivativesData {
        self
    }
}

/// Provider 注册项：ability::provider 的 "binance" match arm 指向此处。
pub struct BinanceProvider;

#[async_trait::async_trait]
impl crate::ability::provider::AdapterProvider for BinanceProvider {
    fn name(&self) -> &'static str {
        "binance"
    }

    async fn create_session(&self, config: ExchangeConfig) -> Result<Box<dyn ExchangeSession>> {
        Ok(Box::new(BinanceSession::new(config).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{RateLimitConfig, ReconnectConfig};
    use std::time::Duration;

    /// 无网络副作用的装配参数（与 crate 根测试的 base_config 同口径）。
    pub(super) fn base_config() -> ExchangeConfig {
        ExchangeConfig {
            exchange_id: ExchangeId::Binance,
            api_key: "k".into(),
            api_secret: "s".into(),
            passphrase: None,
            testnet: true,
            rest_base_url: "https://testnet.binancefuture.com".into(),
            ws_url: "wss://example.com/ws".into(),
            rate_limit: RateLimitConfig {
                requests_per_second: 10,
                orders_per_minute: 60,
                ws_messages_per_second: 50,
            },
            reconnect: ReconnectConfig {
                max_retries: 1,
                initial_backoff: Duration::from_millis(100),
                max_backoff: Duration::from_secs(1),
                backoff_multiplier: 2.0,
                circuit_breaker_threshold: 1,
                circuit_breaker_reset: Duration::from_secs(1),
            },
            proxy: None,
            position_endpoint: "/fapi/v2/positionRisk".into(),
            fapi_base_url: None,
            spot_base_url: None,
        }
    }

    #[tokio::test]
    async fn capabilities_disclose_stage1_contract() {
        let session = BinanceSession::new(base_config()).await.unwrap();
        let caps = session.capabilities();
        assert_eq!(caps, CapabilitySet::binance_stage1());
        // stage1 披露：用户事件 + 推导数据
        assert!(caps.user_events);
        assert!(caps.derivatives_data);
        // M2~M5 未置位（里程碑演进时此处逐个翻转）
        assert!(!caps.amend);
        assert!(!caps.cancel_batch);
        assert!(!caps.cancel_all);
        assert!(!caps.fetch_order);
        assert!(!caps.order_book);
        assert!(!caps.mark_price_stream);
        assert!(!caps.account_view);
        // exchange 在 ExchangeSession / AccountQuery 双 trait 同名，显式消歧。
        assert_eq!(
            <BinanceSession as ExchangeSession>::exchange(&session),
            ExchangeId::Binance
        );
    }

    #[tokio::test]
    async fn event_rx_single_dispatch() {
        let session = BinanceSession::new(base_config()).await.unwrap();
        assert!(session.take_event_rx().is_some());
        assert!(session.take_event_rx().is_none());
    }

    #[tokio::test]
    async fn event_sink_clones_a_live_sender() {
        let session = BinanceSession::new(base_config()).await.unwrap();
        let sink = session.event_sink();
        // rx 被 take 前通道未满员，send 应成功（空转链路的活性验证）
        assert!(
            sink.try_send(ExchangeEvent::SessionRebuilt { timestamp_ms: 0 })
                .is_ok()
        );
    }
}
