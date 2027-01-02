/// 规范化队友展示名：去除首尾空白；若为英文名（支持空格、连字符、撇号分隔的英文词），
/// 将每个英文词的首字母转为大写以符合英文名字习惯，同时保留词内既有大写与非英文名称。
pub fn format_teammate_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut at_word_start = true;
    for ch in trimmed.chars() {
        if at_word_start && ch.is_ascii_lowercase() {
            out.push(ch.to_ascii_uppercase());
            at_word_start = false;
        } else {
            out.push(ch);
            at_word_start = ch.is_whitespace() || matches!(ch, '-' | '\'' | '\u{2019}');
        }
    }
    out
}
