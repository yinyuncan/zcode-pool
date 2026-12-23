use serde::{Deserialize, Serialize};
use std::path::Path;

pub const STATUS_NEW: &str = "new";
pub const STATUS_VERIFIED: &str = "verified";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_INVALID: &str = "invalid";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MailAccount {
    pub email: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default)]
    pub verified_at: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub created_at: String,
}

fn default_status() -> String {
    STATUS_NEW.to_string()
}

#[derive(Serialize, Clone, Debug)]
pub struct Summary {
    pub email: String,
    pub status: String,
    pub verified_at: Option<String>,
    pub note: Option<String>,
    pub has_token: bool,
    pub created_at: String,
}

impl MailAccount {
    pub fn to_summary(&self) -> Summary {
        Summary {
            email: self.email.clone(),
            status: self.status.clone(),
            verified_at: self.verified_at.clone(),
            note: self.note.clone(),
            has_token: !self.refresh_token.trim().is_empty(),
            created_at: self.created_at.clone(),
        }
    }
}

fn pool_file(root: &Path) -> std::path::PathBuf {
    root.join("mail.json")
}

pub fn load(root: &Path) -> Vec<MailAccount> {
    let raw = match std::fs::read_to_string(pool_file(root)) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(serde_json::Value::Array(a)) => {
            serde_json::from_value(serde_json::Value::Array(a)).unwrap_or_default()
        }
        Ok(v) => serde_json::from_value(v.get("accounts").cloned().unwrap_or(serde_json::Value::Array(vec![]))).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub fn save(root: &Path, accounts: &[MailAccount]) -> Result<(), String> {
    std::fs::create_dir_all(root)
        .map_err(|e| crate::i18n::trf("err.pool.write", &[("e", &e.to_string())]))?;
    let doc = serde_json::json!({
        "format": "zpool-mail-pool",
        "version": 1,
        "accounts": accounts,
    });
    let body = serde_json::to_string_pretty(&doc)
        .map_err(|e| crate::i18n::trf("err.pool.write", &[("e", &e.to_string())]))?;
    std::fs::write(pool_file(root), body)
        .map_err(|e| crate::i18n::trf("err.pool.write", &[("e", &e.to_string())]))
}

pub fn find<'a>(accounts: &'a [MailAccount], email: &str) -> Option<&'a MailAccount> {
    let e = email.trim().to_ascii_lowercase();
    accounts.iter().find(|a| a.email.to_ascii_lowercase() == e)
}

/// 就地把命中的号改回「未验证」，返回改了几个。
///
/// 从 `pool_reset_many` 里抽出来是为了能单测 —— 那个命令要 `AppHandle` +
/// `store_guard`，宏包着测不了。
///
/// - `emails` 非空：**点名**重置，`statuses` 不参与（哪怕已验证的也重置）。
/// - `emails` 为空：按 `statuses` 筛；`statuses` 也空 = 除 `verified` 外全重置
///   （已验证的是真号，重置了会被当成新号再注册一遍）。
pub fn reset_pick(accounts: &mut [MailAccount], emails: &[String], statuses: &[String]) -> usize {
    let by_email: Vec<String> = emails.iter().map(|e| e.trim().to_ascii_lowercase()).collect();
    let mut reset = 0usize;
    for a in accounts.iter_mut() {
        let hit = if by_email.is_empty() {
            if a.status == STATUS_VERIFIED {
                false
            } else if statuses.is_empty() {
                true
            } else {
                statuses.iter().any(|s| s == &a.status)
            }
        } else {
            by_email.iter().any(|e| *e == a.email.trim().to_ascii_lowercase())
        };
        if !hit {
            continue;
        }
        a.status = STATUS_NEW.to_string();
        a.verified_at = None;
        a.note = None;
        reset += 1;
    }
    reset
}

pub fn set_status(root: &Path, email: &str, status: &str, note: Option<String>) -> Result<(), String> {
    let mut accounts = load(root);
    if let Some(a) = find_mut(&mut accounts, email) {
        a.status = status.to_string();
        a.note = note;
        if status == STATUS_VERIFIED {
            a.verified_at = Some(crate::store::now_ts());
        }
        save(root, &accounts)?;
    }
    Ok(())
}

pub fn find_mut<'a>(accounts: &'a mut [MailAccount], email: &str) -> Option<&'a mut MailAccount> {
    let e = email.trim().to_ascii_lowercase();
    accounts.iter_mut().find(|a| a.email.to_ascii_lowercase() == e)
}

pub fn parse_lines(raw: &str) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split("----").collect();
        let email = f.first().copied().unwrap_or("").trim();
        if !email.contains('@') {
            continue;
        }
        let password = f.get(1).copied().unwrap_or("").trim();
        let client_id = f.get(2).copied().unwrap_or("").trim();
        let refresh_token = f.get(3).copied().unwrap_or("").trim();
        out.push((
            email.to_string(),
            password.to_string(),
            client_id.to_string(),
            refresh_token.to_string(),
        ));
    }
    out
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ImportResult {
    pub added: usize,
    pub skipped: usize,
    pub total_parsed: usize,
}

pub fn import(accounts: &mut Vec<MailAccount>, raw: &str, now: String) -> ImportResult {
    let parsed = parse_lines(raw);
    let mut r = ImportResult {
        total_parsed: parsed.len(),
        ..Default::default()
    };
    for (email, password, client_id, refresh_token) in parsed {
        if find(accounts, &email).is_some() {
            r.skipped += 1;
            continue;
        }
        accounts.push(MailAccount {
            email,
            password,
            client_id,
            refresh_token,
            status: STATUS_NEW.to_string(),
            verified_at: None,
            note: None,
            created_at: now.clone(),
        });
        r.added += 1;
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_four_fields() {
        let raw = "someone@example.com----pw123----00000000-0000----T.SAMPLE_token";
        let v = parse_lines(raw);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, "someone@example.com");
        assert_eq!(v[0].1, "pw123");
        assert_eq!(v[0].2, "00000000-0000");
        assert_eq!(v[0].3, "T.SAMPLE_token");
    }

    #[test]
    fn skips_bom_blank_comment_and_malformed() {
        let raw = "\u{feff}a@b.com----p1----c----r\n\n# c\nnot-an-email----pw\nfoo@bar.com\n";
        let v = parse_lines(raw);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].0, "a@b.com");
        assert_eq!(v[1].0, "foo@bar.com");
        assert_eq!(v[1].1, "");
    }

    /// 重置逻辑本身（`pool_reset_many` 的那段筛选）。
    ///
    /// 抽成自由函数是为了能测 —— 它原本埋在 `#[tauri::command]` 里，
    /// 而那个宏要 `AppHandle` / `store_guard`，单测起不来。
    #[test]
    fn reset_picks_the_right_statuses() {
        let mk = |email: &str, status: &str| MailAccount {
            email: email.into(),
            password: "p".into(),
            client_id: String::new(),
            refresh_token: String::new(),
            status: status.into(),
            verified_at: Some("2026-12-20 10:00".into()),
            note: Some("旧备注".into()),
            created_at: String::new(),
        };
        let mut acc = vec![
            mk("a@b.com", STATUS_NEW),
            mk("b@b.com", STATUS_FAILED),
            mk("c@b.com", STATUS_INVALID),
            mk("d@b.com", STATUS_VERIFIED),
        ];

        // 按状态筛：failed + invalid，verified 不动
        let n = reset_pick(&mut acc, &[], &["failed".into(), "invalid".into()]);
        assert_eq!(n, 2);
        assert_eq!(acc[1].status, STATUS_NEW);
        assert_eq!(acc[2].status, STATUS_NEW);
        assert_eq!(acc[0].status, STATUS_NEW, "本来就是 new 的也重写一遍，无所谓");
        assert_eq!(acc[3].status, STATUS_VERIFIED, "已验证的不能被重置");
        assert!(acc[1].verified_at.is_none(), "重置要清掉验证时间");
        assert!(acc[1].note.is_none(), "重置要清掉旧备注");

        // statuses 为空 = 除 verified 外全重置
        let mut acc2 = vec![mk("a@b.com", STATUS_NEW), mk("b@b.com", STATUS_FAILED), mk("d@b.com", STATUS_VERIFIED)];
        assert_eq!(reset_pick(&mut acc2, &[], &[]), 2);
        assert_eq!(acc2[2].status, STATUS_VERIFIED);

        // 按邮箱筛：无视状态，点名重置（含已验证的）
        let mut acc3 = vec![mk("a@b.com", STATUS_NEW), mk("b@b.com", STATUS_FAILED), mk("d@b.com", STATUS_VERIFIED)];
        assert_eq!(reset_pick(&mut acc3, &["D@b.com".into()], &["failed".into()]), 1);
        assert_eq!(acc3[2].status, STATUS_NEW, "点名就该重置，哪怕已验证");
        assert_eq!(acc3[1].status, STATUS_FAILED, "emails 非空时 statuses 不参与");

        // 一个都没命中
        let mut acc4 = vec![mk("a@b.com", STATUS_VERIFIED)];
        assert_eq!(reset_pick(&mut acc4, &[], &["failed".into()]), 0);
    }

    #[test]
    fn import_dedups_by_email_keeps_existing() {
        let mut acc = vec![MailAccount {
            email: "a@b.com".into(),
            password: "old".into(),
            client_id: String::new(),
            refresh_token: String::new(),
            status: STATUS_VERIFIED.into(),
            verified_at: None,
            note: None,
            created_at: String::new(),
        }];
        let r = import(&mut acc, "a@b.com----new----c----r\nc@d.com----p----c----r\n", "now".into());
        assert_eq!(r.added, 1);
        assert_eq!(r.skipped, 1);
        assert_eq!(acc.len(), 2);
        assert_eq!(acc[0].password, "old", "已存在的不能被覆盖");
        assert_eq!(acc[1].status, STATUS_NEW);
    }
}
