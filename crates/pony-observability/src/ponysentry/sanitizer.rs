use regex::{Captures, Regex};
use serde_json::Value;
use std::sync::LazyLock;

const REDACTED_SECRET: &str = "[REDACTED_SECRET]";
const REDACTED_PRIVATE_KEY: &str = "[REDACTED_PRIVATE_KEY]";
const REDACTED_EMAIL: &str = "[REDACTED_EMAIL]";
const MAX_JSON_DEPTH: usize = 32;
const MAX_EMBEDDED_JSON_DEPTH: usize = 3;

static RE_UNIX_HOME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"/home/[^/\s]+").ok());
static RE_MAC_HOME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"/Users/[^/\s]+").ok());
static RE_WIN_HOME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)[A-Za-z]:\\Users\\[^\s\\]+").ok());

// ── 裸 token / 密码哈希 / 私钥块形态（P0-1 安全前置）─────────────────────────────
//
// 设计原则（对照 deepseek-harness 凭据边界与 fail-closed 原则）：
// 1. 不依赖输入格式完整闭合：截断的 JWT、未闭合的 JSON 字符串、截断的 PEM 私钥块均必须脱敏。
// 2. 不依赖脆弱的正则回溯：键值脱敏改用 O(n) 零回溯词法扫描器，统一覆盖前缀变量名（如
//    `VOLC_API_KEY`、`root_password`、`X-Api-Key`）、JSON 转义引号 `\"`、三引号、`f"..."` 与未闭合截断引号。
// 3. 精准防误伤：保留 `Authorization: Bearer [REDACTED_SECRET]` 认证方案名，不破坏源码行号
//    （`src/token.rs:42`）、URL 端口（`https://host/token:8080`）与自然语言错误原因（`invalid token: expired`）。

/// OpenAI / Anthropic 形态（含 `sk-ant-`、`sk-proj-` 等变体）：`sk-` 后 ≥16 个 token 字符。
static RE_SK_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\bsk-[A-Za-z0-9_-]{16,}").ok());
/// GitHub 形态：`ghp_` / `gho_` / `ghs_` / `ghu_` / `ghr_` + ≥20 位，以及 `github_pat_` 细粒度 PAT。
static RE_GITHUB_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})").ok());
/// 截断容错 JWT 形态：使用显式 ASCII 非 Base64URL 前边界（兼容紧邻中文如 `令牌eyJ...`），
/// 覆盖完整 3 段、仅 2 段、以及第 3 段任意长度截断（兼容 `eyJ` / `eyI`）。
static RE_JWT_TOKEN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(^|[^A-Za-z0-9_-])(ey[JI][A-Za-z0-9_-]{10,}\.ey[JI][A-Za-z0-9_-]{6,}(?:\.[A-Za-z0-9_-]*)?)").ok()
});
/// 密码哈希形态（Django pbkdf2 / bcrypt / argon2 / scrypt / yescrypt / Apache MD5 / Unix crypt）。
static RE_PASSWORD_HASH: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:pbkdf2[-_](?:sha256|sha1|sha512)\$\d+\$[^\s"'\\,;\}\]]+|\$2[aby]\$\d{2}\$[./A-Za-z0-9]{20,}|\$argon2(?:id|i|d)\$[^\s"'\\,;\}\]]+|\$scrypt\$[^\s"'\\,;\}\]]+|\$(?:y|apr1|[156])\$[^\s"'\\,;\}\]]+)"#,
    )
    .ok()
});
/// PEM 私钥块（含单行、多行及截断无 END 形态）。
static RE_PEM_PRIVATE_KEY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
    )
    .ok()
});
/// HuggingFace / npm / PyPI 常见包管理与平台裸 Token。
static RE_PKG_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b(?:hf_[A-Za-z0-9]{20,}|npm_[A-Za-z0-9]{20,}|pypi-[A-Za-z0-9_-]{20,})").ok());
/// 常见邮箱 PII 脱敏。
static RE_EMAIL_PII: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b").ok());
/// URL 内嵌凭据（`scheme://user:password@host`），贪婪匹配密码中可能含有的未编码 `@`，
/// 并在主机段拒绝 `@`/`/`；不误伤 `git@host:org/repo.git`。
static RE_URL_CREDENTIAL: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b([a-z][a-z0-9+.-]*://[^:\s/@"'\\]+:)([^\s"'\\]+)(@[^@\s/"'\\]+)"#).ok()
});
/// 无冒号 URL userinfo 凭据（`https://token@host`）；排除 `[`/`]` 保持幂等且不误杀普通邮箱。
static RE_URL_TOKEN_USERINFO: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b([a-z][a-z0-9+.-]*://)([^:\s/@"'\\\[\]]+)(@[^@\s/"'\\]+)"#).ok()
});
/// `curl -u user:pass` / `--user user:pass` 命令行凭据脱敏。
static RE_CURL_USER_PASS: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(^|\s)((?:-u|--user)\s+(?:"([^":\s]+):([^"]+)"|'([^':\s]+):([^']+)'|([^:\s"']+):([^\s"']+)))"#,
    )
    .ok()
});
/// Slack 形态：`xox[abposr]-` + ≥10 位。
static RE_SLACK_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\bxox[abposr]-[A-Za-z0-9-]{10,}").ok());
/// AWS Access Key ID 形态。
static RE_AWS_ACCESS_KEY_ID: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\bAKIA[0-9A-Z]{16}\b").ok());
/// Google API key 形态。
static RE_GOOGLE_API_KEY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\bAIza[0-9A-Za-z_-]{35,}").ok());

static RE_BEARER: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bbearer\s+[a-zA-Z0-9_\.\-+=/]+").ok());
static RE_BASIC: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)basic\s+[a-zA-Z0-9+/=]{10,}").ok());
/// Authorization 头的其他常见方案（`ApiKey` / `Token`）。
static RE_AUTH_SCHEME_OTHER: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)((?:proxy-)?authorization\s*[:=]\s*(?:\\"|["'])?(?:apikey|token)\s+)([^\s"'\\,;\}\]]+)"#)
        .ok()
});
/// 严格 POSIX 大写环境变量引用（`$DB_PASSWORD` / `${VOLC_API_KEY}`），避免 `$my_real_secret` 绕过。
static RE_ENV_VAR_REF: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\$(?:[A-Z_][A-Z0-9_]*|\{[A-Z_][A-Z0-9_]*\})$").ok());

/// 敏感键名判定（Wave-4.1 L3-A #6 + 审计加固）：子串/后缀匹配，
/// 覆盖 `otelToken` / `client_secret` / `dbPassword` / `VOLC_API_KEY` / `X-Api-Key` / `SSH_PASS` / `access_key`。
static SENSITIVE_KEY_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^key$|token|secret|password|passwd|passphrase|credential|api[-_]?key|apikey|service[-_]?key|access[-_]?key|authorization|cookie|private[-_]?key|signing[-_]?key|encryption[-_]?key|master[-_]?key|ssh[-_]?pass)",
    )
    .ok()
});
/// 计量/用量键**精确白名单**（Wave-4.1 H2）。
///
/// 安全取向：只放行本系统自己产出的计量键名，且**值必须是数字**；
/// 任何非枚举的 `*token*` 键（如 `access_tokens` / `refresh_tokens` / `id_token`）
/// 一律按凭据脱敏 —— 用后缀 `ends_with("tokens")` 判定会把真凭据误当计量值放行。
const TOKEN_METRIC_KEYS: &[&str] = &[
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "prompt_tokens",
    "completion_tokens",
    "reasoning_tokens",
    "cached_input_tokens",
    "cache_hit_input_tokens",
    "cache_miss_input_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];

/// 非敏感元数据键精确排除（避免 `tokenizer` / `cookie_policy` / `authorization_url` 误伤）。
const NON_SENSITIVE_METADATA_KEYS: &[&str] = &[
    "tokenizer",
    "token_type",
    "tokentype",
    "cookie_policy",
    "authorization_url",
    "auth_url",
    "password_hash_algo",
];

/// 常见源码/配置文件扩展名：防止 `src/token.rs:42` 这类文件行号被当作 KV 脱敏。
const SOURCE_FILE_EXTENSIONS: &[&str] = &[
    ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".java", ".c", ".cpp", ".h", ".toml",
    ".yaml", ".yml", ".json", ".md", ".sh", ".sql", ".vue", ".css", ".html",
];

/// 非敏感自然语言短状态词（仅用于 `:` 分隔符的未加引号短文本，如 `invalid token: expired`）。
const BENIGN_COLON_STATUS_WORDS: &[&str] = &[
    "expired", "invalid", "missing", "required", "denied", "rejected", "failed", "ok", "valid",
    "empty", "unknown", "mismatch", "revoked", "malformed", "unsupported",
];

#[inline]
fn is_metric_or_token_count_key(key: &str, value: &Value) -> bool {
    value.is_number() && TOKEN_METRIC_KEYS.iter().any(|known| key.eq_ignore_ascii_case(known))
}

#[inline]
fn is_source_filename(raw_key: &str) -> bool {
    let lower = raw_key.to_ascii_lowercase();
    SOURCE_FILE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

#[inline]
fn is_sensitive_key_name(raw_key: &str) -> bool {
    if raw_key.is_empty() || is_source_filename(raw_key) {
        return false;
    }
    let lower = raw_key.to_ascii_lowercase();
    if NON_SENSITIVE_METADATA_KEYS.contains(&lower.as_str()) {
        return false;
    }
    if SENSITIVE_KEY_PATTERN.as_ref().is_none_or(|re| re.is_match(raw_key)) {
        return true;
    }
    // 独立 `pwd` / `pass` 或以下划线/连字符分隔的 `*_pwd` / `*_pass` 后缀（避免误伤 bypass/compass/passed）
    matches!(lower.as_str(), "pwd" | "pass")
        || lower.ends_with("_pwd")
        || lower.ends_with("-pwd")
        || lower.ends_with("_pass")
        || lower.ends_with("-pass")
}

#[inline]
fn is_numeric_literal(val: &str) -> bool {
    !val.is_empty() && val.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

#[inline]
fn is_placeholder_angle_bracket(v: &str) -> bool {
    if !(v.starts_with('<') && v.ends_with('>') && v.len() >= 3 && v.len() <= 40) {
        return false;
    }
    let inner = &v[1..v.len() - 1];
    // 仅允许大写/下划线/连字符/空白组成的模板占位符（如 `<YOUR_API_KEY>`、`<REDACTED>`），
    // 拒绝含数字/符号混合的真实口令（如 `<RealP@ssw0rd!>`）。
    inner.bytes().all(|b| b.is_ascii_uppercase() || matches!(b, b'_' | b'-' | b' '))
}

#[derive(Copy, Clone)]
enum QuoteKind {
    None,
    Single(u8),
    EscapedDouble,
    Triple(u8),
}

#[inline]
fn is_safe_kv_value(raw_key: &str, sep: u8, val: &str, quote_kind: QuoteKind) -> bool {
    let was_quoted = !matches!(quote_kind, QuoteKind::None);
    let v = val.trim();
    if v.is_empty() || v.starts_with("[REDACTED") {
        return true;
    }
    // 精确计量键 + 未加引号的纯数字值直通（如 `"input_tokens": 42`）
    if !was_quoted
        && is_numeric_literal(v)
        && TOKEN_METRIC_KEYS.iter().any(|known| raw_key.eq_ignore_ascii_case(known))
    {
        return true;
    }
    // 严格大写 POSIX 环境变量引用（如 `$DB_PASSWORD`、`${VOLC_API_KEY}`）
    if RE_ENV_VAR_REF.as_ref().is_some_and(|re| re.is_match(v)) {
        return true;
    }
    // 模板占位符
    let lower = v.to_ascii_lowercase();
    if is_placeholder_angle_bracket(v)
        || matches!(lower.as_str(), "redacted" | "***")
        || lower.starts_with("your_")
        || lower.starts_with("example_")
        || lower.contains("placeholder")
    {
        return true;
    }
    if !was_quoted {
        if matches!(
            v,
            "String" | "Option" | "bool" | "usize" | "u32" | "u64" | "i64" | "null" | "None" | "true" | "false"
        ) {
            return true;
        }
        // 自然语言冒号状态词（如 `"invalid token: expired"`）不误伤
        if sep == b':' && BENIGN_COLON_STATUS_WORDS.contains(&lower.as_str()) {
            return true;
        }
    }
    false
}

/// 判断位置 `pos` 处的引号字符是否被**奇数个**连续反斜杠转义（修复 `password="abc\\"` 绕过）。
#[inline]
fn is_escaped_at(bytes: &[u8], start: usize, pos: usize) -> bool {
    let mut backslashes = 0usize;
    let mut k = pos;
    while k > start && bytes[k - 1] == b'\\' {
        backslashes += 1;
        k -= 1;
    }
    backslashes % 2 == 1
}

/// 判断 `pos` 处的 `\"` 是否为未转义的 JSON 转义引号（即前面有偶数个额外 `\`，避免 `\\\"` 误截断）。
#[inline]
fn is_unescaped_json_quote(bytes: &[u8], start: usize, pos: usize) -> bool {
    pos + 1 < bytes.len()
        && bytes[pos] == b'\\'
        && bytes[pos + 1] == b'"'
        && !is_escaped_at(bytes, start, pos)
}

/// `QuoteKind::None` 下若首个 token 是 `Bearer`/`Basic`（大小写不敏感），继续向后吞并紧随的凭证 token。
fn extend_auth_scheme_value_end(input: &str, v_start: usize, val_end: usize) -> usize {
    let first_token = &input[v_start..val_end];
    if !first_token.eq_ignore_ascii_case("bearer") && !first_token.eq_ignore_ascii_case("basic") {
        return val_end;
    }
    let bytes = input.as_bytes();
    let mut cursor = val_end;
    while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    let token_start = cursor;
    while cursor < bytes.len()
        && !bytes[cursor].is_ascii_whitespace()
        && !matches!(
            bytes[cursor],
            b'"' | b'\'' | b',' | b';' | b'&' | b'|' | b']' | b'}' | b')'
        )
    {
        cursor += 1;
    }
    if cursor > token_start { cursor } else { val_end }
}

/// 零回溯 O(n) 词法 KV 扫描器：
/// - 兼容前缀/中划线变量名（`VOLC_API_KEY`、`root_password`、`SSH_PASS`、`X-Api-Key`）
/// - 兼容 JSON 键值形态（`"refresh_token":"..."`）、JSON 转义形态（`\"password\":\"...\"`）、三引号、Python `f"..."` 与未闭合截断引号
/// - 避免误伤 `Authorization: Bearer [REDACTED_SECRET]`、`src/token.rs:42`、`https://host/token:8080`
fn scan_and_redact_kv(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == b'=' || bytes[i] == b':' {
            let sep = bytes[i];
            // 向前提取键名（跳过可选水平空白与可选闭合引号 `"` / `'` / `\"`）
            let mut k_end = i;
            while k_end > 0 && matches!(bytes[k_end - 1], b' ' | b'\t') {
                k_end -= 1;
            }
            let mut key_was_quoted = false;
            if k_end > 0 && (bytes[k_end - 1] == b'"' || bytes[k_end - 1] == b'\'') {
                key_was_quoted = true;
                k_end -= 1;
                if k_end > 0 && bytes[k_end - 1] == b'\\' {
                    k_end -= 1;
                }
            }
            let mut k_start = k_end;
            while k_start > 0
                && (bytes[k_start - 1].is_ascii_alphanumeric()
                    || matches!(bytes[k_start - 1], b'_' | b'-' | b'.'))
            {
                k_start -= 1;
            }
            let key_slice = &input[k_start..k_end];

            // 若键名紧邻 `/` 且未加引号（如 `https://host/token:8080` 或 `crates/token:42`），跳过避免误伤 URL/路径端口行号
            let preceded_by_slash = sep == b':' && !key_was_quoted && k_start > 0 && bytes[k_start - 1] == b'/';

            if !preceded_by_slash && is_sensitive_key_name(key_slice) {
                // 检查是否已由前序 Bearer/Basic/ApiKey/Token 正则完成脱敏（如 `Authorization: Bearer [REDACTED_SECRET]`）
                let mut look = i + 1;
                while look < len && matches!(bytes[look], b' ' | b'\t') {
                    look += 1;
                }
                let rest_after_sep = &input[look..];
                let lower_rest = rest_after_sep
                    .get(..32)
                    .unwrap_or(rest_after_sep)
                    .to_ascii_lowercase();
                if lower_rest.starts_with("bearer [redacted")
                    || lower_rest.starts_with("basic [redacted")
                    || lower_rest.starts_with("apikey [redacted")
                    || lower_rest.starts_with("token [redacted")
                {
                    out.push(char::from(sep));
                    i += 1;
                    continue;
                }

                // 输出分隔符及其后水平空白
                out.push(char::from(sep));
                i += 1;
                while i < len && matches!(bytes[i], b' ' | b'\t') {
                    out.push(char::from(bytes[i]));
                    i += 1;
                }

                // 支持可选 Python 字符串前缀（f"..." / r"..." / b"..." / rf"..." / fr"..."）
                if i + 1 < len
                    && matches!(bytes[i], b'f' | b'F' | b'r' | b'R' | b'b' | b'B' | b'u' | b'U')
                    && matches!(bytes[i + 1], b'"' | b'\'')
                {
                    out.push(char::from(bytes[i]));
                    i += 1;
                } else if i + 2 < len
                    && matches!(bytes[i], b'f' | b'F' | b'r' | b'R' | b'b' | b'B')
                    && matches!(bytes[i + 1], b'f' | b'F' | b'r' | b'R' | b'b' | b'B')
                    && matches!(bytes[i + 2], b'"' | b'\'')
                {
                    out.push(char::from(bytes[i]));
                    out.push(char::from(bytes[i + 1]));
                    i += 2;
                }

                // 识别可选起始引号：三引号 `"""`/`'''`、JSON 转义 `\"`、普通 `"`/`'`
                let quote_kind = if i + 2 < len && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                    out.push_str("\"\"\"");
                    i += 3;
                    QuoteKind::Triple(b'"')
                } else if i + 2 < len && bytes[i] == b'\'' && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\'' {
                    out.push_str("'''");
                    i += 3;
                    QuoteKind::Triple(b'\'')
                } else if i + 1 < len && bytes[i] == b'\\' && bytes[i + 1] == b'"' {
                    out.push_str("\\\"");
                    i += 2;
                    QuoteKind::EscapedDouble
                } else if i < len && bytes[i] == b'"' {
                    out.push('"');
                    i += 1;
                    QuoteKind::Single(b'"')
                } else if i < len && bytes[i] == b'\'' {
                    out.push('\'');
                    i += 1;
                    QuoteKind::Single(b'\'')
                } else {
                    QuoteKind::None
                };

                // 扫描值区间直到闭合引号 / 换行 / 分隔符 / EOF（截断容错）
                let v_start = i;
                while i < len {
                    match quote_kind {
                        QuoteKind::Triple(q) => {
                            if i + 2 < len
                                && bytes[i] == q
                                && bytes[i + 1] == q
                                && bytes[i + 2] == q
                                && !is_escaped_at(bytes, v_start, i)
                            {
                                break;
                            }
                        }
                        QuoteKind::EscapedDouble => {
                            if is_unescaped_json_quote(bytes, v_start, i) {
                                break;
                            }
                            if matches!(bytes[i], b'\r' | b'\n') {
                                break;
                            }
                        }
                        QuoteKind::Single(q) => {
                            if bytes[i] == q && !is_escaped_at(bytes, v_start, i) {
                                break;
                            }
                            if matches!(bytes[i], b'\r' | b'\n') {
                                break;
                            }
                        }
                        QuoteKind::None => {
                            // 支持 `${ENV_VAR}` 形式：若值以 `${` 开头，遇到闭合 `}` 时一并纳入值区间再停止
                            if bytes[i] == b'}' && i > v_start + 1 && bytes[v_start] == b'$' && bytes[v_start + 1] == b'{' {
                                i += 1;
                                break;
                            }
                            // 保留 `/` 允许 Base64 密钥完整脱敏，仅在引号/空白/常见结构分隔符处停止
                            if bytes[i].is_ascii_whitespace()
                                || matches!(
                                    bytes[i],
                                    b'"' | b'\'' | b',' | b';' | b'&' | b'|' | b']' | b'}' | b')'
                                )
                            {
                                break;
                            }
                        }
                    }
                    i += 1;
                }

                let val_end = if matches!(quote_kind, QuoteKind::None) {
                    let extended = extend_auth_scheme_value_end(input, v_start, i);
                    i = extended;
                    extended
                } else {
                    i
                };
                let val = &input[v_start..val_end];
                if is_safe_kv_value(key_slice, sep, val, quote_kind) {
                    out.push_str(val);
                } else {
                    out.push_str(REDACTED_SECRET);
                }

                // 保留闭合引号（若存在且未截断）
                match quote_kind {
                    QuoteKind::Triple(q)
                        if i + 2 < len && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q =>
                    {
                        out.push(char::from(q));
                        out.push(char::from(q));
                        out.push(char::from(q));
                        i += 3;
                    }
                    QuoteKind::EscapedDouble if i + 1 < len && bytes[i] == b'\\' && bytes[i + 1] == b'"' => {
                        out.push_str("\\\"");
                        i += 2;
                    }
                    QuoteKind::Single(q) if i < len && bytes[i] == q => {
                        out.push(char::from(q));
                        i += 1;
                    }
                    _ => {}
                }
                continue;
            }
        }

        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

pub fn sanitize(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut s = input.to_string();

    // 1. Path redaction
    for re in [&*RE_UNIX_HOME, &*RE_MAC_HOME, &*RE_WIN_HOME].into_iter().flatten() {
        s = re.replace_all(&s, "[USER_HOME]").into_owned();
    }

    // 2. PEM 私钥块（含截断无 END）与密码哈希（在 KV 扫描之前，避免被 `$` 或换行切碎）
    if let Some(re) = RE_PEM_PRIVATE_KEY.as_ref() {
        s = re.replace_all(&s, REDACTED_PRIVATE_KEY).into_owned();
    }
    if let Some(re) = RE_PASSWORD_HASH.as_ref() {
        s = re.replace_all(&s, REDACTED_SECRET).into_owned();
    }

    // 3. Bearer / Basic / Authorization 其他方案、curl -u 与 URL 内嵌凭据（在 Email 脱敏之前）
    if let Some(re) = RE_BEARER.as_ref() {
        s = re.replace_all(&s, "Bearer [REDACTED_SECRET]").into_owned();
    }
    if let Some(re) = RE_BASIC.as_ref() {
        s = re.replace_all(&s, "Basic [REDACTED_SECRET]").into_owned();
    }
    if let Some(re) = RE_AUTH_SCHEME_OTHER.as_ref() {
        s = re
            .replace_all(&s, |caps: &Captures<'_>| format!("{}{}", &caps[1], REDACTED_SECRET))
            .into_owned();
    }
    if let Some(re) = RE_CURL_USER_PASS.as_ref() {
        s = re
            .replace_all(&s, |caps: &Captures<'_>| {
                let lead = &caps[1];
                let whole = &caps[2];
                let flag = if whole.to_ascii_lowercase().starts_with("--user") {
                    "--user"
                } else {
                    "-u"
                };
                if let Some(user) = caps.get(3) {
                    format!(r#"{lead}{flag} "{}:{REDACTED_SECRET}""#, user.as_str())
                } else if let Some(user) = caps.get(5) {
                    format!("{lead}{flag} '{}:{REDACTED_SECRET}'", user.as_str())
                } else if let Some(user) = caps.get(7) {
                    format!("{lead}{flag} {}:{REDACTED_SECRET}", user.as_str())
                } else {
                    format!("{lead}{flag} {REDACTED_SECRET}")
                }
            })
            .into_owned();
    }
    if let Some(re) = RE_URL_CREDENTIAL.as_ref() {
        s = re
            .replace_all(&s, |caps: &Captures<'_>| {
                format!("{}{}{}", &caps[1], REDACTED_SECRET, &caps[3])
            })
            .into_owned();
    }
    if let Some(re) = RE_URL_TOKEN_USERINFO.as_ref() {
        s = re
            .replace_all(&s, |caps: &Captures<'_>| {
                format!("{}{}{}", &caps[1], REDACTED_SECRET, &caps[3])
            })
            .into_owned();
    }

    // 4. 裸 token 形态（含截断容错 JWT，兼容紧邻非 ASCII 字符如中文）
    if let Some(re) = RE_JWT_TOKEN.as_ref() {
        s = re
            .replace_all(&s, |caps: &Captures<'_>| format!("{}{}", &caps[1], REDACTED_SECRET))
            .into_owned();
    }
    for re in [
        &*RE_SK_TOKEN,
        &*RE_GITHUB_TOKEN,
        &*RE_SLACK_TOKEN,
        &*RE_AWS_ACCESS_KEY_ID,
        &*RE_GOOGLE_API_KEY,
        &*RE_PKG_TOKEN,
    ]
    .into_iter()
    .flatten()
    {
        s = re.replace_all(&s, REDACTED_SECRET).into_owned();
    }

    // 5. 零回溯 O(n) 词法 KV 扫描器（覆盖 JSON 键值、转义引号、三引号、前缀变量名与未闭合截断引号）
    s = scan_and_redact_kv(&s);

    // 6. Email PII redaction (skip SSH git remotes like git@github.com)
    if let Some(re) = RE_EMAIL_PII.as_ref() {
        s = re
            .replace_all(&s, |caps: &Captures<'_>| {
                let m = &caps[0];
                if m.to_ascii_lowercase().starts_with("git@") {
                    m.to_string()
                } else {
                    REDACTED_EMAIL.to_string()
                }
            })
            .into_owned();
    }

    s
}

pub fn sanitize_json(value: &Value) -> Value {
    sanitize_json_depth(value, 0, 0)
}

fn sanitize_json_depth(value: &Value, depth: usize, embedded_depth: usize) -> Value {
    if depth > MAX_JSON_DEPTH {
        return Value::String("[MAX_DEPTH_EXCEEDED]".to_string());
    }

    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if is_metric_or_token_count_key(k, v) {
                    // H2：仅「精确白名单键 + 数字值」直通，其余一律走脱敏分支。
                    out.insert(k.clone(), sanitize_json_depth(v, depth + 1, embedded_depth));
                } else if is_sensitive_key_name(k) {
                    out.insert(k.clone(), Value::String(REDACTED_SECRET.to_string()));
                } else {
                    out.insert(k.clone(), sanitize_json_depth(v, depth + 1, embedded_depth));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(sanitize_json_depth(item, depth + 1, embedded_depth));
            }
            Value::Array(out)
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if embedded_depth < MAX_EMBEDDED_JSON_DEPTH
                && (trimmed.starts_with('{') || trimmed.starts_with('['))
            {
                if let Ok(nested) = serde_json::from_str::<Value>(trimmed) {
                    let sanitized_nested = sanitize_json_depth(&nested, depth + 1, embedded_depth + 1);
                    if let Ok(re_serialized) = serde_json::to_string(&sanitized_nested) {
                        return Value::String(re_serialized);
                    }
                }
            }
            Value::String(sanitize(s))
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// H2：计量键白名单必须是**精确键名 + 数字值**，不得放行 `access_tokens` 这类真凭据。
    #[test]
    fn h2_token_metric_whitelist_is_exact_and_numeric_only() {
        let sanitized = sanitize_json(&json!({
            "access_tokens": "secret123",
            "refresh_tokens": "refresh-secret",
            "id_token": "eyJhbGciOi.payload.sig",
            "input_tokens": 42,
            "output_tokens": 7,
            "total_tokens": 49,
            "cache_hit_input_tokens": 12,
            "reasoning_tokens": "not-a-number-Bearer abcdefghij"
        }));

        assert_eq!(sanitized["access_tokens"], "[REDACTED_SECRET]");
        assert_eq!(sanitized["refresh_tokens"], "[REDACTED_SECRET]");
        assert_eq!(sanitized["id_token"], "[REDACTED_SECRET]");
        assert_eq!(sanitized["input_tokens"], 42);
        assert_eq!(sanitized["output_tokens"], 7);
        assert_eq!(sanitized["total_tokens"], 49);
        assert_eq!(sanitized["cache_hit_input_tokens"], 12);
        assert_eq!(
            sanitized["reasoning_tokens"], "[REDACTED_SECRET]",
            "H2：白名单键值非数字时必须走脱敏"
        );

        let rendered = serde_json::to_string(&sanitized).expect("serialize");
        assert!(!rendered.contains("secret123"), "凭据泄漏：{rendered}");
        assert!(!rendered.contains("abcdefghij"), "凭据泄漏：{rendered}");
    }

    #[test]
    fn bare_tokens_are_redacted_by_prefix_shape() {
        let cases = [
            ("sk", "curl -H 'x' sk-test-TOPSECRET-9876543210", "sk-test-TOPSECRET-9876543210"),
            ("sk-ant", "key=sk-ant-api03-fakeabcdefghijklmnopqrstuvwxyz", "sk-ant-api03-fakeabcdefghijklmnopqrstuvwxyz"),
            ("sk-proj", "sk-proj-fakeAbCdEfGhIjKlMnOpQrStUvWx", "sk-proj-fakeAbCdEfGhIjKlMnOpQrStUvWx"),
            ("github", "token ghp_testABCDEFGHIJKLMNOPQRSTUVWXYZ012345", "ghp_testABCDEFGHIJKLMNOPQRSTUVWXYZ012345"),
            ("github-oauth", "gho_testABCDEFGHIJKLMNOPQRSTUVWXYZ012345", "gho_testABCDEFGHIJKLMNOPQRSTUVWXYZ012345"),
            ("github-server", "ghs_testABCDEFGHIJKLMNOPQRSTUVWXYZ012345", "ghs_testABCDEFGHIJKLMNOPQRSTUVWXYZ012345"),
            ("github-user", "ghu_testABCDEFGHIJKLMNOPQRSTUVWXYZ012345", "ghu_testABCDEFGHIJKLMNOPQRSTUVWXYZ012345"),
            ("slack", "xoxb-test-1234567890-abcdefghij", "xoxb-test-1234567890-abcdefghij"),
            ("slack-app", "xoxa-test-1234567890-abcdefghij", "xoxa-test-1234567890-abcdefghij"),
            ("aws", "AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
            ("google", "AIzaSyA1234567890abcdefghijklmnopqrstuv", "AIzaSyA1234567890abcdefghijklmnopqrstuv"),
        ];

        for (label, input, secret) in cases {
            let sanitized = sanitize(input);
            assert!(!sanitized.contains(secret), "P0-1：{label} 形态的裸 token 必须脱敏，实际={sanitized}");
            assert!(sanitized.contains("[REDACTED_SECRET]"), "P0-1：{label} 形态必须替换为 [REDACTED_SECRET]，实际={sanitized}");
        }

        for benign in ["sk-short", "task-runner", "disk-usage-report", "ghost_writer"] {
            assert_eq!(sanitize(benign), benign, "P0-1：普通文本 `{benign}` 不得被裸 token 规则误伤");
        }
    }

    #[test]
    fn h2_any_unlisted_token_key_is_redacted() {
        let sanitized = sanitize_json(&json!({
            "session_token_count": "Bearer abcdefghij",
            "TokenUsage": {"a": 1},
            "max_tokens": "should-be-redacted"
        }));
        assert_eq!(sanitized["session_token_count"], "[REDACTED_SECRET]");
        assert_eq!(sanitized["TokenUsage"], "[REDACTED_SECRET]");
        assert_eq!(sanitized["max_tokens"], "[REDACTED_SECRET]");
    }

    #[test]
    fn all_sanitizer_static_regexes_compile() {
        assert!(RE_UNIX_HOME.is_some());
        assert!(RE_MAC_HOME.is_some());
        assert!(RE_WIN_HOME.is_some());
        assert!(RE_SK_TOKEN.is_some());
        assert!(RE_GITHUB_TOKEN.is_some());
        assert!(RE_JWT_TOKEN.is_some());
        assert!(RE_PASSWORD_HASH.is_some());
        assert!(RE_PEM_PRIVATE_KEY.is_some());
        assert!(RE_URL_CREDENTIAL.is_some());
        assert!(RE_CURL_USER_PASS.is_some());
        assert!(RE_SLACK_TOKEN.is_some());
        assert!(RE_AWS_ACCESS_KEY_ID.is_some());
        assert!(RE_GOOGLE_API_KEY.is_some());
        assert!(RE_BEARER.is_some());
        assert!(RE_BASIC.is_some());
        assert!(RE_AUTH_SCHEME_OTHER.is_some());
        assert!(RE_ENV_VAR_REF.is_some());
        assert!(SENSITIVE_KEY_PATTERN.is_some());
    }

    #[test]
    fn sanitize_covers_github_pat_jwt_pem_kv_and_skips_git_ssh_remote() {
        let raw = concat!(
            "pat=github_pat_11ABCDEF0123456789_xyz9876543210 ",
            "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123def456ghi789 ",
            r#"password="my secret pass" "#,
            "mailto=alice@example.com ",
            "remote=git@github.com:lanhui100/pony-agent.git"
        );
        let out = sanitize(raw);
        assert!(!out.contains("github_pat_"), "github_pat leaked: {out}");
        assert!(!out.contains("eyJhbGci"), "JWT leaked: {out}");
        assert!(!out.contains("my secret pass"), "quoted password leaked: {out}");
        assert!(!out.contains("alice@example.com"), "email PII leaked: {out}");
        assert!(out.contains("git@github.com:lanhui100/pony-agent.git"), "SSH remote mangled: {out}");

        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA123456\n-----END RSA PRIVATE KEY-----";
        let pem_out = sanitize(pem);
        assert!(!pem_out.contains("MIIEowIBAAKCAQEA"), "PEM key leaked: {pem_out}");
    }

    /// 审计回归（Issue #1）：截断 JWT、未闭合 JSON、转义引号、前缀变量名、密码哈希、URL 凭据与红队反例。
    #[test]
    fn audit_regression_truncated_jwt_escaped_kv_prefixed_env_and_redteam_cases() {
        // 1. 截断的 refresh_token 与紧邻中文的 JWT
        let truncated_jwt = r#"{"access_token":"[REDACTED_SECRET]","refresh_token":"eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJ0b2tlbl90eXBlIjoicmVmcmVzaCIsInVzZXJfaWQiOjY5OX0"#;
        let out1 = sanitize(truncated_jwt);
        assert!(!out1.contains("eyJhbGci"), "truncated JWT leaked: {out1}");
        let cjk_jwt = "令牌eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig1234567890";
        assert!(!sanitize(cjk_jwt).contains("eyJhbGci"), "CJK adjacent JWT leaked");

        // 2. curl | head -c 500 截断未闭合的非 JWT 凭据
        let truncated_opaque = r#"{"access_token":"opaque_live_secret_token_987654321"#;
        assert!(!sanitize(truncated_opaque).contains("opaque_live_secret_token"));

        // 3. JSON 转义引号（Write 入参）、反斜杠奇偶、三引号、Python f-string、Base64 含 `/`
        let escaped_write = r#"{"content":"ssh.connect(host, username=\"root\", password=\"XtmSuperSecret99\")\nVOLC_API_KEY=\"a5c583d8-1111-2222-3333-444455556666\"\nX-Api-Key: header-secret-val\nSSH_PASS=rootpass123"}"#;
        let out3 = sanitize(escaped_write);
        assert!(!out3.contains("XtmSuperSecret99"));
        assert!(!out3.contains("a5c583d8-1111"));
        assert!(!out3.contains("header-secret-val"));
        assert!(!out3.contains("rootpass123"));

        let backslash_bypass = r#"password="abc\\" api_key="real-secret-999""#;
        let out_bs = sanitize(backslash_bypass);
        assert!(!out_bs.contains("real-secret-999"), "even backslash bypass leaked: {out_bs}");

        let triple_and_fstr = "password = \"\"\"super_secret_triple\"\"\" api_key = f\"live_fstr_secret\" api_key=AbCdEf/GhIjKlMnOpQr";
        let out_py = sanitize(triple_and_fstr);
        assert!(!out_py.contains("super_secret_triple"), "triple quote leaked: {out_py}");
        assert!(!out_py.contains("live_fstr_secret"), "f-string leaked: {out_py}");
        assert!(!out_py.contains("GhIjKlMnOpQr"), "base64 slash suffix leaked: {out_py}");

        // 4. sed 命令回显 & curl -u & Authorization: ApiKey
        let sed_cmd = "sed -i 's/^VOLC_API_KEY=.*/VOLC_API_KEY=a5c583d8-1111-2222-3333-444455556666/' /opt/huhu/.env";
        assert!(!sanitize(sed_cmd).contains("a5c583d8-1111"));

        let curl_u = "curl -u admin:S3cr3tP@ssw0rd https://api.example.com/v1";
        let out_cu = sanitize(curl_u);
        assert!(!out_cu.contains("S3cr3tP@ssw0rd"), "curl -u leaked: {out_cu}");
        assert!(out_cu.contains("-u admin:[REDACTED_SECRET]"), "curl -u shape: {out_cu}");

        let auth_apikey = "Authorization: ApiKey real_token_123456";
        let out_ak = sanitize(auth_apikey);
        assert!(!out_ak.contains("real_token_123456"), "ApiKey leaked: {out_ak}");
        assert_eq!(out_ak, "Authorization: ApiKey [REDACTED_SECRET]");

        // 5. 密码哈希（含 yescrypt/$apr1$/pbkdf2-sha256）与截断 PEM 私钥
        let hash_and_pem = concat!("pbkdf2_sha256$720000$hOcwSalt$digest pbkdf2-sha256$600000$s$d $y$j9T$salt$hash $apr1$salt$hash ", "-----BEGIN ", "OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE=");
        let out5 = sanitize(hash_and_pem);
        assert!(!out5.contains("hOcwSalt"));
        assert!(!out5.contains("$y$j9T"));
        assert!(!out5.contains("$apr1$salt"));
        assert!(!out5.contains("b3BlbnNzaC1rZXktdjE"));

        // 6. URL 内嵌凭据（含密码内有 `@`）
        let url_cred = "postgres://admin:p@ss@word@db.internal:5432/app";
        let out6 = sanitize(url_cred);
        assert!(!out6.contains("p@ss@word"), "URL @ password leaked: {out6}");
        assert_eq!(out6, "postgres://admin:[REDACTED_SECRET]@db.internal:5432/app");

        // 7. 严格防白名单绕过（小写 $secret 与 真实密码 <RealP@ssw0rd!> 必须脱敏）
        assert!(!sanitize(r#"password="$my_real_secret""#).contains("my_real_secret"));
        assert!(!sanitize(r#"password="<RealP@ssw0rd!>""#).contains("RealP@ssw0rd"));

        // 8. 内嵌 JSON 字符串递归脱敏
        let nested = sanitize_json(&json!({
            "stdout": r#"  {"refresh_token":"nested_secret_xyz","input_tokens":128}"#
        }));
        let stdout_str = nested["stdout"].as_str().expect("stdout string");
        assert!(!stdout_str.contains("nested_secret_xyz"));
        assert!(stdout_str.contains("128"));
    }

    /// 零误伤与幂等性回归（覆盖 Adversary 2 提出的全部高危误伤场景）。
    #[test]
    fn audit_regression_no_false_positives_and_idempotency() {
        // 1. Bearer/Basic 不得双重脱敏
        assert_eq!(
            sanitize("Authorization: Bearer abcdefghij12345"),
            "Authorization: Bearer [REDACTED_SECRET]"
        );
        assert_eq!(
            sanitize("Authorization: Basic dXNlcjpwYXNzMTIzNA=="),
            "Authorization: Basic [REDACTED_SECRET]"
        );
        assert_eq!(
            sanitize("token: Bearer [REDACTED_SECRET]"),
            "token: Bearer [REDACTED_SECRET]"
        );

        // 2. 源码行号、URL 端口、自然语言错误与非敏感元数据键不得误伤
        let benign_cases = [
            "src/token.rs:42",
            "https://host/token:8080",
            r#"{"error": "invalid token: expired"}"#,
            "tokenizer: gpt2 cookie_policy: strict authorization_url: https://auth.example.com",
            r#"{"input_tokens": 1234, "output_tokens": 56}"#,
            "password=$DB_PASSWORD VOLC_API_KEY=${VOLC_API_KEY}",
            r#"api_key="<YOUR_API_KEY>" bypass=true passed=12 compass: north"#,
        ];
        for case in benign_cases {
            let once = sanitize(case);
            assert_eq!(once, case, "benign case mangled: {case} -> {once}");
            assert_eq!(sanitize(&once), once, "not idempotent: {once}");
        }

        // 3. 脱敏结果幂等性
        let secret_cases = [
            "Authorization: Bearer abcdefghij12345",
            r#"{"access_token":"opaque_secret_12345"}"#,
            "curl -u admin:S3cr3tP@ssw0rd https://api.example.com",
            "postgres://admin:p@ss@word@db.internal:5432/app",
        ];
        for case in secret_cases {
            let once = sanitize(case);
            let twice = sanitize(&once);
            assert_eq!(once, twice, "sanitize not idempotent on {case}: {once} vs {twice}");
        }
    }

    #[test]
    fn bare_key_field_is_redacted_for_exa_uuid() {
        let input = serde_json::json!({
            "service": "exa",
            "key": "550e8400-e29b-41d4-a716-446655440000",
            "service_key": "svc-secret-123",
            "service-key": "svc-secret-456"
        });
        let sanitized = sanitize_json_depth(&input, 0, 0);
        assert_eq!(sanitized["service"], "exa");
        assert_eq!(sanitized["key"], "[REDACTED_SECRET]");
        assert_eq!(sanitized["service_key"], "[REDACTED_SECRET]");
        assert_eq!(sanitized["service-key"], "[REDACTED_SECRET]");
    }

    #[test]
    fn m2_sanitizer_blocks_short_and_base64_bearer_and_colonless_userinfo() {
        let short_auth = "Authorization: Bearer abc12";
        let sanitized_short_auth = sanitize(short_auth);
        assert!(!sanitized_short_auth.contains("abc12"), "got: {sanitized_short_auth}");
        assert!(sanitized_short_auth.contains("[REDACTED_SECRET]"), "got: {sanitized_short_auth}");

        let short_bare = "Bearer short";
        let sanitized_short_bare = sanitize(short_bare);
        assert!(!sanitized_short_bare.contains("short"), "got: {sanitized_short_bare}");
        assert!(sanitized_short_bare.contains("[REDACTED_SECRET]"), "got: {sanitized_short_bare}");

        let b64_auth = "Authorization: Bearer YWFh+bbb/ccc==";
        let sanitized_b64 = sanitize(b64_auth);
        assert!(!sanitized_b64.contains("YWFh"), "got: {sanitized_b64}");
        assert!(!sanitized_b64.contains("bbb"), "got: {sanitized_b64}");
        assert!(!sanitized_b64.contains("ccc"), "got: {sanitized_b64}");
        assert!(sanitized_b64.contains("[REDACTED_SECRET]"), "got: {sanitized_b64}");

        let url_userinfo = "https://ghp_secretToken123@github.com/org/repo";
        let sanitized_url = sanitize(url_userinfo);
        assert!(!sanitized_url.contains("ghp_secretToken123"), "got: {sanitized_url}");
        assert!(sanitized_url.contains("https://"), "got: {sanitized_url}");
        assert!(sanitized_url.contains("@github.com/org/repo"), "got: {sanitized_url}");

        let email = "user@example.com";
        let sanitized_email = sanitize(email);
        assert!(!sanitized_email.contains("[REDACTED_SECRET]"), "email must not hit secret rule: {sanitized_email}");

        for case in [short_auth, short_bare, b64_auth, url_userinfo, email] {
            let once = sanitize(case);
            let twice = sanitize(&once);
            assert_eq!(once, twice, "脱敏应对输入保持幂等: {case}");
        }
    }
}
