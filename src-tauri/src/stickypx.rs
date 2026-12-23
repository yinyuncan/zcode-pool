//! 粘性代理（Resin）：一个账号匹配一个出口 IP。
//!
//! Resin 用 `平台.账号` 的认证用户名识别「谁在用」——账号就是粘性会话的锚点，
//! 同一身份在租约期内固定走同一出口 IP。所以每个 ZCode 账号用自己的
//! `{平台}.{账号id}` 当用户名，密码是全局一个，出口 IP 就按号锚定。
//!
//! 身份段必须含一个 `.`（或 `:`）分隔平台和账号；只写平台名（无 `.`）Resin 会
//! 把整段当平台、账号记空 → 走 `ReverseProxyEmptyAccountBehavior`（默认随机路由），
//! 粘性就没了。`account_id` 是稳定 UUID，账号改名不影响锚定。

use crate::store::Settings;

#[derive(Debug, Clone)]
pub struct Cfg {
    /// 基址：`scheme://host:port`，**不含** userinfo —— 凭据由本模块拼。
    pub base: String,
    pub password: String,
    pub platform: String,
}

impl Cfg {
    /// 从设置里取粘性代理配置。未启用 / 字段不全 → `None`（调用方回落到直连或 `relay_proxy`）。
    pub fn from_settings(s: &Settings) -> Option<Self> {
        if !s.sticky_proxy_on.unwrap_or(false) {
            return None;
        }
        let base = s.sticky_proxy_url.as_deref().map(str::trim).filter(|x| !x.is_empty())?;
        let password = s.sticky_proxy_password.as_deref().map(str::trim).filter(|x| !x.is_empty())?;
        let platform = s
            .sticky_proxy_platform
            .as_deref()
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .unwrap_or("zpool")
            .to_string();
        Some(Self { base: base.to_string(), password: password.to_string(), platform })
    }

    /// 拼出带凭据的完整代理 URL：`{scheme}://{urlenc(平台.账号)}:{urlenc(password)}@{host:port}`。
    ///
    /// 给 `tauri::Url`（webview 的 `proxy_url`）用。
    pub fn plain_url(&self, account: &str) -> String {
        let Some((scheme, rest)) = split_scheme(&self.base) else {
            return self.base.clone();
        };
        let user = urlenc(&format!("{}.{}", self.platform, account));
        let pw = urlenc(&self.password);
        format!("{scheme}://{user}:{pw}@{rest}")
    }

    /// 给 ureq 用的 `Proxy`（内部走 `plain_url`）。基址非法时 `None`（按直连走）。
    pub fn agent_proxy(&self, account: &str) -> Option<ureq::Proxy> {
        ureq::Proxy::new(&self.plain_url(account)).ok()
    }
}

/// 便捷入口：读设置 → 该账号的粘性代理 URL（未开/字段不全 = `None`）。
pub fn url_for(s: &Settings, account: &str) -> Option<String> {
    Cfg::from_settings(s).map(|c| c.plain_url(account))
}

/// 便捷入口：读设置 → 该账号的粘性 `ureq::Proxy`（未开/拼不出 = `None`）。
pub fn proxy_for(s: &Settings, account: &str) -> Option<ureq::Proxy> {
    Cfg::from_settings(s)?.agent_proxy(account)
}

/// 注册/登录窗口（webview）专用：给 `flow` 起（或复用）一个本机 CONNECT 转发，
/// 返回转发地址 `http://127.0.0.1:port`。
///
/// 为什么需要它：wry 的 webview 代理参数只能带 `scheme://host:port`，URL userinfo
/// 里的粘性凭据（`平台.账号` + 全局密码）会被系统 webview 丢掉，出口 IP 就回落到
/// 本机。转发器替客户端把凭据拼好去连 Resin，WebKit 只连无认证的 `127.0.0.1`，
/// 于是每个 flow 的窗口粘一个出口 IP。粘性未开 = `None`（调用方维持现状）。
///
/// `pages`：本转发器直接 serve 的本机页面（加载页 / 错误页）。窗口开在
/// `http://127.0.0.1:port/loading`——比 `data:` URL 干净：真 origin、不经过 tauri 的
/// CSP 注入重写、sessionStorage 可用。拦截发生在读请求头之后、连上游之前，所以
/// 即使 WebKit 把这个请求经代理（转发器自己）发回来，也是本机直接应答，不出网。
///
/// `preopen`：流程最先要连的目标（init 的 `host:port`）。给了就在后台先把到它的
/// 隧道打通、停在 `parked` 槽里；init 的 CONNECT 到来时直接取用，身份也提前热。
pub fn relay_for_flow(
    s: &Settings,
    flow: &str,
    pages: PageHandler,
    preopen: Option<(&str, &str)>,
) -> Option<String> {
    let cfg = Cfg::from_settings(s)?;
    let mut map = (*FLOW_RELAYS).write().unwrap();
    if let Some(r) = map.get(flow) {
        return Some(r.url.clone());
    }
    let relay = Relay::new(&cfg, flow, pages)?;
    map.insert(flow.to_string(), relay.clone());
    drop(map);
    if let Some((h, p)) = preopen {
        let r = relay.clone();
        let (h, p) = (h.to_string(), p.to_string());
        // 预开线程起不来不影响转发器本身（只是 init 多等一会）
        let _ = std::thread::Builder::new()
            .name("sticky-preopen".into())
            .spawn(move || r.preopen(&h, &p));
    }
    Some(relay.url.clone())
}

/// 本机页面供给：入参是请求路径（含 query，如 `/error?e=...`），
/// 出参 `(body, content-type)`；`None` = 404。
pub type PageHandler =
    std::sync::Arc<dyn Fn(&str) -> Option<(Vec<u8>, &'static str)> + Send + Sync>;

/// 本流程的 Rust 侧请求（init / poll / exchange / 落库）也走**同一个转发器**：
/// 返回 `http://127.0.0.1:port`（无认证，凭据在转发器里）。这样流程流量只有一条路
/// 到 Resin，重试 / 预算只在转发器一处生效；粘性关或转发器已回收 = `None`。
pub fn flow_proxy(flow: &str) -> Option<ureq::Proxy> {
    let url = flow_relay_url(flow)?;
    ureq::Proxy::new(&url).ok()
}

/// 本流程转发器的地址（`http://127.0.0.1:port`；粘性关 / 已回收 = `None`）。
pub fn flow_relay_url(flow: &str) -> Option<String> {
    (*FLOW_RELAYS).read().unwrap().get(flow).map(|r| r.url.clone())
}

/// 流程结束（窗口关闭 / 完成 / 被取代）时回收转发。
pub fn drop_flow_relays(flows: &[String]) {
    let mut map = (*FLOW_RELAYS).write().unwrap();
    for f in flows {
        map.remove(f);
    }
}

/// 一条 CONNECT 从尝试到放弃的总预算。Resin 新身份冷隧道实测 15~70s，偶发首连 502；
/// 给到 120s 能容下「慢热 + 一两轮重试」，Resin 彻底不通时也能在 1~2 分钟内回 502，
/// 而不是按每轮 60s 读超时叠十几分钟。
const TUNNEL_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

/// 预开的隧道最多在槽里停这么久；再久 Resin 侧可能已把连接回收，不如现开。
const PARKED_TTL: std::time::Duration = std::time::Duration::from_secs(60);

static FLOW_RELAYS: std::sync::LazyLock<std::sync::RwLock<std::collections::HashMap<String, SharedRelay>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(std::collections::HashMap::new()));

type SharedRelay = std::sync::Arc<Relay>;

/// 本机 127.0.0.1 上的 CONNECT 转发器：每个 flow 一个（随机端口）。
/// WebKit 发 `CONNECT 目标:443` → 本器经粘性代理（Resin）打通到目标 → 双向管道。
/// 支持上游 http(s)（Basic 认证）与 socks5（user-pass 握手）。
struct Relay {
    url: String,
    scheme: String,
    host: String,
    port: u16,
    /// 监听端口（本机页面按 `host==127.0.0.1 && port==local_port` 拦截）。
    local_port: u16,
    /// 粘性身份：`平台.账号`（原始值，供 Basic / SOCKS 认证头用）。
    user: String,
    pass: String,
    /// flow 前 8 位（写 flowlog 用；粘性关时没有对应 flow）。
    flow_tag: String,
    /// 本机页面（加载页 / 错误页）供给，见 [`relay_for_flow`]。
    pages: PageHandler,
    listener: std::net::TcpListener,
    /// 任一 CONNECT 打通后置位；后续连接不再走「冷预热」重试节奏（只影响 sticky-warm 日志）。
    tunnel_warm: std::sync::atomic::AtomicBool,
    /// 预开好的隧道（`preopen` 放进来，`handle_conn` 取走）：到窗口第一跳的流已经
    /// 打通停在这，webview 首条 CONNECT 命中同目标就直接接管，省掉首屏那 ~9s 握手。
    parked: std::sync::Mutex<Option<Parked>>,
}

/// 停在槽里的一条预开隧道。
struct Parked {
    /// `host:port`，与客户端 CONNECT 的目标逐字比对。
    target: String,
    stream: std::net::TcpStream,
    at: std::time::Instant,
}

impl Relay {
    fn new(cfg: &Cfg, flow: &str, pages: PageHandler) -> Option<SharedRelay> {
        let (scheme, rest) = split_scheme(&cfg.base)?;
        let rest = rest.trim().trim_end_matches('/').to_string();
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() => {
                let p = p.parse().ok()?;
                (h.to_string(), p)
            }
            _ => (rest, match scheme {
                "https" => 443,
                _ => 80,
            }),
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        let local = listener.local_addr().ok()?;
        let _ = listener.set_nonblocking(true);
        let flow_tag: String = flow.chars().take(8).collect();
        let relay = SharedRelay::new(Relay {
            url: format!("http://127.0.0.1:{}", local.port()),
            scheme: scheme.to_string(),
            host,
            port,
            local_port: local.port(),
            user: format!("{}.{}", cfg.platform, flow),
            pass: cfg.password.clone(),
            flow_tag,
            pages,
            listener,
            tunnel_warm: std::sync::atomic::AtomicBool::new(false),
            parked: std::sync::Mutex::new(None),
        });
        std::thread::Builder::new()
            .name(format!("sticky-relay-{}", local.port()))
            .spawn({
                let r = relay.clone();
                move || r.accept_loop()
            })
            .ok()?;
        Some(relay)
    }

    /// 非阻塞 accept：1s 一轮；map 里被 remove（Arc 只剩本线程这份）即退出。
    fn accept_loop(self: &SharedRelay) {
        let mut last = std::time::Instant::now();
        loop {
            match self.listener.accept() {
                Ok(conn) => {
                    last = std::time::Instant::now();
                    if conn.0.set_nonblocking(false).is_ok() {
                        // 会话线程持一份 Arc 保活转发器本体；会话结束若 flow 已被回收，
                        // 这里的 Arc 是最后一份，Drop 时自动退出 accept 线程。
                        let self_arc = self.clone();
                        std::thread::spawn(move || {
                            handle_conn(&self_arc, conn.0);
                            drop(self_arc);
                        });
                    } else {
                        eprintln!("[sticky-relay] 客户端接管失败");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // 非阻塞 accept 没连接就歇一下：曾经是纯忙等，每个转发器烧满一个核
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(_) => break, // 监听器出错，线程退出
            }
            if last.elapsed() > std::time::Duration::from_secs(1) {
                // ⚠ 必须比较 Arc 的**底层分配**（Arc::ptr_eq）。曾经写成 `std::ptr::eq(r, self)`，
                // 比的是两个 Arc 变量自己的地址（map 槽 vs 线程局部 clone）——永远不等，
                // accept 线程启动 ~1s 后就退出：加载页能出来（1s 内），之后的授权页永远连不上。
                let alive = (*FLOW_RELAYS)
                    .read()
                    .unwrap()
                    .values()
                    .any(|r| std::sync::Arc::ptr_eq(r, self));
                if !alive {
                    break;
                }
                last = std::time::Instant::now();
            }
        }
    }

    /// 后台预开：到 `host:port` 的隧道先打通，停进 `parked` 槽。
    /// 槽里已有（或已被取走后又有新预开）不覆盖；打不通就算了，webview 会自己开。
    fn preopen(self: &SharedRelay, host: &str, port: &str) {
        let target = format!("{host}:{port}");
        let Some(stream) = open_tunnel(self, &host, &port) else {
            return;
        };
        let mut slot = self.parked.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            crate::flowlog::log(&self.flow_tag, "sticky-preopen", &format!("预开隧道就绪 → {target}"));
            *slot = Some(Parked { target, stream, at: std::time::Instant::now() });
        }
    }

    /// 客户端 CONNECT 命中预开槽：目标一致且没过期就把流交出去；否则 `None`（现开）。
    /// 过期的顺手清掉。
    fn take_parked(&self, target: &str) -> Option<std::net::TcpStream> {
        let mut slot = self.parked.lock().unwrap_or_else(|p| p.into_inner());
        let parked = slot.as_ref()?;
        if parked.target != target || parked.at.elapsed() > PARKED_TTL {
            *slot = None;
            return None;
        }
        let taken = slot.take()?;
        crate::flowlog::log(&self.flow_tag, "relay-parked-hit", target);
        Some(taken.stream)
    }
}

/// 一条会话：读客户端请求 → 经本 relay 的粘性代理打通到目标 → 双向管道。
/// 两种形态：
/// - `CONNECT host:port`（https 页）：建隧道，回 200 后透传；
/// - 明文 HTTP 请求（绝对/源形式 GET/POST）：按上游协议转发（http 代理绝对 URL / socks5 直连目标）。
fn handle_conn(relay: &Relay, mut client: std::net::TcpStream) {
    use std::io::{Read, Write};

    // 1) 读客户端请求头（WebKit 请求行 + 少量头，几十字节；GET 无 body）
    let mut hdr = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match client.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                hdr.extend_from_slice(&buf[..n]);
                if hdr.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let text = String::from_utf8_lossy(&hdr).to_string();
    let header_end = match text.find("\r\n\r\n") {
        Some(i) => i + 4,
        None => return,
    };
    let reqline = text.lines().next().unwrap_or("");
    let mut parts = reqline.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if target.is_empty() {
        return;
    }
    // 已读进 hdr 但还没转发出去的 body 字节（GET 没有）
    let body_already: Vec<u8> = hdr[header_end..].to_vec();

    // 2) 按请求形态选通道
    if method == "CONNECT" {
        let (host, port) = split_target(target);
        // 预开槽里有到同一目标的现成隧道就直接接管，否则现开；
        // 验证码等第三方域名直连，不走 Resin（见 open_for）
        let upstream = match open_for(relay, &host, &port) {
            Some(u) => u,
            None => {
                crate::flowlog::log(&relay.flow_tag, "relay-tunnel-fail", &format!("CONNECT {target}"));
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
                return;
            }
        };
        let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
        pipe_both(client, upstream);
        return;
    }

    // 明文 HTTP：拆目标（绝对形式 `http://host:port/path` 或源形式 `path`）。
    // 明文地址不写端口按 80 算——443 那个默认值是给上面 CONNECT 用的。
    let (abs_url, host, port, origin_form) = match target.find("://") {
        Some(i) => {
            let (scheme, rest) = (&target[..i], &target[i + 3..]);
            let (hp, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
            let (h, p) = hp
                .rsplit_once(':')
                .filter(|(_, p)| p.parse::<u16>().is_ok())
                .map(|(h, p)| (h.to_string(), p.to_string()))
                .unwrap_or_else(|| (hp.to_string(), "80".into()));
            (format!("{scheme}://{h}:{p}{path}"), h, p, path)
        }
        None => {
            // 源形式：WebKit 对 http 代理发的相对请求，Host 在头里
            let host_hdr = text
                .lines()
                .find_map(|l| l.strip_prefix("Host:").or_else(|| l.strip_prefix("host:")))
                .map(|v| v.trim().to_string());
            let host = host_hdr
                .as_deref()
                .map(|h| h.rsplit_once(':').map(|(h, p)| (h.to_string(), p.parse().unwrap_or(80))).unwrap_or_else(|| (h.to_string(), 80)))
                .unwrap_or_else(|| ("127.0.0.1".to_string(), 80));
            (format!("http://{}:{}/{}", host.0, host.1, target), host.0, host.1.to_string(), target.to_string())
        }
    };

    // 本机页面：目标是转发器自己的监听地址（WebKit 直连，或经代理用绝对形式发回来）
    // → 直接应答，绝不出网。`origin_form` 两种形态下都是 path+query。
    if host == "127.0.0.1" && port == relay.local_port.to_string() {
        serve_local_page(relay, client, &origin_form);
        return;
    }

    // 验证码等第三方域名：明文请求也直连目标（源形式转发，不带 Resin 头）
    let bypass = is_bypass_host(&host);
    let upstream = if bypass {
        crate::flowlog::log(&relay.flow_tag, "relay-direct", &format!("{method} {abs_url}"));
        open_direct(&host, &port)
    } else {
        open_plain(relay, &host, &port)
    };
    let upstream = match upstream {
        Some(u) => u,
        None => {
            crate::flowlog::log(&relay.flow_tag, "relay-http-fail", &format!("{method} {abs_url}"));
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
            return;
        }
    };
    forward_plain(relay, upstream, client, method, &abs_url, &origin_form, reqline, &text, &body_already, bypass);
}

/// 明文请求转发：请求行按上游协议换形态（http 上游 = 绝对 URL，socks 上游/直连 =
/// 源形式，因为隧道/直连已经到目标站了），客户端的头跟在后面逐行带上。
///
/// - `client_headers`（`text[reqline.len()..]`）以请求行结尾的换行开头，**直接拼接**；
///   中间再补一个 `\n` 会多出一个空行，头块当场被截断，Host / 认证全掉进「body」。
/// - `Proxy-Authorization` 只在 http 上游时带：那是 Resin 的粘性凭据，socks 上游/
///   直连的请求是直接发给目标站的，带上等于把 Resin 密码泄露给第三方。
/// - `direct` = 直连目标站（验证码等第三方域名），与 socks 上游同语义。
fn forward_plain(
    relay: &Relay,
    mut upstream: std::net::TcpStream,
    client: std::net::TcpStream,
    method: &str,
    abs_url: &str,
    origin_form: &str,
    reqline: &str,
    text: &str,
    body_already: &[u8],
    direct: bool,
) {
    use std::io::Write;
    let via_socks = direct || matches!(relay.scheme.as_str(), "socks5" | "socks5h" | "socks4" | "socks4a");
    let fwd_reqline = if via_socks {
        format!("{method} {origin_form} HTTP/1.1")
    } else {
        format!("{method} {abs_url} HTTP/1.1")
    };
    let client_headers = text[reqline.len()..].trim_start_matches(['\r', '\n']);
    crate::flowlog::log(&relay.flow_tag, "relay-http", &fwd_reqline.chars().take(90).collect::<String>());
    let mut req = fwd_reqline;
    let mut has_proxy_auth = false;
    for line in client_headers.split("\r\n") {
        if line.is_empty() {
            continue;
        }
        let name = line.split_once(':').map(|(n, _)| n.trim()).unwrap_or("");
        let is_auth = name.eq_ignore_ascii_case("proxy-authorization");
        if via_socks && (is_auth || name.eq_ignore_ascii_case("proxy-connection")) {
            continue; // 代理专用的头不出隧道
        }
        has_proxy_auth |= is_auth;
        req.push_str("\r\n");
        req.push_str(line);
    }
    // http 上游：粘性身份（Basic）要随标准 Proxy-Authorization 头发给 Resin，它才按
    // `平台.flow` 粘出口 IP。实测 Resin 见到自造的 Proxy-Authentication 头会回 502，
    // 所以只带标准头。
    if !via_socks && !has_proxy_auth {
        req.push_str("\r\nProxy-Authorization: Basic ");
        req.push_str(&b64encode(&format!("{}:{}", relay.user, relay.pass)));
    }
    req.push_str("\r\n\r\n");
    let mut first_write = req.into_bytes();
    first_write.extend_from_slice(body_already);
    let _ = upstream.write_all(&first_write);
    pipe_both(client, upstream);
}

fn split_target(s: &str) -> (String, String) {
    match s.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => {
            let p = p.parse().unwrap_or(443);
            (h.to_string(), p.to_string())
        }
        _ => (s.to_string(), "443".to_string()),
    }
}

/// 本机页面应答：调 `pages` 拿内容，回 200 / 404 后关连接（单次应答，不做 keep-alive）。
fn serve_local_page(relay: &Relay, mut client: std::net::TcpStream, path: &str) {
    use std::io::Write;
    match (relay.pages)(path) {
        Some((body, ct)) => {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = client.write_all(resp.as_bytes());
            let _ = client.write_all(&body);
        }
        None => {
            let _ = client.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    }
}

/// 明文 HTTP 用的通道：http 上游 = 直连 Resin 本身（它按普通代理转发绝对 URL）；
/// socks5 上游 = 握手到目标，之后发源形式请求。
fn open_plain(relay: &Relay, host: &str, port: &str) -> Option<std::net::TcpStream> {
    use std::net::{TcpStream, ToSocketAddrs};
    let proxy_addr = format!("{}:{}", relay.host, relay.port);
    let mut addrs = proxy_addr.to_socket_addrs().ok()?;
    let mut up = addrs.find_map(|a| TcpStream::connect_timeout(&a, std::time::Duration::from_secs(15)).ok())?;
    if matches!(relay.scheme.as_str(), "socks5" | "socks5h" | "socks4" | "socks4a") {
        // 经 Resin 的 SOCKS 握手直接连目标；握手期给个读超时，免得 Resin 挂住时线程跟着挂死
        let _ = up.set_read_timeout(Some(std::time::Duration::from_secs(60)));
        socks5_handshake(&mut up, &format!("{host}:{port}"), &relay.user, &relay.pass)?;
    }
    Some(into_tunnel(up))
}

/// 验证码/风控等阿里云系第三方域名：不走 Resin 粘性隧道，本机直连提速。
/// 粘性锚的是 Z.ai 自己的 API 流量（init/poll/exchange 与账号身份绑定）；
/// 这些第三方域名的出口 IP 与账号无关，走 Resin 反而吃冷隧道 15~70s——
/// 注册页的滑块/设备风控加载慢，窗口白等。
const BYPASS_SUFFIXES: &[&str] = &["aliyuncs.com", "alicdn.com", "aliyun.com"];

/// 域名后缀匹配，点锚定（`evilaliyuncs.com` 不算、裸域 `aliyuncs.com` 算）。
fn is_bypass_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    BYPASS_SUFFIXES.iter().any(|s| h == *s || h.ends_with(&format!(".{s}")))
}

/// 直连目标（绕过粘性代理）：DNS → TCP 15s 超时；成功即转隧道形态（清超时 + nodelay）。
fn open_direct(host: &str, port: &str) -> Option<std::net::TcpStream> {
    use std::net::{TcpStream, ToSocketAddrs};
    let addrs = format!("{host}:{port}").to_socket_addrs().ok()?;
    for a in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&a, std::time::Duration::from_secs(15)) {
            return Some(into_tunnel(s));
        }
    }
    None
}

/// CONNECT 的上游选择：验证码等第三方域名直连；其余先试预开槽，再经 Resin 现开隧道。
fn open_for(relay: &Relay, host: &str, port: &str) -> Option<std::net::TcpStream> {
    if is_bypass_host(host) {
        crate::flowlog::log(&relay.flow_tag, "relay-direct", &format!("CONNECT {host}:{port}"));
        return open_direct(host, port);
    }
    let target_hp = format!("{host}:{port}");
    relay.take_parked(&target_hp).or_else(|| open_tunnel(relay, host, port))
}

/// 连到上游代理并打通 CONNECT（http(s) 走 Basic 头；socks5 走 user-pass 握手）。
///
/// 冷身份串行：Resin 对新身份的第一个 CONNECT 常回 502（出口 IP 还在预热，实测 15~70s 波动），
/// 重试才稳。若 WebKit 的多条连接同时冷启会互相踩（A 重试时 B 的 502 又拖慢 A），
/// 所以 `tunnel_warm` 置位前所有连接过同一把锁串行预热，第一条打通后放行人流。
fn open_tunnel(relay: &Relay, host: &str, port: &str) -> Option<std::net::TcpStream> {
    open_tunnel_with(relay, host, port, TUNNEL_BUDGET)
}

/// [`open_tunnel`] 的本体，`budget` 是从现在起最多花多久（测试用短预算）。
///
/// Resin 对新身份冷隧道慢且偶发 502，所以预算内最多 4 轮。每一轮（DNS → TCP 连 →
/// 握手）整个丢进临时线程跑，调用方按剩余预算 `recv_timeout`——Resin 偶发把握手挂死
/// （不响应也不关连接），socket 读超时之外再兜一层线程级截止：超时的 worker 被就地
/// 遗弃（socket 自生自灭），绝不拖住调用方，更不会拖住别的等待者。故意**没有**冷锁：
/// 之前用锁把冷预热串行，实测一个卡死的持锁线程能把整条流程饿死几分钟。
fn open_tunnel_with(
    relay: &Relay,
    host: &str,
    port: &str,
    budget: std::time::Duration,
) -> Option<std::net::TcpStream> {
    let deadline = std::time::Instant::now() + budget;
    let target = format!("{host}:{port}");
    let upstream = (relay.scheme.clone(), relay.host.clone(), relay.port, relay.user.clone(), relay.pass.clone());
    for attempt in 0..4 {
        let now = std::time::Instant::now();
        if now >= deadline {
            eprintln!("[sticky-relay] 隧道预算耗尽 target={target} attempt={attempt}");
            break;
        }
        let left = deadline - now;
        let (tx, rx) = std::sync::mpsc::channel();
        let target2 = target.clone();
        let upstream2 = upstream.clone();
        let spawned = std::thread::Builder::new()
            .name("sticky-round".into())
            .spawn(move || {
                let r = round_connect(&upstream2, &target2);
                let _ = tx.send(r);
            })
            .is_ok();
        if !spawned {
            return None;
        }
        match rx.recv_timeout(left) {
            Ok(Ok(u)) => {
                if relay
                    .tunnel_warm
                    .compare_exchange(
                        false,
                        true,
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                    )
                        .is_ok()
                {
                    crate::flowlog::log(&relay.flow_tag, "sticky-warm", &format!("首次打通粘性隧道（第 {attempt} 轮重试后）"));
                }
                return Some(into_tunnel(u));
            }
            Ok(Err(_)) => {} // 本轮被拒（新身份首连 502 属正常），下一轮
            Err(_) => eprintln!("[sticky-relay] 本轮超预算被遗弃 target={target} attempt={attempt}"),
        }
        // 轮间隔 3s，但别睡过截止线
        let pause = std::time::Duration::from_secs(3)
            .min(deadline.saturating_duration_since(std::time::Instant::now()));
        if !pause.is_zero() {
            std::thread::sleep(pause);
        }
    }
    None
}

/// 一轮打通：解析 Resin 基址（DNS 也在本线程内，挂了只会拖死自己这条轮）→ TCP 连 →
/// 按上游协议握手。在临时线程里跑，任何一步卡死都由调用方的 `recv_timeout` 兜底。
fn round_connect(
    upstream: &(String, String, u16, String, String),
    target: &str,
) -> Result<std::net::TcpStream, &'static str> {
    use std::net::{TcpStream, ToSocketAddrs};
    let (scheme, host, port, user, pass) = upstream;
    let proxy_addr = format!("{host}:{port}");
    let addrs = proxy_addr.to_socket_addrs().map_err(|_| "dns-fail")?;
    let mut up = None;
    for a in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&a, std::time::Duration::from_secs(15)) {
            up = Some(s);
            break;
        }
    }
    let mut up = up.ok_or("dial-fail")?;
    // 单次读 60s 封顶（第一道）；整轮的硬截止在调用方 recv_timeout（第二道）
    let _ = up.set_read_timeout(Some(std::time::Duration::from_secs(60)));
    tunnel_established(&mut up, target, scheme, user, pass)?;
    Ok(up)
}

/// 在已连接的 socket 上完成「打通隧道」这一步：http 上游发 CONNECT 读 200；socks5 走 user-pass 握手。
fn tunnel_established(
    up: &mut std::net::TcpStream,
    target: &str,
    scheme: &str,
    user: &str,
    pass: &str,
) -> Result<(), &'static str> {
    use std::io::Write;
    match scheme {
        "socks5" | "socks5h" | "socks4" | "socks4a" => {
            socks5_handshake(up, target, user, pass).ok_or("socks-handshake-fail")
        }
        _ => {
            let cred = b64encode(&format!("{user}:{pass}"));
            // 只带标准 Proxy-Authorization。实测 Resin 见到自造的 Proxy-Authentication
            // 头会回 502 Bad Gateway（冷隧道 15~30s，40s 读超时给足），所以自造头已删。
            let req = format!(
                "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {cred}\r\n\r\n"
            );
            up.write_all(req.as_bytes())
                .map_err(|_| "write-fail")?;
            let resp = match read_http_head(up) {
                Some(r) => r,
                None => return Err("upstream-timeout"),
            };
            if resp.starts_with("HTTP/1.1 200") || resp.starts_with("HTTP/1.0 200") {
                Ok(())
            } else {
                eprintln!(
                    "[sticky-relay] 上游 CONNECT 被拒: {}",
                    first_line(&resp)
                );
                Err("upstream-reject")
            }
        }
    }
}

/// 读 HTTP 响应头到 `\r\n\r\n`。
fn read_http_head(up: &mut std::net::TcpStream) -> Option<String> {
    use std::io::Read;
    let mut out = Vec::new();
    let mut b = [0u8; 1024];
    loop {
        let n = up.read(&mut b).ok()?;
        if n == 0 {
            return Some(String::new());
        }
        out.extend_from_slice(&b[..n]);
        if out.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if out.len() > 64 * 1024 {
            break;
        }
    }
    Some(String::from_utf8_lossy(&out).to_string())
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

/// SOCKS5 user-pass 握手 + 连接请求。
///
/// ⚠ CONNECT 应答的长度随 ATYP 变（IPv4 10 字节 / 域名 7+len / IPv6 22 字节），必须
/// **整段读完**（见 [`socks5_read_reply`]）：少读的尾巴留在流里，会被管道当成「服务端
/// 数据」写给客户端，TLS 握手第一个 record 就被垃圾字节打断——Resin 实测回 IPv4 型
/// 10 字节，只读 6 字节时客户端直接 `record layer failure`，页面永远出不来。
fn socks5_handshake(
    up: &mut std::net::TcpStream,
    target: &str,
    user: &str,
    pass: &str,
) -> Option<()> {
    use std::io::{Read, Write};

    let u = user.as_bytes();
    let p = pass.as_bytes();
    // RFC 1929：两段长度都是单字节
    if u.is_empty() || u.len() > 255 || p.len() > 255 {
        return None;
    }
    // 方法协商：宣告 no-auth(00) + user-pass(02)
    up.write_all(&[5, 2, 0, 2]).ok()?;
    let mut r = [0u8; 2];
    up.read_exact(&mut r).ok()?;
    if r[0] != 5 || r[1] != 2 {
        return None;
    }
    // user-pass 子协商
    let mut msg = vec![1u8, u.len() as u8];
    msg.extend_from_slice(u);
    msg.push(p.len() as u8);
    msg.extend_from_slice(p);
    up.write_all(&msg).ok()?;
    let mut r2 = [0u8; 2];
    up.read_exact(&mut r2).ok()?;
    if r2[0] != 1 || r2[1] != 0 {
        return None;
    }
    // 连接请求（目标 host:port，IP 优先，否则域名走 type 03）
    let target_host = target.rsplit_once(':').map(|(h, p)| (h, p.parse::<u16>().unwrap_or(443))).unwrap_or((target, 443));
    let addr_bytes: Vec<u8> = match target_host.0.parse::<std::net::Ipv4Addr>() {
        Ok(v4) => {
            let mut v = vec![5u8, 1, 0, 1];
            v.extend_from_slice(&v4.octets());
            v.extend_from_slice(&target_host.1.to_be_bytes());
            v
        }
        Err(_) => {
            let hb = target_host.0.as_bytes();
            let mut v = vec![5u8, 1, 0, 3, hb.len() as u8];
            v.extend_from_slice(hb);
            v.extend_from_slice(&target_host.1.to_be_bytes());
            v
        }
    };
    up.write_all(&addr_bytes).ok()?;
    socks5_read_reply(up)
}

/// 读完 SOCKS5 CONNECT 应答：`VER REP RSV ATYP BND.ADDR BND.PORT`，REP 非 0 = 被拒。
/// `BND.ADDR` 的长度随 ATYP：1 = IPv4（4）/ 4 = IPv6（16）/ 3 = 域名（1 字节长度 + N），
/// 之后固定 2 字节端口——读完流里才只剩目标站的净荷。
fn socks5_read_reply(up: &mut std::net::TcpStream) -> Option<()> {
    use std::io::Read;
    let mut head = [0u8; 4];
    up.read_exact(&mut head).ok()?;
    if head[0] != 5 {
        return None;
    }
    if head[1] != 0 {
        eprintln!("[sticky-relay] SOCKS5 连接被拒 rep={}", head[1]);
        return None;
    }
    let addr_len = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut l = [0u8; 1];
            up.read_exact(&mut l).ok()?;
            l[0] as usize
        }
        _ => return None,
    };
    let mut rest = vec![0u8; addr_len + 2];
    up.read_exact(&mut rest).ok()?;
    Some(())
}

/// 隧道交付前的收尾：握手期设的读超时必须清掉——留着的话管道里空闲 60s 就被当成
/// 读错掐断隧道（注册窗口等人过滑块时连接很容易空闲这么久）。顺手关 Nagle：TLS
/// 握手是连续几个小包，被 Nagle + 延迟 ACK 叠起来会白等。
fn into_tunnel(up: std::net::TcpStream) -> std::net::TcpStream {
    let _ = up.set_read_timeout(None);
    let _ = up.set_write_timeout(None);
    let _ = up.set_nodelay(true);
    up
}

/// 双向管道：a→b 在子线程，b→a 在当前线程。一端读尽就关另一端的写半边（对方看到
/// EOF 后跟着收尾），最后等子线程退出——期间 `a`、`b` 由线程持有，函数返回才落 fd。
///
/// ⚠ 别用三方 Barrier 等「两个方向都结束」：调用方在 join，永远凑不齐第三个，每条
/// 连接结束后线程和 fd 都会卡死泄漏（曾经的写法）。
fn pipe_both(mut a: std::net::TcpStream, mut b: std::net::TcpStream) {
    use std::io::{Read, Write};
    let _ = a.set_nodelay(true);
    let _ = b.set_nodelay(true);
    let (Ok(mut wb), Ok(mut wa)) = (b.try_clone(), a.try_clone()) else {
        return;
    };
    let ta = std::thread::spawn(move || {
        let mut bufa = [0u8; 32 * 1024];
        loop {
            match a.read(&mut bufa) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if wb.write_all(&bufa[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = wb.shutdown(std::net::Shutdown::Write);
    });
    let mut bufb = [0u8; 32 * 1024];
    loop {
        match b.read(&mut bufb) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if wa.write_all(&bufb[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = wa.shutdown(std::net::Shutdown::Write);
    let _ = ta.join();
}

/// 无外部依赖的标准 base64（HTTP CONNECT 的 Proxy-Authorization 头用）。
pub fn b64encode(s: &str) -> String {
    const ALPHA: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for ch in bytes.chunks(3) {
        match ch.len() {
            3 => {
                let v = ((ch[0] as u32) << 16) | ((ch[1] as u32) << 8) | ch[2] as u32;
                out.push(ALPHA[(v >> 18 & 0x3f) as usize] as char);
                out.push(ALPHA[(v >> 12 & 0x3f) as usize] as char);
                out.push(ALPHA[(v >> 6 & 0x3f) as usize] as char);
                out.push(ALPHA[(v & 0x3f) as usize] as char);
            }
            2 => {
                let v = ((ch[0] as u32) << 16) | ((ch[1] as u32) << 8);
                out.push(ALPHA[(v >> 18 & 0x3f) as usize] as char);
                out.push(ALPHA[(v >> 12 & 0x3f) as usize] as char);
                out.push(ALPHA[(v >> 6 & 0x3f) as usize] as char);
                out.push('=');
            }
            1 => {
                let b = ch[0] as u32;
                out.push(ALPHA[(b >> 2 & 0x3f) as usize] as char);
                out.push(ALPHA[((b & 0x03) << 4 & 0x3f) as usize] as char);
                out.push('=');
                out.push('=');
            }
            _ => {}
        }
    }
    out
}

fn split_scheme(base: &str) -> Option<(&str, &str)> {
    let (s, rest) = base.split_once("://")?;
    Some((s, rest.trim()))
}

/// 把身份段 / 密码段里会破坏 URL  userinfo 语法的字符 percent-encode，
/// 其余原样保留（可读性优先，`%` 自己必须先编码）。
fn urlenc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '@' | ':' | '/' | '?' | '#' | '%' | ' ' | '[' | ']' | ',' | ';' | '=' => {
                for b in c.to_string().as_bytes() {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Cfg {
        Cfg {
            base: "socks5://ddns.example.com:2260".into(),
            password: "gEz 1/2?".into(),
            platform: "zpool".into(),
        }
    }

    #[test]
    fn url_simple() {
        let u = cfg().plain_url("acct1");
        assert_eq!(u, "socks5://zpool.acct1:gEz%201%2F2%3F@ddns.example.com:2260");
    }

    #[test]
    fn url_encodes_account_specials() {
        let u = cfg().plain_url("a@b:c%1");
        // UUID 场景（正常账号 id）不需要任何编码：
        assert_eq!(cfg().plain_url("123e4567-e89b-42d3-a456-426614174000"),
            "socks5://zpool.123e4567-e89b-42d3-a456-426614174000:gEz%201%2F2%3F@ddns.example.com:2260");
        assert!(u.contains("zpool.a%40b%3Ac%251"), "specials 要逐个转义: {u}");
    }

    #[test]
    fn user_segment_keeps_dots() {
        // 平台.账号 的分隔点必须原样保留（Resin 靠它识别粘性锚点）
        let u = cfg().plain_url("acct1");
        assert!(u.contains("zpool.acct1:"));
    }

    #[test]
    fn b64encode_matches_std_cases() {
        // 与 RFC 4648 测试向量对齐（1/2/3/4 字节 + 全字母序输入）
        assert_eq!(b64encode(""), "");
        assert_eq!(b64encode("f"), "Zg==");
        assert_eq!(b64encode("fo"), "Zm8=");
        assert_eq!(b64encode("foo"), "Zm9v");
        assert_eq!(b64encode("foobar"), "Zm9vYmFy");
    }

    #[test]
    fn from_settings_gates_and_defaults_platform() {
        let mut s = Settings::default();
        assert!(Cfg::from_settings(&s).is_none());
        s.sticky_proxy_on = Some(true);
        s.sticky_proxy_url = Some("http://127.0.0.1:9".into());
        s.sticky_proxy_password = Some("pw".into());
        let c = Cfg::from_settings(&s).unwrap();
        assert_eq!(c.platform, "zpool", "平台留空时用默认 zpool");
        s.sticky_proxy_on = Some(false);
        assert!(Cfg::from_settings(&s).is_none());
    }

    #[test]
    fn relay_bridges_connect_to_local_upstream() {
        // 本地起一个「假 Resin」：http 上游，接受 CONNECT（校验带上了粘性 Basic 凭据），
        // 返回 200 后保持连接。再经 relay 走一次完整 CONNECT 桥接，验证 200 建立。
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let fake_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let pp = fake_proxy.local_addr().unwrap();
        let got_cred: std::sync::Arc<std::sync::Mutex<Option<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let cred_box = got_cred.clone();
        std::thread::spawn(move || {
            let (mut c, _) = fake_proxy.accept().unwrap();
            let mut hdr = Vec::new();
            let mut b = [0u8; 1024];
            loop {
                let n = c.read(&mut b).unwrap_or(0);
                if n == 0 {
                    break;
                }
                hdr.extend_from_slice(&b[..n]);
                if hdr.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&hdr).to_string();
            assert!(text.starts_with("CONNECT "), "上游收到的不是 CONNECT: {text}");
            let mut m = cred_box.lock().unwrap();
            *m = text.lines()
                .find(|l| l.starts_with("Proxy-Authorization:"))
                .map(str::to_string);
            drop(m);
            c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").unwrap();
            // 保持连接直到客户端关闭（读端返回 0 即退出）
            loop {
                let n = c.read(&mut b).unwrap_or(0);
                if n == 0 {
                    break;
                }
            }
        });

        let mut s = Settings::default();
        s.sticky_proxy_on = Some(true);
        s.sticky_proxy_url = Some(format!("http://{pp}"));
        s.sticky_proxy_password = Some("secretpw".into());
        s.sticky_proxy_platform = Some("zpool".into());
        let relay_url = relay_for_flow(&s, "flow-x", no_pages(), None).expect("粘性开了，转发器应能起");

        // 像 WebKit 一样：连 relay，发 CONNECT 目标
        let mut client = TcpStream::connect(relay_url.strip_prefix("http://").unwrap()).unwrap();
        client.write_all(b"CONNECT example.com:80 HTTP/1.1\r\n\r\n").unwrap();
        let mut rb = [0u8; 256];
        let n = client.read(&mut rb).unwrap();
        let resp = String::from_utf8_lossy(&rb[..n]).to_string();
        assert!(resp.starts_with("HTTP/1.1 200"), "relay 应回 200，实际: {resp}");

        // 上游确实收到了粘性 Basic 凭据（zpool.flow-x:secretpw）
        drop(client);
        let cred = got_cred.lock().unwrap().clone().unwrap_or_default();
        assert!(cred.contains(&b64encode("zpool.flow-x:secretpw")),
            "上游 Basic 凭据不对: {cred}");

        drop_flow_relays(&["flow-x".to_string()]);
    }

    /// 起一个「假 Resin」（http 上游）：每条连接读 CONNECT 头、计数、回 200 后挂住。
    /// `reply=false` 时永不回应（测预算用）。返回端口与计数器。
    fn fake_resin(reply: bool) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let n = std::sync::Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { break };
                let n3 = n2.clone();
                std::thread::spawn(move || {
                    let mut hdr = Vec::new();
                    let mut b = [0u8; 1024];
                    loop {
                        let k = c.read(&mut b).unwrap_or(0);
                        if k == 0 {
                            return;
                        }
                        hdr.extend_from_slice(&b[..k]);
                        if hdr.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    if !String::from_utf8_lossy(&hdr).starts_with("CONNECT ") {
                        return;
                    }
                    n3.fetch_add(1, Ordering::SeqCst);
                    if !reply {
                        // 永不回应，挂住到客户端放弃
                        std::thread::sleep(std::time::Duration::from_secs(20));
                        return;
                    }
                    if c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").is_err() {
                        return;
                    }
                    loop {
                        let k = c.read(&mut b).unwrap_or(0);
                        if k == 0 {
                            break;
                        }
                    }
                });
            }
        });
        (port, n)
    }

    fn sticky_settings(port: u16) -> Settings {
        let mut s = Settings::default();
        s.sticky_proxy_on = Some(true);
        s.sticky_proxy_url = Some(format!("http://127.0.0.1:{port}"));
        s.sticky_proxy_password = Some("secretpw".into());
        s.sticky_proxy_platform = Some("zpool".into());
        s
    }

    /// 空页面供给（测试用：没有本机页面）
    fn no_pages() -> PageHandler {
        std::sync::Arc::new(|_: &str| None)
    }

    fn wait_parked(flow: &str) -> bool {
        for _ in 0..100 {
            let full = (*FLOW_RELAYS)
                .read()
                .unwrap()
                .get(flow)
                .map(|r| r.parked.lock().unwrap().is_some())
                .unwrap_or(false);
            if full {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn preopened_tunnel_is_reused_by_first_connect() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let (port, connects) = fake_resin(true);
        let s = sticky_settings(port);
        relay_for_flow(&s, "flow-p", no_pages(), Some(("example.com", "443"))).unwrap();
        assert!(wait_parked("flow-p"), "预开隧道应在 5s 内就位");
        assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 1, "预开本身打一条");

        // webview 首条 CONNECT 到同一目标：直接接管预开的流，上游不再收第二条 CONNECT
        let mut client = TcpStream::connect(format!("127.0.0.1:{}", relay_port("flow-p"))).unwrap();
        client.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\n").unwrap();
        let mut rb = [0u8; 256];
        let n = client.read(&mut rb).unwrap();
        let resp = String::from_utf8_lossy(&rb[..n]).to_string();
        assert!(resp.starts_with("HTTP/1.1 200"), "relay 应回 200，实际: {resp}");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 1, "命中预开槽时上游不该再收到 CONNECT");
        // 取走后槽要清空，下一条 CONNECT 不会拿到已被接管的流
        let empty = (*FLOW_RELAYS).read().unwrap()["flow-p"].parked.lock().unwrap().is_none();
        assert!(empty, "预开槽取走后应为空");
        drop(client);
        drop_flow_relays(&["flow-p".to_string()]);
    }

    #[test]
    fn expired_parked_tunnel_is_discarded_and_reopened() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let (port, connects) = fake_resin(true);
        let s = sticky_settings(port);
        relay_for_flow(&s, "flow-e", no_pages(), None).unwrap();
        // 手动塞一条「早就过期」的预开流（拿一对本地 socket 充数）
        let throwaway = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stale = TcpStream::connect(throwaway.local_addr().unwrap()).unwrap();
        let old = std::time::Instant::now()
            .checked_sub(PARKED_TTL + std::time::Duration::from_secs(5))
            .expect("Instant 可回退");
        {
            let r = (*FLOW_RELAYS).read().unwrap()["flow-e"].clone();
            *r.parked.lock().unwrap() =
                Some(Parked { target: "example.com:443".into(), stream: stale, at: old });
        }

        let mut client = TcpStream::connect(format!("127.0.0.1:{}", relay_port("flow-e"))).unwrap();
        client.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\n").unwrap();
        let mut rb = [0u8; 256];
        let n = client.read(&mut rb).unwrap();
        assert!(String::from_utf8_lossy(&rb[..n]).starts_with("HTTP/1.1 200"));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 1, "过期预开要丢弃并现开一条");
        drop(client);
        drop_flow_relays(&["flow-e".to_string()]);
    }

    #[test]
    fn open_tunnel_gives_up_at_budget() {
        // 上游收到 CONNECT 永不回应：预算 2s 内必须放弃，而不是按 60s 读超时干等
        let (port, _connects) = fake_resin(false);
        let relay = Relay::new(&Cfg {
            base: format!("http://127.0.0.1:{port}"),
            password: "pw".into(),
            platform: "zpool".into(),
        }, "flow-b", no_pages())
        .unwrap();
        let t0 = std::time::Instant::now();
        let got = open_tunnel_with(&relay, "example.com", "443", std::time::Duration::from_secs(2));
        let took = t0.elapsed();
        assert!(got.is_none(), "预算内没打通应返回 None");
        assert!(took < std::time::Duration::from_secs(6), "预算 2s 却花了 {took:?}");
    }

    /// 上游握手**永久挂死**（不响应也不关连接）时：整条 open_tunnel 必须在预算内
    /// 放弃，且不拖死同转发器上的其他等待者（曾经 cold_gate 持锁线程一卡全饿死）。
    #[test]
    fn hung_upstream_cannot_starve_others() {
        use std::io::Read;
        use std::net::TcpListener;

        // 假 Resin：接受 TCP 后读掉 CONNECT，然后永不回应、也不断开
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut c = c;
                    let mut b = [0u8; 1024];
                    loop {
                        let n = c.read(&mut b).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        if b[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    // 读到 CONNECT 后：既不回应也不关闭，读端一直挂着
                    let _ = c.read(&mut b);
                });
            }
        });

        let relay = Relay::new(&Cfg {
            base: format!("http://127.0.0.1:{port}"),
            password: "pw".into(),
            platform: "zpool".into(),
        }, "flow-h", no_pages())
        .unwrap();

        // 线程 A：占着 open_tunnel（预算 3s，会超时被遗弃）
        let r2 = relay.clone();
        let a = std::thread::spawn(move || {
            open_tunnel_with(&r2, "example.com", "443", std::time::Duration::from_secs(3))
        });
        // 主线程 1s 后发起另一个 open_tunnel：不能被 A 饿死，也要在预算内放弃
        std::thread::sleep(std::time::Duration::from_secs(1));
        let r3 = relay.clone();
        let t0 = std::time::Instant::now();
        let b = open_tunnel_with(&r3, "example.com", "443", std::time::Duration::from_secs(3));
        assert!(b.is_none(), "挂死上游下应失败");
        assert!(t0.elapsed() < std::time::Duration::from_secs(8), "B 被饿死：花了 {:?}", t0.elapsed());
        assert!(a.join().unwrap().is_none(), "A 应在预算内放弃");
    }

    /// 本机页面：GET 转发器自己的 /loading 直接应答（origin-form 与绝对形式都拦），不出网
    #[test]
    fn local_pages_served_without_upstream() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let (port, connects) = fake_resin(true);
        let s = sticky_settings(port);
        let url = relay_for_flow(
            &s,
            "flow-g",
            std::sync::Arc::new(|p: &str| {
                if p.starts_with("/loading") {
                    Some((b"<html>hello-loading</html>".to_vec(), "text/html; charset=utf-8"))
                } else {
                    None
                }
            }),
            None,
        )
        .unwrap();
        let addr = url.strip_prefix("http://").unwrap().to_string();

        // ① WebKit 直连（origin-form，Host 指向转发器自己）
        let mut c = TcpStream::connect(&addr).unwrap();
        c.write_all(format!("GET /loading HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = c.read_to_end(&mut buf);
        let resp = String::from_utf8_lossy(&buf).to_string();
        assert!(resp.starts_with("HTTP/1.1 200"), "origin-form 应 200: {resp}");
        assert!(resp.contains("hello-loading"));
        // Host 是别人的不行（不该拦）
        let mut c2 = TcpStream::connect(&addr).unwrap();
        c2.write_all(b"GET /loading HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n").unwrap();
        let mut buf2 = Vec::new();
        let _ = c2.read_to_end(&mut buf2);
        assert!(!String::from_utf8_lossy(&buf2).contains("hello-loading"), "Host 不匹配不该拦");
        drop(c2);
        // 上游一次都没被打扰
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 0, "本机页面不应出网");
        drop_flow_relays(&["flow-g".to_string()]);
    }

    #[test]
    fn flow_proxy_tracks_relay_lifecycle() {
        let (port, _connects) = fake_resin(true);
        let s = sticky_settings(port);
        assert!(flow_proxy("flow-f").is_none(), "没起转发器时应为 None");
        relay_for_flow(&s, "flow-f", no_pages(), None).unwrap();
        let p = flow_proxy("flow-f").expect("转发器在，应能拿到 ureq 代理");
        let u = format!("{p:?}");
        assert!(u.contains("127.0.0.1"), "流程代理应是本机转发器: {u}");
        drop_flow_relays(&["flow-f".to_string()]);
        assert!(flow_proxy("flow-f").is_none(), "回收后应为 None");
    }

    /// 假 SOCKS5 服务端：完成 user-pass 握手，记下 CONNECT 目标，回 `reply`，之后把流
    /// 交给 `after`（模拟目标站）。返回（端口，收到的 CONNECT 目标列表）。
    fn fake_socks5<F>(reply: Vec<u8>, after: F) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&mut std::net::TcpStream) + Send + Sync + 'static,
    {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let targets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let targets2 = targets.clone();
        let after = std::sync::Arc::new(after);
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (t, a, r) = (targets2.clone(), after.clone(), reply.clone());
                std::thread::spawn(move || {
                    let mut c = c;
                    let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                    // 方法协商 → 只认 user-pass(02)
                    let mut m = [0u8; 2];
                    if c.read_exact(&mut m).is_err() || m[0] != 5 {
                        return;
                    }
                    let mut methods = vec![0u8; m[1] as usize];
                    if c.read_exact(&mut methods).is_err() || c.write_all(&[5, 2]).is_err() {
                        return;
                    }
                    // user-pass 子协商：VER ULEN USER PLEN PASS（PLEN 在 USER 之后）
                    let take = |c: &mut std::net::TcpStream, n: usize| -> Option<Vec<u8>> {
                        let mut v = vec![0u8; n];
                        c.read_exact(&mut v).ok()?;
                        Some(v)
                    };
                    if take(&mut c, 1).filter(|v| v[0] == 1).is_none() {
                        return;
                    }
                    let Some(ul) = take(&mut c, 1) else { return };
                    if take(&mut c, ul[0] as usize).is_none() {
                        return;
                    }
                    let Some(pl) = take(&mut c, 1) else { return };
                    if take(&mut c, pl[0] as usize).is_none() {
                        return;
                    }
                    if c.write_all(&[1, 0]).is_err() {
                        return;
                    }
                    // CONNECT 请求：VER CMD RSV ATYP ADDR PORT
                    let mut h = [0u8; 4];
                    if c.read_exact(&mut h).is_err() || h[0] != 5 {
                        return;
                    }
                    let host = match h[3] {
                        1 => match take(&mut c, 4) {
                            Some(a) => format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]),
                            None => return,
                        },
                        3 => match take(&mut c, 1).and_then(|n| take(&mut c, n[0] as usize)) {
                            Some(d) => String::from_utf8_lossy(&d).to_string(),
                            None => return,
                        },
                        _ => return,
                    };
                    let Some(p) = take(&mut c, 2) else { return };
                    t.lock().unwrap().push(format!("{host}:{}", u16::from_be_bytes([p[0], p[1]])));
                    if c.write_all(&r).is_err() {
                        return;
                    }
                    a(&mut c);
                });
            }
        });
        (port, targets)
    }

    /// CONNECT 应答按 ATYP 有三种长度，必须整段读完：少读的尾巴会被当成目标站数据。
    /// Resin 实测回 IPv4 型 10 字节；曾经只读 6 字节，TLS 握手直接 record layer failure。
    #[test]
    fn socks5_reply_is_fully_consumed() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let replies: [(&str, Vec<u8>); 3] = [
            ("ipv4", vec![5, 0, 0, 1, 192, 168, 65, 3, 0xb8, 0x8e]),
            ("domain", [vec![5, 0, 0, 3, 11], b"example.com".to_vec(), vec![0x01, 0xbb]].concat()),
            ("ipv6", [vec![5, 0, 0, 4], vec![0u8; 16], vec![0x01, 0xbb]].concat()),
        ];
        for (kind, reply) in replies {
            let (port, targets) = fake_socks5(reply, |c| {
                // 目标站：收到一个字节才开口，回一段已知净荷后关——流里若残留应答尾巴会排在净荷前面
                let mut ping = [0u8; 1];
                if c.read_exact(&mut ping).is_err() {
                    return;
                }
                let _ = c.write_all(b"clean-payload");
                let _ = c.shutdown(std::net::Shutdown::Write);
                let mut b = [0u8; 64];
                let _ = c.read(&mut b);
            });
            let mut up = TcpStream::connect(("127.0.0.1", port)).unwrap();
            up.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
            assert!(socks5_handshake(&mut up, "example.com:443", "zpool.flow", "pw").is_some(), "{kind}: 握手应成功");
            assert_eq!(*targets.lock().unwrap(), vec!["example.com:443".to_string()], "{kind}: CONNECT 目标");
            up.write_all(b"x").unwrap();
            let mut got = Vec::new();
            up.read_to_end(&mut got).unwrap();
            assert_eq!(got, b"clean-payload", "{kind}: 应答尾巴没读完，混进了净荷");
        }
    }

    #[test]
    fn socks5_reject_is_reported() {
        use std::net::TcpStream;

        let (port, _) = fake_socks5(vec![5, 5, 0, 1, 0, 0, 0, 0, 0, 0], |_| {});
        let mut up = TcpStream::connect(("127.0.0.1", port)).unwrap();
        up.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        assert!(socks5_handshake(&mut up, "example.com:443", "zpool.flow", "pw").is_none());
    }

    /// 全链路：客户端 CONNECT → 转发器 → SOCKS5 上游（应答 IPv4 型 10 字节）→ 目标站。
    /// 客户端收到的必须只有目标站的净荷——「填了 socks5 粘性代理后页面加载不出来」的回归：
    /// 应答少读 4 字节，残留在 TLS 握手前先到了客户端。
    #[test]
    fn connect_via_socks5_upstream_delivers_clean_stream() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let (port, targets) = fake_socks5(vec![5, 0, 0, 1, 192, 168, 65, 3, 0xb8, 0x8e], |c| {
            // 目标站：读到什么回什么
            let mut b = [0u8; 1024];
            loop {
                match c.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if c.write_all(&b[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let mut s = sticky_settings(port);
        s.sticky_proxy_url = Some(format!("socks5://127.0.0.1:{port}"));
        let relay_url = relay_for_flow(&s, "flow-c5", no_pages(), None).unwrap();
        let mut c = TcpStream::connect(relay_url.strip_prefix("http://").unwrap()).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        c.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n").unwrap();
        // 整读 200 应答：残留字节可能跟它同段到达，按「读到 \r\n\r\n」会多读
        const OK: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        let mut head = vec![0u8; OK.len()];
        c.read_exact(&mut head).unwrap();
        assert_eq!(head, OK);
        let hello: &[u8] = b"\x16\x03\x01fake-client-hello";
        c.write_all(hello).unwrap();
        let mut got = vec![0u8; hello.len()];
        c.read_exact(&mut got).unwrap();
        assert_eq!(got, hello, "客户端应只收到目标站回的净荷");
        assert_eq!(*targets.lock().unwrap(), vec!["example.com:443".to_string()], "CONNECT 要经 SOCKS5 打到目标");
        drop(c);
        drop_flow_relays(&["flow-c5".to_string()]);
    }

    /// 管道两端都关了之后函数必须返回：曾经用三方 Barrier 等第二个方向，调用方在 join，
    /// 永远凑不齐——每条连接结束后线程和 fd 都卡死泄漏。
    #[test]
    fn pipe_both_returns_after_both_sides_close() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let pair = || {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let c = l.local_addr().map(|a| std::net::TcpStream::connect(a)).unwrap().unwrap();
            (c, l.accept().unwrap().0)
        };
        let (mut ca, sa) = pair();
        let (mut cb, sb) = pair();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            pipe_both(sa, sb);
            let _ = tx.send(());
        });
        let t10 = Some(std::time::Duration::from_secs(10));
        ca.set_read_timeout(t10).unwrap();
        cb.set_read_timeout(t10).unwrap();
        ca.write_all(b"ping").unwrap();
        let mut b = [0u8; 4];
        cb.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"ping", "a→b 要通");
        cb.write_all(b"pong").unwrap();
        ca.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"pong", "b→a 要通");
        drop(ca);
        drop(cb);
        assert!(rx.recv_timeout(t10.unwrap()).is_ok(), "两端都关了 pipe_both 仍不返回");
    }

    /// 明文 HTTP 经 http 上游：请求行换绝对 URL（缺端口按 80），客户端头逐行保留，
    /// 粘性 Basic 随标准 Proxy-Authorization 带上。曾经请求行后面多拼了一个 `\n`，
    /// 头块当场被截断、Host 和凭据全掉。
    #[test]
    fn plain_http_forward_keeps_headers_and_adds_auth() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let fake = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = fake.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut c, _) = fake.accept().unwrap();
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut head = Vec::new();
            let mut b = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = c.read(&mut b).unwrap();
                assert!(n > 0, "上游在头结束前就断了");
                head.extend_from_slice(&b[..n]);
            }
            tx.send(String::from_utf8(head).unwrap()).unwrap();
            c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nOK-HTTP").unwrap();
            let _ = c.shutdown(std::net::Shutdown::Write);
            let _ = c.read(&mut b);
        });

        let relay_url = relay_for_flow(&sticky_settings(port), "flow-h", no_pages(), None).unwrap();
        let mut c = std::net::TcpStream::connect(relay_url.strip_prefix("http://").unwrap()).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        c.write_all(b"GET http://example.com/path?q=1 HTTP/1.1\r\nHost: example.com\r\nUser-Agent: webkit\r\nProxy-Connection: keep-alive\r\n\r\n")
            .unwrap();
        let mut resp = Vec::new();
        c.read_to_end(&mut resp).unwrap();
        assert!(resp.ends_with(b"OK-HTTP"), "上游应答要透传回客户端: {resp:?}");
        let head = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert!(
            head.starts_with("GET http://example.com:80/path?q=1 HTTP/1.1\r\nHost: example.com\r\nUser-Agent: webkit\r\n"),
            "请求行/头要各占一行: {head:?}"
        );
        let want = format!("\r\nProxy-Authorization: Basic {}\r\n\r\n", b64encode("zpool.flow-h:secretpw"));
        assert!(head.ends_with(&want), "粘性 Basic 要随标准头带给 Resin: {head:?}");
        drop(c);
        drop_flow_relays(&["flow-h".to_string()]);
    }

    /// 明文 HTTP 经 socks5 上游：隧道已直通目标站，请求行要换成源形式，且**不能**带
    /// Proxy-Authorization / Proxy-Connection——那是 Resin 的粘性凭据，带给目标站就是泄露。
    #[test]
    fn plain_http_via_socks_sends_origin_form_without_credentials() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let got: std::sync::Arc<std::sync::Mutex<Option<String>>> = std::sync::Arc::new(std::sync::Mutex::new(None));
        let got2 = got.clone();
        let (port, targets) = fake_socks5(vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0], move |c| {
            // 目标站：读请求头，回 200
            let mut head = Vec::new();
            let mut b = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = c.read(&mut b).unwrap_or(0);
                if n == 0 {
                    return;
                }
                head.extend_from_slice(&b[..n]);
            }
            *got2.lock().unwrap() = Some(String::from_utf8(head).unwrap());
            let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nOK-SOCK");
            let _ = c.shutdown(std::net::Shutdown::Write);
            let _ = c.read(&mut b);
        });
        let mut s = sticky_settings(port);
        s.sticky_proxy_url = Some(format!("socks5://127.0.0.1:{port}"));
        let relay_url = relay_for_flow(&s, "flow-s", no_pages(), None).unwrap();
        let mut c = TcpStream::connect(relay_url.strip_prefix("http://").unwrap()).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        c.write_all(
            b"GET http://example.com/path?q=1 HTTP/1.1\r\nHost: example.com\r\nProxy-Connection: keep-alive\r\nProxy-Authorization: Basic whatever\r\n\r\n",
        )
        .unwrap();
        let mut resp = Vec::new();
        c.read_to_end(&mut resp).unwrap();
        assert!(resp.ends_with(b"OK-SOCK"), "目标站应答要透传回客户端: {resp:?}");
        assert_eq!(*targets.lock().unwrap(), vec!["example.com:80".to_string()], "明文缺端口按 80 经 SOCKS 连目标");
        let head = got.lock().unwrap().clone().expect("目标站应收到请求");
        assert_eq!(head, "GET /path?q=1 HTTP/1.1\r\nHost: example.com\r\n\r\n", "源形式 + 不带代理专用头");
        assert!(!head.contains("secretpw"), "Resin 凭据不能泄露给目标站");
        drop(c);
        drop_flow_relays(&["flow-s".to_string()]);
    }

    /// 验证码等阿里云系域名必须绕过粘性代理直连：走 Resin 吃冷隧道 15~70s，注册页
    /// 的滑块/设备风控加载干等。e2e 断言：假 Resin 只能见到 Z.ai 的 CONNECT，验证码
    /// 域名的 CONNECT 由 relay 直接应答（直连真网回 200、DNS 失败回 502 都算——
    /// 关键是**不过上游**；万一漏到上游，目标列表里就会出现验证码域名）。
    #[test]
    fn aliyun_captcha_domains_bypass_sticky_upstream() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        // 后缀匹配本身：用户实测的两个验证码域名都要命中
        assert!(is_bypass_host("cloudauth-device-dualstack.cn-shanghai.aliyuncs.com"));
        assert!(is_bypass_host("no8xfe.captcha-open.aliyuncs.com"));
        assert!(is_bypass_host("g.alicdn.com"), "验证码 SDK 常驻阿里 CDN，也要直连");
        assert!(is_bypass_host("aliyuncs.com"));
        assert!(!is_bypass_host("chat.z.ai"), "Z.ai 流量必须保持粘性");
        assert!(!is_bypass_host("zcode.z.ai"));
        assert!(!is_bypass_host("evilaliyuncs.com"), "后缀要点锚定，杂牌域名不放行");

        let (port, targets) = fake_socks5(vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0], |_| {});
        let mut s = sticky_settings(port);
        s.sticky_proxy_url = Some(format!("socks5://127.0.0.1:{port}"));
        let relay_url = relay_for_flow(&s, "flow-b", no_pages(), None).unwrap();
        let relay_addr = relay_url.strip_prefix("http://").unwrap().to_string();

        // 验证码域名：不许惊动上游
        let mut c = TcpStream::connect(&relay_addr).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(30))).unwrap();
        c.write_all(
            b"CONNECT cloudauth-device-dualstack.cn-shanghai.aliyuncs.com:443 HTTP/1.1\r\nHost: cloudauth-device-dualstack.cn-shanghai.aliyuncs.com:443\r\n\r\n",
        )
        .unwrap();
        let mut buf = [0u8; 64];
        let n = c.read(&mut buf).unwrap_or(0);
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.starts_with("HTTP/1.1 200") || resp.starts_with("HTTP/1.1 502"),
            "验证码域名应由 relay 直连直接应答: {resp}"
        );
        drop(c);

        // 对照组：Z.ai 域名仍走粘性上游
        let mut c2 = TcpStream::connect(&relay_addr).unwrap();
        c2.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        c2.write_all(b"CONNECT chat.z.ai:443 HTTP/1.1\r\nHost: chat.z.ai:443\r\n\r\n").unwrap();
        let mut buf2 = [0u8; 64];
        let n2 = c2.read(&mut buf2).unwrap_or(0);
        assert!(n2 > 0 && buf2.starts_with(b"HTTP/1.1 200"), "Z.ai 域名应经粘性隧道 200");
        drop(c2);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(
            *targets.lock().unwrap(),
            vec!["chat.z.ai:443".to_string()],
            "粘性上游只该见到 Z.ai 的 CONNECT，验证码域名不得经过"
        );
        drop_flow_relays(&["flow-b".to_string()]);
    }

    /// 真实 Resin 端到端冒烟（默认忽略，显式跑：`ZPOOL_RESIN_SMOKE=1 cargo test --lib real_resin -- --ignored --nocapture`）。
    ///
    /// 走生产链路全量：读 `~/.zcode-pool/settings.json` 的粘性配置 → `relay_for_flow`
    /// （带预开隧道，同生产 `preopen_target`）→ 本机 CONNECT → SOCKS5 握手（应答整段
    /// 读完）→ rustls 完整 TLS 请求。任何 HTTP 应答都证明整条链路通：曾经 CONNECT
    /// 请求头多一个字节（Resin 直接断开）、应答尾巴没读完（TLS record layer failure）、
    /// accept 线程 ~1s 后自尽（加载页之后全部连不上）——这三种都在这条链上现形。
    /// 明文 80 端口别用作冒烟目标：Resin 出口实测拒 80（rep=1），与 relay 无关。
    /// 身份固定用 `平台.smoke-e2e`，不产生新 Resin 身份。
    #[test]
    #[ignore = "依赖真实 Resin 与 ~/.zcode-pool/settings.json，显式触发"]
    fn real_resin_smoke() {
        if std::env::var("ZPOOL_RESIN_SMOKE").unwrap_or_default() != "1" {
            eprintln!("跳过：未设 ZPOOL_RESIN_SMOKE=1");
            return;
        }
        let s = crate::store::load_settings(&crate::store::Paths::detect());
        let Some(cfg) = Cfg::from_settings(&s) else {
            eprintln!("跳过：粘性代理未配置");
            return;
        };
        eprintln!("冒烟目标 {}，平台 {}", cfg.base, cfg.platform);

        // 与生产一致：预开 init 目标的隧道 + 窗口/流程同源转发器
        let relay_url =
            relay_for_flow(&s, "smoke-e2e", no_pages(), Some(("example.com", "443"))).expect("转发器应能起");
        // 等预开隧道进槽（真隧道 1~70s 不等；最多等 75s，没进槽也不失败，走现开）
        for _ in 0..150 {
            let parked = (*FLOW_RELAYS)
                .read()
                .unwrap()
                .get("smoke-e2e")
                .map(|r| r.parked.lock().unwrap().is_some())
                .unwrap_or(false);
            if parked {
                eprintln!("预开隧道已就位");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }

        // 像 webview / 流程请求一样：经转发器做一次完整 https 请求（rustls 走 CONNECT）
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_secs(130))
            .timeout(std::time::Duration::from_secs(240))
            .proxy(ureq::Proxy::new(&relay_url).expect("转发器 URL 应能当代理"))
            .build();
        let resp = agent
            .get("https://example.com")
            .set("User-Agent", "zpool-smoke")
            .call()
            .expect("经转发器的 https 请求应成功");
        eprintln!("冒烟通过：{} {}", resp.status(), resp.get_url());
        assert!(resp.status() >= 200, "应拿到真实 HTTP 应答");

        drop_flow_relays(&["smoke-e2e".to_string()]);
    }
}

/// 测试用：从 map 里取某 flow 转发器的端口。
#[cfg(test)]
fn relay_port(flow: &str) -> u16 {
    let url = (*FLOW_RELAYS).read().unwrap()[flow].url.clone();
    url.rsplit(':').next().unwrap().parse().unwrap()
}
