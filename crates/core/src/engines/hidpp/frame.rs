//! HID++ request framing and reply matching.
//!
//! Report ids and error markers are the values the Linux kernel driver
//! `drivers/hid/hid-logitech-hidpp.c` uses: `REPORT_ID_HIDPP_SHORT` (0x10,
//! 7 bytes), `REPORT_ID_HIDPP_LONG` (0x11, 20 bytes), `HIDPP_ERROR` (0x8f,
//! the HID++ 1.0 error sub-id) and `HIDPP20_ERROR` (0xff, the HID++ 2.0
//! error feature index).
//!
//! Every frame is `[report_id, device_index, sub_id | feature_index,
//! address | function<<4 | software_id, params…]`. HID++ 2.0 devices echo the
//! requester's software id in the low nibble of byte 3; as Solaar does, we
//! send a non-zero id so our replies can be told apart from other software's
//! and from device notifications (which carry software id 0).
//!
//! Nothing else in a reply names its request: every root getFeature answer
//! is `[report_id, device_index, 0x00, 0x0B, feature_index…]` whichever feature was asked for. So an
//! engine moves on to the next of [`SW_IDS`] whenever it gives up on a request,
//! and a reply that comes after its request timed out cannot be taken for a
//! later one's. It skips any of them it has seen on another program's replies
//! ([`feature_sw_id`]): Windows hands every reader of a device all its reports.

use std::ops::RangeInclusive;

/// Software id of the first HID++ 2.0 request an engine sends.
pub const SW_ID: u8 = 0x0B;
/// The software ids we send with, in turn. 0x0 marks notifications and another HID++
/// client on the PRO X Wireless dongle uses 0xF (owner capture 2026-11-24).
pub const SW_IDS: RangeInclusive<u8> = SW_ID..=0x0E;

/// Whether `sw_id` (the low nibble of byte 3) is one of ours.
pub fn is_ours(sw_id: u8) -> bool {
    SW_IDS.contains(&sw_id)
}

/// The software id after `sw_id` in [`SW_IDS`], wrapping round.
pub fn next_sw_id(sw_id: u8) -> u8 {
    if sw_id >= *SW_IDS.end() || sw_id < *SW_IDS.start() {
        *SW_IDS.start()
    } else {
        sw_id + 1
    }
}
/// Short HID++ report id.
pub const SHORT: u8 = 0x10;
/// Long HID++ report id.
pub const LONG: u8 = 0x11;
/// Sub-IDs at or above this value are reserved for register accesses or errors.
pub(crate) const FIRST_REGISTER_SUB_ID: u8 = 0x80;

const SHORT_LEN: usize = 7;
const LONG_LEN: usize = 20;
const HEADER_LEN: usize = 4;
const HIDPP10_ERROR: u8 = 0x8F;
const HIDPP20_ERROR: u8 = 0xFF;

/// Builds a HID++ frame: 7 bytes for [`SHORT`], 20 for [`LONG`], with
/// `params` zero-padded or truncated to fit.
pub fn request(
    report_id: u8,
    index: u8,
    sub_or_feature: u8,
    fn_or_addr: u8,
    params: &[u8],
) -> Vec<u8> {
    debug_assert!(
        report_id == SHORT || report_id == LONG,
        "not a HID++ report id: {report_id:#04x}"
    );
    let len = if report_id == SHORT {
        SHORT_LEN
    } else {
        LONG_LEN
    };
    let params = &params[..params.len().min(len - HEADER_LEN)];
    let mut frame = Vec::with_capacity(len);
    frame.extend_from_slice(&[report_id, index, sub_or_feature, fn_or_addr]);
    frame.extend_from_slice(params);
    frame.resize(len, 0);
    frame
}

/// Builds a HID++ 2.0 feature request (`function` is 0..=15) with software id [`SW_ID`].
pub fn fap(report_id: u8, index: u8, feature_index: u8, function: u8, params: &[u8]) -> Vec<u8> {
    fap_as(report_id, index, feature_index, function, SW_ID, params)
}

/// [`fap`] with software id `sw_id`.
pub fn fap_as(
    report_id: u8,
    index: u8,
    feature_index: u8,
    function: u8,
    sw_id: u8,
    params: &[u8],
) -> Vec<u8> {
    request(
        report_id,
        index,
        feature_index,
        function_byte(function, sw_id),
        params,
    )
}

/// How a received frame relates to a request we sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply<'a> {
    /// The answer; borrows the frame from byte 4 on.
    Ok(&'a [u8]),
    /// HID++ 2.0 error code.
    Err20(u8),
    /// HID++ 1.0 error code.
    Err10(u8),
    /// Not an answer to this request.
    NotMine,
}

/// Which wire address may answer this request.
#[derive(Clone, Copy)]
pub enum ReplyAddress {
    /// Receivers and their slots must answer with the requested address.
    Exact(u8),
    /// A direct device requested at 0xFF may answer as 0xFF or 0x00.
    // Source: Solaar lib/logitech_receiver/base.py request()/ping()
    Direct,
}

impl ReplyAddress {
    fn matches(self, frame: &[u8]) -> bool {
        let &[SHORT | LONG, got, ..] = frame else {
            return false;
        };
        match self {
            Self::Exact(want) => got == want,
            Self::Direct => matches!(got, 0xFF | 0x00),
        }
    }
}

/// Classifies `frame` against a [`fap`] request with the same arguments.
pub fn match_fap(frame: &[u8], from: ReplyAddress, feature_index: u8, function: u8) -> Reply<'_> {
    match_fap_as(frame, from, feature_index, function, SW_ID)
}

/// Classifies `frame` against a [`fap_as`] request with the same arguments: a reply
/// carrying another software id is not this request's.
pub fn match_fap_as(
    frame: &[u8],
    from: ReplyAddress,
    feature_index: u8,
    function: u8,
    sw_id: u8,
) -> Reply<'_> {
    if !from.matches(frame) {
        return Reply::NotMine;
    }
    let fn_sw = function_byte(function, sw_id);
    match *frame {
        [_, _, f, fs, ..] if f == feature_index && fs == fn_sw => Reply::Ok(&frame[HEADER_LEN..]),
        [_, _, HIDPP20_ERROR, f, fs, code, ..] if f == feature_index && fs == fn_sw => {
            Reply::Err20(code)
        }
        // HID++ 1.0 devices answer a 2.0 request (e.g. the protocol ping) this way.
        [_, _, HIDPP10_ERROR, f, fs, code, ..] if f == feature_index && fs == fn_sw => {
            Reply::Err10(code)
        }
        _ => Reply::NotMine,
    }
}

/// The device index and software id of `frame` when it is a HID++ 2.0 feature report:
/// a reply, an error to a feature request or a notification (software id 0). `None` for
/// register traffic and other reports.
pub fn feature_sw_id(frame: &[u8]) -> Option<(u8, u8)> {
    match *frame {
        [SHORT | LONG, index, HIDPP20_ERROR, _, fn_sw, ..] => Some((index, fn_sw & 0x0F)),
        [SHORT | LONG, index, HIDPP10_ERROR, sub, fn_sw, ..] if sub < FIRST_REGISTER_SUB_ID => {
            Some((index, fn_sw & 0x0F))
        }
        [SHORT | LONG, index, feature_index, fn_sw, ..]
            if feature_index < FIRST_REGISTER_SUB_ID =>
        {
            Some((index, fn_sw & 0x0F))
        }
        _ => None,
    }
}

/// Classifies `frame` against a HID++ 1.0 register request.
pub fn match_register(frame: &[u8], from: ReplyAddress, sub_id: u8, address: u8) -> Reply<'_> {
    if !from.matches(frame) {
        return Reply::NotMine;
    }
    match *frame {
        [_, _, s, a, ..] if s == sub_id && a == address => Reply::Ok(&frame[HEADER_LEN..]),
        [_, _, HIDPP10_ERROR, s, a, code, ..] if s == sub_id && a == address => Reply::Err10(code),
        _ => Reply::NotMine,
    }
}

fn function_byte(function: u8, sw_id: u8) -> u8 {
    debug_assert!(function < 0x10, "HID++ function out of range: {function}");
    debug_assert!(is_ours(sw_id), "not one of our software ids: {sw_id:#x}");
    function << 4 | sw_id
}

#[cfg(test)]
mod tests {
    use super::ReplyAddress::{Direct, Exact};
    use super::*;

    fn long(head: &[u8]) -> Vec<u8> {
        let mut f = head.to_vec();
        f.resize(20, 0);
        f
    }

    #[test]
    fn fap_short_layout() {
        assert_eq!(
            fap(0x10, 0xFF, 0x00, 1, &[0, 0, 0x5A]),
            [0x10, 0xFF, 0x00, 0x1B, 0x00, 0x00, 0x5A]
        );
    }

    #[test]
    fn fap_long_layout_is_20_bytes() {
        let f = fap(0x11, 0x01, 0x05, 1, &[0x00]);
        assert_eq!(f.len(), 20);
        assert_eq!(f[3], 0x1B);
    }

    #[test]
    fn request_short_zero_pads() {
        assert_eq!(
            request(SHORT, 0xFF, 0x81, 0x07, &[0x01]),
            [0x10, 0xFF, 0x81, 0x07, 0x01, 0x00, 0x00]
        );
    }

    #[test]
    fn request_truncates_params_to_fit() {
        assert_eq!(
            request(SHORT, 0x01, 0x80, 0x02, &[1, 2, 3, 4, 5]),
            [0x10, 0x01, 0x80, 0x02, 1, 2, 3]
        );
        let f = request(LONG, 0x01, 0x05, 0x1B, &[0xAA; 30]);
        assert_eq!(f.len(), 20);
        assert_eq!(&f[4..], &[0xAA; 16]);
    }

    #[test]
    fn match_ok() {
        let f = long(&[0x11, 0x01, 0x05, 0x1B, 0x2A]);
        let Reply::Ok(params) = match_fap(&f, Exact(0x01), 0x05, 1) else {
            panic!("expected Ok");
        };
        assert_eq!(params.len(), 16);
        assert_eq!(params[0], 0x2A);
        assert!(params[1..].iter().all(|&b| b == 0));
    }

    #[test]
    fn match_foreign_sw_id_is_not_mine() {
        let f = long(&[0x11, 0x01, 0x05, 0x1D, 0x2A]);
        assert_eq!(match_fap(&f, Exact(0x01), 0x05, 1), Reply::NotMine);
    }

    #[test]
    fn match_other_device_or_feature_is_not_mine() {
        let f = long(&[0x11, 0x01, 0x05, 0x1B, 0x2A]);
        assert_eq!(match_fap(&f, Exact(0x02), 0x05, 1), Reply::NotMine);
        assert_eq!(match_fap(&f, Exact(0x01), 0x06, 1), Reply::NotMine);
        assert_eq!(match_fap(&f, Exact(0x01), 0x05, 2), Reply::NotMine);
    }

    #[test]
    fn match_unknown_report_id_is_not_mine() {
        let f = long(&[0x20, 0x01, 0x05, 0x1B, 0x2A]);
        assert_eq!(match_fap(&f, Exact(0x01), 0x05, 1), Reply::NotMine);
    }

    #[test]
    fn match_err20() {
        let f = long(&[0x11, 0x01, 0xFF, 0x05, 0x1B, 0x05]);
        assert_eq!(match_fap(&f, Exact(0x01), 0x05, 1), Reply::Err20(0x05));
    }

    #[test]
    fn match_err20_for_other_request_is_not_mine() {
        let f = long(&[0x11, 0x01, 0xFF, 0x05, 0x2B, 0x05]);
        assert_eq!(match_fap(&f, Exact(0x01), 0x05, 1), Reply::NotMine);
    }

    #[test]
    fn match_err10_on_ping() {
        let f = [0x10, 0x02, 0x8F, 0x00, 0x1B, 0x09, 0x00];
        assert_eq!(match_fap(&f, Exact(0x02), 0x00, 1), Reply::Err10(0x09));
    }

    #[test]
    fn match_error_for_other_device_is_not_mine() {
        let err20 = long(&[0x11, 0x02, 0xFF, 0x05, 0x1B, 0x05]);
        assert_eq!(match_fap(&err20, Exact(0x01), 0x05, 1), Reply::NotMine);
        let err10 = [0x10, 0x03, 0x8F, 0x00, 0x1B, 0x09, 0x00];
        assert_eq!(match_fap(&err10, Exact(0x02), 0x00, 1), Reply::NotMine);
    }

    #[test]
    fn match_register_non_hidpp_report_is_not_mine() {
        // A DJ report (id 0x20) whose bytes happen to line up.
        let dj = [0x20, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00];
        assert_eq!(match_register(&dj, Exact(0xFF), 0x81, 0x00), Reply::NotMine);
    }

    #[test]
    fn sw_ids_cycle_from_0b_to_0e() {
        let mut id = SW_ID;
        let mut seen = vec![id];
        for _ in 0..4 {
            id = next_sw_id(id);
            seen.push(id);
        }
        assert_eq!(seen, [0x0B, 0x0C, 0x0D, 0x0E, 0x0B]);
        assert!(!is_ours(0x00), "notifications");
        assert!(!is_ours(0x0F), "the other client on the PRO X dongle");
    }

    #[test]
    fn match_fap_as_wants_the_request_sw_id() {
        let late = long(&[0x11, 0xFF, 0x00, 0x0B, 0x03]);
        assert_eq!(match_fap_as(&late, Direct, 0x00, 0, 0x0C), Reply::NotMine);
        assert_eq!(
            match_fap_as(&late, Direct, 0x00, 0, 0x0B),
            Reply::Ok(&late[4..])
        );
        assert_eq!(
            fap_as(0x11, 0xFF, 0x00, 0, 0x0C, &[0x00, 0x05])[3],
            0x0C,
            "stamped"
        );
        let err = long(&[0x11, 0xFF, 0xFF, 0x06, 0x0B, 0x05]);
        assert_eq!(match_fap_as(&err, Direct, 0x06, 0, 0x0C), Reply::NotMine);
    }

    #[test]
    fn feature_sw_id_reads_replies_and_errors_only() {
        let reply = long(&[0x11, 0xFF, 0x00, 0x1C, 0x04]);
        assert_eq!(feature_sw_id(&reply), Some((0xFF, 0x0C)));
        let err20 = long(&[0x11, 0x01, 0xFF, 0x05, 0x1D, 0x05]);
        assert_eq!(feature_sw_id(&err20), Some((0x01, 0x0D)));
        let err10 = [0x10, 0x02, 0x8F, 0x00, 0x1E, 0x09, 0x00];
        assert_eq!(feature_sw_id(&err10), Some((0x02, 0x0E)));
        let notification = long(&[0x11, 0xFF, 0x06, 0x00, 0x0E, 0xB2, 0x01]);
        assert_eq!(feature_sw_id(&notification), Some((0xFF, 0x00)));
        // Register traffic and its errors carry no software id.
        assert_eq!(
            feature_sw_id(&[0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00]),
            None
        );
        assert_eq!(
            feature_sw_id(&[0x10, 0xFF, 0x8F, 0x80, 0x02, 0x03, 0x00]),
            None
        );
        assert_eq!(feature_sw_id(&long(&[0x20, 0x01, 0x05, 0x1B])), None);
    }

    #[test]
    fn match_fap_accepts_direct_device_alias() {
        // A direct (e.g. Bluetooth) device addressed as 0xFF may answer as 0x00.
        let ok = long(&[0x11, 0x00, 0x05, 0x1B, 0x2A]);
        assert_eq!(match_fap(&ok, Direct, 0x05, 1), Reply::Ok(&ok[4..]));
        let err20 = long(&[0x11, 0x00, 0xFF, 0x05, 0x1B, 0x05]);
        assert_eq!(match_fap(&err20, Direct, 0x05, 1), Reply::Err20(0x05));
        let err10 = [0x10, 0x00, 0x8F, 0x00, 0x1B, 0x09, 0x00];
        assert_eq!(match_fap(&err10, Direct, 0x00, 1), Reply::Err10(0x09));
    }

    #[test]
    fn match_register_accepts_direct_device_alias() {
        let ok = [0x10, 0x00, 0x81, 0x00, 0x00, 0x01, 0x00];
        assert_eq!(
            match_register(&ok, Direct, 0x81, 0x00),
            Reply::Ok(&[0x00, 0x01, 0x00])
        );
        let err = [0x10, 0x00, 0x8F, 0x81, 0x00, 0x02, 0x00];
        assert_eq!(match_register(&err, Direct, 0x81, 0x00), Reply::Err10(0x02));
    }

    #[test]
    fn match_short_frames_are_not_mine() {
        for len in 0..6 {
            let ok = [0x10, 0x01, 0x05, 0x1B, 0x2A, 0x00];
            let err20 = [0x11, 0x01, 0xFF, 0x05, 0x1B, 0x05];
            let err10 = [0x10, 0x01, 0x8F, 0x05, 0x1B, 0x05];
            if len < 4 {
                assert_eq!(match_fap(&ok[..len], Exact(0x01), 0x05, 1), Reply::NotMine);
            }
            assert_eq!(
                match_fap(&err20[..len], Exact(0x01), 0x05, 1),
                Reply::NotMine
            );
            assert_eq!(
                match_fap(&err10[..len], Exact(0x01), 0x05, 1),
                Reply::NotMine
            );
            assert_eq!(
                match_register(&err10[..len], Exact(0x01), 0x05, 0x1B),
                Reply::NotMine
            );
            if len < 4 {
                assert_eq!(
                    match_register(&ok[..len], Exact(0x01), 0x05, 0x1B),
                    Reply::NotMine
                );
            }
        }
    }

    #[test]
    fn match_register_ok_and_err() {
        let ok = [0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00];
        assert_eq!(
            match_register(&ok, Exact(0xFF), 0x81, 0x00),
            Reply::Ok(&[0x00, 0x01, 0x00])
        );
        let err = [0x10, 0xFF, 0x8F, 0x81, 0x00, 0x02, 0x00];
        assert_eq!(
            match_register(&err, Exact(0xFF), 0x81, 0x00),
            Reply::Err10(0x02)
        );
    }

    #[test]
    fn match_register_for_other_device_is_not_mine() {
        let ok = [0x10, 0xFF, 0x81, 0x00, 0x00, 0x01, 0x00];
        assert_eq!(match_register(&ok, Exact(0x01), 0x81, 0x00), Reply::NotMine);
        assert_eq!(match_register(&ok, Exact(0xFF), 0x81, 0x02), Reply::NotMine);
        let err = [0x10, 0xFF, 0x8F, 0x81, 0x02, 0x02, 0x00];
        assert_eq!(
            match_register(&err, Exact(0xFF), 0x81, 0x00),
            Reply::NotMine
        );
    }
}
