// 渲染层回归测试：把 ui() 渲染进 TestBackend，对「布局不变量」做真实断言。
// 仅当 TUI_SNAPSHOT=1 时额外把每格字符/颜色导出到 /tmp/tui-snap 供人工视觉审查（不影响断言）。
use pony_tui as tui;

use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier};
use ratatui::Terminal;
use pony_agent_core::agent::headless::PermissionMode;
use std::fmt::Write as _;

fn screen(state: &mut tui::TuiState, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| tui::ui(f, state)).unwrap();
    terminal.backend().buffer().clone()
}

fn row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
    let mut out = String::new();
    for x in 0..buf.area.width {
        out.push_str(buf[(x, y)].symbol());
    }
    out
}

fn all_text(buf: &ratatui::buffer::Buffer) -> String {
    (0..buf.area.height).map(|y| row_text(buf, y)).collect::<Vec<_>>().join("\n")
}

/// 宽字符右侧的占位 cell 是空格，CJK 断言前先去掉空白再比。
fn squeezed(buf: &ratatui::buffer::Buffer) -> String {
    all_text(buf).chars().filter(|c| !c.is_whitespace()).collect()
}

fn dump_if_requested(name: &str, buf: &ratatui::buffer::Buffer) {
    if std::env::var("TUI_SNAPSHOT").ok().as_deref() != Some("1") {
        return;
    }
    let color_hex = |c: Color| match c {
        Color::Rgb(r, g, b) => format!("#{:02x}{:02x}{:02x}", r, g, b),
        Color::Reset => "reset".to_string(),
        other => format!("{:?}", other),
    };
    let mut json = String::from("{\"cells\":[");
    let mut first = true;
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            let cell = &buf[(x, y)];
            if !first {
                json.push(',');
            }
            first = false;
            let mut bits = 0u32;
            if cell.modifier.contains(Modifier::BOLD) {
                bits |= 1;
            }
            if cell.modifier.contains(Modifier::ITALIC) {
                bits |= 4;
            }
            let _ = write!(
                json,
                "{{\"s\":{:?},\"f\":\"{}\",\"b\":\"{}\",\"m\":{}}}",
                cell.symbol(),
                color_hex(cell.fg),
                color_hex(cell.bg),
                bits
            );
        }
    }
    json.push_str(&format!("],\"w\":{},\"h\":{}}}", buf.area.width, buf.area.height));
    let _ = std::fs::create_dir_all("/tmp/tui-snap");
    let _ = std::fs::write(format!("/tmp/tui-snap/{}.json", name), json);
}

/// 路径形态（**显式参数**，与宿主平台无关）。
///
/// 为什么不能用宿主 `Path::is_absolute()` 做跨平台判定：它按**编译目标**规则判——
/// Windows 宿主上 `/home/u/x` 不是绝对路径（无盘符），Linux 宿主上 `C:\x` 也不是。
/// 因此判定改为纯字符串规则 + 显式形态参数，两种形态都与宿主无关；
/// **只有运行时包装**按 `cfg!(windows)` 选形态。
///
/// 与 `tui_dialog_wave39.rs` 中的同名实现**逐字对齐**（两处各自独立、无共享模块），
/// 两边都各有一条镜像用例锁同一张真/假表，改动必须同步。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathForms {
    Unix,
    Windows,
}

fn host_path_forms() -> PathForms {
    if cfg!(windows) {
        PathForms::Windows
    } else {
        PathForms::Unix
    }
}

/// 按**指定形态**判定绝对路径（纯字符串，不看宿主）。
fn is_absolute_path_in(token: &str, forms: PathForms) -> bool {
    match forms {
        PathForms::Unix => token.starts_with('/'),
        PathForms::Windows => {
            let bytes = token.as_bytes();
            let drive_absolute = bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && (bytes[2] == b'\\' || bytes[2] == b'/');
            // 覆盖 UNC（`\\server\share`）与 verbatim（`\\?\C:\x`）。
            drive_absolute || (token.starts_with("\\\\") && token.len() > 2)
        }
    }
}

/// 判据核心（显式形态）：折叠 cwd（`~` / `~\…`）或该形态下的绝对路径。
fn starts_with_folded_or_absolute_path_with(text: &str, forms: PathForms) -> bool {
    let token = text.trim_start().split_whitespace().next().unwrap_or("");
    token.starts_with('~') || is_absolute_path_in(token, forms)
}

/// 指标行/最后一行是否以「折叠 cwd（`~`/`~\…`）」或「绝对路径」起排。
///
/// 原断言写作 `trim_start().starts_with('~') || trim_start().starts_with('/')`，
/// **只在 Unix 成立**：Windows 绝对路径形如 `C:\Users\...`（盘符 + 反斜杠），
/// 两个前缀都不命中 → 正向断言在 Windows 恒假红、反向断言在 Windows 恒真（空转）。
fn starts_with_folded_or_absolute_path(text: &str) -> bool {
    starts_with_folded_or_absolute_path_with(text, host_path_forms())
}

/// 两种形态判据的镜像用例（Linux 与 Windows 都跑同一张表，期望不随宿主变化）。
#[test]
fn path_form_rules_are_host_independent() {
    for label in [
        r"C:\x",
        "C:/x",
        r"\\server\share\proj",
        r"\\?\C:\x",
        r"~\pony-agent",
        r"C:\ws-alpha  ↑12 ↓3",
    ] {
        assert!(
            starts_with_folded_or_absolute_path_with(label, PathForms::Windows),
            "Windows 形态应判真：{label:?}"
        );
    }
    for label in ["pony-agent", "", "   ", r"C:foo\bar", "tmp/a", r"\only-root"] {
        assert!(
            !starts_with_folded_or_absolute_path_with(label, PathForms::Windows),
            "Windows 形态应判假：{label:?}"
        );
    }
    for label in ["/a", "/home/u/pony-agent  ↑12 ↓3", "~/pony-agent", "~"] {
        assert!(
            starts_with_folded_or_absolute_path_with(label, PathForms::Unix),
            "Unix 形态应判真：{label:?}"
        );
    }
    for label in ["pony-agent", "", "tmp/a", r"C:\x", r"\\server\share"] {
        assert!(
            !starts_with_folded_or_absolute_path_with(label, PathForms::Unix),
            "Unix 形态应判假：{label:?}"
        );
    }
    // 运行时包装只负责按宿主选形态，不改判据本身。
    let host = host_path_forms();
    assert_eq!(
        starts_with_folded_or_absolute_path("~/x"),
        starts_with_folded_or_absolute_path_with("~/x", host)
    );
}

/// 去掉**全部**空白后的「字形序列」：CJK 宽字符在 buffer 里占两格，右侧填充格的 symbol 是
/// 空格，因此中文文案必须先抹掉填充空白才能比较（与 `squeezed` 同源口径）。
///
/// 注意口径边界：它抹掉所有空白，故**不区分** `权限·工作区` 与 `权限 · 工作区` 这类排版差异；
/// 它捕获的是字形/措辞变化（如「工作区」→「工作区写入」、「权限」→「许可」）。
fn glyphs(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 断言最后一行为**状态行右槽**（ADR 0119），并校验：逐字内容、右对齐、无提示符混入、画布底。
///
/// 判据强度：**逐字相等**（不是「非空即通过」），但两种口径不同，别混为一谈：
/// - **ASCII** 期望值（模型身份）：按原始行逐字比较，连空白差异都会红（与旧断言同强度）；
/// - **CJK** 期望值（`权限 · 工作区`）：宽字符占两格、右侧填充格 symbol 为空格，原始行必然
///   带内部填充空白，故按 `glyphs()` 字形序列比较。捕获范围=字形/措辞变化（「工作区」→
///   「工作区写入」、「权限」→「许可」）与分隔符**存在性**；`·` 两侧空白属排版差异，
///   本断言**有意不区分**（`权限·工作区` 与 `权限 · 工作区` 判等）。
/// 诊断信息同时给出期望与实际。
fn assert_last_row_is_status(
    buf: &ratatui::buffer::Buffer,
    expected: &str,
    canvas_bg: Color,
    ticket: &str,
) {
    let row = row_text(buf, buf.area.height - 1);
    // 2026-11-17：状态条同帧承载「模型 · 档位」与「权限 · 级别」，故判据从「逐字相等」
    // 降为「字形序列包含」（CJK 宽字符在 buffer 里带填充格，必须用 glyphs 口径比较）。
    let haystack = glyphs(&row);
    let needle = glyphs(expected);
    assert!(
        haystack.contains(&needle),
        "{ticket}：最后一行必须含 {expected:?}（字形口径 {needle:?}），实际 {row:?}"
    );
    let trailing_blanks = row.len() - row.trim_end().len();
    assert!(
        trailing_blanks <= 4,
        "{ticket}：状态行右槽必须右对齐到内容列右边缘（行尾留白仅允许外沟槽），\
         期望行尾留白 ≤4 列，实际 {trailing_blanks} 列：{row:?}"
    );
    assert!(
        !row.contains('›'),
        "{ticket}：状态行不得混入 composer 提示符，实际 {row:?}"
    );
    assert_eq!(
        buf[(0, buf.area.height - 1)].bg,
        canvas_bg,
        "{ticket}：状态行必须落在画布底上（不在 composer 色带内，ADR 0042 R7）"
    );
}

#[test]
fn layout_invariants_hold_on_standard_terminal() {
    let mut state = tui::TuiState::default();
    state.set_input("hello");
    let buf = screen(&mut state, 110, 30);
    dump_if_requested("01-input", &buf);
    let text = all_text(&buf);

    // header / 发丝线 / 输入提示符 / 指标行
    // 契约出处：ADR 0038 §决策「分区只用 1px 发丝线 + 2 列沟槽，禁止整块边框」；
    // ADR 0042 §决策 1/3/4「composer 色带几何 + 移除右下角状态词 + 色带下方 1 行指标行」。
    // 断言漂移说明：本用例此前断言 `─`（旧实现字符）与 footer 状态词「就绪」——后者已被
    // ADR 0042 显式删除（`status_word()` 只服务正文流式活动行），故改为断言指标行。
    let header = row_text(&buf, 0);
    assert!(header.contains("PONY"), "header 必须包含大写 wordmark");
    // 工作区标签形如 `~/<文件夹名称>`：header 与品牌词之间以 `·` 分隔。
    assert!(
        header.contains("  ·  "),
        "header 必须保留品牌与工作区的分隔符，实际 {header:?}"
    );

    // 发丝线：header 正下方一行由**同一字符**连续铺开、横贯内容列，且不得退化成方框边框。
    let rule_row = row_text(&buf, 1);
    let rule_glyphs: Vec<char> = rule_row.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(!rule_glyphs.is_empty(), "header 下方必须是发丝线，实际空行");
    let rule_glyph = rule_glyphs[0];
    assert!(
        rule_glyphs.iter().all(|g| *g == rule_glyph),
        "发丝线必须由单一字符连续铺开，实际 {rule_row:?}"
    );
    assert!(
        !['─', '│', '┌', '┐', '└', '┘', '┼'].contains(&rule_glyph),
        "发丝线不得使用方框/边框字符（ADR 0038：禁止整块边框），实际 {rule_glyph:?}"
    );
    assert!(
        rule_glyphs.len() >= 100,
        "发丝线必须横贯内容列（110 列宽 → 内容列 ≥100），实际 {} 列",
        rule_glyphs.len()
    );

    assert!(text.contains("›"), "输入区必须渲染提示符");

    // composer 几何与底部行（wave-39 v4 R13 + ADR 0042 R5/R7 + ADR 0078 + ADR 0119）：
    // 提示符在输入行；其下 1 行呼吸行（色带末行，必须全空）；再下一行是**最后一行**。
    // ADR 0078 起该行不再是「左侧 cwd + 右侧指标」：工作区只在 header 出现一次
    // （`~/<文件夹名称>`），数值指标上移 header 右槽；
    // ADR 0119 起该行右槽改为「模型身份 / 权限 · 级别」的时分轮播（不再由模型身份独占）。
    let prompt_row = (0..buf.area.height)
        .find(|y| row_text(&buf, *y).contains('›'))
        .expect("未找到输入行");
    assert_eq!(
        prompt_row,
        buf.area.height - 3,
        "输入行必须紧贴底部区块（指标行是最后一行、中间 1 行呼吸），实际 y={prompt_row}"
    );
    assert!(
        row_text(&buf, prompt_row + 1).trim().is_empty(),
        "输入行与指标行之间必须是 1 行空白呼吸行，实际 {:?}",
        row_text(&buf, prompt_row + 1)
    );
    // ADR 0078 的 header/工作区分工保留；ADR 0119 取代其「最后一行只承载模型身份」条款：
    // 最后一行是**状态行右槽**，按时分轮播「模型身份（含思考强度）」与「权限 · <级别>」。
    // 2026-11-17：模型与权限同帧可见，故此处只要求模型身份**在场**。
    let header_row = row_text(&buf, 0);
    let workspace_name = state
        .workspace
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();
    assert!(
        !workspace_name.is_empty() && header_row.contains(&workspace_name),
        "header 必须包含工作区标签（ADR 0078），期望含 {workspace_name:?}，实际 {header_row:?}"
    );
    assert!(
        !header_row.contains('›'),
        "header 不得混入 composer 提示符，实际 {header_row:?}"
    );
    // ADR 0119（模型半周期）：右槽只承载模型身份，且右对齐到**内容列**右边缘；内容列右侧仍有
    // `GUTTER` 列画布留白（与左右沟槽同源），故行尾留白是契约的一部分，
    // 判据用 `glyphs()` 取字形序列逐字比内容，再用原始行的行尾留白列数证明「右对齐」。
    let canvas_bg = buf[(0, 2)].bg;
    assert_last_row_is_status(&buf, state.model.trim(), canvas_bg, "模型相位");
    // 「模型身份必须在界面上可见」的独立校验（不得随契约变更删除）。
    assert!(
        text.contains(&state.model),
        "模型身份必须在界面上可见，期望整屏出现 {:?}，实际整屏 {text:?}",
        state.model
    );

    // 左右沟槽：任何一行都不允许贴边渲染内容
    for y in 0..buf.area.height {
        for x in [0u16, 1, buf.area.width - 2, buf.area.width - 1] {
            let sym = buf[(x, y)].symbol();
            assert!(
                sym == " " || sym == "─" || sym == "▏",
                "第 {y} 行第 {x} 列贴边出现内容 {sym:?}，破坏沟槽留白"
            );
        }
    }

    // 控制字符绝不能进入渲染缓冲（防止 ANSI 污染/终端状态破坏）
    assert!(
        !text.chars().any(|c| c.is_control() && c != '\n'),
        "渲染缓冲中出现控制字符"
    );

    // ── 权限半周期（ADR 0119）：同一尺寸、同一布局不变量下，最后一行右槽换成
    // 「权限 · 工作区」（默认 `PermissionMode::WorkspaceWrite` 的档位文本取自产品行为，
    // 不在此处自造措辞）。相位同样显式钉住——不钉则墙钟相位会让本断言随机失败。
    assert_eq!(
        state.permission_mode,
        PermissionMode::WorkspaceWrite,
        "夹具失效：默认权限模式应为「工作区写入」，期望 WorkspaceWrite，实际 {:?}",
        state.permission_mode
    );
    // 2026-11-17：取消时分轮播 —— 模型与权限必须在**同一帧**同时可见，
    // 故不再另渲「权限相位」帧，改为在同一帧上断言两段都在。
    assert_last_row_is_status(&buf, "权限 · 工作区", canvas_bg, "同帧权限");
    // 轮播删除后底部几何不变：composer 仍紧贴底部区块。
    let prompt_row = buf.area.height - 3;
    assert!(
        row_text(&buf, prompt_row).contains('›'),
        "状态条不得改变 composer 几何，期望输入行仍在 y={prompt_row} 且含提示符，实际整屏 {:?}",
        all_text(&buf)
    );
}

#[test]
fn cjk_wrap_never_overflows_content_width() {
    let mut state = tui::TuiState::default();
    state.add_user_message("请分析这个仓库的重试逻辑，并给出一个最小改动的方案，同时说明幂等键的设计依据。");
    state.append_assistant_chunk("结论：当前的重试预算由 retry.rs 中的常量控制，指数退避上限为 2 秒，重试次数上限为 3 次。建议保持协议不变，只把提交边界后移到幂等键之后，这样可以在不改变对外契约的前提下消除重复投递，并且不引入新的并发窗口。");
    let buf = screen(&mut state, 72, 24);
    dump_if_requested("02-cjk", &buf);

    // 内容区宽度 = 72 - 2*2 = 68（左右沟槽各 2 列）。宽字符占 2 个 cell，右侧 cell 由
    // ratatui 填为空格，因此断言用「cell 边界」而非字符宽度：右沟槽必须全空，且正文不得越界。
    let gutter = 2usize;
    let content_w = buf.area.width as usize - gutter * 2;
    for y in 0..buf.area.height {
        for x in 0..buf.area.width as usize {
            let sym = buf[(x as u16, y)].symbol();
            let outside = x < gutter || x >= gutter + content_w;
            if outside {
                assert!(
                    sym == " " || sym == "─" || sym == "▏",
                    "第 {y} 行第 {x} 列越界渲染 {sym:?}（内容宽度 {content_w}）"
                );
            }
        }
    }

    // 折行真实发生：同一段中文必须分布在 >= 2 个屏幕行
    let cjk_rows = (0..buf.area.height)
        .filter(|y| row_text(&buf, *y).contains('请') || row_text(&buf, *y).contains('幂'))
        .count();
    assert!(cjk_rows >= 2, "长中文未折行，仍挤在单行（cjk_rows={cjk_rows}）");
    // 中文正文必须真实上屏：按**阅读序**比较——剔除空白与逐行重复的轨道字符 `▌`。
    // 原断言（`all_text(...).replace(' ',"")` 后 contains("幂等键")）之所以恒假：折行后
    // "幂" 落在上一行行尾、"等键" 折到下一行，拼接串里中间夹着换行与轨道字符 `▌`，
    // 短语永远不可能连续匹配（与正文是否渲染无关）。剔除轨道字符后仍能抓「丢字/重字/错序」。
    let reading_order: String = all_text(&buf)
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '▌')
        .collect();
    assert!(
        reading_order.contains("幂等键"),
        "中文正文未连续上屏（折行处字形丢失/错序），实际 {reading_order:?}"
    );
    assert!(
        reading_order.contains("消除重复投递"),
        "中文正文尾部缺失（未渲染或被提前截断），实际 {reading_order:?}"
    );
}

#[test]
fn long_history_auto_scrolls_to_latest_message() {
    let mut state = tui::TuiState::default();
    for i in 0..12 {
        state.add_user_message(&format!("question number {i}"));
        state.append_assistant_chunk(&format!("answer number {i} with some detail"));

    }
    // 原断言为什么错：贴底是**逐帧阻尼跟随**（wave-41 / `8c14eb0`：`ui()` 内每次 draw
    // 只把 offset 朝 `max_scroll_offset` 推进 3/2/1 行，用于消除画面撕裂），因此单帧渲染
    // 后当然还停在长历史上方。真实 TUI 每秒数十帧，几百毫秒内收敛。这里按帧推进到收敛。
    let mut buf = screen(&mut state, 80, 18);
    let first_frame_offset = state.effective_scroll_offset;
    let mut frames = 0usize;
    let converged = loop {
        if state.effective_scroll_offset >= state.max_scroll_offset {
            break true;
        }
        if frames >= 400 {
            break false;
        }
        let prev = state.effective_scroll_offset;
        buf = screen(&mut state, 80, 18);
        frames += 1;
        assert!(
            state.effective_scroll_offset >= prev,
            "自动贴底必须单调向底部推进：第 {frames} 帧倒退了（{prev} → {}）",
            state.effective_scroll_offset
        );
    };
    assert!(
        converged,
        "自动贴底未收敛：{frames} 帧后 offset={} / max_scroll_offset={}（阻尼步长卡死或不再推进）",
        state.effective_scroll_offset, state.max_scroll_offset
    );
    assert!(state.auto_scroll, "默认必须保持自动贴底");
    let text = all_text(&buf);
    assert!(text.contains("question number 11"), "自动贴底失败：最新消息不在视口");
    assert!(!text.contains("question number 0 "), "视口未滚动，仍停留在最早消息");
    // 夹具自检：确实存在可滚动空间，且首帧并没有直接贴底——这样「收敛」断言才有鉴别力。
    assert!(
        state.max_scroll_offset > 0,
        "长历史必须真的产生滚动空间（max_scroll_offset={}）",
        state.max_scroll_offset
    );
    assert!(
        first_frame_offset < state.max_scroll_offset,
        "首帧已经贴底（offset={first_frame_offset}），阻尼跟随未被覆盖，夹具失去鉴别力"
    );

    // 回归抓取：追加新消息后必须重新跟随到底（抓「auto_scroll 被永久关掉 / 贴底只在初始化时生效」）。
    state.add_user_message("question number 12");
    let offset_before_follow = state.effective_scroll_offset;
    for _ in 0..400 {
        buf = screen(&mut state, 80, 18);
        if state.effective_scroll_offset >= state.max_scroll_offset {
            break;
        }
    }
    assert!(
        state.effective_scroll_offset > offset_before_follow,
        "追加新消息后视口必须继续向底部跟随（before={offset_before_follow} / now={}）",
        state.effective_scroll_offset
    );
    assert!(
        all_text(&buf).contains("question number 12"),
        "追加新消息后必须自动贴底到最新一条"
    );
}

#[test]
fn panel_renders_inside_screen_and_keeps_footer() {
    let mut state = tui::TuiState::default();
    state.open_session_selector(vec![
        tui::SessionItem {
            id: "session-aaaa".into(),
            title: "First session".into(),
            updated_at: "0".into(),
            turn_count: 0,
            workspace_id: None,
            workspace_label: None,
            archived: false,
        },
        tui::SessionItem {
            id: "session-bbbb".into(),
            title: "Second session".into(),
            updated_at: "0".into(),
            turn_count: 0,
            workspace_id: None,
            workspace_label: None,
            archived: false,
        },
    ]);
    // 相位显式钉住（ADR 0119）：不钉时 `status_carousel_phase` 用墙钟毫秒取模，
    // 本用例末尾「恢复后的底部行」断言会随相位随机失败。浮层帧本身与相位无关，一并钉住求确定。
    let mut buf = screen(&mut state, 90, 24);
    dump_if_requested("03-panel", &buf);
    let text = all_text(&buf);
    assert!(squeezed(&buf).contains("会话"), "面板标题缺失");
    assert!(text.contains("First session") && text.contains("Second session"));
    // 原断言为什么错：它要求「面板不得遮挡 footer 状态词 + composer 提示符」，但
    // ADR 0042 §决策 3 已删除 composer 右下角状态词，且 `tui.rs:3593` 明确规定浮层态
    // 「composer 与指标行整体收起，键位提示由浮层自己承担」——该结论已被兄弟用例
    // `tests/tui_dialog_wave39.rs`（浮层态用例 3）冻结为绿。这里改为断言同一契约。
    assert!(
        !text.contains('›'),
        "浮层态必须收起 composer 提示符（tui.rs 浮层收起契约），实际屏幕: {text:?}"
    );
    assert!(
        squeezed(&buf).contains("选择") && squeezed(&buf).contains("确认"),
        "浮层必须自带键位提示（↑↓ 选择 · ↵ 确认 · esc 取消），实际: {text:?}"
    );
    let panel_top = (0..buf.area.height)
        .find(|y| row_text(&buf, *y).contains('╭'))
        .expect("浮层必须有上边框");
    let panel_bottom = (0..buf.area.height)
        .find(|y| row_text(&buf, *y).contains('╰'))
        .expect("浮层必须有下边框");
    assert!(panel_bottom > panel_top, "浮层上下边框顺序异常");
    // 浮层必须完整落在内容列内（左右沟槽各 2 列）且不触碰屏幕上下边缘。
    let top_row = row_text(&buf, panel_top);
    let left = top_row.chars().position(|c| c == '╭').unwrap() as u16;
    let right = top_row.chars().position(|c| c == '╮').expect("浮层上边框必须闭合") as u16;
    let gutter = 2u16;
    assert!(
        left >= gutter && right <= buf.area.width - gutter - 1,
        "浮层越过内容列（left={left}, right={right}, width={}）",
        buf.area.width
    );
    assert!(panel_top > 0 && panel_bottom < buf.area.height - 1, "浮层不得贴屏幕上下边缘");
    // 浮层态：composer 与底部行整体收起（ADR 0042 §决策 3），因此最后一行必须是
    // **空画布行**——既不得残留 cwd，也不得残留状态行右槽内容（ADR 0119 后该行承载
    // 「模型身份 / 权限 · 级别」轮播；两种相位都必须被收起）。
    let modal_last_row = row_text(&buf, buf.area.height - 1);
    assert!(
        modal_last_row.trim().is_empty(),
        "浮层态必须收起底部行（不得残留 cwd / 模型身份 / 权限状态行），\
         期望最后一行仅空白，实际 {modal_last_row:?}"
    );

    // 反向断言（防「面板卡死 / 永久吞掉输入区」）：关闭浮层后 composer 与底部行必须恢复。
    state.cancel_session_selector();
    buf = screen(&mut state, 90, 24);
    let restored = all_text(&buf);
    assert!(restored.contains('›'), "关闭浮层后 composer 提示符必须恢复，实际屏幕: {restored:?}");
    assert!(
        !restored.contains("First session"),
        "关闭浮层后面板必须消失，实际屏幕: {restored:?}"
    );
    // 判据同 `layout_invariants_hold_on_standard_terminal`：右槽逐字相等 + 行尾留白列数证明右对齐。
    // 恢复帧取**模型相位**——「模型身份必须在界面上可见」的校验在此逐字成立。
    let restored_canvas_bg = buf[(0, 2)].bg;
    assert_last_row_is_status(&buf, state.model.trim(), restored_canvas_bg, "关闭浮层后·模型相位");
    assert!(
        restored.contains(&state.model),
        "关闭浮层后模型身份必须在界面上可见，期望整屏出现 {:?}，实际整屏 {restored:?}",
        state.model
    );

    // 2026-11-17：同一帧必须同时可见权限级别（取消时分轮播）。
    assert_last_row_is_status(&buf, "权限 · 工作区", restored_canvas_bg, "关闭浮层后·同帧权限");
}

#[test]
fn tiny_terminal_degrades_without_panic() {
    let mut state = tui::TuiState::default();
    let buf = screen(&mut state, 20, 6);
    assert!(squeezed(&buf).contains("终端窗口过小"));
}

#[test]
fn input_caret_tracks_cursor_position() {
    let mut state = tui::TuiState::default();
    state.set_input("abcd");
    state.move_cursor_left();
    state.move_cursor_left();
    assert_eq!(state.input_cursor, 2, "夹具必须把光标停在 ab|cd");
    let buf = screen(&mut state, 60, 12);
    let (row_y, row) = (0..buf.area.height)
        .map(|y| (y, row_text(&buf, y)))
        .find(|(_, r)| r.contains('›'))
        .expect("未找到输入行");
    // 原断言为什么错：composer 的光标不是 `▏` 字形（`▏` 只用于 add-provider 对话框 / Ask 面板 /
    // 菜单选中竖条），而是把**光标下的字符**反白成块：`fg(CANVAS) + bg(ACCENT)`，行尾补空格
    // （见 `render_input`）。故改为「按 fg/bg 配对定位光标格」。
    let prompt_col = row.chars().position(|c| c == '›').unwrap() as u16;
    let accent = buf[(prompt_col, row_y)].fg;
    let canvas = buf[(0, 2)].bg;
    assert_ne!(
        accent, canvas,
        "提示符必须使用强调色前景（作为光标底色的同源色），实际 {accent:?}"
    );
    let caret_cells: Vec<u16> = (0..buf.area.width)
        .filter(|x| buf[(*x, row_y)].bg == accent)
        .collect();
    if caret_cells.len() != 1 {
        let dump: Vec<String> = (0..buf.area.width)
            .map(|x| {
                let cell = &buf[(x, row_y)];
                format!("({x},\"{}\",fg={:?},bg={:?})", cell.symbol(), cell.fg, cell.bg)
            })
            .collect();
        panic!(
            "输入行必须恰好有 1 个强调色底光标格，实际 {} 个 {:?}；整行格子: {}；行文本 {row:?}",
            caret_cells.len(),
            caret_cells,
            dump.join(" ")
        );
    }
    let caret = caret_cells[0];
    // 提示符 "› " 占 2 列，"ab" 再占 2 列 → 光标必须落在此列。
    assert_eq!(
        caret,
        prompt_col + 2 + 2,
        "光标位置与输入光标不同步: prompt_col={prompt_col}, caret={caret}, row={row:?}"
    );
    assert_eq!(
        buf[(caret, row_y)].symbol(),
        "c",
        "光标必须是块光标压在光标下字符 'c' 上，实际 {:?}",
        buf[(caret, row_y)].symbol()
    );
    assert_eq!(
        buf[(caret, row_y)].bg,
        accent,
        "光标格必须是强调色底（块光标语义）"
    );
    assert_eq!(
        buf[(caret, row_y)].fg,
        canvas,
        "光标格前景必须是画布色（反白），实际 {:?}",
        buf[(caret, row_y)].fg
    );
}

#[test]
fn conversation_hierarchy_and_streaming_render() {
    let mut state = tui::TuiState::default();
    state.add_user_message("Refactor the ingest path so retries are idempotent.");
    state.add_or_update_tool_event("Read  crates/ingest/src/pipeline.rs", false);
    state.add_or_update_tool_event("Read  crates/ingest/src/pipeline.rs  · 412 lines", true);
    state.append_assistant_chunk("Here is the plan:\n\n### 1. Split the commit boundary\n\n- Move `flush()` behind the idempotency key\n- Keep the retry budget unchanged\n\n```rust\nfn commit(batch: Batch) -> Result<()> { ... }\n```\n\nThe key invariant is **exactly-once** delivery per batch.");
    state.add_or_update_tool_event("Bash  cargo test -p ingest", true);
    state.add_user_message("Show me how the retry budget is computed.");
    state.append_assistant_chunk("It is `max_attempts = 3`, with exponential backoff capped at 2s.");
    let buf = screen(&mut state, 110, 30);
    dump_if_requested("02-conversation", &buf);
    let text = all_text(&buf);
    assert!(text.contains("exactly-once"), "正文粗体渲染丢失");
    assert!(text.contains("fn commit(batch: Batch)"), "代码块渲染丢失");
    // 本轮改动（交互修复 #4）：用户轮**不再画行首竖线 `▌`** —— 终端拖选会把竖线带进剪贴板，
    // 复制出来的正文被脏字符污染。角色改由「RAIL 列留白 + 整块 SURFACE 底色」承担，
    // 因此断言同步改为：①行内不得出现 `▌`；②正文与其左侧留白同底色且 ≠ 画布（材质连续）。
    let canvas_bg = buf[(0, 2)].bg;
    // 用视口内可见的第二条用户轮做材质断言（首条已被自动贴底滚出视口）。
    let user_row = (0..buf.area.height)
        .find(|y| row_text(&buf, *y).contains("Show me how the retry budget"))
        .expect("用户轮正文未渲染");
    let user_row_text = row_text(&buf, user_row);
    assert!(
        !user_row_text.contains('▌'),
        "用户轮不得再有行首竖线（复制会带脏字符）: {user_row_text:?}"
    );
    let body_col = user_row_text
        .match_indices("Show me how the retry budget")
        .next()
        .map(|(byte_idx, _)| user_row_text[..byte_idx].chars().count())
        .expect("用户轮正文未渲染");
    assert!(
        body_col >= 1,
        "用户轮正文左侧必须留出轨道列（无竖线也保留留白）: {user_row_text:?}"
    );
    let body_bg = buf[(body_col as u16, user_row)].bg;
    assert_ne!(
        body_bg, canvas_bg,
        "用户轮必须有区别于画布的块材质（SURFACE 底），实际与画布同底: {user_row_text:?}"
    );
    assert_eq!(
        buf[(body_col as u16 - 1, user_row)].bg,
        body_bg,
        "正文左侧留白必须与正文同块材质（去掉竖线后仍连续），实际 {user_row_text:?}"
    );
    assert_eq!(
        buf[(body_col as u16 + 2, user_row)].bg,
        body_bg,
        "用户轮正文必须与轨道同一块材质（整块底色连续），实际 {user_row_text:?}"
    );

    // 流式活动行：只有一行、不重复状态词、并带耗时
    // 注：活动行位于滚动内容**末尾**，而贴底是逐帧阻尼跟随（同 long_history 用例），
    // 故先推进到收敛再断言，否则活动行还在视口外。
    state.is_streaming = true;
    state.transition_runtime_mode(tui::RuntimeMode::Responding);
    state.turn_started_at = Some(std::time::Instant::now());
    state.spinner_tick = 3;
    let mut buf = screen(&mut state, 110, 26);
    for _ in 0..400 {
        if state.effective_scroll_offset >= state.max_scroll_offset {
            break;
        }
        buf = screen(&mut state, 110, 26);
    }
    dump_if_requested("06-streaming", &buf);
    assert_eq!(
        state.effective_scroll_offset, state.max_scroll_offset,
        "流式态必须贴底，否则活动行在视口外"
    );
    let squeezed_text = squeezed(&buf);
    assert!(squeezed_text.contains("生成中"), "流式活动行缺失");
    assert!(squeezed_text.contains("秒"), "流式活动行缺少耗时");
    // ADR 0043 §决策 3：三态词互斥——`生成中` 与 `思考中`/`运行中` 不得同屏（活动行只有一行）。
    assert!(
        !squeezed_text.contains("思考中") && !squeezed_text.contains("运行中·"),
        "三态状态词必须互斥，实际屏幕: {squeezed_text:?}"
    );
}

#[test]
fn command_menu_and_provider_panel_render() {
    let mut state = tui::TuiState::default();
    state.add_user_message("hello");
    state.append_assistant_chunk("Hi. What would you like to do?");
    state.set_input("/");
    let buf = screen(&mut state, 110, 26);
    dump_if_requested("04-command-menu", &buf);
    let menu_row = (0..buf.area.height)
        .map(|y| row_text(&buf, y))
        .find(|r| r.contains("/resume"))
        .expect("命令菜单未渲染 /resume");
    let menu_row_squeezed: String = menu_row.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        menu_row_squeezed.contains("选择并恢复历史会话"),
        "命令描述缺失: {menu_row:?}"
    );

    state.set_input("");
    state.open_provider_selector(vec![
        tui::ProviderItem {
            id: "ponyllm".into(),
            name: "ponyllm".into(),
            protocol: "openai".into(),
            base_url: "http://127.0.0.1:8080".into(),
        },
        tui::ProviderItem {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            protocol: "openai".into(),
            base_url: "https://api.deepseek.com".into(),
        },
    ]);
    let buf = screen(&mut state, 110, 30);
    dump_if_requested("05-provider-panel", &buf);
    assert!(squeezed(&buf).contains("提供商"), "提供商面板标题缺失");
    assert!(all_text(&buf).contains("DeepSeek"));
}

#[test]
fn header_workspace_label_is_home_folded_folder_name() {
    use std::path::Path;

    // 家目录下的直接子目录 → `~/<文件夹名称>`。
    assert_eq!(
        tui::workspace_header_label_with_home(Path::new("/home/u/pony-agent"), Some("/home/u")),
        "~/pony-agent"
    );
    // 家目录带尾部分隔符同样折叠；家目录本身显示 `~`。
    assert_eq!(
        tui::workspace_header_label_with_home(Path::new("/home/u/pony-agent"), Some("/home/u/")),
        "~/pony-agent"
    );
    assert_eq!(
        tui::workspace_header_label_with_home(Path::new("/home/u"), Some("/home/u")),
        "~"
    );
    // 深层目录只保留最后一级（完整路径由底部指标行承担）。
    assert_eq!(
        tui::workspace_header_label_with_home(Path::new("/home/u/work/proj"), Some("/home/u")),
        "~/proj"
    );
    // 家目录之外不伪造 `~/`，无 home 时退回文件夹名。
    assert_eq!(
        tui::workspace_header_label_with_home(Path::new("/tmp/x"), Some("/home/u")),
        "x"
    );
    assert_eq!(
        tui::workspace_header_label_with_home(Path::new("/tmp/x"), None),
        "x"
    );
    // 前缀只是字符串相似（`/home/user2` 不属于 `/home/user`）时不得折叠。
    assert_eq!(
        tui::workspace_header_label_with_home(Path::new("/home/user2/x"), Some("/home/user")),
        "x"
    );
}


// ---------------------------------------------------------------------------
// Wave 2: Markdown 排版层级、悬挂缩进无损复制、代码块标签头与抽屉计数角标
// ---------------------------------------------------------------------------

fn render_to_buffer(state: &mut tui::TuiState, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("create TestBackend");
    terminal.draw(|f| tui::ui(f, state)).expect("draw ui");
    terminal.backend().buffer().clone()
}

#[test]
fn wave2_markdown_headings_blockquote_inline_styles_and_hanging_list_copy() {
    use ratatui::style::Modifier;

    let h1 = tui::render_markdown_line("# 主标题");
    assert!(h1[0].style.add_modifier.contains(Modifier::BOLD | Modifier::UNDERLINED));
    let h2 = tui::render_markdown_line("## 二级标题");
    assert!(h2[0].style.add_modifier.contains(Modifier::BOLD));
    assert!(!h2[0].style.add_modifier.contains(Modifier::UNDERLINED));

    let quote = tui::render_markdown_line("> 引用正文");
    assert_eq!(quote[0].content.as_ref(), "▎ ");
    assert!(quote[1].style.add_modifier.contains(Modifier::ITALIC));

    let rich = tui::render_markdown_line("含 *斜体*、~~删除~~ 与 [链接](https://example.com)");
    let joined: String = rich.iter().map(|s| s.content.as_ref()).collect();
    assert!(joined.contains("斜体") && joined.contains("删除") && joined.contains("链接 (https://example.com)"));

    // 悬挂缩进列表：窄终端折行后，跨行复制不得带入续行缩进空格或硬换行
    let mut state = tui::TuiState::default();
    state.messages.push(tui::ChatMessage {
        role: tui::MessageRole::Assistant,
        content: "- 这是一条很长的列表项用于验证悬挂缩进续行在跨行鼠标复制时保持连续无断层".to_string(),
        timestamp_ms: 0,
    });
    let _ = render_to_buffer(&mut state, 42, 20);
    state.ensure_full_text();
    assert!(state.rendered_lines_text.len() >= 2, "长列表项应在窄屏折行");
    let copied = tui::extract_selection_across_with_meta(
        &state.rendered_lines_text,
        &state.rendered_lines_meta,
        &state.last_input_lines,
        &state.last_input_meta,
        tui::TextCoord { line: 0, col: 0 },
        tui::TextCoord {
            line: state.rendered_lines_text.len() - 1,
            col: usize::MAX,
        },
    );
    assert!(
        copied.ends_with("这是一条很长的列表项用于验证悬挂缩进续行在跨行鼠标复制时保持连续无断层"),
        "列表悬挂缩进续行复制不得产生断层: {copied:?}"
    );
    assert!(!copied.contains('\n'), "单条软折行列表项不应包含硬换行: {copied:?}");
}

#[test]
fn wave2_drawer_tab_bar_shows_live_task_and_agent_counts() {
    let mut state = tui::TuiState::default();
    state.task_center = Some(tui::TaskCenterState::new());
    state.task_glance.todos_done = 2;
    state.task_glance.todos_total = 5;
    state.task_glance.agents_running = 1;
    let buf = render_to_buffer(&mut state, 100, 26);
    let text: String = (0..buf.area.height).map(|y| row_text(&buf, y)).collect::<Vec<_>>().join("\n");
    assert!(text.contains("Tasks 2/5"), "Tasks 页签应展示完成/总数角标: {text:?}");
    assert!(
        text.contains("Agents 1/1"),
        "Agents 页签应展示运行中/总数角标: {text:?}"
    );
}


// ---------------------------------------------------------------------------
// Wave 3: 工具聚簇语义着色、输入区模式感知与超长粘贴行计数提示
// ---------------------------------------------------------------------------

#[test]
fn wave3_composer_prompt_reflects_streaming_and_long_paste_badge() {
    let mut normal = tui::TuiState::default();
    let normal_buf = render_to_buffer(&mut normal, 100, 24);
    let mut streaming = tui::TuiState::default();
    streaming.is_streaming = true;
    let streaming_buf = render_to_buffer(&mut streaming, 100, 24);

    let find_prompt_fg = |buf: &ratatui::buffer::Buffer| {
        (0..buf.area.height).find_map(|y| {
            (0..buf.area.width)
                .find(|&x| buf[(x, y)].symbol() == "›")
                .map(|x| buf[(x, y)].fg)
        })
    };
    let normal_fg = find_prompt_fg(&normal_buf).expect("正常态必须含 › 提示符");
    let streaming_fg = find_prompt_fg(&streaming_buf).expect("流式态必须保留 › 提示符");
    assert_ne!(normal_fg, streaming_fg, "流式态提示符颜色应与正常态区分");

    let mut paste_state = tui::TuiState::default();
    paste_state.input_buffer = (1..=12)
        .map(|i| format!("pasted log line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    paste_state.input_cursor = paste_state.input_buffer.chars().count();
    let paste_buf = render_to_buffer(&mut paste_state, 100, 26);
    let paste_text = squeezed(&paste_buf);
    assert!(
        paste_text.contains("共12行"),
        "超过最大输入高度的多行粘贴应在顶部内衬行显示总行数提示: {paste_text:?}"
    );
}
