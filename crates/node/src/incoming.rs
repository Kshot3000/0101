//! Places for incoming connections.
//!
//! Anyone can call, so someone could take all places with their own computers,
//! or simply be there first. Then new nodes would find nobody to talk to. So
//! once a node has no place left, a caller can replace another one. It is chosen
//! such that whoever takes many places mostly replaces themselves:
//!
//! - It comes from the part of the internet that has the most places, and only if
//!   that is more than the new caller's part has.
//! - Callers that recently gave us new blocks stay, because that takes real
//!   mining power somewhere.
//! - Those that have been there the longest stay, one for each part of the
//!   internet. An attacker cannot get those places back once they are lost.
//! - Everyone stays for a while, or else constant calls would leave nobody
//!   enough time for anything.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    book::Group,
    peer::{Flow, lock},
};

/// How many places can be taken from addresses near each other.
const MAX_IN_GROUP: usize = 4;
/// How many callers that gave us blocks are safe.
const SAFE_GIVERS: usize = 4;
/// How many of those that have been there the longest are safe.
const SAFE_OLDEST: usize = 16;
/// Every caller is safe for this long.
pub const MIN_STAY: Duration = Duration::from_secs(5 * 60);

/// A limited number of places. Only a few of them can be taken from addresses
/// near each other.
pub struct Places {
    limit: usize,
    min_stay: Duration,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next_number: u64,
    taken: HashMap<u64, Taken>,
}

struct Taken {
    group: Option<Group>,
    since: Instant,
    /// Set once both sides have greeted each other.
    flow: Option<Arc<Flow>>,
}

/// A place that someone has. It is free again when this is dropped.
pub struct Place {
    places: Arc<Places>,
    number: u64,
}

impl Places {
    /// Nobody is replaced before `min_stay` is over.
    pub fn new(limit: usize, min_stay: Duration) -> Arc<Self> {
        Arc::new(Self { limit, min_stay, state: Mutex::default() })
    }

    /// Takes a place if one is free.
    pub fn take(self: &Arc<Self>, group: Option<Group>) -> Option<Place> {
        self.take_at(group, false)
    }

    /// Takes a place, if necessary that of someone else, whose connection ends.
    pub fn take_or_replace(self: &Arc<Self>, group: Option<Group>) -> Option<Place> {
        self.take_at(group, true)
    }

    fn take_at(self: &Arc<Self>, group: Option<Group>, can_replace: bool) -> Option<Place> {
        let mut state = lock(&self.state);
        let near = state.taken.values().filter(|taken| taken.group == group).count();
        if group.is_some() && near >= MAX_IN_GROUP {
            return None;
        }
        let now = Instant::now();
        if state.taken.len() >= self.limit {
            if !can_replace {
                return None;
            }
            let callers: Vec<_> = state
                .taken
                .iter()
                .map(|(number, taken)| Caller {
                    number: *number,
                    group: taken.group,
                    since: taken.since,
                    gave_block: taken.flow.as_ref().and_then(|flow| flow.gave_block()),
                    can_end: taken.flow.is_some() && now - taken.since >= self.min_stay,
                })
                .collect();
            let number = whom_to_replace(&callers, group)?;
            if let Some(Taken { flow: Some(flow), .. }) = state.taken.remove(&number) {
                flow.close();
            }
        }
        let number = state.next_number;
        state.next_number += 1;
        state.taken.insert(number, Taken { group, since: now, flow: None });
        Some(Place { places: self.clone(), number })
    }
}

impl Place {
    /// Says which connection to end if someone else gets this place.
    pub fn set_flow(&self, flow: Arc<Flow>) {
        if let Some(taken) = lock(&self.places.state).taken.get_mut(&self.number) {
            taken.flow = Some(flow);
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        // Someone else may have it already.
        lock(&self.places.state).taken.remove(&self.number);
    }
}

/// What the choice depends on.
#[derive(Clone, Copy, Debug)]
struct Caller {
    number: u64,
    group: Option<Group>,
    since: Instant,
    gave_block: Option<Instant>,
    /// Whether it has been there long enough.
    can_end: bool,
}

/// Returns the number of the one that a new caller from `group` replaces.
fn whom_to_replace(callers: &[Caller], group: Option<Group>) -> Option<u64> {
    // Those on home networks are not near each other in this sense.
    let near = |group: Option<Group>| match group {
        Some(_) => callers.iter().filter(|caller| caller.group == group).count(),
        None => 1,
    };
    let new = if group.is_some() { near(group) } else { 0 };

    let mut givers: Vec<_> =
        callers.iter().filter_map(|caller| Some((caller.gave_block?, caller.number))).collect();
    givers.sort_unstable();
    let givers = givers.iter().rev().take(SAFE_GIVERS).map(|(_, number)| *number);

    let mut oldest = callers.to_vec();
    oldest.sort_unstable_by_key(|caller| (caller.since, caller.number));
    let mut groups = HashSet::new();
    oldest.retain(|caller| caller.group.is_none_or(|group| groups.insert(group)));
    let oldest = oldest.iter().take(SAFE_OLDEST).map(|caller| caller.number);

    let safe: HashSet<u64> = givers.chain(oldest).collect();
    callers
        .iter()
        .filter(|caller| caller.can_end && !safe.contains(&caller.number))
        .map(|caller| (near(caller.group), caller.since, caller.number))
        .filter(|(near, ..)| *near > new)
        .max()
        .map(|(.., number)| number)
}

#[cfg(test)]
mod tests {
    use std::{
        net::{TcpListener, TcpStream},
        thread,
    };

    use zero1_core::hash::Hash256;

    use super::*;
    use crate::peer::{Connection, Greeting, greet};

    const LIMIT: usize = 32;

    fn group(number: usize) -> Option<Group> {
        Some([4, number as u8, 0, 0, 0])
    }

    /// Callers that came one second after another. The first has number 0.
    fn callers(groups: impl IntoIterator<Item = Option<Group>>) -> Vec<Caller> {
        let start = Instant::now();
        let at = |number: usize| start + Duration::from_secs(number as u64);
        groups
            .into_iter()
            .enumerate()
            .map(|(number, group)| Caller {
                number: number as u64,
                group,
                since: at(number),
                gave_block: None,
                can_end: true,
            })
            .collect()
    }

    #[test]
    fn whoever_takes_all_places_loses_them_again() {
        // Someone with addresses in 8 parts of the internet was there first.
        let mut callers = callers((0..LIMIT).map(|number| group(number % 8)));
        for new in 0..LIMIT {
            let Some(number) = whom_to_replace(&callers, group(100 + new)) else {
                panic!("only {new} others found a place");
            };
            let caller = callers.iter_mut().find(|caller| caller.number == number).unwrap();
            assert!(new >= 24 || caller.group < group(8), "{new} replaced an honest node");
            *caller = Caller { number: (LIMIT + new) as u64, group: group(100 + new), ..*caller };
        }
        // What is left are those that were there the longest.
        assert_eq!(callers.iter().filter(|caller| caller.group < group(8)).count(), 8);
    }

    #[test]
    fn many_addresses_nearby_do_not_replace_others() {
        // 28 parts of the internet with one place, and one with four.
        let callers = callers((0..LIMIT).map(|number| group(number.min(28))));
        let newest = LIMIT as u64 - 1;
        assert_eq!(whom_to_replace(&callers, group(50)), Some(newest));
        // These have one place already, so they get only one from the largest.
        assert_eq!(whom_to_replace(&callers, group(3)), Some(newest));
        assert_eq!(whom_to_replace(&callers, group(28)), None);
        assert_eq!(whom_to_replace(&callers[..28], group(3)), None);
        assert_eq!(whom_to_replace(&callers[..28], group(50)), Some(27));
        assert_eq!(whom_to_replace(&callers[..28], None), Some(27));
    }

    #[test]
    fn those_that_help_or_were_there_long_stay() {
        let mut callers = callers((0..LIMIT).map(group));
        let start = callers[0].since;
        // The newest ones gave blocks, the last of them the longest ago.
        for caller in &mut callers[26..] {
            caller.gave_block = Some(start - Duration::from_secs(caller.number));
        }
        let mut replaced = Vec::new();
        while let Some(number) = whom_to_replace(&callers, group(99)) {
            replaced.push(number);
            callers.retain(|caller| caller.number != number);
        }
        let expected = [31, 30].into_iter().chain((SAFE_OLDEST as u64..26).rev());
        assert_eq!(replaced, expected.collect::<Vec<_>>());
    }

    /// Two ends of a real connection.
    fn flows() -> (Connection, Connection) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let theirs = listener.accept().unwrap().0;
        let genesis = Hash256::default();
        let greeting = Greeting { name: 1, port: 0, is_full: false, nodes: Vec::new() };
        let other = greeting.clone();
        let other = thread::spawn(move || greet(theirs, false, &genesis, &other).unwrap());
        (greet(ours, true, &genesis, &greeting).unwrap(), other.join().unwrap())
    }

    #[test]
    fn a_place_changes_hands() {
        for min_stay in [Duration::ZERO, MIN_STAY] {
            let places = Places::new(SAFE_OLDEST + 2, min_stay);
            let mut taken: Vec<_> =
                (0..SAFE_OLDEST + 2).map(|number| places.take(group(number)).unwrap()).collect();
            // Those that have not greeted yet end by themselves.
            assert!(places.take_or_replace(group(99)).is_none());
            let (ours, mut theirs) = flows();
            taken[SAFE_OLDEST].set_flow(ours.flow.clone());
            assert!(places.take(group(99)).is_none());
            let new = places.take_or_replace(group(99));
            // Nobody is replaced at once.
            assert_eq!(new.is_some(), min_stay.is_zero());
            if new.is_some() {
                // A connection that has ended takes nothing more.
                ours.flow.push(vec![1]);
                assert_eq!(ours.flow.waiting(), 0);
                assert!(theirs.incoming.next().is_err());
            }
            // When the replaced connection is gone, that frees no second place.
            drop(taken.remove(SAFE_OLDEST));
            assert_eq!(places.take(group(98)).is_none(), new.is_some());
        }
    }

    #[test]
    fn places_are_limited_and_come_back() {
        let places = Places::new(6, Duration::ZERO);
        let mut taken: Vec<_> = (0..MAX_IN_GROUP).filter_map(|_| places.take(group(1))).collect();
        assert_eq!(taken.len(), MAX_IN_GROUP);
        assert!(places.take_or_replace(group(1)).is_none());
        taken.extend([places.take(None).unwrap(), places.take(None).unwrap()]);
        assert!(places.take(group(2)).is_none());
        taken.pop();
        assert!(places.take(group(2)).is_some());
    }
}
