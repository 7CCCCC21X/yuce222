#!/usr/bin/env python3
"""复盘三组模拟：只读账本文件，用原始数据从头重算一遍，和 Rust 记下的逐项核对，再按天列出成绩。

用法：python3 tools/lab/replay.py lab.sqlite3 [轮次]
只用标准库。口径照《BTC 5 分钟盘前做市方案》第 5、9、10、11 页，和 Rust 那边分开写，互相印证。
"""
import bisect, collections, datetime, decimal, fractions, json, sqlite3, sys, zlib

F, D = fractions.Fraction, decimal.Decimal
decimal.getcontext().prec = 60
ONE = 10**18
CENT = 10**16
SLACK = 1500            # 盘口和撮合时刻对不齐的余量（毫秒）
OTHER = {"up": "down", "down": "up"}


def usd(x):
    """精确的美元数 → 两位小数。"""
    return f"{float(x):+,.2f}"


def day(ms):
    return datetime.datetime.fromtimestamp(ms / 1000 + 8 * 3600, datetime.timezone.utc).strftime("%Y-%m-%d")


# --- 信号 ---------------------------------------------------------------------------------------------------------------
class Averages:
    """币安 1 秒收盘价的两条指数均线，半衰期 15 秒、450 秒，每秒权重 1 − 2^(−1/h)。"""

    def __init__(self, rows):
        self.at, self.d = [], []
        fast = slow = last = None
        a, b = 1 - 2 ** (-1 / 15), 1 - 2 ** (-1 / 450)
        for second, close in rows:
            p = close / 1e8
            if last is None or second != last + 1:
                fast = slow = p         # 中间断过：从头热
                self.at, self.d = [], []
            else:
                fast, slow = fast + a * (p - fast), slow + b * (p - slow)
            last = second
            self.at.append(second)
            self.d.append(10_000 * (fast / slow - 1))

    def read(self, second):
        i = bisect.bisect_right(self.at, second) - 1
        return self.d[i] if i >= 0 and self.at[i] == second and i >= 4_500 else None


def last_bid(trades, side, now, seconds, own):
    """最近一次“买 side”的成交价（wei）：当时已经收到、撮合在最近 seconds 秒内、不是自己的。"""
    best = None
    for t in trades:
        if t["seen"] <= now and now - seconds * 1000 < t["at"] <= now:
            for s, price, _, who in t["legs"]:
                if s == side and who not in own and int(who, 16):   # 全零 = 从吃单方倒推的汇总行，不算
                    key = (t["at"], -int(price))
                    if best is None or key > best[0]:
                        best = (key, int(price))
    return best and best[1]


# --- 成交回放 -----------------------------------------------------------------------------------------------------------
def taker_of(t):
    """这条成交是哪一张吃单：编号里依次是 交易哈希:结算编号:吃单哈希:挂单哈希。没有吃单哈希就看交易哈希。"""
    part = t["id"].split(":")
    return part[2] or part[0]


def replay(orders, scene, start, trades, path, facing):
    """同一边、同一价的几张模拟单（按挂上的先后）各会成交多少。返回每张的 [(时刻, 份数 wei, 是不是对面撞上来的)]。"""
    price, side, end = orders[0]["price"] * CENT, orders[0]["side"], start - 10_000
    # 一张吃单只在刚到的时候吃一次：拆成几笔上链的也算一次扫单
    sweeps, index = [], {}
    for t in trades:
        level = sum(int(n) for s, p, n, _ in t["legs"] if s == side and int(p) == price)
        deeper = sum(int(n) for s, p, n, _ in t["legs"] if s == side and int(p) < price)
        if level + deeper:
            who = taker_of(t)
            if who in index:
                sweeps[index[who]][1] += level
                sweeps[index[who]][2] += deeper
            else:
                index[who] = len(sweeps)
                sweeps.append([t["at"], level, deeper])
    eaten = lambda a, b: sum(x[1] for x in sweeps if a < x[0] <= b)  # (a, b] 之间这一档被吃掉多少
    queue = []
    for o in orders:
        cut = o["gone"] if scene == "strict" else o["pulled"]
        queue.append({"live": o["live"], "off": min(cut, end) if cut else end, "ahead": int(o["ahead"]), "left": int(o["shares"]),
                      "held": 0, "before": (o["live"], int(o["ahead"])), "fills": []})
    # 同一刻先算成交，再看对面撞上来的，最后看我们这一档的量
    events = [(at, 0, level, deeper) for at, level, deeper in sweeps] + [(at, 1, int(n), 0) for at, n, _ in facing]
    if scene == "loose":
        events += [(at, 2, int(n), 0) for at, n in path]
    for o in orders:                        # 挂上前一刻才停在那里、挂上以后才收到的：从挂上那一刻起就撞上了
        there = [int(n) for at, n, _ in facing if at <= o["live"]]
        if there and there[-1]:
            events.append((o["live"] + 1, 1, there[-1], 0))
    now, met, faced = 0, 0, -10**18         # 对面现在挂着多少、其中已经和我们成交掉的、最近一次还挂着的时刻
    for at, kind, x, deeper in sorted(events, key=lambda e: (e[0], e[1])):
        here = [q for q in queue if q["live"] < at <= q["off"]]
        if kind == 0:
            # 对面停在这个价时，我们这一档不可能还有别人：这时扫到的，是它停下来之前先吃掉的，算在原来排着的人头上
            early = x and (now or at <= faced + SLACK)
            whole = x + deeper              # 这一笔还没分掉的量
            for i, q in enumerate(here):
                line = "held" if early and not q["ahead"] else "ahead"   # 前面还有人的是那之后才挂的，照常算
                # 扫穿了这一档：排在前面的不会比这一档被吃掉的还多
                others = min(q[line], x) if deeper else q[line]
                got = 0 if any(p["left"] for p in here[:i]) else min(q["left"], max(0, whole - others))
                q[line] = max(0, others - whole)
                if got:
                    q["left"] -= got
                    whole -= got
                    q["fills"].append((at, got, False))
        elif kind == 1:
            faced = at if now or x else faced
            now, met = x, min(met, x)
            for q in here if x else []:
                if q["ahead"]:              # 对面能停在这个价：我们这一档上没有别人了
                    q["held"], q["ahead"] = q["ahead"], 0
                got = min(q["left"], x - met)
                if got:
                    q["left"] -= got
                    met += got
                    q["fills"].append((at, got, True))
        else:
            for q in here:
                gone = max(0, q["before"][1] - x - eaten(q["before"][0] - SLACK, at + SLACK))
                q["ahead"] = min(max(0, q["ahead"] - gone), x + eaten(at, at + SLACK))
                q["before"] = (at, x)
    return [q["fills"] for q in queue]


def pnl(orders, result):
    """结算毛利 = 胜方派彩 − 两侧总成本；平局每份 0.5。返回精确分数。"""
    total = F(0)
    for o in orders:
        n = sum(F(int(f["shares"]), ONE) for f in o["fills"])
        pays = F(1, 2) if result == "split" else F(int(o["side"] == result))
        total += n * (pays - F(o["price"], 100))
    return total


# --- 主体 ---------------------------------------------------------------------------------------------------------------
def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    db = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
    run = int(sys.argv[2]) if len(sys.argv) > 2 else db.execute("SELECT MAX(id) FROM runs").fetchone()[0]
    started, ended, node, rules = db.execute("SELECT started, ended, node, rules FROM runs WHERE id=?", [run]).fetchone()
    rules = json.loads(rules)
    print(f"第 {run} 轮 {node}　{day(started)} 起　规则 {json.dumps(rules, ensure_ascii=False)}")
    starts = [at for at, in db.execute("SELECT at FROM links WHERE kind='start' ORDER BY at")]     # 程序每次开始的时刻
    avg = Averages(db.execute("SELECT second, close FROM prices ORDER BY second"))
    bad, seen = [], collections.Counter()
    wrong = lambda start, what: bad.append(f"{start}：{what}")
    for start, result, marks, tape in db.execute("SELECT start, result, marks, tape FROM rounds WHERE run=? ORDER BY start", [run]).fetchall():
        marks = json.loads(marks)
        stakes = {(g, s): (json.loads(o), n, p) for g, s, o, n, p in db.execute("SELECT grp, scene, orders, note, pnl FROM stakes WHERE run=? AND start=?", [run, start])}
        seen["场次"] += 1
        if tape is None:
            continue
        tape = json.loads(zlib.decompress(tape))
        trades = tape["trades"]
        paths = {(s, p): rows for s, p, rows in tape["levels"]}
        facing = {(s, p): rows for s, p, rows in tape["facing"]}
        own = set(tape["own"])
        picks = {"B": {}, "C": {}}
        for m in marks:
            if "missed" in m:
                seen["错过的时点"] += 1
                continue
            now, sig = m["at"], m["signal"]
            if sig:
                d = avg.read(sig["second"])
                seen["偏离"] += 1
                if d is None or abs(d - sig["d"]) > 0.02:
                    wrong(start, f"{m['point']} 秒的偏离：记的 {sig['d']}，重算 {d}")
                if now - (sig["second"] + 1) * 1000 > 5_000:
                    wrong(start, "用了断流的秒线")
            for s in OTHER:
                q, said = last_bid(trades, s, now, rules["q_s"], own), m["q"][s]
                seen["参考价"] += 1
                if (q is None) != (said is None) or q and D(q) / CENT != D(said["cents"]):
                    wrong(start, f"{m['point']} 秒的参考价 {s}：记的 {said}，重算 {q}")
            if sig and sig["d"]:
                side = "up" if sig["d"] < 0 else "down"
                q = last_bid(trades, OTHER[side], now, rules["q_s"], own)
                p = q and D(rules["pair"]) - D(q) / CENT
                picks["B"][m["point"]] = (side, int(p)) if q and p in rules["b"] else None
                low, high = rules["c_bp"]
                picks["C"][m["point"]] = (OTHER[side], rules["c"]) if low <= abs(sig["d"]) <= high else None
        for (g, scene), (orders, note, said) in stakes.items():
            sides = collections.Counter()
            groups = collections.defaultdict(list)
            for o in orders:
                groups[o["side"], o["price"]].append(o)
            again = {}
            for where, list_ in groups.items():
                for o, fills in zip(list_, replay(list_, scene, start, trades, paths.get(where, []), facing.get(where, []))):
                    again[id(o)] = fills
            for o in orders:
                seen["挂单"] += 1
                fills = again[id(o)]
                if fills != [(f["at"], int(f["shares"]), f.get("quote", False)) for f in o["fills"]]:
                    wrong(start, f"{g}/{scene} {o['side']} {o['price']}¢ 的成交：记的 {o['fills']}，重算 {fills}")
                seen["成交"] += len(fills)
                seen["其中撞上来的"] += sum(f[2] for f in fills)
                sides[o["side"]] += int(o["shares"])
                left = start - o["sent"]
                late = o["pulled"] and start - o["pulled"]
                due = start - (20_000 if g == "A" else 60_000)
                # 该撤的时候程序没在跑，一起来就补撤的，不算晚
                back = any(due < at <= o["pulled"] < at + 6_000 for at in starts)
                if left < 180_000 - (1_000 if o["lead"] else 0) or g != "A" and left > 301_000:
                    wrong(start, f"{g}/{scene} 在开场前 {left} 毫秒发了新单")
                if late and back:
                    seen["重启后补撤"] += 1
                elif late and not (-1 < o["pulled"] - due < 3_000):
                    wrong(start, f"{g}/{scene} 开场前 {late} 毫秒才撤")
                if not late and sum(f[1] for f in fills) < int(o["shares"]):
                    seen["没撤的单"] += 1
            if any(n > rules["shares"] * ONE for n in sides.values()):
                wrong(start, f"{g}/{scene} 一侧超过 {rules['shares']} 份：{sides}")
            leads = [o for o in orders if o["lead"]]
            if g in ("A", "A2"):
                if any(o["price"] != rules["a"] for o in orders) or len(leads) != len(orders) or len(orders) > 2 or len(sides) != len(orders):
                    wrong(start, f"{g}/{scene} 的单不对：{orders}")
            if g in ("B", "C") and leads:
                # 只用第一次满足条件的信号；会吃单、超上限的当次不挂，所以只要求“挂的正好是当时的信号”
                o = leads[0]
                point = min((300, 240, 180), key=lambda p: abs(start - o["sent"] - p * 1000))
                if len(leads) > 1 or picks[g].get(point) != (o["side"], o["price"]):
                    wrong(start, f"{g}/{scene} 首单 {o['side']} {o['price']}¢，当时的信号是 {picks[g].get(point)}")
                if g == "C" and len(orders) != 1:
                    wrong(start, "C 组不该有第二张")
                placed = 0
                for p in (x for x in orders if not x["lead"]):
                    seen["配对腿"] += 1
                    known = sum(int(f["shares"]) for f in o["fills"] if f["seen"] <= p["sent"])
                    placed += int(p["shares"])
                    if p["side"] != OTHER[o["side"]] or p["price"] != rules["pair"] - o["price"] or placed > known or int(p["shares"]) * p["price"] < 100 * ONE:
                        wrong(start, f"B/{scene} 的配对腿不对：{p}，当时知道主侧成交了 {known}")
            if result:
                mine = pnl(orders, result)
                if mine != F(said):
                    wrong(start, f"{g}/{scene} 的毛利：记的 {said}，重算 {mine}")
    print("重算了：" + "，".join(f"{k} {v}" for k, v in seen.items()))
    if bad:
        print(f"\n❌ {len(bad)} 处对不上：")
        print("\n".join(bad[:40]))
        sys.exit(1)
    print("✅ 和 Rust 记的全部一致\n")
    report(db, run)


def report(db, run):
    names = {"A": "A 双边48¢", "A2": "A 同时点对照", "B": "B 逆势+配对", "C": "C 顺势47¢"}
    print("各组独立，不能加在一起。保守：只有真扫过这一档的成交才往前排；宽松：前面撤单也让出位置。对面报价撞上来的两种都算。")
    for g, name in names.items():
        for scene, word in (("strict", "保守"), ("loose", "宽松")):
            total, top, fall, cost, days, both, whole = F(0), F(0), F(0), F(0), collections.OrderedDict(), F(0), F(0)
            worst, late = None, F(0)
            for start, result, orders in db.execute("SELECT start, result, orders FROM stakes WHERE run=? AND grp=? AND scene=? AND result IS NOT NULL ORDER BY start", [run, g, scene]):
                orders = json.loads(orders)
                if not orders:
                    continue
                got = {"up": F(0), "down": F(0)}
                for o in orders:
                    for f in o["fills"]:
                        n = F(int(f["shares"]), ONE)
                        got[o["side"]] += n
                        cost += n * F(o["price"], 100)
                        late += n if o["pulled"] and f["at"] > o["pulled"] else 0
                made = pnl(orders, result)
                total += made
                top, fall = max(top, total), max(fall, max(top, total) - total)
                days[day(start)] = days.get(day(start), F(0)) + made
                both += 2 * min(got.values())
                whole += sum(got.values())
                if sum(got.values()):
                    worst = made if worst is None else min(worst, made)
            best = max(days.values(), default=F(0))
            share = float(both / whole * 100) if whole else 0.0
            print(f"{name} {word}：毛利 {usd(total)}　去掉最好一天 {usd(total - best)}　最差单场 {usd(worst or 0)}　最大回撤 {usd(fall)}　买入 {usd(cost)}　可配对 {share:.1f}%　撤单后成交 {float(late):g} 份")
            print("    " + "　".join(f"{d[5:]} {usd(x)}" for d, x in days.items()))


if __name__ == "__main__":
    main()
