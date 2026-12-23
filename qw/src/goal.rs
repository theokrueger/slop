//! Goal mode: a persistent objective with a clean-context completion audit.
//!
//! After a turn finishes, [`evaluate`] sends the objective and the agent's
//! final summary to a separate request with no conversation history and only
//! the two verdict tools. A pass ends the loop; a failure prompts another
//! turn unless the previous turn used no tools, in which case the goal pauses.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::json;

use crate::providers::{self, ChatMessage, ModelChoice, RequestOptions, ToolCall, ToolSpec, Usage};

const MAX_SUMMARY_BYTES: usize = 12_000;
const GOAL_PASS_TOOL: &str = "goal_pass";
const GOAL_FAIL_TOOL: &str = "goal_fail";

const EVALUATOR_SYSTEM_PROMPT: &str = r#"You are a strict goal evaluator. You receive a user's goal and the coding agent's final summary for the turn.

Decide whether the goal has been reached. Judge only from the provided summary; do not assume work that is not described. Passing tests, partial progress, or confident wording are not enough unless they show that every requirement in the goal is complete. When uncertain, report that the goal was not reached.

You have exactly two tools: goal_pass and goal_fail. Call exactly one of them with a short evidence-based reason. Do not call any other tool and do not answer in prose."#;

/// Lifecycle of the thread's goal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GoalStatus {
    /// No goal has been set.
    #[default]
    Inactive,
    /// The evaluation loop is running.
    Active,
    /// The user paused the evaluation loop.
    Paused,
    /// The evaluator confirmed the goal was reached.
    Reached,
}

impl GoalStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Reached => "reached",
        }
    }
}

/// A goal and its loop accounting. The objective is retained after pausing or
/// reaching the goal so `goal resume` can reuse it.
#[derive(Debug, Default)]
pub struct Goal {
    objective: Option<String>,
    status: GoalStatus,
    loops: u64,
    last_reason: Option<String>,
    generation: u64,
}

impl Goal {
    pub fn objective(&self) -> Option<&str> {
        self.objective.as_deref()
    }

    pub fn status(&self) -> GoalStatus {
        self.status
    }

    pub fn loops(&self) -> u64 {
        self.loops
    }

    pub fn last_reason(&self) -> Option<&str> {
        self.last_reason.as_deref()
    }

    /// Identifies the current goal run so stale evaluations can be ignored.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_active(&self) -> bool {
        self.status == GoalStatus::Active && self.objective.is_some()
    }

    /// Replace the objective and start a fresh loop.
    pub fn set(&mut self, objective: &str) {
        self.objective = Some(objective.trim().to_owned());
        self.status = GoalStatus::Active;
        self.loops = 0;
        self.last_reason = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Pause the loop. Returns false when no goal has been set.
    pub fn pause(&mut self) -> bool {
        if self.objective.is_none() {
            return false;
        }
        self.status = GoalStatus::Paused;
        self.generation = self.generation.wrapping_add(1);
        true
    }

    /// Reactivate a paused or reached goal. Returns false when none is set.
    pub fn resume(&mut self) -> bool {
        if self.objective.is_none() {
            return false;
        }
        self.status = GoalStatus::Active;
        self.generation = self.generation.wrapping_add(1);
        true
    }

    /// Record one completed evaluation.
    pub fn record_loop(&mut self, reason: &str) {
        self.loops = self.loops.saturating_add(1);
        self.last_reason = Some(reason.to_owned());
    }

    pub fn complete(&mut self, reason: &str) {
        self.record_loop(reason);
        self.status = GoalStatus::Reached;
        self.generation = self.generation.wrapping_add(1);
    }
}

/// A completed evaluator request.
#[derive(Debug)]
pub struct Evaluation {
    pub reached: bool,
    pub reason: String,
    pub usage: Usage,
}

/// The only tools the evaluator may call.
pub fn evaluator_tools() -> Vec<ToolSpec> {
    let reason = json!({
        "type": "object",
        "properties": {
            "reason": {
                "type": "string",
                "description": "short explanation for the verdict"
            }
        },
        "required": ["reason"]
    });
    vec![
        ToolSpec {
            name: GOAL_PASS_TOOL.into(),
            description: "report that the goal is achieved.".into(),
            parameters: reason.clone(),
        },
        ToolSpec {
            name: GOAL_FAIL_TOOL.into(),
            description: "report that the goal is not achieved.".into(),
            parameters: reason,
        },
    ]
}

/// Ask a clean-context model whether `summary` satisfies `objective`.
///
/// The evaluator has no history and exactly two tools; the verdict is the tool
/// call it makes, not free-form text.
pub fn evaluate(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    objective: &str,
    summary: &str,
) -> Result<Evaluation> {
    let summary = truncate(summary.trim(), MAX_SUMMARY_BYTES);
    let prompt = format!(
        "<goal>\n{objective}\n</goal>\n\n<agent-summary>\n{}\n</agent-summary>",
        if summary.is_empty() {
            "(the agent provided no summary)"
        } else {
            summary
        }
    );
    let completion = providers::complete_with_options(
        data_dir,
        model,
        session_id,
        &[ChatMessage::user(prompt)],
        &evaluator_tools(),
        RequestOptions::new(Some(EVALUATOR_SYSTEM_PROMPT), "off"),
    )
    .context("goal evaluation request failed")?;
    let (reached, reason) = verdict_from_calls(&completion.tool_calls, &completion.text)
        .context("invalid goal evaluator verdict")?;
    Ok(Evaluation {
        reached,
        reason,
        usage: completion.usage,
    })
}

fn verdict_from_calls(calls: &[ToolCall], text: &str) -> Result<(bool, String)> {
    anyhow::ensure!(
        calls.len() == 1,
        "expected exactly one goal verdict tool call, got {}",
        calls.len()
    );
    let call = &calls[0];
    let reached = match call.name.as_str() {
        GOAL_PASS_TOOL => true,
        GOAL_FAIL_TOOL => false,
        other => anyhow::bail!("unexpected evaluator tool {other}"),
    };
    let reason = parse_reason(&call.arguments);
    // A malformed success must not permanently end the loop. Keep the
    // free-text fallback for failures, which cannot mark a goal reached.
    if reached {
        return Ok((
            true,
            reason.context("goal_pass requires a nonempty reason")?,
        ));
    }
    let reason = reason
        .or_else(|| {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        })
        .unwrap_or_else(|| "no reason provided".to_owned());
    Ok((reached, reason))
}

fn parse_reason(arguments: &str) -> Option<String> {
    // Typed decoding rejects ambiguous duplicate reasons rather than
    // silently accepting the last one as evidence of success.
    #[derive(serde::Deserialize)]
    struct Verdict {
        reason: String,
    }
    // Serde also accepts positional arrays for structs, but tool arguments
    // must be an object.
    if !arguments.trim_start().starts_with('{') {
        return None;
    }
    let value: Verdict = serde_json::from_str(arguments).ok()?;
    let reason = value.reason.trim();
    (!reason.is_empty()).then(|| reason.to_owned())
}

/// Prompt that starts work on a newly set goal.
pub fn start_prompt(objective: &str) -> String {
    format!(
        "Work toward this goal.\n\n<goal>\n{objective}\n</goal>\n\nTake the next concrete action toward the goal."
    )
}

/// Prompt that restates the goal after the evaluator says it is not reached.
pub fn continuation_prompt(objective: &str, reason: &str) -> String {
    format!(
        "Continue working toward the goal.\n\n<goal>\n{objective}\n</goal>\n\nThe previous turn did not reach the goal. Evaluator feedback: {reason}\n\nTake the next concrete action toward the goal and avoid repeating work that is already complete."
    )
}

fn truncate(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_lifecycle_retains_the_objective() {
        let mut goal = Goal::default();
        assert_eq!(goal.status(), GoalStatus::Inactive);
        assert!(!goal.pause());
        assert!(!goal.resume());

        goal.set("make the tests pass");
        assert!(goal.is_active());
        assert_eq!(goal.objective(), Some("make the tests pass"));
        assert_eq!(goal.loops(), 0);

        goal.record_loop("tests still fail");
        assert_eq!(goal.loops(), 1);
        assert_eq!(goal.last_reason(), Some("tests still fail"));

        assert!(goal.pause());
        assert_eq!(goal.status(), GoalStatus::Paused);
        assert!(!goal.is_active());
        assert!(goal.resume());
        assert!(goal.is_active());
        assert_eq!(goal.objective(), Some("make the tests pass"));
        assert_eq!(goal.loops(), 1);

        goal.complete("tests pass");
        assert_eq!(goal.status(), GoalStatus::Reached);
        assert_eq!(goal.loops(), 2);
    }

    #[test]
    fn evaluator_verdict_comes_from_the_tool_call() {
        let pass = ToolCall {
            id: "call_1".into(),
            name: GOAL_PASS_TOOL.into(),
            arguments: r#"{"reason": "tests pass"}"#.into(),
        };
        assert_eq!(
            verdict_from_calls(std::slice::from_ref(&pass), "").unwrap(),
            (true, "tests pass".to_owned())
        );

        let fail = ToolCall {
            id: "call_2".into(),
            name: GOAL_FAIL_TOOL.into(),
            arguments: "(not json)".into(),
        };
        assert_eq!(
            verdict_from_calls(std::slice::from_ref(&fail), "still failing").unwrap(),
            (false, "still failing".to_owned())
        );

        assert!(verdict_from_calls(&[], "").is_err());
        assert!(verdict_from_calls(&[pass.clone(), fail], "").is_err());
        let unknown = ToolCall {
            id: "call_3".into(),
            name: "other".into(),
            arguments: "{}".into(),
        };
        assert!(verdict_from_calls(&[unknown], "").is_err());
    }

    #[test]
    fn malformed_success_cannot_mark_a_goal_reached() {
        for arguments in [
            "{",
            "{}",
            r#"{"reason":"  "}"#,
            r#"{"reason":false}"#,
            r#"{"reason":false,"reason":"done"}"#,
            r#"["done"]"#,
        ] {
            let call = ToolCall {
                id: "call_1".into(),
                name: GOAL_PASS_TOOL.into(),
                arguments: arguments.into(),
            };
            assert!(verdict_from_calls(&[call], "done").is_err());
        }
    }

    #[test]
    fn evaluator_exposes_only_the_two_verdict_tools() {
        let tools = evaluator_tools();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, GOAL_PASS_TOOL);
        assert_eq!(tools[1].name, GOAL_FAIL_TOOL);
        assert!(
            tools
                .iter()
                .all(|tool| tool.parameters["required"][0] == "reason")
        );
    }

    #[test]
    fn start_prompt_contains_the_objective() {
        assert!(start_prompt("fix the bug").contains("fix the bug"));
    }

    #[test]
    fn continuation_restates_the_objective() {
        let prompt = continuation_prompt("fix the bug", "still failing");
        assert!(prompt.contains("fix the bug"));
        assert!(prompt.contains("still failing"));
    }

    #[test]
    fn truncation_respects_utf8_boundaries() {
        let text = "é".repeat(10);
        assert_eq!(truncate(&text, 3), "é");
        assert_eq!(truncate(&text, 0), "");
    }
}
