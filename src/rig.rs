// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2026 Adrian <adrian.eddy at gmail>

//! What a multi-camera body's pictures mean geometrically, normalised out of a
//! vendor's own calibration block into the shared descriptors.

use std::io::{ErrorKind, Read, Result, Seek, SeekFrom};
use std::ops::Range;

use serde::{Deserialize, Serialize};

pub use video_types::geometry;

use geometry::{BlendMode, Projection, ProjectionKind};

pub use crate::insta360::extra_info::OffsetState;
pub use crate::insta360::extra_info::extra_metadata::{CoolingShellAlgoDetectedState, CoolingShellSelectedState};

/// The extensions, in lower case, only 360 cameras give their files: GoPro's MAX and MAX2, Insta360's and DJI's bodies.
/// The others write their rigs into an ordinary `.mp4`, and DJI's proxies are `.lrf` whatever the camera is.
pub const EXTENSIONS: [&str; 3] = ["360", "insv", "osv"];

/// Whether `handler`, the handler name of a track, is the one a camera that can state a rig writes its telemetry under:
/// DJI's and GoPro's. The name may be padded, and start with its length as QuickTime writes one.
///
/// Such a file isn't of a 360 camera by that alone: a drone and a HERO write their tracks under the same names.
#[must_use]
pub fn is_telemetry_handler(handler: &str) -> bool {
    matches!(handler.trim_matches(|c: char| c.is_whitespace() || c.is_control()), "CAM meta" | "DJI meta" | "GoPro MET")
}

/// The most boxes [`is_stated`] looks at. The files it is for have fewer than a hundred down to their tracks' handlers.
const MAX_BOXES: usize = 1024;
/// The most bytes [`is_stated`] reads of a box. A handler has under a hundred, KanDao's `kfix` under 2 KB.
const MAX_BOX: u64 = 64 << 10;

/// Whether the file was written by a camera that can state a rig, by what a parse recognises such a file by: a DJI or
/// GoPro telemetry track ([`is_telemetry_handler`]), GoPro's own box, which a file rewrapped without that track keeps,
/// Insta360's trailer, a Vuze's boxes or a QooCam EGO's name.
///
/// It takes the end of the file and the headers of its boxes, not its samples, so a host can ask before it pays for a
/// parse: some tens of small reads, each of them a round trip from a cloud drive. `true` says that a parse may find a
/// rig, `false` that none will. An error is the stream's: a file that is no MP4, or a damaged one, states nothing. The
/// stream is left wherever the last read ended.
pub fn is_stated<T: Read + Seek>(stream: &mut T, size: u64) -> Result<bool> {
    let mut footer = [0u8; crate::insta360::MAGIC.len()];
    if size >= footer.len() as u64 {
        stream.seek(SeekFrom::Start(size - footer.len() as u64))?;
        stream.read_exact(&mut footer)?;
        if footer == crate::insta360::MAGIC {
            return Ok(true);
        }
    }
    let mut boxes_left = MAX_BOXES;
    is_stated_among(stream, 0..size, b"", &mut boxes_left)
}

/// [`is_stated`] of the boxes that fill `range`, the data of the box `parent` (of the file when it is empty).
fn is_stated_among<T: Read + Seek>(stream: &mut T, range: Range<u64>, parent: &[u8], boxes_left: &mut usize) -> Result<bool> {
    let mut at = range.start;
    let mut vuze = [false; crate::vuze::BOXES.len()];
    while *boxes_left > 0 {
        *boxes_left -= 1;
        let Some((name, data)) = box_at(stream, at..range.end)? else { break };
        at = data.end;
        let small = data.end - data.start <= MAX_BOX;
        let stated = match (parent, &name) {
            (b"", b"moov") | (b"moov", b"trak" | b"udta") => is_stated_among(stream, data, &name, boxes_left)?,
            // A track's handler is all that is asked of it, and what comes after it, its sample table, is most of its boxes
            (b"trak", b"mdia") => return is_stated_among(stream, data, &name, boxes_left),
            (b"mdia", b"hdlr") if small => {
                let handler = crate::util::read_data(stream, data.end - data.start)?;
                // After its version and flags, a predefined value, its type and 12 reserved bytes
                return Ok(handler.get(24..).is_some_and(|name| is_telemetry_handler(&String::from_utf8_lossy(name))));
            }
            (b"", b"kfix") if small => {
                crate::kandao::QoocamEgo::wrote(&crate::util::read_data(stream, data.end - data.start)?)
            }
            (b"udta", b"GPMF") => true,
            (b"udta", name) => {
                if let Some(i) = crate::vuze::BOXES.iter().position(|b| *b == name) { vuze[i] = true; }
                vuze.iter().all(|found| *found)
            }
            // The index is before the fragments, of which there can be thousands
            (b"", b"moof") => break,
            _ => false,
        };
        if stated { return Ok(true); }
    }
    Ok(false)
}

/// The box at the start of `range`, by its header alone, read at once: its name and where its data is. `None` where
/// there's no room for one, or none that fits. The stream is left at its data.
fn box_at<T: Read + Seek>(stream: &mut T, range: Range<u64>) -> Result<Option<([u8; 4], Range<u64>)>> {
    let left = range.end.saturating_sub(range.start);
    if left < 8 { return Ok(None); }
    let mut header = [0u8; 16];
    let read = left.min(16) as usize;
    stream.seek(SeekFrom::Start(range.start))?;
    match stream.read_exact(&mut header[..read]) {
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        read => read?,
    }
    let name = [header[4], header[5], header[6], header[7]];
    let (size, header_size) = match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
        // Up to the end of the box it is in
        0 => (left, 8),
        1 if read == 16 => (u64::from_be_bytes(header[8..].try_into().unwrap()), 16),
        size => (u64::from(size), 8),
    };
    if size < header_size || size > left { return Ok(None); }
    let start = range.start + header_size;
    stream.seek(SeekFrom::Start(start))?;
    Ok(Some((name, start..range.start + size)))
}

/// The other file of a rig that records a lens per file, as its camera names it, from the path of one of them
/// (separated by `/` or `\`): a GoPro Fusion's `…GFRNT/GPFR####.MP4` and `…GBACK/GPBK####.MP4` (or `GF` and `GB` of
/// a further chapter), an Insta360 body's
/// `VID_<date>_<time>_00_<seq>.insv` and `…_10_<seq>.insv`. The hint's role is the other file's.
///
/// It is the name [`CameraRig::siblings`] states once a file is read, for a host that lists the pair as one clip before
/// it reads either. A name only: an Insta360 body that writes both lenses into one file calls it `_00_` too, and has no
/// other.
#[must_use]
pub fn partner_by_name(path: &str) -> Option<SiblingHint> {
    let mut parts = path.rsplit(['/', '\\']);
    let (name, folder) = (parts.next()?, parts.next());
    crate::gopro::fusion::partner_by_name(folder, name).or_else(|| crate::insta360::rig::partner_by_name(name))
}

/// A vendor's stated frame readout as the shared descriptor's [`geometry::Readout`].
///
/// The **sign carries the direction**. That is the convention every producer of
/// this number already writes and no vendor in the corpus states separately: a
/// negative readout is a sensor read from the bottom up, a positive one from
/// the top down. A body that reads across the frame instead states its
/// direction in its own tag and does not reach here.
///
/// `None` for a body that states no readout, and for a stated zero: a global
/// shutter has no row to correct, and answering `None` costs a consumer one
/// branch where a zero would cost it a division.
#[must_use]
pub fn readout(frame_readout_time_ms: Option<f64>) -> Option<geometry::Readout> {
    let ms = frame_readout_time_ms?;
    if !ms.is_finite() || ms == 0.0 {
        return None;
    }
    Some(geometry::Readout {
        time_us: ms.abs() * 1000.0,
        direction: if ms < 0.0 { geometry::ReadoutDirection::BottomUp } else { geometry::ReadoutDirection::TopDown },
    })
}

/// A camera body's cameras and their geometry, as the file states them.
///
/// Only what the file stores, read correctly: every calibration it carries,
/// each lens's own field and the masks the file itself draws, and the facts a
/// vendor's software reads to decide how to stitch ([`vendor`](Self::vendor)).
/// What that software then decides — its blend, its masks, which calibration
/// it stitches with, an accessory's conversion — is not a fact of the file and
/// is not stated here: a lens's [`blend`](geometry::Lens::blend) is a hard cut
/// at its own field ("no vendor blend known") and its masks are the file's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraRig {
    pub brand: String,
    pub model: String,
    /// The calibration the file states for the body as it was recorded — what
    /// it is calibrated for is [`projection_kind`](Self::projection_kind).
    /// `Picture.input` indexes [`pictures`](Self::pictures).
    pub projection: Projection,
    /// Which decoded picture each `Picture.input` names, in index order.
    pub pictures: Vec<RigPicture>,
    /// Every other calibration the file ships, each labelled, in the file's
    /// own order. Empty for most cameras.
    pub variants: Vec<RigVariant>,
    /// What [`projection`](Self::projection) is calibrated for, labelled as a
    /// [`variant`](RigVariant::kind) is. DJI: the housing slot the clip's lens
    /// mode names (the lens guards', the dive case's), or with nothing on the
    /// lenses the first refined slot the file fills. `None` for a body that
    /// ships one calibration.
    #[serde(default)]
    pub projection_kind: Option<VariantKind>,
    /// How to find the other files of a multi-file rig. Hints only — resolving
    /// them touches the filesystem, which is the host's job, not a parser's.
    pub siblings: Vec<SiblingHint>,
    /// Which sibling owns the recording's audio. `None` means this file.
    /// This is a rig fact, independent of picture order and timeline ownership.
    #[serde(default)]
    pub audio_source: Option<SiblingRole>,
    /// What the file states beyond the geometry that a vendor's software reads
    /// to stitch it.
    #[serde(default)]
    pub vendor: VendorFacts,
}

/// The facts a vendor's own software stitches a clip by that are not geometry:
/// which lens each calibration was made for, how the clip was recorded, what
/// the lenses were wearing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum VendorFacts {
    /// Nothing beyond the geometry.
    #[default]
    None,
    Insta360(Insta360Facts),
    Dji(DjiFacts),
}

/// What a DJI 360 clip states beside its calibration slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DjiFacts {
    /// `StreamMeta.extri_lens_mode`: what accessory the camera recorded its
    /// lenses as wearing (`0` = none, `1` = lens guards / protectors, `2` =
    /// underwater dive case). Preserved even when the file's corresponding
    /// housing calibration slots are empty placeholders, so downstream can
    /// synthesize the dome-folded protector calibration.
    pub extri_lens_mode: i32,
}

/// What an Insta360 clip states beside its calibration strings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Insta360Facts {
    /// Each camera's lens type, as the calibration string the rig is built from
    /// states it, in camera order.
    pub lens_types: Vec<i32>,
    /// Recorded as Bullet Time (`file_group_info.type == 1`).
    pub bullet_time: bool,
    /// `ExtraMetadata.offset_states`: what the camera recorded its lenses as
    /// wearing. `None` for a value the vendor's schema does not name.
    pub offset_state: Option<OffsetState>,
    /// `ExtraMetadata.cooling_shell_selected_state`: whether the cooling shell
    /// (Thermo Grip Cover) was on, or left to the camera's detection. `None`
    /// for a value the schema does not name.
    pub cooling_shell_selected_state: Option<CoolingShellSelectedState>,
    /// `ExtraMetadata.cooling_shell_algo_state`: what that detection found.
    /// `None` for a value the schema does not name.
    pub cooling_shell_algo_state: Option<CoolingShellAlgoDetectedState>,
    /// The `[yaw, pitch, roll]` (degrees, as the calibration string stores
    /// them) this parser turned the clip's gyroscope and accelerometer into
    /// lens 0's frame by; `None` when the readings are as the body wrote them.
    ///
    /// A reader that wants the body's frame back undoes exactly these: they
    /// can't be recovered from a lens rotation, which may come from a newer
    /// calibration string and whose Euler angles have two solutions.
    pub imu_turn_ypr: Option<[f64; 3]>,
}

/// A [`CameraRig`] with no cameras — the value a tag falls back to when its
/// payload could not be parsed, which the geometry validator refuses as an
/// empty rig rather than accepting as a degenerate one.
impl Default for CameraRig {
    fn default() -> Self {
        Self {
            brand: String::new(),
            model: String::new(),
            projection: Projection::new(ProjectionKind::Rig {
                cameras: Vec::new(),
                blend: BlendMode::Feather,
                convergence_m: None,
            }),
            pictures: Vec::new(),
            variants: Vec::new(),
            projection_kind: None,
            siblings: Vec::new(),
            audio_source: None,
            vendor: VendorFacts::None,
        }
    }
}

/// Where one of a rig's pictures comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RigPicture {
    VideoTrack(u32),
    Sibling { role: SiblingRole, video_track: u32 },
}

/// Which body of a multi-file rig a file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SiblingRole {
    Front,
    Back,
    Index(u8),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RigVariant {
    pub kind: VariantKind,
    pub projection: Projection,
}

/// Why a vendor ships more than one calibration for the same body.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum VariantKind {
    /// Calibrated for subjects at this distance, in **metres**
    ConvergenceM(f64),
    /// A vendor-labelled ordinal calibration rung.
    ///
    /// `nearness` is the historical field name, retained for API/serde
    /// compatibility. It is a label, not metres or inverse distance. Neither
    /// its scale nor its direction is universal: DJI's larger labels stitch
    /// farther away. Do not compare these labels with `ConvergenceM` values.
    ConvergenceLadder { nearness: Option<f64> },
    /// Calibrated for a physical accessory or medium.
    Housing(Housing),
    /// A coarser calibration of the same body that the vendor also ships, beside a refined one.
    Unrefined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Housing {
    LensGuard,
    AboveWater,
    UnderWater,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SiblingHint {
    pub role: SiblingRole,
    pub directory: SiblingDir,
    pub file_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SiblingDir {
    /// Beside the file the hint came from.
    Same,
    /// A path relative to that file's directory.
    Relative(String),
}

#[cfg(test)]
#[path = "rig_tests.rs"]
mod tests;
