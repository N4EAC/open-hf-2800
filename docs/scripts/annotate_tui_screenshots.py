#!/usr/bin/env python3
"""Generate publication-grade annotated PNG screenshots of `ohf-tui` for docs/16-gui-operator-guide.md.

Reads real `ratatui::TestBackend` cell dumps from /tmp/ohf_tui_doc_shots/ (produced by
`cargo test -p ohf-tui -- capture_tui_doc_buffers --ignored --nocapture`) and writes crisp
numbered-callout annotated PNGs into docs/images/ matching `annotate_gui_screenshots.py`.
"""

from __future__ import annotations

import json
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

REPO_ROOT = Path(__file__).resolve().parents[2]
SRC_DIR = Path("/tmp/ohf_tui_doc_shots")
OUT_DIR = REPO_ROOT / "docs" / "images"

# Dark SDR terminal & annotation palette matching annotate_gui_screenshots.py
BG_TERM = (12, 16, 23)
BG_TITLEBAR = (20, 27, 38)
BG_LEGEND = (14, 19, 28)
BORDER_COL = (48, 66, 90)
BADGE_FILL = (245, 166, 35)
BADGE_RING = (16, 21, 30)
BADGE_TEXT = (14, 18, 26)
BOX_OUTLINE = (245, 178, 55, 225)
BOX_FILL = (245, 178, 55, 22)
TEXT_TITLE = (232, 240, 248)
TEXT_BODY = (176, 194, 214)

ANSI_COLORS: dict[str, tuple[int, int, int]] = {
    "reset": (222, 232, 244),
    "black": (16, 21, 30),
    "red": (229, 83, 75),
    "green": (72, 199, 116),
    "yellow": (245, 194, 66),
    "blue": (88, 156, 235),
    "magenta": (198, 120, 221),
    "cyan": (76, 201, 224),
    "gray": (166, 182, 200),
    "dark_gray": (106, 122, 144),
    "light_red": (255, 112, 102),
    "light_green": (118, 235, 158),
    "light_yellow": (255, 222, 118),
    "light_blue": (128, 188, 255),
    "light_magenta": (224, 156, 245),
    "light_cyan": (115, 230, 250),
    "white": (240, 246, 252),
}

SPARK_FRAC: dict[str, float] = {
    "▁": 1 / 8,
    "▂": 2 / 8,
    "▃": 3 / 8,
    "▄": 4 / 8,
    "▅": 5 / 8,
    "▆": 6 / 8,
    "▇": 7 / 8,
    "█": 1.0,
}

CELL_W = 9
CELL_H = 21
PAD_X = 12
PAD_Y = 14
TITLEBAR_H = 34


def load_sans(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = (
        [
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
            "/usr/share/fonts/noto/NotoSans-Bold.ttf",
        ]
        if bold
        else [
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        ]
    )
    for p in candidates:
        if Path(p).is_file():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def load_mono(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = (
        [
            "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Bold.ttf",
            "/usr/share/fonts/liberation/LiberationMono-Bold.ttf",
            "/usr/share/fonts/Adwaita/AdwaitaMono-Bold.ttf",
        ]
        if bold
        else [
            "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
            "/usr/share/fonts/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/Adwaita/AdwaitaMono-Regular.ttf",
        ]
    )
    for p in candidates:
        if Path(p).is_file():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def draw_badge(draw: ImageDraw.ImageDraw, cx: int, cy: int, num: int, r: int = 15) -> None:
    font = load_sans(17 if r >= 14 else 14, bold=True)
    draw.ellipse((cx - r - 3, cy - r - 3, cx + r + 3, cy + r + 3), fill=BADGE_RING)
    draw.ellipse((cx - r, cy - r, cx + r, cy + r), fill=BADGE_FILL, outline=(255, 232, 165), width=2)
    label = str(num)
    bbox = draw.textbbox((0, 0), label, font=font)
    tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
    draw.text((cx - tw / 2 - bbox[0], cy - th / 2 - bbox[1] - 1), label, font=font, fill=BADGE_TEXT)


def draw_box_char(draw: ImageDraw.ImageDraw, sym: str, x0: int, y0: int, fg: tuple[int, int, int]) -> bool:
    """Draw box-drawing and block sparkline glyphs geometrically for seamless crisp lines."""
    x1 = x0 + CELL_W - 1
    y1 = y0 + CELL_H - 1
    mx = x0 + CELL_W // 2
    my = y0 + CELL_H // 2
    if sym == "─":
        draw.line((x0, my, x1, my), fill=fg, width=1)
        return True
    if sym == "│":
        draw.line((mx, y0, mx, y1), fill=fg, width=1)
        return True
    if sym == "┌":
        draw.line((mx, my, x1, my), fill=fg, width=1)
        draw.line((mx, my, mx, y1), fill=fg, width=1)
        return True
    if sym == "┐":
        draw.line((x0, my, mx, my), fill=fg, width=1)
        draw.line((mx, my, mx, y1), fill=fg, width=1)
        return True
    if sym == "└":
        draw.line((mx, y0, mx, my), fill=fg, width=1)
        draw.line((mx, my, x1, my), fill=fg, width=1)
        return True
    if sym == "┘":
        draw.line((mx, y0, mx, my), fill=fg, width=1)
        draw.line((x0, my, mx, my), fill=fg, width=1)
        return True
    if sym in SPARK_FRAC:
        frac = SPARK_FRAC[sym]
        if sym == "█":
            draw.rectangle((x0, y0 + 2, x1, y1 - 2), fill=fg)
        else:
            bh = max(2, int(round((CELL_H - 3) * frac)))
            draw.rectangle((x0 + 1, y1 - bh, x1 - 1, y1 - 1), fill=fg)
        return True
    return False


def render_terminal_frame(doc: dict, win_title: str) -> Image.Image:
    cols = doc["width"]
    rows = doc["height"]
    w = cols * CELL_W + PAD_X * 2
    h = TITLEBAR_H + rows * CELL_H + PAD_Y * 2

    img = Image.new("RGBA", (w, h), BG_TERM + (255,))
    draw = ImageDraw.Draw(img)

    # Sleek dark terminal titlebar
    draw.rectangle((0, 0, w - 1, TITLEBAR_H - 1), fill=BG_TITLEBAR)
    draw.line((0, TITLEBAR_H - 1, w - 1, TITLEBAR_H - 1), fill=BORDER_COL, width=1)
    for i, col in enumerate([(235, 95, 87), (245, 190, 68), (74, 200, 108)]):
        cx = 18 + i * 20
        cy = TITLEBAR_H // 2
        draw.ellipse((cx - 5, cy - 5, cx + 5, cy + 5), fill=col)
    f_win = load_sans(13, bold=True)
    tb = draw.textbbox((0, 0), win_title, font=f_win)
    tw = tb[2] - tb[0]
    draw.text(((w - tw) / 2, 9), win_title, font=f_win, fill=(176, 194, 214))

    f_reg = load_mono(14, bold=False)
    f_bold = load_mono(14, bold=True)

    for r_idx, row in enumerate(doc["rows"]):
        y0 = TITLEBAR_H + PAD_Y + r_idx * CELL_H
        for c_idx, cell in enumerate(row):
            x0 = PAD_X + c_idx * CELL_W
            fg = ANSI_COLORS.get(cell["fg"], ANSI_COLORS["reset"])
            bg_name = cell["bg"]
            if bg_name == "reset":
                bg = BG_TERM
            elif bg_name == "dark_gray":
                bg = (34, 44, 58)
            else:
                bg = ANSI_COLORS.get(bg_name, BG_TERM)
            if cell["r"]:
                fg, bg = bg, fg
            if cell["d"]:
                fg = tuple(int(v * 0.65) for v in fg)
            if bg != BG_TERM:
                draw.rectangle((x0, y0, x0 + CELL_W - 1, y0 + CELL_H - 1), fill=bg)
            sym = cell["s"]
            if not sym or sym == " ":
                continue
            if draw_box_char(draw, sym, x0, y0, fg):
                continue
            font = f_bold if cell["b"] else f_reg
            draw.text((x0, y0 + 2), sym, font=font, fill=fg)

    # Render block cursor if active in Command mode
    cursor = doc.get("cursor")
    if cursor:
        cx, cy = cursor
        x0 = PAD_X + cx * CELL_W
        y0 = TITLEBAR_H + PAD_Y + cy * CELL_H
        draw.rectangle((x0, y0 + 2, x0 + CELL_W - 1, y0 + CELL_H - 2), fill=(245, 194, 66))

    return img


def cell_box(c0: int, r0: int, c1: int, r1: int, pad: int = 3) -> tuple[int, int, int, int]:
    """Convert inclusive cell rectangle (c0, r0) .. (c1, r1) to pixel coordinates."""
    x0 = PAD_X + c0 * CELL_W - pad
    y0 = TITLEBAR_H + PAD_Y + r0 * CELL_H - pad
    x1 = PAD_X + (c1 + 1) * CELL_W + pad
    y1 = TITLEBAR_H + PAD_Y + (r1 + 1) * CELL_H + pad
    return (x0, y0, x1, y1)


def cell_pt(c: float, r: float) -> tuple[int, int]:
    return (int(PAD_X + c * CELL_W), int(TITLEBAR_H + PAD_Y + r * CELL_H))


def annotate_tui(
    json_name: str,
    out_name: str,
    win_title: str,
    title: str,
    callouts: list[dict],
) -> None:
    doc = json.loads((SRC_DIR / json_name).read_text(encoding="utf-8"))
    base = render_terminal_frame(doc, win_title)
    w, h = base.size

    overlay = Image.new("RGBA", base.size, (0, 0, 0, 0))
    odraw = ImageDraw.Draw(overlay)
    for c in callouts:
        if "box" in c:
            x0, y0, x1, y1 = c["box"]
            odraw.rounded_rectangle((x0, y0, x1, y1), radius=6, fill=BOX_FILL, outline=BOX_OUTLINE, width=3)
    composed = Image.alpha_composite(base, overlay).convert("RGB")
    cdraw = ImageDraw.Draw(composed)

    for idx, c in enumerate(callouts, 1):
        bx, by = c["badge"]
        if "target" in c:
            tx, ty = c["target"]
            cdraw.line((bx, by, tx, ty), fill=(16, 21, 30), width=6)
            cdraw.line((bx, by, tx, ty), fill=BADGE_FILL, width=3)
            cdraw.ellipse((tx - 4, ty - 4, tx + 4, ty + 4), fill=BADGE_FILL, outline=(16, 21, 30), width=1)
        draw_badge(cdraw, bx, by, idx, r=15)

    f_title = load_sans(19, bold=True)
    f_lbl = load_sans(15, bold=True)
    f_desc = load_sans(15, bold=False)

    row_h = 36
    pad_top = 46
    pad_bot = 16
    legend_h = pad_top + len(callouts) * row_h + pad_bot

    final = Image.new("RGB", (w, h + legend_h), BG_LEGEND)
    final.paste(composed, (0, 0))
    fdraw = ImageDraw.Draw(final)

    fdraw.line((0, h, w, h), fill=BORDER_COL, width=2)
    fdraw.text((22, h + 13), title, font=f_title, fill=(105, 220, 245))

    for idx, c in enumerate(callouts, 1):
        x = 24
        y = h + pad_top + (idx - 1) * row_h
        draw_badge(fdraw, x + 13, y + 13, idx, r=12)
        head_txt = c["heading"] + " — "
        fdraw.text((x + 34, y + 4), head_txt, font=f_lbl, fill=TEXT_TITLE)
        hb = fdraw.textbbox((0, 0), head_txt, font=f_lbl)
        hw = hb[2] - hb[0]
        fdraw.text((x + 34 + hw, y + 4), c["desc"], font=f_desc, fill=TEXT_BODY)

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    out_path = OUT_DIR / out_name
    final.save(out_path, optimize=True)
    print(f"Wrote {out_path} ({final.size[0]}x{final.size[1]}, {out_path.stat().st_size // 1024} KB)")


def main() -> None:
    # 1. TUI Chat & Files Workflow (140x26)
    annotate_tui(
        "01_tui_chat_files.json",
        "tui_01_chat_files.png",
        win_title="ssh pi@shack-pi — ohf-tui (140×26)",
        title="ohf-tui Tab 1: Chat & Files — Keyboard-First 1-to-1 ARQ Sessions Over SSH or Local",
        callouts=[
            {
                "box": cell_box(0, 0, 139, 1, pad=2),
                "badge": cell_pt(136, 1.0),
                "heading": "Top Status Bar & Tabs (1–6)",
                "desc": "Callsign, REMOTE/LOCAL mode, CAT MHz, active gear/SNR/EVM, ID timer & 1–6 tab switcher.",
            },
            {
                "box": cell_box(0, 2, 139, 6, pad=2),
                "badge": cell_pt(136, 4.0),
                "heading": "Compact RF Spectrum & Audio Deck (F2)",
                "desc": "Live 0–3.6 kHz sparkline spectrum, RX/TX dBFS level meters & TXCHK badge; press F2 to collapse.",
            },
            {
                "box": cell_box(0, 7, 94, 22, pad=2),
                "badge": cell_pt(91, 10.0),
                "heading": "Preemptive UTF-8 Chat & Datagrams",
                "desc": "Live session transcript with delivery badges; interactive chat preempts active file transfers (j/k scroll).",
            },
            {
                "box": cell_box(95, 7, 139, 22, pad=2),
                "badge": cell_pt(136, 12.0),
                "heading": "File Transfers & Auto-Inbox (/file <path>)",
                "desc": "Live TX progress and auto-received RX files with SHA-256 check; send anytime via /file <path>.",
            },
            {
                "box": cell_box(0, 23, 139, 24, pad=2),
                "badge": cell_pt(136, 23.85),
                "heading": "Modal Chat & Slash-Command Bar (i / Enter / /)",
                "desc": "Press i/Enter to chat, / for commands (/connect, /qsy-peer, /join, /bulletin, /file, /diag), Esc for Normal.",
            },
            {
                "box": cell_box(0, 25, 139, 25, pad=2),
                "badge": cell_pt(112, 25.55),
                "heading": "Always-Active Safety Hotkeys",
                "desc": "F10/Ctrl+A Abort, F8/Ctrl+T TX Hold, F9 CW ID, F1 Help & Ctrl+Q Quit (detaches without stopping remote daemon).",
            },
        ],
    )

    # 2. TUI Rapid QSO (4-Slot) Workflow (140x26)
    annotate_tui(
        "02_tui_rapid_qso.json",
        "tui_02_rapid_qso.png",
        win_title="ssh pi@shack-pi — ohf-tui (140×26)",
        title="ohf-tui Tab 2: Rapid QSO (4-Slot) — One-Key 500 Hz POTA / SOTA / Contest & Coaching",
        callouts=[
            {
                "box": cell_box(0, 7, 139, 15, pad=2),
                "badge": cell_pt(136, 10.5),
                "heading": "Heard Stations & One-Key QSO Actions",
                "desc": "Arrow/j/k picks a station (cyan row); press s to cycle S1–S4/Wide, c for CQ, a Auto-CQ, Enter Connect, l Log ADIF.",
            },
            {
                "box": cell_box(0, 16, 86, 22, pad=2),
                "badge": cell_pt(83, 19.5),
                "heading": "Live 4-Slot Rapid QSO Activity Feed",
                "desc": "Real-time overheard CQs, beacons & exchanges across 600/1150/1700/2250 Hz; replies to you highlight in green.",
            },
            {
                "box": cell_box(87, 16, 139, 22, pad=2),
                "badge": cell_pt(136, 19.5),
                "heading": "Channel Health & Live Coaching Card",
                "desc": "Live Doppler, Delay Spread, QRN Blanked %, ACM reason & TX DRIVE HOT / NARROW IF FILTER alerts.",
            },
            {
                "box": cell_box(0, 23, 139, 24, pad=2),
                "badge": cell_pt(136, 24.0),
                "heading": "Slash Commands for Custom QSOs & ADIF Logging",
                "desc": "Press / anytime for /cq <msg>, /beacon, /qsy 40m, or /log CALL RST_S RST_R GRID NOTE (shown active).",
            },
        ],
    )

    # 3. TUI Roundtable & Multicast Bulletins (Tab 3, 140x26)
    annotate_tui(
        "03_tui_roundtable.json",
        "tui_03_roundtable.png",
        win_title="ssh pi@shack-pi — ohf-tui (140×26)",
        title="ohf-tui Tab 3: Roundtable — #TALKGROUP Nets, 1-Hop Skip-Zone Relay & FLAMP Bulletins",
        callouts=[
            {
                "box": cell_box(0, 7, 139, 9, pad=2),
                "badge": cell_pt(136, 8.5),
                "heading": "Joined Talkgroups, 1-Hop Relay & Shared-Channel MAC",
                "desc": "Active #GROUP subscriptions, attended 1-Hop Relay state & live NAV / CSMA backoff status.",
            },
            {
                "box": cell_box(0, 10, 76, 22, pad=2),
                "badge": cell_pt(73, 20.5),
                "heading": "#TALKGROUP Roundtable Feed & Skip-Zone Relay",
                "desc": "Group messages separated from 1-to-1 chat; 1-hop relayed traffic shows (via <CALL>) badges.",
            },
            {
                "box": cell_box(77, 10, 139, 22, pad=2),
                "badge": cell_pt(136, 20.5),
                "heading": "FLAMP-Style Multicast Bulletins (<= 64 KiB, SHA-256)",
                "desc": "Tracks [have/total] blocks, missing-block fill requests, and auto-saved [SHA OK] bulletins.",
            },
            {
                "box": cell_box(0, 23, 139, 24, pad=2),
                "badge": cell_pt(136, 24.0),
                "heading": "Roundtable, Bulletin & Coordinated QSY Commands",
                "desc": "Run /join, /say, /relay, /bulletin req|fill|send|file (shown active) or /qsy-peer +5.",
            },
        ],
    )


if __name__ == "__main__":
    main()
