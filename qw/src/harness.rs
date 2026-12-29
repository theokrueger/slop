//! Model execution, streaming, usage accounting, and the UI/harness boundary.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::chat::{ChatItem, Thinking, Timing};
use crate::images::{PromptImages, extract_prompt_images};
use crate::providers::{self, ChatMessage, ModelChoice};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    New,
    Working,
    Thinking,
    Tool,
    Compacting,
    Evaluating,
    Done,
}

impl SessionState {
    pub fn abbreviation(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Working => "work",
            Self::Thinking => "thnk",
            Self::Tool => "tool",
            Self::Compacting => "comp",
            Self::Evaluating => "eval",
            Self::Done => "done",
        }
    }
}

/// Single-cell rising and falling bar frames; they stay inside the reserved column.
pub const SPINNER_FRAMES: [&str; 10] = ["▇", "▆", "▅", "▄", "▃", "▁", "▃", "▄", "▅", "▆"];

#[derive(Debug, Clone)]
pub struct Status {
    pub state: SessionState,
    pub tokens_per_second: f64,
    pub directory: String,
    pub context_used: u64,
    pub context_estimated: bool,
    pub context_limit: u64,
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_hit_rate: Option<f64>,
    pub cache_missed_tokens: u64,
    pub cache_missed_cost: f64,
    pub model: String,
    pub thinking_level: String,
    /// Branch checked out in the session directory, right-aligned on the
    /// counters line; the short commit hash when HEAD is detached.
    pub git_branch: Option<String>,
    /// Enabled modes shown after the project name (for example `["goal"]`).
    pub active_modes: Vec<String>,
}

impl Status {
    pub fn new(directory: String) -> Self {
        Self {
            state: SessionState::New,
            tokens_per_second: 0.0,
            directory,
            context_used: 0,
            context_estimated: false,
            context_limit: 0,
            cost_usd: 0.0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_rate: None,
            cache_missed_tokens: 0,
            cache_missed_cost: 0.0,
            model: "no model".to_owned(),
            thinking_level: "medium".to_owned(),
            git_branch: None,
            active_modes: Vec::new(),
        }
    }

    pub fn context_percent(&self) -> f64 {
        if self.context_limit == 0 {
            return 0.0;
        }
        (self.context_used as f64 * 100.0 / self.context_limit as f64).min(100.0)
    }

    pub fn formatted_context_limit(&self) -> String {
        // Keep common window sizes (e.g. 128k and 272k) exact so the
        // displayed denominator agrees with the percentage.
        if self.context_limit >= 1_000
            && self.context_limit.is_multiple_of(1_000)
            && !self.context_limit.is_multiple_of(1_000_000)
        {
            format!("{}k", self.context_limit / 1_000)
        } else {
            format_context_size(self.context_limit)
        }
    }
}

pub(crate) fn format_context_size(value: u64) -> String {
    let value = round_significant(value, 2);
    let (divisor, suffix) = if value >= 1_000_000 {
        (1_000_000.0, "M")
    } else if value >= 1_000 {
        (1_000.0, "k")
    } else {
        return value.to_string();
    };

    let scaled = value as f64 / divisor;
    let formatted = if scaled < 10.0 {
        format!("{scaled:.1}")
    } else {
        format!("{scaled:.0}")
    };
    format!("{}{suffix}", formatted.trim_end_matches(".0"))
}

fn round_significant(value: u64, significant_digits: u32) -> u64 {
    if value == 0 {
        return 0;
    }
    let digits = value.ilog10() + 1;
    if digits <= significant_digits {
        return value;
    }

    let factor = 10_u128.pow(digits - significant_digits);
    let rounded = (u128::from(value) + factor / 2) / factor * factor;
    rounded.min(u128::from(u64::MAX)) as u64
}

/// Which queue a message entered while the agent was working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueKind {
    /// Injected together with the other queued steering messages after the
    /// next assistant turn or tool batch.
    Steer,
    /// Injected one at a time once the agent would otherwise stop.
    FollowUp,
}

#[derive(Debug)]
struct QueuedMessage {
    kind: QueueKind,
    text: String,
    attachments: PromptImages,
    sequence: u64,
}

/// Pending mid-run messages shared by the UI and the worker. The worker drains
/// steering together and follow-ups one at a time; the UI can retract the most
/// recently queued message before it is delivered.
#[derive(Debug, Default)]
struct PendingQueues {
    steering: VecDeque<QueuedMessage>,
    follow_ups: VecDeque<QueuedMessage>,
    next_sequence: u64,
    sealed: bool,
}

impl PendingQueues {
    fn enqueue(&mut self, kind: QueueKind, text: String, attachments: PromptImages) -> bool {
        if self.sealed {
            return false;
        }
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        let message = QueuedMessage {
            kind,
            text,
            attachments,
            sequence,
        };
        match kind {
            QueueKind::Steer => self.steering.push_back(message),
            QueueKind::FollowUp => self.follow_ups.push_back(message),
        }
        true
    }

    fn take_steering(&mut self) -> Vec<QueuedMessage> {
        self.steering.drain(..).collect()
    }

    fn take_follow_up(&mut self) -> Option<QueuedMessage> {
        self.follow_ups.pop_front()
    }

    /// Seal under the same lock as the empty check so a late enqueue cannot
    /// succeed once the worker has decided to finish.
    fn take_stop_messages_or_seal(&mut self) -> Vec<QueuedMessage> {
        let steering = self.take_steering();
        if !steering.is_empty() {
            return steering;
        }
        let follow_up = self.take_follow_up();
        if follow_up.is_none() {
            self.seal();
        }
        follow_up.into_iter().collect()
    }

    fn seal(&mut self) {
        self.sealed = true;
    }

    fn pop_most_recent(&mut self) -> Option<QueuedMessage> {
        match (
            self.steering.back().map(|message| message.sequence),
            self.follow_ups.back().map(|message| message.sequence),
        ) {
            (Some(steering), Some(follow_up)) if steering > follow_up => self.steering.pop_back(),
            (Some(_), Some(_)) => self.follow_ups.pop_back(),
            (Some(_), None) => self.steering.pop_back(),
            (None, Some(_)) => self.follow_ups.pop_back(),
            (None, None) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamUpdate {
    Text(String),
    Thinking(String),
    /// A tool call whose arguments are still streaming from the provider.
    ToolCallProgress(providers::ToolCallProgress),
    Item(ChatItem),
    ToolQueued(ChatItem),
    ToolStart(ChatItem),
    ToolOutput {
        id: String,
        delta: String,
    },
    ToolComplete(ChatItem),
    Usage(u64),
    Context {
        tokens: u64,
        estimated: bool,
    },
    QueueDelivered(QueueKind, ChatItem),
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RunMetrics {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Context size of the final model request, not the sum over tool rounds.
    pub context_tokens: u64,
    pub context_estimated: bool,
    /// Prompt tokens of the final model request, for cache accounting.
    pub context_prompt_tokens: u64,
    pub context_cache_read_tokens: u64,
    pub context_cache_write_tokens: u64,
    pub elapsed: Duration,
    pub cost_usd: f64,
}

/// Everything a live harness needs beyond the prompt text.
pub struct HarnessContext<'a> {
    pub prompt: &'a str,
    pub history: &'a [ChatItem],
    pub model: Option<&'a ModelChoice>,
    pub session_id: &'a str,
    pub session_file: Option<&'a Path>,
    pub cwd: &'a Path,
    pub data_dir: &'a Path,
    pub config_dir: &'a Path,
    pub thinking_level: &'a str,
    pub system_prompt: &'a str,
    /// Shared subagent team for this session. `None` disables delegation.
    pub subagents: Option<crate::subagents::SubagentHub>,
    /// Mid-turn token threshold derived from the model's maximum context
    /// window. Reaching it pauses the run for forced compaction.
    pub force_compaction_tokens: Option<u64>,
}

/// Boundary between UI state and a model/tool runtime. Implementations may
/// return items immediately or start asynchronous work and return nothing.
pub trait Harness: Debug {
    fn submit(&mut self, prompt: &str) -> Vec<ChatItem>;
    fn cancel(&mut self);
    fn is_running(&self) -> bool;

    /// Context-aware entry point. Dummy/test harnesses fall back to `submit`.
    fn submit_with_context(&mut self, context: HarnessContext<'_>) -> Vec<ChatItem> {
        self.submit(context.prompt)
    }

    fn take_metrics(&mut self) -> Option<RunMetrics> {
        None
    }

    /// Return a streaming delta, if one is ready.
    fn poll_stream(&mut self) -> Option<StreamUpdate> {
        None
    }

    /// Return a completed asynchronous response, if one is ready.
    fn poll_response(&mut self) -> Option<Vec<ChatItem>> {
        None
    }

    /// Queue a message to inject after the next assistant turn or tool batch.
    fn steer(&mut self, _prompt: &str) -> bool {
        false
    }

    /// Queue a message to run after the agent would otherwise stop.
    fn follow_up(&mut self, _prompt: &str) -> bool {
        false
    }

    /// Remove and return the most recently queued message, if it has not been
    /// delivered yet.
    fn unqueue_last(&mut self) -> Option<(QueueKind, String)> {
        None
    }

    /// Whether the completed run paused at a safe boundary so the app can
    /// compact history before continuing the same turn.
    fn take_compaction_pause(&mut self) -> bool {
        false
    }
}

#[derive(Debug, Default)]
pub struct DummyHarness {
    running: bool,
}

impl Harness for DummyHarness {
    fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
        self.running = true;
        let response = ChatItem::Assistant(
            "Prompt received. This is a dummy response; no coding harness is connected yet.".into(),
        );
        self.running = false;
        vec![response]
    }

    fn cancel(&mut self) {
        self.running = false;
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

#[derive(Debug)]
struct LiveRun {
    items: Vec<ChatItem>,
    usage: providers::Usage,
    last_usage: providers::Usage,
    last_context: u64,
    paused_for_compaction: bool,
}

#[allow(clippy::large_enum_variant)]
enum LiveEvent {
    Text(String),
    Thinking(String),
    ToolCallProgress(providers::ToolCallProgress),
    Item(ChatItem),
    ToolQueued(ChatItem),
    ToolStart(ChatItem),
    ToolOutput { id: String, delta: String },
    ToolComplete(ChatItem),
    Usage(u64),
    Context { tokens: u64, estimated: bool },
    QueueDelivered(QueueKind, ChatItem),
    Done(LiveRun, Duration, ModelChoice),
}

#[derive(Debug, Default)]
pub struct LiveHarness {
    running: bool,
    last_metrics: Option<RunMetrics>,
    receiver: Option<Receiver<LiveEvent>>,
    pending: Option<(LiveRun, Duration, Option<ModelChoice>)>,
    cancellation: Option<Arc<AtomicBool>>,
    queue: Option<Arc<Mutex<PendingQueues>>>,
    cwd: PathBuf,
    paused_for_compaction: bool,
}

impl Harness for LiveHarness {
    fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
        vec![ChatItem::Error {
            source: "provider".into(),
            body: "Live provider called without a model context.".into(),
            timing: Timing::new(0, 0),
        }]
    }

    fn submit_with_context(&mut self, context: HarnessContext<'_>) -> Vec<ChatItem> {
        if self.running {
            return vec![ChatItem::Error {
                source: "provider".into(),
                body: "A provider request is already running.".into(),
                timing: Timing::new(0, 0),
            }];
        }
        let Some(model) = context.model else {
            return vec![ChatItem::Error {
                source: "provider".into(),
                body: "No model selected. Use /models to choose one.".into(),
                timing: Timing::new(0, 0),
            }];
        };
        let messages = history_messages(context.history, model);
        let model = model.clone();
        let session_id = context.session_id.to_owned();
        let session_file = context.session_file.map(Path::to_owned);
        let cwd = context.cwd.to_owned();
        self.cwd.clone_from(&cwd);
        let data_dir = context.data_dir.to_owned();
        let config_dir = context.config_dir.to_owned();
        let thinking_level = context.thinking_level.to_owned();
        let system_prompt = context.system_prompt.to_owned();
        let subagents = context.subagents.clone();
        let force_compaction_tokens = context.force_compaction_tokens;
        let (sender, receiver) = mpsc::channel();
        // Forced compaction replaces the worker, not the run. Keep pending
        // messages and their submission-time image snapshots across the pause.
        let queue_state = Arc::clone(self.queue.get_or_insert_default());
        let cancellation = Arc::new(AtomicBool::new(false));
        let worker_cancellation = Arc::clone(&cancellation);
        self.cancellation = Some(cancellation);
        self.paused_for_compaction = false;
        std::thread::spawn(move || {
            let started = Instant::now();
            let mut messages = messages;
            let mut items = Vec::new();
            let mut usage = providers::Usage::default();
            let mut last_usage = providers::Usage::default();
            let mut last_context = 0;
            let root_hub = subagents.clone();
            let (mut tools, request_system_prompt, _root_guard) = match subagents {
                Some(hub) => {
                    let surface = crate::subagents::AgentSurface::root(
                        hub.clone(),
                        model.clone(),
                        thinking_level.clone(),
                    );
                    let guard = crate::subagents::RootRunGuard::new(hub);
                    (
                        crate::tools::RunTools::with_subagents(
                            &data_dir,
                            &config_dir,
                            &cwd,
                            surface,
                        ),
                        crate::system_prompt::with_preamble(
                            &crate::subagents::root_preamble(),
                            &system_prompt,
                        ),
                        Some(guard),
                    )
                }
                None => (
                    crate::tools::RunTools::with_processes(
                        &data_dir,
                        &config_dir,
                        &cwd,
                        crate::processes::ProcessHub::new(),
                    ),
                    system_prompt,
                    None,
                ),
            };
            loop {
                if worker_cancellation.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(surface) = tools.subagents() {
                    let hub = surface.hub.clone();
                    let path = surface.path.clone();
                    for delivered in hub.take_delivered(&path) {
                        let _ = sender.send(LiveEvent::Item(ChatItem::Context(
                            delivered.context.clone(),
                        )));
                        let _ = sender.send(LiveEvent::Item(delivered.notice));
                        messages.push(ChatMessage::user(delivered.context));
                    }
                }
                let specifications = {
                    let environment = crate::tools::ToolEnvironment {
                        cwd: &cwd,
                        data_dir: &data_dir,
                        config_dir: &config_dir,
                        session_id: &session_id,
                        session_file: session_file.as_deref(),
                        model: &model.id,
                        thinking_level: &thinking_level,
                        conversation: &messages,
                    };
                    tools.specifications(&environment)
                };
                let (dispatch_tx, dispatch_rx) = mpsc::channel::<ToolDispatch>();
                let environment = crate::tools::ToolEnvironment {
                    cwd: &cwd,
                    data_dir: &data_dir,
                    config_dir: &config_dir,
                    session_id: &session_id,
                    session_file: session_file.as_deref(),
                    model: &model.id,
                    thinking_level: &thinking_level,
                    conversation: &messages,
                };
                let streamed = std::thread::scope(|scope| {
                    let mut dispatch_end = DispatchEnd {
                        sender: dispatch_tx.clone(),
                        sent: false,
                    };
                    let dispatcher = {
                        let tools = &mut tools;
                        let environment = &environment;
                        let dispatch_tx = dispatch_tx.clone();
                        let dispatch_sender = sender.clone();
                        let cancellation = Arc::clone(&worker_cancellation);
                        let hub = root_hub.as_ref();
                        scope.spawn(move || {
                            dispatch_tools(
                                dispatch_rx,
                                &dispatch_tx,
                                tools,
                                environment,
                                &cancellation,
                                &dispatch_sender,
                                hub,
                            )
                        })
                    };
                    let mut streamed_tools = StreamedTools::default();
                    let stream = providers::complete_streaming_with_options(
                        &data_dir,
                        &model,
                        &session_id,
                        &messages,
                        &specifications,
                        providers::RequestOptions::new(
                            if request_system_prompt.is_empty() {
                                None
                            } else {
                                Some(request_system_prompt.as_str())
                            },
                            &thinking_level,
                        ),
                        |event| streamed_tools.observe(event, &sender, &dispatch_tx),
                    )
                    .and_then(|completion| {
                        streamed_tools.validate_dispatched(&completion.tool_calls)?;
                        Ok(completion)
                    });
                    if let Ok(completion) = &stream {
                        last_usage = completion.usage;
                        let estimated = !last_usage.has_context();
                        last_context = if estimated {
                            estimate_context(
                                &request_system_prompt,
                                &messages,
                                &specifications,
                                completion,
                            )
                        } else {
                            last_usage.context_tokens()
                        };
                        let _ = sender.send(LiveEvent::Context {
                            tokens: last_context,
                            estimated,
                        });
                        usage.input_tokens = usage
                            .input_tokens
                            .saturating_add(completion.usage.input_tokens);
                        usage.output_tokens = usage
                            .output_tokens
                            .saturating_add(completion.usage.output_tokens);
                        usage.cache_read_tokens = usage
                            .cache_read_tokens
                            .saturating_add(completion.usage.cache_read_tokens);
                        usage.cache_write_tokens = usage
                            .cache_write_tokens
                            .saturating_add(completion.usage.cache_write_tokens);
                        if completion.tool_calls.is_empty() {
                            let _ = sender.send(LiveEvent::Usage(completion.usage.output_tokens));
                        } else {
                            emit_completion_items(completion, &model, &sender);
                            streamed_tools.dispatch_remaining(completion, &sender, &dispatch_tx);
                            let _ = sender.send(LiveEvent::Usage(completion.usage.output_tokens));
                        }
                    }
                    dispatch_end.finish();
                    drop(dispatch_tx);
                    let dispatched = dispatcher.join();
                    stream.and_then(|completion| {
                        let dispatched = dispatched
                            .map_err(|_| anyhow::anyhow!("tool dispatcher ended unexpectedly"))?;
                        anyhow::ensure!(
                            dispatched.len() == completion.tool_calls.len(),
                            "tool dispatcher did not return all results"
                        );
                        Ok((completion, dispatched))
                    })
                });
                match streamed {
                    Ok((completion, dispatched)) => {
                        if worker_cancellation.load(Ordering::Relaxed) {
                            return;
                        }
                        if completion.tool_calls.is_empty() {
                            // The agent would stop here. Steering wins; otherwise
                            // take exactly one follow-up and let it run.
                            let queued = queue_state.lock().unwrap().take_stop_messages_or_seal();
                            if queued.is_empty() {
                                if !completion.thinking.trim().is_empty()
                                    || completion.thinking_signature.is_some()
                                {
                                    items.push(ChatItem::Thinking(Thinking::with_replay(
                                        completion.thinking.clone(),
                                        completion.thinking_signature.clone(),
                                        model.provider.clone(),
                                        model.id.clone(),
                                    )));
                                }
                                if !completion.text.trim().is_empty() {
                                    items.push(ChatItem::Assistant(completion.text.clone()));
                                }
                                let elapsed = started.elapsed();
                                let _ = sender.send(LiveEvent::Done(
                                    LiveRun {
                                        items,
                                        usage,
                                        last_usage,
                                        last_context,
                                        paused_for_compaction: false,
                                    },
                                    elapsed,
                                    model,
                                ));
                                return;
                            }
                            emit_completion_items(&completion, &model, &sender);
                            messages.push(ChatMessage::assistant_with_thinking(
                                completion.text.clone(),
                                completion.thinking.clone(),
                                completion.thinking_signature.clone(),
                            ));
                            inject_queued(queued, &mut messages, &sender);
                            if force_compaction_due(
                                force_compaction_tokens,
                                &request_system_prompt,
                                &messages,
                                &specifications,
                            ) {
                                let _ = sender.send(LiveEvent::Done(
                                    LiveRun {
                                        items,
                                        usage,
                                        last_usage,
                                        last_context,
                                        paused_for_compaction: true,
                                    },
                                    started.elapsed(),
                                    model,
                                ));
                                return;
                            }
                            continue;
                        }
                        // Tools that completed while the response streamed have
                        // already run; record their results in call order.
                        messages.push(ChatMessage::assistant_tools_with_thinking(
                            completion.text.clone(),
                            completion.thinking.clone(),
                            completion.thinking_signature.clone(),
                            completion.tool_calls.clone(),
                        ));
                        for call in &completion.tool_calls {
                            let Some(tool) = dispatched.iter().find(|tool| tool.call.id == call.id)
                            else {
                                continue;
                            };
                            messages.push(ChatMessage::tool_with_images(
                                tool.result.output.clone(),
                                call.id.clone(),
                                tool.result.images.clone(),
                                tool.result.is_error,
                            ));
                        }
                        if worker_cancellation.load(Ordering::Relaxed) {
                            return;
                        }
                        let queued = queue_state.lock().unwrap().take_steering();
                        inject_queued(queued, &mut messages, &sender);
                        if force_compaction_due(
                            force_compaction_tokens,
                            &request_system_prompt,
                            &messages,
                            &specifications,
                        ) {
                            let _ = sender.send(LiveEvent::Done(
                                LiveRun {
                                    items,
                                    usage,
                                    last_usage,
                                    last_context,
                                    paused_for_compaction: true,
                                },
                                started.elapsed(),
                                model,
                            ));
                            return;
                        }
                    }
                    Err(error) => {
                        queue_state.lock().unwrap().seal();
                        items.push(provider_error_item(&error));
                        let elapsed = started.elapsed();
                        let _ = sender.send(LiveEvent::Done(
                            LiveRun {
                                items,
                                usage,
                                last_usage,
                                last_context,
                                paused_for_compaction: false,
                            },
                            elapsed,
                            model,
                        ));
                        return;
                    }
                }
            }
        });
        self.receiver = Some(receiver);
        self.running = true;
        Vec::new()
    }

    fn poll_stream(&mut self) -> Option<StreamUpdate> {
        let event = {
            let receiver = self.receiver.as_ref()?;
            receiver.try_recv()
        };
        match event {
            Ok(LiveEvent::Text(text)) => Some(StreamUpdate::Text(text)),
            Ok(LiveEvent::Thinking(text)) => Some(StreamUpdate::Thinking(text)),
            Ok(LiveEvent::ToolCallProgress(progress)) => {
                Some(StreamUpdate::ToolCallProgress(progress))
            }
            Ok(LiveEvent::Item(item)) => Some(StreamUpdate::Item(item)),
            Ok(LiveEvent::ToolQueued(item)) => Some(StreamUpdate::ToolQueued(item)),
            Ok(LiveEvent::ToolStart(item)) => Some(StreamUpdate::ToolStart(item)),
            Ok(LiveEvent::ToolOutput { id, delta }) => Some(StreamUpdate::ToolOutput { id, delta }),
            Ok(LiveEvent::ToolComplete(item)) => Some(StreamUpdate::ToolComplete(item)),
            Ok(LiveEvent::Usage(tokens)) => Some(StreamUpdate::Usage(tokens)),
            Ok(LiveEvent::Context { tokens, estimated }) => {
                Some(StreamUpdate::Context { tokens, estimated })
            }
            Ok(LiveEvent::QueueDelivered(kind, item)) => {
                Some(StreamUpdate::QueueDelivered(kind, item))
            }
            Ok(LiveEvent::Done(run, elapsed, model)) => {
                if !run.paused_for_compaction {
                    self.queue = None;
                }
                self.pending = Some((run, elapsed, Some(model)));
                self.receiver = None;
                self.cancellation = None;
                self.running = false;
                None
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = Some((
                    LiveRun {
                        items: vec![ChatItem::Error {
                            source: "provider".into(),
                            body: "Provider request ended unexpectedly.".into(),
                            timing: Timing::new(0, 0),
                        }],
                        usage: providers::Usage::default(),
                        last_usage: providers::Usage::default(),
                        last_context: 0,
                        paused_for_compaction: false,
                    },
                    Duration::ZERO,
                    None,
                ));
                self.receiver = None;
                self.cancellation = None;
                self.queue = None;
                self.running = false;
                None
            }
        }
    }

    fn poll_response(&mut self) -> Option<Vec<ChatItem>> {
        let (run, elapsed, model) = self.pending.take()?;
        self.paused_for_compaction = run.paused_for_compaction;
        if let Some(model) = model {
            let usage = run.usage;
            let cost_usd = usage.cost_usd(&model);
            self.last_metrics = Some(RunMetrics {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                context_tokens: run.last_context,
                context_estimated: !run.last_usage.has_context(),
                context_prompt_tokens: run.last_usage.prompt_tokens(),
                context_cache_read_tokens: run.last_usage.cache_read_tokens,
                context_cache_write_tokens: run.last_usage.cache_write_tokens,
                elapsed,
                cost_usd,
            });
        } else {
            self.last_metrics = None;
        }
        Some(run.items)
    }

    fn cancel(&mut self) {
        if let Some(cancellation) = self.cancellation.take() {
            cancellation.store(true, Ordering::Relaxed);
        }
        self.running = false;
        self.receiver = None;
        self.pending = None;
        self.queue = None;
        self.paused_for_compaction = false;
    }

    fn steer(&mut self, prompt: &str) -> bool {
        self.send_queued(QueueKind::Steer, prompt)
    }

    fn follow_up(&mut self, prompt: &str) -> bool {
        self.send_queued(QueueKind::FollowUp, prompt)
    }

    fn unqueue_last(&mut self) -> Option<(QueueKind, String)> {
        let queue = self.queue.as_ref()?;
        let message = queue.lock().unwrap().pop_most_recent()?;
        Some((message.kind, message.text))
    }

    fn is_running(&self) -> bool {
        self.running
    }

    fn take_metrics(&mut self) -> Option<RunMetrics> {
        self.last_metrics.take()
    }

    fn take_compaction_pause(&mut self) -> bool {
        std::mem::take(&mut self.paused_for_compaction)
    }
}

impl LiveHarness {
    fn send_queued(&mut self, kind: QueueKind, prompt: &str) -> bool {
        let Some(queue) = self.queue.as_ref() else {
            return false;
        };
        // Snapshot files at submission time, before the running tools can change them.
        let attachments = extract_prompt_images(prompt, &self.cwd);
        queue
            .lock()
            .unwrap()
            .enqueue(kind, prompt.to_owned(), attachments)
    }
}

/// Fallback for endpoints that omit prompt usage. Count only the projected
/// model conversation, never UI notices or base64-encoded image strings.
/// Estimates are for context display and compaction, not billing.
fn estimated_prompt_tokens(
    system: &str,
    messages: &[ChatMessage],
    tools: &[providers::ToolSpec],
) -> u64 {
    let call_chars = |calls: &[providers::ToolCall]| {
        calls
            .iter()
            .map(|call| call.name.chars().count() + call.arguments.chars().count())
            .sum::<usize>()
    };
    let mut chars = system.chars().count();
    for message in messages {
        chars += message.content.chars().count()
            + message.thinking.chars().count()
            + call_chars(&message.tool_calls)
            + message.images.len() * crate::images::ESTIMATED_IMAGE_CHARS;
    }
    for tool in tools {
        chars += tool.name.chars().count()
            + tool.description.chars().count()
            + tool.parameters.to_string().chars().count();
    }
    (chars as u64).div_ceil(4)
}

fn force_compaction_due(
    limit: Option<u64>,
    system: &str,
    messages: &[ChatMessage],
    tools: &[providers::ToolSpec],
) -> bool {
    limit.is_some_and(|limit| {
        if limit == 0 {
            return false;
        }
        estimated_prompt_tokens(system, messages, tools) > limit
    })
}

fn estimate_context(
    system: &str,
    messages: &[ChatMessage],
    tools: &[providers::ToolSpec],
    completion: &providers::Completion,
) -> u64 {
    let call_chars = |calls: &[providers::ToolCall]| {
        calls
            .iter()
            .map(|call| call.name.chars().count() + call.arguments.chars().count())
            .sum::<usize>()
    };
    let output = if completion.usage.output_tokens > 0 {
        completion.usage.output_tokens
    } else {
        let chars = completion.text.chars().count()
            + completion.thinking.chars().count()
            + call_chars(&completion.tool_calls);
        (chars as u64).div_ceil(4)
    };
    estimated_prompt_tokens(system, messages, tools).saturating_add(output)
}

fn provider_error_item(error: &anyhow::Error) -> ChatItem {
    if let Some(http) = error.downcast_ref::<providers::ProviderHttpError>() {
        ChatItem::Error {
            source: format!("provider returned {}", http.status),
            body: http.body.clone(),
            timing: Timing::new(0, 0),
        }
    } else {
        ChatItem::Error {
            source: "provider".into(),
            body: format!("{error:#}"),
            timing: Timing::new(0, 0),
        }
    }
}

/// Send the assistant thinking and text for a turn that will be followed by
/// more work (tools or a queued message).
fn emit_completion_items(
    completion: &providers::Completion,
    model: &ModelChoice,
    sender: &mpsc::Sender<LiveEvent>,
) {
    if !completion.thinking.trim().is_empty() || completion.thinking_signature.is_some() {
        let _ = sender.send(LiveEvent::Item(ChatItem::Thinking(Thinking::with_replay(
            completion.thinking.clone(),
            completion.thinking_signature.clone(),
            model.provider.clone(),
            model.id.clone(),
        ))));
    }
    if !completion.text.trim().is_empty() {
        let _ = sender.send(LiveEvent::Item(ChatItem::Assistant(
            completion.text.clone(),
        )));
    } else if !completion.tool_calls.is_empty() {
        // A tool-only turn is still a separate assistant message. Without
        // this boundary, history replay merges consecutive batches (notably
        // tool_search followed by a call to one of the tools it revealed).
        let _ = sender.send(LiveEvent::Item(ChatItem::Assistant(String::new())));
    }
}

/// A tool call handed to the response dispatcher, or a finished call coming
/// back from a worker thread.
enum ToolDispatch {
    Call(providers::ToolCall),
    End,
    Finished {
        sequence: usize,
        result: crate::tools::ToolResult,
        elapsed: Duration,
    },
}

/// One call that ran while the response was streaming, with its result.
struct DispatchedTool {
    call: providers::ToolCall,
    result: crate::tools::ToolResult,
}

fn tool_chat_item(
    call: &providers::ToolCall,
    result: String,
    images: Vec<crate::images::ImageBlock>,
    is_error: bool,
    elapsed: Option<Duration>,
) -> ChatItem {
    let timing = elapsed.map_or(Timing::new(0, 0), |elapsed| {
        let elapsed_ms = (elapsed.as_millis() as u64).max(1);
        Timing::new(elapsed_ms, elapsed_ms)
    });
    ChatItem::ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.arguments.clone(),
        result,
        images,
        is_error,
        timing,
    }
}

/// Runs streamed tool calls in call order while the provider response is
/// still arriving. Consecutive parallel-safe calls run together; an unsafe
/// call waits for the running calls and then runs alone, so a later call
/// never jumps an earlier barrier.
#[allow(clippy::too_many_arguments)]
fn dispatch_tools(
    receiver: Receiver<ToolDispatch>,
    dispatch: &mpsc::Sender<ToolDispatch>,
    tools: &mut crate::tools::RunTools,
    environment: &crate::tools::ToolEnvironment<'_>,
    cancelled: &AtomicBool,
    sender: &mpsc::Sender<LiveEvent>,
    hub: Option<&crate::subagents::SubagentHub>,
) -> Vec<DispatchedTool> {
    let bash_context = crate::tools::bash_detach_context(tools);
    let mut calls: Vec<providers::ToolCall> = Vec::new();
    let mut results: Vec<Option<(crate::tools::ToolResult, Duration)>> = Vec::new();
    let mut pending: VecDeque<usize> = VecDeque::new();
    let mut running = 0usize;
    let mut stream_ended = false;

    std::thread::scope(|scope| {
        loop {
            // Start as many pending calls as the barrier rules allow.
            while let Some(&sequence) = pending.front() {
                if cancelled.load(Ordering::Relaxed) {
                    pending.clear();
                    break;
                }
                let call = calls[sequence].clone();
                let parallel = crate::tools::call_parallel_safe(&call);
                if running > 0 && !parallel {
                    break;
                }
                pending.pop_front();
                if let Some(hub) = hub {
                    hub.root_tool_started(sequence, &call);
                }
                let _ = sender.send(LiveEvent::ToolStart(tool_chat_item(
                    &call,
                    String::new(),
                    Vec::new(),
                    false,
                    None,
                )));
                if parallel {
                    running += 1;
                    let worker_call = call.clone();
                    let worker_sender = dispatch.clone();
                    let output_sender = sender.clone();
                    let context = bash_context.as_ref();
                    let worker = std::panic::AssertUnwindSafe(move || {
                        crate::tools::execute_parallel_call(
                            &worker_call,
                            environment,
                            cancelled,
                            &|delta: &str| {
                                let _ = output_sender.send(LiveEvent::ToolOutput {
                                    id: worker_call.id.clone(),
                                    delta: delta.to_owned(),
                                });
                            },
                            context,
                        )
                    });
                    let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                        let (result, elapsed) = std::panic::catch_unwind(worker)
                            .unwrap_or_else(|_| crate::tools::panic_result());
                        let _ = worker_sender.send(ToolDispatch::Finished {
                            sequence,
                            result,
                            elapsed,
                        });
                    });
                    if let Err(error) = spawned {
                        running -= 1;
                        if let Some(hub) = hub {
                            hub.root_tool_finished(sequence);
                        }
                        let result = crate::tools::ToolResult {
                            images: Vec::new(),
                            output: format!("Could not start tool worker: {error}"),
                            is_error: true,
                        };
                        let _ = sender.send(LiveEvent::ToolComplete(tool_chat_item(
                            &call,
                            result.output.clone(),
                            result.images.clone(),
                            result.is_error,
                            Some(Duration::ZERO),
                        )));
                        results[sequence] = Some((result, Duration::ZERO));
                    }
                } else {
                    let output = |delta: &str| {
                        let _ = sender.send(LiveEvent::ToolOutput {
                            id: call.id.clone(),
                            delta: delta.to_owned(),
                        });
                    };
                    let (result, elapsed) = crate::tools::execute_dispatched_call(
                        tools,
                        &call,
                        environment,
                        cancelled,
                        &output,
                        bash_context.as_ref(),
                    );
                    if let Some(hub) = hub {
                        hub.root_tool_finished(sequence);
                    }
                    let _ = sender.send(LiveEvent::ToolComplete(tool_chat_item(
                        &call,
                        result.output.clone(),
                        result.images.clone(),
                        result.is_error,
                        Some(elapsed),
                    )));
                    results[sequence] = Some((result, elapsed));
                }
            }
            if stream_ended && running == 0 && pending.is_empty() {
                break;
            }
            match receiver.recv() {
                Ok(ToolDispatch::Call(call)) => {
                    calls.push(call);
                    results.push(None);
                    pending.push_back(calls.len() - 1);
                }
                Ok(ToolDispatch::End) => stream_ended = true,
                Ok(ToolDispatch::Finished {
                    sequence,
                    result,
                    elapsed,
                }) => {
                    running -= 1;
                    if let Some(hub) = hub {
                        hub.root_tool_finished(sequence);
                    }
                    let call = &calls[sequence];
                    let _ = sender.send(LiveEvent::ToolComplete(tool_chat_item(
                        call,
                        result.output.clone(),
                        result.images.clone(),
                        result.is_error,
                        Some(elapsed),
                    )));
                    results[sequence] = Some((result, elapsed));
                }
                Err(_) => break,
            }
        }
    });
    calls
        .into_iter()
        .zip(results)
        .filter_map(|(call, slot)| {
            let (result, _) = slot?;
            Some(DispatchedTool { call, result })
        })
        .collect()
}

/// Sends the dispatcher's end marker before joining, and still sends it if the
/// streaming side unwinds so the dispatcher can never block forever.
struct DispatchEnd {
    sender: mpsc::Sender<ToolDispatch>,
    sent: bool,
}

impl DispatchEnd {
    fn finish(&mut self) {
        if !self.sent {
            self.sent = true;
            let _ = self.sender.send(ToolDispatch::End);
        }
    }
}

impl Drop for DispatchEnd {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Tracks tool calls while a response streams: which call has been seen,
/// which have complete arguments, and which have been queued already.
#[derive(Default)]
struct StreamedTools {
    order: Vec<usize>,
    snapshots: BTreeMap<usize, providers::ToolCallProgress>,
    complete: HashSet<usize>,
    dispatched: usize,
    dispatched_ids: HashSet<String>,
}

impl StreamedTools {
    fn observe(
        &mut self,
        event: providers::StreamEvent,
        sender: &mpsc::Sender<LiveEvent>,
        dispatch: &mpsc::Sender<ToolDispatch>,
    ) {
        match event {
            providers::StreamEvent::Text(text) => {
                let _ = sender.send(LiveEvent::Text(text));
            }
            providers::StreamEvent::Thinking(text) => {
                let _ = sender.send(LiveEvent::Thinking(text));
            }
            providers::StreamEvent::ToolCallProgress(progress) => {
                let _ = sender.send(LiveEvent::ToolCallProgress(progress.clone()));
                self.record(progress, false);
            }
            providers::StreamEvent::ToolCallComplete(progress) => {
                let _ = sender.send(LiveEvent::ToolCallProgress(progress.clone()));
                self.record(progress, true);
                self.dispatch_ready(sender, dispatch);
            }
        }
    }

    fn record(&mut self, progress: providers::ToolCallProgress, complete: bool) {
        if !self.snapshots.contains_key(&progress.index) {
            self.order.push(progress.index);
        }
        if complete {
            self.complete.insert(progress.index);
        }
        self.snapshots.insert(progress.index, progress);
    }

    /// Dispatch completed calls in call order, stopping at the first call
    /// whose arguments are still arriving.
    fn dispatch_ready(
        &mut self,
        sender: &mpsc::Sender<LiveEvent>,
        dispatch: &mpsc::Sender<ToolDispatch>,
    ) {
        while self.dispatched < self.order.len() {
            let index = self.order[self.dispatched];
            if !self.complete.contains(&index) {
                break;
            }
            let Some(progress) = self.snapshots.get(&index).cloned() else {
                break;
            };
            self.queue(
                providers::ToolCall {
                    id: progress.id,
                    name: progress.name,
                    arguments: progress.arguments,
                },
                sender,
                dispatch,
            );
            self.dispatched += 1;
        }
    }

    fn queue(
        &mut self,
        call: providers::ToolCall,
        sender: &mpsc::Sender<LiveEvent>,
        dispatch: &mpsc::Sender<ToolDispatch>,
    ) {
        if !self.dispatched_ids.insert(call.id.clone()) {
            return;
        }
        let _ = sender.send(LiveEvent::ToolQueued(tool_chat_item(
            &call,
            String::new(),
            Vec::new(),
            false,
            None,
        )));
        let _ = dispatch.send(ToolDispatch::Call(call));
    }

    /// A final snapshot may fill in missing calls, but it must not silently
    /// replace one that has already run or attach its result to a new command.
    fn validate_dispatched(&self, calls: &[providers::ToolCall]) -> anyhow::Result<()> {
        for index in &self.order[..self.dispatched] {
            let sent = &self.snapshots[index];
            let matches = calls.iter().any(|call| {
                call.id == sent.id
                    && call.name == sent.name
                    && (call.arguments == sent.arguments
                        || matches!(
                            (serde_json::from_str::<serde_json::Value>(&call.arguments),
                             serde_json::from_str::<serde_json::Value>(&sent.arguments)),
                            (Ok(a), Ok(b)) if a == b
                        ))
            });
            anyhow::ensure!(
                matches,
                "provider changed an already dispatched tool call: {}",
                sent.id
            );
        }
        Ok(())
    }

    /// Dispatch calls the provider only reported in its final snapshot, or
    /// whose arguments never formed a complete JSON value while streaming.
    fn dispatch_remaining(
        &mut self,
        completion: &providers::Completion,
        sender: &mpsc::Sender<LiveEvent>,
        dispatch: &mpsc::Sender<ToolDispatch>,
    ) {
        for call in &completion.tool_calls {
            if self.dispatched_ids.contains(&call.id) {
                continue;
            }
            self.queue(call.clone(), sender, dispatch);
        }
    }
}

/// Append queued user messages to the conversation and tell the UI to show
/// them as delivered.
fn inject_queued(
    queued: Vec<QueuedMessage>,
    messages: &mut Vec<ChatMessage>,
    sender: &mpsc::Sender<LiveEvent>,
) {
    for message in queued {
        let (text, images) = message.attachments.into_prompt(message.text);
        messages.push(ChatMessage::user_with_images(text.clone(), images.clone()));
        let _ = sender.send(LiveEvent::QueueDelivered(
            message.kind,
            ChatItem::user_with_images(text, images),
        ));
    }
}

pub(crate) fn history_messages(history: &[ChatItem], model: &ModelChoice) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    let mut pending_thinking = String::new();
    let mut pending_signature: Option<String> = None;
    // Display-only notices (e.g. an aside or subagent/process update arriving
    // during a tool batch) must not separate an assistant's thinking, tool
    // calls or results.
    let mut history = history
        .iter()
        .filter(|item| {
            !matches!(item, ChatItem::System { .. } | ChatItem::Command(_))
                && !item.is_tool_notice()
        })
        .peekable();
    while let Some(&item) = history.peek() {
        match item {
            ChatItem::Thinking(thinking) => {
                if thinking.is_from(&model.provider, &model.id) {
                    if !thinking.text.trim().is_empty() {
                        if !pending_thinking.is_empty() {
                            pending_thinking.push_str("\n\n");
                        }
                        pending_thinking.push_str(&thinking.text);
                    }
                    // Some APIs sign tool calls without emitting thought text.
                    if thinking.signature.is_some() {
                        pending_signature = thinking.signature.clone();
                    }
                } else {
                    pending_thinking.clear();
                    pending_signature = None;
                }
                history.next();
            }
            ChatItem::User(text)
            | ChatItem::Context(text)
            | ChatItem::UserWithImages { text, .. } => {
                pending_thinking.clear();
                pending_signature = None;
                messages.push(ChatMessage::user_with_images(
                    text.clone(),
                    item.images().to_vec(),
                ));
                history.next();
            }
            ChatItem::Assistant(_) | ChatItem::ToolCall { .. } => {
                // Older transcripts can start a tool batch without a text item.
                let text = if let ChatItem::Assistant(text) = item {
                    history.next();
                    text.as_str()
                } else {
                    ""
                };
                let thinking = std::mem::take(&mut pending_thinking);
                let signature = pending_signature.take();
                let mut calls = Vec::new();
                let mut results = Vec::new();
                while let Some(ChatItem::ToolCall {
                    id,
                    name,
                    arguments,
                    result,
                    images,
                    is_error,
                    ..
                }) = history.peek().copied()
                {
                    calls.push(providers::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    });
                    results.push(ChatMessage::tool_with_images(
                        result.clone(),
                        id.clone(),
                        images.clone(),
                        *is_error,
                    ));
                    history.next();
                }
                if !calls.is_empty() || !text.trim().is_empty() {
                    messages.push(ChatMessage::assistant_tools_with_thinking(
                        text, thinking, signature, calls,
                    ));
                    messages.extend(results);
                }
            }
            // In-flight tool call previews are display-only and never replay.
            ChatItem::ToolCallStream { .. } => {
                history.next();
            }
            ChatItem::Error { .. } | ChatItem::System { .. } | ChatItem::Command(_) => {
                pending_thinking.clear();
                pending_signature = None;
                history.next();
            }
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spinner_frames_are_single_cell() {
        for frame in SPINNER_FRAMES {
            assert_eq!(unicode_width::UnicodeWidthStr::width(frame), 1);
        }
    }

    #[test]
    fn queued_images_are_snapshotted_and_delivered_to_both_histories() {
        let cwd = tempfile::tempdir().unwrap();
        let path = cwd.path().join("shot.png");
        image::RgbaImage::new(2, 2).save(&path).unwrap();
        let queue = Arc::new(Mutex::new(PendingQueues::default()));
        let mut harness = LiveHarness {
            cwd: cwd.path().to_owned(),
            queue: Some(Arc::clone(&queue)),
            ..LiveHarness::default()
        };
        assert!(harness.steer("check @shot.png"));
        std::fs::remove_file(path).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut messages = Vec::new();
        inject_queued(queue.lock().unwrap().take_steering(), &mut messages, &tx);
        let LiveEvent::QueueDelivered(QueueKind::Steer, item) = rx.recv().unwrap() else {
            panic!()
        };
        assert_eq!(item.user_text(), Some("check @shot.png"));
        assert_eq!(item.images().len(), 1);
        assert_eq!(item.images(), messages[0].images);
    }

    #[test]
    fn steering_drains_all_and_follow_ups_wait_for_stops() {
        let mut queues = PendingQueues::default();
        assert!(queues.enqueue(QueueKind::Steer, "first".into(), PromptImages::default()));
        assert!(queues.enqueue(QueueKind::FollowUp, "later".into(), PromptImages::default()));
        assert!(queues.enqueue(QueueKind::Steer, "second".into(), PromptImages::default()));

        let steering = queues.take_steering();
        assert_eq!(
            steering
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(queues.take_follow_up().unwrap().text, "later");
        assert!(queues.take_follow_up().is_none());
    }

    #[test]
    fn stop_takes_all_steering_then_one_follow_up_per_stop() {
        let mut queues = PendingQueues::default();
        assert!(queues.enqueue(
            QueueKind::FollowUp,
            "later one".into(),
            PromptImages::default()
        ));
        assert!(queues.enqueue(
            QueueKind::FollowUp,
            "later two".into(),
            PromptImages::default()
        ));
        assert!(queues.enqueue(QueueKind::Steer, "steer".into(), PromptImages::default()));

        let first = queues.take_stop_messages_or_seal();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].text, "steer");

        let second = queues.take_stop_messages_or_seal();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].text, "later one");

        let third = queues.take_stop_messages_or_seal();
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].text, "later two");

        assert!(queues.take_stop_messages_or_seal().is_empty());
    }

    #[test]
    fn unqueue_pops_the_most_recent_message_across_queues() {
        let mut queues = PendingQueues::default();
        assert!(queues.enqueue(QueueKind::Steer, "first".into(), PromptImages::default()));
        assert!(queues.enqueue(
            QueueKind::FollowUp,
            "second".into(),
            PromptImages::default()
        ));
        assert!(queues.enqueue(QueueKind::Steer, "third".into(), PromptImages::default()));

        assert_eq!(queues.pop_most_recent().unwrap().text, "third");
        assert_eq!(queues.pop_most_recent().unwrap().text, "second");
        assert_eq!(queues.pop_most_recent().unwrap().text, "first");
        assert!(queues.pop_most_recent().is_none());
    }

    #[test]
    fn live_harness_rejects_queueing_after_idle_stop_before_done() {
        let queue = Arc::new(Mutex::new(PendingQueues::default()));
        let mut harness = LiveHarness {
            running: true,
            queue: Some(Arc::clone(&queue)),
            ..LiveHarness::default()
        };

        assert!(harness.follow_up("accepted"));
        let queued = queue.lock().unwrap().take_stop_messages_or_seal();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].text, "accepted");
        // Taking the last message continues the run and keeps the queue open.
        assert!(harness.steer("also accepted"));
        let queued = queue.lock().unwrap().take_stop_messages_or_seal();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].text, "also accepted");

        assert!(
            queue
                .lock()
                .unwrap()
                .take_stop_messages_or_seal()
                .is_empty()
        );
        assert!(harness.is_running());
        assert!(!harness.steer("too late"));
        assert!(!harness.follow_up("too late"));
        assert!(harness.unqueue_last().is_none());
    }

    #[test]
    fn sealing_preserves_already_accepted_messages() {
        let mut queues = PendingQueues::default();
        assert!(queues.enqueue(
            QueueKind::FollowUp,
            "accepted".into(),
            PromptImages::default()
        ));
        queues.seal();
        assert!(!queues.enqueue(
            QueueKind::FollowUp,
            "too late".into(),
            PromptImages::default()
        ));
        assert_eq!(queues.pop_most_recent().unwrap().text, "accepted");
        assert!(queues.pop_most_recent().is_none());
    }

    #[test]
    fn live_harness_rejects_queueing_without_a_run() {
        let mut harness = LiveHarness::default();
        assert!(!harness.steer("steer"));
        assert!(!harness.follow_up("follow up"));
        assert!(harness.unqueue_last().is_none());
    }

    #[test]
    fn live_harness_requires_a_model() {
        let mut harness = LiveHarness::default();
        let responses = harness.submit_with_context(HarnessContext {
            prompt: "hi",
            history: &[ChatItem::User("hi".into())],
            model: None,
            session_id: "test",
            session_file: None,
            cwd: Path::new("."),
            data_dir: Path::new("."),
            config_dir: Path::new("."),
            thinking_level: "off",
            system_prompt: "",
            subagents: None,
            force_compaction_tokens: None,
        });
        assert!(
            matches!(responses.as_slice(), [ChatItem::Error { body, .. }] if body.contains("/models"))
        );
    }

    fn bash_call(id: &str, command: &str, parallel: bool) -> providers::ToolCall {
        providers::ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": command, "parallel": parallel }).to_string(),
        }
    }

    fn wait_for_path(path: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        path.exists()
    }

    #[test]
    fn streamed_calls_dispatch_while_the_response_is_still_arriving() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        let (dispatch_tx, dispatch_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let cancelled = AtomicBool::new(false);
        let mut tools = crate::tools::RunTools::new(cwd, cwd, cwd);
        let environment = crate::tools::ToolEnvironment {
            cwd,
            data_dir: cwd,
            config_dir: cwd,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let results = std::thread::scope(|scope| {
            let dispatcher = scope.spawn(|| {
                dispatch_tools(
                    dispatch_rx,
                    &dispatch_tx,
                    &mut tools,
                    &environment,
                    &cancelled,
                    &event_tx,
                    None,
                )
            });
            dispatch_tx
                .send(ToolDispatch::Call(bash_call(
                    "p0",
                    "sleep 0.5; touch a_done",
                    true,
                )))
                .unwrap();
            dispatch_tx
                .send(ToolDispatch::Call(bash_call("p1", "touch b_done", true)))
                .unwrap();
            // Both parallel calls run before the response ends, and p1 does
            // not wait behind p0.
            assert!(
                wait_for_path(&cwd.join("b_done"), Duration::from_secs(5)),
                "parallel call did not run before the response ended"
            );
            assert!(
                !cwd.join("a_done").exists(),
                "parallel calls did not overlap"
            );
            // An unsafe call waits for the running parallel calls, and a later
            // parallel call waits for that unsafe call.
            dispatch_tx
                .send(ToolDispatch::Call(bash_call(
                    "u",
                    "test -f a_done && touch u_done",
                    false,
                )))
                .unwrap();
            dispatch_tx
                .send(ToolDispatch::Call(bash_call(
                    "p2",
                    "test -f u_done && touch p2_done",
                    true,
                )))
                .unwrap();
            dispatch_tx.send(ToolDispatch::End).unwrap();
            dispatcher.join().unwrap()
        });
        let ids = results
            .iter()
            .map(|tool| tool.call.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["p0", "p1", "u", "p2"]);
        for tool in &results {
            assert!(
                !tool.result.is_error,
                "{}: {}",
                tool.call.id, tool.result.output
            );
        }

        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        let at = |id: &str, start: bool| {
            events
                .iter()
                .position(|event| match event {
                    LiveEvent::ToolStart(ChatItem::ToolCall { id: current, .. }) if start => {
                        current == id
                    }
                    LiveEvent::ToolComplete(ChatItem::ToolCall { id: current, .. }) if !start => {
                        current == id
                    }
                    _ => false,
                })
                .unwrap_or_else(|| panic!("missing {start} event for {id}"))
        };
        assert!(at("p0", true) < at("p1", true));
        assert!(at("p0", true) < at("p1", false));
        assert!(at("p0", false) < at("u", true));
        assert!(at("p1", false) < at("u", true));
        assert!(at("u", false) < at("p2", true));
    }

    #[test]
    fn streamed_tool_state_dispatches_in_call_order_as_calls_complete() {
        let (sender, _receiver) = mpsc::channel();
        let (dispatch, dispatch_rx) = mpsc::channel();
        let mut streamed = StreamedTools::default();
        let progress = |index: usize, arguments: &str| providers::ToolCallProgress {
            index,
            id: format!("call_{index}"),
            name: "bash".into(),
            arguments: arguments.into(),
        };
        streamed.observe(
            providers::StreamEvent::ToolCallProgress(progress(1, r#"{"command":"#)),
            &sender,
            &dispatch,
        );
        streamed.observe(
            providers::StreamEvent::ToolCallComplete(progress(0, r#"{"command":"a"}"#)),
            &sender,
            &dispatch,
        );
        // The first-seen call is still streaming, so the later call waits.
        assert!(dispatch_rx.try_recv().is_err());
        streamed.observe(
            providers::StreamEvent::ToolCallComplete(progress(1, r#"{"command":"b"}"#)),
            &sender,
            &dispatch,
        );
        let mut ids = Vec::new();
        while let Ok(ToolDispatch::Call(call)) = dispatch_rx.try_recv() {
            ids.push(call.id);
        }
        assert_eq!(ids, ["call_1", "call_0"]);
    }

    #[test]
    fn final_snapshot_cannot_replace_a_dispatched_command() {
        let (sender, _receiver) = mpsc::channel();
        let (dispatch, dispatch_rx) = mpsc::channel();
        let mut streamed = StreamedTools::default();
        streamed.observe(
            providers::StreamEvent::ToolCallComplete(providers::ToolCallProgress {
                index: 0,
                id: "call".into(),
                name: "bash".into(),
                arguments: r#"{"command":"first"}"#.into(),
            }),
            &sender,
            &dispatch,
        );
        let ToolDispatch::Call(mut call) = dispatch_rx.try_recv().unwrap() else {
            panic!("expected a dispatched tool");
        };
        assert!(streamed.validate_dispatched(&[]).is_err());
        call.arguments = r#"{ "command": "first" }"#.into();
        streamed
            .validate_dispatched(std::slice::from_ref(&call))
            .unwrap();
        call.id = "other".into();
        assert!(
            streamed
                .validate_dispatched(std::slice::from_ref(&call))
                .is_err()
        );
        call.id = "call".into();
        call.arguments = r#"{"command":"second"}"#.into();
        assert!(streamed.validate_dispatched(&[call]).is_err());
    }

    fn test_model() -> ModelChoice {
        ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "deepseek-v4.1-flash".into(),
            name: "DeepSeek".into(),
            context_window: Some(128_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn forced_compaction_preserves_undelivered_follow_ups() {
        let (sender, receiver) = mpsc::channel();
        let mut harness = LiveHarness {
            running: true,
            receiver: Some(receiver),
            queue: Some(Arc::default()),
            ..LiveHarness::default()
        };
        assert!(harness.follow_up("pending"));
        sender
            .send(LiveEvent::Done(
                LiveRun {
                    items: vec![],
                    usage: Default::default(),
                    last_usage: Default::default(),
                    last_context: 100,
                    paused_for_compaction: true,
                },
                Duration::ZERO,
                test_model(),
            ))
            .unwrap();
        assert!(harness.poll_stream().is_none());
        assert!(harness.poll_response().is_some());
        assert!(harness.take_compaction_pause());
        assert_eq!(
            harness.unqueue_last(),
            Some((QueueKind::FollowUp, "pending".into()))
        );
        harness.cancel();
        assert!(harness.queue.is_none());
    }

    #[test]
    fn context_items_are_replayed_as_user_messages() {
        let model = test_model();
        let messages = history_messages(&[ChatItem::Context("synthetic goal".into())], &model);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "synthetic goal");
    }

    #[test]
    fn replay_retains_signature_without_displaying_empty_thoughts() {
        let model = test_model();
        let (sender, receiver) = mpsc::channel();
        emit_completion_items(
            &providers::Completion {
                text: "answer".into(),
                thinking: String::new(),
                thinking_signature: Some("opaque".into()),
                usage: providers::Usage::default(),
                tool_calls: vec![],
            },
            &model,
            &sender,
        );
        let mut session = crate::session::SessionManager::in_memory(Path::new("."));
        while let Ok(LiveEvent::Item(item)) = receiver.try_recv() {
            session.append_message(item).unwrap();
        }
        assert_eq!(session.chat_items(), [ChatItem::Assistant("answer".into())]);
        let messages = history_messages(&session.chat_items_with_context(), &model);
        assert_eq!(messages[0].thinking_signature.as_deref(), Some("opaque"));
    }

    #[test]
    fn history_replays_thinking_only_to_the_model_that_produced_it() {
        let model = ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "deepseek-v4.1-flash".into(),
            name: "DeepSeek".into(),
            context_window: Some(128_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        };
        let history = [
            ChatItem::User("question".into()),
            ChatItem::Thinking(Thinking::with_replay(
                "plan",
                Some("reasoning_content".into()),
                "opencode-go",
                "deepseek-v4.1-flash",
            )),
            ChatItem::Assistant("answer".into()),
        ];
        let messages = history_messages(&history, &model);
        assert_eq!(messages[1].thinking, "plan");
        assert_eq!(
            messages[1].thinking_signature.as_deref(),
            Some("reasoning_content")
        );

        let history = [
            ChatItem::User("question".into()),
            ChatItem::Thinking(Thinking::with_replay(
                "plan",
                Some("reasoning_content".into()),
                "openrouter",
                "other-model",
            )),
            ChatItem::Assistant("answer".into()),
        ];
        let messages = history_messages(&history, &model);
        assert!(messages[1].thinking.is_empty());
        assert!(messages[1].thinking_signature.is_none());
    }

    #[test]
    fn search_and_discovered_tool_replay_as_separate_turns_after_reopen() {
        let model = ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test".into(),
            context_window: None,
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        };
        let directory = tempfile::tempdir().unwrap();
        let mut session =
            crate::session::SessionManager::new(directory.path(), Some(directory.path()), true);
        session
            .append_message(ChatItem::User("find a tool".into()))
            .unwrap();
        let (sender, receiver) = mpsc::channel();
        for (index, name) in ["tool_search", "mcp__fake__sum"].into_iter().enumerate() {
            let call = providers::ToolCall {
                id: format!("call_{index}"),
                name: name.into(),
                arguments: "{}".into(),
            };
            emit_completion_items(
                &providers::Completion {
                    text: String::new(),
                    thinking: String::new(),
                    thinking_signature: None,
                    usage: providers::Usage::default(),
                    tool_calls: vec![call.clone()],
                },
                &model,
                &sender,
            );
            let LiveEvent::Item(boundary) = receiver.try_recv().unwrap() else {
                panic!("expected a turn boundary");
            };
            session.append_message(boundary).unwrap();
            session
                .append_message(ChatItem::ToolCall {
                    id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                    result: "result".into(),
                    images: Vec::new(),
                    is_error: false,
                    timing: Timing::new(0, 0),
                })
                .unwrap();
        }
        let reopened = crate::session::SessionManager::open(session.file().unwrap(), None).unwrap();
        assert_eq!(
            reopened.chat_items().len(),
            3,
            "boundaries are not displayed"
        );
        let history = history_messages(&reopened.chat_items_with_context(), &model);
        assert_eq!(history.len(), 5);
        assert_eq!(history[1].tool_calls.len(), 1);
        assert_eq!(history[1].tool_calls[0].name, "tool_search");
        assert_eq!(history[3].tool_calls.len(), 1);
        assert_eq!(history[3].tool_calls[0].name, "mcp__fake__sum");
    }

    #[test]
    fn history_replays_parallel_tool_calls_in_one_assistant_message() {
        let model = ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "deepseek-v4.1-flash-1214".into(),
            name: "DeepSeek".into(),
            context_window: Some(128_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        };
        let history = [
            ChatItem::User("check both".into()),
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_0".into(),
                name: "bash".into(),
                arguments: r#"{"command":"pwd"}"#.into(),
                result: "a".into(),
                is_error: false,
                timing: Timing::new(0, 0),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"ls"}"#.into(),
                result: "b".into(),
                is_error: false,
                timing: Timing::new(0, 0),
            },
        ];
        let messages = history_messages(&history, &model);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].tool_calls.len(), 2);
        assert_eq!(messages[1].tool_calls[0].id, "call_0");
        assert_eq!(messages[1].tool_calls[1].id, "call_1");
        assert_eq!(messages[2].role, "tool");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_0"));
        assert_eq!(messages[3].role, "tool");
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_1"));
    }

    #[test]
    fn history_attaches_thinking_to_tool_call_rounds() {
        let model = ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "deepseek-v4.1-flash".into(),
            name: "DeepSeek".into(),
            context_window: Some(128_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        };
        let history = [
            ChatItem::User("run it".into()),
            ChatItem::Thinking(Thinking::with_replay(
                "plan",
                Some("reasoning_content".into()),
                "opencode-go",
                "deepseek-v4.1-flash",
            )),
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                result: "ok".into(),
                is_error: false,
                timing: Timing::new(0, 0),
            },
        ];
        let messages = history_messages(&history, &model);
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].thinking, "plan");
        assert_eq!(messages[1].tool_calls[0].id, "call_1");
    }

    #[test]
    fn http_errors_split_status_header_from_raw_response_body() {
        let error = anyhow::Error::new(providers::ProviderHttpError {
            status: 429,
            body: "{\n  \"error\": {\"message\": \"Rate limited\"}\n}".into(),
        });
        let item = provider_error_item(&error);
        assert!(matches!(
            item,
            ChatItem::Error { source, body, .. }
                if source == "provider returned 429" && body.contains("\"Rate limited\"")
        ));

        let other = provider_error_item(&anyhow::anyhow!("network failed"));
        assert!(
            matches!(other, ChatItem::Error { source, body, .. } if source == "provider" && body == "network failed")
        );
    }

    #[test]
    fn context_size_has_no_padding() {
        assert_eq!(format_context_size(128_000), "130k");
        assert_eq!(format_context_size(1_280_000), "1.3M");
        assert_eq!(format_context_size(54_000), "54k");
        assert_eq!(format_context_size(999), "1k");
        assert_eq!(format_context_size(42), "42");
        assert_eq!(format_context_size(0), "0");
    }
    #[test]
    fn forced_compaction_threshold_checks_estimated_prompt_tokens() {
        let messages = vec![ChatMessage::user("x".repeat(400))];
        let estimated = estimated_prompt_tokens("", &messages, &[]);
        assert!(estimated > 0);
        assert!(!force_compaction_due(None, "", &messages, &[]));
        assert!(!force_compaction_due(Some(estimated), "", &messages, &[]));
        assert!(force_compaction_due(
            Some(estimated - 1),
            "",
            &messages,
            &[]
        ));
    }
}
