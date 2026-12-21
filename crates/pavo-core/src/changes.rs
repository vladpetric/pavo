//! What changed since a git command last asked: the journal behind pavod's
//! fsmonitor answers (DESIGN.md §11).
//!
//! Every change a process makes reaches pavod as a request, so the journal
//! is exact: an operation is noted after it takes effect and before its
//! reply, so a query either sees the change applied or a later query
//! reports it. git's own daemon needs cookie files to know that inotify has
//! caught up; pavod does not.
//!
//! A token is `builtin:pavo-<mount id>:<seq>`, the shape of git's own V2
//! tokens. A token from another mount, or older than what the journal still
//! holds, gets the trivial answer ("assume everything changed").

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// Entries kept before the oldest half is dropped (clients that far behind
/// get the trivial answer).
const MAX_ITEMS: usize = 1 << 18;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A name that appeared, went or moved, relative to the root.
    Path(Vec<u8>),
    /// A node whose data or attributes changed: reported under every name
    /// it has when asked.
    Ino(u64),
}

struct Journal {
    seq: u64,
    items: VecDeque<(u64, Item)>,
    /// Sequence numbers up to here are no longer held.
    dropped_through: u64,
}

pub struct Changes {
    id: String,
    /// A query has come: changes are noted from here on.
    on: AtomicBool,
    /// Bumped by each query: a node is noted at most once between queries
    /// (`Pavo::note_ino`).
    epoch: AtomicU64,
    j: Mutex<Journal>,
}

/// What a query gets: the new token, and the changes since the one it sent,
/// or None for "assume everything changed".
pub struct Answer {
    pub token: String,
    pub items: Option<Vec<Item>>,
}

/// `.git` and everything under it: git's own daemon leaves them out too.
pub fn in_git_dir(path: &[u8]) -> bool {
    path == b".git" || path.starts_with(b".git/")
}

impl Default for Changes {
    fn default() -> Changes {
        Changes::new()
    }
}

impl Changes {
    pub fn new() -> Changes {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let id = format!("{:x}.{:x}.{:x}", t.as_secs(), t.subsec_nanos(), std::process::id());
        Changes {
            id,
            on: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            j: Mutex::new(Journal { seq: 0, items: VecDeque::new(), dropped_through: 0 }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    pub fn note(&self, item: Item) {
        if !self.enabled() {
            return;
        }
        if let Item::Path(p) = &item {
            if in_git_dir(p) {
                return;
            }
        }
        Self::push(&mut self.j.lock().unwrap(), item);
    }

    /// Notes `item` unless `mark` shows it was noted since the last query.
    /// The mark is set under the journal's lock, with the entry: whoever sees
    /// it current knows the entry is in, or is going in before any later
    /// query looks.
    pub fn note_once(&self, mark: &AtomicU64, item: Item) {
        if !self.enabled() || mark.load(Ordering::SeqCst) == self.epoch() {
            return;
        }
        let mut j = self.j.lock().unwrap();
        let e = self.epoch();
        if mark.swap(e, Ordering::SeqCst) == e {
            return;
        }
        Self::push(&mut j, item);
    }

    fn push(j: &mut Journal, item: Item) {
        log::trace!("noted {}: {item:?}", j.seq + 1);
        j.seq += 1;
        let seq = j.seq;
        j.items.push_back((seq, item));
        if j.items.len() > MAX_ITEMS {
            let drop = j.items.len() / 2;
            let last = j.items.drain(..drop).last().map_or(0, |e| e.0);
            j.dropped_through = last;
        }
    }

    fn token(&self, seq: u64) -> String {
        format!("builtin:pavo-{}:{seq}", self.id)
    }

    /// The changes after `token`. Taking the answer starts a new epoch.
    pub fn since(&self, token: &[u8]) -> Answer {
        let j = self.j.lock().unwrap();
        self.epoch.fetch_add(1, Ordering::SeqCst);
        // Nothing is noted until a git command first asks (that answer is
        // trivial anyway), so a mount nobody asks about keeps no journal.
        let was_on = self.on.swap(true, Ordering::SeqCst);
        let now = j.seq;
        let token_now = self.token(now);
        let from = self.parse(token).filter(|&s| s >= j.dropped_through && s <= now);
        let items = match from {
            Some(s) if was_on => {
                let start = j.items.partition_point(|e| e.0 <= s);
                Some(j.items.range(start..).map(|e| e.1.clone()).collect())
            }
            _ => None,
        };
        Answer { token: token_now, items }
    }

    /// The sequence number of one of this mount's tokens.
    fn parse(&self, token: &[u8]) -> Option<u64> {
        let t = std::str::from_utf8(token).ok()?;
        let rest = t.strip_prefix("builtin:pavo-")?;
        let (id, seq) = rest.rsplit_once(':')?;
        if id != self.id {
            return None;
        }
        seq.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(a: &Answer) -> Option<Vec<Item>> {
        a.items.clone()
    }

    #[test]
    fn answers_relative_to_the_token() {
        let c = Changes::new();
        c.since(b"");
        let first = c.since(b"builtin:fake");
        assert_eq!(paths(&first), None, "an unknown token gets the trivial answer");
        c.note(Item::Path(b"a".to_vec()));
        c.note(Item::Ino(7));
        let second = c.since(first.token.as_bytes());
        assert_eq!(paths(&second), Some(vec![Item::Path(b"a".to_vec()), Item::Ino(7)]));
        c.note(Item::Path(b"b".to_vec()));
        let third = c.since(second.token.as_bytes());
        assert_eq!(paths(&third), Some(vec![Item::Path(b"b".to_vec())]));
        assert_eq!(paths(&c.since(third.token.as_bytes())), Some(vec![]));
        // An old token still works while the journal holds its changes.
        assert_eq!(paths(&c.since(second.token.as_bytes())).unwrap().len(), 1);
    }

    #[test]
    fn leaves_out_the_git_directory() {
        let c = Changes::new();
        c.since(b"");
        let t = c.since(b"").token;
        c.note(Item::Path(b".git/index.lock".to_vec()));
        c.note(Item::Path(b".git".to_vec()));
        c.note(Item::Path(b".gitignore".to_vec()));
        assert_eq!(paths(&c.since(t.as_bytes())), Some(vec![Item::Path(b".gitignore".to_vec())]));
    }

    #[test]
    fn other_mounts_and_dropped_changes_are_trivial() {
        let c = Changes::new();
        c.since(b"");
        let other = Changes::new();
        let t = other.since(b"").token;
        assert_eq!(paths(&c.since(t.as_bytes())), None);
        let t = c.since(b"").token;
        for i in 0..MAX_ITEMS + 1 {
            c.note(Item::Ino(i as u64));
        }
        assert_eq!(paths(&c.since(t.as_bytes())), None, "its changes were dropped");
        assert_eq!(paths(&c.since(b"builtin:pavo-garbage")), None);
    }

    #[test]
    fn a_token_from_the_future_is_trivial() {
        let c = Changes::new();
        c.since(b"");
        let t = c.since(b"").token;
        let future = t.replace(":0", ":99");
        assert_eq!(paths(&c.since(future.as_bytes())), None);
    }
}
