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
                0 => "right half radio link lost".into(),
                1 => "right half radio link up".into(),
                2 => "right half runs a different firmware version".into(),
                n => format!("right half radio link state {n}"),
            },
            0x0B => pick(on, "main chip link up", "main chip restarted").into(),
            0x0C => match a {
                0 => "keyboard active".into(),
                2 => "keyboard asleep".into(),
                n => format!("keyboard idle, step {n}"),
            },
            0x0D => pick(on, "firmware update started", "firmware update ended").into(),
            FREEZE => format!("left half froze, stalled {a:#04x}, restarting"),
            FATAL => format!("left half crashed, code {a}, restarting"),
            0x10 => "freeze record marked as reported".into(),
            0x11 => pick(a == 2, "switching off, battery empty", "switching off").into(),
            0x20..=0x2A => format!("right half: {}", self.right_text()),
            _ => format!("event {code:#04x}, a {a}, b {b}, t {t}"),
        }
    }
}

impl Event {
    /// The right half's own events, `zsa_right_events.h` in the firmware.
    fn right_text(&self) -> String {
        let Self { code, a, b, .. } = *self;
        let on = a != 0;
        let result = |what: &str| match on {
            true => format!("{what} ready"),
            false => format!("{what} failed, error {b}"),
        };
        match code {
            0x20 => {
                let power = match a {
                    0xFF => "power chip not read".into(),
                    0 => "power chip: no reset".into(),
                    bits => format!("power chip: {}", power_cause(bits)),
                };
                format!("started, cause: {}, {power}", reset_cause(u32::from(b)))
            }
            0x21 => pick(on, "hears the left half", "lost the left half").into(),
            0x22 => {
                let kind = pick(a & 1 != 0, "fast", "full");
                match a >> 1 {
                    0 => format!("radio left channel {b} to recover ({kind})"),
                    n => format!("radio left channel {b} to recover ({kind}), {n} more since the last one logged"),
                }
            }
            0x23 => pick(on, "halves joined by cable", "cable between the halves gone").into(),
            0x24 => pick(on, "USB power present", "USB power gone").into(),
            0x25 => result("lights"),
            0x26 if b == 0 => format!("light settings were lost ({a:#04x}), rewritten"),
            0x26 => format!("light settings were lost ({a:#04x}), rewrite failed, error {b}"),
            0x27 => result("keys"),
            0x28 => format!("radio restart failed, error {b}"),
            0x29 => match a {
                1 => "shutting down, the left half asked".into(),
                2 => "shutting down, battery empty".into(),
                3 => "shutting down, left half silent too long".into(),
                4 => "shutting down, battery empty at start".into(),
                n => format!("shutting down, reason {n}"),
            },
            _ => format!("crashed, code {a}, at image + {:#x}, restarting", u32::from(b) * 16),
        }
    }
}

/// nPM1300 RSTCAUSE.
fn power_cause(bits: u8) -> String {
    if bits & 0x20 != 0 {
        format!("battery voltage too low ({bits:#04x})")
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
        0x08 => "radio link lost",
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
    fn lines_name_the_reason() {
        assert_eq!(
            event(0, BLE_DISCONNECTED, 1, 0x08).text(),
            "Bluetooth disconnected, slot 2, reason 0x08 radio link lost"
        );
        assert_eq!(
            event(0x40, BOOT, 0, 12).text(),
            "left half started, boot 12, cause: software reset (0x40)"
        );
        assert_eq!(event(0, RIGHT_LINK, 0, 0).text(), "right half radio link lost");
        assert_eq!(
            event(9, 0x20, 0x20, 0).text(),
            "right half: started, cause: none recorded (0x0), \
             power chip: battery voltage too low (0x20)"
        );
        assert_eq!(event(9, 0x11, 1, 0).text(), "switching off");
        assert_eq!(event(9, 0x21, 0, 0).text(), "right half: lost the left half");
        assert_eq!(event(9, 0x25, 0, 5).text(), "right half: lights failed, error 5");
        assert_eq!(event(7, 0x7F, 1, 2).text(), "event 0x7f, a 1, b 2, t 7");
    }
}
