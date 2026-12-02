//! P3-C：可选轻量 WASM 规则沙箱端口（Cargo feature `wasm-sandbox`，默认关闭）。
//!
//! 架构红线：
//! - 默认编译关闭 `wasm-sandbox`：零额外依赖与体积负担，运行期 fail-closed 返回 `FeatureDisabled`；
//! - 开启 `--features wasm-sandbox` 时使用纯 Rust 无 JIT 轻量 WebAssembly 字节码解释器（避免 30MB+ JIT 负担）；
//! - 严格执行 `max_fuel`、`max_memory_bytes`、`max_module_bytes` 预算；
//! - 零宿主导入（禁止任何 Import 段），彻底杜绝宿主文件系统、网络、环境变量或 WASI 逃逸。

#[cfg(feature = "wasm-sandbox")]
mod vm;

use serde::{Deserialize, Serialize};
use std::fmt;

/// WASM 线性内存单页大小（64 KiB）。
pub const WASM_PAGE_BYTES: usize = 65_536;
/// 允许配置的最大燃料上限。
pub const MAX_ALLOWED_FUEL: u64 = 10_000_000;
/// 允许配置的最大线性内存上限（16 MiB）。
pub const MAX_ALLOWED_MEMORY_BYTES: usize = 16 * 1024 * 1024;
/// 允许配置的最大模块字节码上限（4 MiB）。
pub const MAX_ALLOWED_MODULE_BYTES: usize = 4 * 1024 * 1024;
/// 默认最大操作数栈深度。
pub const DEFAULT_MAX_STACK_DEPTH: usize = 1024;
/// 允许配置的最大操作数栈深度。
pub const MAX_ALLOWED_STACK_DEPTH: usize = 4096;

/// 规则沙箱资源预算限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleSandboxLimits {
    pub max_fuel: u64,
    pub max_memory_bytes: usize,
    pub max_module_bytes: usize,
    pub max_stack_depth: usize,
}

impl Default for RuleSandboxLimits {
    fn default() -> Self {
        Self {
            max_fuel: 100_000,
            max_memory_bytes: WASM_PAGE_BYTES,
            max_module_bytes: 256 * 1024,
            max_stack_depth: DEFAULT_MAX_STACK_DEPTH,
        }
    }
}

impl RuleSandboxLimits {
    pub fn validate(&self) -> Result<(), RuleSandboxError> {
        if self.max_fuel == 0 || self.max_fuel > MAX_ALLOWED_FUEL {
            return Err(RuleSandboxError::InvalidLimits(format!(
                "max_fuel must be within 1..={MAX_ALLOWED_FUEL}"
            )));
        }
        if self.max_memory_bytes == 0 || self.max_memory_bytes > MAX_ALLOWED_MEMORY_BYTES {
            return Err(RuleSandboxError::InvalidLimits(format!(
                "max_memory_bytes must be within 1..={MAX_ALLOWED_MEMORY_BYTES}"
            )));
        }
        if self.max_module_bytes == 0 || self.max_module_bytes > MAX_ALLOWED_MODULE_BYTES {
            return Err(RuleSandboxError::InvalidLimits(format!(
                "max_module_bytes must be within 1..={MAX_ALLOWED_MODULE_BYTES}"
            )));
        }
        if self.max_stack_depth == 0 || self.max_stack_depth > MAX_ALLOWED_STACK_DEPTH {
            return Err(RuleSandboxError::InvalidLimits(format!(
                "max_stack_depth must be within 1..={MAX_ALLOWED_STACK_DEPTH}"
            )));
        }
        Ok(())
    }
}

/// 规则评估输入：整数参数 + 可选写入线性内存 0 偏移的只读上下文载荷。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleEvaluationInput {
    pub args: Vec<i32>,
    pub memory_input: Vec<u8>,
}

impl RuleEvaluationInput {
    #[must_use]
    pub fn with_args(args: Vec<i32>) -> Self {
        Self {
            args,
            memory_input: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_memory_input(mut self, bytes: Vec<u8>) -> Self {
        self.memory_input = bytes;
        self
    }
}

/// 规则判定结果（非 0 为 `Allow`，0 为 `Deny`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleDecision {
    Allow,
    Deny,
}

/// 规则执行结果与资源消耗观测。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleEvaluationOutput {
    pub decision: RuleDecision,
    pub raw_return: i32,
    pub fuel_consumed: u64,
    pub memory_bytes_allocated: usize,
}

/// 规则沙箱错误类型（全部 fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleSandboxError {
    /// 未启用 `wasm-sandbox` Cargo feature（默认构建 fail-closed）。
    FeatureDisabled,
    InvalidLimits(String),
    ModuleTooLarge { size: usize, limit: usize },
    InvalidBytecode(String),
    HostImportForbidden(String),
    MemoryLimitExceeded {
        requested_bytes: usize,
        limit_bytes: usize,
    },
    FuelExhausted { limit: u64 },
    Trap(String),
}

impl fmt::Display for RuleSandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FeatureDisabled => {
                write!(f, "wasm-sandbox feature is disabled (compile with --features wasm-sandbox)")
            }
            Self::InvalidLimits(msg) => write!(f, "invalid sandbox limits: {msg}"),
            Self::ModuleTooLarge { size, limit } => {
                write!(f, "wasm module size {size} exceeds limit {limit}")
            }
            Self::InvalidBytecode(msg) => write!(f, "invalid wasm bytecode: {msg}"),
            Self::HostImportForbidden(msg) => write!(f, "host import forbidden: {msg}"),
            Self::MemoryLimitExceeded {
                requested_bytes,
                limit_bytes,
            } => write!(
                f,
                "wasm memory request {requested_bytes} bytes exceeds limit {limit_bytes} bytes"
            ),
            Self::FuelExhausted { limit } => {
                write!(f, "wasm execution fuel exhausted (limit={limit})")
            }
            Self::Trap(msg) => write!(f, "wasm execution trapped: {msg}"),
        }
    }
}

impl std::error::Error for RuleSandboxError {}

/// 可插拔规则沙箱端口抽象。
pub trait RuleSandboxPort: Send + Sync {
    fn is_enabled(&self) -> bool;
    fn limits(&self) -> RuleSandboxLimits;
    fn evaluate(
        &self,
        wasm_bytes: &[u8],
        input: &RuleEvaluationInput,
    ) -> Result<RuleEvaluationOutput, RuleSandboxError>;
}

/// 默认规则沙箱实现：
/// - `wasm-sandbox` 关闭时：fail-closed 返回 `RuleSandboxError::FeatureDisabled`；
/// - `wasm-sandbox` 开启时：在纯 Rust 无 JIT 解释器中执行导出函数 `evaluate`。
#[derive(Debug, Clone, Default)]
pub struct DefaultRuleSandbox {
    limits: RuleSandboxLimits,
}

impl DefaultRuleSandbox {
    pub fn new(limits: RuleSandboxLimits) -> Result<Self, RuleSandboxError> {
        limits.validate()?;
        Ok(Self { limits })
    }
}

impl RuleSandboxPort for DefaultRuleSandbox {
    fn is_enabled(&self) -> bool {
        cfg!(feature = "wasm-sandbox")
    }

    fn limits(&self) -> RuleSandboxLimits {
        self.limits
    }

    fn evaluate(
        &self,
        wasm_bytes: &[u8],
        input: &RuleEvaluationInput,
    ) -> Result<RuleEvaluationOutput, RuleSandboxError> {
        #[cfg(not(feature = "wasm-sandbox"))]
        {
            let _ = (wasm_bytes, input);
            Err(RuleSandboxError::FeatureDisabled)
        }
        #[cfg(feature = "wasm-sandbox")]
        {
            self.limits.validate()?;
            if wasm_bytes.len() > self.limits.max_module_bytes {
                return Err(RuleSandboxError::ModuleTooLarge {
                    size: wasm_bytes.len(),
                    limit: self.limits.max_module_bytes,
                });
            }
            vm::execute_evaluate_module(wasm_bytes, input, self.limits)
        }
    }
}
