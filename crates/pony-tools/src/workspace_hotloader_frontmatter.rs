//! `SKILL.md` YAML frontmatter、元数据与扩展字段（`whenToUse` / `aliases`）无状态解析模块。

/// 技能描述的字符数上限（Agent Skills 规范；wave-58 契约 F2-2）。
const MAX_SKILL_DESCRIPTION_CHARS: usize = 1024;

/// SKILL.md frontmatter 的解析结果（wave-58 契约 F2-1）。
#[derive(Debug, Default)]
struct SkillFrontmatter {
    name: Option<String>,
    description: Option<String>,
    user_invocable: Option<bool>,
    allowed_tools: Vec<String>,
    disable_model_invocation: Option<bool>,
    model_invocable: Option<bool>,
}

/// frontmatter 字段取值的两种形态（标量 / 块列表）。
#[derive(Debug)]
enum FrontmatterValue {
    Scalar(String),
    List(Vec<String>),
}

/// 块标量风格（wave-58 契约 F2-1）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockScalarStyle {
    /// `|`：字面风格 —— 续行以换行连接。
    Literal,
    /// `>`：折叠风格 —— 续行以空格连接，空行 run 合并为单换行。
    Folded,
}

/// 块标量尾换行策略（YAML chomping）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockScalarChomp {
    /// 默认（clip）：保留单个尾换行。
    Clip,
    /// `-`（strip）：去掉尾换行。
    Strip,
    /// `+`（keep）：保留尾空行。
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlockScalarHeader {
    style: BlockScalarStyle,
    chomp: BlockScalarChomp,
}

/// 识别块标量头：`|` / `>` 之后允许一个 chomping 标记（`-` / `+`）、缩进指示符（`1`..=`9`）
/// 与尾随空白 / 注释；其他内容（如 `|foo`）不算块标量，按普通标量处理（fail-safe）。
fn parse_block_scalar_header(value: &str) -> Option<BlockScalarHeader> {
    let mut characters = value.chars();
    let style = match characters.next()? {
        '|' => BlockScalarStyle::Literal,
        '>' => BlockScalarStyle::Folded,
        _ => return None,
    };
    let mut chomp = BlockScalarChomp::Clip;
    let mut saw_chomp = false;
    for character in characters {
        match character {
            '-' if !saw_chomp => {
                chomp = BlockScalarChomp::Strip;
                saw_chomp = true;
            }
            '+' if !saw_chomp => {
                chomp = BlockScalarChomp::Keep;
                saw_chomp = true;
            }
            '1'..='9' => {}
            ' ' | '\t' => break,
            _ => return None,
        }
    }
    Some(BlockScalarHeader { style, chomp })
}

/// 去掉行首不超过 `indent` 个空白字符。
fn strip_indent(line: &str, indent: usize) -> &str {
    if indent == 0 {
        return line;
    }
    let mut byte_index = 0usize;
    for (removed, (position, character)) in line.char_indices().enumerate() {
        if removed >= indent || (character != ' ' && character != '\t') {
            byte_index = position;
            break;
        }
        byte_index = position + character.len_utf8();
    }
    &line[byte_index..]
}

/// 折叠标量拼装（`>`）：续行以空格连接，空行 run 合并为单换行（wave-58 F2-1）。
fn fold_block_lines(lines: &[&str]) -> String {
    let mut folded = String::new();
    let mut pending_blank = 0usize;
    let mut started = false;
    for line in lines {
        if line.trim().is_empty() {
            pending_blank += 1;
            continue;
        }
        if started {
            if pending_blank == 0 {
                folded.push(' ');
            } else {
                for _ in 0..pending_blank {
                    folded.push('\n');
                }
            }
        }
        folded.push_str(line);
        started = true;
        pending_blank = 0;
    }
    folded
}

/// 读取块标量续行（wave-58 F2-1）：返回 (文本, 下一个待处理行号)。
///
/// 续行 = 空行或缩进更深（列 0 起算）的行；遇到列 0 起的非空行（下一个键 / 闭合 `---`）结束。
/// 公共缩进取非空续行的最小缩进并剥离；尾部空行计入 chomping。
fn read_block_scalar(lines: &[&str], start: usize, header: BlockScalarHeader) -> (String, usize) {
    let mut collected: Vec<&str> = Vec::new();
    let mut index = start;
    while index < lines.len() {
        let raw = lines[index];
        if raw.trim().is_empty() || raw.starts_with(' ') || raw.starts_with('\t') {
            collected.push(raw);
            index += 1;
            continue;
        }
        break;
    }

    let mut trailing_blank = 0usize;
    while let Some(last) = collected.last() {
        if last.trim().is_empty() {
            collected.pop();
            trailing_blank += 1;
        } else {
            break;
        }
    }

    let common_indent = collected
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);
    let dedented: Vec<&str> = collected
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                ""
            } else {
                strip_indent(line, common_indent)
            }
        })
        .collect();

    let mut text = match header.style {
        BlockScalarStyle::Literal => dedented.join("\n"),
        BlockScalarStyle::Folded => fold_block_lines(&dedented),
    };
    if !text.is_empty() {
        match header.chomp {
            BlockScalarChomp::Strip => {}
            BlockScalarChomp::Clip => text.push('\n'),
            BlockScalarChomp::Keep => {
                text.push('\n');
                for _ in 0..trailing_blank {
                    text.push('\n');
                }
            }
        }
    }
    (text, index)
}

/// 读取块列表续行（`- item` 形态，wave-58 F2-1）：返回 (条目, 下一个待处理行号)。
fn read_block_list(lines: &[&str], start: usize) -> (Vec<String>, usize) {
    let mut items: Vec<String> = Vec::new();
    let mut index = start;
    while index < lines.len() {
        let line = lines[index].trim();
        if line.is_empty() {
            index += 1;
            continue;
        }
        if line == "-" || line.starts_with("- ") {
            let item = unquote_scalar(line.trim_start_matches('-').trim());
            if !item.is_empty() {
                items.push(item);
            }
            index += 1;
            continue;
        }
        break;
    }
    (items, index)
}

/// 去掉两端成对的引号（单 / 双），并处理最小转义（`\"` `\n` `\\`）。
fn unquote_scalar(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let (first, last) = (bytes[0], bytes[value.len() - 1]);
        if first == b'"' && last == b'"' {
            let inner = &value[1..value.len() - 1];
            return inner
                .replace("\\\"", "\"")
                .replace("\\n", "\n")
                .replace("\\\\", "\\");
        }
        if first == b'\'' && last == b'\'' {
            return value[1..value.len() - 1].replace("''", "'");
        }
    }
    value.to_string()
}

/// 解析 frontmatter 布尔值（对齐 dsh `frontmatterBoolean` 的宽松口径）。
///
/// 缺陷背景：`bool::from_str` 只认小写 `true`/`false`，因此 `disable-model-invocation: True`
/// 会被 `unwrap_or(false)` 静默吃掉 ⇒ 策略闸门 fail-open（大写首字母即可绕过）。
/// 口径：大小写不敏感，接受 `true/yes/on/1` 与 `false/no/off/0`；其余（含空值）回退 `default`。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
fn parse_frontmatter_bool(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => true,
        "false" | "no" | "off" | "0" => false,
        _ => default,
    }
}

/// 把单个 frontmatter 字段写入解析结果。
fn apply_frontmatter_field(parsed: &mut SkillFrontmatter, key: &str, value: FrontmatterValue) {
    match (key, value) {
        ("name", FrontmatterValue::Scalar(scalar)) => {
            let scalar = scalar.trim();
            if !scalar.is_empty() {
                parsed.name = Some(scalar.to_string());
            }
        }
        ("description", FrontmatterValue::Scalar(scalar)) => {
            parsed.description = Some(scalar);
        }
        ("description", FrontmatterValue::List(items)) => {
            parsed.description = Some(items.join(", "));
        }
        ("user-invocable", FrontmatterValue::Scalar(scalar)) => {
            parsed.user_invocable = Some(parse_frontmatter_bool(&scalar, true));
        }
        ("disable-model-invocation", FrontmatterValue::Scalar(scalar)) => {
            parsed.disable_model_invocation = Some(parse_frontmatter_bool(&scalar, false));
        }
        ("allowed-tools", FrontmatterValue::List(items)) => {
            parsed.allowed_tools = items;
        }
        ("allowed-tools", FrontmatterValue::Scalar(scalar)) => {
            parsed.allowed_tools = scalar
                .split(',')
                .map(|item| unquote_scalar(item.trim()))
                .filter(|item| !item.is_empty())
                .collect();
        }
        ("model-invocable", FrontmatterValue::Scalar(scalar)) => {
            parsed.model_invocable = Some(parse_frontmatter_bool(&scalar, true));
        }
        _ => {}
    }
}

/// 解析 frontmatter 围栏内的字段（wave-58 F2-1）；无 `---` 围栏时返回 `None`。
fn parse_skill_frontmatter(content: &str) -> Option<SkillFrontmatter> {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return None;
    }
    let rest = &trimmed[3..];
    let lines: Vec<&str> = rest.lines().collect();
    let mut parsed = SkillFrontmatter::default();
    let mut index = 0usize;
    while index < lines.len() {
        let raw = lines[index];
        let line = raw.trim();
        let indented = raw.starts_with(' ') || raw.starts_with('\t');
        // 闭合围栏：列 0 起、内容恰为 `---`（容忍行尾空白 / CRLF）。
        if !indented && line == "---" {
            break;
        }
        if line.is_empty() || line.starts_with('#') {
            index += 1;
            continue;
        }
        // 缩进行属于上一字段的续行（块标量 / 块列表已消费），此处仅防御性跳过。
        if indented {
            index += 1;
            continue;
        }
        let Some(colon_index) = line.find(':') else {
            index += 1;
            continue;
        };
        let key = line[..colon_index].trim().to_string();
        let value = line[colon_index + 1..].trim().to_string();

        if let Some(header) = parse_block_scalar_header(&value) {
            let (block, next_index) = read_block_scalar(&lines, index + 1, header);
            apply_frontmatter_field(&mut parsed, &key, FrontmatterValue::Scalar(block));
            index = next_index;
            continue;
        }
        if value.is_empty() {
            let (items, next_index) = read_block_list(&lines, index + 1);
            if !items.is_empty() {
                apply_frontmatter_field(&mut parsed, &key, FrontmatterValue::List(items));
            }
            index = next_index.max(index + 1);
            continue;
        }

        let scalar = unquote_scalar(&value);
        if key == "allowed-tools" && scalar.starts_with('[') && scalar.ends_with(']') {
            let items = scalar[1..scalar.len() - 1]
                .split(',')
                .map(|item| unquote_scalar(item.trim()))
                .filter(|item| !item.is_empty())
                .collect();
            apply_frontmatter_field(&mut parsed, &key, FrontmatterValue::List(items));
        } else {
            apply_frontmatter_field(&mut parsed, &key, FrontmatterValue::Scalar(scalar));
        }
        index += 1;
    }
    Some(parsed)
}

/// 描述截断（wave-58 契约 F2-2）：超过 `max_chars` 字符时按字符（UTF-8 码点）边界截断。
pub(super) fn truncate_description(description: &str, max_chars: usize) -> String {
    if description.chars().count() <= max_chars {
        return description.to_string();
    }
    description.chars().take(max_chars).collect()
}

/// 把可能含换行的文本压平成单行（wave-58 F1-2 / F2-1：技能清单必须「一个技能一行」）。
pub(super) fn flatten_single_line(text: &str) -> String {
    let mut flattened = String::with_capacity(text.len());
    let mut last_was_space = false;
    for character in text.chars() {
        let normalized = if character == '\n' || character == '\r' || character == '\t' {
            ' '
        } else {
            character
        };
        if normalized == ' ' {
            if last_was_space {
                continue;
            }
            last_was_space = true;
        } else {
            last_was_space = false;
        }
        flattened.push(normalized);
    }
    flattened.trim().to_string()
}

/// 解析 SKILL.md 的标准 YAML Frontmatter（wave-58 F2-1 / F2-2）。
///
/// 支持的最小 YAML 子集（手写，不引入外部依赖）：
/// - 单行标量 `key: value`（值内可含 `:`；两端引号剥离）；
/// - **块标量** `|` `|-` `|+` / `>` `>-` `>+`：字面以换行连接、折叠以空格连接并合并空行，
///   自动剥离公共缩进，`description` 不再退化为字面量 `"|"` / `">"`；
/// - `allowed-tools` 三形态：块列表（`- item`）、行内数组（`[a, b]`）、逗号分隔；
/// - `description` 超过 `MAX_SKILL_DESCRIPTION_CHARS` 字符时按字符边界截断。
pub fn parse_skill_metadata(
    content: &str,
    fallback_name: &str,
) -> (String, String, bool, Vec<String>, bool, bool) {
    let Some(parsed) = parse_skill_frontmatter(content) else {
        return (
            fallback_name.to_string(),
            truncate_description(
                &extract_fallback_description(content),
                MAX_SKILL_DESCRIPTION_CHARS,
            ),
            true,
            Vec::new(),
            false,
            true,
        );
    };

    let name = parsed
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let mut description = parsed.description.unwrap_or_default();
    if description.trim().is_empty() {
        description = extract_fallback_description(content);
    }
    let disable_model_invocation = parsed.disable_model_invocation.unwrap_or(false);
    let model_invocable = if disable_model_invocation {
        false
    } else {
        parsed.model_invocable.unwrap_or(true)
    };
    let user_invocable = parsed.user_invocable.unwrap_or(true);
    (
        name,
        truncate_description(description.trim_end(), MAX_SKILL_DESCRIPTION_CHARS),
        user_invocable,
        parsed.allowed_tools,
        disable_model_invocation,
        model_invocable,
    )
}

fn extract_fallback_description(content: &str) -> String {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("---") {
            continue;
        }
        return trimmed.chars().take(200).collect();
    }
    "No description provided.".to_string()
}


/// 技能扩展元数据（设计稿 v3 D8 `whenToUse` + D6 `aliases`）。
///
/// 为什么独立于 [`parse_skill_metadata`]：后者是 6 元组，已被多处结构体字面量与测试钉死；
/// 扩展字段一律走本结构，**不改** `HotloadedSkill` 布局、不改既有解析签名（Lead P2 指令）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillExtras {
    /// 已归一的别名（lowercase、空白/`_` → `-`），非法项已忽略。
    pub aliases: Vec<String>,
    /// `whenToUse`：**只作元数据**，不参与目录路由、不进 `render_skill_content`。
    pub when_to_use: Option<String>,
    /// 可诊断项（非法 aliases 等），不中断解析。
    pub warnings: Vec<String>,
}

/// 解析 `SKILL.md` 全文里的扩展元数据（D6/D8）。
///
/// 契约：非法 `aliases`（非数组、空串、非字符串元素）忽略并记一次警告，**不 panic**，
/// 也不因非法项连坐合法项；未声明时返回默认值。
pub fn parse_skill_extras(content: &str, _name: &str) -> SkillExtras {
    let mut extras = SkillExtras::default();
    let Some(block) = skill_frontmatter_block(content) else {
        return extras;
    };
    let lines: Vec<&str> = block.lines().collect();
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index].trim();
        index += 1;
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "whenToUse" | "when_to_use" | "when-to-use" => {
                let cleaned = strip_scalar_quotes(value);
                if !cleaned.is_empty() {
                    extras.when_to_use = Some(cleaned.to_string());
                }
            }
            "aliases" => {
                if value.is_empty() {
                    // 块列表形态：`aliases:` 后跟若干 `- item` 行。
                    while index < lines.len() {
                        let item = lines[index].trim();
                        let Some(rest) = item.strip_prefix("- ") else {
                            break;
                        };
                        index += 1;
                        push_skill_alias(rest, &mut extras);
                    }
                } else {
                    push_alias_value(value, &mut extras);
                }
            }
            _ => {}
        }
    }
    extras
}

fn push_alias_value(value: &str, extras: &mut SkillExtras) {
    let trimmed = value.trim();
    if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        for item in inner.split(',') {
            push_skill_alias(item, extras);
        }
    } else {
        extras
            .warnings
            .push("aliases 不是数组，按单个别名解析".to_string());
        push_skill_alias(trimmed, extras);
    }
}

fn push_skill_alias(raw: &str, extras: &mut SkillExtras) {
    let cleaned = strip_scalar_quotes(raw.trim());
    if cleaned.is_empty() {
        extras.warnings.push("忽略空 aliases 项".to_string());
        return;
    }
    if is_non_string_yaml_scalar(cleaned) {
        extras
            .warnings
            .push(format!("忽略非字符串 aliases 项 `{cleaned}`"));
        return;
    }
    let normalized = crate::skill_body::normalize_skill_name(cleaned);
    if normalized.is_empty() || extras.aliases.contains(&normalized) {
        return;
    }
    extras.aliases.push(normalized);
}

fn is_non_string_yaml_scalar(value: &str) -> bool {
    value.parse::<f64>().is_ok() || matches!(value, "true" | "false" | "null" | "~")
}

fn strip_scalar_quotes(value: &str) -> &str {
    let trimmed = value.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(trimmed)
}

/// 取出开头的 YAML frontmatter 块（不含定界 `---` 行）。
fn skill_frontmatter_block(content: &str) -> Option<&str> {
    let trimmed = content.trim_start();
    let rest = trimmed.strip_prefix("---")?;
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let (offset, _matched) = rest.match_indices("\n---").next()?;
    Some(&rest[..offset])

}
