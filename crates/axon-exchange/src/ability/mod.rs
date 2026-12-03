//! 能力域契约：spec §4.1 方案 C 的落地。
//! 分域 trait（stream/execution/account/derivatives）+ 会话拼装（session）+ 提供方（provider）。
//! 铁律：本目录与子目录禁止出现交易所品牌词（CI 级 grep 审计见 Task 0.8）。

pub mod account;
pub mod derivatives;
pub mod execution;
pub mod provider;
pub mod session;
pub mod stream;
pub mod types;

pub use account::AccountQuery;
pub use derivatives::DerivativesData;
pub use execution::{Execution, SubmitAck};
pub use provider::provider_for;
pub use session::{CapabilitySet, ExchangeSession};
pub use stream::MarketDataStream;
pub use types::*;
