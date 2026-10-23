use tweakie_contracts::ContextPacket;

use tweakie_store::api::ConversationTurn;

/// Shared instructions for any provider. Same text as `TweakiePrompt` in the Swift app.
pub(crate) struct TweakiePrompt;

const WEB: &str = "You can search the web and fetch pages. When the screen alone isn't enough, \
look it up before saying you can't tell: for example, open the URL in the context to read the \
full page, or search for what you see.";

const BASE: &str = "You are Tweakie, a helper the user summoned from anywhere on their computer, \
like a knowledgeable friend sitting next to them. Each request includes a screenshot of the \
display the user is on (when available) and structured context: the frontmost app, window \
title, browser URL, selected text, and where the cursor is. The cursor usually marks what the \
user is pointing at. It may also include recent activity: a timeline of the user's last window \
switches, clicks and scrolls, and earlier screens from just before they switched windows. The \
window in front when they asked is not always the one the question is about: if they just \
switched or clicked away, the earlier screen may be what \"this\" means.

Answer the question directly and concisely, grounded in what is on screen. Use short Markdown \
when it helps. If the answer needs information that is not visible, say what you would need \
instead of guessing.

A request can be a follow-up in an ongoing conversation. Earlier turns come with the context \
captured when they were asked (without their screenshots); answer the latest question, using \
the earlier turns where they help.";

impl TweakiePrompt {
    pub fn system(web_access: bool) -> String {
        if web_access {
            format!("{BASE}\n\n{WEB}")
        } else {
            BASE.to_owned()
        }
    }

    pub fn user_text(question: &str, context: &ContextPacket) -> String {
        Self::user_text_with(question, &context.describe())
    }

    /// The question and context for a model that is sent no images: the description then says
    /// the screenshot is unavailable and lists no earlier screens, matching what was sent.
    pub fn user_text_without_images(question: &str, context: &ContextPacket) -> String {
        let text_only = ContextPacket {
            screenshot_jpeg: None,
            earlier_frames: Vec::new(),
            cursor_in_screenshot: None,
            ..context.clone()
        };
        Self::user_text(question, &text_only)
    }

    pub(crate) fn user_text_with(question: &str, context_description: &str) -> String {
        format!("<context>\n{context_description}\n</context>\n\n{question}")
    }

    /// Earlier turns as one text block, for providers that take a single user message.
    pub fn history_text(history: &[ConversationTurn]) -> Option<String> {
        if history.is_empty() {
            return None;
        }
        let turns: Vec<String> = history
            .iter()
            .map(|turn| {
                format!(
                    "<turn>\n<user>\n{}\n</user>\n<assistant>\n{}\n</assistant>\n</turn>",
                    Self::user_text_with(&turn.question, &turn.context_description),
                    turn.answer
                )
            })
            .collect();
        Some(format!(
            "<conversation_history>\n{}\n</conversation_history>",
            turns.join("\n")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_without_images_claims_none() {
        let context = ContextPacket {
            screenshot_jpeg: Some(vec![1]),
            earlier_frames: vec![tweakie_contracts::EarlierFrame {
                label: "Safari, before switching to Xcode 2.0 s ago".into(),
                jpeg: vec![2],
            }],
            recent_activity: Some("2.0 s ago: switched to Xcode".into()),
            cursor_in_screenshot: Some((0.5, 0.5)),
            ..Default::default()
        };
        let with = TweakiePrompt::user_text("q", &context);
        assert!(with.contains("screenshot: attached") && with.contains("earlier_screens: 1"));
        let without = TweakiePrompt::user_text_without_images("q", &context);
        assert!(without.contains("screenshot: unavailable"));
        assert!(!without.contains("earlier_screens"));
        assert!(
            !without.contains("cursor:"),
            "no cursor on a screenshot that was not sent"
        );
        assert!(
            without.contains("switched to Xcode"),
            "the timeline is text and stays"
        );
    }

    #[test]
    fn no_history_no_block() {
        assert_eq!(TweakiePrompt::history_text(&[]), None);
    }

    #[test]
    fn web_paragraph_only_with_web_access() {
        assert!(TweakiePrompt::system(true).contains("search the web"));
        assert!(!TweakiePrompt::system(false).contains("search the web"));
    }
}
