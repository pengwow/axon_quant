//! 衍生品域：杠杆/保证金模式/持仓模式 + 资金费率 / 持仓量 / 多空比。
//!
//! 旧冻结壳 `adapters/binance.rs` L1815-1997（trait impl 杠杆与衍生数据方法体）
//! 归位（Task 0.9 搬运表）。方法体逐行沿用；`as_of_ms`/`timestamp_ms` 的
//! `chrono::Utc::now().timestamp_millis()` 机械改 `crate::types::now_ms()`。

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

use crate::error::ExchangeError;
use crate::session::binance::BinanceSession;
use crate::types::{FundingRate, LeverageBracket, LongShortRatio, MarginType, OpenInterest};

impl BinanceSession {
    pub(crate) async fn set_leverage(
        &self,
        symbol: &str,
        leverage: u8,
    ) -> Result<(), ExchangeError> {
        // 校验范围(避免发送到非法值)
        if !(1..=125).contains(&leverage) {
            return Err(ExchangeError::OrderRejected {
                reason: format!("leverage {leverage} out of range 1..=125"),
            });
        }
        self.fapi_post(
            "/fapi/v1/leverage",
            &format!("symbol={symbol}&leverage={leverage}"),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn set_margin_type(
        &self,
        symbol: &str,
        margin_type: MarginType,
    ) -> Result<(), ExchangeError> {
        let mt = match margin_type {
            MarginType::Isolated => "ISOLATED",
            MarginType::Cross => "CROSSED",
        };
        self.fapi_post(
            "/fapi/v1/marginType",
            &format!("symbol={symbol}&marginType={mt}"),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn get_leverage_brackets(
        &self,
        symbol: &str,
    ) -> Result<Vec<LeverageBracket>, ExchangeError> {
        let json = self
            .fapi_get("/fapi/v1/leverageBracket", &format!("symbol={symbol}"))
            .await?;
        let arr = json
            .as_array()
            .ok_or_else(|| ExchangeError::ParseError("leverageBracket: expected array".into()))?;
        let mut out = Vec::new();
        for entry in arr {
            // 仅取第一档的 maxNotional / 维持保证金,简化模型
            if let Some(brackets) = entry["brackets"].as_array() {
                for b in brackets {
                    out.push(LeverageBracket {
                        bracket: b["bracket"].as_u64().unwrap_or(0) as u32,
                        min_leverage: 1,
                        max_leverage: b["initialLeverage"].as_u64().unwrap_or(1) as u8,
                        max_notional: b["notionalCap"]
                            .as_str()
                            .and_then(|s| s.parse().ok())
                            .unwrap_or_default(),
                        maint_margin_ratio: b["maintMarginRatio"]
                            .as_str()
                            .and_then(|s| s.parse().ok())
                            .unwrap_or_default(),
                    });
                }
            }
        }
        Ok(out)
    }

    pub(crate) async fn set_position_mode(&self, hedge_mode: bool) -> Result<(), ExchangeError> {
        let dual = if hedge_mode { "true" } else { "false" };
        self.fapi_post(
            "/fapi/v1/positionSide/dual",
            &format!("dualSidePosition={dual}"),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn get_funding_rate(
        &self,
        symbol: &str,
    ) -> Result<FundingRate, ExchangeError> {
        // /fapi/v1/fundingRate 是公开端点(无签名),最近 1 条记录
        let json = self
            .fapi_get_public("/fapi/v1/fundingRate", &format!("symbol={symbol}"))
            .await?;
        let entry = json
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| ExchangeError::ParseError("fundingRate: empty response".into()))?;
        let funding_time: i64 = entry["fundingTime"].as_i64().unwrap_or(0);
        Ok(FundingRate {
            symbol: symbol.to_string(),
            rate: entry["fundingRate"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or_default(),
            // 下次结算 = 当前 + 8h(Binance 默认 8h 结算周期)
            next_funding_ms: if funding_time > 0 {
                funding_time + 8 * 3600 * 1000
            } else {
                0
            },
            mark_price: entry["markPrice"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or_default(),
            index_price: Decimal::ZERO, // /fapi/v1/fundingRate 端点不返回 indexPx
        })
    }

    pub(crate) async fn get_open_interest(
        &self,
        symbol: &str,
    ) -> Result<OpenInterest, ExchangeError> {
        // /fapi/v1/openInterest 是公开端点
        let json = self
            .fapi_get_public("/fapi/v1/openInterest", &format!("symbol={symbol}"))
            .await?;
        // 实测返回形如 "519233853.0972"（带小数）：直接 parse u64 必失败得到 0，
        // 先按 Decimal 解析再截断取整
        let contracts = json["openInterest"]
            .as_str()
            .and_then(|s| s.parse::<Decimal>().ok())
            .map(|d| d.trunc().to_u64().unwrap_or(0))
            .unwrap_or(0);
        Ok(OpenInterest {
            symbol: symbol.to_string(),
            contracts,
            notional: Decimal::ZERO, // 该端点不直接给美元名义
            timestamp_ms: crate::types::now_ms(),
        })
    }

    pub(crate) async fn get_long_short_ratio(
        &self,
        symbol: &str,
    ) -> Result<LongShortRatio, ExchangeError> {
        // 走 fapi 域(datadry 不在 fapi) - 用 base url
        let url = format!(
            "{}/futures/data/globalLongShortAccountRatio?symbol={symbol}&period=5m",
            self.fapi_base_url()
        );
        let resp = self.client.get(&url).send().await?;
        let json: serde_json::Value = resp.json().await?;
        let entry = json
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| ExchangeError::ParseError("longShortRatio: empty response".into()))?;
        let long_ratio: f64 = entry["longAccount"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.5);
        let short_ratio: f64 = entry["shortAccount"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.5);
        Ok(LongShortRatio {
            symbol: symbol.to_string(),
            long_ratio,
            short_ratio,
            long_short_ratio: entry["longShortRatio"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(1.0),
            timestamp_ms: entry["timestamp"].as_i64().unwrap_or(0),
        })
    }
}
