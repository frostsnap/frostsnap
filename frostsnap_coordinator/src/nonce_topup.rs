//! Keeps connected devices' nonces topped up, so signing rarely has to wait for them.

use crate::{
    firmware::FirmwareFeatures,
    nonce_replenish::{NonceReplenishProtocol, Standing},
    signing::SigningDispatcher,
    UiStack,
};
use frostsnap_core::{
    coordinator::{CoordinatorSend, FrostCoordinator},
    device::NONCE_BATCH_SIZE,
    message::{signing::CoordinatorSigning, CoordinatorToDeviceMessage},
    nonce_stream::{CoordNonceStreamState, NonceStreamId, NonceStreamSegment},
    DeviceId,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// The nonce streams the app keeps on each device.
pub const N_NONCE_STREAMS: usize = 4;

/// How long the app must have been idle before devices are topped up unasked. Screens hand over
/// from one protocol to the next, such as "Preparing signature…" to signing, without a top-up
/// starting in between.
pub const IDLE_GRACE: Duration = Duration::from_secs(2);

/// How long a device has to answer a request before the app says it isn't responding. A
/// request is one batch of 30 nonces. Each takes a fraction of a second, even on firmware that
/// made them all in one go, so a minute is far longer than any answer takes.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

/// Asks connected devices for nonces, one stream at a time.
///
/// Every nonce request to a device goes through here, because these rules keep them safe:
///
/// - **One request per device.** A device drops unfinished nonce work when it gets a newer
///   request, so the first would never be answered. A device that never answers isn't asked
///   again either: a second answer could land after a signing request. Preparing a signature
///   and signing both say it isn't responding once [`ANSWER_TIMEOUT`] has passed, so the user
///   can plug it back in.
/// - **None while signing.** An answer starts at the nonce the device was at when asked. If a
///   signing request used that stream in the meantime, the answer gives the used nonces back to
///   the app, and the device refuses the next request on the stream. So no request goes out
///   while a signing session is open, and the app holds back signing requests for a device that
///   is still answering one (see [`NonceTopups::is_busy`]).
/// - **Only answers it waits for.** The app passes the coordinator only an answer to the
///   request in flight (see [`NonceTopups::accept_answer`]). Each request to firmware that
///   echoes a request id carries a fresh one, so an answer to an earlier request can't pass for
///   the answer to a newer request.
///
/// Devices are topped up unasked only once the app is idle (see [`IDLE_GRACE`]). Devices a
/// signing session is waiting on ([`NonceReplenishProtocol`]) are topped up until they have
/// enough to sign. Before a device plugged in then signs, it's asked about the stream signing
/// will use, even a full one, unless it has answered for that stream since it was plugged in
/// (see [`NonceTopups::ready_to_sign`]). Once the app is idle, a device that's topped up unasked
/// is asked about that stream in the background too.
#[derive(Debug, Default)]
pub struct NonceTopups {
    connected: BTreeMap<DeviceId, Connection>,
    /// When a poll last saw a protocol running
    last_busy: Option<Instant>,
}

#[derive(Debug, Clone)]
struct Connection {
    /// The port it's plugged into
    port: String,
    /// Its firmware is current, so it's topped up without a signing session asking.
    unprompted: bool,
    /// Its firmware echoes a request id in its answer, so each request carries a fresh one.
    echoes_request_ids: bool,
    request: Request,
    /// Streams it answered for without adding nonces, with how many the app then had on each.
    /// Firmware that makes smaller batches answers so for a stream it can't fill. It's asked
    /// again only once signing has used some of them.
    declined: BTreeMap<NonceStreamId, u32>,
    /// Cleared when it answers without opening a stream it was asked to, so it isn't asked for
    /// another.
    opens_streams: bool,
    /// Streams it has answered for since it was plugged in. On any other the app can be behind
    /// it, when the app was restored from an older backup. Its answer starts at its first unused
    /// nonce, and the app drops the nonces in front of it.
    checked: BTreeSet<NonceStreamId>,
}

#[derive(Debug, Clone, Copy)]
enum Request {
    None,
    /// Asked to top up this stream, and hasn't answered.
    Waiting {
        stream: CoordNonceStreamState,
        /// Whether it was asked to open the stream
        opens: bool,
        since: Instant,
        /// The id its answer must echo. Firmware that can't echo one is sent none.
        request_id: Option<u64>,
    },
    /// Answered for this stream. The next poll checks the answer added nonces.
    Answered(CoordNonceStreamState),
}

impl Request {
    /// Whether the device has been asked and hasn't answered within [`ANSWER_TIMEOUT`]
    fn timed_out(&self, now: Instant) -> bool {
        matches!(self, Request::Waiting { since, .. }
            if now.saturating_duration_since(*since) >= ANSWER_TIMEOUT)
    }
}

impl NonceTopups {
    /// A named device connected.
    pub fn connected(
        &mut self,
        id: DeviceId,
        firmware_is_current: bool,
        features: FirmwareFeatures,
        port: String,
    ) {
        let connection = Connection {
            port,
            unprompted: firmware_is_current,
            echoes_request_ids: features.nonce_request_ids,
            request: Request::None,
            declined: BTreeMap::new(),
            opens_streams: true,
            checked: BTreeSet::new(),
        };
        self.connected.insert(id, connection);
    }

    /// The device drops unfinished nonce work when it disconnects, so the request it was
    /// working on is forgotten and the top-up resumes on the next connect.
    pub fn disconnected(&mut self, id: DeviceId) {
        self.connected.remove(&id);
    }

    /// Whether to pass a device's nonce answer, which came in on `port` and echoes `request_id`,
    /// to the coordinator. Only an answer to the request it's working on goes through: one that
    /// echoes the request's id, for that stream, and on the port the request went out on. Any
    /// other is old. An upstream device keeps a downstream one's queued messages across a reset,
    /// so one can land after a reconnect, an app restart, or a move to another port. It could
    /// rewind a stream that signing has used since. Firmware that can't echo an id is sent none,
    /// and then only the stream and the port tell an old answer apart.
    ///
    /// Poll in the same pass as an accepted answer, before anything can sign. A signing request
    /// would take nonces from the stream before the poll checks the answer added some.
    pub fn accept_answer(
        &mut self,
        id: DeviceId,
        port: &str,
        request_id: Option<u64>,
        segments: &[NonceStreamSegment],
    ) -> bool {
        let Some(connection) = self.connected.get_mut(&id) else {
            return false;
        };
        let Request::Waiting {
            stream,
            opens,
            request_id: asked,
            ..
        } = connection.request
        else {
            return false;
        };
        let its_answer = request_id == asked;
        let for_the_stream = segments.iter().all(|s| s.stream_id == stream.stream_id);
        // A device opens a stream it's asked to open with a batch, so an empty answer can't be
        // its reply.
        let opened = !(opens && segments.is_empty());
        // A segment with no nonces, or one that runs past the last index, can't be merged, and no
        // device sends one. Turning it away here keeps a stream from counting as asked about when
        // the coordinator refuses the answer.
        let whole = segments
            .iter()
            .all(|s| !s.nonces.is_empty() && s.index_after_last().is_some());
        if !its_answer || port != connection.port || !for_the_stream || !opened || !whole {
            return false;
        }
        connection.request = Request::Answered(stream);
        connection.checked.insert(stream.stream_id);
        true
    }

    /// Whether the device is working on a request. Don't ask it to sign until it answers.
    pub fn is_busy(&self, id: DeviceId) -> bool {
        self.connected
            .get(&id)
            .is_some_and(|connection| matches!(connection.request, Request::Waiting { .. }))
    }

    /// Whether the device can sign something that takes `nonces` without topping up first. A
    /// device that's plugged in must also have answered for the stream signing would use since
    /// it was plugged in. One that isn't plugged in can't be asked.
    pub fn ready_to_sign(&self, coordinator: &FrostCoordinator, id: DeviceId, nonces: u32) -> bool {
        let Some(stream) = signing_stream(coordinator, id, nonces) else {
            return false;
        };
        self.connected.get(&id).is_none_or(|connection| {
            !matches!(connection.request, Request::Waiting { .. })
                && connection.checked.contains(&stream)
        })
    }

    /// The requests to send now.
    pub fn poll(
        &mut self,
        coordinator: &FrostCoordinator,
        ui_stack: &mut UiStack,
        now: Instant,
        rng: &mut impl rand_core::RngCore,
    ) -> Vec<CoordinatorSend> {
        let idle = self.idle(ui_stack, now);
        let answered = self.check_answers(coordinator, rng);
        if let Some(signing) = ui_stack.get_mut::<SigningDispatcher>() {
            let stuck = signing.set_not_responding(self.not_responding(now));
            // Requests it held back for devices that were busy can go out now.
            if answered || stuck {
                signing.emit_state();
            }
            return vec![];
        }
        let mut preparing = ui_stack.get_mut::<NonceReplenishProtocol>();
        let wallet_devices = wallet_devices(coordinator);
        let mut sends = vec![];
        for (&id, connection) in &mut self.connected {
            let unprompted = idle && connection.unprompted && wallet_devices.contains(&id);
            let preparing = preparing.as_deref_mut();
            sends.extend(connection.ask(coordinator, id, preparing, unprompted, now, rng));
        }
        if let Some(preparing) = preparing {
            self.check_unplugged(coordinator, preparing);
        }
        sends
    }

    /// A device preparing waits on that isn't plugged in is ready if it already has enough.
    fn check_unplugged(
        &self,
        coordinator: &FrostCoordinator,
        preparing: &mut NonceReplenishProtocol,
    ) {
        for id in preparing.waiting() {
            if !self.connected.contains_key(&id) {
                let best = best_stream(coordinator, id);
                // It may top up once it's plugged in, so being short says nothing yet.
                let standing = Standing {
                    best,
                    can_top_up: true,
                    held: false,
                };
                preparing.update(id, standing);
            }
        }
    }

    /// Notes each answer that added no nonces. Returns whether any device answered.
    fn check_answers(
        &mut self,
        coordinator: &FrostCoordinator,
        rng: &mut impl rand_core::RngCore,
    ) -> bool {
        let mut answered = false;
        for (&id, connection) in &mut self.connected {
            if let Request::Answered(asked) = connection.request {
                let streams = existing_streams(coordinator, id, rng);
                match streams.iter().find(|s| s.stream_id == asked.stream_id) {
                    // Streams only go away by never being opened.
                    None => connection.opens_streams = false,
                    Some(stream) if stream.remaining <= asked.remaining => {
                        connection
                            .declined
                            .insert(asked.stream_id, stream.remaining);
                    }
                    Some(_) => {}
                }
                connection.request = Request::None;
                answered = true;
            }
        }
        answered
    }

    /// Devices that haven't answered their request within [`ANSWER_TIMEOUT`]
    fn not_responding(&self, now: Instant) -> BTreeSet<DeviceId> {
        self.connected
            .iter()
            .filter(|(_, connection)| connection.request.timed_out(now))
            .map(|(&id, _)| id)
            .collect()
    }

    fn idle(&mut self, ui_stack: &UiStack, now: Instant) -> bool {
        if !ui_stack.is_empty() {
            self.last_busy = Some(now);
            return false;
        }
        self.last_busy
            .is_none_or(|busy| now.saturating_duration_since(busy) >= IDLE_GRACE)
    }
}

impl Connection {
    /// The request to send the device now, if any: when `preparing` waits on it, or when it may
    /// be topped up `unprompted`.
    fn ask(
        &mut self,
        coordinator: &FrostCoordinator,
        id: DeviceId,
        preparing: Option<&mut NonceReplenishProtocol>,
        unprompted: bool,
        now: Instant,
        rng: &mut impl rand_core::RngCore,
    ) -> Option<CoordinatorSend> {
        if let Request::Waiting { .. } = self.request {
            if let Some(preparing) = preparing.filter(|_| self.request.timed_out(now)) {
                preparing.not_responding(id);
            }
            return None;
        }
        // Preparing asks about the stream its signature would use. Once the app is idle, the
        // device is asked about the stream a one-input signature would use, so signing seldom
        // has to wait for the answer.
        let needed = match preparing.as_deref() {
            Some(preparing) if preparing.waits_on(id) => Some(preparing.nonces_needed()),
            _ => unprompted.then_some(1),
        };
        if let Some(stream) =
            needed.and_then(|needed| self.unchecked_signing_stream(coordinator, id, needed, rng))
        {
            return Some(self.send_request(id, stream, false, now, rng));
        }
        let next = self.next_stream(coordinator, id, rng);
        let standing = Standing {
            best: best_stream(coordinator, id),
            can_top_up: next.is_some(),
            held: self.all_held(coordinator, id, rng),
        };
        let urgent = preparing.is_some_and(|preparing| preparing.update(id, standing));
        let (stream, opens) = next.filter(|_| urgent || unprompted)?;
        Some(self.send_request(id, stream, opens, now, rng))
    }

    /// Asks the device about `stream`, and waits for its answer. A request to firmware that
    /// echoes an id carries a random one, so it's fresh across app restarts without the app
    /// keeping a counter.
    fn send_request(
        &mut self,
        id: DeviceId,
        stream: CoordNonceStreamState,
        opens: bool,
        now: Instant,
        rng: &mut impl rand_core::RngCore,
    ) -> CoordinatorSend {
        let request_id = self.echoes_request_ids.then(|| rng.next_u64());
        self.request = Request::Waiting {
            stream,
            opens,
            since: now,
            request_id,
        };
        let open = CoordinatorSigning::open_nonce_streams(request_id, vec![stream]);
        CoordinatorSend::ToDevice {
            message: CoordinatorToDeviceMessage::Signing(open),
            destinations: BTreeSet::from([id]),
        }
    }

    /// The stream a signing session that takes `nonces` would use, when the device hasn't
    /// answered for it since it was plugged in. Asking about the stream costs little: a device
    /// level with the app on a full stream answers with no nonces.
    fn unchecked_signing_stream(
        &self,
        coordinator: &FrostCoordinator,
        id: DeviceId,
        nonces: u32,
        rng: &mut impl rand_core::RngCore,
    ) -> Option<CoordNonceStreamState> {
        let stream_id = signing_stream(coordinator, id, nonces)
            .filter(|stream_id| !self.checked.contains(stream_id))?;
        existing_streams(coordinator, id, rng)
            .into_iter()
            .find(|stream| stream.stream_id == stream_id)
    }

    /// Whether unfinished signing sessions hold every stream it has, and it can't open another.
    fn all_held(
        &self,
        coordinator: &FrostCoordinator,
        id: DeviceId,
        rng: &mut impl rand_core::RngCore,
    ) -> bool {
        let held = coordinator.all_used_nonce_streams();
        let streams = existing_streams(coordinator, id, rng);
        let full = streams.len() >= N_NONCE_STREAMS || !self.opens_streams;
        full && !streams.is_empty() && streams.iter().all(|s| held.contains(&s.stream_id))
    }

    /// The stream to ask for next, if any, and whether it's a new one. A short stream that
    /// signing can use comes first, then a new one, then a short one an open signing session
    /// holds. A stream the device may still be signing with waits for its session to end.
    fn next_stream(
        &self,
        coordinator: &FrostCoordinator,
        id: DeviceId,
        rng: &mut impl rand_core::RngCore,
    ) -> Option<(CoordNonceStreamState, bool)> {
        let held = coordinator.all_used_nonce_streams();
        let in_use = streams_being_signed_with(coordinator, id);
        let streams = existing_streams(coordinator, id, rng);
        let short = |of_a_session: bool| {
            streams.iter().copied().find(|stream| {
                let declined = self.declined.get(&stream.stream_id);
                stream.remaining < NONCE_BATCH_SIZE
                    && declined.is_none_or(|&had| stream.remaining < had)
                    && held.contains(&stream.stream_id) == of_a_session
                    && !in_use.contains(&stream.stream_id)
            })
        };
        let new = (self.opens_streams && streams.len() < N_NONCE_STREAMS).then(|| {
            let stream_id = NonceStreamId::random(rng);
            CoordNonceStreamState {
                stream_id,
                index: 0,
                remaining: 0,
            }
        });
        let existing = |stream| (stream, false);
        short(false)
            .map(existing)
            .or(new.map(|stream| (stream, true)))
            .or_else(|| short(true).map(existing))
    }
}

/// The most nonces a new signing session could use on one of the device's streams once preparing
/// the signature has topped it up. That is a full stream, because preparing tops up a stream no
/// open session holds or opens a new one. A device whose every stream is held, with no room for
/// another, keeps what it has until that signing ends. Firmware before v0.1.0 makes streams of
/// 10, which preparing reports, but the app can't tell that from here.
pub fn nonces_after_top_up(
    coordinator: &FrostCoordinator,
    id: DeviceId,
    rng: &mut impl rand_core::RngCore,
) -> u32 {
    let best = best_stream(coordinator, id);
    let held = coordinator.all_used_nonce_streams();
    let streams = existing_streams(coordinator, id, rng);
    let room = streams.len() < N_NONCE_STREAMS;
    if room || streams.iter().any(|s| !held.contains(&s.stream_id)) {
        best.max(NONCE_BATCH_SIZE)
    } else {
        best
    }
}

/// The most nonces on one of the device's streams that a new signing session may use.
pub fn best_stream(coordinator: &FrostCoordinator, id: DeviceId) -> u32 {
    coordinator
        .nonces_available(id)
        .values()
        .copied()
        .max()
        .unwrap_or(0)
}

/// The stream a new signing session that takes `nonces` would use on the device: the first one by
/// id with enough that no open session holds, as `start_sign` picks it.
fn signing_stream(
    coordinator: &FrostCoordinator,
    id: DeviceId,
    nonces: u32,
) -> Option<NonceStreamId> {
    coordinator
        .nonces_available(id)
        .into_iter()
        .find(|&(_, available)| available >= nonces)
        .map(|(stream_id, _)| stream_id)
}

/// The device's streams that an open signing session has asked it to sign with, and it hasn't
/// answered. It may still sign with one at any time.
fn streams_being_signed_with(
    coordinator: &FrostCoordinator,
    id: DeviceId,
) -> BTreeSet<NonceStreamId> {
    coordinator
        .active_signing_sessions_by_ssid()
        .values()
        .filter(|session| {
            session.sent_req_to_device.contains(&id) && !session.received_from().any(|d| d == id)
        })
        .filter_map(|session| Some(session.init.nonces.get(&id)?.stream_id))
        .collect()
}

/// The device's streams as the app sees them.
fn existing_streams(
    coordinator: &FrostCoordinator,
    id: DeviceId,
    rng: &mut impl rand_core::RngCore,
) -> Vec<CoordNonceStreamState> {
    // Asking for no more streams than it has lists just those.
    coordinator
        .maybe_request_nonce_replenishment(&BTreeSet::from([id]), 0, rng)
        .replenish_requests
        .remove(&id)
        .unwrap_or_default()
}

/// Devices holding a share of a wallet the app knows. Only they can sign for it.
fn wallet_devices(coordinator: &FrostCoordinator) -> BTreeSet<DeviceId> {
    coordinator
        .iter_access_structures()
        .flat_map(|access_structure| {
            access_structure
                .iter_shares()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        })
        .collect()
}
