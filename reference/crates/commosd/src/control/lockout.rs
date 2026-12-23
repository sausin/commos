//! Making a guesser wait: too many wrong answers from one source, and it is not listened to for a
//! while.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_WRONG: u32 = 5;
const WAIT: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct Lockout<K> {
    /// Wrong answers so far, and when the last one was.
    wrong: Arc<Mutex<HashMap<K, (u32, Instant)>>>,
}

impl<K> Default for Lockout<K> {
    fn default() -> Self {
        Lockout { wrong: Arc::default() }
    }
}

impl<K: Eq + Hash> Lockout<K> {
    /// How much longer `who` has to wait, if they do.
    pub fn wait(&self, who: &K) -> Option<Duration> {
        let mut wrong = self.wrong.lock().expect("lockout");
        wrong.retain(|_, (_, at)| at.elapsed() < WAIT);
        wrong.get(who).filter(|(n, _)| *n >= MAX_WRONG).map(|(_, at)| WAIT.saturating_sub(at.elapsed()))
    }

    pub fn wrong(&self, who: K) {
        let mut wrong = self.wrong.lock().expect("lockout");
        let (n, at) = wrong.entry(who).or_insert((0, Instant::now()));
        *n += 1;
        *at = Instant::now();
    }

    pub fn right(&self, who: &K) {
        self.wrong.lock().expect("lockout").remove(who);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_wrong_answers_are_too_many() {
        let l = Lockout::default();
        for _ in 0..4 {
            l.wrong("a");
        }
        assert!(l.wait(&"a").is_none());
        l.wrong("a");
        assert!(l.wait(&"a").is_some());
        assert!(l.wait(&"b").is_none());
        l.right(&"a");
        assert!(l.wait(&"a").is_none());
    }
}
