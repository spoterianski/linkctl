//! Original Insta360 Link (2e1a:4c01) AI tracking.
//!
//! Protocol evidence: XU unit 9 (INFO GUID), selector 0x02, 52-byte mode
//! payload. Byte 0 is the mode (`0x00` normal, `0x01` AI tracking; other
//! modes use `0x04` whiteboard, `0x05` overhead, `0x06` deskview), byte 1 is
//! the mode flag (`0x00` for normal and tracking). Bytes 2..51 carry device
//! state, so writes are read-modify-write and never touch them.
//!
//! While the camera applies a change it reports `0xFF` in byte 0. Writes
//! therefore poll until the register leaves that transition sentinel before
//! reporting the result.
//!
//! Link 2 / 2C / 2 Pro firmware uses a longer (60/61-byte) payload on the
//! same selector with a different write procedure; that is why
//! [`super::link2::AI_MODE_STATUS`] remains read-only and this module is
//! gated to [`Model::Link`].

use std::thread::sleep;
use std::time::Duration;

use super::link2::{self, guid, TrackingState, XU_INFO_UNIT};
use super::xu::XuControl;
use crate::camera::model::Model;
use crate::camera::v4l2::V4l2Device;
use crate::camera::Camera;
use crate::error::{Error, Result};

/// AI mode control on the original Link: unit 9, selector 0x02, 52 bytes.
pub const AI_MODE: XuControl = XuControl {
    unit: XU_INFO_UNIT,
    selector: 0x02,
    len: 52,
    name: "link1_ai_mode",
};

pub const MODE_NORMAL: u8 = 0x00;
pub const MODE_TRACKING: u8 = 0x01;
/// Reported in byte 0 while the camera applies a mode change.
pub const MODE_TRANSITION: u8 = 0xFF;

/// ~2.5 s budget for the firmware to apply a write.
const SETTLE_ATTEMPTS: u32 = 25;
const SETTLE_INTERVAL: Duration = Duration::from_millis(100);

/// Require the original Link and confirm unit 9 carries the INFO GUID.
pub fn check_unit(cam: &Camera) -> Result<()> {
    let info = cam.info();
    if info.model != Model::Link {
        return Err(Error::Vendor(format!(
            "original Link tracking protocol is only valid for the Insta360 Link (found {})",
            info.model
        )));
    }
    let desc = link2::read_descriptors(&info.usb.sysfs_path)?;
    let units = link2::parse_extension_units(&desc);
    link2::confirm_unit(&units, XU_INFO_UNIT, &guid::INFO)
}

/// Decode a mode payload. Only `0x01` means AI tracking; `0xFF` is a
/// transition and reads as disabled until it settles.
pub fn decode(payload: &[u8]) -> Result<TrackingState> {
    if payload.len() != usize::from(AI_MODE.len) {
        return Err(Error::Vendor(format!(
            "{}: payload is {} bytes, expected {}",
            AI_MODE.name,
            payload.len(),
            AI_MODE.len
        )));
    }
    let raw = payload[0];
    Ok(TrackingState {
        enabled: raw == MODE_TRACKING,
        raw,
    })
}

/// Build the mode payload for the requested state, preserving bytes 2..51.
pub fn encode(payload: &[u8], enabled: bool) -> Result<Vec<u8>> {
    if payload.len() != usize::from(AI_MODE.len) {
        return Err(Error::Vendor(format!(
            "{}: payload is {} bytes, expected {}",
            AI_MODE.name,
            payload.len(),
            AI_MODE.len
        )));
    }
    let mut next = payload.to_vec();
    next[0] = if enabled { MODE_TRACKING } else { MODE_NORMAL };
    next[1] = 0x00;
    Ok(next)
}

/// Read AI tracking state (XU 9 / 0x02). Read-only; safe while inactive.
pub fn read_tracking(dev: &V4l2Device) -> Result<TrackingState> {
    let payload = dev.xu_read(&AI_MODE)?;
    decode(&payload)
}

/// Poll the mode register until it leaves the transition sentinel.
fn read_settled(dev: &V4l2Device) -> Result<TrackingState> {
    let mut state = read_tracking(dev)?;
    for _ in 1..SETTLE_ATTEMPTS {
        if state.raw != MODE_TRANSITION {
            break;
        }
        sleep(SETTLE_INTERVAL);
        state = read_tracking(dev)?;
    }
    Ok(state)
}

/// Write AI tracking state with read-modify-write, then wait for the firmware
/// to settle and return the reported state.
pub fn write_tracking(dev: &V4l2Device, enabled: bool) -> Result<TrackingState> {
    let current = dev.xu_read(&AI_MODE)?;
    let next = encode(&current, enabled)?;
    dev.xu_write(&AI_MODE, &next)?;
    read_settled(dev)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(mode: u8, flag: u8) -> Vec<u8> {
        let mut payload = vec![0u8; 52];
        payload[0] = mode;
        payload[1] = flag;
        payload[38..46].copy_from_slice(&[0x8d, 0xff, 0xff, 0xff, 0xa9, 0xff, 0xff, 0xff]);
        payload[46..50].copy_from_slice(&[0x64, 0x00, 0x00, 0x00]);
        payload
    }

    #[test]
    fn control_matches_original_link_protocol() {
        assert_eq!((AI_MODE.unit, AI_MODE.selector, AI_MODE.len), (9, 0x02, 52));
        assert_eq!(MODE_NORMAL, 0x00);
        assert_eq!(MODE_TRACKING, 0x01);
        assert_eq!(MODE_TRANSITION, 0xff);
    }

    #[test]
    fn decode_maps_only_mode_one_to_enabled() {
        let normal = decode(&sample(0x00, 0x00)).unwrap();
        assert!(!normal.enabled);
        assert_eq!(normal.raw, 0x00);

        let tracking = decode(&sample(0x01, 0x00)).unwrap();
        assert!(tracking.enabled);
        assert_eq!(tracking.raw, 0x01);

        let transition = decode(&sample(0xff, 0x00)).unwrap();
        assert!(!transition.enabled);
        assert_eq!(transition.raw, 0xff);

        let deskview = decode(&sample(0x06, 0x10)).unwrap();
        assert!(!deskview.enabled);
        assert_eq!(deskview.raw, 0x06);
    }

    #[test]
    fn encode_preserves_device_state_bytes() {
        let current = sample(0x06, 0x10);
        let on = encode(&current, true).unwrap();
        assert_eq!(&on[..2], &[0x01, 0x00]);
        assert_eq!(&on[2..], &current[2..]);

        let from_tracking = sample(0x01, 0x00);
        let off = encode(&from_tracking, false).unwrap();
        assert_eq!(&off[..2], &[0x00, 0x00]);
        assert_eq!(&off[2..], &from_tracking[2..]);
    }

    #[test]
    fn decode_and_encode_reject_wrong_length() {
        assert!(decode(&[0u8; 51]).is_err());
        assert!(encode(&[0u8; 60], true).is_err());
    }
}
