//! Backend adapters: one per agent Tweakie can ask. Codex and a generic MCP client come later
//! (#50).

pub(crate) mod anthropic;
pub(crate) mod claude_code;
pub(crate) mod openai;
pub(crate) mod tool_text;
