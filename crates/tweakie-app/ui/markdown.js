// @ts-check
// Inline-only Markdown (code, bold, italic, link text), whitespace preserved by CSS. Same scope
// as the Swift panel's `.inlineOnlyPreservingWhitespace`. Input is escaped first, so answers
// can never inject markup.

/** @param {string} text */
function escapeHtml(text) {
  return text.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
}

/** @param {string} text */
function inlineMarkdown(text) {
  return escapeHtml(text)
    .split(/(`[^`\n]+`)/)
    .map((part) => {
      if (/^`[^`\n]+`$/.test(part)) return `<code>${part.slice(1, -1)}</code>`;
      return part
        .replace(/\*\*([^*\n]+)\*\*/g, "<strong>$1</strong>")
        .replace(/(^|[^*\w])\*([^*\n]+)\*(?!\w)/g, "$1<em>$2</em>")
        .replace(/\[([^\]\n]+)\]\([^)\s]+\)/g, "<u>$1</u>");
    })
    .join("");
}
