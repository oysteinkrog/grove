//! Why a new lane was not a snapshot of the base.
//!
//! With snapshot lanes on, a lane that is a plain checkout or a reflink copy
//! instead costs gigabytes of new files and a cold build. On 2026-11-20 a
//! stray `__pycache__` folder in the base had made 141 lanes in two days fall
//! back, and the one-line warning went unseen for ten days. So the reason is
//! kept here, printed as a block on stderr, and written into the lane's
//! `new` or `fork` event (`copy` and `fallback` fields in events.jsonl), and
//! as one line in `fallback.log` next to that log (time, tag, how, reason),
//! for a watcher.

use std::sync::Mutex;

static REASONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Remember why the snapshot path was not taken.
pub fn note(reason: impl Into<String>) {
    if let Ok(mut r) = REASONS.lock() {
        r.push(reason.into());
    }
}

/// The reasons noted so far, joined; clears them.
pub fn take() -> Option<String> {
    let mut r = REASONS.lock().ok()?;
    if r.is_empty() {
        return None;
    }
    let joined = r.join("; ");
    r.clear();
    Some(joined)
}

/// After a lane was made `how` ("snapshot", "reflink" or "checkout"):
/// when snapshot lanes are on and this is not a snapshot, print a block that
/// names the reason, and return the reason for the event log.
pub fn report(how: &str, tag: &str) -> Option<String> {
    let reason = take();
    if how == "snapshot" || !crate::git::snapshot::snapshot_enabled() {
        return None;
    }
    let reason = reason.unwrap_or_else(|| "no reason recorded".to_string());
    eprintln!();
    eprintln!("grove: WARNING: lane '{tag}' is a {how}, not a btrfs snapshot.");
    eprintln!("grove: it costs new disk space for every file and starts with a cold build.");
    eprintln!("grove: reason: {reason}");
    eprintln!("grove: fix the cause so the next lanes are snapshots again.");
    eprintln!();
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    crate::events::append_line_beside(
        "fallback.log",
        &format!("{now}\t{tag}\t{how}\t{}", reason.replace(['\n', '\t'], " ")),
    );
    Some(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_joins_and_clears() {
        note("one");
        note("two");
        assert_eq!(take().as_deref(), Some("one; two"));
        assert_eq!(take(), None);
    }
}
