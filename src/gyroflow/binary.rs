// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2026 Adrian <adrian.eddy at gmail>
//
// Parser for the Gyroflow Protobuf telemetry container (see ./gyroflow.proto).
//

use std::io::*;
use std::sync::{ Arc, atomic::AtomicBool };

use memchr::memmem;
use prost::Message;

use crate::tags_impl::*;
use crate::*;
use crate::util::insert_tag;

use super::gyroflow_proto;
use super::gyroflow_proto_old;
use super::proto_json;
use super::gyroflow_proto::lens_data::Distortion;
use super::gyroflow_proto::eis_data::Data as EisDataInner;
use super::gyroflow_proto::gps_data::FixType as GpsFixType;
use super::gyroflow_proto::header::clip_metadata::ReadoutDirection;

#[derive(Default)]
pub struct GyroflowProtobuf {
    pub model: Option<String>,
    vendor: String,
    pub frame_readout_time: Option<f64>,
    imu_orientation: String,
    // CameraMetadata.imu_rotation (proto field 14): additional rigid rotation
    // applied to raw IMU 3-vectors AFTER the imu_orientation axis remap.
    // Stored as (w, x, y, z) Hamilton unit quaternion; None = identity.
    imu_rotation: Option<(f64, f64, f64, f64)>,
    // CameraMetadata.quats_rotation (proto field 15): rigid rotation that
    // rotates the AXIS of each fused-orientation quaternion via CONJUGATION
    // (q' = R · q · R⁻¹). Stored as (w, x, y, z); None = identity.
    quats_rotation: Option<(f64, f64, f64, f64)>,

    is_gpmd_passthrough: bool, // non-spec conformant format written by HOVERAIR

    // Parsed proto header (set on the first sample that carries one).
    // Plain header fields are read through `camera()` / `clip()` helpers
    // below — only state that requires decoding (enum, sign-packing) or
    // is refined per-frame gets its own dedicated field.
    header: Option<gyroflow_proto::Header>,

    use_legacy_schema: bool,

    readout_direction: ReadoutDirection,
    // Mirrors clip.frame_readout_time_us but is refined from per-frame
    // start/end timestamps in process_frame, so it can diverge from header.
    frame_readout_time_us: f64,

    distortion_model_name: Option<String>,
    lens_profile_emitted: bool,

    // ---- timing reference ----
    // start_timestamp_us of the very first FrameMetadata seen. Used ONLY to compute
    // the per-frame FirstFrameTimestamp jitter J_i (= start_ts/1000 −
    // info.timestamp_ms). It is deliberately NOT subtracted
    // from the IMU / quaternion sample timestamps: per the gyroflow.proto contract
    // those stay on the camera clock (the same clock as start_timestamp_us), and
    // gyroflow's contract-native gyroflow_proto::get_time_offset converts the
    // video-PTS lookup ONTO that clock via FirstFrameTimestamp − exp/2 + readout/2.
    // Rebasing the IMU axis here would shift the gyro keys by start_timestamp_us[0]
    // (≈ J_0) without a matching shift in the lookup, producing a constant
    // ~frame-jitter (tens of ms) misalignment.
    first_start_ts_us: Option<f64>,

    // Clock skew (µs) between frame.start_timestamp_us and the IMU sample clock,
    // measured and applied ONLY for GPMD passthrough (is_gpmd_passthrough): one
    // skew for the whole clip, taken at its first frame.
    ts_clock_skew_us: f64,

    // Set once the clip's first frame has been read: the frame the passthrough's
    // skew, the clip-level readout time and the lens warning are taken at. It is
    // the first frame read, not any frame starting when that one does: a frame
    // clock that doesn't move between frames (one start written for every frame)
    // would otherwise retake the skew at each of them.
    read_first_frame: bool,

    // Set when the input is the JSONL encoding of this same message stream
    // rather than an MP4 metadata track. See proto_json.rs.
    is_jsonl: bool,

    // Set when the input is a frame of a CinemaDNG sequence whose frames carry
    // the messages (see cdng/mod.rs): the path the sequence starts at.
    dng_path: Option<String>,

    // A stabilizer sample too far from its frame's start was left out (logged once).
    warned_far_stabilizer_sample: bool,
    // Lens breathing diagnostics (each logged once per stream).
    warned_far_breathing_sample: bool,
    warned_untimed_breathing_samples: bool,
    warned_invalid_breathing_scale: bool,
    warned_orphaned_in_camera_breathing: bool,
}

/// Frame rate of the encoded file — the cadence `SampleInfo::timestamp_ms` runs
/// at, and the one a muxer needs for its packet timestamps. `file_frame_rate` is
/// the muxed rate and differs from the others in VFR / high-frame-rate modes;
/// the rest are fallbacks for producers that only fill one of the three.
///
/// Public because anything that turns these messages back into a timed stream —
/// the JSONL reader below, `gyroflow_proto_inject` — has to pick the same one.
pub fn file_frame_rate(clip: Option<&gyroflow_proto::header::ClipMetadata>) -> f64 {
    match clip {
        Some(c) if c.file_frame_rate   > 0.0 => c.file_frame_rate   as f64,
        Some(c) if c.record_frame_rate > 0.0 => c.record_frame_rate as f64,
        Some(c) if c.sensor_frame_rate > 0.0 => c.sensor_frame_rate as f64,
        _ => 0.0,
    }
}

/// Maps each `FrameMetadata` onto its zero-based position in the stream — what
/// the presentation time of the encoded video is reconstructed from, both when
/// reading JSONL and when muxing the messages into an MP4.
///
/// `frame_number` is the authority when the stream numbers its frames (the proto
/// says the first frame is 1), but proto3 gives `uint32` no presence, so a `0` is
/// indistinguishable from "not set". Which source to trust is therefore decided
/// ONCE, from the first frame, and held for the whole stream: deciding per frame
/// lets a producer numbering from 0 fall back to the running count for its frame
/// 0 and then anchor `first_frame_number` on its frame 1, handing both the same
/// index. Positions are additionally forced to increase, since two frames at the
/// same presentation time read as duplicate samples here and are rejected as
/// non-monotonic DTS by a muxer.
///
/// A position ahead of the next one is a gap, frames the stream has no message
/// of, only as far as a gap can reach (`bounded`), and only when the camera
/// clock moved on by those frames too (`clocked`): one broken number would
/// otherwise size every per-frame table downstream, and, the positions being
/// forced to increase, carry every frame after it along.
#[derive(Default)]
pub struct FrameIndex {
    first_frame_number: Option<u32>,
    count: u32,
    last: Option<u32>,
    /// The clip's frames, when its length is known (`clip_frames`)
    frames: Option<u32>,
    /// A broken position was reported; one warning per stream
    reported: bool,
    /// The camera clock (`start_timestamp_us`) of the frame before
    clock_us: Option<f64>,
    /// The clock's steps from one frame to the next over the last `CLOCK_STEPS`
    /// frames that followed one another
    clock_steps: std::collections::VecDeque<f64>,
    /// A position the clock contradicts was reported; one warning per stream
    clock_reported: bool,
}
impl FrameIndex {
    /// The longest gap of a stream whose length isn't known: 16384 frames, over a
    /// minute at 240 fps. The gaps producers leave are the frames whose metadata
    /// they couldn't read, a few at a time, and a broken position taken for a gap
    /// this long costs the per-frame tables downstream (gyroflow's, a few hundred
    /// bytes a frame) a few MB at most
    const MAX_GAP: u32 = 1 << 14;

    /// The clock steps a jump is checked against: the last frames' (a variable
    /// frame rate changes the step over a clip), enough of them that one odd
    /// step is no more than one of them
    const CLOCK_STEPS: usize = 32;
    /// The steps the clock has to have made frame by frame before it can tell a
    /// gap from a broken number
    const CLOCK_STEPS_MIN: usize = 3;

    /// Numbers the frames of a clip of `frames` frames (`clip_frames`); `None`,
    /// like `default()`, when its length isn't known.
    pub fn new(frames: Option<u32>) -> Self {
        Self { frames, ..Self::default() }
    }

    pub fn index_of(&mut self, frame: &gyroflow_proto::FrameMetadata) -> u32 {
        if self.count == 0 && frame.frame_number > 0 {
            self.first_frame_number = Some(frame.frame_number);
        }
        let index = match self.first_frame_number {
            Some(first) if frame.frame_number > 0 => frame.frame_number.saturating_sub(first),
            _ => self.count,
        };
        let index = self.clocked(index.into(), frame.start_timestamp_us);
        let index = self.bounded(index).max(self.next());
        self.advance(index, index, frame.start_timestamp_us);
        self.count = self.count.saturating_add(1);
        index
    }

    /// The position of a frame its container times at `position` (an MP4
    /// sample's presentation time over the frame rate), held to the same bounds
    /// as `index_of`'s but not forced to increase: two samples at one frame's
    /// time are two messages of that frame, which the consumer reads as such,
    /// and moving the second along would move every frame after it.
    pub fn index_at(&mut self, position: u64, frame: &gyroflow_proto::FrameMetadata) -> u32 {
        let index = self.clocked(position, frame.start_timestamp_us);
        let index = self.bounded(index);
        self.advance(self.last.map_or(index, |last| last.max(index)), index, frame.start_timestamp_us);
        index
    }

    /// Moves on to the frame at `index`, `last` being the furthest position so
    /// far, and keeps the clock's step when it is one frame on from the frame
    /// before: a camera clock that doesn't move (a producer writing one time for
    /// every frame) keeps none, and gives no check.
    fn advance(&mut self, last: u32, index: u32, clock_us: f64) {
        let step = self.clock_us.map(|before| clock_us - before).filter(|step| step.is_finite() && *step > 0.0);
        if let (Some(step), Some(before)) = (step, self.last) && before.checked_add(1) == Some(index) {
            if self.clock_steps.len() == Self::CLOCK_STEPS {
                self.clock_steps.pop_front();
            }
            self.clock_steps.push_back(step);
        }
        self.last = Some(last);
        if clock_us.is_finite() {
            self.clock_us = Some(clock_us);
        }
    }

    /// `position`, unless it jumps further ahead of the frame before than the
    /// camera clock moved: the gap a jump leaves is frames that happened, and
    /// the clock (`start_timestamp_us`, the camera's own, which the proto keeps
    /// monotonic) moves on by their time as well, while a broken number or time
    /// jumps alone. The clock decides where it is shorter than the jump even at
    /// the shortest step its last frames made, with half a step to spare for
    /// jitter, so a variable frame rate is taken by the steps it makes: the
    /// frame is then as many frames on as the clock's time at their typical step.
    fn clocked(&mut self, position: u64, clock_us: f64) -> u64 {
        let (Some(last), Some(before)) = (self.last, self.clock_us) else { return position };
        let jump = position.saturating_sub(last.into());
        let elapsed = clock_us - before;
        if jump < 2 || !elapsed.is_finite() || elapsed <= 0.0 || self.clock_steps.len() < Self::CLOCK_STEPS_MIN {
            return position;
        }
        let mut steps: Vec<f64> = self.clock_steps.iter().copied().collect();
        steps.sort_by(f64::total_cmp);
        let (shortest, typical) = (steps[0], steps[steps.len() / 2]);
        if elapsed >= (jump as f64 - 0.5) * shortest {
            return position;
        }
        let frames = ((elapsed / typical).round() as u64).clamp(1, jump - 1);
        let index = u64::from(last) + frames;
        if !self.clock_reported {
            self.clock_reported = true;
            log::warn!("Gyroflow protobuf: a frame at position {position} is {jump} frames on from the frame before, while the camera clock moved {elapsed:.0} us, {frames} frame(s) at {typical:.0} us a frame: a broken number or time rather than a gap. It takes position {index}, by the clock, as does any later one like it");
        }
        index
    }

    /// The position after the last frame's. Saturating: a stream numbered up to
    /// `u32::MAX` repeats its last position rather than wrapping to the first.
    fn next(&self) -> u32 {
        self.last.map_or(0, |last| last.saturating_add(1))
    }

    /// `position`, unless it is further ahead of the next position than a gap
    /// can be: past the clip's last frame, or, without the clip's length, over
    /// more than `MAX_GAP` frames. That is a broken number or time rather than
    /// frames the stream lacks, and the frame takes the next position instead.
    fn bounded(&mut self, position: u64) -> u32 {
        let next = self.next();
        let index = u32::try_from(position).unwrap_or(u32::MAX);
        if index <= next {
            return index;
        }
        // `frames` is a count, so the bound leaves a frame of rounding past the clip's last one
        let gap_fits = match self.frames {
            Some(frames) => index <= frames,
            None => index - next <= Self::MAX_GAP,
        };
        if gap_fits {
            return index;
        }
        if !self.reported {
            self.reported = true;
            match self.frames {
                Some(frames) => log::warn!("Gyroflow protobuf: a frame at position {index} is past the clip's {frames} frames, a broken number or time rather than a gap; it takes position {next}, after the frame before it, as does any later one like it"),
                None => log::warn!("Gyroflow protobuf: a frame at position {index} would leave a gap of {} frames, longer than a gap can be ({}), a broken number or time; it takes position {next}, after the frame before it, as does any later one like it", index - next, Self::MAX_GAP),
            }
        }
        next
    }
}

/// The frames of a clip by its header: its duration at the highest of its frame
/// rates, a count whichever rate numbers the frames (a high-frame-rate clip
/// records more frames a second than its file plays). `None` when the header
/// gives no duration or no frame rate.
pub fn clip_frames(clip: Option<&gyroflow_proto::header::ClipMetadata>) -> Option<u32> {
    let clip = clip?;
    let rate = clip.file_frame_rate.max(clip.record_frame_rate).max(clip.sensor_frame_rate) as f64;
    frame_count(clip.duration_us / 1_000_000.0 * rate)
}

/// The frames of an MP4's video track: `VideoMetadata`'s duration at its frame
/// rate, which is the track's sample count over the sum of their durations
fn video_frames(video: Option<&VideoMetadata>) -> Option<u32> {
    video.and_then(|v| frame_count(v.duration_s * v.fps))
}

/// The frame rate and the frame count of an MP4's video track (the first one,
/// which `get_track_samples` describes): `VideoMetadata`'s rate, its frames
/// over the sum of their durations in the time-to-sample table (the average
/// frame rate ffmpeg reads, `avg_frame_rate`), and the frames themselves.
fn video_timing(ctx: &mp4parse::MediaContext) -> Option<(f64, u32)> {
    let track = ctx.tracks.iter().find(|t| t.track_type == mp4parse::TrackType::Video)?;
    let fps = known_rate(util::get_fps_from_track(track)?)?;
    let frames: u64 = track.stts.as_ref()?.samples.iter().map(|s| s.sample_count as u64).sum();
    Some((fps, frames.min(u32::MAX as u64) as u32))
}

/// A frame rate that can number frames: finite and positive
fn known_rate(fps: f64) -> Option<f64> {
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

fn frame_count(frames: f64) -> Option<u32> {
    let frames = frames.ceil();
    (frames.is_finite() && frames >= 1.0).then(|| frames.min(u32::MAX as f64) as u32)
}

/// Adds the tags of a message without a frame, which had no frame of its own to
/// ride along on, to `sample`'s.
fn adopt_tags(sample: &mut SampleInfo, tags: GroupedTagMap) {
    let map = sample.tag_map.get_or_insert_with(GroupedTagMap::default);
    for (group, tags) in tags {
        map.entry(group).or_default().extend(tags);
    }
}

// Hamilton quaternion vector rotation: v' = q · v · q⁻¹ for unit q.
// Expanded form avoids the intermediate pure-quaternion allocation.
#[inline]
fn rotate_vec3_by_quat(v: (f64, f64, f64), q: (f64, f64, f64, f64)) -> (f64, f64, f64) {
    let (qw, qx, qy, qz) = q;
    let (vx, vy, vz) = v;
    // v' = 2·(u·v)·u + (qw² − u·u)·v + 2·qw·(u × v),  where u = (qx, qy, qz)
    let dot_uv = qx * vx + qy * vy + qz * vz;
    let qw_sq_minus_uu = qw * qw - (qx * qx + qy * qy + qz * qz);
    let cross_x = qy * vz - qz * vy;
    let cross_y = qz * vx - qx * vz;
    let cross_z = qx * vy - qy * vx;
    (
        2.0 * dot_uv * qx + qw_sq_minus_uu * vx + 2.0 * qw * cross_x,
        2.0 * dot_uv * qy + qw_sq_minus_uu * vy + 2.0 * qw * cross_y,
        2.0 * dot_uv * qz + qw_sq_minus_uu * vz + 2.0 * qw * cross_z,
    )
}

// Hamilton quaternion product q = a · b.
#[inline]
fn quat_mul(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let (aw, ax, ay, az) = a;
    let (bw, bx, by, bz) = b;
    (
        aw * bw - ax * bx - ay * by - az * bz,
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
    )
}

// Quaternion conjugation by unit r: q' = r · q · r⁻¹  (r⁻¹ = (rw, −rx, −ry, −rz) for unit r).
#[inline]
fn conjugate_quat_by(q: (f64, f64, f64, f64), r: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let r_inv = (r.0, -r.1, -r.2, -r.3);
    quat_mul(quat_mul(r, q), r_inv)
}

// Pack readout direction into the magnitude of the readout time, matching the
// scheme gyroflow's gcsv.rs / Sony parser uses (decoded by gyro_source/mod.rs:386-402).
#[inline]
fn pack_readout_time_ms(us: f64, dir: ReadoutDirection) -> f64 {
    let ms = us / 1000.0;
    match dir {
        ReadoutDirection::TopToBottom =>  ms,
        ReadoutDirection::BottomToTop => -ms,
        ReadoutDirection::LeftToRight =>  ms + 10000.0,
        ReadoutDirection::RightToLeft => -(ms + 10000.0),
    }
}

// Apply imu_orientation axis remap to a 3-vector. Same semantics as
// tags_impl::Vector3<f64>::orient but inline so we don't allocate.
#[inline]
fn orient_vec3(v: (f64, f64, f64), io: &[u8]) -> (f64, f64, f64) {
    let map = |o: u8| -> f64 {
        match o as char {
            'X' =>  v.0, 'x' => -v.0,
            'Y' =>  v.1, 'y' => -v.1,
            'Z' =>  v.2, 'z' => -v.2,
            _ => 0.0,
        }
    };
    (map(io[0]), map(io[1]), map(io[2]))
}

impl GyroflowProtobuf {
    pub fn camera_type(&self) -> String {
        self.vendor.clone()
    }
    pub fn has_accurate_timestamps(&self) -> bool {
        !self.is_gpmd_passthrough
    }
    pub fn possible_extensions() -> Vec<&'static str> {
        vec!["mp4", "mov", "jsonl", "dng"]
    }
    pub fn frame_readout_time(&self) -> Option<f64> {
        self.frame_readout_time
    }
    pub fn normalize_imu_orientation(v: String) -> String {
        v
    }

    fn camera(&self) -> Option<&gyroflow_proto::header::CameraMetadata> {
        self.header.as_ref()?.camera.as_ref()
    }
    fn clip(&self) -> Option<&gyroflow_proto::header::ClipMetadata> {
        self.header.as_ref()?.clip.as_ref()
    }

    pub fn detect<P: AsRef<std::path::Path>>(buffer: &[u8], filepath: P, _options: &crate::InputOptions) -> Option<Self> {
        let path = filepath.as_ref().to_str().unwrap_or_default();
        let ext = crate::filesystem::get_extension(path);
        if ext == "jsonl" {
            if !Self::is_jsonl_stream(buffer) { return None; }
            return Some(Self {
                vendor: "Gyroflow".into(),
                imu_orientation: "XYZ".into(),
                is_jsonl: true,
                ..Default::default()
            });
        }
        if ext == "dng" {
            if !super::cdng::detect(buffer) { return None; }
            return Some(Self {
                vendor: "Gyroflow".into(),
                imu_orientation: "XYZ".into(),
                dng_path: Some(path.to_owned()),
                ..Default::default()
            });
        }

        if memmem::find(buffer, b"GyroflowProtobuf").is_some() {
            Some(Self {
                vendor: "Gyroflow".into(),
                imu_orientation: "XYZ".into(),
                ..Default::default()
            })
        } else {
            None
        }
    }

    /// Cheap textual probe: the buffer must open a JSON object — JSONL records
    /// are objects, so a top-level array is some other format — and mention at
    /// least one field that only this schema has, spelled either the canonical
    /// lowerCamelCase way or with the original proto name. Deliberately avoids
    /// generic names (`camera_brand`, `imu_orientation`) which also occur in
    /// gyroflow lens profiles and project files.
    fn is_jsonl_stream(buffer: &[u8]) -> bool {
        let buffer = buffer.strip_prefix(&proto_json::UTF8_BOM).unwrap_or(buffer);
        if buffer.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') { return false; }
        const MARKERS: &[&[u8]] = &[
            b"GyroflowProtobuf",
            b"startTimestampUs", b"start_timestamp_us",
            b"protocolVersion",  b"protocol_version",
            b"magicString",      b"magic_string",
            b"frameNumber",      b"frame_number",
        ];
        let probe = &buffer[..buffer.len().min(4 * 1024 * 1024)];
        MARKERS.iter().any(|m| memmem::find(probe, m).is_some())
    }

    pub fn parse<T: Read + Seek, F: Fn(f64)>(&mut self, stream: &mut T, size: u64, progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
        if self.is_jsonl {
            return self.parse_jsonl(stream, progress_cb, cancel_flag, options);
        }
        if let Some(path) = self.dng_path.clone() {
            return self.parse_dng_sequence(&path, stream, size, progress_cb, cancel_flag, options);
        }

        let mut samples = Vec::new();
        // A message that carries only the header has no frame to hang its tags on, so they ride along on the next
        // frame instead, as in the JSONL stream (and where gyroflow_proto_inject puts the header)
        let mut pending: Option<(SampleInfo, GroupedTagMap)> = None;
        // How the frames are numbered (`FrameIndex`, and the header's frame rate their times are read at), decided once,
        // at the first frame, when the header is in
        let mut numbering: Option<(FrameIndex, Option<f64>)> = None;
        // The frames of a stream whose header has no frame rate, numbered once the track is read and the video's own
        // timing known
        let mut untimed = Vec::new();

        let cancel_flag2 = cancel_flag.clone();
        let ctx = util::get_metadata_track_samples(stream, size, true, |info: SampleInfo, data: &[u8], file_position: u64, video_md: Option<&VideoMetadata>| {
            if size > 0 {
                progress_cb(file_position as f64 / size as f64);
            }
            if memmem::find(data, b"GyroflowProtobuf").is_none() {
                log::warn!("Unexpected data: {}", pretty_hex::pretty_hex(&data));
            }

            let parsed = if self.use_legacy_schema {
                match gyroflow_proto_old::Main::decode(data) {
                    Ok(old) => old.into(),
                    Err(e) => {
                        log::error!("Failed to parse legacy protobuf: {e:?}");
                        log::error!("Data: {}", pretty_hex::pretty_hex(&data));
                        return;
                    }
                }
            } else {
                match gyroflow_proto::Main::decode(data) {
                    Ok(p) => p,
                    Err(e) => {
                        match gyroflow_proto_old::Main::decode(data) {
                            Ok(old) => {
                                self.use_legacy_schema = true;
                                old.into()
                            }
                            Err(_) => {
                                log::error!("Failed to parse protobuf: {e:?}");
                                log::error!("Data: {}", pretty_hex::pretty_hex(&data));
                                return;
                            }
                        }
                    }
                }
            };

            let mut tag_map = pending.take().map(|(_, tags)| tags).unwrap_or_default();

            if let Some(ref header) = parsed.header {
                self.process_header(header, &mut tag_map, &options);
            }

            let Some(frame) = parsed.frame else {
                pending = Some((info, tag_map));
                return;
            };

            // The sample is numbered by the frame it describes, like the JSONL reader below numbers it. A message's
            // presentation time is its frame's in the video (frame index over the file frame rate, see
            // gyroflow_proto_inject), so a frame without a message is a gap in the times, not in the samples
            let (frame_index, fps) = numbering.get_or_insert_with(|| {
                (FrameIndex::new(clip_frames(self.clip()).max(video_frames(video_md))), known_rate(file_frame_rate(self.clip())))
            });
            match *fps {
                Some(fps) => samples.push(self.frame_sample(info, &frame, tag_map, frame_index, Some(fps), &options)),
                None => untimed.push((info, frame, tag_map)),
            }

            if options.probe_only {
                cancel_flag2.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }, cancel_flag)?;

        if !untimed.is_empty() {
            // Without a frame rate in the header at the first frame, a header after it may still have one; else the
            // MP4's video track has it, the rate gyroflow numbers the video's frames by, and a file without a video
            // track numbers the frames by their own numbers, as JSONL does
            let video = video_timing(&ctx);
            let fps = known_rate(file_frame_rate(self.clip())).or(video.map(|(fps, _)| fps));
            let mut frame_index = FrameIndex::new(clip_frames(self.clip()).max(video.map(|(_, frames)| frames)));
            for (info, frame, tag_map) in untimed {
                samples.push(self.frame_sample(info, &frame, tag_map, &mut frame_index, fps, &options));
            }
        }

        // A header that arrived after the last frame, or a track that is nothing but a header, never got a frame to
        // ride along on: its tags go on the last sample, or on their own when there is none
        if let Some((mut info, pending)) = pending.filter(|(_, tags)| !tags.is_empty()) {
            match samples.last_mut() {
                Some(last) => adopt_tags(last, pending),
                None => {
                    info.tag_map = Some(pending);
                    samples.push(info);
                }
            }
        }

        Ok(samples)
    }

    /// The sample of a frame's message in an MP4, numbered by the frame it describes: by its presentation time over
    /// `fps`, the frame rate its times are at, or without one by the frame's own number (`FrameIndex`)
    fn frame_sample(&mut self, mut info: SampleInfo, frame: &gyroflow_proto::FrameMetadata, mut tag_map: GroupedTagMap, frame_index: &mut FrameIndex, fps: Option<f64>, options: &crate::InputOptions) -> SampleInfo {
        info.sample_index = match fps {
            Some(fps) => {
                let position = (info.timestamp_ms * fps / 1000.0).round().max(0.0) as u64;
                let index = frame_index.index_at(position, frame);
                if u64::from(index) != position {
                    // A time no frame of the clip can have: the frame is the one after the frame before it, and has
                    // that frame's time, which FirstFrameTimestamp is taken against (process_frame)
                    info.timestamp_ms = index as f64 * 1000.0 / fps;
                }
                index
            }
            None => frame_index.index_of(frame),
        } as u64;

        if self.first_start_ts_us.is_none() {
            self.first_start_ts_us = Some(frame.start_timestamp_us);
        }
        self.process_frame(frame, &info, &mut tag_map, options);

        self.emit_lens_profile(&mut tag_map, options);

        info.tag_map = Some(tag_map);
        info
    }

    /// Reads the same message stream from its JSONL encoding (see proto_json.rs)
    /// instead of from an MP4 metadata track. Everything downstream of the
    /// decoded `Main` — header, per-frame tags, lens profile — is the shared
    /// code path; only the source of the messages and of `SampleInfo` differs.
    fn parse_jsonl<T: Read + Seek, F: Fn(f64)>(&mut self, stream: &mut T, progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
        stream.seek(SeekFrom::Start(0))?;

        let samples = self.parse_messages(proto_json::MessageReader::new(BufReader::with_capacity(256 * 1024, stream)), progress_cb, cancel_flag, options);
        if samples.is_empty() {
            log::error!("No Gyroflow protobuf frames in the JSONL stream. The file must hold one complete JSON message per line — pretty-printed JSON spanning multiple lines is not JSONL.");
        }
        Ok(samples)
    }

    /// Reads the messages of a CinemaDNG sequence's frames (see cdng/mod.rs),
    /// which are the stream, and adds each frame's raw metadata (its DNG tags
    /// and, for the SIGMA fp, its gyro record) under `FrameMetadata`.
    fn parse_dng_sequence<T: Read + Seek, F: Fn(f64)>(&mut self, path: &str, stream: &mut T, size: u64, progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
        let (messages, mut raw) = super::cdng::read_sequence(stream, size, path, |p| progress_cb(p * 0.5), &cancel_flag, options.probe_only)?;
        let mut samples = self.parse_messages(messages, |p| progress_cb(0.5 + p * 0.5), cancel_flag, options.clone());
        let frame = self.clip().map(|c| (c.frame_width, c.frame_height));
        // The samples are numbered by the frame they describe, which is the frame's position in the sequence
        for sample in &mut samples {
            if let Some(extras) = raw.remove(&(sample.sample_index as usize)) {
                let tag_map = sample.tag_map.get_or_insert_with(GroupedTagMap::default);
                // A DNG has two pictures, and a decoder shows either: Resolve the default crop, FFmpeg the whole active
                // area. The frame the messages describe is one of them; the other one is named, for a consumer whose
                // decoder shows that one to map the frame's pixel quantities onto it
                if let Some((size, origin)) = frame.and_then(|f| extras.other_picture(f)) {
                    insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::Custom("AlternativeFrameSize".into()), "Alternative frame size", u32x2, |v| format!("{}x{}", v.0, v.1), size, vec![]), &options);
                    insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::Custom("FrameOriginInAlternative".into()), "Frame origin in the alternative frame", f32x2, |v| format!("{:?}", v), origin, vec![]), &options);
                }
                insert_tag(tag_map, tag!(parsed GroupId::Custom("FrameMetadata".into()), TagId::Data, "Frame metadata", Json, |v| serde_json::to_string(v).unwrap_or_default(), extras.metadata, vec![]), &options);
            }
        }
        if samples.is_empty() {
            log::error!("No Gyroflow protobuf frames in the DNG sequence {path}");
        }
        Ok(samples)
    }

    /// Reads a stream of messages that isn't an MP4 metadata track: JSONL (see
    /// proto_json.rs) or the frames of a DNG sequence. Everything downstream of
    /// the decoded `Main` — header, per-frame tags, lens profile — is the
    /// shared code path; only the source of the messages and of `SampleInfo`
    /// differs.
    fn parse_messages<I: IntoIterator<Item = gyroflow_proto::Main>, F: Fn(f64)>(&mut self, messages: I, progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Vec<SampleInfo> {
        let mut samples = Vec::new();
        // A message that carries only the header — the natural first line of the
        // stream — has no frame to hang its tags on, so they ride along on the
        // next frame instead, exactly where the binary stream puts them.
        let mut pending_tag_map: Option<GroupedTagMap> = None;
        // Made at the first frame, once the header has told the clip's length
        let mut frame_index: Option<FrameIndex> = None;

        for parsed in messages {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) { break; }

            let mut tag_map = pending_tag_map.take().unwrap_or_default();

            if let Some(ref header) = parsed.header {
                self.process_header(header, &mut tag_map, &options);
            }

            let Some(ref frame) = parsed.frame else {
                pending_tag_map = Some(tag_map);
                continue;
            };
            if self.first_start_ts_us.is_none() {
                self.first_start_ts_us = Some(frame.start_timestamp_us);
            }

            // There is no container to take the presentation time from, so
            // reconstruct the one the encoded video will have: frame index over
            // the file frame rate. process_frame turns the difference against
            // start_timestamp_us into FirstFrameTimestamp, and gyroflow adds
            // that back onto the video timestamp to land on the camera clock —
            // so reconstructing the *ideal* PTS keeps each frame's own clock
            // jitter intact instead of averaging it away. Without a frame rate
            // in the header, fall back to the camera clock rebased to zero,
            // which stays self-consistent but assumes the clip is CFR.
            let fps = file_frame_rate(self.clip());
            let index = frame_index.get_or_insert_with(|| FrameIndex::new(clip_frames(self.clip()))).index_of(frame);
            let timestamp_ms = if fps > 0.0 {
                index as f64 * 1000.0 / fps
            } else {
                (frame.start_timestamp_us - self.first_start_ts_us.unwrap_or_default()) / 1000.0
            };

            let mut info = SampleInfo {
                // The frame's, gaps in `frame_number` included: the per-frame metadata is looked up by it
                sample_index: index as u64,
                track_index: 0,
                timestamp_ms,
                duration_ms: if fps > 0.0 { 1000.0 / fps } else { 0.0 },
                video_rotation: self.clip().map(|c| c.rotation_degrees),
                tag_map: None,
            };

            self.process_frame(frame, &info, &mut tag_map, &options);
            self.emit_lens_profile(&mut tag_map, &options);

            info.tag_map = Some(tag_map);
            samples.push(info);

            if options.probe_only { break; }

            // Nothing here knows the byte position, so drive progress off the
            // frame count the header advertises.
            let expected = self.clip().map_or(0.0, |c| c.duration_us / 1_000_000.0 * fps);
            if expected > 0.0 { progress_cb((samples.len() as f64 / expected).min(0.99)); }
        }
        progress_cb(1.0);

        // A header that arrived after the last frame — or a stream that is
        // nothing but a header — never got a frame to ride along on. Fold its
        // tags into the last sample, or emit them on their own if there is no
        // sample at all, so a probe still sees the camera and lens.
        if let Some(pending) = pending_tag_map.take().filter(|m| !m.is_empty()) {
            match samples.last_mut() {
                Some(last) => adopt_tags(last, pending),
                None => samples.push(SampleInfo { tag_map: Some(pending), ..Default::default() }),
            }
        }

        samples
    }

    /// Emits the lens profile once per clip: the header's `lens_profile` field
    /// when it has one (a gyroflow lens id, a path, or the profile JSON inline),
    /// otherwise one synthesized from the camera and clip metadata.
    fn emit_lens_profile(&mut self, tag_map: &mut GroupedTagMap, options: &crate::InputOptions) {
        if !self.lens_profile_emitted {
            let lens_profile_field = self.camera().and_then(|c| c.lens_profile.clone());
            if let Some(pref) = lens_profile_field.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if pref.starts_with('{') {
                    match serde_json::from_str::<serde_json::Value>(pref) {
                        Ok(mut profile_json) if profile_json.is_object() => {
                            if self.is_gpmd_passthrough {
                                if profile_json["sync_settings"].is_object() {
                                    profile_json["sync_settings"]["do_autosync"] = serde_json::Value::Bool(true);
                                } else {
                                    profile_json["sync_settings"] = Self::gpmd_autosync_settings();
                                }
                            }
                            insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::Data, "Lens profile", Json, |v| serde_json::to_string(v).unwrap_or_default(), profile_json, vec![]), options);
                            self.lens_profile_emitted = true;
                        }
                        Ok(_) => log::warn!("Embedded lens_profile is JSON but not an object; ignoring"),
                        Err(e) => log::warn!("Failed to parse embedded lens_profile JSON: {e}"),
                    }
                } else {
                    insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::Name, "Lens profile name", String, |v| v.to_string(), pref.to_string(), vec![]), options);
                    self.lens_profile_emitted = true;
                }
            }
        }

        // Synthesized fallback: only when the header didn't supply a profile,
        // and once we've seen the first frame's distortion variant.
        if !self.lens_profile_emitted && self.distortion_model_name.is_some() && self.camera().is_some_and(|c| !c.camera_brand.is_empty()) && self.clip().is_some() {
            if let Some(profile_json) = self.build_lens_profile_json() {
                insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::Data, "Lens profile", Json, |v| serde_json::to_string(v).unwrap_or_default(), profile_json, vec![]), options);
                self.lens_profile_emitted = true;
            }
        }
    }

    fn process_header(&mut self, header: &gyroflow_proto::Header, tag_map: &mut GroupedTagMap, options: &crate::InputOptions) {
        self.header = Some(header.clone());

        if let Some(ref cam) = header.camera {
            if let Some(ref io) = cam.imu_orientation {
                self.imu_orientation = io.clone();
            }
            // Optional rigid rotations (proto fields 14, 15) — applied to raw
            // IMU vectors and to fused-orientation quaternions respectively.
            self.imu_rotation = cam.imu_rotation.as_ref().map(|q| {
                (q.w as f64, q.x as f64, q.y as f64, q.z as f64)
            });
            self.quats_rotation = cam.quats_rotation.as_ref().map(|q| {
                (q.w as f64, q.x as f64, q.y as f64, q.z as f64)
            });

            // Vendor / model surfaces through Input::camera_type / camera_model.
            // Keep the original camera brand so CameraIdentifier and downstream
            // lens-profile lookups behave like native Sony / GoPro / etc.
            if !cam.camera_brand.is_empty() {
                self.vendor = cam.camera_brand.clone();
            }
            self.model = if cam.camera_model.is_empty() { None } else { Some(cam.camera_model.clone()) };

            insert_tag(tag_map, tag!(parsed GroupId::Default, TagId::SerialNumber, "Camera serial number", String, |v| v.to_string(), cam.camera_serial_number.clone().unwrap_or_default(), vec![]), options);

            if let Some(ref add) = cam.additional_data {
                if add.starts_with('{') {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(add) {
                        if json.as_object().is_some_and(|obj| obj.values().any(|v| v.get("format").and_then(|f| f.as_str()) == Some("gyroflow_protobuf_gpmd"))) {
                            self.is_gpmd_passthrough = true;
                        }
                        insert_tag(tag_map, tag!(parsed GroupId::Default, TagId::Metadata, "Additional metadata", Json, |v| v.to_string(), json, vec![]), options);
                    }
                }
            }

            // ImageOrientation override for IMU axis remap is applied later
            // when Gyroscope tags are written.
        }

        if let Some(ref clip) = header.clip {
            self.frame_readout_time_us = clip.frame_readout_time_us;
            self.readout_direction = ReadoutDirection::try_from(clip.frame_readout_direction).unwrap_or(ReadoutDirection::TopToBottom);
            self.frame_readout_time = Some(pack_readout_time_ms(clip.frame_readout_time_us, self.readout_direction));

            insert_tag(tag_map, tag!(parsed GroupId::Default, TagId::FrameRate, "Frame rate", f64, |v| format!("{:.3}fps", v), clip.record_frame_rate as f64, vec![]), options);

            if let Some(ref cp) = clip.color_profile {
                insert_tag(tag_map, tag!(parsed GroupId::Colors, TagId::CaptureGammaEquation, "Color profile", String, |v| v.to_string(), cp.clone(), vec![]), options);
            }
        }
    }

    fn process_frame(&mut self, frame: &gyroflow_proto::FrameMetadata, info: &SampleInfo, tag_map: &mut GroupedTagMap, options: &crate::InputOptions) {
        let first_frame = !std::mem::replace(&mut self.read_first_frame, true);
        let (sensor_w, sensor_h, raw_pp_x, raw_pp_y) = self.camera()
            .map_or((0u32, 0u32, 0u32, 0u32), |c| (c.sensor_pixel_width, c.sensor_pixel_height, c.pixel_pitch_x_nm, c.pixel_pitch_y_nm));
        // The proto requires both pitches (square-pixel sensors must set them
        // equal). Tolerate producers that emit only one by mirroring the set
        // axis into the missing one — better than emitting a half-zero pair
        // that downstream treats as zero pitch.
        let pixel_pitch_x_nm = if raw_pp_x > 0 { raw_pp_x } else { raw_pp_y };
        let pixel_pitch_y_nm = if raw_pp_y > 0 { raw_pp_y } else { raw_pp_x };
        let lens_model_str = self.camera().map(|c| c.lens_model.clone()).unwrap_or_default();
        let (frame_w, frame_h, imu_sample_rate) = self.clip()
            .map_or((0u32, 0u32, 0u32), |c| (c.frame_width, c.frame_height, c.imu_sample_rate));

        // ---- Imager group ----
        let crop_origin = (
            frame.crop_x.unwrap_or(0.0),
            frame.crop_y.unwrap_or(0.0),
        );
        let crop_size = (
            frame.crop_width.unwrap_or(sensor_w as f32),
            frame.crop_height.unwrap_or(sensor_h as f32),
        );

        if pixel_pitch_x_nm > 0 && pixel_pitch_y_nm > 0 {
            insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::PixelPitch, "Pixel pitch", u32x2, |v| format!("{:?}", v), (pixel_pitch_x_nm, pixel_pitch_y_nm), vec![]), options);
        }
        if sensor_w > 0 && sensor_h > 0 {
            insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::SensorSizePixels, "Sensor pixel size", u32x2, |v| format!("{:?}", v), (sensor_w, sensor_h), vec![]), options);
        }
        // The frame the pixel quantities (the camera matrix, the principal point) are in: the decoded video can be
        // another size (a proxy, a host's own resolution), which the consumer maps them onto
        if frame_w > 0 && frame_h > 0 {
            insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::Custom("FrameSize".into()), "Frame size", u32x2, |v| format!("{}x{}", v.0, v.1), (frame_w, frame_h), vec![]), options);
        }
        insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::CaptureAreaOrigin, "Sensor crop origin", f32x2, |v| format!("{:?}", v), crop_origin, vec![]), options);
        insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::CaptureAreaSize, "Sensor crop size", f32x2, |v| format!("{:?}", v), crop_size, vec![]), options);

        if self.is_gpmd_passthrough && first_frame {
            if let Some(first_imu_ts) = frame.imu.iter().find_map(|s| s.sample_timestamp_us) {
                self.ts_clock_skew_us = frame.start_timestamp_us - first_imu_ts;
            }
        }
        let frame_start_gyro_us = frame.start_timestamp_us - self.ts_clock_skew_us;

        // ---- Per-frame timing (see file-header rationale) ----
        // Recover Sony's RTMD per-frame jitter J_i = (camera-clock start_ts) - (video PTS).
        // The proto says start_timestamp_us is on the camera's internal clock and may
        // differ from the video track PTS by a per-frame jitter; recovering exactly J_i
        // (NOT J_i shifted by J_0) matters because sony::stab_collect feeds
        // first_frame_ts straight into stab_calc_splines' top_offset for IBIS / OIS
        // spline timing — a J_0 offset there picks DIFFERENT IBIS samples than native
        // by exactly J_0 µs and degrades rolling-shutter / IBIS stability.
        let first_frame_ts_ms = frame_start_gyro_us / 1000.0 - info.timestamp_ms;
        insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::FirstFrameTimestamp, "First frame timestamp", f64, |v| format!("{:.4} ms", v), first_frame_ts_ms, vec![]), options);

        // Effective exposure time (apply EXPOSURE PRECEDENCE from the proto).
        let exposure_time_us = self.resolve_exposure_us(frame);
        insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::ExposureTime, "Exposure time", f64, |v| format!("{:.4} ms", v), exposure_time_us / 1000.0, vec![]), options);

        // Per-frame readout time: per the proto, `end_timestamp_us - start_timestamp_us`
        // is AUTHORITATIVE for per-row interpolation. clip.frame_readout_time_us is a
        // float helper that takes lower precedence ("the two timestamp fields are
        // doubles measured directly by the camera clock and take precedence over the
        // float helper frame_readout_time_us if the two ever disagree" — proto comment
        // on FrameMetadata.end_timestamp_us). We mirror that ordering here.
        let per_frame_readout_us = (frame.end_timestamp_us - frame.start_timestamp_us).max(0.0);
        let frame_readout_us_unsigned = if per_frame_readout_us > 0.0 {
            per_frame_readout_us
        } else {
            self.frame_readout_time_us
        };
        insert_tag(tag_map, tag!(parsed GroupId::Imager, TagId::FrameReadoutTime, "Frame readout time", f64, |v| format!("{:.4} ms", v), frame_readout_us_unsigned / 1000.0, vec![]), options);

        // Promote the authoritative per-frame readout to the clip-level
        // self.frame_readout_time on the very first frame (which then surfaces via
        // input.frame_readout_time() → file_metadata.frame_readout_time, the single
        // value gyroflow's stab_calc_splines / frame_transform pipeline operates on).
        // We only do this when the proto producer either omitted clip.frame_readout_time_us
        // or when the clip-level helper looks stale (zero); the per-frame doubles are
        // measured directly by the camera clock per the proto spec and never disagree
        // with themselves the way clip-level can with per-frame.
        if first_frame && per_frame_readout_us > 0.0 {
            if self.frame_readout_time_us <= 0.0 {
                self.frame_readout_time_us = per_frame_readout_us;
                self.frame_readout_time = Some(pack_readout_time_ms(per_frame_readout_us, self.readout_direction));
            }
        }

        // ---- Per-frame Exposure / Lens scalars ----
        if let Some(iso) = frame.iso {
            insert_tag(tag_map, tag!(parsed GroupId::Exposure, TagId::ISOValue, "ISO Sensitivity", u16, |v| format!("{}", v), iso.min(u16::MAX as u32) as u16, vec![]), options);
        }
        if let (Some(num), Some(den)) = (frame.shutter_speed_numerator, frame.shutter_speed_denominator) {
            if num != 0 && den != 0 {
                insert_tag(tag_map, tag!(parsed GroupId::Exposure, TagId::ShutterSpeed, "Shutter speed", u32x2, |v| format!("{}/{}s", v.0, v.1), (num.unsigned_abs(), den.unsigned_abs()), vec![]), options);
            }
        }
        if let Some(angle) = frame.shutter_angle_degrees {
            insert_tag(tag_map, tag!(parsed GroupId::Exposure, TagId::ShutterAngle, "Shutter angle", f32, |v| format!("{:.1}°", v), angle, vec![]), options);
        }
        if let Some(wbk) = frame.white_balance_kelvin {
            insert_tag(tag_map, tag!(parsed GroupId::Colors, TagId::WhiteBalance, "White balance", u16, |v| format!("{}K", v), wbk.min(u16::MAX as u32) as u16, vec![]), options);
        }
        if let Some(tint) = frame.white_balance_tint {
            insert_tag(tag_map, tag!(parsed GroupId::Colors, TagId::Unknown(0x57425254/*WBRT*/), "White balance tint", f32, |v| format!("{:.2}", v), tint, vec![]), options);
        }
        if let Some(zoom) = frame.digital_zoom_ratio {
            // gyro_source/mod.rs:268-274 reads DJI-native DZST/DZMX tags to
            // populate FileMetadata.digital_zoom. Emit the proto's
            // digital_zoom_ratio under those same keys so the existing
            // consumer picks it up without code changes: encode `ratio` such
            // that gyroflow's formula `1.0 + (DZST/100) * (DZMX - 1)` yields
            // the desired ratio. We use DZMX = ratio and DZST = 100 so the
            // formula gives 1 + 1*(ratio − 1) = ratio. When zoom == 1.0 we
            // omit the tags so the consumer treats it as "no digital zoom".
            if zoom > 1.000001 {
                insert_tag(tag_map, tag!(parsed GroupId::Default, TagId::Unknown(0x445a5354/*DZST*/), "Digital zoom state", u32, |v| format!("{}", v), 100u32, vec![]), options);
                insert_tag(tag_map, tag!(parsed GroupId::Default, TagId::Unknown(0x445a4d58/*DZMX*/), "Digital zoom max", f32, |v| format!("{:.4}", v), zoom, vec![]), options);
            }
        }

        // ---- Lens (focal length, distortion, intrinsic) ----
        // We use the FIRST LensData entry per frame as the per-frame value.
        // Multiple entries (intra-frame zoom/focus actuator motion) are not
        // currently consumed downstream and would require time-interpolation
        // support that gyroflow's lens_params machinery does not yet expose.
        // Warn the producer (once per parse) so the dropped data isn't silent.
        if frame.lens.len() > 1 && first_frame {
            log::warn!(
                "Proto producer emitted {} LensData entries on frame 0 (intra-frame zoom / \
                 focus actuator motion). Gyroflow currently consumes only the first; \
                 per-sample interpolation is not yet wired through lens_params.",
                frame.lens.len()
            );
        }
        if let Some(lens) = frame.lens.first() {
            if let Some(fl_mm) = lens.focal_length_mm {
                insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::FocalLength, "Focal length", f32, |v| format!("{:.2} mm", v), fl_mm, vec![]), options);
            }
            if let Some(fnum) = lens.f_number {
                insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::IrisFStop, "Iris F-stop", f32, |v| format!("f/{:.1}", v), fnum, vec![]), options);
            }
            if let Some(fd) = lens.focus_distance_mm {
                // Sony's native RTMD parser emits Lens.FocusDistance in METERS
                // (sony/rtmd_tags.rs:22-23, display fmt "{:.2}m"), and gyroflow's
                // gyro_source/mod.rs:219-221 stores the tag value verbatim into
                // lens_info.focus_distance with no unit conversion. The proto
                // field is millimeters per gyroflow.proto, so divide by 1000
                // here to match Sony's native unit and keep lens_info.focus_distance
                // consistent across the native and proto-roundtrip paths.
                insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::FocusDistance, "Focus distance", f32, |v| format!("{:.2} m", v), fd / 1000.0, vec![]), options);
            }

            // Pixel focal length AND principal point come straight from the
            // intrinsic matrix (matrix is in OUTPUT pixel units per the proto
            // spec). We emit BOTH axes (f_x, f_y) and BOTH principal-point
            // components (c_x, c_y) so the downstream consumer can honor
            // non-square pixels, anamorphic squeeze, off-center crops, shift
            // lenses, and IBIS roll about the true principal point. The
            // shader / CPU kernels already consume KernelParams.f and .c as
            // 2-vectors — see gpu/stabilize_spirv/src/stabilize.rs:44.
            if lens.camera_intrinsic_matrix.len() >= 9 {
                let f_x = lens.camera_intrinsic_matrix[0];
                let f_y = lens.camera_intrinsic_matrix[4];
                let c_x = lens.camera_intrinsic_matrix[2];
                let c_y = lens.camera_intrinsic_matrix[5];
                if f_x > 0.0 && f_y > 0.0 {
                    insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::PixelFocalLength, "Pixel focal length", f32x2, |v| format!("({:.2}, {:.2}) px", v.0, v.1), (f_x, f_y), vec![]), options);
                }
                // The principal point too, centred or not: a frame's values are
                // carried on to the next frames that state none, so a centred
                // one left out would keep the previous off-centre one in force
                if c_x.is_finite() && c_y.is_finite() {
                    insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::PrincipalPoint, "Principal point", f32x2, |v| format!("({:.2}, {:.2}) px", v.0, v.1), (c_x, c_y), vec![]), options);
                }
            } else if let Some(fl_mm) = lens.focal_length_mm {
                // Derive pixel focal length from physical mm + sensor geometry
                // (matches LensProfile-side fallback for proto-style data).
                // Derive BOTH axes from their matching pixel pitch so non-
                // square-pixel sensors don't get silently squared.
                if pixel_pitch_x_nm > 0 && pixel_pitch_y_nm > 0
                    && crop_size.0 > 0.0 && crop_size.1 > 0.0
                    && frame_w > 0 && frame_h > 0
                {
                    let sensor_w_mm = (pixel_pitch_x_nm as f64 * crop_size.0 as f64) / 1.0e6;
                    let sensor_h_mm = (pixel_pitch_y_nm as f64 * crop_size.1 as f64) / 1.0e6;
                    if sensor_w_mm > 0.0 && sensor_h_mm > 0.0 {
                        let f_x = (fl_mm as f64 / sensor_w_mm) * frame_w as f64;
                        let f_y = (fl_mm as f64 / sensor_h_mm) * frame_h as f64;
                        insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::PixelFocalLength, "Pixel focal length", f32x2, |v| format!("({:.2}, {:.2}) px", v.0, v.1), (f_x as f32, f_y as f32), vec![]), options);
                    }
                }
                // No PrincipalPoint emitted in this branch — without an
                // intrinsic matrix the producer didn't claim an off-center PP.
            }

            if !lens_model_str.is_empty() {
                insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::DisplayName, "Lens name", String, |v| v.to_string(), lens_model_str.clone(), vec![]), options);
            }

            // Distortion coefficients + model-name tag for downstream pickup.
            let (model_name, coeffs) = Self::distortion_payload(lens);
            if let Some(name) = model_name {
                if self.distortion_model_name.is_none() {
                    self.distortion_model_name = Some(name.clone());
                }
                insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::DistortionModel, "Distortion model", String, |v| v.to_string(), name, vec![]), options);
            }
            if !coeffs.is_empty() {
                insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::DistortionCoefficients, "Distortion coefficients", Vec_f64, |v| format!("{:?}", v), coeffs, vec![]), options);
            }
        }

        // ---- Lens breathing (optical focus breathing & in-camera compensation) ----
        // Single valid entry → uniform per-frame TagId::FocusBreathingScale (f32),
        // even when sample_timestamp_us is set (avoids synthesizing intra-frame
        // breathing from ordinary per-frame measurements).
        // Multiple valid timed entries → TagId::FocusBreathingSamples
        // (Vec_TimeScalar_f64, frame-relative µs from frame_start_gyro_us, matching
        // IBIS/OIS timing) for per-row exposure-window integration downstream.
        // Orphaned in_camera_breathing_scale without valid optical breathing is ignored.
        const MAX_BREATHING_SAMPLE_OFFSET_US: f64 = 10_000_000.0;
        let mut invalid_breathing = 0usize;
        let valid_breathing: Vec<&gyroflow_proto::LensBreathingData> = frame.lens_breathing.iter()
            .filter(|b| {
                let ok = b.focal_scale.is_finite() && b.focal_scale > 0.0;
                if !ok { invalid_breathing += 1; }
                ok
            })
            .collect();
        if invalid_breathing > 0 && !std::mem::replace(&mut self.warned_invalid_breathing_scale, true) {
            log::warn!("Gyroflow protobuf: frame {} has {invalid_breathing} lens_breathing entry(ies) with non-positive or non-finite focal_scale, ignored (logged once)", frame.frame_number);
        }
        let mut emitted_breathing = false;
        if valid_breathing.len() == 1 {
            let scale = valid_breathing[0].focal_scale;
            insert_tag(tag_map, tag!(parsed GroupId::LensBreathing, TagId::FocusBreathingScale, "Focus breathing scale", f32, |v| format!("{v:.5}"), scale, vec![]), options);
            emitted_breathing = true;
        } else if valid_breathing.len() > 1 {
            let mut far = 0usize;
            let mut untimed = 0usize;
            let mut timed: Vec<(f64, f64)> = Vec::with_capacity(valid_breathing.len());
            for b in &valid_breathing {
                match b.sample_timestamp_us {
                    Some(t_abs_us) if t_abs_us.is_finite() => {
                        // Breathing timestamps are on the same camera clock as FrameMetadata.start_timestamp_us
                        // (not shifted by the GPMD-passthrough IMU clock skew).
                        let dt = t_abs_us - frame.start_timestamp_us;
                        if dt.abs() < MAX_BREATHING_SAMPLE_OFFSET_US {
                            timed.push((dt, b.focal_scale as f64));
                        } else {
                            far += 1;
                        }
                    }
                    _ => untimed += 1,
                }
            }
            if far > 0 && !std::mem::replace(&mut self.warned_far_breathing_sample, true) {
                log::warn!("Gyroflow protobuf: frame {} has {far} lens_breathing sample(s) more than {} s from its start, left out as broken times (logged once)", frame.frame_number, MAX_BREATHING_SAMPLE_OFFSET_US / 1e6);
            }
            if untimed > 0 && !std::mem::replace(&mut self.warned_untimed_breathing_samples, true) {
                log::warn!("Gyroflow protobuf: frame {} has {untimed} lens_breathing sample(s) without valid sample_timestamp_us in a multi-sample entry (logged once)", frame.frame_number);
            }
            if timed.len() >= 2 {
                timed.sort_by(|a, b| a.0.total_cmp(&b.0));
                let samples_vec: Vec<TimeScalar<f64>> = timed.into_iter().map(|(t, v)| TimeScalar { t, v }).collect();
                insert_tag(tag_map, tag!(parsed GroupId::LensBreathing, TagId::FocusBreathingSamples, "Focus breathing samples", Vec_TimeScalar_f64, |v| format!("{:?}", v), samples_vec, vec![]), options);
                emitted_breathing = true;
            } else {
                let fallback = timed.first().map(|(_, v)| *v as f32).unwrap_or(valid_breathing[0].focal_scale);
                insert_tag(tag_map, tag!(parsed GroupId::LensBreathing, TagId::FocusBreathingScale, "Focus breathing scale", f32, |v| format!("{v:.5}"), fallback, vec![]), options);
                emitted_breathing = true;
            }
        }
        if emitted_breathing {
            if let Some(applied) = frame.in_camera_breathing_scale.filter(|v| v.is_finite() && *v > 0.0) {
                insert_tag(tag_map, tag!(parsed GroupId::LensBreathing, TagId::InCameraBreathingScale, "In-camera breathing scale", f32, |v| format!("{v:.5}"), applied, vec![]), options);
            }
        } else if frame.in_camera_breathing_scale.is_some() && !std::mem::replace(&mut self.warned_orphaned_in_camera_breathing, true) {
            log::warn!("Gyroflow protobuf: frame {} sets in_camera_breathing_scale without valid lens_breathing data, ignored (logged once)", frame.frame_number);
        }

        // ---- Raw IMU samples → Gyroscope / Accelerometer / Magnetometer ----
        // TimeVector3.t convention for Vec_TimeVector3_f64 is SECONDS. We keep IMU
        // sample times on the CAMERA CLOCK (NO rebase) — per the gyroflow.proto
        // contract, sample_timestamp_us is on the same clock as start_timestamp_us.
        // We emit FirstFrameTimestamp + ExposureTime + FrameReadoutTime, so
        // gyroflow's contract-native gyroflow_proto::get_time_offset converts the
        // video-PTS frame lookup ONTO this camera clock via per_frame_time_offsets
        // (lookup = PTS + FirstFrameTimestamp − exp/2 + readout/2 = the camera-clock
        // frame centre of capture). The gyro keys must therefore STAY on the camera
        // clock; rebasing them to file-relative would shift the keys by
        // start_timestamp_us[0] (≈ J_0) with no matching shift in the lookup — a
        // constant ~frame-jitter (tens of ms) misalignment. See util.rs:544-560
        // (Vec_TimeVector3_f64 branch keys gyro_map by us = (t * 1000).round()).
        // For contract-compliant files has_accurate_timestamps() is true and the
        // keys are used verbatim; for GPMD passthrough it's false, so util.rs
        // rebases by the first gyro timestamp — but that is already 0 there (IMU is
        // 0-based / video-aligned), making the rebase a no-op, and autosync then
        // corrects the producer's ~0.5% timestamp drift.
        let mut gyro: Vec<TimeVector3<f64>> = Vec::with_capacity(frame.imu.len());
        let mut acc:  Vec<TimeVector3<f64>> = Vec::with_capacity(frame.imu.len());
        let mut mag:  Vec<TimeVector3<f64>> = Vec::new();

        // imu_rotation handling (proto Header.CameraMetadata.imu_rotation):
        // spec'd to be applied AFTER imu_orientation axis remap. Since util.rs's
        // normalized_imu_interpolated unconditionally applies the Orientation tag,
        // when imu_rotation is set we pre-apply both the orient remap AND the
        // rotation here, then write Orientation = "XYZ" so util.rs's later orient
        // is a no-op. (orient and rotation don't commute in general, so we can't
        // hand them to util.rs separately.)
        let apply_rotation = self.imu_rotation.is_some();
        let emit_orientation = if apply_rotation { "XYZ".to_string() } else { self.imu_orientation.clone() };
        let orient_bytes_for_prebake: Vec<u8> = if apply_rotation && self.imu_orientation.len() == 3 {
            self.imu_orientation.as_bytes().to_vec()
        } else {
            b"XYZ".to_vec()
        };

        for imu in &frame.imu {
            // Per the proto, sample_timestamp_us is required for multi-sample entries.
            // When omitted we fall back to start_timestamp_us so a degenerate
            // single-sample-per-frame stream still places the sample at frame start.
            let t_abs_us = imu.sample_timestamp_us.unwrap_or(frame_start_gyro_us);
            let t_seconds = t_abs_us / 1.0e6;

            let (mut gx, mut gy, mut gz) = (imu.gyroscope_x as f64, imu.gyroscope_y as f64, imu.gyroscope_z as f64);
            let (mut ax, mut ay, mut az) = (imu.accelerometer_x as f64, imu.accelerometer_y as f64, imu.accelerometer_z as f64);
            if apply_rotation {
                // orient → rotation, per spec.
                let g_o = orient_vec3((gx, gy, gz), &orient_bytes_for_prebake);
                let a_o = orient_vec3((ax, ay, az), &orient_bytes_for_prebake);
                let g_r = rotate_vec3_by_quat(g_o, self.imu_rotation.unwrap());
                let a_r = rotate_vec3_by_quat(a_o, self.imu_rotation.unwrap());
                gx = g_r.0; gy = g_r.1; gz = g_r.2;
                ax = a_r.0; ay = a_r.1; az = a_r.2;
            }

            gyro.push(TimeVector3 { t: t_seconds, x: gx, y: gy, z: gz });
            acc.push(TimeVector3 { t: t_seconds, x: ax, y: ay, z: az });
            if let (Some(mx), Some(my), Some(mz)) = (imu.magnetometer_x, imu.magnetometer_y, imu.magnetometer_z) {
                let (mut mx, mut my, mut mz) = (mx as f64, my as f64, mz as f64);
                if apply_rotation {
                    let m_o = orient_vec3((mx, my, mz), &orient_bytes_for_prebake);
                    let m_r = rotate_vec3_by_quat(m_o, self.imu_rotation.unwrap());
                    mx = m_r.0; my = m_r.1; mz = m_r.2;
                }
                mag.push(TimeVector3 { t: t_seconds, x: mx, y: my, z: mz });
            }
        }

        if !gyro.is_empty() {
            // Unit is deg/s per the proto contract, except for GPMD-passthrough
            // producers that keep GoPro's native rad/s (see is_gpmd_passthrough).
            let gyro_unit = if self.is_gpmd_passthrough { "rad/s" } else { "deg/s" };
            insert_tag(tag_map, tag!(parsed GroupId::Gyroscope,     TagId::Data,        "Gyroscope data",     Vec_TimeVector3_f64, |v| format!("{:?}", v), gyro, vec![]), options);
            insert_tag(tag_map, tag!(parsed GroupId::Gyroscope,     TagId::Unit,        "Gyroscope unit",     String,              |v| v.to_string(),     gyro_unit.into(), vec![]), options);
            insert_tag(tag_map, tag!(parsed GroupId::Gyroscope,     TagId::Orientation, "IMU orientation",    String,              |v| v.to_string(),     emit_orientation.clone(), vec![]), options);
            // Frequency = gyro sample rate (Hz). Still required by gyroflow's
            // sony::stab_collect (it reads Gyroscope.Frequency for the IBIS/OIS
            // spline timebase). We do NOT emit Gyroscope.TimeOffset: the proto
            // timing path is gyroflow's gyroflow_proto::get_time_offset, which is
            // contract-native and reads no TimeOffset; the only consumer that ever
            // read it (sony::get_time_offset) is no longer invoked for this format.
            if imu_sample_rate > 0 {
                insert_tag(tag_map,
                    tag!(parsed GroupId::Gyroscope, TagId::Frequency, "Gyroscope frequency", i32,
                         |v| format!("{} Hz", v), imu_sample_rate as i32, vec![]),
                    options);
            }
        }
        if !acc.is_empty() {
            insert_tag(tag_map, tag!(parsed GroupId::Accelerometer, TagId::Data,        "Accelerometer data", Vec_TimeVector3_f64, |v| format!("{:?}", v), acc, vec![]), options);
            insert_tag(tag_map, tag!(parsed GroupId::Accelerometer, TagId::Unit,        "Accelerometer unit", String,              |v| v.to_string(),     "m/s²".into(), vec![]), options);
            insert_tag(tag_map, tag!(parsed GroupId::Accelerometer, TagId::Orientation, "IMU orientation",    String,              |v| v.to_string(),     emit_orientation.clone(), vec![]), options);
            if imu_sample_rate > 0 {
                insert_tag(tag_map, tag!(parsed GroupId::Accelerometer, TagId::Frequency, "Accelerometer frequency", i32, |v| format!("{} Hz", v), imu_sample_rate as i32, vec![]), options);
            }
        }
        if !mag.is_empty() {
            insert_tag(tag_map, tag!(parsed GroupId::Magnetometer, TagId::Data,        "Magnetometer data",  Vec_TimeVector3_f64, |v| format!("{:?}", v), mag, vec![]), options);
            insert_tag(tag_map, tag!(parsed GroupId::Magnetometer, TagId::Unit,        "Magnetometer unit",  String,              |v| v.to_string(),     "µT".into(), vec![]), options);
            insert_tag(tag_map, tag!(parsed GroupId::Magnetometer, TagId::Orientation, "IMU orientation",    String,              |v| v.to_string(),     emit_orientation.clone(), vec![]), options);
        }

        // ---- Quaternions (fused orientation) ----
        // TimeQuaternion.t is MILLISECONDS; gyro_source/mod.rs:177 does
        // (v.t * 1000.0) → us key. Like raw IMU above, we keep the camera-clock
        // origin (no rebase) so quat keys stay on the same axis as gyro_map keys
        // and the get_time_offset-converted lookup lands on them.
        if !frame.quaternions.is_empty() {
            let quats: Vec<TimeQuaternion<f64>> = frame.quaternions.iter().filter_map(|q| {
                let qu = q.quat.as_ref()?;
                let t_abs_us = q.sample_timestamp_us.unwrap_or(frame_start_gyro_us);
                let t_ms = t_abs_us / 1000.0;
                let mut q_tuple = (qu.w as f64, qu.x as f64, qu.y as f64, qu.z as f64);
                // quats_rotation: per the proto spec, applied to each fused-orientation
                // quaternion via CONJUGATION (q' = R · q · R⁻¹) — rotates the axis of
                // each rotation by R while preserving the angle, effectively
                // re-expressing the same physical orientation in a rotated frame.
                if let Some(r) = self.quats_rotation {
                    q_tuple = conjugate_quat_by(q_tuple, r);
                }
                Some(TimeQuaternion {
                    t: t_ms,
                    v: Quaternion { w: q_tuple.0, x: q_tuple.1, y: q_tuple.2, z: q_tuple.3 },
                })
            }).collect();
            if !quats.is_empty() {
                insert_tag(tag_map, tag!(parsed GroupId::Quaternion, TagId::Data, "Quaternion data", Vec_TimeQuaternion_f64, |v| format!("{:?}", v), quats, vec![]), options);
            }
        }

        // ---- IBIS (in-body image stabilization) ----
        // gyroflow's sony::stab_collect expects:
        //   * IBIS.Data  : Vec<TimeVector3<i32>>  with t in microseconds, FRAME-RELATIVE:
        //                  from the readout of the frame's first row, which is on the
        //                  camera clock FirstFrameTimestamp after the message's time in
        //                  the video. gyroflow puts every sample back on the camera clock
        //                  and takes each frame's samples by their times (it times a
        //                  Gyroflow protobuf's stabilizer by its picture, see
        //                  sony::ISTemp::picture_timed). x/y are nanometers (image
        //                  displacement, signs already +X right / +Y down per the proto's
        //                  UNIFIED STABILIZER SIGN CONVENTION).
        //   * IBIS.Data2 : Vec<TimeVector3<i32>> aligned 1:1 with Data,
        //                  z = roll_angle_milli_degrees (gyroflow does s.z / 1000.0 to
        //                  reach degrees in frame_transform.rs).
        //
        // Every sample a message carries is passed on, whichever frame its time is in:
        // the samples before the frame's first row's readout (the proto asks them to
        // cover the rows' exposure middles, which start half an exposure before it,
        // plus a guard sample or two on each side), and the guard samples it repeats
        // from the messages around it (gyroflow takes each time once). A sample more than
        // MAX_STABILIZER_SAMPLE_OFFSET_US from its frame's start has a broken time and
        // is left out. A sample without a time (a single one, for the whole frame) is
        // timed at the frame's middle row's exposure middle: between such samples the
        // rows read the positions in between, as with a steady motion.
        // The IBIS roll's pivot in the proto is the principal point in sensor coords;
        // gyroflow's existing kernel pivots about (cx, cy) of the OUTPUT image. For
        // typical sensors with the principal point at the sensor center this matches.
        const MAX_STABILIZER_SAMPLE_OFFSET_US: f64 = 10_000_000.0;
        let untimed_us = frame_start_gyro_us + frame_readout_us_unsigned / 2.0 - exposure_time_us / 2.0;
        let mut far = 0usize;
        let mut near_frame = |dt: f64| {
            let near = dt.abs() < MAX_STABILIZER_SAMPLE_OFFSET_US;
            if !near { far += 1; }
            near
        };
        if !frame.ibis.is_empty() {
            let mut shifts:  Vec<TimeVector3<i32>> = Vec::with_capacity(frame.ibis.len());
            let mut angles:  Vec<TimeVector3<i32>> = Vec::with_capacity(frame.ibis.len());
            let mut combined: Vec<(f64, &gyroflow_proto::IbisData)> = frame.ibis.iter()
                .map(|s| (s.sample_timestamp_us.unwrap_or(untimed_us), s))
                .collect();
            combined.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            for (t_abs_us, s) in combined {
                let dt = t_abs_us - frame_start_gyro_us;
                if !near_frame(dt) { continue; }
                let t_rel_us = dt.round() as i32;
                // SIGN FLIP: the proto's UNIFIED STABILIZER SIGN CONVENTION reports IBIS
                // shift as IMAGE-CONTENT displacement (= negative of the sensor's mechanical
                // displacement). gyroflow's existing IBIS pipeline (sony::stab_collect →
                // frame_transform.rs → opencl_undistort.cl) carries Sony's NATIVE sensor-
                // displacement sign and the shader does `uv - matrix[9]`. To make that
                // pipeline yield the proto-spec'd `uv + image_disp` result, we flip here.
                shifts.push(TimeVector3 {
                    t: t_rel_us,
                    x: (-s.shift_x_nm).round() as i32,
                    y: (-s.shift_y_nm).round() as i32,
                    z: 0,
                });
                angles.push(TimeVector3 {
                    t: t_rel_us,
                    x: 0,
                    y: 0,
                    z: (s.roll_angle_degrees * 1000.0).round() as i32,
                });
            }
            if !shifts.is_empty() {
                insert_tag(tag_map, tag!(parsed GroupId::IBIS, TagId::Data, "IBIS shift table", Vec_TimeVector3_i32, |v| format!("{:?}", v), shifts, vec![]), options);
                insert_tag(tag_map, tag!(parsed GroupId::IBIS, TagId::Data2, "IBIS angle table", Vec_TimeVector3_i32, |v| format!("{:?}", v), angles, vec![]), options);
            }
        }

        // ---- Lens OIS ----
        // gyroflow's sony::stab_collect expects LensOSS.Data : Vec<TimeVector3<i32>>
        // with t in microseconds (frame-relative, from the readout of the frame's first
        // row; every sample passed on, as for IBIS above) and x/y in nanometers (image
        // displacement). The proto's signs already match (+X right / +Y down).
        if !frame.ois.is_empty() {
            let mut combined: Vec<(f64, &gyroflow_proto::LensOisData)> = frame.ois.iter()
                .map(|s| (s.sample_timestamp_us.unwrap_or(untimed_us), s))
                .collect();
            combined.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut shifts: Vec<TimeVector3<i32>> = Vec::with_capacity(combined.len());
            for (t_abs_us, s) in combined {
                let dt = t_abs_us - frame_start_gyro_us;
                if !near_frame(dt) { continue; }
                shifts.push(TimeVector3 {
                    t: dt.round() as i32,
                    x: s.shift_x_nm.round() as i32,
                    y: s.shift_y_nm.round() as i32,
                    z: 0,
                });
            }
            if !shifts.is_empty() {
                insert_tag(tag_map, tag!(parsed GroupId::LensOSS, TagId::Data, "Lens OSS shift table", Vec_TimeVector3_i32, |v| format!("{:?}", v), shifts, vec![]), options);
            }
        }
        if far > 0 && !std::mem::replace(&mut self.warned_far_stabilizer_sample, true) {
            log::warn!("Gyroflow protobuf: frame {} has {far} IBIS / OIS sample(s) more than {} s from its start, left out as broken times (logged once)", frame.frame_number, MAX_STABILIZER_SAMPLE_OFFSET_US / 1e6);
        }

        // ---- EIS (in-camera applied transform) ----
        // * `mesh_warp` → gyroflow's MeshCorrection group + Sony-shaped JSON
        //   (see sony::get_mesh_correction in gyroflow/src/core/gyro_source/sony.rs).
        // * `quaternion` → GroupId::ImageOrientation in the GoPro IORI shape
        //   (Vec<Quaternion<i16>> + scale 32767). gyroflow consumes this in
        //   gyro_source/mod.rs:290-302 and then zips it 1:1 with QuaternionData
        //   (mod.rs:336-338) to build `image_orientations` and to re-express
        //   gravity in the encoded-image frame (mod.rs:347-349).
        //
        //   CADENCE NOTE: gyroflow's zip is by INDEX, not timestamp — the
        //   consumer assumes the EIS quaternion stream and QuaternionData stream
        //   share a sample-for-sample cadence (just like GoPro CORI/IORI). A
        //   producer that wants this path must emit one EIS quaternion per
        //   QuaternionData sample. If counts don't match, only the prefix is
        //   used (mod.rs:336-338 zips the shorter); we let the consumer enforce.
        // * `matrix_4x4` → no grounded gyroflow consumer yet; ignored.
        // * FocalPlaneDistortion is intentionally absent from the proto per spec.
        let mut eis_quat_i16: Vec<Quaternion<i16>> = Vec::new();
        for eis in &frame.eis {
            match eis.data.as_ref() {
                Some(EisDataInner::MeshWarp(mesh)) => {
                    if let Some(json) = self.build_mesh_correction_json(mesh) {
                        insert_tag(tag_map, tag!(parsed GroupId::Custom("MeshCorrection".into()), TagId::Enabled, "MeshCorrection enabled", bool, |v| format!("{}", v), true, vec![]), options);
                        insert_tag(tag_map, tag!(parsed GroupId::Custom("MeshCorrection".into()), TagId::Data, "MeshCorrection mesh", Json, |v| v.to_string(), json, vec![]), options);
                    }
                }
                Some(EisDataInner::Quaternion(q)) => {
                    // Quantize float quaternion → i16 with scale 32767 (the same
                    // scale GoPro emits and gyroflow defaults to at mod.rs:291).
                    // gyroflow does `i16 as f64 / scale` with no sign flips on
                    // this read path (see mod.rs:294-300), so a clean Hamilton
                    // quaternion round-trips with no axis remap.
                    let s = 32767.0f32;
                    eis_quat_i16.push(Quaternion {
                        w: (q.w.clamp(-1.0, 1.0) * s).round() as i16,
                        x: (q.x.clamp(-1.0, 1.0) * s).round() as i16,
                        y: (q.y.clamp(-1.0, 1.0) * s).round() as i16,
                        z: (q.z.clamp(-1.0, 1.0) * s).round() as i16,
                    });
                }
                Some(EisDataInner::Matrix4x4(_)) | None => {
                    // No grounded gyroflow consumer for matrix_4x4.
                }
            }
        }
        if !eis_quat_i16.is_empty() {
            insert_tag(tag_map, tag!(parsed GroupId::ImageOrientation, TagId::Data, "Image orientation", Vec_Quaternioni16, |v| format!("{:?}", v), eis_quat_i16, vec![]), options);
            insert_tag(tag_map, tag!(parsed GroupId::ImageOrientation, TagId::Scale, "Image orientation scale", i16, |v| format!("{}", v), 32767i16, vec![]), options);
        }

        // ---- GPS / GNSS samples ----
        // Map per-frame proto::GpsData entries into telemetry-parser's canonical
        // GpsData struct (km/h, degrees, meters — see tags_impl.rs:352) and emit
        // them under GroupId::GPS / TagId::Data as Vec_GpsData, matching what the
        // GoPro (klv.rs:190), Insta360 (record.rs:206), and CAMM (mod.rs:176)
        // parsers produce. This keeps downstream consumers (telemetry export,
        // map overlays in dependent tools) working through the same code path
        // regardless of source format.
        //
        // UNIT CONVERSIONS:
        //   * speed:    proto m/s → tag km/h  (×3.6 — the canonical tag unit)
        //   * altitude: proto meters         → tag meters    (no conversion)
        //   * track:    proto degrees        → tag degrees   (no conversion)
        //
        // is_acquired RESOLUTION: trust the proto bool, but also treat any
        // fix_type ∈ {Fix2D, Fix3D, RTK} as acquired — matches the proto's
        // "consumers MAY treat fix_type as implying is_acquired" allowance and
        // means a producer that only sets fix_type still yields acquired samples
        // downstream.
        //
        // TIMESTAMP RESOLUTION: prefer unix_timestamp_s (absolute UTC seconds)
        // when set — that's what the existing GpsData.unix_timestamp field is
        // documented as. Fall back to sample_timestamp_us / 1e6 (camera-clock
        // seconds) so producers that only have camera-clock alignment still
        // emit a usable monotonic timeline; consumers that need wall-clock can
        // detect this by noting unrealistically small values (≪ 1e9).
        if !frame.gps.is_empty() {
            let mut gps_vec: Vec<GpsData> = Vec::with_capacity(frame.gps.len());
            for g in &frame.gps {
                let fix_type = g.fix_type.and_then(|n| GpsFixType::try_from(n).ok());
                let acquired = g.is_acquired
                    || matches!(fix_type, Some(GpsFixType::Fix2D | GpsFixType::Fix3D | GpsFixType::Rtk));
                let unix_timestamp = g.unix_timestamp_s
                    .or_else(|| g.sample_timestamp_us.map(|us| us / 1.0e6))
                    .unwrap_or(0.0);
                // Prefer the explicit (speed, track) pair when present. When only
                // the ENU velocity decomposition is provided (CAMM type-6 native
                // form), derive speed and track per the self-consistency formula
                // in the proto's GPSData docs so the canonical GpsData stays
                // populated regardless of which representation the producer used.
                let (speed_kmh, track_deg) = match (g.speed_mps, g.track_degrees) {
                    (Some(s), Some(t)) => (s as f64 * 3.6, t as f64),
                    (Some(s), None) => {
                        let track = match (g.velocity_east_mps, g.velocity_north_mps) {
                            (Some(ve), Some(vn)) if ve != 0.0 || vn != 0.0 => {
                                let mut t = (ve as f64).atan2(vn as f64).to_degrees();
                                if t < 0.0 { t += 360.0; }
                                t
                            }
                            _ => 0.0,
                        };
                        (s as f64 * 3.6, track)
                    }
                    (None, _) => {
                        match (g.velocity_east_mps, g.velocity_north_mps) {
                            (Some(ve), Some(vn)) => {
                                let speed_mps = ((ve as f64).powi(2) + (vn as f64).powi(2)).sqrt();
                                let track = if ve != 0.0 || vn != 0.0 {
                                    let mut t = (ve as f64).atan2(vn as f64).to_degrees();
                                    if t < 0.0 { t += 360.0; }
                                    t
                                } else {
                                    g.track_degrees.unwrap_or(0.0) as f64
                                };
                                (speed_mps * 3.6, track)
                            }
                            _ => (0.0, g.track_degrees.unwrap_or(0.0) as f64),
                        }
                    }
                };
                gps_vec.push(GpsData {
                    is_acquired:    acquired,
                    unix_timestamp,
                    lat:            g.latitude_degrees,
                    lon:            g.longitude_degrees,
                    altitude:       g.altitude_m.unwrap_or(0.0) as f64,
                    speed:          speed_kmh,
                    track:          track_deg,
                });
            }
            insert_tag(tag_map,
                tag!(parsed GroupId::GPS, TagId::Data, "GPS data", Vec_GpsData,
                     |v| format!("{:?}", v), gps_vec, vec![]),
                options);
        }
    }

    /// EXPOSURE PRECEDENCE per the proto: exposure_time_us → numerator/denominator
    /// → shutter_angle_degrees / sensor_frame_rate. Returns microseconds.
    fn resolve_exposure_us(&self, frame: &gyroflow_proto::FrameMetadata) -> f64 {
        if let Some(t) = frame.exposure_time_us { return t.max(0.0); }
        if let (Some(num), Some(den)) = (frame.shutter_speed_numerator, frame.shutter_speed_denominator) {
            if num != 0 && den != 0 {
                return (num as f64 / den as f64).abs() * 1.0e6;
            }
        }
        if let Some(angle) = frame.shutter_angle_degrees {
            // Per the proto, shutter angle MUST be divided by sensor_frame_rate
            // (not record_frame_rate) — sensor cycle is what the angle indexes.
            let rate = match self.clip() {
                Some(c) if c.sensor_frame_rate > 0.0 => c.sensor_frame_rate as f64,
                Some(c) if c.record_frame_rate > 0.0 => c.record_frame_rate as f64,
                _ => 0.0,
            };
            if rate > 0.0 {
                return (angle as f64 / 360.0) * 1.0e6 / rate;
            }
        }
        0.0
    }

    /// Maps a proto LensData distortion variant to the gyroflow
    /// `DistortionModel::id()` string and the flat coefficient array
    /// gyroflow's KernelParams.k expects (per the per-model layout
    /// documented in gyroflow/src/core/stabilization/distortion_models/*).
    fn distortion_payload(lens: &gyroflow_proto::LensData) -> (Option<String>, Vec<f64>) {
        match lens.distortion.as_ref() {
            Some(Distortion::NoDistortion(_)) => (Some("opencv_fisheye".into()), Vec::new()),
            Some(Distortion::OpencvFisheye(c))     => (Some("opencv_fisheye".into()),     c.coefficients.iter().map(|x| *x as f64).collect()),
            Some(Distortion::OpencvStandard(c))    => (Some("opencv_standard".into()),    c.coefficients.iter().map(|x| *x as f64).collect()),
            Some(Distortion::LensfunPoly3(c))      => (Some("poly3".into()),              c.coefficients.iter().map(|x| *x as f64).collect()),
            Some(Distortion::LensfunPoly5(c))      => (Some("poly5".into()),              c.coefficients.iter().map(|x| *x as f64).collect()),
            Some(Distortion::LensfunPtlens(c))     => (Some("ptlens".into()),             c.coefficients.iter().map(|x| *x as f64).collect()),
            Some(Distortion::GenericPolynomial(c)) => {
                // Gyroflow's `generic_polynomial` distortion model accepts up to 12
                // dimensionless polynomial coefficients in indices k[0..=11]. Producers
                // emitting fewer terms (typical 6 or 8) are zero-padded — trailing zero
                // slots are a mathematical no-op (0·θⁿ = 0).
                let mut out: Vec<f64> = c.coefficients.iter().take(12).map(|x| *x as f64).collect();
                while out.len() < 12 { out.push(0.0); }
                (Some("generic_polynomial".into()), out)
            }
            None => (None, Vec::new()),
        }
    }

    /// Lens-profile `sync_settings` that auto-run optical-flow autosync (the
    /// standard gyroflow defaults, with do_autosync on). Used for GPMD-passthrough
    /// files, whose synthetic IMU timestamps drift ~0.5% vs the video, so exact-
    /// timestamp alignment can't be trusted (has_accurate_timestamps() is false);
    /// autosync fits per-point offsets and corrects the drift.
    fn gpmd_autosync_settings() -> serde_json::Value {
        serde_json::json!({
            "initial_offset": 0,
            "initial_offset_inv": false,
            // Wider search (1 s vs the usual 0.3 s): these files drift and can be
            // hundreds of ms off, so autosync needs a larger window to lock on.
            "search_size": 1.0,
            "max_sync_points": 5,
            "every_nth_frame": 1,
            "time_per_syncpoint": 0.5,
            "do_autosync": true
        })
    }

    /// Builds the lens_profile JSON consumed by gyro_source/mod.rs:209-213
    /// (Lens.Data → file_metadata.lens_profile). Carries enough info that
    /// `LensProfile::from_value` can hydrate a usable profile; per-frame
    /// values still override via `lens_params` (FocalLength /
    /// PixelFocalLength / DistortionCoefficients tags emitted above).
    fn build_lens_profile_json(&self) -> Option<serde_json::Value> {
        let clip = self.clip()?;
        let cam = self.camera()?;
        if clip.frame_width == 0 || clip.frame_height == 0 { return None; }
        let dist_model = self.distortion_model_name.as_deref().unwrap_or("opencv_fisheye");

        let is_vertical = clip.rotation_degrees.abs() == 90 || clip.rotation_degrees.abs() == 270;
        let out_w = if is_vertical { clip.frame_height } else { clip.frame_width };
        let out_h = if is_vertical { clip.frame_width  } else { clip.frame_height };

        // Default camera_matrix (overridden per-frame by Lens.PixelFocalLength).
        // We don't have the per-frame intrinsic matrix on the header path, so
        // place a neutral pinhole matrix here — the per-frame override fills in.
        let cx = clip.frame_width as f64 / 2.0;
        let cy = clip.frame_height as f64 / 2.0;
        let camera_matrix = serde_json::json!([
            [ 1.0, 0.0, cx ],
            [ 0.0, 1.0, cy ],
            [ 0.0, 0.0, 1.0 ]
        ]);

        let lens_model_full = if !cam.lens_brand.is_empty() && !cam.lens_model.is_empty() {
            format!("{} {}", cam.lens_brand, cam.lens_model)
        } else {
            cam.lens_model.clone()
        };

        let frame_readout_time_ms = if self.frame_readout_time_us > 0.0 {
            self.frame_readout_time_us / 1000.0
        } else {
            0.0
        };

        let mut profile = serde_json::json!({
            "calibrated_by": "Gyroflow Protobuf",
            "camera_brand":  cam.camera_brand,
            "camera_model":  cam.camera_model,
            "lens_model":    lens_model_full,
            "calib_dimension":  { "w": clip.frame_width, "h": clip.frame_height },
            "orig_dimension":   { "w": clip.frame_width, "h": clip.frame_height },
            "output_dimension": { "w": out_w,            "h": out_h },
            "frame_readout_time": frame_readout_time_ms,
            "official": true,
            "asymmetrical": false,
            "fisheye_params": {
                "camera_matrix":     camera_matrix,
                "distortion_coeffs": [],
            },
            "distortion_model": dist_model,
            "fps": if clip.record_frame_rate > 0.0 { clip.record_frame_rate } else { clip.sensor_frame_rate },
            "input_horizontal_stretch": if clip.pixel_aspect_ratio > 0.0 { clip.pixel_aspect_ratio as f64 } else { 1.0 },
            "input_vertical_stretch":   1.0,
            // Autosync on for GPMD passthrough (drifting synthetic timestamps),
            // off otherwise.
            "sync_settings": if self.is_gpmd_passthrough {
                Self::gpmd_autosync_settings()
            } else {
                serde_json::json!({
                    "initial_offset": 0,
                    "initial_offset_inv": false,
                    "search_size": 0.3,
                    "max_sync_points": 5,
                    "every_nth_frame": 1,
                    "time_per_syncpoint": 0.5,
                    "do_autosync": false
                })
            },
            "calibrator_version": "---"
        });

        if let Some(cf) = cam.crop_factor {
            profile["crop_factor"] = serde_json::json!(cf);
        }
        Some(profile)
    }

    /// Convert proto MeshWarpData into the JSON shape gyroflow's
    /// sony::get_mesh_correction expects (gyroflow/src/core/gyro_source/sony.rs:435+).
    /// Only `size`, `divisions`, `mesh` and a placeholder non-zero `raw_mesh`
    /// are required — the consumer interpolates & inverse-maps the mesh.
    fn build_mesh_correction_json(&self, mesh: &gyroflow_proto::MeshWarpData) -> Option<serde_json::Value> {
        let gw = mesh.grid_width as usize;
        let gh = mesh.grid_height as usize;
        let expected = 2 * gw * gh;
        if gw < 2 || gh < 2 || mesh.warped_xy.len() != expected { return None; }

        // Compute anchor positions (uniform grid over [0, region_*]) so we can
        // synthesize a `raw_mesh` (displacement = warped − anchor) — only its
        // non-zero-ness matters for the validity check at sony.rs:454-463.
        let step_x = mesh.region_width  as f64 / (gw as f64 - 1.0);
        let step_y = mesh.region_height as f64 / (gh as f64 - 1.0);

        let mut mesh_arr   = Vec::with_capacity(gw * gh);
        let mut raw_mesh   = Vec::with_capacity(gw * gh);
        for j in 0..gh {
            for i in 0..gw {
                let k = j * gw + i;
                let wx = mesh.warped_xy[2 * k]     as f64;
                let wy = mesh.warped_xy[2 * k + 1] as f64;
                let ax = step_x * i as f64;
                let ay = step_y * j as f64;
                mesh_arr.push(serde_json::json!([wx, wy]));
                raw_mesh.push(serde_json::json!([wx - ax, wy - ay]));
            }
        }

        Some(serde_json::json!({
            "size":        [mesh.region_width, mesh.region_height],
            "divisions":   [gw, gh],
            "mesh":        mesh_arr,
            "raw_mesh":    raw_mesh,
            "divisions_2d":[1, 1],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: f64 = 20_000.0; // 50 fps

    /// A frame of a 50 fps clip whose first row is read out at `start`, carrying the IBIS and OIS samples at `times`
    fn frame(n: u32, start: f64, times: &[f64]) -> gyroflow_proto::Main {
        let header = (n == 1).then(|| gyroflow_proto::Header {
            camera: Some(gyroflow_proto::header::CameraMetadata { camera_brand: "Test".into(), ..Default::default() }),
            clip: Some(gyroflow_proto::header::ClipMetadata {
                frame_width: 1920, frame_height: 1080, record_frame_rate: 50.0, file_frame_rate: 50.0, frame_readout_time_us: 5_000.0,
                ..Default::default()
            }),
        });
        gyroflow_proto::Main {
            magic_string: "GyroflowProtobuf".into(),
            protocol_version: 1,
            header,
            frame: Some(gyroflow_proto::FrameMetadata {
                start_timestamp_us: start,
                end_timestamp_us: start + 5_000.0,
                frame_number: n,
                ibis: times.iter().map(|t| gyroflow_proto::IbisData { sample_timestamp_us: Some(*t), shift_x_nm: *t as f32, ..Default::default() }).collect(),
                ois: times.iter().map(|t| gyroflow_proto::LensOisData { sample_timestamp_us: Some(*t), shift_x_nm: *t as f32, ..Default::default() }).collect(),
                ..Default::default()
            }),
        }
    }

    /// The IBIS and OIS sample times (frame-relative, µs) of every parsed frame
    fn stabilizer_times(messages: Vec<gyroflow_proto::Main>) -> Vec<(Vec<i32>, Vec<i32>)> {
        let mut parser = GyroflowProtobuf { vendor: "Gyroflow".into(), imu_orientation: "XYZ".into(), ..Default::default() };
        let samples = parser.parse_messages(messages, |_| (), Arc::new(AtomicBool::new(false)), crate::InputOptions::default());
        samples.iter().map(|s| {
            let map = s.tag_map.as_ref().unwrap();
            let times = |group: GroupId| map.get(&group).and_then(|g| g.get_t(TagId::Data) as Option<&Vec<TimeVector3<i32>>>).map(|v| v.iter().map(|x| x.t).collect()).unwrap_or_default();
            (times(GroupId::IBIS), times(GroupId::LensOSS))
        }).collect()
    }

    #[test]
    fn stabilizer_samples_before_the_first_rows_readout_are_passed_on() {
        // The camera clock runs an hour ahead. Each message carries the samples of [start - 25 ms, start - 5 ms), more than a
        // frame interval before its first row's readout, plus one guard sample on either side that the next and the previous
        // messages carry too: every one is passed on, with its time from its message's frame's first row (gyroflow takes
        // each time once)
        let clock = 3_600_000_000.0;
        let messages: Vec<_> = (0..4u32).map(|i| {
            let start = clock + i as f64 * INTERVAL;
            let times: Vec<f64> = (-1..=4).map(|k| start - 25_000.0 + k as f64 * 5_000.0).collect();
            frame(i + 1, start, &times)
        }).collect();
        let parsed = stabilizer_times(messages);
        assert_eq!(parsed.len(), 4);
        for (ibis, ois) in &parsed {
            assert_eq!(*ibis, vec![-30_000, -25_000, -20_000, -15_000, -10_000, -5_000]);
            assert_eq!(ibis, ois);
        }
    }

    #[test]
    fn a_stabilizer_sample_far_from_its_frame_is_left_out() {
        // A broken time twenty seconds ahead
        let messages = vec![
            frame(1, 0.0,      &[1_000.0, 6_000.0, 11_000.0, 20_000_000.0]),
            frame(2, INTERVAL, &[INTERVAL + 1_000.0, INTERVAL + 6_000.0]),
        ];
        let parsed = stabilizer_times(messages);
        assert_eq!(parsed[0].0, vec![1_000, 6_000, 11_000]);
        assert_eq!(parsed[1].0, vec![1_000, 6_000]);
    }

    #[test]
    fn a_sample_without_a_time_is_the_middle_rows() {
        // One sample for the whole frame: it's timed at the middle row's exposure middle, half the 5 ms readout after the
        // first row's readout and half the 2 ms exposure before it
        let mut message = frame(1, 1_000_000.0, &[]);
        let frame = message.frame.as_mut().unwrap();
        frame.exposure_time_us = Some(2_000.0);
        frame.ibis = vec![gyroflow_proto::IbisData { sample_timestamp_us: None, shift_x_nm: 100.0, ..Default::default() }];
        frame.ois = vec![gyroflow_proto::LensOisData { sample_timestamp_us: None, shift_x_nm: 100.0, ..Default::default() }];
        let parsed = stabilizer_times(vec![message]);
        assert_eq!(parsed[0], (vec![1_500], vec![1_500]));
    }

    fn parse_one(msg: gyroflow_proto::Main) -> GroupedTagMap {
        let mut parser = GyroflowProtobuf { vendor: "Gyroflow".into(), imu_orientation: "XYZ".into(), ..Default::default() };
        let samples = parser.parse_messages(vec![msg], |_| (), Arc::new(AtomicBool::new(false)), crate::InputOptions::default());
        samples.into_iter().next().unwrap().tag_map.unwrap()
    }

    #[test]
    fn lens_breathing_scalar_and_in_camera_scale_roundtrip() {
        let mut msg = frame(1, 100_000.0, &[]);
        let f = msg.frame.as_mut().unwrap();
        f.lens_breathing = vec![gyroflow_proto::LensBreathingData { sample_timestamp_us: None, focal_scale: 1.016 }];
        f.in_camera_breathing_scale = Some(1.0 / 1.016);

        // Binary protobuf round-trip
        let encoded = msg.encode_to_vec();
        let decoded = gyroflow_proto::Main::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded, msg);

        // JSONL canonical round-trip (lowerCamelCase)
        let line = proto_json::to_jsonl_line(&msg);
        assert!(line.contains("\"lensBreathing\""), "{line}");
        assert!(line.contains("\"focalScale\""), "{line}");
        assert!(line.contains("\"inCameraBreathingScale\""), "{line}");
        let from_json = proto_json::main_from_json(serde_json::from_str(&line).unwrap()).unwrap();
        assert_eq!(from_json, msg);

        // snake_case + single-object shorthand for repeated lens_breathing
        let shorthand = serde_json::json!({
            "magic_string": "GyroflowProtobuf",
            "protocol_version": 1,
            "frame": {
                "start_timestamp_us": 100000.0,
                "end_timestamp_us": 105000.0,
                "frame_number": 1,
                "lens_breathing": { "focal_scale": 1.016 },
                "in_camera_breathing_scale": 0.984252
            }
        });
        let from_short = proto_json::main_from_json(shorthand).unwrap();
        assert_eq!(from_short.frame.as_ref().unwrap().lens_breathing.len(), 1);
        assert!((from_short.frame.as_ref().unwrap().lens_breathing[0].focal_scale - 1.016).abs() < 1e-6);

        // Emitted tags
        let tags = parse_one(decoded);
        let lb = tags.get(&GroupId::LensBreathing).expect("LensBreathing group");
        assert_eq!(lb.get_t(TagId::FocusBreathingScale) as Option<&f32>, Some(&1.016));
        assert!((*(lb.get_t(TagId::InCameraBreathingScale) as Option<&f32>).unwrap() - 1.0 / 1.016).abs() < 1e-6);
        assert!(lb.get(&TagId::FocusBreathingSamples).is_none());
    }

    #[test]
    fn lens_breathing_single_timed_entry_stays_uniform_and_multi_emits_samples() {
        // Single timed entry still emits uniform scalar
        let mut single = frame(1, 50_000.0, &[]);
        single.frame.as_mut().unwrap().lens_breathing = vec![
            gyroflow_proto::LensBreathingData { sample_timestamp_us: Some(52_500.0), focal_scale: 0.985 },
        ];
        let tags = parse_one(single);
        let lb = tags.get(&GroupId::LensBreathing).unwrap();
        assert_eq!(lb.get_t(TagId::FocusBreathingScale) as Option<&f32>, Some(&0.985));
        assert!(lb.get(&TagId::FocusBreathingSamples).is_none());

        // Multiple timed entries emit sorted frame-relative samples and drop far/invalid entries
        let mut multi = frame(1, 50_000.0, &[]);
        multi.frame.as_mut().unwrap().lens_breathing = vec![
            gyroflow_proto::LensBreathingData { sample_timestamp_us: Some(55_000.0), focal_scale: 1.02 },
            gyroflow_proto::LensBreathingData { sample_timestamp_us: Some(49_000.0), focal_scale: 1.00 },
            gyroflow_proto::LensBreathingData { sample_timestamp_us: Some(52_000.0), focal_scale: -1.0 },
            gyroflow_proto::LensBreathingData { sample_timestamp_us: Some(50_000.0 + 20_000_000.0), focal_scale: 1.05 },
        ];
        let tags = parse_one(multi);
        let lb = tags.get(&GroupId::LensBreathing).unwrap();
        assert!(lb.get(&TagId::FocusBreathingScale).is_none());
        let samples = (lb.get_t(TagId::FocusBreathingSamples) as Option<&Vec<TimeScalar<f64>>>).unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].t, -1_000.0);
        assert!((samples[0].v - 1.00).abs() < 1e-6);
        assert_eq!(samples[1].t, 5_000.0);
        assert!((samples[1].v - 1.02).abs() < 1e-6);
    }

    #[test]
    fn lens_breathing_ignores_invalid_and_orphaned_in_camera_scale() {
        // Orphaned in_camera_breathing_scale without lens_breathing is ignored
        let mut orphan = frame(1, 0.0, &[]);
        orphan.frame.as_mut().unwrap().in_camera_breathing_scale = Some(0.98);
        assert!(parse_one(orphan).get(&GroupId::LensBreathing).is_none());

        // Non-positive or NaN focal_scale is ignored, along with in_camera_breathing_scale
        for bad in [0.0f32, -1.0, f32::NAN, f32::INFINITY] {
            let mut msg = frame(1, 0.0, &[]);
            msg.frame.as_mut().unwrap().lens_breathing = vec![gyroflow_proto::LensBreathingData { sample_timestamp_us: None, focal_scale: bad }];
            msg.frame.as_mut().unwrap().in_camera_breathing_scale = Some(0.98);
            assert!(parse_one(msg).get(&GroupId::LensBreathing).is_none(), "bad={bad}");
        }

        // Valid focal_scale with invalid in_camera_breathing_scale keeps focal_scale and drops applied
        let mut bad_applied = frame(1, 0.0, &[]);
        bad_applied.frame.as_mut().unwrap().lens_breathing = vec![gyroflow_proto::LensBreathingData { sample_timestamp_us: None, focal_scale: 1.01 }];
        bad_applied.frame.as_mut().unwrap().in_camera_breathing_scale = Some(0.0);
        let tags = parse_one(bad_applied);
        let lb = tags.get(&GroupId::LensBreathing).unwrap();
        assert_eq!(lb.get_t(TagId::FocusBreathingScale) as Option<&f32>, Some(&1.01));
        assert!(lb.get(&TagId::InCameraBreathingScale).is_none());

        // Explicit JSON null for repeated/optional fields is tolerated per proto3 JSON spec
        let with_null = serde_json::json!({
            "magicString": "GyroflowProtobuf",
            "protocolVersion": 1,
            "frame": {
                "startTimestampUs": 1000.0,
                "endTimestampUs": 6000.0,
                "frameNumber": 1,
                "lensBreathing": null,
                "inCameraBreathingScale": null
            }
        });
        let parsed = proto_json::main_from_json(with_null).expect("null fields must not drop the frame");
        assert!(parsed.frame.as_ref().unwrap().lens_breathing.is_empty());
        assert!(parsed.frame.as_ref().unwrap().in_camera_breathing_scale.is_none());
    }

    #[test]
    fn lens_breathing_samples_use_frame_start_clock_not_gpmd_skewed_clock() {
        // Simulate a GPMD-passthrough stream with a 20 s clock skew between start_timestamp_us and IMU.
        // Breathing timestamps are on the start_timestamp_us clock and must NOT be dropped as "far" or shifted.
        let mut msg = frame(1, 20_000_000.0, &[]);
        msg.header.as_mut().unwrap().camera.as_mut().unwrap().additional_data =
            Some(r#"{"gpmd":{"format":"gyroflow_protobuf_gpmd"}}"#.into());
        let f = msg.frame.as_mut().unwrap();
        f.imu = vec![gyroflow_proto::ImuData { sample_timestamp_us: Some(0.0), gyroscope_x: 1.0, ..Default::default() }];
        f.lens_breathing = vec![
            gyroflow_proto::LensBreathingData { sample_timestamp_us: Some(20_000_000.0), focal_scale: 1.00 },
            gyroflow_proto::LensBreathingData { sample_timestamp_us: Some(20_005_000.0), focal_scale: 1.02 },
        ];
        let tags = parse_one(msg);
        let lb = tags.get(&GroupId::LensBreathing).unwrap();
        let samples = (lb.get_t(TagId::FocusBreathingSamples) as Option<&Vec<TimeScalar<f64>>>).unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].t, 0.0);
        assert_eq!(samples[1].t, 5_000.0);
    }
}
