"""Bilingual UI catalog check (issue #377). Standard library only.

English is the source language and lives inline in the pages and Rust code. Every user-facing
string carries a catalog key; the flat Simplified Chinese catalog
(``src/ui/ui/i18n/zh-Hans.json``) must translate every key and nothing else.

The check fails when:

- a keyed string has no catalog entry, or the catalog has a key no source uses;
- a placeholders in the English source and the Chinese value differ (``{name}``, and ``{count}``
  for counted nouns);
- two source sites define different English text for one key;
- a visible HTML text node or a non-empty `title`, `aria-label`, `placeholder` or `alt`
  attribute is neither keyed nor an allowed literal (the brand, symbols and URLs);
- a page script assigns a literal to visible text (`textContent`, `title`, …) instead of going
  through `t`/`tn`/`tf`;
- a catalog value is empty or the catalog repeats a key.

Run: ``python3 scripts/ci_i18n.py`` (``make i18n``; part of ``make check``).
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass, field
from html.parser import HTMLParser
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
UI = Path("src/ui/ui")
RUST = Path("src/ui/src")
CATALOG = Path("src/ui/ui/i18n/zh-Hans.json")

# Namespaces that hold interface copy. Filtering by prefix keeps bundle ids (`com.apple.mail`),
# file names (`rules.toml`, `settings.json`) and rule-file keys (`budgets.*`) out of the key set.
KEY_PREFIXES = (
    "avatar.",
    "bubble.",
    "panel.",
    "settings.",
    "usage.",
    "activation.",
    "error.",
    "claude.",
    "hotkey.",
    "tray.",
    "window.",
    "permission.",
    "agent.",
    "advanced.",
)
RULE_NOTE_PREFIX = "rules.note-"

# Text that is deliberately not translated: the brand and bare symbols.
UNKEYED_OK = {"Tweakie", "×", "●", "•", "·", "—", "–", "…"}

# `tn` always fills `{count}`. A key composed with a later `tf` may carry a fill name the
# fallback template hides inside `${...}`; list those explicitly.
TN_EXTRA = {"panel.details.hour": {"tokens"}}

ATTRIBUTES = {
    "data-i18n-title": "title",
    "data-i18n-aria-label": "aria-label",
    "data-i18n-placeholder": "placeholder",
    "data-i18n-alt": "alt",
}
# Attributes a user can read. One without its `data-i18n-*` counterpart ships English.
VISIBLE_ATTRIBUTES = tuple(ATTRIBUTES.values())

VOID = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"}
PLACEHOLDER = re.compile(r"\{(\w+)\}")


KEY_SHAPE = re.compile(r"^[a-z][a-z0-9_-]*(?:\.[a-z0-9_-]+)+$")
FILE_SUFFIXES = {"html", "htm", "json", "js", "toml", "exe", "md", "css", "svg", "png", "ico", "txt", "sh", "rs"}


def is_key(text: str) -> bool:
    """An interface-catalog key, not a file name or a rule-file key."""
    if text.rsplit(".", 1)[-1] in FILE_SUFFIXES or not KEY_SHAPE.match(text):
        return False
    return text.startswith(RULE_NOTE_PREFIX) or text.startswith(KEY_PREFIXES)


@dataclass
class Sources:
    """English source text per key, with the places each key appeared."""

    text: dict[str, list[str]] = field(default_factory=dict)
    where: dict[str, list[str]] = field(default_factory=dict)
    counted: set[str] = field(default_factory=set)

    def add(self, key: str, english: str | None, where: str) -> None:
        self.where.setdefault(key, []).append(where)
        if english is not None:
            self.text.setdefault(key, []).append(english)


def normalize(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip()


def is_unkeyed_copy(text: str) -> bool:
    """Whether unkeyed text is English copy that still needs a catalog key."""
    # A template literal's interpolations are data, not copy: only the static text counts.
    text = normalize(re.sub(r"\$\{[^}]*\}", "", text))
    # The brand stays English wherever it appears (`Tweakie · persona`).
    text = normalize(re.sub(r"\bTweakie\b", "", text))
    if not text or text in UNKEYED_OK:
        return False
    if "://" in text:
        return False
    # Technical data: model ids carry a digit, file names a known extension, and environment
    # variable names are uppercase with underscores. A plain lowercase or hyphenated word is
    # still interface copy (`done.`, `auto-save`, `sign-in`).
    if re.fullmatch(r"[a-z0-9][a-z0-9._/-]*", text) and re.search(r"\d", text):
        return False
    if re.fullmatch(
        r"[A-Za-z0-9._-]+\.(?:json|toml|md|html?|js|css|png|svg|txt|sh|rs|exe)", text
    ):
        return False
    if re.fullmatch(r"[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+", text):
        return False
    # Numbers, punctuation and symbols carry no words to translate.
    return re.search(r"[A-Za-z一-鿿]", text) is not None


class PageCollector(HTMLParser):
    """Collects data-i18n keys, their English text and attribute sources, and unkeyed text."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.sources = Sources()
        self.stack: list[dict] = []
        self.unkeyed: list[str] = []
        self.unkeyed_attributes: list[str] = []
        self.file = ""

    def _attributes(self, tag: str, attrs: list[tuple[str, str | None]]) -> dict[str, str | None]:
        attributes = dict(attrs)
        for data, source in ATTRIBUTES.items():
            key = attributes.get(data)
            if key is None:
                continue
            english = attributes.get(source)
            self.sources.add(
                key,
                normalize(english) if english is not None else None,
                f"{self.file}:<{tag} {data}>",
            )
        for source in VISIBLE_ATTRIBUTES:
            value = attributes.get(source)
            data = next(data for data, attr in ATTRIBUTES.items() if attr == source)
            if value is None or data in attributes:
                continue
            if is_unkeyed_copy(value):
                self.unkeyed_attributes.append(f'<{tag} {source}="{normalize(value)}">')
        return attributes

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        attributes = self._attributes(tag, attrs)
        if tag in VOID:
            return
        self.stack.append({"tag": tag, "key": attributes.get("data-i18n"), "parts": []})

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        self._attributes(tag, attrs)

    def handle_data(self, data: str) -> None:
        if any(frame["tag"] in {"script", "style", "title"} for frame in self.stack):
            return
        for frame in reversed(self.stack):
            if frame["key"] is not None:
                frame["parts"].append(data)
                return
        text = normalize(data)
        if is_unkeyed_copy(text):
            self.unkeyed.append(text)

    def handle_endtag(self, tag: str) -> None:
        index = next((i for i in range(len(self.stack) - 1, -1, -1) if self.stack[i]["tag"] == tag), None)
        if index is None:
            return
        frame = self.stack.pop(index)
        if frame["key"] is not None:
            self.sources.add(frame["key"], normalize("".join(frame["parts"])), f"{self.file}:<{tag}>")
        del self.stack[index:]

    def feed_file(self, path: Path) -> list[str]:
        self.file = path.name
        self.feed(path.read_text(encoding="utf-8"))
        self.close()
        return self.unkeyed


T_CALL = re.compile(r'\bt\(\s*"([^"]+)"\s*,\s*"((?:[^"\\]|\\.)*)"\s*,?\s*\)', re.S)
TN_KEY = re.compile(r'\btn\(\s*"([^"]+)"')
TN_CALL = re.compile(
    r'\btn\(\s*"([^"]+)"\s*,\s*[^,]+,\s*'
    r'(?:"((?:[^"\\]|\\.)*)"|\'((?:[^\'\\]|\\.)*)\'|`((?:[^`\\]|\\.)*)`)'
    r"\s*,\s*"
    r'(?:"((?:[^"\\]|\\.)*)"|\'((?:[^\'\\]|\\.)*)\'|`((?:[^`\\]|\\.)*)`)'
    r"\s*,?\s*\)",
    re.S,
)
PAIR = re.compile(r'\[\s*"([^"]+)"\s*,\s*"((?:[^"\\]|\\.)*)"\s*\]')
JS_LITERAL = re.compile(r'"([^"\n]+)"')
# A page script painting visible copy directly instead of going through `t`/`tn`/`tf`.
VISIBLE_SINK = r"textContent|innerText|innerHTML|title|placeholder|ariaLabel"
VISIBLE_LITERAL = r'(?:"([^"\n]*)"|\'([^\'\n]*)\'|`([^`]*)`)'
VISIBLE_ASSIGN = re.compile(rf'\.(?:{VISIBLE_SINK})\s*=\s*{VISIBLE_LITERAL}')
# The same sink written as an object property (`Object.assign(el, { textContent: "…" })`).
VISIBLE_PROPERTY = re.compile(rf'\b(?:{VISIBLE_SINK})\s*:\s*{VISIBLE_LITERAL}')
VISIBLE_SET_ATTRIBUTE = re.compile(
    r'\.setAttribute\(\s*"(?:title|aria-label|placeholder|alt)"\s*,\s*'
    + VISIBLE_LITERAL
    + r"\s*\)"
)
# Any conditional RHS — whichever branch holds the literal — is scanned literal by literal.
# The RHS extent comes from a quote-aware scan, so punctuation inside a branch string does not
# end it early. A literal inside `t`/`tn`/`tf` is translated and is skipped by position.
ASSIGN_SINK = re.compile(rf'\.(?:{VISIBLE_SINK})\s*=')
PROPERTY_SINK = re.compile(rf'\b(?:{VISIBLE_SINK})\s*:')
SET_ATTRIBUTE_SINK = re.compile(
    r'\.setAttribute\(\s*"(?:title|aria-label|placeholder|alt)"\s*,\s*'
)
LITERAL_TOKEN = re.compile(
    r'"((?:[^"\\]|\\.)*)"|\'((?:[^\\\']|\\.)*)\'|`((?:[^`\\]|\\.)*)`', re.S
)
CALL_OPEN = re.compile(r"\b[A-Za-z_$][A-Za-z0-9_$]*\s*\(")
RUST_LITERAL = re.compile(r'"([^"\n]+)"')
TR_CALL = re.compile(r'\btr\(\s*"([^"]+)"\s*,\s*"((?:[^"\\]|\\.)*)"', re.S)
TR_IN_CALL = re.compile(r'\btr_in\(\s*[^,]+,\s*"([^"]+)"\s*,\s*"((?:[^"\\]|\\.)*)"', re.S)
LABEL_SPEC = re.compile(r'label_key:\s*"([^"]+)"[^}]*?label:\s*"((?:[^"\\]|\\.)*)"', re.S)


def expression_end(body: str, start: int, stops: str) -> int:
    """The end of a JS expression, ignoring `stops` inside strings and nested parentheses."""
    depth = 0
    quote = ""
    i = start
    while i < len(body):
        char = body[i]
        if quote:
            if char == "\\":
                i += 2
                continue
            if char == quote:
                quote = ""
        elif char in "\"'`":
            quote = char
        elif char == "(":
            depth += 1
        elif char == ")":
            if depth == 0 and ")" in stops:
                return i
            depth -= 1
        elif depth == 0 and char in stops:
            return i
        i += 1
    return i


def is_ternary_question(expression: str, position: int) -> bool:
    """A `?` that starts a conditional, not `?.`, `??` (either `?`) or `??=`."""
    after = expression[position + 1 : position + 2]
    before = expression[position - 1 : position] if position else ""
    return after not in (".", "?") and before != "?"


def find_question(expression: str) -> tuple[int, int] | None:
    """The first `?` conditional at the shallowest nesting depth, strings ignored.

    Depth does not have to be zero: a grouped ternary (`(busy ? "Stop" : "Send")`) is still a
    conditional.
    """
    depth = 0
    quote = ""
    found: tuple[int, int] | None = None
    i = 0
    while i < len(expression):
        char = expression[i]
        if quote:
            if char == "\\":
                i += 2
                continue
            if char == quote:
                quote = ""
        elif char in "\"'`":
            quote = char
        elif char in "([{":
            depth += 1
        elif char in ")]}":
            depth = max(0, depth - 1)
        elif char == "?" and is_ternary_question(expression, i):
            if found is None or depth < found[1]:
                found = (i, depth)
                if depth == 0:
                    return found
        i += 1
    return found


def matching_colon(expression: str, question: int, depth_of: int) -> int | None:
    """The `:` that pairs with the `?` at `question`, skipping nested conditionals."""
    depth = depth_of
    nested = 0
    quote = ""
    i = question + 1
    while i < len(expression):
        char = expression[i]
        if quote:
            if char == "\\":
                i += 2
                continue
            if char == quote:
                quote = ""
        elif char in "\"'`":
            quote = char
        elif char in "([{":
            depth += 1
        elif char in ")]}":
            depth -= 1
        elif char == "?" and depth == depth_of and is_ternary_question(expression, i):
            nested += 1
        elif char == ":" and depth == depth_of:
            if nested:
                nested -= 1
            else:
                return i
        i += 1
    return None


def unmatched_opener(expression: str, position: int) -> int | None:
    """Index of the innermost `(`, `[` or `{` still open at `position`; strings ignored."""
    stack: list[int] = []
    quote = ""
    i = 0
    while i < position:
        char = expression[i]
        if quote:
            if char == "\\":
                i += 2
                continue
            if char == quote:
                quote = ""
        elif char in "\"'`":
            quote = char
        elif char in "([{":
            stack.append(i)
        elif char in ")]}" and stack:
            stack.pop()
        i += 1
    return stack[-1] if stack else None


def branch_segments(expression: str, offset: int = 0) -> list[tuple[int, str]] | None:
    """The value parts of a conditional, each with its offset in the whole expression.

    The condition of each `?` is excluded, so a data literal such as
    `call.mode === "proactive"` is not mistaken for visible copy. Only the text from the
    innermost open group to the `?` is the condition: a prefix such as `"Stop " + (` before a
    nested conditional is still copy. Returns None when the expression is not conditional.
    """
    question = find_question(expression)
    if question is None:
        return None
    position, depth = question
    colon = matching_colon(expression, position, depth)
    if colon is None:
        return None
    # At depth 0 the whole prefix is the condition; inside a group only that group's text is.
    opener = unmatched_opener(expression, position)
    prefix_end = opener if opener is not None else 0
    segments = [(offset, expression[:prefix_end])] if prefix_end else []
    true_start, false_start = position + 1, colon + 1
    true_branch = expression[true_start:colon]
    false_branch = expression[false_start:]
    segments += branch_segments(true_branch, offset + true_start) or [(offset + true_start, true_branch)]
    return segments + (
        branch_segments(false_branch, offset + false_start) or [(offset + false_start, false_branch)]
    )


def call_spans(body: str) -> list[tuple[int, int]]:
    """Character ranges of identifier calls, arguments included, strings respected.

    Literals inside a call are arguments, not directly painted copy; a `t`/`tn`/`tf` argument
    is translated and the others are data the call consumes.
    """
    spans: list[tuple[int, int]] = []
    for match in CALL_OPEN.finditer(body):
        opening = body.find("(", match.start())
        depth = 0
        quote = ""
        i = opening
        while i < len(body):
            char = body[i]
            if quote:
                if char == "\\":
                    i += 2
                    continue
                if char == quote:
                    quote = ""
            elif char in "\"'`":
                quote = char
            elif char == "(":
                depth += 1
            elif char == ")":
                depth -= 1
                if depth == 0:
                    spans.append((match.start(), i + 1))
                    break
            i += 1
    return spans


def collect_js(path: Path, sources: Sources) -> list[str]:
    """Adds keyed sources and returns visible literals the page painted without a key."""
    errors: list[str] = []
    body = path.read_text(encoding="utf-8")
    for key in JS_LITERAL.findall(body):
        if is_key(key):
            sources.add(key, None, f"{path.name}:key")
    for key in TN_KEY.findall(body):
        if is_key(key):
            sources.counted.add(key)
    for key, english in T_CALL.findall(body):
        if is_key(key):
            sources.add(key, english, f"{path.name}:t")
    for match in TN_CALL.finditer(body):
        key = match.group(1)
        if not is_key(key):
            continue
        one = next(group for group in match.groups()[1:4] if group is not None)
        many = next(group for group in match.groups()[4:7] if group is not None)
        # `${n}` is the same number under any variable name; compare the static words.
        one = normalize(re.sub(r"\$\{[^}]*\}", "", one))
        many = normalize(re.sub(r"\$\{[^}]*\}", "", many))
        sources.add(key, f"{one} / {many} {{count}}", f"{path.name}:tn")
    for key, english in PAIR.findall(body):
        if is_key(key):
            sources.add(key, english, f"{path.name}:map")
    for pattern in (VISIBLE_ASSIGN, VISIBLE_PROPERTY, VISIBLE_SET_ATTRIBUTE):
        for match in pattern.finditer(body):
            for literal in (group for group in match.groups() if group is not None):
                if is_unkeyed_copy(literal):
                    line = body.count("\n", 0, match.start()) + 1
                    errors.append(
                        f"{path.name}:{line}: visible text is not keyed: {normalize(literal)!r}"
                    )
    # Any other expression can still paint copy: a conditional, a concatenation, a nullish
    # default or a grouped literal. Literals inside a call are arguments, not painted directly.
    spans = call_spans(body)
    for pattern, stops in (
        (ASSIGN_SINK, ";"),
        (PROPERTY_SINK, ",}"),
        (SET_ATTRIBUTE_SINK, ")"),
    ):
        for match in pattern.finditer(body):
            base = match.end()
            end = expression_end(body, base, stops)
            rhs = body[base:end]
            # A translation call no longer hides the rest of the expression: its own arguments
            # are skipped by `call_spans`, and any unkeyed suffix outside it is still checked.
            segments = branch_segments(rhs) or [(0, rhs)]
            for offset, segment in segments:
                for literal_match in LITERAL_TOKEN.finditer(segment):
                    position = base + offset + literal_match.start()
                    # The sink's own call (`setAttribute(`, `Object.assign(`) encloses the RHS;
                    # only calls that begin inside the RHS own their literal arguments.
                    if any(start >= base and start <= position < stop for start, stop in spans):
                        continue
                    literal = next(group for group in literal_match.groups() if group is not None)
                    if is_key(literal):
                        continue
                    if is_unkeyed_copy(literal):
                        line = body.count("\n", 0, position) + 1
                        errors.append(
                            f"{path.name}:{line}: visible text is not keyed: {normalize(literal)!r}"
                        )
    # The direct patterns above already reported a leading literal; a fallback scan may meet it
    # again. One report per site is enough.
    return list(dict.fromkeys(errors))


def collect_rust(path: Path, sources: Sources) -> None:
    body = path.read_text(encoding="utf-8")
    for key in RUST_LITERAL.findall(body):
        if is_key(key):
            sources.add(key, None, f"{path.name}:key")
    for key, english in TR_CALL.findall(body) + TR_IN_CALL.findall(body):
        if is_key(key):
            sources.add(key, english, f"{path.name}:tr")
    for key, english in LABEL_SPEC.findall(body):
        if is_key(key):
            sources.add(key, english, f"{path.name}:field")


def load_catalog(path: Path) -> tuple[dict[str, str], list[str]]:
    duplicates: list[str] = []

    def hook(pairs: list[tuple[str, object]]) -> dict:
        seen: set[str] = set()
        for key, _ in pairs:
            if key in seen:
                duplicates.append(key)
            seen.add(key)
        return dict(pairs)

    with path.open(encoding="utf-8") as f:
        catalog = json.load(f, object_pairs_hook=hook)
    if not all(isinstance(value, str) for value in catalog.values()):
        raise ValueError("catalog values must be strings")
    return catalog, duplicates


def check(root: Path = ROOT) -> list[str]:
    ui, rust, catalog_path = root / UI, root / RUST, root / CATALOG
    errors: list[str] = []
    sources = Sources()

    for page in sorted(ui.glob("*.html")):
        collector = PageCollector()
        for text in collector.feed_file(page):
            errors.append(f"{page.name}: visible text is not keyed: {text!r}")
        for attribute in collector.unkeyed_attributes:
            errors.append(f"{page.name}: visible attribute is not keyed: {attribute}")
        for key, texts in collector.sources.text.items():
            for english in texts:
                sources.add(key, english, f"{page.name}:text")
        for key, places in collector.sources.where.items():
            for place in places:
                sources.add(key, None, place)

    for script in sorted(ui.glob("*.js")):
        errors.extend(collect_js(script, sources))
    for module in sorted(rust.glob("*.rs")):
        collect_rust(module, sources)

    try:
        catalog, duplicates = load_catalog(catalog_path)
    except (OSError, ValueError, json.JSONDecodeError) as error:
        return [f"{CATALOG}: {error}"]

    for key in duplicates:
        errors.append(f"{CATALOG}: duplicate key {key}")

    for key in sorted(set(catalog) - set(sources.where)):
        errors.append(f"{CATALOG}: orphan key {key} (no source uses it)")
    for key in sorted(set(sources.where) - set(catalog)):
        errors.append(f"{CATALOG}: missing key {key}")

    for key, texts in sources.text.items():
        distinct = sorted({normalize(text) for text in texts})
        if len(distinct) > 1:
            errors.append(f"{key}: different English text at its sources: {distinct}")

    for key, value in catalog.items():
        if not is_key(key):
            errors.append(f"{CATALOG}: key {key} is outside the interface namespaces")
        if not value.strip():
            errors.append(f"{CATALOG}: {key} is empty")
        if value != value.strip():
            errors.append(f"{CATALOG}: {key} has leading or trailing whitespace")
        found = set(PLACEHOLDER.findall(value))
        expected: set[str] = set()
        for english in sources.text.get(key, []):
            expected |= set(PLACEHOLDER.findall(english))
        if key in sources.counted:
            expected.add("count")
        allowed = expected | TN_EXTRA.get(key, set())
        missing = found - allowed
        extra = expected - found
        if missing:
            errors.append(f"{CATALOG}: {key} adds placeholders {sorted(missing)} not in the English source")
        if extra:
            errors.append(f"{CATALOG}: {key} drops placeholders {sorted(extra)} from the English source")

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args(argv)
    errors = check(args.root)
    for error in errors:
        print(f"i18n check: {error}", file=sys.stderr)
    if errors:
        return 1
    catalog, _ = load_catalog(args.root / CATALOG)
    print(f"i18n check: {len(catalog)} keys, every interface string keyed and translated")
    return 0


if __name__ == "__main__":
    sys.exit(main())
