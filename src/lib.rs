//! Predict.fun 开盘前双边预挂机器人。
//!
//! 一场的流程：发现（discovery）→ 过闸（risk）→ 算单、落盘、签名、双边下单（order）→ 到点撤单（cancel）→
//! 核对成交、按官方结果结算（settlement）。账本在内存（order::book），改动由写线程落盘（storage）。
#![deny(unsafe_op_in_unsafe_fn)]

pub mod account;
pub mod app;
pub mod cancel;
pub mod cli;
pub mod config;
pub mod control;
pub mod discovery;
pub mod engine;
pub mod lab;
pub mod market;
pub mod metrics;
pub mod network;
pub mod notify;
pub mod order;
pub mod reconcile;
pub mod recovery;
pub mod review;
pub mod risk;
pub mod scheduler;
pub mod settlement;
pub mod signing;
pub mod storage;
pub mod strategy;
pub mod telegram;
pub mod util;
pub mod web;
