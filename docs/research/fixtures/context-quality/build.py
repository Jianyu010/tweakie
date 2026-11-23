"""Render the context-quality fixtures with a local Chromium (Edge or Chrome).

Each scenario's `page.html` becomes the raw arm's `screen.jpg` at 1536x864, each
`earlier-*.html` becomes the matching earlier-frame JPEG the fixture history names, and
`pdf-figure/page.html` additionally becomes `soil-study.pdf`. The committed outputs are what
the evaluation reads; run this only when a page changes.

Needs: Edge or Chrome, and Pillow. Standard library otherwise. Python 3.8+.
"""

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parent
WIDTH, HEIGHT = 1536, 864
BROWSERS = [
    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    shutil.which("google-chrome"),
    shutil.which("chromium"),
    shutil.which("msedge"),
]


def browser() -> str:
    for candidate in BROWSERS:
        if candidate and Path(candidate).is_file():
            return candidate
    raise SystemExit("no Edge or Chrome found; pass one with CHROMIUM=/path/to/browser")


def run(browser_path: str, page: Path, out: Path, pdf: bool) -> None:
    profile = tempfile.mkdtemp(prefix="tweakie-fixture-")
    try:
        flags = [
            browser_path,
            "--headless=new",
            "--disable-gpu",
            "--hide-scrollbars",
            "--force-device-scale-factor=1",
            "--run-all-compositor-stages-before-draw",
            "--virtual-time-budget=2000",
            f"--user-data-dir={profile}",
        ]
        if pdf:
            flags += ["--no-pdf-header-footer", f"--print-to-pdf={out}"]
        else:
            flags += [
                f"--window-size={WIDTH},{HEIGHT}",
                f"--screenshot={out}",
            ]
        flags.append(page.as_uri())
        # A headless Chromium prints noise to stderr even when it succeeds.
        subprocess.run(flags, check=False, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=120)
    finally:
        shutil.rmtree(profile, ignore_errors=True)
    if not out.is_file() or out.stat().st_size == 0:
        raise SystemExit(f"{out} was not written")


def shoot(browser_path: str, page: Path, jpg: Path) -> None:
    png = jpg.with_suffix(".png")
    run(browser_path, page, png, pdf=False)
    with Image.open(png) as image:
        image.convert("RGB").save(jpg, "JPEG", quality=85, optimize=True)
    png.unlink()


def main() -> int:
    browser_path = os.environ.get("CHROMIUM") or browser()
    print(f"browser: {browser_path}")
    for page in sorted(ROOT.glob("*/page.html")):
        scenario = page.parent
        jpg = scenario / "screen.jpg"
        shoot(browser_path, page, jpg)
        print(f"{scenario.name}: {jpg.relative_to(ROOT)} ({jpg.stat().st_size // 1024} KB)")
        if scenario.name == "pdf-figure":
            pdf = scenario / "soil-study.pdf"
            run(browser_path, page, pdf, pdf=True)
            print(f"{scenario.name}: {pdf.relative_to(ROOT)} ({pdf.stat().st_size // 1024} KB)")
    # The seconds-ago screens a fixture's history names, rendered the same way.
    for page in sorted(ROOT.glob("*/earlier-*.html")):
        jpg = page.with_suffix(".jpg")
        shoot(browser_path, page, jpg)
        print(f"{page.parent.name}: {jpg.relative_to(ROOT)} ({jpg.stat().st_size // 1024} KB)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
