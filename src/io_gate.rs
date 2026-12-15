//! Turn-taking for large reads from spinning hard drives.
//!
//! Several threads read photos at once (viewer workers, grid thumbnails,
//! library refresh). On a hard drive, two large reads in parallel make the
//! head seek back and forth between the files and both get much slower.
//! Large reads from rotational disks therefore take turns through one
//! gate, and the photo being viewed goes first: a background reader that
//! holds the gate steps aside between chunks while a foreground read waits.
//! SSDs and disks whose type is unknown are not gated.

use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Who a read is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// The photo on screen.
    Foreground,
    /// Preloads, thumbnails, library refresh.
    Background,
}

#[derive(Default)]
struct State {
    busy: bool,
    foreground_waiting: usize,
}

struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

static GATE: Gate = Gate::new();

/// Called while waiting for a turn; returns `false` to give up.
pub type OnWait<'a> = &'a mut dyn FnMut() -> bool;

/// How often a waiting reader checks for cancellation.
const POLL: Duration = Duration::from_millis(100);

/// The right to read; released on drop.
pub struct Turn {
    gate: &'static Gate,
    priority: Priority,
    held: bool,
}

impl Gate {
    const fn new() -> Self {
        Gate {
            state: Mutex::new(State {
                busy: false,
                foreground_waiting: 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait for a turn. While waiting, `on_wait` is called regularly; it
    /// returns `false` to stop waiting (`None`).
    fn acquire(&'static self, priority: Priority, on_wait: OnWait) -> Option<Turn> {
        let mut s = self.lock();
        let free =
            |s: &State| !s.busy && (priority == Priority::Foreground || s.foreground_waiting == 0);
        if !free(&s) {
            drop(s);
            if !on_wait() {
                return None;
            }
            s = self.lock();
            if priority == Priority::Foreground {
                s.foreground_waiting += 1;
            }
            while !free(&s) {
                s = self
                    .changed
                    .wait_timeout(s, POLL)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                if !free(&s) && !on_wait() {
                    if priority == Priority::Foreground {
                        s.foreground_waiting -= 1;
                        self.changed.notify_all();
                    }
                    return None;
                }
            }
            if priority == Priority::Foreground {
                s.foreground_waiting -= 1;
            }
        }
        s.busy = true;
        Some(Turn {
            gate: self,
            priority,
            held: true,
        })
    }

    fn release(&self) {
        self.lock().busy = false;
        self.changed.notify_all();
    }
}

impl Turn {
    /// Wait for a turn to read a large part of `path`, if it is on a
    /// spinning disk: `Some(None)` at once for other disks, `None` if
    /// `on_wait` returned `false` while waiting.
    pub fn take(path: &Path, priority: Priority, on_wait: OnWait) -> Option<Option<Turn>> {
        if !is_rotational(path) {
            return Some(None);
        }
        GATE.acquire(priority, on_wait).map(Some)
    }

    /// Between chunks: a background reader steps aside while the photo on
    /// screen waits, then continues. `false` if told to stop meanwhile.
    pub fn yield_to_foreground(&mut self, on_wait: OnWait) -> bool {
        if self.priority == Priority::Foreground || self.gate.lock().foreground_waiting == 0 {
            return true;
        }
        self.held = false;
        self.gate.release();
        match self.gate.acquire(self.priority, on_wait) {
            Some(mut turn) => {
                // Hand the new turn's hold to this one.
                turn.held = false;
                self.held = true;
                true
            }
            None => false,
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if self.held {
            self.gate.release();
        }
    }
}

/// Whether `path` is on a spinning disk; `false` when unknown.
#[cfg(target_os = "linux")]
fn is_rotational(path: &Path) -> bool {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    static CACHE: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);
    let Ok(dev) = std::fs::metadata(path).map(|m| m.dev()) else {
        return false;
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *cache
        .get_or_insert_with(HashMap::new)
        .entry(dev)
        .or_insert_with(|| {
            let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
            let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
            let base = format!("/sys/dev/block/{major}:{minor}");
            // A partition has no queue of its own; its disk is the parent.
            [
                format!("{base}/queue/rotational"),
                format!("{base}/../queue/rotational"),
            ]
            .iter()
            .find_map(|p| std::fs::read_to_string(p).ok())
            .is_some_and(|v| v.trim() == "1")
        })
}

/// Other systems: disk type unknown (see #13 for macOS).
#[cfg(not(target_os = "linux"))]
fn is_rotational(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn foreground_reads_jump_the_queue() {
        let gate: &'static Gate = Box::leak(Box::new(Gate::new()));
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut bg = gate.acquire(Priority::Background, &mut || true).unwrap();
        // A second background reader waits behind the first.
        let o = order.clone();
        let waiting_bg = Arc::new(AtomicUsize::new(0));
        let w = waiting_bg.clone();
        let other_bg = std::thread::spawn(move || {
            let t = gate.acquire(Priority::Background, &mut || {
                w.fetch_add(1, Ordering::SeqCst);
                true
            });
            o.lock().unwrap().push("background");
            drop(t);
        });
        while waiting_bg.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Then the photo on screen asks.
        let o = order.clone();
        let fg = std::thread::spawn(move || {
            let t = gate.acquire(Priority::Foreground, &mut || true);
            o.lock().unwrap().push("foreground");
            std::thread::sleep(Duration::from_millis(20));
            drop(t);
        });
        while gate.lock().foreground_waiting == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        // The holder steps aside between chunks; foreground goes next.
        assert!(bg.yield_to_foreground(&mut || true));
        drop(bg);
        fg.join().unwrap();
        other_bg.join().unwrap();
        assert_eq!(*order.lock().unwrap(), ["foreground", "background"]);
        assert!(!gate.lock().busy);
    }

    #[test]
    fn waiting_can_be_cancelled() {
        let gate: &'static Gate = Box::leak(Box::new(Gate::new()));
        let held = gate.acquire(Priority::Foreground, &mut || true).unwrap();
        let t =
            std::thread::spawn(move || gate.acquire(Priority::Foreground, &mut || false).is_none());
        assert!(t.join().unwrap());
        drop(held);
        assert_eq!(gate.lock().foreground_waiting, 0);
        assert!(!gate.lock().busy);
    }
}
