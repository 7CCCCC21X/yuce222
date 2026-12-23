"""场次规则、设置解析、标题核对、结算结果：原项目的答案，供 tests/parity_rules.rs 逐条比较。"""
import datetime as dt
import hashlib
import types

from common import RNG, write

import main as core
import preopen

UTC = dt.timezone.utc
CONFIG = types.SimpleNamespace(holidays=core.parse_holidays({}))


def ms(*args):
    return int(dt.datetime(*args, tzinfo=UTC).timestamp() * 1000)


def settings(env):
    return core.PreopenSettings.from_env({"PREOPEN_15M": "on", **env}, force=True)


# --- 场次清单 -------------------------------------------------------------------------------------------------------------
NOWS = [ms(2026, 10, 31, 2, 3), ms(2026, 10, 31, 23, 58), ms(2026, 11, 1, 4, 59), ms(2026, 11, 1, 6, 1), ms(2026, 11, 18, 21, 30), ms(2026, 11, 25, 15),
        ms(2026, 11, 26, 3), ms(2026, 11, 27, 1), ms(2026, 11, 28, 9), ms(2026, 12, 4, 14, 7), ms(2026, 12, 6, 23), ms(2026, 12, 23, 12, 34), ms(2026, 12, 24, 2),
        ms(2026, 12, 24, 20), ms(2026, 12, 25, 11), ms(2026, 12, 27, 5), ms(2026, 12, 30, 22), ms(2027, 1, 1, 1), ms(2027, 1, 3, 23, 50), ms(2027, 1, 4, 6),
        ms(2027, 1, 17, 12), ms(2027, 2, 5, 2), ms(2027, 3, 13, 20), ms(2027, 3, 14, 6, 59), ms(2027, 3, 14, 8), ms(2027, 3, 25, 17), ms(2027, 6, 17, 9),
        ms(2027, 7, 4, 21), ms(2027, 11, 6, 23), ms(2027, 11, 7, 5, 30), ms(2027, 11, 25, 12), ms(2027, 12, 23, 13)]
NOWS += [ms(2026, 10, 1) + RNG.randrange(440 * 86_400_000) for _ in range(40)]
ENVS = [
    {"PREOPEN_MARKETS": "all"},
    {"PREOPEN_MARKETS": "all", "PREOPEN_US_HOURS": "regular", "PREOPEN_OPEN_QUIET_MINUTES": "30"},
    {"PREOPEN_MARKETS": "all", "PREOPEN_US_HOURS": "night,post", "PREOPEN_WEEKEND": "btc", "PREOPEN_AHEAD_MINUTES": "720"},
    {"PREOPEN_MARKETS": "all", "PREOPEN_WEEKEND": "off", "PREOPEN_ENTRY_SECONDS": "600", "PREOPEN_US_HOURS": "盘前"},
    {"PREOPEN_MARKETS": "btc,btc5,btc1h,btc1d,xau,nvda,skhynix", "PREOPEN_WEEKEND_MARKETS": "btc5,xau", "PREOPEN_BTC5_AHEAD_MINUTES": "60",
     "PREOPEN_BTC5_EXPIRY_SECONDS": "100", "PREOPEN_BTC5_CANCEL_SECONDS": "110"},
]
grids = []
for env in ENVS:
    s = settings(env)
    for now in NOWS:
        rows = preopen.window_starts(now, CONFIG, s)
        text = "".join(f"{r.key}:{start}\n" for r, start in rows)
        grids.append({"env": env, "now": now, "n": len(rows), "sha": hashlib.sha256(text.encode()).hexdigest(),
                      "first": [f"{r.key}:{start}" for r, start in rows[:3]]})

# 每张卡随机若干场的固定信息：链接、名字、撤单、到期、北京日期
windows = []
s = settings({"PREOPEN_MARKETS": "all", "PREOPEN_US_PRE_CANCEL_SECONDS": "60", "PREOPEN_OWN_MARKETS": "all", "PREOPEN_ETH5_CANCEL_SECONDS": "35"})
for card in core.preopen_cards():
    for _ in range(12):
        start = card.first_start(ms(2026, 9, 1) + RNG.randrange(480 * 86_400_000))
        slug = card.slug_of(start)
        timed = s.timing(card.key, start)
        windows.append({"key": card.key, "start": start, "slug": slug, "back": card.start_of(slug), "end": card.end_of(start), "name": card.window_spec(start).name,
                        "cancel": start - timed.cancel_seconds * 1000, "expires": start // 1000 - timed.expiry_seconds,
                        "day": dt.datetime.fromtimestamp(start / 1000, core.BEIJING).date().isoformat(),
                        "shut": preopen.market_shut(card, start, s), "lean": preopen.leaning_window(card, start),
                        "weekend": preopen.on_weekend(start)})

# --- 挂单资格 -------------------------------------------------------------------------------------------------------------
NOW = ms(2026, 12, 23, 12, 34)
candidates = []
pool = [settings(e) for e in ENVS[:4]]
for i in range(900):
    which = RNG.randrange(4)
    s = pool[which]
    card = RNG.choice(core.preopen_cards())
    start = card.first_start(NOW + RNG.randrange(-3_600_000, 26 * 3_600_000))
    at = core.et_clock(start)
    end = core.et_clock(card.end_of(start))
    clock = lambda t: f"{t.hour % 12 or 12}:{t.minute:02d}{'AM' if t.hour < 12 else 'PM'}"
    month = core.MONTHS[at.month - 1].title()
    question = RNG.choice([f"Bitcoin Up or Down - {month} {at.day}, {clock(at)}-{clock(end)} ET", f"Up or Down on {month} {at.day}?", "涨或跌",
                           f"Bitcoin Up or Down - {month} {at.day}, {at.hour % 12 or 12}{'AM' if at.hour < 12 else 'PM'} ET"])
    market = {"id": 100 + i, "conditionId": "0x01", "status": "REGISTERED", "tradingStatus": "OPEN", "question": question, "makerFeeBps": 0,
              "feeRateBps": 200, "isNegRisk": False, "isYieldBearing": False, "outcomes": []}
    for _ in range(RNG.choice([0, 0, 1, 1, 2])):
        k, v = RNG.choice([("status", "RESOLVED"), ("status", ""), ("tradingStatus", "CANCEL_ONLY"), ("tradingStatus", "MATCHING_NOT_ENABLED"), ("tradingStatus", None),
                           ("isVisible", False), ("isVisible", True), ("makerFeeBps", 10), ("makerFeeBps", "0"), ("makerFeeBps", None), ("id", None), ("conditionId", ""),
                           ("question", "Bitcoin Up or Down - June 3, 1:00AM-1:15AM ET")])
        market[k] = v
    slug = card.slug_of(start) if RNG.random() > .03 else RNG.choice(["doge-updown-15m-1793867400", "", f"btc-updown-15m-{start // 1000 + 7}"])
    candidates.append({"env": which, "slug": slug, "market": market, "why": preopen.candidate_problem({**market, "categorySlug": slug}, NOW, CONFIG, s)})

# --- 标题 ---------------------------------------------------------------------------------------------------------------
titles = []
for _ in range(500):
    card = RNG.choice(core.preopen_cards())
    start = card.first_start(ms(2026, 10, 25) + RNG.randrange(200 * 86_400_000))
    at, end = core.et_clock(start), core.et_clock(card.end_of(start))
    if RNG.random() < .4:
        at = at + dt.timedelta(minutes=RNG.choice([-60, -15, 15, 60, 720, 1440]))
    if RNG.random() < .2:
        end = end + dt.timedelta(minutes=RNG.choice([-5, 15, 720]))
    half = lambda t: "AM" if t.hour < 12 else "PM"
    h = lambda t: t.hour % 12 or 12
    dash = RNG.choice(["-", " - ", "–", "~", "至"])
    month = RNG.choice([core.MONTHS[at.month - 1].title(), core.MONTHS[at.month - 1].upper()])
    q = RNG.choice([
        f"Bitcoin Up or Down - {month} {at.day}, {h(at)}:{at.minute:02d}{half(at)}{dash}{h(end)}:{end.minute:02d}{half(end)} ET",
        f"BNB Up or Down - {month} {at.day}, {h(at)}:{at.minute:02d}{dash}{h(end)}:{end.minute:02d}{half(end)} EST",
        f"涨或跌 {at.hour}:{at.minute:02d}{dash}{end.hour}:{end.minute:02d} ET",
        f"Bitcoin Up or Down - {month} {at.day}, {h(at)}{half(at)} ET", f"Ethereum Up or Down - {month} {at.day}, {h(at)}{dash}{h(end)}{half(end)} ET",
        f"Bitcoin Up or Down on {month} {at.day}?", f"Up or Down {h(at)}:{at.minute:02d} {half(at).lower()} et", "没有时间"])
    titles.append({"key": card.key, "start": start, "q": q, "why": card.title_problem(q, start)})

# --- 结算结果 -----------------------------------------------------------------------------------------------------------
results = []
for _ in range(400):
    names = RNG.choice([("Up", "Down"), ("Down", "Up"), ("Yes", "No"), ("涨", "跌")])
    outs = [{"name": n, "indexSet": k, "onChainId": str(10 + k)} for n, k in zip(names, RNG.choice([(1, 2), (2, 1)]))]
    m = {"status": RNG.choice(["REGISTERED", "RESOLVED", "Settled", "FINALIZED", "PAUSED", ""]), "outcomes": outs}
    if RNG.random() < .3:
        for o in outs:
            o["status"] = RNG.choice(["WON", "LOST", None, "winner"])
    if RNG.random() < .3:
        a = RNG.choice(["1", "0", 0.5, 1, "0.5", None, ""])
        field = RNG.choice(["payout", "payoutNumerator", "payoutPerShare"])
        outs[0][field], outs[1][field] = a, RNG.choice([a, "0", 1])
    if RNG.random() < .6:
        m[RNG.choice(["resolution", "resolvedOutcome", "winner"])] = RNG.choice(
            [{"name": names[0]}, {"indexSet": 2}, {"indexSet": "1", "name": names[1]}, names[1].upper(), "", None, {"outcome": names[0]}, "谁知道", 7])
    got = core.predict_resolution(m)
    results.append({"market": m, "result": None if got is None else "split" if got["split"] else got["index_set"]})

# --- 设置解析 -----------------------------------------------------------------------------------------------------------
VALUES = {
    "PREOPEN_PRICE_CENTS": ["49", "50", "1", "45", "0", "51", "45.5", "", "abc", " 48 "],
    "PREOPEN_SHARES": ["10", "1", "500", "501", "100", "3"],
    "PREOPEN_LEVELS": ["", "48x20", "48x20,47x40", "48X20，47×40", "47x40,48x20", "48*30", "48x1", "48x20,", "x", "48x20,47x40,46x40,45x40,44x40"],
    "PREOPEN_CANCEL_SECONDS": ["20", "3", "2", "60", "900", "901", "1", "130"],
    "PREOPEN_EXPIRY_SECONDS": ["10", "1", "2", "0", "600", "30"],
    "PREOPEN_ENTRY_SECONDS": ["180", "60", "3600", "3601", "90"],
    "PREOPEN_AHEAD_MINUTES": ["1440", "3", "2", "60"],
    "PREOPEN_DEEP_AHEAD_MINUTES": ["", "0", "60", "1440", "2"],
    "PREOPEN_MARKETS": ["all", "none", "btc", "BTC5,eth", "btc-1h", "doge", ""],
    "PREOPEN_WEEKEND": ["on", "off", "btc", "BTC", "?"],
    "PREOPEN_WEEKEND_MARKETS": ["all", "none", "btc，btc5", "eth", "doge", ""],
    "PREOPEN_US_HOURS": ["", "23h", "regular", "盘后", "post,regular", "bad", "night pre regular post", "23小时"],
    "PREOPEN_US_PRE_CANCEL_SECONDS": ["0", "60", "10", "150", "-1"],
    "PREOPEN_OPEN_QUIET_MINUTES": ["15", "0", "", "121", "45"],
    "PREOPEN_LIMIT_GAP_PCT": ["2", "0", "", "2.5", "21"],
    "PREOPEN_MAX_OPEN_USD": ["0", "5000", "-1", "1000001"],
    "PREOPEN_POLL_SECONDS": ["5", "0.5", "61", "2.5"],
    "PREOPEN_BALANCE_CAP": ["on", "off"], "PREOPEN_KEEP_PLACED": ["on", "yes", "off", "x"], "PREOPEN_PREDICT_PROTOCOL": ["on", "off"],
    "PREOPEN_APP_TRADING_PER_MIN": ["0", "", "2000", "100"], "PREOPEN_APP_AUTO": ["on", "off"],
    "PREOPEN_OWN_MARKETS": ["", "all", "none", "xau,btc5", "doge"],
    "PREOPEN_BTC5_LEVELS": ["", "47x10,43x40", "43x40,47x10"],
    "PREOPEN_BTC5_PRICE_CENTS": ["0", "", "47", "43"], "PREOPEN_BTC5_SHARES": ["0", "30"], "PREOPEN_BTC5_DEEP_LEVELS": ["", "none", "43x40,40x80", "无"],
    "PREOPEN_ETH15_CANCEL_SECONDS": ["0", "30", "150"], "PREOPEN_ETH15_EXPIRY_SECONDS": ["0", "5", "25"], "PREOPEN_XAU15_AHEAD_MINUTES": ["0", "60", "1", "-5"],
    "PREOPEN_NVDA15_EXPIRY_SECONDS": ["0", "30"], "PREOPEN_BNB5_PRICE_CENTS": ["0", "46"],
}
GOOD = {k: v[0] for k, v in VALUES.items()}


def shown(s):
    lv = lambda levels: [[int(p * 100), int(n)] for p, n in levels]
    return {"poll_ms": round(s.poll * 1000), "cancel": s.cancel_seconds, "expiry": s.expiry_seconds, "entry": s.entry_seconds, "ahead": s.ahead_minutes, "deep": s.deep_ahead_minutes,
            "cap": s.max_open_usd, "levels": lv(s.levels), "gap": s.limit_gap_pct, "quiet": s.open_quiet_minutes, "markets": sorted(s.markets), "app": [s.app_trading, s.app_general],
            "auto": s.app_auto, "weekend": s.weekend, "only": sorted(s.weekend_only), "mode": s.weekend_mode, "pick": None if s.weekend_pick is None else sorted(s.weekend_pick),
            "balance": s.balance_cap, "keep": s.keep_placed, "v2": s.predict_protocol, "us": s.us_hours, "pre": s.us_pre_cancel_seconds, "picked": sorted(s.own_picked),
            "cards": {c.key: [*(lambda t: (t.cancel_seconds, t.expiry_seconds, t.entry_seconds, t.ahead_minutes, t.entry_cutoff))(s.timing(c.key)), lv(s.levels_for(c.key))]
                      for c in core.preopen_cards()}}


parses = []
for i in range(1500):
    env = {}
    for k in RNG.sample(sorted(VALUES), RNG.choice([1, 2, 3, 4, 6, 9])):
        env[k] = GOOD[k] if RNG.random() < .25 else RNG.choice(VALUES[k])
    try:
        parses.append({"env": env, "ok": shown(settings(env))})
    except ValueError as error:
        parses.append({"env": env, "error": str(error)})
default = shown(core.PreopenSettings.from_env({}, force=True))
for p in parses:  # 和默认值相同的字段不重复写，夹具小一些
    if "ok" in p:
        p["ok"] = {k: v for k, v in p["ok"].items() if v != default[k]}

write("rules.json", {"grids": grids, "windows": windows, "now": NOW, "envs": ENVS, "candidates": candidates, "titles": titles, "results": results,
                     "default": default, "parses": parses})
print({"场次清单": len(grids), "场次": len(windows), "资格": len(candidates), "标题": len(titles), "结果": len(results), "设置": len(parses)})
