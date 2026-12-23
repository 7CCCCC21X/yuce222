"""订单签名、金额、盐、登录签名、链上调用数据：原项目（eth_account 参考实现）的答案。私钥全是公开测试值。"""
import hashlib

from common import RNG, write

import live

D = live.D
KEYS = ["0x" + "01" * 32, "0x" + "42" * 32, "0x" + "%064x" % (0xFFFFFFFF_FFFFFFFF_FFFFFFFF_FFFFFFFE_BAAEDCE6_AF48A03B_BFD25E8C_D0364140), "0x" + "%064x" % 7]
ACCOUNTS = ["", "0x1111111111111111111111111111111111111111", "0xAbCdEf0123456789aBcDeF0123456789AbCdEf01"]
orders = []
wallets = {}
for i in range(260):
    key, account, chain = RNG.choice(KEYS), RNG.choice(ACCOUNTS), RNG.choice([56, 97])
    w = wallets.setdefault((key, account, chain), live.Wallet(key, chain, account))
    v2 = RNG.random() < .4
    neg, yb = RNG.random() < .5, RNG.random() < .5
    cents, shares = RNG.randrange(1, 51), RNG.randrange(1, 501)
    price, size = D(cents) / 100, D(shares)
    token = str(RNG.getrandbits(RNG.choice([255, 256, 200, 8])) + 1)
    market_id, expires = str(RNG.randrange(1, 10 ** 8)), RNG.randrange(1_790_000_000, 1_900_000_000)
    level, attempt = RNG.choice([0, 0, 1, 7, 15]), RNG.choice([0, 0, 1, 4])
    fee = RNG.choice([0, 200, 1000, 35])
    identity = (f"preopen-v2|{chain}|{w.maker.lower()}|{market_id}|{token}|{expires}|{price}|{size}" + (f"|L{level}" if level else "") + (f"|{attempt}" if attempt else ""))
    salt = int.from_bytes(hashlib.sha256(identity.encode()).digest()[:8], "big") % live.MAX_SALT
    if v2:
        a = live.predict_limit_amounts(True, live.to_wei(price), live.to_wei(size), 2)
        order = live.build_predict_order(w, token, a["maker"], a["taker"], expires, salt=salt, now_s=expires - 3600)
        digest, signature = w.sign_predict_order_plain(order)
        body = live.predict_post_only(order, signature, digest, a["price"])
    else:
        a = live.limit_amounts(True, live.to_wei(price), live.to_wei(size))
        order = live.build_order(w, token, a["maker"], a["taker"], fee, expires, salt=salt)
        digest, signature = w.sign_order_plain(order, neg, yb)
        body = {"data": {"order": {**order, "signature": signature, "hash": digest}, "strategy": "LIMIT", "pricePerShare": str(a["price_per_share"]),
                         "isPostOnly": True, "selfTradePrevention": "CANCEL_TAKER"}}
    orders.append({"key": key, "account": account, "chain": chain, "v2": v2, "neg": neg, "yb": yb, "cents": cents, "shares": shares, "token": token, "market_id": market_id,
                   "expires": expires, "level": level, "attempt": attempt, "fee": fee, "salt": salt, "hash": digest, "maker": w.maker, "body": body})

logins = []
for (key, account, chain), w in list(wallets.items())[:12]:
    text = RNG.choice(["Welcome to Predict!\n\nNonce: 12345\nTerms: docs.predict.fun", "登录 Predict：abc", "predict.fun wants you to sign in with your Ethereum account:\n0x"])
    logins.append({"key": key, "account": account, "chain": chain, "text": text, "signature": w.sign_text(text)})

# 链上：合约调用数据和整笔交易
chain = live.Chain("http://localhost", wallets[next(k for k in wallets if k[1] == "")])
enc = live.Chain.encode
cond = bytes.fromhex("ab" * 32)
A = live.ADDRESSES[56]
calls = {
    "balance": enc("balanceOf(address)", ["address"], [ACCOUNTS[1]]), "allowance": enc("allowance(address,address)", ["address", "address"], [ACCOUNTS[1], A["CTF_EXCHANGE"]]),
    "approve": enc("approve(address,uint256)", ["address", "uint256"], [A["PREDICT_EXCHANGE"], live.MAX_UINT256]),
    "approve_all": enc("setApprovalForAll(address,bool)", ["address", "bool"], [A["NEG_RISK_ADAPTER"], True]),
    "approved": enc("isApprovedForAll(address,address)", ["address", "address"], [ACCOUNTS[1], A["NEG_RISK_ADAPTER"]]),
    "owner": enc("ecdsaValidatorStorage(address)", ["address"], [ACCOUNTS[1]]),
    "token_balance": enc("balanceOf(address,uint256)", ["address", "uint256"], [ACCOUNTS[1], 12345678901234567890123]),
    "redeem": enc("redeemPositions(address,bytes32,bytes32,uint256[])", ["address", "bytes32", "bytes32", "uint256[]"], [A["USDT"], bytes(32), cond, [2]]),
    "redeem_neg": enc("redeemPositions(bytes32,uint256[])", ["bytes32", "uint256[]"], [cond, [0, 10 ** 19]]),
    "gateway": enc(live.GATEWAY_REDEEM, ["uint256[][]", "uint256[][]", "(uint256,uint256,uint256,bytes)"],
                   [[[11, 12], [13]], [[10 ** 18, 5], [7]], (1798000000, 99, 3, bytes.fromhex("cd" * 65))]),
}
inner = calls["redeem"]
calls["execute"] = enc("execute(bytes32,bytes)", ["bytes32", "bytes"], [bytes(32), bytes.fromhex(A["USDT"][2:]) + (0).to_bytes(32, "big") + inner])
txs = []
for i in range(12):
    key, chain_id = RNG.choice(KEYS), RNG.choice([56, 97])
    w = live.Wallet(key, chain_id, "")
    tx = {"chainId": chain_id, "nonce": RNG.choice([0, 1, 200, 70000]), "gasPrice": RNG.choice([10 ** 8, 3 * 10 ** 9, 1]), "gas": RNG.randrange(21000, 900000), "to": A["USDT"],
          "value": RNG.choice([0, 1, 10 ** 18]), "data": "0x" + calls[RNG.choice(["approve", "redeem", "execute", "balance"])].hex()}
    raw = w.sign_transaction(tx)
    txs.append({"key": key, "tx": tx, "raw": raw.hex()})
write("signing.json", {"orders": orders, "logins": logins, "calls": {k: v.hex() for k, v in calls.items()}, "txs": txs})
