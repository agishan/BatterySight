//! HID++ engine: event-first discovery and battery reading for Logitech
//! receivers and directly attached devices.
//!
//! One engine serves one HID group. On the group's arrival grant it enables
//! the receiver's connection notifications and asks the receiver to report
//! every paired slot with a 0x41 link notification (falling back to pinging
//! every slot when it will not), or pings a direct device. Each linked device
//! is discovered once (protocol, battery feature, name, kind, unit id, first
//! battery reading). Afterwards the engine lives on pushed reports: battery
//! broadcasts and register notifications become `Update`s, receiver link
//! notifications become `Asleep` or `Connected`. A device is only asked again
//! under a grant the hub hands out for it.
//!
//! Every device index has at most one request in flight; a request
//! unanswered within its timeout (1 s for the receiver itself, 4 s for a
//! device) counts as no answer.
//!
//! A direct group whose discovery is cut short (silence, an unreachable error, a spent
//! grant) asks for a rediscovery grant 2 s, 10 s and 60 s after its first, second and
//! third failure, then waits for the next arrival, resume or refresh. One the device
//! completes without anything to register (no battery feature) is not walked again.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::RangeInclusive;

use crate::catalog::Quirks;
use crate::engine::{Action, Engine, HidppDestination, WriteRule};
use crate::hid::{Collection, CollectionId, CollectionRole, HidGroup, ReportKind, ReportOrigin};
use crate::model::{DeviceKey, DeviceKind, DeviceUpdate, Presence, Source, Via};
use crate::scheduler::{Capabilities, Grant, GrantId, REDISCOVERIES, Trigger};
use crate::time::Ms;

use super::battery::{self, Reading};
use super::curves::{self, ChargeTrack, VoltageCurve};
use super::discovery::{
    self, Decoder, ERR_CONNECT_FAIL, ERR_RESOURCE_ERROR, ERR_UNKNOWN_DEVICE, Found,
    IdentityFeatures, Next, PING_MARK, REG_BATTERY_CHARGE, REG_BATTERY_STATUS, Request, Step,
};
use super::frame::{self, LONG, Reply, ReplyAddress, SHORT, SW_ID};

pub(crate) const COMMAND_ROLE: CollectionRole = discovery::COMMAND;

/// Timeout of a request to the receiver itself.
/// Source: Solaar `base.py` `_RECEIVER_REQUEST_TIMEOUT` (0.9 s).
const RECEIVER_TIMEOUT_MS: u32 = 1_000;
/// Timeout of a request to a device (receiver slot or direct): an idle device
/// may take over a second to wake (owner trace 2026-11-23: 443 to 1 288 ms).
/// Source: Solaar `base.py` `_DEVICE_REQUEST_TIMEOUT` / `_PING_TIMEOUT` (4 s).
pub const DEVICE_TIMEOUT_MS: u32 = 4_000;
/// Least time between two activity reads of a device whose catalog entry has
/// `no_in_use_push`, its floor in the scheduler (the default and user intervals never go
/// below it): a headset's level moves about a point in 8 minutes of use (owner observation:
/// ~5 points in 43 min), so 5 minutes keeps it current with few requests.
pub const ACTIVITY_GAP_MS: Ms = 300_000;
/// How long a direct group whose discovery registered nothing waits before it is discovered
/// again, after its first, second and third failure; after the fourth it waits for the next
/// arrival, resume or refresh. A freshly plugged PRO X Wireless dongle answered our ping but
/// not the 0x0005 lookup that followed, while another HID++ client set it up, and broadcast
/// its battery 1 to 13 s later (owner capture 2026-11-24).
const REDISCOVERY_DELAYS_MS: [Ms; REDISCOVERIES as usize] = [2_000, 10_000, 60_000];

/// How many given-up discovery lookups a receiver slot remembers for a late reply.
const ABANDONED_LOOKUPS: usize = 4;

const LOGITECH: u16 = 0x046D;

// HID++ collections. Source: Linux kernel hid-logitech-dj.c / hid-logitech-hidpp.c
// (vendor page 0xFF00: usage 1 short 7-byte reports, usage 2 long 20-byte
// reports); HeadsetControl `logitech_g633_g933_935.hpp` (G headsets: 0xFF43/0x0202).
const SHORT_USAGE: (u16, u16) = (0xFF00, 0x0001);
const LONG_USAGES: [(u16, u16); 2] = [(0xFF00, 0x0002), (0xFF43, 0x0202)];
const HEADSET_PAGE: u16 = 0xFF43;
const SHORT_LEN: u16 = 7;
const LONG_LEN: u16 = 20;

/// Device index of a direct device, and of the receiver itself.
const DIRECT: u8 = 0xFF;
/// Device indices behind a receiver. Source: Solaar `receiver.py` (max 6 devices).
const RECEIVER_SLOTS: RangeInclusive<u8> = 1..=6;

/// Receiver sub id reporting a device's link state; `flags & 0x40` means link lost.
// Source: Solaar `notifications.py` (0x41 DJ pairing), `hidpp10_constants.py`.
const LINK_NOTIFICATION: u8 = 0x41;
const LINK_LOST: u8 = 0x40;
/// Receiver sub id for connect/disconnect events; address 0x02 means the device was unpaired.
// Source: Solaar `notifications.py` (CONNECT_DISCONNECT 0x40, address 0x02 un-paired).
const CONNECT_DISCONNECT: u8 = 0x40;
const UNPAIRED: u8 = 0x02;

/// One device index's exchange under a grant.
#[derive(Debug)]
struct Conversation {
    grant: GrantId,
    step: Step,
    found: Found,
    /// The device is registered: the conversation ends in a [`Step::Read`], not a `Register`.
    known: bool,
    /// A timed-out read was already asked again.
    retried: bool,
}

impl Conversation {
    fn new(grant: GrantId, step: Step) -> Self {
        Self {
            grant,
            step,
            found: Found::default(),
            known: false,
            retried: false,
        }
    }
}

#[derive(Debug)]
struct InFlight {
    conversation: Conversation,
    request: Request,
    /// The software id the request went out with: only a reply carrying it is its answer.
    sw_id: u8,
    /// A feature request, and the first to carry `sw_id` to its index: should it not go
    /// out, the id was never sent there.
    first_sw_id_use: bool,
    /// The hub refused it or the transport could not start it: it answers no reply, and
    /// timing out it gives up nothing.
    unsent: bool,
    deadline: Ms,
}

/// A discovered device.
#[derive(Debug)]
struct Device {
    key: DeviceKey,
    decoder: Decoder,
    /// Battery feature index (HID++ 2.0 only).
    battery_fi: u8,
    identity: IdentityFeatures,
    /// The device's charge so far, for a charging curve.
    charge: ChargeTrack,
}

/// What is left of a grant we were handed.
#[derive(Debug)]
struct Budget {
    remaining: u16,
    expires_ms: Ms,
}

/// What a battery payload says.
enum Outcome {
    Reading(Reading),
    /// The device answered that it is off (0x1F20 with unknown flags).
    Offline,
    /// Nothing usable (e.g. a truncated payload).
    Nothing,
}

pub struct HidppEngine {
    group_key: DeviceKey,
    pid: u16,
    product: String,
    /// Report id and collection every request is written with.
    report_id: u8,
    out: CollectionId,
    receiver: bool,
    fallback_kind: DeviceKind,
    curve: VoltageCurve,
    query_wakes: bool,
    /// The catalog entry's `no_in_use_push`: the device is read on activity instead.
    no_in_use_push: bool,
    devices: BTreeMap<u8, Device>,
    in_flight: BTreeMap<u8, InFlight>,
    /// Software id of the next feature request per index ([`SW_ID`] when absent); an
    /// index's moves on whenever a request to it is given up ([`frame::next_sw_id`]), so
    /// its late reply is not taken for a later request's. Replies are matched per index,
    /// so timeouts on other slots never cycle an index back to an id it gave up. Kept
    /// across `forget`: a late reply to a forgotten slot still has nothing to answer.
    sw_ids: BTreeMap<u8, u8>,
    /// The software ids sent to each index so far, bit `n` for id `n`: a reply carrying
    /// one of them may be a late answer of ours.
    sent_ids: BTreeMap<u8, u16>,
    /// Ids of ours seen on another program's replies from each index (bit `n` for id
    /// `n`): a request to that index carrying one could take that program's reply for
    /// its answer, so the index's ids skip them. Per index, as replies are matched.
    foreign_ids: BTreeMap<u8, u16>,
    /// The software id of the last feature request given up on each index: its late reply
    /// may still come, so the index's next id is never it.
    abandoned_ids: BTreeMap<u8, u8>,
    /// The software ids of the pings given up on each index (bit `n` for id `n`): only a
    /// ping reply carrying one is a slot's late reply. A set, as the reply to an earlier
    /// ping may come after a later one was given up too; at most the four ids of ours.
    abandoned_pings: BTreeMap<u8, u16>,
    /// The discovery lookups given up on each receiver slot after its ping was answered,
    /// with their software ids, the latest [`ABANDONED_LOOKUPS`]: a reply matching one
    /// exactly (feature index, function and id) is the slot's late reply too.
    abandoned_lookups: BTreeMap<u8, Vec<(Request, u8)>>,
    /// Indices whose link came up while unknown: discovered on the next group grant.
    pending: BTreeSet<u8>,
    /// Slots whose one late-reply rediscovery is used up; re-armed by a 0x41 for
    /// the slot, by `forget` or by a successful discovery.
    late_used: BTreeSet<u8>,
    /// Wireless product id per receiver slot, from the slot's last 0x41.
    wpids: BTreeMap<u8, u16>,
    budgets: HashMap<GrantId, Budget>,
    /// A direct group's discovery is running under an arrival or rediscovery grant.
    discovering: bool,
    /// The running direct discovery was cut short by silence, an unreachable error or a
    /// spent grant, rather than completed by the device.
    unanswered: bool,
    /// A direct discovery completed without a device to register (no battery feature):
    /// the group is not walked again.
    settled: bool,
    /// Direct discoveries cut short since the last arrival grant.
    failures: usize,
    /// When to ask for the next rediscovery: one-shot, set by a failed discovery.
    retry_at: Option<Ms>,
}

fn update(key: DeviceKey, presence: Presence, source: Source) -> DeviceUpdate {
    DeviceUpdate {
        key,
        name: None,
        kind: None,
        via: None,
        level: None,
        millivolts: None,
        charge: None,
        presence: Some(presence),
        source,
    }
}

fn reading_update(key: DeviceKey, r: &Reading, source: Source) -> DeviceUpdate {
    DeviceUpdate {
        level: r.level,
        millivolts: r.millivolts,
        charge: Some(r.charge),
        ..update(key, Presence::Online, source)
    }
}

impl HidppEngine {
    fn report_shape(c: &Collection) -> Option<(u8, u16)> {
        if c.vid != LOGITECH {
            return None;
        }
        let usage = (c.usage_page, c.usage);
        if usage == SHORT_USAGE {
            Some((SHORT, SHORT_LEN))
        } else if LONG_USAGES.contains(&usage) {
            Some((LONG, LONG_LEN))
        } else {
            None
        }
    }

    /// Report ID for a Logitech HID++ collection with its documented command width.
    pub(crate) fn command_report(c: &Collection) -> Option<u8> {
        let (report_id, width) = Self::report_shape(c)?;
        (c.output_len == width).then_some(report_id)
    }

    pub(crate) fn receives(c: &Collection) -> bool {
        Self::report_shape(c).is_some_and(|(_, width)| c.input_len == width)
    }

    pub(crate) fn from_selection(
        group: &HidGroup,
        (report_id, out): (u8, &Collection),
        receive: &[CollectionId],
        quirks: Option<&Quirks>,
    ) -> Self {
        let curve = quirks
            .and_then(|q| q.voltage_curve.as_deref())
            .and_then(curves::curve_by_name)
            .unwrap_or(VoltageCurve::HeadsetControlG633);
        let fallback_kind = if group
            .collections
            .iter()
            .any(|c| c.usage_page == HEADSET_PAGE && receive.contains(&c.id))
        {
            DeviceKind::Headset
        } else {
            DeviceKind::Other
        };
        Self {
            group_key: DeviceKey(format!("logi-group:{:04X}:{}", out.pid, group.id.0)),
            pid: out.pid,
            product: out.product.clone(),
            report_id,
            out: out.id,
            receiver: out.product.contains("Receiver"),
            fallback_kind,
            curve,
            query_wakes: quirks.is_some_and(|q| q.query_wakes),
            no_in_use_push: quirks.is_some_and(|q| q.no_in_use_push),
            devices: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            sw_ids: BTreeMap::new(),
            sent_ids: BTreeMap::new(),
            foreign_ids: BTreeMap::new(),
            abandoned_ids: BTreeMap::new(),
            abandoned_pings: BTreeMap::new(),
            abandoned_lookups: BTreeMap::new(),
            pending: BTreeSet::new(),
            late_used: BTreeSet::new(),
            wpids: BTreeMap::new(),
            budgets: HashMap::new(),
            discovering: false,
            unanswered: false,
            settled: false,
            failures: 0,
            retry_at: None,
        }
    }

    fn device_key(&self, index: u8, unit: u32) -> DeviceKey {
        // 0xFFFFFFFF is a placeholder (the PRO X Wireless dongle reports it), not an identity.
        if unit != 0 && unit != u32::MAX {
            DeviceKey(format!("logi:unit:{unit:08X}"))
        } else {
            DeviceKey(format!("logi:{:04X}:{index}", self.pid))
        }
    }

    /// Whether `key` is one [`HidppEngine::device_key`] builds without a unit id
    /// (`logi:<PID>:<index>`): identical devices present at once share it.
    pub fn is_fallback_key(key: &DeviceKey) -> bool {
        key.0
            .strip_prefix("logi:")
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(pid, index)| {
                pid.len() == 4
                    && pid.bytes().all(|b| b.is_ascii_hexdigit())
                    && !index.is_empty()
                    && index.bytes().all(|b| b.is_ascii_digit())
            })
    }

    /// How long a request to `index` may stay unanswered.
    fn timeout(&self, index: u8) -> u32 {
        if self.receiver && index == DIRECT {
            RECEIVER_TIMEOUT_MS
        } else {
            DEVICE_TIMEOUT_MS
        }
    }

    /// Takes one send from `grant`'s budget.
    fn spend(&mut self, grant: GrantId, now: Ms) -> bool {
        match self.budgets.get_mut(&grant) {
            Some(b) if b.remaining > 0 && now <= b.expires_ms => {
                b.remaining -= 1;
                true
            }
            _ => false,
        }
    }

    fn request(&self, index: u8, c: &Conversation) -> Option<Request> {
        if c.step == Step::Read {
            let d = self.devices.get(&index)?;
            return Some(d.decoder.read(d.battery_fi));
        }
        discovery::request(c.step, &c.found)
    }

    fn conversation_for(&self, index: u8, grant: GrantId) -> Option<&Conversation> {
        let c = &self.in_flight.get(&index)?.conversation;
        (c.grant == grant).then_some(c)
    }

    /// Sends the request for `c`'s step to `index`. Without budget left the
    /// conversation ends quietly: the device did nothing wrong.
    fn issue(&mut self, index: u8, c: Conversation, now: Ms, actions: &mut Vec<Action>) {
        let Some(request) = self.request(index, &c) else {
            return;
        };
        if !self.spend(c.grant, now) {
            if self.discovering && index == DIRECT {
                self.unanswered = true;
            }
            return;
        }
        if let Some(replaced) = self.in_flight.remove(&index) {
            // Replaced unanswered: its reply may still come.
            self.give_up_request(index, &replaced);
        }
        let mut sw_id = self.sw_id(index);
        // Another program was seen using it since it was picked: move on if we can.
        if self.foreign(index, sw_id)
            && let Some(free) = self.next_free(index, sw_id)
        {
            sw_id = free;
            self.sw_ids.insert(index, free);
        }
        // Register requests carry no software id.
        let first_sw_id_use =
            matches!(request, Request::Feature { .. }) && !self.sent(index, sw_id);
        if first_sw_id_use {
            *self.sent_ids.entry(index).or_default() |= 1 << sw_id;
        }
        actions.push(Action::Send {
            grant: c.grant,
            collection: self.out,
            kind: ReportKind::Output,
            bytes: request.bytes(self.report_id, index, sw_id),
            deadline: None,
        });
        let deadline = now.saturating_add(Ms::from(self.timeout(index)));
        self.in_flight.insert(
            index,
            InFlight {
                conversation: c,
                request,
                sw_id,
                first_sw_id_use,
                unsent: false,
                deadline,
            },
        );
    }

    /// Software id of the next feature request to `index`.
    fn sw_id(&self, index: u8) -> u8 {
        self.sw_ids.get(&index).copied().unwrap_or(SW_ID)
    }

    /// A request to `index` is dropped unanswered: later requests to it go out with the
    /// next software id another program has not been seen using, so its reply, should it
    /// still come, answers none of them. With every other id taken, simply the next one.
    /// A register request's reply cannot pass for a feature reply: no new id for it.
    /// A request that never went out has no late reply: its id stays, and so does the
    /// record of the last one given up.
    fn give_up_request(&mut self, index: u8, dropped: &InFlight) {
        if dropped.unsent || !matches!(dropped.request, Request::Feature { .. }) {
            return;
        }
        self.abandoned_ids.insert(index, dropped.sw_id);
        match dropped.conversation.step {
            Step::Ping => *self.abandoned_pings.entry(index).or_default() |= 1 << dropped.sw_id,
            // A lookup comes only after the slot answered its ping.
            Step::Read => {}
            _ if self.receiver && RECEIVER_SLOTS.contains(&index) => {
                let lookups = self.abandoned_lookups.entry(index).or_default();
                if lookups.len() == ABANDONED_LOOKUPS {
                    lookups.remove(0);
                }
                lookups.push((dropped.request, dropped.sw_id));
            }
            _ => {}
        }
        let current = self.sw_id(index);
        let next = self.next_free(index, current).unwrap_or_else(|| {
            // Every other id is taken: the next one that was not just given up.
            let next = frame::next_sw_id(current);
            if self.abandoned(index, next) {
                frame::next_sw_id(next)
            } else {
                next
            }
        });
        self.sw_ids.insert(index, next);
    }

    /// The first id after `current` that no other program was seen using on `index` and
    /// that is not the one `index` last gave up; `None` when there is none.
    fn next_free(&self, index: u8, current: u8) -> Option<u8> {
        let mut next = frame::next_sw_id(current);
        while next != current {
            if !self.foreign(index, next) && !self.abandoned(index, next) {
                return Some(next);
            }
            next = frame::next_sw_id(next);
        }
        None
    }

    /// Whether `sw_id` is the one `index` last gave up.
    fn abandoned(&self, index: u8, sw_id: u8) -> bool {
        self.abandoned_ids.get(&index) == Some(&sw_id)
    }

    /// Whether another program was seen using `sw_id` on `index`.
    fn foreign(&self, index: u8, sw_id: u8) -> bool {
        self.foreign_ids
            .get(&index)
            .is_some_and(|ids| ids & 1 << sw_id != 0)
    }

    /// Whether `sw_id` went out with a request to `index`.
    fn sent(&self, index: u8, sw_id: u8) -> bool {
        self.sent_ids
            .get(&index)
            .is_some_and(|ids| ids & 1 << sw_id != 0)
    }

    /// Notes the software id of `frame`, which answers none of our requests: one of ours
    /// that never went to its index is another program's. HID++ 1.0 notifications share
    /// the shape of a feature report but carry data where the id would be (a 0x0D battery
    /// notification's byte 3 is the percent), so they are left out.
    fn note_foreign(&mut self, frame: &[u8]) {
        let Some((index, sw_id)) = frame::feature_sw_id(frame) else {
            return;
        };
        if self.receiver
            && frame[0] == SHORT
            && matches!(frame[2], LINK_NOTIFICATION | CONNECT_DISCONNECT)
        {
            return;
        }
        // A direct device may answer as index 0x00 instead of 0xFF.
        let index = if !self.receiver && index == 0 {
            DIRECT
        } else {
            index
        };
        if self
            .devices
            .get(&index)
            .is_some_and(|d| matches!(d.decoder, Decoder::Reg0D | Decoder::Reg07))
        {
            return;
        }
        if frame::is_ours(sw_id) && !self.sent(index, sw_id) {
            *self.foreign_ids.entry(index).or_default() |= 1 << sw_id;
        }
    }

    /// Pings each idle index in `indices`.
    fn discover(
        &mut self,
        indices: impl IntoIterator<Item = u8>,
        grant: GrantId,
        now: Ms,
        actions: &mut Vec<Action>,
    ) {
        for index in indices {
            if !self.in_flight.contains_key(&index) {
                self.issue(index, Conversation::new(grant, Step::Ping), now, actions);
            }
        }
    }

    /// The group's own discovery under an arrival or rediscovery grant: the receiver
    /// conversation, or a direct device's ping unless an earlier walk found nothing to show.
    fn start_discovery(&mut self, grant: GrantId, now: Ms, actions: &mut Vec<Action>) {
        if self.in_flight.contains_key(&DIRECT) {
            return;
        }
        if self.receiver {
            let c = Conversation::new(grant, Step::GetNotifications);
            self.issue(DIRECT, c, now, actions);
        } else if !self.settled {
            self.unanswered = false;
            self.discover([DIRECT], grant, now, actions);
            self.discovering = self.in_flight.contains_key(&DIRECT);
        }
    }

    /// Ends a direct group's discovery once nothing is in flight. A walk the device
    /// completed without a device to register settles the group: it is not walked again.
    /// One cut short by silence, an unreachable error or a spent grant is retried after the
    /// next of [`REDISCOVERY_DELAYS_MS`] (reported as [`Action::Rediscover`] by `on_tick`),
    /// or given up once those are used, or at once when a query wakes the device.
    fn settle_discovery(&mut self, now: Ms, actions: &mut Vec<Action>) {
        if !self.discovering || self.in_flight.contains_key(&DIRECT) {
            return;
        }
        self.discovering = false;
        if !self.devices.is_empty() {
            return;
        }
        if !self.unanswered {
            self.settled = true;
            return;
        }
        let retry_at = if self.query_wakes {
            None
        } else {
            REDISCOVERY_DELAYS_MS
                .get(self.failures)
                .map(|delay| now.saturating_add(*delay))
        };
        self.failures += 1;
        self.retry_at = retry_at;
        actions.push(Action::DiscoveryFailed { retry_at });
    }

    fn interpret(
        curve: VoltageCurve,
        decoder: Decoder,
        p: &[u8],
        charge: &mut ChargeTrack,
    ) -> Outcome {
        let r = match decoder {
            Decoder::Unified => battery::decode_1004(p),
            Decoder::LevelStatus => battery::decode_1000(p),
            Decoder::Voltage => battery::decode_1001(p),
            Decoder::Adc => battery::decode_1f20(p, curve, charge),
            Decoder::Reg0D => battery::decode_reg_0d(p),
            Decoder::Reg07 => battery::decode_reg_07(p),
        };
        Self::outcome(decoder, p, r)
    }

    /// What `r`, decoded by `decoder` from `p`, says.
    fn outcome(decoder: Decoder, p: &[u8], r: Reading) -> Outcome {
        if r.online {
            Outcome::Reading(r)
        } else if decoder == Decoder::Adc && p.len() >= 3 {
            // Only a full 0x1F20 payload with unknown flags means the headset is
            // off; a truncated one is no reading at all.
            Outcome::Offline
        } else {
            Outcome::Nothing
        }
    }

    /// Moves `c` on after `reply` to its request on `index`.
    fn advance(
        &mut self,
        index: u8,
        mut c: Conversation,
        reply: Reply<'_>,
        now: Ms,
        actions: &mut Vec<Action>,
    ) {
        if c.step == Step::Read {
            self.read_reply(index, reply, actions);
            return;
        }
        if self.discovering
            && index == DIRECT
            && matches!(
                reply,
                Reply::Err10(ERR_CONNECT_FAIL | ERR_UNKNOWN_DEVICE | ERR_RESOURCE_ERROR)
            )
        {
            self.unanswered = true;
        }
        match discovery::advance(c.step, &mut c.found, reply) {
            // A known device re-enabled its notifications: read with what we know.
            Next::Ask(Step::Battery) if c.known => {
                c.step = Step::Read;
                self.issue(index, c, now, actions);
            }
            Next::Ask(step) => {
                c.step = step;
                self.issue(index, c, now, actions);
            }
            Next::Discovered(p) => self.discovered(index, c.found, Some(p), actions),
            // Receiver notifications set up (or refused): ask it to report its slots.
            Next::Done if matches!(c.step, Step::GetNotifications | Step::SetNotifications(_)) => {
                c.step = Step::NotifyDevices;
                self.issue(index, c, now, actions);
            }
            // The receiver now sends a 0x41 per paired slot.
            Next::Done if c.step == Step::NotifyDevices && matches!(reply, Reply::Ok(_)) => {}
            // It refused: find the devices by pinging every slot.
            Next::Done if c.step == Step::NotifyDevices => {
                self.discover(RECEIVER_SLOTS, c.grant, now, actions);
            }
            // A known device answered with an error: same meaning as on a read.
            Next::Done if c.known => self.read_reply(index, reply, actions),
            // A direct device found its battery feature but the battery did not answer
            // (owner trace 2026-11-23: headset off, dongle on → Err20 0x05). No link-up
            // notification will bring it back, so register it asleep now.
            Next::Done
                if c.step == Step::Battery
                    && self.is_direct(index)
                    && matches!(
                        reply,
                        Reply::Err20(_)
                            | Reply::Err10(
                                ERR_CONNECT_FAIL | ERR_UNKNOWN_DEVICE | ERR_RESOURCE_ERROR
                            )
                    ) =>
            {
                self.discovered(index, c.found, None, actions);
            }
            Next::Done => {}
        }
    }

    /// The device behind a direct (non-receiver) group.
    fn is_direct(&self, index: u8) -> bool {
        !self.receiver && index == DIRECT
    }

    /// Registers the device on `index` from its first battery payload `p`;
    /// `None` (the first read failed) registers it asleep without a level.
    fn discovered(&mut self, index: u8, found: Found, p: Option<&[u8]>, actions: &mut Vec<Action>) {
        let Some((decoder, battery_fi)) = found.battery else {
            return;
        };
        let key = self.device_key(index, found.unit);
        let mut charge = ChargeTrack::default();
        let mut initial = match p.map(|p| Self::interpret(self.curve, decoder, p, &mut charge)) {
            Some(Outcome::Reading(r)) => reading_update(key.clone(), &r, Source::Query),
            Some(Outcome::Offline) | None => update(key.clone(), Presence::Asleep, Source::Query),
            Some(Outcome::Nothing) => return,
        };
        let name = String::from_utf8_lossy(&found.name);
        let name = name.trim_end_matches('\0').trim();
        initial.name = Some(if name.is_empty() {
            self.product.clone()
        } else {
            name.to_owned()
        });
        initial.kind = Some(found.kind.unwrap_or(self.fallback_kind));
        initial.via = Some(if self.receiver {
            Via::Receiver
        } else {
            Via::Usb
        });

        // The same device may have moved to another index (re-pairing).
        self.devices.retain(|_, d| d.key != key);
        self.late_used.remove(&index);
        self.devices.insert(
            index,
            Device {
                key: key.clone(),
                decoder,
                battery_fi,
                identity: found.identity,
                charge,
            },
        );
        actions.push(Action::Register {
            key,
            caps: Capabilities {
                pushes_battery: !self.no_in_use_push,
                query_wakes: self.query_wakes,
                audio: self.no_in_use_push,
                awake_signal: false,
                charging: self.no_in_use_push,
                min_query_gap_ms: if self.no_in_use_push {
                    ACTIVITY_GAP_MS
                } else {
                    0
                },
            },
            initial,
            wpid: self.wpids.get(&index).copied(),
        });
    }

    /// Handles the answer to a known device's battery read.
    fn read_reply(&mut self, index: u8, reply: Reply<'_>, actions: &mut Vec<Action>) {
        let curve = self.curve;
        let Some(d) = self.devices.get_mut(&index) else {
            return;
        };
        match reply {
            Reply::Ok(p) => match Self::interpret(curve, d.decoder, p, &mut d.charge) {
                Outcome::Reading(r) => {
                    actions.push(Action::Update(reading_update(
                        d.key.clone(),
                        &r,
                        Source::Query,
                    )));
                }
                Outcome::Offline => actions.push(Action::Asleep(d.key.clone())),
                Outcome::Nothing => {}
            },
            // Source: Solaar `base.py` (0x04 connect fail, 0x08 "no device with that number
            // currently accessible", 0x09 resource error); kernel hid-logitech-hidpp.c treats 0x08
            // and 0x09 alike as "device might not be connected". Hardware: an idle Superlight behind
            // a LIGHTSPEED receiver answers 0x08. Unpairing is the receiver's 0x40/0x02 notification.
            Reply::Err20(_)
            | Reply::Err10(ERR_CONNECT_FAIL | ERR_UNKNOWN_DEVICE | ERR_RESOURCE_ERROR) => {
                d.charge.reset();
                actions.push(Action::Asleep(d.key.clone()));
            }
            Reply::Err10(_) | Reply::NotMine => {}
        }
    }

    /// The device on `index` is gone (unpaired): drop it so the next link-up rediscovers the index.
    fn forget(&mut self, index: u8, actions: &mut Vec<Action>) {
        if let Some(dropped) = self.in_flight.remove(&index) {
            self.give_up_request(index, &dropped);
        }
        self.late_used.remove(&index);
        self.wpids.remove(&index);
        if let Some(d) = self.devices.remove(&index) {
            actions.push(Action::Unregister(d.key));
        }
    }

    /// A report that answers no request: a broadcast or notification. Never sends.
    fn on_event(&mut self, frame: &[u8], actions: &mut Vec<Action>) {
        let &[report, index, sub, address, ..] = frame else {
            return;
        };
        if report != SHORT && report != LONG {
            return;
        }
        if self.receiver && report == SHORT && sub == LINK_NOTIFICATION {
            self.on_link(index, frame, actions);
            return;
        }
        if self.receiver
            && report == SHORT
            && sub == CONNECT_DISCONNECT
            && address == UNPAIRED
            && RECEIVER_SLOTS.contains(&index)
        {
            self.forget(index, actions);
            return;
        }
        if self.receiver && RECEIVER_SLOTS.contains(&index) && self.answers_given_up(index, frame) {
            self.late_reply(index, actions);
        }
        // A direct device may report as index 0x00 instead of 0xFF.
        let index = if !self.receiver && index == 0 {
            DIRECT
        } else {
            index
        };
        let curve = self.curve;
        let Some(d) = self.devices.get_mut(&index) else {
            return;
        };
        let outcome = match d.decoder {
            // Source: kernel hid-logitech-hidpp.c / Solaar `notifications.py`:
            // short register notifications carry the register payload from byte 3.
            Decoder::Reg0D | Decoder::Reg07 if report == SHORT => {
                let p = &frame[3..];
                match sub {
                    REG_BATTERY_STATUS => {
                        Self::outcome(Decoder::Reg07, p, battery::decode_reg_07(p))
                    }
                    REG_BATTERY_CHARGE => {
                        Self::outcome(Decoder::Reg0D, p, battery::decode_reg_0d(p))
                    }
                    _ => return,
                }
            }
            Decoder::Reg0D | Decoder::Reg07 => return,
            // HID++ 2.0 broadcasts: battery feature index, function 0, software id 0.
            _ if sub == d.battery_fi && address == 0x00 => {
                Self::interpret(curve, d.decoder, &frame[4..], &mut d.charge)
            }
            _ => return,
        };
        match outcome {
            Outcome::Reading(r) => {
                actions.push(Action::Update(reading_update(
                    d.key.clone(),
                    &r,
                    Source::Push,
                )));
            }
            Outcome::Offline => actions.push(Action::Asleep(d.key.clone())),
            Outcome::Nothing => {}
        }
    }

    /// Receiver 0x41 link notification for `index`.
    // Source: Solaar `notifications.py` (DJ pairing / 0x41 link status handling).
    fn on_link(&mut self, index: u8, frame: &[u8], actions: &mut Vec<Action>) {
        let Some(&flags) = frame.get(4) else {
            return;
        };
        let lost = flags & LINK_LOST != 0;
        // Bytes 5..7: the slot's wireless product id, little-endian; zero means not reported.
        // Source: Linux hid-logitech-dj.c (HIDPP_PARAM_EQUAD_LSB/MSB of the 0x41 notification);
        // owner capture 2026-11-23: `93 40` from a mouse whose 0x0003 model id is 4093.
        if let Some(&[lo, hi]) = frame.get(5..7)
            && RECEIVER_SLOTS.contains(&index)
            && u16::from_le_bytes([lo, hi]) != 0
        {
            self.wpids.insert(index, u16::from_le_bytes([lo, hi]));
        }
        // The receiver vouches for the slot again: a late reply may rediscover it once more.
        self.late_used.remove(&index);
        if let Some(d) = self.devices.get(&index) {
            actions.push(if lost {
                Action::Asleep(d.key.clone())
            } else {
                Action::Connected(d.key.clone())
            });
        } else if !lost && RECEIVER_SLOTS.contains(&index) && !self.in_flight.contains_key(&index) {
            // New pairing, or a device that slept through our arrival pings.
            self.pending.insert(index);
            actions.push(Action::Connected(self.group_key.clone()));
        }
    }

    /// An answer to one of our requests from slot `index` that came after its
    /// timeout: the device is there and awake. If the slot is still unknown,
    /// discover it as on a link-up (an already linked device sends no 0x41) —
    /// once: a device that keeps answering too late is not pinged forever.
    /// Whether `frame` from receiver slot `index` answers a request the slot gave up: a ping
    /// reply (root feature, function 1, our mark echoed) with the id of one of its given-up
    /// pings, or a successful reply matching one of its given-up lookups exactly.
    fn answers_given_up(&self, index: u8, frame: &[u8]) -> bool {
        let &[_, _, sub, address, ..] = frame else {
            return false;
        };
        let ping = sub == 0x00
            && address >> 4 == 1
            && frame.get(6) == Some(&PING_MARK)
            && self
                .abandoned_pings
                .get(&index)
                .is_some_and(|ids| ids & 1 << (address & 0x0F) != 0);
        ping || self.abandoned_lookups.get(&index).is_some_and(|lookups| {
            lookups.iter().any(|&(request, sw_id)| {
                // An error answer says the device cannot be reached: no sign of life.
                matches!(
                    request.reply(frame, ReplyAddress::Exact(index), sw_id),
                    Reply::Ok(_)
                )
            })
        })
    }

    fn late_reply(&mut self, index: u8, actions: &mut Vec<Action>) {
        if self.devices.contains_key(&index)
            || self.pending.contains(&index)
            || self.in_flight.contains_key(&index)
            || !self.late_used.insert(index)
        {
            return;
        }
        self.pending.insert(index);
        actions.push(Action::Connected(self.group_key.clone()));
    }
}

impl Engine for HidppEngine {
    fn group_key(&self) -> DeviceKey {
        self.group_key.clone()
    }

    fn allowed_writes(&self) -> &'static [WriteRule] {
        discovery::WRITE_RULES
    }

    fn collection_role(&self, collection: CollectionId) -> Option<CollectionRole> {
        (collection == self.out).then_some(COMMAND_ROLE)
    }

    fn hidpp_destination(&self, index: u8) -> Option<HidppDestination<'_>> {
        if self.receiver && index == DIRECT {
            return Some(HidppDestination::Receiver);
        }
        if self.is_direct(index) || (self.receiver && RECEIVER_SLOTS.contains(&index)) {
            return Some(HidppDestination::Device(
                self.devices.get(&index).map(|device| &device.key),
            ));
        }
        None
    }

    fn feature_id_for_index(&self, index: u8, feature_index: u8) -> Option<u16> {
        if feature_index == 0 {
            return Some(0);
        }
        if let Some(f) = self.in_flight.get(&index)
            && !f.conversation.known
            && f.conversation.step != Step::Read
        {
            let found = &f.conversation.found;
            return found.identity.resolve(feature_index, found.battery);
        }
        let d = self.devices.get(&index)?;
        d.identity
            .resolve(feature_index, Some((d.decoder, d.battery_fi)))
    }

    fn hidpp_name_offset(&self, grant: GrantId, index: u8) -> Option<u8> {
        let c = self.conversation_for(index, grant)?;
        (c.step == Step::Name)
            .then(|| c.found.name_offset())
            .flatten()
    }

    fn hidpp_notification_read(&self, grant: GrantId, index: u8) -> Option<[u8; 3]> {
        match self.conversation_for(index, grant)?.step {
            Step::SetNotifications(read) | Step::SetReg00(read) => Some(read),
            _ => None,
        }
    }

    fn on_grant(&mut self, grant: &Grant, now: Ms) -> Vec<Action> {
        self.budgets.retain(|_, b| now <= b.expires_ms);
        self.budgets.insert(
            grant.id,
            Budget {
                remaining: grant.max_requests,
                expires_ms: grant.expires_ms,
            },
        );
        let mut actions = Vec::new();
        if grant.subject == self.group_key {
            match grant.trigger {
                Trigger::Arrival | Trigger::Rediscovery => {
                    // An arrival grant (also a resume's or refresh's for a group that
                    // registered nothing) starts the retries over.
                    if grant.trigger == Trigger::Arrival {
                        self.failures = 0;
                        self.retry_at = None;
                    }
                    self.start_discovery(grant.id, now, &mut actions);
                }
                _ => {
                    let pending = std::mem::take(&mut self.pending);
                    self.discover(pending, grant.id, now, &mut actions);
                }
            }
        } else if let Some((&index, d)) = self.devices.iter().find(|(_, d)| d.key == grant.subject)
            && !self.in_flight.contains_key(&index)
        {
            // HID++ 1.0 devices lose their battery notification flag across a
            // power cycle; set it again on every link-up before reading.
            // Source: Solaar `device.py` (re-enables notifications when a device becomes active).
            let hidpp10 = matches!(d.decoder, Decoder::Reg0D | Decoder::Reg07);
            let c = if grant.trigger == Trigger::Connected && hidpp10 {
                Conversation {
                    known: true,
                    ..Conversation::new(grant.id, Step::GetReg00)
                }
            } else {
                Conversation::new(grant.id, Step::Read)
            };
            self.issue(index, c, now, &mut actions);
        }
        actions
    }

    fn on_report(
        &mut self,
        _collection: CollectionId,
        origin: ReportOrigin,
        bytes: &[u8],
        now: Ms,
    ) -> Vec<Action> {
        if origin != ReportOrigin::Input {
            return Vec::new();
        }
        let mut actions = Vec::new();
        // Replies may come on either collection of the group.
        let answer = self.in_flight.iter().find_map(|(&index, f)| {
            // A request that never went out answers nothing.
            if f.unsent {
                return None;
            }
            let from = if self.is_direct(index) {
                ReplyAddress::Direct
            } else {
                ReplyAddress::Exact(index)
            };
            match f.request.reply(bytes, from, f.sw_id) {
                Reply::NotMine => None,
                reply => Some((index, reply)),
            }
        });
        match answer {
            Some((index, reply)) => {
                if let Some(f) = self.in_flight.remove(&index) {
                    self.advance(index, f.conversation, reply, now, &mut actions);
                }
            }
            None => {
                self.note_foreign(bytes);
                self.on_event(bytes, &mut actions);
            }
        }
        self.settle_discovery(now, &mut actions);
        actions
    }

    fn on_write_not_sent(&mut self, _collection: CollectionId, bytes: &[u8]) {
        let Some(&index) = bytes.get(1) else {
            return;
        };
        let Some(f) = self.in_flight.get_mut(&index) else {
            return;
        };
        if f.request.bytes(self.report_id, index, f.sw_id) != bytes {
            return;
        }
        f.unsent = true;
        // The id never went out with it: a reply carrying it is not a late one of ours.
        if f.first_sw_id_use {
            f.first_sw_id_use = false;
            if let Some(ids) = self.sent_ids.get_mut(&index) {
                *ids &= !(1 << f.sw_id);
            }
        }
    }

    fn on_tick(&mut self, now: Ms) -> Vec<Action> {
        let mut actions = Vec::new();
        let due: Vec<u8> = self
            .in_flight
            .iter()
            .filter(|(_, f)| f.deadline <= now)
            .map(|(&index, _)| index)
            .collect();
        for index in due {
            let Some(f) = self.in_flight.remove(&index) else {
                continue;
            };
            self.give_up_request(index, &f);
            if self.discovering && index == DIRECT {
                self.unanswered = true;
            }
            match f.conversation.step {
                // The receiver did not answer: still ask it to report its slots.
                Step::GetNotifications | Step::SetNotifications(_) => {
                    let c = Conversation {
                        step: Step::NotifyDevices,
                        ..f.conversation
                    };
                    self.issue(index, c, now, &mut actions);
                }
                // No slot report either: find the devices by pinging every slot.
                Step::NotifyDevices => {
                    self.discover(RECEIVER_SLOTS, f.conversation.grant, now, &mut actions);
                }
                Step::Read => {
                    let Some(d) = self.devices.get_mut(&index) else {
                        continue;
                    };
                    if !(self.receiver && RECEIVER_SLOTS.contains(&index)) {
                        // A direct device that stays silent is gone.
                        d.charge.reset();
                        actions.push(Action::Asleep(d.key.clone()));
                    } else if !f.conversation.retried {
                        // A receiver reports a sleeping device with an error, so
                        // silence is a lost reply: ask once more within the grant.
                        // Only a grant that outlives the timeout allows it: a Connected
                        // grant (10 s) does, a Resume/RefreshNow grant (3 s) has expired,
                        // so `issue` sends nothing and presence stays as it is.
                        let again = Conversation {
                            retried: true,
                            ..f.conversation
                        };
                        self.issue(index, again, now, &mut actions);
                    }
                    // A second silence leaves presence as it is.
                }
                // A direct device's first battery read stayed silent: register it asleep.
                Step::Battery if self.is_direct(index) => {
                    self.discovered(index, f.conversation.found, None, &mut actions);
                }
                // Discovery: absent or asleep. A receiver slot's next link notification
                // brings it back; a direct group is retried by `settle_discovery`.
                _ => {}
            }
        }
        self.settle_discovery(now, &mut actions);
        if self.retry_at.is_some_and(|at| now >= at) {
            self.retry_at = None;
            actions.push(Action::Rediscover);
        }
        actions
    }

    fn next_deadline(&self) -> Option<Ms> {
        self.in_flight
            .values()
            .map(|f| f.deadline)
            .chain(self.retry_at)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::engines;
    use crate::hid::{Collection, GroupId};
    use crate::model::{
        Charge, CoarseLevel, DeviceKind, DeviceUpdate, Level, Presence, Source, Via,
    };
    use crate::scheduler::{Capabilities, GrantId, Trigger};

    const SHORT_C: CollectionId = CollectionId(1);
    const LONG_C: CollectionId = CollectionId(2);

    const CATALOG: &str = r#"
[[family]]
engine = "hidpp"
vid = 0x046D
status = "source-verified"
source = "test"

[[device]]
name = "PRO X Wireless Gaming Headset"
vid = 0x046D
pids = [0x0ABA]
kind = "headset"
engine = "hidpp"
status = "source-verified"
source = "test"
quirks = { voltage_curve = "pro-x-wireless-ghub" }
"#;

    const FIXTURES: [&str; 11] = [
        include_str!("../../../tests/fixtures/hidpp/receiver_mouse_discovery.txt"),
        include_str!("../../../tests/fixtures/hidpp/headset_long_only_discovery.txt"),
        include_str!("../../../tests/fixtures/hidpp/receiver_hidpp10_discovery.txt"),
        include_str!("../../../tests/fixtures/hidpp/0aba-headset-off-at-start.txt"),
        include_str!("../../../tests/fixtures/hidpp/c547-slow-ping.txt"),
        include_str!("../../../tests/fixtures/hidpp/c547-late-ping-reply.txt"),
        include_str!("../../../tests/fixtures/hidpp/c547-superlight-arrival.txt"),
        include_str!("../../../tests/fixtures/hidpp/0aba-headset-arrival.txt"),
        include_str!("../../../tests/fixtures/hidpp/c547-superlight-resume.txt"),
        include_str!("../../../tests/fixtures/hidpp/0aba-headset-resume.txt"),
        include_str!("../../../tests/fixtures/hidpp/0aba-headset-stalled-discovery.txt"),
    ];

    fn catalog() -> Catalog {
        Catalog::parse(CATALOG).unwrap()
    }

    impl HidppEngine {
        fn new(group: &HidGroup, catalog: &Catalog) -> Self {
            engines::select(group, catalog)
                .and_then(|selection| selection.hidpp(group, catalog))
                .unwrap()
        }
    }

    fn coll(
        id: CollectionId,
        page: u16,
        usage: u16,
        len: u16,
        pid: u16,
        product: &str,
    ) -> Collection {
        Collection {
            id,
            vid: 0x046D,
            pid,
            usage_page: page,
            usage,
            interface: None,
            input_len: len,
            input_report_05: None,
            output_len: len,
            feature_len: 0,
            product: product.into(),
        }
    }

    fn receiver_group() -> HidGroup {
        HidGroup {
            id: GroupId(7),
            collections: vec![
                coll(SHORT_C, 0xFF00, 0x0001, 7, 0xC547, "USB Receiver"),
                coll(LONG_C, 0xFF00, 0x0002, 20, 0xC547, "USB Receiver"),
            ],
        }
    }

    fn headset_group() -> HidGroup {
        HidGroup {
            id: GroupId(8),
            collections: vec![coll(
                LONG_C,
                0xFF43,
                0x0202,
                20,
                0x0ABA,
                "PRO X Wireless Gaming Headset",
            )],
        }
    }

    /// Short frame, zero-padded to 7 bytes.
    fn s(head: &[u8]) -> Vec<u8> {
        let mut f = head.to_vec();
        f.resize(7, 0);
        f
    }

    /// Long frame, zero-padded to 20 bytes.
    fn l(head: &[u8]) -> Vec<u8> {
        let mut f = head.to_vec();
        f.resize(20, 0);
        f
    }

    /// HID++ 2.0 feature request or reply `frame` carrying software id `sw_id`.
    fn sw(mut frame: Vec<u8>, sw_id: u8) -> Vec<u8> {
        let at = if frame[2] == 0xFF { 4 } else { 3 };
        frame[at] = frame[at] & 0xF0 | sw_id;
        frame
    }

    /// `script` with every frame carrying software id `sw_id`.
    fn script_sw(script: Vec<(Vec<u8>, Vec<u8>)>, sw_id: u8) -> Vec<(Vec<u8>, Vec<u8>)> {
        script
            .into_iter()
            .map(|(reply, want)| (sw(reply, sw_id), sw(want, sw_id)))
            .collect()
    }

    fn grant(id: u32, subject: &DeviceKey, trigger: Trigger) -> Grant {
        Grant {
            id: GrantId(id),
            subject: subject.clone(),
            trigger,
            expires_ms: 10_000,
            max_requests: 96,
        }
    }

    /// [`grant`] handed out at `now`, valid for the discovery policy's 10 s.
    fn grant_at(id: u32, subject: &DeviceKey, trigger: Trigger, now: Ms) -> Grant {
        Grant {
            expires_ms: now + 10_000,
            ..grant(id, subject, trigger)
        }
    }

    fn input(e: &mut HidppEngine, collection: CollectionId, bytes: &[u8], now: Ms) -> Vec<Action> {
        e.on_report(collection, ReportOrigin::Input, bytes, now)
    }

    fn sent(actions: &[Action]) -> Vec<Vec<u8>> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Send { bytes, .. } => Some(bytes.clone()),
                _ => None,
            })
            .collect()
    }

    fn mouse_key() -> DeviceKey {
        DeviceKey("logi:unit:1A2B3C4D".into())
    }

    fn headset_key() -> DeviceKey {
        DeviceKey("logi:0ABA:255".into())
    }

    fn pushing() -> Capabilities {
        Capabilities {
            pushes_battery: true,
            query_wakes: false,
            audio: false,
            awake_signal: false,
            charging: false,
            min_query_gap_ms: 0,
        }
    }

    fn update(key: DeviceKey, source: Source) -> DeviceUpdate {
        DeviceUpdate {
            key,
            name: None,
            kind: None,
            via: None,
            level: None,
            millivolts: None,
            charge: None,
            presence: None,
            source,
        }
    }

    /// Feeds each reply and checks it triggers exactly the paired request.
    fn run(e: &mut HidppEngine, script: &[(Vec<u8>, Vec<u8>)], now: Ms) {
        for (i, (reply, want)) in script.iter().enumerate() {
            let actions = input(e, LONG_C, reply, now);
            assert_eq!(sent(&actions), vec![want.clone()], "step {i}: {actions:?}");
        }
    }

    /// The receiver's "report every paired slot" write (register 0x02 = 0x02).
    fn notify_devices() -> Vec<u8> {
        s(&[0x10, 0xFF, 0x80, 0x02, 0x02, 0x00, 0x00])
    }

    /// Receiver after arrival with wireless notifications already on and the
    /// register 0x02 write refused, so the slot ping sweep runs: pings 1..=6
    /// outstanding, sent at t = 1.
    fn receiver_pinging() -> HidppEngine {
        let mut e = HidppEngine::new(&receiver_group(), &catalog());
        let gk = e.group_key();
        let a = e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);
        assert_eq!(sent(&a), vec![s(&[0x10, 0xFF, 0x81, 0x00])]);
        let a = input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
            1,
        );
        assert_eq!(sent(&a), vec![notify_devices()]);
        let a = input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 0xFF, 0x8F, 0x80, 0x02, 0x02]),
            1,
        );
        let pings: Vec<Vec<u8>> = (1..=6)
            .map(|i| s(&[0x10, i, 0x00, 0x1B, 0x00, 0x00, 0x5A]))
            .collect();
        assert_eq!(sent(&a), pings);
        e
    }

    /// Receiver after arrival whose register 0x02 write was acknowledged: waiting for 0x41s.
    fn receiver_notified() -> HidppEngine {
        let mut e = HidppEngine::new(&receiver_group(), &catalog());
        let gk = e.group_key();
        e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);
        let a = input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
            1,
        );
        assert_eq!(sent(&a), vec![notify_devices()]);
        let a = input(&mut e, SHORT_C, &s(&[0x10, 0xFF, 0x80, 0x02]), 2);
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(e.next_deadline(), None);
        e
    }

    /// Replies of the mouse on index 1 from its ping up to unit id, each with the request it triggers.
    fn mouse_script() -> Vec<(Vec<u8>, Vec<u8>)> {
        vec![
            (
                l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]),
                s(&[0x10, 1, 0x00, 0x0B, 0x00, 0x05]),
            ),
            (
                l(&[0x11, 1, 0x00, 0x0B, 3]),
                s(&[0x10, 1, 0x00, 0x0B, 0x00, 0x03]),
            ),
            (
                l(&[0x11, 1, 0x00, 0x0B, 2]),
                s(&[0x10, 1, 0x00, 0x0B, 0x10, 0x04]),
            ),
            (l(&[0x11, 1, 0x00, 0x0B, 6]), s(&[0x10, 1, 3, 0x0B])),
            (l(&[0x11, 1, 3, 0x0B, 5]), s(&[0x10, 1, 3, 0x1B, 0])),
            (
                l(&[0x11, 1, 3, 0x1B, b'P', b'R', b'O', b' ', b'X']),
                s(&[0x10, 1, 3, 0x2B]),
            ),
            (l(&[0x11, 1, 3, 0x2B, 3]), s(&[0x10, 1, 2, 0x0B])),
            (
                l(&[0x11, 1, 2, 0x0B, 0x00, 0x1A, 0x2B, 0x3C, 0x4D]),
                s(&[0x10, 1, 6, 0x1B]),
            ),
        ]
    }

    /// Receiver with the mouse registered on index 1 and no conversation left.
    fn mouse_engine() -> HidppEngine {
        let mut e = receiver_pinging();
        for i in 2..=6 {
            let a = input(&mut e, SHORT_C, &s(&[0x10, i, 0x8F, 0x00, 0x1B, 0x08]), 2);
            assert!(a.is_empty(), "{a:?}");
        }
        run(&mut e, &mouse_script(), 3);
        let a = input(&mut e, LONG_C, &l(&[0x11, 1, 6, 0x1B, 34, 4, 0, 0]), 4);
        assert!(matches!(a.as_slice(), [Action::Register { .. }]), "{a:?}");
        assert_eq!(e.next_deadline(), None);
        e
    }

    /// Replies of the headset from its ping up to the 0x1F20 lookup, each with the request it triggers.
    fn headset_script() -> Vec<(Vec<u8>, Vec<u8>)> {
        let get = |hi, lo| l(&[0x11, 0xFF, 0x00, 0x0B, hi, lo]);
        let found = |fi| l(&[0x11, 0xFF, 0x00, 0x0B, fi]);
        vec![
            (
                l(&[0x11, 0xFF, 0x00, 0x1B, 0x04, 0x02, 0x5A]),
                get(0x00, 0x05),
            ),
            (found(0), get(0x00, 0x03)),
            (found(0), get(0x10, 0x04)),
            (found(0), get(0x10, 0x00)),
            (found(0), get(0x10, 0x01)),
            (found(0), get(0x1F, 0x20)),
            (found(8), l(&[0x11, 0xFF, 0x08, 0x0B])),
        ]
    }

    /// Runs the headset's arrival with `catalog` and returns the engine and its `Register`.
    fn headset_with(catalog: &Catalog) -> (HidppEngine, Vec<Action>) {
        let mut e = HidppEngine::new(&headset_group(), catalog);
        let gk = e.group_key();
        let a = e.on_grant(&grant(5, &gk, Trigger::Arrival), 0);
        assert_eq!(
            sent(&a),
            vec![l(&[0x11, 0xFF, 0x00, 0x1B, 0x00, 0x00, 0x5A])]
        );
        run(&mut e, &headset_script(), 1);
        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x08, 0x0B, 0x0E, 0xF4, 0x01]),
            2,
        );
        (e, a)
    }

    fn headset_engine() -> HidppEngine {
        let (e, a) = headset_with(&catalog());
        assert!(matches!(a.as_slice(), [Action::Register { .. }]), "{a:?}");
        assert_eq!(e.next_deadline(), None);
        e
    }

    /// Every `in` frame of every fixture.
    fn fixture_inputs() -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for text in FIXTURES {
            for line in text.lines() {
                let line = line.split('#').next().unwrap_or_default();
                let mut words = line.split_whitespace();
                if words.next() != Some("in") {
                    continue;
                }
                let len = match words.next() {
                    Some("short") => 7,
                    _ => 20,
                };
                let mut f: Vec<u8> = words.map(|w| u8::from_str_radix(w, 16).unwrap()).collect();
                f.resize(len, 0);
                frames.push(f);
            }
        }
        frames
    }

    #[test]
    fn accepts_logitech_hidpp_groups_only() {
        let catalog = catalog();
        assert!(engines::wants(&receiver_group(), &catalog));
        assert!(engines::wants(&headset_group(), &catalog));

        let mut other_vendor = receiver_group();
        for c in &mut other_vendor.collections {
            c.vid = 0x1532;
        }
        assert!(!engines::wants(&other_vendor, &catalog));

        let mut wrong_len = receiver_group();
        wrong_len.collections[0].output_len = 20;
        wrong_len.collections[1].output_len = 7;
        assert!(!engines::wants(&wrong_len, &catalog));

        let mut mouse_only = receiver_group();
        for c in &mut mouse_only.collections {
            (c.usage_page, c.usage) = (0x0001, 0x0002);
        }
        assert!(!engines::wants(&mouse_only, &catalog));
    }

    #[test]
    fn group_key_names_pid_and_group() {
        let e = HidppEngine::new(&receiver_group(), &catalog());
        assert_eq!(e.group_key(), DeviceKey("logi-group:C547:7".into()));
        let e = HidppEngine::new(&headset_group(), &catalog());
        assert_eq!(e.group_key(), DeviceKey("logi-group:0ABA:8".into()));
    }

    #[test]
    fn only_keys_without_unit_id_are_fallback_keys() {
        let e = HidppEngine::new(&headset_group(), &catalog());
        assert!(HidppEngine::is_fallback_key(&e.device_key(255, u32::MAX)));
        assert!(HidppEngine::is_fallback_key(&e.device_key(1, 0)));
        assert!(!HidppEngine::is_fallback_key(&e.device_key(1, 0x1A2B_3C4D)));
        for other in [
            "logi-group:0ABA:8",
            "logi:0ABA:255#2",
            "logi:0ABA:",
            "x:0ABA:1",
        ] {
            assert!(
                !HidppEngine::is_fallback_key(&DeviceKey(other.into())),
                "{other}"
            );
        }
    }

    #[test]
    fn receiver_arrival_enables_wireless_notifications_or_only() {
        for (flags, write) in [
            ([0x00, 0x00, 0x00], Some([0x00, 0x01, 0x00])),
            ([0x09, 0x0A, 0x30], Some([0x09, 0x0B, 0x30])),
            ([0x00, 0x01, 0x00], None),
        ] {
            let mut e = HidppEngine::new(&receiver_group(), &catalog());
            let gk = e.group_key();
            let a = e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);
            assert_eq!(
                a,
                vec![Action::Send {
                    grant: GrantId(1),
                    collection: SHORT_C,
                    kind: ReportKind::Output,
                    bytes: s(&[0x10, 0xFF, 0x81, 0x00]),
                    deadline: None,
                }]
            );
            assert_eq!(e.next_deadline(), Some(1_000));

            let a = input(
                &mut e,
                SHORT_C,
                &s(&[&[0x10, 0xFF, 0x81, 0x00][..], &flags].concat()),
                1,
            );
            match write {
                Some(params) => {
                    assert_eq!(
                        sent(&a),
                        vec![s(&[&[0x10, 0xFF, 0x80, 0x00][..], &params].concat())]
                    );
                    let a = input(&mut e, SHORT_C, &s(&[0x10, 0xFF, 0x80, 0x00]), 2);
                    assert_eq!(sent(&a), vec![notify_devices()], "{flags:?}");
                }
                None => assert_eq!(sent(&a), vec![notify_devices()], "{flags:?}"),
            }
        }
    }

    #[test]
    fn hidpp20_discovery_registers_mouse_with_unified_battery() {
        let mut e = receiver_pinging();
        run(&mut e, &mouse_script(), 2);

        let a = input(&mut e, LONG_C, &l(&[0x11, 1, 6, 0x1B, 34, 4, 0, 0]), 3);

        assert_eq!(
            a,
            vec![Action::Register {
                key: mouse_key(),
                caps: pushing(),
                initial: DeviceUpdate {
                    name: Some("PRO X".into()),
                    kind: Some(DeviceKind::Mouse),
                    via: Some(Via::Receiver),
                    level: Some(Level::Percent(34)),
                    charge: Some(Charge::Discharging),
                    presence: Some(Presence::Online),
                    ..update(mouse_key(), Source::Query)
                },
                wpid: None,
            }]
        );
        // Pings 2..=6 went out at t = 1 and are still unanswered (device timeout 4 s).
        assert_eq!(e.next_deadline(), Some(4_001));
    }

    /// Feeds the 0x41 `link` for slot 1, discovers the mouse and returns its `Register` wpid.
    fn link_up_registers(e: &mut HidppEngine, link: [u8; 7], now: Ms) -> Option<u16> {
        let gk = e.group_key();
        let a = input(e, SHORT_C, &link, now);
        assert_eq!(a, vec![Action::Connected(gk.clone())]);
        let a = e.on_grant(&grant(2, &gk, Trigger::Connected), now + 1);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x00, 0x1B, 0x00, 0x00, 0x5A])]);
        run(e, &mouse_script(), now + 2);

        let a = input(e, LONG_C, &l(&[0x11, 1, 6, 0x1B, 34, 4, 0, 0]), now + 3);

        let [Action::Register { key, wpid, .. }] = a.as_slice() else {
            panic!("{a:?}");
        };
        assert_eq!(*key, mouse_key());
        *wpid
    }

    #[test]
    fn receiver_slot_registers_with_wireless_pid_from_link_notification() {
        let mut e = receiver_notified();
        // Owner capture 2026-11-23: link up on slot 1, wireless PID 0x4093 little-endian in
        // bytes 5..7 (the device's own 0x0003 model id says 4093 too).
        let wpid = link_up_registers(&mut e, [0x10, 1, 0x41, 0x11, 0xA2, 0x93, 0x40], 3);
        assert_eq!(wpid, Some(0x4093));
    }

    #[test]
    fn zero_wireless_pid_is_not_stored() {
        let mut e = receiver_notified();
        let wpid = link_up_registers(&mut e, [0x10, 1, 0x41, 0x11, 0xA2, 0x00, 0x00], 3);
        assert_eq!(wpid, None);
    }

    #[test]
    fn unpairing_forgets_the_wireless_pid() {
        let mut e = receiver_notified();
        let wpid = link_up_registers(&mut e, [0x10, 1, 0x41, 0x11, 0xA2, 0x93, 0x40], 3);
        assert_eq!(wpid, Some(0x4093));

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x40, 0x02, 0x00, 0x00, 0x00],
            10,
        );
        assert_eq!(a, vec![Action::Unregister(mouse_key())]);

        // A new pairing on the slot whose 0x41 carries no wireless PID.
        let wpid = link_up_registers(&mut e, [0x10, 1, 0x41, 0x11, 0xA2, 0x00, 0x00], 11);
        assert_eq!(wpid, None);
    }

    #[test]
    fn long_names_are_read_in_chunks() {
        let name = b"G PRO X SUPERLIGHT 2";
        let mut e = receiver_pinging();
        let mut script = mouse_script();
        script.truncate(4);
        script.extend([
            (l(&[0x11, 1, 3, 0x0B, 20]), s(&[0x10, 1, 3, 0x1B, 0])),
            (
                l(&[&[0x11, 1, 3, 0x1B][..], &name[..16]].concat()),
                s(&[0x10, 1, 3, 0x1B, 16]),
            ),
            (
                l(&[&[0x11, 1, 3, 0x1B][..], &name[16..]].concat()),
                s(&[0x10, 1, 3, 0x2B]),
            ),
            (l(&[0x11, 1, 3, 0x2B, 3]), s(&[0x10, 1, 2, 0x0B])),
            (
                l(&[0x11, 1, 2, 0x0B, 0x00, 0x1A, 0x2B, 0x3C, 0x4D]),
                s(&[0x10, 1, 6, 0x1B]),
            ),
        ]);
        run(&mut e, &script, 2);

        let a = input(&mut e, LONG_C, &l(&[0x11, 1, 6, 0x1B, 34, 4, 0, 0]), 3);

        let [Action::Register { initial, .. }] = a.as_slice() else {
            panic!("{a:?}");
        };
        assert_eq!(initial.name.as_deref(), Some("G PRO X SUPERLIGHT 2"));
    }

    #[test]
    fn headset_long_only_uses_long_frames_and_prox_curve() {
        let mut e = HidppEngine::new(&headset_group(), &catalog());
        let gk = e.group_key();
        let send = |bytes| Action::Send {
            grant: GrantId(5),
            collection: LONG_C,
            kind: ReportKind::Output,
            bytes,
            deadline: None,
        };
        let a = e.on_grant(&grant(5, &gk, Trigger::Arrival), 0);
        assert_eq!(
            a,
            vec![send(l(&[0x11, 0xFF, 0x00, 0x1B, 0x00, 0x00, 0x5A]))]
        );
        // A direct device gets the device timeout.
        assert_eq!(e.next_deadline(), Some(4_000));
        for (i, (reply, want)) in headset_script().into_iter().enumerate() {
            let a = input(&mut e, LONG_C, &reply, 1);
            assert_eq!(a, vec![send(want)], "step {i}");
        }

        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x08, 0x0B, 0x0E, 0xF4, 0x01]),
            2,
        );

        assert_eq!(
            a,
            vec![Action::Register {
                key: headset_key(),
                caps: pushing(),
                initial: DeviceUpdate {
                    name: Some("PRO X Wireless Gaming Headset".into()),
                    kind: Some(DeviceKind::Headset),
                    via: Some(Via::Usb),
                    level: Some(Level::Percent(68)),
                    millivolts: Some(3828),
                    charge: Some(Charge::Discharging),
                    presence: Some(Presence::Online),
                    ..update(headset_key(), Source::Query)
                },
                wpid: None,
            }]
        );
    }

    #[test]
    fn headset_without_curve_quirk_uses_default_curve() {
        let (family, _) = CATALOG.split_once("[[device]]").unwrap();
        let plain = Catalog::parse(family).unwrap();
        let (_, a) = headset_with(&plain);
        let [Action::Register { initial, .. }] = a.as_slice() else {
            panic!("{a:?}");
        };
        // HeadsetControl G633 curve: 3828 mV lies between 3750 (40 %) and 3850 (60 %).
        assert_eq!(initial.level, Some(Level::Percent(55)));
    }

    #[test]
    fn query_wakes_quirk_reaches_capabilities() {
        let wakes = Catalog::parse(&CATALOG.replace(
            "quirks = { voltage_curve = \"pro-x-wireless-ghub\" }",
            "quirks = { query_wakes = true }",
        ))
        .unwrap();
        let (_, a) = headset_with(&wakes);
        let [Action::Register { caps, .. }] = a.as_slice() else {
            panic!("{a:?}");
        };
        assert_eq!(
            *caps,
            Capabilities {
                query_wakes: true,
                ..pushing()
            }
        );
    }

    #[test]
    fn no_in_use_push_device_accepts_activity() {
        let (mut e, a) = headset_with(&Catalog::builtin());
        let [Action::Register { caps, .. }] = a.as_slice() else {
            panic!("{a:?}");
        };
        assert_eq!(
            *caps,
            Capabilities {
                pushes_battery: false,
                query_wakes: false,
                audio: true,
                awake_signal: false,
                charging: true,
                min_query_gap_ms: 300_000,
            }
        );

        // An activity grant reads the battery once, like a refresh.
        let a = e.on_grant(&grant(6, &headset_key(), Trigger::Activity), 100);
        assert_eq!(sent(&a), vec![l(&[0x11, 0xFF, 0x08, 0x0B])]);
        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x08, 0x0B, 0x0E, 0xF4, 0x01]),
            110,
        );
        let [Action::Update(update)] = a.as_slice() else {
            panic!("{a:?}");
        };
        assert_eq!(update.presence, Some(Presence::Online));
        assert_eq!(update.source, Source::Query);
        assert_eq!(update.millivolts, Some(3_828));
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn ping_resource_error_registers_nothing_and_does_not_retry() {
        let mut e = receiver_pinging();

        let a = input(&mut e, SHORT_C, &s(&[0x10, 2, 0x8F, 0x00, 0x1B, 0x09]), 2);
        assert!(a.is_empty(), "{a:?}");

        // The other pings time out: skipped during discovery, nothing retried.
        let a = e.on_tick(1 + 4_000);
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn hidpp10_enables_battery_reporting_bit_only() {
        for (flags, next) in [
            (
                [0x00, 0x00, 0x00],
                s(&[0x10, 1, 0x80, 0x00, 0x10, 0x00, 0x00]),
            ),
            (
                [0x01, 0x05, 0x09],
                s(&[0x10, 1, 0x80, 0x00, 0x11, 0x05, 0x09]),
            ),
            ([0x10, 0x00, 0x00], s(&[0x10, 1, 0x81, 0x0D])),
        ] {
            let mut e = receiver_pinging();
            let a = input(&mut e, SHORT_C, &s(&[0x10, 1, 0x8F, 0x00, 0x1B, 0x01]), 2);
            assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x81, 0x00])]);

            let a = input(
                &mut e,
                SHORT_C,
                &s(&[&[0x10, 1, 0x81, 0x00][..], &flags].concat()),
                3,
            );

            assert_eq!(sent(&a), vec![next], "{flags:?}");
        }
    }

    #[test]
    fn hidpp10_falls_back_to_register_07() {
        let mut e = receiver_pinging();
        let script = [
            (
                s(&[0x10, 1, 0x8F, 0x00, 0x1B, 0x01]),
                s(&[0x10, 1, 0x81, 0x00]),
            ),
            (s(&[0x10, 1, 0x81, 0x00, 0x10]), s(&[0x10, 1, 0x81, 0x0D])),
            (
                s(&[0x10, 1, 0x8F, 0x81, 0x0D, 0x02]),
                s(&[0x10, 1, 0x81, 0x07]),
            ),
        ];
        for (reply, want) in script {
            let a = input(&mut e, SHORT_C, &reply, 2);
            assert_eq!(sent(&a), vec![want]);
        }

        let a = input(&mut e, SHORT_C, &s(&[0x10, 1, 0x81, 0x07, 5, 0x00]), 3);

        let key = DeviceKey("logi:C547:1".into());
        assert_eq!(
            a,
            vec![Action::Register {
                key: key.clone(),
                caps: pushing(),
                initial: DeviceUpdate {
                    name: Some("USB Receiver".into()),
                    kind: Some(DeviceKind::Other),
                    via: Some(Via::Receiver),
                    level: Some(Level::Coarse(CoarseLevel::Good)),
                    charge: Some(Charge::Discharging),
                    presence: Some(Presence::Online),
                    ..update(key, Source::Query)
                },
                wpid: None,
            }]
        );

        // Register notifications of a known HID++ 1.0 device.
        let a = input(&mut e, SHORT_C, &s(&[0x10, 1, 0x0D, 60, 0x00, 0x40]), 4);
        let [Action::Update(u)] = a.as_slice() else {
            panic!("{a:?}");
        };
        assert_eq!(
            (u.level, u.charge, u.source),
            (
                Some(Level::Percent(60)),
                Some(Charge::Charging),
                Source::Push
            )
        );
    }

    #[test]
    fn battery_broadcast_updates_without_send() {
        let mut e = mouse_engine();

        let a = input(&mut e, LONG_C, &l(&[0x11, 1, 6, 0x00, 40, 4, 0, 0]), 10);

        assert_eq!(
            a,
            vec![Action::Update(DeviceUpdate {
                level: Some(Level::Percent(40)),
                charge: Some(Charge::Discharging),
                presence: Some(Presence::Online),
                ..update(mouse_key(), Source::Push)
            })]
        );
    }

    #[test]
    fn adc_broadcast_offline_marks_asleep_keeps_level() {
        let mut e = headset_engine();

        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x08, 0x00, 0x0E, 0xF4, 0x0F]),
            10,
        );

        // No Update: the level stays what it was, only presence changes.
        assert_eq!(a, vec![Action::Asleep(headset_key())]);
    }

    #[test]
    fn truncated_adc_broadcast_is_ignored() {
        let mut e = headset_engine();
        let a = input(&mut e, LONG_C, &[0x11, 0xFF, 0x08, 0x00, 0x0E, 0xF4], 10);
        assert!(a.is_empty(), "{a:?}");
    }

    #[test]
    fn direct_device_broadcast_on_index_zero_updates() {
        let mut e = headset_engine();
        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0x00, 0x08, 0x00, 0x0F, 0x83, 0x03]),
            10,
        );
        assert_eq!(
            a,
            vec![Action::Update(DeviceUpdate {
                // PRO X charging curve, ascending 3.971 V -> 14.70 %, below the level the
                // discovery read before the charge (3828 mV discharging, 68 %): that level stays.
                level: Some(Level::Percent(68)),
                millivolts: Some(3971),
                charge: Some(Charge::Charging),
                presence: Some(Presence::Online),
                ..update(headset_key(), Source::Push)
            })]
        );
    }

    #[test]
    fn adc_charging_tracks_topping_until_the_headset_goes_off() {
        let mut e = headset_engine();
        let mut push = |mv: u16, flags: u8| {
            let [hi, lo] = mv.to_be_bytes();
            input(
                &mut e,
                LONG_C,
                &l(&[0x11, 0xFF, 0x08, 0x00, hi, lo, flags]),
                10,
            )
        };
        let level = |a: Vec<Action>| match a.as_slice() {
            [Action::Update(u)] => u.level,
            _ => panic!("{a:?}"),
        };
        // Peak 4258 mV (ascending 84 %), then the fall to 4232 mV: topping 94 %.
        assert_eq!(level(push(4258, 0x03)), Some(Level::Percent(84)));
        assert_eq!(level(push(4232, 0x03)), Some(Level::Percent(94)));
        assert_eq!(push(0, 0x00), vec![Action::Asleep(headset_key())]);
        // Back on after being off: no peak known, so ascending again.
        assert_eq!(level(push(4232, 0x03)), Some(Level::Percent(81)));
        assert_eq!(level(push(4100, 0x07)), Some(Level::Percent(100)));
    }

    #[test]
    fn adc_charge_is_forgotten_when_a_read_finds_the_headset_gone() {
        let err = l(&[0x11, 0xFF, 0xFF, 0x08, 0x0B, 0x05]);
        for reply in [None, Some(err)] {
            let mut e = headset_engine();
            let push = |e: &mut HidppEngine, mv: u16| {
                let [hi, lo] = mv.to_be_bytes();
                let a = input(e, LONG_C, &l(&[0x11, 0xFF, 0x08, 0x00, hi, lo, 0x03]), 10);
                match a.as_slice() {
                    [Action::Update(u)] => u.level,
                    _ => panic!("{a:?}"),
                }
            };
            assert_eq!(push(&mut e, 4258), Some(Level::Percent(84)));
            e.on_grant(&grant(2, &headset_key(), Trigger::RefreshNow), 100);
            let a = match &reply {
                Some(r) => input(&mut e, LONG_C, r, 110),
                None => e.on_tick(4_100),
            };
            assert_eq!(a, vec![Action::Asleep(headset_key())], "{reply:02X?}");
            // Charging when it answers again: a new charge on the ascending curve (82 %), not
            // topping after the old 4258 mV peak (92 %).
            assert_eq!(push(&mut e, 4240), Some(Level::Percent(82)), "{reply:02X?}");
        }
    }

    /// Headset dongle with every feature (owner trace 2026-11-23 shape), discovered up to
    /// the 0x1F20 read at index 6, which is in flight (sent at t = 1).
    fn headset_off_until_read() -> HidppEngine {
        let name = b"PRO X Wireless Gaming Headset";
        let mut e = HidppEngine::new(&headset_group(), &catalog());
        let gk = e.group_key();
        e.on_grant(&grant(5, &gk, Trigger::Arrival), 0);
        let get = |hi, lo| l(&[0x11, 0xFF, 0x00, 0x0B, hi, lo]);
        let found = |fi| l(&[0x11, 0xFF, 0x00, 0x0B, fi]);
        let script = vec![
            (
                l(&[0x11, 0xFF, 0x00, 0x1B, 0x04, 0x02, 0x5A]),
                get(0x00, 0x05),
            ),
            (found(2), get(0x00, 0x03)),
            (found(3), get(0x10, 0x04)),
            (found(0), get(0x10, 0x00)),
            (found(0), get(0x10, 0x01)),
            (found(0), get(0x1F, 0x20)),
            (found(6), l(&[0x11, 0xFF, 0x02, 0x0B])),
            (
                l(&[0x11, 0xFF, 0x02, 0x0B, 29]),
                l(&[0x11, 0xFF, 0x02, 0x1B, 0]),
            ),
            (
                l(&[&[0x11, 0xFF, 0x02, 0x1B][..], &name[..16]].concat()),
                l(&[0x11, 0xFF, 0x02, 0x1B, 16]),
            ),
            (
                l(&[&[0x11, 0xFF, 0x02, 0x1B][..], &name[16..]].concat()),
                l(&[0x11, 0xFF, 0x02, 0x2B]),
            ),
            (
                l(&[0x11, 0xFF, 0x02, 0x2B, 8]),
                l(&[0x11, 0xFF, 0x03, 0x0B]),
            ),
            (
                l(&[0x11, 0xFF, 0x03, 0x0B, 0x01, 0xFF, 0xFF, 0xFF, 0xFF]),
                l(&[0x11, 0xFF, 0x06, 0x0B]),
            ),
        ];
        run(&mut e, &script, 1);
        e
    }

    /// The headset registered asleep, then switched on.
    fn check_off_headset_registered_then_updated(e: &mut HidppEngine, registered: &[Action]) {
        // Unit id FFFFFFFF is a placeholder: the key falls back to pid and index.
        let key = headset_key();
        assert_eq!(
            registered,
            [Action::Register {
                key: key.clone(),
                caps: pushing(),
                initial: DeviceUpdate {
                    name: Some("PRO X Wireless Gaming Headset".into()),
                    kind: Some(DeviceKind::Headset),
                    via: Some(Via::Usb),
                    presence: Some(Presence::Asleep),
                    ..update(key.clone(), Source::Query)
                },
                wpid: None,
            }]
        );
        assert_eq!(e.next_deadline(), None);

        let a = input(
            e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x06, 0x00, 0x0E, 0xF4, 0x01]),
            5_000,
        );

        assert_eq!(
            a,
            vec![Action::Update(DeviceUpdate {
                level: Some(Level::Percent(68)),
                millivolts: Some(3828),
                charge: Some(Charge::Discharging),
                presence: Some(Presence::Online),
                ..update(key, Source::Push)
            })]
        );
    }

    #[test]
    fn direct_device_failed_first_read_registers_asleep() {
        let mut e = headset_off_until_read();
        let a = input(&mut e, LONG_C, &l(&[0x11, 0xFF, 0xFF, 0x06, 0x0B, 0x05]), 2);
        check_off_headset_registered_then_updated(&mut e, &a);
    }

    #[test]
    fn direct_device_first_read_timeout_registers_asleep() {
        let mut e = headset_off_until_read();
        assert!(e.on_tick(4_000).is_empty());
        let a = e.on_tick(4_001);
        check_off_headset_registered_then_updated(&mut e, &a);
    }

    #[test]
    fn direct_device_asleep_errors_on_first_read_register_asleep() {
        for code in [0x04, 0x08, 0x09] {
            let mut e = headset_off_until_read();
            let a = input(&mut e, LONG_C, &s(&[0x10, 0xFF, 0x8F, 0x06, 0x0B, code]), 2);
            assert!(
                matches!(
                    a.as_slice(),
                    [Action::Register { initial, .. }] if initial.presence == Some(Presence::Asleep)
                ),
                "{code:#04x}: {a:?}"
            );
        }
    }

    /// The direct headset's ping.
    fn headset_ping() -> Vec<u8> {
        l(&[0x11, 0xFF, 0x00, 0x1B, 0x00, 0x00, 0x5A])
    }

    /// A freshly plugged PRO X dongle (owner capture 2026-11-24): it answered the arrival
    /// ping at t = 1, but the 0x0005 lookup sent then stays unanswered until 4 001.
    fn headset_stalled() -> HidppEngine {
        let mut e = HidppEngine::new(&headset_group(), &catalog());
        let gk = e.group_key();
        let a = e.on_grant(&grant(5, &gk, Trigger::Arrival), 0);
        assert_eq!(sent(&a), vec![headset_ping()]);
        let (ping_reply, lookup) = headset_script().remove(0);
        let a = input(&mut e, LONG_C, &ping_reply, 1);
        assert_eq!(sent(&a), vec![lookup]);
        e
    }

    #[test]
    fn direct_discovery_timeout_retries_after_2_s() {
        let mut e = headset_stalled();
        // Another client's ping and getFeature replies and a battery broadcast answer nothing.
        for f in [
            l(&[0x11, 0xFF, 0x00, 0x1F, 0x04, 0x02, 0xD9]),
            l(&[0x11, 0xFF, 0x00, 0x0F]),
            l(&[0x11, 0xFF, 0x06, 0x00, 0x0E, 0xB2, 0x01]),
        ] {
            assert!(input(&mut e, LONG_C, &f, 2).is_empty());
        }
        assert_eq!(e.next_deadline(), Some(4_001));

        let a = e.on_tick(4_001);
        assert_eq!(
            a,
            vec![Action::DiscoveryFailed {
                retry_at: Some(6_001)
            }]
        );
        assert_eq!(e.next_deadline(), Some(6_001));
        assert!(e.on_tick(6_000).is_empty());
        assert_eq!(e.on_tick(6_001), vec![Action::Rediscover]);
        assert_eq!(e.next_deadline(), None, "one-shot");

        let gk = e.group_key();
        let a = e.on_grant(&grant_at(6, &gk, Trigger::Rediscovery, 6_002), 6_002);
        // The lookup was given up: the next software id.
        assert_eq!(sent(&a), vec![sw(headset_ping(), 0x0C)]);
    }

    #[test]
    fn timeout_skips_an_id_another_program_uses() {
        let mut e = headset_stalled();
        // Another program's ping reply carries 0xC, an id of ours never sent here.
        let other = l(&[0x11, 0xFF, 0x00, 0x1C, 0x04, 0x02, 0x00]);
        assert!(input(&mut e, LONG_C, &other, 2).is_empty());
        e.on_tick(4_001);
        e.on_tick(6_001);
        let gk = e.group_key();
        let a = e.on_grant(&grant_at(6, &gk, Trigger::Rediscovery, 6_001), 6_001);
        assert_eq!(sent(&a), vec![sw(headset_ping(), 0x0D)]);
        // Its replies keep answering nothing of ours.
        assert!(input(&mut e, LONG_C, &other, 6_002).is_empty());
        assert!(e.in_flight.contains_key(&DIRECT));
    }

    #[test]
    fn an_id_taken_after_it_was_picked_is_not_sent() {
        let mut e = headset_stalled();
        // The lookup is given up: 0xC is next.
        e.on_tick(4_001);
        // Another program's reply with 0xC comes before our next request.
        let other = l(&[0x11, 0xFF, 0x00, 0x1C, 0x04, 0x02, 0x00]);
        assert!(input(&mut e, LONG_C, &other, 5_000).is_empty());
        e.on_tick(6_001);
        let gk = e.group_key();
        let a = e.on_grant(&grant_at(6, &gk, Trigger::Rediscovery, 6_001), 6_001);
        assert_eq!(sent(&a), vec![sw(headset_ping(), 0x0D)]);
    }

    #[test]
    fn a_retry_never_takes_the_id_just_given_up() {
        let mut e = headset_stalled();
        // Another program uses 0xD and 0xE here.
        for f in [
            l(&[0x11, 0xFF, 0x00, 0x1D, 0x04, 0x02, 0x00]),
            l(&[0x11, 0xFF, 0x00, 0x1E, 0x04, 0x02, 0x00]),
        ] {
            assert!(input(&mut e, LONG_C, &f, 2).is_empty());
        }
        // The 0xB lookup is given up: 0xC is next. Then 0xC turns out taken too.
        e.on_tick(4_001);
        let other = l(&[0x11, 0xFF, 0x00, 0x1C, 0x04, 0x02, 0x00]);
        assert!(input(&mut e, LONG_C, &other, 5_000).is_empty());
        e.on_tick(6_001);
        let gk = e.group_key();
        let a = e.on_grant(&grant_at(6, &gk, Trigger::Rediscovery, 6_001), 6_001);
        // Nothing is free but the given-up 0xB, whose late reply may still come: keep 0xC.
        assert_eq!(sent(&a), vec![sw(headset_ping(), 0x0C)]);
    }

    #[test]
    fn a_refused_request_leaves_its_id_unsent() {
        let mut e = headset_stalled();
        e.on_tick(4_001);
        e.on_tick(6_001);
        let gk = e.group_key();
        let a = e.on_grant(&grant_at(6, &gk, Trigger::Rediscovery, 6_001), 6_001);
        let ping = sw(headset_ping(), 0x0C);
        assert_eq!(sent(&a), vec![ping.clone()]);
        assert!(e.sent(DIRECT, 0x0C));
        e.on_write_not_sent(LONG_C, &ping);
        assert!(!e.sent(DIRECT, 0x0C), "0xC never went out");
        // 0xB did go out (the first ping and lookup): another refusal does not unsend it.
        e.on_write_not_sent(LONG_C, &headset_ping());
        assert!(e.sent(DIRECT, SW_ID));
    }

    #[test]
    fn an_unsent_request_neither_answers_nor_gives_up_its_id() {
        let mut e = headset_stalled();
        // Another program uses 0xD and 0xE here.
        for f in [
            l(&[0x11, 0xFF, 0x00, 0x1D, 0x04, 0x02, 0x00]),
            l(&[0x11, 0xFF, 0x00, 0x1E, 0x04, 0x02, 0x00]),
        ] {
            assert!(input(&mut e, LONG_C, &f, 2).is_empty());
        }
        // The 0xB lookup is given up (its late reply may still come): 0xC is next.
        e.on_tick(4_001);
        e.on_tick(6_001);
        let gk = e.group_key();
        let a = e.on_grant(&grant_at(6, &gk, Trigger::Rediscovery, 6_001), 6_001);
        let ping = sw(headset_ping(), 0x0C);
        assert_eq!(sent(&a), vec![ping.clone()]);
        // The 0xC ping never goes out.
        e.on_write_not_sent(LONG_C, &ping);
        // A reply with its id answers nothing.
        let reply = l(&[0x11, 0xFF, 0x00, 0x1C, 0x04, 0x02, 0x5A]);
        assert!(input(&mut e, LONG_C, &reply, 6_002).is_empty());
        assert!(e.in_flight.contains_key(&DIRECT));
        // It times out, discovery is retried, and the late 0xB reply turns up meanwhile.
        e.on_tick(6_001 + 4_000);
        let late = l(&[0x11, 0xFF, 0x00, 0x0B, 0x05]);
        assert!(input(&mut e, LONG_C, &late, 15_000).is_empty());
        e.on_tick(20_001);
        let a = e.on_grant(&grant_at(7, &gk, Trigger::Rediscovery, 20_001), 20_001);
        // Still 0xC: 0xB stays the given-up id, whatever happened to the unsent ping.
        assert_eq!(sent(&a), vec![ping]);
    }

    #[test]
    fn rediscovery_that_succeeds_registers() {
        let mut e = headset_stalled();
        e.on_tick(4_001);
        e.on_tick(6_001);
        let gk = e.group_key();
        let a = e.on_grant(&grant_at(6, &gk, Trigger::Rediscovery, 6_001), 6_001);
        assert_eq!(sent(&a), vec![sw(headset_ping(), 0x0C)]);

        run(&mut e, &script_sw(headset_script(), 0x0C), 6_002);
        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x08, 0x0C, 0x0E, 0xF4, 0x01]),
            6_003,
        );
        assert!(matches!(a.as_slice(), [Action::Register { .. }]), "{a:?}");
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn direct_discovery_gives_up_after_three_retries_until_an_arrival_grant() {
        let mut e = headset_stalled();
        let gk = e.group_key();
        let mut now = 4_001;
        // Each request given up moves the software id on, wrapping back to 0xB.
        for ((id, delay), sw_id) in (6..).zip([2_000, 10_000, 60_000]).zip([0x0C, 0x0D, 0x0E]) {
            let retry_at = Some(now + delay);
            assert_eq!(e.on_tick(now), vec![Action::DiscoveryFailed { retry_at }]);
            now += delay;
            assert_eq!(e.on_tick(now), vec![Action::Rediscover]);
            let a = e.on_grant(&grant_at(id, &gk, Trigger::Rediscovery, now), now);
            assert_eq!(sent(&a), vec![sw(headset_ping(), sw_id)]);
            // The ping goes unanswered.
            now += Ms::from(DEVICE_TIMEOUT_MS);
        }
        assert_eq!(
            e.on_tick(now),
            vec![Action::DiscoveryFailed { retry_at: None }]
        );
        assert_eq!(e.next_deadline(), None);
        assert!(e.on_tick(now + 1_000_000).is_empty());

        // A resume or refresh hands the group an arrival grant again: retries start over.
        let a = e.on_grant(&grant_at(9, &gk, Trigger::Arrival, now), now);
        assert_eq!(sent(&a), vec![headset_ping()]);
        now += Ms::from(DEVICE_TIMEOUT_MS);
        assert_eq!(
            e.on_tick(now),
            vec![Action::DiscoveryFailed {
                retry_at: Some(now + 2_000)
            }]
        );
    }

    #[test]
    fn direct_device_without_battery_feature_settles() {
        let mut e = HidppEngine::new(&headset_group(), &catalog());
        let gk = e.group_key();
        let a = e.on_grant(&grant(5, &gk, Trigger::Arrival), 0);
        assert_eq!(sent(&a), vec![headset_ping()]);
        // Every lookup answers "absent", 0x1F20 included: nothing to show.
        let mut script = headset_script();
        script.truncate(6);
        run(&mut e, &script, 1);
        let a = input(&mut e, LONG_C, &l(&[0x11, 0xFF, 0x00, 0x0B, 0x00]), 2);
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(e.next_deadline(), None);

        // A resume's or refresh's arrival grant does not walk it again.
        let a = e.on_grant(&grant(6, &gk, Trigger::Arrival), 3);
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn unreachable_error_ends_direct_discovery_with_a_retry() {
        let mut e = headset_stalled();
        // HID++ 1.0 error 0x08 (unknown device) to the 0x0005 lookup.
        let a = input(&mut e, LONG_C, &s(&[0x10, 0xFF, 0x8F, 0x00, 0x0B, 0x08]), 2);
        assert_eq!(
            a,
            vec![Action::DiscoveryFailed {
                retry_at: Some(2_002)
            }]
        );
        assert_eq!(e.next_deadline(), Some(2_002));
    }

    #[test]
    fn query_wakes_direct_device_is_not_retried() {
        let wakes = Catalog::parse(&CATALOG.replace(
            "quirks = { voltage_curve = \"pro-x-wireless-ghub\" }",
            "quirks = { query_wakes = true }",
        ))
        .unwrap();
        let mut e = HidppEngine::new(&headset_group(), &wakes);
        let gk = e.group_key();
        let a = e.on_grant(&grant(5, &gk, Trigger::Arrival), 0);
        assert_eq!(sent(&a), vec![headset_ping()]);

        let a = e.on_tick(4_000);
        assert_eq!(a, vec![Action::DiscoveryFailed { retry_at: None }]);
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn receiver_slot_failed_first_read_registers_nothing() {
        for (reply, tick) in [
            (Some(l(&[0x11, 1, 0xFF, 6, 0x1B, 0x05])), false),
            (Some(s(&[0x10, 1, 0x8F, 6, 0x1B, 0x09])), false),
            (None, true),
        ] {
            let mut e = receiver_pinging();
            for i in 2..=6 {
                input(&mut e, SHORT_C, &s(&[0x10, i, 0x8F, 0x00, 0x1B, 0x08]), 2);
            }
            run(&mut e, &mouse_script(), 3);
            let a = match reply {
                Some(r) => input(&mut e, LONG_C, &r, 4),
                None => e.on_tick(3 + 4_000),
            };
            assert!(a.is_empty(), "tick {tick}: {a:?}");
            assert_eq!(e.next_deadline(), None);
        }
    }

    #[test]
    fn link_lost_notification_marks_asleep() {
        let mut e = mouse_engine();

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x40, 0x00, 0x00],
            10,
        );
        assert_eq!(a, vec![Action::Asleep(mouse_key())]);

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x03, 0x41, 0x04, 0x40, 0x00, 0x00],
            11,
        );
        assert!(a.is_empty(), "unknown index: {a:?}");
    }

    #[test]
    fn link_established_notification_requests_connected_grant() {
        let mut e = mouse_engine();
        let gk = e.group_key();

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x00, 0x00],
            10,
        );
        assert_eq!(a, vec![Action::Connected(mouse_key())]);

        // Unknown index: a new pairing (or a device asleep at startup).
        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x02, 0x41, 0x04, 0x00, 0x00, 0x00],
            11,
        );
        assert_eq!(a, vec![Action::Connected(gk.clone())]);

        let a = e.on_grant(&grant(9, &gk, Trigger::Connected), 12);
        assert_eq!(
            a,
            vec![Action::Send {
                grant: GrantId(9),
                collection: SHORT_C,
                kind: ReportKind::Output,
                bytes: s(&[0x10, 2, 0x00, 0x1B, 0x00, 0x00, 0x5A]),
                deadline: None,
            }]
        );
        assert_eq!(e.next_deadline(), Some(4_012));
    }

    #[test]
    fn device_grant_reads_battery_once() {
        let mut e = mouse_engine();
        let a = e.on_grant(&grant(2, &mouse_key(), Trigger::RefreshNow), 100);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 6, 0x1B])]);

        let a = input(&mut e, LONG_C, &l(&[0x11, 1, 6, 0x1B, 55, 4, 1, 0]), 110);

        assert_eq!(
            a,
            vec![Action::Update(DeviceUpdate {
                level: Some(Level::Percent(55)),
                charge: Some(Charge::Charging),
                presence: Some(Presence::Online),
                ..update(mouse_key(), Source::Query)
            })]
        );
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn battery_read_errors_mark_asleep() {
        for reply in [
            l(&[0x11, 1, 0xFF, 6, 0x1B, 0x05]),
            s(&[0x10, 1, 0x8F, 6, 0x1B, 0x09]),
            s(&[0x10, 1, 0x8F, 6, 0x1B, 0x04]),
        ] {
            let mut e = mouse_engine();
            e.on_grant(&grant(2, &mouse_key(), Trigger::RefreshNow), 100);

            let a = input(&mut e, LONG_C, &reply, 110);

            assert_eq!(a, vec![Action::Asleep(mouse_key())], "{reply:02X?}");
        }
    }

    #[test]
    fn ignores_replies_with_foreign_software_id() {
        let mut e = HidppEngine::new(&headset_group(), &catalog());
        let gk = e.group_key();
        e.on_grant(&grant(5, &gk, Trigger::Arrival), 0);

        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x00, 0x1D, 0x04, 0x02, 0x5A]),
            10,
        );
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(e.next_deadline(), Some(4_000));

        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x00, 0x1B, 0x04, 0x02, 0x5A]),
            20,
        );
        assert_eq!(sent(&a), vec![l(&[0x11, 0xFF, 0x00, 0x0B, 0x00, 0x05])]);
    }

    #[test]
    fn read_timeout_marks_known_device_asleep() {
        // A direct device: silence means it is gone.
        let mut e = headset_engine();
        let a = e.on_grant(&grant(2, &headset_key(), Trigger::RefreshNow), 100);
        assert_eq!(sent(&a), vec![l(&[0x11, 0xFF, 0x08, 0x0B])]);
        assert_eq!(e.next_deadline(), Some(4_100));

        assert!(e.on_tick(4_099).is_empty());
        assert_eq!(e.on_tick(4_100), vec![Action::Asleep(headset_key())]);
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn receiver_read_timeout_retries_once_and_keeps_presence() {
        // A Connected grant (discovery budget, 10 s) outlives a 4 s timeout: the retry is real.
        let mut e = mouse_engine();
        let read = s(&[0x10, 1, 6, 0x1B]);
        let a = e.on_grant(&grant(2, &mouse_key(), Trigger::Connected), 100);
        assert_eq!(sent(&a), vec![read.clone()]);

        // A receiver reports a sleeping device with an error: silence is a lost reply.
        let a = e.on_tick(4_100);
        assert_eq!(
            a,
            vec![Action::Send {
                grant: GrantId(2),
                collection: SHORT_C,
                kind: ReportKind::Output,
                // The first read was given up: a late reply to it is not the retry's.
                bytes: sw(read, 0x0C),
                deadline: None,
            }]
        );
        assert_eq!(e.next_deadline(), Some(8_100));

        let a = e.on_tick(8_100);
        assert!(a.is_empty(), "no second retry, no Asleep: {a:?}");
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn receiver_read_timeout_under_short_read_grant_is_not_retried() {
        // Resume/RefreshNow grants last Policy::read_ms (3 s): expired when a 4 s read times out.
        let mut e = mouse_engine();
        let refresh = Grant {
            expires_ms: 100 + 3_000,
            max_requests: 4,
            ..grant(2, &mouse_key(), Trigger::RefreshNow)
        };
        let a = e.on_grant(&refresh, 100);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 6, 0x1B])]);

        let a = e.on_tick(4_100);

        assert!(a.is_empty(), "no retry, no Asleep: {a:?}");
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn receiver_read_retry_needs_budget() {
        let mut e = mouse_engine();
        let one = Grant {
            max_requests: 1,
            ..grant(2, &mouse_key(), Trigger::RefreshNow)
        };
        e.on_grant(&one, 100);

        assert!(e.on_tick(4_100).is_empty());
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn slow_receiver_slot_ping_continues_discovery() {
        // Owner trace 2026-11-23: an idle, linked Superlight answered the slot-1 ping
        // after 443, 937 and 1 288 ms.
        let mut e = receiver_pinging();
        for i in 2..=6 {
            input(&mut e, SHORT_C, &s(&[0x10, i, 0x8F, 0x00, 0x1B, 0x08]), 2);
        }
        let late = 1 + 1_288;
        assert!(e.on_tick(late).is_empty());
        assert_eq!(e.next_deadline(), Some(4_001));

        run(&mut e, &mouse_script(), late);
        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 1, 6, 0x1B, 34, 4, 0, 0]),
            late + 1,
        );

        assert!(
            matches!(a.as_slice(), [Action::Register { key, .. }] if *key == mouse_key()),
            "{a:?}"
        );
    }

    #[test]
    fn silent_receiver_slot_ping_is_dropped_after_4_s() {
        let mut e = receiver_pinging();
        for i in 2..=6 {
            input(&mut e, SHORT_C, &s(&[0x10, i, 0x8F, 0x00, 0x1B, 0x08]), 2);
        }
        assert!(e.on_tick(4_000).is_empty());
        assert_eq!(e.next_deadline(), Some(4_001));

        assert!(e.on_tick(4_001).is_empty());
        assert_eq!(e.next_deadline(), None);
        // A reply after the timeout is a sign of life: rediscover through a Connected grant.
        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]),
            4_002,
        );
        assert_eq!(a, vec![Action::Connected(e.group_key())]);
    }

    #[test]
    fn receiver_own_request_times_out_after_1_s() {
        let mut e = HidppEngine::new(&receiver_group(), &catalog());
        let gk = e.group_key();
        let a = e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);
        assert_eq!(sent(&a), vec![s(&[0x10, 0xFF, 0x81, 0x00])]);
        assert_eq!(e.next_deadline(), Some(1_000));

        // No answer from the receiver: still ask it to report its slots.
        let a = e.on_tick(1_000);
        assert_eq!(sent(&a), vec![notify_devices()]);
        assert_eq!(e.next_deadline(), Some(2_000));

        // No answer again: fall back to pinging every slot, at the device timeout.
        let a = e.on_tick(2_000);
        assert_eq!(sent(&a).len(), 6, "{a:?}");
        assert_eq!(e.next_deadline(), Some(6_000));
    }

    #[test]
    fn receiver_start_asks_for_link_notifications_instead_of_pinging() {
        let mut e = HidppEngine::new(&receiver_group(), &catalog());
        let gk = e.group_key();
        e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);

        let a = input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
            1,
        );

        assert_eq!(
            a,
            vec![Action::Send {
                grant: GrantId(1),
                collection: SHORT_C,
                kind: ReportKind::Output,
                bytes: notify_devices(),
                deadline: None,
            }]
        );
        // The acknowledgement asks nothing more: the receiver now reports its slots.
        let a = input(&mut e, SHORT_C, &s(&[0x10, 0xFF, 0x80, 0x02]), 2);
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn slot_link_notifications_drive_discovery_of_linked_slots_only() {
        let mut e = receiver_notified();
        let gk = e.group_key();

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x93, 0x40],
            3,
        );
        assert_eq!(a, vec![Action::Connected(gk.clone())]);
        // Paired, link not established: nothing to do until it links.
        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x02, 0x41, 0x04, 0x40, 0x8A, 0x40],
            4,
        );
        assert!(a.is_empty(), "{a:?}");

        let a = e.on_grant(&grant(2, &gk, Trigger::Connected), 5);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x00, 0x1B, 0x00, 0x00, 0x5A])]);
        run(&mut e, &mouse_script(), 6);
        let a = input(&mut e, LONG_C, &l(&[0x11, 1, 6, 0x1B, 34, 4, 0, 0]), 7);
        assert!(
            matches!(a.as_slice(), [Action::Register { key, .. }] if *key == mouse_key()),
            "{a:?}"
        );
    }

    #[test]
    fn notify_devices_failure_falls_back_to_ping_sweep() {
        let pings: Vec<Vec<u8>> = (1..=6)
            .map(|i| s(&[0x10, i, 0x00, 0x1B, 0x00, 0x00, 0x5A]))
            .collect();
        for code in [0x02, 0x09] {
            let mut e = HidppEngine::new(&receiver_group(), &catalog());
            let gk = e.group_key();
            e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);
            input(
                &mut e,
                SHORT_C,
                &s(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
                1,
            );
            let a = input(
                &mut e,
                SHORT_C,
                &s(&[0x10, 0xFF, 0x8F, 0x80, 0x02, code]),
                2,
            );
            assert_eq!(sent(&a), pings, "{code:#04x}");
        }
        // Timeout: same fallback.
        let mut e = HidppEngine::new(&receiver_group(), &catalog());
        let gk = e.group_key();
        e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);
        input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
            1,
        );
        assert!(e.on_tick(1_000).is_empty());
        assert_eq!(sent(&e.on_tick(1_001)), pings);
    }

    #[test]
    fn an_id_another_program_uses_on_one_slot_stays_free_on_others() {
        let mut e = receiver_notified();
        let gk = e.group_key();
        input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x93, 0x40],
            3,
        );
        let ping = s(&[0x10, 1, 0x00, 0x1B, 0x00, 0x00, 0x5A]);
        assert_eq!(
            sent(&e.on_grant(&grant(2, &gk, Trigger::Connected), 10)),
            vec![ping.clone()]
        );
        // Another program uses 0xC with slot 2: only slot 2 avoids it.
        let other = l(&[0x11, 2, 0x00, 0x1C, 0x04, 0x02, 0x00]);
        assert!(input(&mut e, LONG_C, &other, 11).is_empty());
        e.on_tick(10 + 4_000);

        // Slot 1's late reply; its next ping moves on to 0xC all the same.
        let late = l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]);
        let a = input(&mut e, LONG_C, &late, 4_100);
        assert_eq!(a, vec![Action::Connected(gk.clone())]);
        assert_eq!(
            sent(&e.on_grant(&grant(3, &gk, Trigger::Connected), 4_101)),
            vec![sw(ping, 0x0C)]
        );
    }

    #[test]
    fn a_slot_keeps_its_own_software_ids() {
        // The receiver's slot report times out: its own id moves on, the slots' do not.
        let mut e = HidppEngine::new(&receiver_group(), &catalog());
        let gk = e.group_key();
        e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);
        input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
            1,
        );
        assert!(e.on_tick(1_000).is_empty());
        let pings = sent(&e.on_tick(1_001));
        assert_eq!(pings.len(), 6);
        assert!(pings.iter().all(|p| p[3] == 0x1B), "{pings:02X?}");
        // Slots 5 and 6 are empty; 1 to 4 stay silent: four pings given up, as many as
        // there are ids, so one shared id would be back at slot 1's given-up one.
        for slot in [5, 6] {
            input(
                &mut e,
                SHORT_C,
                &s(&[0x10, slot, 0x8F, 0x00, 0x1B, 0x08]),
                2_000,
            );
        }
        e.on_tick(1_001 + 4_000);

        // Slot 1's late reply is a link-up; its next ping carries 0xC, after its own 0xB.
        let late = l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]);
        let a = input(&mut e, LONG_C, &late, 5_100);
        assert_eq!(a, vec![Action::Connected(gk.clone())]);
        let a = e.on_grant(&grant(2, &gk, Trigger::Connected), 5_101);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x00, 0x1C, 0x00, 0x00, 0x5A])]);
        // Another copy of the late reply does not answer it.
        input(&mut e, LONG_C, &late, 5_102);
        assert!(e.in_flight.contains_key(&1));
    }

    #[test]
    fn late_slot_reply_counts_as_link_up() {
        let mut e = receiver_notified();
        let gk = e.group_key();
        input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x93, 0x40],
            3,
        );
        let a = e.on_grant(&grant(2, &gk, Trigger::Connected), 10);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x00, 0x1B, 0x00, 0x00, 0x5A])]);
        assert!(e.on_tick(10 + 4_000).is_empty(), "ping dropped quietly");

        // The mouse answers 4.5 s after the ping.
        let late = l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]);
        let a = input(&mut e, LONG_C, &late, 10 + 4_500);
        assert_eq!(a, vec![Action::Connected(gk.clone())]);
        // Already pending: a second late frame asks nothing more.
        assert!(input(&mut e, LONG_C, &late, 10 + 4_501).is_empty());

        // The ping was given up: rediscovery uses the next software id.
        let a = e.on_grant(&grant(3, &gk, Trigger::Connected), 10 + 4_502);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x00, 0x1C, 0x00, 0x00, 0x5A])]);
        run(&mut e, &script_sw(mouse_script(), 0x0C), 10 + 4_503);
        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 1, 6, 0x1C, 34, 4, 0, 0]),
            10 + 4_504,
        );
        assert!(
            matches!(a.as_slice(), [Action::Register { key, .. }] if *key == mouse_key()),
            "{a:?}"
        );

        // Registered: further late frames from the slot are ignored.
        assert!(input(&mut e, LONG_C, &late, 10 + 4_505).is_empty());
    }

    #[test]
    fn late_reply_rediscovers_a_slot_once_until_rearmed() {
        let ping = s(&[0x10, 1, 0x00, 0x1B, 0x00, 0x00, 0x5A]);
        let late = l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]);
        let mut e = receiver_notified();
        let gk = e.group_key();
        input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x93, 0x40],
            3,
        );
        assert_eq!(
            sent(&e.on_grant(&grant(2, &gk, Trigger::Connected), 10)),
            vec![ping.clone()]
        );
        e.on_tick(10 + 4_000);

        // First late reply: one rediscovery.
        let a = input(&mut e, LONG_C, &late, 4_100);
        assert_eq!(a, vec![Action::Connected(gk.clone())]);
        assert_eq!(
            sent(&e.on_grant(&grant(3, &gk, Trigger::Connected), 4_101)),
            vec![sw(ping.clone(), 0x0C)]
        );
        e.on_tick(4_101 + 4_000);

        // Its 0xC ping timed out too: a second late reply asks nothing more.
        let a = input(&mut e, LONG_C, &sw(late.clone(), 0x0C), 8_200);
        assert!(a.is_empty(), "{a:?}");

        // A real 0x41 for the slot re-arms it.
        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x93, 0x40],
            8_201,
        );
        assert_eq!(a, vec![Action::Connected(gk.clone())]);
        assert_eq!(
            sent(&e.on_grant(&grant(4, &gk, Trigger::Connected), 8_202)),
            vec![sw(ping, 0x0D)]
        );
        e.on_tick(8_202 + 4_000);
        let a = input(&mut e, LONG_C, &sw(late, 0x0D), 12_300);
        assert_eq!(a, vec![Action::Connected(gk)]);
    }

    #[test]
    fn an_earlier_given_up_pings_reply_is_a_link_up_too() {
        let mut e = receiver_notified();
        let gk = e.group_key();
        let link = [0x10, 0x01, 0x41, 0x04, 0x00, 0x93, 0x40];
        let ping = s(&[0x10, 1, 0x00, 0x1B, 0x00, 0x00, 0x5A]);
        // Slot 1 is pinged with 0xB, the ping is given up; its link comes up again and
        // the 0xC ping is given up too.
        input(&mut e, SHORT_C, &link, 3);
        assert_eq!(
            sent(&e.on_grant(&grant(2, &gk, Trigger::Connected), 10)),
            vec![ping.clone()]
        );
        e.on_tick(10 + 4_000);
        assert_eq!(
            input(&mut e, SHORT_C, &link, 4_011),
            vec![Action::Connected(gk.clone())]
        );
        assert_eq!(
            sent(&e.on_grant(&grant(3, &gk, Trigger::Connected), 4_012)),
            vec![sw(ping, 0x0C)]
        );
        e.on_tick(4_012 + 4_000);
        // Only the first ping's reply comes, late: the slot is rediscovered.
        let late = l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]);
        let a = input(&mut e, LONG_C, &late, 8_100);
        assert_eq!(a, vec![Action::Connected(gk)]);
    }

    #[test]
    fn a_given_up_lookups_late_reply_is_a_link_up() {
        let mut e = receiver_notified();
        let gk = e.group_key();
        input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x93, 0x40],
            3,
        );
        e.on_grant(&grant(2, &gk, Trigger::Connected), 10);
        // The ping is answered; the 0x0005 lookup that follows is not, and is given up.
        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]),
            11,
        );
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x00, 0x0B, 0x00, 0x05])]);
        e.on_tick(11 + 4_000);
        // A reply to another function, with another id or at another feature index is not
        // the lookup's; an error answer to it (HID++ 1.0 unknown device, HID++ 2.0 error)
        // says the device cannot be reached.
        for frame in [
            l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x00]),
            l(&[0x11, 1, 0x00, 0x0C, 0x03]),
            l(&[0x11, 1, 0x05, 0x0B, 0x03]),
            s(&[0x10, 1, 0x8F, 0x00, 0x0B, 0x08]),
            l(&[0x11, 1, 0xFF, 0x00, 0x0B, 0x05]),
        ] {
            let a = input(&mut e, LONG_C, &frame, 4_100);
            assert!(a.is_empty(), "{frame:02X?}: {a:?}");
        }
        // The lookup's own reply, late: the slot is rediscovered.
        let a = input(&mut e, LONG_C, &l(&[0x11, 1, 0x00, 0x0B, 0x03]), 4_101);
        assert_eq!(a, vec![Action::Connected(gk)]);
    }

    #[test]
    fn only_the_given_up_pings_reply_is_a_link_up() {
        let mut e = receiver_notified();
        let gk = e.group_key();
        input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x93, 0x40],
            3,
        );
        // Slot 1 is pinged with 0xB and the ping is given up.
        e.on_grant(&grant(2, &gk, Trigger::Connected), 10);
        e.on_tick(10 + 4_000);
        // A feature reply with 0xB that is no ping reply, a ping reply without our mark and
        // one with 0xC, never sent as a ping: none is the ping's late reply.
        for frame in [
            l(&[0x11, 1, 0x05, 0x1B, 0x2A]),
            l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x00]),
            l(&[0x11, 1, 0x00, 0x1C, 0x04, 0x02, 0x5A]),
        ] {
            let a = input(&mut e, LONG_C, &frame, 4_100);
            assert!(a.is_empty(), "{frame:02X?}: {a:?}");
        }
        // The ping's own reply is.
        let late = l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]);
        let a = input(&mut e, LONG_C, &late, 4_101);
        assert_eq!(a, vec![Action::Connected(gk)]);
    }

    #[test]
    fn late_frames_without_our_software_id_are_not_link_ups() {
        let mut e = receiver_notified();
        // Battery broadcast (software id 0), a reply to another program (0xF, as the
        // other HID++ client on the PRO X dongle, owner capture 2026-11-24) and one with
        // an id of ours that never went to the slot.
        for frame in [
            l(&[0x11, 1, 6, 0x00, 40, 4, 0, 0]),
            l(&[0x11, 1, 0x00, 0x1F, 0x04, 0x02, 0x5A]),
            l(&[0x11, 1, 0x00, 0x1C, 0x04, 0x02, 0x5A]),
        ] {
            let a = input(&mut e, LONG_C, &frame, 3);
            assert!(a.is_empty(), "{frame:02X?}: {a:?}");
        }
    }

    #[test]
    fn placeholder_unit_id_falls_back_to_pid_and_index() {
        let mut e = headset_off_until_read();

        let a = input(
            &mut e,
            LONG_C,
            &l(&[0x11, 0xFF, 0x06, 0x0B, 0x0E, 0xF4, 0x01]),
            2,
        );

        let [Action::Register { key, initial, .. }] = a.as_slice() else {
            panic!("{a:?}");
        };
        assert_eq!(*key, DeviceKey("logi:0ABA:255".into()));
        assert_eq!(initial.level, Some(Level::Percent(68)));
    }

    #[test]
    fn unpair_notification_unregisters_and_next_link_up_rediscovers() {
        let mut e = mouse_engine();
        let gk = e.group_key();

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x40, 0x02, 0x00, 0x00, 0x00],
            10,
        );
        assert_eq!(a, vec![Action::Unregister(mouse_key())]);

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x00, 0x00],
            11,
        );
        assert_eq!(a, vec![Action::Connected(gk.clone())]);
        let a = e.on_grant(&grant(9, &gk, Trigger::Connected), 12);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x00, 0x1B, 0x00, 0x00, 0x5A])]);
    }

    #[test]
    fn unpair_notification_drops_conversation() {
        let mut e = mouse_engine();
        e.on_grant(&grant(2, &mouse_key(), Trigger::RefreshNow), 100);

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x40, 0x02, 0x00, 0x00, 0x00],
            110,
        );

        assert_eq!(a, vec![Action::Unregister(mouse_key())]);
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn unpair_frame_on_receiver_index_keeps_arrival_conversation() {
        let mut e = HidppEngine::new(&receiver_group(), &catalog());
        let gk = e.group_key();
        e.on_grant(&grant(1, &gk, Trigger::Arrival), 0);

        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0xFF, 0x40, 0x02, 0x00, 0x00, 0x00],
            1,
        );

        assert!(a.is_empty(), "{a:?}");
        assert_eq!(e.next_deadline(), Some(1_000));
        let a = input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
            2,
        );
        assert_eq!(sent(&a), vec![notify_devices()]);
    }

    #[test]
    fn unknown_device_error_on_read_marks_asleep() {
        // Hardware: an idle Superlight behind a LIGHTSPEED receiver answers 0x08.
        let mut e = mouse_engine();
        e.on_grant(&grant(2, &mouse_key(), Trigger::RefreshNow), 100);

        let a = input(&mut e, SHORT_C, &s(&[0x10, 1, 0x8F, 6, 0x1B, 0x08]), 110);

        assert_eq!(a, vec![Action::Asleep(mouse_key())]);
        // Still known: link-up is a Connected on the device, not a rediscovery.
        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x00, 0x00],
            120,
        );
        assert_eq!(a, vec![Action::Connected(mouse_key())]);
    }

    #[test]
    fn unknown_device_error_on_hidpp10_link_up_marks_asleep() {
        let key = DeviceKey("logi:C547:1".into());
        let mut e = hidpp10_engine();
        e.on_grant(&grant(3, &key, Trigger::Connected), 100);

        let a = input(&mut e, SHORT_C, &s(&[0x10, 1, 0x8F, 0x81, 0x00, 0x08]), 110);

        assert_eq!(a, vec![Action::Asleep(key.clone())]);
        let a = input(
            &mut e,
            SHORT_C,
            &[0x10, 0x01, 0x41, 0x04, 0x00, 0x00, 0x00],
            120,
        );
        assert_eq!(a, vec![Action::Connected(key)]);
    }

    /// Receiver with a HID++ 1.0 device (register 0x0D) on index 1 and no conversation left.
    fn hidpp10_engine() -> HidppEngine {
        let mut e = receiver_pinging();
        for i in 2..=6 {
            input(&mut e, SHORT_C, &s(&[0x10, i, 0x8F, 0x00, 0x1B, 0x08]), 2);
        }
        for reply in [
            s(&[0x10, 1, 0x8F, 0x00, 0x1B, 0x01]),
            s(&[0x10, 1, 0x81, 0x00, 0x10]),
        ] {
            input(&mut e, SHORT_C, &reply, 3);
        }
        let a = input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 1, 0x81, 0x0D, 50, 0x00, 0x00]),
            4,
        );
        assert!(matches!(a.as_slice(), [Action::Register { .. }]), "{a:?}");
        assert_eq!(e.next_deadline(), None);
        e
    }

    #[test]
    fn hidpp10_register_requests_record_and_rotate_no_id() {
        let mut e = hidpp10_engine();
        let key = DeviceKey("logi:C547:1".into());
        // Only the discovery ping (a feature request) went out with an id.
        assert_eq!(e.sent_ids.get(&1), Some(&(1 << SW_ID)));
        // Say an earlier feature request to the slot was given up: 0xC is its next id.
        e.sw_ids.insert(1, 0x0C);
        let a = e.on_grant(&grant(3, &key, Trigger::Connected), 100);
        assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x81, 0x00])]);
        // The register read carries no id: 0xC never went out. It times out and is
        // retried: still no id of its own, and the slot's next id stays 0xC.
        e.on_tick(4_100);
        assert_eq!(e.sent_ids.get(&1), Some(&(1 << SW_ID)));
        assert_eq!(e.sw_id(1), 0x0C);
    }

    #[test]
    fn hidpp10_notifications_mark_no_id_foreign() {
        let mut e = hidpp10_engine();
        // 0x0D battery notification at 60 % (0x3C): byte 3 is the percent, not an id.
        let a = input(&mut e, SHORT_C, &s(&[0x10, 1, 0x0D, 0x3C, 0x00, 0x00]), 5);
        assert!(matches!(a.as_slice(), [Action::Update(_)]), "{a:?}");
        // A link notification for another slot: byte 3 is the protocol, not an id.
        input(
            &mut e,
            SHORT_C,
            &s(&[0x10, 2, 0x41, 0x0C, 0x00, 0x93, 0x40]),
            6,
        );
        assert!(e.foreign_ids.is_empty(), "{:?}", e.foreign_ids);
    }

    #[test]
    fn connected_grant_reenables_hidpp10_battery_flag() {
        let key = DeviceKey("logi:C547:1".into());
        let get = s(&[0x10, 1, 0x81, 0x00]);
        let read = s(&[0x10, 1, 0x81, 0x0D]);
        for (flags, write) in [
            (
                [0x00, 0x00, 0x00],
                Some(s(&[0x10, 1, 0x80, 0x00, 0x10, 0x00, 0x00])),
            ),
            (
                [0x01, 0x02, 0x03],
                Some(s(&[0x10, 1, 0x80, 0x00, 0x11, 0x02, 0x03])),
            ),
            ([0x10, 0x00, 0x00], None),
        ] {
            let mut e = hidpp10_engine();
            let a = e.on_grant(&grant(3, &key, Trigger::Connected), 100);
            assert_eq!(sent(&a), vec![get.clone()]);

            let a = input(
                &mut e,
                SHORT_C,
                &s(&[&[0x10, 1, 0x81, 0x00][..], &flags].concat()),
                110,
            );
            match write {
                Some(set) => {
                    assert_eq!(sent(&a), vec![set], "{flags:?}");
                    let a = input(&mut e, SHORT_C, &s(&[0x10, 1, 0x80, 0x00]), 120);
                    assert_eq!(sent(&a), vec![read.clone()], "{flags:?}");
                }
                None => assert_eq!(sent(&a), vec![read.clone()], "{flags:?}"),
            }

            let a = input(
                &mut e,
                SHORT_C,
                &s(&[0x10, 1, 0x81, 0x0D, 55, 0x00, 0x40]),
                130,
            );
            assert_eq!(
                a,
                vec![Action::Update(DeviceUpdate {
                    level: Some(Level::Percent(55)),
                    charge: Some(Charge::Charging),
                    presence: Some(Presence::Online),
                    ..update(key.clone(), Source::Query)
                })]
            );
        }
    }

    #[test]
    fn refresh_grant_on_hidpp10_device_reads_only() {
        let key = DeviceKey("logi:C547:1".into());
        for trigger in [Trigger::RefreshNow, Trigger::Resume] {
            let mut e = hidpp10_engine();
            let a = e.on_grant(&grant(3, &key, trigger), 100);
            assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x81, 0x0D])], "{trigger:?}");
        }
    }

    #[test]
    fn asleep_errors_mid_discovery_stop_asking() {
        for code in [0x04, 0x08, 0x09] {
            let mut e = receiver_pinging();
            for i in 2..=6 {
                input(&mut e, SHORT_C, &s(&[0x10, i, 0x8F, 0x00, 0x1B, 0x08]), 2);
            }
            let a = input(
                &mut e,
                LONG_C,
                &l(&[0x11, 1, 0x00, 0x1B, 0x04, 0x02, 0x5A]),
                3,
            );
            assert_eq!(sent(&a), vec![s(&[0x10, 1, 0x00, 0x0B, 0x00, 0x05])]);

            let a = input(&mut e, SHORT_C, &s(&[0x10, 1, 0x8F, 0x00, 0x0B, code]), 4);

            assert!(a.is_empty(), "{code:#04x}: {a:?}");
            assert_eq!(e.next_deadline(), None, "{code:#04x}");
        }
    }

    #[test]
    fn exhausted_grant_ends_conversation_quietly() {
        let mut e = HidppEngine::new(&receiver_group(), &catalog());
        let gk = e.group_key();
        let small = Grant {
            max_requests: 2,
            ..grant(1, &gk, Trigger::Arrival)
        };
        e.on_grant(&small, 0);
        let a = input(&mut e, SHORT_C, &s(&[0x10, 0xFF, 0x81, 0x00]), 1);
        assert_eq!(sent(&a).len(), 1);

        let a = input(&mut e, SHORT_C, &s(&[0x10, 0xFF, 0x80, 0x00]), 2);

        assert!(
            a.is_empty(),
            "no budget left for the register 0x02 write: {a:?}"
        );
        assert_eq!(e.next_deadline(), None);
    }

    #[test]
    fn pushed_events_never_send() {
        let frames = fixture_inputs();
        assert!(frames.len() > 20);
        let engines = [
            HidppEngine::new(&receiver_group(), &catalog()),
            HidppEngine::new(&headset_group(), &catalog()),
            mouse_engine(),
            headset_engine(),
        ];
        for mut e in engines {
            for (t, f) in (100..).zip(&frames) {
                let c = if f.len() == 7 { SHORT_C } else { LONG_C };
                let a = input(&mut e, c, f, t);
                assert!(sent(&a).is_empty(), "{f:02X?} -> {a:?}");
            }
            assert!(e.on_tick(1_000_000).is_empty());
        }
    }
}
