//! Predict.fun 开盘前双边预挂机器人。
//!
//! 模块按职责拆分：配置、日历与市场、签名、网络、账本、下单、撤单、风控、结算、对账、控制台。
#![deny(unsafe_op_in_unsafe_fn)]

pub mod config;
pub mod market;
pub mod metrics;
pub mod network;
pub mod order;
pub mod signing;
pub mod storage;
pub mod util;
pub mod web;
