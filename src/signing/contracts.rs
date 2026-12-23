//! 合约地址（和官方 SDK 公布的一致）。

use alloy_primitives::{address, Address};

/// 一条链上用到的合约。带 `yb` 的是收益型市场那一套。
#[derive(Debug)]
pub struct Contracts {
    pub chain_id: u64,
    pub ctf_exchange: Address,
    pub neg_risk_exchange: Address,
    pub neg_risk_adapter: Address,
    pub tokens: Address,
    pub neg_risk_tokens: Address,
    pub yb_ctf_exchange: Address,
    pub yb_neg_risk_exchange: Address,
    pub yb_neg_risk_adapter: Address,
    pub yb_tokens: Address,
    pub yb_neg_risk_tokens: Address,
    pub usdt: Address,
    pub ecdsa_validator: Address,
    pub predict_exchange: Address,
    pub predict_position: Address,
    pub predict_gateway: Address,
}

static MAINNET: Contracts = Contracts {
    chain_id: 56,
    ctf_exchange: address!("8BC070BEdAB741406F4B1Eb65A72bee27894B689"),
    neg_risk_exchange: address!("365fb81bd4A24D6303cd2F19c349dE6894D8d58A"),
    neg_risk_adapter: address!("c3Cf7c252f65E0d8D88537dF96569AE94a7F1A6E"),
    tokens: address!("22DA1810B194ca018378464a58f6Ac2B10C9d244"),
    neg_risk_tokens: address!("22DA1810B194ca018378464a58f6Ac2B10C9d244"),
    yb_ctf_exchange: address!("6bEb5a40C032AFc305961162d8204CDA16DECFa5"),
    yb_neg_risk_exchange: address!("8A289d458f5a134bA40015085A8F50Ffb681B41d"),
    yb_neg_risk_adapter: address!("41dCe1A4B8FB5e6327701750aF6231B7CD0B2A40"),
    yb_tokens: address!("9400F8Ad57e9e0F352345935d6D3175975eb1d9F"),
    yb_neg_risk_tokens: address!("F64b0b318AAf83BD9071110af24D24445719A07F"),
    usdt: address!("55d398326f99059fF775485246999027B3197955"),
    ecdsa_validator: address!("845ADb2C711129d4f3966735eD98a9F09fC4cE57"),
    predict_exchange: address!("00000000009b45227835cf7dFfe6385d4EE937CC"),
    predict_position: address!("00000000000b18E1D8f3f0E671490cD0C727B19c"),
    predict_gateway: address!("00000000002617C0f2EFfe3a27B1C482f9c41090"),
};

static TESTNET: Contracts = Contracts {
    chain_id: 97,
    ctf_exchange: address!("2A6413639BD3d73a20ed8C95F634Ce198ABbd2d7"),
    neg_risk_exchange: address!("d690b2bd441bE36431F6F6639D7Ad351e7B29680"),
    neg_risk_adapter: address!("285c1B939380B130D7EBd09467b93faD4BA623Ed"),
    tokens: address!("2827AAef52D71910E8FBad2FfeBC1B6C2DA37743"),
    neg_risk_tokens: address!("2827AAef52D71910E8FBad2FfeBC1B6C2DA37743"),
    yb_ctf_exchange: address!("8a6B4Fa700A1e310b106E7a48bAFa29111f66e89"),
    yb_neg_risk_exchange: address!("95D5113bc50eD201e319101bbca3e0E250662fCC"),
    yb_neg_risk_adapter: address!("b74aea04bdeBE912Aa425bC9173F9668e6f11F99"),
    yb_tokens: address!("38BF1cbD66d174bb5F3037d7068E708861D68D7f"),
    yb_neg_risk_tokens: address!("26e865CbaAe99b62fbF9D18B55c25B5E079A93D5"),
    usdt: address!("B32171ecD878607FFc4F8FC0bCcE6852BB3149E0"),
    ecdsa_validator: address!("845ADb2C711129d4f3966735eD98a9F09fC4cE57"),
    predict_exchange: address!("888888aE7C528E2Cff3118c9035AF526829Ddb5D"),
    predict_position: address!("888888679f1b49EfB69977d4B8a10a488F006086"),
    predict_gateway: address!("888888Cc78Dd186D233dc9A25E309B2acaBf9411"),
};

/// 结算一个市场的交易所。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Venue {
    Standard,
    NegRisk,
    YieldStandard,
    YieldNegRisk,
    /// 新协议：所有市场共用一个交易所。
    Predict,
}

impl Venue {
    pub const ALL: [Venue; 5] = [Venue::Standard, Venue::NegRisk, Venue::YieldStandard, Venue::YieldNegRisk, Venue::Predict];

    pub const fn legacy(neg_risk: bool, yield_bearing: bool) -> Venue {
        match (neg_risk, yield_bearing) {
            (false, false) => Venue::Standard,
            (true, false) => Venue::NegRisk,
            (false, true) => Venue::YieldStandard,
            (true, true) => Venue::YieldNegRisk,
        }
    }
    pub const fn name(self) -> &'static str {
        match self {
            Venue::Standard => "普通市场交易所",
            Venue::NegRisk => "多结果市场交易所",
            Venue::YieldStandard => "收益型市场交易所",
            Venue::YieldNegRisk => "收益型多结果市场交易所",
            Venue::Predict => "新协议交易所",
        }
    }
}

impl Contracts {
    /// 只支持 BNB 主网（56）和测试网（97）。
    pub fn of(chain_id: u64) -> Option<&'static Contracts> {
        match chain_id {
            56 => Some(&MAINNET),
            97 => Some(&TESTNET),
            _ => None,
        }
    }

    pub const fn exchange(&self, venue: Venue) -> Address {
        match venue {
            Venue::Standard => self.ctf_exchange,
            Venue::NegRisk => self.neg_risk_exchange,
            Venue::YieldStandard => self.yb_ctf_exchange,
            Venue::YieldNegRisk => self.yb_neg_risk_exchange,
            Venue::Predict => self.predict_exchange,
        }
    }

    /// 持有结果代币的合约。
    pub const fn outcome_tokens(&self, neg_risk: bool, yield_bearing: bool) -> Address {
        match (neg_risk, yield_bearing) {
            (false, false) => self.tokens,
            (true, false) => self.neg_risk_tokens,
            (false, true) => self.yb_tokens,
            (true, true) => self.yb_neg_risk_tokens,
        }
    }

    pub const fn adapter(&self, yield_bearing: bool) -> Address {
        if yield_bearing {
            self.yb_neg_risk_adapter
        } else {
            self.neg_risk_adapter
        }
    }
}
