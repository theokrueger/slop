//! Side questions answered from a snapshot of the current conversation.
//!
//! An aside gets the main thread's model-visible history and system prompt,
//! but no tools. Its answer is shown as a display-only chat item, so it never
//! becomes part of the main context.

use std::path::Path;

use anyhow::{Context, Result};

use crate::chat::ChatItem;
use crate::harness::history_messages;
use crate::providers::{self, ChatMessage, ModelChoice, RequestOptions, Usage};

/// Instructions wrapping the user's side question.
pub fn question_prompt(question: &str) -> String {
    format!(
        "# Aside\n\nThis is a side question about the conversation above, not a continuation of the main task: answer only this. You have no tools in this request, so answer from the conversation and your own knowledge. Be concise and direct — no plan, no preamble, no pretending you inspected or ran anything.\n\n{question}"
    )
}

#[derive(Debug)]
pub struct AsideAnswer {
    pub text: String,
    pub usage: Usage,
}

/// Ask a question with the current context but no tools.
pub fn ask(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    system_prompt: &str,
    thinking_level: &str,
    history: &[ChatItem],
    question: &str,
) -> Result<AsideAnswer> {
    let mut messages = history_messages(history, model);
    messages.push(ChatMessage::user(question_prompt(question)));
    let completion = providers::complete_with_options(
        data_dir,
        model,
        session_id,
        &messages,
        &[],
        RequestOptions::new(Some(system_prompt), thinking_level),
    )
    .context("aside request failed")?;
    anyhow::ensure!(
        completion.tool_calls.is_empty(),
        "aside attempted to call a tool"
    );
    anyhow::ensure!(
        !completion.text.trim().is_empty(),
        "aside returned an empty response"
    );
    Ok(AsideAnswer {
        text: completion.text,
        usage: completion.usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_prompt_marks_the_request_as_an_aside() {
        let prompt = question_prompt("why is this retried?");
        assert!(prompt.contains("# Aside"));
        assert!(prompt.contains("no tools"));
        assert!(prompt.contains("why is this retried?"));
    }
}
