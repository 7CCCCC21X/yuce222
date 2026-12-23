//! 签名对拍：订单哈希、签名、请求正文、登录签名、链上调用数据和交易，和原项目（eth_account）逐字节一致；
//! 再用 alloy 的 EIP-712 实现独立核对一遍订单哈希。

use alloy_primitives::{Address, Bytes, B256, U256};
use alloy_sol_types::{eip712_domain, sol, SolStruct};
use preopen::config::AccountIdentity;
use preopen::signing::contracts::{Contracts, Venue};
use preopen::signing::order::{amounts, salt, OrderDraft};
use preopen::signing::tx::{self, tokens, LegacyTx};
use preopen::signing::Wallet;
use preopen::util::num::{Cents, Shares};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/signing.json")).unwrap()
}

fn wallet(v: &Value) -> Wallet {
    let mut key = [0; 32];
    hex::decode_to_slice(&v["key"].as_str().unwrap()[2..], &mut key).unwrap();
    let account = v["account"].as_str().filter(|a| !a.is_empty()).map(|a| {
        let mut out = [0; 20];
        hex::decode_to_slice(&a[2..], &mut out).unwrap();
        out
    });
    Wallet::new(&key, &AccountIdentity { chain_id: v["chain"].as_u64().unwrap(), account }).unwrap()
}

mod legacy {
    alloy_sol_types::sol! {
        struct Order { uint256 salt; address maker; address signer; address taker; uint256 tokenId; uint256 makerAmount; uint256 takerAmount;
                       uint256 expiration; uint256 nonce; uint256 feeRateBps; uint8 side; uint8 signatureType; }
    }
}
sol! {
    struct Order { uint256 salt; address maker; uint256 positionId; uint256 makerAmount; uint256 takerAmount; uint8 side; uint256 expiration; bytes32 builder; }
}

#[test]
fn orders_are_identical_to_the_byte() {
    let f = fixture();
    let rows = f["orders"].as_array().unwrap();
    for o in rows {
        let w = wallet(o);
        assert_eq!(w.maker_text(), o["maker"]);
        let v2 = o["v2"].as_bool().unwrap();
        let venue = if v2 { Venue::Predict } else { Venue::legacy(o["neg"].as_bool().unwrap(), o["yb"].as_bool().unwrap()) };
        let (price, shares) = (Cents(o["cents"].as_u64().unwrap() as u8), o["shares"].as_u64().unwrap());
        let (token, expires) = (o["token"].as_str().unwrap(), o["expires"].as_i64().unwrap());
        let s = salt(
            o["chain"].as_u64().unwrap(),
            w.maker_lower(),
            o["market_id"].as_str().unwrap(),
            token,
            expires,
            price,
            &shares.to_string(),
            o["level"].as_u64().unwrap() as u32,
            o["attempt"].as_u64().unwrap() as u32,
        );
        assert_eq!(s, o["salt"].as_u64().unwrap(), "盐：{o}");
        let draft = OrderDraft {
            venue,
            token,
            amounts: amounts(v2, price, Shares::whole(shares)).unwrap(),
            expires,
            salt: s,
            fee_bps: o["fee"].as_u64().unwrap() as u32,
        };
        let signed = draft.sign(&w).unwrap();
        assert_eq!(signed.hash, o["hash"], "{o}");
        assert_eq!(serde_json::from_slice::<Value>(&signed.request).unwrap(), o["body"], "{o}");

        // alloy 独立核对
        let n = |x: u128| U256::from(x);
        let id = U256::from_str_radix(token, 10).unwrap();
        let c = Contracts::of(o["chain"].as_u64().unwrap()).unwrap();
        let domain = eip712_domain! {
            name: if v2 { "predict.fun Exchange" } else { "predict.fun CTF Exchange" },
            version: "1", chain_id: c.chain_id, verifying_contract: c.exchange(venue),
        };
        let a = draft.amounts;
        let theirs = if v2 {
            Order {
                salt: U256::from(s),
                maker: w.maker,
                positionId: id,
                makerAmount: n(a.maker),
                takerAmount: n(a.taker),
                side: 0,
                expiration: U256::from(expires),
                builder: B256::ZERO,
            }
            .eip712_signing_hash(&domain)
        } else {
            legacy::Order {
                salt: U256::from(s),
                maker: w.maker,
                signer: w.maker,
                taker: Address::ZERO,
                tokenId: id,
                makerAmount: n(a.maker),
                takerAmount: n(a.taker),
                expiration: U256::from(expires),
                nonce: U256::ZERO,
                feeRateBps: U256::from(draft.fee_bps),
                side: 0,
                signatureType: 0,
            }
            .eip712_signing_hash(&domain)
        };
        assert_eq!(draft.digest(&w).unwrap(), theirs);
    }
    assert!(rows.len() >= 260);
}

#[test]
fn logins_are_identical() {
    for l in fixture()["logins"].as_array().unwrap() {
        assert_eq!(wallet(l).sign_login(l["text"].as_str().unwrap()).unwrap(), l["signature"], "{l}");
    }
}

#[test]
fn chain_calls_are_identical() {
    let f = fixture();
    let c = Contracts::of(56).unwrap();
    let me = Address::from([0x11; 20]);
    let cond = B256::from([0xab; 32]);
    let u = |n: u128| U256::from(n);
    let redeem =
        tx::encode(&tokens::redeemPositionsCall { collateral: c.usdt, parent: B256::ZERO, conditionId: cond, indexSets: vec![u(2)] });
    let got = [
        ("balance", tx::encode(&tx::balanceOfCall { owner: me })),
        ("allowance", tx::encode(&tx::allowanceCall { owner: me, spender: c.ctf_exchange })),
        ("approve", tx::encode(&tx::approveCall { spender: c.predict_exchange, amount: U256::MAX })),
        ("approve_all", tx::encode(&tx::setApprovalForAllCall { operator: c.neg_risk_adapter, approved: true })),
        ("approved", tx::encode(&tx::isApprovedForAllCall { owner: me, operator: c.neg_risk_adapter })),
        ("owner", tx::encode(&tx::ecdsaValidatorStorageCall { account: me })),
        ("token_balance", tx::encode(&tokens::balanceOfCall { owner: me, id: u(12_345_678_901_234_567_890_123) })),
        ("redeem", redeem.clone()),
        ("redeem_neg", tx::encode(&tx::redeemPositionsCall { conditionId: cond, amounts: vec![u(0), u(10u128.pow(19))] })),
        (
            "gateway",
            tx::encode(&tx::redeemCall {
                positionIds: vec![vec![u(11), u(12)], vec![u(13)]],
                amounts: vec![vec![u(10u128.pow(18)), u(5)], vec![u(7)]],
                auth: tx::RedeemAuth { validFrom: u(1_798_000_000), refBlock: u(99), nonce: u(3), signature: Bytes::from(vec![0xcd; 65]) },
            }),
        ),
        ("execute", tx::kernel_execute(c.usdt, U256::ZERO, &redeem)),
    ];
    for (name, data) in got {
        assert_eq!(hex::encode(data), f["calls"][name].as_str().unwrap(), "{name}");
    }
}

#[test]
fn transactions_are_identical() {
    for t in fixture()["txs"].as_array().unwrap() {
        let x = &t["tx"];
        let mut key = [0; 32];
        hex::decode_to_slice(&t["key"].as_str().unwrap()[2..], &mut key).unwrap();
        let w = Wallet::new(&key, &AccountIdentity { chain_id: x["chainId"].as_u64().unwrap(), account: None }).unwrap();
        let tx = LegacyTx {
            nonce: x["nonce"].as_u64().unwrap(),
            gas_price: x["gasPrice"].as_u64().unwrap() as u128,
            gas: x["gas"].as_u64().unwrap(),
            to: x["to"].as_str().unwrap().parse().unwrap(),
            value: U256::from(x["value"].as_u64().unwrap()),
            data: hex::decode(&x["data"].as_str().unwrap()[2..]).unwrap(),
        };
        assert_eq!(hex::encode(tx.sign(&w).unwrap().0), t["raw"], "{x}");
    }
}
