#!/usr/bin/env python3
"""由官方母版生成 TUI 启动页品牌标的两份派生物（ADR 0098 / ADR 0112 清晰度升级）。

单一真值源：`src-tauri/icons/icon-master-approved.png`
  ├─> `crates/pony-tui/src/tui/splash_coverage.rs`（字符路径：2×2 象限子像素覆盖率表 + 母版真色表）
  └─> `crates/pony-tui/assets/splash-logo.png`（图形协议路径：高分辨率直出位图）

两条路径共用同一份几何与配色：形状来自母版标身的平滑抠图 + 内色外扩去边（defringe）+
面积重采样，颜色直接取母版 RGB，因此 `PONY_TUI_SPLASH_IMAGE_PROTOCOL` 开关前后观感一致。

字符路径采用 2×2 象限子像素（`▘▝▀▖▌▞▛`），相比 1×2 半块字符水平采样率翻倍，
配合升级后的栅格尺寸，在 herdr / PowerShell SSH 等无图形协议终端下清晰保留折带内部镂空。

位图路径直接从 1024² 母版高精度 LANCZOS 缩放到超采样输出尺寸（704×768），
不再先降采样到低分辨率再放大，消除边缘 4×4 阶梯与发糊问题。

用法：
    python3 scripts/generate-splash-logo.py           # 重新生成两份产物
    python3 scripts/generate-splash-logo.py --check   # 只校验漂移（门禁用，非零退出）
"""
import sys

import numpy as np
from PIL import Image

MASTER = "src-tauri/icons/icon-master-approved.png"
OUT_COVERAGE = "crates/pony-tui/src/tui/splash_coverage.rs"
OUT_PNG = "crates/pony-tui/assets/splash-logo.png"

# 画布底色，必须等于 `mod theme::CANVAS`：位图与周围字符格无缝衔接的前提。
CANVAS = (18, 16, 14)

# 字符栅格档位：(名字, 字符列, 纵向子像素行)。
# 每个终端字符格内部采用 2×2 象限子像素（横向子像素 = 字符列 × 2，纵向子像素行必须为偶数）。
# Rich 22 列 × 12 行（44×24 子像素，宽高比 0.917，误差 +2.4%）
# Compact 14 列 × 8 行（28×16 子像素，宽高比 0.875，误差 -2.2%）
# Rich 22 列 × 12 行 = 图形协议位图的字符矩形。
TIERS = [("RICH", 22, 24), ("COMPACT", 14, 16)]

# 母版 cream 底色 chroma ≈ 11，标身 chroma ≈ 120+；
# 用 18..42 平滑过渡提取干净的柔和抗锯齿边缘，同时将边缘 RGB 替换为邻近标身内色，消除浅色镶边。
CHROMA_LO = 18.0
CHROMA_HI = 42.0
BBOX_CHROMA = 21.0

CELL_PX = (8, 16)  # 一个字符格的基准逻辑像素
PNG_SS = 4         # 位图超采样倍率（输出 704×768，满足 Retina / HiDPI 原生清晰度）


# ── 母版 → 平滑抗锯齿遮罩 + 内色外扩去边 ───────────────────────────────────
def master_rgba() -> np.ndarray:
    return np.asarray(Image.open(MASTER).convert("RGBA")).astype(np.float64)


def mark_bbox(rgba: np.ndarray) -> tuple:
    rgb, alpha = rgba[..., :3], rgba[..., 3]
    chroma = rgb.max(-1) - rgb.min(-1)
    ys, xs = np.where((chroma > BBOX_CHROMA) & (alpha > 200))
    pad = 2
    y0 = max(0, int(ys.min()) - pad)
    y1 = min(rgba.shape[0], int(ys.max()) + 1 + pad)
    x0 = max(0, int(xs.min()) - pad)
    x1 = min(rgba.shape[1], int(xs.max()) + 1 + pad)
    return y0, y1, x0, x1


def bleed_interior_color(rgb: np.ndarray, solid: np.ndarray, radius: int = 3) -> np.ndarray:
    """将纯标身内部颜色向边缘过渡带外扩数像素，彻底消除浅底抠图在深色画布上的白边。"""
    color = rgb.copy()
    known = solid.copy()
    h, w = known.shape
    for _ in range(radius):
        unknown = ~known
        if not np.any(unknown):
            break
        acc = np.zeros_like(color)
        cnt = np.zeros((h, w), dtype=np.float64)
        for dy in (-1, 0, 1):
            for dx in (-1, 0, 1):
                if dy == 0 and dx == 0:
                    continue
                ys_src = slice(max(0, -dy), h - max(0, dy))
                xs_src = slice(max(0, -dx), w - max(0, dx))
                ys_dst = slice(max(0, dy), h - max(0, -dy))
                xs_dst = slice(max(0, dx), w - max(0, -dx))
                k = known[ys_src, xs_src]
                acc[ys_dst, xs_dst] += color[ys_src, xs_src] * k[..., None]
                cnt[ys_dst, xs_dst] += k
        fill = unknown & (cnt > 0)
        color[fill] = acc[fill] / cnt[fill, None]
        known[fill] = True
    return color


def mark_alpha_and_rgb(rgba: np.ndarray) -> tuple:
    """返回标身裁剪区内的平滑 alpha (0..1) 与去白边后的母版真色 RGB (0..255)。"""
    y0, y1, x0, x1 = mark_bbox(rgba)
    crop = rgba[y0:y1, x0:x1]
    rgb = crop[..., :3]
    src_a = crop[..., 3] / 255.0
    chroma = rgb.max(-1) - rgb.min(-1)

    alpha = np.clip((chroma - CHROMA_LO) / (CHROMA_HI - CHROMA_LO), 0.0, 1.0) * src_a
    # 只认高彩度且完全不透明的像素为纯标身内色，将其向外扩展覆盖抗锯齿过渡带。
    solid = (chroma >= CHROMA_HI) & (src_a > 0.95)
    clean_rgb = bleed_interior_color(rgb, solid, radius=4)
    return alpha, clean_rgb


# ── 面积重采样（与字符栅格同口径） ─────────────────────────────────────────
def area_weights(n: int, m: int) -> np.ndarray:
    """(m, n) 权重矩阵：把 n 个母版像素按面积摊到 m 个子像素。"""
    weights = np.zeros((m, n), dtype=np.float64)
    edges = np.linspace(0.0, float(n), m + 1)
    for i in range(m):
        lo, hi = edges[i], edges[i + 1]
        for j in range(int(np.floor(lo)), min(int(np.ceil(hi)), n)):
            overlap = min(hi, j + 1.0) - max(lo, float(j))
            if overlap > 0.0:
                weights[i, j] = overlap / (hi - lo)
    return weights


def resample(plane: np.ndarray, cols: int, rows: int) -> np.ndarray:
    """把 (h, w) 或 (h, w, c) 的母版平面按面积重采样到 (rows, cols) / (rows, cols, c)。"""
    wy, wx = area_weights(plane.shape[0], rows), area_weights(plane.shape[1], cols)
    return np.einsum("ij,jkc,lk->ilc", wy, plane, wx) if plane.ndim == 3 else wy @ plane @ wx.T


def coverage(alpha: np.ndarray, cols: int, rows: int) -> np.ndarray:
    """每个子像素被标身覆盖的比例 0..1。"""
    return resample(alpha, cols, rows)


def subpixel_rgb(rgb: np.ndarray, alpha: np.ndarray, cols: int, rows: int) -> np.ndarray:
    """每个子像素的母版真色：按平滑 alpha 加权平均，避免底色渗色。"""
    weighted = rgb * alpha[..., None]
    sums = resample(weighted, cols, rows)
    weight = coverage(alpha, cols, rows)[..., None]
    return np.clip(np.round(sums / np.maximum(weight, 1e-6)), 0, 255)


# ── 产物 1：2×2 象限子像素覆盖率表 + 母版真色表 ────────────────────────────
def emit_tables(rgba: np.ndarray) -> str:
    alpha, rgb = mark_alpha_and_rgb(rgba)
    out = [
        "// 由 `scripts/generate-splash-logo.py` 生成，禁止手改（`--check` 校验漂移）。",
        "// 数据来源：`src-tauri/icons/icon-master-approved.png`（折带标母版，宽高比 0.895）。",
        "// 2×2 象限子像素栅格：横向 SUB_COLS = COLS × 2，纵向 ROWS = 字符行 × 2。",
        "// COVERAGE 每字节 = 该子像素被标身覆盖的比例（0..255）；字符路径据此向画布色渐隐做抗锯齿。",
        "// RGB 每三字节 = 该子像素的母版真色（遮罩内加权平均），字符路径直接取用，不再自造渐变。",
        "",
    ]
    for name, cols, rows in TIERS:
        sub_cols = cols * 2
        cov = np.clip(np.round(coverage(alpha, sub_cols, rows) * 255.0), 0, 255).astype(np.uint8)
        colour = subpixel_rgb(rgb, alpha, sub_cols, rows).astype(np.uint8)
        colour[cov == 0] = 0
        out.append(f"pub(super) const {name}_COLS: usize = {cols};")
        out.append(f"pub(super) const {name}_SUB_COLS: usize = {sub_cols};")
        out.append(f"pub(super) const {name}_ROWS: usize = {rows};")
        out.append(f"pub(super) const {name}_COVERAGE: [u8; {cov.size}] = [")
        flat_cov = cov.reshape(-1)
        for i in range(0, flat_cov.size, sub_cols):
            out.append("    " + ", ".join(str(int(v)) for v in flat_cov[i:i + sub_cols]) + ",")
        out.append("];")
        out.append(f"pub(super) const {name}_RGB: [u8; {colour.size}] = [")
        flat_rgb = colour.reshape(-1)
        for i in range(0, flat_rgb.size, sub_cols * 3):
            out.append("    " + ", ".join(str(int(v)) for v in flat_rgb[i:i + sub_cols * 3]) + ",")
        out.append("];")
        out.append("")
    return "\n".join(out)


# ── 产物 2：图形协议高分辨率直出位图 ──────────────────────────────────────
def emit_png(rgba: np.ndarray) -> Image.Image:
    """按 Rich 档字符矩形超采样直出（直接从 1024² 母版高精度缩放，不经低分二次放大）。"""
    alpha, rgb = mark_alpha_and_rgb(rgba)
    _, cols, rows = TIERS[0]
    ss_w, ss_h = cols * CELL_PX[0] * PNG_SS, (rows // 2) * CELL_PX[1] * PNG_SS
    h, w = alpha.shape
    scale = min(ss_w / w, ss_h / h)
    tw, th = max(1, round(w * scale)), max(1, round(h * scale))

    alpha_img = Image.fromarray(np.clip(np.round(alpha * 255.0), 0, 255).astype(np.uint8)).resize(
        (tw, th), Image.LANCZOS
    )
    body_img = Image.fromarray(np.clip(np.round(rgb), 0, 255).astype(np.uint8)).resize(
        (tw, th), Image.LANCZOS
    )

    a_arr = np.asarray(alpha_img, dtype=np.float64)[..., None] / 255.0
    b_arr = np.asarray(body_img, dtype=np.float64)
    canvas_rgb = np.array(CANVAS, dtype=np.float64)[None, None, :]
    comp = np.clip(np.round(canvas_rgb + (b_arr - canvas_rgb) * a_arr), 0, 255).astype(np.uint8)

    canvas = Image.new("RGB", (ss_w, ss_h), CANVAS)
    canvas.paste(Image.fromarray(comp), ((ss_w - tw) // 2, (ss_h - th) // 2))
    return canvas


# ── 入口 ─────────────────────────────────────────────────────────────────
def build():
    rgba = master_rgba()
    return emit_tables(rgba), emit_png(rgba)


def main() -> int:
    src, png = build()
    if "--check" in sys.argv:
        ok = True
        try:
            if open(OUT_COVERAGE, encoding="utf-8").read() != src:
                print(f"[drift] {OUT_COVERAGE} 与母版不一致：请运行 python3 scripts/generate-splash-logo.py")
                ok = False
        except FileNotFoundError:
            print(f"[drift] 缺少 {OUT_COVERAGE}")
            ok = False
        try:
            current = np.asarray(Image.open(OUT_PNG).convert("RGB"))
            if current.shape != (png.size[1], png.size[0], 3) or not np.array_equal(
                current, np.asarray(png)
            ):
                print(f"[drift] {OUT_PNG} 与母版不一致：请运行 python3 scripts/generate-splash-logo.py")
                ok = False
        except FileNotFoundError:
            print(f"[drift] 缺少 {OUT_PNG}")
            ok = False
        print("splash-logo: 一致" if ok else "splash-logo: 漂移")
        return 0 if ok else 1

    with open(OUT_COVERAGE, "w", encoding="utf-8") as handle:
        handle.write(src)
    png.save(OUT_PNG)
    print(f"wrote {OUT_COVERAGE} ({len(src)} bytes)")
    print(f"wrote {OUT_PNG} {png.size}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
