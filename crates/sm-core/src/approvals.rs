//! Sign-in requests of browser extensions that wait for the user.
//!
//! The web server files a request ([`Approvals::ask`]) and the desktop
//! window shows it ([`Approvals::pending`]) and records the click
//! ([`Approvals::answer`]). The extension asks again every few seconds
//! and gets the decision on its next call. Without a window
//! ([`Approvals::has_ui`] is false) nothing can be approved.

use parking_lot::Mutex;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// A request nobody asks about any more is dropped after this long.
const ABANDONED: Duration = Duration::from_secs(30);
/// A request is never shown for longer than this.
const MAX_WAIT: Duration = Duration::from_secs(300);
/// An answer waits this long to be collected. A "Deny" also holds for
/// this long, so a denied client cannot bring the popup straight back.
const KEEP_ANSWER: Duration = Duration::from_secs(600);
/// Open popups at one time.
const MAX_PENDING: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// A session now; ask again after a restart.
    Allow,
    /// A session now and the client goes on the saved list.
    AlwaysAllow,
    Deny,
}

/// One request as the popup shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: u64,
    pub origin: String,
    pub client_id: String,
    pub name: String,
    pub peer: IpAddr,
}

/// What [`Approvals::ask`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// Waiting for the user; the id of the request.
    Pending(u64),
    Decided(Decision),
    /// Too many requests are waiting already.
    Busy,
}

struct Entry {
    req: ApprovalRequest,
    asked: Instant,
    seen: Instant,
    decided: Option<(Decision, Instant)>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    entries: Vec<Entry>,
}

#[derive(Default)]
pub struct Approvals {
    inner: Mutex<Inner>,
    ui: AtomicBool,
    waker: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl Approvals {
    /// The desktop window says it is there to show the popup.
    pub fn set_ui(&self, present: bool) {
        self.ui.store(present, Ordering::Release);
    }
    pub fn has_ui(&self) -> bool {
        self.ui.load(Ordering::Acquire)
    }
    /// Called when a new request arrives (the window repaints).
    pub fn set_waker(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.waker.lock() = Some(Box::new(f));
    }

    fn prune(inner: &mut Inner) {
        inner.entries.retain(|e| match e.decided {
            Some((_, at)) => at.elapsed() < KEEP_ANSWER,
            None => e.seen.elapsed() < ABANDONED && e.asked.elapsed() < MAX_WAIT,
        });
    }

    /// Requests waiting for a click, oldest first.
    pub fn pending(&self) -> Vec<ApprovalRequest> {
        let mut inner = self.inner.lock();
        Self::prune(&mut inner);
        inner.entries.iter().filter(|e| e.decided.is_none()).map(|e| e.req.clone()).collect()
    }

    /// Records the user's click. False when the request is gone.
    pub fn answer(&self, id: u64, decision: Decision) -> bool {
        let mut inner = self.inner.lock();
        match inner.entries.iter_mut().find(|e| e.req.id == id && e.decided.is_none()) {
            Some(e) => {
                e.decided = Some((decision, Instant::now()));
                true
            }
            None => false,
        }
    }

    /// Files a request, or reports on the one this client already has.
    /// An "allow" is handed out once; a "deny" stays for a while.
    pub fn ask(&self, origin: &str, client_id: &str, name: &str, peer: IpAddr) -> Asked {
        let out = {
            let mut inner = self.inner.lock();
            Self::prune(&mut inner);
            if let Some(i) = inner.entries.iter().position(|e| e.req.origin == origin && e.req.client_id == client_id) {
                let e = &mut inner.entries[i];
                e.seen = Instant::now();
                return match e.decided {
                    None => Asked::Pending(e.req.id),
                    Some((Decision::Deny, _)) => Asked::Decided(Decision::Deny),
                    Some((d, _)) => {
                        inner.entries.remove(i);
                        Asked::Decided(d)
                    }
                };
            }
            if inner.entries.iter().filter(|e| e.decided.is_none()).count() >= MAX_PENDING {
                return Asked::Busy;
            }
            inner.next_id += 1;
            let id = inner.next_id;
            let now = Instant::now();
            inner.entries.push(Entry {
                req: ApprovalRequest { id, origin: origin.into(), client_id: client_id.into(), name: name.into(), peer },
                asked: now,
                seen: now,
                decided: None,
            });
            Asked::Pending(id)
        };
        if let Some(wake) = &*self.waker.lock() {
            wake();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip() -> IpAddr {
        "192.168.1.7".parse().unwrap()
    }

    #[test]
    fn a_request_waits_for_its_answer() {
        let a = Approvals::default();
        let Asked::Pending(id) = a.ask("chrome-extension://x", "client-1", "SC Enhancer", ip()) else { panic!("not pending") };
        // asking again is the same request, not a second popup
        assert_eq!(a.ask("chrome-extension://x", "client-1", "SC Enhancer", ip()), Asked::Pending(id));
        assert_eq!(a.pending().len(), 1);
        assert_eq!(a.pending()[0].peer, ip());

        assert!(a.answer(id, Decision::Allow));
        assert!(!a.answer(id, Decision::Deny), "answered once");
        assert!(a.pending().is_empty());
        // the answer is for this client only, and is handed out once
        assert!(matches!(a.ask("chrome-extension://x", "client-2", "", ip()), Asked::Pending(_)));
        assert_eq!(a.ask("chrome-extension://x", "client-1", "", ip()), Asked::Decided(Decision::Allow));
        assert!(matches!(a.ask("chrome-extension://x", "client-1", "", ip()), Asked::Pending(_)));
    }

    #[test]
    fn a_denial_stays() {
        let a = Approvals::default();
        let Asked::Pending(id) = a.ask("o", "c", "", ip()) else { panic!() };
        a.answer(id, Decision::Deny);
        for _ in 0..3 {
            assert_eq!(a.ask("o", "c", "", ip()), Asked::Decided(Decision::Deny));
        }
        assert!(a.pending().is_empty());
    }

    #[test]
    fn popups_are_limited_and_wake_the_window() {
        let a = Approvals::default();
        let woke = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let w = woke.clone();
        a.set_waker(move || {
            w.fetch_add(1, Ordering::Relaxed);
        });
        for i in 0..MAX_PENDING {
            assert!(matches!(a.ask("o", &format!("c{i}"), "", ip()), Asked::Pending(_)));
        }
        assert_eq!(a.ask("o", "one-more", "", ip()), Asked::Busy);
        assert_eq!(woke.load(Ordering::Relaxed), MAX_PENDING);
        assert!(!a.has_ui());
        a.set_ui(true);
        assert!(a.has_ui());
    }
}
