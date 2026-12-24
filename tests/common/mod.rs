//! 本机模拟交易所和模拟链节点：端到端测试、压力测试用。只监听 127.0.0.1，从不连接真实接口。
#![allow(dead_code)]

pub mod bench;
pub mod floor;
pub mod life;
pub mod push;
pub mod rig;
pub mod sim;
