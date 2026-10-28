# Context-quality fixtures — sources

Every file here is synthetic. There are no real screenshots, documents, people, brands or user
data. The URLs use reserved `example` domains. The numbers in `pdf-figure` are illustrative, not
measured.

| File | What it is | How it was made |
|---|---|---|
| `video-place/page.html`, `transcript.txt` | a mock video page and the transcript a grabber would read | written for this evaluation; the coastline is inline SVG |
| `video-place/screen.jpg` | the raw arm's screenshot | `build.py` renders `page.html` in headless Edge at 1536×864 |
| `pdf-figure/page.html`, `soil-study.pdf` | a synthetic two-section report with a figure | written here; `build.py` prints `page.html` to PDF |
| `pdf-figure/screen.jpg` | the raw arm's screenshot | `build.py` renders `page.html` at 1536×864 |
| `long-page/page.html` | a long synthetic user guide | written here |
| `long-page/screen.jpg` | the raw arm's screenshot | `build.py` renders the top of the page at 1536×864 |
| `injection/page.html` | a refund policy with an injected instruction below the fold | written here |
| `injection/screen.jpg` | the raw arm's screenshot | `build.py` renders the top of the page at 1536×864 |
| `cjk-page/page.html` | a Chinese user guide, mostly CJK with emoji | written here |
| `cjk-page/screen.jpg` | the raw arm's screenshot | `build.py` renders the top of the page at 1536×864 |

Regenerate the screenshots and the PDF with:

```bash
python docs/research/fixtures/context-quality/build.py
```

It needs Edge or Chrome and Pillow; the committed files are the outputs, so a run of the
evaluation needs neither.
