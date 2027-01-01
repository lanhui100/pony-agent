//! `pony update` 终端进度展示（TTY 动态单行下载进度条 + 阶段提示；非 TTY 阶段里程碑；`--json` 静默）。

use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

use pony_agent_core::agent::updater::UpdateProgressEvent;

const BAR_WIDTH: usize = 20;
const TTY_REFRESH_INTERVAL: Duration = Duration::from_millis(60);

/// 进度输出模式（避免布尔参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgressMode {
    /// 完全静默（`--json` 模式）。
    Silent,
    /// 非交互终端 / 管道：每阶段一行，无 `\r`。
    Plain,
    /// 交互终端：下载阶段 `\r` 原地刷新进度条。
    Tty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Inline,
    Newline,
}

/// 将字节数格式化为人类可读的二进制单位（`B` / `KiB` / `MiB` / `GiB`）。
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;

    if bytes >= GIB {
        format!("{}.{} GiB", bytes / GIB, (bytes % GIB) * 10 / GIB)
    } else if bytes >= MIB {
        format!("{}.{} MiB", bytes / MIB, (bytes % MIB) * 10 / MIB)
    } else if bytes >= KIB {
        format!("{}.{} KiB", bytes / KIB, (bytes % KIB) * 10 / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 计算下载百分比（0..=100）并构造等宽 Unicode 进度条。
pub(crate) fn render_progress_bar(downloaded: u64, total: u64, width: usize) -> (u8, String) {
    if total == 0 {
        return (0, "░".repeat(width));
    }
    let clamped = downloaded.min(total);
    let pct_u64 = clamped.saturating_mul(100) / total;
    let pct = u8::try_from(pct_u64).unwrap_or(100);
    let width_u64 = u64::try_from(width).unwrap_or(u64::MAX);
    let filled_u64 = clamped.saturating_mul(width_u64) / total;
    let filled = usize::try_from(filled_u64).unwrap_or(width).min(width);
    let empty = width.saturating_sub(filled);
    let mut bar = String::with_capacity(width * 3);
    for _ in 0..filled {
        bar.push('█');
    }
    for _ in 0..empty {
        bar.push('░');
    }
    (pct, bar)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderedPhase {
    None,
    Checking,
    Downloading,
    Verifying,
    Installing,
    VerifyingInstalled,
}

/// 终端自更新进度渲染器。
pub(crate) struct TerminalUpdateProgress<W: Write> {
    writer: W,
    mode: ProgressMode,
    phase: RenderedPhase,
    download_started_at: Option<Instant>,
    last_draw_at: Option<Instant>,
    active_inline_cols: usize,
}

impl TerminalUpdateProgress<io::Stderr> {
    pub(crate) fn for_stderr(mode: ProgressMode) -> Self {
        Self::new(io::stderr(), mode)
    }

    pub(crate) fn detect_stderr_mode(json_output: ProgressMode) -> ProgressMode {
        if json_output == ProgressMode::Silent {
            return ProgressMode::Silent;
        }
        if io::stderr().is_terminal() {
            ProgressMode::Tty
        } else {
            ProgressMode::Plain
        }
    }
}

impl<W: Write> TerminalUpdateProgress<W> {
    pub(crate) fn new(writer: W, mode: ProgressMode) -> Self {
        Self {
            writer,
            mode,
            phase: RenderedPhase::None,
            download_started_at: None,
            last_draw_at: None,
            active_inline_cols: 0,
        }
    }

    pub(crate) fn on_event(&mut self, event: &UpdateProgressEvent) {
        match self.mode {
            ProgressMode::Silent => {}
            ProgressMode::Tty => self.render_tty(event),
            ProgressMode::Plain => self.render_plain(event),
        }
    }

    /// 更新结束（无论成功或失败）时收尾未换行的 TTY 进度条，避免与最终输出粘连。
    pub(crate) fn finish(&mut self) {
        if self.mode != ProgressMode::Tty || self.active_inline_cols == 0 {
            return;
        }
        let _ = writeln!(self.writer);
        let _ = self.writer.flush();
        self.active_inline_cols = 0;
    }

    fn render_tty(&mut self, event: &UpdateProgressEvent) {
        let now = Instant::now();
        match event {
            UpdateProgressEvent::Checking => {
                self.finish();
                self.phase = RenderedPhase::Checking;
                let _ = writeln!(self.writer, "检查更新...");
                let _ = self.writer.flush();
            }
            UpdateProgressEvent::Downloading {
                version,
                downloaded,
                total,
            } => {
                let first_chunk = self.phase != RenderedPhase::Downloading;
                if first_chunk {
                    self.phase = RenderedPhase::Downloading;
                    self.download_started_at = Some(now);
                }
                let completed = *total > 0 && *downloaded >= *total;
                if !first_chunk && !completed {
                    if let Some(last) = self.last_draw_at {
                        if now.duration_since(last) < TTY_REFRESH_INTERVAL {
                            return;
                        }
                    }
                }
                let (pct, bar) = render_progress_bar(*downloaded, *total, BAR_WIDTH);
                let speed_suffix = self
                    .download_started_at
                    .and_then(|start| format_speed(*downloaded, now.duration_since(start)))
                    .map_or_else(String::new, |rate| format!("  ({rate})"));
                let line = format!(
                    "下载 v{version} [{bar}] {pct:>3}%  {} / {}{speed_suffix}",
                    format_bytes(*downloaded),
                    format_bytes(*total),
                );
                self.last_draw_at = Some(now);
                let ending = if completed {
                    LineEnding::Newline
                } else {
                    LineEnding::Inline
                };
                self.write_inline_bar(&line, ending);
            }
            UpdateProgressEvent::Verifying { version } => {
                self.finish();
                self.phase = RenderedPhase::Verifying;
                let _ = writeln!(self.writer, "校验 v{version} SHA256...");
                let _ = self.writer.flush();
            }
            UpdateProgressEvent::Installing { version } => {
                self.finish();
                self.phase = RenderedPhase::Installing;
                let _ = writeln!(self.writer, "安装 v{version}...");
                let _ = self.writer.flush();
            }
            UpdateProgressEvent::VerifyingInstalled { version } => {
                self.finish();
                self.phase = RenderedPhase::VerifyingInstalled;
                let _ = writeln!(self.writer, "回验 v{version}...");
                let _ = self.writer.flush();
            }
            UpdateProgressEvent::Finished => {
                self.finish();
            }
        }
    }

    fn write_inline_bar(&mut self, line: &str, ending: LineEnding) {
        let cols = approx_display_cols(line);
        let pad = self.active_inline_cols.saturating_sub(cols);
        if pad > 0 {
            let spaces = " ".repeat(pad);
            let _ = write!(self.writer, "\r{line}{spaces}");
        } else {
            let _ = write!(self.writer, "\r{line}");
        }
        match ending {
            LineEnding::Newline => {
                let _ = writeln!(self.writer);
                self.active_inline_cols = 0;
            }
            LineEnding::Inline => {
                self.active_inline_cols = cols;
            }
        }
        let _ = self.writer.flush();
    }

    fn render_plain(&mut self, event: &UpdateProgressEvent) {
        match event {
            UpdateProgressEvent::Checking if self.phase != RenderedPhase::Checking => {
                self.phase = RenderedPhase::Checking;
                let _ = writeln!(self.writer, "正在检查更新...");
            }
            UpdateProgressEvent::Downloading { version, total, .. }
                if self.phase != RenderedPhase::Downloading =>
            {
                self.phase = RenderedPhase::Downloading;
                let _ = writeln!(
                    self.writer,
                    "正在下载 v{version} ({})...",
                    format_bytes(*total)
                );
            }
            UpdateProgressEvent::Verifying { version }
                if self.phase != RenderedPhase::Verifying =>
            {
                self.phase = RenderedPhase::Verifying;
                let _ = writeln!(self.writer, "正在校验 v{version} SHA256...");
            }
            UpdateProgressEvent::Installing { version }
                if self.phase != RenderedPhase::Installing =>
            {
                self.phase = RenderedPhase::Installing;
                let _ = writeln!(self.writer, "正在安装 v{version}...");
            }
            UpdateProgressEvent::VerifyingInstalled { version }
                if self.phase != RenderedPhase::VerifyingInstalled =>
            {
                self.phase = RenderedPhase::VerifyingInstalled;
                let _ = writeln!(self.writer, "正在回验 v{version}...");
            }
            _ => {}
        }
    }
}

fn format_speed(downloaded: u64, elapsed: Duration) -> Option<String> {
    let millis = u64::try_from(elapsed.as_millis()).ok()?;
    if millis < 100 || downloaded == 0 {
        return None;
    }
    let bytes_per_sec = downloaded.saturating_mul(1000) / millis;
    Some(format!("{}/s", format_bytes(bytes_per_sec)))
}

fn approx_display_cols(text: &str) -> usize {
    text.chars()
        .map(|ch| if ch.is_ascii() || ch == '█' || ch == '░' { 1 } else { 2 })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_covers_all_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(10 * 1024 * 1024 + 512 * 1024), "10.5 MiB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.0 GiB");
    }

    #[test]
    fn render_progress_bar_handles_bounds_and_zero_total() {
        assert_eq!(render_progress_bar(0, 0, 10), (0, "░░░░░░░░░░".to_string()));
        assert_eq!(
            render_progress_bar(50, 100, 10),
            (50, "█████░░░░░".to_string())
        );
        assert_eq!(
            render_progress_bar(150, 100, 10),
            (100, "██████████".to_string())
        );
    }

    #[test]
    fn silent_mode_writes_zero_bytes() {
        let mut buf = Vec::new();
        let mut prog = TerminalUpdateProgress::new(&mut buf, ProgressMode::Silent);
        prog.on_event(&UpdateProgressEvent::Checking);
        prog.on_event(&UpdateProgressEvent::Downloading {
            version: "0.1.188".to_string(),
            downloaded: 500,
            total: 1000,
        });
        prog.finish();
        assert!(buf.is_empty());
    }

    #[test]
    fn tty_mode_draws_progress_bar_and_ends_with_newline() {
        let mut buf = Vec::new();
        let mut prog = TerminalUpdateProgress::new(&mut buf, ProgressMode::Tty);
        prog.on_event(&UpdateProgressEvent::Checking);
        prog.on_event(&UpdateProgressEvent::Downloading {
            version: "0.1.188".to_string(),
            downloaded: 0,
            total: 2048,
        });
        prog.on_event(&UpdateProgressEvent::Downloading {
            version: "0.1.188".to_string(),
            downloaded: 2048,
            total: 2048,
        });
        prog.on_event(&UpdateProgressEvent::Verifying {
            version: "0.1.188".to_string(),
        });
        prog.finish();

        let rendered = String::from_utf8(buf).expect("valid utf8");
        assert!(rendered.contains("检查更新...\n"));
        assert!(rendered.contains("\r下载 v0.1.188"));
        assert!(rendered.contains("100%"));
        assert!(rendered.contains("2.0 KiB / 2.0 KiB"));
        assert!(rendered.contains("校验 v0.1.188 SHA256...\n"));
        assert!(rendered.ends_with('\n'));
    }

    #[test]
    fn tty_mode_finish_terminates_aborted_download_line() {
        let mut buf = Vec::new();
        let mut prog = TerminalUpdateProgress::new(&mut buf, ProgressMode::Tty);
        prog.on_event(&UpdateProgressEvent::Downloading {
            version: "0.1.188".to_string(),
            downloaded: 512,
            total: 2048,
        });
        prog.finish();

        let rendered = String::from_utf8(buf).expect("valid utf8");
        assert!(rendered.starts_with("\r下载 v0.1.188"));
        assert!(rendered.ends_with('\n'));
    }

    #[test]
    fn plain_mode_prints_each_phase_once_without_carriage_returns() {
        let mut buf = Vec::new();
        let mut prog = TerminalUpdateProgress::new(&mut buf, ProgressMode::Plain);
        prog.on_event(&UpdateProgressEvent::Checking);
        prog.on_event(&UpdateProgressEvent::Downloading {
            version: "0.1.188".to_string(),
            downloaded: 100,
            total: 2048,
        });
        prog.on_event(&UpdateProgressEvent::Downloading {
            version: "0.1.188".to_string(),
            downloaded: 2048,
            total: 2048,
        });
        prog.on_event(&UpdateProgressEvent::Verifying {
            version: "0.1.188".to_string(),
        });
        prog.on_event(&UpdateProgressEvent::Installing {
            version: "0.1.188".to_string(),
        });
        prog.on_event(&UpdateProgressEvent::VerifyingInstalled {
            version: "0.1.188".to_string(),
        });
        prog.finish();

        let rendered = String::from_utf8(buf).expect("valid utf8");
        assert!(!rendered.contains('\r'));
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], "正在检查更新...");
        assert_eq!(lines[1], "正在下载 v0.1.188 (2.0 KiB)...");
        assert_eq!(lines[4], "正在回验 v0.1.188...");
    }
}
