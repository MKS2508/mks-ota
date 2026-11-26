//! When to apply an update — decided on the client, never by the hub.
//!
//! The hub only publishes an [`Urgency`] with each version. What that means
//! for an artifact depends on **how it applies** ([`ApplyKind`]), not on its
//! format — a frontend bundle is `Hot`, an AppImage is `Restart`, and a
//! future Nix generation (TR-33 of `tpv-el-haido2`) will be `Restart` too,
//! so this table does not change when a new format arrives. [`decide`]:
//!
//! | | `normal` | `urgent` | `forced` |
//! |---|---|---|---|
//! | `Hot` (e.g. frontend bundle) | ask | apply when idle | apply when idle |
//! | `Restart` (e.g. AppImage) | ask | ask (insistently) | apply when idle |
//!
//! That is [`PolicyTable::DEFAULT`]. An app may opt into another table with
//! [`decide_with`] — [`PolicyTable::AUTO_URGENT`] turns `urgent × Restart`
//! into apply-when-idle for apps whose idle hook covers restarts.
//!
//! "Insistently" is UI the app builds from the urgency itself (no
//! indefinite "later"); the crate only distinguishes asking from applying.
//!
//! "Idle" belongs to the app: it implements [`IdleHook`] with its own
//! exceptions (an open sale, a live agent session…). The default is
//! [`NeverIdle`]: an app that does not define idle never gets anything
//! applied on its own. [`when_idle`] waits for the hook and runs the app's
//! apply closure once. That closure is opaque: how to apply (hot reload,
//! `execve` + [`crate::install::full`]'s AppImage `trial`, a Nix profile
//! switch, a daemon swap) and how to roll back stay with the caller — the
//! crate has no generic daemon restart, and the `trial` rollback is the
//! AppImage's own (a path-based file contract); Nix installs roll back
//! through their profile generations instead.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::manifest::Urgency;

/// How applying an artifact affects the running app — the only thing the
/// policy looks at. `#[non_exhaustive]`: match it with a `_` arm outside
/// this crate.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApplyKind {
    /// Applied inside the running process, in seconds (a partial frontend
    /// bundle: reload the webview).
    Hot,
    /// Applying it restarts the process (an AppImage swap + `execve`; a Nix
    /// generation switch).
    Restart,
}

/// What the app should do with a downloaded and verified artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Decision {
    /// Show it to a human and let them choose when.
    Ask,
    /// Apply it on its own as soon as the app's [`IdleHook`] says idle (see
    /// [`when_idle`]). Still never without a hook that says so.
    ApplyWhenIdle,
}

/// The default policy table (see the module docs). Same as
/// `decide_with(&PolicyTable::DEFAULT, urgency, kind)` — unchanged since
/// 0.5, so existing callers (tpv-el-haido2) keep their behaviour.
pub fn decide(urgency: Urgency, kind: ApplyKind) -> Decision {
    decide_with(&PolicyTable::DEFAULT, urgency, kind)
}

/// A policy table an app can opt into instead of the default one. Each row
/// is indexed `[Hot, Restart]`.
///
/// The crate still never applies anything without the app's [`IdleHook`]:
/// a table only says *which* combinations go through [`when_idle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PolicyTable {
    pub normal: [Decision; 2],
    pub urgent: [Decision; 2],
    pub forced: [Decision; 2],
}

impl PolicyTable {
    /// The module-docs table: urgent restarts still ask.
    pub const DEFAULT: PolicyTable = PolicyTable {
        normal: [Decision::Ask, Decision::Ask],
        urgent: [Decision::ApplyWhenIdle, Decision::Ask],
        forced: [Decision::ApplyWhenIdle, Decision::ApplyWhenIdle],
    };

    /// `DEFAULT` except `urgent × Restart = ApplyWhenIdle`: for apps whose
    /// idle hook already knows when a restart interrupts nothing (no live
    /// sessions), so an urgent fix does not wait for a click.
    pub const AUTO_URGENT: PolicyTable = PolicyTable {
        normal: [Decision::Ask, Decision::Ask],
        urgent: [Decision::ApplyWhenIdle, Decision::ApplyWhenIdle],
        forced: [Decision::ApplyWhenIdle, Decision::ApplyWhenIdle],
    };
}

impl Default for PolicyTable {
    fn default() -> Self {
        PolicyTable::DEFAULT
    }
}

/// [`decide`] against an app-chosen table.
pub fn decide_with(table: &PolicyTable, urgency: Urgency, kind: ApplyKind) -> Decision {
    let row = match urgency {
        Urgency::Normal => &table.normal,
        Urgency::Urgent => &table.urgent,
        Urgency::Forced => &table.forced,
    };
    match kind {
        ApplyKind::Hot => row[0],
        ApplyKind::Restart => row[1],
    }
}

/// The app's definition of "nothing would be interrupted right now".
///
/// Called from the [`when_idle`] thread: keep it cheap and non-blocking
/// (read an atomic or a snapshot the app keeps up to date). Closures
/// `Fn() -> bool` implement it too.
pub trait IdleHook: Send + Sync + 'static {
    fn is_idle(&self) -> bool;
}

/// The safe default: never idle, so nothing is ever applied automatically.
#[derive(Debug, Clone, Copy, Default)]
pub struct NeverIdle;

impl IdleHook for NeverIdle {
    fn is_idle(&self) -> bool {
        false
    }
}

impl<F: Fn() -> bool + Send + Sync + 'static> IdleHook for F {
    fn is_idle(&self) -> bool {
        self()
    }
}

#[derive(Debug, Default)]
struct State {
    nudged: bool,
    cancelled: bool,
    finished: bool,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

/// A pending "apply when idle" for one artifact. [`WhenIdle::cancel`] ends it
/// and joins the thread; dropping it also cancels, without waiting.
#[must_use = "dropping a WhenIdle cancels it"]
#[derive(Debug)]
pub struct WhenIdle {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl WhenIdle {
    /// Asks the hook now instead of at the next tick — call it when the app
    /// knows its idle state just changed (a sale closed, a session ended).
    pub fn nudge(&self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.nudged = true;
        self.shared.wake.notify_all();
    }

    /// Whether the apply closure already ran (successfully or not) — once it
    /// has, this `WhenIdle` is spent.
    pub fn is_finished(&self) -> bool {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished
    }

    /// Cancels and joins. If the apply closure is already running, waits for
    /// it to return (it is never interrupted halfway).
    pub fn cancel(mut self) {
        self.signal_cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn signal_cancel(&self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cancelled = true;
        self.shared.wake.notify_all();
    }
}

impl Drop for WhenIdle {
    fn drop(&mut self) {
        self.signal_cancel();
    }
}

/// Runs `apply` once, as soon as `hook` says idle.
///
/// Asks the hook right away, then every `every` and on every
/// [`WhenIdle::nudge`]. When it answers idle, asks **once more** right
/// before calling `apply`, so a state that flipped back in between is not
/// interrupted. `apply` runs on the `mks-ota-when-idle` thread, exactly once;
/// an `Err` is logged and ends this `WhenIdle` (the app's next update cycle
/// arms a new one). No global state: one `WhenIdle` per artifact.
pub fn when_idle<H, F>(hook: Arc<H>, every: Duration, apply: F) -> WhenIdle
where
    H: IdleHook + ?Sized,
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    let shared = Arc::new(Shared::default());
    let worker = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("mks-ota-when-idle".into())
        .spawn(move || run(&worker, hook.as_ref(), every, apply))
        .map_err(|err| {
            eprintln!("[mks-ota policy] could not spawn when_idle, nothing will auto-apply: {err}")
        })
        .ok();
    WhenIdle { shared, thread }
}

fn run<H, F>(shared: &Shared, hook: &H, every: Duration, apply: F)
where
    H: IdleHook + ?Sized,
    F: FnOnce() -> Result<(), String>,
{
    let mut first = true;
    loop {
        {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if !first && !st.nudged && !st.cancelled {
                st = shared
                    .wake
                    .wait_timeout(st, every)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            first = false;
            if st.cancelled {
                return;
            }
            st.nudged = false;
        }

        if !hook.is_idle() {
            continue;
        }
        // Second question right before acting: idle may have ended while the
        // first answer was being acted upon.
        if shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
            || !hook.is_idle()
        {
            continue;
        }
        if let Err(err) = apply() {
            eprintln!("[mks-ota policy] apply-when-idle failed: {err}");
        }
        shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished = true;
        return;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;

    #[test]
    fn the_decision_table() {
        use ApplyKind::{Hot, Restart};
        use Decision::{ApplyWhenIdle, Ask};
        let cases = [
            (Urgency::Normal, Hot, Ask),
            (Urgency::Normal, Restart, Ask),
            (Urgency::Urgent, Hot, ApplyWhenIdle),
            (Urgency::Urgent, Restart, Ask),
            (Urgency::Forced, Hot, ApplyWhenIdle),
            (Urgency::Forced, Restart, ApplyWhenIdle),
        ];
        for (urgency, kind, expected) in cases {
            assert_eq!(decide(urgency, kind), expected, "{urgency:?} × {kind:?}");
        }
    }

    #[test]
    fn default_table_is_what_decide_always_was() {
        assert_eq!(PolicyTable::default(), PolicyTable::DEFAULT);
        for urgency in [Urgency::Normal, Urgency::Urgent, Urgency::Forced] {
            for kind in [ApplyKind::Hot, ApplyKind::Restart] {
                assert_eq!(
                    decide(urgency, kind),
                    decide_with(&PolicyTable::DEFAULT, urgency, kind)
                );
            }
        }
    }

    #[test]
    fn auto_urgent_restart_aplica_en_idle() {
        use ApplyKind::{Hot, Restart};
        use Decision::{ApplyWhenIdle, Ask};
        let t = &PolicyTable::AUTO_URGENT;
        let cases = [
            (Urgency::Normal, Hot, Ask),
            (Urgency::Normal, Restart, Ask),
            (Urgency::Urgent, Hot, ApplyWhenIdle),
            (Urgency::Urgent, Restart, ApplyWhenIdle),
            (Urgency::Forced, Hot, ApplyWhenIdle),
            (Urgency::Forced, Restart, ApplyWhenIdle),
        ];
        for (urgency, kind, expected) in cases {
            assert_eq!(decide_with(t, urgency, kind), expected, "{urgency:?} × {kind:?}");
        }
    }

    fn counting_apply() -> (
        Arc<AtomicUsize>,
        impl FnOnce() -> Result<(), String> + Send + 'static,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        (calls, move || {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    #[test]
    fn never_idle_never_applies() {
        let (calls, apply) = counting_apply();
        let w = when_idle(Arc::new(NeverIdle), Duration::from_millis(10), apply);
        w.nudge();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!w.is_finished());
        w.cancel();
    }

    #[test]
    fn becoming_idle_plus_a_nudge_applies_promptly_and_once() {
        let idle = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&idle);
        let hook = Arc::new(move || flag.load(Ordering::SeqCst));
        let (tx, rx) = mpsc::channel();
        let w = when_idle(hook, Duration::from_secs(30), move || {
            tx.send(Instant::now()).unwrap();
            Ok(())
        });
        thread::sleep(Duration::from_millis(50));
        assert!(rx.try_recv().is_err(), "not idle yet");

        idle.store(true, Ordering::SeqCst);
        let nudged = Instant::now();
        w.nudge();
        let applied = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("applied after the nudge");
        assert!(
            applied - nudged < Duration::from_millis(50),
            "took {:?}",
            applied - nudged
        );
        thread::sleep(Duration::from_millis(50));
        assert!(rx.try_recv().is_err(), "apply runs exactly once");
        assert!(w.is_finished());
        w.cancel();
    }

    #[test]
    fn already_idle_applies_without_waiting_for_the_first_tick() {
        let (calls, apply) = counting_apply();
        let w = when_idle(Arc::new(|| true), Duration::from_secs(30), apply);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        w.cancel();
    }

    #[test]
    fn the_tick_asks_again_without_a_nudge() {
        let idle = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&idle);
        let (calls, apply) = counting_apply();
        let w = when_idle(
            Arc::new(move || flag.load(Ordering::SeqCst)),
            Duration::from_millis(30),
            apply,
        );
        thread::sleep(Duration::from_millis(60));
        idle.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(150));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        w.cancel();
    }

    /// Idle on the first question, busy on the second: the re-check wins.
    struct FlipsBack {
        asked: AtomicUsize,
    }
    impl IdleHook for FlipsBack {
        fn is_idle(&self) -> bool {
            // true, false, false, false…
            self.asked.fetch_add(1, Ordering::SeqCst) == 0
        }
    }

    #[test]
    fn idle_ending_between_the_two_questions_does_not_apply() {
        let hook = Arc::new(FlipsBack {
            asked: AtomicUsize::new(0),
        });
        let (calls, apply) = counting_apply();
        let w = when_idle(Arc::clone(&hook), Duration::from_millis(10), apply);
        thread::sleep(Duration::from_millis(150));
        assert!(
            hook.asked.load(Ordering::SeqCst) >= 2,
            "it asked twice at least"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        w.cancel();
    }

    #[test]
    fn cancel_without_applying_ends_the_thread() {
        let (calls, apply) = counting_apply();
        let w = when_idle(Arc::new(NeverIdle), Duration::from_secs(30), apply);
        let started = Instant::now();
        w.cancel(); // would hang ~30 s if the wait were not woken
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_failed_apply_is_logged_and_ends_the_when_idle() {
        let asked = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&asked);
        let w = when_idle(
            Arc::new(move || {
                a.fetch_add(1, Ordering::SeqCst);
                true
            }),
            Duration::from_millis(10),
            || Err("boom".into()),
        );
        thread::sleep(Duration::from_millis(100));
        assert!(w.is_finished());
        assert_eq!(
            asked.load(Ordering::SeqCst),
            2,
            "no retries after a failed apply"
        );
        w.cancel();
    }
}
