# AGENTS.md

Z·POOL（zcode-pool）：基于 Tauri 2 的桌面工具，管理 ZCode / Z.ai 多账号池、Outlook 邮箱池与额度，并对外提供带 Web 管理台的本地 proxy 网关（Anthropic 协议，默认 `127.0.0.1:8899`）。

## 目录结构

- `src/` — 前端（vanilla JS + Vite，无框架、无构建期 TypeScript）；`locales/` 为 i18n 词条
- `src-tauri/src/` — Rust 后端：`lib.rs` 是 Tauri command 入口，功能模块按文件拆分：
  - `gateway.rs` 反代网关 + 管理台 HTTP 服务（约 2700 行，改动前先看相关段）
  - `store.rs` 数据目录 / 账号 / 设置读写（`Paths` 是入口）
  - `pool.rs` 账号池切换、`oauth.rs` 登录、`quota.rs` 额度、`claim.rs` 套餐领取、`driver.rs` + `driver/zpool-driver.js` 网页驱动、`zcrypto.rs` 凭据加密、`prompt.rs` 注入给上游的请求前缀
- `src-tauri/assets/*.html` — Web 管理台页面（`proxy.html` / `chat.html` / `mint.html`），改动后**无需重编译**
- `scripts/` — `dist.mjs`（发布打包）、`check-i18n-keys.mjs`（词条一致性检查）
- `src-tauri/tests/driver/harness.mjs` — zpool-driver.js 的 Node 桩测试

## 常用命令

```bash
npm install
npm run dev            # vite 开发（端口 5173，strictPort）
npm run build          # 前端构建
npm run tauri dev      # 桌面端开发
npm run dist           # 打包便携版 + 安装包（会先校验三处版本号一致）
npm run check:i18n     # 检查 zh/en 词条 key 是否一致（改 i18n 后必跑）

node src-tauri/tests/driver/harness.mjs   # driver.js 逻辑测试
cargo test --manifest-path src-tauri/Cargo.toml   # Rust 单元测试（lib.rs 内有 mod tests）
```

没有配置 lint / typecheck。

## 硬约束（改代码前先读这里）

1. **i18n 双语同步**：`src/locales/zh.js` 与 `en.js` 的 key 必须一一对应，加/改词条两处都改，跑 `npm run check:i18n` 验证。README 也是中英双份（`README.md` / `README.en.md`），文案改动需同步。
2. **三处版本号必须一致**：`package.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml` 的 `version`。`npm run dist` 会校验；发布时 bump 三处 + 打 `v*` tag（CI：`.github/workflows/release.yml` 按 tag 出 Windows/nsis、macOS/universal dmg、Linux deb/AppImage）。Windows 用 GNU 工具链 `stable-x86_64-pc-windows-gnu`。
3. **管理台页面热更新机制**：`gateway.rs` 的 `page()` 优先从磁盘 web 目录（`ZPOOL_WEB_DIR` 等）读 `assets/` 下的 html，找不到才用 `include_str!` 内嵌副本——所以改 html 免重编译；但改了 `gateway.rs` 逻辑就要重编译。
4. **鉴权规则**：回环（127.0.0.1）免 Key，外部访问必须带 API Key；监听地址切到局域网时至少要有 1 个 Key 才允许启动监听。改鉴权逻辑别破坏这条。
5. **本地数据**：全部在 `~/.zcode-pool/`（账号、设置、额度缓存）；ZCode 登录态在 `~/.zcode/v2/`。`mail.json` 明文存邮箱凭据——永远不要把它或其内容写进仓库。
6. **选号/模型策略**常量在 `gateway.rs` 顶部（`POLICY_*`、`MODEL_*`、`DISABLE_AFTER` 等），改动注意与设置页 UI（`proxy.html` + 前端 `main.js` 的 `relay` 状态）一致。

## 代码约定

- 提交信息：中文 conventional commits（`feat(relay): …` / `fix(proxy): …` / `chore(release): v0.x.x`），release 提交只写本版改动。
- Rust：功能按模块文件拆，`pub` 面尽量小；日志走 `flowlog::log`（落运行日志流水），不是 eprintln。
- 前端：无框架无打包期 TS，ESM 直写；UI 文案一律走 `i18n.js` 的 `t(key, params)`，不硬编码中文。
- 注释语言：代码注释中文为主。

## Gotchas

- 取码（`/mint`）链路 2026-09 已下线（上游关了模型请求的验证码校验），`main.js` 里 `syncMintFrame` 是刻意留空壳；别恢复除非上游改回去（`gateway.rs` 的 `handle_external` 有对应注释）。
- 额度 5 分钟缓存（`QUOTA_TTL_MS`）、探测 90s 一次（`PROBE_EVERY_MS`）——调吞吐/轮询类功能时注意这些节奏常量。
- `zpool-driver.js` 是注入到 Z.ai 网页的 IIFE，只靠 `window/document/sessionStorage/location` 存活，改逻辑时用 `node src-tauri/tests/driver/harness.mjs` 的桩验证，不要手工假设浏览器行为（桩里 timer id 从 1 起、哨兵 URL 不改页面地址、tick 跑在微任务里要 `drive()` 推——这三点都是真浏览器语义）。
- gateway 端口偶发回落 8899 的历史 bug 已修（v0.2.2），改端口逻辑时留意 `DEFAULT_PORT` 与 settings 持久化的优先级。
- **粘性代理（Resin）坑**：`stickypx.rs` 的 CONNECT 隧道**只能带标准 `Proxy-Authorization` 头**——Resin 见到自造的 `Proxy-Authentication` 头会回 502（冷隧道 15~30s 后）。Resin 对**新身份的首个 CONNECT 偶发 502**、重试即稳，别把首次 502 当成凭据错。ureq 走 Resin 的 socks5 需要 `Cargo.toml` 开 `ureq/socks-proxy` 特征（账号侧 quota/claim/gateway 直连 Resin 用），否则报 `SOCKS feature disabled`。Resin 冷隧道慢：账号侧直连分支超时已放大到 90s/240s。
- **登录/注册流程的粘性接法**（`lib.rs` `oauth_begin_impl`）：**先开窗显示本机加载页 → 后台跑 init → 成功后 `navigate` 到授权页**，WKWebView 在新导航 commit 前一直显示旧页，所以全程无白屏；init 失败在窗口内换错误页，「重试」走 `zpool-retry://` 哨兵由 `on_navigation` 截获。加载/错误页粘性开时由**转发器自己 serve**（`http://127.0.0.1:<port>/loading` 与 `/error?e=…`，`PageHandler` 在 lib.rs 闭包里；回收转发器前要给页面留几秒加载时间），粘性关时才用 `data:` 页——那需要 tauri 的 `webview-data-url` feature（Cargo.toml 已开，没开会报 `invalid window url`）。流程的 Rust 请求（init/poll/exchange/落库）与窗口**都走同一个本机转发器**（`stickypx::flow_proxy`），重试/120s 总预算只在转发器一处；转发器还会预开到 init 目标 `zcode.z.ai:443` 的隧道（`parked` 槽，init 秒回、身份提前热）。隧道每轮（DNS→连→握手）跑在临时线程里、调用方按剩余预算 `recv_timeout`——Resin 会把握手挂死（不响应也不关），socket 超时之外必须再兜一层线程级截止；**故意没有冷锁**，之前持锁线程一卡能把整条流程饿死几分钟。**账号 id = flow UUID**（`persist_oauth_account`），注册窗口与账号日后 API 流量共用同一个 Resin 身份。`oauth_begin_impl` 故意是同步 fn——错误页重试会再调它，async fn 递归会让 rustc 把 future 判成 `!Send`。driver 对本机页（`data:` / `127.0.0.1`）直接早退；`CFG.return_url` 为空时 driver 落地授权页自己记下并持久化到 sessionStorage。
