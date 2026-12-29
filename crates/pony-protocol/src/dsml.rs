/// wave-tui-session-resilience C1：DSML 工具调用协议原文的**唯一**清洗与流式隔离入口。
/// 二元隔离在 SSE 解析层完成，流式增量、最终累计文本与历史回放共用同一语义；
/// 纯函数/无外部依赖状态机、不误伤 markdown 代码块 / 普通含尖括号正文。
use serde_json::{Map, Value};

const DSML_PLACEHOLDER: &str = "［工具调用］";

/// 从 DSML 协议块中还原出的工具调用指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDsmlToolCall {
    pub name: String,
    pub arguments: Value,
}

/// [`DsmlStreamFilter::finish`] 的流结束收口结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DsmlStreamFinish {
    pub trailing_text: String,
    pub tool_calls: Vec<ParsedDsmlToolCall>,
    pub saw_dsml_block: bool,
    pub had_malformed_block: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagDirection {
    Open,
    Close,
    SelfClosing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DsmlTagKind {
    Calls,
    Invoke,
    Parameter,
    Other,
}

#[derive(Debug, Clone, Default)]
struct FenceTracker {
    at_line_start: bool,
    leading_backticks: usize,
    in_fence: bool,
}

impl FenceTracker {
    fn new() -> Self {
        Self {
            at_line_start: true,
            leading_backticks: 0,
            in_fence: false,
        }
    }

    fn observe_str(&mut self, text: &str) {
        for ch in text.chars() {
            self.observe_char(ch);
        }
    }

    fn observe_char(&mut self, ch: char) {
        if ch == '\n' {
            self.at_line_start = true;
            self.leading_backticks = 0;
            return;
        }
        if ch == '\r' {
            return;
        }
        if self.at_line_start {
            if (ch == ' ' || ch == '\t') && self.leading_backticks == 0 {
                return;
            }
            if ch == '`' {
                self.leading_backticks += 1;
                if self.leading_backticks == 3 {
                    self.in_fence = !self.in_fence;
                    self.at_line_start = false;
                    self.leading_backticks = 0;
                }
                return;
            }
            self.at_line_start = false;
            self.leading_backticks = 0;
            return;
        }
        self.leading_backticks = 0;
    }
}

#[derive(Debug, Clone)]
struct DsmlBlockBuffer {
    raw: String,
    open_tag_parsed: bool,
    outer_kind: DsmlTagKind,
    in_open_tag_quotes: bool,
}

impl DsmlBlockBuffer {
    fn new(prefix: String) -> Self {
        Self {
            raw: prefix,
            open_tag_parsed: false,
            outer_kind: DsmlTagKind::Other,
            in_open_tag_quotes: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinePosition {
    AtLineStart,
    MidLine,
}

impl LinePosition {
    fn from_fence(fence: &FenceTracker) -> Self {
        if fence.at_line_start {
            Self::AtLineStart
        } else {
            Self::MidLine
        }
    }
}

#[derive(Debug, Clone)]
enum StreamFilterState {
    Normal,
    MaybeTag {
        buf: String,
        line_pos: LinePosition,
    },
    InBlock(DsmlBlockBuffer),
    SwallowBlockNewline {
        pending_cr: Option<char>,
    },
}

/// 有状态流式 DSML 协议过滤器：在跨 SSE chunk 边界准确缓冲可疑 `<...` 前缀、
/// 整体隔离单/双竖线 DSML 协议块，并在流结束时提取完整可执行的工具调用。
#[derive(Debug, Clone)]
pub struct DsmlStreamFilter {
    fence: FenceTracker,
    state: StreamFilterState,
    captured_blocks: Vec<String>,
    saw_dsml_block: bool,
    had_malformed_block: bool,
}

impl Default for DsmlStreamFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl DsmlStreamFilter {
    /// 创建一个从行首非 fenced 上下文起步的流式过滤器。
    pub fn new() -> Self {
        Self {
            fence: FenceTracker::new(),
            state: StreamFilterState::Normal,
            captured_blocks: Vec::new(),
            saw_dsml_block: false,
            had_malformed_block: false,
        }
    }

    /// 喂入一段流式文本增量，返回可安全透传的可见正文增量。
    pub fn push(&mut self, chunk: &str) -> String {
        let mut out = String::with_capacity(chunk.len());
        for ch in chunk.chars() {
            self.step_char(ch, &mut out);
        }
        out
    }

    /// 流结束收口：刷出非 DSML 的尾部缓冲，解析全部已捕获协议块并报告残缺状态。
    pub fn finish(mut self) -> DsmlStreamFinish {
        let mut trailing_text = String::new();
        match std::mem::replace(&mut self.state, StreamFilterState::Normal) {
            StreamFilterState::Normal | StreamFilterState::SwallowBlockNewline { .. } => {}
            StreamFilterState::MaybeTag { buf, line_pos } => {
                if is_incomplete_dsml_tail(&buf, line_pos) {
                    self.saw_dsml_block = true;
                    self.had_malformed_block = true;
                } else {
                    trailing_text.push_str(&buf);
                }
            }
            StreamFilterState::InBlock(block) => {
                self.saw_dsml_block = true;
                self.captured_blocks.push(block.raw);
            }
        }

        let mut tool_calls = Vec::new();
        for block in &self.captured_blocks {
            let parsed = parse_dsml_block(block);
            if parsed.malformed {
                self.had_malformed_block = true;
            }
            tool_calls.extend(parsed.calls);
        }

        DsmlStreamFinish {
            trailing_text,
            tool_calls,
            saw_dsml_block: self.saw_dsml_block,
            had_malformed_block: self.had_malformed_block,
        }
    }

    fn step_char(&mut self, ch: char, out: &mut String) {
        let state = std::mem::replace(&mut self.state, StreamFilterState::Normal);
        match state {
            StreamFilterState::Normal => self.step_normal(ch, out),
            StreamFilterState::MaybeTag { buf, line_pos } => {
                self.step_maybe_tag(buf, line_pos, ch, out);
            }
            StreamFilterState::InBlock(block) => self.step_in_block(block, ch),
            StreamFilterState::SwallowBlockNewline { pending_cr } => {
                self.step_swallow_newline(pending_cr, ch, out);
            }
        }
    }

    fn step_normal(&mut self, ch: char, out: &mut String) {
        if !self.fence.in_fence && ch == '<' {
            self.state = StreamFilterState::MaybeTag {
                buf: "<".to_string(),
                line_pos: LinePosition::from_fence(&self.fence),
            };
            return;
        }
        out.push(ch);
        self.fence.observe_char(ch);
    }

    fn step_maybe_tag(
        &mut self,
        mut buf: String,
        line_pos: LinePosition,
        ch: char,
        out: &mut String,
    ) {
        if ch == '<' {
            out.push_str(&buf);
            self.fence.observe_str(&buf);
            self.state = StreamFilterState::MaybeTag {
                buf: "<".to_string(),
                line_pos: LinePosition::from_fence(&self.fence),
            };
            return;
        }

        buf.push(ch);
        let sig = dsml_signature(&buf);
        if is_confirmed_dsml_prefix(&sig) {
            self.saw_dsml_block = true;
            self.state = StreamFilterState::InBlock(DsmlBlockBuffer::new(buf));
            return;
        }
        if is_possible_dsml_prefix(&sig) {
            self.state = StreamFilterState::MaybeTag { buf, line_pos };
            return;
        }

        out.push_str(&buf);
        self.fence.observe_str(&buf);
        self.state = StreamFilterState::Normal;
    }

    fn step_in_block(&mut self, mut block: DsmlBlockBuffer, ch: char) {
        block.raw.push(ch);
        if !block.open_tag_parsed {
            if ch == '"' {
                block.in_open_tag_quotes = !block.in_open_tag_quotes;
                self.state = StreamFilterState::InBlock(block);
                return;
            }
            if ch == '>' && !block.in_open_tag_quotes {
                match parse_dsml_tag_header(&block.raw) {
                    Some((TagDirection::SelfClosing, DsmlTagKind::Invoke)) => {
                        self.captured_blocks.push(block.raw);
                        self.state = StreamFilterState::SwallowBlockNewline { pending_cr: None };
                        return;
                    }
                    Some(
                        (TagDirection::Close | TagDirection::SelfClosing, _)
                        | (TagDirection::Open, DsmlTagKind::Other),
                    )
                    | None => {
                        self.had_malformed_block = true;
                        self.captured_blocks.push(block.raw);
                        self.state = StreamFilterState::SwallowBlockNewline { pending_cr: None };
                        return;
                    }
                    Some((TagDirection::Open, kind)) => {
                        block.outer_kind = kind;
                        block.open_tag_parsed = true;
                    }
                }
            }
            self.state = StreamFilterState::InBlock(block);
            return;
        }

        if ch == '>' && block_ends_with_closing_tag(&block.raw, block.outer_kind) {
            self.captured_blocks.push(block.raw);
            self.state = StreamFilterState::SwallowBlockNewline { pending_cr: None };
            return;
        }
        self.state = StreamFilterState::InBlock(block);
    }

    fn step_swallow_newline(&mut self, pending_cr: Option<char>, ch: char, out: &mut String) {
        if pending_cr.is_none() && ch == '\r' {
            self.state = StreamFilterState::SwallowBlockNewline {
                pending_cr: Some('\r'),
            };
            return;
        }
        if ch == '\n' {
            self.fence.observe_char('\n');
            self.state = StreamFilterState::Normal;
            return;
        }
        if let Some(cr) = pending_cr {
            out.push(cr);
            self.fence.observe_char(cr);
        }
        self.step_normal(ch, out);
    }
}

/// 对整段文本执行一次 [`DsmlStreamFilter`] 隔离与工具调用提取（供非流式同步响应复用）。
pub fn extract_dsml_text_and_tool_calls(text: &str) -> DsmlStreamFinish {
    let mut filter = DsmlStreamFilter::new();
    let mut cleaned = filter.push(text);
    let mut finish = filter.finish();
    if !finish.trailing_text.is_empty() {
        cleaned.push_str(&finish.trailing_text);
    }
    finish.trailing_text = cleaned;
    finish
}

/// DSML 标记的规范写法的「归一化签名」：大小写不敏感 + 全角/半角竖线统一。
/// 只用于判定，绝不改写用户正文（输出仍逐字保真原字符）。
fn dsml_signature(text: &str) -> String {
    text.to_ascii_lowercase().replace('｜', "|")
}

fn is_confirmed_dsml_prefix(sig: &str) -> bool {
    matches!(
        sig,
        "<|dsml|" | "<||dsml|" | "</|dsml|" | "</||dsml|"
    )
}

fn is_possible_dsml_prefix(sig: &str) -> bool {
    const TARGETS: [&str; 4] = ["<|dsml|", "<||dsml|", "</|dsml|", "</||dsml|"];
    TARGETS.iter().any(|target| target.starts_with(sig))
}

fn is_incomplete_dsml_tail(buf: &str, line_pos: LinePosition) -> bool {
    if buf == "<" || buf == "</" {
        return false;
    }
    if buf.contains('｜') {
        return true;
    }
    let sig = dsml_signature(buf);
    if sig.contains('d') {
        return true;
    }
    line_pos == LinePosition::AtLineStart && is_possible_dsml_prefix(&sig)
}

fn block_ends_with_closing_tag(raw: &str, expected_kind: DsmlTagKind) -> bool {
    let window_start = floor_char_boundary(raw, raw.len().saturating_sub(128));
    let tail_window = &raw[window_start..];
    let Some(rel_lt) = tail_window.rfind('<') else {
        return false;
    };
    let candidate = &tail_window[rel_lt..];
    matches!(
        parse_dsml_tag_header(candidate),
        Some((TagDirection::Close, kind)) if kind == expected_kind
    )
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut idx = index.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn parse_dsml_tag_header(tag: &str) -> Option<(TagDirection, DsmlTagKind)> {
    let inner = tag.strip_prefix('<')?.strip_suffix('>')?;
    let (direction, rest) = if let Some(after_slash) = inner.strip_prefix('/') {
        (TagDirection::Close, after_slash)
    } else if let Some(before_slash) = inner.strip_suffix('/') {
        (TagDirection::SelfClosing, before_slash)
    } else {
        (TagDirection::Open, inner)
    };
    let sig = dsml_signature(rest.trim_start());
    let after_pipes = sig
        .strip_prefix("||dsml||")
        .or_else(|| sig.strip_prefix("|dsml|"))?;
    let name_token = after_pipes
        .trim_start()
        .split(|ch: char| ch.is_whitespace() || ch == '/' || ch == '>')
        .next()
        .unwrap_or("");
    let kind = match name_token {
        "function_calls" | "calls" => DsmlTagKind::Calls,
        "invoke" => DsmlTagKind::Invoke,
        "parameter" => DsmlTagKind::Parameter,
        _ => DsmlTagKind::Other,
    };
    Some((direction, kind))
}

#[derive(Debug)]
struct BlockParseResult {
    calls: Vec<ParsedDsmlToolCall>,
    malformed: bool,
}

#[derive(Debug, Clone, Copy)]
struct TagSpan<'a> {
    start: usize,
    end: usize,
    direction: TagDirection,
    kind: DsmlTagKind,
    raw_tag: &'a str,
}

fn parse_dsml_block(block: &str) -> BlockParseResult {
    let Some(first) = find_next_dsml_tag(block, 0) else {
        return BlockParseResult {
            calls: Vec::new(),
            malformed: true,
        };
    };
    if first.start != 0 || first.direction == TagDirection::Close {
        return BlockParseResult {
            calls: Vec::new(),
            malformed: true,
        };
    }

    match (first.direction, first.kind) {
        (TagDirection::SelfClosing, DsmlTagKind::Invoke) => parse_single_self_closing_invoke(first.raw_tag),
        (TagDirection::Open, DsmlTagKind::Invoke) => parse_single_invoke_block(block, first),
        (TagDirection::Open, DsmlTagKind::Calls) => parse_calls_block(block, first.end),
        _ => BlockParseResult {
            calls: Vec::new(),
            malformed: true,
        },
    }
}

fn parse_single_self_closing_invoke(raw_tag: &str) -> BlockParseResult {
    let attrs = extract_tag_attributes(raw_tag);
    let Some(name) = attr_value(&attrs, "name").map(str::trim).filter(|n| !n.is_empty()) else {
        return BlockParseResult {
            calls: Vec::new(),
            malformed: true,
        };
    };
    BlockParseResult {
        calls: vec![ParsedDsmlToolCall {
            name: name.to_string(),
            arguments: Value::Object(Map::new()),
        }],
        malformed: false,
    }
}

fn parse_single_invoke_block(block: &str, open_tag: TagSpan<'_>) -> BlockParseResult {
    let attrs = extract_tag_attributes(open_tag.raw_tag);
    let Some(name) = attr_value(&attrs, "name").map(str::trim).filter(|n| !n.is_empty()) else {
        return BlockParseResult {
            calls: Vec::new(),
            malformed: true,
        };
    };
    let Some(close_tag) = find_matching_close_tag(block, open_tag.end, DsmlTagKind::Invoke) else {
        return BlockParseResult {
            calls: Vec::new(),
            malformed: true,
        };
    };
    if !block[close_tag.end..].trim().is_empty() {
        return BlockParseResult {
            calls: Vec::new(),
            malformed: true,
        };
    }
    let Some(arguments) = parse_invoke_parameters(&block[open_tag.end..close_tag.start]) else {
        return BlockParseResult {
            calls: Vec::new(),
            malformed: true,
        };
    };
    BlockParseResult {
        calls: vec![ParsedDsmlToolCall {
            name: name.to_string(),
            arguments,
        }],
        malformed: false,
    }
}

fn parse_calls_block(block: &str, body_start: usize) -> BlockParseResult {
    let mut calls = Vec::new();
    let mut cursor = body_start;
    let mut saw_closing_calls = false;

    while let Some(tag) = find_next_dsml_tag(block, cursor) {
        if !block[cursor..tag.start].trim().is_empty() {
            return BlockParseResult {
                calls: Vec::new(),
                malformed: true,
            };
        }
        match (tag.direction, tag.kind) {
            (TagDirection::Close, DsmlTagKind::Calls) => {
                if !block[tag.end..].trim().is_empty() {
                    return BlockParseResult {
                        calls: Vec::new(),
                        malformed: true,
                    };
                }
                saw_closing_calls = true;
                break;
            }
            (TagDirection::SelfClosing, DsmlTagKind::Invoke) => {
                let single = parse_single_self_closing_invoke(tag.raw_tag);
                if single.malformed {
                    return BlockParseResult {
                        calls: Vec::new(),
                        malformed: true,
                    };
                }
                calls.extend(single.calls);
                cursor = tag.end;
            }
            (TagDirection::Open, DsmlTagKind::Invoke) => {
                let attrs = extract_tag_attributes(tag.raw_tag);
                let Some(name) = attr_value(&attrs, "name").map(str::trim).filter(|n| !n.is_empty()) else {
                    return BlockParseResult {
                        calls: Vec::new(),
                        malformed: true,
                    };
                };
                let Some(close_invoke) = find_matching_close_tag(block, tag.end, DsmlTagKind::Invoke) else {
                    return BlockParseResult {
                        calls: Vec::new(),
                        malformed: true,
                    };
                };
                let Some(arguments) = parse_invoke_parameters(&block[tag.end..close_invoke.start]) else {
                    return BlockParseResult {
                        calls: Vec::new(),
                        malformed: true,
                    };
                };
                calls.push(ParsedDsmlToolCall {
                    name: name.to_string(),
                    arguments,
                });
                cursor = close_invoke.end;
            }
            _ => {
                return BlockParseResult {
                    calls: Vec::new(),
                    malformed: true,
                };
            }
        }
    }

    if !saw_closing_calls {
        // stop-token 截掉 `</｜DSML｜function_calls>` 时，只要内层 `<invoke>` 完整闭合且后面仅余空白，仍可安全还原。
        let only_trailing_ws = block[cursor..].trim().is_empty();
        let malformed = calls.is_empty() || !only_trailing_ws;
        return BlockParseResult {
            calls: if malformed { Vec::new() } else { calls },
            malformed,
        };
    }

    let malformed = calls.is_empty();
    BlockParseResult {
        calls,
        malformed,
    }
}

fn find_matching_close_tag(
    src: &str,
    from: usize,
    target_kind: DsmlTagKind,
) -> Option<TagSpan<'_>> {
    let mut cursor = from;
    while let Some(tag) = find_next_dsml_tag(src, cursor) {
        if tag.direction == TagDirection::Close && tag.kind == target_kind {
            return Some(tag);
        }
        if tag.direction == TagDirection::Open && tag.kind == target_kind {
            return None;
        }
        cursor = tag.end;
    }
    None
}

fn parse_invoke_parameters(inner: &str) -> Option<Value> {
    let mut map = Map::new();
    let mut cursor = 0;

    while let Some(tag) = find_next_dsml_tag(inner, cursor) {
        if !inner[cursor..tag.start].trim().is_empty() {
            return None;
        }
        if tag.kind != DsmlTagKind::Parameter || tag.direction == TagDirection::Close {
            return None;
        }
        let attrs = extract_tag_attributes(tag.raw_tag);
        let name = attr_value(&attrs, "name").map(str::trim).filter(|n| !n.is_empty())?;
        if tag.direction == TagDirection::SelfClosing {
            map.insert(name.to_string(), Value::String(String::new()));
            cursor = tag.end;
            continue;
        }
        let close_param = find_matching_close_tag(inner, tag.end, DsmlTagKind::Parameter)?;
        let raw_value = &inner[tag.end..close_param.start];
        let is_non_string = attr_value(&attrs, "string")
            .is_some_and(|val| val.trim().eq_ignore_ascii_case("false"));
        let parsed_value = if is_non_string {
            serde_json::from_str::<Value>(raw_value.trim())
                .unwrap_or_else(|_| Value::String(raw_value.to_string()))
        } else {
            Value::String(raw_value.to_string())
        };
        map.insert(name.to_string(), parsed_value);
        cursor = close_param.end;
    }

    if !inner[cursor..].trim().is_empty() {
        return None;
    }
    Some(Value::Object(map))
}

fn find_next_dsml_tag(src: &str, from: usize) -> Option<TagSpan<'_>> {
    let mut search_from = from;
    while search_from < src.len() {
        let rel_lt = src[search_from..].find('<')?;
        let tag_start = search_from + rel_lt;
        let after_lt = &src[tag_start + 1..];
        if !starts_like_dsml_after_lt(after_lt) {
            search_from = tag_start + 1;
            continue;
        }
        let tag_end = find_tag_closing_angle(src, tag_start + 1)?;
        let raw_tag = &src[tag_start..tag_end];
        if let Some((direction, kind)) = parse_dsml_tag_header(raw_tag) {
            return Some(TagSpan {
                start: tag_start,
                end: tag_end,
                direction,
                kind,
                raw_tag,
            });
        }
        search_from = tag_start + 1;
    }
    None
}

fn starts_like_dsml_after_lt(after_lt: &str) -> bool {
    let mut probe = String::with_capacity(10);
    for ch in after_lt.chars().take(10) {
        probe.push(ch);
        let sig = dsml_signature(&probe);
        if matches!(sig.as_str(), "|dsml|" | "||dsml|" | "/|dsml|" | "/||dsml|") {
            return true;
        }
    }
    false
}

fn find_tag_closing_angle(src: &str, from: usize) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (offset, ch) in src[from..].char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == '>' {
            return Some(from + offset + ch.len_utf8());
        }
    }
    None
}

fn extract_tag_attributes(raw_tag: &str) -> Vec<(String, String)> {
    let Some(inner) = raw_tag.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
        return Vec::new();
    };
    let inner = inner.strip_suffix('/').unwrap_or(inner).trim();
    let sig = dsml_signature(inner);
    let prefix_len = if sig.starts_with("||dsml||") {
        // 原串与 sig 在 `||dsml||` 部分字符数相同，按字符数跳过最安全。
        8
    } else if sig.starts_with("|dsml|") {
        6
    } else {
        return Vec::new();
    };
    let after_marker: String = inner.chars().skip(prefix_len).collect();
    let after_name = after_marker
        .trim_start()
        .split_once(|ch: char| ch.is_whitespace())
        .map_or("", |(_, rest)| rest);

    let mut attrs = Vec::new();
    let mut rest = after_name.trim_start();
    while !rest.is_empty() {
        let Some((key, after_eq)) = rest.split_once('=') else {
            break;
        };
        let key = key.trim().to_ascii_lowercase();
        let after_eq = after_eq.trim_start();
        let Some(quote_char) = after_eq.chars().next().filter(|&c| c == '"' || c == '\'') else {
            break;
        };
        let value_start = quote_char.len_utf8();
        let Some(end_rel) = after_eq[value_start..].find(quote_char) else {
            break;
        };
        let value = &after_eq[value_start..value_start + end_rel];
        attrs.push((key, value.to_string()));
        rest = after_eq[value_start + end_rel + quote_char.len_utf8()..].trim_start();
    }
    attrs
}

fn attr_value<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// 尾部「已识别 DSML 协议前缀」的半截形态：只认已知标签的合法前缀，
/// 普通正文以单个 `<` 结尾 / markdown 代码块 / `<tag>` 一律不判命中。
fn dsml_partial_tail_len(text: &str) -> Option<usize> {
    let trimmed = text.trim_end_matches(['\r', '\n', ' ', '\t']);
    let known_tags = [
        "<||dsml|| function_calls>",
        "</||dsml|| function_calls>",
        "<|dsml|function_calls>",
        "</|dsml|function_calls>",
        "<|dsml| function_calls>",
        "</|dsml| function_calls>",
        "<||dsml|| calls>",
        "</||dsml|| calls>",
        "<|dsml|calls>",
        "</|dsml|calls>",
        "<||dsml|| invoke",
        "</||dsml|| invoke>",
        "<|dsml|invoke",
        "</|dsml|invoke>",
        "<||dsml|| parameter",
        "</||dsml|| parameter>",
        "<|dsml|parameter",
        "</|dsml|parameter>",
        "<||dsml||",
        "<|dsml|",
        "|dsml||",
        "|dsml|",
        "||ds",
        "<|",
    ];
    // 只检查尾部有限窗口内、合法 UTF-8 字符边界上的候选，
    // 绝不按裸 byte offset 切片；单个 `<` 属普通正文，不判命中。
    let max_tag_len = known_tags.iter().map(|tag| tag.len()).max().unwrap_or(0) * 3 + 4;
    for (start, _) in trimmed.char_indices().rev() {
        if trimmed.len() - start > max_tag_len {
            break;
        }
        let tail = &trimmed[start..];
        if tail.contains('>') || tail.len() <= "<".len() {
            continue;
        }
        // `<|` / `<｜` 这类最短前缀只在行首或换行后判为协议碎片；
        // 行中普通正文（如 `a <| 半角竖线`）逐字保真。
        if start > 0 && !trimmed[..start].ends_with('\n') && !tail.starts_with("<｜") {
            continue;
        }
        let signature = dsml_signature(tail);
        if known_tags.iter().any(|tag| tag.starts_with(&signature)) {
            return Some(text.len() - start);
        }
    }
    None
}

/// 协议行判定：归一化后必须含 `|dsml|`（覆盖大小写 / 半角 / 全角 / 混合变体），
/// 普通 `<tag>`、markdown 代码块、含 `<｜不是 DSML` 之类正文不命中。
fn is_dsml_protocol_line(line: &str) -> bool {
    dsml_signature(line).contains("|dsml|")
}

/// 协议**碎片**行判定（RC3 / C5 + 历史脏行只读清理）：
/// 1) 跨 chunk 或截断折叠后可能残留不带 `|dsml|` 标记的纯参数/标签残片；
/// 2) 本次事故在无状态折叠时写进旧库的历史脏行（含 `［工具调用］` + 碎裂协议属性/闭标签）。
///
/// **只在协议块内 / 非 fenced 代码块内生效**。
#[expect(clippy::items_after_statements, reason = "局部常量/辅助项紧邻使用点定义以保持上下文集中")]
fn is_dsml_fragment_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    const FRAGMENT_PREFIXES: [&str; 4] = [
        "parameter name=",
        "invoke name=",
        "antml:parameter",
        "antml:invoke",
    ];
    if FRAGMENT_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || (lower.starts_with("</") && lower.contains("dsml"))
    {
        return true;
    }

    if line.contains(DSML_PLACEHOLDER) {
        const CORRUPTED_PLACEHOLDER_MARKERS: [&str; 9] = [
            "invoke name=",
            "parameter name=",
            "string=\"true\">",
            "string=\"false\">",
            "［工具调用］ invoke>",
            "［工具调用］ parameter>",
            "［工具调用］ function_calls>",
            "［工具调用］ calls>",
            "［工具调用］ name=",
        ];
        if CORRUPTED_PLACEHOLDER_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
        {
            return true;
        }
    }

    false
}

/// 协议状态机（L3-B）：区分「正文」/「fenced 代码块」/「DSML 协议块」三种上下文。
#[derive(Default)]
struct DsmlScanState {
    in_fence: bool,
    in_protocol_block: bool,
}

impl DsmlScanState {
    /// 处理一行，返回 `true` 表示该行是协议内容、应当丢弃。
    fn observe(&mut self, line: &str) -> bool {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            self.in_fence = !self.in_fence;
            return false;
        }
        if self.in_fence {
            return false;
        }
        if is_dsml_protocol_line(line) {
            let lower = dsml_signature(trimmed);
            let is_closing = lower.starts_with("</") || lower.contains("</");
            if is_closing {
                self.in_protocol_block = false;
            } else if lower.contains("calls") || lower.contains("invoke") {
                self.in_protocol_block = true;
            }
            return true;
        }
        if self.in_protocol_block && is_dsml_fragment_line(line) {
            return true;
        }
        if self.in_protocol_block && !trimmed.is_empty() {
            self.in_protocol_block = false;
        }
        false
    }
}

/// 占位符最多出现一次（C5：旧脏行的占位符不得被放大/连排）。
fn collapse_dsml_placeholders(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    let mut previous_was_placeholder = false;
    while let Some(index) = rest.find(DSML_PLACEHOLDER) {
        let (before, after) = rest.split_at(index);
        let after = &after[DSML_PLACEHOLDER.len()..];
        kept.push_str(before);
        if before.chars().any(|ch| !ch.is_whitespace()) {
            previous_was_placeholder = false;
        }
        if !previous_was_placeholder {
            kept.push_str(DSML_PLACEHOLDER);
            previous_was_placeholder = true;
        }
        rest = after;
    }
    kept.push_str(rest);
    kept
}

/// 持久化侧清洗（RC3 / C5）：**整块丢弃** DSML 协议行、跨行多行协议块与协议碎片行，
/// 且**不补占位符**；对干净正文幂等。
pub fn strip_dsml_protocol_text(text: &str) -> String {
    let body = match dsml_partial_tail_len(text) {
        Some(len) => &text[..text.len() - len],
        None => text,
    };
    let filtered = extract_dsml_text_and_tool_calls(body).trailing_text;
    let mut scan = DsmlScanState::default();
    let mut cleaned = String::with_capacity(filtered.len());
    for line in filtered.split_inclusive('\n') {
        if scan.observe(line) {
            continue;
        }
        if !scan.in_fence && is_dsml_fragment_line(line) {
            continue;
        }
        cleaned.push_str(line);
    }
    if let Some(len) = dsml_partial_tail_len(&cleaned) {
        cleaned.truncate(cleaned.len() - len);
    }
    collapse_dsml_placeholders(&cleaned)
}

/// 展示侧清洗（C4/C5 展示腿）：沿用既有折叠（保留一个占位符），额外丢弃**孤立**协议残片行
/// （fenced 内不丢），并把连排占位符收敛为一个。
///
/// 持久化正文**不得**经本函数（那会把占位符写回落库）；调用方必须传**整段正文**，
/// 不得逐 delta 传（逐 delta 时 delta 起点会被误当行首，L3-B）。
pub fn display_dsml_protocol_text(text: &str) -> String {
    let folded = sanitize_dsml_protocol_text(text);
    let mut scan = DsmlScanState::default();
    let mut kept = String::with_capacity(folded.len());
    for line in folded.split_inclusive('\n') {
        let _ = scan.observe(line);
        if !scan.in_fence && is_dsml_fragment_line(line) {
            continue;
        }
        kept.push_str(line);
    }
    collapse_dsml_placeholders(&kept)
}

/// 单次整段文本 DSML 折叠（供历史回放与既有契约测试复用）。
pub fn sanitize_dsml_protocol_text(text: &str) -> String {
    let body = match dsml_partial_tail_len(text) {
        Some(len) => &text[..text.len() - len],
        None => text,
    };
    let extracted = extract_dsml_text_and_tool_calls(body);
    let mut removed_protocol = extracted.saw_dsml_block;

    let mut scan = DsmlScanState::default();
    let mut cleaned = String::with_capacity(extracted.trailing_text.len());
    for line in extracted.trailing_text.split_inclusive('\n') {
        if scan.observe(line) {
            removed_protocol = true;
            continue;
        }
        cleaned.push_str(line);
    }
    if removed_protocol && !cleaned.contains(DSML_PLACEHOLDER) {
        cleaned.push_str(DSML_PLACEHOLDER);
    }
    if let Some(len) = dsml_partial_tail_len(&cleaned) {
        cleaned.truncate(cleaned.len() - len);
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const INCIDENT_DSML: &str = concat!(
        "<｜DSML｜function_calls>\n",
        "<｜DSML｜invoke name=\"Run\">\n",
        "<｜DSML｜parameter name=\"command\" string=\"true\">gh pr checks 175 2>&1 | sed 's#https://[^ ]*##g'</｜DSML｜parameter>\n",
        "<｜DSML｜parameter name=\"description\" string=\"true\">查看 PR 检查</｜DSML｜parameter>\n",
        "<｜DSML｜parameter name=\"timeoutMs\" string=\"false\">120000</｜DSML｜parameter>\n",
        "</｜DSML｜invoke>\n",
        "</｜DSML｜function_calls>\n"
    );

    #[test]
    fn stream_filter_recovers_incident_dsml_across_single_char_chunks() {
        let mut filter = DsmlStreamFilter::new();
        let mut visible = String::new();
        for ch in INCIDENT_DSML.chars() {
            let mut buf = [0u8; 4];
            let piece = ch.encode_utf8(&mut buf);
            visible.push_str(&filter.push(piece));
        }
        let finish = filter.finish();
        visible.push_str(&finish.trailing_text);

        assert!(visible.is_empty(), "纯 DSML 流不得泄漏任何可见字符: {visible:?}");
        assert!(finish.saw_dsml_block);
        assert!(!finish.had_malformed_block);
        assert_eq!(finish.tool_calls.len(), 1);
        assert_eq!(finish.tool_calls[0].name, "Run");
        assert_eq!(
            finish.tool_calls[0].arguments,
            json!({
                "command": "gh pr checks 175 2>&1 | sed 's#https://[^ ]*##g'",
                "description": "查看 PR 检查",
                "timeoutMs": 120000
            })
        );
    }

    #[test]
    fn stream_filter_recovers_incident_dsml_across_worst_case_tag_splits() {
        let chunks = [
            "<",
            "｜DSML｜function_calls>\n<",
            "｜DSML｜invoke name=\"Run\">\n<",
            "｜DSML｜parameter",
            " name=\"command\" string=\"true\">",
            "gh pr checks 175 2>&1 | sed 's#https://[^ ]*##g'<",
            "/｜DSML｜parameter>\n<｜DSML｜parameter name=\"description\" string=\"true\">查看 PR 检查</｜DSML｜parameter>\n",
            "<｜DSML｜parameter name=\"timeoutMs\" string=\"false\">120000</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜function_calls>",
        ];
        let mut filter = DsmlStreamFilter::new();
        let mut visible = String::new();
        for chunk in chunks {
            visible.push_str(&filter.push(chunk));
        }
        let finish = filter.finish();
        visible.push_str(&finish.trailing_text);

        assert!(visible.is_empty(), "按最坏切点分片也不得泄漏文本: {visible:?}");
        assert!(!finish.had_malformed_block);
        assert_eq!(finish.tool_calls.len(), 1);
        assert_eq!(finish.tool_calls[0].name, "Run");
        assert_eq!(
            finish.tool_calls[0].arguments["command"],
            json!("gh pr checks 175 2>&1 | sed 's#https://[^ ]*##g'")
        );
    }

    #[test]
    fn stream_filter_handles_multiline_parameter_with_angle_brackets_and_parallel_invokes() {
        let payload = concat!(
            "先说明一下。\n",
            "<｜DSML｜function_calls>\n",
            "<｜DSML｜invoke name=\"Write\">\n",
            "<｜DSML｜parameter name=\"path\" string=\"true\">a.txt</｜DSML｜parameter>\n",
            "<｜DSML｜parameter name=\"content\" string=\"true\">line1 <tag>\nline2 > line3\n\"quoted\"</｜DSML｜parameter>\n",
            "</｜DSML｜invoke>\n",
            "<｜DSML｜invoke name=\"Read\">\n",
            "<｜DSML｜parameter name=\"path\" string=\"true\">b.txt</｜DSML｜parameter>\n",
            "</｜DSML｜invoke>\n",
            "</｜DSML｜function_calls>\n",
            "继续执行。"
        );
        let mut filter = DsmlStreamFilter::new();
        let mut visible = String::new();
        let chars: Vec<char> = payload.chars().collect();
        for group in chars.chunks(3) {
            let piece: String = group.iter().collect();
            visible.push_str(&filter.push(&piece));
        }
        let finish = filter.finish();
        visible.push_str(&finish.trailing_text);

        assert_eq!(visible, "先说明一下。\n继续执行。");
        assert!(!finish.had_malformed_block);
        assert_eq!(finish.tool_calls.len(), 2);
        assert_eq!(finish.tool_calls[0].name, "Write");
        assert_eq!(
            finish.tool_calls[0].arguments["content"],
            json!("line1 <tag>\nline2 > line3\n\"quoted\"")
        );
        assert_eq!(finish.tool_calls[1].name, "Read");
        assert_eq!(finish.tool_calls[1].arguments["path"], json!("b.txt"));
    }

    #[test]
    fn stream_filter_recovers_when_outer_closing_tag_cut_by_stop_token() {
        let truncated_outer = concat!(
            "<｜DSML｜function_calls>\n",
            "<｜DSML｜invoke name=\"Run\">\n",
            "<｜DSML｜parameter name=\"command\" string=\"true\">pwd</｜DSML｜parameter>\n",
            "</｜DSML｜invoke>\n"
        );
        let finish = extract_dsml_text_and_tool_calls(truncated_outer);
        assert!(finish.trailing_text.is_empty());
        assert!(finish.saw_dsml_block);
        assert!(!finish.had_malformed_block);
        assert_eq!(finish.tool_calls.len(), 1);
        assert_eq!(finish.tool_calls[0].name, "Run");
        assert_eq!(finish.tool_calls[0].arguments["command"], json!("pwd"));
    }

    #[test]
    fn stream_filter_marks_malformed_unclosed_invoke_without_leaking_fragments() {
        let broken = concat!(
            "<｜DSML｜function_calls>\n",
            "<｜DSML｜invoke name=\"Run\">\n",
            "<｜DSML｜parameter name=\"command\" string=\"true\">rm -rf /tmp/x"
        );
        let finish = extract_dsml_text_and_tool_calls(broken);
        assert!(finish.trailing_text.is_empty());
        assert!(finish.saw_dsml_block);
        assert!(finish.had_malformed_block);
        assert!(finish.tool_calls.is_empty());
    }

    #[test]
    fn stream_filter_preserves_fenced_code_and_plain_angle_brackets_verbatim() {
        let prose = concat!(
            "```xml\n",
            "<｜DSML｜function_calls>\n",
            "<｜DSML｜invoke name=\"Run\">\n",
            "<｜DSML｜parameter name=\"command\">echo 1</｜DSML｜parameter>\n",
            "</｜DSML｜invoke>\n",
            "</｜DSML｜function_calls>\n",
            "```\n",
            "比较 a < b 与 <tag attr=\"1\"> 以及结尾 <"
        );
        let mut filter = DsmlStreamFilter::new();
        let mut visible = String::new();
        let chars: Vec<char> = prose.chars().collect();
        for group in chars.chunks(4) {
            let piece: String = group.iter().collect();
            visible.push_str(&filter.push(&piece));
        }
        let finish = filter.finish();
        visible.push_str(&finish.trailing_text);

        assert_eq!(visible, prose);
        assert!(!finish.saw_dsml_block);
        assert!(!finish.had_malformed_block);
        assert!(finish.tool_calls.is_empty());
    }

    #[test]
    fn legacy_corrupted_placeholder_lines_from_incident_are_cleaned() {
        let dirty = concat!(
            "［工具调用］ invoke name=\"Run\">\n",
            "<［工具调用］ string=\"true\">gh pr checks 175 2>&1 | sed 's#https://[^ ]*##g<［工具调用］［工具调用］ string=\"true\">查看 PR 检查［工具调用］ name=\"timeoutMs\" string=\"false\">120000［工具调用］ invoke>\n",
            "［工具调用］"
        );
        let displayed = display_dsml_protocol_text(dirty);
        let stripped = strip_dsml_protocol_text(dirty);
        for cleaned in [&displayed, &stripped] {
            assert!(!cleaned.contains("invoke name="), "cleaned={cleaned:?}");
            assert!(!cleaned.contains("string=\"true\">"), "cleaned={cleaned:?}");
            assert!(!cleaned.contains("timeoutMs"), "cleaned={cleaned:?}");
            assert!(
                cleaned.matches("［工具调用］").count() <= 1,
                "占位符不得连排或放大: {cleaned:?}"
            );
        }
    }
}
