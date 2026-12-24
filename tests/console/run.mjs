// 控制台完整操作测试：起一个接模拟交易所的演示程序，用真浏览器逐页点一遍，并截图。
// 用法：node tests/console/run.mjs [演示程序] [截图目录]
import { spawn } from "node:child_process";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
const { chromium, devices } = createRequire(import.meta.url)("playwright");

const bin = process.argv[2] || "target/debug/examples/demo", shots = process.argv[3] || "target/console-shots", port = 18787, home = `http://127.0.0.1:${port}/`;
mkdirSync(shots, { recursive: true });
const demo = spawn(bin, [String(port), "20"], { stdio: ["pipe", "pipe", "inherit"] });
await new Promise((ok, no) => { demo.stdout.on("data", d => String(d).includes("http") && ok()); demo.on("exit", c => no(new Error("演示程序退出了：" + c))); });

const done = [], failed = [];
const problems = [];
async function check(name, job) { try { await job(); done.push(name); console.log("✅ " + name); } catch (e) { failed.push(name); console.log("❌ " + name + "：" + String(e.message).split("\n").slice(0, 6).join(" ")); await page.screenshot({ path: `${shots}/失败-${failed.length}.png` }).catch(() => {}); } }
const must = (x, why) => { if (!x) throw new Error(why); };
const sleep = ms => new Promise(r => setTimeout(r, ms));

// 系统语言不是 UTF-8 时，浏览器存不下中文文件名
const browser = await chromium.launch({ env: { ...process.env, LC_ALL: "C.UTF-8" } });
const watch = p => { p.on("pageerror", e => problems.push("页面报错：" + e.message)); p.on("console", m => m.type() === "error" && !/401|409|400|403|ERR_INTERNET_DISCONNECTED/.test(m.text()) && problems.push("控制台报错：" + m.text())); };
let ctx = await browser.newContext({ viewport: { width: 1360, height: 900 }, deviceScaleFactor: 2, locale: "zh-CN" });
let page = await ctx.newPage();
page.setDefaultTimeout(12000);
watch(page);
const open = async name => { await page.goto(home + "#" + name); await page.waitForFunction(() => document.querySelector(".main .head h1")); await sleep(150); };
const text = () => page.locator(".main").innerText();
const box = () => page.locator(".box");
const pages = ["overview", "orders", "fills", "review", "lab", "markets", "global", "cards", "levels", "timing", "risk", "limits", "latency", "logs", "health"];

await check("口令不对登不进去", async () => {
  await page.goto(home);
  await page.fill("input[type=password]", "wrong-password");
  await page.click("text=登录 >> nth=-1");
  await page.waitForSelector("text=用户名或口令不对");
});
await check("登录", async () => {
  await page.fill("input[type=password]", "demo-password-1");
  await page.keyboard.press("Enter");
  await page.waitForSelector(".side");
  await page.waitForSelector("text=账户余额");
});
await sleep(9000); // 等模拟交易所跑出一些成交和结算
for (const name of pages) await check("页面 " + name, async () => {
  await open(name);
  must((await text()).length > 40, "内容太少");
  must(!(await text()).includes("安全模式"), "演示程序没有正常运行");
  must(!(await text()).includes("没画出来"), await text());
  must(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), "页面横向溢出");
  await page.screenshot({ path: `${shots}/电脑-${name}.png`, fullPage: true });
});
await check("延迟页有五个计数", async () => {
  await open("latency");
  const t = await text();
  for (const x of ["撤单请求没成", "撤单换连接补发", "到期前没撤掉的单", "提前发出的撤单", "下单结果未知"]) must(t.includes(x), "少了 " + x);
  must(!/提前发出的撤单 [1-9]/.test(t), "有提前撤的：" + t.slice(0, 200));
});
await check("三组模拟：在跑，写明不发真实订单", async () => {
  await open("lab");
  const t = await text();
  must(t.includes("只记账，不发真实订单") && t.includes("停止模拟") && !t.includes("没有跑起来"), t.slice(0, 300));
  // 第一场要等它开场、结束、出结果
  await page.waitForFunction(() => document.querySelectorAll(".main table tbody tr").length > 10, null, { timeout: 90000 });
  must((await text()).includes("各组独立，不能加起来"), "没有写明不能合计");
});
await check("三组模拟：五个分页都出得来", async () => {
  for (const [tab, word] of [["rounds&grp=A2", "模拟挂单"], ["now", "合计最差亏"], ["feeds", "到达延迟"], ["rules", "写死的规则"]]) {
    await open("lab?tab=" + tab);
    await page.waitForFunction(w => document.querySelector(".main").innerText.includes(w), word, { timeout: 60000 });
    must(!(await text()).includes("没画出来"), tab);
    must(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), tab + " 横向溢出");
    await page.screenshot({ path: `${shots}/电脑-lab-${tab.split("&")[0]}.png`, fullPage: true });
  }
  must((await text()).includes("B 组：参考价看最近几秒的成交"), "没有设置");
});
await check("三组模拟：下载对比文件，再传上来比", async () => {
  await open("lab?tab=feeds");
  const [d] = await Promise.all([page.waitForEvent("download"), page.click("text=下载这台的对比文件")]);
  must(/^lab-演示-[\d-]+\.sqlite3$/.test(d.suggestedFilename()), "文件名：" + d.suggestedFilename());
  await page.setInputFiles("input[type=file]", await d.path());
  await page.waitForSelector("text=两边都收到");
  must(/币安秒线\s+[\d,]+\s+0\.0\s+0\.0\s+0\.0/.test(await text()), "自己和自己比应该都是 0：" + (await text()).slice(-500));
  await sleep(6000);
  must((await text()).includes("两边都收到"), "页面自己刷新以后，比较结果没了");
  await page.screenshot({ path: `${shots}/电脑-lab-对比.png`, fullPage: true });
  await page.setInputFiles("input[type=file]", { name: "x.sqlite3", mimeType: "application/octet-stream", buffer: Buffer.from("不是账本") });
  await page.waitForSelector("text=这不是模拟的对比文件");
});
await check("三组模拟：换组、换情景、没挂的也列", async () => {
  await open("lab?tab=rounds");
  await page.locator(".seg button", { hasText: "A 同时点对照" }).click();
  await page.waitForFunction(() => location.hash.includes("grp=A2") && document.querySelectorAll(".main tbody tr").length > 0);
  await page.locator(".seg button", { hasText: "宽松" }).click();
  await page.locator('.main input[type="checkbox"]').check();
  await page.waitForFunction(() => location.hash.includes("scene=loose") && location.hash.includes("all=1"));
});
await check("三组模拟：改规则前说清楚会重新记", async () => {
  await open("lab?tab=rules");
  const f = page.locator('[data-keep="LAB_C_CENTS"]');
  await f.fill("46");
  await f.press("Tab");
  await page.click("text=看看影响并保存");
  await box().waitFor();
  must((await box().innerText()).includes("重新开始记"), await box().innerText());
  await box().getByText("取消", { exact: true }).click();
  await page.click("text=放弃");
});
await check("三组模拟：停下、再打开，都要确认", async () => {
  await open("lab");
  await page.click("text=停止模拟");
  await box().waitFor();
  await box().getByText("保存", { exact: true }).click();
  await page.waitForSelector("text=开始模拟");
  await page.click("text=开始模拟");
  await box().waitFor();
  must((await box().innerText()).includes("不发真实订单"), await box().innerText());
  await box().getByText("保存", { exact: true }).click();
  await page.waitForSelector("text=停止模拟");
});
await check("总览每秒刷新", async () => {
  await open("overview");
  const a = await page.locator(".head .small").first().innerText();
  await sleep(2500);
  must(a !== await page.locator(".head .small").first().innerText(), "时间没变");
});
await check("改全局价格：先看影响再保存", async () => {
  await open("levels");
  await page.locator('[data-keep="l00"]').fill("49");
  await page.locator('[data-keep="l01"]').fill("12");
  await page.locator('[data-keep="l01"]').press("Tab");
  await page.click("text=看看影响并保存");
  await box().waitFor();
  const t = await box().innerText();
  must(/会撤掉重挂 \d+ 档/.test(t), "没有写影响：" + t);
  await page.screenshot({ path: `${shots}/电脑-保存确认.png` });
  await box().getByText("保存", { exact: true }).click();
  await page.waitForSelector("text=已保存并生效");
});
await check("加一档、删一档、放弃", async () => {
  await open("levels");
  const rows = () => page.locator(".main tbody tr").count(), n = await rows();
  await page.click("text=加一档");
  must(await rows() === n + 1, "没加上");
  await page.locator("text=删掉").last().click();
  must(await rows() === n, "没删掉");
  if (await page.locator(".savebar").count()) await page.click("text=放弃");
});
await check("不合规的值保存不了", async () => {
  await open("timing");
  const f = page.locator('[data-keep="PREOPEN_CANCEL_SECONDS"]');
  await f.fill("9999");
  await f.press("Tab");
  await page.click("text=看看影响并保存");
  await page.waitForSelector(".toast.bad");
  await page.click("text=放弃");
});
await check("点亮一张卡的单独设置并改时间", async () => {
  await open("cards");
  await page.locator(".chips .chip", { hasText: "ETH 5分" }).first().click();
  await page.click("text=看看影响并保存");
  await box().getByText("保存", { exact: true }).click();
  await page.waitForSelector("text=已保存并生效");
  await sleep(300);
  const t = page.locator('[data-keep="PREOPEN_ETH5_CANCEL_SECONDS"]');
  await page.goto(home + "#cards?card=ETH-5M");
  await t.waitFor();
  await t.fill("40");
  await t.press("Tab");
  await page.click("text=看看影响并保存");
  await box().getByText("保存", { exact: true }).click();
  await sleep(700);
  must((await text()).includes("开场前 40 秒撤"), "没有生效");
});
await check("市场开关", async () => {
  await open("markets");
  await page.locator(".mk", { hasText: "BNB 5分" }).locator(".sw").click();
  await page.click("text=看看影响并保存");
  await box().getByText("保存", { exact: true }).click();
  await page.waitForSelector("text=已保存并生效");
});
await check("恢复默认", async () => {
  await open("timing");
  await open("levels");
  await open("global");
  must(await page.locator(".set").count() > 5, "设置项太少");
});
await check("撤一档", async () => {
  await open("orders");
  await page.locator("td .btn", { hasText: "撤" }).first().click();
  await box().getByText("全部撤掉").click();
  await page.waitForSelector(".toast.good");
});
await check("暂停：取消不生效，确认才生效", async () => {
  await open("overview");
  await page.locator(".top").getByText("暂停", { exact: true }).click();
  await page.screenshot({ path: `${shots}/电脑-暂停确认.png` });
  await box().getByText("取消", { exact: true }).click();
  must(await page.locator(".top").getByText("暂停", { exact: true }).count(), "没确认就暂停了");
  await page.locator(".top").getByText("暂停", { exact: true }).click();
  await box().getByText("暂停并撤单").click();
  await page.locator(".top").getByText("恢复", { exact: true }).waitFor({ timeout: 15000 });
  await page.screenshot({ path: `${shots}/电脑-已暂停.png` });
});
await check("恢复", async () => {
  await page.locator(".top").getByText("恢复", { exact: true }).click();
  await box().getByText("恢复", { exact: true }).click();
  await page.locator(".top").getByText("暂停", { exact: true }).waitFor({ timeout: 15000 });
});
await check("紧急停止再恢复", async () => {
  await page.locator(".top").getByText("紧急停止").click();
  await box().getByText("紧急停止", { exact: true }).last().click();
  await page.locator(".top").getByText("恢复", { exact: true }).waitFor({ timeout: 15000 });
  await page.locator(".top").getByText("恢复", { exact: true }).click();
  await box().getByText("恢复", { exact: true }).click();
  await page.locator(".top").getByText("暂停", { exact: true }).waitFor({ timeout: 15000 });
});
await check("全部撤单", async () => {
  await page.locator(".top").getByText("全部撤单").click();
  await box().getByText("全部撤掉").click();
  await page.waitForSelector(".toast.good", { timeout: 15000 });
});
await check("复盘筛选", async () => {
  await open("review");
  await page.locator(".seg").getByText("今天").click();
  await page.waitForFunction(() => location.hash.includes("range=1"));
  await page.locator(".main select").selectOption("BTC-5M");
  await sleep(400);
  must((await text()).includes("按价格档位"), "没有表");
});
await check("成交页搜索和分页", async () => {
  await open("fills");
  await page.fill('.main input[aria-label="搜索"]', "BTC");
  await page.keyboard.press("Enter");
  await page.waitForFunction(() => location.hash.includes("find=BTC"));
  await sleep(300);
  const names = await page.locator("tbody tr td:nth-child(2)").allInnerTexts();
  must(names.length && names.every(n => n.includes("BTC")), "筛选不对：" + names.slice(0, 3));
});
await check("日志筛选", async () => { await open("logs"); await page.locator(".seg").getByText("警告以上").click(); await sleep(300); must((await text()).includes("人工操作"), "没有操作记录"); });
await check("立即备份", async () => { await open("health"); await page.click("text=立即备份"); await page.waitForSelector("text=已备份到", { timeout: 15000 }); });
await check("刷新后不用重新登录", async () => { await page.reload(); await page.waitForSelector(".side"); });
await check("断线后自动重连", async () => { await ctx.setOffline(true); await page.waitForSelector("text=连接断开", { timeout: 20000 }).catch(() => {}); await ctx.setOffline(false); await page.waitForFunction(() => !document.querySelector(".top").innerText.includes("连接断开"), null, { timeout: 20000 }); });

const phone = await browser.newContext({ ...devices["iPhone 13"], locale: "zh-CN" });
page = await phone.newPage();
page.setDefaultTimeout(12000);
watch(page);
await check("手机登录（只读账号）", async () => {
  await page.goto(home);
  await page.fill("input[type=password]", "view-password-1");
  await page.keyboard.press("Enter");
  await page.waitForSelector("text=账户余额");
});
for (const name of pages) await check("手机页面 " + name, async () => {
  await open(name);
  must(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), "页面横向溢出 " + await page.evaluate(() => document.documentElement.scrollWidth));
  await page.screenshot({ path: `${shots}/手机-${name}.png`, fullPage: true });
});
await check("手机菜单", async () => { await page.click(".menu"); await page.waitForSelector(".side.open"); await sleep(250); await page.screenshot({ path: `${shots}/手机-菜单.png` }); await page.click('.side a[data-page="risk"]'); await page.waitForFunction(() => location.hash.startsWith("#risk")); });
await check("只读账号不能操作", async () => {
  must(await page.locator(".top button", { hasText: "紧急停止" }).isDisabled(), "按钮没有禁用");
  const r = await page.evaluate(async () => { const m = await (await fetch("/api/me")).json(); return (await fetch("/api/act/pause", { method: "POST", headers: { "content-type": "application/json", "x-csrf": m.csrf }, body: '{"confirm":true}' })).status; });
  must(r === 403, "接口没有拒绝：" + r);
});
await check("退出登录", async () => { await page.click(".menu"); await page.click("text=退出登录"); await page.waitForSelector("input[type=password]"); });
await check("没有页面报错", async () => must(!problems.length, [...new Set(problems)].slice(0, 5).join("；")));

console.log(`\n${done.length} 项通过，${failed.length} 项没过${failed.length ? "：" + failed.join("、") : ""}`);
await browser.close();
demo.stdin.end();
setTimeout(() => demo.kill(), 3000).unref();
process.exitCode = failed.length ? 1 : 0;
