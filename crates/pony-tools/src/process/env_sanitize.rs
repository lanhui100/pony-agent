//! 阶段 ③：子智能体子进程敏感环境变量清洗（API Key / PAT / 云凭据）。

use std::process::Command;

thread_local! {
    static SENSITIVE_ENV_SANITIZATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Debug)]
pub struct SensitiveEnvSanitizationGuard {
    prev: bool,
}

impl Drop for SensitiveEnvSanitizationGuard {
    fn drop(&mut self) {
        SENSITIVE_ENV_SANITIZATION.with(|flag| flag.set(self.prev));
    }
}

pub fn enter_sensitive_env_sanitization() -> SensitiveEnvSanitizationGuard {
    let prev = SENSITIVE_ENV_SANITIZATION.with(|flag| {
        let old = flag.get();
        flag.set(true);
        old
    });
    SensitiveEnvSanitizationGuard { prev }
}

pub fn is_sensitive_env_sanitization_active() -> bool {
    SENSITIVE_ENV_SANITIZATION.with(std::cell::Cell::get)
}

const EXACT_SENSITIVE_KEYS: &[&str] = &[
    "API_KEY",
    "SECRET",
    "SECRET_KEY",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PRIVATE_KEY",
    "PAT",
    "CREDENTIALS",
    "GITHUB_PAT",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_CLIENT_SECRET",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "PYPI_TOKEN",
    "SLACK_TOKEN",
    "DATABASE_URL",
    "PGPASSWORD",
    "MYSQL_PWD",
    "REDIS_URL",
    "MONGO_URI",
    "MONGODB_URI",
    "SSH_AUTH_SOCK",
    "DOCKER_AUTH_CONFIG",
    "KUBECONFIG",
    "NETRC",
    "GIT_ASKPASS",
];

const SENSITIVE_KEY_SUBSTRINGS: &[&str] = &[
    "_API_KEY",
    "_SECRET",
    "_TOKEN",
    "_PAT",
    "_PASSWORD",
    "_PASSWD",
    "_PRIVATE_KEY",
    "_CREDENTIAL",
    "AUTH_HEADER",
];

/// 判定环境变量名是否属于应向子智能体子进程清洗的敏感凭据（API Key / PAT / 云凭据 / 密钥）。
pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }
    if EXACT_SENSITIVE_KEYS.iter().any(|item| upper == *item) {
        return true;
    }
    SENSITIVE_KEY_SUBSTRINGS
        .iter()
        .any(|needle| upper.contains(needle))
}

/// 从子进程环境中移除所有匹配敏感凭据规则的宿主环境变量。
pub fn apply_sensitive_env_sanitization(command: &mut Command) {
    for (key, _) in std::env::vars() {
        if is_sensitive_env_key(&key) {
            command.env_remove(&key);
        }
    }
}

#[cfg(test)]
mod sensitive_env_sanitization_tests {
    use super::*;

    #[test]
    fn sensitive_env_key_classifier_catches_keys_pats_and_cloud_creds() {
        assert!(is_sensitive_env_key("GITHUB_PAT"));
        assert!(is_sensitive_env_key("GH_TOKEN"));
        assert!(is_sensitive_env_key("OPENAI_API_KEY"));
        assert!(is_sensitive_env_key("ANTHROPIC_API_KEY"));
        assert!(is_sensitive_env_key("AWS_SECRET_ACCESS_KEY"));
        assert!(is_sensitive_env_key("CUSTOM_SERVICE_PASSWORD"));
        assert!(is_sensitive_env_key("my_private_key"));
        assert!(is_sensitive_env_key("API_KEY"));
        assert!(is_sensitive_env_key("PGPASSWORD"));
        assert!(!is_sensitive_env_key("PATH"));
        assert!(!is_sensitive_env_key("HOME"));
        assert!(!is_sensitive_env_key("RUST_LOG"));
        assert!(!is_sensitive_env_key("CARGO_TARGET_DIR"));
    }

    #[test]
    fn apply_sensitive_env_sanitization_strips_secrets_from_child_process() {
        std::env::set_var("MOCK_SANITIZE_GITHUB_PAT", "ghp_secret_123");
        std::env::set_var("MOCK_SANITIZE_OPENAI_API_KEY", "sk-secret-456");
        std::env::set_var("MOCK_SANITIZE_SAFE_VAR", "keep_me");

        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "set"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "env"]);
            c
        };
        apply_sensitive_env_sanitization(&mut cmd);
        let output = cmd.output().expect("spawn env command");
        let stdout = String::from_utf8_lossy(&output.stdout);

        std::env::remove_var("MOCK_SANITIZE_GITHUB_PAT");
        std::env::remove_var("MOCK_SANITIZE_OPENAI_API_KEY");
        std::env::remove_var("MOCK_SANITIZE_SAFE_VAR");

        assert!(
            !stdout.contains("MOCK_SANITIZE_GITHUB_PAT="),
            "GITHUB_PAT must be stripped from child env"
        );
        assert!(
            !stdout.contains("MOCK_SANITIZE_OPENAI_API_KEY="),
            "OPENAI_API_KEY must be stripped from child env"
        );
        assert!(
            stdout.contains("MOCK_SANITIZE_SAFE_VAR=keep_me"),
            "non-sensitive env var must be preserved"
        );
    }
}
