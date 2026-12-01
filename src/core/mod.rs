//! 纯逻辑层：记录模型与过滤。不依赖任何 UI / 平台 API。

pub mod model;

pub use model::{Content, History, ImageData, Item, Kind, MAX_ITEMS, hash_bytes};
