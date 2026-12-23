//! 模型请求的 `system` 信封 —— 三块固定文本。
//!
//! 上游 Start Plan 账号对 `system` 做**逐字节指纹**校验：块数、每块的 `cache_control`、
//! 以及每块的内容都必须和官方客户端发的一致，差一个字符就是 `405 / code 3012`
//! 「你的 Start Plan 因违规使用（例如将其代理到非 ZCode 客户端）已被停用」。
//! 实测加第 4 块也会 3012，所以调用方自带的 `system` 由 `gateway::external_body`
//! 折进第 3 块，而不是追加。
//!
//! 文本抄自 AutoZcoder 的 `zcode_gateway/zcode_bootstrap.py`
//! （`ZCODE_IDENTITY` / `ZCODE_HARNESS` / `ZCODE_OUTPUT_STYLE`），
//! 并与真机 4.2.0 客户端自己的 rollout 日志逐字节对过。
//!
//! 以前这里是「从 `/Applications/ZCode.app/.../zcode.cjs` 现场抽取」的一条 1700 行
//! 解析器。抽取路径在客户端更新后反复对不上号（3012），而这三块文本本身是稳定的，
//! 于是整条解析链路删掉 —— 少一次安装目录依赖，也少一处 3012 的来源。
//! 覆盖文件 `system_prompt.json` 的读法一并去掉：要换信封就改这里重新编译。

use serde_json::{json, Value};

/// 第 1 块：固定前缀。身份段拼在它下面（见 `ZCODE_HARNESS`）。
/// 这一块**不带** `cache_control`，另两块带。
const PROMPT_PREFIX: &str = "You are ZCode, an interactive agent";

/// 第 2 块：身份段 + Harness。
///
/// 开头那个 `\n` 是**内容**不是排版：官方客户端就是 `\n` 起头，
/// 少了它逐字节比对就不过（AutoZcoder 对过，真机 rollout 日志也对过）。
const ZCODE_HARNESS: &str = "\nYou are an agent working with the user toward their goals, using your own judgment along the way.\n\nIMPORTANT: Assist with authorized security testing, defensive security, CTF challenges, and educational contexts. Refuse requests for destructive techniques, DoS attacks, mass targeting, supply chain compromise, or detection evasion for malicious purposes. Dual-use security tools (C2 frameworks, credential testing, exploit development) require clear authorization context: pentesting engagements, CTF competitions, security research, or defensive use cases.\n\n# Harness\n - Text you output outside of tool use is displayed to the user as Github-flavored markdown in a terminal.\n - Tools run behind a user-selected permission mode; a denied call means the user declined it — adjust, don't retry verbatim.\n - `<system-reminder>` tags in messages and tool results are injected by the harness, not the user. Hooks may intercept tool calls; treat hook output as user feedback.\n - Prefer the dedicated file/search tools over shell commands when one fits. Independent tool calls can run in parallel in one response.\n - Reference code as `file_path:line_number` — it's clickable.";

/// 第 3 块：Output style。调用方的 `system` 折到这里。
const OUTPUT_STYLE: &str = "\n\nWrite code that reads like the surrounding code: match its comment density, naming, and idiom.";

/// 官方客户端的三块系统提示词。
pub fn system_blocks() -> Vec<Value> {
    vec![
        json!({ "type": "text", "text": PROMPT_PREFIX }),
        json!({
            "type": "text",
            "text": ZCODE_HARNESS,
            "cache_control": { "type": "ephemeral" }
        }),
        json!({
            "type": "text",
            "text": OUTPUT_STYLE,
            "cache_control": { "type": "ephemeral" }
        }),
    ]
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_blocks_with_expected_cache_control() {
        let b = system_blocks();
        assert_eq!(b.len(), 3);
        for (i, block) in b.iter().enumerate() {
            assert_eq!(block["type"], "text", "block {i}");
            let cc = block.get("cache_control").and_then(|c| c.get("type"));
            if i == 0 {
                assert!(cc.is_none(), "block0 不该有 cache_control");
            } else {
                assert_eq!(cc, Some(&json!("ephemeral")), "block {i}");
            }
        }
    }

    #[test]
    fn harness_starts_with_a_newline() {
        // 少了这个 `\n` 就是 3012，而且从错误信息里完全看不出来。
        assert!(ZCODE_HARNESS.starts_with('\n'));
        assert!(ZCODE_HARNESS.trim_start().starts_with("You are an agent working"));
    }

    #[test]
    fn no_silent_degradation_markers() {
        // 以前从 zcode.cjs 现场抽取，抽歪了会把这些字面量原样发出去。
        // 现在文本是写死的，留个测试钉住。
        for (i, block) in system_blocks().iter().enumerate() {
            let t = block["text"].as_str().unwrap();
            for pat in ["undefined", "[object", "${", ",,"] {
                assert!(!t.contains(pat), "block{i} 含 {pat:?}");
            }
        }
    }
}