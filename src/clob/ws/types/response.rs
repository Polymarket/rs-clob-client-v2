use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::str::FromStr as _;

use bon::Builder;
use serde::Deserialize;
use serde::de::value::{
    BorrowedStrDeserializer, Error as ValueError, MapAccessDeserializer, MapDeserializer,
    SeqDeserializer, StrDeserializer,
};
use serde::de::{
    self, DeserializeSeed, Deserializer, IgnoredAny, IntoDeserializer, MapAccess, SeqAccess,
    Visitor,
};
use serde_with::{DefaultOnNull, DisplayFromStr, NoneAsEmptyString, serde_as};
#[cfg(feature = "tracing")]
use tracing::warn;

use crate::auth::ApiKey;
use crate::clob::types::{OrderStatusType, Side, TraderSide};
use crate::clob::ws::interest::MessageInterest;
use crate::types::{B256, Decimal, U256};

const KNOWN_EVENT_TYPES: &[&str] = &[
    "book",
    "price_change",
    "tick_size_change",
    "last_trade_price",
    "best_bid_ask",
    "new_market",
    "market_resolved",
    "trade",
    "order",
];

const INLINE_LEVEL_CAP: usize = 20;

/// Top-level WebSocket message wrapper.
///
/// All messages received from the WebSocket connection are deserialized into this enum.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum WsMessage {
    /// Full or incremental orderbook update
    Book(BookUpdate),
    /// Price change notification
    PriceChange(PriceChange),
    /// Tick size change notification
    TickSizeChange(TickSizeChange),
    /// Last trade price update
    LastTradePrice(LastTradePrice),
    /// Best bid/ask update (requires `custom_feature_enabled`)
    BestBidAsk(BestBidAsk),
    /// New market created (requires `custom_feature_enabled`)
    NewMarket(NewMarket),
    /// Market resolved (requires `custom_feature_enabled`)
    MarketResolved(MarketResolved),
    /// User trade execution (authenticated channel)
    Trade(TradeMessage),
    /// User order update (authenticated channel)
    Order(OrderMessage),
}

impl WsMessage {
    /// Check if the message is a user-specific message.
    #[must_use]
    pub const fn is_user(&self) -> bool {
        matches!(self, WsMessage::Trade(_) | WsMessage::Order(_))
    }

    /// Check if the message is a market data message.
    #[must_use]
    pub const fn is_market(&self) -> bool {
        !self.is_user()
    }
}

impl<'de> Deserialize<'de> for WsMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct WsMessageVisitor;

        impl<'de> Visitor<'de> for WsMessageVisitor {
            type Value = WsMessage;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a WebSocket message object with an event_type field")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut prefix: VecDeque<(Cow<'de, str>, BufferedValue<'de>)> = VecDeque::new();

                while let Some(key) = map.next_key_seed(CowStrSeed)? {
                    if key == "event_type" {
                        return match map.next_value_seed(EventTagSeed)? {
                            EventTag::Str(event_type) => {
                                let mut dup_event_type = false;
                                let de = RemainingMapDeserializer::new(
                                    prefix,
                                    &mut map,
                                    &mut dup_event_type,
                                );
                                let msg =
                                    deserialize_known_event(&event_type, de)?.ok_or_else(|| {
                                        de::Error::unknown_variant(&event_type, KNOWN_EVENT_TYPES)
                                    })?;
                                drain_remaining_map(&mut map, dup_event_type)?;
                                Ok(msg)
                            }
                            EventTag::Other => Err(de::Error::invalid_type(
                                de::Unexpected::Other("non-string event_type"),
                                &"a string event_type",
                            )),
                        };
                    }
                    let value = map.next_value_seed(BufferedValueSeed)?;
                    prefix.push_back((key, value));
                }

                Err(de::Error::missing_field("event_type"))
            }
        }

        deserializer.deserialize_map(WsMessageVisitor)
    }
}

/// Orderbook update message (full snapshot or delta).
///
/// When first subscribing or when trades occur, this message contains the current
/// state of the orderbook with bids and asks arrays.
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct BookUpdate {
    /// Asset/token identifier
    pub asset_id: U256,
    /// Market condition ID
    pub market: B256,
    /// Unix timestamp in milliseconds
    #[serde_as(as = "DisplayFromStr")]
    pub timestamp: i64,
    /// Current bid levels (price descending)
    #[serde(default, deserialize_with = "deserialize_orderbook_levels")]
    pub bids: Vec<OrderBookLevel>,
    /// Current ask levels (price ascending)
    #[serde(default, deserialize_with = "deserialize_orderbook_levels")]
    pub asks: Vec<OrderBookLevel>,
    /// Hash for orderbook validation
    pub hash: Option<String>,
}

/// Individual price level in an orderbook.
#[non_exhaustive]
#[derive(Debug, Clone, Builder)]
pub struct OrderBookLevel {
    /// Price at this level
    pub price: Decimal,
    /// Total size available at this price
    pub size: Decimal,
}

impl<'de> Deserialize<'de> for OrderBookLevel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct LevelVisitor;

        impl<'de> Visitor<'de> for LevelVisitor {
            type Value = OrderBookLevel;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("struct OrderBookLevel")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let price = seq
                    .next_element_seed(FastDecimalSeed)?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let size = seq
                    .next_element_seed(FastDecimalSeed)?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                Ok(OrderBookLevel { price, size })
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut price: Option<Decimal> = None;
                let mut size: Option<Decimal> = None;

                while let Some(key) = map.next_key_seed(CowStrSeed)? {
                    match key.as_ref() {
                        "price" => {
                            if price.is_some() {
                                return Err(de::Error::duplicate_field("price"));
                            }
                            price = Some(map.next_value_seed(FastDecimalSeed)?);
                        }
                        "size" => {
                            if size.is_some() {
                                return Err(de::Error::duplicate_field("size"));
                            }
                            size = Some(map.next_value_seed(FastDecimalSeed)?);
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let price = price.ok_or_else(|| de::Error::missing_field("price"))?;
                let size = size.ok_or_else(|| de::Error::missing_field("size"))?;
                Ok(OrderBookLevel { price, size })
            }
        }

        deserializer.deserialize_struct("OrderBookLevel", &["price", "size"], LevelVisitor)
    }
}

/// Unified wire format for `price_change` events.
///
/// The server sends either a single price change or a batch. This struct captures both shapes.
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct PriceChange {
    /// Market condition ID
    pub market: B256,
    #[serde_as(as = "DisplayFromStr")]
    pub timestamp: i64,
    #[serde(default)]
    pub price_changes: Vec<PriceChangeBatchEntry>,
}

#[non_exhaustive]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct PriceChangeBatchEntry {
    /// Asset/token identifier
    pub asset_id: U256,
    /// New price
    pub price: Decimal,
    /// Total size affected by this price change (if provided)
    #[serde(default)]
    pub size: Option<Decimal>,
    /// Side of the price change (BUY or SELL)
    pub side: Side,
    /// Hash for validation (if present)
    #[serde(default)]
    pub hash: Option<String>,
    /// Best bid price after this change
    #[serde(default)]
    pub best_bid: Option<Decimal>,
    /// Best ask price after this change
    #[serde(default)]
    pub best_ask: Option<Decimal>,
}

/// Tick size change event (triggered when price crosses thresholds).
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct TickSizeChange {
    /// Asset/token identifier
    pub asset_id: U256,
    /// Market condition ID
    pub market: B256,
    /// Previous tick size
    pub old_tick_size: Decimal,
    /// New tick size
    pub new_tick_size: Decimal,
    /// Unix timestamp in milliseconds
    #[serde_as(as = "DisplayFromStr")]
    pub timestamp: i64,
}

/// Last trade price update.
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct LastTradePrice {
    /// Asset/token identifier
    pub asset_id: U256,
    /// Market condition ID
    pub market: B256,
    /// Last trade price
    pub price: Decimal,
    /// Side of the last trade
    pub side: Option<Side>,
    /// Size of the last trade
    pub size: Option<Decimal>,
    /// Fee rate in basis points
    pub fee_rate_bps: Option<Decimal>,
    /// Unix timestamp in milliseconds
    #[serde_as(as = "DisplayFromStr")]
    pub timestamp: i64,
}

/// Best bid/ask update (requires `custom_feature_enabled` flag).
///
/// Emitted when the best bid and ask prices for a market change.
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct BestBidAsk {
    /// Market condition ID
    pub market: B256,
    /// Asset/token identifier
    pub asset_id: U256,
    /// Current best bid price
    pub best_bid: Decimal,
    /// Current best ask price
    pub best_ask: Decimal,
    /// Spread between best bid and ask
    pub spread: Decimal,
    /// Unix timestamp in milliseconds
    #[serde_as(as = "DisplayFromStr")]
    pub timestamp: i64,
}

/// New market created event (requires `custom_feature_enabled` flag).
///
/// Emitted when a new market is created.
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct NewMarket {
    /// Market ID
    pub id: String,
    /// Market question
    pub question: String,
    /// Market condition ID
    pub market: B256,
    /// Market slug
    pub slug: String,
    /// Market description
    pub description: String,
    /// List of asset IDs
    #[serde(rename = "assets_ids", alias = "asset_ids")]
    pub asset_ids: Vec<U256>,
    /// List of outcomes (e.g., `["Yes", "No"]`)
    pub outcomes: Vec<String>,
    /// Event message object
    #[serde(default)]
    pub event_message: Option<EventMessage>,
    /// Unix timestamp in milliseconds
    #[serde_as(as = "DisplayFromStr")]
    pub timestamp: i64,
}

/// Market resolved event (requires `custom_feature_enabled` flag).
///
/// Emitted when a market is resolved.
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct MarketResolved {
    /// Market ID
    pub id: String,
    /// Market question
    #[serde(default)]
    pub question: Option<String>,
    /// Market condition ID
    pub market: B256,
    /// Market slug
    #[serde(default)]
    pub slug: Option<String>,
    /// Market description
    #[serde(default)]
    pub description: Option<String>,
    /// List of asset IDs
    #[serde(rename = "assets_ids", alias = "asset_ids")]
    pub asset_ids: Vec<U256>,
    /// List of outcomes (e.g., `["Yes", "No"]`)
    #[serde(default)]
    #[serde_as(deserialize_as = "DefaultOnNull")]
    pub outcomes: Vec<String>,
    /// Winning asset ID
    pub winning_asset_id: U256,
    /// Winning outcome (e.g., "Yes" or "No")
    pub winning_outcome: String,
    /// Event message object
    #[serde(default)]
    pub event_message: Option<EventMessage>,
    /// Unix timestamp in milliseconds
    #[serde_as(as = "DisplayFromStr")]
    pub timestamp: i64,
}

/// Event message object for market events.
#[non_exhaustive]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct EventMessage {
    /// Event message ID
    pub id: String,
    /// Event message ticker
    pub ticker: String,
    /// Event message slug
    pub slug: String,
    /// Event message title
    pub title: String,
    /// Event message description
    pub description: String,
}

/// Maker order details within a trade message.
#[non_exhaustive]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct MakerOrder {
    /// Asset/token identifier of the maker order
    pub asset_id: U256,
    /// Amount of maker order matched in trade
    pub matched_amount: Decimal,
    /// Maker order ID
    pub order_id: String,
    /// Outcome (Yes/No)
    pub outcome: String,
    /// Owner (API key) of maker order
    pub owner: ApiKey,
    /// Price of maker order
    pub price: Decimal,
}

#[non_exhaustive]
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub enum TradeMessageType {
    #[serde(alias = "trade", alias = "TRADE")]
    Trade,
    #[serde(untagged)]
    Unknown(String),
}

#[non_exhaustive]
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub enum TradeMessageStatus {
    #[serde(alias = "matched", alias = "MATCHED")]
    Matched,
    #[serde(alias = "mined", alias = "MINED")]
    Mined,
    #[serde(alias = "confirmed", alias = "CONFIRMED")]
    Confirmed,
    #[serde(alias = "retrying", alias = "RETRYING")]
    Retrying,
    #[serde(alias = "failed", alias = "FAILED")]
    Failed,
    #[serde(untagged)]
    Unknown(String),
}

/// User trade execution message (authenticated channel only).
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct TradeMessage {
    /// Trade identifier
    pub id: String,
    /// Market condition ID
    pub market: B256,
    /// Asset/token identifier
    pub asset_id: U256,
    /// Side of the trade
    pub side: Side,
    /// Size of the trade
    pub size: Decimal,
    /// Execution price
    pub price: Decimal,
    /// Trade status
    pub status: TradeMessageStatus,
    /// Message type
    #[serde(rename = "type", default)]
    pub msg_type: Option<TradeMessageType>,
    /// Timestamp of last trade modification
    #[serde(default)]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub last_update: Option<i64>,
    /// Time trade was matched
    #[serde(default, alias = "match_time")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub matchtime: Option<i64>,
    /// Match time in Unix epoch microseconds as a digit string, or `None` for
    /// trades matched before microsecond match times were recorded.
    #[serde(default)]
    pub match_time_micro: Option<String>,
    /// Unix timestamp of event
    #[serde(default)]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub timestamp: Option<i64>,
    /// Outcome (Yes/No)
    #[serde(default)]
    pub outcome: Option<String>,
    /// API key of event owner
    #[serde(default)]
    pub owner: Option<ApiKey>,
    /// API key of trade owner
    #[serde(default)]
    pub trade_owner: Option<ApiKey>,
    /// ID of taker order
    #[serde(default)]
    pub taker_order_id: Option<String>,
    /// Array of maker order details
    #[serde(default)]
    pub maker_orders: Vec<MakerOrder>,
    /// Fee rate in basis points (string in API response)
    #[serde(default)]
    pub fee_rate_bps: Option<Decimal>,
    /// On-chain transaction hash
    #[serde_as(as = "NoneAsEmptyString")]
    #[serde(default)]
    pub transaction_hash: Option<B256>,
    /// Whether user was maker or taker
    #[serde(default)]
    pub trader_side: Option<TraderSide>,
}

#[non_exhaustive]
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub enum OrderMessageType {
    #[serde(alias = "placement", alias = "PLACEMENT")]
    Placement,
    #[serde(alias = "update", alias = "UPDATE")]
    Update,
    #[serde(alias = "cancellation", alias = "CANCELLATION")]
    Cancellation,
    #[serde(untagged)]
    Unknown(String),
}

/// User order update message (authenticated channel only).
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct OrderMessage {
    /// Order identifier
    pub id: String,
    /// Market condition ID
    pub market: B256,
    /// Asset/token identifier
    pub asset_id: U256,
    /// Side of the order (BUY or SELL)
    pub side: Side,
    /// Order price
    pub price: Decimal,
    /// Message type
    #[serde(rename = "type", default)]
    pub msg_type: Option<OrderMessageType>,
    /// Outcome (Yes/No)
    #[serde(default)]
    pub outcome: Option<String>,
    /// Owner (API key)
    #[serde(default)]
    pub owner: Option<ApiKey>,
    /// Order owner (API key of order originator)
    #[serde(default)]
    pub order_owner: Option<ApiKey>,
    /// Original order size
    #[serde(default)]
    pub original_size: Option<Decimal>,
    /// Amount matched so far
    #[serde(default)]
    pub size_matched: Option<Decimal>,
    /// Unix timestamp of event
    #[serde(default)]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub timestamp: Option<i64>,
    /// Deprecated. Associated trade IDs, which the API may omit. Use `size_matched`
    /// to track fills.
    #[serde(default)]
    pub associate_trades: Option<Vec<String>>,
    /// Order status
    #[serde(default)]
    pub status: Option<OrderStatusType>,
}

/// Order status for WebSocket order messages.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderStatus {
    /// Order is open and active
    Open,
    /// Order has been matched with a counterparty
    Matched,
    /// Order has been partially filled
    PartiallyFilled,
    /// Order has been cancelled
    Cancelled,
    /// Order has been placed (initial status)
    Placement,
    /// Order update (partial match)
    Update,
    /// Order cancellation in progress
    Cancellation,
    /// Unknown order status from the API (captures the raw value for debugging).
    #[serde(untagged)]
    Unknown(String),
}

/// Calculated midpoint update (derived from orderbook).
#[non_exhaustive]
#[serde_as]
#[derive(Debug, Clone, Deserialize, Builder)]
pub struct MidpointUpdate {
    /// Asset/token identifier
    pub asset_id: U256,
    /// Market condition ID
    pub market: B256,
    /// Calculated midpoint price
    pub midpoint: Decimal,
    /// Unix timestamp in milliseconds
    #[serde_as(as = "DisplayFromStr")]
    pub timestamp: i64,
}

/// Fast decimal parser for common Polymarket orderbook price/size formats.
///
/// Handles `"0.X"`, `"0.XX"`, `"NN.XX"`, `"NNN.X"`, `"NNN.XX"`, `"NNNN.XX"`, and 1–3 digit
/// unsigned integers directly without branching overhead, falling back to [`Decimal::from_str`]
/// and [`Decimal::from_scientific`] for all other representations while preserving identical
/// mantissa and scale.
#[inline]
fn fast_poly_decimal(input: &str) -> Result<Decimal, rust_decimal::Error> {
    let bytes = input.as_bytes();
    match bytes {
        // "0.X" (e.g. "0.5")
        [b'0', b'.', frac0] if frac0.is_ascii_digit() => {
            Ok(Decimal::from_parts(u32::from(frac0 - b'0'), 0, 0, false, 1))
        }
        // "0.XX" (e.g. "0.55")
        [b'0', b'.', frac0, frac1] if frac0.is_ascii_digit() && frac1.is_ascii_digit() => {
            let lo = u32::from(frac0 - b'0') * 10 + u32::from(frac1 - b'0');
            Ok(Decimal::from_parts(lo, 0, 0, false, 2))
        }
        // "NNNN.XX" (e.g. "1000.50")
        [int0, int1, int2, int3, b'.', frac0, frac1]
            if int0.is_ascii_digit()
                && int1.is_ascii_digit()
                && int2.is_ascii_digit()
                && int3.is_ascii_digit()
                && frac0.is_ascii_digit()
                && frac1.is_ascii_digit() =>
        {
            let lo = u32::from(int0 - b'0') * 100_000
                + u32::from(int1 - b'0') * 10_000
                + u32::from(int2 - b'0') * 1_000
                + u32::from(int3 - b'0') * 100
                + u32::from(frac0 - b'0') * 10
                + u32::from(frac1 - b'0');
            Ok(Decimal::from_parts(lo, 0, 0, false, 2))
        }
        // "NNN.XX" (e.g. "100.50")
        [int0, int1, int2, b'.', frac0, frac1]
            if int0.is_ascii_digit()
                && int1.is_ascii_digit()
                && int2.is_ascii_digit()
                && frac0.is_ascii_digit()
                && frac1.is_ascii_digit() =>
        {
            let lo = u32::from(int0 - b'0') * 10_000
                + u32::from(int1 - b'0') * 1_000
                + u32::from(int2 - b'0') * 100
                + u32::from(frac0 - b'0') * 10
                + u32::from(frac1 - b'0');
            Ok(Decimal::from_parts(lo, 0, 0, false, 2))
        }
        // "NN.XX" (e.g. "15.25")
        [int0, int1, b'.', frac0, frac1]
            if int0.is_ascii_digit()
                && int1.is_ascii_digit()
                && frac0.is_ascii_digit()
                && frac1.is_ascii_digit() =>
        {
            let lo = u32::from(int0 - b'0') * 1_000
                + u32::from(int1 - b'0') * 100
                + u32::from(frac0 - b'0') * 10
                + u32::from(frac1 - b'0');
            Ok(Decimal::from_parts(lo, 0, 0, false, 2))
        }
        // "NNN.X" (e.g. "100.0")
        [int0, int1, int2, b'.', frac0]
            if int0.is_ascii_digit()
                && int1.is_ascii_digit()
                && int2.is_ascii_digit()
                && frac0.is_ascii_digit() =>
        {
            let lo = u32::from(int0 - b'0') * 1_000
                + u32::from(int1 - b'0') * 100
                + u32::from(int2 - b'0') * 10
                + u32::from(frac0 - b'0');
            Ok(Decimal::from_parts(lo, 0, 0, false, 1))
        }
        // 1..=3-digit unsigned integer (e.g. "0", "10", "100")
        [int0] if int0.is_ascii_digit() => {
            Ok(Decimal::from_parts(u32::from(int0 - b'0'), 0, 0, false, 0))
        }
        [int0, int1] if int0.is_ascii_digit() && int1.is_ascii_digit() => {
            let lo = u32::from(int0 - b'0') * 10 + u32::from(int1 - b'0');
            Ok(Decimal::from_parts(lo, 0, 0, false, 0))
        }
        [int0, int1, int2]
            if int0.is_ascii_digit() && int1.is_ascii_digit() && int2.is_ascii_digit() =>
        {
            let lo =
                u32::from(int0 - b'0') * 100 + u32::from(int1 - b'0') * 10 + u32::from(int2 - b'0');
            Ok(Decimal::from_parts(lo, 0, 0, false, 0))
        }
        _ => Decimal::from_str(input).or_else(|err| {
            if input.contains(['e', 'E']) {
                Decimal::from_scientific(input)
            } else {
                Err(err)
            }
        }),
    }
}

struct FastDecimalSeed;

impl<'de> DeserializeSeed<'de> for FastDecimalSeed {
    type Value = Decimal;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FastDecimalVisitor;

        impl Visitor<'_> for FastDecimalVisitor {
            type Value = Decimal;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Decimal string or number")
            }

            #[inline]
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                fast_poly_decimal(v)
                    .map_err(|_err| de::Error::invalid_value(de::Unexpected::Str(v), &self))
            }

            #[inline]
            fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                std::str::from_utf8(v)
                    .ok()
                    .and_then(|s| fast_poly_decimal(s).ok())
                    .ok_or_else(|| de::Error::invalid_value(de::Unexpected::Bytes(v), &self))
            }

            #[inline]
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(Decimal::from(v))
            }

            #[inline]
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(Decimal::from(v))
            }

            #[inline]
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Decimal::try_from(v)
                    .map_err(|_err| de::Error::invalid_value(de::Unexpected::Float(v), &self))
            }
        }

        deserializer.deserialize_any(FastDecimalVisitor)
    }
}

fn deserialize_orderbook_levels<'de, D>(deserializer: D) -> Result<Vec<OrderBookLevel>, D::Error>
where
    D: Deserializer<'de>,
{
    struct LevelsVisitor;

    impl<'de> Visitor<'de> for LevelsVisitor {
        type Value = Vec<OrderBookLevel>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a sequence of orderbook levels")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut inline: [Option<OrderBookLevel>; INLINE_LEVEL_CAP] =
                [const { None }; INLINE_LEVEL_CAP];
            let mut len = 0_usize;

            while len < INLINE_LEVEL_CAP {
                if let Some(level) = seq.next_element::<OrderBookLevel>()? {
                    inline[len] = Some(level);
                    len += 1;
                } else {
                    let mut out = Vec::with_capacity(len);
                    for slot in inline.iter_mut().take(len) {
                        if let Some(level) = slot.take() {
                            out.push(level);
                        }
                    }
                    return Ok(out);
                }
            }

            if let Some(extra) = seq.next_element::<OrderBookLevel>()? {
                let mut out = Vec::with_capacity(INLINE_LEVEL_CAP * 2);
                for slot in &mut inline {
                    if let Some(level) = slot.take() {
                        out.push(level);
                    }
                }
                out.push(extra);
                while let Some(level) = seq.next_element::<OrderBookLevel>()? {
                    out.push(level);
                }
                Ok(out)
            } else {
                let mut out = Vec::with_capacity(len);
                for slot in &mut inline {
                    if let Some(level) = slot.take() {
                        out.push(level);
                    }
                }
                Ok(out)
            }
        }
    }

    deserializer.deserialize_seq(LevelsVisitor)
}

struct CowStrSeed;

impl<'de> DeserializeSeed<'de> for CowStrSeed {
    type Value = Cow<'de, str>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct CowStrVisitor;

        impl<'de> Visitor<'de> for CowStrVisitor {
            type Value = Cow<'de, str>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(Cow::Owned(v.to_owned()))
            }

            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(Cow::Borrowed(v))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(Cow::Owned(v))
            }
        }

        deserializer.deserialize_str(CowStrVisitor)
    }
}

enum EventTag<'de> {
    Str(Cow<'de, str>),
    Other,
}

struct EventTagSeed;

impl<'de> DeserializeSeed<'de> for EventTagSeed {
    type Value = EventTag<'de>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EventTagVisitor;

        impl<'de> Visitor<'de> for EventTagVisitor {
            type Value = EventTag<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an event_type string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(EventTag::Str(Cow::Owned(v.to_owned())))
            }

            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(EventTag::Str(Cow::Borrowed(v)))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(EventTag::Str(Cow::Owned(v)))
            }

            fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(EventTag::Other)
            }

            fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(EventTag::Other)
            }

            fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(EventTag::Other)
            }

            fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(EventTag::Other)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(EventTag::Other)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                drain_seq(&mut seq)?;
                Ok(EventTag::Other)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(EventTag::Other)
            }
        }

        deserializer.deserialize_any(EventTagVisitor)
    }
}

/// Lightweight borrowed/owned JSON value used only when non-tag fields precede `event_type`.
enum BufferedValue<'de> {
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Str(&'de str),
    String(String),
    Null,
    Seq(Vec<BufferedValue<'de>>),
    Map(Vec<(Cow<'de, str>, BufferedValue<'de>)>),
}

struct BufferedValueSeed;

impl<'de> DeserializeSeed<'de> for BufferedValueSeed {
    type Value = BufferedValue<'de>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BufferedValueVisitor;

        impl<'de> Visitor<'de> for BufferedValueVisitor {
            type Value = BufferedValue<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(BufferedValue::Bool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(BufferedValue::I64(v))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(BufferedValue::U64(v))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(BufferedValue::F64(v))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BufferedValue::String(v.to_owned()))
            }

            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(BufferedValue::Str(v))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(BufferedValue::String(v))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(BufferedValue::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element_seed(BufferedValueSeed)? {
                    items.push(item);
                }
                Ok(BufferedValue::Seq(items))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries = Vec::new();
                while let Some(key) = map.next_key_seed(CowStrSeed)? {
                    let value = map.next_value_seed(BufferedValueSeed)?;
                    entries.push((key, value));
                }
                Ok(BufferedValue::Map(entries))
            }
        }

        deserializer.deserialize_any(BufferedValueVisitor)
    }
}

impl BufferedValue<'_> {
    #[cold]
    fn unexpected(&self) -> de::Unexpected<'_> {
        match self {
            Self::Bool(v) => de::Unexpected::Bool(*v),
            Self::I64(v) => de::Unexpected::Signed(*v),
            Self::U64(v) => de::Unexpected::Unsigned(*v),
            Self::F64(v) => de::Unexpected::Float(*v),
            Self::Str(v) => de::Unexpected::Str(v),
            Self::String(v) => de::Unexpected::Str(v),
            Self::Null => de::Unexpected::Unit,
            Self::Seq(_) => de::Unexpected::Seq,
            Self::Map(_) => de::Unexpected::Map,
        }
    }
}

impl<'de> IntoDeserializer<'de, ValueError> for BufferedValue<'de> {
    type Deserializer = BufferedValueDeserializer<'de>;

    fn into_deserializer(self) -> Self::Deserializer {
        BufferedValueDeserializer(self)
    }
}

struct BufferedValueDeserializer<'de>(BufferedValue<'de>);

impl<'de> Deserializer<'de> for BufferedValueDeserializer<'de> {
    type Error = ValueError;

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple
        tuple_struct map struct identifier ignored_any
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            BufferedValue::Null => visitor.visit_none(),
            other => visitor.visit_some(Self(other)),
        }
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            BufferedValue::Str(v) => visitor.visit_enum(v.into_deserializer()),
            BufferedValue::String(v) => {
                visitor.visit_enum(StrDeserializer::<ValueError>::new(v.as_str()))
            }
            BufferedValue::Map(v) => {
                let mut map_de = MapDeserializer::new(v.into_iter());
                let value = visitor.visit_enum(MapAccessDeserializer::new(&mut map_de))?;
                map_de.end()?;
                Ok(value)
            }
            other => Err(de::Error::invalid_type(
                other.unexpected(),
                &"string or map",
            )),
        }
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            BufferedValue::Bool(v) => visitor.visit_bool(v),
            BufferedValue::I64(v) => visitor.visit_i64(v),
            BufferedValue::U64(v) => visitor.visit_u64(v),
            BufferedValue::F64(v) => visitor.visit_f64(v),
            BufferedValue::Str(v) => visitor.visit_borrowed_str(v),
            BufferedValue::String(v) => visitor.visit_string(v),
            BufferedValue::Null => visitor.visit_unit(),
            BufferedValue::Seq(v) => {
                let mut seq_de = SeqDeserializer::new(v.into_iter());
                let value = visitor.visit_seq(&mut seq_de)?;
                seq_de.end()?;
                Ok(value)
            }
            BufferedValue::Map(v) => {
                let mut map_de = MapDeserializer::new(v.into_iter());
                let value = visitor.visit_map(&mut map_de)?;
                map_de.end()?;
                Ok(value)
            }
        }
    }
}

/// Zero-allocation key wrapper that flags a second `"event_type"` key in the same object.
struct DupCheckingKeySeed<'flag, K> {
    inner: K,
    dup_event_type: &'flag mut bool,
}

impl<'de, K> DeserializeSeed<'de> for DupCheckingKeySeed<'_, K>
where
    K: DeserializeSeed<'de>,
{
    type Value = K::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DupCheckingKeyDeserializer<'flag, D> {
            inner: D,
            dup_event_type: &'flag mut bool,
        }

        impl<'de, D> Deserializer<'de> for DupCheckingKeyDeserializer<'_, D>
        where
            D: Deserializer<'de>,
        {
            type Error = D::Error;

            fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                struct WrapKeyVisitor<'flag, V> {
                    inner: V,
                    dup_event_type: &'flag mut bool,
                }

                impl<'de, V> Visitor<'de> for WrapKeyVisitor<'_, V>
                where
                    V: Visitor<'de>,
                {
                    type Value = V::Value;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        self.inner.expecting(formatter)
                    }

                    #[inline]
                    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        if v == "event_type" {
                            *self.dup_event_type = true;
                        }
                        self.inner.visit_borrowed_str(v)
                    }

                    #[inline]
                    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        if v == "event_type" {
                            *self.dup_event_type = true;
                        }
                        self.inner.visit_str(v)
                    }

                    #[inline]
                    fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        if v == "event_type" {
                            *self.dup_event_type = true;
                        }
                        self.inner.visit_string(v)
                    }

                    #[inline]
                    fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        if v == b"event_type" {
                            *self.dup_event_type = true;
                        }
                        self.inner.visit_bytes(v)
                    }

                    #[inline]
                    fn visit_borrowed_bytes<E>(self, v: &'de [u8]) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        if v == b"event_type" {
                            *self.dup_event_type = true;
                        }
                        self.inner.visit_borrowed_bytes(v)
                    }

                    #[inline]
                    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        self.inner.visit_bool(v)
                    }

                    #[inline]
                    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        self.inner.visit_i64(v)
                    }

                    #[inline]
                    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        self.inner.visit_u64(v)
                    }

                    #[inline]
                    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        self.inner.visit_f64(v)
                    }

                    #[inline]
                    fn visit_unit<E>(self) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        self.inner.visit_unit()
                    }

                    fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
                    where
                        A: SeqAccess<'de>,
                    {
                        self.inner.visit_seq(seq)
                    }

                    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
                    where
                        A: MapAccess<'de>,
                    {
                        self.inner.visit_map(map)
                    }
                }

                self.inner.deserialize_identifier(WrapKeyVisitor {
                    inner: visitor,
                    dup_event_type: self.dup_event_type,
                })
            }

            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map struct enum ignored_any
            }

            fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                self.deserialize_identifier(visitor)
            }
        }

        self.inner.deserialize(DupCheckingKeyDeserializer {
            inner: deserializer,
            dup_event_type: self.dup_event_type,
        })
    }
}

/// Single-pass map deserializer that replays any fields buffered before `event_type`
/// and then streams all remaining fields directly from the underlying `MapAccess`.
struct RemainingMapDeserializer<'map, 'de, A> {
    prefix: VecDeque<(Cow<'de, str>, BufferedValue<'de>)>,
    map: &'map mut A,
    reading_prefix: bool,
    duplicate_event_type: &'map mut bool,
}

impl<'map, 'de, A> RemainingMapDeserializer<'map, 'de, A> {
    fn new(
        prefix: VecDeque<(Cow<'de, str>, BufferedValue<'de>)>,
        map: &'map mut A,
        duplicate_event_type: &'map mut bool,
    ) -> Self {
        Self {
            prefix,
            map,
            reading_prefix: false,
            duplicate_event_type,
        }
    }
}

impl<'de, A> MapAccess<'de> for RemainingMapDeserializer<'_, 'de, A>
where
    A: MapAccess<'de>,
{
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        if let Some((key, _)) = self.prefix.front() {
            self.reading_prefix = true;
            return match key {
                Cow::Borrowed(s) => seed
                    .deserialize(BorrowedStrDeserializer::<ValueError>::new(s))
                    .map(Some)
                    .map_err(de::Error::custom),
                Cow::Owned(s) => seed
                    .deserialize(StrDeserializer::<ValueError>::new(s.as_str()))
                    .map(Some)
                    .map_err(de::Error::custom),
            };
        }
        self.reading_prefix = false;
        self.map.next_key_seed(DupCheckingKeySeed {
            inner: seed,
            dup_event_type: self.duplicate_event_type,
        })
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        if core::mem::take(self.duplicate_event_type) {
            return Err(de::Error::duplicate_field("event_type"));
        }
        if self.reading_prefix {
            self.reading_prefix = false;
            if let Some((_, val)) = self.prefix.pop_front() {
                return seed
                    .deserialize(val.into_deserializer())
                    .map_err(de::Error::custom);
            }
        }
        self.map.next_value_seed(seed)
    }

    fn size_hint(&self) -> Option<usize> {
        self.map
            .size_hint()
            .map(|remaining| self.prefix.len() + remaining)
    }
}

struct IsEventTypeKey;

impl<'de> DeserializeSeed<'de> for IsEventTypeKey {
    type Value = bool;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct IsEventTypeVisitor;

        impl Visitor<'_> for IsEventTypeVisitor {
            type Value = bool;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a field key")
            }

            #[inline]
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(v == "event_type")
            }
        }

        deserializer.deserialize_identifier(IsEventTypeVisitor)
    }
}

fn drain_remaining_map<'de, A>(map: &mut A, saw_dup: bool) -> Result<(), A::Error>
where
    A: MapAccess<'de>,
{
    if saw_dup {
        return Err(de::Error::duplicate_field("event_type"));
    }
    while let Some(is_dup) = map.next_key_seed(IsEventTypeKey)? {
        if is_dup {
            return Err(de::Error::duplicate_field("event_type"));
        }
        let _: IgnoredAny = map.next_value()?;
    }
    Ok(())
}

impl<'de, A> Deserializer<'de> for RemainingMapDeserializer<'_, 'de, A>
where
    A: MapAccess<'de>,
{
    type Error = A::Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_map(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

fn deserialize_known_event<'de, D>(
    event_type: &str,
    deserializer: D,
) -> Result<Option<WsMessage>, D::Error>
where
    D: Deserializer<'de>,
{
    match event_type {
        "book" => BookUpdate::deserialize(deserializer).map(|m| Some(WsMessage::Book(m))),
        "price_change" => {
            PriceChange::deserialize(deserializer).map(|m| Some(WsMessage::PriceChange(m)))
        }
        "tick_size_change" => {
            TickSizeChange::deserialize(deserializer).map(|m| Some(WsMessage::TickSizeChange(m)))
        }
        "last_trade_price" => {
            LastTradePrice::deserialize(deserializer).map(|m| Some(WsMessage::LastTradePrice(m)))
        }
        "best_bid_ask" => {
            BestBidAsk::deserialize(deserializer).map(|m| Some(WsMessage::BestBidAsk(m)))
        }
        "new_market" => NewMarket::deserialize(deserializer).map(|m| Some(WsMessage::NewMarket(m))),
        "market_resolved" => {
            MarketResolved::deserialize(deserializer).map(|m| Some(WsMessage::MarketResolved(m)))
        }
        "trade" => TradeMessage::deserialize(deserializer).map(|m| Some(WsMessage::Trade(m))),
        "order" => OrderMessage::deserialize(deserializer).map(|m| Some(WsMessage::Order(m))),
        _ => {
            let _: IgnoredAny = IgnoredAny::deserialize(deserializer)?;
            Ok(None)
        }
    }
}

fn drain_seq<'de, A>(seq: &mut A) -> Result<(), A::Error>
where
    A: SeqAccess<'de>,
{
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

#[inline]
fn skip_json_ws(bytes: &[u8], pos: &mut usize) {
    while let Some(&b) = bytes.get(*pos) {
        if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            *pos += 1;
        } else {
            break;
        }
    }
}

/// Produce a genuine `serde_json::Error` (with accurate category/line/column) for a
/// syntax, nesting-depth, or EOF violation detected while slicing `text`.
#[cold]
fn json_syntax_error(text: &str, pos: usize) -> serde_json::Error {
    match serde_json::from_str::<serde_json::Value>(text) {
        Err(err) => err,
        Ok(_) => match text
            .get(..pos)
            .and_then(|prefix| serde_json::from_str::<serde_json::Value>(prefix).err())
            .or_else(|| serde_json::from_str::<serde_json::Value>("[").err())
        {
            Some(err) => err,
            None => unreachable!("truncated JSON array always fails"),
        },
    }
}

#[cold]
fn json_slice_error(text: &str, pos: usize) -> serde_json::Error {
    json_syntax_error(text, pos)
}

#[inline]
fn scan_json_string(text: &str, pos: &mut usize) -> Result<(), serde_json::Error> {
    let bytes = text.as_bytes();
    let Some(&b'"') = bytes.get(*pos) else {
        return Err(json_slice_error(text, *pos));
    };
    *pos += 1;
    loop {
        let Some(tail) = bytes.get(*pos..) else {
            return Err(json_slice_error(text, bytes.len()));
        };
        let Some(rel) = tail
            .iter()
            .position(|&c| c == b'"' || c == b'\\' || c < 0x20)
        else {
            return Err(json_slice_error(text, bytes.len()));
        };
        *pos += rel;
        match bytes.get(*pos) {
            Some(&b'"') => {
                *pos += 1;
                return Ok(());
            }
            Some(&b'\\') => {
                *pos += 1;
                let Some(&esc) = bytes.get(*pos) else {
                    return Err(json_slice_error(text, bytes.len()));
                };
                match esc {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                        *pos += 1;
                    }
                    b'u' => {
                        *pos += 1;
                        let Some(hex) = bytes.get(*pos..*pos + 4) else {
                            return Err(json_slice_error(text, bytes.len()));
                        };
                        if !hex.iter().all(u8::is_ascii_hexdigit) {
                            return Err(json_slice_error(text, *pos));
                        }
                        *pos += 4;
                    }
                    _ => return Err(json_slice_error(text, *pos)),
                }
            }
            Some(_) => return Err(json_slice_error(text, *pos)),
            None => return Err(json_slice_error(text, bytes.len())),
        }
    }
}

#[inline]
fn scan_json_number(text: &str, pos: &mut usize) -> Result<(), serde_json::Error> {
    let bytes = text.as_bytes();
    if bytes.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    match bytes.get(*pos) {
        Some(&b'0') => {
            *pos += 1;
        }
        Some(b'1'..=b'9') => {
            *pos += 1;
            while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
                *pos += 1;
            }
        }
        _ => return Err(json_slice_error(text, *pos)),
    }
    if bytes.get(*pos) == Some(&b'.') {
        *pos += 1;
        if !matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            return Err(json_slice_error(text, *pos));
        }
        while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            *pos += 1;
        }
    }
    if matches!(bytes.get(*pos), Some(b'e' | b'E')) {
        *pos += 1;
        if matches!(bytes.get(*pos), Some(b'+' | b'-')) {
            *pos += 1;
        }
        if !matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            return Err(json_slice_error(text, *pos));
        }
        while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            *pos += 1;
        }
    }
    if let Some(&next) = bytes.get(*pos)
        && !matches!(next, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}')
    {
        return Err(json_slice_error(text, *pos));
    }
    Ok(())
}

#[inline]
fn scan_json_literal(
    text: &str,
    pos: &mut usize,
    expected: &[u8],
) -> Result<(), serde_json::Error> {
    let bytes = text.as_bytes();
    if bytes.get(*pos..*pos + expected.len()) == Some(expected) {
        *pos += expected.len();
        Ok(())
    } else {
        Err(json_slice_error(text, *pos))
    }
}

const MAX_JSON_DEPTH: usize = 128;

fn scan_json_value(text: &str, pos: &mut usize, depth: usize) -> Result<(), serde_json::Error> {
    match text.as_bytes().get(*pos) {
        Some(b'"') => scan_json_string(text, pos),
        Some(b'-' | b'0'..=b'9') => scan_json_number(text, pos),
        Some(b't') => scan_json_literal(text, pos, b"true"),
        Some(b'f') => scan_json_literal(text, pos, b"false"),
        Some(b'n') => scan_json_literal(text, pos, b"null"),
        Some(b'{') => scan_json_object(text, pos, depth + 1),
        Some(b'[') => scan_json_array(text, pos, depth + 1),
        _ => Err(json_slice_error(text, *pos)),
    }
}

fn scan_json_object(text: &str, pos: &mut usize, depth: usize) -> Result<(), serde_json::Error> {
    if depth >= MAX_JSON_DEPTH {
        return Err(json_syntax_error(text, *pos));
    }
    let bytes = text.as_bytes();
    *pos += 1; // skip '{'
    skip_json_ws(bytes, pos);
    if bytes.get(*pos) == Some(&b'}') {
        *pos += 1;
        return Ok(());
    }
    loop {
        scan_json_string(text, pos)?;
        skip_json_ws(bytes, pos);
        if bytes.get(*pos) != Some(&b':') {
            return Err(json_slice_error(text, *pos));
        }
        *pos += 1;
        skip_json_ws(bytes, pos);
        scan_json_value(text, pos, depth)?;
        skip_json_ws(bytes, pos);
        match bytes.get(*pos) {
            Some(&b',') => {
                *pos += 1;
                skip_json_ws(bytes, pos);
            }
            Some(&b'}') => {
                *pos += 1;
                return Ok(());
            }
            None => return Err(json_slice_error(text, bytes.len())),
            Some(_) => return Err(json_slice_error(text, *pos)),
        }
    }
}

fn scan_json_array(text: &str, pos: &mut usize, depth: usize) -> Result<(), serde_json::Error> {
    if depth >= MAX_JSON_DEPTH {
        return Err(json_syntax_error(text, *pos));
    }
    let bytes = text.as_bytes();
    *pos += 1; // skip '['
    skip_json_ws(bytes, pos);
    if bytes.get(*pos) == Some(&b']') {
        *pos += 1;
        return Ok(());
    }
    loop {
        scan_json_value(text, pos, depth)?;
        skip_json_ws(bytes, pos);
        match bytes.get(*pos) {
            Some(&b',') => {
                *pos += 1;
                skip_json_ws(bytes, pos);
            }
            Some(&b']') => {
                *pos += 1;
                return Ok(());
            }
            None => return Err(json_slice_error(text, bytes.len())),
            Some(_) => return Err(json_slice_error(text, *pos)),
        }
    }
}

enum ArrayStep<'text> {
    Elem(&'text str, bool),
    End,
}

/// Slices the next top-level element from a JSON array starting at `*pos` (just after `[`).
///
/// Returns `Ok(ArrayStep::Elem(elem_str, is_last))` for each element, `Ok(ArrayStep::End)` when
/// `]` is reached, or `Err` on any RFC 8259 syntax, nesting-depth, or EOF violation.
fn next_json_array_element<'text>(
    text: &'text str,
    pos: &mut usize,
    allow_end: bool,
) -> Result<ArrayStep<'text>, serde_json::Error> {
    let bytes = text.as_bytes();
    skip_json_ws(bytes, pos);
    let Some(&first) = bytes.get(*pos) else {
        return Err(json_slice_error(text, bytes.len()));
    };
    if first == b']' {
        if allow_end {
            *pos += 1;
            return Ok(ArrayStep::End);
        }
        return Err(json_slice_error(text, *pos));
    }

    let elem_start = *pos;
    // Outer `[` accounts for depth 1, matching serde_json's 128 recursion limit (max 127 nested).
    scan_json_value(text, pos, 1)?;
    let elem_end = *pos;
    let elem = text.get(elem_start..elem_end).unwrap_or("");

    skip_json_ws(bytes, pos);
    match bytes.get(*pos) {
        Some(b',') => {
            *pos += 1;
            Ok(ArrayStep::Elem(elem, false))
        }
        Some(b']') => {
            *pos += 1;
            Ok(ArrayStep::Elem(elem, true))
        }
        None => Err(json_slice_error(text, bytes.len())),
        Some(_) => Err(json_slice_error(text, *pos)),
    }
}

fn parse_batch_object(
    elem_str: &str,
    interest: MessageInterest,
) -> crate::Result<Option<WsMessage>> {
    struct BatchObjectVisitor {
        interest: MessageInterest,
    }

    impl<'de> Visitor<'de> for BatchObjectVisitor {
        type Value = Option<WsMessage>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a WebSocket message object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut prefix: VecDeque<(Cow<'de, str>, BufferedValue<'de>)> = VecDeque::new();

            while let Some(key) = map.next_key_seed(CowStrSeed)? {
                if key == "event_type" {
                    return match map.next_value_seed(EventTagSeed)? {
                        EventTag::Str(event_type) => {
                            if !self.interest.is_interested_in_event(&event_type) {
                                drain_remaining_map(&mut map, false)?;
                                return Ok(None);
                            }

                            let mut dup_event_type = false;
                            let de = RemainingMapDeserializer::new(
                                prefix,
                                &mut map,
                                &mut dup_event_type,
                            );
                            let msg = deserialize_known_event(&event_type, de)?;
                            drain_remaining_map(&mut map, dup_event_type)?;
                            Ok(msg)
                        }
                        EventTag::Other => {
                            drain_remaining_map(&mut map, false)?;
                            Ok(None)
                        }
                    };
                }
                let value = map.next_value_seed(BufferedValueSeed)?;
                prefix.push_back((key, value));
            }

            Ok(None)
        }
    }

    let mut de = serde_json::Deserializer::from_str(elem_str);
    match de.deserialize_map(BatchObjectVisitor { interest }) {
        Ok(msg) => {
            de.end()?;
            Ok(msg)
        }
        Err(err) => {
            // Validate that the isolated slice is syntactically valid RFC 8259 JSON
            // (propagating any syntax/EOF/nesting error) before skipping a semantically
            // malformed batch element.
            let _: serde_json::Value = serde_json::from_str(elem_str)?;
            #[cfg(feature = "tracing")]
            warn!(error = %err, "Skipping unknown/invalid WS event in batch");
            #[cfg(not(feature = "tracing"))]
            let _ = err;
            Ok(None)
        }
    }
}

fn parse_single_object(text: &str, interest: MessageInterest) -> crate::Result<Vec<WsMessage>> {
    struct RootObjectVisitor {
        interest: MessageInterest,
    }

    impl<'de> Visitor<'de> for RootObjectVisitor {
        type Value = Vec<WsMessage>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a WebSocket message object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut prefix: VecDeque<(Cow<'de, str>, BufferedValue<'de>)> = VecDeque::new();

            while let Some(key) = map.next_key_seed(CowStrSeed)? {
                if key == "event_type" {
                    return match map.next_value_seed(EventTagSeed)? {
                        EventTag::Str(event_type) => {
                            if !self.interest.is_interested_in_event(&event_type) {
                                drain_remaining_map(&mut map, false)?;
                                return Ok(Vec::new());
                            }
                            let mut dup_event_type = false;
                            let de = RemainingMapDeserializer::new(
                                prefix,
                                &mut map,
                                &mut dup_event_type,
                            );
                            let msg = deserialize_known_event(&event_type, de)?;
                            drain_remaining_map(&mut map, dup_event_type)?;
                            Ok(match msg {
                                Some(msg) => vec![msg],
                                None => Vec::new(),
                            })
                        }
                        EventTag::Other => {
                            drain_remaining_map(&mut map, false)?;
                            Ok(Vec::new())
                        }
                    };
                }
                let value = map.next_value_seed(BufferedValueSeed)?;
                prefix.push_back((key, value));
            }

            Ok(Vec::new())
        }
    }

    let mut de = serde_json::Deserializer::from_str(text);
    let messages = de.deserialize_map(RootObjectVisitor { interest })?;
    de.end()?;
    Ok(messages)
}

/// Deserialize messages from the byte slice, filtering by interest.
///
/// Validates UTF-8 once up front and inspects `event_type` in a single streaming pass without
/// allocating a `serde_json::Value` DOM tree. Uninterested single-object frames return an empty
/// `Vec` with zero allocations for flat objects (and at most a single 8-byte `serde_json`
/// `Deserializer::scratch` buffer when `IgnoredAny` skips nested `{`/`[` containers).
///
/// For arrays, elements are isolated via an RFC 8259 boundary slicer (matching `serde_json`'s 128
/// recursion limit) and decoded independently with zero `Value` DOM and zero element cloning:
/// unknown or semantically malformed elements (including duplicate `"event_type"` keys) are
/// skipped while true JSON syntax, UTF-8, nesting-depth, or truncated-EOF errors propagate.
pub fn parse_if_interested(
    bytes: &[u8],
    interest: &MessageInterest,
) -> crate::Result<Vec<WsMessage>> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        let Err(err) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            unreachable!("invalid UTF-8 bytes always fail serde_json::Value parsing");
        };
        return Err(err.into());
    };

    let raw = text.as_bytes();
    let mut pos = 0_usize;
    skip_json_ws(raw, &mut pos);
    let Some(&first) = raw.get(pos) else {
        return Err(json_syntax_error(text, raw.len()).into());
    };

    match first {
        b'{' => parse_single_object(text, *interest),
        b'[' => {
            pos += 1;
            let mut out = Vec::new();

            let mut allow_end = true;
            while let ArrayStep::Elem(elem, is_last) =
                next_json_array_element(text, &mut pos, allow_end)?
            {
                if elem.as_bytes().first() == Some(&b'{') {
                    if let Some(msg) = parse_batch_object(elem, *interest)? {
                        out.push(msg);
                    }
                } else {
                    let _: serde_json::Value = serde_json::from_str(elem)?;
                }
                if is_last {
                    break;
                }
                allow_end = false;
            }

            skip_json_ws(raw, &mut pos);
            if pos != raw.len() {
                return Err(json_syntax_error(text, raw.len()).into());
            }
            Ok(out)
        }
        _ => {
            let _: serde_json::Value = serde_json::from_str(text)?;
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::str::FromStr as _;

    use rust_decimal_macros::dec;

    use super::*;
    use crate::types::b256;

    // Test market condition ID
    const TEST_MARKET: B256 =
        b256!("0000000000000000000000000000000000000000000000000000000000000001");

    fn matches_interest(msg: &WsMessage, interest: MessageInterest) -> bool {
        match msg {
            WsMessage::Book(_) => interest.contains(MessageInterest::BOOK),
            WsMessage::PriceChange(_) => interest.contains(MessageInterest::PRICE_CHANGE),
            WsMessage::TickSizeChange(_) => interest.contains(MessageInterest::TICK_SIZE),
            WsMessage::LastTradePrice(_) => interest.contains(MessageInterest::LAST_TRADE_PRICE),
            WsMessage::BestBidAsk(_) => interest.contains(MessageInterest::BEST_BID_ASK),
            WsMessage::NewMarket(_) => interest.contains(MessageInterest::NEW_MARKET),
            WsMessage::MarketResolved(_) => interest.contains(MessageInterest::MARKET_RESOLVED),
            WsMessage::Trade(_) => interest.contains(MessageInterest::TRADE),
            WsMessage::Order(_) => interest.contains(MessageInterest::ORDER),
        }
    }

    #[test]
    fn parse_book_message() {
        let json = r#"{
            "event_type": "book",
            "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
            "timestamp": "1234567890",
            "bids": [{"price": "0.5", "size": "100"}],
            "asks": [{"price": "0.51", "size": "50"}]
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::Book(book) => {
                assert_eq!(book.asset_id, U256::from_str("106585164761922456203746651621390029417453862034640469075081961934906147433548").unwrap());
                assert_eq!(book.market, TEST_MARKET);
                assert_eq!(book.bids.len(), 1);
                assert_eq!(book.asks.len(), 1);
            }
            _ => panic!("Expected Book message"),
        }
    }

    #[test]
    fn parse_price_change_message() {
        let json = r#"{
            "event_type": "price_change",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000002",
            "timestamp": "1234567890",
            "price_changes": [{
                "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                "price": "0.52",
                "size": "10",
                "side": "BUY"
            }]
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::PriceChange(price) => {
                let changes = &price.price_changes[0];

                assert_eq!(changes.asset_id, U256::from_str("106585164761922456203746651621390029417453862034640469075081961934906147433548").unwrap());
                assert_eq!(changes.side, Side::Buy);
                assert_eq!(changes.size.unwrap(), Decimal::TEN);
            }
            _ => panic!("Expected PriceChange message"),
        }
    }

    #[test]
    fn parse_price_change_interest_message() {
        let json = r#"{
            "event_type": "price_change",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000003",
            "timestamp": "1234567890",
            "price_changes": [
                {
                    "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                    "price": "0.10",
                    "side": "BUY",
                    "hash": "abc",
                    "best_bid": "0.11",
                    "best_ask": "0.12"
                },
                {
                    "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                    "price": "0.90",
                    "size": "5",
                    "side": "SELL"
                }
            ]
        }"#;

        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::ALL).unwrap();
        assert_eq!(msgs.len(), 1);

        match &msgs[0] {
            WsMessage::PriceChange(price) => {
                let expected =
                    b256!("0000000000000000000000000000000000000000000000000000000000000003");
                assert_eq!(price.market, expected);

                let changes = &price.price_changes;
                assert_eq!(changes.len(), 2);

                assert_eq!(changes[0].asset_id, U256::from_str("106585164761922456203746651621390029417453862034640469075081961934906147433548").unwrap());
                assert_eq!(changes[0].best_bid, Some(dec!(0.11)));
                assert_eq!(changes[0].price, dec!(0.10));
                assert!(changes[0].size.is_none());

                assert_eq!(changes[1].asset_id, U256::from_str("106585164761922456203746651621390029417453862034640469075081961934906147433548").unwrap());
                assert_eq!(changes[1].best_bid, None);
                assert_eq!(changes[1].size, Some(dec!(5)));
                assert_eq!(changes[1].price, dec!(0.90));
            }
            _ => panic!("Expected first price change"),
        }
    }

    #[test]
    fn parse_batch_messages() {
        let json = r#"[
            {
                "event_type": "book",
                "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
                "timestamp": "1234567890",
                "bids": [{"price": "0.5", "size": "100"}],
                "asks": []
            },
            {
                "event_type": "price_change",
                "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
                "timestamp": "1234567891",
                "price_changes": [{
                    "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                    "price": "0.51",
                    "side": "BUY"
                }]
            },
            {
                "event_type": "last_trade_price",
                "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
                "price": "0.6",
                "timestamp": "1234567892"
            }
        ]"#;

        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::ALL).unwrap();
        assert_eq!(msgs.len(), 3);

        assert!(
            matches!(&msgs[0], WsMessage::Book(b) if b.asset_id == U256::from_str("106585164761922456203746651621390029417453862034640469075081961934906147433548").unwrap())
        );
        assert!(matches!(&msgs[1], WsMessage::PriceChange(p) if p.market == TEST_MARKET));
        assert!(
            matches!(&msgs[2], WsMessage::LastTradePrice(l) if l.asset_id == U256::from_str("106585164761922456203746651621390029417453862034640469075081961934906147433548").unwrap())
        );
    }

    #[test]
    fn parse_batch_filters_by_interest() {
        let json = r#"[
            {
                "event_type": "book",
                "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
                "timestamp": "1234567890",
                "bids": [],
                "asks": []
            },
            {
                "event_type": "trade",
                "id": "trade1",
                "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
                "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                "side": "BUY",
                "size": "10",
                "price": "0.5",
                "status": "MATCHED"
            }
        ]"#;

        // Only interested in BOOK, not TRADE
        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::BOOK).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], WsMessage::Book(_)));

        // Only interested in TRADE, not BOOK
        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::TRADE).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], WsMessage::Trade(_)));

        // Interested in both
        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::ALL).unwrap();
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn parse_best_bid_ask_message() {
        let json = r#"{
            "event_type": "best_bid_ask",
            "market": "0x0005c0d312de0be897668695bae9f32b624b4a1ae8b140c49f08447fcc74f442",
            "asset_id": "85354956062430465315924116860125388538595433819574542752031640332592237464430",
            "best_bid": "0.73",
            "best_ask": "0.77",
            "spread": "0.04",
            "timestamp": "1766789469958"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::BestBidAsk(bba) => {
                assert_eq!(bba.best_bid, dec!(0.73));
                assert_eq!(bba.best_ask, dec!(0.77));
                assert_eq!(bba.spread, dec!(0.04));
            }
            _ => panic!("Expected BestBidAsk message"),
        }
    }

    #[test]
    fn parse_new_market_message() {
        let json = r#"{
            "id": "1031769",
            "question": "Will NVIDIA (NVDA) close above $240 end of January?",
            "market": "0x311d0c4b6671ab54af4970c06fcf58662516f5168997bdda209ec3db5aa6b0c1",
            "slug": "nvda-above-240-on-january-30-2026",
            "description": "This market will resolve to Yes or No.",
            "assets_ids": [
                "76043073756653678226373981964075571318267289248134717369284518995922789326425",
                "31690934263385727664202099278545688007799199447969475608906331829650099442770"
            ],
            "outcomes": ["Yes", "No"],
            "event_message": {
                "id": "125819",
                "ticker": "nvda-above-in-january-2026",
                "slug": "nvda-above-in-january-2026",
                "title": "Will NVIDIA (NVDA) close above ___ end of January?",
                "description": "Market description"
            },
            "timestamp": "1766790415550",
            "event_type": "new_market"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::NewMarket(nm) => {
                assert_eq!(nm.id, "1031769");
                assert_eq!(
                    nm.question,
                    "Will NVIDIA (NVDA) close above $240 end of January?"
                );
                assert_eq!(nm.asset_ids.len(), 2);
                assert_eq!(nm.outcomes, vec!["Yes", "No"]);
                assert!(nm.event_message.is_some());
                let event = nm.event_message.unwrap();
                assert_eq!(event.id, "125819");
                assert_eq!(event.ticker, "nvda-above-in-january-2026");
            }
            _ => panic!("Expected NewMarket message"),
        }
    }

    #[test]
    fn parse_market_resolved_message() {
        let json = r#"{
            "id": "1031769",
            "question": "Will NVIDIA (NVDA) close above $240 end of January?",
            "market": "0x311d0c4b6671ab54af4970c06fcf58662516f5168997bdda209ec3db5aa6b0c1",
            "slug": "nvda-above-240-on-january-30-2026",
            "description": "This market will resolve to Yes or No.",
            "assets_ids": [
                "76043073756653678226373981964075571318267289248134717369284518995922789326425",
                "31690934263385727664202099278545688007799199447969475608906331829650099442770"
            ],
            "outcomes": ["Yes", "No"],
            "winning_asset_id": "76043073756653678226373981964075571318267289248134717369284518995922789326425",
            "winning_outcome": "Yes",
            "event_message": {
                "id": "125819",
                "ticker": "nvda-above-in-january-2026",
                "slug": "nvda-above-in-january-2026",
                "title": "Will NVIDIA (NVDA) close above ___ end of January?",
                "description": "Market description"
            },
            "timestamp": "1766790415550",
            "event_type": "market_resolved"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::MarketResolved(mr) => {
                assert_eq!(mr.id, "1031769");
                assert_eq!(mr.winning_outcome, "Yes");
                assert_eq!(
                    mr.winning_asset_id,
                    U256::from_str("76043073756653678226373981964075571318267289248134717369284518995922789326425").unwrap()
                );
                assert_eq!(mr.asset_ids.len(), 2);
            }
            _ => panic!("Expected MarketResolved message"),
        }
    }

    #[test]
    fn parse_last_trade_price_with_new_fields() {
        let json = r#"{
            "asset_id": "114122071509644379678018727908709560226618148003371446110114509806601493071694",
            "event_type": "last_trade_price",
            "fee_rate_bps": "0",
            "market": "0x6a67b9d828d53862160e470329ffea5246f338ecfffdf2cab45211ec578b0347",
            "price": "0.456",
            "side": "BUY",
            "size": "219.217767",
            "timestamp": "1750428146322"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::LastTradePrice(ltp) => {
                assert_eq!(ltp.price, dec!(0.456));
                assert_eq!(ltp.size, Some(dec!(219.217767)));
                assert_eq!(ltp.fee_rate_bps, Some(Decimal::ZERO));
                assert_eq!(ltp.side, Some(Side::Buy));
            }
            _ => panic!("Expected LastTradePrice message"),
        }
    }

    #[test]
    fn parse_custom_feature_messages_filter_by_interest() {
        let json = r#"[
            {
                "event_type": "best_bid_ask",
                "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
                "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                "best_bid": "0.5",
                "best_ask": "0.6",
                "spread": "0.1",
                "timestamp": "1234567890"
            },
            {
                "event_type": "book",
                "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
                "timestamp": "1234567890",
                "bids": [],
                "asks": []
            }
        ]"#;

        // Only interested in BEST_BID_ASK
        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::BEST_BID_ASK).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], WsMessage::BestBidAsk(_)));

        // Only interested in BOOK
        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::BOOK).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], WsMessage::Book(_)));

        // MARKET includes both
        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::MARKET).unwrap();
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn parse_new_market_without_event_message() {
        let json = r#"{
            "id": "1031769",
            "question": "Will NVIDIA (NVDA) close above $240 end of January?",
            "market": "0x311d0c4b6671ab54af4970c06fcf58662516f5168997bdda209ec3db5aa6b0c1",
            "slug": "nvda-above-240-on-january-30-2026",
            "description": "This market will resolve to Yes or No.",
            "assets_ids": ["106585164761922456203746651621390029417453862034640469075081961934906147433548", "106585164761922456203746651621390029417453862034640469075081961934906147433548"],
            "outcomes": ["Yes", "No"],
            "timestamp": "1766790415550",
            "event_type": "new_market"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::NewMarket(nm) => {
                assert_eq!(nm.id, "1031769");
                assert!(nm.event_message.is_none());
            }
            _ => panic!("Expected NewMarket message"),
        }
    }

    #[test]
    fn parse_market_resolved_without_event_message() {
        let json = r#"{
            "id": "1031769",
            "question": "Will NVIDIA (NVDA) close above $240 end of January?",
            "market": "0x311d0c4b6671ab54af4970c06fcf58662516f5168997bdda209ec3db5aa6b0c1",
            "slug": "nvda-above-240-on-january-30-2026",
            "description": "This market will resolve to Yes or No.",
            "assets_ids": ["106585164761922456203746651621390029417453862034640469075081961934906147433548", "106585164761922456203746651621390029417453862034640469075081961934906147433548"],
            "outcomes": ["Yes", "No"],
            "winning_asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            "winning_outcome": "Yes",
            "timestamp": "1766790415550",
            "event_type": "market_resolved"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::MarketResolved(mr) => {
                assert_eq!(mr.id, "1031769");
                assert!(mr.event_message.is_none());
                assert_eq!(mr.winning_outcome, "Yes");
            }
            _ => panic!("Expected MarketResolved message"),
        }
    }

    #[test]
    fn parse_last_trade_price_without_optional_fields() {
        let json = r#"{
            "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            "event_type": "last_trade_price",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000123",
            "price": "0.5",
            "timestamp": "1750428146322"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::LastTradePrice(ltp) => {
                assert_eq!(ltp.price, dec!(0.5));
                assert!(ltp.size.is_none());
                assert!(ltp.fee_rate_bps.is_none());
                assert!(ltp.side.is_none());
            }
            _ => panic!("Expected LastTradePrice message"),
        }
    }

    #[test]
    fn matches_interest_custom_feature_messages() {
        let bba = WsMessage::BestBidAsk(BestBidAsk {
            market: TEST_MARKET,
            asset_id: U256::from_str(
                "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            )
            .unwrap(),
            best_bid: dec!(0.5),
            best_ask: dec!(0.6),
            spread: dec!(0.1),
            timestamp: 0,
        });
        assert!(matches_interest(&bba, MessageInterest::BEST_BID_ASK));
        assert!(!matches_interest(&bba, MessageInterest::BOOK));
        assert!(matches_interest(&bba, MessageInterest::MARKET));

        let nm = WsMessage::NewMarket(NewMarket {
            id: "1".to_owned(),
            question: "q".to_owned(),
            market: TEST_MARKET,
            slug: "s".to_owned(),
            description: "d".to_owned(),
            asset_ids: vec![],
            outcomes: vec![],
            event_message: None,
            timestamp: 0,
        });
        assert!(matches_interest(&nm, MessageInterest::NEW_MARKET));
        assert!(matches_interest(&nm, MessageInterest::MARKET));

        let mr = WsMessage::MarketResolved(MarketResolved {
            id: "1".to_owned(),
            question: Some("q".to_owned()),
            market: TEST_MARKET,
            slug: Some("s".to_owned()),
            description: Some("d".to_owned()),
            asset_ids: vec![],
            outcomes: vec![],
            winning_asset_id: U256::from_str(
                "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            )
            .unwrap(),
            winning_outcome: "Yes".to_owned(),
            event_message: None,
            timestamp: 0,
        });
        assert!(matches_interest(&mr, MessageInterest::MARKET_RESOLVED));
        assert!(matches_interest(&mr, MessageInterest::MARKET));
    }

    #[test]
    fn parse_if_interested_returns_empty_for_missing_event_type() {
        // Object without event_type field
        let json = r#"{"some_field": "value"}"#;
        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::ALL).unwrap();
        assert!(msgs.is_empty());
    }

    #[test]
    fn parse_if_interested_returns_empty_for_primitive_json() {
        // JSON primitives (not object or array) should return empty
        let msgs = parse_if_interested(b"null", &MessageInterest::ALL).unwrap();
        assert!(msgs.is_empty());

        let msgs = parse_if_interested(b"42", &MessageInterest::ALL).unwrap();
        assert!(msgs.is_empty());

        let msgs = parse_if_interested(b"\"string\"", &MessageInterest::ALL).unwrap();
        assert!(msgs.is_empty());

        let msgs = parse_if_interested(b"true", &MessageInterest::ALL).unwrap();
        assert!(msgs.is_empty());
    }

    // New test: Batch with mixed known + unknown event_type
    #[test]
    fn parse_batch_with_unknown_event_type() {
        let json = r#"[
            {
                "event_type": "book",
                "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
                "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
                "timestamp": "1234567890",
                "bids": [{"price": "0.5", "size": "100"}],
                "asks": []
            },
            {
                "event_type": "SOME_NEW_EVENT",
                "unknown_field": "arbitrary data",
                "another_field": 123
            }
        ]"#;

        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::ALL).unwrap();
        // Should successfully parse the known message and skip the unknown one
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], WsMessage::Book(_)));
    }

    // New test: TradeMessageType Unknown variant
    #[test]
    fn parse_trade_message_with_unknown_type() {
        let json = r#"{
            "event_type": "trade",
            "id": "trade123",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
            "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            "side": "BUY",
            "size": "10",
            "price": "0.5",
            "status": "MATCHED",
            "type": "NEW_TYPE"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::Trade(trade) => {
                assert_eq!(trade.id, "trade123");
                assert_eq!(
                    trade.msg_type,
                    Some(TradeMessageType::Unknown("NEW_TYPE".to_owned()))
                );
            }
            _ => panic!("Expected Trade message"),
        }
    }

    #[test]
    fn parse_trade_message_with_retrying_status() {
        let json = r#"{
            "event_type": "trade",
            "id": "trade123",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
            "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            "side": "BUY",
            "size": "10",
            "price": "0.5",
            "status": "RETRYING",
            "type": "TRADE"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::Trade(trade) => {
                assert_eq!(trade.id, "trade123");
                assert_eq!(trade.status, TradeMessageStatus::Retrying);
            }
            _ => panic!("Expected Trade message"),
        }
    }

    #[test]
    fn parse_trade_message_with_failed_status() {
        let json = r#"{
            "event_type": "trade",
            "id": "trade123",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
            "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            "side": "BUY",
            "size": "10",
            "price": "0.5",
            "status": "FAILED",
            "type": "TRADE"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::Trade(trade) => {
                assert_eq!(trade.id, "trade123");
                assert_eq!(trade.status, TradeMessageStatus::Failed);
            }
            _ => panic!("Expected Trade message"),
        }
    }

    // New test: Test asset_ids alias
    #[test]
    fn parse_new_market_with_asset_ids_alias() {
        let json = r#"{
            "id": "test123",
            "question": "Test question?",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
            "slug": "test-slug",
            "description": "Test description",
            "asset_ids": [
                "106585164761922456203746651621390029417453862034640469075081961934906147433548"
            ],
            "outcomes": ["Yes", "No"],
            "timestamp": "1234567890",
            "event_type": "new_market"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::NewMarket(nm) => {
                assert_eq!(nm.id, "test123");
                assert_eq!(nm.asset_ids.len(), 1);
                assert_eq!(
                    nm.asset_ids[0],
                    U256::from_str("106585164761922456203746651621390029417453862034640469075081961934906147433548").unwrap()
                );
            }
            _ => panic!("Expected NewMarket message"),
        }
    }

    #[test]
    fn parse_market_resolved_with_asset_ids_alias() {
        let json = r#"{
            "id": "test123",
            "question": "Test question?",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
            "slug": "test-slug",
            "description": "Test description",
            "asset_ids": [
                "106585164761922456203746651621390029417453862034640469075081961934906147433548"
            ],
            "outcomes": ["Yes", "No"],
            "winning_asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            "winning_outcome": "Yes",
            "timestamp": "1234567890",
            "event_type": "market_resolved"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::MarketResolved(mr) => {
                assert_eq!(mr.id, "test123");
                assert_eq!(mr.asset_ids.len(), 1);
            }
            _ => panic!("Expected MarketResolved message"),
        }
    }

    #[test]
    fn fast_poly_decimal_matches_from_str_exact_bit_for_bit() {
        let cases = [
            "0",
            "1",
            "10",
            "100",
            "000",
            "001",
            "0.0",
            "0.5",
            "0.55",
            "0.00",
            "0.01",
            "0.99",
            "0.001",
            "15.25",
            "50.00",
            "100.0",
            "100.50",
            "999.99",
            "1000.00",
            "123456.789",
            "-0.55",
            "-0.00",
            "-100.50",
            "0.",
            ".5",
            "00.50",
            "1_000",
        ];

        for case in cases {
            let expected = Decimal::from_str(case).unwrap();
            let actual = fast_poly_decimal(case).unwrap();
            assert_eq!(
                actual, expected,
                "Decimal value mismatch for input {case:?}"
            );
            assert_eq!(
                actual.scale(),
                expected.scale(),
                "Decimal scale mismatch for input {case:?}"
            );
            assert_eq!(
                actual.mantissa(),
                expected.mantissa(),
                "Decimal mantissa mismatch for input {case:?}"
            );
            assert_eq!(
                actual.is_sign_negative(),
                expected.is_sign_negative(),
                "Decimal sign mismatch for input {case:?}"
            );
            assert_eq!(
                actual.to_string(),
                expected.to_string(),
                "Decimal string mismatch for input {case:?}"
            );
        }

        let sci_expected = Decimal::from_scientific("1e-5").unwrap();
        let sci_actual = fast_poly_decimal("1e-5").unwrap();
        assert_eq!(sci_actual, sci_expected);
        assert_eq!(sci_actual.scale(), sci_expected.scale());
        assert_eq!(sci_actual.mantissa(), sci_expected.mantissa());

        let json_str_level: OrderBookLevel =
            serde_json::from_str(r#"{"price": "1", "size": "100"}"#).unwrap();
        assert_eq!(json_str_level.price, dec!(1));
        assert_eq!(json_str_level.size, dec!(100));

        for invalid in [
            "",
            "abc",
            "0.55.1",
            "--1",
            "99999999999999999999999999999999",
        ] {
            assert_eq!(
                fast_poly_decimal(invalid).is_err(),
                Decimal::from_str(invalid).is_err(),
                "Error parity mismatch for input {invalid:?}"
            );
            assert!(
                fast_poly_decimal(invalid).is_err(),
                "Expected error for invalid decimal {invalid:?}"
            );
        }
    }

    #[test]
    fn orderbook_level_supports_reordered_unknown_duplicate_and_seq() {
        let reordered = r#"{"size": "100.50", "extra_meta": {"nested": [1, 2]}, "price": "0.55"}"#;
        let level: OrderBookLevel = serde_json::from_str(reordered).unwrap();
        assert_eq!(level.price, dec!(0.55));
        assert_eq!(level.price.scale(), 2);
        assert_eq!(level.size, dec!(100.50));
        assert_eq!(level.size.scale(), 2);

        let seq_level: OrderBookLevel = serde_json::from_str(r#"["0.5","250.0"]"#).unwrap();
        assert_eq!(seq_level.price, dec!(0.5));
        assert_eq!(seq_level.price.scale(), 1);
        assert_eq!(seq_level.size, dec!(250.0));
        assert_eq!(seq_level.size.scale(), 1);

        let dup = r#"{"price": "0.55", "price": "0.56", "size": "10"}"#;
        assert!(
            serde_json::from_str::<OrderBookLevel>(dup).is_err(),
            "Duplicate price field should be rejected"
        );

        let missing = r#"{"price": "0.55"}"#;
        assert!(
            serde_json::from_str::<OrderBookLevel>(missing).is_err(),
            "Missing size field should be rejected"
        );
    }

    #[test]
    fn book_update_handles_exact_and_over_inline_capacity() {
        let make_levels = |count: usize| -> String {
            let mut out = String::from("[");
            for idx in 0..count {
                if idx > 0 {
                    out.push(',');
                }
                let p = 50 - (idx % 40);
                let _ = write!(out, r#"{{"price":"0.{p:02}","size":"100.50"}}"#);
            }
            out.push(']');
            out
        };

        for count in [0_usize, 1, 5, 20, 25] {
            let levels_json = make_levels(count);
            let json = format!(
                r#"{{"event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1750428146322","epoch":"42","seq":99,"bids":{levels_json},"asks":[]}}"#
            );

            let via_ws: WsMessage = serde_json::from_str(&json).unwrap();
            let via_interest =
                parse_if_interested(json.as_bytes(), &MessageInterest::BOOK).unwrap();
            assert_eq!(via_interest.len(), 1);

            if let WsMessage::Book(book_ws) = via_ws {
                assert_eq!(book_ws.bids.len(), count);
                if count == 20 {
                    assert_eq!(book_ws.bids.capacity(), 20);
                }
                if let WsMessage::Book(book_int) = &via_interest[0] {
                    assert_eq!(book_int.asset_id, book_ws.asset_id);
                    assert_eq!(book_int.market, book_ws.market);
                    assert_eq!(book_int.timestamp, book_ws.timestamp);
                    assert_eq!(book_int.bids.len(), book_ws.bids.len());
                } else {
                    panic!("Expected Book message from parse_if_interested");
                }
            } else {
                panic!("Expected Book message");
            }
        }
    }

    #[test]
    fn ws_message_handles_escaped_strings_and_reordered_event_type() {
        let json = r#"{
            "asset_id": "106585164761922456203746651621390029417453862034640469075081961934906147433548",
            "market": "0x0000000000000000000000000000000000000000000000000000000000000001",
            "hash": "abc\"def\\ghi",
            "bids": [{"price": "0.55", "size": "100.50"}],
            "asks": [],
            "\u0065vent_type": "\u0062ook",
            "timestamp": "1750428146322"
        }"#;

        let msg: WsMessage = serde_json::from_str(json).unwrap();
        match msg {
            WsMessage::Book(book) => {
                assert_eq!(book.hash.as_deref(), Some("abc\"def\\ghi"));
                assert_eq!(book.bids.len(), 1);
                assert_eq!(book.bids[0].price, dec!(0.55));
            }
            _ => panic!("Expected Book message"),
        }

        let msgs = parse_if_interested(json.as_bytes(), &MessageInterest::BOOK).unwrap();
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            WsMessage::Book(book) => {
                assert_eq!(book.hash.as_deref(), Some("abc\"def\\ghi"));
                assert_eq!(book.bids.len(), 1);
            }
            _ => panic!("Expected Book message"),
        }
    }

    #[test]
    fn ws_message_rejects_missing_or_unknown_event_type() {
        let missing = r#"{"asset_id":"1","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1"}"#;
        serde_json::from_str::<WsMessage>(missing).unwrap_err();

        let unknown = r#"{"event_type":"future_event","payload":123}"#;
        serde_json::from_str::<WsMessage>(unknown).unwrap_err();
        assert!(
            parse_if_interested(unknown.as_bytes(), &MessageInterest::ALL)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn parse_if_interested_handles_non_string_event_type_and_malformed_batch_items() {
        let single_null_tag = r#"{"event_type":null,"asset_id":"1"}"#;
        assert!(
            parse_if_interested(single_null_tag.as_bytes(), &MessageInterest::ALL)
                .unwrap()
                .is_empty()
        );

        let single_num_tag = r#"{"event_type":123,"asset_id":"1"}"#;
        assert!(
            parse_if_interested(single_num_tag.as_bytes(), &MessageInterest::ALL)
                .unwrap()
                .is_empty()
        );

        let valid_book = r#"{"event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[{"price":"0.55","size":"10"}],"asks":[]}"#;
        let batch = format!(
            r#"[null, 42, "text", [1, 2], {{"event_type":null,"x":1}}, {{"event_type":"book","bids":"bad_type","asset_id":"999"}}, {{"event_type":"book","asset_id":"bad_u256","timestamp":"1","market":"0x0000000000000000000000000000000000000000000000000000000000000001"}}, {{"event_type":"unknown_future_event","nested":{{"a":[1,2,3]}}}}, {valid_book}]"#
        );

        let msgs = parse_if_interested(batch.as_bytes(), &MessageInterest::MARKET).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], WsMessage::Book(b) if b.asset_id == U256::from(123_u64)));
    }

    #[test]
    fn parse_if_interested_rejects_invalid_json_and_trailing_bytes() {
        for (label, raw) in [
            (
                "truncated object in batch",
                b"[{\"event_type\":\"book\",".as_slice(),
            ),
            (
                "truncated nested array",
                b"[{\"event_type\":\"book\",\"bids\":[{\"price\":\"0.5\"".as_slice(),
            ),
            (
                "trailing comma in batch",
                b"[{\"event_type\":\"book\"},]".as_slice(),
            ),
            (
                "missing comma in batch",
                b"[{\"event_type\":\"book\"} {\"event_type\":\"book\"}]".as_slice(),
            ),
            (
                "trailing bytes after object",
                b"{\"event_type\":\"book\"} trailing".as_slice(),
            ),
            ("trailing bytes after array", b"[] trailing".as_slice()),
            ("invalid utf8 bytes", &[0xff_u8, 0xfe]),
            ("empty input", b"".as_slice()),
            ("whitespace only", b"   \n\t ".as_slice()),
        ] {
            let err = parse_if_interested(raw, &MessageInterest::ALL)
                .expect_err(&format!("expected error for {label}"));
            assert!(
                err.downcast_ref::<serde_json::Error>().is_some(),
                "expected single-boxed serde_json::Error for {label}, got: {err:?}"
            );
        }
        assert!(
            parse_if_interested(b"[]", &MessageInterest::ALL)
                .unwrap()
                .is_empty(),
            "empty JSON array should yield no messages"
        );
    }

    #[test]
    fn ws_message_reordered_event_type_with_side_and_batch() {
        let cases = [
            (
                "trade",
                MessageInterest::TRADE,
                r#"{"id":"t1","market":"0x0000000000000000000000000000000000000000000000000000000000000001","asset_id":"123","side":"BUY","size":"10","price":"0.55","status":"MATCHED","maker_orders":[{"asset_id":"123","matched_amount":"10","order_id":"ord1","outcome":"YES","owner":"00000000-0000-0000-0000-000000000001","price":"0.55"}],"event_type":"trade"}"#,
            ),
            (
                "order",
                MessageInterest::ORDER,
                r#"{"id":"o1","market":"0x0000000000000000000000000000000000000000000000000000000000000001","asset_id":"123","side":"SELL","price":"0.55","event_type":"order"}"#,
            ),
            (
                "last_trade_price",
                MessageInterest::LAST_TRADE_PRICE,
                r#"{"market":"0x0000000000000000000000000000000000000000000000000000000000000001","asset_id":"123","side":"BUY","price":"0.55","size":"10","timestamp":"1000","event_type":"last_trade_price"}"#,
            ),
            (
                "price_change",
                MessageInterest::PRICE_CHANGE,
                r#"{"market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","price_changes":[{"asset_id":"123","price":"0.55","size":"10","side":"BUY"}],"event_type":"price_change"}"#,
            ),
        ];

        for (label, interest, json) in cases {
            let direct: WsMessage = serde_json::from_str(json)
                .unwrap_or_else(|e| panic!("WsMessage::from_str failed for {label}: {e}"));
            assert!(
                matches_interest(&direct, interest),
                "direct WsMessage variant mismatch for {label}"
            );
            if let WsMessage::Trade(trade) = &direct {
                assert_eq!(trade.side, Side::Buy);
                assert_eq!(trade.maker_orders[0].matched_amount, dec!(10));
            }

            let single = parse_if_interested(json.as_bytes(), &interest)
                .unwrap_or_else(|e| panic!("single parse_if_interested failed for {label}: {e}"));
            assert_eq!(
                single.len(),
                1,
                "single parse_if_interested count for {label}"
            );

            let batch = format!("[{json},{json}]");
            let batched = parse_if_interested(batch.as_bytes(), &interest)
                .unwrap_or_else(|e| panic!("batch parse_if_interested failed for {label}: {e}"));
            assert_eq!(
                batched.len(),
                2,
                "batch parse_if_interested count for {label}"
            );
        }

        // Map-encoded externally tagged Side enum & #[serde(other)] variant when buffered
        let map_side_order = r#"{"id":"o2","market":"0x0000000000000000000000000000000000000000000000000000000000000001","asset_id":"123","side":{"BUY":null},"price":"0.55","event_type":"order"}"#;
        let msg: WsMessage = serde_json::from_str(map_side_order).unwrap();
        assert!(
            matches!(msg, WsMessage::Order(o) if o.side == Side::Buy),
            "map-encoded Side should deserialize when buffered"
        );

        let other_side_order = r#"{"id":"o3","market":"0x0000000000000000000000000000000000000000000000000000000000000001","asset_id":"123","side":"FUTURE_SIDE","price":"0.55","event_type":"order"}"#;
        let msg: WsMessage = serde_json::from_str(other_side_order).unwrap();
        assert!(
            matches!(msg, WsMessage::Order(o) if o.side == Side::Unknown),
            "#[serde(other)] Side should deserialize when buffered"
        );
    }

    #[test]
    fn fast_decimal_supports_json_numbers_and_strings() {
        let num_level: OrderBookLevel = serde_json::from_str(r#"{"price":0.55,"size":1}"#).unwrap();
        assert_eq!(num_level.price, dec!(0.55));
        assert_eq!(num_level.price.scale(), 2);
        assert_eq!(num_level.size, dec!(1));
        assert_eq!(num_level.size.scale(), 0);

        let zero_level: OrderBookLevel = serde_json::from_str(r#"{"price":0,"size":100}"#).unwrap();
        assert_eq!(zero_level.price, dec!(0));
        assert_eq!(zero_level.price.scale(), 0);
        assert_eq!(zero_level.size, dec!(100));
        assert_eq!(zero_level.size.scale(), 0);

        let mixed_level: OrderBookLevel =
            serde_json::from_str(r#"{"price":1e-5,"size":-2}"#).unwrap();
        assert_eq!(mixed_level.price, Decimal::from_str("0.00001").unwrap());
        assert_eq!(mixed_level.size, dec!(-2));

        let book_json = r#"{"event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[{"price":0.55,"size":1},{"price":0,"size":100}],"asks":[]}"#;
        let msgs = parse_if_interested(book_json.as_bytes(), &MessageInterest::BOOK).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(
            matches!(&msgs[0], WsMessage::Book(b) if b.bids[0].price == dec!(0.55) && b.bids[1].price == dec!(0)),
            "BookUpdate should deserialize numeric OrderBookLevel fields"
        );
    }

    #[test]
    fn ws_message_rejects_duplicate_event_type() {
        for (label, json) in [
            (
                "duplicate event_type adjacent",
                r#"{"event_type":"book","event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[],"asks":[]}"#,
            ),
            (
                "duplicate event_type after fields",
                r#"{"event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","event_type":"trade"}"#,
            ),
            (
                "duplicate escaped event_type",
                r#"{"\u0065vent_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","event_type":"book"}"#,
            ),
        ] {
            let err = serde_json::from_str::<WsMessage>(json)
                .expect_err(&format!("expected duplicate event_type error for {label}"));
            assert!(
                err.to_string().contains("duplicate field"),
                "expected duplicate field error for {label}, got: {err}"
            );
            let pi_err = parse_if_interested(json.as_bytes(), &MessageInterest::ALL)
                .expect_err(&format!("expected parse_if_interested error for {label}"));
            let json_err = pi_err
                .downcast_ref::<serde_json::Error>()
                .expect("parse_if_interested error should wrap serde_json::Error directly");
            assert!(
                json_err.to_string().contains("duplicate field"),
                "expected duplicate field error from parse_if_interested for {label}, got: {json_err}"
            );
        }
    }

    #[test]
    fn batch_isolation_handles_nested_container_duplicate_and_rejects_eof_or_syntax() {
        let valid_book_1 = r#"{"event_type":"book","asset_id":"111","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[{"price":"0.55","size":"10"}],"asks":[]}"#;
        let valid_book_2 = r#"{"event_type":"book","asset_id":"222","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"2000","bids":[{"price":"0.56","size":"20"}],"asks":[]}"#;

        // 1. Nested bad value inside `bids`
        let bad_nested_bid = r#"{"event_type":"book","asset_id":"999","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[{"price":"bad","size":"10"}],"asks":[]}"#;
        // 2. Bad sub-item inside `price_changes`
        let bad_price_change = r#"{"event_type":"price_change","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","price_changes":[{"asset_id":"bad","price":"0.55","size":"10","side":"BUY"}]}"#;
        // 3. Container type mismatch (object for bids, array for asset_id)
        let bad_container = r#"{"event_type":"book","asset_id":[1,2],"market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":{"a":1},"asks":[]}"#;
        // 4. Duplicate keys inside element
        let bad_duplicate = r#"{"event_type":"book","asset_id":"999","asset_id":"888","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[],"asks":[]}"#;
        let bad_dup_event = r#"{"event_type":"book","asset_id":"999","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","event_type":"book"}"#;
        // 5. Escaped quotes / braces / brackets inside string values
        let escaped_book = r#"{"event_type":"book","asset_id":"333","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"3000","hash":"a\"b\\c]d}e","bids":[],"asks":[]}"#;

        let batch = format!(
            "[{valid_book_1}, {bad_nested_bid}, {bad_price_change}, {bad_container}, {bad_duplicate}, {bad_dup_event}, {escaped_book}, {valid_book_2}]"
        );
        let msgs = parse_if_interested(batch.as_bytes(), &MessageInterest::ALL).unwrap();
        assert_eq!(
            msgs.len(),
            3,
            "all 5 malformed element shapes should be skipped while preserving valid events, got: {msgs:?}"
        );
        assert!(
            matches!(&msgs[0], WsMessage::Book(b) if b.asset_id == U256::from(111_u64)),
            "first valid book should survive"
        );
        assert!(
            matches!(&msgs[1], WsMessage::Book(b) if b.asset_id == U256::from(333_u64) && b.hash.as_deref() == Some(r#"a"b\c]d}e"#)),
            "book with escaped brackets/braces in string should parse cleanly"
        );
        assert!(
            matches!(&msgs[2], WsMessage::Book(b) if b.asset_id == U256::from(222_u64)),
            "trailing valid book should survive"
        );

        // Truncated EOF inside a nested array must still fail the batch
        let truncated_nested =
            format!("[{valid_book_1}, {{\"event_type\":\"book\",\"bids\":[{{\"price\":\"0.5\"");
        let err = parse_if_interested(truncated_nested.as_bytes(), &MessageInterest::ALL)
            .expect_err("truncated EOF inside nested array must return Err");
        let json_err = err
            .downcast_ref::<serde_json::Error>()
            .expect("EOF error should be serde_json::Error");
        assert!(json_err.is_eof(), "expected EOF error, got: {json_err}");

        // Broken JSON syntax inside an unvisited tail of a malformed element must still fail
        let broken_number = format!(
            r#"[{valid_book_1}, {{"event_type":"book","asset_id":"bad","tail":01}}, {valid_book_2}]"#
        );
        parse_if_interested(broken_number.as_bytes(), &MessageInterest::ALL)
            .expect_err("invalid JSON number inside malformed element must propagate");

        let broken_escape = format!(
            r#"[{valid_book_1}, {{"event_type":"book","asset_id":"bad","tail":"\x"}}, {valid_book_2}]"#
        );
        parse_if_interested(broken_escape.as_bytes(), &MessageInterest::ALL)
            .expect_err("invalid JSON escape inside malformed element must propagate");

        // Invalid UTF-8 inside an unvisited tail of a malformed element must still fail
        let mut invalid_utf8 = Vec::new();
        invalid_utf8.extend_from_slice(
            format!(r#"[{valid_book_1}, {{"event_type":"book","asset_id":"bad","tail":""#)
                .as_bytes(),
        );
        invalid_utf8.push(0xff);
        invalid_utf8.extend_from_slice(format!(r#""}}, {valid_book_2}]"#).as_bytes());
        parse_if_interested(&invalid_utf8, &MessageInterest::ALL)
            .expect_err("invalid UTF-8 inside malformed element must propagate");

        // Deeply nested valid JSON (>32 nesting depth) in a non-object element should not overflow stack
        let deep = format!("{}{}{}", "[".repeat(40), "0", "]".repeat(40));
        let deep_batch = format!("[{deep}, {valid_book_1}]");
        let deep_msgs = parse_if_interested(deep_batch.as_bytes(), &MessageInterest::BOOK).unwrap();
        assert_eq!(
            deep_msgs.len(),
            1,
            "deeply nested non-object element should be skipped"
        );
    }

    #[test]
    fn parse_if_interested_rejects_invalid_utf8_in_ignored_and_batch_paths() {
        let valid_book = r#"{"event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[],"asks":[]}"#;

        let mut uninterested = Vec::new();
        uninterested.extend_from_slice(br#"{"event_type":"trade","bad":""#);
        uninterested.push(0xff);
        uninterested.extend_from_slice(br#""}"#);

        let mut extra_field = Vec::new();
        extra_field.extend_from_slice(
            br#"{"event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[],"asks":[],"extra":""#,
        );
        extra_field.push(0xff);
        extra_field.extend_from_slice(br#""}"#);

        let mut other_tag = Vec::new();
        other_tag.extend_from_slice(br#"{"event_type":123,"bad":""#);
        other_tag.push(0xff);
        other_tag.extend_from_slice(br#""}"#);

        let mut batch_with_bad_uninterested = Vec::new();
        batch_with_bad_uninterested.push(b'[');
        batch_with_bad_uninterested.extend_from_slice(&uninterested);
        batch_with_bad_uninterested.extend_from_slice(b", ");
        batch_with_bad_uninterested.extend_from_slice(valid_book.as_bytes());
        batch_with_bad_uninterested.push(b']');

        for (label, raw) in [
            ("uninterested single object", uninterested.as_slice()),
            ("extra field in interested object", extra_field.as_slice()),
            ("non-string event_type object", other_tag.as_slice()),
            (
                "batch with invalid UTF-8 element",
                batch_with_bad_uninterested.as_slice(),
            ),
        ] {
            let err = parse_if_interested(raw, &MessageInterest::BOOK)
                .expect_err(&format!("expected invalid UTF-8 error for {label}"));
            let json_err = err
                .downcast_ref::<serde_json::Error>()
                .expect("invalid UTF-8 error should wrap serde_json::Error directly");
            assert!(
                !json_err.is_eof(),
                "expected non-EOF error for invalid UTF-8 in {label}, got: {json_err}"
            );
        }
    }

    #[test]
    fn batch_scanner_matches_serde_json_depth_limit_and_syntax_errors() {
        // serde_json allows up to 127 nested containers and rejects 128.
        let depth_127 = format!("{}{}{}", "[".repeat(127), "0", "]".repeat(127));
        assert!(
            serde_json::from_str::<serde_json::Value>(&depth_127).is_ok(),
            "serde_json baseline should accept 127 nested arrays"
        );
        assert!(
            parse_if_interested(depth_127.as_bytes(), &MessageInterest::BOOK)
                .unwrap()
                .is_empty(),
            "batch with 127 nested arrays should succeed"
        );

        let depth_128 = format!("{}{}{}", "[".repeat(128), "0", "]".repeat(128));
        let baseline_err = serde_json::from_str::<serde_json::Value>(&depth_128)
            .expect_err("serde_json baseline should reject 128 nested arrays");
        let err = parse_if_interested(depth_128.as_bytes(), &MessageInterest::BOOK)
            .expect_err("batch with 128 nested arrays should be rejected");
        let json_err = err
            .downcast_ref::<serde_json::Error>()
            .expect("depth error should wrap serde_json::Error directly");
        assert_eq!(
            json_err.classify(),
            baseline_err.classify(),
            "depth error category should match serde_json baseline"
        );

        // Syntax errors inside a batch must report Category::Syntax (not Category::Eof)
        // with exact serde_json column numbers and single-boxed serde_json::Error.
        for (label, raw, expected_col) in [
            ("broken literal", b"[truX]".as_slice(), 5_usize),
            (
                "broken unicode escape",
                b"[\"\\u12ZZ\"]".as_slice(),
                8_usize,
            ),
        ] {
            let baseline = serde_json::from_slice::<serde_json::Value>(raw)
                .expect_err(&format!("serde_json baseline should fail on {label}"));
            let err = parse_if_interested(raw, &MessageInterest::BOOK)
                .expect_err(&format!("parse_if_interested should fail on {label}"));
            let json_err = err
                .downcast_ref::<serde_json::Error>()
                .expect("syntax error should wrap serde_json::Error directly");
            assert!(
                json_err.is_syntax(),
                "expected Category::Syntax for {label}, got: {json_err}"
            );
            assert!(
                !json_err.is_eof(),
                "syntax error for {label} must not be misreported as EOF"
            );
            assert_eq!(
                json_err.column(),
                baseline.column(),
                "column should match serde_json baseline for {label}"
            );
            assert_eq!(
                json_err.column(),
                expected_col,
                "unexpected column for {label}"
            );
        }
    }

    #[test]
    fn duplicate_event_type_is_consistent_across_uninterested_other_and_batch() {
        let valid_book = r#"{"event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000","bids":[],"asks":[]}"#;

        for (label, json) in [
            (
                "single uninterested duplicate event_type",
                r#"{"event_type":"trade","x":1,"event_type":"book"}"#,
            ),
            (
                "single non-string event_type followed by duplicate",
                r#"{"event_type":123,"event_type":"book"}"#,
            ),
        ] {
            let err = parse_if_interested(json.as_bytes(), &MessageInterest::BOOK)
                .expect_err(&format!("expected duplicate field error for {label}"));
            let json_err = err
                .downcast_ref::<serde_json::Error>()
                .expect("error should wrap serde_json::Error");
            assert!(
                json_err.to_string().contains("duplicate field"),
                "expected duplicate field error for {label}, got: {json_err}"
            );

            // In a batch, the malformed element is skipped while valid events survive.
            let batch = format!("[{json}, {valid_book}]");
            let msgs = parse_if_interested(batch.as_bytes(), &MessageInterest::BOOK)
                .unwrap_or_else(|e| panic!("batch skip failed for {label}: {e}"));
            assert_eq!(
                msgs.len(),
                1,
                "batch should skip malformed element for {label} and preserve valid event"
            );
            assert!(
                matches!(&msgs[0], WsMessage::Book(b) if b.asset_id == U256::from(123_u64)),
                "valid book should survive batch skip for {label}"
            );
        }
    }

    #[test]
    fn buffered_value_rejects_trailing_seq_and_map_elements() {
        let trailing_seq = r#"{"bids":[["0.55","10","extra"]],"event_type":"book","asset_id":"123","market":"0x0000000000000000000000000000000000000000000000000000000000000001","timestamp":"1000"}"#;
        serde_json::from_str::<WsMessage>(trailing_seq)
            .expect_err("buffered OrderBookLevel seq with trailing element must fail");
        parse_if_interested(trailing_seq.as_bytes(), &MessageInterest::BOOK)
            .expect_err("parse_if_interested with buffered trailing seq element must fail");

        let trailing_enum_map = r#"{"side":{"BUY":null,"extra":1},"event_type":"order","id":"o1","market":"0x0000000000000000000000000000000000000000000000000000000000000001","asset_id":"123","price":"0.55"}"#;
        serde_json::from_str::<WsMessage>(trailing_enum_map)
            .expect_err("buffered Side enum map with trailing entry must fail");
        parse_if_interested(trailing_enum_map.as_bytes(), &MessageInterest::ORDER)
            .expect_err("parse_if_interested with buffered trailing enum map entry must fail");
    }

    #[test]
    fn fast_decimal_supports_f64_edge_cases_and_bytes() {
        let neg_zero: OrderBookLevel = serde_json::from_str(r#"{"price":-0.0,"size":0.55}"#)
            .expect("negative zero f64 should deserialize");
        assert!(
            neg_zero.price.is_zero() && neg_zero.price.is_sign_negative(),
            "negative zero f64 should preserve negative sign"
        );
        assert_eq!(neg_zero.size, dec!(0.55));
        assert_eq!(neg_zero.size.scale(), 2);

        let small_sci: OrderBookLevel = serde_json::from_str(r#"{"price":1e-30,"size":1e-5}"#)
            .expect("small scientific f64 should deserialize via Decimal::try_from");
        assert!(
            small_sci.price.is_zero(),
            "1e-30 should underflow cleanly to zero"
        );
        assert_eq!(small_sci.size, Decimal::from_str("0.00001").unwrap());

        let bytes_price: Decimal = FastDecimalSeed
            .deserialize(serde::de::value::BytesDeserializer::<ValueError>::new(
                b"0.55",
            ))
            .expect("FastDecimalSeed should accept UTF-8 byte slices");
        assert_eq!(bytes_price, dec!(0.55));
        assert_eq!(bytes_price.scale(), 2);
    }
}
