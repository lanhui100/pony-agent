//! 轻量级大文件符号大纲提取器（零额外 I/O，随 `read_file_lines` 单次流式扫描收集）。
//!
//! 仅在首次从第 1 行读取且文件被截断（`start_line == 1 && total_lines > end_line`）时，
//! 为支持的源码文件追加紧凑的 `L<line>: <signature>` 索引，帮助模型直接按行段跳转，
//! 避免反复 `Search` + 小窗口 `Read` 造成的上下文与 Token 膨胀。

use std::path::Path;

const MAX_OUTLINE_ENTRIES: usize = 60;
const MAX_LINE_CHARS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutlineLang {
    Rust,
    Python,
    JsTs,
    Go,
    CStyle,
}

#[derive(Debug, Default)]
pub(super) struct FileOutlineCollector {
    lang: Option<OutlineLang>,
    entries: Vec<(usize, String)>,
    total_found: usize,
    stopped_at_cfg_test: bool,
}

impl FileOutlineCollector {
    pub(super) fn for_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());
        let lang = match ext.as_deref() {
            Some("rs") => Some(OutlineLang::Rust),
            Some("py") => Some(OutlineLang::Python),
            Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs") => Some(OutlineLang::JsTs),
            Some("go") => Some(OutlineLang::Go),
            Some("java" | "kt" | "cs" | "swift" | "c" | "cc" | "cpp" | "h" | "hpp") => {
                Some(OutlineLang::CStyle)
            }
            _ => None,
        };
        Self {
            lang,
            entries: Vec::new(),
            total_found: 0,
            stopped_at_cfg_test: false,
        }
    }

    pub(super) fn observe_line(&mut self, line_number: usize, raw_line: &str) {
        let Some(lang) = self.lang else {
            return;
        };
        if self.stopped_at_cfg_test {
            return;
        }
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            return;
        }
        let indent = line.len().saturating_sub(trimmed.len());

        if lang == OutlineLang::Rust && trimmed == "#[cfg(test)]" && indent == 0 {
            self.push(line_number, trimmed);
            self.stopped_at_cfg_test = true;
            return;
        }

        if is_symbol_declaration(lang, trimmed, indent) {
            self.push(line_number, trimmed);
        }
    }

    fn push(&mut self, line_number: usize, trimmed: &str) {
        self.total_found += 1;
        if self.entries.len() < MAX_OUTLINE_ENTRIES {
            let cleaned = trimmed.trim_end_matches(['{', ';']).trim_end();
            self.entries
                .push((line_number, truncate_chars(cleaned, MAX_LINE_CHARS)));
        }
    }

    pub(super) fn format_section(&self) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let mut out = String::new();
        out.push_str(&format!(
            "\n\n[文件符号大纲（共 {} 项，可用 Read(startLine, lineCount) 直接按行段跳转）]\n",
            self.total_found
        ));
        for (idx, (line_no, sig)) in self.entries.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(&format!("L{}: {}", line_no, sig));
        }
        let omitted = self.total_found.saturating_sub(self.entries.len());
        if omitted > 0 {
            out.push_str(&format!("\n... (+{} more symbols)", omitted));
        }
        Some(out)
    }
}

fn is_symbol_declaration(lang: OutlineLang, trimmed: &str, indent: usize) -> bool {
    match lang {
        OutlineLang::Rust => {
            if indent > 4 {
                return false;
            }
            const PREFIXES: &[&str] = &[
                "fn ",
                "pub fn ",
                "pub(crate) fn ",
                "pub(super) fn ",
                "async fn ",
                "pub async fn ",
                "pub(crate) async fn ",
                "pub(super) async fn ",
                "struct ",
                "pub struct ",
                "pub(crate) struct ",
                "pub(super) struct ",
                "enum ",
                "pub enum ",
                "pub(crate) enum ",
                "pub(super) enum ",
                "trait ",
                "pub trait ",
                "pub(crate) trait ",
                "impl ",
                "impl<",
                "mod ",
                "pub mod ",
            ];
            PREFIXES.iter().any(|p| trimmed.starts_with(p))
        }
        OutlineLang::Python => {
            indent <= 4
                && (trimmed.starts_with("def ")
                    || trimmed.starts_with("async def ")
                    || trimmed.starts_with("class "))
        }
        OutlineLang::JsTs => {
            if indent > 4 {
                return false;
            }
            const PREFIXES: &[&str] = &[
                "export function ",
                "export async function ",
                "export default function ",
                "export class ",
                "export interface ",
                "export type ",
                "function ",
                "async function ",
                "class ",
                "interface ",
                "type ",
            ];
            PREFIXES.iter().any(|p| trimmed.starts_with(p))
        }
        OutlineLang::Go => {
            indent == 0 && (trimmed.starts_with("func ") || trimmed.starts_with("type "))
        }
        OutlineLang::CStyle => {
            if indent > 4 || trimmed.starts_with("//") || trimmed.starts_with('*') {
                return false;
            }
            trimmed.contains("class ")
                || trimmed.contains("interface ")
                || trimmed.contains("struct ")
                || trimmed.contains("enum ")
                || trimmed.starts_with("fun ")
                || trimmed.starts_with("func ")
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}...", truncated)
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_rust_symbols_and_stops_at_cfg_test() {
        let mut collector = FileOutlineCollector::for_path(Path::new("src/workspace.rs"));
        let sample = [
            "pub struct ToolRouter {",
            "    x: usize,",
            "}",
            "impl ToolRouter {",
            "    pub(super) fn read_file(&self) -> usize {",
            "        fn inner_helper() {}",
            "        0",
            "    }",
            "    pub(super) fn read_file_segment(&self) -> usize {",
            "        1",
            "    }",
            "}",
            "#[cfg(test)]",
            "mod tests {",
            "    fn should_not_appear() {}",
            "}",
        ];
        for (idx, line) in sample.iter().enumerate() {
            collector.observe_line(idx + 1, line);
        }
        let section = collector.format_section().expect("outline should exist");
        assert!(section.contains("L1: pub struct ToolRouter"), "{section}");
        assert!(section.contains("L4: impl ToolRouter"), "{section}");
        assert!(section.contains("L5: pub(super) fn read_file(&self) -> usize"), "{section}");
        assert!(section.contains("L9: pub(super) fn read_file_segment(&self) -> usize"), "{section}");
        assert!(section.contains("L13: #[cfg(test)]"), "{section}");
        assert!(!section.contains("inner_helper"), "{section}");
        assert!(!section.contains("should_not_appear"), "{section}");
    }

    #[test]
    fn skips_non_code_extensions() {
        let mut collector = FileOutlineCollector::for_path(Path::new("README.md"));
        collector.observe_line(1, "fn not_rust() {}");
        assert!(collector.format_section().is_none());
    }
}
