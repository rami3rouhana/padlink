//! Keeps Bluetooth controllers on a fixed radio schedule.
//!
//! A Bluetooth radio left to itself talks to one controller for about 10 ms and
//! ignores the others meanwhile. With several controllers connected, an input
//! then waits 20 ms on average, and up to 70 ms, before this machine even sees
//! it. Bluetooth "sniff mode" gives every controller a fixed appointment
//! instead. Measured with four DualSense pads on a Raspberry Pi 4, the wait
//! dropped to 6-8 ms on average and 10-20 ms for the slowest inputs.
//!
//! The radio takes as many controllers as fit on the schedule and serves any
//! other one in the time left over, which works just as well. The kernel takes a
//! controller off the schedule whenever it sends it something (rumble, lights)
//! and never puts it back, so this keeps watching and asks again.
//!
//! It talks to the first Bluetooth radio (hci0) directly, which needs root; the
//! sender has that on Batocera. Where it is not possible, nothing happens.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A Bluetooth address, in the order it is written.
pub type Mac = [u8; 6];

pub fn parse_mac(text: &str) -> Option<Mac> {
    let mut mac = [0u8; 6];
    let mut parts = text.split(':');
    for byte in &mut mac {
        *byte = parts.next().filter(|p| p.len() == 2).and_then(|p| u8::from_str_radix(p, 16).ok())?;
    }
    parts.next().is_none().then_some(mac)
}

fn show(mac: Mac) -> String {
    mac.map(|b| format!("{b:02X}")).join(":")
}

/// The Bluetooth controllers that are being streamed right now.
#[derive(Clone, Default)]
pub struct Pads(Arc<Mutex<Vec<Mac>>>);

impl Pads {
    pub fn add(&self, mac: Mac) {
        self.0.lock().unwrap().push(mac);
    }

    pub fn remove(&self, mac: Mac) {
        let mut pads = self.0.lock().unwrap();
        if let Some(i) = pads.iter().position(|m| *m == mac) {
            pads.swap_remove(i);
        }
    }

    fn list(&self) -> Vec<Mac> {
        let mut pads = self.0.lock().unwrap().clone();
        pads.sort_unstable();
        pads
    }
}

// HCI commands and events (Bluetooth Core specification, volume 4, part E).
const SNIFF: u16 = 0x0803;
const EXIT_SNIFF: u16 = 0x0804;
const EV_DISCONNECTED: u8 = 0x05;
const EV_COMMAND_STATUS: u8 = 0x0f;
const EV_ROLE_CHANGE: u8 = 0x12;
const EV_MODE_CHANGE: u8 = 0x14;
/// "Command disallowed": the link is already in the mode that was asked for.
const ALREADY: u8 = 0x0c;
const MODE_SNIFF: u8 = 2;

/// The schedule, in Bluetooth slots of 0.625 ms: an appointment every 10 ms, with
/// one retry. Shorter and longer intervals both measured worse with four pads.
const INTERVAL: u16 = 16;
const ATTEMPT: u16 = 2;
const TIMEOUT: u16 = 0;

/// The radio answers a request well within this.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);
/// After a refusal, or when there was no room, the question is asked again this
/// much later: a place may have come free.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(30);
/// How soon a controller goes back on the schedule after the kernel took it off.
/// Doubles, up to `SLOWEST_RETURN`, while that keeps happening (a game rumbling).
const QUICKEST_RETURN: Duration = Duration::from_secs(1);
const SLOWEST_RETURN: Duration = Duration::from_secs(15);
/// On the schedule for at least this long counts as having settled.
const SETTLED_AFTER: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    /// Not asked yet. A previous run may have left it on a schedule.
    Unknown,
    /// Served whenever the radio gets round to it (the default).
    Active,
    /// On the schedule.
    Sniff,
}

struct Link {
    mac: Mac,
    mode: Mode,
    /// When to ask for the schedule (again).
    due: Instant,
    /// When it last went onto the schedule.
    since: Option<Instant>,
    wait: Duration,
    /// What was last logged about it, so that each situation is logged once.
    said: Option<Said>,
}

#[derive(Clone, Copy, PartialEq)]
enum Said {
    Scheduled,
    NoRoom,
    Refused,
}

#[derive(Clone, Copy)]
struct Pending {
    handle: u16,
    opcode: u16,
    deadline: Instant,
}

/// Decides what to ask the radio and follows its answers. No I/O in here.
#[derive(Default)]
struct Keeper {
    /// By connection handle.
    links: BTreeMap<u16, Link>,
    /// The radio is asked one thing at a time.
    pending: Option<Pending>,
    /// Lines for the log.
    notes: Vec<String>,
}

impl Keeper {
    /// One controller alone is served continuously, which beats any schedule.
    fn scheduling(&self) -> bool {
        self.links.len() >= 2
    }

    /// Takes the controllers' links as they are now.
    fn sync(&mut self, current: &[(u16, Mac)], now: Instant) {
        self.links.retain(|handle, link| current.contains(&(*handle, link.mac)));
        for &(handle, mac) in current {
            self.links.entry(handle).or_insert(Link {
                mac,
                mode: Mode::Unknown,
                due: now,
                since: None,
                wait: QUICKEST_RETURN,
                said: None,
            });
        }
    }

    /// The next command for the radio and its parameters, when there is one.
    fn next(&mut self, now: Instant) -> Option<(u16, Vec<u8>)> {
        if let Some(p) = self.pending {
            if now <= p.deadline {
                return None;
            }
            // No answer; leave that link alone for a moment.
            if let Some(link) = self.links.get_mut(&p.handle) {
                link.due = now + Duration::from_secs(5);
            }
            self.pending = None;
        }
        let scheduling = self.scheduling();
        for (&handle, link) in &self.links {
            let opcode = match link.mode {
                // Start from a known state; the schedule follows once that is confirmed.
                Mode::Unknown => EXIT_SNIFF,
                Mode::Sniff if !scheduling => EXIT_SNIFF,
                Mode::Active if scheduling && link.due <= now => SNIFF,
                _ => continue,
            };
            let mut params = handle.to_le_bytes().to_vec();
            if opcode == SNIFF {
                // Longest and shortest interval, attempts, timeout.
                for value in [INTERVAL, INTERVAL, ATTEMPT, TIMEOUT] {
                    params.extend(value.to_le_bytes());
                }
            }
            self.pending = Some(Pending { handle, opcode, deadline: now + ANSWER_WITHIN });
            return Some((opcode, params));
        }
        None
    }

    /// How long until `next` may have something to say without an event arriving.
    fn idle_for(&self, now: Instant) -> Duration {
        let scheduling = self.scheduling();
        let due = self.links.values().filter(|l| scheduling && l.mode == Mode::Active).map(|l| l.due);
        let first = self.pending.map(|p| p.deadline).into_iter().chain(due).min();
        first.map_or(Duration::MAX, |t| t.saturating_duration_since(now))
    }

    /// Takes one event from the radio: its code and parameters.
    fn on_event(&mut self, code: u8, body: &[u8], now: Instant) {
        match (code, body) {
            (EV_COMMAND_STATUS, &[status, _, lo, hi, ..]) => {
                let Some(p) = self.pending.filter(|p| p.opcode == u16::from_le_bytes([lo, hi])) else { return };
                // Accepted: the outcome follows as a mode change.
                if status == 0 {
                    return;
                }
                self.pending = None;
                let Some(link) = self.links.get_mut(&p.handle) else { return };
                if status == ALREADY {
                    link.mode = if p.opcode == SNIFF { Mode::Sniff } else { Mode::Active };
                    link.due = now;
                } else {
                    link.mode = Mode::Active;
                    link.due = now + ASK_AGAIN_AFTER;
                    if link.said.replace(Said::Refused) != Some(Said::Refused) {
                        let mac = show(link.mac);
                        self.notes.push(format!("Bluetooth: the radio refused a schedule for {mac} (0x{status:02x})"));
                    }
                }
            }
            (EV_MODE_CHANGE, &[status, lo, hi, mode, ilo, ihi, ..]) => {
                let handle = u16::from_le_bytes([lo, hi]);
                if self.pending.is_some_and(|p| p.handle == handle) {
                    self.pending = None;
                }
                let Some(link) = self.links.get_mut(&handle) else { return };
                let mac = show(link.mac);
                if status != 0 {
                    link.mode = Mode::Active;
                    link.due = now + ASK_AGAIN_AFTER;
                    if link.said.replace(Said::NoRoom) != Some(Said::NoRoom) {
                        self.notes.push(format!(
                            "Bluetooth: no room on the schedule for {mac} (0x{status:02x}), it is served in the time left over"
                        ));
                    }
                } else if mode == MODE_SNIFF {
                    link.mode = Mode::Sniff;
                    link.since = Some(now);
                    if link.said.replace(Said::Scheduled) != Some(Said::Scheduled) {
                        let every = u16::from_le_bytes([ilo, ihi]) as f32 * 0.625;
                        self.notes.push(format!("Bluetooth: {mac} is on a fixed schedule, every {every:.2} ms"));
                    }
                } else if link.mode == Mode::Unknown {
                    // The answer to our own opening question.
                    link.mode = Mode::Active;
                    link.due = now;
                } else {
                    // The kernel sent the controller something. Go back shortly; if this
                    // keeps happening, less and less eagerly.
                    let settled = link.since.map_or(true, |t| now.saturating_duration_since(t) > SETTLED_AFTER);
                    link.wait = if settled { QUICKEST_RETURN } else { (link.wait * 2).min(SLOWEST_RETURN) };
                    link.mode = Mode::Active;
                    link.due = now + link.wait;
                }
            }
            (EV_DISCONNECTED, &[0, lo, hi, ..]) => {
                self.links.remove(&u16::from_le_bytes([lo, hi]));
            }
            _ => {}
        }
    }
}

/// Starts keeping `pads` on the schedule, in the background, for as long as
/// the program runs.
#[cfg(target_os = "linux")]
pub fn keep(pads: Pads) {
    std::thread::spawn(move || {
        let mut told = false;
        loop {
            // The radio is not touched before there is a controller on it.
            if !pads.list().is_empty() {
                if let Err(e) = radio::run(&pads) {
                    // No radio, no permission, or Bluetooth is being restarted.
                    if !told {
                        told = true;
                        println!("Bluetooth: cannot arrange the radio's schedule ({e}); controllers work without it");
                    }
                    std::thread::sleep(Duration::from_secs(4));
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

#[cfg(target_os = "linux")]
mod radio {
    use super::{Keeper, Mac, Pads, EV_ROLE_CHANGE};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    // From the kernel's Bluetooth headers (hci.h, hci_sock.h), which libc does not carry.
    const BTPROTO_HCI: libc::c_int = 1;
    const SOL_HCI: libc::c_int = 0;
    const HCI_FILTER: libc::c_int = 2;
    const HCI_COMMAND_PKT: u8 = 1;
    const HCI_EVENT_PKT: u8 = 4;
    const HCIGETCONNLIST: u32 = 0x8004_48d4; // _IOR('H', 212, int)
    const ACL_LINK: u8 = 1;
    /// This machine sets the pace on the link, so the schedule is ours to ask for.
    const HCI_LM_MASTER: u32 = 1;
    const MAX_LINKS: usize = 16;

    /// The links are looked up again when the set of controllers changes, and
    /// this often regardless.
    const REFRESH_EVERY: Duration = Duration::from_secs(30);
    /// How often to look whether the set of controllers changed.
    const LOOK_EVERY: Duration = Duration::from_secs(1);

    #[repr(C)]
    struct Filter {
        type_mask: u32,
        event_mask: [u32; 2],
        opcode: u16,
    }

    #[repr(C)]
    struct Address {
        family: libc::sa_family_t,
        dev: u16,
        channel: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ConnInfo {
        handle: u16,
        /// Last byte of the written address first.
        bdaddr: [u8; 6],
        kind: u8,
        out: u8,
        state: u16,
        link_mode: u32,
    }

    #[repr(C)]
    struct ConnList {
        dev_id: u16,
        conn_num: u16,
        conns: [ConnInfo; MAX_LINKS],
    }

    const _: () = assert!(std::mem::size_of::<Filter>() == 16);
    const _: () = assert!(std::mem::size_of::<Address>() == 6);
    const _: () = assert!(std::mem::size_of::<ConnInfo>() == 16);
    const _: () = assert!(std::mem::size_of::<ConnList>() == 4 + 16 * MAX_LINKS);

    fn check(result: libc::c_int) -> io::Result<()> {
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// A raw socket to the first Bluetooth radio, receiving all of its events.
    struct Radio(OwnedFd);

    impl Radio {
        fn open() -> io::Result<Radio> {
            let fd = unsafe { libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
            check(fd)?;
            let radio = Radio(unsafe { OwnedFd::from_raw_fd(fd) });
            let filter = Filter { type_mask: 1 << HCI_EVENT_PKT, event_mask: [!0, !0], opcode: 0 };
            let address = Address { family: libc::AF_BLUETOOTH as libc::sa_family_t, dev: 0, channel: 0 };
            unsafe {
                check(libc::setsockopt(
                    fd,
                    SOL_HCI,
                    HCI_FILTER,
                    &filter as *const Filter as *const libc::c_void,
                    std::mem::size_of::<Filter>() as libc::socklen_t,
                ))?;
                check(libc::bind(
                    fd,
                    &address as *const Address as *const libc::sockaddr,
                    std::mem::size_of::<Address>() as libc::socklen_t,
                ))?;
            }
            Ok(radio)
        }

        fn command(&self, opcode: u16, params: &[u8]) -> io::Result<()> {
            let mut packet = vec![HCI_COMMAND_PKT, opcode as u8, (opcode >> 8) as u8, params.len() as u8];
            packet.extend_from_slice(params);
            let sent = unsafe { libc::write(self.0.as_raw_fd(), packet.as_ptr() as *const libc::c_void, packet.len()) };
            if sent < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Waits for an event. Returns its length, 0 when none came in time.
        fn event(&self, buf: &mut [u8], wait: Duration) -> io::Result<usize> {
            let fd = self.0.as_raw_fd();
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let ready = unsafe { libc::poll(&mut pfd, 1, wait.as_millis() as libc::c_int) };
            if ready < 0 {
                let e = io::Error::last_os_error();
                return if e.kind() == io::ErrorKind::Interrupted { Ok(0) } else { Err(e) };
            }
            if ready == 0 {
                return Ok(0);
            }
            // A radio that was switched off or unplugged shows up as an error here.
            match unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) } {
                n if n > 0 => Ok(n as usize),
                0 => Err(io::ErrorKind::UnexpectedEof.into()),
                _ => Err(io::Error::last_os_error()),
            }
        }

        /// Handle and address of every classic Bluetooth link this machine sets the pace on.
        fn links(&self) -> io::Result<Vec<(u16, Mac)>> {
            let mut list: ConnList = unsafe { std::mem::zeroed() };
            list.conn_num = MAX_LINKS as u16;
            check(unsafe { libc::ioctl(self.0.as_raw_fd(), HCIGETCONNLIST as _, &mut list as *mut ConnList) })?;
            let found = &list.conns[..(list.conn_num as usize).min(MAX_LINKS)];
            Ok(found
                .iter()
                .filter(|c| c.kind == ACL_LINK && c.link_mode & HCI_LM_MASTER != 0)
                .map(|c| {
                    let mut mac = c.bdaddr;
                    mac.reverse();
                    (c.handle, mac)
                })
                .collect())
        }
    }

    /// Runs until no controller is left (`Ok`) or the radio cannot be used.
    pub fn run(pads: &Pads) -> io::Result<()> {
        let radio = Radio::open()?;
        let mut keeper = Keeper::default();
        let mut known: Option<Vec<Mac>> = None;
        let mut refreshed = Instant::now();
        let mut buf = [0u8; 260];
        loop {
            let now = Instant::now();
            let streamed = pads.list();
            if known.as_ref() != Some(&streamed) || now.duration_since(refreshed) >= REFRESH_EVERY {
                let links: Vec<(u16, Mac)> =
                    radio.links()?.into_iter().filter(|(_, mac)| streamed.contains(mac)).collect();
                keeper.sync(&links, now);
                (known, refreshed) = (Some(streamed.clone()), now);
            }
            if streamed.is_empty() {
                return Ok(());
            }
            if let Some((opcode, params)) = keeper.next(now) {
                radio.command(opcode, &params)?;
            }
            let wait = keeper.idle_for(now).clamp(Duration::from_millis(20), LOOK_EVERY);
            let n = radio.event(&mut buf, wait)?;
            if n >= 3 && buf[0] == HCI_EVENT_PKT {
                // A link that changes hands may have become ours to schedule.
                if buf[1] == EV_ROLE_CHANGE {
                    known = None;
                }
                keeper.on_event(buf[1], &buf[3..n], Instant::now());
            }
            for note in keeper.notes.drain(..) {
                println!("{note}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Mac = [0x14, 0x3a, 0x9a, 0xee, 0x24, 0xe2];
    const B: Mac = [0x14, 0x3a, 0x9a, 0xf0, 0x43, 0x33];
    const S: Duration = Duration::from_secs(1);

    fn status(opcode: u16, status: u8) -> Vec<u8> {
        vec![status, 1, opcode as u8, (opcode >> 8) as u8]
    }

    fn mode(handle: u16, status: u8, mode: u8) -> Vec<u8> {
        vec![status, handle as u8, (handle >> 8) as u8, mode, INTERVAL as u8, 0]
    }

    /// Two controllers, both already brought onto the schedule.
    fn two_scheduled(t: Instant) -> Keeper {
        let mut k = Keeper::default();
        k.sync(&[(11, A), (12, B)], t);
        for handle in [11, 12] {
            assert_eq!(k.next(t).map(|c| c.0), Some(EXIT_SNIFF));
            k.on_event(EV_COMMAND_STATUS, &status(EXIT_SNIFF, ALREADY), t);
            assert_eq!(k.next(t).map(|c| c.0), Some(SNIFF));
            k.on_event(EV_MODE_CHANGE, &mode(handle, 0, MODE_SNIFF), t);
        }
        assert_eq!(k.next(t), None);
        k.notes.clear();
        k
    }

    #[test]
    fn addresses() {
        assert_eq!(parse_mac("14:3a:9a:EE:24:e2"), Some(A));
        assert_eq!(show(A), "14:3A:9A:EE:24:E2");
        for bad in ["", "14:3a:9a:ee:24", "14:3a:9a:ee:24:e2:00", "14:3a:9a:ee:24:zz", "143a:9a:ee:24:e2:1"] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }

    #[test]
    fn pads_come_and_go() {
        let pads = Pads::default();
        pads.add(B);
        pads.add(A);
        assert_eq!(pads.list(), vec![A, B]);
        pads.remove(B);
        pads.remove(B);
        assert_eq!(pads.list(), vec![A]);
    }

    #[test]
    fn resets_then_schedules_each_link_in_turn() {
        let t = Instant::now();
        let mut k = Keeper::default();
        k.sync(&[(11, A), (12, B)], t);

        // One question at a time: nothing more until the radio has answered.
        assert_eq!(k.next(t), Some((EXIT_SNIFF, vec![11, 0])));
        assert_eq!(k.next(t), None);
        k.on_event(EV_COMMAND_STATUS, &status(EXIT_SNIFF, 0), t);
        assert_eq!(k.next(t), None);
        k.on_event(EV_MODE_CHANGE, &mode(11, 0, 0), t);

        // It was on a schedule (a previous run's) and is free now. On to ours.
        assert_eq!(k.next(t), Some((SNIFF, vec![11, 0, 16, 0, 16, 0, 2, 0, 0, 0])));
        k.on_event(EV_COMMAND_STATUS, &status(SNIFF, 0), t);
        k.on_event(EV_MODE_CHANGE, &mode(11, 0, MODE_SNIFF), t);

        // The other one was free already.
        assert_eq!(k.next(t), Some((EXIT_SNIFF, vec![12, 0])));
        k.on_event(EV_COMMAND_STATUS, &status(EXIT_SNIFF, ALREADY), t);
        assert_eq!(k.next(t).map(|c| c.0), Some(SNIFF));
        k.on_event(EV_MODE_CHANGE, &mode(12, 0, MODE_SNIFF), t);

        assert_eq!(k.next(t), None);
        assert_eq!(k.idle_for(t), Duration::MAX);
        assert_eq!(
            k.notes,
            [
                "Bluetooth: 14:3A:9A:EE:24:E2 is on a fixed schedule, every 10.00 ms",
                "Bluetooth: 14:3A:9A:F0:43:33 is on a fixed schedule, every 10.00 ms"
            ]
        );
    }

    #[test]
    fn a_single_controller_is_left_alone() {
        let t = Instant::now();
        let mut k = Keeper::default();
        k.sync(&[(11, A)], t);
        assert_eq!(k.next(t), Some((EXIT_SNIFF, vec![11, 0])));
        k.on_event(EV_COMMAND_STATUS, &status(EXIT_SNIFF, ALREADY), t);
        assert_eq!(k.next(t + S), None);

        // A second one arrives: both go on the schedule. It leaves: the first is freed.
        k.sync(&[(11, A), (12, B)], t);
        assert_eq!(k.next(t).map(|c| c.0), Some(SNIFF));
        k.on_event(EV_MODE_CHANGE, &mode(11, 0, MODE_SNIFF), t);
        k.on_event(EV_DISCONNECTED, &[0, 12, 0, 0x13], t);
        assert_eq!(k.next(t), Some((EXIT_SNIFF, vec![11, 0])));
        k.on_event(EV_MODE_CHANGE, &mode(11, 0, 0), t);
        assert_eq!(k.next(t + 60 * S), None);
    }

    #[test]
    fn returns_after_the_kernel_takes_a_link_off_and_backs_off() {
        let t = Instant::now();
        let mut k = two_scheduled(t);

        // Rumble after a quiet minute: back a second later.
        let t = t + 60 * S;
        k.on_event(EV_MODE_CHANGE, &mode(11, 0, 0), t);
        assert_eq!(k.next(t), None);
        assert_eq!(k.idle_for(t), S);
        assert_eq!(k.next(t + S), Some((SNIFF, vec![11, 0, 16, 0, 16, 0, 2, 0, 0, 0])));
        k.on_event(EV_MODE_CHANGE, &mode(11, 0, MODE_SNIFF), t + S);

        // Kicked off again straight away, and again: 2 s, 4 s, ... 15 s at most.
        let mut t = t + S;
        for wait in [2, 4, 8, 15, 15] {
            k.on_event(EV_MODE_CHANGE, &mode(11, 0, 0), t);
            assert_eq!(k.idle_for(t), wait * S);
            t += wait * S;
            assert_eq!(k.next(t).map(|c| c.0), Some(SNIFF));
            k.on_event(EV_MODE_CHANGE, &mode(11, 0, MODE_SNIFF), t);
        }
        assert!(k.notes.is_empty(), "already said that it is on the schedule");
    }

    #[test]
    fn a_link_that_does_not_fit_is_asked_about_again_later() {
        let t = Instant::now();
        let mut k = two_scheduled(t);
        k.on_event(EV_MODE_CHANGE, &mode(12, 0, 0), t);
        let t = t + 2 * S;
        assert_eq!(k.next(t).map(|c| c.0), Some(SNIFF));
        k.on_event(EV_COMMAND_STATUS, &status(SNIFF, 0), t);
        k.on_event(EV_MODE_CHANGE, &mode(12, 0x0d, 0), t);
        assert_eq!(
            k.notes,
            ["Bluetooth: no room on the schedule for 14:3A:9A:F0:43:33 (0x0d), it is served in the time left over"]
        );
        assert_eq!(k.next(t + 29 * S), None);
        assert_eq!(k.next(t + 30 * S), Some((SNIFF, vec![12, 0, 16, 0, 16, 0, 2, 0, 0, 0])));
        k.on_event(EV_MODE_CHANGE, &mode(12, 0x0d, 0), t + 30 * S);
        assert_eq!(k.notes.len(), 1, "said once");
    }

    #[test]
    fn a_refusal_or_no_answer_does_not_stall_the_others() {
        let t = Instant::now();
        let mut k = Keeper::default();
        k.sync(&[(11, A), (12, B)], t);
        assert_eq!(k.next(t), Some((EXIT_SNIFF, vec![11, 0])));
        k.on_event(EV_COMMAND_STATUS, &status(EXIT_SNIFF, ALREADY), t);
        assert_eq!(k.next(t), Some((SNIFF, vec![11, 0, 16, 0, 16, 0, 2, 0, 0, 0])));
        k.on_event(EV_COMMAND_STATUS, &status(SNIFF, 0x12), t);
        assert_eq!(k.notes, ["Bluetooth: the radio refused a schedule for 14:3A:9A:EE:24:E2 (0x12)"]);

        // The other one is asked next, and its second question is never answered.
        assert_eq!(k.next(t), Some((EXIT_SNIFF, vec![12, 0])));
        k.on_event(EV_COMMAND_STATUS, &status(EXIT_SNIFF, ALREADY), t);
        assert_eq!(k.next(t).map(|c| (c.0, c.1[0])), Some((SNIFF, 12)));
        assert_eq!(k.next(t + 2 * S), None);
        assert_eq!(k.next(t + 3 * S), None, "left alone for a moment");
        assert_eq!(k.next(t + 9 * S).map(|c| c.1[0]), Some(12));

        // An answer about someone else's command is not taken for ours.
        k.on_event(EV_COMMAND_STATUS, &status(EXIT_SNIFF, ALREADY), t + 9 * S);
        assert_eq!(k.next(t + 9 * S), None);
    }
}
