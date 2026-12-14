use std::collections::{BTreeMap, HashMap};

use crate::clob::types::Side;
use crate::clob::ws::types::response::{BookUpdate, PriceChange, PriceChangeBatchEntry};
use crate::types::{B256, Decimal, U256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResyncReason {
    MissingSequence,
    SnapshotLagged { snapshot_seq: u64, first_delta_seq: u64 },
    SequenceGap { expected: u64, got: u64 },
    EpochChanged { previous: String, current: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Buffered,
    Applied,
    IgnoredStale,
    NeedsResync(ResyncReason),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenBook {
    pub asset_id: U256,
    pub bids: BTreeMap<Decimal, Decimal>,
    pub asks: BTreeMap<Decimal, Decimal>,
}

/// Synchronizes one market's outcome books from WebSocket `book` snapshots and
/// `price_change` deltas using `(epoch, seq)`.
#[derive(Debug, Clone)]
pub struct MarketBookSync {
    market: B256,
    synced: bool,
    epoch: Option<String>,
    seq: Option<u64>,
    books: HashMap<U256, TokenBook>,
    buffer: Vec<PriceChange>,
}

impl MarketBookSync {
    #[must_use]
    pub fn new(market: B256) -> Self {
        Self {
            market,
            synced: false,
            epoch: None,
            seq: None,
            books: HashMap::with_capacity(2),
            buffer: Vec::new(),
        }
    }

    #[must_use]
    pub const fn market(&self) -> B256 {
        self.market
    }

    #[must_use]
    pub const fn is_synced(&self) -> bool {
        self.synced
    }

    #[must_use]
    pub fn epoch(&self) -> Option<&str> {
        self.epoch.as_deref()
    }

    #[must_use]
    pub const fn seq(&self) -> Option<u64> {
        self.seq
    }

    #[must_use]
    pub fn book(&self, asset_id: &U256) -> Option<&TokenBook> {
        self.books.get(asset_id)
    }

    pub fn reset(&mut self) {
        self.synced = false;
        self.epoch = None;
        self.seq = None;
        self.books.clear();
        self.buffer.clear();
    }

    pub fn on_book(&mut self, book: &BookUpdate) -> SyncAction {
        let (Some(epoch), Some(seq)) = (book.epoch.as_deref().filter(|e| !e.is_empty()), book.seq)
        else {
            return SyncAction::NeedsResync(ResyncReason::MissingSequence);
        };

        if !self.synced {
            self.replace_book(book);
            self.epoch = Some(epoch.to_owned());
            self.seq = Some(seq);
            self.synced = true;
            return self.drain_buffer();
        }

        if self.epoch.as_deref() != Some(epoch) {
            self.replace_book(book);
            self.epoch = Some(epoch.to_owned());
            self.seq = Some(seq);
            return SyncAction::Applied;
        }

        let current_seq = self.seq.unwrap_or(0);
        if seq < current_seq {
            return SyncAction::IgnoredStale;
        }

        // equal seq is normal on a trade's book frame; higher seq resets the book
        self.replace_book(book);
        self.seq = Some(seq);
        SyncAction::Applied
    }

    pub fn on_price_change(&mut self, change: PriceChange) -> SyncAction {
        if change.price_changes.is_empty() {
            return SyncAction::IgnoredStale;
        }
        if !self.synced {
            self.buffer.push(change);
            return SyncAction::Buffered;
        }
        self.apply_price_change(&change.price_changes, false)
    }

    fn drain_buffer(&mut self) -> SyncAction {
        let pending = std::mem::take(&mut self.buffer);
        for change in pending {
            let action = self.apply_price_change(&change.price_changes, true);
            if matches!(action, SyncAction::NeedsResync(_)) {
                return action;
            }
        }
        SyncAction::Applied
    }

    fn apply_price_change(
        &mut self,
        entries: &[PriceChangeBatchEntry],
        replaying: bool,
    ) -> SyncAction {
        let (epoch, seqs) = match extract_message_sequence(entries) {
            Ok(v) => v,
            Err(reason) => return SyncAction::NeedsResync(reason),
        };

        let current_epoch = self.epoch.as_deref().unwrap_or("");
        if epoch != current_epoch {
            return SyncAction::NeedsResync(ResyncReason::EpochChanged {
                previous: current_epoch.to_owned(),
                current: epoch.to_owned(),
            });
        }

        let current_seq = self.seq.unwrap_or(0);
        let first = seqs[0];
        let last = seqs[seqs.len() - 1];
        if replaying && last <= current_seq {
            return SyncAction::IgnoredStale;
        }
        let expected = current_seq.saturating_add(1);
        if first != expected {
            if replaying && first > expected {
                return SyncAction::NeedsResync(ResyncReason::SnapshotLagged {
                    snapshot_seq: current_seq,
                    first_delta_seq: first,
                });
            }
            return SyncAction::NeedsResync(ResyncReason::SequenceGap {
                expected,
                got: first,
            });
        }
        for window in seqs.windows(2) {
            if window[1] != window[0].saturating_add(1) {
                return SyncAction::NeedsResync(ResyncReason::SequenceGap {
                    expected: window[0].saturating_add(1),
                    got: window[1],
                });
            }
        }

        for entry in entries {
            let tb = self.ensure_book(entry.asset_id);
            let levels = match entry.side {
                Side::Sell => &mut tb.asks,
                _ => &mut tb.bids,
            };
            let size = entry.size.unwrap_or(Decimal::ZERO);
            if size.is_zero() {
                levels.remove(&entry.price);
            } else {
                levels.insert(entry.price, size);
            }
        }

        self.seq = Some(last);
        SyncAction::Applied
    }

    fn replace_book(&mut self, book: &BookUpdate) {
        let tb = self.ensure_book(book.asset_id);
        tb.bids.clear();
        tb.asks.clear();
        for level in &book.bids {
            if !level.size.is_zero() {
                tb.bids.insert(level.price, level.size);
            }
        }
        for level in &book.asks {
            if !level.size.is_zero() {
                tb.asks.insert(level.price, level.size);
            }
        }
    }

    fn ensure_book(&mut self, asset_id: U256) -> &mut TokenBook {
        self.books.entry(asset_id).or_insert_with(|| TokenBook {
            asset_id,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
        })
    }
}

fn extract_message_sequence(
    entries: &[PriceChangeBatchEntry],
) -> Result<(&str, Vec<u64>), ResyncReason> {
    let mut epoch: Option<&str> = None;
    let mut seqs = Vec::with_capacity(entries.len());
    for entry in entries {
        let (Some(e), Some(seq)) = (entry.epoch.as_deref().filter(|s| !s.is_empty()), entry.seq)
        else {
            return Err(ResyncReason::MissingSequence);
        };
        match epoch {
            None => epoch = Some(e),
            Some(prev) if prev != e => {
                return Err(ResyncReason::EpochChanged {
                    previous: prev.to_owned(),
                    current: e.to_owned(),
                });
            }
            Some(_) => {}
        }
        seqs.push(seq);
    }
    let Some(epoch) = epoch else {
        return Err(ResyncReason::MissingSequence);
    };
    seqs.sort_unstable();
    seqs.dedup();
    Ok((epoch, seqs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob::ws::types::response::OrderBookLevel;
    use rust_decimal_macros::dec;

    const EPOCH_1: &str = "11111111-2222-4333-8444-555555555555";
    const EPOCH_2: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

    fn book(asset: u64, bids: Vec<(Decimal, Decimal)>, epoch: &str, seq: u64) -> BookUpdate {
        BookUpdate::builder()
            .market(B256::ZERO)
            .asset_id(U256::from(asset))
            .timestamp(1_700_000_000_000)
            .bids(
                bids.into_iter()
                    .map(|(p, s)| OrderBookLevel::builder().price(p).size(s).build())
                    .collect(),
            )
            .asks(Vec::new())
            .epoch(epoch.to_owned())
            .seq(seq)
            .build()
    }

    fn change(entries: Vec<(u64, Decimal, Decimal, Side, &str, u64)>) -> PriceChange {
        PriceChange::builder()
            .market(B256::ZERO)
            .timestamp(1_700_000_000_001)
            .price_changes(
                entries
                    .into_iter()
                    .map(|(asset, price, size, side, epoch, seq)| {
                        PriceChangeBatchEntry::builder()
                            .asset_id(U256::from(asset))
                            .price(price)
                            .size(size)
                            .side(side)
                            .epoch(epoch.to_owned())
                            .seq(seq)
                            .build()
                    })
                    .collect(),
            )
            .build()
    }

    #[test]
    fn quiet_market_starts_at_seq_zero() {
        let mut sync = MarketBookSync::new(B256::ZERO);
        assert_eq!(
            sync.on_book(&book(100, vec![(dec!(0.45), dec!(10))], EPOCH_1, 0)),
            SyncAction::Applied
        );
        assert_eq!(sync.seq(), Some(0));

        assert_eq!(
            sync.on_price_change(change(vec![
                (100, dec!(0.46), dec!(20), Side::Buy, EPOCH_1, 1),
                (101, dec!(0.54), dec!(20), Side::Sell, EPOCH_1, 1),
            ])),
            SyncAction::Applied
        );
        assert_eq!(sync.seq(), Some(1));
        assert_eq!(sync.book(&U256::from(100)).unwrap().bids[&dec!(0.46)], dec!(20));
    }

    #[test]
    fn buffers_drops_stale_and_replays_contiguous() {
        let mut sync = MarketBookSync::new(B256::ZERO);
        assert_eq!(
            sync.on_price_change(change(vec![(100, dec!(0.40), dec!(5), Side::Buy, EPOCH_1, 9)])),
            SyncAction::Buffered
        );
        sync.on_price_change(change(vec![(100, dec!(0.41), dec!(15), Side::Buy, EPOCH_1, 10)]));
        sync.on_price_change(change(vec![(100, dec!(0.42), dec!(25), Side::Buy, EPOCH_1, 11)]));

        assert_eq!(
            sync.on_book(&book(100, vec![(dec!(0.41), dec!(15))], EPOCH_1, 10)),
            SyncAction::Applied
        );
        assert_eq!(sync.seq(), Some(11));
        let bids = &sync.book(&U256::from(100)).unwrap().bids;
        assert!(!bids.contains_key(&dec!(0.40)));
        assert_eq!(bids[&dec!(0.42)], dec!(25));
    }

    #[test]
    fn snapshot_lagged_triggers_resync() {
        let mut sync = MarketBookSync::new(B256::ZERO);
        sync.on_price_change(change(vec![(100, dec!(0.50), dec!(10), Side::Buy, EPOCH_1, 15)]));
        assert_eq!(
            sync.on_book(&book(100, vec![], EPOCH_1, 10)),
            SyncAction::NeedsResync(ResyncReason::SnapshotLagged {
                snapshot_seq: 10,
                first_delta_seq: 15,
            })
        );
    }

    #[test]
    fn trade_book_reuses_seq_and_epoch_rollover_resyncs() {
        let mut sync = MarketBookSync::new(B256::ZERO);
        sync.on_book(&book(100, vec![], EPOCH_1, 5));
        sync.on_price_change(change(vec![(100, dec!(0.50), dec!(0), Side::Buy, EPOCH_1, 6)]));
        assert_eq!(sync.on_book(&book(100, vec![], EPOCH_1, 6)), SyncAction::Applied);

        assert_eq!(
            sync.on_price_change(change(vec![(100, dec!(0.50), dec!(1), Side::Buy, EPOCH_1, 8)])),
            SyncAction::NeedsResync(ResyncReason::SequenceGap { expected: 7, got: 8 })
        );
        assert_eq!(
            sync.on_price_change(change(vec![(100, dec!(0.50), dec!(1), Side::Buy, EPOCH_2, 1)])),
            SyncAction::NeedsResync(ResyncReason::EpochChanged {
                previous: EPOCH_1.to_owned(),
                current: EPOCH_2.to_owned(),
            })
        );
    }
}
