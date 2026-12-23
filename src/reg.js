import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { t, has, stripErr } from "./i18n.js";
import { ic } from "./icons.js";
import { esc, toast } from "./ui.js";

const STEPS = {
  register: [
    "open-signup", "signup-form", "await-email", "open-link",
    "complete-signup", "back-to-authorize", "confirm-authorize", "done",
  ],
  login: ["confirm-authorize", "done"],
  observe: [],
};

const PAGE_KEYS = {
  "zai-signup": "signup",
  "zai-auth": "zaiAuth",
  "zai-authorize": "zaiAuthorize",
  "zai-other": "zaiOther",
  "bigmodel-login": "bigmodel",
  "zcode-bridge": "bridge",
  other: "other",
};

const MAX_LOGS = 200;

const LINK_POLL_MS = 3000;
const LINK_POLL_TRIES = 30; 
const LINK_MAX_AUTO = 3;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

let S = null;
let drawer = null;
let modal = null;
let modalKind = null;
let linkBusy = false;

let onSkip = null;
export function setRegSkip(fn) {
  onSkip = fn;
}

/// 驱动报错 / 登录窗被关时的钩子：批量模式靠它把「这一号没走完」接住，
/// 去做自动重试或记失败（见 mbox.js 的 mboxOnFailed）。返回 true = 批量已接住。
let onFail = null;
export function setRegFail(fn) {
  onFail = fn;
}

function tr(group, key, params) {
  const k = `${group}.${key}`;
  return has(k) ? t(k, params) : `${key}`;
}

function nowLabel() {
  const d = new Date();
  const p = (n) => String(n).padStart(2, "0");
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

function stepsFor(mode) {
  return STEPS[mode] || STEPS.login;
}

export function regActive() {
  return !!S;
}

export function regStart(mode, provider) {
  S = {
    mode,
    provider,
    phase: "",
    note: "",
    logs: [],
    closed: false,
    failed: false,
    startedAt: Date.now(),
    signupEmail: "",
    batchEmail: "",
    linkAuto: 0,
    submittedAt: 0,
  };
  linkBusy = false;
  pushLog("info", "connected", provider);
  render();
}

export function regBatchSet(email) {
  if (S) S.batchEmail = email || "";
}

export function regClose() {
  closeModal();
  S = null;
  document.body.classList.remove("reg-open");
  if (drawer) {
    drawer.remove();
    drawer = null;
  }
}

export function regEvent(ev) {
  if (!S || !ev || typeof ev !== "object") return;
  switch (ev.kind) {
    case "ready":
      pushLog("info", "connected", ev.provider || S.provider);
      break;
    case "page":
      pushLog("info", "page", tr("reg.page", PAGE_KEYS[ev.page] || "other"));
      break;
    case "phase":
      S.phase = ev.phase;
      // 这两个 phase 是驱动主动报的「走不动了」，状态灯要跟着变红，
      // 不能停在「进行中」。
      if (ev.phase === "unsupported" || ev.phase === "back-failed") S.failed = true;
      break;
    case "note":
      S.note = !ev.code || ev.code === "clear" ? "" : tr("reg.note", ev.code, { a: ev.a });
      break;
    case "ask":
      if (S.batchEmail) {
        if (ev.ask === "signup") autoSignup();
        else autoFetchLink();
      } else if (ev.ask === "link") {
        autoFetchLink();
      } else {
        openAsk(ev.ask);
      }
      break;
    case "log":
      if (ev.code === "submitted") S.submittedAt = Date.now();
      pushLog(ev.level || "info", ev.code, ev.a, ev.b);
      break;
    // 驱动的 fail() 发的是 kind:"error"。以前没有这个分支，整条被 default 吞掉 ——
    // navStuck / backToAuthorize 报的失败在界面上一个字都看不见。
    case "error":
      S.failed = true;
      // 注意是 "error" 不是 "err" —— `.drw-line.error` 才是红的那条。
      pushLog("error", ev.code || "driverError", ev.a, ev.b);
      if (onFail) onFail({ kind: "error", code: ev.code || "driverError", note: ev.a || "" });
      break;
    case "closed":
      S.closed = true;
      S.note = "";
      pushLog("warn", "windowClosed");
      // 窗口没了 = 这号流程到此为止。批量模式下要接住推进（重试 / 记失败），
      // 否则 b.current 一直占着，整批卡死。非批量（手动登录）没有钩子，不受影响。
      if (onFail) onFail({ kind: "closed", code: "windowClosed", note: "" });
      break;
    default:
      return;
  }
  render();
}

function pushLog(level, code, a, b) {
  if (!S) return;
  const text = tr("reg.log", code, { a: a || "", b: b || "" });
  S.logs.push({ level, text, at: nowLabel() });
  if (S.logs.length > MAX_LOGS) S.logs.splice(0, S.logs.length - MAX_LOGS);
}

async function autoSignup() {
  const email = S && S.batchEmail;
  if (!email) return;
  try {
    const r = await invoke("pool_get", { email });
    S.signupEmail = r.email;
    await invoke("reg_input", {
      ask: "signup",
      value: { name: randName(), email: r.email, password: r.password },
    });
    pushLog("info", "batchSignup", r.email);
  } catch (e) {
    pushLog("warn", "batchSignupFail", stripErr(e));
  }
  render();
}

function pickLink(links) {
  const verify = links.find((u) => /verify|token=|confirm|activ|signup/i.test(u));
  return verify || links[0] || "";
}

function isCredentialError(msg) {
  return /invalid_grant|AADSTS70000|AADSTS70008|AADSTS50173|AADSTS7000215/i.test(String(msg || ""));
}

async function autoFetchLink() {
  if (!S || linkBusy) return;
  const email = S.signupEmail;
  if (!email) return startManualLink("noEmail");
  if (S.linkAuto >= LINK_MAX_AUTO) return startManualLink("loop");

  linkBusy = true;
  pushLog("info", "fetchLinkStart", email);
  render();

  const anchor = S.submittedAt || S.startedAt || Date.now();
  const sinceMs = anchor - 60_000;

  let link = "";
  let fail = "";
  let info = "";
  for (let i = 0; i < LINK_POLL_TRIES && !S.closed; i++) {
    try {
      const r = await invoke("reg_fetch_link", { email, limit: 15, since: sinceMs });
      const links = (r && r.links) || [];
      if (links.length) {
        link = pickLink(links);
        break;
      }
      const n = Number(r && r.scanned) || 0;
      const subj = String((r && r.newestSubject) || "").trim();
      info = subj ? t("reg.linkNewest", { n, s: subj }) : t("reg.linkEmptyBox", { n });
      fail = "";
    } catch (e) {
      fail = stripErr(e);
      pushLog("warn", "fetchLinkErr", fail);
      if (isCredentialError(fail)) {
        toast(t("reg.linkDead"), "err", fail);
        if (onSkip) onSkip();
        return;
      }
      break;
    }
    pushLog("info", "fetchLinkPolling", String(Math.round(((i + 1) * LINK_POLL_MS) / 1000)), String(i + 1));
    render();
    await sleep(LINK_POLL_MS);
  }
  linkBusy = false;

  if (!link) return startManualLink(fail || info || "timeout");

  S.linkAuto += 1;
  try {
    await invoke("reg_input", { ask: "link", value: link });
    pushLog("ok", "fetchLinkFound", link);
  } catch (e) {
    pushLog("warn", "fetchLinkPushFail", stripErr(e));
    startManualLink("pushFail");
  }
  render();
}

function startManualLink(reason) {
  if (!S) return;
  if (modalKind === "link") return; 
  if (reason) pushLog("warn", "fetchLinkManual", reason);
  render();
  openAsk("link");
}

function modeLabel(mode) {
  return tr("reg.mode", mode);
}

function ensureDrawer() {
  if (!drawer) {
    drawer = document.createElement("aside");
    drawer.className = "drw";
    document.body.appendChild(drawer);
  }
  return drawer;
}

function statusOf() {
  if (S.closed) return { key: "closed", cls: "off" };
  if (S.failed) return { key: "attention", cls: "warn" };
  if (S.phase === "done") return { key: "done", cls: "ok" };
  return { key: "live", cls: "run" };
}

function stepState(step) {
  const list = stepsFor(S.mode);
  const cur = list.indexOf(S.phase);
  const idx = list.indexOf(step);
  if (cur < 0) return "";
  if (idx < cur) return "done";
  if (idx === cur) return "cur";
  return "";
}

function render() {
  if (!S) return;
  const root = ensureDrawer();
  document.body.classList.add("reg-open");
  const list = stepsFor(S.mode);
  const status = statusOf();

  const stepsHtml = list.length
    ? `<div class="drw-steps">${list.map((s) => `
        <span class="drw-step ${stepState(s)}"><i></i>${esc(tr("reg.step", s))}</span>`).join("")}</div>`
    : "";

  const logsHtml = S.logs.map((l) => `
    <div class="drw-line ${esc(l.level)}">
      <span class="at">${esc(l.at)}</span>
      <span class="tx">${esc(l.text)}</span>
    </div>`).join("");

  root.innerHTML = `
    <div class="drw-h">
      <span class="dot ${status.cls}"></span>
      <span class="drw-title">${esc(t("reg.title"))} · ${esc(modeLabel(S.mode))}</span>
      <span class="chip new">${esc(S.provider || "")}</span>
      <span class="spacer"></span>
      <span class="drw-status ${status.cls}">${esc(tr("reg.status", status.key))}</span>
      <button class="iconbtn" data-act="close" title="${esc(t("reg.btn.close"))}" style="color:var(--ink-2)">${ic("x", 14)}</button>
    </div>
    <div class="bar" style="border-bottom:1px solid var(--line);padding:9px 14px;gap:6px">
      ${S.mode === "register" ? "" : `<button class="btn sm" data-act="to-register">${ic("userPlus", 12)} ${esc(t("reg.btn.toRegister"))}</button>`}
      <button class="btn sm" data-act="reveal">${ic("play", 12)} ${esc(t("reg.btn.reveal"))}</button>
      <button class="btn sm" data-act="retry">${ic("refresh", 12)} ${esc(t("reg.btn.retry"))}</button>
      ${S.batchEmail ? `<button class="btn sm" data-act="skip">${ic("x", 12)} ${esc(t("reg.btn.skip"))}</button>` : ""}
    </div>
    ${S.note ? `<div class="drw-note">${ic("alert", 14)}<span>${esc(S.note)}</span></div>` : ""}
    ${stepsHtml}
    <div class="drw-log" id="reg-log">${logsHtml || `<div class="drw-line"><span class="tx" style="color:var(--ink-3)">${esc(t("reg.waiting"))}</span></div>`}</div>
    ${S.closed ? `<div style="padding:14px"><button class="btn g" data-act="close">${esc(t("reg.btn.close"))}</button></div>` : ""}
  `;

  const log = root.querySelector("#reg-log");
  if (log) log.scrollTop = log.scrollHeight;

  root.querySelectorAll("[data-act]").forEach((b) => {
    b.addEventListener("click", () => onAction(b.dataset.act));
  });
}

async function onAction(act) {
  if (act === "close") return regClose();
  try {
    if (act === "reveal") await invoke("reg_action", { action: "reveal" });
    else if (act === "retry") {
      S.failed = false;
      await invoke("reg_action", { action: "retry" });
    } else if (act === "skip") {
      if (onSkip) onSkip();
      return; 
    } else if (act === "to-register") {
      const m = await invoke("reg_set_mode", { mode: "register" });
      S.mode = m;
      S.note = "";
      S.logs.push({ level: "info", text: tr("reg.log", "modeSwitch", { a: modeLabel(m) }), at: nowLabel() });
    }
  } catch (e) {
    toast(String(e).replace(/^[a-z_]+:/, ""), "err");
  }
  render();
}

function closeModal() {
  if (modal) {
    modal.remove();
    modal = null;
  }
  modalKind = null;
}

function field(id, label, type, placeholder, extra = "") {
  return `
    <label class="fld">
      <span>${esc(label)}</span>
      <input id="${id}" class="inp" type="${type}" placeholder="${esc(placeholder)}"
        autocomplete="off" spellcheck="false" ${extra}>
    </label>`;
}

function randName() {
  const A = "abcdefghijklmnopqrstuvwxyz";
  let s = "";
  for (let i = 0; i < 6; i++) s += A[Math.floor(Math.random() * A.length)];
  return s;
}

async function importAccounts(mask) {
  const err = mask.querySelector(".errline");
  const btn = mask.querySelector(".reg-import-btn");
  const sel = mask.querySelector(".reg-acct");
  btn.disabled = true;
  try {
    const r = await invoke("pool_list");
    const list = ((r && r.accounts) || []).filter((a) => a.status !== "verified");
    if (!list.length) {
      err.textContent = t("mb.nothingToVerify");
      return;
    }
    err.textContent = "";
    sel.innerHTML = list
      .map((a) => `<option value="${esc(a.email)}">${esc(a.email)}</option>`)
      .join("");
    sel.hidden = false;
    sel.onchange = () => fillFromPool(mask, sel.value);
    fillFromPool(mask, list[0].email);
  } catch (e) {
    err.textContent = stripErr(e);
  } finally {
    btn.disabled = false;
  }
}

async function fillFromPool(mask, email) {
  try {
    const r = await invoke("pool_get", { email });
    const em = mask.querySelector("#reg-email");
    const pw = mask.querySelector("#reg-pw");
    if (em) em.value = r.email || "";
    if (pw) pw.value = r.password || "";
  } catch (e) {
    const err = mask.querySelector(".errline");
    if (err) err.textContent = stripErr(e);
  }
}

function openAsk(kind) {
  closeModal();
  modalKind = kind;
  const isSignup = kind === "signup";
  const mask = document.createElement("div");
  mask.className = "ov reg bottom";
  mask.innerHTML = `
    <div class="sheet" role="dialog" aria-modal="true">
      <div class="grabber"></div>
      <div class="mhead">${ic(isSignup ? "userPlus" : "mail", 16)} <span>${esc(tr("reg.ask", `${kind}.label`))}</span></div>
      <div class="mbody">
        <div class="mnote" style="margin-bottom:14px">${esc(tr("reg.ask", `${kind}.hint`))}</div>
        ${isSignup
          ? `<div class="importrow">
               <button type="button" class="btn sm reg-import-btn">${ic("import", 13)} ${esc(t("reg.ask.signup.import"))}</button>
               <select class="inp reg-acct" hidden></select>
             </div>`
            + field("reg-name", t("reg.ask.signup.name"), "text", t("reg.ask.signup.namePh"))
            + field("reg-email", t("reg.ask.signup.email"), "email", t("reg.ask.signup.emailPh"))
            + field("reg-pw", t("reg.ask.signup.password"), "password", t("reg.ask.signup.passwordPh"))
          : `<label class="fld">
               <span>${esc(t("reg.ask.link.ph"))}</span>
               <textarea id="reg-link" class="inp" rows="3"
                 placeholder="${esc(t("reg.ask.link.ph"))}" spellcheck="false"></textarea>
             </label>`}
        <div class="errline"></div>
      </div>
      <div class="mfoot">
        <button class="btn g reg-cancel">${esc(t("common.cancel"))}</button>
        <button class="btn p reg-go">${ic("check", 14)} ${esc(t("reg.ask.submit"))}</button>
      </div>
    </div>`;
  document.body.appendChild(mask);
  modal = mask;

  if (isSignup) {
    const nameEl = mask.querySelector("#reg-name");
    if (nameEl && !nameEl.value) nameEl.value = randName();
    const importBtn = mask.querySelector(".reg-import-btn");
    if (importBtn) importBtn.addEventListener("click", () => importAccounts(mask));
  }

  const err = mask.querySelector(".errline");
  const close = () => { closeModal(); };
  mask.addEventListener("click", (e) => { if (e.target === mask) close(); });
  mask.querySelector(".reg-cancel").addEventListener("click", close);

  const first = mask.querySelector("input, textarea");
  if (first) first.focus();

  const submit = async () => {
    let value;
    if (isSignup) {
      const name = mask.querySelector("#reg-name").value.trim();
      const email = mask.querySelector("#reg-email").value.trim();
      const password = mask.querySelector("#reg-pw").value;
      if (!/^[^\s@]+@[^\s@]+\.[^\s@]{2,}$/.test(email)) return (err.textContent = t("reg.err.email"));
      if (password.length < 6) return (err.textContent = t("reg.err.password"));
      S.signupEmail = email;
      value = { name, email, password };
    } else {
      const link = mask.querySelector("#reg-link").value.trim();
      if (!/^https?:\/\//i.test(link)) return (err.textContent = t("reg.err.link"));
      S.linkAuto = LINK_MAX_AUTO;
      value = link;
    }
    const go = mask.querySelector(".reg-go");
    go.disabled = true;
    try {
      await invoke("reg_input", { ask: kind, value });
      closeModal();
      pushLog("info", isSignup ? "submittedSignup" : "submittedLink");
      render();
      if (drawer) drawer.scrollIntoView({ block: "end" });
    } catch (e) {
      err.textContent = String(e).replace(/^[a-z_]+:/, "");
      go.disabled = false;
    }
  };
  mask.querySelector(".reg-go").addEventListener("click", submit);
  mask.addEventListener("keydown", (e) => {
    if (e.key === "Escape") close();
    if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) submit();
    else if (e.key === "Enter" && !isSignup) submit();
  });
}

listen("reg://event", (ev) => regEvent(ev.payload)).catch(() => {});
