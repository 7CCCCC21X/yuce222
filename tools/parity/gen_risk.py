"""风控对拍：止损线触发和解除、单卡止损、资金上限、余额、单笔上限，由原项目的 Controller 判断。"""
import asyncio
import collections
import random
import sys

from common import HUICE, write

sys.path.insert(0, str(HUICE / "tests"))
import test_preopen as T  # noqa: E402

p, m = T.p, T.m
CARDS = ["BTC-15M", "BTC-5M", "ETH-5M", "NVDA-15M"]
OWN = {"BTC-15M": "BTC15", "BTC-5M": "BTC5", "ETH-5M": "ETH5", "NVDA-15M": "NVDA15"}
DAY = 86_400_000


def day_of(ms):
    return T.dt.datetime.fromtimestamp(ms / 1000, m.BEIJING).date().isoformat()


def stops(seed):
    """一串“记一笔盈亏 / 改线 / 过一会儿 / 重启”，每步之后看停没停。"""
    r = random.Random(seed)
    env = {"PREOPEN_MARKETS": "all", "PREOPEN_MAX_DAILY_LOSS_USD": r.choice(["0", "20", "50"]), "PREOPEN_CARD_MAX_DAILY_LOSS_USD": r.choice(["0", "0", "15"])}
    ctl, _, clock = T.controller(None, **env)
    said, out, n = [], [], 0
    ctl.notify = lambda text, key="", **k: said.append(key.rsplit(":", 1)[0].removeprefix("preopen:"))
    for _ in range(16):
        kind = r.choices(["pnl", "line", "card", "own", "tick", "day", "restart"], [40, 10, 6, 8, 14, 6, 6])[0]
        if kind == "pnl":
            n += 1
            card, usd = r.choice(CARDS), round(r.choice([-1, -1, -1, 1, 1]) * r.choice([3, 7.5, 12, 20, 33.33]), 2)
            ctl.ledger.save({"slug": f"x-{n}", "key": card, "market_id": str(n), "start_ms": clock.ms - 900_000, "end_ms": clock.ms - 600_000, "cancel_ms": clock.ms - 920_000,
                             "expires": clock.ms // 1000 - 910, "phase": "closed", "price": "0.49", "shares": "10", "accounted": True, "accounted_day": day_of(clock.ms),
                             "pnl": usd, "result": "up", "orders": {s: {"hash": f"0x{n}{s}", "id": f"{n}{s}", "state": "final", "filled": 10.0} for s in ("up", "down")}})
            event = ["pnl", card, usd]
        elif kind == "tick":
            clock.ms += r.choice([1_000, 600_000, 3_600_000])
            event = ["now", clock.ms]
        elif kind == "day":
            clock.ms += DAY
            event = ["now", clock.ms]
        elif kind == "restart":
            again = p.Controller(ctl.owner)  # 新的 Controller 从账本读回停着的状态
            again.ledger = ctl.ledger
            again.loss_rec = ctl.ledger.kept(p.LOSS_STOP_KEY) or {}
            again.card_stops = ctl.ledger.kept(p.CARD_STOP_KEY) or {}
            again.mark_card_stops()
            again.notify = ctl.notify
            ctl, event = again, ["restart"]
        else:
            if kind == "line":
                env["PREOPEN_MAX_DAILY_LOSS_USD"] = r.choice(["0", "10", "20", "35", "50", "100"])
            elif kind == "card":
                env["PREOPEN_CARD_MAX_DAILY_LOSS_USD"] = r.choice(["0", "8", "15", "40"])
            else:
                env[f"PREOPEN_{OWN[r.choice(CARDS)]}_MAX_DAILY_LOSS_USD"] = r.choice(["0", "off", "5", "25", "60"])
            fresh, _, _ = T.controller(None, **env)
            ctl.owner.config = fresh.owner.config
            fresh.ledger.close()
            event = ["env", dict(env)]
        said.clear()
        ctl.check_loss_stop(clock.ms)
        ctl.check_card_stops(clock.ms)
        rec = ctl.loss_today()
        edge = p.day_end_ms(day_of(clock.ms))
        out.append([event, bool(ctl.loss_stop()), [rec["line"], rec["pnl"], rec["at"]] if rec else None,
                    {k: [v["line"], v["pnl"], v["at"]] for k, v in ctl.card_stops.items()},
                    [[c, bool(ctl.card_stopped(c, edge - 1)), bool(ctl.card_stopped(c, edge))] for c in CARDS], sorted(said)])
    ctl.ledger.close()
    return {"now": T.NOW, "env": {"PREOPEN_MARKETS": "all", **{k: v for k, v in env.items() if False}}, "steps": out}


def first_env(seed):
    r = random.Random(seed)
    return {"PREOPEN_MARKETS": "all", "PREOPEN_MAX_DAILY_LOSS_USD": r.choice(["0", "20", "50"]), "PREOPEN_CARD_MAX_DAILY_LOSS_USD": r.choice(["0", "0", "15"])}


async def money(seed):
    """挂着几档时，再挂一档过不过得了钱的关。"""
    r = random.Random(seed)
    env = {"PREOPEN_MARKETS": "btc", "PREOPEN_AHEAD_MINUTES": "1440", "PREOPEN_SHARES": "20", "PREOPEN_PRICE_CENTS": "49"}
    mk = T.market("btc", T.NOW + 3600_000, 7)
    ctl, _, clock = T.controller([mk], **env)
    c = p.candidate(mk, T.NOW, ctl.owner.config, ctl.settings)
    for level in range(r.randint(0, 3)):
        slug = c["slug"] + (f"#{level}" if level else "")
        await ctl.place_pair({**c, "slug": slug, "window": c["slug"], "level": level, "price": f"0.{49 - level}", "shares": str(r.choice([10, 20, 30])), "attempt": 0})
    rows = [T.copy.deepcopy(x) for x in ctl.ledger.rows.values()]
    held = ctl.ledger.rows
    ctl.ledger.close()
    checks = []
    for _ in range(12):
        limits = {**env, "PREOPEN_MAX_OPEN_USD": r.choice(["0", "20", "49", "60", "100"]), "LIVE_MAX_ORDER_USD": r.choice(["4", "9.8", "10", "100"]),
                  "PREOPEN_BALANCE_CAP": r.choice(["on", "on", "off"])}
        test, _, _ = T.controller([mk], **limits)
        test.ledger.rows = held
        test.ledger.reindex()
        test.balance = r.choice([5.0, 19.6, 20.0, 49.0, 70.0, 1000.0])
        spent = r.choice([0, 0, 0.4, 10.0])
        test.balance_wall = 1000.0
        test.spent_log = collections.deque([(500.0, 99.0), (2000.0, spent)])
        cents, shares = r.choice([49, 48, 40]), r.choice([10, 20, 25])
        side = cents * shares / 100
        checks.append([limits, test.balance, spent, cents, shares, bool(test.budget_problem(2 * side, side)), bool(test.room_problem({**c, "slug": c["slug"] + "#9"}, 2 * side))])
        test.ledger.rows = {}
        test.ledger.close()
    return {"now": T.NOW, "rows": rows, "checks": checks}


async def main():
    runs = []
    for seed in range(260):
        s = stops(seed)
        s["env"] = first_env(seed)
        runs.append(s)
    trips = sum(1 for s in runs for e in s["steps"] if e[5])
    cash = [await money(50_000 + i) for i in range(60)]
    print("止损通知", trips, "次；停着的步数", sum(1 for s in runs for e in s["steps"] if e[1]), "；钱不够", sum(c[5] for x in cash for c in x["checks"]), "这一场超余额", sum(c[6] for x in cash for c in x["checks"]))
    write("risk.json.gz", {"stops": runs, "money": cash})


asyncio.run(main())
