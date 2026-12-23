use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

pub const PREFIX: &str = "enc:v1:";

/// v2 信封：`enc:v2:<platform>:<key-id>:<nonce>.<tag>.<ct>`。
///
/// ZCode 客户端 4.x 回写 credentials.json 用的是这个格式 —— 比 v1 多两段
/// `<platform>` 和 `<key-id>`，载荷仍是 12 字节 nonce + 16 字节 tag 的 AES-256-GCM。
///
/// 以前 `is_encrypted` 只认 `enc:v1:`，于是 v2 的值被当成**明文**：
/// `identity_with_secret` 拿整串密文当 provider，去拼 `oauth:enc:v2:…:user_info`，
/// 查不到就返回全 None 的 Identity —— 账号去重因此整个失效
/// （症状：每切一次号，账号列表长一个 `Auto MM-DD HHMM`）。
pub const PREFIX_V2: &str = "enc:v2:";

/// `enc:v1:` 或 `enc:v2:` 都算加密。
pub fn is_encrypted(v: &str) -> bool {
    v.starts_with(PREFIX) || v.starts_with(PREFIX_V2)
}

pub fn node_platform_for<'a>(os: &'a str) -> &'a str {
    match os {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn node_os() -> &'static str {
    node_platform_for(std::env::consts::OS)
}

fn pick_username(username: Option<&str>, user: Option<&str>, logname: Option<&str>) -> String {
    username
        .or(user)
        .or(logname)
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(not(windows))]
fn passwd_username() -> Option<String> {
    let out = std::process::Command::new("id")
        .arg("-un")
        .output()
        .ok()?;
    let n = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!n.is_empty()).then_some(n)
}

fn compose_fallback_secret(platform: &str, home: &str, username: &str) -> String {
    format!("zcode-credential-fallback:{}:{}:{}", platform, home, username)
}

pub fn default_secret(home: &Path) -> String {
    if let Ok(s) = std::env::var("ZCODE_CREDENTIAL_SECRET") {
        return s;
    }
    #[cfg(windows)]
    let primary = std::env::var("USERNAME").ok();
    #[cfg(not(windows))]
    let primary = passwd_username().or_else(|| std::env::var("USER").ok());
    let username = pick_username(
        primary.as_deref(),
        std::env::var("USER").ok().as_deref(),
        std::env::var("LOGNAME").ok().as_deref(),
    );
    compose_fallback_secret(node_os(), &home.display().to_string(), &username)
}

/// 从 macOS 钥匙串里读 ZCode 客户端自己的加密密钥。
///
/// 客户端 4.x 不再用「用户名拼出来的兜底 secret」加密凭证，而是随机生成 32 字节
/// 存进钥匙串：service `ZCode Credential Encryption`，account 是该密钥的
/// `sha256(...).hex.slice(0,24)` 指纹。所以 `auto_preserve` 存下来的 `enc:v2`
/// 用兜底 secret **解不开** —— 存进去的是一个认不出身份的号，每切一次号长一个
/// `Auto MM-DD HHMM`。
///
/// 服务名 / account 名与 `lkt()` / `QBa()` 对齐（zcode.cjs 里的
/// `sha256(key).toString("hex").slice(0,24)`）。
#[cfg(target_os = "macos")]
fn keyring_secret() -> Option<String> {
    const SERVICE: &str = "ZCode Credential Encryption";
    let out = std::process::Command::new("security")
        .args(["find-generic-password", "-s", SERVICE, "-w"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    // 钥匙串里存的是 base64url 的 32 字节密钥。
    let key = URL_SAFE_NO_PAD
        .decode(raw.trim_end_matches('='))
        .ok()
        .filter(|b| b.len() == 32)?;
    Some(URL_SAFE_NO_PAD.encode(key))
}

#[cfg(not(target_os = "macos"))]
fn keyring_secret() -> Option<String> {
    None
}

/// 测试缝：`ZCODE_POOL_RING_KEY` 给了就当钥匙串那把用，
/// 好让 raw 密钥那条路不依赖真机钥匙串也能测。
fn keyring_secret_override() -> Option<String> {
    match std::env::var("ZCODE_POOL_RING_KEY") {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => keyring_secret(),
    }
}

/// `enc:v2` 头里那段 key-id —— `sha256(key).hex` 的前 24 位。
/// 用来在一串候选密钥里认出**哪一把**解得开这个值。
fn key_id_of(key: &str) -> Option<String> {
    let b = URL_SAFE_NO_PAD.decode(key.trim_end_matches('=')).ok()?;
    let d = Sha256::digest(&b);
    Some(d.iter().map(|x| format!("{x:02x}")).collect::<String>()[..24].to_string())
}

/// 一把候选密钥。
///
/// `raw` 为真时 `secret` 本身**就是** AES-256 的 32 字节（base64url 编码后存放），
/// 直接当密钥用 —— 钥匙串那把是这样。为假时走 `derive_key()`（`sha256(字符串)`），
/// 也就是老的兜底 secret 那条路。
#[derive(Clone, Copy)]
struct Candidate<'a> {
    secret: &'a str,
    raw: bool,
}

fn derive_key(secret: &str) -> [u8; 32] {
    let d = Sha256::digest(secret.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

/// 用一把钥匙解一个值。
fn decrypt_one(value: &str, cand: Candidate<'_>) -> Result<String, String> {
    // v2 剥掉 `enc:v2:<platform>:<key-id>:` 这一段头，剩下的三段和 v1 完全同构。
    let body = if let Some(rest) = value.strip_prefix(PREFIX_V2) {
        // 剥掉前两段：`<platform>:<key-id>:`。
        //
        // 按 `:` 切比按位置切稳 —— base64url 的字母表是 `A-Za-z0-9-_`，
        // 三段载荷里都不含 `:`，所以前两个 `:` 一定是那两个分隔符。
        // （rfind 会切到载荷里去，inner find 的偏移又是相对的，两个方向都会静默解坏。）
        let mut cols = rest.splitn(3, ':');
        match (cols.next(), cols.next(), cols.next()) {
            (Some(_platform), Some(_keyid), Some(body)) => body,
            _ => return Err("enc:v2 头段不足（应为 platform:key-id:…）".into()),
        }
    } else {
        value
            .strip_prefix(PREFIX)
            .ok_or_else(|| format!("不是 {PREFIX} / {PREFIX_V2} 格式"))?
    };
    let parts: Vec<&str> = body.split('.').collect();
    if parts.len() != 3 {
        return Err("enc:v1/v2 格式不正确（应为 nonce.tag.ct 三段）".into());
    }
    let nonce_b = URL_SAFE_NO_PAD.decode(parts[0]).map_err(|e| format!("nonce 解码失败：{e}"))?;
    let tag_b = URL_SAFE_NO_PAD.decode(parts[1]).map_err(|e| format!("tag 解码失败：{e}"))?;
    let ct_b = URL_SAFE_NO_PAD.decode(parts[2]).map_err(|e| format!("密文解码失败：{e}"))?;
    if nonce_b.len() != 12 {
        return Err("nonce 长度异常".into());
    }
    // 钥匙串那把是 raw 32 字节，直接用；兜底 secret 还是 sha256(字符串)。
    let key: [u8; 32] = if cand.raw {
        URL_SAFE_NO_PAD
            .decode(cand.secret.trim_end_matches('='))
            .map_err(|e| format!("密钥 base64url 解码失败：{e}"))?
            .try_into()
            .map_err(|_| "密钥长度不是 32 字节".to_string())?
    } else {
        derive_key(cand.secret)
    };
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("密钥初始化失败：{e}"))?;
    let mut buf = ct_b.clone();
    buf.extend_from_slice(&tag_b);
    let pt = cipher
        .decrypt(Nonce::from_slice(&nonce_b), buf.as_slice())
        .map_err(|_| "解密失败（密钥不匹配或数据损坏）".to_string())?;
    Ok(String::from_utf8_lossy(&pt).to_string())
}

/// 解密，**两把钥匙都试**。
///
/// `enc:v2` 的头里带着 key-id（`sha256(key).hex[:24]`），所以先按它挑：
///
///   - 头里的 key-id 等于钥匙串密钥的 → 直接用钥匙串那把；
///   - 否则（v1、或 keyring 还没读到）→ 用传进来的兜底 secret。
///
/// 顺序很重要：客户端 4.x 写出来的是**钥匙串**那把加密的，而 `default_secret`
/// 返回的是兜底 secret。只试兜底的话，`auto_preserve` 存进池子的 `enc:v2`
/// 全都解不开，于是每个副本都被当成一个新号（每切一次号长一个 `Auto MM-DD HHMM`）。
///
/// key-id 对不上时也会再试一遍另一把 —— 兜底成本是一次 GCM 校验，
/// 比「认不出身份 → 多存一个号」便宜得多。
pub fn decrypt_with_secret(value: &str, secret: &str) -> Result<String, String> {
    let want = value
        .strip_prefix(PREFIX_V2)
        .and_then(|r| r.splitn(3, ':').nth(1))
        .filter(|kid| !kid.is_empty());

    let ring = keyring_secret_override();
    let ring_first = ring
        .as_deref()
        .map(|k| want.map(|w| key_id_of(k).as_deref() == Some(w)).unwrap_or(false))
        .unwrap_or(false);
    let mut order: Vec<Candidate> = vec![Candidate { secret, raw: false }];
    if let Some(k) = ring.as_deref() {
        let c = Candidate { secret: k, raw: true };
        if ring_first {
            order.insert(0, c);
        } else {
            order.push(c);
        }
    }

    let mut last = String::from("没有可用的密钥");
    for cand in order {
        match decrypt_one(value, cand) {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    Err(last)
}

pub fn decrypt_json_opt(value: Option<&str>, secret: &str) -> Option<Value> {
    let v = value?;
    let plain = if is_encrypted(v) { decrypt_with_secret(v, secret).ok()? } else { v.to_string() };
    serde_json::from_str(&plain).ok()
}

pub fn decode_jwt(jwt: &str) -> Option<Value> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    if payload.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Identity {
    pub provider: String,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub user_id: Option<String>,
}

impl Identity {
    pub fn label(&self) -> Option<String> {
        self.display_name
            .clone()
            .or_else(|| self.username.clone())
            .or_else(|| self.email.clone())
    }
}

pub fn identity_with_secret(creds: &Value, secret: &str) -> Identity {
    let mut id = Identity { provider: "bigmodel".into(), ..Default::default() };
    let map = match creds.as_object() {
        Some(m) => m,
        None => return id,
    };
    if let Some(ap) = map.get("oauth:active_provider").and_then(|v| v.as_str()) {
        let plain = if is_encrypted(ap) { decrypt_with_secret(ap, secret).ok() } else { Some(ap.to_string()) };
        if let Some(p) = plain.filter(|p| !p.is_empty()) {
            id.provider = p;
        }
    }
    let ui_key = format!("oauth:{}:user_info", id.provider);
    let ui = map
        .get(ui_key.as_str())
        .and_then(|v| v.as_str())
        .and_then(|v| decrypt_json_opt(Some(v), secret));
    if let Some(ui) = ui {
        id.username = ui.get("username").and_then(|v| v.as_str()).map(String::from);
        id.display_name = ui.get("displayName").and_then(|v| v.as_str()).map(String::from);
        id.email = ui
            .get("email")
            .and_then(|v| v.as_str())
            .or_else(|| ui.get("rawProfile").and_then(|r| r.get("email")).and_then(|v| v.as_str()))
            .map(String::from);
        if let Some(uid) = ui.get("id").filter(|v| !v.is_null()) {
            id.user_id = uid.as_str().map(String::from).or_else(|| serde_json::to_string(uid).ok());
        }
    }
    if id.user_id.is_none() {
        let at_key = format!("oauth:{}:access_token", id.provider);
        if let Some(at) = map.get(at_key.as_str()).and_then(|v| v.as_str()) {
            let plain = if is_encrypted(at) { decrypt_with_secret(at, secret).ok() } else { Some(at.to_string()) };
            if let Some(jwt) = plain.as_deref().and_then(decode_jwt) {
                id.user_id = jwt
                    .get("user_id")
                    .or_else(|| jwt.get("sub"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
            }
        }
    }
    id
}

pub fn account_identity(creds: &Value, home: &Path) -> Identity {
    identity_with_secret(creds, &default_secret(home))
}
