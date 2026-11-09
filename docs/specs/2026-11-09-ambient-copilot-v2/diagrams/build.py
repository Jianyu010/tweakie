#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
Build architecture diagrams for ambient-copilot-v2.

One layout spec per diagram -> two outputs:
  <name>.drawio   deliverable, editable in draw.io, structurally validated
  <name>.png      preview rendered with Pillow (same geometry, same text)

Run:  python build.py            # build all
      python build.py 04         # build diagrams whose file name starts with 04

Design notes
- Every vertex is a direct child of layer `1` with ABSOLUTE coordinates.
  Containers are plain boxes drawn first; nothing is nested. This removes the
  relative-coordinate class of draw.io bugs entirely.
- Colours encode maturity, matching the docs:
    done    green   实装
    partial amber   部分实装
    stub    red     仅 facade（返回 Unsupported）
    planned orange  计划/新建（虚线）
    band    grey    分层容器
    port    blue    端口/契约
"""

from __future__ import annotations

import math
import sys
import textwrap
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field, replace
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

HERE = Path(__file__).resolve().parent

# ---------------------------------------------------------------- style tables

# fill, stroke, font colour, dashed
PALETTE = {
    "done":    ("#d5e8d4", "#82b366", "#1a3d1a", False),
    "partial": ("#fff2cc", "#d6b656", "#5c4400", False),
    "stub":    ("#f8cecc", "#b85450", "#6b1a17", False),
    "planned": ("#ffe6cc", "#d79b00", "#7a4a00", True),
    "band":    ("#f7f7f7", "#9a9a9a", "#333333", False),
    "port":    ("#dae8fc", "#6c8ebf", "#123a5c", False),
    "note":    ("#ffffff", "#b3b3b3", "#444444", True),
    "ctx":     ("#e1d5e7", "#9673a6", "#3d2a47", False),
}

# CJK font candidates, regular and bold, tried in order per OS. A missing font is a hard
# error: Pillow's default font has no CJK glyphs, so falling back would silently render blank
# labels and measure the wrong widths.
FONT_CANDIDATES = {
    "win32": [
        (r"C:\Windows\Fonts\msyh.ttc", r"C:\Windows\Fonts\msyhbd.ttc"),
        (r"C:\Windows\Fonts\simhei.ttf", r"C:\Windows\Fonts\simhei.ttf"),
    ],
    "darwin": [
        ("/System/Library/Fonts/PingFang.ttc", "/System/Library/Fonts/PingFang.ttc"),
        ("/System/Library/Fonts/STHeiti Medium.ttc", "/System/Library/Fonts/STHeiti Medium.ttc"),
        ("/System/Library/Fonts/Hiragino Sans GB.ttc", "/System/Library/Fonts/Hiragino Sans GB.ttc"),
    ],
    "linux": [
        ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
         "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc"),
        ("/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
         "/usr/share/fonts/truetype/noto/NotoSansCJK-Bold.ttc"),
        ("/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
         "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Bold.otf"),
    ],
}

# Vertical room reserved for the diagram title (required by the draw.io validator,
# which looks for a `text;` + `fontSize=18` vertex at the top of the page).
TITLE_H = 46


@dataclass
class Box:
    id: str
    x: int
    y: int
    w: int
    h: int
    title: str
    kind: str = "done"          # key into PALETTE
    sub: str = ""               # second line, smaller
    align: str = "center"
    fs: int = 13
    bold: bool = False


@dataclass
class Edge:
    src: str
    dst: str
    label: str = ""
    style: str = "solid"        # solid | dashed
    arrow: str = "block"        # block | open | none
    ldy: int = 0                # label offset in diagram units (to separate paired edges)


@dataclass
class Diagram:
    slug: str
    title: str
    w: int
    h: int
    boxes: list[Box] = field(default_factory=list)
    edges: list[Edge] = field(default_factory=list)
    legend: bool = True


# ---------------------------------------------------------------- text helpers

def _font(size: int, bold: bool = False):
    candidates = FONT_CANDIDATES.get(sys.platform, FONT_CANDIDATES["linux"])
    for reg, bold_path in candidates:
        path = bold_path if bold else reg
        if not Path(path).exists():
            continue
        try:
            return ImageFont.truetype(path, size)
        except OSError:
            continue
    raise SystemExit(
        f"no CJK font found for {sys.platform}; tried: "
        + ", ".join(bold_path if bold else reg for reg, bold_path in candidates)
    )


def _tokens(text: str) -> list[str]:
    """Split into wrap units: one CJK char = one unit, an ASCII run = one unit."""
    out, buf = [], ""
    for ch in text:
        if ord(ch) < 128 and ch not in " \t":
            buf += ch
        else:
            if buf:
                out.append(buf)
                buf = ""
            out.append(ch)
    if buf:
        out.append(buf)
    return out


def wrap(text: str, font, max_w: int) -> list[str]:
    lines: list[str] = []
    for para in text.split("\n"):
        cur = ""
        for tok in _tokens(para):
            trial = cur + tok
            if font.getlength(trial) <= max_w or not cur:
                cur = trial
            else:
                lines.append(cur.rstrip())
                cur = "" if tok == " " else tok
        lines.append(cur.rstrip())
    return lines


def draw_text_block(dr, box: Box, pad: int = 8):
    fill = PALETTE[box.kind][2]
    cx = box.x + box.w / 2
    cy = box.y + box.h / 2

    main_size = box.fs
    sub_size = max(9, box.fs - 3)
    main_f = _font(main_size, box.bold)
    sub_f = _font(sub_size, False)

    max_w = box.w - 2 * pad
    main_lines = wrap(box.title, main_f, max_w) if box.title else []
    sub_lines = wrap(box.sub, sub_f, max_w) if box.sub else []

    lh_main = main_size + 3
    lh_sub = sub_size + 3
    total = len(main_lines) * lh_main + len(sub_lines) * lh_sub
    y = cy - total / 2

    for ln in main_lines:
        dr.text((cx, y), ln, font=main_f, fill=fill, anchor="ma")
        y += lh_main
    for ln in sub_lines:
        dr.text((cx, y), ln, font=sub_f, fill="#555555", anchor="ma")
        y += lh_sub


# ---------------------------------------------------------------- PNG renderer

def render_png(d: Diagram, out: Path, scale: int = 2):
    OY = TITLE_H
    boxes = [replace(b, y=b.y + OY) for b in d.boxes]
    W, H = d.w, d.h + OY
    img = Image.new("RGB", (W * scale, H * scale), "white")
    dr = ImageDraw.Draw(img)
    dr.fontmode = "L"  # crisper text

    def S(v):
        return v * scale

    # title
    tf = _font(20 * scale, True)
    dr.text((S(24), S(16)), d.title, font=tf, fill="#111111", anchor="la")

    by_id = {b.id: b for b in boxes}

    # containers first, then nodes
    order = [b for b in boxes if b.kind == "band"] + \
            [b for b in boxes if b.kind != "band"]

    for b in order:
        fill, stroke, _, dashed = PALETTE[b.kind]
        r = 10 if b.kind != "band" else 14
        x0, y0, x1, y1 = S(b.x), S(b.y), S(b.x + b.w), S(b.y + b.h)
        if dashed:
            _dashed_round_rect(dr, (x0, y0, x1, y1), r, fill, stroke, 2 * scale, 6 * scale)
        else:
            dr.rounded_rectangle((x0, y0, x1, y1), radius=r, fill=fill,
                                 outline=stroke, width=2 * scale)
        # draw.io-like double border for containers
        if b.kind == "band":
            dr.rounded_rectangle((x0 + 3 * scale, y0 + 3 * scale, x1 - 3 * scale, y1 - 3 * scale),
                                 radius=max(4, r - 4), outline=stroke, width=1 * scale)

    for b in order:
        if b.kind == "band":
            # band label: top-left, small caps look
            f = _font(12 * scale, True)
            dr.text((S(b.x + 12), S(b.y + 8)), b.title, font=f, fill="#444444", anchor="la")
            if b.sub:
                f2 = _font(10 * scale, False)
                dr.text((S(b.x + b.w - 12), S(b.y + 9)), b.sub, font=f2,
                        fill="#777777", anchor="ra")
        else:
            draw_text_block_scaled(dr, b, scale)

    # edges on top
    for e in d.edges:
        a, b = by_id.get(e.src), by_id.get(e.dst)
        if not a or not b:
            continue
        p0 = _anchor_point(a, b)
        p1 = _anchor_point(b, a)
        _draw_edge(dr, (S(p0[0]), S(p0[1])), (S(p1[0]), S(p1[1])), e, scale)

    if d.legend:
        _draw_legend(dr, W, H, scale)

    img = img.resize((W, H), Image.LANCZOS)
    img.save(out, "PNG")
    print(f"  png   {out.name}")


def draw_text_block_scaled(dr, b: Box, scale: int):
    fill = PALETTE[b.kind][2]
    cx = (b.x + b.w / 2) * scale
    cy = (b.y + b.h / 2) * scale
    pad = 8 * scale

    main_size = b.fs * scale
    sub_size = max(9, b.fs - 3) * scale
    main_f = _font(main_size, b.bold)
    sub_f = _font(sub_size, False)

    max_w = b.w * scale - 2 * pad
    main_lines = wrap(b.title, main_f, max_w) if b.title else []
    sub_lines = wrap(b.sub, sub_f, max_w) if b.sub else []

    lh_main = main_size + 4 * scale
    lh_sub = sub_size + 3 * scale
    total = len(main_lines) * lh_main + len(sub_lines) * lh_sub
    y = cy - total / 2

    for ln in main_lines:
        dr.text((cx, y), ln, font=main_f, fill=fill, anchor="ma")
        y += lh_main
    for ln in sub_lines:
        dr.text((cx, y), ln, font=sub_f, fill="#555555", anchor="ma")
        y += lh_sub


def _dashed_round_rect(dr, rect, radius, fill, outline, width, dash):
    x0, y0, x1, y1 = rect
    dr.rounded_rectangle(rect, radius=radius, fill=fill)
    for (sx, sy, ex, ey) in [(x0, y0, x1, y0), (x1, y0, x1, y1),
                             (x1, y1, x0, y1), (x0, y1, x0, y0)]:
        _dashed_line(dr, (sx, sy), (ex, ey), outline, width, dash)


def _dashed_line(dr, p0, p1, colour, width, dash):
    x0, y0 = p0
    x1, y1 = p1
    dist = math.hypot(x1 - x0, y1 - y0)
    if dist == 0:
        return
    ux, uy = (x1 - x0) / dist, (y1 - y0) / dist
    step = dash * 2
    t = 0.0
    while t < dist:
        a = t
        b = min(t + dash, dist)
        dr.line([(x0 + ux * a, y0 + uy * a), (x0 + ux * b, y0 + uy * b)],
                fill=colour, width=width)
        t += step


def _anchor_point(box: Box, toward: Box):
    """Intersection of the line between centres with `box`'s border."""
    cx, cy = box.x + box.w / 2, box.y + box.h / 2
    tx, ty = toward.x + toward.w / 2, toward.y + toward.h / 2
    dx, dy = tx - cx, ty - cy
    if dx == 0 and dy == 0:
        return cx, cy
    hw, hh = box.w / 2, box.h / 2
    scale = min(hw / abs(dx) if dx else float("inf"),
                hh / abs(dy) if dy else float("inf"))
    return cx + dx * scale, cy + dy * scale


def _draw_edge(dr, p0, p1, e: Edge, scale: int):
    colour = "#4a4a4a"
    width = 2 * scale
    if e.style == "dashed":
        _dashed_line(dr, p0, p1, colour, width, 7 * scale)
    else:
        dr.line([p0, p1], fill=colour, width=width)

    if e.arrow == "none":
        pass
    else:
        _arrow_head(dr, p0, p1, colour, 10 * scale, filled=(e.arrow == "block"))

    if e.label:
        mx, my = (p0[0] + p1[0]) / 2, (p0[1] + p1[1]) / 2 + e.ldy * scale
        f = _font(11 * scale, False)
        bbox = dr.textbbox((0, 0), e.label, font=f)
        w, h = bbox[2] - bbox[0], bbox[3] - bbox[1]
        pad = 3 * scale
        dr.rectangle((mx - w / 2 - pad, my - h / 2 - pad,
                      mx + w / 2 + pad, my + h / 2 + pad), fill="white")
        dr.text((mx, my), e.label, font=f, fill="#333333", anchor="mm")


def _arrow_head(dr, p0, p1, colour, size, filled=True):
    ang = math.atan2(p1[1] - p0[1], p1[0] - p0[0])
    a = size
    left = (p1[0] - a * math.cos(ang - 0.38), p1[1] - a * math.sin(ang - 0.38))
    right = (p1[0] - a * math.cos(ang + 0.38), p1[1] - a * math.sin(ang + 0.38))
    if filled:
        dr.polygon([p1, left, right], fill=colour)
    else:
        dr.line([left, p1, right], fill=colour, width=2 * max(1, int(size / 8)))


def _draw_legend(dr, W: int, H: int, scale: int):
    items = [("done", "实装"), ("partial", "部分实装"), ("stub", "待实装（现为 facade）"),
             ("planned", "计划/新建"), ("port", "端口/契约")]
    f = _font(11 * scale, False)
    x = 24 * scale
    y = (H - 18) * scale
    dr.text((x, y - 5 * scale), "图例：", font=_font(11 * scale, True), fill="#333333", anchor="la")
    x += 50 * scale
    for kind, label in items:
        fill, stroke, _, dashed = PALETTE[kind]
        dr.rounded_rectangle((x, y - 8 * scale, x + 16 * scale, y + 6 * scale),
                             radius=3, fill=fill, outline=stroke, width=1 * scale)
        dr.text((x + 22 * scale, y), label, font=f, fill="#333333", anchor="lm")
        x += 22 * scale + f.getlength(label) + 22 * scale


# ---------------------------------------------------------------- drawio writer

def write_drawio(d: Diagram, out: Path):
    OY = TITLE_H
    mxfile = ET.Element("mxfile", {
        "host": "diagrams.build.py",
        "modified": "2026-11-09T00:00:00.000Z",
        "version": "26.0.0",
        "type": "device",
    })
    diagram = ET.SubElement(mxfile, "diagram", {"id": d.slug, "name": d.title[:60]})
    model = ET.SubElement(diagram, "mxGraphModel", {
        "dx": "1422", "dy": "762", "grid": "1", "gridSize": "10", "guides": "1",
        "tooltips": "1", "connect": "1", "arrows": "1", "fold": "1",
        "page": "1", "pageScale": "1",
        "pageWidth": str(d.w), "pageHeight": str(d.h + OY),
        "math": "0", "shadow": "0",
    })
    root = ET.SubElement(model, "root")
    ET.SubElement(root, "mxCell", {"id": "0"})
    ET.SubElement(root, "mxCell", {"id": "1", "parent": "0"})

    title = ET.SubElement(root, "mxCell", {
        "id": "title", "value": d.title,
        "style": ("text;html=1;align=left;verticalAlign=middle;fontSize=18;"
                  "fontStyle=1;fontColor=#111111;"),
        "vertex": "1", "parent": "1",
    })
    ET.SubElement(title, "mxGeometry", {
        "x": "20", "y": "8", "width": str(d.w - 40), "height": "30", "as": "geometry",
    })

    for b in d.boxes:
        fill, stroke, fontc, dashed = PALETTE[b.kind]
        style = (
            f"rounded=1;arcSize={14 if b.kind != 'band' else 8};whiteSpace=wrap;html=1;"
            f"fillColor={fill};strokeColor={stroke};fontColor={fontc};"
            f"fontSize={b.fs};fontStyle={1 if b.bold else 0};"
            f"align=center;verticalAlign=middle;spacing=6;"
        )
        if dashed:
            style += "dashed=1;dashPattern=8 4;"
        if b.kind == "band":
            style = (
                f"rounded=1;arcSize=8;whiteSpace=wrap;html=1;"
                f"fillColor={fill};strokeColor={stroke};fontColor={fontc};"
                f"fontSize=12;fontStyle=1;align=left;verticalAlign=top;spacing=10;"
                f"container=0;"
            )
        label = b.title if not b.sub else f"{b.title}\n{b.sub}"
        cell = ET.SubElement(root, "mxCell", {
            "id": b.id, "value": label, "style": style, "vertex": "1", "parent": "1",
        })
        ET.SubElement(cell, "mxGeometry", {
            "x": str(b.x), "y": str(b.y + OY), "width": str(b.w), "height": str(b.h),
            "as": "geometry",
        })

    for i, e in enumerate(d.edges):
        style = "edgeStyle=none;html=1;endArrow=" + (
            "block" if e.arrow == "block" else ("open" if e.arrow == "open" else "none")
        ) + ";endFill=" + ("1" if e.arrow == "block" else "0") + ";"
        if e.style == "dashed":
            style += "dashed=1;dashPattern=8 4;"
        style += "strokeColor=#4a4a4a;fontSize=10;labelBackgroundColor=#ffffff;"
        cell = ET.SubElement(root, "mxCell", {
            "id": f"e{i}", "value": e.label, "style": style,
            "edge": "1", "parent": "1", "source": e.src, "target": e.dst,
        })
        ET.SubElement(cell, "mxGeometry", {"relative": "1", "as": "geometry"})

    tree = ET.ElementTree(mxfile)
    ET.indent(tree, space="  ")
    tree.write(out, encoding="utf-8", xml_declaration=True)
    print(f"  drawio {out.name}")


# ---------------------------------------------------------------- diagram specs

def spec_as_is() -> Diagram:
    d = Diagram(
        slug="01-as-is-today",
        title="现状（as-is）：分层与成熟度 —— 观察是真的，行动是零",
        w=1500, h=730,
    )
    X0, GAP = 45, 20

    def band(bid, y, h, title, sub):
        d.boxes.append(Box(bid, 20, y, 1460, h, title, "band", sub))

    def row(y, h, items):
        x = X0
        for bid, w, name, kind, sub, *rest in items:
            fs = rest[0] if rest else 12
            d.boxes.append(Box(bid, x, y, w, h, name, kind, sub, fs=fs))
            x += w + GAP

    band("b5", 20, 96, "L5 边缘 Edge", "tweakie-app · probe · usecase · mcp-server")
    row(44, 56, [
        ("app", 420, "tweakie-app", "done", "1,939 行 · 托盘/热键/面板/Settings"),
        ("probe", 190, "tweakie-probe", "done", "326 行"),
        ("use2", 190, "tweakie-usecase", "done", "4,881 行"),
        ("mcp", 500, "tweakie-mcp-server", "planned", "未创建（spec 已列）"),
    ])

    band("b4", 132, 96, "L4 runtime", "tweakie-runtime")
    row(156, 56, [
        ("rt", 620, "tweakie-runtime", "partial", "3,360 行 · session/hunt/tails/diff"),
        ("rtgap", 680, "缺：AmbientRuntime · Router · Scheduler", "stub", "ambient 一行都没有"),
    ])

    band("b3", 244, 96, "L3 组件 components", "hunter · agent-bridge · tweaker · ambient")
    row(268, 56, [
        ("hunter", 370, "tweakie-hunter", "done", "3,875 行 · Quick lane + expand"),
        ("bridge", 320, "tweakie-agent-bridge", "done", "3,094 行 · provider 齐全"),
        ("tweaker", 320, "tweakie-tweaker", "stub", "119 行 · act → NotDone"),
        ("amb", 300, "tweakie-ambient", "planned", "新领域，不存在"),
    ])

    band("b2", 356, 106, "L2 能力 capabilities", "recorder · tools · inference · engines")
    row(382, 68, [
        ("rec", 330, "tweakie-recorder", "done", "3,752 行 · 双档帧+事件轨"),
        ("tools", 280, "tweakie-tools", "partial", "1,224 行 · 传感器/UI 树"),
        ("inf", 280, "tweakie-inference", "done", "1,116 行 · infer::<T>"),
        ("eng", 400, "tweakie-engines", "stub", "55 行 · invoke → NotDone"),
    ])

    band("b1", 478, 106, "L1 基础 foundation", "driver · guard · store")
    row(504, 68, [
        ("drv", 400, "tweakie-driver(+win/mac)", "partial", "7,301 行 · ui_tree 有 · perform 无"),
        ("guard", 290, "tweakie-guard", "stub", "52 行 · check 恒拒"),
        ("store", 290, "tweakie-store", "partial", "730 行 · history + cache"),
        ("plat", 330, "缺：COM / DOM / CDP / 语义动作", "stub", "—"),
    ])

    band("b0", 600, 96, "L0 共享 shared", "contracts · common")
    row(624, 56, [
        ("ctr", 400, "tweakie-contracts", "done", "1,248 行 · Evidence/Tier/Trust"),
        ("com", 290, "tweakie-common", "done", "122 行 · Cancel / 时钟"),
        ("warn", 660, "act 链路四层全空", "note",
         "tweaker → engines → guard → driver.perform 全部返回 Unsupported"),
    ])

    # no connectors: this is a maturity map, not a flow; the L0 note names the dead chain
    return d

def spec_to_be() -> Diagram:
    d = Diagram(
        slug="02-to-be-layers",
        title="目标架构（to-be）：六层、两条回路、一个内核",
        w=1500, h=980,
    )
    bands = [
        ("b5", 20, "L5 边缘 Edge", "唯一 UI 层 · 外部宿主"),
        ("b4", 175, "L4 runtime 编排内核", "两条回路共用"),
        ("b3", 330, "L3 组件 components", "四个领域组件"),
        ("b2", 480, "L2 能力 capabilities", "六类可插拔能力"),
        ("b1", 640, "L1 基础 foundation", "OS / 治理 / 存储"),
        ("b0", 800, "L0 共享 shared", "边界值类型与工具"),
    ]
    for bid, y, t, s in bands:
        d.boxes.append(Box(bid, 20, y, 1140, 140 if bid in ("b2", "b1") else 120, t, "band", s))

    # L5
    d.boxes.append(Box("app", 40, 60, 420, 66, "tweakie-app", "done",
                       "热键提问 · 热键命令 · 通知卡 · 回看 · 隐私中心", fs=12))
    d.boxes.append(Box("probe2", 480, 60, 200, 66, "tweakie-probe", "done", "探针", fs=12))
    d.boxes.append(Box("use2", 700, 60, 200, 66, "tweakie-usecase", "done", "用例", fs=12))
    d.boxes.append(Box("mcp2", 920, 60, 220, 66, "tweakie-mcp-server", "planned",
                       "只读对外 · 行动过 Guard", fs=12))
    # L4
    for i, (bid, t, s) in enumerate([
        ("sr", "SessionRuntime", "反应式：热键→快照→猎取→回答"),
        ("ar", "AmbientRuntime", "主动式：观察→理解→决策"),
        ("rtr", "Router", "事件/工具调用/提案路由"),
        ("sch", "Scheduler", "定时·debounce·冷却·背压"),
        ("pg", "PolicyGate", "读授权，注入各组件"),
        ("cr", "CompositionRoot", "唯一知道具体类型的地方"),
    ]):
        d.boxes.append(Box(bid, 40 + i * 185, 215, 170, 66, t, "done", s, fs=12))
    # L3
    for i, (bid, t, s, kind) in enumerate([
        ("h3", "tweakie-hunter", "只读猎取（已实装）", "done"),
        ("ab3", "tweakie-agent-bridge", "会话 + 工具暴露（扩）", "done"),
        ("tw3", "tweakie-tweaker", "计划·路由·placement·验证（待实装）", "stub"),
        ("am3", "tweakie-ambient", "episode/任务/机会/干预/提案（新）", "planned"),
    ]):
        d.boxes.append(Box(bid, 40 + i * 280, 370, 260, 76, t, kind, s, fs=12, bold=True))
    # L2
    l2 = [
        ("rc2", "tweakie-recorder", "双档帧+事件轨（不动）", "done"),
        ("tf2", "tweakie-tools", "传感器/UI树（扩）", "partial"),
        ("ar2", "tweakie-artifacts", "只读工件 A1–A4（新）", "planned"),
        ("rl2", "tweakie-rules", "确定性检测，纯函数（新）", "planned"),
        ("in2", "tweakie-inference", "infer::<T>（不动）", "done"),
        ("en2", "tweakie-engines", "UIA/MSAA/COM/DOM/输入 + 技能（待实装）", "stub"),
    ]
    for i, (bid, t, s, kind) in enumerate(l2):
        d.boxes.append(Box(bid, 40 + i * 185, 520, 170, 84, t, kind, s, fs=11))
    # L1
    for i, (bid, t, s, kind) in enumerate([
        ("dr1", "tweakie-driver(+win/mac)", "sense + act 原语（扩）", "partial"),
        ("gd1", "tweakie-guard", "grants/确认/预算/审计/租约（待实装）", "stub"),
        ("st1", "tweakie-store", "settings/episode/task/audit（扩）", "partial"),
    ]):
        d.boxes.append(Box(bid, 40 + i * 370, 680, 340, 84, t, kind, s, fs=12))
    # L0
    d.boxes.append(Box("ct0", 40, 840, 480, 76, "tweakie-contracts", "done",
                       "证据模型 + 场景/工件/信号/提案/动作/交付", fs=12))
    d.boxes.append(Box("cm0", 540, 840, 300, 76, "tweakie-common", "done", "Cancel · 时钟", fs=12))

    # cross-cutting governance band on the right
    d.boxes.append(Box("gov", 1180, 20, 300, 896,
                       "横切治理面\n\n穿过每一层，\n作用于每次读写与动作\n\n"
                       "Guard\nPrivacy / Consent\nAudit\nBudget\nTelemetry\n\n"
                       "法则：默认拒绝",
                       "ctx", "", fs=12))

    # no edges: the bands carry the layering; 02b and 03 carry the wiring

    return d


def spec_two_loops() -> Diagram:
    d = Diagram(
        slug="02b-two-loops",
        title="两条回路，一个内核：SessionRuntime 与 AmbientRuntime 互不调用",
        w=1420, h=760,
    )
    d.boxes += [
        Box("user", 60, 70, 240, 70, "用户", "ctx", "热键 / 选择 / 忽略 / 撤销", fs=13),
        Box("edge", 420, 70, 560, 70, "Edge Shell（唯一 UI）", "done",
            "面板 · 通知卡 · 托盘 · 回看 · 隐私中心", fs=13),
        Box("router", 560, 210, 280, 70, "Event Router", "port",
            "命令向下，事件向上", fs=13, bold=True),
        Box("sr", 180, 350, 380, 92, "SessionRuntime", "done",
            "反应式：用户发起\nbegin → capture → hunt → answer → save", fs=13),
        Box("ar", 840, 350, 380, 92, "AmbientRuntime", "planned",
            "主动式：系统发起\ntick → episode → signal → proposal", fs=13),
        Box("ports", 380, 530, 640, 70, "共享的 Ports / 能力层", "port",
            "同一套 ContextBundle · 同一套 Guard · 同一套 Engines", fs=13, bold=True),
        Box("cap", 380, 640, 640, 62, "Recorder · Artifacts · Rules · Tools · Inference · Engines",
            "done", "两条回路不各做一套", fs=12),
    ]
    d.edges += [
        Edge("user", "edge", "召唤/选择", "solid", "block"),
        Edge("edge", "router", "commands ↓", "solid", "block", ldy=-11),
        Edge("router", "sr", "", "solid", "block"),
        Edge("router", "ar", "", "solid", "block"),
        Edge("sr", "ports", "", "solid", "block"),
        Edge("ar", "ports", "", "solid", "block"),
        Edge("ports", "cap", "", "solid", "block"),
        Edge("ar", "router", "Proposal", "dashed", "open"),
        Edge("router", "edge", "events ↑", "dashed", "open", ldy=11),
    ]
    return d


def spec_crate_deps() -> Diagram:
    d = Diagram(
        slug="03-crate-deps",
        title="新 crate 的依赖面：三个新成员都把依赖压到最窄",
        w=1440, h=880,
    )
    d.boxes += [
        Box("band_amb", 30, 40, 660, 470, "tweakie-ambient（L3，新）", "band",
            "只依赖 contracts + common；12 个 port 全部由 runtime 注入"),
        Box("amb", 230, 88, 260, 92, "Ambient 领域组件", "planned",
            "episode · task · drift · opportunity\nintervention · proposal · feedback", fs=11),
        Box("p1", 60, 190, 140, 54, "ScenePort", "port", fs=11),
        Box("p2", 210, 190, 140, 54, "ArtifactPort", "port", fs=11),
        Box("p3", 360, 190, 140, 54, "ContextPort", "port", fs=11),
        Box("p4", 510, 190, 140, 54, "ModelPort", "port", fs=11),
        Box("p5", 60, 260, 140, 54, "RulePort", "port", fs=11),
        Box("p6", 210, 260, 140, 54, "ActionPort", "port", fs=11),
        Box("p7", 360, 260, 140, 54, "GuardPort", "port", fs=11),
        Box("p8", 510, 260, 140, 54, "SurfacePort", "port", fs=11),
        Box("p9", 60, 330, 140, 54, "MemoryPort", "port", fs=11),
        Box("p10", 210, 330, 140, 54, "ClockPort", "port", fs=11),
        Box("p11", 360, 330, 140, 54, "TelemetryPort", "port", fs=11),
        Box("p12", 510, 330, 140, 54, "ConversationPort", "port", fs=11),
        Box("ctr_a", 230, 420, 260, 54, "tweakie-contracts (L0)", "done", fs=11),

        Box("band_l2", 730, 40, 680, 470, "L2 新成员", "band", "依赖更窄：rules 连 driver 都不许依赖"),
        Box("art", 770, 100, 280, 80, "tweakie-artifacts", "planned",
            "只读工件 A1–A4\nread · changes · anchor", fs=11),
        Box("art_dep", 770, 210, 280, 64, "允许：contracts · common · driver", "note", "", fs=10),
        Box("art_no", 770, 290, 280, 88, "禁止：ambient · hunter · tweaker\nengines · app\n（无写句柄）",
            "note", "", fs=10),
        Box("rules", 1080, 100, 280, 80, "tweakie-rules", "planned",
            "确定性检测器\n纯函数，无 I/O", fs=11),
        Box("rules_dep", 1080, 210, 280, 64, "允许：contracts · common", "note", "", fs=10),
        Box("rules_no", 1080, 290, 280, 88, "禁止：任何 I/O · 平台 · 模型\n（可穷尽单测的前提）",
            "note", "", fs=10),

        Box("band_impl", 30, 540, 1380, 300, "12 个 port 的实现者（今天的状态）", "band",
            "10/12 有底座或可移植原型 → P0 可不等行动面"),
    ]
    impl = [
        ("i1", "ScenePort", "Recorder", "done", "实装"),
        ("i2", "ContextPort", "Hunter::hunt", "done", "实装"),
        ("i3", "ModelPort", "Inference::infer", "done", "实装"),
        ("i4", "ArtifactPort", "artifacts（新）", "planned", "Word 已由原型验证"),
        ("i5", "RulePort", "rules（新）", "planned", "纯函数"),
        ("i6", "MemoryPort", "store", "partial", "history+cache 有"),
        ("i7", "SurfacePort", "app 通知卡", "partial", "面板有，卡无"),
        ("i8", "ClockPort", "common/driver", "done", "实装"),
        ("i9", "TelemetryPort", "TraceEvent", "partial", "类型有，sink 无"),
        ("i10", "ConversationPort", "agent-bridge", "partial", "会话有，视图无"),
        ("i11", "ActionPort", "tweaker planner", "stub", "空"),
        ("i12", "GuardPort", "guard", "stub", "空"),
    ]
    for idx, (bid, port, who, kind, note) in enumerate(impl):
        col, row = idx % 6, idx // 6
        d.boxes.append(Box(bid, 60 + col * 225, 600 + row * 108, 205, 88,
                          f"{port} ← {who}", kind, note, fs=10))

    d.boxes.append(Box("l2_note", 770, 396, 590, 60,
                       "共同点：都不依赖 ambient / hunter / tweaker / engines",
                       "note", "读写分 crate：写入在 engines，永远不在 artifacts", fs=11))
    return d


def spec_action_plane() -> Diagram:
    d = Diagram(
        slug="04-action-plane",
        title="动作面：语义动作 → 档链 → 回读验证（能不能后台是档级属性）",
        w=1500, h=900,
    )
    # left column: pipeline
    d.boxes.append(Box("lbl_pipe", 30, 40, 430, 40, "执行管线", "band", "六道闸，缺一不可"))
    steps = [
        ("s1", "Proposal（动作选项）", "用户从通知卡选一个具体动作", "done"),
        ("s2", "ActionPlan", "语义动作 + 锚点 + 前置 + verification + undo", "planned"),
        ("s3", "Guard.check(Plan)", "授权 · 确认 · 预算 · 输入闸（缺省拒绝）", "stub"),
        ("s4", "PlacementGate", "逐 step 判 Background/Visible/Foreground/RealInput", "planned"),
        ("s5", "Preflight", "目标身份 · 用户未输入 · UIPI · 反作弊", "planned"),
        ("s6", "EngineRouter + Executor", "按档链执行（后台优先）", "stub"),
        ("s7", "Verifier", "用不打断的通道回读 → Delivery 五态", "planned"),
        ("s8", "UndoLog + Audit + 结果卡", "改了什么 · 验证到什么程度 · 能否撤销", "planned"),
    ]
    for i, (bid, t, s, kind) in enumerate(steps):
        d.boxes.append(Box(bid, 30, 100 + i * 88, 430, 74, t, kind, s, fs=12,
                           bold=bid in ("s2", "s3", "s7")))

    d.boxes.append(Box("defer", 490, 340, 190, 74, "Deferred", "note",
                       "用户忙 / 目标切走\n过期丢弃，不抢占", fs=11))

    # right column: rungs
    d.boxes.append(Box("lbl_rung", 720, 40, 750, 40, "档链（ChainRung）", "band",
                       "未知取最坏；成功 N 次才降级"))
    rungs = [
        ("r1", "① 进程内 API", "COM · AppleScript · DOM/CDP · 配置文件", "Background", "done"),
        ("r2", "② 定向可访问性", "UIA Invoke/SetValue/Select/Toggle/Expand/Scroll · AXPress",
         "Background", "stub"),
        ("r3", "③ 旧式 MSAA 桥", "LegacyIAccessible.DoDefaultAction", "Background", "stub"),
        ("r4", "④ 可见性", "restore（不是 focus-window）", "Visible", "planned"),
        ("r5", "⑤ 前台", "SetFocus · 需激活的 provider · 菜单/对话框", "Foreground", "planned"),
        ("r6", "⑥ 全局输入", "SendInput/CGEvent · type · 物理点击拖拽", "RealInput", "planned"),
    ]
    for i, (bid, t, s, place, kind) in enumerate(rungs):
        d.boxes.append(Box(bid, 720, 100 + i * 88, 500, 74,
                           f"{t}   → {place}", kind, s, fs=12, bold=(bid == "r2")))
        d.boxes.append(Box(bid + "_p", 1240, 100 + i * 88, 230, 74, place, "ctx",
                           "打断等级 " + {"Background": "None", "Visible": "Brief",
                                          "Foreground": "Focus", "RealInput": "Focus/Blocking"}[place],
                           fs=11))


    d.boxes.append(Box("law", 720, 640, 750, 96,
                       "三条红线：set-value 写文本（不用 type）· restore 恢复窗口（不用 focus-window）· SetFocus 永远是 Foreground",
                       "note", "已由两套独立实现收敛（Tweakie 设计 + agent-desktop 实现）", fs=12))
    d.boxes.append(Box("deliv", 720, 756, 750, 96,
                       "Delivery 五态：NotDelivered · SatisfiedNoDelivery · Verified · Unverified · Unobserved",
                       "note", "Unverified / Unobserved 一律不得自动重试（法则 10）", fs=12))
    return d


def spec_roadmap() -> Diagram:
    d = Diagram(
        slug="05-roadmap",
        title="路线图：P-1 才是关键路径的起点（原 P0 缺前置地基）",
        w=1500, h=760,
    )
    d.boxes += [
        Box("pm1", 40, 90, 330, 150, "P-1 地基（1–2 周）", "stub",
            "元素身份 UiRef\nUIA pattern + MSAA 桥\nGuard 四闸 + 审计\n\n出口：headless invoke\n回读 Verified，零前台切换",
            fs=12, bold=True),
        Box("p0", 40, 300, 330, 150, "P0 只读 + 通知（2 周）", "planned",
            "artifacts（Word 读）\nrules\nambient 领域\n通知卡 + 影子模式\n\n出口：建议有证据/锚点/为什么现在",
            fs=12),
        Box("p1", 40, 510, 330, 150, "P1 建议质量（2–3 周）", "planned",
            "写作/邮件/浏览器只读判断\n注意力预算 + 反馈学习\n\n出口：黄金集 precision/recall 达标",
            fs=12),
        Box("p2", 470, 90, 330, 150, "P2 执行骨架（2–3 周）", "planned",
            "tweaker 实装\nPlacementGate + Lease\nDeferred 队列\nVerifier + UndoLog\n\n出口：延后/回读/撤销可用",
            fs=12, bold=True),
        Box("p3", 470, 300, 330, 150, "P3 适配器 + 技能（2–3 周）", "planned",
            "Word annotate_quote\n（移植 ambient-annotator）\n技能注册表\n第二个适配器\n\n出口：0 光标移动 · 0 重复批注",
            fs=12),
        Box("p4", 470, 510, 330, 150, "P4 编码教练（3–4 周）", "planned",
            "TaskContract + DriftDetector\nPromptRecipe\nChatArtifact\n\n出口：drift 黄金集达标",
            fs=12),
        Box("later", 900, 300, 300, 150, "后续：生态", "note",
            "tweakie-mcp-server\n只读对外 · 行动过 Guard\nmacOS AX 动作面\n评测集与回放",
            fs=12),
        Box("legend_note", 900, 90, 560, 150, "为什么 P-1 在最前", "band",
            "P-1 → P2 → P3 是唯一的关键路径。\nP0/P1 是独立支线，可与 P-1 并行，在 P2 汇合。\n\n"
            "原排期把 P0 当起点，是因为把三个空 facade 当成了实装；\n改正后，第一个可验证的事实是「一个 headless 动作」。",
            fs=12),
    ]
    d.edges += [
        Edge("pm1", "p2", "关键路径", "solid", "block"),
        Edge("p2", "p3", "", "solid", "block"),
        Edge("p3", "p4", "", "solid", "block"),
        Edge("p0", "p1", "", "solid", "block"),
        Edge("p3", "later", "", "dashed", "open"),
    ]
    return d


@dataclass
class SeqMsg:
    src: str
    dst: str
    label: str
    kind: str = "sync"          # sync | ret | self


@dataclass
class SeqDiagram:
    slug: str
    title: str
    actors: list[tuple[str, str, int]]   # (id, label, x centre)
    msgs: list[SeqMsg]
    w: int = 1500
    actor_w: int = 180


def spec_sequence() -> SeqDiagram:
    return SeqDiagram(
        slug="06-sequence-word-comment",
        title="时序：Word 写批注端到端 —— 后台、可验证、可撤销",
        actors=[
            ("u", "用户", 120),
            ("amb", "Ambient", 370),
            ("edge", "Edge · 通知卡", 620),
            ("rt", "Runtime", 870),
            ("tw", "Tweaker + Guard", 1120),
            ("eng", "Engines · COM", 1370),
        ],
        msgs=[
            SeqMsg("amb", "edge", "Intervention { why_now, 证据, 3 个具体选项 }"),
            SeqMsg("edge", "u", "通知卡：不抢焦点、不移动光标、可 Esc", "sync"),
            SeqMsg("u", "edge", "选「写批注」→ ProposalChoice"),
            SeqMsg("edge", "rt", "ProposalChoice"),
            SeqMsg("rt", "tw", "ActionPort.plan(intent) → ActionPlan"),
            SeqMsg("tw", "tw", "Guard.check(Plan)：授权 · 确认 · 预算", "self"),
            SeqMsg("tw", "eng", "Rung ①：placement = Background（COM）"),
            SeqMsg("eng", "eng", "STA worker：Find(quote) → Comments.Add", "self"),
            SeqMsg("eng", "tw", "回读 Scope / 正文 / 批注数 / 光标 / 前台", "ret"),
            SeqMsg("tw", "rt", "Done { rung: word-com, delivery: Verified }", "ret"),
            SeqMsg("rt", "edge", "结果卡：改了什么 · 验证程度 · 能否撤销", "ret"),
            SeqMsg("edge", "u", "可撤销；全过程 0 次前台切换、0 次指针移动", "ret"),
        ],
    )


def render_seq(d: SeqDiagram, out: Path, scale: int = 2):
    OY = TITLE_H
    top = 96 + OY
    actor_h = 56
    first_msg = 210 + OY
    gap = 58
    H = first_msg + len(d.msgs) * gap + 60
    W = d.w
    img = Image.new("RGB", (W * scale, H * scale), "white")
    dr = ImageDraw.Draw(img)
    dr.fontmode = "L"

    def S(v):
        return v * scale

    dr.text((S(24), S(16)), d.title, font=_font(20 * scale, True), fill="#111111", anchor="la")

    xs = {aid: x for aid, _, x in d.actors}
    bottom = first_msg + len(d.msgs) * gap

    # lifelines
    for aid, label, x in d.actors:
        _dashed_line(dr, (S(x), S(top + actor_h)), (S(x), S(bottom)),
                     "#b0b0b0", 1 * scale, 6 * scale)

    # actor heads
    for aid, label, x in d.actors:
        fill, stroke, fontc, _ = PALETTE["port" if aid != "u" else "ctx"]
        x0, y0 = S(x - d.actor_w / 2), S(top)
        x1, y1 = S(x + d.actor_w / 2), S(top + actor_h)
        dr.rounded_rectangle((x0, y0, x1, y1), radius=8, fill=fill,
                             outline=stroke, width=2 * scale)
        dr.text(((x0 + x1) / 2, (y0 + y1) / 2), label,
                font=_font(12 * scale, True), fill=fontc, anchor="mm")

    # messages
    for i, m in enumerate(d.msgs):
        y = first_msg + i * gap
        xa, xb = xs[m.src], xs[m.dst]
        colour = "#2f4f6f" if m.kind != "ret" else "#6a6a6a"
        if m.kind == "self":
            x0 = S(xa)
            y0 = S(y)
            dr.line([(x0, y0), (x0 + 34 * scale, y0), (x0 + 34 * scale, y0 + 20 * scale),
                     (x0, y0 + 20 * scale)], fill=colour, width=2 * scale)
            _arrow_head(dr, (x0 + 34 * scale, y0 + 20 * scale), (x0, y0 + 20 * scale),
                        colour, 9 * scale)
            lf = _font(11 * scale)
            tw = dr.textlength(m.label, font=lf)
            if x0 + 46 * scale + tw > (W - 12) * scale:
                dr.text((x0 - 10 * scale, y0 + 6 * scale), m.label,
                        font=lf, fill="#333333", anchor="ra")
            else:
                dr.text((x0 + 46 * scale, y0 + 6 * scale), m.label,
                        font=lf, fill="#333333", anchor="la")
            continue

        p0, p1 = (S(xa), S(y)), (S(xb), S(y))
        if m.kind == "ret":
            _dashed_line(dr, p0, p1, colour, 2 * scale, 7 * scale)
        else:
            dr.line([p0, p1], fill=colour, width=2 * scale)
        _arrow_head(dr, p0, p1, colour, 10 * scale, filled=(m.kind != "ret"))

        mx = (p0[0] + p1[0]) / 2
        f = _font(11 * scale)
        bbox = dr.textbbox((0, 0), m.label, font=f)
        tw = bbox[2] - bbox[0]
        ty = (y - 16) * scale
        dr.rectangle((mx - tw / 2 - 4 * scale, ty - 9 * scale,
                      mx + tw / 2 + 4 * scale, ty + 9 * scale), fill="white")
        dr.text((mx, ty), m.label, font=f, fill="#222222", anchor="mm")

    img = img.resize((W, H), Image.LANCZOS)
    img.save(out, "PNG")
    print(f"  png   {out.name}")


def write_seq_drawio(d: SeqDiagram, out: Path):
    OY = TITLE_H
    H = 210 + len(d.msgs) * 58 + 70 + OY
    mxfile = ET.Element("mxfile", {"host": "diagrams.build.py",
                                   "modified": "2026-11-09T00:00:00.000Z",
                                   "version": "26.0.0", "type": "device"})
    diagram = ET.SubElement(mxfile, "diagram", {"id": d.slug, "name": d.title[:60]})
    model = ET.SubElement(diagram, "mxGraphModel", {
        "dx": "1422", "dy": "762", "grid": "1", "gridSize": "10", "guides": "1",
        "tooltips": "1", "connect": "1", "arrows": "1", "fold": "1", "page": "1",
        "pageScale": "1", "pageWidth": str(d.w), "pageHeight": str(H),
        "math": "0", "shadow": "0",
    })
    root = ET.SubElement(model, "root")
    ET.SubElement(root, "mxCell", {"id": "0"})
    ET.SubElement(root, "mxCell", {"id": "1", "parent": "0"})

    title = ET.SubElement(root, "mxCell", {
        "id": "title", "value": d.title,
        "style": ("text;html=1;align=left;verticalAlign=middle;fontSize=18;"
                  "fontStyle=1;fontColor=#111111;"),
        "vertex": "1", "parent": "1",
    })
    ET.SubElement(title, "mxGeometry", {
        "x": "20", "y": "8", "width": str(d.w - 40), "height": "30", "as": "geometry",
    })

    top, actor_h, first, gap = 96 + OY, 56, 210 + OY, 58
    bottom = first + len(d.msgs) * gap
    xs = {aid: x for aid, _, x in d.actors}

    for aid, label, x in d.actors:
        fill, stroke, fontc, _ = PALETTE["port" if aid != "u" else "ctx"]
        cell = ET.SubElement(root, "mxCell", {
            "id": f"a_{aid}", "value": label,
            "style": (f"rounded=1;whiteSpace=wrap;html=1;fillColor={fill};"
                      f"strokeColor={stroke};fontColor={fontc};fontSize=12;fontStyle=1;"),
            "vertex": "1", "parent": "1",
        })
        ET.SubElement(cell, "mxGeometry", {
            "x": str(x - d.actor_w // 2), "y": str(top),
            "width": str(d.actor_w), "height": str(actor_h), "as": "geometry",
        })
        life = ET.SubElement(root, "mxCell", {
            "id": f"l_{aid}", "value": "",
            "style": "endArrow=none;dashed=1;strokeColor=#b0b0b0;",
            "edge": "1", "parent": "1",
        })
        geo = ET.SubElement(life, "mxGeometry", {"relative": "1", "as": "geometry"})
        ET.SubElement(geo, "mxPoint", {"x": str(x), "y": str(top + actor_h), "as": "sourcePoint"})
        ET.SubElement(geo, "mxPoint", {"x": str(x), "y": str(bottom), "as": "targetPoint"})

    for i, m in enumerate(d.msgs):
        y = first + i * gap
        xa, xb = xs[m.src], xs[m.dst]
        if m.kind == "self":
            x0 = xa
            style = ("edgeStyle=none;html=1;endArrow=block;endFill=1;"
                     "strokeColor=#2f4f6f;exitX=1;exitY=0.25;entryX=1;entryY=0.75;")
            cell = ET.SubElement(root, "mxCell", {
                "id": f"m{i}", "value": m.label, "style": style,
                "edge": "1", "parent": "1", "source": f"a_{m.src}", "target": f"a_{m.src}",
            })
            ET.SubElement(cell, "mxGeometry", {"relative": "1", "as": "geometry"})
            continue
        style = ("endArrow=" + ("open" if m.kind == "ret" else "block") +
                 ";endFill=" + ("0" if m.kind == "ret" else "1") +
                 ";strokeColor=" + ("#6a6a6a" if m.kind == "ret" else "#2f4f6f") +
                 ";fontSize=11;labelBackgroundColor=#ffffff;")
        if m.kind == "ret":
            style += "dashed=1;dashPattern=8 4;"
        cell = ET.SubElement(root, "mxCell", {
            "id": f"m{i}", "value": m.label, "style": style,
            "edge": "1", "parent": "1",
        })
        geo = ET.SubElement(cell, "mxGeometry", {"relative": "1", "as": "geometry"})
        ET.SubElement(geo, "mxPoint", {"x": str(xa), "y": str(y), "as": "sourcePoint"})
        ET.SubElement(geo, "mxPoint", {"x": str(xb), "y": str(y), "as": "targetPoint"})

    tree = ET.ElementTree(mxfile)
    ET.indent(tree, space="  ")
    tree.write(out, encoding="utf-8", xml_declaration=True)
    print(f"  drawio {out.name}")


DIAGRAMS = [spec_as_is, spec_to_be, spec_two_loops, spec_crate_deps,
            spec_action_plane, spec_roadmap, spec_sequence]


def main() -> int:
    only = sys.argv[1] if len(sys.argv) > 1 else None
    built = []
    for make in DIAGRAMS:
        d = make()
        if only and not d.slug.startswith(only):
            continue
        print(f"[{d.slug}] {d.title}")
        if isinstance(d, SeqDiagram):
            write_seq_drawio(d, HERE / f"{d.slug}.drawio")
            render_seq(d, HERE / f"{d.slug}.png")
        else:
            write_drawio(d, HERE / f"{d.slug}.drawio")
            render_png(d, HERE / f"{d.slug}.png")
        built.append(d.slug)
    print(f"built {len(built)} diagram(s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
