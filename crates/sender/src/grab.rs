//! Who a controller belongs to: this machine, or the PC it is streamed to.
//!
//! Without `--grab` both get every input, so a game on the PC also moves
//! through Batocera's menus. With it, the sender holds a controller exclusively
//! while a PC is listening and hands it back when the PC has gone, so the same
//! controller still plays Batocera's own games when the PC is off.
//!
//! A controller only changes hands while nothing on it is pressed. The side that
//! loses it gets no further events, and would otherwise be left believing that
//! a button is still held down.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use padlink_proto::PadState;
use std::time::{Duration, Instant};

/// How long the PC may be silent before the controller goes back to this
/// machine. Long enough that a Wi-Fi hiccup does not hand a game's inputs to
/// Batocera for a moment.
const GIVE_BACK_AFTER: Duration = Duration::from_secs(10);
/// How far off centre a stick may sit and still count as let go (of 32767).
const STICK_SLACK: i32 = 8000;
/// The same for a trigger (of 255).
const TRIGGER_SLACK: u8 = 30;

/// True when nothing is pressed and the sticks are let go.
pub fn at_rest(pad: &PadState) -> bool {
    pad.buttons == 0
        && pad.lt <= TRIGGER_SLACK
        && pad.rt <= TRIGGER_SLACK
        && [pad.lx, pad.ly, pad.rx, pad.ry].iter().all(|&v| (v as i32).abs() <= STICK_SLACK)
}

/// Follows one controller.
#[derive(Default)]
pub struct Hold {
    held: bool,
    pc_heard: Option<Instant>,
}

impl Hold {
    /// `Some(true)`: take the controller for the PC now. `Some(false)`: give it
    /// back. `None`: leave it. Report what became of it with [`Hold::set`].
    pub fn step(&mut self, pc_listening: bool, pad: &PadState, now: Instant) -> Option<bool> {
        if pc_listening {
            self.pc_heard = Some(now);
        }
        let wanted = self.pc_heard.is_some_and(|t| now.duration_since(t) < GIVE_BACK_AFTER);
        (wanted != self.held && at_rest(pad)).then_some(wanted)
    }

    pub fn set(&mut self, held: bool) {
        self.held = held;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    fn pressed() -> PadState {
        PadState { buttons: 0x1000, ..PadState::default() }
    }

    /// Does what the caller does when the system agrees.
    fn follow(hold: &mut Hold, pc: bool, pad: &PadState, now: Instant) -> Option<bool> {
        let change = hold.step(pc, pad, now);
        if let Some(held) = change {
            hold.set(held);
        }
        change
    }

    #[test]
    fn rest_allows_for_worn_sticks_but_not_for_a_press() {
        assert!(at_rest(&PadState::default()));
        assert!(at_rest(&PadState { lx: 3000, ry: -6000, lt: 12, ..PadState::default() }));
        assert!(!at_rest(&pressed()));
        assert!(!at_rest(&PadState { lx: i16::MIN, ..PadState::default() }));
        assert!(!at_rest(&PadState { rt: 200, ..PadState::default() }));
    }

    #[test]
    fn stays_with_this_machine_until_a_pc_listens() {
        let (mut hold, t, pad) = (Hold::default(), Instant::now(), PadState::default());
        assert_eq!(follow(&mut hold, false, &pad, t), None);
        assert_eq!(follow(&mut hold, false, &pad, t + 60 * S), None);
        assert_eq!(follow(&mut hold, true, &pad, t + 61 * S), Some(true));
        assert_eq!(follow(&mut hold, true, &pad, t + 62 * S), None);
    }

    #[test]
    fn changes_hands_only_when_nothing_is_pressed() {
        let (mut hold, t) = (Hold::default(), Instant::now());
        assert_eq!(follow(&mut hold, true, &pressed(), t), None);
        assert_eq!(follow(&mut hold, true, &pressed(), t + S), None);
        assert_eq!(follow(&mut hold, true, &PadState::default(), t + 2 * S), Some(true));

        // The PC is gone, but a button is down: Batocera must not get only its release.
        assert_eq!(follow(&mut hold, false, &pressed(), t + 30 * S), None);
        assert_eq!(follow(&mut hold, false, &PadState::default(), t + 31 * S), Some(false));
    }

    #[test]
    fn a_short_silence_from_the_pc_changes_nothing() {
        let (mut hold, t, pad) = (Hold::default(), Instant::now(), PadState::default());
        assert_eq!(follow(&mut hold, true, &pad, t), Some(true));
        assert_eq!(follow(&mut hold, false, &pad, t + 9 * S), None);
        assert_eq!(follow(&mut hold, true, &pad, t + 10 * S), None);
        assert_eq!(follow(&mut hold, false, &pad, t + 19 * S), None);
        assert_eq!(follow(&mut hold, false, &pad, t + 20 * S), Some(false));
    }

    #[test]
    fn asks_again_when_the_system_refused() {
        let (mut hold, t, pad) = (Hold::default(), Instant::now(), PadState::default());
        // The caller does not call `set`: the grab failed.
        assert_eq!(hold.step(true, &pad, t), Some(true));
        assert_eq!(hold.step(true, &pad, t + S), Some(true));
    }
}
