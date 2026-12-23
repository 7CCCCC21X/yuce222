//! 市场：卡片定义、交易日历、场次规则、挂单资格、接口字段解析、股票涨跌停行情。
pub mod calendar;
pub mod cards;
pub mod listing;
pub mod rules;
pub mod title;

pub use calendar::Calendar;
pub use cards::{card, CardId, CardKind, CARDS};
