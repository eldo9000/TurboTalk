//! Live paste: type complete sentences into the focused app WHILE the user is
//! still speaking (opt-in, `Config::live_paste`), instead of one block when
//! dictation ends.
//!
//! Flow: the segment transcriber worker sends `(index, Option<text>)` for each
//! finished segment to a `LivePaster` thread. The pure `LiveCore` keeps the
//! in-order text not yet pasted (`pending`), finds the last sentence boundary
//! in it, and pastes everything up to that boundary through a `LiveHost`
//! (real: AX injection / native Cmd+V; tests: a fake). Text after the last
//! boundary stays pending until more speech completes the sentence or the
//! dictation ends; the end-of-dictation path pastes whatever is left.
//!
//! Safety rules (any violation stops live pasting for the job; nothing is
//! lost, the end path pastes the rest):
//! - never paste past a failed or missing segment index;
//! - a chunk rejected by garbage detection stops live mode;
//! - a paste failure (no safe method) stops live mode;
//! - the frontmost app changing stops live mode;
//! - cancel stops immediately.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::AppHandle;

// ── Sentence boundary detection ──────────────────────────────────────────────

fn is_terminator(c: char) -> bool {
    matches!(c, '.' | '?' | '!' | '…')
}

fn is_closer(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | ')' | ']' | '}' | '\u{201D}' | '\u{2019}' | '»'
    )
}

/// Abbreviations whose trailing period is not a sentence end.
const ABBREVIATIONS: &[&str] = &[
    "mr", "mrs", "ms", "dr", "prof", "vs", "sr", "jr", "e.g", "i.e",
];

/// True when the single period ending `token` (the text between the previous
/// whitespace and the period, period excluded) is an abbreviation or initial.
fn is_abbreviation(token: &str) -> bool {
    let token = token.trim_start_matches(|c: char| !c.is_alphanumeric());
    if token.is_empty() {
        return false;
    }
    let lower = token.to_lowercase();
    if ABBREVIATIONS.contains(&lower.as_str()) {
        return true;
    }
    // Single-letter initials ("J.") and dotted initialisms ("U.S.", "J.R.").
    lower
        .split('.')
        .all(|part| part.chars().count() == 1 && part.chars().all(|c| c.is_alphabetic()))
}

/// Byte index of the end (exclusive, closing quotes/brackets included) of the
/// LAST sentence boundary in `text`, or `None`. A boundary is a terminator run
/// (`.` `?` `!` `…`) plus optional closers, followed by whitespace or the end
/// of the text (the end of a segment, i.e. a pause). Decimals, URLs, emails
/// and filenames have no whitespace after the dot, so they never match.
pub(super) fn find_last_boundary(text: &str) -> Option<usize> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut last = None;
    let mut i = 0;
    while i < chars.len() {
        if !is_terminator(chars[i].1) {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < chars.len() && is_terminator(chars[i].1) {
            i += 1;
        }
        let run: Vec<char> = chars[run_start..i].iter().map(|&(_, c)| c).collect();
        while i < chars.len() && is_closer(chars[i].1) {
            i += 1;
        }
        let end_byte = chars.get(i).map_or(text.len(), |&(b, _)| b);
        let at_end = i >= chars.len();
        if !at_end && !chars[i].1.is_whitespace() {
            continue; // 3.5, example.com, a.b@c.d, file.txt
        }
        // The next non-space character, if any.
        let next = text[end_byte..].chars().find(|c| !c.is_whitespace());
        let single_period = run.len() == 1 && run[0] == '.';
        if single_period {
            let run_start_byte = chars[run_start].0;
            let before = &text[..run_start_byte];
            let token_start = before.rfind(char::is_whitespace).map_or(0, |p| {
                p + before[p..].chars().next().map_or(1, char::len_utf8)
            });
            let token = &before[token_start..];
            if is_abbreviation(token) {
                continue;
            }
            // "etc." only ends a sentence when the next word is not lowercase.
            if token.eq_ignore_ascii_case("etc") && next.is_some_and(char::is_lowercase) {
                continue;
            }
        }
        // An ellipsis usually continues the sentence unless a capital follows.
        let ellipsis = run.contains(&'…') || (run.len() >= 2 && run.iter().all(|&c| c == '.'));
        if ellipsis && next.is_some_and(char::is_lowercase) {
            continue;
        }
        last = Some(end_byte);
    }
    last
}

/// Separator to put before `chunk` when something was already pasted:
/// a single space, except before punctuation or when either side already has
/// whitespace/newlines at the seam.
pub(super) fn separator_before(already_pasted: &str, chunk: &str) -> &'static str {
    let Some(first) = chunk.chars().next() else {
        return "";
    };
    if already_pasted.is_empty()
        || first.is_whitespace()
        || already_pasted.ends_with(char::is_whitespace)
        || matches!(
            first,
            '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '…'
        )
    {
        ""
    } else {
        " "
    }
}

// ── Core (pure; unit-tested with a fake host) ────────────────────────────────

/// Everything the core needs from the outside world.
pub(super) trait LiveHost {
    /// True once the job was cancelled.
    fn cancelled(&self) -> bool;
    /// Frontmost application identifier (best effort).
    fn frontmost(&mut self) -> Option<String>;
    /// Garbage detection on a chunk.
    fn is_garbage(&mut self, text: &str) -> bool;
    /// Cleanup pass on a chunk (may return an empty string).
    fn clean(&mut self, text: &str) -> String;
    /// Paste with a method that is safe while a modifier key is held.
    fn paste(&mut self, text: &str) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopReason {
    SegmentFailed,
    Garbage,
    FocusChanged,
    PasteFailed,
    Cancelled,
}

/// What the end-of-dictation path needs to know.
#[derive(Debug, Default, Clone)]
pub struct LiveOutcome {
    /// Cleaned text of everything that was live-pasted, chunks joined exactly
    /// as they were typed (empty when nothing was pasted).
    pub pasted_clean: String,
    /// Raw (pre-cleanup) text of the pasted chunks, space-joined.
    pub pasted_raw: String,
    /// In-order text consumed but not pasted yet.
    pub pending: String,
    /// First segment index NOT yet consumed; the end path takes segments from here.
    pub next_index: usize,
}

#[derive(Default)]
pub(super) struct LiveCore {
    waiting: BTreeMap<usize, Option<String>>,
    next_index: usize,
    pending: String,
    stopped: Option<StopReason>,
    pasted_clean: String,
    pasted_raw: String,
    /// Frontmost app captured when the job started (`Some(None)` = query failed).
    focus_baseline: Option<Option<String>>,
}

impl LiveCore {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn stop_reason(&self) -> Option<StopReason> {
        self.stopped
    }

    pub(super) fn capture_focus(&mut self, host: &mut impl LiveHost) {
        if self.focus_baseline.is_none() {
            self.focus_baseline = Some(host.frontmost());
        }
    }

    /// Feed one segment result (`None` = the segment failed).
    pub(super) fn on_result(
        &mut self,
        host: &mut impl LiveHost,
        index: usize,
        text: Option<String>,
    ) {
        if self.stopped.is_some() || index < self.next_index {
            return;
        }
        self.waiting.insert(index, text);
        // Strictly in order: a gap in the indices simply waits.
        while let Some(result) = self.waiting.remove(&self.next_index) {
            match result {
                None => {
                    self.stopped = Some(StopReason::SegmentFailed);
                    return;
                }
                Some(t) => {
                    self.next_index += 1;
                    let t = t.trim();
                    if !t.is_empty() {
                        if !self.pending.is_empty() {
                            self.pending.push(' ');
                        }
                        self.pending.push_str(t);
                    }
                    if !self.flush(host) {
                        return;
                    }
                }
            }
        }
    }

    /// Paste everything up to the last sentence boundary. Returns false when
    /// live pasting stopped.
    fn flush(&mut self, host: &mut impl LiveHost) -> bool {
        if host.cancelled() {
            self.stopped = Some(StopReason::Cancelled);
            return false;
        }
        let Some(end) = find_last_boundary(&self.pending) else {
            return true;
        };
        let raw_chunk = self.pending[..end].trim().to_string();
        let rest = self.pending[end..].trim_start().to_string();
        if raw_chunk.is_empty() {
            self.pending = rest;
            return true;
        }
        if host.is_garbage(&raw_chunk) {
            self.stopped = Some(StopReason::Garbage);
            return false;
        }
        let cleaned = host.clean(&raw_chunk);
        if cleaned.is_empty() {
            // Cleanup dropped it entirely (annotation tokens, voice command).
            self.pending = rest;
            return true;
        }
        // Focus guard: stop if the frontmost app changed since the job began.
        if let Some(Some(base)) = self.focus_baseline.as_ref() {
            if let Some(now) = host.frontmost() {
                if &now != base {
                    self.stopped = Some(StopReason::FocusChanged);
                    return false;
                }
            }
        }
        let sep = separator_before(&self.pasted_clean, &cleaned);
        let to_paste = format!("{sep}{cleaned}");
        if host.cancelled() {
            self.stopped = Some(StopReason::Cancelled);
            return false;
        }
        if let Err(e) = host.paste(&to_paste) {
            tracing::warn!("[live-paste] paste failed, stopping live mode: {e}");
            self.stopped = Some(StopReason::PasteFailed);
            return false;
        }
        self.pasted_clean.push_str(&to_paste);
        if !self.pasted_raw.is_empty() {
            self.pasted_raw.push(' ');
        }
        self.pasted_raw.push_str(&raw_chunk);
        self.pending = rest;
        true
    }

    pub(super) fn outcome(&self) -> LiveOutcome {
        LiveOutcome {
            pasted_clean: self.pasted_clean.clone(),
            pasted_raw: self.pasted_raw.clone(),
            pending: self.pending.clone(),
            next_index: self.next_index,
        }
    }
}

// ── End-of-dictation helpers ─────────────────────────────────────────────────

/// Join two optional text parts with a single space.
pub(super) fn join_nonempty(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a} {b}"),
    }
}

/// The full dictation text (live-pasted chunks + remainder) for history, the
/// transcript log and the overlay. With nothing live-pasted it is `remainder`.
pub(super) fn compose_full(live_prefix: &str, remainder: &str) -> String {
    if live_prefix.is_empty() {
        return remainder.to_string();
    }
    if remainder.is_empty() {
        return live_prefix.to_string();
    }
    format!(
        "{live_prefix}{}{remainder}",
        separator_before(live_prefix, remainder)
    )
}

/// Text for the end-of-dictation paste: the remainder with the separator that
/// joins it to what was already live-pasted, plus the usual trailing space.
/// With nothing live-pasted this is exactly `"{remainder} "` (today's paste).
pub(super) fn compose_paste(live_prefix: &str, remainder: &str) -> String {
    if live_prefix.is_empty() {
        return format!("{remainder} ");
    }
    format!("{}{remainder} ", separator_before(live_prefix, remainder))
}

/// Lowercased alphanumeric words, punctuation-only tokens dropped.
fn norm_words(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>()
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// When the end path got the WHOLE recording back (batch fallback) although
/// part of it was already live-pasted, drop the already-pasted leading words.
/// Returns `None` when `whole` does not start with `pasted_raw` (caller then
/// pastes everything rather than risk losing text).
pub fn strip_pasted_prefix(whole: &str, pasted_raw: &str) -> Option<String> {
    let want = norm_words(pasted_raw);
    if want.is_empty() {
        return Some(whole.to_string());
    }
    let mut matched = 0;
    let mut cut = whole.len();
    for (start, word) in word_spans(whole) {
        let n: String = word
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase();
        if n.is_empty() {
            continue;
        }
        if n != want[matched] {
            return None;
        }
        matched += 1;
        if matched == want.len() {
            cut = start + word.len();
            break;
        }
    }
    if matched < want.len() {
        return None;
    }
    Some(whole[cut..].trim_start().to_string())
}

fn word_spans(s: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in s.char_indices() {
        if c.is_whitespace() {
            if let Some(st) = start.take() {
                out.push((st, &s[st..i]));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(st) = start {
        out.push((st, &s[st..]));
    }
    out
}

// ── Real host + worker thread ────────────────────────────────────────────────

struct RealHost {
    app: AppHandle,
    cancel: Arc<AtomicBool>,
    clip: crate::paste::LiveClipboard,
}

impl LiveHost for RealHost {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
    fn frontmost(&mut self) -> Option<String> {
        crate::paste::frontmost_app_on_main(&self.app)
    }
    fn is_garbage(&mut self, text: &str) -> bool {
        // Judge the text as it would be pasted: a stutter run is fixed by
        // cleanup and should not end live pasting.
        crate::transcribe::detect_garbage(&crate::cleanup::collapse_stutters(text)).is_some()
    }
    fn clean(&mut self, text: &str) -> String {
        crate::cleanup::process(text)
    }
    fn paste(&mut self, text: &str) -> Result<(), String> {
        crate::paste::paste_live(text, &self.app, &mut self.clip).map_err(|e| e.to_string())
    }
}

/// One live-paste job: a dedicated thread that pastes in order.
pub struct LivePaster {
    cancel: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<LiveOutcome>>,
}

impl LivePaster {
    /// Spawn the paste thread. Pass the returned sender to
    /// `SegmentTranscriber::start`.
    pub fn start(app: AppHandle) -> (Self, crate::transcribe::SegmentResultTx) {
        let (tx, rx) = crossbeam_channel::unbounded::<(usize, Option<String>)>();
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = cancel.clone();
        let handle = std::thread::Builder::new()
            .name("turbotalk-live-paste".into())
            .spawn(move || {
                let mut host = RealHost {
                    app,
                    cancel: thread_cancel,
                    clip: Default::default(),
                };
                let mut core = LiveCore::new();
                core.capture_focus(&mut host);
                while let Ok((index, text)) = rx.recv() {
                    if host.cancelled() {
                        break;
                    }
                    core.on_result(&mut host, index, text);
                }
                // Restore the user's clipboard once, whatever way we ended.
                crate::paste::live_restore(&host.app, &mut host.clip);
                if let Some(reason) = core.stop_reason() {
                    tracing::info!("[live-paste] stopped: {reason:?}");
                }
                core.outcome()
            })
            .expect("spawn live paste thread");
        (
            Self {
                cancel,
                handle: Some(handle),
            },
            tx,
        )
    }

    /// Stop pasting immediately (already-pasted text stays).
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Wait for the segment worker to finish (its sender closes the channel),
    /// then return what was pasted. Blocks until queued results are handled
    /// and the clipboard is restored.
    pub fn finish(mut self) -> LiveOutcome {
        self.handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for LivePaster {
    fn drop(&mut self) {
        // Dropped without `finish` (cancel / discard): stop pasting, detach.
        if self.handle.is_some() {
            self.cancel.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeHost {
        cancelled: bool,
        focus: Option<String>,
        garbage_if_contains: Option<&'static str>,
        fail_paste: bool,
        pasted: Vec<String>,
    }

    impl LiveHost for FakeHost {
        fn cancelled(&self) -> bool {
            self.cancelled
        }
        fn frontmost(&mut self) -> Option<String> {
            self.focus.clone()
        }
        fn is_garbage(&mut self, text: &str) -> bool {
            self.garbage_if_contains.is_some_and(|g| text.contains(g))
        }
        fn clean(&mut self, text: &str) -> String {
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        }
        fn paste(&mut self, text: &str) -> Result<(), String> {
            if self.fail_paste {
                return Err("nope".into());
            }
            self.pasted.push(text.to_string());
            Ok(())
        }
    }

    fn s(t: &str) -> Option<String> {
        Some(t.to_string())
    }

    fn cut(text: &str) -> Option<&str> {
        find_last_boundary(text).map(|e| &text[..e])
    }

    #[test]
    fn boundary_basic_and_none() {
        assert_eq!(cut("Hello there. How are"), Some("Hello there."));
        assert_eq!(cut("no terminator here"), None);
        assert_eq!(cut("One. Two. Three"), Some("One. Two."));
        assert_eq!(cut(""), None);
    }

    #[test]
    fn boundary_at_end_of_segment() {
        assert_eq!(cut("All done."), Some("All done."));
        assert_eq!(cut("Really?"), Some("Really?"));
        assert_eq!(cut("Stop!"), Some("Stop!"));
    }

    #[test]
    fn boundary_question_and_exclaim_mid_text() {
        assert_eq!(cut("Is it ready? I think so"), Some("Is it ready?"));
        assert_eq!(cut("Wow! That works fine"), Some("Wow!"));
    }

    #[test]
    fn boundary_closing_quotes_and_brackets() {
        assert_eq!(cut("He said \"go.\" Then left"), Some("He said \"go.\""));
        assert_eq!(cut("(See above.) Next up"), Some("(See above.)"));
        assert_eq!(cut("She asked “why?” and left"), Some("She asked “why?”"));
    }

    #[test]
    fn boundary_skips_decimals_urls_files_emails() {
        assert_eq!(cut("It costs 3.5 dollars"), None);
        assert_eq!(cut("Visit example.com for more"), None);
        assert_eq!(cut("Open notes.txt now"), None);
        assert_eq!(cut("Mail me at a.b@c.org today"), None);
        assert_eq!(
            cut("Go to www.site.com/page. Then stop"),
            Some("Go to www.site.com/page.")
        );
    }

    #[test]
    fn boundary_skips_abbreviations_and_initials() {
        assert_eq!(cut("Ask Mr. Smith about it"), None);
        assert_eq!(cut("Ask Dr. Jones about it"), None);
        assert_eq!(cut("Mrs. Lee is here"), None);
        assert_eq!(cut("Use tools, e.g. a hammer"), None);
        assert_eq!(cut("That is, i.e. the end"), None);
        assert_eq!(cut("Cats vs. dogs is old"), None);
        assert_eq!(cut("Written by J. Smith today"), None);
        assert_eq!(cut("The U.S. economy grew"), None);
        // A real boundary before the abbreviation still counts.
        assert_eq!(cut("Done. Ask Dr. Jones"), Some("Done."));
    }

    #[test]
    fn boundary_etc_depends_on_next_word() {
        assert_eq!(cut("Apples, pears, etc. and more"), None);
        assert_eq!(
            cut("Apples, pears, etc. Then we left"),
            Some("Apples, pears, etc.")
        );
        assert_eq!(cut("Apples, pears, etc."), Some("Apples, pears, etc."));
    }

    #[test]
    fn boundary_ellipsis() {
        assert_eq!(cut("Well… maybe not"), None);
        assert_eq!(cut("Well... maybe not"), None);
        assert_eq!(cut("Well... Maybe not"), Some("Well..."));
        assert_eq!(cut("I wonder…"), Some("I wonder…"));
        assert_eq!(cut("I wonder... "), Some("I wonder..."));
    }

    #[test]
    fn separator_rules() {
        assert_eq!(separator_before("", "Hello."), "");
        assert_eq!(separator_before("Hi.", "Next."), " ");
        assert_eq!(separator_before("Hi.", "."), "");
        assert_eq!(separator_before("Hi.", ", and"), "");
        assert_eq!(separator_before("Hi.\n\n", "Next."), "");
        assert_eq!(separator_before("Hi.", "\n\n"), "");
    }

    #[test]
    fn end_path_composition() {
        assert_eq!(compose_paste("", "Hello."), "Hello. ");
        assert_eq!(compose_paste("Hi.", "Next one."), " Next one. ");
        assert_eq!(compose_paste("Hi.", ""), " ");
        assert_eq!(compose_full("", "Hello."), "Hello.");
        assert_eq!(compose_full("Hi.", "Next."), "Hi. Next.");
        assert_eq!(compose_full("Hi.", ""), "Hi.");
        assert_eq!(join_nonempty("", "b"), "b");
        assert_eq!(join_nonempty("a", ""), "a");
        assert_eq!(join_nonempty("a", "b"), "a b");
    }

    #[test]
    fn pastes_complete_sentences_and_keeps_remainder() {
        let mut host = FakeHost::default();
        let mut core = LiveCore::new();
        core.on_result(&mut host, 0, s("Hello there. I was thinking"));
        assert_eq!(host.pasted, vec!["Hello there."]);
        core.on_result(&mut host, 1, s("about lunch."));
        assert_eq!(
            host.pasted,
            vec!["Hello there.", " I was thinking about lunch."]
        );
        let out = core.outcome();
        assert_eq!(out.pending, "");
        assert_eq!(out.next_index, 2);
        assert_eq!(out.pasted_clean, "Hello there. I was thinking about lunch.");
    }

    #[test]
    fn no_boundary_pastes_nothing_and_stays_pending() {
        let mut host = FakeHost::default();
        let mut core = LiveCore::new();
        core.on_result(&mut host, 0, s("and then we went"));
        core.on_result(&mut host, 1, s("to the store"));
        assert!(host.pasted.is_empty());
        let out = core.outcome();
        assert_eq!(out.pending, "and then we went to the store");
        assert_eq!(out.next_index, 2);
    }

    #[test]
    fn out_of_order_results_wait_for_the_missing_index() {
        let mut host = FakeHost::default();
        let mut core = LiveCore::new();
        core.on_result(&mut host, 1, s("Second one."));
        assert!(host.pasted.is_empty());
        core.on_result(&mut host, 0, s("First one."));
        assert_eq!(host.pasted, vec!["First one.", " Second one."]);
    }

    #[test]
    fn failed_segment_stops_live_mode_for_good() {
        let mut host = FakeHost::default();
        let mut core = LiveCore::new();
        core.on_result(&mut host, 0, s("Fine. Tail of zero"));
        core.on_result(&mut host, 1, None);
        core.on_result(&mut host, 2, s("Never pasted."));
        assert_eq!(host.pasted, vec!["Fine."]);
        assert_eq!(core.stop_reason(), Some(StopReason::SegmentFailed));
        let out = core.outcome();
        assert_eq!(out.pending, "Tail of zero");
        // The end path retries from the failed index.
        assert_eq!(out.next_index, 1);
    }

    #[test]
    fn cancel_stops_pasting() {
        let mut host = FakeHost::default();
        let mut core = LiveCore::new();
        core.on_result(&mut host, 0, s("One."));
        host.cancelled = true;
        core.on_result(&mut host, 1, s("Two."));
        assert_eq!(host.pasted, vec!["One."]);
        assert_eq!(core.stop_reason(), Some(StopReason::Cancelled));
    }

    #[test]
    fn garbage_chunk_stops_live_mode_and_is_kept_pending() {
        let mut host = FakeHost {
            garbage_if_contains: Some("loop"),
            ..Default::default()
        };
        let mut core = LiveCore::new();
        core.on_result(&mut host, 0, s("Good one."));
        core.on_result(&mut host, 1, s("loop loop loop."));
        core.on_result(&mut host, 2, s("Later sentence."));
        assert_eq!(host.pasted, vec!["Good one."]);
        assert_eq!(core.stop_reason(), Some(StopReason::Garbage));
        let out = core.outcome();
        assert_eq!(out.pending, "loop loop loop.");
        assert_eq!(out.next_index, 2);
    }

    #[test]
    fn paste_failure_stops_and_keeps_text() {
        let mut host = FakeHost {
            fail_paste: true,
            ..Default::default()
        };
        let mut core = LiveCore::new();
        core.on_result(&mut host, 0, s("Cannot paste this."));
        assert_eq!(core.stop_reason(), Some(StopReason::PasteFailed));
        let out = core.outcome();
        assert_eq!(out.pending, "Cannot paste this.");
        assert!(out.pasted_clean.is_empty());
    }

    #[test]
    fn focus_change_stops_live_mode() {
        let mut host = FakeHost {
            focus: Some("Notes".into()),
            ..Default::default()
        };
        let mut core = LiveCore::new();
        core.capture_focus(&mut host);
        core.on_result(&mut host, 0, s("In notes."));
        host.focus = Some("Slack".into());
        core.on_result(&mut host, 1, s("In slack."));
        assert_eq!(host.pasted, vec!["In notes."]);
        assert_eq!(core.stop_reason(), Some(StopReason::FocusChanged));
        assert_eq!(core.outcome().pending, "In slack.");
    }

    #[test]
    fn unknown_focus_never_blocks() {
        let mut host = FakeHost::default();
        let mut core = LiveCore::new();
        core.capture_focus(&mut host);
        host.focus = Some("Anything".into());
        core.on_result(&mut host, 0, s("Still pastes."));
        assert_eq!(host.pasted, vec!["Still pastes."]);
    }

    #[test]
    fn empty_segments_are_consumed() {
        let mut host = FakeHost::default();
        let mut core = LiveCore::new();
        core.on_result(&mut host, 0, s("   "));
        core.on_result(&mut host, 1, s("Hi."));
        assert_eq!(host.pasted, vec!["Hi."]);
        assert_eq!(core.outcome().next_index, 2);
    }

    #[test]
    fn strip_prefix_for_whole_recording_fallback() {
        assert_eq!(
            strip_pasted_prefix("Hello there. How are you today?", "Hello there."),
            Some("How are you today?".into())
        );
        assert_eq!(
            strip_pasted_prefix("hello, there how are you", "Hello there."),
            Some("how are you".into())
        );
        assert_eq!(
            strip_pasted_prefix("Something else entirely", "Hello there."),
            None
        );
        assert_eq!(
            strip_pasted_prefix("Hello there.", "Hello there."),
            Some(String::new())
        );
    }
}
