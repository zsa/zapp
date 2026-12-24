//! The left half's event log (`BLOB_EVENTS`), decoded to plain lines. Layout:
//! `voyager_left/src/freeze_layout.h` in the firmware.

/// "XEVT", little-endian.
const MAGIC: u32 = 0x5456_4558;
const LAYOUT: u16 = 1;
const HEADER_SIZE: usize = 16;
const ENTRY_SIZE: usize = 8;

const BOOT: u8 = 0x01;
const BLE_CONNECTED: u8 = 0x05;
const BLE_DISCONNECTED: u8 = 0x06;
const RIGHT_LINK: u8 = 0x0A;
const FREEZE: u8 = 0x0E;
const FATAL: u8 = 0x0F;
const RIGHT_BOOT: u8 = 0x20;
/// How long before the right half's start its earlier entries are dated.
const RIGHT_BOOT_GAP: u32 = 5_000;

/// One entry as the board stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Event {
    /// Milliseconds since that boot; the reset reasons for a boot entry.
    pub t: u32,
    pub code: u8,
    pub a: u8,
    pub b: u16,
}

/// The whole log, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLog {
    /// Milliseconds since the board's boot when the log was read.
    pub now_ms: u32,
    pub events: Vec<Event>,
}

/// `None` when `bytes` is not an event log this understands.
pub fn parse(bytes: &[u8]) -> Option<EventLog> {
    let header = bytes.get(..HEADER_SIZE)?;
    let entry_size = usize::from(le16(header, 10));
    if le32(header, 0) != MAGIC || le16(header, 4) != LAYOUT || entry_size != ENTRY_SIZE {
        return None;
    }
    let events = bytes[HEADER_SIZE..]
        .chunks_exact(ENTRY_SIZE)
        .take(usize::from(le16(header, 8)))
        .map(|entry| Event {
            t: le32(entry, 0),
            code: entry[4],
            a: entry[5],
            b: le16(entry, 6),
        })
        .collect();
    Some(EventLog {
        now_ms: le32(header, 12),
        events,
    })
}

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

impl EventLog {
    /// Index of the first entry of the boot the board is on. 0 when that boot
    /// has pushed its own boot entry out of the log.
    pub fn current_boot(&self) -> usize {
        self.events.iter().rposition(Event::is_boot).unwrap_or(0)
    }

    /// Which entries are the right half's from before it restarted. It knows
    /// no time for them: they carry the restart's, or 0 when that was before
    /// the left half started.
    pub fn untimed(&self) -> Vec<bool> {
        let mut untimed = vec![false; self.events.len()];
        let mut run: Vec<usize> = Vec::new();
        for (index, event) in self.events.iter().enumerate() {
            match event.code {
                BOOT => run.clear(),
                RIGHT_BOOT => {
                    for before in run.drain(..) {
                        let gap = event.t.checked_sub(self.events[before].t);
                        untimed[before] |= gap.is_some_and(|gap| gap <= RIGHT_BOOT_GAP);
                    }
                    untimed[index] = event.t == 0;
                }
                0x20..=0x3F => {
                    untimed[index] = event.t == 0;
                    run.push(index);
                }
                _ => {}
            }
        }
        untimed
    }
}

impl Event {
    /// The left half started here.
    pub fn is_boot(&self) -> bool {
        self.code == BOOT
    }

    /// The entry in plain words.
    pub fn text(&self) -> String {
        let Self { t, code, a, b } = *self;
        let on = a != 0;
        match code {
            BOOT => {
                let again = match a {
                    0 => String::new(),
                    n => format!(", {n} automatic restarts in a row before it"),
                };
                format!("left half started, boot {b}, cause: {}{again}", reset_cause(t))
            }
            0x02 => pick(on, "halves joined by cable", "cable between the halves unplugged").into(),
            0x03 => pick(on, "USB power present", "USB power gone").into(),
            0x04 => pick(on, "USB computer present", "USB computer gone").into(),
            BLE_CONNECTED if b != 0 => {
                format!("Bluetooth connection failed, reason {}", hci_reason(b))
            }
            BLE_CONNECTED => format!("Bluetooth connected, slot {}", slot(a)),
            BLE_DISCONNECTED => format!(
                "Bluetooth disconnected, slot {}, reason {}",
                slot(a),
                hci_reason(b)
            ),
            0x07 => format!("Bluetooth slot {} {}", slot(a), bank_state(b)),
            0x08 => pick(on, "pairing window opened", "pairing window closed").into(),
            0x09 if on => "pairing finished".into(),
            0x09 => format!("pairing failed, security error {b}"),
            RIGHT_LINK => match a {
                0 if b == 1 => "radio between the halves off, they are joined by cable".into(),
                0 if b == 2 => "radio between the halves off, the left half stopped it".into(),
                0 => "radio between the halves lost".into(),
                1 => "radio between the halves up".into(),
                2 => "right half runs a different firmware version".into(),
                n => format!("radio between the halves, state {n}"),
            },
            0x0B => pick(on, "main chip (left half) connected", "main chip (left half) restarted").into(),
            0x0C => {
                let state = match a {
                    0 => "keyboard awake".into(),
                    2 => "keyboard asleep".into(),
                    n => format!("keyboard idle, step {n}"),
                };
                match b {
                    0 => state,
                    n => format!("{state} ({n} earlier sleep or wake changes left out)"),
                }
            }
            0x0D => pick(on, "firmware update started", "firmware update ended").into(),
            FREEZE => format!("left half froze, stalled: {}, restarting", names(a, &QUEUES)),
            FATAL => format!("left half crashed, {}, restarting", fatal_reason(a)),
            0x10 => "freeze record marked as reported".into(),
            0x11 => pick(a == 2, "switching off, battery empty", "switching off").into(),
            0x12 => skipped(a, b),
            0x13 if a == 1 => format!("right half switched off, silent after {b} ms"),
            0x13 => format!("right half asked to switch off, still on after {b} ms"),
            0x14 => {
                let why = pick(a == 2, "battery empty", "asked to");
                format!("did not switch off ({why}), {}", still_on(b))
            }
            0x15 => format!("the keyboard could not save its log, error {b}"),
            0x16 => format!(
                "Bluetooth encryption failed, slot {}: {}",
                slot(a),
                security_error(b)
            ),
            0x17 => format!(
                "that connection: interval {}{} ms, latency {}, timeout {} s",
                pick(a == 255, "at least ", ""),
                f32::from(a) * 1.25,
                b >> 9,
                f32::from(b & 0x1FF) / 10.0
            ),
            0x18 => {
                let mode = match a {
                    0 => "mouse".into(),
                    1 => "touchpad".into(),
                    2 => "Navigator".into(),
                    n => format!("{n}"),
                };
                let from = match b {
                    0 => "set by the computer".into(),
                    1 => "reset when the computer connected".into(),
                    2 => "restored from the last time".into(),
                    n => format!("source {n}"),
                };
                format!("pointer mode {mode}, {from}")
            }
            0x19 => format!("left half {}", power_chip(a, b)),
            0x1A if b != 0 => format!("left half power chip not read, error {b}"),
            0x1A => format!("left half {}", power_reset(a)),
            0x1B => format!("{b} right half events missed"),
            0x20..=0x3F => match self.right_text() {
                Some(text) => format!("right half: {text}"),
                None => self.raw(),
            },
            _ => self.raw(),
        }
    }
}

impl Event {
    fn raw(&self) -> String {
        let Self { t, code, a, b } = *self;
        format!("event {code:#04x}, a {a}, b {b}, t {t}")
    }

    /// The right half's own events, `zsa_right_events.h` in the firmware.
    fn right_text(&self) -> Option<String> {
        let Self { code, a, b, .. } = *self;
        let on = a != 0;
        let result = |what: &str| match on {
            true => format!("{what} ready"),
            false => format!("{what} failed, error {b}"),
        };
        let rewritten = |b: u16| match b {
            0 => "rewritten".to_string(),
            err => format!("rewrite failed, error {err}"),
        };
        Some(match code {
            0x20 => {
                let power = match a {
                    0xFF => "power chip not read".into(),
                    bits => power_reset(bits),
                };
                format!("started, cause: {}, {power}", reset_cause(u32::from(b)))
            }
            0x21 if on => "hears the left half".into(),
            0x21 if b == 1 => "radio off while USB power is on the cable".into(),
            0x21 if b == 2 => {
                "radio off while the cable, or a line held low, uses its key bus".into()
            }
            0x21 => "lost the left half".into(),
            0x22 => {
                let kind = pick(a & 1 != 0, "fast", "full");
                match a >> 1 {
                    0 => format!("radio trouble, moved off channel {b} ({kind} search)"),
                    n => format!("radio trouble, moved off channel {b} ({kind} search), {n} more since the last one logged"),
                }
            }
            0x23 if on => "reached by the main chip over the cable".into(),
            0x23 => "no longer reached over the cable (unplugged, or the keyboard asleep)".into(),
            0x24 => pick(on, "USB power present", "USB power gone").into(),
            0x25 => result("lights"),
            0x26 if a == 1 => format!("light chip was on the wrong page, {}", rewritten(b)),
            0x26 => format!("light settings were lost ({a:#04x}), {}", rewritten(b)),
            0x27 if a == 2 => format!("KEYS DEAD, the key chip lost its settings ({b:#06x})"),
            0x27 if a == 3 => format!("KEYS DEAD, the key chip is in the wrong mode ({b:#04x})"),
            0x27 if on => "keys ready".into(),
            0x27 => format!(
                "KEYS DEAD, error {}{}",
                b & 0x7FFF,
                pick(b & 0x8000 != 0, ", data line held low", "")
            ),
            0x28 => match a {
                0 => format!("radio restart failed, error {b}"),
                1 => "radio stuck, a packet never finished sending".into(),
                2 => "radio sending again".into(),
                n => format!("radio state {n}, error {b}"),
            },
            0x29 if a == 1 && b == 1 => "shutting down, asked over the cable".into(),
            0x29 => format!("shutting down, {}", right_off(a)),
            0x2A => format!(
                "crashed, {}, at image + {:#x}, restarting",
                fatal_reason(a),
                u32::from(b) * 16
            ),
            0x2B => {
                let part = match a {
                    1 => "key bus".into(),
                    2 => "cable mailbox".into(),
                    3 => "cable sensor".into(),
                    4 => "pairing data".into(),
                    5 => "encryption".into(),
                    6 => "radio".into(),
                    7 => "update transport".into(),
                    8 => "USB power callback".into(),
                    n => format!("part {n}"),
                };
                format!("START-UP FAILED, {part}, error {b}")
            }
            0x2C => match a {
                0 => format!("pointer module gone, error {b}"),
                1 => "trackball found".into(),
                2 => "trackpad found".into(),
                n => format!("pointer module {n} found"),
            },
            0x2D => power_chip(a, b),
            0x2E if !on => "charger error cleared".into(),
            0x2E => format!(
                "charger error {a:#04x}: {}, status {:#04x}, sensor {:#04x}",
                names(a, &CHARGER_ERRORS),
                b & 0xFF,
                b >> 8
            ),
            0x2F if a & 0x80 != 0 => "key bus free again".into(),
            0x2F => {
                let line = match a & 3 {
                    0 => "no line held low",
                    1 => "data line held low",
                    2 => "clock line held low",
                    _ => "both lines held low",
                };
                format!("KEY BUS BLOCKED for {b} s, {line}")
            }
            0x30 => {
                let queue = names(a, &["main queue", "pointer and power queue"]);
                match b {
                    0 => format!("STALLED: {queue}"),
                    secs => format!("{queue} ran again after {secs} s"),
                }
            }
            0x31 => format!("did not shut down ({}), {}", right_off(a), still_on(b)),
            0x32 => format!("could not save its log, error {b}"),
            0x33 => skipped(a, b),
            0x34 => format!("{b} older events dropped before the left half took them"),
            _ => return None,
        })
    }
}

/// What the left half watches for a freeze.
const QUEUES: [&str; 4] = ["system work queue", "hid_wq", "slow_wq", "main loop"];

/// Zephyr's `k_fatal_error_reason` and its Cortex-M ones.
fn fatal_reason(code: u8) -> String {
    let what = match code {
        0 => "CPU exception",
        1 => "unhandled interrupt",
        2 => "stack overflow",
        3 => "kernel oops",
        4 => "kernel panic",
        16..=21 => "memory fault",
        22..=28 => "bus fault",
        32 => "stack overflow",
        29..=36 => "usage fault",
        37 => "secure fault",
        n => return format!("code {n}"),
    };
    format!("{what} ({code})")
}

/// BCHGERRREASON's bits.
const CHARGER_ERRORS: [&str; 7] = [
    "temperature sensor",
    "battery voltage sensor",
    "battery voltage low",
    "trickle voltage",
    "measurement timeout",
    "charge timeout",
    "trickle charge timeout",
];

/// The names of the bits set in `value`.
fn names(value: u8, names: &[&str]) -> String {
    let set: Vec<&str> = names
        .iter()
        .enumerate()
        .filter(|(bit, _)| value & (1 << bit) != 0)
        .map(|(_, name)| *name)
        .collect();
    match set.is_empty() {
        true => "unknown".into(),
        false => set.join(", "),
    }
}

fn right_off(reason: u8) -> String {
    match reason {
        1 => "the left half asked".into(),
        2 => "battery empty".into(),
        3 => "left half silent too long".into(),
        4 => "battery empty at start".into(),
        n => format!("reason {n}"),
    }
}

/// Zephyr's ETIMEDOUT: accepted, and still running afterwards.
fn still_on(error: u16) -> String {
    match error {
        116 => "accepted but still on".into(),
        n => format!("error {n}"),
    }
}

/// Entries of an event the board left out of its log.
fn skipped(code: u8, count: u16) -> String {
    let what = match code {
        0x02 | 0x23 => "cable",
        0x03 | 0x24 => "USB power",
        0x04 => "USB computer",
        0x05 => "Bluetooth connected",
        0x06 => "Bluetooth disconnected",
        0x07 => "Bluetooth slot",
        0x08 => "pairing window",
        0x09 => "pairing result",
        0x0A => "radio between the halves",
        0x0B => "main chip link",
        0x0C => "idle",
        0x0D => "firmware update",
        0x10 => "freeze record reported",
        0x14 | 0x31 => "switch-off failed",
        0x15 | 0x32 => "log not saved",
        0x16 => "Bluetooth encryption failed",
        0x17 => "Bluetooth connection details",
        0x18 => "pointer mode",
        0x19 | 0x2D => "power chip",
        0x1B => "right half events missed",
        0x21 => "left half heard or lost",
        0x25 => "lights",
        0x26 => "light settings lost",
        0x27 => "keys",
        0x28 => "radio",
        0x2C => "pointer module",
        0x2E => "charger error",
        0x2F => "key bus",
        0x30 => "stall",
        0x34 => "events dropped",
        n => return format!("repeated: {count} more events {n:#04x} before this, left out"),
    };
    format!("repeated: {count} more \"{what}\" before this, left out")
}

/// Zephyr's `bt_security_err`.
fn security_error(error: u16) -> String {
    match error {
        1 => "authentication failed".into(),
        2 => "the computer or the keyboard no longer has the pairing key".into(),
        3 => "no out-of-band data".into(),
        4 => "security level not reached".into(),
        5 => "pairing not supported".into(),
        6 => "pairing not allowed".into(),
        7 => "invalid parameters".into(),
        8 => "key rejected".into(),
        n => format!("error {n}"),
    }
}

fn power_chip(step: u8, value: u16) -> String {
    let what = match step {
        0 => return format!("power chip working after {value} tries"),
        1 => "its bus is not ready".into(),
        2 => "it does not answer".into(),
        3 => "its drivers did not start".into(),
        4 => "it could not be set up".into(),
        n => format!("step {n}"),
    };
    format!("power chip not working, {what}, error {value}")
}

fn power_reset(bits: u8) -> String {
    match bits {
        0 => "power chip: no fault recorded".into(),
        bits => format!("power chip: {}", power_cause(bits)),
    }
}

/// nPM1300 RSTCAUSE.
fn power_cause(bits: u8) -> String {
    if bits & 0x20 != 0 {
        format!("supply voltage too low, an empty battery or a short dip ({bits:#04x})")
    } else {
        format!("reset cause {bits:#04x}")
    }
}

fn pick(on: bool, yes: &'static str, no: &'static str) -> &'static str {
    if on { yes } else { no }
}

/// Numbered from 1, as the computer names them.
fn slot(slot: u8) -> String {
    match slot {
        0xFF => "none".into(),
        n => (u16::from(n) + 1).to_string(),
    }
}

fn bank_state(state: u16) -> String {
    match state {
        0 => "idle".into(),
        1 => "connecting".into(),
        2 => "pairing".into(),
        3 => "connected".into(),
        4 => "off, USB computer present".into(),
        n => format!("state {n}"),
    }
}

/// An HCI status with its meaning.
fn hci_reason(reason: u16) -> String {
    let meaning = match reason {
        0x05 => "authentication failure",
        0x06 => "key missing",
        0x08 => "signal to the computer lost",
        0x13 => "ended by the computer",
        0x14 => "computer low on resources",
        0x15 => "computer powering off",
        0x16 => "ended by the keyboard",
        0x22 => "link response timeout",
        0x28 => "instant passed",
        0x3B => "connection parameters refused",
        0x3D => "encryption check failed",
        0x3E => "never established",
        _ => return format!("{reason:#04x}"),
    };
    format!("{reason:#04x} {meaning}")
}

/// nRF54L15 RESETREAS bits.
fn reset_cause(bits: u32) -> String {
    const CAUSES: [&str; 14] = [
        "reset pin",
        "watchdog 0",
        "watchdog 1",
        "debugger soft reset",
        "debugger hard reset",
        "debugger pin reset",
        "software reset",
        "CPU lockup",
        "wake from off",
        "LPCOMP wake",
        "debug interface wake",
        "timer wake",
        "NFC wake",
        "tamper",
    ];
    let set: Vec<&str> = CAUSES
        .iter()
        .enumerate()
        .filter(|(bit, _)| bits & (1 << bit) != 0)
        .map(|(_, cause)| *cause)
        .collect();
    if set.is_empty() {
        format!("none recorded ({bits:#x})")
    } else {
        format!("{} ({bits:#x})", set.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(t: u32, code: u8, a: u8, b: u16) -> Event {
        Event { t, code, a, b }
    }

    fn blob(now_ms: u32, events: &[Event]) -> Vec<u8> {
        let total = HEADER_SIZE + events.len() * ENTRY_SIZE;
        let mut out = MAGIC.to_le_bytes().to_vec();
        out.extend(LAYOUT.to_le_bytes());
        out.extend((total as u16).to_le_bytes());
        out.extend((events.len() as u16).to_le_bytes());
        out.extend((ENTRY_SIZE as u16).to_le_bytes());
        out.extend(now_ms.to_le_bytes());
        for e in events {
            out.extend(e.t.to_le_bytes());
            out.extend([e.code, e.a]);
            out.extend(e.b.to_le_bytes());
        }
        out
    }

    #[test]
    fn a_log_reads_back() {
        let events = [event(0x40, BOOT, 0, 3), event(1500, BLE_DISCONNECTED, 1, 8)];
        let log = parse(&blob(2000, &events)).expect("a log");
        assert_eq!(log.now_ms, 2000);
        assert_eq!(log.events, events);
        assert_eq!(log.current_boot(), 0);
    }

    #[test]
    fn anything_else_is_refused() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[0; 40]), None);
        let mut newer = blob(1, &[]);
        newer[4] = 2;
        assert_eq!(parse(&newer), None);
    }

    #[test]
    fn the_magic_is_the_ascii_tag() {
        assert_eq!(&blob(0, &[])[..4], b"XEVT");
    }

    #[test]
    fn the_last_boot_entry_starts_the_current_boot() {
        let log = EventLog {
            now_ms: 0,
            events: vec![
                event(9, 0x02, 1, 0),
                event(0, BOOT, 0, 1),
                event(5, RIGHT_LINK, 1, 0),
                event(0x40, BOOT, 0, 2),
            ],
        };
        assert_eq!(log.current_boot(), 3);
    }

    #[test]
    fn every_code_the_firmware_has_is_worded() {
        for code in (0x01..=0x1B).chain(0x20..=0x34) {
            for a in [0, 1, 2, 9] {
                let text = event(1, code, a, 1).text();
                assert!(!text.starts_with("event 0x"), "{code:#04x}: {text}");
            }
        }
    }

    #[test]
    fn the_right_halfs_entries_before_its_restart_have_no_time() {
        let log = EventLog {
            now_ms: 0,
            events: vec![
                event(0, BOOT, 0, 1),
                event(0, 0x27, 0, 5),
                event(20_000, 0x21, 0, 0),
                event(60_000, RIGHT_LINK, 0, 0),
                event(90_000, 0x2A, 1, 0),
                event(90_100, RIGHT_BOOT, 0, 0x40),
                event(91_000, 0x21, 1, 0),
            ],
        };
        assert_eq!(log.untimed(), [false, true, false, false, true, false, false]);
    }

    #[test]
    fn lines_name_the_reason() {
        assert_eq!(
            event(0, BLE_DISCONNECTED, 1, 0x08).text(),
            "Bluetooth disconnected, slot 2, reason 0x08 signal to the computer lost"
        );
        assert_eq!(
            event(0x40, BOOT, 0, 12).text(),
            "left half started, boot 12, cause: software reset (0x40)"
        );
        assert_eq!(event(0, RIGHT_LINK, 0, 0).text(), "radio between the halves lost");
        assert_eq!(
            event(9, 0x20, 0x20, 0).text(),
            "right half: started, cause: none recorded (0x0), \
             power chip: supply voltage too low, an empty battery or a short dip (0x20)"
        );
        assert_eq!(event(9, 0x11, 1, 0).text(), "switching off");
        assert_eq!(event(9, 0x21, 0, 0).text(), "right half: lost the left half");
        assert_eq!(event(9, 0x25, 0, 5).text(), "right half: lights failed, error 5");
        assert_eq!(
            event(9, 0x27, 0, 0x8005).text(),
            "right half: KEYS DEAD, error 5, data line held low"
        );
        assert_eq!(
            event(9, 0x17, 24, 4 << 9 | 40).text(),
            "that connection: interval 30 ms, latency 4, timeout 4 s"
        );
        assert_eq!(
            event(9, 0x12, 0x0A, 40).text(),
            "repeated: 40 more \"radio between the halves\" before this, left out"
        );
        assert_eq!(event(7, 0x7F, 1, 2).text(), "event 0x7f, a 1, b 2, t 7");
    }
}
