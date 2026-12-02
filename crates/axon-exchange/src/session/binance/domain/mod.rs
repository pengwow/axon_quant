//! Binance 四域能力 trait 的过桥 impl，按域分文件。
//! Task 0.9 拆桥时各自收编冻结层对应方法段后，本目录文件改持会话自有内部装配。
pub(crate) mod account;
pub(crate) mod derivatives;
pub(crate) mod exec;
pub(crate) mod market;
