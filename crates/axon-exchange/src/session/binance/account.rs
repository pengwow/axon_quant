//! 账户域：现货/合约余额、持仓、账户信息、资金流水。
//!
//! 旧冻结壳 `adapters/binance.rs` L1748-1790（余额/持仓）、L1921-1949
//! （get_account_info）、L2173-2209（get_income/get_spot_balance）与解析器
//! `parse_binance_account_balances`/`parse_binance_futures_balances`/`parse_binance_income`
//! 归位（Task 0.9 搬运表）。方法体逐行沿用，机械适配：
//! - `config.position_endpoint` 判定改 `endpoints`（品牌端点收口 config.rs）；
//! - `chrono::Utc::now().timestamp_millis()` 改 `crate::types::now_ms()`。

use std::collections::HashMap;

use rust_decimal::Decimal;

use crate::error::ExchangeError;
use crate::session::binance::{BinanceSession, require_futures};
use crate::types::{AccountBalance, IncomeRecord, Position, PositionMode};

impl BinanceSession {
    /// 现货账户余额（/api/v3/account）
    pub(crate) async fn get_balance(
        &self,
    ) -> Result<HashMap<String, AccountBalance>, ExchangeError> {
        let resp = self.rest_get("/api/v3/account", "").await?;
        Ok(parse_binance_account_balances(&resp))
    }

    /// 合约账户余额：/fapi/v2/balance（V2 资产数组，数字为字符串）。
    ///
    /// 注意不能用 get_balance 顶替——它走 /api/v3/account（现货端点），
    /// 合约 base URL 服务不了该路径。locked = balance - availableBalance。
    pub(crate) async fn get_futures_balance(
        &self,
    ) -> Result<HashMap<String, AccountBalance>, ExchangeError> {
        require_futures(self.is_futures(), "get_futures_balance")?;
        let body = self.fapi_get("/fapi/v2/balance", "").await?;
        Ok(parse_binance_futures_balances(&body))
    }

    pub(crate) async fn get_positions(&self) -> Result<Vec<Position>, ExchangeError> {
        // 现货账户无 position 端点：非合约域直接返回空
        if !self.endpoints.futures_rest {
            tracing::debug!(
                "Binance spot config has no position endpoint, returning empty positions"
            );
            return Ok(Vec::new());
        }
        // 查询合约持仓端点；解析失败时记录 warn 并返回空 Vec（不 panic）
        let resp = match self.rest_get(&self.endpoints.positions_path, "").await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    "Binance get_positions: {} query failed: {}",
                    self.endpoints.positions_path,
                    e
                );
                return Ok(Vec::new());
            }
        };
        // Binance 合约返回数组，OKX 包装在 `data` 中；尝试两种格式
        let arr: Vec<serde_json::Value> = if let Some(arr) = resp.as_array() {
            arr.clone()
        } else if let Some(arr) = resp.get("data").and_then(|d| d.as_array()) {
            arr.clone()
        } else {
            Vec::new()
        };
        Ok(crate::adapters::parse_positions_from_json(&arr))
    }

    pub(crate) async fn get_account_info(
        &self,
    ) -> Result<crate::types::AccountInfo, ExchangeError> {
        let json = self.fapi_get("/fapi/v2/account", "").await?;
        let parse_dec = |k: &str| -> Decimal {
            json[k]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or_default()
        };
        // positionMode 是 hedge / one-way 字符串
        let position_mode = match json["positionMode"].as_str() {
            Some("hedge") => PositionMode::Hedge,
            _ => PositionMode::Net,
        };
        Ok(crate::types::AccountInfo {
            // 契约：AccountInfo.total_balance 是"含未实现盈亏的总余额"（见 types.rs
            // 字段注释，OKX 侧用 totalEq 兑现同一语义），因此这里必须映射
            // totalMarginBalance(= wallet + upnl)。曾经误映射 totalWalletBalance，
            // 导致对账链 fetch_venue_snapshot 的 cash = total - upnl 多减出一份
            // 未实现盈亏，崩溃恢复的现金对账只要有持仓浮亏/浮盈必炸（cash_break）。
            total_balance: parse_dec("totalMarginBalance"),
            available_balance: parse_dec("availableBalance"),
            unrealized_pnl: parse_dec("totalUnrealizedProfit"),
            margin_used: parse_dec("totalInitialMargin"),
            initial_margin: parse_dec("totalInitialMargin"),
            maintenance_margin: parse_dec("totalMaintMargin"),
            position_mode,
            as_of_ms: crate::types::now_ms(),
        })
    }

    /// 现货账户余额（显式打到现货基址；合约配置下用于跨域查现货资产）
    pub(crate) async fn get_spot_balance(
        &self,
    ) -> Result<HashMap<String, AccountBalance>, ExchangeError> {
        let base = self.endpoints.spot_base_url.clone();
        let body = self
            .signed_request(reqwest::Method::GET, &base, "/api/v3/account", "")
            .await?;
        Ok(parse_binance_account_balances(&body))
    }

    /// 资金流水（合约 /fapi/v1/income；四域契约无对应能力位——py 面对账专用，
    /// 能力缺口待 M2/M3 归位四域）
    ///
    /// 消费者：py 绑定（python/binance.rs）与 E2E 冒烟（testnet_smoke），
    /// 会话公开扩面（四域契约之外的对账通道）。
    pub async fn get_income(
        &self,
        symbol: Option<&str>,
        income_type: Option<&str>,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<IncomeRecord>, ExchangeError> {
        require_futures(self.is_futures(), "get_income")?;
        let mut kv: Vec<String> = Vec::new();
        if let Some(s) = symbol {
            kv.push(format!("symbol={s}"));
        }
        if let Some(t) = income_type {
            kv.push(format!("incomeType={t}"));
        }
        if let Some(v) = start_ms {
            kv.push(format!("startTime={v}"));
        }
        if let Some(v) = end_ms {
            kv.push(format!("endTime={v}"));
        }
        kv.push(format!("limit={}", limit.min(1000)));
        let body = self.fapi_get("/fapi/v1/income", &kv.join("&")).await?;
        Ok(body
            .as_array()
            .map(|rows| rows.iter().map(parse_binance_income).collect())
            .unwrap_or_default())
    }
}

/// 解析 /api/v3/account 的 balances 数组（get_balance 与 get_spot_balance 共用）
pub(crate) fn parse_binance_account_balances(
    body: &serde_json::Value,
) -> HashMap<String, AccountBalance> {
    body["balances"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|b| {
                    let asset = b["asset"].as_str()?;
                    let free = b["free"].as_str()?.parse().ok()?;
                    let locked = b["locked"].as_str()?.parse().ok()?;
                    Some((
                        asset.to_string(),
                        AccountBalance {
                            currency: asset.to_string(),
                            available: free,
                            locked,
                        },
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 解析 /fapi/v2/balance 的资产数组（get_futures_balance 专用）
///
/// 币安合约余额报文数字为字符串；available=availableBalance（可用保证金），
/// locked=balance - availableBalance（占用部分，Decimal 精确相减不用浮点）。
/// availableBalance 理论可为负（未实现亏损吃穿保证金），locked 保底为 0。
pub(crate) fn parse_binance_futures_balances(
    body: &serde_json::Value,
) -> HashMap<String, AccountBalance> {
    body.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|b| {
                    let asset = b["asset"].as_str()?;
                    let total: Decimal = b["balance"].as_str()?.parse().ok()?;
                    let available: Decimal = b["availableBalance"].as_str()?.parse().ok()?;
                    let locked = (total - available).max(Decimal::ZERO);
                    Some((
                        asset.to_string(),
                        AccountBalance {
                            currency: asset.to_string(),
                            available,
                            locked,
                        },
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 单条 /fapi/v1/income 记录 → IncomeRecord
///
/// 仅被 py 专属的 get_income 调用，纯 Rust 构建下无调用方。
#[cfg_attr(not(feature = "python"), allow(dead_code))]
pub(crate) fn parse_binance_income(row: &serde_json::Value) -> IncomeRecord {
    IncomeRecord {
        symbol: row["symbol"].as_str().map(|s| s.to_string()),
        income_type: row["incomeType"].as_str().unwrap_or_default().to_string(),
        income: crate::session::binance::decimal_field(row, "income"),
        asset: row["asset"].as_str().unwrap_or_default().to_string(),
        time_ms: row["time"].as_i64().unwrap_or_default(),
        tran_id: row["tranId"]
            .as_i64()
            .map(|v| v.to_string())
            .unwrap_or_default(),
    }
}
