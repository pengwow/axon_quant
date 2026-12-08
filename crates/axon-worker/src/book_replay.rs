//! JSONL 簿录制文件回放（研究/paper 用，不访问网络）。
//!
//! 设计：逐行 BufReader，不一次性加载；每拍最多推进 `rows_per_tick` 条。
//! 坏行跳过并计数（含行号告警），版本错误/无法还原品种的行同样跳过。
//! 回放只负责产出 `(Instrument, BookSnapshot)`，由 PaperDriver 注入 kernel
//! 并构造 quote 触发事件。
//!
//! TTL：与实时路径同为 30s 墙钟，从该品种最后一次注入快照起算；EOF、暂停
//! 或文件读取停滞后到期移除。记录里的 `ts_ns` 只用作 quote 事件时间。

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use axon_kernel::{BookSnapshot, InstrumentMode, InstrumentRegistry};

use crate::book_sampler::BookRecordV1;

/// 回放器状态
pub struct FileBookReplay {
    path: PathBuf,
    reader: BufReader<File>,
    mode: InstrumentMode,
    /// 新 paper/live 入口的完整身份表；存在时禁止 default 猜测未知品种。
    registry: Option<InstrumentRegistry>,
    rows_per_tick: usize,
    /// 已读取行号（从 1 开始）
    pub lines_read: u64,
    /// 成功解析并产出的记录数
    pub records: u64,
    /// 坏行/版本错误/非法品种数
    pub skipped: u64,
    /// 是否到达 EOF
    pub finished: bool,
}

impl FileBookReplay {
    /// 打开文件并预扫到首条有效记录：空文件 / 全部行损坏时直接报错，避免
    /// 装配一个永远不产生回调的"静默空回放"。正常文件只读前几行；只有全坏
    /// 文件才会读到 EOF。预扫后 seek 回文件头，正式回放仍逐行读。
    ///
    /// `rows_per_tick=0` 表示不推进（暂停），由调用方之后调整或保持暂停。
    pub fn open(
        path: impl AsRef<Path>,
        mode: InstrumentMode,
        rows_per_tick: usize,
    ) -> Result<Self, String> {
        Self::open_inner(path, mode, None, rows_per_tick)
    }

    /// 新入口使用注册表解析完整 ID 与旧 BASE/QUOTE 录制。
    pub fn open_with_registry(
        path: impl AsRef<Path>,
        mode: InstrumentMode,
        registry: InstrumentRegistry,
        rows_per_tick: usize,
    ) -> Result<Self, String> {
        Self::open_inner(path, mode, Some(registry), rows_per_tick)
    }

    fn open_inner(
        path: impl AsRef<Path>,
        mode: InstrumentMode,
        registry: Option<InstrumentRegistry>,
        rows_per_tick: usize,
    ) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)
            .map_err(|e| format!("打开簿回放文件 {} 失败: {e}", path.display()))?;
        let mut reader = BufReader::new(file);
        let mut saw_line = false;
        let mut valid = 0u64;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) => {
                    return Err(format!("预扫簿回放文件 {} 失败: {err}", path.display()));
                }
            }
            if line.trim().is_empty() {
                continue;
            }
            saw_line = true;
            if parse_line(&line, &mode, registry.as_ref()).is_ok() {
                valid += 1;
                break;
            }
        }
        if !saw_line {
            return Err(format!("簿回放文件 {} 为空", path.display()));
        }
        if valid == 0 {
            return Err(format!(
                "簿回放文件 {} 没有任何有效记录（JSON/版本/instrument 全部不合法）",
                path.display()
            ));
        }
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("重置簿回放文件 {} 失败: {e}", path.display()))?;
        Ok(Self {
            path,
            reader,
            mode,
            registry,
            rows_per_tick,
            lines_read: 0,
            records: 0,
            skipped: 0,
            finished: false,
        })
    }

    /// 推进最多 `rows_per_tick` 条有效记录。EOF 返回空 Vec 且 `finished=true`；
    /// `rows_per_tick=0` 时不读文件、不改变状态。
    pub fn poll_batch(&mut self) -> Vec<(String, axon_core::Instrument, BookSnapshot)> {
        if self.finished || self.rows_per_tick == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.rows_per_tick);
        loop {
            if out.len() >= self.rows_per_tick {
                break;
            }
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => {
                    self.finished = true;
                    break;
                }
                Ok(_) => {}
                Err(err) => {
                    // IO 读错误视为结束（无法可靠继续），记录跳过并告警一次。
                    tracing::warn!(path = %self.path.display(), %err, "簿回放读取失败，停止回放");
                    self.finished = true;
                    break;
                }
            }
            self.lines_read += 1;
            let line_no = self.lines_read;
            if line.trim().is_empty() {
                continue;
            }
            match parse_line(&line, &self.mode, self.registry.as_ref()) {
                Ok((instrument_id, instrument, snapshot)) => {
                    self.records += 1;
                    out.push((instrument_id, instrument, snapshot));
                }
                Err(err) => {
                    self.skipped += 1;
                    tracing::warn!(
                        path = %self.path.display(), line = line_no, %err,
                        "簿回放记录无效，已跳过"
                    );
                }
            }
        }
        out
    }
}

/// 解析并校验一行。instrument 必须显式写成 `BASE/QUOTE`（兼容 `BASE-QUOTE`）：
/// 不接受 `BTCUSDT` 这类无分隔符形式，避免把 quote 币种猜错。
fn parse_line(
    line: &str,
    mode: &InstrumentMode,
    registry: Option<&InstrumentRegistry>,
) -> Result<(String, axon_core::Instrument, BookSnapshot), String> {
    let record: BookRecordV1 =
        serde_json::from_str(line).map_err(|e| format!("JSON 解析失败: {e}"))?;
    let (key, snapshot) = record.into_snapshot()?;
    if let Some(registry) = registry {
        let (instrument_id, instrument) = registry
            .resolve_recorded(key.trim())
            .ok_or_else(|| format!("簿录制品种 {key:?} 未在当前 instrument_ids 中注册"))?;
        if snapshot.bids.is_empty() || snapshot.asks.is_empty() {
            return Err("完整簿记录缺少买/卖盘档位".to_string());
        }
        return Ok((instrument_id, instrument, snapshot));
    }
    let normalized = key.trim().replace('-', "/").to_uppercase();
    let Some((base, quote)) = normalized.split_once('/') else {
        return Err(format!(
            "instrument 必须是 BASE/QUOTE 形式（收到 {key:?}），不做无分隔符猜测"
        ));
    };
    if base.is_empty() || quote.is_empty() || quote.contains('/') {
        return Err(format!("instrument 品种不完整: {key:?}"));
    }
    if snapshot.bids.is_empty() || snapshot.asks.is_empty() {
        return Err("完整簿记录缺少买/卖盘档位".to_string());
    }
    let instrument = mode.instrument(&normalized);
    let instrument_id = instrument.legacy_routing_id();
    Ok((instrument_id, instrument, snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_kernel::BookLevel;

    fn record_json(instrument: &str, version: u8, seq: u64) -> String {
        serde_json::json!({
            "version": version,
            "instrument": instrument,
            "ts_ns": 1_000 + seq as i64,
            "sequence": seq,
            "bids": [{"price": 100.0, "quantity": 1.0}],
            "asks": [{"price": 101.0, "quantity": 2.0}]
        })
        .to_string()
    }

    fn write_lines(dir: &Path, lines: &[&str]) -> PathBuf {
        let path = dir.join("replay.jsonl");
        std::fs::write(&path, lines.join("\n") + "\n").expect("写入");
        path
    }

    #[test]
    fn multi_symbol_bad_line_eof_and_batch_limit() {
        let dir = tempfile::tempdir().unwrap();
        let bad = "{not json";
        let path = write_lines(
            dir.path(),
            &[
                &record_json("BTC/USDT", 1, 1),
                bad,
                &record_json("ETH/USDT", 1, 2),
                &record_json("BTC/USDT", 1, 3),
            ],
        );
        let mut replay = FileBookReplay::open(&path, InstrumentMode::Spot, 2).expect("打开回放");

        let first = replay.poll_batch();
        assert_eq!(first.len(), 2, "每批最多 2 条有效记录");
        assert_eq!(first[0].1.base().as_str(), "BTC");
        assert_eq!(first[1].1.base().as_str(), "ETH");
        assert_eq!(replay.skipped, 1);
        assert!(!replay.finished);

        let second = replay.poll_batch();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].2.sequence, Some(3));
        assert!(replay.finished, "读到 EOF 应标记结束");
        assert!(replay.poll_batch().is_empty(), "EOF 后不再产出");
        assert_eq!(replay.records, 3);
    }

    #[test]
    fn invalid_version_and_instrument_are_skipped_when_file_has_valid_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_lines(
            dir.path(),
            &[
                &record_json("BTC/USDT", 1, 1),
                &record_json("BTC/USDT", 2, 2),
                &record_json("", 1, 3),
                &record_json("BTCUSDT", 1, 4),
            ],
        );
        let mut replay = FileBookReplay::open(&path, InstrumentMode::Spot, 10).unwrap();
        let batch = replay.poll_batch();
        assert_eq!(batch.len(), 1, "只有合法记录产出");
        assert_eq!(replay.skipped, 3, "版本错误/空 key/无分隔符各计一次");
    }

    #[test]
    fn missing_empty_and_all_bad_files_return_open_errors() {
        let missing = tempfile::tempdir().unwrap().path().join("nope.jsonl");
        assert!(FileBookReplay::open(&missing, InstrumentMode::Spot, 1).is_err());

        let dir = tempfile::tempdir().unwrap();
        let empty = write_lines(dir.path(), &[""]);
        assert!(
            FileBookReplay::open(&empty, InstrumentMode::Spot, 1).is_err(),
            "空文件必须在构造时报错"
        );

        let all_bad = write_lines(dir.path(), &["{not json", &record_json("BTC/USDT", 9, 1)]);
        assert!(
            FileBookReplay::open(&all_bad, InstrumentMode::Spot, 1).is_err(),
            "全部行无效必须在构造时报错"
        );
    }

    #[test]
    fn zero_rows_per_tick_means_paused() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_lines(dir.path(), &[&record_json("BTC/USDT", 1, 1)]);
        let mut replay = FileBookReplay::open(&path, InstrumentMode::Spot, 0).unwrap();
        assert!(replay.poll_batch().is_empty());
        assert!(!replay.finished, "暂停不应被当成 EOF");
        assert_eq!(replay.lines_read, 0);
    }

    #[test]
    fn invalid_rows_do_not_count_as_records() {
        let dir = tempfile::tempdir().unwrap();
        let empty_book = serde_json::json!({
            "version": 1,
            "instrument": "BTC/USDT",
            "ts_ns": 1,
            "sequence": 1,
            "bids": [],
            "asks": []
        })
        .to_string();
        let path = write_lines(
            dir.path(),
            &[&empty_book, &record_json("BTC/USDT", 1, 2), "not-json"],
        );
        let mut replay = FileBookReplay::open(&path, InstrumentMode::Spot, 10).unwrap();
        assert_eq!(replay.poll_batch().len(), 1);
        assert_eq!(replay.skipped, 2, "空簿与坏 JSON 都应跳过");
        assert_eq!(replay.records, 1);
    }

    #[test]
    fn huge_bad_line_is_skipped_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.jsonl");
        // 2 MiB 坏行：read_line 会动态扩容；不得 panic，也不影响后续有效行。
        let huge = "x".repeat(2 * 1024 * 1024);
        let content = format!("{huge}\n{}\n", record_json("BTC/USDT", 1, 1));
        std::fs::write(&path, content).unwrap();
        let mut replay = FileBookReplay::open(&path, InstrumentMode::Spot, 10).unwrap();
        let batch = replay.poll_batch();
        assert_eq!(batch.len(), 1);
        assert_eq!(replay.skipped, 1);
        assert_eq!(replay.lines_read, 2);
    }

    #[test]
    fn snapshot_levels_survive_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_lines(dir.path(), &[&record_json("BTC/USDT", 1, 7)]);
        let mut replay = FileBookReplay::open(&path, InstrumentMode::Spot, 1).unwrap();
        let (_, _, snapshot) = replay.poll_batch().remove(0);
        assert_eq!(
            snapshot.bids[0],
            BookLevel {
                price: 100.0,
                quantity: 1.0
            }
        );
        assert_eq!(snapshot.sequence, Some(7));
    }
}
