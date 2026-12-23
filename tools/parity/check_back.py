"""退回旧机器人时用得上：让原项目的代码打开本程序写的账本，看它认不认、接不接管。

用法：python3 tools/parity/check_back.py <账本> <当时的毫秒时刻>
"""
import json
import shutil
import sqlite3
import sys
import tempfile

from common import HUICE

sys.path.insert(0, str(HUICE / "tests"))
import test_preopen as T  # noqa: E402

p, m = T.p, T.m
now = int(sys.argv[2])
path = tempfile.mkdtemp() + "/copy.sqlite3"  # 接管会改账本：在副本上做
shutil.copy(sys.argv[1], path)
raw = {slug: json.loads(body) for slug, body in sqlite3.connect(path).execute("SELECT slug, body FROM pairs")}
ctl, _, clock = T.controller(None, PREOPEN_MARKETS="btc5,eth5", PREOPEN_SHARES="10", PREOPEN_LEVELS="48x20,47x30", PREOPEN_AHEAD_MINUTES="60")
ctl.ledger.close()
clock.ms = now
ctl.ledger = p.Ledger(path)
rows = ctl.ledger.rows
assert set(rows) == set(raw) and len(rows) > 50, "条数对不上"
active = [x for x in rows.values() if x["phase"] == "active"]
resting = lambda x: sum(1 for o in x["orders"].values() if o["state"] == "open")
# 两边都已全部成交的，盘口上没有单了，留不留都一样
done = [x["slug"] for x in active if not resting(x)]
odd = {x["slug"]: ctl.differs(x) for x in active if resting(x) and ctl.differs(x) != ""}
before = sum(map(resting, active))
day = T.dt.datetime.fromtimestamp(now / 1000, m.BEIJING).date().isoformat()
mine = sum(x["pnl"] for x in raw.values() if x.get("accounted") and x.get("accounted_day") == day)
assert abs(ctl.ledger.day_pnl(day) - mine) < 1e-6, "当日盈亏对不上"
ctl.adopt()
kept = sum(1 for x in rows.values() if x["phase"] == "active" and resting(x))
after = sum(resting(x) for x in rows.values() if x["phase"] == "active")
summary = p.review(list(rows.values()), now)
filled = sum(1 for x in rows.values() if p.has_fill(x))
print(f"原项目读到 {len(rows)} 条：挂着 {len(active)}、有成交 {filled}、已结清 {sum(1 for x in rows.values() if x.get('accounted'))}；当日盈亏 {ctl.ledger.day_pnl(day):+.2f}")
print(f"接管：{kept} 条、{after} 张单原样留着；两边都已全部成交的 {len(done)} 条；和设置不同的 {len(odd)} 条 {list(odd.items())[:3]}")
print("复盘合计：", {k: summary["total"][k] for k in ("records", "settled", "wins", "losses", "pnl", "rebate")} if "total" in summary else list(summary)[:8])
assert not odd and kept == len(active) - len(done) and after == before > 20
print("✅ 旧程序认得这份账本，挂着的单全部接管")
