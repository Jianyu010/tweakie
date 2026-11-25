"""Bilingual UI catalog check (scripts/ci_i18n.py)."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from scripts.ci_i18n import ROOT, check, main

TITLE = "settings.general.title"


def tree(
    tmp_path: Path,
    catalog: dict[str, str] | None = None,
    html: str | None = None,
    js: str | None = None,
    rust: str | None = None,
) -> Path:
    ui = tmp_path / "src" / "ui" / "ui"
    (ui / "i18n").mkdir(parents=True)
    page_html = html if html is not None else f'<p data-i18n="{TITLE}">General</p>'
    (ui / "page.html").write_text(page_html, encoding="utf-8")
    entries = {TITLE: "通用"} if catalog is None else catalog
    (ui / "i18n" / "zh-Hans.json").write_text(
        json.dumps(entries, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    if js is not None:
        (ui / "page.js").write_text(js, encoding="utf-8")
    if rust is not None:
        source = tmp_path / "src" / "ui" / "src"
        source.mkdir(parents=True)
        (source / "main.rs").write_text(rust, encoding="utf-8")
    return tmp_path


def errors(root: Path) -> list[str]:
    return check(root)


def test_the_repo_passes() -> None:
    assert check(ROOT) == []


def test_a_translated_page_passes(tmp_path: Path) -> None:
    assert errors(tree(tmp_path)) == []


def test_missing_translation_fails(tmp_path: Path) -> None:
    found = errors(tree(tmp_path, catalog={}))
    assert any("missing key settings.general.title" in e for e in found)


def test_orphan_translation_fails(tmp_path: Path) -> None:
    found = errors(tree(tmp_path, catalog={TITLE: "通用", "tray.quit": "退出 Tweakie"}))
    assert any("orphan key tray.quit" in e for e in found)


def test_placeholder_mismatch_fails(tmp_path: Path) -> None:
    root = tree(
        tmp_path,
        catalog={TITLE: "你好"},
        html='<p data-i18n="settings.general.title">Hello {name}</p>',
    )
    found = errors(root)
    assert any("drops placeholders ['name']" in e for e in found)


def test_an_extra_placeholder_fails(tmp_path: Path) -> None:
    root = tree(
        tmp_path,
        catalog={TITLE: "你好 {other}"},
        html='<p data-i18n="settings.general.title">Hello</p>',
    )
    assert any("adds placeholders ['other']" in e for e in errors(root))


def test_counted_noun_needs_the_count(tmp_path: Path) -> None:
    js = 'const n = 2; tn("panel.notes.button", n, "note", "notes");'
    rooted = tree(tmp_path, catalog={"panel.notes.button": "笔记"}, html="", js=js)
    assert any("drops placeholders ['count']" in e for e in errors(rooted))


def test_counted_noun_with_count_passes(tmp_path: Path) -> None:
    js = 'const n = 2; tn("panel.notes.button", n, "note", "notes");'
    rooted = tree(tmp_path, catalog={"panel.notes.button": "{count} 条笔记"}, html="", js=js)
    assert errors(rooted) == []


def test_rust_source_and_field_specs_are_read(tmp_path: Path) -> None:
    rust = (
        'fn f() { tr("tray.quit", "Quit Tweakie"); }\n'
        'const S: [FieldSpec; 1] = [FieldSpec {\n'
        '    label_key: "advanced.oneshot-tokens.label",\n'
        '    label: "Tokens per one-shot call",\n'
        '}];\n'
    )
    rooted = tree(
        tmp_path,
        catalog={
            TITLE: "通用",
            "tray.quit": "退出 Tweakie",
            "advanced.oneshot-tokens.label": "单次调用 token 上限",
        },
        rust=rust,
    )
    assert errors(rooted) == []


def test_file_like_literals_are_not_keys(tmp_path: Path) -> None:
    rooted = tree(tmp_path, js='const page = "settings.html"; const app = "com.apple.mail";')
    assert errors(rooted) == []


def test_unkeyed_text_fails(tmp_path: Path) -> None:
    rooted = tree(tmp_path, catalog={}, html="<p>Hello there</p>")
    assert any("visible text is not keyed: 'Hello there'" in e for e in errors(rooted))


def test_brand_and_symbols_are_allowed(tmp_path: Path) -> None:
    rooted = tree(tmp_path, catalog={}, html="<p>Tweakie</p><button>×</button>")
    assert errors(rooted) == []


def test_an_unkeyed_visible_attribute_fails(tmp_path: Path) -> None:
    rooted = tree(tmp_path, catalog={}, html='<button title="Dismiss">×</button>')
    assert any(
        'visible attribute is not keyed: <button title="Dismiss">' in e for e in errors(rooted)
    )


def test_a_keyed_visible_attribute_passes(tmp_path: Path) -> None:
    html = '<button title="Dismiss" data-i18n-title="bubble.dismiss-btn.title">×</button>'
    rooted = tree(
        tmp_path,
        catalog={"bubble.dismiss-btn.title": "关闭气泡"},
        html=html,
    )
    assert errors(rooted) == []


def test_technical_attributes_are_allowed(tmp_path: Path) -> None:
    html = '<input placeholder="https://api.example.com"><button title="Tweakie">×</button>'
    rooted = tree(tmp_path, catalog={}, html=html)
    assert errors(rooted) == []


def test_unkeyed_js_visible_literal_fails(tmp_path: Path) -> None:
    js = 'const el = {}; el.textContent = "Clear history";'
    rooted = tree(tmp_path, catalog={}, js=js)
    assert any("visible text is not keyed: 'Clear history'" in e for e in errors(rooted))


def test_unkeyed_js_set_attribute_fails(tmp_path: Path) -> None:
    js = 'const el = {}; el.setAttribute("title", "Open settings");'
    rooted = tree(tmp_path, catalog={}, js=js)
    assert any("visible text is not keyed: 'Open settings'" in e for e in errors(rooted))


def test_object_assign_visible_literal_fails(tmp_path: Path) -> None:
    js = 'const el = {}; Object.assign(el, { textContent: "Clear history" });'
    rooted = tree(tmp_path, catalog={}, js=js)
    assert any("visible text is not keyed: 'Clear history'" in e for e in errors(rooted))


def test_a_keyed_ternary_inside_t_passes(tmp_path: Path) -> None:
    js = (
        'el.title = t(mac ? "panel.new-btn.title-mac" : "panel.new-btn.title-other", '
        'mac ? "New conversation (⌘N)" : "New conversation (Ctrl+N)");'
    )
    catalog = {
        TITLE: "通用",
        "panel.new-btn.title-mac": "新对话（⌘N）",
        "panel.new-btn.title-other": "新对话（Ctrl+N）",
    }
    rooted = tree(tmp_path, catalog=catalog, js=js)
    assert errors(rooted) == []


def test_a_mixed_conditional_fails(tmp_path: Path) -> None:
    js = 'el.textContent = busy ? t("panel.stop", "Stop") : "Send";'
    rooted = tree(tmp_path, catalog={TITLE: "通用", "panel.stop": "停止"}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_a_mixed_conditional_on_the_true_branch_fails(tmp_path: Path) -> None:
    js = 'el.textContent = busy ? "Stop" : t("panel.send", "Send");'
    rooted = tree(tmp_path, catalog={TITLE: "通用", "panel.send": "发送"}, js=js)
    assert any("visible text is not keyed: 'Stop'" in e for e in errors(rooted))


def test_a_multiline_conditional_fails(tmp_path: Path) -> None:
    js = 'el.textContent = busy\n  ? "Stop"\n  : "Send";'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    found = errors(rooted)
    assert any("visible text is not keyed: 'Stop'" in e for e in found)
    assert any("visible text is not keyed: 'Send'" in e for e in found)


def test_a_conditional_set_attribute_fails(tmp_path: Path) -> None:
    js = 'el.setAttribute("title", busy ? "Stop" : "Send");'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Stop'" in e for e in errors(rooted))


def test_a_parenthesized_conditional_fails(tmp_path: Path) -> None:
    js = 'el.textContent = (busy ? "Stop" : "Send");'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    found = errors(rooted)
    assert any("visible text is not keyed: 'Stop'" in e for e in found)
    assert any("visible text is not keyed: 'Send'" in e for e in found)


def test_a_parenthesized_set_attribute_conditional_fails(tmp_path: Path) -> None:
    js = 'el.setAttribute("title", (busy ? "Stop" : "Send"));'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_a_condition_literal_is_not_visible_copy(tmp_path: Path) -> None:
    js = (
        'el.textContent = call.mode === "proactive" ? '
        't("panel.proactive", "Proactive") : t("panel.ask", "Ask");'
    )
    catalog = {TITLE: "通用", "panel.proactive": "主动", "panel.ask": "询问"}
    rooted = tree(tmp_path, catalog=catalog, js=js)
    assert errors(rooted) == []


def test_a_nullish_default_literal_fails(tmp_path: Path) -> None:
    js = 'el.textContent = state.title ?? "Untitled";'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Untitled'" in e for e in errors(rooted))


def test_a_concatenated_literal_fails(tmp_path: Path) -> None:
    js = 'el.title = prefix + "Send";'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_a_grouped_literal_fails(tmp_path: Path) -> None:
    js = 'el.textContent = ("Send");'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_a_literal_passed_to_a_call_is_not_painted_copy(tmp_path: Path) -> None:
    js = 'el.textContent = format(state, "long");'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert errors(rooted) == []


def test_an_unkeyed_suffix_after_a_translation_call_fails(tmp_path: Path) -> None:
    js = 'el.title = t("panel.general", "General") + " (beta)";'
    rooted = tree(tmp_path, catalog={TITLE: "通用", "panel.general": "通用"}, js=js)
    assert any("visible text is not keyed: '(beta)'" in e for e in errors(rooted))


def test_a_nullish_default_inside_a_conditional_fails(tmp_path: Path) -> None:
    js = 'el.textContent = busy ? state.label ?? "Stop" : "Send";'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    found = errors(rooted)
    assert any("visible text is not keyed: 'Stop'" in e for e in found)
    assert any("visible text is not keyed: 'Send'" in e for e in found)


def test_a_nested_conditional_keeps_the_branch_prefix(tmp_path: Path) -> None:
    js = 'el.title = busy ? "Stop " + (wait ? "soon" : "now") : "Close";'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    found = errors(rooted)
    for text in ("Stop", "soon", "now", "Close"):
        assert any(f"visible text is not keyed: {text!r}" in e for e in found), text


def test_counted_noun_backtick_source_is_compared(tmp_path: Path) -> None:
    js = 'tn("settings.usage.calls", n, `${n} call`, `${n} calls`);'
    rooted = tree(
        tmp_path,
        html="",
        catalog={"settings.usage.calls": "{count} 次调用"},
        js=js,
    )
    assert errors(rooted) == []


def test_counted_noun_divergent_sources_fail(tmp_path: Path) -> None:
    js = (
        'tn("settings.usage.calls", n, `${n} call`, `${n} calls`);\n'
        'tn("settings.usage.calls", m, `${m} query`, `${m} queries`);'
    )
    rooted = tree(
        tmp_path,
        html="",
        catalog={"settings.usage.calls": "{count} 次调用"},
        js=js,
    )
    assert any("different English text" in e for e in errors(rooted))


def test_a_keyed_conditional_inside_set_attribute_passes(tmp_path: Path) -> None:
    js = 'el.setAttribute("title", t("panel.save-or-delete", cond ? "Delete" : "Save"));'
    rooted = tree(tmp_path, catalog={TITLE: "通用", "panel.save-or-delete": "删除或保存"}, js=js)
    assert errors(rooted) == []


def test_punctuation_in_a_branch_string_does_not_hide_the_other_branch(tmp_path: Path) -> None:
    cases = [
        'el.textContent = busy ? "Stop; wait" : "Send";',
        'Object.assign(el, { textContent: busy ? "Save, then close" : "Send" });',
        'el.setAttribute("title", busy ? "Close (Esc)" : "Send");',
    ]
    for index, js in enumerate(cases):
        rooted = tree(tmp_path / str(index), html="", catalog={}, js=js)
        assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted)), js


def test_a_plain_expression_branch_leaves_a_literal_to_check(tmp_path: Path) -> None:
    js = 'el.textContent = busy ? state.label : "Send";'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_a_plain_expression_then_branch_leaves_a_literal_to_check(tmp_path: Path) -> None:
    js = 'el.textContent = busy ? "Stop" : state.label;'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Stop'" in e for e in errors(rooted))


def test_a_plain_expression_property_branch_is_checked(tmp_path: Path) -> None:
    js = 'Object.assign(el, { textContent: busy ? state.label : "Send" });'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_a_plain_expression_set_attribute_branch_is_checked(tmp_path: Path) -> None:
    js = 'el.setAttribute("title", busy ? state.label : "Send");'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_a_keyed_call_in_a_conditional_branch_is_not_flagged(tmp_path: Path) -> None:
    js = 'el.textContent = busy ? t("panel.stop", cond ? "A" : "B") : "Send";'
    rooted = tree(tmp_path, catalog={TITLE: "通用", "panel.stop": "停止"}, js=js)
    found = errors(rooted)
    assert any("visible text is not keyed: 'Send'" in e for e in found)
    assert not any("visible text is not keyed: 'A'" in e for e in found)
    assert not any("visible text is not keyed: 'B'" in e for e in found)


def test_a_mixed_property_conditional_fails(tmp_path: Path) -> None:
    js = 'Object.assign(el, { textContent: cond ? t("panel.stop", "Stop") : "Send" });'
    rooted = tree(tmp_path, catalog={TITLE: "通用", "panel.stop": "停止"}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_a_mixed_set_attribute_conditional_fails(tmp_path: Path) -> None:
    js = 'el.setAttribute("title", cond ? t("panel.stop", "Stop") : "Send");'
    rooted = tree(tmp_path, catalog={TITLE: "通用", "panel.stop": "停止"}, js=js)
    assert any("visible text is not keyed: 'Send'" in e for e in errors(rooted))


def test_short_lowercase_copy_is_not_technical(tmp_path: Path) -> None:
    for index, text in enumerate(["done.", "auto-save", "sign-in"]):
        rooted = tree(tmp_path / str(index), html=f"<span>{text}</span>", catalog={})
        assert any("visible text is not keyed" in e for e in errors(rooted)), text


def test_technical_tokens_are_allowed(tmp_path: Path) -> None:
    js = (
        'el.textContent = "claude-opus-5-5";\n'
        'el.setAttribute("aria-label", "OPENAI_API_KEY");\n'
        'el.title = "settings.json";'
    )
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert errors(rooted) == []


def test_conditional_js_literal_fails(tmp_path: Path) -> None:
    js = 'const el = {}; el.textContent = busy ? "Stop" : "Send";'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    found = errors(rooted)
    assert any("visible text is not keyed: 'Stop'" in e for e in found)
    assert any("visible text is not keyed: 'Send'" in e for e in found)


def test_multiline_template_literal_fails(tmp_path: Path) -> None:
    js = 'const el = {}; el.title = `Open\nsettings`;'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert any("visible text is not keyed: 'Open settings'" in e for e in errors(rooted))


def test_a_brand_only_expression_passes(tmp_path: Path) -> None:
    js = 'el.textContent = persona ? `Tweakie · ${persona}` : "Tweakie";'
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert errors(rooted) == []


def test_a_template_of_data_is_not_copy(tmp_path: Path) -> None:
    js = "const el = {}; el.textContent = `${label} · ${id}`;"
    rooted = tree(tmp_path, html="", catalog={}, js=js)
    assert errors(rooted) == []


def test_numeric_and_url_text_nodes_are_allowed(tmp_path: Path) -> None:
    rooted = tree(tmp_path, html="<p>42</p><p>https://example.com</p>", catalog={})
    assert errors(rooted) == []


def test_different_english_for_one_key_fails(tmp_path: Path) -> None:
    js = 't("settings.general.title", "Preferences");'
    rooted = tree(tmp_path, js=js)
    assert any("different English text" in e for e in errors(rooted))


def test_same_english_for_one_key_passes(tmp_path: Path) -> None:
    js = 't("settings.general.title", "General");'
    rooted = tree(tmp_path, js=js)
    assert errors(rooted) == []


def test_translated_js_assignment_passes(tmp_path: Path) -> None:
    js = 'const el = {}; el.textContent = t("panel.clear", "Clear history");'
    rooted = tree(tmp_path, catalog={TITLE: "通用", "panel.clear": "清除历史"}, js=js)
    assert errors(rooted) == []


def test_attribute_source_is_checked(tmp_path: Path) -> None:
    html = '<button data-i18n-title="panel.close-btn.title" title="Close {key}"></button>'
    rooted = tree(tmp_path, catalog={"panel.close-btn.title": "关闭"}, html=html)
    assert any("drops placeholders ['key']" in e for e in errors(rooted))


def test_empty_translation_fails(tmp_path: Path) -> None:
    rooted = tree(tmp_path, catalog={TITLE: "  "})
    assert any(f"{TITLE} is empty" in e for e in errors(rooted))


def test_duplicate_catalog_key_fails(tmp_path: Path) -> None:
    rooted = tree(tmp_path)
    (rooted / "src" / "ui" / "ui" / "i18n" / "zh-Hans.json").write_text(
        '{ "settings.general.title": "通用", "settings.general.title": "通用" }',
        encoding="utf-8",
    )
    assert any("duplicate key settings.general.title" in e for e in errors(rooted))


def test_a_key_outside_the_namespaces_fails(tmp_path: Path) -> None:
    rooted = tree(tmp_path, catalog={TITLE: "通用", "tray.quit": "退出", "com.apple.mail": "x"})
    assert any("outside the interface namespaces" in e for e in errors(rooted))


@pytest.mark.parametrize(("passes", "exit_code"), [(True, 0), (False, 1)])
def test_main_reports_the_tree(
    tmp_path: Path, capsys: pytest.CaptureFixture, passes: bool, exit_code: int
) -> None:
    rooted = tree(tmp_path, catalog={TITLE: "通用"} if passes else {})
    assert main(["--root", str(rooted)]) == exit_code
    output = capsys.readouterr()
    if passes:
        assert "1 keys" in output.out
    else:
        assert "missing key" in output.err
