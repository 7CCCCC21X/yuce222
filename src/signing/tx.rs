//! 链上交易：RLP 编码、签名（EIP-155 传统格式），以及用到的合约调用数据。

use alloy_primitives::{keccak256, Address, Bytes, B256, U256};
use alloy_sol_types::{sol, SolCall};

use super::wallet::{SignError, Wallet};

sol! {
    function balanceOf(address owner) returns (uint256);
    function allowance(address owner, address spender) returns (uint256);
    function approve(address spender, uint256 amount) returns (bool);
    function setApprovalForAll(address operator, bool approved);
    function isApprovedForAll(address owner, address operator) returns (bool);
    function ecdsaValidatorStorage(address account) returns (address);
    function execute(bytes32 mode, bytes data);
    function redeemPositions(bytes32 conditionId, uint256[] amounts);

    struct RedeemAuth { uint256 validFrom; uint256 refBlock; uint256 nonce; bytes signature; }
    function redeem(uint256[][] positionIds, uint256[][] amounts, RedeemAuth auth);
}

/// 同名不同参的函数单独放一层。
pub mod tokens {
    use alloy_sol_types::sol;
    sol! {
        function balanceOf(address owner, uint256 id) returns (uint256);
        function redeemPositions(address collateral, bytes32 parent, bytes32 conditionId, uint256[] indexSets);
    }
}

pub fn encode<C: SolCall>(call: &C) -> Vec<u8> {
    call.abi_encode()
}

/// Predict 智能账户代为执行：目标 ‖ 金额 ‖ 调用数据，包进 Kernel 的 execute。
pub fn kernel_execute(to: Address, value: U256, data: &[u8]) -> Vec<u8> {
    let mut packed = Vec::with_capacity(52 + data.len());
    packed.extend_from_slice(to.as_slice());
    packed.extend_from_slice(&value.to_be_bytes::<32>());
    packed.extend_from_slice(data);
    encode(&executeCall { mode: B256::ZERO, data: Bytes::from(packed) })
}

/// 传统格式的交易。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyTx {
    pub nonce: u64,
    pub gas_price: u128,
    pub gas: u64,
    pub to: Address,
    pub value: U256,
    pub data: Vec<u8>,
}

fn rlp_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.len() == 1 && bytes[0] < 0x80 {
        out.push(bytes[0]);
        return;
    }
    rlp_head(out, bytes.len(), 0x80);
    out.extend_from_slice(bytes);
}

fn rlp_head(out: &mut Vec<u8>, len: usize, base: u8) {
    if len < 56 {
        out.push(base + len as u8);
    } else {
        let be = len.to_be_bytes();
        let be = &be[be.iter().position(|b| *b != 0).unwrap_or(7)..];
        out.push(base + 55 + be.len() as u8);
        out.extend_from_slice(be);
    }
}

/// 整数：去掉前导 0 的大端字节，0 是空串。
fn rlp_uint(out: &mut Vec<u8>, be: &[u8]) {
    let start = be.iter().position(|b| *b != 0).unwrap_or(be.len());
    rlp_bytes(out, &be[start..]);
}

impl LegacyTx {
    fn fields(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(160 + self.data.len());
        rlp_uint(&mut out, &self.nonce.to_be_bytes());
        rlp_uint(&mut out, &self.gas_price.to_be_bytes());
        rlp_uint(&mut out, &self.gas.to_be_bytes());
        rlp_bytes(&mut out, self.to.as_slice());
        rlp_uint(&mut out, &self.value.to_be_bytes::<32>());
        rlp_bytes(&mut out, &self.data);
        out
    }

    fn list(body: Vec<u8>) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len() + 9);
        rlp_head(&mut out, body.len(), 0xc0);
        out.extend_from_slice(&body);
        out
    }

    /// （可广播的原始交易, 交易哈希）。
    pub fn sign(&self, wallet: &Wallet) -> Result<(Vec<u8>, B256), SignError> {
        let chain = wallet.contracts.chain_id;
        let mut unsigned = self.fields();
        rlp_uint(&mut unsigned, &chain.to_be_bytes());
        rlp_uint(&mut unsigned, &[]);
        rlp_uint(&mut unsigned, &[]);
        let signature = wallet.sign_digest(&keccak256(LegacyTx::list(unsigned)))?;
        let mut signed = self.fields();
        rlp_uint(&mut signed, &(chain * 2 + 35 + (signature[64] - 27) as u64).to_be_bytes());
        rlp_uint(&mut signed, &signature[..32]);
        rlp_uint(&mut signed, &signature[32..64]);
        let raw = LegacyTx::list(signed);
        let hash = keccak256(&raw);
        Ok((raw, hash))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AccountIdentity;
    use alloy_consensus::{SignableTransaction, TxLegacy};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{address, Signature, TxKind};

    #[test]
    fn selectors() {
        assert_eq!(hex::encode(balanceOfCall::SELECTOR), "70a08231");
        assert_eq!(hex::encode(allowanceCall::SELECTOR), "dd62ed3e");
        assert_eq!(hex::encode(approveCall::SELECTOR), "095ea7b3");
        assert_eq!(hex::encode(redeemCall::SELECTOR), "38582fdd");
        assert_eq!(hex::encode(tokens::balanceOfCall::SELECTOR), "00fdd58e");
        assert_eq!(hex::encode(tokens::redeemPositionsCall::SELECTOR), "01b7037c");
    }

    /// 和 alloy 的交易编码、签名结果逐字节一致。
    #[test]
    fn transactions_match_alloy() {
        let w = Wallet::new(&[7; 32], &AccountIdentity { chain_id: 56, account: None }).unwrap();
        for (nonce, gas_price, value, len) in [
            (0u64, 1u128, 0u128, 0usize),
            (1, 100_000_000, 5, 1),
            (127, 3_000_000_000, 10u128.pow(18), 55),
            (300, 1 << 70, 1, 56),
            (u64::MAX, 7, 0, 700),
        ] {
            let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let to = address!("55d398326f99059fF775485246999027B3197955");
            let mine = LegacyTx { nonce, gas_price, gas: 210_000, to, value: U256::from(value), data: data.clone() };
            let (raw, hash) = mine.sign(&w).unwrap();
            let theirs = TxLegacy {
                chain_id: Some(56),
                nonce,
                gas_price,
                gas_limit: 210_000,
                to: TxKind::Call(to),
                value: U256::from(value),
                input: data.into(),
            };
            let sig = w.sign_digest(&theirs.signature_hash()).unwrap();
            let signature = Signature::from_bytes_and_parity(&sig[..64], sig[64] == 28);
            let signed = theirs.into_signed(signature);
            assert_eq!(raw, signed.encoded_2718(), "nonce {nonce}");
            assert_eq!(hash, *signed.hash());
        }
    }
}
