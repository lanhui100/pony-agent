//! 用户可见程序名的单一确定性标签源（契约矩阵 C4）。
//!
//! 单二进制入口收敛后 CLI 逻辑只由 `pony` 驱动。文案**模板**把程序名写为 `{prog}`
//! 占位符，由 `format!` 在渲染时插入 [`program_label`]；**绝不对格式化后的整串做替换**——
//! 运行期用户数据与工具输出里出现 旧兼容名字面量时必须原样保留。

/// 程序名标签值（单一确定性来源）：空串回落单二进制名 `pony`；其余值原样返回
/// （不改写大小写/前后缀）。
#[must_use]
pub fn program_label(program_name: &str) -> &str {
    if program_name.is_empty() {
        "pony"
    } else {
        program_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_program_label_is_pony() {
        assert_eq!(program_label("pony"), "pony");
        assert_eq!(program_label(""), "pony");
        assert_eq!(program_label("custom-label"), "custom-label");
    }

    #[test]
    fn template_label_never_rewrites_runtime_data() {
        assert_eq!(program_label("pony"), "pony");
        let legacy = ["pony", "cli"].concat();
        let rendered = format!(
            "[{prog}] 不支持的 `--format {data}`",
            prog = program_label("pony"),
            data = legacy,
        );
        assert_eq!(
            rendered,
            format!("[pony] 不支持的 `--format {legacy}`")
        );
    }
}
