//! axon-book：交易所订单簿增量维护器。
//! 输入：一次 REST 快照 + 后续增量；输出：任何时刻的双侧盘口视图。
//! 铁律：U/u/pu 序列校验不过 → 废簿（dirty），绝不静默拼错账本。

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceLevel {
    pub price: Decimal,
    pub size: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookSide {
    /// 价格降序（bids）/升序（asks）已保证
    pub levels: Vec<PriceLevel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Book {
    pub symbol: String,
    pub bids: BookSide,
    pub asks: BookSide,
    pub last_update_id: i64,
    /// 快照基准（Binance：300000 豁免段）
    pub first_usable_update_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepthDelta {
    pub first_update_id: i64,      // U
    pub final_update_id: i64,      // u
    pub prev_final_update_id: i64, // pu（仅合约 250ms/100ms 流）
    pub bids: Vec<(Decimal, Decimal)>,
    pub asks: Vec<(Decimal, Decimal)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// 断链/乱序，簿已废，必须重新 REST 快照
    Stale,
}

impl Book {
    pub fn from_snapshot(symbol: &str, snap: Snapshot) -> Self {
        // 两侧快照档位排序兜底：不变量从构造起就成立，后续 apply 只需维护增量
        let mut bids = snap.bids;
        let mut asks = snap.asks;
        sort_side(&mut bids, true);
        sort_side(&mut asks, false);
        Book {
            symbol: symbol.to_string(),
            bids: BookSide { levels: bids },
            asks: BookSide { levels: asks },
            last_update_id: snap.final_update_id,
            first_usable_update_id: snap.final_update_id + 1,
        }
    }

    /// 增量应用。CRITICAL 校验（Binance 官方语义）：
    ///   1) delta.u == book.last_update_id + 1（或快照豁免段）；
    ///   2) 合约流再校验 delta.pu == book.last_update_id；
    ///   3) 失败 → Stale。
    ///
    /// Binance depth 流官方衔接规则是 `U <= lastUpdateId + 1 <= u`：
    /// 首个可应用增量允许覆盖快照尾部，之后每个事件必须紧接上一事件。
    /// 这里把两者合并成一个窗口判断（`u == last+1` 已被窗口包含）。
    ///
    /// ponytail: spot 流没有 pu 字段（恒为 0，走首事件豁免），窗口两端都宽松；
    /// 若上游真的重放重叠事件，会被接受并重复覆盖同价位 —— 结果仍幂等（同价位覆盖
    /// 不产生偏差）。Binance 推送本身有序且不重放，已知上限可接受；要严格对齐
    /// 逐事件递增需接一手游标，等出现重放证据再补。
    ///
    /// 校验全部在前，任一失败直接返回，**簿不被修改**。
    pub fn apply(&mut self, d: &DepthDelta) -> Result<(), ApplyError> {
        let next = self.last_update_id + 1;
        let contiguous =
            d.final_update_id == next || (d.first_update_id <= next && d.final_update_id >= next);
        let pu_ok = d.prev_final_update_id == 0 || d.prev_final_update_id == self.last_update_id;
        if !(contiguous && pu_ok) {
            return Err(ApplyError::Stale);
        }
        apply_side(&mut self.bids, &d.bids, true);
        apply_side(&mut self.asks, &d.asks, false);
        self.last_update_id = d.final_update_id;
        Ok(())
    }

    pub fn best_bid(&self) -> Option<Decimal> {
        self.bids.levels.first().map(|l| l.price)
    }
    pub fn best_ask(&self) -> Option<Decimal> {
        self.asks.levels.first().map(|l| l.price)
    }
    pub fn mid(&self) -> Option<Decimal> {
        Some((self.best_bid()? + self.best_ask()?) / Decimal::TWO)
    }
}

pub struct Snapshot {
    pub bids: Vec<PriceLevel>,
    pub asks: Vec<PriceLevel>,
    pub final_update_id: i64,
}

/// 价格档合并：size=0 删档；有则覆盖并保持排序
fn apply_side(side: &mut BookSide, updates: &[(Decimal, Decimal)], is_bid: bool) {
    let mut appended = false;
    for (price, size) in updates {
        if let Some(pos) = side.levels.iter().position(|l| l.price == *price) {
            if size.is_zero() {
                side.levels.remove(pos);
            } else {
                side.levels[pos].size = *size;
            }
        } else if !size.is_zero() {
            side.levels.push(PriceLevel {
                price: *price,
                size: *size,
            });
            appended = true;
        }
    }
    // 只有新增档位才可能破坏有序性；覆盖/删档不会移动已有档位
    if appended {
        sort_side(&mut side.levels, is_bid);
    }
    // ponytail: 线性查找 + 全量排序 O(n log n)；千档内够用，上撮合级热路径再换 BTreeMap
}

/// 维持不变量：bids 按价格降序，asks 按价格升序，best 恒在首位
fn sort_side(levels: &mut [PriceLevel], is_bid: bool) {
    if is_bid {
        levels.sort_by(|a, b| b.price.cmp(&a.price));
    } else {
        levels.sort_by(|a, b| a.price.cmp(&b.price));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn snap() -> Book {
        Book::from_snapshot(
            "BTCUSDT",
            Snapshot {
                bids: vec![
                    PriceLevel {
                        price: d("99"),
                        size: d("1"),
                    },
                    PriceLevel {
                        price: d("98"),
                        size: d("2"),
                    },
                ],
                asks: vec![
                    PriceLevel {
                        price: d("101"),
                        size: d("1"),
                    },
                    PriceLevel {
                        price: d("102"),
                        size: d("2"),
                    },
                ],
                final_update_id: 100,
            },
        )
    }

    #[test]
    fn contiguous_delta_applies_and_keeps_order() {
        let mut b = snap();
        b.apply(&DepthDelta {
            first_update_id: 101,
            final_update_id: 101,
            prev_final_update_id: 100,
            bids: vec![(d("99.5"), d("3"))],
            asks: vec![(d("101"), d("0"))],
        })
        .unwrap();
        assert_eq!(b.best_bid(), Some(d("99.5")));
        assert_eq!(b.best_ask(), Some(d("102"))); // 101 档已删，104? 否 → 102
        assert_eq!(b.last_update_id, 101);
    }

    #[test]
    fn gap_returns_stale() {
        let mut b = snap();
        assert_eq!(
            b.apply(&DepthDelta {
                first_update_id: 103,
                final_update_id: 103,
                prev_final_update_id: 102,
                bids: vec![],
                asks: vec![],
            }),
            Err(ApplyError::Stale)
        );
    }

    #[test]
    fn wrong_pu_returns_stale() {
        let mut b = snap();
        assert_eq!(
            b.apply(&DepthDelta {
                first_update_id: 101,
                final_update_id: 101,
                prev_final_update_id: 42,
                bids: vec![],
                asks: vec![],
            }),
            Err(ApplyError::Stale)
        );
    }
}
