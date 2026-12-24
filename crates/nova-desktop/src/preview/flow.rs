//! Holds a sound or video back. Players read a file to its end however little of it is played,
//! so a player gets some at each place where it starts to read, and more as it plays.
use std::ops::Range;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// What a player gets at a new place.
const START: u64 = 4 * 1024 * 1024;
/// The most that it can have in reserve.
const RESERVE: u64 = 16 * 1024 * 1024;
const WAIT: Duration = Duration::from_millis(250);

#[derive(Default)]
pub struct Flow {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Parts that the player got or can have. It asks for some of them again.
    given: Vec<Range<u64>>,
    reserve: u64,
}

impl Flow {
    /// The player reads from here. It is a new place unless it goes on where another read was held.
    pub fn begin(&self, at: u64) {
        let given = &mut self.state.lock().unwrap().given;
        if !given.iter().any(|part| (part.start..=part.end).contains(&at)) {
            given.push(at..at + START);
        }
    }

    /// How many of the next bytes the player can have. This waits a little if there are none.
    pub fn take(&self, at: u64, len: u64) -> u64 {
        let mut state = self.state.lock().unwrap();
        for last in [false, true] {
            let State { given, reserve } = &mut *state;
            if let Some(end) = given.iter().filter(|p| p.contains(&at)).map(|p| p.end).max() {
                return len.min(end - at);
            }
            let n = len.min(*reserve);
            if n > 0 {
                *reserve -= n;
                match given.iter_mut().find(|part| part.end == at) {
                    Some(part) => part.end += n,
                    None => given.push(at..at + n),
                }
                return n;
            }
            if !last {
                state = self.changed.wait_timeout(state, WAIT).unwrap().0;
            }
        }
        0
    }

    /// Where the player has to stop for now if it reads on from here.
    pub fn limit(&self, at: u64) -> u64 {
        let state = self.state.lock().unwrap();
        let end = state.given.iter().filter(|part| (part.start..=part.end).contains(&at)).map(|part| part.end).max();
        end.unwrap_or(at) + state.reserve
    }

    /// The player played this much, or has nothing left to play.
    pub fn add(&self, played: Option<u64>) {
        let mut state = self.state.lock().unwrap();
        state.reserve = match played {
            Some(bytes) => state.reserve.saturating_add(bytes).min(RESERVE),
            None => state.reserve.max(START),
        };
        self.changed.notify_all();
    }
}
