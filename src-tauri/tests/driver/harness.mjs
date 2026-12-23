// 把 zpool-driver.js 塞进一套最小的桩里跑，验证「回到授权页」的重试逻辑。
//
// 驱动是个 IIFE，靠 window / document / sessionStorage / location 活着。
// 这里不装真浏览器，只给它够用的假环境：
//   - location.href 可写，写入即记一笔（navTo 就是干这个的）
//   - sessionStorage 是普通对象（跨同 tab 导航存活，所以 backTries 能带过去）
//   - onAuthorizePage() 的判定被桩掉：landOnTry = 第几跳之后才出现授权页
//
// 跑法：node src-tauri/tests/driver/harness.mjs
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

// 驱动本体在 src/driver/zpool-driver.js（Tauri 运行时 include_str! 进二进制）。
// 可用 ZPOOL_DRIVER_SRC 指到别的副本（调试时打桩用）。
const SRC_PATH = process.env.ZPOOL_DRIVER_SRC || fileURLToPath(new URL("../../src/driver/zpool-driver.js", import.meta.url));
const SRC = readFileSync(SRC_PATH, "utf8");
const DEFAULT_RETURN_URL = "https://chat.z.ai/api/oauth/authorize?client_id=c&state=s";

function host(u) { try { return new URL(u).hostname; } catch { return ""; } }
function path(u) { try { return new URL(u).pathname; } catch { return ""; } }
function search(u) { try { return new URL(u).search; } catch { return ""; } }

// `returnUrl`：注入 CFG.return_url（传 "" 模拟「先开窗后导航」——建窗时还不知道授权地址）。
// `seed`：预置 sessionStorage（模拟上一跳已经记下状态的同 tab 导航）。
export function run({ landOnTry, mode = "register", returnUrl = DEFAULT_RETURN_URL, seed = {} }) {
  const navs = [];
  const events = [];
  const store = { ...seed };
  let onAuth = false;

  const loc = {
    _href: "https://chat.z.ai/auth?action=signup",
    get href() { return this._href; },
    // 哨兵 URL（zpool-driver://…）是 driver 给宿主发消息：真机里 on_navigation 返回 false
    // 取消导航、页面地址不变；这里只记一笔，不改 _href。其余写入才算真跳转。
    set href(v) {
      navs.push(v);
      if (!String(v).startsWith("zpool-driver://")) this._href = v;
    },
    get hostname() { return host(this._href); },
    get pathname() { return path(this._href); },
    get search() { return search(this._href); },
    get protocol() { try { return new URL(this._href).protocol; } catch { return ""; } },
  };

  const doc = {
    readyState: "complete",
    body: { innerHTML: "", innerText: "", offsetParent: {} },
    documentElement: { lang: "zh" },
    querySelectorAll: () => [],
    querySelector: () => null,
    addEventListener() {},
    removeEventListener() {},
    createElement: () => ({ style: {}, appendChild() {} }),
  };

  const timers = [];
  let now = 1_000_000;

  const win = {
    location: loc,
    document: doc,
    sessionStorage: {
      getItem: (k) => (k in store ? store[k] : null),
      setItem: (k, v) => { store[k] = String(v); },
      removeItem: (k) => { delete store[k]; },
    },
    readyState: "complete",
    URLSearchParams: globalThis.URLSearchParams,
    URL: globalThis.URL,
    // timer id 从 1 起（真浏览器就是这样）：driver 初始 S.timer/retryTimer 为 0，
    // clearTimeout(0) 必须是空操作，否则会误杀 0 号定时器（flush 复位那条）
    setTimeout: (fn, ms) => { const t = { fn, at: now + (ms || 0), dead: false }; timers.push(t); return timers.length; },
    clearTimeout: (id) => { if (id >= 1 && timers[id - 1]) timers[id - 1].dead = true; },
    setInterval: () => 0,
    clearInterval: () => {},
    addEventListener() {},
    removeEventListener() {},
    getComputedStyle: () => ({ display: "block" }),
    Date: { now: () => now },
    console,
    JSON, Math, String, Number, Boolean, Array, Object, RegExp, Error, Promise,
    encodeURIComponent, decodeURIComponent,
  };
  win.window = win;
  win.self = win;
  win.globalThis = win;
  win.top = win;
  win.__ZPOOL_CFG = {
    mode: mode,
    provider: "zai",
    return_url: returnUrl,
    auto: mode === "register",
  };

  // 装环境 → 跑驱动
  const g = win;
  const fn = new Function(
    "window", "document", "sessionStorage", "location", "setTimeout", "clearTimeout",
    "setInterval", "clearInterval", "getComputedStyle", "Date", "URL", "URLSearchParams",
    "console", "navigator",
    SRC
  );

  const sent = [];
  g.__zpoolHook = (u) => sent.push(u);

  // 驱动发事件走的是 go("zpool-driver://msg?...")，也就是写 location.href。
  // 所以 navs 里混着两类：msg 和真跳转。分开。
  fn(
    win, doc, win.sessionStorage, loc,
    win.setTimeout, win.clearTimeout, win.setInterval, win.clearInterval,
    win.getComputedStyle, win.Date, win.URL, win.URLSearchParams,
    console, { userAgent: "test" }
  );

  const z = win.__zpool;
  if (!z) throw new Error("驱动没挂上 window.__zpool");

  // 直接推进定时器，模拟 tick 循环。
  function pump(steps) {
    for (let i = 0; i < steps; i++) {
      const due = timers
        .filter((t) => !t.dead && t.at <= now)
        .sort((a, b) => a.at - b.at)[0];
      if (!due) { now += 1000; continue; }
      due.dead = true;
      now = due.at;
      try { due.fn(); } catch (e) { /* 桩不全的地方让它炸着看 */ }
    }
  }

  return { win, z, loc, navs, timers, store, pump, setNow: (v) => { now = v; }, getNow: () => now, setOnAuth: (v) => { onAuth = v; }, getOnAuth: () => onAuth };
}

// ---------------------------------------------------------------------------
// 自测：node src-tauri/tests/driver/harness.mjs
// ---------------------------------------------------------------------------
const driverMsgs = (h) => h.navs.filter((u) => String(u).startsWith("zpool-driver://"));

// tick 挂在 Promise.resolve().then(tick) 微任务里：每推一步定时器就要排空一次微任务，
// 否则同步 pump 永远跑不到 tick 本体。
async function drive(h, steps) {
  for (let i = 0; i < steps; i++) {
    h.pump(1);
    await new Promise((r) => setImmediate(r));
  }
}

async function test(name, fn) {
  try {
    await fn();
    console.log(`ok   ${name}`);
  } catch (e) {
    console.error(`FAIL ${name}\n     ${e && e.stack ? e.stack : e}`);
    process.exitCode = 1;
  }
}

await test("data: 页（加载页 / 错误页）driver 不介入、不上报", async () => {
  // observe 模式：driver 只上报不动作，免得 register 模式下它自己 navTo 后把桩环境停掉
  const h = run({ landOnTry: 1, mode: "observe" });
  h.loc.href = "data:text/html,%3Chtml%3E%3Cbody%3Eloading%3C/body%3E%3C/html%3E";
  const before = driverMsgs(h).length;
  // 直接推一轮 tick（证明「跑到了但提前退出」，而不是根本没跑到），再让定时器循环跑几轮
  await h.z._test.tick();
  await drive(h, 6);
  const after = driverMsgs(h);
  if (after.length !== before) throw new Error(`data: 页上 driver 发了消息: ${after.slice(before).join(" | ")}`);
  if (h.z.state.page !== "") throw new Error(`data: 页不该被识别成页面: ${h.z.state.page}`);
  if (h.z.state.diagSent) throw new Error("data: 页上不该走到 diag 上报");
  // 对照：同一环境换到真页面，tick 就要正常识别并上报（消息经 160ms 的 flush 定时器出门，要推几步）
  h.loc.href = "https://chat.z.ai/auth?action=signup";
  await h.z._test.tick();
  if (h.z.state.page !== "zai-signup") throw new Error(`真页面应被识别，实际: ${h.z.state.page}`);
  if (!h.z.state.diagSent) throw new Error("真页面上应走到 diag 上报");
  await drive(h, 4);
  if (driverMsgs(h).length === before) throw new Error("对照失败：真页面上 driver 也没发消息");
});

await test("CFG.return_url 为空时，落地授权页自己记下「回到授权页」的目标", async () => {
  const auth = "https://chat.z.ai/api/oauth/authorize?client_id=c&state=s";
  const h = run({ landOnTry: 1, mode: "register", returnUrl: "" });
  h.loc.href = auth;
  await drive(h, 4);
  if (h.z.state.returnUrl !== auth) throw new Error(`应记下授权页地址，实际: ${h.z.state.returnUrl}`);
  const saved = JSON.parse(h.store[Object.keys(h.store)[0]] || "{}");
  if (saved.returnUrl !== auth) throw new Error("returnUrl 没持久化到 sessionStorage，跨导航会丢");
});

await test("记下的 returnUrl 跨导航带得过去（新文档 restore 到）", async () => {
  const auth = "https://chat.z.ai/api/oauth/authorize?client_id=c&state=s";
  const first = run({ landOnTry: 1, mode: "register", returnUrl: "" });
  first.loc.href = auth;
  await drive(first, 4);
  // 模拟跳去注册页：同一 tab、同一 sessionStorage、新文档、CFG 仍无 return_url
  const second = run({ landOnTry: 1, mode: "register", returnUrl: "", seed: first.store });
  second.loc.href = "https://chat.z.ai/auth?action=signup";
  if (second.z.state.returnUrl !== auth) throw new Error(`restore 后应沿用记下的地址，实际: ${second.z.state.returnUrl}`);
});

await test("CFG.return_url 给了就以 CFG 为准（老流程不变）", async () => {
  const h = run({ landOnTry: 1, mode: "register" });
  h.loc.href = "https://chat.z.ai/auth?action=signup";
  await drive(h, 4);
  if (h.z.state.returnUrl !== DEFAULT_RETURN_URL) throw new Error(`CFG.return_url 应优先，实际: ${h.z.state.returnUrl}`);
});

await test("「回到授权页」照旧能导航到记下的授权页", async () => {
  const auth = "https://chat.z.ai/api/oauth/authorize?client_id=c&state=s";
  const first = run({ landOnTry: 1, mode: "register", returnUrl: "" });
  first.loc.href = auth;
  await drive(first, 4);
  const h = run({ landOnTry: 1, mode: "register", returnUrl: "", seed: first.store });
  h.loc.href = "https://chat.z.ai/auth?action=signup";
  h.setOnAuth(true);
  const navsBefore = h.navs.length;
  const p = h.z._test.back();
  await drive(h, 6);
  void p;
  const went = h.navs.slice(navsBefore).some((u) => String(u).startsWith(auth));
  if (!went) throw new Error(`backToAuthorize 没跳回授权页，navs=${JSON.stringify(h.navs.slice(navsBefore))}`);
});

// ---------------------------------------------------------------------------
// 授权入口的识别：上游把未登录的 /api/oauth/authorize 一律 302 到带全 OAuth 参数的
// /auth?response_type=code&client_id=…（运行日志里 zai-authorize 一次都没出现过）。
// 只认 zai-authorize 的话 returnUrl 永远是空，注册做完就报「缺少授权页地址」硬停。
// ---------------------------------------------------------------------------
const OAUTH_AUTH_URL = "https://chat.z.ai/auth?response_type=code&client_id=client_P8X5&redirect_uri=https%3A%2F%2Fzcode.z.ai%2Fapi%2Fv1%2Foauth%2Fcli%2Fcallback%2Fzai&state=71";

await test("带 OAuth 参数的 /auth 登录页是授权续接入口：要记成 returnUrl", async () => {
  const h = run({ landOnTry: 1, mode: "register", returnUrl: "" });
  h.loc.href = OAUTH_AUTH_URL;
  await drive(h, 4);
  if (h.z.state.returnUrl !== OAUTH_AUTH_URL) {
    throw new Error(`应记下带参数的登录页地址，实际: ${h.z.state.returnUrl}`);
  }
  const saved = JSON.parse(h.store[Object.keys(h.store)[0]] || "{}");
  if (saved.returnUrl !== OAUTH_AUTH_URL) throw new Error("returnUrl 没持久化到 sessionStorage");
});

await test("不带 OAuth 参数的 /auth、注册页不是授权入口：不记", async () => {
  for (const url of ["https://chat.z.ai/auth", "https://chat.z.ai/auth?action=signup"]) {
    const h = run({ landOnTry: 1, mode: "register", returnUrl: "" });
    h.loc.href = url;
    await drive(h, 4);
    if (h.z.state.returnUrl) throw new Error(`${url} 不该被记成授权入口，实际记了: ${h.z.state.returnUrl}`);
  }
});

await test("真没记到授权地址：不硬停，兜底回 /auth 重新续接", async () => {
  // 全新 sessionStorage、CFG.return_url 为空、直接落在注册页——任何入口都没经过
  const h = run({ landOnTry: 1, mode: "register", returnUrl: "" });
  h.loc.href = "https://chat.z.ai/auth?action=signup";
  await drive(h, 2);
  if (h.z.state.returnUrl) throw new Error("前置条件不成立：这里本该没记到地址");
  const navsBefore = h.navs.length;
  const p = h.z._test.back();
  // back() 里有 sleep(300)，navTo 里还有 setTimeout(80)：桩的时钟只在「推进到期定时器」
  // 时走，所以要多推几步才轮到真正写 location.href 的那一跳
  await drive(h, 14);
  void p;
  if (h.z.state.stopped) throw new Error("没记到地址不该 S.stopped 硬停（窗口会挂到 5 分钟超时）");
  const went = h.navs.slice(navsBefore).some((u) => String(u).startsWith("https://chat.z.ai/auth"));
  if (!went) throw new Error(`应兜底跳回 /auth，navs=${JSON.stringify(h.navs.slice(navsBefore))}`);
  if (h.z.state.backTries !== 1) throw new Error(`backTries 应已推进，实际: ${h.z.state.backTries}`);
});
