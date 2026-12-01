//! 构建期环境变量的**变更感知**（`option_env!` 的必需配套）。
//!
//! 10-crate 拆分后，以下 `option_env!` 宏均位于 `crates/pony-observability`：
//! - `PONY_OTEL_BUILD_TOKEN`（ADR 0049：OTel 准入 token）
//! - `PONYSENTRY_BUILD_CLIENT_TOKEN`（ADR 0037：PonySentry client token）
//! - `PONY_RELEASE_BUILD`（发布态 deployment.environment 标记）
//!
//! 显式声明 `cargo::rerun-if-env-changed`，确保增量/缓存构建在凭证或发布标记变化时必定重编。

fn main() {
    println!("cargo::rerun-if-env-changed=PONY_OTEL_BUILD_TOKEN");
    println!("cargo::rerun-if-env-changed=PONYSENTRY_BUILD_CLIENT_TOKEN");
    println!("cargo::rerun-if-env-changed=PONY_RELEASE_BUILD");
    println!("cargo::rerun-if-changed=build.rs");
}
