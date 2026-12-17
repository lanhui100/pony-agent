//! 用户可见程序名的单一确定性标签源（契约矩阵 C4）。
//!
//! 入口收敛后同一份 CLI 逻辑由两个程序名驱动：`pony`（单二进制入口）与兼容壳
//! `ponycli`。文案**模板**把程序名写为 `{prog}` 占位符，由 `format!` 在渲染时插入
//! [`program_label`]；**绝不对格式化后的整串做替换**——运行期用户数据与工具输出里
//! 出现 `ponycli` 字面量时必须原样保留。

/// 兼容壳程序名，也是未指定/空程序名时的默认标签。
pub const LEGACY_PROGRAM_NAME: &str = "ponycli";

/// 程序名标签值（单一确定性来源）：`"ponycli"` / `"pony"` 原样返回；空串回落旧名；
/// 其余值同样原样返回（不改写大小写/前后缀）。
#[must_use]
pub fn program_label(program_name: &str) -> &str {
    if program_name.is_empty() {
        LEGACY_PROGRAM_NAME
    } else {
        program_name
    }
}

/// 兼容保留：按**纯模板**（不得夹带任何运行期数据）整体替换旧标签；`ponycli` 逐字节不变。
///
/// 生产路径**不**使用它：文案模板已改用 `{prog}` 占位符 + [`program_label`] 由 `format!`
/// 插入程序名，避免把用户输入 / 工具输出里的 `ponycli` 字面量误替换成程序名。
#[must_use]
pub fn render_program_name(template: &str, program_name: &str) -> String {
    if program_name == LEGACY_PROGRAM_NAME {
        template.to_string()
    } else {
        template.replace(LEGACY_PROGRAM_NAME, program_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_program_name_is_byte_identical() {
        assert_eq!(program_label("ponycli"), "ponycli");
        assert_eq!(program_label(""), "ponycli");
        let template = "[ponycli] Usage: ponycli [OPTIONS] / ponycli acp [OPTIONS]";
        assert_eq!(render_program_name(template, "ponycli"), template);
    }

    #[test]
    fn template_label_never_rewrites_runtime_data() {
        assert_eq!(program_label("pony"), "pony");
        let rendered = format!(
            "[{prog}] 不支持的 `--format {data}`",
            prog = program_label("pony"),
            data = "ponycli",
        );
        assert_eq!(rendered, "[pony] 不支持的 `--format ponycli`");
        assert_eq!(
            rendered,
            format!(
                "[{prog}] 不支持的 `--format {data}`",
                prog = program_label("pony"),
                data = "ponycli",
            ),
            "模板渲染必须确定性"
        );
    }
}
