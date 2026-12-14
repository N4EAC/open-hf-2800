#!/usr/bin/env python3
"""Generate publication-grade annotated PNG screenshots for docs/16-gui-operator-guide.md.

Reads raw captured PNGs from /tmp/ohf_doc_shots/ (produced by `ohf-gui --capture-docs`)
and writes crisp numbered-callout annotated PNGs into docs/images/.
"""

from __future__ import annotations

from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

REPO_ROOT = Path(__file__).resolve().parents[2]
SRC_DIR = Path("/tmp/ohf_doc_shots")
OUT_DIR = REPO_ROOT / "docs" / "images"

# Dark SDR theme palette matching ohf-gui
BG_LEGEND = (14, 19, 28)
BORDER_COL = (48, 66, 90)
BADGE_FILL = (245, 166, 35)      # High-contrast warm amber badge
BADGE_RING = (16, 21, 30)
BADGE_TEXT = (14, 18, 26)
BOX_OUTLINE = (245, 178, 55, 220)
BOX_FILL = (245, 178, 55, 22)
TEXT_TITLE = (232, 240, 248)
TEXT_BODY = (176, 194, 214)


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = (
        [
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/noto/NotoSans-Bold.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
        ]
        if bold
        else [
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        ]
    )
    for p in candidates:
        if Path(p).is_file():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def draw_badge(draw: ImageDraw.ImageDraw, cx: int, cy: int, num: int, r: int = 16) -> None:
    font = load_font(18, bold=True)
    # Subtle outer halo
    draw.ellipse((cx - r - 3, cy - r - 3, cx + r + 3, cy + r + 3), fill=BADGE_RING)
    draw.ellipse((cx - r, cy - r, cx + r, cy + r), fill=BADGE_FILL, outline=(255, 232, 165), width=2)
    label = str(num)
    bbox = draw.textbbox((0, 0), label, font=font)
    tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
    draw.text((cx - tw / 2 - bbox[0], cy - th / 2 - bbox[1] - 1), label, font=font, fill=BADGE_TEXT)


def annotate_image(
    src_name: str,
    out_name: str,
    crop_h: int,
    title: str,
    callouts: list[dict],
) -> None:
    """Annotate one screenshot with translucent region highlights, numbered badges, and a legend panel."""
    base = Image.open(SRC_DIR / src_name).convert("RGBA")
    w, h = base.size
    crop_h = min(h, crop_h)
    base = base.crop((0, 0, w, crop_h))

    # Overlay translucent highlight boxes onto the screenshot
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
        draw_badge(cdraw, bx, by, idx, r=16)

    # Build clean 1-column full-width legend panel underneath (zero column collision or clipping!)
    f_title = load_font(19, bold=True)
    f_lbl = load_font(15, bold=True)
    f_desc = load_font(15, bold=False)

    row_h = 38
    pad_top = 48
    pad_bot = 16
    legend_h = pad_top + len(callouts) * row_h + pad_bot

    final = Image.new("RGB", (w, crop_h + legend_h), BG_LEGEND)
    final.paste(composed, (0, 0))
    fdraw = ImageDraw.Draw(final)

    # Divider line + legend title
    fdraw.line((0, crop_h, w, crop_h), fill=BORDER_COL, width=2)
    fdraw.text((22, crop_h + 13), title, font=f_title, fill=(105, 220, 245))

    for idx, c in enumerate(callouts, 1):
        x = 24
        y = crop_h + pad_top + (idx - 1) * row_h
        draw_badge(fdraw, x + 13, y + 14, idx, r=12)
        head_txt = c["heading"] + " — "
        fdraw.text((x + 34, y + 5), head_txt, font=f_lbl, fill=TEXT_TITLE)
        hb = fdraw.textbbox((0, 0), head_txt, font=f_lbl)
        hw = hb[2] - hb[0]
        fdraw.text((x + 34 + hw, y + 5), c["desc"], font=f_desc, fill=TEXT_BODY)

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    out_path = OUT_DIR / out_name
    final.save(out_path, optimize=True)
    print(f"Wrote {out_path} ({final.size[0]}x{final.size[1]}, {out_path.stat().st_size // 1024} KB)")


def main() -> None:
    # 1. Overview + Chat & Files (1250x1520)
    annotate_image(
        "01_chat_files.png",
        "gui_01_overview_chat_files.png",
        crop_h=1520,
        title="open-hf-2800 v0.5.2 Main Window — Top HUD, GPU RF Deck, Coord QSY, QSL Studio & Chat/Files",
        callouts=[
            {
                "box": (6, 4, 1244, 150),
                "badge": (1176, 62),
                "heading": "Top RF & Link HUD + Session Banner",
                "desc": "Callsign, daemon status, live CAT MHz, profile-aware QSY picker, TX Hold, Abort, TX CLEAN & Report.",
            },
            {
                "box": (8, 166, 892, 636),
                "badge": (780, 206),
                "heading": "Spectrum Scope, GPU Waterfall & Channel Health",
                "desc": "0-3.6 kHz passband, S1-S4 slots, floating callsign tags, FPS/Ref/Span & Doppler/Delay/QRN coaching.",
            },
            {
                "box": (900, 166, 1244, 576),
                "badge": (1216, 202),
                "heading": "Constellation, H(f) Sparkline & Audio Meters",
                "desc": "Post-EQ symbol cloud (SNR/EVM), 16-bin passband H(f) sparkline & live RX/TX RMS/peak dBFS bars.",
            },
            {
                "box": (8, 698, 1185, 818),
                "badge": (1216, 758),
                "target": (1185, 758),
                "heading": "Session, Auto-CQ & Fail-Safe Coordinated CAT QSY",
                "desc": "Peer/Gear/Disconnect/Abort, timed Auto-CQ, and Coord QSY (-5/+5/target/500 Hz) with atomic rollback.",
            },
            {
                "box": (8, 829, 812, 1456),
                "badge": (782, 864),
                "heading": "Preemptive UTF-8 Chat (URGENT Stream #1)",
                "desc": "Interactive messages jump ahead of active file transfers; press Enter to send.",
            },
            {
                "box": (822, 829, 1244, 1178),
                "badge": (1214, 1148),
                "heading": "Resumable Files, QSL Studio & Inbox",
                "desc": "Choose & Send File, Send QSL... card studio, SHA-256 check & one-click Open Inbox.",
            },
        ],
    )

    # 2. Rapid QSO (4-Slot)
    annotate_image(
        "02_rapid_qso.png",
        "gui_02_rapid_qso.png",
        crop_h=1140,
        title="Rapid QSO (4-Slot) — Simultaneous 500 Hz POTA / SOTA / Contest & Micro-Beacons",
        callouts=[
            {
                "box": (8, 698, 1150, 742),
                "badge": (1192, 720),
                "target": (1150, 720),
                "heading": "Active Slot & Micro-Beacon Controls",
                "desc": "Pick S1-S4 (500 Hz) or Wide (1500 Hz), or send a 0.45 s Wide / 3.14 s Narrow beacon.",
            },
            {
                "box": (8, 752, 1088, 834),
                "badge": (1132, 793),
                "target": (1088, 793),
                "heading": "QSO Exchange Macros & ADIF 3.1.4 Logger",
                "desc": "Work callsign, Grid, S/R reports, CQ / Reply / RRR 73 macros, custom burst & Log ADIF.",
            },
            {
                "box": (8, 846, 632, 1098),
                "badge": (600, 1068),
                "heading": "Heard Stations (Double-Click to Work)",
                "desc": "Double-click any row to fill Work, Grid, SNR, active slot & Peer in Chat/Files.",
            },
            {
                "box": (642, 846, 1244, 1118),
                "badge": (1214, 1088),
                "heading": "Live 4-Slot Activity Feed",
                "desc": "Real-time overheard CQs, QSOs & beacons across all slots; double-click callsigns here too.",
            },
        ],
    )

    # 3. Winlink / Pat & KISS TNC Bridges
    annotate_image(
        "03_winlink.png",
        "gui_03_winlink.png",
        crop_h=1300,
        title="TNC Bridges — VARA-HF Compatible Winlink / Pat (:8300/:8301) & KISS-over-TCP (:8100)",
        callouts=[
            {
                "box": (8, 753, 1218, 926),
                "badge": (1188, 790),
                "heading": "VARA-HF Compatible TCP TNC (:8300/:8301)",
                "desc": "Enable TNC shim and monitor live Pat/Winlink client state and in-flight B2F bytes.",
            },
            {
                "box": (20, 932, 608, 1116),
                "badge": (658, 1024),
                "target": (608, 1024),
                "heading": "Ready-to-Copy Pat Configuration",
                "desc": "Add this varahf block in `pat configure` (2750 Wide or 500 Narrow; keep ptt_ctrl: false).",
            },
            {
                "box": (8, 1142, 1244, 1276),
                "badge": (1214, 1176),
                "heading": "Optional KISS-over-TCP TNC (:8100)",
                "desc": "Bridge APRSISCE/32, PinPoint, YAAC, or BPQ32 KISS frames onto FEC-only Stream #12.",
            },
        ],
    )

    # 4. Setup & Calibration
    annotate_image(
        "04_setup.png",
        "gui_04_setup.png",
        crop_h=1520,
        title="Setup & Calibration — Identity, Auto-Join Talkgroups, Coord QSY, Bandplan Profile & Audio",
        callouts=[
            {
                "box": (14, 704, 1126, 986),
                "badge": (1176, 845),
                "target": (1126, 845),
                "heading": "1a. Station Identity, Daemon Mode & Mode Options",
                "desc": "Callsign (+SSID), Grid, Managed Local vs. Remote (LAN/Pi), Narrow/4-Slot RX & CW ID.",
            },
            {
                "box": (14, 990, 1126, 1106),
                "badge": (1176, 1048),
                "target": (1126, 1048),
                "heading": "1b. Auto-Join Talkgroups & Coordinated CAT QSY",
                "desc": "Default #GROUP subscriptions, same-band auto-accept (<= 25 kHz) & cross-band auto_bands.",
            },
            {
                "box": (14, 1110, 1126, 1258),
                "badge": (1176, 1184),
                "target": (1126, 1184),
                "heading": "1c. Country & Regional Bandplan Profile",
                "desc": "Select us-fcc / uk-rsgb / iaru-r1..r3, sync verified GitHub profiles, import or customize.",
            },
            {
                "box": (14, 1276, 1242, 1514),
                "badge": (1212, 1310),
                "heading": "2. USB-DATA Audio, BUSY & CAT/PTT (scroll for Steps 3–4)",
                "desc": "Name-based RX/TX audio pickers, BUSY Normal/Low + offset; scroll down for CAT/PTT & Calibration.",
            },
        ],
    )

    # 5. Roundtable (#TALKGROUP, 1-Hop Relay & FLAMP Multicast Bulletins)
    annotate_image(
        "05_roundtable.png",
        "gui_05_roundtable.png",
        crop_h=1445,
        title="Roundtable — Shared-Channel MAC, #TALKGROUP Nets, 1-Hop Relay & FLAMP Multicast Bulletins",
        callouts=[
            {
                "box": (8, 696, 1054, 742),
                "badge": (1096, 719),
                "target": (1054, 719),
                "heading": "Shared-Channel MAC (NAV / CSMA) & 1-Hop Relay",
                "desc": "Live Virtual Carrier Sense (NAV) status, attended 1-Hop Auto-Relay toggle & Relay Last button.",
            },
            {
                "box": (8, 752, 614, 1206),
                "badge": (582, 786),
                "heading": "#TALKGROUP Roundtable Chat & Skip-Zone Relay",
                "desc": "Join/leave #GROUP pills and chat on a shared channel; relayed messages show (via <CALL>) badges.",
            },
            {
                "box": (624, 752, 1244, 1022),
                "badge": (1212, 786),
                "heading": "FLAMP-Style Multicast Bulletin Composer (<= 64 KiB)",
                "desc": "Send zstd-compressed text or file bulletins to #GROUP or QST in numbered blocks (attended-only).",
            },
            {
                "box": (624, 1028, 1244, 1422),
                "badge": (1212, 1062),
                "heading": "Active & Received Bulletins + Missing-Block Fills",
                "desc": "Live [have/total] progress, Request Fills / Send Fills repair, SHA OK check & Rebroadcast All.",
            },
        ],
    )


if __name__ == "__main__":
    main()
