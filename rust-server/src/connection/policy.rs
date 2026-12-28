//! Which server a connection tries next, and when.
//!
//! The subscriptions' connection carries the traffic, so it is the one a
//! server drops when the explorer cannot keep up, and the one that would come
//! straight back to be dropped again. It backs off instead: a drop soon after
//! connecting is a flap, and from the second in a row on each doubles the
//! pause. The first drop never waits, so a failover is followed at once.

use std::collections::HashMap;
use std::time::{Duration, Instant};

const RECONNECT_WAIT: Duration = Duration::from_secs(2);
pub const FLAP_WINDOW: Duration = Duration::from_secs(60);
const MAX_PAUSE: Duration = Duration::from_secs(60);

/// The wait after `flaps` in a row: none for the first, then 4 s, 8 s, ...
pub fn pause(flaps: u32) -> Duration {
    if flaps <= 1 {
        return Duration::ZERO;
    }
    RECONNECT_WAIT
        .saturating_mul(1 << (flaps - 1).min(10))
        .min(MAX_PAUSE)
}

#[derive(Default)]
pub struct Policy {
    /// Backs off after flaps; only the live connection does.
    backs_off: bool,
    up_since: Option<Instant>,
    drop_noted: bool,
    lame_duck: bool,
    pub flaps: u32,
    paused_until: Option<Instant>,
    next: usize,
    tried: HashMap<String, Instant>,
    tries: u32,
    last_try_api_up: bool,
    failed_while_api_up: usize,
    gave_up: bool,
}

/// What to do about the next attempt.
pub struct Attempt {
    pub index: usize,
    pub wait: Duration,
    /// Set once, when the server evidently will not take this connection.
    pub give_up_after: Option<usize>,
}

impl Policy {
    pub fn new(backs_off: bool) -> Self {
        Policy {
            backs_off,
            ..Default::default()
        }
    }

    pub fn connected(&mut self, now: Instant) {
        self.up_since = Some(now);
        self.drop_noted = false;
        self.tries = 0;
        self.failed_while_api_up = 0;
    }

    /// Counts a drop, once: the disconnect event or the question for the next
    /// server, whichever comes first.
    pub fn note_drop(&mut self, now: Instant) {
        if self.drop_noted {
            return;
        }
        self.drop_noted = true;
        self.flaps = match self.up_since {
            Some(up) if !self.lame_duck && now - up <= FLAP_WINDOW => self.flaps + 1,
            _ => 0,
        };
        self.lame_duck = false;
        self.paused_until = Some(now + pause(self.flaps));
    }

    /// Takes a flap back once the server says it was not the explorer's load.
    pub fn not_a_flap(&mut self) {
        self.flaps = self.flaps.saturating_sub(1);
    }

    /// The server announced its shutdown: the drop that follows does not count.
    pub fn lame_duck(&mut self) {
        self.lame_duck = true;
    }

    pub fn pause_left(&self, now: Instant) -> Duration {
        self.paused_until
            .map_or(Duration::ZERO, |t| t.saturating_duration_since(now))
    }

    /// The servers in turn, none again within the reconnect wait, and not
    /// before the pause after a series of flaps is over.
    pub fn next(&mut self, servers: &[String], api_up: bool, now: Instant) -> Option<Attempt> {
        if servers.is_empty() {
            return None;
        }
        let mut give_up_after = None;
        if self.backs_off {
            self.note_drop(now);
            // Attempts that keep failing while the API's connection to the
            // same servers stands mean the server will not take this one: a
            // connection limit is reached. An outage of everything does not
            // count, so the API has to be up both then and now.
            if self.tries > 0 && self.last_try_api_up && api_up {
                self.failed_while_api_up += 1;
            } else if !api_up {
                self.failed_while_api_up = 0;
            }
            self.tries += 1;
            self.last_try_api_up = api_up;
            if self.failed_while_api_up >= servers.len() + 2 && !self.gave_up {
                self.gave_up = true;
                give_up_after = Some(self.failed_while_api_up);
            }
        }
        let index = self.next % servers.len();
        self.next = index + 1;
        let mut wait = self
            .tried
            .get(&servers[index])
            .map_or(Duration::ZERO, |last| {
                (*last + RECONNECT_WAIT).saturating_duration_since(now)
            });
        if self.backs_off {
            wait = wait.max(self.pause_left(now));
        }
        self.tried.insert(servers[index].clone(), now + wait);
        Some(Attempt {
            index,
            wait,
            give_up_after,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live() -> Policy {
        Policy::new(true)
    }

    #[test]
    fn pauses_double_up_to_the_cap() {
        let secs: Vec<_> = (0..8).map(|n| pause(n).as_secs()).collect();
        assert_eq!(secs, [0, 0, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn flaps_count_once_and_end_with_a_long_uptime() {
        let (mut p, t) = (live(), Instant::now());
        for n in 1..=3 {
            p.connected(t);
            p.note_drop(t + Duration::from_secs(1));
            p.note_drop(t + Duration::from_secs(1));
            assert_eq!(p.flaps, n);
        }
        p.not_a_flap();
        assert_eq!(p.flaps, 2);
        p.connected(t);
        p.note_drop(t + FLAP_WINDOW * 2);
        assert_eq!(p.flaps, 0);
    }

    #[test]
    fn a_lame_duck_is_no_flap() {
        let (mut p, t) = (live(), Instant::now());
        p.connected(t);
        p.lame_duck();
        p.note_drop(t);
        assert_eq!(p.flaps, 0);
    }

    #[test]
    fn servers_take_turns_and_wait() {
        let (mut p, t) = (Policy::default(), Instant::now());
        let servers = ["a".to_string(), "b".to_string()];
        let picks: Vec<_> = (0..3).map(|_| p.next(&servers, true, t).unwrap()).collect();
        assert_eq!(picks.iter().map(|a| a.index).collect::<Vec<_>>(), [0, 1, 0]);
        assert_eq!(picks[1].wait, Duration::ZERO);
        assert_eq!(picks[2].wait, RECONNECT_WAIT);
    }

    #[test]
    fn gives_up_once_while_the_api_stands() {
        let (mut p, t) = (live(), Instant::now());
        p.connected(t);
        let servers = ["a".to_string()];
        let gave: Vec<_> = (0..6)
            .map(|_| p.next(&servers, true, t).unwrap().give_up_after)
            .collect();
        assert_eq!(gave.iter().flatten().count(), 1);
        let mut p = live();
        assert!((0..9).all(|_| p.next(&servers, false, t).unwrap().give_up_after.is_none()));
    }
}
