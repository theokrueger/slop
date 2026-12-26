//! Context compaction with a checkpoint model.
//!
//! Preparation picks a safe cut point in the already-compacted session
//! projection, summarizes only the messages that will be dropped, and stores
//! replay details (read/modified files) on the compaction entry.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::chat::ChatItem;
use crate::providers::{self, ChatMessage, Completion, ModelChoice, RequestOptions, Usage};

pub const RESERVE_TOKENS: u64 = 16_384;
pub const KEEP_RECENT_TOKENS: u64 = 20_000;

/// Token budget derived from the model's active and maximum context windows.
///
/// `active_window` is the model's normal working window (Codex's
/// `context_window`) and drives automatic compaction. `max_window` is an
/// optional hard ceiling (Codex's `max_context_window`): it clamps the active
/// window when present, is used when no active window is exposed, and bounds
/// how much history compaction may retain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionBudget {
    pub active_window: u64,
    pub max_window: Option<u64>,
    pub reserve_tokens: u64,
    pub trigger_tokens: u64,
    pub keep_recent_tokens: u64,
}

impl CompactionBudget {
    pub fn from_model(model: &ModelChoice) -> Option<Self> {
        let active_window = model.active_context_window()?;
        let max_window = model
            .context_ceiling()
            .map(|ceiling| ceiling.max(active_window));
        Some(Self::from_windows(active_window, max_window))
    }

    pub fn from_window(context_window: u64) -> Option<Self> {
        let context_window = (context_window > 0).then_some(context_window)?;
        Some(Self::from_windows(context_window, None))
    }

    fn from_windows(active_window: u64, max_window: Option<u64>) -> Self {
        // Small test or local-model windows should not be entirely consumed by
        // a fixed reserve; leave at least three quarters usable.
        let reserve_tokens = RESERVE_TOKENS.min(active_window / 4);
        let trigger_tokens = active_window.saturating_sub(reserve_tokens);
        // Keep recent history comfortably below the trigger so one compaction
        // produces a meaningful reduction. Normal model windows retain the
        // documented ~20k suffix.
        let keep_cap = trigger_tokens / 2;
        let keep_recent_tokens = KEEP_RECENT_TOKENS
            .min(max_window.unwrap_or(active_window))
            .min(keep_cap)
            .max(u64::from(trigger_tokens > 0));
        Self {
            active_window,
            max_window,
            reserve_tokens,
            trigger_tokens,
            keep_recent_tokens,
        }
    }

    /// Normal active-window threshold, evaluated only when a turn ends.
    pub fn should_compact(&self, used_tokens: u64) -> bool {
        used_tokens > self.trigger_tokens
    }

    /// Near-maximum threshold that may force compaction between tool rounds.
    /// Codex treats 95% of the model window as available input capacity.
    pub fn force_trigger_tokens(&self) -> u64 {
        let ceiling = self.max_window.unwrap_or(self.active_window);
        ceiling - ceiling.div_ceil(20)
    }

    pub fn should_force_compact(&self, used_tokens: u64) -> bool {
        used_tokens > self.force_trigger_tokens()
    }
}

const MAX_SUMMARY_TOOL_RESULT_CHARS: usize = 2_000;

pub const SUMMARIZATION_SYSTEM_PROMPT: &str = r#"You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.

Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary."#;

const SUMMARIZATION_PROMPT: &str = r#"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

const UPDATE_SUMMARIZATION_INSTRUCTIONS: &str = r#"Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]**: [Brief rationale] (preserve all previous, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

const UPDATE_SUMMARIZATION_PROMPT_PREFIX: &str = r#"The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

"#;

const TURN_PREFIX_SUMMARIZATION_PROMPT: &str = r#"The messages above are earlier context from an ongoing conversation. Later messages are stored separately and do not need to be reconstructed.

Create a concise checkpoint of the user's request and the progress shown above. This checkpoint will be placed before the later messages so the conversation can continue with the necessary context.

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]

Only summarize information explicitly present above. Do not infer or recreate later messages."#;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionDetails {
    #[serde(default)]
    pub read_files: Vec<String>,
    #[serde(default)]
    pub modified_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CompactionPreparation {
    pub first_kept_entry_id: String,
    pub messages_to_summarize: Vec<ChatItem>,
    pub turn_prefix_messages: Vec<ChatItem>,
    pub is_split_turn: bool,
    pub tokens_before: u64,
    pub previous_summary: Option<String>,
    pub details: CompactionDetails,
}

#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub summary: String,
    pub usage: Usage,
    pub details: CompactionDetails,
}

/// Run the summarization request(s) for a prepared compaction.
pub fn summarize(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    preparation: &CompactionPreparation,
    thinking_level: &str,
) -> Result<CompactionOutcome> {
    let mut usage = Usage::default();
    let summary = if preparation.is_split_turn && !preparation.turn_prefix_messages.is_empty() {
        let history = if preparation.messages_to_summarize.is_empty() {
            preparation
                .previous_summary
                .clone()
                .unwrap_or_else(|| "No prior history.".to_owned())
        } else {
            let completion = request_summary(
                data_dir,
                model,
                session_id,
                &history_prompt(
                    &preparation.messages_to_summarize,
                    preparation.previous_summary.as_deref(),
                ),
                thinking_level,
            )?;
            usage.add(completion.usage);
            completion.text
        };
        let prefix = request_summary(
            data_dir,
            model,
            session_id,
            &turn_prefix_prompt(&preparation.turn_prefix_messages),
            thinking_level,
        )?;
        usage.add(prefix.usage);
        format!(
            "{history}\n\n---\n\n**Turn Context (split turn):**\n\n{}",
            prefix.text
        )
    } else {
        let completion = request_summary(
            data_dir,
            model,
            session_id,
            &history_prompt(
                &preparation.messages_to_summarize,
                preparation.previous_summary.as_deref(),
            ),
            thinking_level,
        )?;
        usage.add(completion.usage);
        completion.text
    };

    let mut summary = summary.trim_end().to_owned();
    summary.push_str(&format_file_operations(&preparation.details));
    Ok(CompactionOutcome {
        summary,
        usage,
        details: preparation.details.clone(),
    })
}

fn request_summary(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    prompt: &str,
    thinking_level: &str,
) -> Result<Completion> {
    let completion = providers::complete_with_options(
        data_dir,
        model,
        session_id,
        &[ChatMessage::user(prompt)],
        &[],
        RequestOptions::new(Some(SUMMARIZATION_SYSTEM_PROMPT), thinking_level),
    )
    .context("summarization request failed")?;
    anyhow::ensure!(
        completion.tool_calls.is_empty(),
        "Summarization attempted to call a tool"
    );
    anyhow::ensure!(
        !completion.text.trim().is_empty(),
        "Summarization returned an empty response"
    );
    Ok(completion)
}

fn history_prompt(messages: &[ChatItem], previous_summary: Option<&str>) -> String {
    let mut prompt = format!(
        "<conversation>\n{}\n</conversation>\n\n",
        serialize_conversation(messages)
    );
    if let Some(previous) = previous_summary {
        prompt.push_str(&format!(
            "<previous-summary>\n{previous}\n</previous-summary>\n\n"
        ));
        prompt.push_str(UPDATE_SUMMARIZATION_PROMPT_PREFIX);
        prompt.push_str(UPDATE_SUMMARIZATION_INSTRUCTIONS);
    } else {
        prompt.push_str(SUMMARIZATION_PROMPT);
    }
    prompt
}

fn turn_prefix_prompt(messages: &[ChatItem]) -> String {
    format!(
        "# Conversation\n{}\n\n# Instructions\n{TURN_PREFIX_SUMMARIZATION_PROMPT}",
        serialize_conversation(messages)
    )
}

/// Serialize model-visible chat items for summarization. Thinking and
/// display-only system/error items are omitted, and tool results are truncated.
pub fn serialize_conversation(items: &[ChatItem]) -> String {
    let mut parts = Vec::new();
    for item in items {
        if item.is_tool_notice() {
            continue;
        }
        match item {
            ChatItem::User(text)
            | ChatItem::UserWithImages { text, .. }
            | ChatItem::Context(text) => {
                parts.push(format!("[User]: {text}"));
            }
            ChatItem::Assistant(text) => {
                if text.trim().is_empty() {
                    continue;
                }
                parts.push(format!("[Assistant]: {text}"));
            }
            ChatItem::ToolCall {
                name,
                arguments,
                result,
                is_error,
                ..
            } => {
                let args = format_tool_arguments(arguments);
                parts.push(format!("[Assistant tool calls]: {name}({args})"));
                if *is_error || !result.is_empty() {
                    let label = if *is_error {
                        "Tool error"
                    } else {
                        "Tool result"
                    };
                    parts.push(format!(
                        "[{label}]: {}",
                        truncate_for_summary(result, MAX_SUMMARY_TOOL_RESULT_CHARS)
                    ));
                }
            }
            ChatItem::Thinking(_)
            | ChatItem::System { .. }
            | ChatItem::Error { .. }
            | ChatItem::Command(_)
            | ChatItem::ToolCallStream { .. } => {}
        }
    }
    parts.join("\n\n")
}

fn format_tool_arguments(arguments: &str) -> String {
    let Ok(serde_json::Value::Object(object)) =
        serde_json::from_str::<serde_json::Value>(arguments)
    else {
        return arguments.to_owned();
    };
    object
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn truncate_for_summary(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let head = text.chars().take(max_chars).collect::<String>();
    format!(
        "{head}\n\n[... {} more characters truncated]",
        total - max_chars
    )
}

/// Build the read/modified file lists for the summary, preserving any lists
/// from the previous compaction.
pub fn file_operations(
    previous: Option<&CompactionDetails>,
    messages: &[ChatItem],
    turn_prefix: &[ChatItem],
) -> CompactionDetails {
    let mut read = BTreeSet::new();
    let mut written = BTreeSet::new();
    let mut edited = BTreeSet::new();
    if let Some(previous) = previous {
        read.extend(previous.read_files.iter().cloned());
        edited.extend(previous.modified_files.iter().cloned());
    }
    for item in messages.iter().chain(turn_prefix) {
        let ChatItem::ToolCall {
            name,
            arguments,
            is_error: false,
            ..
        } = item
        else {
            continue;
        };
        let Ok(serde_json::Value::Object(object)) =
            serde_json::from_str::<serde_json::Value>(arguments)
        else {
            continue;
        };
        let Some(path) = object.get("path").and_then(serde_json::Value::as_str) else {
            continue;
        };
        match name.as_str() {
            "read" => {
                read.insert(path.to_owned());
            }
            "write" => {
                written.insert(path.to_owned());
            }
            "edit" => {
                edited.insert(path.to_owned());
            }
            _ => {}
        }
    }
    let modified = written.union(&edited).cloned().collect::<BTreeSet<_>>();
    let read_only = read.difference(&modified).cloned().collect::<Vec<_>>();
    CompactionDetails {
        read_files: read_only,
        modified_files: modified.into_iter().collect(),
    }
}

fn format_file_operations(details: &CompactionDetails) -> String {
    let mut sections = Vec::new();
    if !details.read_files.is_empty() {
        sections.push(format!(
            "<read-files>\n{}\n</read-files>",
            details.read_files.join("\n")
        ));
    }
    if !details.modified_files.is_empty() {
        sections.push(format!(
            "<modified-files>\n{}\n</modified-files>",
            details.modified_files.join("\n")
        ));
    }
    if sections.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", sections.join("\n\n"))
    }
}

trait UsageExt {
    fn add(&mut self, other: Usage);
}

impl UsageExt for Usage {
    fn add(&mut self, other: Usage) {
        self.unclassified_tokens = self
            .unclassified_tokens
            .saturating_add(other.unclassified_tokens);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialization_omits_thinking() {
        let items = vec![
            ChatItem::User("do it".into()),
            ChatItem::Thinking(crate::chat::Thinking::new("secret")),
            ChatItem::Assistant("working".into()),
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call".into(),
                name: "bash".into(),
                arguments: r#"{"command":"ls"}"#.into(),
                result: "file".into(),
                is_error: false,
                timing: crate::chat::Timing::new(0, 0),
            },
        ];
        let text = serialize_conversation(&items);
        assert_eq!(
            text,
            "[User]: do it\n\n[Assistant]: working\n\n[Assistant tool calls]: bash(command=\"ls\")\n\n[Tool result]: file"
        );
        assert!(!text.contains("secret"));
    }

    #[test]
    fn prompts_include_previous_summary_and_turn_prefix_instructions() {
        let messages = vec![ChatItem::User("new work".into())];
        let first = history_prompt(&messages, None);
        assert!(first.starts_with("<conversation>\n[User]: new work\n</conversation>"));
        assert!(first.contains("Create a structured context checkpoint summary"));
        assert!(!first.contains("<previous-summary>"));

        let update = history_prompt(&messages, Some("old checkpoint"));
        assert!(update.contains("<previous-summary>\nold checkpoint\n</previous-summary>"));
        assert!(update.contains("Update the existing structured summary"));

        let prefix = turn_prefix_prompt(&messages);
        assert!(prefix.starts_with("# Conversation\n[User]: new work"));
        assert!(prefix.contains("## Original Request"));
        assert!(prefix.contains("Only summarize information explicitly present"));
    }

    #[test]
    fn file_operations_are_formatted_for_the_checkpoint() {
        let details = CompactionDetails {
            read_files: vec!["src/a.rs".into()],
            modified_files: vec!["src/b.rs".into()],
        };
        let text = format_file_operations(&details);
        assert!(text.contains("<read-files>\nsrc/a.rs\n</read-files>"));
        assert!(text.contains("<modified-files>\nsrc/b.rs\n</modified-files>"));
    }

    #[test]
    fn long_tool_results_are_truncated() {
        let text = "x".repeat(2_050);
        let truncated = truncate_for_summary(&text, 2_000);
        assert!(truncated.starts_with(&"x".repeat(2_000)));
        assert!(truncated.contains("50 more characters truncated"));
    }

    #[test]
    fn failed_tools_are_reported_as_errors_not_file_changes() {
        let items = [ChatItem::ToolCall {
            images: Vec::new(),
            id: "call".into(),
            name: "edit".into(),
            arguments: r#"{"path":"missing"}"#.into(),
            result: "not found".into(),
            is_error: true,
            timing: crate::chat::Timing::new(0, 0),
        }];
        assert!(serialize_conversation(&items).contains("[Tool error]: not found"));
        assert!(file_operations(None, &[], &items).modified_files.is_empty());
    }

    #[test]
    fn previous_file_lists_are_preserved_and_modified_wins() {
        let previous = CompactionDetails {
            read_files: vec!["old-read".into(), "same".into()],
            modified_files: vec!["old-edit".into()],
        };
        let messages = vec![
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call".into(),
                name: "read".into(),
                arguments: r#"{"path":"same"}"#.into(),
                result: String::new(),
                is_error: false,
                timing: crate::chat::Timing::new(0, 0),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call2".into(),
                name: "edit".into(),
                arguments: r#"{"path":"same"}"#.into(),
                result: String::new(),
                is_error: false,
                timing: crate::chat::Timing::new(0, 0),
            },
        ];
        let details = file_operations(Some(&previous), &messages, &[]);
        assert_eq!(details.read_files, ["old-read"]);
        assert_eq!(details.modified_files, ["old-edit", "same"]);
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn model(context_window: Option<u64>, max_context_window: Option<u64>) -> ModelChoice {
        ModelChoice {
            provider: "openai-plan".into(),
            provider_name: "OpenAI Plan".into(),
            id: "gpt-test".into(),
            name: "GPT Test".into(),
            context_window,
            max_context_window,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: BTreeMap::new(),
            input: Vec::new(),
        }
    }

    #[test]
    fn budget_triggers_on_active_window_and_tracks_max_ceiling() {
        let budget = CompactionBudget::from_model(&model(Some(272_000), Some(872_000))).unwrap();
        assert_eq!(budget.active_window, 272_000);
        assert_eq!(budget.max_window, Some(872_000));
        assert_eq!(budget.reserve_tokens, RESERVE_TOKENS);
        assert_eq!(budget.trigger_tokens, 272_000 - RESERVE_TOKENS);
        assert_eq!(budget.keep_recent_tokens, KEEP_RECENT_TOKENS);
        assert!(!budget.should_compact(255_616));
        assert!(budget.should_compact(255_617));
        assert_eq!(budget.force_trigger_tokens(), 828_400);
        assert!(!budget.should_force_compact(828_400));
        assert!(budget.should_force_compact(828_401));
    }

    #[test]
    fn budget_falls_back_to_max_and_clamps_inconsistent_active_window() {
        let max_only = CompactionBudget::from_model(&model(None, Some(500_000))).unwrap();
        assert_eq!(max_only.active_window, 500_000);
        assert_eq!(max_only.max_window, Some(500_000));
        assert_eq!(max_only.trigger_tokens, 500_000 - RESERVE_TOKENS);

        let clamped = CompactionBudget::from_model(&model(Some(900_000), Some(400_000))).unwrap();
        assert_eq!(clamped.active_window, 400_000);
        assert_eq!(clamped.max_window, Some(400_000));
        assert_eq!(clamped.trigger_tokens, 400_000 - RESERVE_TOKENS);
    }

    #[test]
    fn force_threshold_scales_even_at_the_largest_window() {
        let budget = CompactionBudget::from_window(u64::MAX).unwrap();
        assert_eq!(
            budget.force_trigger_tokens(),
            (u128::from(u64::MAX) * 95 / 100) as u64
        );
    }

    #[test]
    fn small_windows_scale_reserve_and_retained_suffix() {
        let budget = CompactionBudget::from_model(&model(Some(4_000), Some(8_000))).unwrap();
        assert_eq!(budget.reserve_tokens, 1_000);
        assert_eq!(budget.trigger_tokens, 3_000);
        assert_eq!(budget.keep_recent_tokens, 1_500);
    }
}
