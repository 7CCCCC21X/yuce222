"""记账对拍：让原项目真正的 Controller / Ledger 处理一串随机事件，记下每一步之后的状态。

事件：时间流逝、快照成交、读订单记录、确认撤单、开始撤、排下一次重试、按官方结果结算、改名让位再挂。
另外：设置变化后每条挂单的判断（differs）、档位表变化后的换档（relevel）。
"""
import asyncio
import copy
import random
import sys

from common import HUICE, write

sys.path.insert(0, str(HUICE / "tests"))
import test_preopen as T  # noqa: E402  原项目测试里的离线 Controller

p, m = T.p, T.m
E18 = 10**18
DAYS = ["2026-11-06", "2026-11-07"]
OPEN, CLOSED = "OPEN", ["CANCELLED", "CANCELED", "EXPIRED", "INVALIDATED", "REJECTED", "FILLED", "MATCHED", "CLOSED"]


def wei(x):
    return str(int(round(x * 10**6)) * 10**12)


def slim(pair):
    """记录原样给 Rust 读，只把订单正文里比对用不到的字段去掉。"""
    x = copy.deepcopy(pair)
    for o in x["orders"].values():
        q = (o.get("body") or {}).get("data", {}).get("order")
        if q:
            o["body"] = {"data": {"order": {k: q[k] for k in ("tokenId", "makerAmount", "takerAmount", "expiration", "salt")}}}
    return x


class Scene:
    def __init__(self, seed):
        self.r = random.Random(seed)
        r = self.r
        self.lucky = r.choice([0.0, 0.0, 0.1, 0.5])  # 这一局成交多不多：一直没成交的才会重新挂
        starts = [T.NOW + 5400_000, T.NOW + 4 * 3600_000]
        self.markets = [T.market("btc", s, 100 + i, minutes=5) for i, s in enumerate(starts)]
        self.env = {"PREOPEN_MARKETS": "btc5", "PREOPEN_LEVELS": "47x20", "PREOPEN_SHARES": "10", "PREOPEN_AHEAD_MINUTES": "1440",
                    "PREOPEN_CANCEL_SECONDS": str(r.choice([20, 20, 40])), "PREOPEN_BALANCE_CAP": r.choice(["on", "on", "off"])}
        self.ctl, self.api, self.clock = T.controller(self.markets, **self.env)
        self.ctl.balance = r.choice([10000.0, 10000.0, 6.0])
        self.rows = {}      # 哈希 → 读到的记录
        self.calls = []
        self.plan = []
        ctl = self.ctl

        async def read(api, order, pair, digest=None):
            return copy.deepcopy(self.rows.get(order["hash"]))

        async def many(pairs, reason, *a, **k):
            self.calls.append(reason)

        self.read_patch = read
        ctl.cancel_many = many
        ctl.account_at = T.NOW

    async def place(self, window, level, attempt):
        c = p.candidate(self.markets[window], self.clock.ms, self.ctl.owner.config, self.ctl.settings)
        if c is None:
            return None
        price, shares = [("0.49", "10"), ("0.47", "20")][level]
        slug = c["slug"] + (f"#{level}" if level else "")
        c = {**c, "slug": slug, "window": c["slug"], "level": level, "price": price, "shares": shares, "attempt": attempt}
        balance, self.ctl.balance = self.ctl.balance, 10000.0  # 挂的时候余额总是够的；低余额只影响作废原因的判断
        await self.ctl.place_pair(c)
        self.ctl.balance = balance
        return self.ctl.ledger.rows.get(slug)

    def body(self, pair):
        return slim(pair)

    def digest(self, slug):
        x = self.ctl.ledger.rows.get(slug)
        if x is None:
            return None
        now, legs = self.clock.ms, []
        for side in ("up", "down"):
            o = x["orders"][side]
            legs.append([o["state"], round(float(o.get("filled") or 0), 6), str(o.get("id") or ""), int(o.get("gone_ms") or 0), int(o.get("fill_ms") or 0),
                         bool(o.get("refused")), bool(o.get("note")), len(o.get("fills_seen") or [])])
        c = self.ctl
        return [x["phase"], legs, bool(x.get("accounted")), x.get("accounted_day") or "", x.get("result") or "", round(float(x.get("pnl") or 0), 6),
                int(x.get("tries") or 0), int(x.get("retry_ms") or 0), int(x.get("refused_ms") or 0),
                [[e["day"], round(e["pnl"], 6)] for e in x.get("late") or []],
                bool(c.in_sprint(x)), int(c.finals_wait(x)), p.resting_orders(x, now), bool(p.counts_against(x)), bool(p.balance_refused(x)),
                bool(p.archivable(x, now)), bool(p.waiting_settle(x)), bool(c.supersedable(x)), p.refusal_words(x)]

    def whole(self):
        c = self.ctl
        strikes = {k: v for k, v in c.ledger.strikes().items() if v}
        return [round(c.risk(), 6), [round(c.ledger.day_pnl(d), 6) for d in DAYS], strikes,
                {s: c.market_bids(c.ledger.rows[s]) for s in sorted(c.ledger.rows) if "#" not in s and "@" not in s},
                sorted(x["slug"] for x in c.stuck_pairs(self.clock.ms)), self.wanted(strikes)]

    def wanted(self, strikes):
        """每一场现在该挂的档。"""
        out, c = [], self.ctl
        c.queued = set()
        for mk in self.markets:
            slug, st = mk["categorySlug"], {"pending": 0}
            start = int(slug.rsplit("-", 1)[1]) * 1000
            got = c.wanted_levels(slug, start, strikes, st, "BTC-5M") if start - self.clock.ms >= c.settings.timing("BTC-5M").entry_cutoff * 1000 else []
            out.append([[[k, lv, str(pr), int(sh)] for k, lv, pr, sh in got], st["pending"]])
        return out

    def review(self):
        """复盘的几个数：预期、偏离、对冲和单边、早一点撤单会怎样、返佣。"""
        qs = [p.quote_of(x) for x in self.ctl.ledger.rows.values()]
        ev, cut = p.ev_line(qs), p.cancel_study(qs)
        return {"ev": ev["ev"], "z": ev["z"], "both": ev["both"], "one": ev["one"], "pnl": cut["pnl"], "n": cut["n"],
                "cuts": [[x["s"], x["n"], x["pnl"], x["avoided"], x["late_n"], x["late_pnl"]] for x in cut["cuts"]],
                "rebate": [round(self.ctl.ledger.day_rebate(d), 6) for d in DAYS]}

    # --- 一步 -----------------------------------------------------------------------------------------------------------

    def record(self, order, pair, status=None, filled=None):
        """随机编一份订单记录：成交只增不减，偶尔给出不合法的数。"""
        r, shares = self.r, float(pair["shares"])
        have = max(float(order.get("filled") or 0), getattr(self, "real", {}).get(order["hash"], 0.0))
        if filled is None:
            filled = min(shares, have + (r.choice([1, 2.5, shares / 3, shares]) if r.random() < self.lucky else 0))
        self.real = {**getattr(self, "real", {}), order["hash"]: filled}
        status = status or r.choice([OPEN, OPEN, *CLOSED])
        amount = shares
        if r.random() < 0.02:
            filled = shares + 5
        if status == "FILLED" and filled < shares and self.lucky == 0:
            status = "CANCELLED"
        row = {"id": str(order.get("id") or 9000 + len(self.rows)), "hash": order["hash"], "status": status, "amount": wei(amount), "amountFilled": wei(filled),
               "order": {"side": 0}}
        if r.random() < 0.25:
            row["statusReason"] = r.choice(["USER", "post only would cross", "insufficient balance", "market closed"])
        self.rows[order["hash"]] = row
        return row

    def withdraw_plan(self):
        """把一条没成交的撤干净：撤 → 确认撤掉 → 一分钟后读最终记录 → 记账，之后就能重新挂。"""
        c, now = self.ctl, self.clock.ms
        ready = [x for x in c.ledger.rows.values() if "@" not in x["slug"] and x["phase"] != "closed" and not x.get("accounted")
                 and x["start_ms"] - now > 1200_000 and not any(float(o.get("filled") or 0) for o in x["orders"].values())
                 and all(o["state"] in ("open", "removed", "rejected") for o in x["orders"].values())]
        if not ready:
            return
        x = self.r.choice(ready)
        slug, sides = x["slug"], [s for s, o in x["orders"].items() if o["state"] not in p.NEVER_PLACED]
        words = self.r.choice([("市场状态 PAUSED", False), ("市场状态 PAUSED", False), ("人工暂停", True), ("设置不同，撤掉重挂", False)])
        self.plan = [("close", slug, words), *[("off", slug, s) for s in sides], ("tick", None, self.r.choice([61_000, 61_000, 20_000])),
                     *[("read", slug, s) for s in sides], ("book", slug, True), ("tick", None, self.r.choice([1_000, 1_000, 600_000]))]

    async def planned(self):
        kind, slug, arg = self.plan.pop(0)
        c = self.ctl
        if kind == "tick":
            self.clock.ms += arg
            return ["tick", arg], None
        x = c.ledger.rows[slug]
        if kind == "close":
            x["phase"], x["reason"] = "closing", arg[0]
            if arg[1]:
                x["free"] = True
            c.ledger.save(x)
            return ["close", slug, *arg], slug
        if kind == "off":
            if x["orders"][arg]["state"] == "open":
                c.off_book(x["orders"][arg])
                c.ledger.save(x)
                return ["off", slug, arg], slug
            return ["tick", 0], None
        if kind == "read":
            row = self.record(x["orders"][arg], x, "CANCELLED", 0.0)
            row["amountFilled"] = "0"
            await c.read_final(x["orders"][arg], x)
            c.ledger.save(x)
            return ["read", slug, arg, row, False], slug
        c.bookkeep(x, count=arg)
        return ["book", slug, arg], slug

    async def step(self):
        r, c, now = self.r, self.ctl, self.clock.ms
        if self.plan:
            return await self.planned()
        live = [x for x in c.ledger.rows.values()]
        kind = r.choices(["tick", "fill", "monitor", "read", "off", "close", "book", "settle", "again"], [30, 10, 10, 18, 14, 8, 14, 12, 14])[0]
        if kind == "tick" or not live:
            ms = r.choice([500, 2_000, 5_000, 15_000, 61_000, 61_000, 61_000, 300_000, 620_000])
            if r.random() < 0.1:
                # 直接跳到某一场的要紧时刻附近，或者跳到第二天
                x = r.choice(live) if live else None
                jumps = [x["cancel_ms"] + 500, x["expires"] * 1000 + 100, x["start_ms"] + 960_000, x["end_ms"] + 30_000] if x else []
                ahead = [t - now for t in jumps if t > now]
                ms = r.choice(ahead) if ahead else r.choice([ms, 16 * 3600_000])
            self.clock.ms += ms
            return ["tick", ms], None
        x = r.choice(live)
        slug, side = x["slug"], r.choice(["up", "down"])
        o = x["orders"][side]
        if kind == "fill":
            row = self.record(o, x, OPEN)
            try:
                c.apply_fill(o, row, x)
                bad = False
            except m.RemoteError:
                bad = True
            c.ledger.save(x)
            return ["fill", slug, side, row["amount"], row["amountFilled"], bad], slug
        if kind == "monitor":
            if x["phase"] != "active" or now >= x["start_ms"]:
                return await self.step()
            looks = {}
            for s, q in x["orders"].items():
                if r.random() < 0.5:
                    looks[s] = self.record(q, x)
                else:
                    self.rows.pop(q["hash"], None)
            x["created_ms"], x["checked_ms"] = min(x["created_ms"], now - 10_000), 0
            self.calls = []
            try:
                await c.monitor_pair(x)
                bad = False
            except m.RemoteError:
                bad = True
            c.ledger.save(x)
            ctx = {s: q["refused_ctx"] for s, q in x["orders"].items() if q.get("refused_ctx")}
            return ["monitor", slug, looks, bad, bool(self.calls), ctx], slug
        if x["phase"] == "active" and kind in ("read", "off", "book", "settle") and now < x["cancel_ms"]:
            kind = "close" if r.random() < 0.4 else "tick"
            if kind == "tick":
                self.clock.ms += 7_000
                return ["tick", 7_000], None
        if kind == "close" or x["phase"] == "active" and kind in ("read", "off", "book", "settle"):
            if x["phase"] == "closed":
                return await self.step()
            reason, free = r.choice([("到时撤单或停止挂单", True), ("一边未成交即结束，撤掉另一边", False), ("市场状态 PAUSED", False), ("设置不同，撤掉重挂", True),
                                     ("设置不同，撤掉重挂", False), ("预挂模式停止", False)])
            x["phase"], x["reason"] = "closing", reason
            if free:
                x["free"] = True
            c.ledger.save(x)
            return ["close", slug, reason, free], slug
        if kind == "off":
            if o["state"] not in ("open", "unknown", "placing"):
                return await self.step()
            c.off_book(o)
            c.ledger.save(x)
            return ["off", slug, side], slug
        if kind == "read":
            if o["state"] in p.NEVER_PLACED:
                return await self.step()
            row = self.record(o, x) if r.random() < 0.8 else None
            if row is None:
                self.rows.pop(o["hash"], None)
            try:
                await c.read_final(o, x)
                bad = False
            except m.RemoteError:
                bad = True
            c.ledger.save(x)
            return ["read", slug, side, row, bad], slug
        if kind == "book":
            count = r.random() < 0.7
            c.bookkeep(x, count=count)
            return ["book", slug, count], slug
        if kind == "settle":
            if x.get("accounted") or now < p.settle_from(x):
                return await self.step()
            word = r.choice(["up", "down", "split"])
            looks = {}
            for s, q in x["orders"].items():
                if r.random() < 0.85:
                    looks[s] = self.record(q, x, r.choice(["CANCELLED", "EXPIRED", "FILLED", OPEN]) if q["state"] != "final" else "CANCELLED")
                else:
                    self.rows.pop(q["hash"], None)
            c.cancel_api.market = self.settled_market
            m.predict_resolution = lambda market: {"split": True} if word == "split" else {"name": word.title()}
            m.PredictFeed.market_settled = staticmethod(lambda market: True)
            x["settle_checked"] = 0
            try:
                await c.settle_pair(x)
                bad = False
            except m.RemoteError:
                bad = True
            c.ledger.save(x)
            return ["settle", slug, word, looks, bad], slug
        # again：撤下来的让位，换新的盐再挂
        x = await self.pick_again()
        if x is None:
            self.withdraw_plan()
            return await self.step()
        key = slug = x["slug"]
        attempt = c.ledger.attempt_after(key)
        aside = f"{key}@{int(x.get('attempt') or 0)}"
        c.ledger.move([(key, aside)])
        window = 0 if str(self.markets[0]["categorySlug"]) == p.window_of(x) else 1
        c.queued.discard(key)
        made = await self.place(window, 1 if "#" in key else 0, attempt)
        return ["again", key, aside, attempt, self.body(made) if made else None], key

    async def pick_again(self):
        """优先挑能重新挂的。"""
        ready = [x for x in self.ctl.ledger.rows.values() if "@" not in x["slug"] and self.ctl.supersedable(x)]
        return self.r.choice(ready) if ready else None

    async def settled_market(self, mid):
        return {"id": mid, "status": "RESOLVED"}

    async def run(self, steps):
        old, p.read_order = p.read_order, self.read_patch
        try:
            first = []
            for w in range(2):
                for level in range(2):
                    x = await self.place(w, level, 0)
                    if self.r.random() < 0.25:  # 一边结果未知
                        o = x["orders"][self.r.choice(["up", "down"])]
                        o.update(state="unknown", id="")
                        o.pop("api_hash", None)
                        x["phase"], x["reason"] = "closing", "单边未确认或已到撤单时间"
                        self.ctl.ledger.save(x)
                    elif self.r.random() < 0.15:  # 一边被拒
                        o = x["orders"][self.r.choice(["up", "down"])]
                        o.update(state="rejected", id="", error=self.r.choice(["post-only order would cross", "insufficient collateral", "HTTP 400"]))
                        x["phase"], x["reason"], x["refused_ms"] = "closing", "单边未确认或已到撤单时间", self.clock.ms
                        self.ctl.ledger.save(x)
                    first.append(self.body(x))
            out, before = [], None
            for _ in range(steps):
                event, slug = await self.step()
                whole = self.whole()
                out.append([event, slug, self.digest(slug) if slug else None, None if whole == before else whole])  # None = 和上一步一样
                before = whole
            return {"env": self.env, "now": T.NOW, "rows": first, "steps": out, "review": self.review()}
        finally:
            p.read_order = old
            self.ctl.ledger.close()


# --- 设置变化 -----------------------------------------------------------------------------------------------------------------


async def changes(seed):
    """挂好一批以后换一套设置：每条的判断、换档后的键和档位。"""
    r = random.Random(seed)
    ladders = ["", "47x20", "48x15,47x20", "47x20,45x30", "46x10", "48x20,46x20,44x20", "48x15", "47x25"]
    base = {"PREOPEN_MARKETS": "btc5,eth5", "PREOPEN_LEVELS": r.choice(ladders[1:]), "PREOPEN_SHARES": "10", "PREOPEN_AHEAD_MINUTES": "1440"}
    markets = [T.market(stem, T.NOW + 1800_000 * (i + 1), 100 + i, minutes=5) for i, stem in enumerate(["btc", "btc", "eth"])]
    ctl, _, clock = T.controller(markets, **base)
    for mk in markets:
        c = p.candidate(mk, T.NOW, ctl.owner.config, ctl.settings)
        for level, (price, shares) in enumerate(ctl.settings.levels_for(c["key"])):
            slug = c["slug"] + (f"#{level}" if level else "")
            await ctl.place_pair({**c, "slug": slug, "window": c["slug"], "level": level, "price": str(price), "shares": str(shares), "attempt": 0})
    rows = ctl.ledger.rows
    for x in rows.values():
        o = x["orders"][r.choice(["up", "down"])]
        roll = r.random()
        if roll < 0.1:
            o.update(state="final", filled=float(x["shares"]), fill_ms=T.NOW)
        elif roll < 0.16:
            o.update(state="unknown", id="")
        elif roll < 0.2:
            o.update(state="removed", gone_ms=T.NOW)
        elif roll < 0.26:
            o.update(filled=2.0, fill_ms=T.NOW)
    old = [slim(x) for x in rows.values()]
    ctl.ledger.close()
    new = {**base, "PREOPEN_LEVELS": r.choice(ladders)}
    if r.random() < 0.3:
        new["PREOPEN_PRICE_CENTS"] = r.choice(["49", "50", "49"])
    if r.random() < 0.3:
        new["PREOPEN_SHARES"] = r.choice(["10", "12"])
    if r.random() < 0.3:
        new["PREOPEN_MARKETS"] = r.choice(["btc5", "eth5", "btc5,eth5", "none"])
    if r.random() < 0.3:
        new["PREOPEN_EXPIRY_SECONDS"] = r.choice(["5", "10", "15"])
    if r.random() < 0.2:
        new.update(PREOPEN_OWN_MARKETS="btc5", PREOPEN_BTC5_PRICE_CENTS=r.choice(["48", "49"]), PREOPEN_BTC5_DEEP_LEVELS=r.choice(["none", "47x20", "46x10"]))
    if r.random() < 0.4:
        new["PREOPEN_KEEP_PLACED"] = "on"
    ctl, _, clock = T.controller(markets, **new)
    clock.ms = T.NOW + r.choice([0, 60_000, 1_800_000])
    ctl.ledger.rows = {x["slug"]: copy.deepcopy(x) for x in old}
    ctl.ledger.reindex()
    plain = {s: ctl.differs(x) for s, x in ctl.ledger.rows.items()}
    ctl.relevel()
    moved = sorted([x["orders"]["up"]["hash"], s, int(x["level"]), int(x.get("attempt") or 0), ctl.differs(x)] for s, x in ctl.ledger.rows.items())
    ctl.ledger.close()
    return {"env": new, "now": clock.ms, "rows": old, "differs": plain, "moved": moved}


async def main():
    scenes = [await Scene(seed).run(60) for seed in range(200)]
    settings = [await changes(10_000 + i) for i in range(420)]
    kinds = {}
    for s in scenes:
        for e in s["steps"]:
            kinds[e[0][0]] = kinds.get(e[0][0], 0) + 1
    print("事件：", kinds)
    done = [x for s in scenes for e in s["steps"] if (x := e[2]) and x[2]]
    print("已结清的状态", len(done), "有迟到成交的", sum(1 for x in done if x[9]))
    words = {}
    for s in settings:
        for v in s["differs"].values():
            words[v] = words.get(v, 0) + 1
    print("设置变化：", words)
    write("ledger.json.gz", {"days": DAYS, "scenes": scenes, "changes": settings})


asyncio.run(main())
