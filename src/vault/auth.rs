//! Who may see and change saved passwords: the gate in front of `prism://passwords`.
//!
//! This is apart from the vault's own lock. The vault is locked while its key
//! is not in memory, which only happens with a master password. The gate asks
//! again who is at the keyboard, although the key is there, before a password
//! is shown, copied, changed, deleted or exported.
//!
//! How the user proves it, in this order (see `app::passwords::require`):
//!
//! 1. A vault that is locked needs the master password. Nothing else can
//!    decrypt it, so the system is not asked as well.
//! 2. Otherwise the system asks, through Polkit (`system::polkit`).
//! 3. If the system cannot ask (no Polkit, no policy file, no authentication
//!    agent in the session), the master password is asked for instead.
//! 4. Without a master password either, the user is told to set one.
//!
//! A user who cancels the system's question, or fails it, stays locked out: that
//! is an answer, and must not lead to another, perhaps easier, question.
//!
//! Every master password goes through [`AuthGate::try_master`], also where only
//! the vault is opened. After [`FREE_TRIES`] wrong ones in a row it looks at no
//! other for a while. The system's own question is not held up by this: PAM
//! has its own limit. The count is kept in memory, so it ends with Prism.
//!
//! Every change of the lock goes through [`AuthGate`]. Times are `Instant`s, so
//! changing the clock does nothing. `Instant` stands still while the computer
//! sleeps, which is why sleeping locks the gate (`system::desktop::watch_absence`).

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// How long an edit may take that was allowed under [`Reauth::EveryTime`].
const EDIT_TIME: Duration = Duration::from_secs(5 * 60);

/// Wrong master passwords in a row that cost no wait.
const FREE_TRIES: u32 = 4;

/// The wait after the `wrong`th wrong master password in a row.
fn wait_after(wrong: u32) -> Option<Duration> {
    let seconds = match wrong.checked_sub(FREE_TRIES)? {
        0 => return None,
        1 => 30,
        2 => 60,
        _ => 5 * 60,
    };
    Some(Duration::from_secs(seconds))
}

/// How long one authentication lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Reauth {
    EveryTime,
    OneMinute,
    #[default]
    TwoMinutes,
    FiveMinutes,
    UntilTabCloses,
}

/// Why an action was not allowed; the text is meant for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The user closed the question, or locked the page while it was open.
    Cancelled,
    /// The system asked and the answer was wrong, or its rules forbid it.
    Denied,
    /// Another question is still on the screen.
    Busy,
    /// Ask for the master password and try again with it.
    NeedsMaster,
    /// Neither the system nor a master password can tell who this is.
    NeedsSetup,
    WrongMaster,
    /// Too many wrong master passwords: none is looked at for this long.
    LockedOut(Duration),
}

impl Refused {
    /// What the page has to ask the user for, if that would help.
    pub fn need(self) -> Option<&'static str> {
        match self {
            Refused::NeedsMaster => Some("master"),
            Refused::NeedsSetup => Some("setup"),
            _ => None,
        }
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Cancelled => "Canceled. Your passwords stay locked.",
            Refused::Denied => "The system could not confirm that it is you. Your passwords stay locked.",
            Refused::Busy => "Answer the question that is already open first.",
            Refused::NeedsMaster => "Enter your master password.",
            Refused::NeedsSetup => {
                "Prism cannot check that it is you: this system offers no way to ask for your password. \
                 Set a master password in Settings → Passwords, then try again."
            }
            Refused::WrongMaster => "Wrong master password.",
            Refused::LockedOut(left) => {
                let seconds = left.as_millis().div_ceil(1000);
                return write!(f, "Too many wrong master passwords. Try again in {}:{:02}.", seconds / 60, seconds % 60);
            }
        })
    }
}
impl std::error::Error for Refused {}

/// What came of asking the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemCheck {
    Granted,
    /// The user dismissed the question.
    Cancelled,
    /// Asked and not confirmed.
    Denied,
    /// Polkit wants to ask, but no agent in the session can show the question.
    AgentMissing,
    /// Polkit cannot be reached or does not know Prism's action.
    Unavailable(String),
}

/// Whether the system's answer settles it, and what to do if not.
pub fn decide(check: &SystemCheck, has_master: bool) -> Result<(), Refused> {
    match check {
        SystemCheck::Granted => Ok(()),
        SystemCheck::Cancelled => Err(Refused::Cancelled),
        SystemCheck::Denied => Err(Refused::Denied),
        SystemCheck::AgentMissing | SystemCheck::Unavailable(_) if has_master => Err(Refused::NeedsMaster),
        SystemCheck::AgentMissing | SystemCheck::Unavailable(_) => Err(Refused::NeedsSetup),
    }
}

/// What the page shows in its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Locked,
    For(Duration),
    UntilTabCloses,
}

#[derive(Debug, Clone, Copy)]
enum Unlocked {
    Until(Instant),
    UntilTabCloses,
}

#[derive(Default)]
struct State {
    unlocked: Option<Unlocked>,
    /// The login being edited under [`Reauth::EveryTime`]: opening and saving it is one action.
    editing: Option<(i64, Instant)>,
    asking: bool,
    /// Wrong master passwords since the last right one.
    wrong_masters: u32,
    /// Until then no master password is looked at.
    master_held: Option<Instant>,
}

/// The one place that knows whether saved passwords may be shown.
pub struct AuthGate {
    state: Mutex<State>,
    /// Held while a master password is looked at: one at a time, so that many at once are not many free tries.
    trying: Mutex<()>,
    /// Counts [`AuthGate::lock`], so that a question that was open then no longer unlocks.
    locks: watch::Sender<u64>,
}

impl Default for AuthGate {
    fn default() -> Self {
        Self { state: Mutex::default(), trying: Mutex::default(), locks: watch::Sender::new(0) }
    }
}

/// A question on its way to the user. Only one is open at a time.
pub struct Attempt<'a> {
    gate: &'a AuthGate,
    locks: u64,
}

impl AuthGate {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self, now: Instant) -> Status {
        let mut state = self.state();
        match state.unlocked {
            Some(Unlocked::UntilTabCloses) => Status::UntilTabCloses,
            Some(Unlocked::Until(end)) if now < end => Status::For(end - now),
            _ => {
                state.unlocked = None;
                Status::Locked
            }
        }
    }

    /// Whether protected actions need no question right now. Asking does not extend the time.
    pub fn allows(&self, now: Instant) -> bool {
        self.status(now) != Status::Locked
    }

    /// Before the user is asked.
    pub fn begin(&self) -> Result<Attempt<'_>, Refused> {
        let mut state = self.state();
        if std::mem::replace(&mut state.asking, true) {
            return Err(Refused::Busy);
        }
        Ok(Attempt { gate: self, locks: *self.locks.borrow() })
    }

    /// How long no master password is looked at, if there were too many wrong ones.
    pub fn master_wait(&self, now: Instant) -> Option<Duration> {
        self.state().master_held.and_then(|end| end.checked_duration_since(now)).filter(|left| !left.is_zero())
    }

    /// Let `unlock` look at a master password, unless there were too many wrong
    /// ones; then it is not called, which also saves the slow key derivation.
    /// Only [`Refused::WrongMaster`] counts, not a vault that cannot be read.
    pub fn try_master(&self, now: impl Fn() -> Instant, unlock: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let _one = self.trying.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(left) = self.master_wait(now()) {
            return Err(Refused::LockedOut(left).into());
        }
        let result = unlock();
        let mut state = self.state();
        match &result {
            Ok(()) => (state.wrong_masters, state.master_held) = (0, None),
            Err(err) if err.downcast_ref() == Some(&Refused::WrongMaster) => {
                state.wrong_masters = state.wrong_masters.saturating_add(1);
                if let Some(wait) = wait_after(state.wrong_masters) {
                    state.master_held = Some(now() + wait);
                    return Err(Refused::LockedOut(wait).into());
                }
            }
            Err(_) => {}
        }
        result
    }

    /// Forget every permission, and call off a question that is still open.
    pub fn lock(&self) {
        let mut state = self.state();
        (state.unlocked, state.editing) = (None, None);
        self.locks.send_modify(|n| *n += 1);
    }

    /// Let the login just opened for editing be saved without another question.
    pub fn start_edit(&self, id: i64, now: Instant) {
        self.state().editing = Some((id, now + EDIT_TIME));
    }

    pub fn is_editing(&self, id: i64, now: Instant) -> bool {
        self.state().editing.is_some_and(|(editing, end)| editing == id && now < end)
    }

    pub fn end_edit(&self) {
        self.state().editing = None;
    }
}

impl Attempt<'_> {
    /// The user proved who they are. The time runs from `now` and is never extended.
    pub fn succeed(self, timeout: Reauth, now: Instant) -> Result<(), Refused> {
        let mut state = self.gate.state();
        if *self.gate.locks.borrow() != self.locks {
            return Err(Refused::Cancelled);
        }
        let minutes = |n: u64| Some(Unlocked::Until(now + Duration::from_secs(n * 60)));
        state.unlocked = match timeout {
            Reauth::EveryTime => None,
            Reauth::OneMinute => minutes(1),
            Reauth::TwoMinutes => minutes(2),
            Reauth::FiveMinutes => minutes(5),
            Reauth::UntilTabCloses => Some(Unlocked::UntilTabCloses),
        };
        Ok(())
    }

    /// Waits until the gate is locked, which makes the answer worthless.
    pub async fn overtaken(&self) {
        let mut locks = self.gate.locks.subscribe();
        let _ = locks.wait_for(|n| *n != self.locks).await;
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.gate.state().asking = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn unlocked(timeout: Reauth, now: Instant) -> AuthGate {
        let gate = AuthGate::default();
        gate.begin().unwrap().succeed(timeout, now).unwrap();
        gate
    }

    #[test]
    fn a_new_gate_is_locked() {
        assert_eq!(AuthGate::default().status(Instant::now()), Status::Locked);
    }

    #[test]
    fn the_window_is_counted_from_the_authentication() {
        let start = Instant::now();
        for (timeout, seconds) in [(Reauth::OneMinute, 60), (Reauth::TwoMinutes, 120), (Reauth::FiveMinutes, 300)] {
            let gate = unlocked(timeout, start);
            assert_eq!(gate.status(start), Status::For(SECOND * seconds));
            assert!(gate.allows(start + SECOND * (seconds - 1)), "{timeout:?}");
            assert!(!gate.allows(start + SECOND * seconds), "{timeout:?}");
        }
    }

    #[test]
    fn using_it_does_not_extend_the_window() {
        let start = Instant::now();
        let gate = unlocked(Reauth::OneMinute, start);
        for second in 0..60 {
            assert!(gate.allows(start + SECOND * second));
        }
        assert_eq!(gate.status(start + SECOND * 59), Status::For(SECOND));
        assert!(!gate.allows(start + SECOND * 60));
        // Over is over, whatever time is asked about next.
        assert!(!gate.allows(start));
    }

    #[test]
    fn every_time_leaves_nothing_open() {
        let now = Instant::now();
        assert_eq!(unlocked(Reauth::EveryTime, now).status(now), Status::Locked);
    }

    #[test]
    fn until_the_tab_closes_has_no_end_but_the_lock() {
        let now = Instant::now();
        let gate = unlocked(Reauth::UntilTabCloses, now);
        assert_eq!(gate.status(now + SECOND * 86_400), Status::UntilTabCloses);
        gate.lock();
        assert_eq!(gate.status(now), Status::Locked);
    }

    #[test]
    fn locking_ends_the_window_early() {
        let now = Instant::now();
        let gate = unlocked(Reauth::FiveMinutes, now);
        assert!(gate.allows(now));
        gate.lock();
        assert!(!gate.allows(now));
    }

    #[test]
    fn a_question_from_before_the_lock_does_not_unlock() {
        let now = Instant::now();
        let gate = AuthGate::default();
        let attempt = gate.begin().unwrap();
        gate.lock();
        assert_eq!(attempt.succeed(Reauth::TwoMinutes, now), Err(Refused::Cancelled));
        assert!(!gate.allows(now));
        // The next one does.
        gate.begin().unwrap().succeed(Reauth::TwoMinutes, now).unwrap();
        assert!(gate.allows(now));
    }

    #[tokio::test]
    async fn a_lock_calls_off_the_open_question() {
        let gate = AuthGate::default();
        let attempt = gate.begin().unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(20), attempt.overtaken()).await.is_err());
        gate.lock();
        tokio::time::timeout(SECOND, attempt.overtaken()).await.expect("the lock is noticed");
    }

    #[test]
    fn only_one_question_is_open() {
        let gate = AuthGate::default();
        let first = gate.begin().unwrap();
        assert_eq!(gate.begin().err(), Some(Refused::Busy));
        drop(first);
        assert!(gate.begin().is_ok());
    }

    #[test]
    fn an_edit_is_one_action() {
        let now = Instant::now();
        let gate = unlocked(Reauth::EveryTime, now);
        gate.start_edit(7, now);
        assert!(gate.is_editing(7, now) && !gate.is_editing(8, now));
        assert!(!gate.allows(now), "an edit opens nothing else");
        assert!(!gate.is_editing(7, now + EDIT_TIME));
        gate.start_edit(7, now);
        gate.end_edit();
        assert!(!gate.is_editing(7, now));
        gate.start_edit(7, now);
        gate.lock();
        assert!(!gate.is_editing(7, now));
    }

    fn wrong(gate: &AuthGate, now: Instant) -> Refused {
        *gate.try_master(|| now, || Err(Refused::WrongMaster.into())).unwrap_err().downcast_ref().unwrap()
    }

    /// Enter `count` wrong passwords, each as soon as it is allowed; returns when the last one was.
    fn wrong_times(gate: &AuthGate, count: usize, mut now: Instant) -> Instant {
        for _ in 0..count {
            now += gate.master_wait(now).unwrap_or_default();
            wrong(gate, now);
        }
        now
    }

    #[test]
    fn four_wrong_master_passwords_cost_no_wait() {
        let (gate, now) = (AuthGate::default(), Instant::now());
        for _ in 0..4 {
            assert_eq!(wrong(&gate, now), Refused::WrongMaster);
            assert_eq!(gate.master_wait(now), None);
        }
        assert_eq!(wrong(&gate, now), Refused::LockedOut(SECOND * 30));
    }

    #[test]
    fn the_wait_grows_to_five_minutes_and_no_further() {
        let gate = AuthGate::default();
        let mut now = wrong_times(&gate, 4, Instant::now());
        for seconds in [30, 60, 300, 300, 300] {
            assert_eq!(wrong(&gate, now), Refused::LockedOut(SECOND * seconds));
            assert_eq!(gate.master_wait(now + SECOND * (seconds - 1)), Some(SECOND));
            now += SECOND * seconds;
            assert_eq!(gate.master_wait(now), None);
        }
    }

    #[test]
    fn during_the_wait_no_password_is_looked_at() {
        let gate = AuthGate::default();
        let now = wrong_times(&gate, 5, Instant::now());
        for second in [0, 10, 29] {
            let refused = gate.try_master(|| now + SECOND * second, || panic!("the password was looked at")).unwrap_err();
            // Trying anyway makes it no longer either.
            assert_eq!(refused.downcast_ref(), Some(&Refused::LockedOut(SECOND * (30 - second))));
        }
        gate.try_master(|| now + SECOND * 30, || Ok(())).unwrap();
    }

    #[test]
    fn the_wait_is_counted_from_the_answer() {
        let (gate, start) = (AuthGate::default(), Instant::now());
        wrong_times(&gate, 4, start);
        let clock = std::cell::Cell::new(start);
        let refused = gate.try_master(|| clock.get(), || {
            clock.set(start + SECOND * 2);
            Err(Refused::WrongMaster.into())
        });
        assert_eq!(refused.unwrap_err().downcast_ref(), Some(&Refused::LockedOut(SECOND * 30)));
        assert_eq!(gate.master_wait(start + SECOND * 2), Some(SECOND * 30));
    }

    #[test]
    fn the_right_master_password_starts_over() {
        for count in [4, 5, 7] {
            let gate = AuthGate::default();
            let now = wrong_times(&gate, count, Instant::now());
            let now = now + gate.master_wait(now).unwrap_or_default();
            gate.try_master(|| now, || Ok(())).unwrap();
            assert_eq!(gate.master_wait(now), None);
            for _ in 0..4 {
                assert_eq!(wrong(&gate, now), Refused::WrongMaster, "after {count}");
            }
            assert_eq!(wrong(&gate, now), Refused::LockedOut(SECOND * 30), "after {count}");
        }
    }

    #[test]
    fn only_wrong_master_passwords_count() {
        let (gate, now) = (AuthGate::default(), Instant::now());
        wrong_times(&gate, 4, now);
        for _ in 0..10 {
            assert_eq!(gate.try_master(|| now, || anyhow::bail!("the vault header is damaged")).unwrap_err().to_string(), "the vault header is damaged");
        }
        assert_eq!(gate.master_wait(now), None);
        assert_eq!(wrong(&gate, now), Refused::LockedOut(SECOND * 30));
    }

    #[test]
    fn the_system_and_the_master_password_do_not_share_the_wait() {
        let gate = AuthGate::default();
        let now = wrong_times(&gate, 5, Instant::now());
        gate.begin().unwrap().succeed(Reauth::TwoMinutes, now).unwrap();
        assert!(gate.allows(now), "the system can still be asked");
        assert_eq!(gate.master_wait(now), Some(SECOND * 30));
        gate.lock();
        assert_eq!(gate.master_wait(now), Some(SECOND * 30), "locking is not a way around it");
    }

    #[test]
    fn asking_many_times_at_once_gives_no_extra_tries() {
        let (gate, now) = (AuthGate::default(), Instant::now());
        let looked_at = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    gate.try_master(|| now, || {
                        looked_at.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(5));
                        Err(Refused::WrongMaster.into())
                    })
                });
            }
        });
        assert_eq!(looked_at.into_inner(), 5);
    }

    #[test]
    fn the_wait_is_shown_rounded_up() {
        for (millis, shown) in [(1, "0:01"), (29_001, "0:30"), (30_000, "0:30"), (60_000, "1:00"), (299_500, "5:00")] {
            let text = Refused::LockedOut(Duration::from_millis(millis)).to_string();
            assert!(text.ends_with(&format!("Try again in {shown}.")), "{millis}: {text}");
        }
    }

    #[test]
    fn only_a_system_that_cannot_ask_leads_to_the_master_password() {
        let cannot_ask = [SystemCheck::AgentMissing, SystemCheck::Unavailable("no bus".into())];
        for has_master in [true, false] {
            assert_eq!(decide(&SystemCheck::Granted, has_master), Ok(()));
            assert_eq!(decide(&SystemCheck::Cancelled, has_master), Err(Refused::Cancelled));
            assert_eq!(decide(&SystemCheck::Denied, has_master), Err(Refused::Denied));
        }
        for check in &cannot_ask {
            assert_eq!(decide(check, true), Err(Refused::NeedsMaster));
            assert_eq!(decide(check, false), Err(Refused::NeedsSetup));
        }
    }

    #[test]
    fn the_page_is_told_what_would_help() {
        assert_eq!(Refused::NeedsMaster.need(), Some("master"));
        assert_eq!(Refused::NeedsSetup.need(), Some("setup"));
        assert_eq!((Refused::Cancelled.need(), Refused::Denied.need()), (None, None));
        assert!(Refused::NeedsSetup.to_string().contains("Settings → Passwords"));
    }
}
