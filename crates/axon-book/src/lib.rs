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

    /// 增量应用。CRITICAL 校验（Binance 官方衔接规则 + 合约流实测补强）：
    ///
    /// 现货流（无 pu 字段，哨兵 0）——U/u 链是唯一判据：
    ///   - 首事件：`U <= N+1 <= u`（官方步骤 5）
    ///   - 稳态：`u == last+1`（宽容允许事件横跨游标）
    ///
    /// 合约流（pu > 0）——**pu 链是唯一权威**：官方仅要求「新事件的 pu 等于
    /// 上一事件的 u」；`depth@100ms` 聚合会空占事务 id，事件 U 可比 pu 大数百
    /// （2026-12 testnet 实测单事件 U 较 pu 跳 487，且 pu == last 的合法续链
    /// 被旧 U 链判据误杀 → 永久 Stale 重建循环）。
    ///   - 首事件：`pu <= N` 且 `u > N`（事件前驱落在快照内且覆盖快照点之后；
    ///     横跨快照点的改动按绝对量语义重放安全）
    ///   - 稳态：`pu == last` 且 `u > last`（后者防迟到重放倒退游标）
    ///
    /// 校验全部在前，任一失败直接返回 Err（Stale，废簿重建），**簿不被修改**。
    pub fn apply(&mut self, d: &DepthDelta) -> Result<(), ApplyError> {
        let next = self.last_update_id + 1;
        // 仅快照后第一条事件为真（first_usable_update_id 恒为 N+1）
        let first_after_snapshot = self.last_update_id == self.first_usable_update_id - 1;
        let futures = d.prev_final_update_id > 0;
        let ok = if first_after_snapshot {
            if futures {
                d.prev_final_update_id <= self.last_update_id
                    && d.final_update_id > self.last_update_id
            } else {
                d.first_update_id <= next && d.final_update_id >= next
            }
        } else if futures {
            d.prev_final_update_id == self.last_update_id && d.final_update_id > self.last_update_id
        } else {
            d.final_update_id == next || (d.first_update_id <= next && d.final_update_id >= next)
        };
        if !ok {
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
    use std::cmp::Reverse;
    if is_bid {
        levels.sort_by_key(|l| Reverse(l.price));
    } else {
        levels.sort_by_key(|l| l.price);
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
        // 先建立正常链（last → 101），链条中断（pu 指向 42）必须判废
        b.apply(&DepthDelta {
            first_update_id: 101,
            final_update_id: 101,
            prev_final_update_id: 100,
            bids: vec![],
            asks: vec![],
        })
        .unwrap();
        assert_eq!(
            b.apply(&DepthDelta {
                first_update_id: 102,
                final_update_id: 102,
                prev_final_update_id: 42,
                bids: vec![],
                asks: vec![],
            }),
            Err(ApplyError::Stale)
        );
    }

    /// 快照落在增量流中间：首事件 U=99 / u=105 / pu=98（pu < N=100）必须接受，
    /// 否则真实行情下每次快照都会永久 Stale 重建循环。
    #[test]
    fn first_event_bridging_pu_below_snapshot_is_accepted() {
        let mut b = snap();
        b.apply(&DepthDelta {
            first_update_id: 99,
            final_update_id: 105,
            prev_final_update_id: 98,
            bids: vec![(d("100.5"), d("4"))],
            asks: vec![],
        })
        .unwrap();
        assert_eq!(b.last_update_id, 105);
        assert_eq!(b.best_bid(), Some(d("100.5")));
        assert_eq!(b.best_ask(), Some(d("101")));
        // 首事件之后恢复严格递推：U=106 承接 u=105 才可继续
        b.apply(&DepthDelta {
            first_update_id: 106,
            final_update_id: 106,
            prev_final_update_id: 105,
            bids: vec![],
            asks: vec![],
        })
        .unwrap();
        assert_eq!(b.last_update_id, 106);
    }

    /// 合约流 pu 链是唯一权威：pu == last 而 U 较 pu 大幅跳变必须接受。
    /// testnet 2026-12 实测单事件 U 较 pu 跳 487（depth@100ms 聚合空占事务 id），
    /// 旧「U 链 && pu 链」双判据会误杀合法续链 → 永久 Stale 重建循环。
    #[test]
    fn futures_pu_chain_survives_u_jump() {
        let mut b = snap();
        b.apply(&DepthDelta {
            first_update_id: 101,
            final_update_id: 101,
            prev_final_update_id: 100,
            bids: vec![],
            asks: vec![],
        })
        .unwrap();
        // pu == last 且 u > last：U 跳到 588 也必须接受
        b.apply(&DepthDelta {
            first_update_id: 588,
            final_update_id: 588,
            prev_final_update_id: 101,
            bids: vec![(d("99.8"), d("7"))],
            asks: vec![],
        })
        .unwrap();
        assert_eq!(b.last_update_id, 588);
        assert_eq!(b.best_bid(), Some(d("99.8")));
        // pu 断链依旧判废
        assert_eq!(
            b.apply(&DepthDelta {
                first_update_id: 589,
                final_update_id: 589,
                prev_final_update_id: 400,
                bids: vec![],
                asks: vec![],
            }),
            Err(ApplyError::Stale)
        );
    }

    /// 首事件 U 较快照大幅后跳（缓冲里只剩这一条 u >= N 的事件）：
    /// 合约流按 `pu <= N && u > N` 衔接（快照点前的改动已含于快照，绝对量
    /// 重放安全）；现货流无 pu，U > N+1 说明中间漏了事件，必须 Stale 重建。
    #[test]
    fn first_event_u_jump_bridges_futures_only() {
        let mut b = snap();
        b.apply(&DepthDelta {
            first_update_id: 5000,
            final_update_id: 5008,
            prev_final_update_id: 90,
            bids: vec![],
            asks: vec![],
        })
        .unwrap();
        assert_eq!(b.last_update_id, 5008);

        let mut b = snap();
        assert_eq!(
            b.apply(&DepthDelta {
                first_update_id: 5000,
                final_update_id: 5008,
                prev_final_update_id: 0,
                bids: vec![],
                asks: vec![],
            }),
            Err(ApplyError::Stale)
        );
    }
}
