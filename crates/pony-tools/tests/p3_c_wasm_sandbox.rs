//! P3-C 端到端集成测试：覆盖默认关闭态 fail-closed、合法规则 allow/deny、
//! `if`/`else`、`block`/`br` 栈回退、`br_if` 有限循环、Data 段、死循环 fuel 耗尽、
//! 非法字节码（含 5 字节畸形 LEB128 与无 else 的 `if (result i32)`）、模块/内存/栈超限、
//! 宿主 Import 拒绝、除零与越界内存访问 trap。

use pony_tools::rule_sandbox::{
    DefaultRuleSandbox, RuleEvaluationInput, RuleSandboxError, RuleSandboxPort,
};

#[cfg(feature = "wasm-sandbox")]
use pony_tools::rule_sandbox::{RuleDecision, RuleSandboxLimits, WASM_PAGE_BYTES};

/// 辅助构造标准 WebAssembly 1.0 二进制模块（导出 `evaluate` 函数）。
#[cfg(feature = "wasm-sandbox")]
fn build_wasm_module(
    param_count: u8,
    min_mem_pages: Option<u8>,
    with_host_import: bool,
    extra_i32_locals: u8,
    data_segment: Option<(i32, &[u8])>,
    body_code: &[u8],
) -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    // Section 1: Type [(i32 * param_count) -> (i32)]
    let mut type_sec = vec![0x01, 0x60, param_count];
    type_sec.extend(std::iter::repeat_n(0x7f, usize::from(param_count)));
    type_sec.extend_from_slice(&[0x01, 0x7f]);
    push_section(&mut out, 1, &type_sec);

    // Optional Section 2: Import (wasi_snapshot_preview1.fd_write)
    if with_host_import {
        let mut imp = vec![0x01];
        push_name(&mut imp, "wasi_snapshot_preview1");
        push_name(&mut imp, "fd_write");
        imp.push(0x00);
        imp.push(0x00);
        push_section(&mut out, 2, &imp);
    }

    // Section 3: Function (1 func -> type 0)
    push_section(&mut out, 3, &[0x01, 0x00]);

    // Optional Section 5: Memory
    if let Some(pages) = min_mem_pages {
        push_section(&mut out, 5, &[0x01, 0x00, pages]);
    }

    // Section 7: Export "evaluate" -> func 0
    let mut exp = vec![0x01];
    push_name(&mut exp, "evaluate");
    exp.push(0x00);
    exp.push(0x00);
    push_section(&mut out, 7, &exp);

    // Section 10: Code
    let mut body = if extra_i32_locals == 0 {
        vec![0x00]
    } else {
        vec![0x01, extra_i32_locals, 0x7f]
    };
    body.extend_from_slice(body_code);
    let mut code_sec = vec![0x01];
    push_leb_u32(&mut code_sec, u32::try_from(body.len()).unwrap());
    code_sec.extend_from_slice(&body);
    push_section(&mut out, 10, &code_sec);

    // Optional Section 11: Data segment (active memory 0)
    if let Some((offset, bytes)) = data_segment {
        let mut data_sec = vec![0x01, 0x00, 0x41];
        push_leb_i32(&mut data_sec, offset);
        data_sec.push(0x0b);
        push_leb_u32(&mut data_sec, u32::try_from(bytes.len()).unwrap());
        data_sec.extend_from_slice(bytes);
        push_section(&mut out, 11, &data_sec);
    }

    out
}

#[cfg(feature = "wasm-sandbox")]
fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_leb_u32(out, u32::try_from(payload.len()).unwrap());
    out.extend_from_slice(payload);
}

#[cfg(feature = "wasm-sandbox")]
fn push_name(out: &mut Vec<u8>, s: &str) {
    push_leb_u32(out, u32::try_from(s.len()).unwrap());
    out.extend_from_slice(s.as_bytes());
}

#[cfg(feature = "wasm-sandbox")]
fn push_leb_u32(out: &mut Vec<u8>, mut val: u32) {
    loop {
        let mut byte = u8::try_from(val & 0x7f).unwrap();
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

#[cfg(feature = "wasm-sandbox")]
fn push_leb_i32(out: &mut Vec<u8>, mut val: i32) {
    loop {
        let byte = u8::try_from(val & 0x7f).unwrap();
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        out.push(if done { byte } else { byte | 0x80 });
        if done {
            break;
        }
    }
}

#[cfg(not(feature = "wasm-sandbox"))]
#[test]
fn default_build_is_disabled_and_fails_closed() {
    let sandbox = DefaultRuleSandbox::default();
    assert!(!sandbox.is_enabled());
    let res = sandbox.evaluate(&[0x00, 0x61, 0x73, 0x6d], &RuleEvaluationInput::default());
    assert_eq!(res, Err(RuleSandboxError::FeatureDisabled));
}

#[cfg(feature = "wasm-sandbox")]
#[test]
fn valid_rule_evaluates_allow_deny_control_flow_and_data_segments() {
    let sandbox = DefaultRuleSandbox::new(RuleSandboxLimits {
        max_fuel: 10_000,
        max_memory_bytes: WASM_PAGE_BYTES,
        max_module_bytes: 64 * 1024,
        max_stack_depth: 256,
    })
    .expect("sandbox");
    assert!(sandbox.is_enabled());

    // 1. 参数比较 + if/else (result i32) 双向分支
    // local.get 0; local.get 1; i32.le_s; if (i32) i32.const 1 else i32.const 0 end; end
    let wasm_if_else = build_wasm_module(
        2,
        None,
        false,
        0,
        None,
        &[0x20, 0x00, 0x20, 0x01, 0x4c, 0x04, 0x7f, 0x41, 0x01, 0x05, 0x41, 0x00, 0x0b, 0x0b],
    );
    let allow = sandbox
        .evaluate(&wasm_if_else, &RuleEvaluationInput::with_args(vec![30, 50]))
        .expect("allow eval");
    assert_eq!(allow.decision, RuleDecision::Allow);
    assert_eq!(allow.raw_return, 1);

    let deny = sandbox
        .evaluate(&wasm_if_else, &RuleEvaluationInput::with_args(vec![80, 50]))
        .expect("deny eval");
    assert_eq!(deny.decision, RuleDecision::Deny);
    assert_eq!(deny.raw_return, 0);

    // 2. block (void) 内压入 0 后 br 0 跳出：必须按 WASM 1.0 回退操作数栈，最终返回外层 1 (Allow)
    // i32.const 1; block void; i32.const 0; br 0; end; end
    let wasm_br_unwind = build_wasm_module(
        0,
        None,
        false,
        0,
        None,
        &[0x41, 0x01, 0x02, 0x40, 0x41, 0x00, 0x0c, 0x00, 0x0b, 0x0b],
    );
    let unwound = sandbox
        .evaluate(&wasm_br_unwind, &RuleEvaluationInput::default())
        .expect("br unwind");
    assert_eq!(unwound.decision, RuleDecision::Allow);
    assert_eq!(unwound.raw_return, 1);

    // 3. br_if 有限计数循环：local 0 从 0 累加到 5 后退出，返回 5
    // loop void; local.get 0; i32.const 1; i32.add; local.tee 0; i32.const 5; i32.lt_s; br_if 0; end; local.get 0; end
    let wasm_br_if = build_wasm_module(
        0,
        None,
        false,
        1,
        None,
        &[
            0x03, 0x40, 0x20, 0x00, 0x41, 0x01, 0x6a, 0x22, 0x00, 0x41, 0x05, 0x48, 0x0d, 0x00,
            0x0b, 0x20, 0x00, 0x0b,
        ],
    );
    let counted = sandbox
        .evaluate(&wasm_br_if, &RuleEvaluationInput::default())
        .expect("br_if loop");
    assert_eq!(counted.raw_return, 5);
    assert!(counted.fuel_consumed > 20);

    // 4. Data 段常量 + 线性内存输入载荷比对（Data 段在偏移 32 写入 '/'，与输入 0 偏移首字节比对）
    // i32.const 0; i32.load8_u 0 0; i32.const 32; i32.load8_u 0 0; i32.ne; end
    let wasm_mem_rule = build_wasm_module(
        0,
        Some(1),
        false,
        0,
        Some((32, b"/")),
        &[0x41, 0x00, 0x2d, 0x00, 0x00, 0x41, 0x20, 0x2d, 0x00, 0x00, 0x47, 0x0b],
    );
    let deny_abs = sandbox
        .evaluate(
            &wasm_mem_rule,
            &RuleEvaluationInput::default().with_memory_input(b"/etc/passwd".to_vec()),
        )
        .expect("eval abs path");
    assert_eq!(deny_abs.decision, RuleDecision::Deny);
    assert_eq!(deny_abs.memory_bytes_allocated, WASM_PAGE_BYTES);

    let allow_rel = sandbox
        .evaluate(
            &wasm_mem_rule,
            &RuleEvaluationInput::default().with_memory_input(b"src/lib.rs".to_vec()),
        )
        .expect("eval rel path");
    assert_eq!(allow_rel.decision, RuleDecision::Allow);
}

#[cfg(feature = "wasm-sandbox")]
#[test]
fn infinite_loop_exhausts_fuel_deterministically() {
    let sandbox = DefaultRuleSandbox::new(RuleSandboxLimits {
        max_fuel: 200,
        ..RuleSandboxLimits::default()
    })
    .expect("sandbox");

    let infinite_loop = build_wasm_module(
        0,
        None,
        false,
        0,
        None,
        &[0x03, 0x40, 0x0c, 0x00, 0x0b, 0x41, 0x01, 0x0b],
    );
    let err = sandbox
        .evaluate(&infinite_loop, &RuleEvaluationInput::default())
        .expect_err("infinite loop must exhaust fuel");
    assert_eq!(err, RuleSandboxError::FuelExhausted { limit: 200 });
}

#[cfg(feature = "wasm-sandbox")]
#[test]
fn rejects_invalid_bytecode_limits_memory_overflow_host_imports_and_traps() {
    // 0. 非法预算配置直接拒绝
    assert!(matches!(
        DefaultRuleSandbox::new(RuleSandboxLimits {
            max_fuel: 0,
            ..RuleSandboxLimits::default()
        }),
        Err(RuleSandboxError::InvalidLimits(_))
    ));

    let sandbox = DefaultRuleSandbox::new(RuleSandboxLimits {
        max_fuel: 5_000,
        max_memory_bytes: WASM_PAGE_BYTES,
        max_module_bytes: 1024,
        max_stack_depth: 8,
    })
    .expect("sandbox");

    // 1. 非法魔数、未知指令、无 else 的 if (result i32)、以及 5 字节畸形 i32 LEB128
    assert!(matches!(
        sandbox.evaluate(b"not-wasm", &RuleEvaluationInput::default()),
        Err(RuleSandboxError::InvalidBytecode(_))
    ));
    let bad_opcode = build_wasm_module(0, None, false, 0, None, &[0xff, 0x0b]);
    assert!(matches!(
        sandbox.evaluate(&bad_opcode, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::InvalidBytecode(_))
    ));
    let if_i32_no_else = build_wasm_module(
        0,
        None,
        false,
        0,
        None,
        &[0x41, 0x00, 0x04, 0x7f, 0x41, 0x01, 0x0b, 0x0b],
    );
    assert!(matches!(
        sandbox.evaluate(&if_i32_no_else, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::InvalidBytecode(_))
    ));
    let bad_i32_leb = build_wasm_module(
        0,
        None,
        false,
        0,
        None,
        &[0x41, 0x80, 0x80, 0x80, 0x80, 0x10, 0x0b],
    );
    assert!(matches!(
        sandbox.evaluate(&bad_i32_leb, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::InvalidBytecode(_))
    ));

    // 2. 超过 max_module_bytes 拒绝
    let huge = vec![0u8; 2048];
    assert!(matches!(
        sandbox.evaluate(&huge, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::ModuleTooLarge {
            size: 2048,
            limit: 1024
        })
    ));

    // 3. 声明内存、越界 Data 段与运行期 memory.grow 超限拒绝
    let too_much_mem = build_wasm_module(0, Some(2), false, 0, None, &[0x41, 0x01, 0x0b]);
    assert!(matches!(
        sandbox.evaluate(&too_much_mem, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::MemoryLimitExceeded { .. })
    ));
    let oob_data = build_wasm_module(
        0,
        Some(1),
        false,
        0,
        Some((65_535, b"ABCD")),
        &[0x41, 0x01, 0x0b],
    );
    assert!(matches!(
        sandbox.evaluate(&oob_data, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::MemoryLimitExceeded { .. })
    ));
    let grow_mem = build_wasm_module(0, Some(1), false, 0, None, &[0x41, 0x01, 0x40, 0x00, 0x0b]);
    assert!(matches!(
        sandbox.evaluate(&grow_mem, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::MemoryLimitExceeded { .. })
    ));

    // 4. 任何宿主 Import（WASI/env）一律拒绝，零宿主逃逸
    let with_import = build_wasm_module(0, None, true, 0, None, &[0x41, 0x01, 0x0b]);
    assert!(matches!(
        sandbox.evaluate(&with_import, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::HostImportForbidden(_))
    ));

    // 5. 除零、越界内存读、无内存访存以及操作数栈溢出安全拦截
    let div_zero = build_wasm_module(0, None, false, 0, None, &[0x41, 0x01, 0x41, 0x00, 0x6d, 0x0b]);
    assert!(matches!(
        sandbox.evaluate(&div_zero, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::Trap(_))
    ));
    // 在 65536 字节内存中于偏移 65533 读取 4 字节 i32（越界 1 字节）-> Trap
    let oob_load = build_wasm_module(
        0,
        Some(1),
        false,
        0,
        None,
        &[0x41, 0xfd, 0xff, 0x03, 0x28, 0x02, 0x00, 0x0b],
    );
    assert!(matches!(
        sandbox.evaluate(&oob_load, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::Trap(_))
    ));
    let mem_op_without_decl =
        build_wasm_module(0, None, false, 0, None, &[0x41, 0x00, 0x28, 0x02, 0x00, 0x0b]);
    assert!(matches!(
        sandbox.evaluate(&mem_op_without_decl, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::InvalidBytecode(_))
    ));
    // 连续压入 9 个 i32 触发 max_stack_depth = 8 栈溢出 Trap
    let mut stack_boom = Vec::new();
    for _ in 0..9 {
        stack_boom.extend_from_slice(&[0x41, 0x01]);
    }
    stack_boom.push(0x0b);
    let stack_overflow = build_wasm_module(0, None, false, 0, None, &stack_boom);
    assert!(matches!(
        sandbox.evaluate(&stack_overflow, &RuleEvaluationInput::default()),
        Err(RuleSandboxError::Trap(_))
    ));
}
