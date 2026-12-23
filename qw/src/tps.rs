//! Rolling output tokens-per-second meter for the status bar.
//!
//! Streamed text, thinking, and tool-call arguments feed a five-second window
//! as character estimates. The provider's reported output count replaces any
//! over- or under-estimate when a response finishes. Once output stops, entries
//! age out of the window and the displayed rate fades to zero.

use std::time::{Duration, Instant};

/// Rolling window the displayed rate averages over.
const WINDOW: Duration = Duration::from_secs(5);
/// Shorter spans produce wild rates, so a fresh response is measured over at
/// least this long.
const MIN_SPAN: Duration = Duration::from_millis(150);
/// Fallback ratio before the provider reports exact usage.
const CHARS_PER_TOKEN: f64 = 4.0;

/// Estimate tokens from streamed characters before provider usage arrives.
pub(crate) fn estimated_tokens(chars: usize) -> f64 {
    chars as f64 / CHARS_PER_TOKEN
}

/// How often the display refreshes while tokens are arriving.
pub const RENDER_INTERVAL: Duration = Duration::from_millis(333);
/// How often the display refreshes while the window fades to zero.
pub const IDLE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct TokenEvent {
    at: Instant,
    tokens: f64,
}

#[derive(Debug, Default)]
pub struct TpsMeter {
    events: Vec<TokenEvent>,
    chars: usize,
    recorded: f64,
    reported_since_start: bool,
}

impl TpsMeter {
    /// Begin measuring a new response without discarding the rolling window.
    pub fn start_message(&mut self) {
        self.chars = 0;
        self.recorded = 0.0;
        self.reported_since_start = false;
    }

    /// Count streamed characters, estimating four characters per token.
    pub fn push_chars(&mut self, text: &str, now: Instant) {
        self.chars = self.chars.saturating_add(text.chars().count());
        self.record(now);
    }

    /// Record a token delta already accounted for by another stream, such as a
    /// subagent, without disturbing this meter's current parent-response state.
    pub fn record_tokens(&mut self, tokens: f64, now: Instant) {
        if tokens.is_finite() && tokens != 0.0 {
            self.events.push(TokenEvent { at: now, tokens });
        }
    }

    /// Finish the response, swapping the character estimate for the provider's
    /// final count. A negative correction lowers an earlier overestimate; the
    /// display itself never drops below zero.
    pub fn finish_message(&mut self, output_tokens: u64, now: Instant) {
        if output_tokens > 0 {
            let delta = output_tokens as f64 - self.recorded;
            if delta != 0.0 {
                self.events.push(TokenEvent {
                    at: now,
                    tokens: delta,
                });
            }
        }
        self.chars = 0;
        self.recorded = 0.0;
        self.reported_since_start = true;
    }

    /// Whether a response reported its own usage since the last start.
    pub fn reported_since_start(&self) -> bool {
        self.reported_since_start
    }

    /// Current rate in tokens per second, pruned to the rolling window.
    pub fn rate(&mut self, now: Instant) -> f64 {
        // Worker events can arrive after newer parent events. Neither expiry
        // nor the measuring interval can rely on insertion order.
        let mut oldest = now;
        let mut total = 0.0;
        self.events.retain(|event| {
            if now.saturating_duration_since(event.at) >= WINDOW {
                return false;
            }
            oldest = oldest.min(event.at);
            total += event.tokens;
            true
        });
        if total <= 0.0 {
            return 0.0;
        }
        // Divide by the span the window actually covers so a fresh response
        // shows its real rate instead of being diluted by idle time before it.
        let span = now.saturating_duration_since(oldest).max(MIN_SPAN);
        (total / span.as_secs_f64()).max(0.0)
    }

    /// Whether the window still holds events, which selects the refresh cadence.
    pub fn has_events(&self) -> bool {
        !self.events.is_empty()
    }

    pub fn reset(&mut self) {
        self.events.clear();
        self.start_message();
    }

    fn record(&mut self, now: Instant) {
        let current = self.chars as f64 / CHARS_PER_TOKEN;
        if current > self.recorded {
            self.events.push(TokenEvent {
                at: now,
                tokens: current - self.recorded,
            });
            self.recorded = current;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_characters_estimate_tokens_over_the_real_span() {
        let start = Instant::now();
        let mut meter = TpsMeter::default();
        meter.push_chars(&"a".repeat(40), start);
        meter.push_chars(&"b".repeat(40), start + Duration::from_millis(500));

        // 20 estimated tokens over 500ms.
        assert!((meter.rate(start + Duration::from_millis(500)) - 40.0).abs() < 1e-9);
    }

    #[test]
    fn short_spans_use_a_minimum_span() {
        let start = Instant::now();
        let mut meter = TpsMeter::default();
        meter.push_chars(&"a".repeat(40), start);

        assert!((meter.rate(start) - 10.0 / MIN_SPAN.as_secs_f64()).abs() < 1e-9);
    }

    #[test]
    fn provider_usage_corrects_the_character_estimate() {
        let start = Instant::now();
        let mut meter = TpsMeter::default();
        meter.push_chars(&"a".repeat(400), start);
        meter.finish_message(60, start + Duration::from_secs(1));

        // The 100-token estimate is corrected down to the provider's 60.
        assert!((meter.rate(start + Duration::from_secs(1)) - 60.0).abs() < 1e-9);
    }

    #[test]
    fn a_new_message_records_its_own_tokens() {
        let start = Instant::now();
        let mut meter = TpsMeter::default();
        meter.push_chars(&"a".repeat(40), start);
        meter.finish_message(10, start + Duration::from_millis(100));
        assert_eq!(meter.events.len(), 1, "an exact total adds no correction");

        meter.push_chars(&"b".repeat(40), start + Duration::from_millis(200));
        assert_eq!(meter.events.len(), 2, "the second message is not skipped");
        assert!((meter.rate(start + Duration::from_millis(200)) - 100.0).abs() < 1e-9);
    }

    #[test]
    fn finishing_marks_usage_reported_until_the_next_start() {
        let start = Instant::now();
        let mut meter = TpsMeter::default();
        assert!(!meter.reported_since_start());
        meter.finish_message(5, start);
        assert!(meter.reported_since_start());
        meter.start_message();
        assert!(!meter.reported_since_start());
    }

    #[test]
    fn events_age_out_of_the_window_and_fade_to_zero() {
        let start = Instant::now();
        let mut meter = TpsMeter::default();
        meter.push_chars(&"a".repeat(40), start);

        // The same tokens are spread over a longer span as the window ages.
        assert!((meter.rate(start + Duration::from_secs(2)) - 5.0).abs() < 1e-9);
        // Once the entry reaches the five-second window it is pruned.
        assert_eq!(meter.rate(start + WINDOW), 0.0);
        assert!(!meter.has_events());
    }

    #[test]
    fn delayed_worker_events_use_their_actual_timestamps() {
        let start = Instant::now();
        let mut meter = TpsMeter::default();
        meter.push_chars("abcd", start + Duration::from_secs(4));
        meter.record_tokens(9.0, start);
        assert_eq!(meter.rate(start + Duration::from_secs(4)), 2.5);
        assert_eq!(meter.rate(start + WINDOW), 1.0);
    }

    #[test]
    fn external_token_events_join_the_same_rolling_window() {
        let start = Instant::now();
        let mut meter = TpsMeter::default();
        meter.start_message();
        meter.push_chars(&"a".repeat(40), start);
        meter.record_tokens(60.0, start + Duration::from_millis(500));

        // 10 parent tokens plus 60 subagent tokens over 500ms.
        assert!((meter.rate(start + Duration::from_millis(500)) - 140.0).abs() < 1e-9);
    }
}
