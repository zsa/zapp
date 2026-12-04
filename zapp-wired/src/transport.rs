//! The two ways an SMP frame reaches a half.
//!
//! Both are [`zapp_smp::SmpTransport`], and both put the same NLIP lines on
//! the wire. What differs is how many pipe messages that takes:
//!
//! * The **left** half is a UART the bootloader writes straight through, so a
//!   whole frame's worth of lines goes out as one `DATA` message.
//! * The **right** half is reached through an I2C mailbox that takes one unit
//!   at a time, so each line is its own `DATA` message.
//!
//! Reading is the same either way: the inbound stream is bytes, not messages,
//! and a frame comes out when a length and a checksum agree.

use std::time::{Duration, Instant};

use zapp_smp::{SmpTransport, TransportError};

use crate::ignition::{Ignition, IgnitionLink};
use crate::nlip;
use crate::pipe::{self, Event, Inbound, Target};
use crate::WiredError;

/// How many events to keep for a caller trying to explain a failure.
const EVENT_HISTORY: usize = 16;

/// How long a left read waits for its first byte before sending a lone
/// newline, which wakes MCUboot's serial recovery if it slept on a whole
/// request. MCUboot drops the blank line.
const NUDGE_FIRST: Duration = Duration::from_millis(250);

/// The wait between further newlines while the left half stays silent.
const NUDGE_EVERY: Duration = Duration::from_secs(1);

/// The most newlines one read sends; MCUboot has 8 line buffers.
const NUDGE_MAX: u32 = 4;

/// How long a read waits for more bytes after dropping an undecodable frame
/// before giving up on the reply.
const QUIET_AFTER_UNDECODABLE: Duration = Duration::from_millis(500);

/// The half of a transport that does not depend on how frames are split.
struct Wired<L: IgnitionLink> {
    ignition: Ignition<L>,
    target: Target,
    /// The largest SMP frame that fits the board's message limit.
    frame_budget: usize,
    lines: nlip::LineAssembler,
    messages: pipe::Reassembler,
    events: Vec<Event>,
}

impl<L: IgnitionLink> Wired<L> {
    fn new(ignition: Ignition<L>, target: Target, payload_budget: usize) -> Self {
        let frame_budget = nlip::max_frame_in(payload_budget);
        log::debug!(
            "{target:?}: {payload_budget} bytes per message is {frame_budget} bytes of frame"
        );
        let mut wired = Self {
            ignition,
            target,
            frame_budget,
            lines: nlip::LineAssembler::default(),
            messages: pipe::Reassembler::default(),
            events: Vec::new(),
        };
        // Both assemblers are already empty here. Doing it anyway is what makes
        // "a transport starts from a known state" a property of the type rather
        // than of how it happens to be built today.
        wired.reset();
        wired
    }

    /// Forgets everything half-arrived, on both layers.
    fn reset(&mut self) {
        self.messages.reset();
        self.lines.reset();
        self.events.clear();
    }

    /// A frame as one message: every line run together.
    fn write_whole(&mut self, frame: &[u8]) -> Result<(), WiredError> {
        let encoded = nlip::encode_concat(frame)?;
        if encoded.len() > pipe::MAX_PAYLOAD {
            return Err(WiredError::FrameTooLong {
                len: encoded.len(),
                budget: pipe::MAX_PAYLOAD,
            });
        }
        self.ignition.send(self.target, &encoded)?;
        self.ignition.flush(self.target)
    }

    /// A frame as one message per line, for a target that takes one at a time.
    fn write_per_line(&mut self, frame: &[u8]) -> Result<(), WiredError> {
        for line in nlip::encode(frame)? {
            self.ignition.send(self.target, &line)?;
        }
        self.ignition.flush(self.target)
    }

    /// The next SMP frame, or nothing by `timeout`.
    ///
    /// On the left, a read that has received nothing sends wake-up newlines
    /// after [`NUDGE_FIRST`], then every [`NUDGE_EVERY`], at most
    /// [`NUDGE_MAX`] times.
    ///
    /// Once this read has dropped a frame that will not decode, it ends after
    /// [`QUIET_AFTER_UNDECODABLE`] without new bytes rather than at `timeout`.
    fn read(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, WiredError> {
        let start = Instant::now();
        let mut deadline = start + timeout;
        let mut nudges = 0;
        let mut next_nudge = (self.target == Target::Left).then_some(start + NUDGE_FIRST);
        let undecodable = self.lines.undecodable();
        let mut garbled = false;
        loop {
            if let Some(frame) = self.drain()? {
                return Ok(Some(frame));
            }
            if !garbled && self.lines.undecodable() > undecodable {
                garbled = true;
                deadline = deadline.min(Instant::now() + QUIET_AFTER_UNDECODABLE);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.log_ended(garbled);
                return Ok(None);
            }
            let until_nudge = next_nudge
                .map(|at| at.saturating_duration_since(Instant::now()))
                .filter(|wait| *wait < left);
            let bytes = self.ignition.receive(until_nudge.unwrap_or(left))?;
            if bytes.is_empty() {
                if until_nudge.is_none() {
                    // The link waited out the time there was and nothing came.
                    self.log_ended(garbled);
                    return Ok(None);
                }
                self.nudge(start);
                nudges += 1;
                next_nudge = (nudges < NUDGE_MAX).then(|| Instant::now() + NUDGE_EVERY);
                continue;
            }
            next_nudge = None;
            if garbled {
                deadline = (start + timeout).min(Instant::now() + QUIET_AFTER_UNDECODABLE);
            }
            self.messages.push(&bytes);
        }
    }

    /// Says why a read came up empty.
    fn log_ended(&self, garbled: bool) {
        if garbled {
            log::debug!(
                "{:?}: read ended after an undecodable frame and {} ms without more bytes",
                self.target,
                QUIET_AFTER_UNDECODABLE.as_millis()
            );
        }
        self.log_held();
    }

    /// Sends the left half a lone newline; a failure is only logged.
    fn nudge(&mut self, start: Instant) {
        log::debug!(
            "{:?}: no reply after {} ms, sending a wake-up newline",
            self.target,
            start.elapsed().as_millis()
        );
        let sent = self
            .ignition
            .send(self.target, b"\n")
            .and_then(|()| self.ignition.flush(self.target));
        if let Err(err) = sent {
            log::debug!("{:?}: wake-up newline not sent: {err}", self.target);
        }
    }

    /// Says what a read that came up empty is still holding.
    ///
    /// A reply that never arrives either never left the board or arrived
    /// short of its end, and only this side can tell the two apart: bytes held
    /// here are the front of a reply whose rest the bridge or the half is
    /// sitting on.
    fn log_held(&self) {
        log::debug!(
            "{:?}: read timed out holding {} bytes of an unfinished pipe message and {} \
             of an unfinished frame",
            self.target,
            self.messages.pending(),
            self.lines.pending()
        );
    }

    /// Everything already reassembled, up to the next whole frame.
    fn drain(&mut self) -> Result<Option<Vec<u8>>, WiredError> {
        loop {
            match self.messages.take() {
                Ok(Some(Inbound::Data { payload, .. })) => {
                    self.lines.push(&payload);
                    // Cannot fail: everything that is not a whole frame is
                    // skipped and counted rather than reported, because a
                    // stream you can join anywhere has no such thing as a
                    // byte the caller could act on.
                    if let Some(frame) = self.lines.take() {
                        return Ok(Some(frame));
                    }
                }
                Ok(Some(Inbound::Event { event, .. })) => self.record(event)?,
                Ok(None) => return Ok(None),
                // A message this build cannot read is a diagnostic lost, not a
                // transfer lost: the stream stays aligned either way.
                Err(err) => log::warn!("{err}"),
            }
        }
    }

    /// Notes an event, and fails the read if it means the link is gone.
    ///
    /// Even the fatal one is only logged: it comes back as the error, and what
    /// to say about a link that went away is the caller's to decide.
    fn record(&mut self, event: Event) -> Result<(), WiredError> {
        log::debug!("{event}");
        if self.events.len() == EVENT_HISTORY {
            self.events.remove(0);
        }
        self.events.push(event);
        if event.code.is_fatal() {
            return Err(WiredError::Event(event));
        }
        Ok(())
    }
}

macro_rules! transport {
    ($name:ident, $target:expr, $write:ident, $doc:literal) => {
        #[doc = $doc]
        pub struct $name<L: IgnitionLink> {
            inner: Wired<L>,
        }

        impl<L: IgnitionLink> $name<L> {
            /// Asks the board what one message may carry, and sizes requests
            /// from it.
            pub fn new(mut ignition: Ignition<L>) -> Result<Self, WiredError> {
                let budget = ignition.status()?.payload_budget();
                Ok(Self::with_payload_budget(ignition, budget))
            }

            /// The same, for a caller that has already read the status.
            pub fn with_payload_budget(ignition: Ignition<L>, payload_budget: usize) -> Self {
                Self {
                    inner: Wired::new(ignition, $target, payload_budget),
                }
            }

            /// The vendor interface underneath, for the requests that are not
            /// frames: selecting a half, releasing MD, resetting.
            pub fn ignition(&mut self) -> &mut Ignition<L> {
                &mut self.inner.ignition
            }

            /// What the bridge has reported, oldest first.
            pub fn events(&self) -> &[Event] {
                &self.inner.events
            }

            /// Forgets a frame half-arrived and everything reported so far.
            ///
            /// For a caller that has just pointed the bridge somewhere else:
            /// whatever is still buffered belongs to the half that was
            /// selected before, and the events belong to that exchange too.
            /// A transport built fresh per half — which is what both callers
            /// in this workspace do — gets this from its constructor.
            pub fn reset(&mut self) {
                self.inner.reset();
            }

            /// Bytes thrown away for want of a marker.
            ///
            /// Non-zero after joining a stream mid-exchange, which is worth
            /// being able to report when a transfer times out on a link that
            /// looks otherwise healthy.
            pub fn discarded(&self) -> usize {
                self.inner.lines.discarded()
            }

            pub fn into_ignition(self) -> Ignition<L> {
                self.inner.ignition
            }
        }

        impl<L: IgnitionLink + 'static> SmpTransport for $name<L> {
            /// The largest SMP frame one write can carry.
            ///
            /// MCUboot's serial recovery has no `os mcumgr_params` command, so
            /// `SmpClient::negotiate_request_limit` finds nothing and leaves
            /// the request limit at this number. It is the real per-request
            /// budget, not a placeholder, which is why it comes from the
            /// board's reported message limit rather than a constant.
            fn mtu(&self) -> usize {
                self.inner.frame_budget
            }

            fn write(&mut self, packet: &[u8]) -> Result<(), TransportError> {
                Ok(self.inner.$write(packet)?)
            }

            fn read(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, TransportError> {
                Ok(self.inner.read(timeout)?)
            }
        }
    };
}

transport!(
    LeftTransport,
    Target::Left,
    write_whole,
    "The left half, over ignition's UART bridge: one message per frame."
);

transport!(
    RightTransport,
    Target::Right,
    write_per_line,
    "The right half, over the TRRS I2C mailbox: one message per line."
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ignition::{Ignition, IgnitionLink};
    use std::collections::VecDeque;

    /// A link that keeps whatever was written and answers from a queue.
    #[derive(Default)]
    struct Wire {
        written: Vec<Vec<u8>>,
        inbound: VecDeque<Vec<u8>>,
        status: Vec<u8>,
        /// The timeout of every `bulk_in`, which returns at once either way.
        waits: Vec<Duration>,
    }

    impl IgnitionLink for Wire {
        fn control_out(&mut self, _request: u8, _value: u16) -> Result<(), WiredError> {
            Ok(())
        }
        fn control_in(
            &mut self,
            _request: u8,
            _value: u16,
            _length: usize,
        ) -> Result<Vec<u8>, WiredError> {
            Ok(self.status.clone())
        }
        fn bulk_out(&mut self, message: &[u8]) -> Result<(), WiredError> {
            self.written.push(message.to_vec());
            Ok(())
        }
        fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>, WiredError> {
            self.waits.push(timeout);
            Ok(self.inbound.pop_front().unwrap_or_default())
        }
    }

    fn status_bytes(max_payload: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; crate::ignition::STATUS_LEN];
        bytes[0] = crate::ignition::STATUS_VERSION;
        bytes[1] = 1;
        bytes[10..12].copy_from_slice(&max_payload.to_le_bytes());
        bytes
    }

    /// Every `DATA` message a transport wrote, payloads only.
    fn payloads(messages: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let mut reassembler = pipe::Reassembler::default();
        let mut out = Vec::new();
        for message in messages {
            reassembler.push(message);
            while let Some(raw) = reassembler.take_message().unwrap() {
                if let pipe::Outbound::Data { payload, .. } = raw.to_device().unwrap() {
                    out.push(payload);
                }
            }
        }
        out
    }

    #[test]
    fn the_left_half_gets_one_message_for_a_whole_frame() {
        let frame: Vec<u8> = (0..300u32).map(|byte| byte as u8).collect();
        let mut transport =
            LeftTransport::with_payload_budget(Ignition::new(Wire::default()), 1024);
        transport.write(&frame).unwrap();

        let written = transport.into_ignition().into_link().written;
        // One DATA and one FLUSH.
        assert_eq!(written.len(), 2);
        assert_eq!(written[1], pipe::flush(Target::Left));
        assert_eq!(
            payloads(&written),
            vec![nlip::encode_concat(&frame).unwrap()]
        );
    }

    #[test]
    fn the_right_half_gets_one_message_for_every_line() {
        let frame: Vec<u8> = (0..600u32).map(|byte| byte as u8).collect();
        let lines = nlip::encode(&frame).unwrap();
        assert!(lines.len() > 2, "a frame worth splitting");

        let mut transport =
            RightTransport::with_payload_budget(Ignition::new(Wire::default()), 1024);
        transport.write(&frame).unwrap();

        let written = transport.into_ignition().into_link().written;
        assert_eq!(payloads(&written), lines);
    }

    #[test]
    fn a_frame_too_long_for_one_message_is_refused_before_it_is_sent() {
        let frame = vec![0x5a; pipe::MAX_PAYLOAD];
        let mut transport =
            LeftTransport::with_payload_budget(Ignition::new(Wire::default()), 1024);
        let err = transport.write(&frame).unwrap_err();
        assert!(err.to_string().contains("message limit"), "{err}");
    }

    #[test]
    fn the_write_budget_is_the_frame_that_fits_the_boards_message_limit() {
        for budget in [64usize, 256, 512, 1024] {
            let transport =
                LeftTransport::with_payload_budget(Ignition::new(Wire::default()), budget);
            let most = transport.mtu();
            assert!(nlip::encoded_len(most) <= budget, "{most} in {budget}");
            assert!(nlip::encoded_len(most + 1) > budget);
        }
    }

    #[test]
    fn the_budget_comes_from_the_status_the_board_answers_with() {
        let ignition = Ignition::new(Wire {
            status: status_bytes(512),
            ..Wire::default()
        });
        let transport = LeftTransport::new(ignition).unwrap();
        assert_eq!(transport.mtu(), nlip::max_frame_in(512));
        // And nothing about it is a constant this crate chose.
        assert_ne!(nlip::max_frame_in(512), nlip::max_frame_in(1024));
    }

    #[test]
    fn a_reply_split_across_usb_packets_still_comes_back_as_one_frame() {
        let frame: Vec<u8> = (0..500u32).map(|byte| (byte % 251) as u8).collect();
        let message = pipe::data(Target::Left, &nlip::encode_concat(&frame).unwrap()).unwrap();

        let mut transport = LeftTransport::with_payload_budget(
            Ignition::new(Wire {
                inbound: message.chunks(64).map(<[u8]>::to_vec).collect(),
                ..Wire::default()
            }),
            1024,
        );
        assert_eq!(
            transport.read(Duration::from_millis(50)).unwrap(),
            Some(frame)
        );
    }

    /// The hardware failure, end to end through the transport.
    ///
    /// After a fresh BEGIN and SELECT, ignition's rings still hold the tail of
    /// the exchange before and push it out before the host has sent anything.
    /// Read as the start of a line, that tail swallows the real reply's first
    /// line and the transfer times out on a link that is working perfectly.
    #[test]
    fn a_reply_behind_the_previous_exchanges_tail_still_comes_back() {
        let previous: Vec<u8> = (0..300u32).map(|byte| byte as u8).collect();
        let previous = nlip::encode_concat(&previous).unwrap();
        // Cut mid-line, the way a ring buffer holds whatever it happens to.
        let stale = &previous[120..391];
        assert!(!stale.ends_with(b"\n"));
        let frame = b"the reply that matters".to_vec();

        let mut inbound = VecDeque::new();
        inbound.push_back(pipe::data(Target::Left, stale).unwrap());
        inbound.push_back(pipe::data(Target::Left, &nlip::encode_concat(&frame).unwrap()).unwrap());

        let mut transport = LeftTransport::with_payload_budget(
            Ignition::new(Wire {
                inbound,
                ..Wire::default()
            }),
            1024,
        );
        assert_eq!(
            transport.read(Duration::from_millis(50)).unwrap(),
            Some(frame)
        );
        assert!(transport.discarded() > 0, "the tail was not counted");
    }

    #[test]
    fn a_read_with_nothing_to_read_is_a_timeout_and_not_an_error() {
        let mut transport =
            LeftTransport::with_payload_budget(Ignition::new(Wire::default()), 1024);
        assert_eq!(transport.read(Duration::from_millis(5)).unwrap(), None);
    }

    #[test]
    fn a_bus_event_is_recorded_and_the_frame_after_it_still_arrives() {
        let frame = b"the frame".to_vec();
        let event = Event {
            code: pipe::EventCode::I2cRecovered,
            detail: 2,
        };
        let mut inbound = VecDeque::new();
        inbound.push_back(pipe::encode(pipe::TYPE_EVENT, Target::Right, &event.encode()).unwrap());
        inbound
            .push_back(pipe::data(Target::Right, &nlip::encode_concat(&frame).unwrap()).unwrap());

        let mut transport = RightTransport::with_payload_budget(
            Ignition::new(Wire {
                inbound,
                ..Wire::default()
            }),
            1024,
        );
        assert_eq!(
            transport.read(Duration::from_millis(50)).unwrap(),
            Some(frame)
        );
        assert_eq!(transport.events(), [event]);
    }

    #[test]
    fn the_mailbox_going_away_closes_the_link_rather_than_timing_out() {
        let event = Event {
            code: pipe::EventCode::MailboxGone,
            detail: 0x45,
        };
        let mut inbound = VecDeque::new();
        inbound.push_back(pipe::encode(pipe::TYPE_EVENT, Target::Right, &event.encode()).unwrap());

        let mut transport = RightTransport::with_payload_budget(
            Ignition::new(Wire {
                inbound,
                ..Wire::default()
            }),
            1024,
        );
        // Closed rather than an Io sentence, so a caller can tell a link that
        // went away from every other way a read fails. What went away is still
        // in the event history and in the debug log.
        let err = transport.read(Duration::from_secs(30)).unwrap_err();
        assert!(matches!(err, TransportError::Closed), "{err}");
        assert_eq!(transport.events(), [event]);
    }

    /// The newlines a read sent, one `DATA` and one `FLUSH` each.
    fn nudges(written: &[Vec<u8>]) -> usize {
        let newlines = payloads(written)
            .iter()
            .filter(|payload| payload.as_slice() == b"\n")
            .count();
        assert_eq!(payloads(written).len(), newlines, "only newlines were sent");
        newlines
    }

    #[test]
    fn a_silent_left_half_gets_a_bounded_number_of_wake_up_newlines() {
        let mut transport =
            LeftTransport::with_payload_budget(Ignition::new(Wire::default()), 1024);
        assert_eq!(transport.read(Duration::from_secs(30)).unwrap(), None);

        let wire = transport.into_ignition().into_link();
        assert_eq!(nudges(&wire.written), NUDGE_MAX as usize);
        assert_eq!(wire.written.len(), 2 * NUDGE_MAX as usize);
        assert!(wire
            .written
            .iter()
            .skip(1)
            .step_by(2)
            .all(|message| *message == pipe::flush(Target::Left)));
        // Waits sliced at the nudge times, then the rest of the timeout.
        assert_eq!(wire.waits.len(), NUDGE_MAX as usize + 1);
        assert!(wire.waits[0] <= NUDGE_FIRST);
        assert!(wire.waits[1..NUDGE_MAX as usize]
            .iter()
            .all(|wait| *wait <= NUDGE_EVERY && *wait > NUDGE_EVERY / 2));
        assert!(wire.waits[NUDGE_MAX as usize] > Duration::from_secs(20));
    }

    #[test]
    fn a_left_read_shorter_than_the_first_nudge_sends_nothing() {
        let mut transport =
            LeftTransport::with_payload_budget(Ignition::new(Wire::default()), 1024);
        assert_eq!(transport.read(Duration::from_millis(5)).unwrap(), None);
        assert!(transport.into_ignition().into_link().written.is_empty());
    }

    #[test]
    fn a_silent_right_half_gets_no_wake_up_newlines() {
        let mut transport =
            RightTransport::with_payload_budget(Ignition::new(Wire::default()), 1024);
        assert_eq!(transport.read(Duration::from_secs(30)).unwrap(), None);

        let wire = transport.into_ignition().into_link();
        assert!(wire.written.is_empty());
        assert_eq!(wire.waits.len(), 1);
    }

    #[test]
    fn a_left_reply_that_is_already_there_gets_no_wake_up_newline() {
        let frame = b"the reply".to_vec();
        let mut inbound = VecDeque::new();
        inbound.push_back(pipe::data(Target::Left, &nlip::encode_concat(&frame).unwrap()).unwrap());

        let mut transport = LeftTransport::with_payload_budget(
            Ignition::new(Wire {
                inbound,
                ..Wire::default()
            }),
            1024,
        );
        assert_eq!(
            transport.read(Duration::from_secs(30)).unwrap(),
            Some(frame)
        );
        assert!(transport.into_ignition().into_link().written.is_empty());
    }

    #[test]
    fn a_left_read_stops_nudging_once_bytes_arrive() {
        let frame = b"the reply".to_vec();
        let message = pipe::data(Target::Left, &nlip::encode_concat(&frame).unwrap()).unwrap();
        let front = &message[..message.len() / 2];
        // Silent once, then the front of a reply, then silent until the deadline.
        let inbound = VecDeque::from([Vec::new(), front.to_vec()]);

        let mut transport = LeftTransport::with_payload_budget(
            Ignition::new(Wire {
                inbound,
                ..Wire::default()
            }),
            1024,
        );
        assert_eq!(transport.read(Duration::from_secs(30)).unwrap(), None);
        let wire = transport.into_ignition().into_link();
        assert_eq!(nudges(&wire.written), 1);
        // The wait after the bytes is the rest of the timeout, not a slice.
        assert!(wire.waits[2] > Duration::from_secs(20));
    }

    /// A reply line with one symbol that is not base64, as seen on the right.
    fn garbled(target: Target) -> Vec<u8> {
        let mut line = nlip::encode_concat(&(0..40u8).collect::<Vec<_>>()).unwrap();
        line[nlip::START.len() + 5] = b'@';
        pipe::data(target, &line).unwrap()
    }

    fn right_with(inbound: Vec<Vec<u8>>) -> RightTransport<Wire> {
        RightTransport::with_payload_budget(
            Ignition::new(Wire {
                inbound: inbound.into(),
                ..Wire::default()
            }),
            1024,
        )
    }

    #[test]
    fn a_read_ends_early_once_a_reply_will_not_decode() {
        let mut transport = right_with(vec![garbled(Target::Right)]);
        assert_eq!(transport.read(Duration::from_secs(30)).unwrap(), None);
        let wire = transport.into_ignition().into_link();
        assert!(*wire.waits.last().unwrap() <= QUIET_AFTER_UNDECODABLE);
    }

    #[test]
    fn a_stale_tail_alone_still_waits_out_the_timeout() {
        let previous =
            nlip::encode_concat(&(0..300u32).map(|b| b as u8).collect::<Vec<_>>()).unwrap();
        let mut transport = right_with(vec![
            pipe::data(Target::Right, &previous[120..391]).unwrap(),
            pipe::data(Target::Right, b"\x04\x14AAAA\n").unwrap(),
        ]);
        assert_eq!(transport.read(Duration::from_secs(30)).unwrap(), None);
        assert!(transport.discarded() > 0);
        let wire = transport.into_ignition().into_link();
        assert!(*wire.waits.last().unwrap() > Duration::from_secs(20));
    }

    #[test]
    fn a_good_frame_behind_an_undecodable_one_still_arrives() {
        let frame = b"the reply".to_vec();
        let mut transport = right_with(vec![
            garbled(Target::Right),
            pipe::data(Target::Right, &nlip::encode_concat(&frame).unwrap()).unwrap(),
        ]);
        assert_eq!(
            transport.read(Duration::from_secs(30)).unwrap(),
            Some(frame)
        );
    }

    #[test]
    fn an_undecodable_frame_does_not_cut_short_the_next_read() {
        let frame = b"the reply".to_vec();
        let mut transport = right_with(vec![
            garbled(Target::Right),
            pipe::data(Target::Right, &nlip::encode_concat(&frame).unwrap()).unwrap(),
        ]);
        assert_eq!(
            transport.read(Duration::from_secs(30)).unwrap(),
            Some(frame)
        );
        assert_eq!(transport.read(Duration::from_secs(30)).unwrap(), None);
        let wire = transport.into_ignition().into_link();
        assert!(*wire.waits.last().unwrap() > Duration::from_secs(20));
    }

    #[test]
    fn bytes_after_an_undecodable_frame_keep_the_read_open() {
        let frame = b"the reply".to_vec();
        let message = pipe::data(Target::Right, &nlip::encode_concat(&frame).unwrap()).unwrap();
        let (front, back) = message.split_at(message.len() / 2);
        let mut transport = right_with(vec![garbled(Target::Right), front.to_vec(), back.to_vec()]);
        assert_eq!(
            transport.read(Duration::from_secs(30)).unwrap(),
            Some(frame)
        );
    }
}
