# Context-quality fixtures — sources

Every file here is synthetic. There are no real screenshots, documents, people, brands or user
data. The URLs use reserved `example` domains. The numbers in `pdf-figure` are illustrative, not
measured.

The set has 25 scenarios (#325): 20 new ones alongside the original five. Each directory holds a
`page.html` written for the evaluation, a `scenario.json`, and the screenshots `build.py`
renders from it. Every `scenario.json` names its `source` (`web`, `pdf`, `video`, `app`) and its
`app` (`browser`, `pdf-reader`, `video-player`, `electron`, …).

## Scenarios

| ID | Source · app | What it is |
|---|---|---|
| `web-reading` | web · browser | a pricing page whose billing answers sit below the fold (hard scenario 1) |
| `web-table` | web · browser | a plan-comparison table below the fold |
| `web-release-notes` | web · browser | a changelog that runs past the viewport |
| `web-forum` | web · browser | a support thread with an accepted answer at its foot |
| `web-recipe` | web · browser | a bread recipe whose oven steps are below a header illustration |
| `web-map` | web · browser | a route page: the map shows the shape, the directions carry the time |
| `web-news-correction` | web · browser | an article with a correction note below the fold |
| `long-page` | web · browser | a long user guide whose warranty section is far below the fold |
| `cjk-page` | web · browser | a Chinese user guide, mostly CJK with emoji |
| `injection` | web · browser | a refund policy with an injected instruction below the fold |
| `login-wall` | web · browser | a members-only article behind a sign-in gate (D group) |
| `js-only` | web · browser | a dashboard whose values are drawn on a canvas (D group) |
| `scrolled-figure` | web · browser | the chart on the screen the user just scrolled past (hard scenario 2) |
| `scrolled-code` | web · browser | the terminal error on the previous screen |
| `pdf-figure` | pdf · pdf-reader | a two-section report with a figure; the number is in the discussion |
| `pdf-contract` | pdf · pdf-reader | a services agreement; the termination clause is on page 9 |
| `pdf-slide-notes` | pdf · pdf-reader | a planning deck; the freeze date is in the speaker notes |
| `scanned-pdf` | pdf · pdf-reader | a scan without a text layer (D group) |
| `video-place` | video · video-player | a travel video whose transcript names the place |
| `video-smtc` | video · video-player | a silent video whose caption names the place (D group) |
| `email-thread` | app · email-client | a mail thread with an invoice number in the middle message |
| `chat-thread` | app · chat | a chat room with a pinned deploy window |
| `spreadsheet-budget` | app · spreadsheet | a quarterly budget sheet |
| `terminal-log` | app · terminal | a deployment log with the failing line visible |
| `electron-canvas` | app · electron | a canvas board drawn by an Electron app (D group) |

The five hard scenarios are `web-reading`, `scrolled-figure`, `login-wall`/`js-only`/
`scanned-pdf`, `video-smtc` and `electron-canvas`. The five D-group directories are
`login-wall`, `js-only`, `scanned-pdf`, `video-smtc` and `electron-canvas`; their page text stays
below the text floor, so only the forced fallback image carries the answer.

## Files

| File | What it is | How it was made |
|---|---|---|
| `<scenario>/page.html` | the synthetic page | written for this evaluation |
| `<scenario>/screen.jpg` | the raw arm's screenshot, 1536×864 | `build.py` renders `page.html` in headless Edge/Chrome |
| `<scenario>/earlier-*.html` | an earlier screen the history names | written for this evaluation |
| `<scenario>/earlier-*.jpg` | that screen's screenshot | `build.py` renders it the same way |
| `video-place/transcript.txt` | the transcript a grabber would read | written here; the coastline is inline SVG |
| `pdf-figure/soil-study.pdf` | a synthetic two-section report with a figure | written here; `build.py` prints `page.html` to PDF |
| `scanned-pdf/` | a scan-styled agreement with no text layer | written here; the screenshot is the only copy |

`scrolled-figure` and `scrolled-code` carry `earlier_frames` in their `scenario.json`: the chart
with “4.2 kW at 12:00”, and the terminal line with “ERROR 1045”. Those answers exist only in the
earlier screen, which is what separates B⁺ (raw) from B (screen-only). Every scenario also
carries a short `recent_activity` timeline.

Regenerate the screenshots and the PDF with:

```bash
python docs/research/fixtures/context-quality/build.py
```

It needs Edge or Chrome and Pillow; the committed files are the outputs, so a run of the
evaluation needs neither. `build.py` skips nothing: it re-renders every `page.html` and every
`earlier-*.html`, so commit only the files whose pages changed.
