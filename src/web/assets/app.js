// 控制台前端：不依赖任何外部库；所有文字都用 textContent 写入，接口返回的内容不会被当成网页代码。
"use strict";

// --- 小工具 ---------------------------------------------------------------------------------------------------------------
const $ = (s, r = document) => r.querySelector(s);
const SVG = "http://www.w3.org/2000/svg";

function put(node, props, kids) {
  for (const [k, v] of Object.entries(props || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
    else if (k === "css") for (const [a, b] of Object.entries(v)) node.style[a] = b;
    else if (k in node && node.namespaceURI !== SVG && k !== "list" && k !== "for") node[k] = v;
    else node.setAttribute(k, v === true ? "" : v);
  }
  for (const c of kids.flat(Infinity)) if (c !== null && c !== undefined && c !== false) node.append(c.nodeType ? c : String(c));
  return node;
}
const h = (tag, props, ...kids) => put(document.createElement(tag), props, kids);
const s = (tag, props, ...kids) => put(document.createElementNS(SVG, tag), props, kids);
const cls = (...a) => a.filter(Boolean).join(" ");
const n = x => Number(String(x ?? 0).replaceAll(",", ""));
const usd = x => { const v = n(x); return (v < 0 ? "-$" : "$") + Math.abs(v).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 }); };
const signed = x => { const v = n(x); return (v > 0.004 ? "+" : "") + usd(Math.abs(v) < 0.005 ? 0 : v); };
const tone = x => { const v = n(x); return v > 0.004 ? "up" : v < -0.004 ? "down" : "muted"; };
const count = x => Number(x || 0).toLocaleString("en-US");
const ms = x => x === null || x === undefined ? "—" : x < 10 ? x.toFixed(2) + " 毫秒" : x < 1000 ? Math.round(x) + " 毫秒" : (x / 1000).toFixed(1) + " 秒";
const fmt = (o) => new Intl.DateTimeFormat("zh-CN", { timeZone: "Asia/Shanghai", hour12: false, ...o });
const F = { full: fmt({ month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit" }), hm: fmt({ month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit" }), clock: fmt({ hour: "2-digit", minute: "2-digit", second: "2-digit" }), day: fmt({ year: "numeric", month: "2-digit", day: "2-digit" }) };
const at = (t, f = F.hm) => t ? f.format(new Date(t)).replaceAll("/", "-") : "—";
const dayOf = t => F.day.format(new Date(t)).replaceAll("/", "-");
const span = sec => { sec = Math.max(0, Math.round(sec)); if (sec < 90) return sec + " 秒"; const m = Math.round(sec / 60); return m < 90 ? m + " 分钟" : (m / 60).toFixed(m < 600 ? 1 : 0) + " 小时"; };
const table = (heads, rows, empty = "还没有") => rows.length
  ? h("div", { className: "wrap" }, h("table", {}, h("thead", {}, h("tr", {}, heads.map(x => h("th", { className: x.startsWith(">") ? "r" : "" }, x.replace(/^>/, ""))))), h("tbody", {}, rows)))
  : h("div", { className: "empty" }, empty);
const td = (...kids) => h("td", {}, kids);
const tdr = (...kids) => h("td", { className: "r" }, kids);
const card = (title, ...kids) => h("section", { className: "card" }, title && h("h2", {}, title), kids);
const tile = (k, v, sub, extra) => h("div", { className: "card tile" }, h("div", { className: "k" }, k), h("div", { className: cls("v num", extra) }, v), sub && h("div", { className: "s" }, sub));
const money = x => h("span", { className: cls("num nowrap", tone(x)) }, signed(x));
const head = (title, ...more) => h("div", { className: "head" }, h("h1", {}, title), more);

function toast(text, kind = "", keep = 6000) {
  const t = h("div", { className: cls("toast", kind) }, text);
  $("#toasts").append(t);
  setTimeout(() => t.remove(), keep);
}

// --- 接口 -----------------------------------------------------------------------------------------------------------------
const S = { me: null, ov: null, page: "", drafts: {}, timer: 0, last: "", stream: null, down: false };

async function api(path, body) {
  const o = body === undefined ? {} : { method: "POST", headers: { "content-type": "application/json", "x-csrf": S.me?.csrf || "" }, body: JSON.stringify(body) };
  let r;
  try { r = await fetch(path, { ...o, credentials: "same-origin" }); } catch { throw new Error("连不上机器人"); }
  const v = await r.json().catch(() => ({}));
  if (r.status === 401 && path !== "/api/login") { S.me = null; S.stream?.close(); login(); throw new Error("登录已过期"); }
  if (!r.ok) throw new Error(v.error || "请求失败（" + r.status + "）");
  return v;
}

/** 做一件事：按钮先变灰，结果用提示说出来。 */
async function run(btn, job) {
  if (btn) btn.disabled = true;
  try { return await job(); } catch (e) { toast(e.message, "bad", 9000); } finally { if (btn) btn.disabled = false; }
}

// --- 弹窗 -----------------------------------------------------------------------------------------------------------------
function dialog(title, body, okText, danger) {
  return new Promise(done => {
    const before = document.activeElement;
    const end = v => { mask.remove(); document.removeEventListener("keydown", key); before?.focus?.(); done(v); };
    const key = e => { if (e.key === "Escape") end(false); };
    const no = h("button", { className: "btn", onclick: () => end(false) }, "取消");
    const ok = h("button", { className: cls("btn", danger ? "danger solid" : "main-btn"), onclick: () => end(true) }, okText);
    const mask = h("div", { className: "mask", onclick: e => { if (e.target === mask) end(false); } },
      h("div", { className: "box", role: "dialog", "aria-modal": "true", "aria-label": title }, h("h2", {}, title), body, h("div", { className: "acts" }, no, ok)));
    document.addEventListener("keydown", key);
    document.body.append(mask);
    (danger ? no : ok).focus();
  });
}

const ACTS = {
  pause: ["暂停预挂？", o => `马上撤掉全部挂单（现在 ${count(o?.orders.resting)} 张），之后不挂新的，直到点“恢复”。已成交的照常等结果结算；重启也保持暂停。`, "暂停并撤单", true],
  emergency: ["紧急停止？", o => `马上撤掉全部挂单（现在 ${count(o?.orders.resting)} 张）、停止新挂。恢复时要再确认一次。`, "紧急停止", true],
  resume: ["恢复预挂？", () => "按现在的设置重新开始挂单。撤掉的场次只要还没到新挂截止时间就会重新挂，排队位置从头排。", "恢复", false],
  cancel: ["撤掉全部挂单？", o => `撤掉本机器人现在的 ${count(o?.orders.resting)} 张挂单。没有暂停的话，还没到截止时间的场次随后会重新挂；想停下来请用“暂停”。`, "全部撤掉", true],
  redeem: ["现在领取？", () => "把已结算、赢了的持仓在链上换回 USDT，会花一点 BNB 作 gas。", "领取", false],
};
async function doAct(name, btn, extra = {}, words) {
  const [title, text, ok, danger] = ACTS[name];
  if (!await dialog(words?.title || title, h("p", { className: "muted lines" }, words?.text || text(S.ov)), ok, danger)) return;
  await run(btn, async () => { const r = await api("/api/act/" + name, { confirm: true, ...extra }); toast(r.text, r.text.includes("⚠") ? "bad" : "good", 10000); refresh(true); });
}

// --- 图 -------------------------------------------------------------------------------------------------------------------
/** 图的宽度跟着页面走，字号不会被放大。 */
const wide = () => Math.max(300, ($(".main")?.clientWidth || 760) - ($(".main")?.clientWidth < 860 ? 50 : 74));
function nice(max) { if (max <= 0) return 1; const p = 10 ** Math.floor(Math.log10(max)); for (const k of [1, 2, 2.5, 5, 10]) if (k * p >= max) return k * p; return 10 * p; }
/** 刻度太挤时只留下隔得开的：先留 0 和两头。 */
const ticks = (vs, y) => vs.reduce((keep, v) => keep.every(k => Math.abs(y(k) - y(v)) >= 16) ? [...keep, v] : keep, []);
const axis = v => (v < 0 ? "-$" : "$") + (Math.abs(v) >= 10000 ? Math.abs(v / 1000).toLocaleString("en-US") + "K" : Math.abs(v).toLocaleString("en-US"));

function hover(box, tip, x, y, value, label) {
  tip.replaceChildren(h("b", { className: "num" }, value), label);
  tip.hidden = false;
  const w = box.clientWidth, half = Math.min(tip.offsetWidth / 2 + 4, w / 2);
  tip.style.left = Math.min(Math.max(x * w, half), w - half) + "px";
  tip.style.top = (y * box.clientHeight - 8) + "px";
}

/** 盈亏柱：0 线以上绿、以下红，数值带正负号；悬停或用键盘移到柱子上看明细。 */
function columns(rows, label) {
  if (!rows.some(r => Math.abs(r.v) > .004)) return h("div", { className: "empty" }, "还没有结算的盈亏");
  const W = wide(), H = 210, L = 54, B = 24, T = 14, top = Math.max(0, ...rows.map(r => r.v)), low = Math.min(0, ...rows.map(r => r.v));
  const up = top > 0 ? nice(top) : 0, dn = low < 0 ? nice(-low) : 0, all = up + dn || 1, y = v => T + (up - v) / all * (H - T - B);
  const slot = (W - L) / rows.length, bw = Math.min(24, Math.max(3, slot - 2)), box = h("div", { className: "chart" }), tip = h("div", { className: "tip", hidden: true });
  const every = Math.ceil(rows.length / Math.max(4, Math.floor(W / 78)));
  const svg = s("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": label });
  for (const v of ticks([0, up, -dn, up / 2, -dn / 2], y)) svg.append(s("line", { class: v === 0 ? "ax" : "gr", x1: L, x2: W, y1: y(v), y2: y(v) }), s("text", { x: L - 7, y: y(v) + 4, "text-anchor": "end" }, axis(v)));
  rows.forEach((r, i) => {
    const x = L + slot * i + (slot - bw) / 2, a = y(Math.max(r.v, 0)), z = y(Math.min(r.v, 0)), hgt = Math.max(z - a, r.v ? 1.5 : 0), k = Math.min(4, hgt, bw / 2);
    const d = r.v >= 0 ? `M${x},${z}V${a + k}Q${x},${a} ${x + k},${a}H${x + bw - k}Q${x + bw},${a} ${x + bw},${a + k}V${z}Z` : `M${x},${a}V${a + hgt - k}Q${x},${a + hgt} ${x + k},${a + hgt}H${x + bw - k}Q${x + bw},${a + hgt} ${x + bw},${a + hgt - k}V${a}Z`;
    const show = () => hover(box, tip, (x + bw / 2) / W, a / H, signed(r.v), r.tip || r.name), hide = () => { tip.hidden = true; };
    svg.append(s("g", { tabindex: 0, role: "img", "aria-label": `${r.name} ${signed(r.v)}`, onpointerenter: show, onpointerleave: hide, onfocus: show, onblur: hide },
      s("path", { class: cls("bar", r.v >= 0 ? "pos" : "neg"), d }), s("rect", { class: "hit", x: L + slot * i, y: T, width: slot, height: H - T - B })));
    if (i % every === 0) svg.append(s("text", { x: x + bw / 2, y: H - 6, "text-anchor": "middle" }, r.short || r.name));
  });
  box.append(svg, tip);
  return box;
}

/** 累计盈亏线：竖线跟着指针走，读最近的一天。 */
function line(rows, label) {
  if (rows.length < 2) return h("div", { className: "empty" }, "至少要有两天的数据");
  const W = wide(), H = 190, L = 54, R = 72, B = 24, T = 14, vs = rows.map(r => r.v), up = Math.max(0, ...vs) > 0 ? nice(Math.max(...vs)) : 0, dn = Math.min(0, ...vs) < 0 ? nice(-Math.min(...vs)) : 0, all = up + dn || 1;
  const x = i => L + i / (rows.length - 1) * (W - L - R), y = v => T + (up - v) / all * (H - T - B), box = h("div", { className: "chart", tabindex: 0 }), tip = h("div", { className: "tip", hidden: true });
  const svg = s("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": label }), cross = s("line", { class: "cross", y1: T, y2: H - B, visibility: "hidden" }), pt = s("circle", { class: "pt", r: 4.5 });
  for (const v of ticks([0, up, -dn], y)) svg.append(s("line", { class: v === 0 ? "ax" : "gr", x1: L, x2: W - R, y1: y(v), y2: y(v) }), s("text", { x: L - 7, y: y(v) + 4, "text-anchor": "end" }, axis(v)));
  svg.append(s("path", { class: "ln", d: rows.map((r, i) => (i ? "L" : "M") + x(i).toFixed(1) + "," + y(r.v).toFixed(1)).join("") }), cross, pt);
  const end = rows.length - 1, every = Math.ceil(rows.length / Math.max(3, Math.floor(W / 90)));
  rows.forEach((r, i) => { if (i % every === 0) svg.append(s("text", { x: x(i), y: H - 6, "text-anchor": "middle" }, r.short || r.name)); });
  svg.append(s("text", { class: "val", x: x(end) + 9, y: y(vs[end]) + 4 }, signed(vs[end])));
  let on = end;
  const mark = (i, show) => { on = i; pt.setAttribute("cx", x(i)); pt.setAttribute("cy", y(vs[i])); cross.setAttribute("x1", x(i)); cross.setAttribute("x2", x(i)); cross.setAttribute("visibility", show ? "visible" : "hidden"); if (show) hover(box, tip, x(i) / W, y(vs[i]) / H, signed(vs[i]), rows[i].name + " 累计"); else tip.hidden = true; };
  svg.addEventListener("pointermove", e => { const r = svg.getBoundingClientRect(), i = Math.round(((e.clientX - r.left) / r.width * W - L) / (W - L - R) * end); mark(Math.min(end, Math.max(0, i)), true); });
  svg.addEventListener("pointerleave", () => mark(end, false));
  box.addEventListener("keydown", e => { if (e.key === "ArrowLeft" || e.key === "ArrowRight") { mark(Math.min(end, Math.max(0, on + (e.key === "ArrowLeft" ? -1 : 1))), true); e.preventDefault(); } });
  box.addEventListener("blur", () => mark(end, false));
  mark(end, false);
  box.append(svg, tip);
  return box;
}

/** 几条累计线：上面有图例，竖线跟着指针走，一次读出同一天每条线的值。 */
function lines(names, series, label) {
  if (names.length < 2) return h("div", { className: "empty" }, "至少要有两天的数据");
  const W = wide(), H = 230, L = 54, R = 20, B = 24, T = 12, all = series.flatMap(x => x.values), top = Math.max(0, ...all), low = Math.min(0, ...all);
  const up = top > 0 ? nice(top) : 0, dn = low < 0 ? nice(-low) : 0, whole = up + dn || 1, end = names.length - 1;
  const x = i => L + i / end * (W - L - R), y = v => T + (up - v) / whole * (H - T - B), box = h("div", { className: "chart", tabindex: 0 }), tip = h("div", { className: "tip", hidden: true });
  const svg = s("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": label }), cross = s("line", { class: "cross", y1: T, y2: H - B, visibility: "hidden" });
  for (const v of ticks([0, up, -dn, up / 2, -dn / 2], y)) svg.append(s("line", { class: v === 0 ? "ax" : "gr", x1: L, x2: W - R, y1: y(v), y2: y(v) }), s("text", { x: L - 7, y: y(v) + 4, "text-anchor": "end" }, axis(v)));
  const every = Math.ceil(names.length / Math.max(3, Math.floor(W / 90)));
  names.forEach((t, i) => { if (i % every === 0) svg.append(s("text", { x: x(i), y: H - 6, "text-anchor": "middle" }, t.slice(5))); });
  svg.append(cross);
  const dots = series.map(r => { svg.append(s("path", { class: "ln s" + r.slot, d: r.values.map((v, i) => (i ? "L" : "M") + x(i).toFixed(1) + "," + y(v).toFixed(1)).join("") })); const c = s("circle", { class: "pt s" + r.slot, r: 4 }); svg.append(c); return c; });
  let on = end;
  const mark = (i, show) => {
    on = i;
    dots.forEach((c, k) => { c.setAttribute("cx", x(i)); c.setAttribute("cy", y(series[k].values[i])); });
    cross.setAttribute("x1", x(i)); cross.setAttribute("x2", x(i)); cross.setAttribute("visibility", show ? "visible" : "hidden");
    if (!show) { tip.hidden = true; return; }
    tip.replaceChildren(h("div", { className: "small dim" }, names[i] + " 累计"), ...series.map(r => h("div", { className: "row spread" }, h("span", {}, h("i", { className: "key s" + r.slot }), r.name), h("span", { className: "num" }, signed(r.values[i])))));
    tip.hidden = false;
    const w = box.clientWidth, half = Math.min(tip.offsetWidth / 2 + 4, w / 2);
    tip.style.left = Math.min(Math.max(x(i) / W * w, half), w - half) + "px";
    tip.style.top = T + "px";
  };
  svg.addEventListener("pointermove", e => { const r = svg.getBoundingClientRect(), i = Math.round(((e.clientX - r.left) / r.width * W - L) / (W - L - R) * end); mark(Math.min(end, Math.max(0, i)), true); });
  svg.addEventListener("pointerleave", () => mark(end, false));
  box.addEventListener("keydown", e => { if (e.key === "ArrowLeft" || e.key === "ArrowRight") { mark(Math.min(end, Math.max(0, on + (e.key === "ArrowLeft" ? -1 : 1))), true); e.preventDefault(); } });
  box.addEventListener("blur", () => mark(end, false));
  mark(end, false);
  box.append(svg, tip);
  return h("div", {}, h("div", { className: "legend" }, series.map(r => h("span", {}, h("i", { className: "key s" + r.slot }), r.name))), box);
}

const meter = (part, level) => { const i = h("i"); i.style.width = Math.min(100, Math.max(0, part * 100)) + "%"; return h("div", { className: cls("meter", level || (part >= .95 ? "bad" : part >= .75 ? "warn" : "")) }, i); };
function pnlBars(rows) {
  if (!rows.length) return h("div", { className: "empty" }, "今天还没有已结算的成交");
  const top = Math.max(...rows.map(r => Math.abs(n(r.pnl))), .01);
  return h("div", {}, [...rows].sort((a, b) => n(b.pnl) - n(a.pnl)).map(r => { const v = n(r.pnl), i = h("i", { className: v >= 0 ? "pos" : "neg" }); i.style.width = Math.abs(v) / top * 50 + "%"; return h("div", { className: "barline" }, h("span", { className: "muted" }, r.name), h("div", { className: "track" }, i), h("span", { className: "r num" }, signed(v))); }));
}

// --- 页面 -----------------------------------------------------------------------------------------------------------------
const STATE = { prepared: "", placing: "", open: "", unknown: "warn", rejected: "bad", not_sent: "warn", not_found: "", removed: "", final: "" };
const leg = (l, shares) => {
  if (!l) return "—";
  const got = n(l.filled), full = got > 0 && got >= n(shares);
  return h("span", { title: l.error || l.refused || l.hash }, h("span", { className: cls("tag", full ? "live" : STATE[l.key]) }, full ? "全部成交" : l.key === "final" && got > 0 ? "部分成交" : l.state), got > 0 && h("span", { className: "num nowrap" }, ` ${l.filled} 份`));
};
const seen = (name, x, hint) => tile(name, x ? ms(x.ms) : "—", x ? `${at(x.at, F.clock)} ${x.name}（${x.note}）` : hint);

const PAGES = {
  overview: {
    title: "运行总览", group: "看", live: true,
    render(o) {
      const a = o.account, d = o.day, sys = o.system;
      const buckets = o.limits.map(b => h("div", {}, h("div", { className: "row spread" }, h("span", {}, b.name), h("span", { className: "small muted num" }, b.limit ? `这一分钟剩 ${b.left ?? "?"} / ${b.limit}` : `最近一分钟 ${b.last_minute} 次，节拍 ${Math.round(b.pace) || "不限"}`)),
        meter(b.limit ? 1 - (b.left ?? b.limit) / b.limit : b.pace ? b.last_minute / b.pace : 0), b.cooling_s > 0 && h("div", { className: "small warned" }, `冷却中，${Math.ceil(b.cooling_s)} 秒后恢复`)));
      return [
        head("运行总览", h("span", { className: "muted small" }, `北京时间 ${at(o.now, F.full)}　已运行 ${span((o.now - o.started) / 1000)}`)),
        h("div", { className: "stack" },
          o.mode.level === "stop" && !o.mode.paused && h("div", { className: "note bad row spread" }, "现在不挂单：" + o.mode.why, h("a", { href: "#risk" }, "看原因")),
          a.strangers > 0 && o.mode.why.includes("旧机器人") && h("div", { className: "note warn row spread" }, o.mode.why, h("a", { href: "#risk" }, "去处理")),
          h("div", { className: "grid tiles" },
            tile(a.dry ? "模拟余额" : "账户余额", usd(a.balance), a.dry ? "模拟运行，不碰真实账户" : a.age_s === null ? (a.failed || "还没读到") : `可用 ${usd(a.usable)}，${a.age_s} 秒前读到${a.bnb !== null ? `，BNB ${a.bnb.toFixed(4)}` : ""}`),
            tile("当前挂单", count(o.orders.open) + " 张", `${usd(o.orders.usd)}${n(o.orders.limit) ? "，上限 " + usd(o.orders.limit) : ""}`),
            tile("今日成交", usd(d.usd), d.shares + " 份"),
            tile("今日已结算盈亏", signed(d.pnl), `另有返佣预估 ${usd(d.rebate)}`, tone(d.pnl)),
            tile("已发布、还没挂", count(o.unplaced.count) + " 场", o.queue.ready + o.queue.parked ? `排队 ${o.queue.ready}，等条件 ${o.queue.parked}` : "队列是空的")),
          h("div", { className: "grid tiles" },
            seen("最近一次发现新场次", o.latest.found, "还没赶上新发布"), seen("最近一次双边挂上", o.latest.placed, "还没挂过"), seen("最近一次撤单", o.latest.cancelled, "还没撤过"),
            tile("下一次到点撤单", o.orders.next_cancel ? at(o.orders.next_cancel, F.clock) : "—", o.orders.next_cancel ? `还有 ${span((o.orders.next_cancel - o.now) / 1000)}` : "没有挂单")),
          h("div", { className: "grid two" },
            card("今日各市场盈亏", pnlBars(d.cards)),
            card(["接口额度", h("a", { className: "small", href: "#limits" }, "详细")], buckets),
            card(["异常订单", h("span", { className: "small muted" }, o.abnormal.length ? o.abnormal.length + " 条" : "")], o.abnormal.length ? o.abnormal.map(x => h("div", { className: "row spread" }, h("span", {}, `${x.name} 第 ${x.level} 档`), h("span", { className: "small warned" }, x.why + "：" + x.states.join("、")))) : h("div", { className: "empty" }, "没有"))),
          card(["已发布但没挂的场次", o.unplaced.count > o.unplaced.rows.length && h("span", { className: "small muted" }, `只列前 ${o.unplaced.rows.length} 场`)],
            table(["场次", ">缺几档", "原因"], o.unplaced.rows.map(x => h("tr", {}, td(x.name), tdr(x.levels), td(x.why))), o.mode.level === "stop" ? "现在停着，不列" : "该挂的都挂上了")),
          h("div", { className: "grid two" },
            card("服务器", h("div", { className: "stack" }, ["本程序 CPU", `${sys.cpu.toFixed(1)}%`, "整机 CPU", `${sys.host_cpu.toFixed(0)}%（${sys.cores} 核，负载 ${sys.load.toFixed(2)}）`, "内存", `本程序 ${sys.memory_mb.toFixed(0)} MB，整机 ${sys.host_memory_used.toFixed(0)}%`, "网络", `收 ${sys.rx_kbps.toFixed(1)} KB/s，发 ${sys.tx_kbps.toFixed(1)} KB/s`, "磁盘剩余", `${sys.disk_free_gb.toFixed(1)} GB`].reduce((r, x, i, all) => i % 2 ? r : [...r, h("div", { className: "row spread" }, h("span", { className: "muted" }, x), h("span", { className: "num" }, all[i + 1]))], []))),
            card(["最近提醒", h("a", { className: "small", href: "#logs" }, "全部")], o.notes.length ? o.notes.map(x => h("div", { className: "set" }, h("div", { className: "small dim" }, at(x.at, F.full)), h("div", { className: "lines" }, x.text))) : h("div", { className: "empty" }, "没有")))),
      ];
    },
  },

  orders: {
    title: "当前挂单", group: "看", every: 3000,
    load: q => api(`/api/orders?view=${q.view || "active"}&card=${q.card || ""}&find=${encodeURIComponent(q.find || "")}&page=${q.page || 0}`),
    render(o, q) {
      const now = S.ov?.now || Date.now(), tabs = [["active", "挂着的"], ["closing", "撤单、核对中"], ["all", "全部记录"]];
      return [head("当前挂单", h("span", { className: "muted small" }, `${count(o.total)} 档，占用 ${usd(o.usd)}`)), filters(q, tabs, "view", "active"),
        card(null, table(["场次", ">档", ">价格 × 份数", "涨", "跌", "撤单时间", "状态", ""], o.rows.map(r => h("tr", {},
          td(r.name, h("div", { className: "small dim" }, r.window, r.v2 && " 新协议")), tdr(r.level), tdr(`${r.price}¢ × ${r.shares}`), td(leg(r.up, r.shares)), td(leg(r.down, r.shares)),
          td(at(r.cancel, F.full), r.active && h("div", { className: "small dim" }, `还有 ${span((r.cancel - now) / 1000)}`)),
          td(r.active ? "挂着" : r.accounted ? "已结清" : "核对中", r.reason && h("div", { className: "small dim" }, r.reason), r.stuck && h("div", { className: "small warned" }, "很久没结清")),
          td(r.active && S.me.admin && h("button", { className: "btn small", onclick: e => doAct("cancel", e.target, { slug: r.slug }, { title: "撤掉这一档？", text: `${r.name} 第 ${r.level} 档，两边各 ${r.price}¢ × ${r.shares}。没有暂停的话随后会按设置重新挂，排队位置从头排。` }) }, "撤"))))), pager(o, q))];
    },
  },

  fills: {
    title: "已成交订单", group: "看", every: 5000,
    load: q => api(`/api/orders?view=filled&card=${q.card || ""}&find=${encodeURIComponent(q.find || "")}&page=${q.page || 0}`),
    render(o, q) {
      return [head("已成交订单", h("span", { className: "muted small" }, `${count(o.total)} 档有成交`)), filters(q),
        card(null, table(["成交时刻", "场次", ">档", ">价格", ">涨成交", ">跌成交", "官方结果", ">盈亏", ">返佣预估"], o.rows.map(r => h("tr", {},
          td(h("span", { className: "nowrap" }, at(Math.max(r.up?.fill_ms || 0, r.down?.fill_ms || 0), F.full))), td(r.name), tdr(r.level), tdr(r.price + "¢"), tdr(r.up?.filled || 0), tdr(r.down?.filled || 0),
          td(r.result || (r.accounted ? "—" : "等结算")), tdr(r.accounted ? money(r.pnl) : "—"), tdr(usd(r.rebate))))), pager(o, q))];
    },
  },

  review: {
    title: "盈亏和复盘", group: "看", every: 60000,
    load(q) { const r = reach(q.range || "7"); return api(`/api/review?from=${q.range === "all" ? "" : r[0]}&to=${r[1]}&week=${q.week || ""}&cards=${q.card || ""}`); },
    render(r, q) {
      const t = r.total, days = [...r.days].reverse(), sum = { v: 0 };
      const cols = ["", ">档数", ">成交场", ">已结算", ">赢 / 输", ">盈亏", ">预期", ">偏离", ">返佣预估"], z = x => x === null ? "—" : x.toFixed(1) + "σ";
      const body = list => list.map(x => h("tr", {}, td(h("span", { className: "nowrap" }, x.name)), tdr(count(x.records)), tdr(x.filled_windows), tdr(x.settled), tdr(`${x.wins} / ${x.losses}`), tdr(money(x.pnl)), tdr(signed(x.ev)), tdr(z(x.z)), tdr(usd(x.rebate))));
      const cum = days.map(x => ({ name: x.name, short: x.name.slice(5), v: sum.v += x.pnl }));
      return [head("盈亏和历史复盘"),
        h("div", { className: "row", css: { marginBottom: "14px" } }, seg([["1", "今天"], ["2", "昨天"], ["7", "近 7 天"], ["30", "近 30 天"], ["all", "全部"]], q.range || "7", v => go({ ...q, range: v })), seg([["", "每天"], ["weekday", "工作日"], ["weekend", "周末"]], q.week || "", v => go({ ...q, week: v })), pickCard(q)),
        h("div", { className: "stack" },
          h("div", { className: "grid tiles" }, tile("盈亏", signed(t.pnl), `五五开的预期 ${signed(t.ev)}，偏离 ${z(t.z)}`, tone(t.pnl)), tile("成交金额", usd(t.volume), `${count(t.shares)} 份，${t.filled_windows} 场`),
            tile("赢 / 输", `${t.wins} / ${t.losses}`, t.pending ? `另有 ${t.pending} 档等结算` : "都已结算"), tile("只成交一边", `${t.one} 场`, t.one ? `成交那边赢 ${Math.round(t.one_won / t.one * 100)}%，盈亏 ${signed(t.one_pnl)}` : "没有"), tile("两边都成交", `${t.both} 场`, `对冲部分 ${signed(t.both_pnl)}`), tile("返佣预估", usd(t.rebate), "不计入盈亏")),
          r.notes.length > 0 && card("这些数字说明什么", r.notes.map(x => h("p", { className: "muted" }, "· " + x))),
          card("每天盈亏", columns(days.map(x => ({ name: x.name, short: x.name.slice(5), v: x.pnl, tip: `${x.name}，赢 ${x.wins} 输 ${x.losses}` })), "每天盈亏")),
          cum.length > 1 && card("累计盈亏", line(cum, "累计盈亏")),
          card("按市场", table(["市场", ...cols.slice(1)], body(r.cards))), card("按价格档位", table(["价格 × 份数", ...cols.slice(1)], body(r.levels))),
          card("按开场钟点（北京时间）", columns(r.hours.map(x => ({ name: x.name, short: x.key, v: x.pnl, tip: `${x.name} 开始，赢 ${x.wins} 输 ${x.losses}` })), "按开场钟点的盈亏"), table(["钟点", ...cols.slice(1)], body(r.hours))),
          card("每天明细", table(["日期", ...cols.slice(1)], body(r.days.slice(0, 60)))), card("周末和工作日", table(["", ...cols.slice(1)], body(r.week))),
          h("div", { className: "grid two" },
            card("多早成交的", table(["第一次看到成交", ">场", ">盈亏", ">只成交一边", ">赢"], r.leads.map(x => h("tr", {}, td(x.name), tdr(x.settled), tdr(money(x.pnl)), tdr(x.one), tdr(x.one_won))))),
            card("如果早一点撤单", h("p", { className: "small dim" }, "只算记下了成交时刻的已结算场次；时刻是机器人第一次看到的，比真实成交晚几秒。"), r.cuts.some(x => x.late) && h("p", { className: "small dim" }, `另有 ${Math.max(...r.cuts.map(x => x.late))} 档的成交是撤单之后才读到的，不知道时刻，既不算留下也不算避开。`), table(["撤单时间", ">还会成交", ">盈亏", ">避开的盈亏"], r.cuts.map(x => h("tr", {}, td(`开场前 ${x.seconds < 120 ? x.seconds + " 秒" : x.seconds / 60 + " 分钟"}`), tdr(x.kept), tdr(money(x.pnl)), tdr(signed(x.avoided)))))))),
      ];
    },
  },

  lab: {
    title: "三组模拟", group: "看", form: true, every: 5000,
    load: async q => {
      const more = q.tab === "rounds" ? api(`/api/lab/rounds?run=${q.run || 0}&grp=${q.grp || "B"}&scene=${q.scene || "strict"}&all=${q.all || ""}&page=${q.page || 0}`) : null;
      const [l, st, list] = await Promise.all([api(`/api/lab?run=${q.run || 0}`), api("/api/settings"), more]);
      return { ...l, st, list };
    },
    render(o, q) {
      const tab = q.tab || "score", past = o.past || {}, run = past.run, names = labNames(run?.rules || o.rules);
      const turn = (v, text, main) => S.me.admin && h("button", { className: cls("btn", main && "main-btn"), onclick: e => { S.drafts.LAB = v; commit(e.target).then(() => { if (S.drafts.LAB) { delete S.drafts.LAB; paint(); } }); } }, text);
      const pick = past.runs?.length > 1 && h("select", { className: "in", css: { width: "auto" }, "aria-label": "哪一轮", onchange: e => go({ ...q, run: e.target.value, page: 0 }) }, past.runs.map((r, i) => h("option", { value: i ? r.id : "", selected: r.id === run?.id }, `第 ${r.id} 轮 ${at(r.started)}${r.ended ? " 到 " + at(r.ended) : " 至今"}`)));
      return [head("三组模拟", h("span", { className: "tag dry" }, "只记账，不发真实订单"), o.running && h("span", { className: "muted small" }, `第 ${o.past?.runs?.[0]?.id ?? "?"} 轮在跑${o.node ? "，" + o.node : ""}`)),
        h("div", { className: "stack" },
          o.error && h("div", { className: "note bad" }, "参数填错了，没有跑：" + o.error),
          !o.on && !o.error && h("div", { className: "note stack" }, h("div", {}, "现在没有打开。打开后照《BTC 5 分钟盘前做市方案》第 9 页同时跑四本账：A 双边、A 的同时点对照、B 逆势加配对、C 顺势。只读公开行情和成交，算“假如当时挂了单会成交多少”，不发任何真实订单，也不影响预挂。"), turn("on", "开始模拟", true) && h("div", {}, turn("on", "开始模拟", true))),
          o.on && !o.running && !o.error && h("div", { className: "note warn" }, "没有跑起来：" + (o.why || "正在启动")),
          o.live?.trouble && h("div", { className: "note warn" }, "现在不新增模拟单：" + o.live.trouble), o.past_error && h("div", { className: "note bad" }, o.past_error),
          o.testnet && o.on && h("div", { className: "note" }, "接的是测试网：没有 BTC 5 分钟场，也没有盘口推送。"),
          o.crowded && o.on && h("div", { className: "note" }, `实盘也在挂 ${o.market}：自己的真实单会排在模拟单前面，模拟的成交会偏少，A 组尤其明显。`),
          h("div", { className: "row spread" }, seg([["score", "成绩"], ["rounds", "逐场"], ["now", "现在"], ["feeds", "行情和延迟"], ["rules", "规则和设置"]], tab, v => go({ run: q.run, tab: v === "score" ? "" : v })), h("div", { className: "row" }, pick, o.on && turn("off", "停止模拟"))),
          ...(tab === "rounds" ? labRounds(o, q, names) : tab === "now" ? labNow(o, names) : tab === "feeds" ? labFeeds(o) : tab === "rules" ? labRules(o) : labScore(o, q, names, past)))];
    },
  },

  markets: {
    title: "市场管理", group: "设", form: true, every: 5000, load: async () => { const [m, st] = await Promise.all([api("/api/markets"), api("/api/settings")]); return { ...m, st }; },
    render(o) {
      const set = byKey(o.st), on = new Set(split(value(set.PREOPEN_MARKETS), o.cards)), groups = [...new Set(o.cards.map(c => c.group))];
      const flip = (list, yes) => { list.forEach(c => yes ? on.add(c.short) : on.delete(c.short)); draft("PREOPEN_MARKETS", [...on].join(",") || "none"); };
      return [head("市场管理", h("span", { className: "muted small" }, `点亮 ${on.size} / ${o.total} 张卡`)),
        h("div", { className: "stack" },
          o.calendar && h("div", { className: "note warn lines" }, o.calendar), o.quote_error && h("div", { className: "note warn" }, "股票行情：" + o.quote_error),
          groups.map(g => { const list = o.cards.filter(c => c.group === g); return card([g, h("span", { className: "row" }, h("button", { className: "btn small", onclick: () => flip(list, true) }, "全开"), h("button", { className: "btn small", onclick: () => flip(list, false) }, "全关"))], h("div", { className: "grid markets" }, list.map(c => h("div", { className: cls("mk", !on.has(c.short) && "off") },
            h("div", { className: "n" }, c.name + (c.group === "加密货币" || c.minutes !== 15 ? "" : " 15分"), h("input", { type: "checkbox", className: "sw", checked: on.has(c.short), "aria-label": "挂 " + c.name, onchange: e => flip([c], e.target.checked) })),
            h("div", { className: "small muted" }, c.ladder.slice(0, 3).join("，") + (c.ladder.length > 3 ? ` 等 ${c.ladder.length} 档` : "")),
            h("div", { className: "small muted" }, c.orders ? `挂着 ${c.records} 档 ${c.orders} 张，最近 ${at(c.next)} 开场` : c.on ? "现在没有挂单" : "没开"),
            c.pnl && h("div", { className: "small" }, "今天 ", money(c.pnl)), c.missing > 0 && h("div", { className: "small warned" }, `${c.missing} 场已发布没挂`),
            c.hold && h("div", { className: "small warned" }, "暂停：" + c.hold), c.stopped && h("div", { className: "small down" }, `${at(c.stopped)} 触发止损，今天停挂`))))); }),
          card("挂哪些时段", settingsOf(o.st, "markets", k => k !== "PREOPEN_MARKETS")))];
    },
  },

  global: { title: "全局预挂设置", group: "设", form: true, load: () => api("/api/settings"), render: o => [head("全局预挂设置"), h("div", { className: "stack" }, card("开关", settingsOf(o, "run")), card("范围和资金", settingsOf(o, "global")), card("其他", settingsOf(o, "misc")))] },

  cards: {
    title: "各市场独立设置", group: "设", form: true, load: async () => { const [m, st] = await Promise.all([api("/api/markets"), api("/api/settings")]); return { ...m, st }; },
    render(o, q) {
      const set = byKey(o.st), own = split(value(set.PREOPEN_OWN_MARKETS), o.cards), now = o.cards.find(c => c.key === q.card) || o.cards.find(c => own.includes(c.short)) || o.cards[0];
      const mine = o.st.settings.filter(x => x.card === now.key);
      return [head("各市场独立设置"), h("div", { className: "stack" },
        card("哪几张卡单独设置", settingsOf(o.st, "cards", k => k === "PREOPEN_OWN_MARKETS")),
        card(null, h("div", { className: "chips" }, o.cards.map(c => h("button", { className: cls("chip", c.key === now.key && "on"), onclick: () => go({ card: c.key }) }, c.name)))),
        card([now.name, h("span", { className: "small muted" }, `现在：${now.ladder.join("，")}；开场前 ${now.timing.cancel} 秒撤，${now.timing.expiry} 秒到期，${now.timing.ahead} 分钟内开始的才挂`)],
          !own.includes(now.short) && h("div", { className: "note warn" }, "这张卡还没有点亮“单独设置”：下面填了也不起作用（止损线除外）。"), mine.map(field)))];
    },
  },

  levels: {
    title: "多档价格设置", group: "设", form: true, load: async () => { const [m, st] = await Promise.all([api("/api/markets"), api("/api/settings")]); return { ...m, st }; },
    render(o, q) {
      const set = byKey(o.st), own = split(value(set.PREOPEN_OWN_MARKETS), o.cards), list = o.cards.filter(c => own.includes(c.short)), now = list.find(c => c.key === q.card);
      return [head("多档价格设置"), h("div", { className: "stack" }, card(null, h("div", { className: "chips" }, h("button", { className: cls("chip", !now && "on"), onclick: () => go({}) }, "所有卡共用"), list.map(c => h("button", { className: cls("chip", now === c && "on"), onclick: () => go({ card: c.key }) }, c.name))), h("p", { className: "small dim" }, "先在“各市场独立设置”里点亮一张卡，它才会出现在这里。")), ladder(o, set, now))];
    },
  },

  timing: {
    title: "撤单时间设置", group: "设", form: true, load: async () => { const [m, st] = await Promise.all([api("/api/markets"), api("/api/settings")]); return { ...m, st }; },
    render: o => [head("撤单时间设置"), h("div", { className: "stack" }, card("所有卡", settingsOf(o.st, "timing")),
      card(["各卡实际生效的时间", h("a", { className: "small", href: "#cards" }, "单独改某张卡")], table(["市场", ">停止新挂", ">发出撤单", ">签名到期", ">最早提前"], o.cards.filter(c => c.on).map(c => h("tr", {}, td(c.name, c.own && h("span", { className: "tag" }, "单独设置")), tdr(`开场前 ${c.timing.entry} 秒`), tdr(`开场前 ${c.timing.cancel} 秒`), tdr(`开场前 ${c.timing.expiry} 秒`), tdr(`${c.timing.ahead} 分钟`))), "还没有点亮任何卡")))],
  },

  risk: {
    title: "风控管理", group: "控", form: true, every: 4000, load: async () => { const [r, st] = await Promise.all([api("/api/risk"), api("/api/settings")]); return { ...r, st }; },
    render(o) {
      const loss = Math.max(0, -n(o.pnl)), left = (line, trip) => n(line) ? [meter(loss / n(line)), trip ? `${at(trip.at)} 触发，线 ${usd(trip.line)}` : `再亏 ${usd(Math.max(0, n(line) - loss))} 触发`] : ["没有设"];
      return [head("风控管理"), h("div", { className: "stack" },
        o.safe && h("div", { className: "note bad lines" }, "安全模式，不下单：\n" + o.safe), !o.safe && o.trouble && h("div", { className: "note warn" }, o.trouble), o.not_ready && h("div", { className: "note warn" }, "账户未就绪：" + o.not_ready),
        o.handover && h("div", { className: "note warn stack" }, o.handover, S.me.admin && h("div", { className: "row" },
          h("button", { className: "btn", onclick: e => foreign(e.target, "remove", o.strangers) }, "旧机器人已停，撤掉这些单"), h("button", { className: "btn", onclick: e => foreign(e.target, "ignore", o.strangers) }, "不用管它们，开始挂"))),
        h("div", { className: "grid tiles" },
          tile("今日已结算", signed(o.pnl), "北京时间 0 点重新算", tone(o.pnl)), tile("预挂当日止损线", n(o.line) ? usd(o.line) : "不设", left(o.line, o.loss), o.loss && "down"), tile("账户当日停机线", n(o.cap) ? usd(o.cap) : "不限", left(o.cap, o.kill), o.kill && "down"),
          tile("已预留资金", usd(o.reserved), n(o.limit) ? [meter(n(o.reserved) / n(o.limit)), "上限 " + usd(o.limit)] : "没有设上限"), tile("可用余额", usd(o.usable), `单笔上限 ${usd(o.max_order)}`)),
        card("总的线", settingsOf(o.st, "risk", (k, x) => !x.card)),
        card(["各市场今天和自己的止损线", h("span", { className: "small muted" }, "自己的线：留空 = 跟“每张卡的当日止损线”一样，off = 不停这张卡")], stopLines(o)),
        card("授权额度", o.allowance.length ? table(["交易所", ">额度", "读到"], o.allowance.map(a => h("tr", {}, td(a.name), tdr(a.usd), td(at(a.at, F.full))))) : h("div", { className: "empty" }, o.dry ? "模拟运行不读授权" : "还没读过（第一次下单前读）"), o.allowance_note && h("p", { className: "small warned" }, o.allowance_note), h("p", { className: "small dim" }, "授权只能在服务器上用命令 predict-preopen approve 手动确认，控制台不能发起。")))];
    },
  },

  limits: {
    title: "接口额度", group: "控", form: true, every: 2000, load: async () => { const [r, st] = await Promise.all([api("/api/limits"), api("/api/settings")]); return { ...r, st }; },
    render: o => [head("接口请求额度"), h("div", { className: "stack" }, o.login_error && h("div", { className: "note warn" }, "登录：" + o.login_error),
      o.keys.map(k => card([k.name, h("span", { className: "small muted" }, `${k.source ? "按" + k.source + "限额定速" : "按默认节拍"}，本次运行被限流 ${k.refusals} 次`)], table(["额度", ">这一分钟剩余", "", ">每分钟节拍", ">最近一分钟", ">排队", "状态"], k.buckets.map(b => h("tr", {}, td(b.name), tdr(b.limit ? `${b.left ?? "?"} / ${b.limit}` : "没报"), h("td", { css: { minWidth: "110px" } }, meter(b.limit ? 1 - (b.left ?? b.limit) / b.limit : 0)), tdr(b.pace ? Math.round(b.pace) : "不限"), tdr(b.last_minute), tdr(b.waited ? `${b.waited} 次 ${ms(b.waited_ms / b.waited)}` : "没有"), td(b.cooling_s > 0 ? h("span", { className: "tag warn" }, `冷却 ${Math.ceil(b.cooling_s)} 秒`) : b.cut < 1 ? h("span", { className: "tag warn" }, `降速到 ${Math.round(b.cut * 100)}%`) : h("span", { className: "muted" }, "正常"))))))),
      card("长连接", table(["通道", ">现成", ">新建", ">失败", ">临时建连", "最近问题"], o.lanes.map(l => h("tr", {}, td(l.name), tdr(`${l.warm} / ${l.want}`), tdr(l.opened), tdr(l.failed), tdr(l.cold), td(l.last_error || "—"))))),
      card("限额设置", settingsOf(o.st, "limits")))],
  },

  latency: {
    title: "延迟监控", group: "控", every: 2000, load: () => api("/api/latency"),
    render(o) {
      const f = x => x === 0 ? "0" : x < 10 ? x.toFixed(3) : x < 1000 ? x.toFixed(1) : count(Math.round(x)), sc = o.scan, sec = x => x === null ? "—" : x.toFixed(1) + " 秒";
      return [head("实时延迟监控", h("span", { className: "muted small" }, `本次运行 ${span(o.uptime_s)} 的真实测量，单位毫秒`)), h("div", { className: "stack" },
        h("div", { className: "grid tiles" }, o.focus.map(x => tile(x.stage, x.count ? f(x.p50) : "—", x.count ? `P99 ${f(x.p99)}，最大 ${f(x.max)}，${count(x.count)} 次` : "还没有样本"))),
        card("各阶段", table(["阶段", "归属", ">次数", ">P50", ">P95", ">P99", ">P99.9", ">最大", ">最近", "量的是什么"], o.table.map(x => h("tr", { className: x.count ? "" : "dim" }, td(h("span", { className: "nowrap" }, x.stage)), td(h("span", { className: "tag" }, x.kind)), tdr(count(x.count)), ...["p50", "p95", "p99", "p999", "max", "last"].map(k => tdr(x.count ? f(x[k]) : "—")), td(h("span", { className: "small dim" }, x.hint))))), h("p", { className: "small dim" }, o.note)),
        card("次数", h("div", { className: "row" }, o.counts.map(([name, n, bad]) => h("span", { className: "tag " + (n && bad ? "bad" : n ? "warn" : "") }, `${name} ${count(n)}`))), h("p", { className: "small dim" }, "本次运行累计。下单结果未知的会按订单哈希核对，不会重新签名再发")),
        card("发布规律", h("p", { className: "muted" }, `进入 24 小时范围到发布：最短 ${sec(sc.lag_min_s)}、中位 ${sec(sc.lag_mid_s)}、最长 ${sec(sc.lag_max_s)}（${sc.lags} 次）；和按周期预计的差中位 ${sec(sc.delta_mid_s)}`), h("p", { className: "small dim" }, `${sc.sprinting ? "正在快速探测。" : ""}已探测 ${count(sc.probed)} 次。${sc.note}`), sc.protocol_skips.length > 0 && h("p", { className: "warned" }, "新协议的场次跳过：" + sc.protocol_skips.map(x => `${x[0]} ${x[1]} 场`).join("、"))))];
    },
  },

  logs: {
    title: "运行日志", group: "控", every: 3000, load: async q => { const [l, st] = await Promise.all([api(`/api/logs?level=${q.level || "INFO"}&find=${encodeURIComponent(q.find || "")}`), api("/api/settings")]); return { ...l, acts: st.acts }; },
    render: (o, q) => [head("运行日志"), h("div", { className: "row", css: { marginBottom: "14px" } }, seg([["INFO", "全部"], ["WARN", "警告以上"], ["ERROR", "只看错误"]], q.level || "INFO", v => go({ ...q, level: v })), search(q)),
      h("div", { className: "stack" }, card("日志（新的在前，北京时间）", o.rows.length ? h("div", { className: "log" }, o.rows.map(r => h("div", {}, h("span", { className: "dim" }, at(r.at, F.clock)), h("span", { className: r.level }, r.text)))) : h("div", { className: "empty" }, "没有符合的")),
        h("div", { className: "grid two" }, card("提醒", o.notes.length ? o.notes.map(x => h("div", { className: "set" }, h("div", { className: "small dim" }, at(x.at, F.full)), h("div", { className: "lines" }, x.text))) : h("div", { className: "empty" }, "没有")), card("人工操作", o.acts.length ? o.acts.map(x => h("div", { className: "set" }, h("div", { className: "small dim" }, `${at(x.at, F.full)} ${x.who}`), x.what)) : h("div", { className: "empty" }, "没有"))))],
  },

  health: {
    title: "系统健康", group: "控", every: 4000, load: () => api("/api/health"),
    render(o) {
      const word = { ok: "正常", warn: "注意", bad: "有问题" }, r = o.redeem, y = o.system;
      return [head("系统健康状态", h("span", { className: "muted small" }, `版本 ${o.version}，${at(o.started, F.full)} 启动`)), h("div", { className: "stack" },
        card(null, table(["项目", "状态", "说明"], o.items.map(x => h("tr", {}, td(h("span", { className: "nowrap" }, x.name)), td(h("span", { className: "nowrap" }, h("span", { className: "dot " + x.state, css: { display: "inline-block", marginRight: "7px" } }), word[x.state])), td(h("span", { className: "muted lines" }, x.text)))))),
        h("div", { className: "grid tiles" }, tile("本程序 CPU", y.cpu.toFixed(1) + "%", `整机 ${y.host_cpu.toFixed(0)}%，${y.cores} 核`), tile("内存", y.memory_mb.toFixed(0) + " MB", `整机 ${y.host_memory_used.toFixed(0)}% / ${(y.host_memory_mb / 1024).toFixed(1)} GB`), tile("网络", `↓${y.rx_kbps.toFixed(1)} ↑${y.tx_kbps.toFixed(1)} KB/s`, `累计 ↓${y.rx_mb.toFixed(0)} ↑${y.tx_mb.toFixed(0)} MB`), tile("线程", y.threads, `进程已运行 ${span(y.uptime_s)}`)),
        h("div", { className: "grid two" },
          card(["自动领取", S.me.admin && h("button", { className: "btn small", onclick: e => doAct("redeem", e.target) }, "现在领取")], r.at ? [h("p", { className: "muted" }, `${at(r.at, F.full)} 看过 ${r.positions} 个持仓：` + Object.entries(r.counts).map(([k, v]) => `${k} ${v}`).join("，")), r.note && h("p", { className: "warned" }, r.note), r.lines.map(x => h("p", { className: "small" }, x)), h("p", { className: "small dim" }, `近 24 小时 gas ${(Number(o.gas) / 1e18).toFixed(5)} BNB`)] : h("div", { className: "empty" }, "还没跑过")),
          card(["账本备份", S.me.admin && h("button", { className: "btn small", onclick: e => run(e.target, async () => toast((await api("/api/act/backup", {})).text, "good")) }, "立即备份")], h("p", { className: "muted" }, o.items.find(x => x.name === "备份")?.text)),
          card("对账", o.recon.found.length ? o.recon.found.map(x => h("p", { className: "warned" }, x.text)) : h("p", { className: "muted" }, o.items.find(x => x.name === "对账")?.text))))];
    },
  },
};
// --- 三组模拟 ---------------------------------------------------------------------------------------------------------------
const LAB = ["A", "A2", "B", "C"];
const labNames = r => ({ A: `A 双边 ${r?.a ?? 48}¢`, A2: "A 同时点对照", B: `B 逆势 ${(r?.b || [50, 51]).join("/")}¢ + 配对`, C: `C 顺势 ${r?.c ?? 47}¢` });
const SCENES = [["strict", "保守"], ["loose", "宽松"]];
const sceneSeg = q => seg(SCENES, q.scene || "strict", v => go({ ...q, scene: v === "strict" ? "" : v, page: 0 }));
const pct = x => (x || 0).toFixed(1) + "%";

function labScore(o, q, names, past) {
  const scene = q.scene || "strict", p = past.progress, l = o.live, sig = l?.signal;
  const tiles = h("div", { className: "grid tiles" },
    tile("完整记满", p ? `${p.full} / ${p.need} 天` : "—", p ? [meter(p.full / p.need, "ok"), `一共 ${count(p.rounds)} 场；一天记到八成场次才算完整`] : "还没有记录"),
    tile("现在的偏离", sig ? `${sig.d > 0 ? "+" : ""}${sig.d.toFixed(1)} bp` : "—", sig ? `BTC ${sig.close.toLocaleString("en-US")}，逆势猜${sig.d < 0 ? "涨" : "跌"}` : l?.no_signal || "没有在跑"),
    tile("盯着的场次", l ? count(l.waiting) : "—", l ? "已挂、在等开场或结果的" : "没有在跑"));
  if (!past.groups || !p?.rounds) return [tiles, h("div", { className: "empty" }, "还没有结清的场次。第一场要等它开场、结束、出官方结果。")];
  const g = Object.fromEntries(past.groups.map(x => [x.key, x])), sc = k => g[k][scene].score;
  const row = (name, f, hint) => h("tr", {}, td(h("span", { className: "nowrap", title: hint || "" }, name), hint && h("div", { className: "small dim" }, hint)), LAB.map(k => tdr(f(sc(k), g[k]))));
  const word = { ok: ["可以往下看", "live"], stop: ["继续模拟", "bad"], wait: ["还在记", ""] };
  const days = [...new Set(LAB.flatMap(k => sc(k).days.map(d => d.day)))].sort();
  const series = LAB.map((k, i) => { const by = Object.fromEntries(sc(k).days.map(d => [d.day, n(d.pnl)])); let sum = 0; return { name: names[k], slot: i + 1, values: days.map(d => sum += by[d] || 0) }; });
  return [tiles,
    card(["四本账", h("span", { className: "row" }, h("span", { className: "small muted" }, "各组独立，不能加起来"), sceneSeg(q))],
      h("p", { className: "small dim" }, scene === "strict" ? "保守：挂上那一刻同价的量全排在自己前面，只有真扫过这一档的成交才往前挪；撤单确认之前都可能成交。" : "宽松：盘口上这一档减少的量里，成交解释不了的都当作前面的人撤了单、位置让给自己；撤单一发出就算撤掉。"),
      table(["", ...LAB.map(k => ">" + names[k])], [
        row("结算毛利", x => money(x.pnl), "胜方派彩减两侧总成本"), row("去掉最好的一天", x => money(x.without_best)), row("最差单场", x => x.worst ? money(x.worst[0]) : "—"),
        row("最大回撤", (x, y) => [usd(x.drawdown), h("div", { className: "small dim" }, "买入的 " + pct(x.drawdown_rate)), y[scene].both?.[1].filled > 0 && h("div", { className: "small dim" }, `两边都成交的 ${count(y[scene].both[1].filled)} 场里：${pct(y[scene].both[0].drawdown_rate)}，对照 ${pct(y[scene].both[1].drawdown_rate)}`)]), row("累计买入", x => usd(x.cost)),
        row("成交场 / 挂过的场", x => `${count(x.filled)} / ${count(x.placed)}`), row("成交份数占挂出", x => pct(x.fill_rate)), row("赢 / 输", x => `${count(x.wins)} / ${count(x.losses)}`),
        row("两侧都成交 / 只成交一侧", x => `${count(x.both)} / ${count(x.single)}`), row("可配对份额", x => pct(x.paired_share)), row("配对毛利", x => money(x.paired_pnl)), row("方向仓毛利", x => money(x.rest_pnl)),
        row("未配对峰值", x => [usd(x.unpaired_usd), h("div", { className: "small dim" }, x.unpaired_shares + " 份")], "同一时刻没配上对的仓位"), row("撤单后成交", x => x.late_fills ? `${x.late_shares} 份 / ${x.late_fills} 笔` : "没有"), row("其中撞价成交", x => n(x.quoted_shares) > 0 ? `${x.quoted_shares} 份` : "没有", "对面后来的报价正好和我们凑成 100¢，公开成交里看不到"), row("返佣预估", x => usd(x.rebate), "单列，不在毛利里"),
        row("结论", (x, y) => [h("span", { className: "tag " + word[y[scene].level][1] }, word[y[scene].level][0]), h("div", { className: "small dim lab-say" }, y[scene].verdict)])])),
    card("累计毛利", lines(days, series, "四组的累计毛利")),
    days.length > 0 && card("每天毛利", table(["日期", ...LAB.map(k => ">" + names[k])], [...days].reverse().slice(0, 60).map(d => h("tr", {}, td(d), LAB.map(k => { const x = sc(k).days.find(y => y.day === d); return tdr(x ? [money(x.pnl), h("div", { className: "small dim" }, `${x.filled} / ${x.rounds} 场成交`)] : "—"); }))))),
    h("div", { className: "grid two" },
      card("没挂的原因（场次）", h("div", { className: "stack" }, ["B", "C", "A2", "A"].map(k => h("div", {}, h("div", { className: "small muted" }, names[k]), g[k].skips.length ? g[k].skips.map(([w, c]) => h("div", { className: "row spread" }, h("span", {}, w), h("span", { className: "num" }, count(c)))) : h("span", { className: "small dim" }, "每场都挂了"))))),
      card("对照账户的首笔猜中多少", past.guesses?.length ? [table(["账户", ">逆势估价", ">逆势固定 50¢", ">顺势 47¢"], past.guesses.map(x => h("tr", {}, td(x.name), ["lead", "fifty", "trend"].map(k => tdr(x[k].said ? [`${x[k].hit} / ${x[k].said}`, h("div", { className: "small dim" }, `${pct(x[k].rate)}，${x[k].silent} 场没成交`)] : "—"))))),
        h("p", { className: "small dim" }, "方向和价都对才算中。前两列在开场前 120 秒猜（估价落在 50–53¢ 的），第三列在开场前 60 秒、偏离 10–25 bp 时猜；当时已经看到对方成交的不算。只作参考，和各组盈亏分开记。")] : h("div", { className: "empty" }, "还没有记录")))];
}

function labOrders(list) {
  return list.length ? list.map(x => h("div", { className: "nowrap" }, `${x.lead ? "" : "配对 "}${x.side} ${x.price}¢ × ${x.shares}`, n(x.filled) > 0 && [" ", h("span", { className: "tag live" }, `成交 ${x.filled}`)], h("span", { className: "small dim" }, ` 前面 ${x.ahead}${n(x.left) !== n(x.ahead) ? " → " + x.left : ""}${x.fills.some(f => f[3]) ? "，有撞价成交" : ""}${n(x.late) > 0 ? "，撤单后成交 " + x.late : ""}`))) : h("span", { className: "dim" }, "没挂");
}

function labRounds(o, q, names) {
  const list = o.list || { rows: [], total: 0, size: 1 };
  return [h("div", { className: "row" }, seg(LAB.map(k => [k, names[k]]), q.grp || "B", v => go({ ...q, grp: v, page: 0 })), sceneSeg(q), h("label", { className: "row small muted" }, h("input", { type: "checkbox", checked: q.all === "1", onchange: e => go({ ...q, all: e.target.checked ? "1" : "", page: 0 }) }), "没挂的也列")),
    card(`${count(list.total)} 场`, table(["场次", "模拟挂单", ">涨 / 跌成交", ">成本", "官方结果", ">毛利", "说明"], list.rows.map(r => h("tr", {}, td(h("span", { className: "nowrap" }, dayOf(r.start).slice(5) + " " + r.name.replace("BTC 5分涨跌 ", ""))), td(labOrders(r.orders)),
      tdr(`${r.up} / ${r.down}`), tdr(usd(n(r.up_cost) + n(r.down_cost))), td(r.result || "没有结果"), tdr(r.orders.length && r.pnl !== null ? money(r.pnl) : "—"), td(h("span", { className: "small dim" }, r.note)))), "还没有"), pager({ total: list.total, size: list.size }, q))];
}

function labNow(o, names) {
  const l = o.live;
  if (!l) return [h("div", { className: "empty" }, "没有在跑")];
  const act = p => p.act === "go" ? h("b", {}, `买${p.side === "up" ? "涨" : "跌"} ${p.cents}¢`) : p.act === "watch" ? `观察 ${p.side === "up" ? "涨" : "跌"} ${p.cents}¢` : h("span", { className: "small dim" }, p.why);
  const top = (b, k) => b && b[k].length ? `${Number(b[k][0][0])}¢ × ${Math.round(n(b[k][0][1]))}` : "—", cents = x => x ? Number(x.cents) + "¢" : "—";
  return [card(["占用", h("span", { className: "small muted" }, "没确认撤掉的单一直占着")], table(["组", ">开着的场次", ">合计最差亏（保守）", ">合计最差亏（宽松）", ">上限"], l.open.map(x => h("tr", {}, td(names[x.key]), tdr(`${x.strict[0]} / ${x.cap[0]}`), tdr(usd(x.strict[1])), tdr(usd(x.loose[1])), tdr(usd(x.cap[1])))))),
    ...(l.near.length ? l.near.map(r => card([r.name, h("span", { className: "small muted" }, r.start > l.now ? `还有 ${span((r.start - l.now) / 1000)} 开场，读到 ${r.trades} 笔成交` : r.done ? "等官方结果" : "正在读定成交")],
      r.marks.length > 0 && table(["时点", ">偏离", ">Q 涨", ">Q 跌", ">最高买价 涨", ">最高买价 跌", "B", "C"], r.marks.map(m => h("tr", {}, td(h("span", { className: "nowrap" }, `开场前 ${m.point} 秒`)), m.missed ? h("td", { colSpan: 7 }, h("span", { className: "small warned" }, "错过了")) : [tdr(m.signal ? m.signal.d.toFixed(1) + " bp" : "—"), tdr(cents(m.q.up)), tdr(cents(m.q.down)), tdr(top(m.book, "up")), tdr(top(m.book, "down")), td(act(m.b)), td(act(m.c))]))),
      r.marks.length > 0 && h("div", { className: "gap-y" }),
      table(["组", "情景", "模拟挂单", "说明"], r.stakes.filter(x => x.orders.length || x.note).map(x => h("tr", {}, td(names[x.group]), td(x.scene === "strict" ? "保守" : "宽松"), td(labOrders(x.orders)), td(h("span", { className: "small dim" }, x.note)))), "还没到挂单的时候"))) : [h("div", { className: "empty" }, "还没有发现场次")])];
}

function labFeeds(o) {
  const past = o.past?.feeds || [], now = Object.fromEntries((o.live?.links || []).map(x => [x.key, x])), f = x => x < 10 ? x.toFixed(2) : x < 1000 ? x.toFixed(0) : count(Math.round(x));
  const state = x => { const l = now[x.key]; return !l || x.key === "answer" ? "" : l.out_ms === null ? h("span", { className: "tag live" }, "正常") : h("span", { className: "tag warn", title: l.why || "" }, x.key === "book" && !o.live.push ? "没有推送，改查询" : `断了 ${span(l.out_ms / 1000)}`); };
  return [card(["到达延迟", h("span", { className: "small muted" }, "毫秒；两边时钟的误差也算在里面")], table(["数据", "现在", ">今天条数", ">P50", ">P95", ">P99", ">最大", ">近 14 天 P50", ">P99", ">近一天断线", "量的是什么"], past.map(x => h("tr", {}, td(h("span", { className: "nowrap" }, x.name)), td(state(x)), tdr(count(x.today.count)), ...["p50", "p95", "p99", "max"].map(k => tdr(x.today.count ? f(x.today[k]) : "—")), tdr(x.all.count ? f(x.all.p50) : "—"), tdr(x.all.count ? f(x.all.p99) : "—"),
      tdr(x.drops ? [`${x.drops} 次`, h("div", { className: "small dim" }, `共 ${span(x.down_ms / 1000)}`)] : "没有"), td(h("span", { className: "small dim" }, x.hint + (x.early ? `。有 ${count(x.early)} 条的发出时刻比本机还晚：时钟没对准` : "") + (x.rough > x.today.count * .02 ? `。有 ${pct(x.rough / x.today.count * 100)} 没带撮合时刻，用的是上链时刻，会晚零点几秒` : ""))))), "还没有数据")),
    card("东京和新加坡比快慢", labTwo())];
}

/** 两台机器比同一条消息谁先收到：各自下载一个小文件，拿到其中一台的页面上比。结果留在 S.two 里，页面自己刷新也不会丢。 */
function labTwo() {
  const num = x => (x > 0 ? "+" : "") + x.toFixed(1), two = S.two || {}, r = two.done;
  const send = async e => {
    const f = e.target.files[0]; if (!f) return;
    S.two = { busy: true }; paint();
    try {
      const a = await fetch("/api/lab/compare", { method: "POST", headers: { "x-csrf": S.me?.csrf || "" }, body: f, credentials: "same-origin" }), v = await a.json().catch(() => ({}));
      S.two = a.ok ? { done: v } : { bad: v.error || `没比成（${a.status}）` };
    } catch { S.two = { bad: "没传成：连接断了" }; }
    if (S.page === "lab") paint();
  };
  const pick = h("input", { type: "file", accept: ".sqlite3", hidden: true, "aria-label": "另一台的对比文件", onchange: send });
  return [h("p", { className: "muted" }, "两台机器各跑一份，用 LAB_NODE 起不同的名字。跑一天以后，在另一台的这一页下载对比文件，再到这台传上来：同一条币安秒线、同一次盘口更新，谁先收到、差多少。"),
    S.me.admin ? h("div", { className: "row" }, h("a", { className: "btn", href: "/api/lab/file?what=compare" }, "下载这台的对比文件"), h("button", { className: "btn", disabled: !!two.busy, onclick: () => pick.click() }, two.busy ? "正在比…" : "传上另一台的来比"), pick, h("a", { className: "btn", href: "/api/lab/file?what=all" }, "下载全部记录")) : h("p", { className: "small dim" }, "下载和比较要用管理员账号。"),
    two.bad && [h("div", { className: "gap-y" }), h("div", { className: "note bad" }, two.bad)],
    r && [h("div", { className: "gap-y" }), table(["同一条消息", ">两边都收到", `>${r.first} 减 ${r.second}：P50`, ">P95", ">P99", `>${r.first} 先到`], r.pairs.map(x => h("tr", {}, td(x.name), tdr(count(x.count)), ...(x.count ? [tdr(num(x.p50)), tdr(num(x.p95)), tdr(num(x.p99)), tdr((x.ahead * 100).toFixed(1) + "%")] : [h("td", { colSpan: 4, className: "small dim" }, "没有两边都收到的：看看两台是不是同时在跑")])))),
      h("p", { className: "small dim" }, `单位毫秒，负数 = ${r.first} 先收到。两台机器的时钟误差也算在里面，先把两边校准。`),
      table(["机器", "数据", ">条数", ">P50", ">P95", ">P99", ">断线"], r.sides.map(x => h("tr", {}, td(x.node), td(x.name), tdr(count(x.count)), tdr(x.p50.toFixed(1)), tdr(x.p95.toFixed(1)), tdr(x.p99.toFixed(1)), tdr(x.drops ? `${x.drops} 次，共 ${span(x.down_ms / 1000)}` : "没有"))))]];
}

function labRules(o) {
  const fixed = [["A 双边", "每 5 秒看一次未来 24 小时的场次，距开场至少 180 秒才挂，涨跌两边各一张。开场前 20 秒发撤单，没确认每 2 秒再查，直到开场前 10 秒签名到期。"], ["A 同时点对照", "价格和 A 一样，时点和 B、C 一样：开场前 300 秒挂、60 秒撤。用来分清差别来自价格规则还是挂单时长。"],
    ["B 逆势 + 配对", "快线低于慢线买涨，高于买跌。买价 = 两侧合计 − Q，Q 是反向最近一次成交的买价。主侧成交多少就补多少反向。"], ["C 顺势", "偏离在范围里时，快线高于慢线买涨、低于买跌。固定价只挂一次，不加仓。"],
    ["B、C 的时点", "开场前 300、240、180 秒检查，第一次满足就挂，只挂不吃、不追价。不足 180 秒不再发任何新单，配对腿也不发。120 秒只记录。60 秒撤掉剩下的并核实；状态不明，下一场整场不挂。"],
    ["均线", "币安 BTCUSDT 现货 1 秒收盘价，半衰期 15 秒和 450 秒。偏离 D = 10,000 × (快线 ÷ 慢线 − 1)。"], ["撞价成交", "模拟单挂着时，对面后来的报价和我们凑得上 100¢，真实里会直接成交，两种情景都算。"], ["停止新增", "时钟不对、模拟账本写不进、磁盘快满时，四组都不挂新的。成交读不到时 B、C 和对照不挂，A 组连盘口都读不到自然也挂不上。币安断 5 秒以上时 B、C 不挂；A 和对照不看币安，照常挂。已挂的到点照撤。"]];
  return [card("写死的规则", h("div", {}, fixed.map(([a, b]) => h("div", { className: "set" }, h("b", {}, a), h("div", { className: "muted" }, b))))),
    card(["可以改的", h("span", { className: "small muted" }, "改了就结束这一轮、重新开始记。方案要求先固定参数记满 14 天")], settingsOf(o.st, "lab"))];
}

/** 每张卡一行：今天的盈亏、生效的线、自己的线。开着的卡排在前面。 */
function stopLines(o) {
  const now = Object.fromEntries(o.cards.map(c => [c.key, c])), list = o.st.settings.filter(x => x.card && x.page === "risk");
  return table(["市场", ">今天已结算", ">生效的线", "自己的线（$）", "状态"], [...list.filter(x => now[x.card]), ...list.filter(x => !now[x.card])].map(x => {
    const c = now[x.card], v = value(x), own = h("input", { className: "in", css: { width: "104px" }, value: v === "0" ? "" : v, placeholder: "跟共用的", "aria-label": x.label, onchange: () => draft(x.key, own.value.trim() || "0") });
    own.dataset.keep = x.key;
    return h("tr", { className: c ? "" : "dim" }, td(x.label.split("：")[0]), tdr(c ? money(c.pnl) : "—"), tdr(c ? n(c.line) ? usd(c.line) : "不设" : "—"), td(own, x.key in S.drafts && h("span", { className: "small warned" }, " 未保存")),
      td(!c ? "没开" : c.stopped ? h("span", { className: "tag bad" }, `${at(c.stopped)} 止损停挂`) : c.hold ? h("span", { className: "tag warn" }, c.hold) : h("span", { className: "muted" }, "正常")));
  }));
}

// 退出成功才换到登录页：没退掉要说出来
async function leave(all) {
  try { await api("/api/logout", { all }); } catch (e) { toast("没有退出：" + e.message, "bad"); return; }
  S.me = null; S.stream?.close(); login();
}

const ORDER = [["看", "监控"], ["设", "设置"], ["控", "风控和系统"]];

async function foreign(btn, how, k) {
  const text = how === "remove" ? `确认旧机器人的预挂已经停掉之后再点。会撤掉账户上这 ${k} 张不在本账本里的预挂单，然后开始按本程序的设置挂。` : `这 ${k} 张单留在盘口上，本程序不会撤也不会记账；然后开始新挂，同一场可能会有两份挂单。`;
  if (!await dialog(how === "remove" ? "撤掉旧机器人留下的单？" : "不管这些单，直接开始？", h("p", { className: "muted" }, text), how === "remove" ? "撤掉并开始" : "直接开始", true)) return;
  await run(btn, async () => { toast((await api("/api/act/foreign", { confirm: true, how })).text, "good", 9000); refresh(true); });
}

// --- 筛选 -----------------------------------------------------------------------------------------------------------------
const seg = (opts, now, pick) => h("div", { className: "seg", role: "group" }, opts.map(([v, t]) => h("button", { className: v === now ? "on" : "", "aria-pressed": v === now, onclick: () => pick(v) }, t)));
function search(q) { const i = h("input", { className: "in", placeholder: "搜索", value: q.find || "", "aria-label": "搜索", onchange: () => go({ ...q, find: i.value.trim(), page: 0 }) }); i.dataset.keep = "find"; return i; }
function pickCard(q) {
  const list = S.cards || [], sel = h("select", { className: "in", "aria-label": "市场", onchange: () => go({ ...q, card: sel.value, page: 0 }) }, h("option", { value: "" }, "全部市场"), list.map(c => h("option", { value: c.key, selected: c.key === q.card }, c.name + (c.minutes === 15 ? " 15分" : ""))));
  return sel;
}
const filters = (q, tabs, name, first) => h("div", { className: "row", css: { marginBottom: "14px" } }, tabs && seg(tabs, q[name] || first, v => go({ ...q, [name]: v, page: 0 })), pickCard(q), search(q));
function pager(o, q) { const last = Math.ceil(o.total / o.size) - 1, p = Number(q.page || 0); return last > 0 && h("div", { className: "row spread", css: { marginTop: "10px" } }, h("button", { className: "btn small", disabled: p <= 0, onclick: () => go({ ...q, page: p - 1 }) }, "上一页"), h("span", { className: "muted small" }, `第 ${p + 1} / ${last + 1} 页`), h("button", { className: "btn small", disabled: p >= last, onclick: () => go({ ...q, page: p + 1 }) }, "下一页")); }
function reach(r) { const now = S.ov?.now || Date.now(), today = dayOf(now), back = k => dayOf(now - k * 864e5); return r === "2" ? [back(1), back(1)] : r === "all" ? ["", today] : [back(Number(r) - 1), today]; }

// --- 设置表单 -------------------------------------------------------------------------------------------------------------
const byKey = st => Object.fromEntries(st.settings.map(x => [x.key, x]));
const value = x => S.drafts[x.key] ?? x.value;
const split = (v, cards) => v === "all" ? cards.map(c => c.short) : v === "none" || !v ? [] : v.split(",");
function draft(key, v, redraw = true) {
  const x = S.data && byKey(S.data.st || S.data)[key];
  if (x && x.value === v) delete S.drafts[key]; else S.drafts[key] = v;
  if (redraw) paint(); else bar();
}
const settingsOf = (st, page, keep = () => true) => st.settings.filter(x => x.page === page && keep(x.key, x)).map(field);

function field(x) {
  const v = value(x), f = x.form, dirty = x.key in S.drafts, short = x.card ? x.label.split("：")[1] || x.label : x.label;
  let input;
  if (f.kind === "choice") input = seg(f.options, v, y => draft(x.key, y));
  else if (f.kind === "cards") { const cards = S.cards || [], on = new Set(split(v, cards)); input = h("div", { className: "chips" }, cards.map(c => h("button", { className: cls("chip", on.has(c.short) && "on"), "aria-pressed": on.has(c.short), onclick: () => { on.has(c.short) ? on.delete(c.short) : on.add(c.short); draft(x.key, on.size === cards.length ? "all" : cards.filter(y => on.has(y.short)).map(y => y.short).join(",") || "none"); } }, c.name))); }
  else {
    const i = h("input", { className: cls("in", f.kind === "text" && f.presets.some(p => p.length > 8) && "wide"), value: v, inputMode: f.kind === "number" ? "decimal" : "text", "aria-label": x.label, onchange: () => draft(x.key, i.value.trim()), oninput: () => draft(x.key, i.value.trim(), false) });
    i.dataset.keep = x.key;
    const zero = f.kind === "number" ? f.zero : f.empty;
    input = h("div", { className: "row" }, i, f.unit && h("span", { className: "muted" }, f.unit), h("div", { className: "chips" }, f.presets.map(p => h("button", { className: cls("chip preset", p === v && "on"), onclick: () => draft(x.key, p) }, (p === "0" || p === "") && zero ? zero : p === "none" ? "只挂第一档" : p === "off" ? "不停" : p))));
  }
  const inherited = x.inherited && !(x.key in S.drafts) ? h("span", { className: "small muted" }, "现在按 " + (x.inherited === "none" ? "只挂第一档" : x.inherited)) : null;
  return h("div", { className: cls("set", dirty && "dirty") }, h("div", { className: "t" }, h("b", {}, short), inherited, x.saved && !dirty && h("button", { className: "btn small", title: "去掉在控制台保存的值，回到配置文件或默认值", onclick: () => draft(x.key, null) }, "恢复默认")), h("div", { className: "hint" }, x.hint), input);
}

/** 档位表：第一档单独两项，第二档起是一串“价格x份数”。 */
function ladder(o, set, c) {
  const stem = c && o.st.settings.find(x => x.card === c.key && x.key.endsWith("_PRICE_CENTS"))?.key.replace("_PRICE_CENTS", ""), K = c ? { p: stem + "_PRICE_CENTS", s: stem + "_SHARES", d: stem + "_DEEP_LEVELS" } : { p: "PREOPEN_PRICE_CENTS", s: "PREOPEN_SHARES", d: "PREOPEN_LEVELS" };
  const eff = k => { const v = value(set[k]); return c && (v === "0" || v === "") && !(k in S.drafts && k !== K.d) ? set[k].inherited ?? v : v; };
  const deep = eff(K.d), rows = [[eff(K.p), eff(K.s)], ...(deep && deep !== "none" ? deep.split(",").map(x => x.split("x")) : [])];
  const save = () => { draft(K.p, String(rows[0][0]), false); draft(K.s, String(rows[0][1]), false); draft(K.d, rows.slice(1).map(r => r.join("x")).join(",") || (c ? "none" : ""), false); paint(); };
  const cell = (r, i, unit, label) => { const e = h("input", { className: "in", css: { width: "86px" }, inputMode: "numeric", value: rows[r][i], "aria-label": `第 ${r + 1} 档${label}`, onchange: () => { rows[r][i] = e.value.trim(); save(); } }); e.dataset.keep = `l${r}${i}`; return h("span", { className: "row" }, e, h("span", { className: "muted" }, unit)); };
  const side = rows.reduce((t, r) => t + n(r[0]) * n(r[1]) / 100, 0), bad = rows.some((r, i) => i && n(r[0]) >= n(rows[i - 1][0]));
  return card([c ? c.name : "所有卡共用的档位", h("span", { className: "small muted" }, `${rows.length} 档，一场两边合计 ${usd(side * 2)}`)],
    table(["档", "价格", "每边份数", ">每边金额", ""], rows.map((r, i) => h("tr", {}, td(i + 1), td(cell(i, 0, "¢", "价格")), td(cell(i, 1, "份", "份数")), tdr(usd(n(r[0]) * n(r[1]) / 100)), td(i > 0 && h("button", { className: "btn small", onclick: () => { rows.splice(i, 1); save(); } }, "删掉"))))),
    bad && h("div", { className: "note warn" }, "价格要一档比一档低"),
    h("div", { className: "row", css: { marginTop: "12px" } }, h("button", { className: "btn", disabled: rows.length >= 16, onclick: () => { const l = rows[rows.length - 1]; rows.push([String(Math.max(1, n(l[0]) - 1)), l[1]]); save(); } }, "加一档"), c && h("button", { className: "btn", onclick: () => { draft(K.p, "0", false); draft(K.s, "0", false); draft(K.d, "", true); } }, "改回跟所有卡一样"), h("span", { className: "small dim" }, "最多 16 档。中间插一档或删一档时，价格份数没变的挂单留在原位。")));
}

/** 底部保存条：先预告影响，确认后才保存。 */
function bar() {
  $(".savebar")?.remove();
  const keys = Object.keys(S.drafts);
  if (!keys.length || !S.me?.admin) return;
  const ok = h("button", { className: "btn main-btn", onclick: () => commit(ok) }, "看看影响并保存");
  $(".main").append(h("div", { className: "savebar" }, h("span", { className: "grow" }, `${keys.length} 项改动还没保存`), h("button", { className: "btn", onclick: () => { S.drafts = {}; paint(); } }, "放弃"), ok));
}
async function commit(btn) {
  await run(btn, async () => {
    const p = await api("/api/settings/preview", { changes: S.drafts });
    if (!p.changed.length) { S.drafts = {}; paint(); return toast("和现在生效的一样，没有要改的"); }
    const w = p.impact.withdraw, k = p.impact.stay, cards = Object.entries(p.impact.cards), name = x => (S.cards || []).find(c => c.key === x)?.name || x;
    const sure = await dialog("保存这些改动？", h("div", { className: "stack" }, h("div", { className: "diff" }, p.changed.flatMap(c => [h("span", { className: "muted" }, c.label), h("span", {}, h("s", {}, c.before || "（空）"), " → " + (c.after || "（空）"))])),
      h("div", { className: "note" }, `会撤掉重挂 ${w[0]} 档、${w[1]} 张；原样留着 ${p.impact.same[0] + k[0]} 档、${p.impact.same[1] + k[1]} 张`, cards.length > 0 && h("div", { className: "small" }, "涉及 " + cards.map(([a, b]) => `${name(a)} ${b} 档`).join("、"))),
      p.warnings.map(x => h("div", { className: "note warn" }, x)), h("p", { className: "small dim" }, "保存后马上生效，不用重启。")), "保存", w[1] > 0);
    if (!sure) return;
    await api("/api/settings/apply", { changes: S.drafts, confirm: true });
    S.drafts = {};
    toast("已保存并生效", "good");
    refresh(true);
  });
}

// --- 外框和刷新 -----------------------------------------------------------------------------------------------------------
const query = () => Object.fromEntries(new URLSearchParams(location.hash.split("?")[1] || ""));
const go = q => { const list = Object.entries(q).filter(([, v]) => v !== "" && v !== 0 && v !== undefined); location.hash = S.page + (list.length ? "?" + new URLSearchParams(list) : ""); };

function shell() {
  const side = h("nav", { className: "side", "aria-label": "页面" }, h("div", { className: "brand" }, h("img", { src: "/icon.svg", alt: "" }), "预挂机器人"), ORDER.map(([g, t]) => [h("h3", {}, t), Object.entries(PAGES).filter(([, p]) => p.group === g).map(([k, p]) => h("a", { href: "#" + k, "data-page": k }, p.title, h("span", { className: "badge", hidden: true })))]),
    h("h3", {}, S.me.user + (S.me.admin ? "" : "（只读）")), 
    h("a", { href: "#", onclick: e => { e.preventDefault(); leave(false); } }, "退出登录"),
    S.me.admin && h("a", { href: "#", onclick: async e => { e.preventDefault(); if (await dialog("让全部设备退出登录？", h("p", { className: "muted" }, "所有电脑和手机都要重新输口令，包括这一台。怀疑登录被别人拿到时用它，并尽快换口令。"), "全部退出", true)) leave(true); } }, "全部退出"));
  side.addEventListener("click", e => { if (e.target.closest("a")) side.classList.remove("open"); });
  document.addEventListener("click", e => { if (!e.target.closest(".side,.menu")) side.classList.remove("open"); });
  $("#app").replaceChildren(h("div", { className: "shell" }, side, h("div", {}, h("header", { className: "top" }), h("main", { className: "main" }))));
}

function topbar() {
  const o = S.ov, box = $(".top");
  if (!o || !box) return;
  const m = o.mode, kind = { dry: ["模拟运行", "dry"], live: ["实盘", "live"], off: ["未开实盘", "warn"] }[m.kind];
  const btn = (name, text, danger) => h("button", { className: cls("btn", danger), disabled: !S.me.admin, onclick: e => doAct(name, e.target) }, text);
  box.replaceChildren(h("button", { className: "btn menu", "aria-label": "菜单", onclick: () => $(".side").classList.toggle("open") }, "☰"),
    h("div", { className: "state" }, h("span", { className: "dot " + (S.down ? "bad" : m.level) }), h("b", { className: "nowrap" }, S.down ? "连接断开" : m.word), h("span", { className: "tag " + kind[1] }, kind[0]), h("span", { className: "why", title: m.why }, S.down ? "正在重连…" : m.why)),
    h("span", { className: "gap" }), m.paused || m.confirm ? btn("resume", "恢复", "main-btn") : btn("pause", "暂停"), btn("cancel", "全部撤单"), btn("emergency", "紧急停止", "danger"));
  const mark = (page, v, hot) => { const b = $(`.side a[data-page=${page}] .badge`); if (b) { b.hidden = !v; b.textContent = v; b.classList.toggle("hot", !!hot); } };
  mark("orders", o.orders.open); mark("overview", o.abnormal.length + (o.unplaced.count ? 1 : 0) || 0, true); mark("risk", m.level === "stop" ? "!" : 0, true);
  document.title = `${m.word} · ${signed(o.day.pnl)} · 预挂机器人`;
}

/** 重画当前页；正在输入的框、滚动位置都留住。 */
function paint() {
  const page = PAGES[S.page], main = $(".main");
  if (!page || !main || !S.data) return;
  const focus = document.activeElement?.dataset?.keep, pos = document.activeElement?.selectionStart, scroll = [...main.querySelectorAll(".wrap")].map(w => w.scrollLeft);
  let kids;
  try { kids = page.render(S.data, query()); } catch (e) { console.error(e); kids = [h("div", { className: "note bad" }, "这一页没画出来：" + e.message)]; }
  main.replaceChildren(...kids.flat().filter(Boolean));
  [...main.querySelectorAll(".wrap")].forEach((w, i) => { w.scrollLeft = scroll[i] || 0; });
  if (focus) { const f = main.querySelector(`[data-keep="${focus}"]`); if (f) { f.focus(); try { f.setSelectionRange(pos, pos); } catch { /* 有的输入框不支持 */ } } }
  if (page.form) bar();
}

async function refresh(force) {
  clearTimeout(S.timer);
  const name = S.page, page = PAGES[name];
  if (!page || !S.me) return;
  try {
    const data = page.live ? S.ov || await api("/api/overview") : await page.load(query());
    if (name !== S.page) return;
    const text = JSON.stringify(data), busy = !force && (Object.keys(S.drafts).length || $(".mask") || String(getSelection()).length > 0 || document.activeElement?.matches?.(".main input,.main select"));
    if (page.live) S.ov = data;
    if ((force || text !== S.last) && !busy) { S.last = text; S.data = data; paint(); }
  } catch (e) { if (S.me && (force || !S.data)) $(".main")?.replaceChildren(h("div", { className: "note bad" }, e.message)); }
  if (page.every && !document.hidden) S.timer = setTimeout(refresh, page.every);
}

function route() {
  const name = location.hash.slice(1).split("?")[0], page = PAGES[name] ? name : "overview";
  if (page !== S.page) { S.drafts = {}; S.data = null; $(".main")?.replaceChildren(h("div", { className: "empty" }, "正在读取…")); scrollTo(0, 0); }
  S.page = page; S.last = "";
  document.querySelectorAll(".side a[data-page]").forEach(a => a.classList.toggle("on", a.dataset.page === page));
  refresh(true);
}

function stream() {
  S.stream?.close();
  const e = S.stream = new EventSource("/api/events");
  e.onmessage = m => { S.ov = JSON.parse(m.data); S.down = false; topbar(); if (S.page === "overview") refresh(); };
  e.onerror = () => { S.down = true; topbar(); api("/api/me").catch(() => {}); };
}

function login(error) {
  const user = h("input", { className: "in wide", autocomplete: "username", required: true, value: "admin" }), pass = h("input", { className: "in wide", type: "password", autocomplete: "current-password", required: true }), ok = h("button", { className: "btn main-btn" }, "登录"), say = h("div", { className: "note bad", hidden: !error }, error);
  $("#app").replaceChildren(h("div", { className: "login" }, h("form", { onsubmit: async e => { e.preventDefault(); ok.disabled = true; try { S.me = await api("/api/login", { user: user.value.trim(), password: pass.value }); start(); } catch (x) { say.textContent = x.message; say.hidden = false; ok.disabled = false; pass.select(); } } },
    h("div", { className: "brand" }, h("img", { src: "/icon.svg", alt: "" }), "预挂机器人"), h("label", {}, "用户名", user), h("label", {}, "口令", pass), say, ok)));
  pass.focus();
}

async function start() {
  shell();
  try { S.cards = (await api("/api/markets")).cards; } catch { S.cards = []; }
  stream();
  route();
}

addEventListener("hashchange", () => { if (S.me) route(); });
let sized = 0;
addEventListener("resize", () => { clearTimeout(sized); sized = setTimeout(() => { if (S.page === "review" || S.page === "lab") paint(); }, 200); });
document.addEventListener("visibilitychange", () => { if (!document.hidden && S.me) refresh(); });
addEventListener("beforeunload", e => { if (Object.keys(S.drafts).length) e.preventDefault(); });
api("/api/me").then(m => { S.me = m; start(); }, () => { if (!$(".login")) login(); });
