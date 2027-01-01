// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2022 Adrian <adrian.eddy at gmail>

pub mod dvtm_wm169;
pub mod dvtm_eagle4_wa530;
pub mod dvtm_oq101;
pub mod dvtm_aircraft;
pub(crate) mod rig;

use std::io::*;
use std::sync::{ Arc, atomic::AtomicBool };

use crate::tags_impl::*;
use crate::*;
use crate::util::insert_tag;
use memchr::memmem;
use prost::Message;
use rig::Schema;

mod csv;
pub(crate) mod timing;
use timing::HeldQuaternions;

#[derive(Clone, PartialEq, ::prost::Message)]
struct HeaderProbe {
    #[prost(message, optional, tag = "1")]
    clip_meta: Option<ClipMetaProbe>,
}
#[derive(Clone, PartialEq, ::prost::Message)]
struct ClipMetaProbe {
    #[prost(message, optional, tag = "1")]
    clip_meta_header: Option<ClipMetaHeaderProbe>,
}
#[derive(Clone, PartialEq, ::prost::Message)]
struct ClipMetaHeaderProbe {
    #[prost(string, tag = "1")]
    proto_file_name: String,
    #[prost(string, tag = "10")]
    product_name: String,
}

/// The product that the first sample of a clip names, and its product proto file, which its schema is told by. `None`
/// for a sample without the clip metadata.
fn declared_names(sample: &[u8]) -> Option<(String, String)> {
    declared_header(sample).map(|header| (header.product_name, header.proto_file_name))
}

/// The longest product name that DJI's schema allows
const LONGEST_NAME: usize = 64;

/// `name`, which a file can state at any length, for a log line.
fn cut_short(name: &str) -> &str {
    &name[..name.floor_char_boundary(LONGEST_NAME)]
}

/// The header of a clip's metadata, whatever can be read of the rest of its sample.
fn declared_header(sample: &[u8]) -> Option<ClipMetaHeaderProbe> {
    ClipMetaHeaderProbe::decode(rig::field(rig::field(sample, 1)?, 1)?).ok()
}

/// `sample`'s clip metadata with what the camera and its schema are called, and nothing else.
fn named_alone(sample: &[u8]) -> Option<Vec<u8>> {
    let clip_meta = ClipMetaProbe { clip_meta_header: Some(declared_header(sample)?) };
    Some(HeaderProbe { clip_meta: Some(clip_meta) }.encode_to_vec())
}

/// Every moving video track in `ctx`, in track order.
///
/// Cover-art / thumbnail video tracks (single-frame still tracks alongside
/// multi-frame video tracks) are excluded so a leading thumbnail never supplies
/// the clip's frame rate or inflates the video track count for `.LRF` / `.OSV`.
fn moving_video_tracks(ctx: &mp4parse::MediaContext) -> Vec<&mp4parse::Track> {
    let all: Vec<(&mp4parse::Track, u64)> = ctx
        .tracks
        .iter()
        .filter(|x| x.track_type == mp4parse::TrackType::Video)
        .map(|x| {
            let samples: u64 = x
                .stts
                .as_ref()
                .map(|s| s.samples.iter().map(|e| u64::from(e.sample_count)).sum())
                .unwrap_or(0);
            (x, samples)
        })
        .collect();
    let has_multi_frame = all.iter().any(|&(_, n)| n > 1);
    all.into_iter()
        .filter(|&(_, n)| !has_multi_frame || n > 1)
        .map(|(t, _)| t)
        .collect()
}

/// Coded `(width, height)` of every moving video track in `ctx`, in track order.
fn moving_video_track_dims(ctx: &mp4parse::MediaContext) -> Vec<(u32, u32)> {
    moving_video_tracks(ctx)
        .into_iter()
        .filter_map(|x| x.tkhd.as_ref())
        .map(|tkhd| (tkhd.width >> 16, tkhd.height >> 16))
        .collect()
}

/// The video's frame rate as its track's time-to-sample table gives it: its timescale over the frames' duration
/// ([`timing::frame_duration`]), a ratio of integers, such as 60000/1001 for 59.94 fps. A frame the camera dropped doesn't
/// move it: the frame before the gap lasts two frames or more, and the frames' average rate on such a 59.94 fps clip is
/// 56.10 fps. Nor does a timescale that doesn't divide the duration, where the frames last the whole ticks either side of
/// it. The rate the clip metadata states is a single-precision float of the nominal rate, 59.939998626708984 there, 1.03
/// ppm off
pub(crate) fn video_frame_rate(ctx: &mp4parse::MediaContext) -> Option<f64> {
    let track = moving_video_tracks(ctx).into_iter().next()?;
    let timescale = track.timescale?.0;
    let table: Vec<(u32, u32)> = track.stts.as_ref()?.samples.iter().map(|s| (s.sample_count, s.sample_delta)).collect();
    let duration = timing::frame_duration(&table)?;
    (timescale > 0).then(|| timescale as f64 / duration)
}

#[derive(Default)]
pub struct Dji {
    pub model: Option<String>,
    pub frame_readout_time: Option<f64>
}

/// One 360 packet's IMU readings, held until the whole track is read: their
/// spacing is measured from every packet's first-sample stamp.
struct HeldImu {
    /// Index of the packet's sample in the parsed series.
    sample: usize,
    frame_relative_us: i64,
    frame_us: i64,
    /// The first reading's stamp, the reading count, and each valid fused
    /// quaternion by its reading index.
    attitude: Option<(u32, usize, Vec<(usize, Quaternion<f64>)>)>,
    /// The first reading's stamp, and each reading's gyroscope (rad/s) and
    /// accelerometer (g) axes.
    raw: Option<(u64, Vec<[f32; 6]>)>,
}

/// The axes the Osmo 360 II's raw IMU readings are published in, spelt as
/// `normalized_imu` reads an orientation.
///
/// In a 360 recording they are put in the frame of the fused attitude this
/// parser publishes beside them. That attitude is DJI's integration of these
/// very readings, one quaternion per reading, and `zyx` reproduces its body
/// rate to the float precision of the stored quaternions.
///
/// A single-lens recording carries no fused attitude, and its picture faces
/// the other way. On the corpus clip, `zyx` gives the yaw the picture shows
/// and the opposite pitch, in both directions of travel. A half turn about the
/// vertical axis, `zYX`, makes both agree. Which lens recorded the clip is not
/// stated in its metadata.
fn raw_imu_orientation(three_sixty: bool) -> &'static str {
    if three_sixty { "zyx" } else { "zYX" }
}

/// The frame's aperture, focal length and exposure value. Of the three schemas,
/// only the Eagle 4 layout records them in its per-frame camera metadata.
fn insert_wa530_camera_tags(camera: &dvtm_eagle4_wa530::FrameMetaOfCamera, tag_map: &mut GroupedTagMap, options: &crate::InputOptions) {
    // [0, 0] is an invalid or unknown F-number
    if let Some(ref f) = camera.f_number && let &[num, den] = f.f_number.as_slice() && num > 0 && den > 0 {
        insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::IrisFStop, "Iris F-stop", f32, |v| format!("f/{:.1}", v), num as f32 / den as f32, vec![]), options);
    }
    // 0 is an invalid or unknown focal length
    if let Some(ref f) = camera.focal_length && let &[num, den] = f.focal_length.as_slice() && num > 0 && den > 0 {
        insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::FocalLength, "Focal length", f32, |v| format!("{:.2} mm", v), num as f32 / den as f32, vec![]), options);
    }
    if let Some(ref ev) = camera.exposure_value {
        insert_tag(tag_map, tag!(parsed GroupId::Exposure, TagId::Custom("ExposureValue".into()), "Exposure value", f32, |v| format!("{:.1}", v), ev.exposure_value, vec![]), options);
    }
}

/// The attitude that the camera has on an aircraft's gimbal, once per frame. Not the motion that is left in the picture
/// (`GroupId::Quaternion`): the gimbal has taken that out.
fn insert_gimbal_attitude(gimbal: &dvtm_aircraft::FrameMetaOfGimbal, t: f64, tag_map: &mut GroupedTagMap, options: &crate::InputOptions) {
    let Some(ref q) = gimbal.quaternion else { return };
    let v = crate::tags_impl::Quaternion { w: q.quaternion_w as f64, x: q.quaternion_x as f64, y: q.quaternion_y as f64, z: q.quaternion_z as f64 };
    // A field left empty is no attitude
    if (v.norm_squared() - 1.0).abs() < 0.01 {
        insert_tag(tag_map, tag!(parsed GroupId::CameraOrientation, TagId::Custom("Quaternion".into()),
            "Camera attitude on the gimbal, from its axes (X forward, Y right, Z down) to level ones (Z down) whose heading has a zero of its own",
            Vec_TimeQuaternion_f64, |v| format!("{:?}", v), vec![TimeQuaternion { t, v }], vec![]), options);
    }
}

fn insert_dji_color_mode(color_mode: i32, tag_map: &mut GroupedTagMap, options: &crate::InputOptions) {
    insert_tag(
        tag_map,
        tag!(parsed GroupId::Colors, TagId::Custom("DjiColorMode".into()), "DJI color mode", i32, |v| v.to_string(), color_mode, vec![]),
        options,
    );
}

fn insert_oq101_tags(parsed: &dvtm_oq101::ProductMeta, tag_map: &mut GroupedTagMap, options: &crate::InputOptions) {
    if let Some(cm) = parsed.stream_meta.as_ref().and_then(|s| s.color_mode.as_ref()) {
        insert_dji_color_mode(cm.color_mode, tag_map, options);
    }
    if let Some(f) = parsed.clip_meta.as_ref().and_then(|c| c.f_number.as_ref())
        && let &[num, den] = f.f_number.as_slice()
        && num > 0
        && den > 0
    {
        insert_tag(
            tag_map,
            tag!(parsed GroupId::Lens, TagId::IrisFStop, "Iris F-stop", f32, |v| format!("f/{:.1}", v), num as f32 / den as f32, vec![]),
            options,
        );
    }
    if let Some(aec) = parsed
        .frame_meta
        .as_ref()
        .and_then(|f| f.camera_frame_meta.as_ref())
        .and_then(|c| c.aec_ae.as_ref())
        && aec.lv.is_finite()
    {
        insert_tag(
            tag_map,
            tag!(parsed GroupId::Exposure, TagId::Custom("ExposureValue".into()), "Exposure value", f32, |v| format!("{:.1}", v), aec.lv, vec![]),
            options,
        );
    }
}

use crate::util::message_tag;

impl Dji {
    pub fn camera_type(&self) -> String {
        "DJI".to_owned()
    }
    pub fn has_accurate_timestamps(&self) -> bool {
        true
    }
    pub fn possible_extensions() -> Vec<&'static str> {
        vec!["mp4", "mov", "osv", "lrf", "csv"]
    }
    pub fn frame_readout_time(&self) -> Option<f64> {
        self.frame_readout_time
    }
    pub fn normalize_imu_orientation(v: String) -> String {
        v
    }

    pub fn detect<P: AsRef<std::path::Path>>(buffer: &[u8], _filepath: P, _options: &crate::InputOptions) -> Option<Self> {
        if memmem::find(buffer, b"djmd").is_some() && (memmem::find(buffer, b"DJI meta").is_some() || memmem::find(buffer, b"CAM meta").is_some()) {
            Some(Self {
                model: None,
                frame_readout_time: None
            })
        } else if memmem::find(buffer, b"Clock:Tick").is_some() && memmem::find(buffer, b"IMU_ATTI(0):gyroX").is_some() {
            Some(Self {
                model: Some("CSV flight log".into()),
                frame_readout_time: None
            })
        } else {
            None
        }
    }

    pub fn parse<T: Read + Seek, F: Fn(f64)>(&mut self, stream: &mut T, size: u64, progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
        if self.model.is_some() {
            return csv::parse(stream, size, &cancel_flag, options);
        }

        let mut samples = Vec::new();
        // Every frame's sample, its time in the video and its camera timestamp from the first one's: the frames are timed at
        // the rate of this clock
        let mut frames: Vec<timing::Frame> = Vec::new();
        // The first frame's camera timestamp and its time in the video, which the frames are timed from
        let mut first_timestamp: Option<(i64, f64)> = None;

        let mut focal_length = None;
        let mut distortion_coeffs = None;
        let mut fps = 59.94;
        let mut stated_sensor_fps = None;
        // Only the first sample of the track has the clip metadata
        let mut clip_meta_read = false;
        let mut stated_imu_rate = None;
        // let mut global_quat_i = 0;

        // let mut first_vsync = 0;
        let mut prev_quat: Option<Quaternion<f64>> = None;
        let mut inv = false;

        let mut which_proto: Option<Schema> = None;
        let mut rig_pairs: Vec<rig::Pair> = Vec::new();
        let mut extri_lens_mode = 0i32;
        let mut pano_readout_ms = None;
        let mut held_imu: Vec<HeldImu> = Vec::new();
        let mut held_quaternions: Vec<HeldQuaternions> = Vec::new();

        // What the first sample says of the clip
        macro_rules! handle_clip {
            ($parsed:expr, $tag_map:ident) => {
                if let Some(ref clip) = $parsed.clip_meta {
                    clip_meta_read = true;
                    self.model              = clip.clip_meta_header       .as_ref().map(|h| h.product_name.replace("DJI ", ""));
                    self.frame_readout_time = pano_readout_ms.or_else(|| clip.sensor_readout_time.as_ref().map(|h| h.readout_time as f64 / 1000_000.0));
                    focal_length            = clip.digital_focal_length   .as_ref().map(|h| h.focal_length as f64);
                    distortion_coeffs       = clip.distortion_coefficients.as_ref().map(|h| h.coeffients.clone());

                    if let Some(v) = clip.sensor_fps.as_ref().map(|h| h.sensor_frame_rate as f64) {
                        stated_sensor_fps = Some(v);
                    }
                    if let Some(v) = clip.imu_sampling_rate.as_ref().map(|h| h.imu_sampling_rate as f64) {
                        stated_imu_rate = Some(v).filter(|v| *v > 0.0);
                    }

                    let v = serde_json::to_value(&clip).map_err(|_| Error::new(ErrorKind::Other, "Serialize error"));
                    if let Ok(vv) = v {
                        log::debug!("Metadata: {:?}", &vv);
                        insert_tag(&mut $tag_map, tag!(parsed GroupId::Default, TagId::Metadata, "Metadata", Json, |v| serde_json::to_string(v).unwrap(), vv, vec![]), &options);
                    }
                    if let Some(ref stream) = $parsed.stream_meta {
                        if let Some(ref meta) = stream.video_stream_meta {
                            fps = meta.framerate as f64;
                        }
                        insert_tag(&mut $tag_map, message_tag("StreamMetadata", "Stream metadata", stream), &options);
                    }
                }
            };
        }

        // The frame's time on the camera's clock, and that from the first frame's
        macro_rules! handle_frame {
            ($info:ident, $frame:ident, $tag_map:ident) => {{
                let frame_ts = $frame.frame_meta_header.as_ref().map_or(0, |header| header.frame_timestamp) as i64;
                // The frames are timed from the first one, whichever entry of the track holds it, which is at its own
                // time in the video: after a first entry the track didn't deliver, the frames aren't a frame early
                let (first_frame_ts, _) = *first_timestamp.get_or_insert((frame_ts, $info.timestamp_ms));
                let frame_relative_ts = frame_ts - first_frame_ts;
                frames.push(timing::Frame { sample: $info.sample_index, ms: $info.timestamp_ms, us: frame_relative_ts });
                // The whole frame, raw: its camera and IMU metadata beyond the tags below (Gyroflow skips the group)
                insert_tag(&mut $tag_map, message_tag("FrameMetadata", "Frame metadata", $frame), &options);
                (frame_ts, frame_relative_ts)
            }};
        }

        macro_rules! handle_parsed {
            ($info:ident, $parsed:expr, $imu:ident => $attitude:expr, $raw:expr) => {
                let mut tag_map = GroupedTagMap::new();
                handle_clip!($parsed, tag_map);

                let three_sixty = matches!(which_proto, Some(Schema::Oq101 | Schema::Wa530));

                if let Some(ref frame) = $parsed.frame_meta {
                    let (frame_ts, frame_relative_ts) = handle_frame!($info, frame, tag_map);

                    if let Some(ref camera) = frame.camera_frame_meta {
                        if let Some(ref iso) = camera.iso {
                            insert_tag(&mut tag_map, tag!(parsed GroupId::Exposure, TagId::ISOValue, "ISO", u16, |v| v.to_string(), iso.iso.round() as u16, vec![]), &options);
                        }
                        // A rational of seconds: 1/50 s is [1, 50]
                        if let Some(ref t) = camera.exposure_time && let &[num, den] = t.exposure_time.as_slice() && num > 0 && den > 0 {
                            insert_tag(&mut tag_map, tag!(parsed GroupId::Exposure, TagId::ShutterSpeed, "Shutter speed", u32x2, |v| format!("{}/{}s", v.0, v.1), (num as u32, den as u32), vec![]), &options);
                        }
                        if let Some(ref wb) = camera.white_balance_cct {
                            insert_tag(&mut tag_map, tag!(parsed GroupId::Colors, TagId::WhiteBalance, "White balance", u16, |v| format!("{}K", v), wb.white_balance_cct.min(u16::MAX as u32) as u16, vec![]), &options);
                        }
                    }

                    let mut held_attitude = None;
                    let mut held_raw = None;
                    if let Some(ref $imu) = frame.imu_frame_meta {
                        if let Some(attitude) = $attitude {
                            // let ts = attitude.timestamp as i64;
                            // println!("{} {} {} {}, vsync: {}", frame_ts, ts, frame_relative_ts, ts - frame_ts, attitude.vsync);
                            let len = attitude.attitude.len() as f64;

                            // if first_vsync == 0 {
                            //     first_vsync = attitude.vsync;
                            // }

                            // let frame_timestamp = (attitude.vsync - first_vsync) as f64 * vsync_duration;
                            // println!("fps: {fps}, sensor_fps: {sensor_fps}, ratio: {fps_ratio}, exp: {exposure_time}, ts: {frame_timestamp}, diff: {}", frame_timestamp);
                            // println!("vsync: {}, ts: {:.3}, ts2: {:.3}, diff: {:.3}", (attitude.vsync - first_vsync), frame_timestamp * 1000.0, (frame_relative_ts as f64 / ratio), (frame_relative_ts as f64 / ratio) - (frame_timestamp * 1000.0));

                            // let frame_ratio = self.frame_readout_time.unwrap() / vsync_duration;

                            // let offset_ms = (1000.0 / sample_rate) * attitude.offset as f64;

                            let mut held = Vec::new();
                            let mut readings = Vec::new();
                            for (i, q) in attitude.attitude.iter().enumerate() {
                                let index = i as f64 - attitude.offset as f64;
                                // The reading's time in the frame, in frames. The readings are timed once the whole
                                // track is read (`HeldQuaternions`; a 360 packet's: `HeldImu`)
                                let in_frame = index / len;

                                /*let ts = match std::env::var("OFFSET_METHOD").as_deref() {
                                    Ok("1.3.0") => {
                                        quat_ts - (exposure_time / 2.0)
                                    },
                                    Ok("no-exp") => {
                                        quat_ts
                                    },
                                    Ok("global-quat-index") => {
                                        (global_quat_i as f64 - attitude.offset as f64) * (1000.0 / sample_rate)
                                    },
                                    Ok("global-quat-index-with-readout-time") => {
                                        (global_quat_i as f64 - attitude.offset as f64) * (1000.0 / sample_rate) - (self.frame_readout_time.unwrap() / 2.0)
                                    },
                                    Ok("with-readout-time") => {
                                        quat_ts - (self.frame_readout_time.unwrap() / 2.0)
                                    },
                                    // Default, if no env var
                                    _ => {
                                        quat_ts - exposure_time
                                    }
                                };*/

                                // let ts = (quat_ts1 - exposure_time) / fps_ratio;
                                // println!("ts: {:.2}, diff: {:.4}, vsync: {}, frame_timestamp: {}, fts: {frame_timestamp}, fts2: {frame_timestamp2}", ts, ts - prev_ts, attitude.vsync, frame_ts);

                                // global_quat_i += 1;

                                if q.quaternion_w.is_nan() || q.quaternion_x.is_nan() || q.quaternion_y.is_nan() || q.quaternion_z.is_nan() {
                                    continue;
                                }

                                let quat = util::multiply_quats(
                                    (q.quaternion_w as f64,
                                    q.quaternion_x as f64,
                                    q.quaternion_y as f64,
                                    q.quaternion_z as f64),
                                    (0.5, -0.5, -0.5, 0.5),
                                );
                                // Rotate Y axis 180 deg for horizon lock
                                let quat = util::multiply_quats((0.0, 0.0, 1.0, 0.0), (quat.w, quat.x, quat.y, quat.z));

                                if quat.w == 0.0 && quat.x == 0.0 && quat.y == 0.0 && quat.z == 0.0 {
                                    continue;
                                }

                                if prev_quat.is_some() && (prev_quat.unwrap() - quat).norm_squared().sqrt() > 1.5 {
                                    inv = !inv;
                                }
                                prev_quat = Some(quat.clone());

                                let v = if inv { -quat } else { quat };
                                if three_sixty {
                                    held.push((i, v));
                                } else {
                                    readings.push((in_frame, v));
                                }
                            }

                            if three_sixty {
                                // A packet with no readings has no first reading to stamp.
                                held_attitude = (!attitude.attitude.is_empty()).then(|| (attitude.timestamp, attitude.attitude.len(), held));
                            } else {
                                held_quaternions.push(HeldQuaternions { sample: samples.len(), frame_relative_us: frame_relative_ts, readings });
                            }
                        }
                        held_raw = $raw;
                    }
                    if held_attitude.is_some() || held_raw.is_some() {
                        held_imu.push(HeldImu { sample: samples.len(), frame_relative_us: frame_relative_ts, frame_us: frame_ts, attitude: held_attitude, raw: held_raw });
                    }
                }

                // if info.index == 0 { dbg!(&parsed); }

                $info.tag_map = Some(tag_map);

                samples.push($info);
            };
        }

        macro_rules! handle_pano {
            ($parsed:expr) => {
                if let Some(ref clip) = $parsed.clip_meta {
                    // DJI's 360 EIS uses LRO (ns per sensor line), not the
                    // generic sensor_readout_time field. On Osmo 360 the
                    // two give 18.30 ms and 24.02 ms respectively.
                    pano_readout_ms = clip.lro_value.as_ref().zip(clip.sensor_res.as_ref())
                        .and_then(|(lro, sensor)| timing::line_readout_ms(lro.lro_value, sensor.sensor_height));
                }
                if rig_pairs.is_empty() && let Some(ref stream) = $parsed.stream_meta {
                    if let Some(ref pano) = stream.pano_dewarp_params {
                        rig_pairs = rig::pano_pairs!(pano);
                    }
                    extri_lens_mode = stream.extri_lens_mode.as_ref().map_or(0, |m| m.mode);
                }
            };
        }

        // How many samples the track gave, how many of them can't be read, and why the first of these can't
        let (mut delivered, mut unread, mut first_error) = (0usize, 0usize, None);

        // Reads a sample in the clip's schema. Whether there is anything in it
        let mut read = |mut info: SampleInfo, data: &[u8], schema: Schema| -> bool {
            which_proto = Some(schema);
            let error = match schema {
                Schema::Wm169 => match dvtm_wm169::ProductMeta::decode(data) {
                    Ok(parsed) => { handle_parsed!(info, parsed, imu => imu.imu_attitude_after_fusion.as_ref(), None); return true; },
                    Err(e) => e
                },
                Schema::Wa530 => match dvtm_eagle4_wa530::ProductMeta::decode(data) {
                    Ok(parsed) => {
                        handle_pano!(parsed);
                        handle_parsed!(info, parsed, imu => imu.imu_single_attitude_after_fusion.as_ref()
                            .or_else(|| imu.imu_attitude_after_fusion.as_ref().and_then(|m| m.current_frame.as_ref())),
                            imu.imu_raw_attitude.as_ref().filter(|r| !r.imu_raw_data.is_empty()).map(|r| (r.timestamp, r.imu_raw_data.iter()
                                .map(|s| [s.gyro_x, s.gyro_y, s.gyro_z, s.acc_x, s.acc_y, s.acc_z]).collect())));
                        // `handle_parsed!` pushed this frame's sample last
                        if let Some(tag_map) = samples.last_mut().and_then(|s| s.tag_map.as_mut()) {
                            if let Some(cm) = parsed
                                .stream_meta
                                .as_ref()
                                .and_then(|s| s.camera_stream_meta.as_ref())
                                .and_then(|c| c.color_mode.as_ref())
                            {
                                insert_dji_color_mode(cm.color_mode, tag_map, &options);
                            }
                            if let Some(camera) = parsed.frame_meta.as_ref().and_then(|f| f.camera_frame_meta.as_ref()) {
                                insert_wa530_camera_tags(camera, tag_map, &options);
                            }
                        }
                        return true;
                    },
                    Err(e) => e
                },
                Schema::Oq101 => match dvtm_oq101::ProductMeta::decode(data) {
                    Ok(parsed) => {
                        handle_pano!(parsed);
                        handle_parsed!(info, parsed, imu => imu.imu_attitude_after_fusion.as_ref().and_then(|m| m.current_frame.as_ref()), None);
                        if let Some(tag_map) = samples.last_mut().and_then(|s| s.tag_map.as_mut()) {
                            insert_oq101_tags(&parsed, tag_map, &options);
                        }
                        return true;
                    },
                    Err(e) => e
                },
                Schema::Aircraft => match dvtm_aircraft::ProductMeta::decode(data) {
                    Ok(parsed) => {
                        let mut tag_map = GroupedTagMap::new();
                        handle_clip!(parsed, tag_map);
                        if let Some(ref frame) = parsed.frame_meta {
                            handle_frame!(info, frame, tag_map);
                            if let Some(ref gimbal) = frame.gimbal_frame_meta {
                                insert_gimbal_attitude(gimbal, info.timestamp_ms, &mut tag_map, &options);
                            }
                        }
                        info.tag_map = Some(tag_map);
                        samples.push(info);
                        return true;
                    }
                    Err(e) => e
                },
            };
            unread += 1;
            first_error.get_or_insert(error);
            // What the camera is called can be told all the same
            let Some(named) = named_alone(data).and_then(|named| dvtm_wm169::ProductMeta::decode(named.as_slice()).ok()) else { return false };
            let mut tag_map = GroupedTagMap::new();
            handle_clip!(named, tag_map);
            samples.push(SampleInfo { tag_map: Some(tag_map), ..info });
            true
        };

        let mut names = (String::new(), String::new());
        let mut told: Option<Schema> = None;
        // The samples ahead of the one that tells the layout, of a clip whose names don't. Of a clip that hasn't told it by
        // then, which no camera's is known to be, the rest is read as it comes
        const HELD: usize = 32 << 20;
        let mut held: Vec<(SampleInfo, Vec<u8>)> = Vec::new();
        let mut held_size = 0;
        let ctx = util::get_metadata_track_samples(stream, size, true, |info: SampleInfo, data: &[u8], file_position: u64, _video_md: Option<&VideoMetadata>| {
            if size > 0 {
                progress_cb(file_position as f64 / size as f64);
            }

            delivered += 1;
            if delivered == 1 {
                names = declared_names(data).unwrap_or_default();
                told = Schema::named(&names.0, &names.1);
            }
            told = told.or_else(|| Schema::of_form(data)).or((held_size > HELD).then_some(Schema::Wm169));
            let Some(schema) = told else {
                if options.probe_only {
                    return util::enough_when(read(info, data, Schema::Wm169));
                }
                held_size += data.len();
                held.push((info, data.to_vec()));
                return ControlFlow::Continue(());
            };
            for (info, data) in std::mem::take(&mut held) {
                read(info, &data, schema);
            }
            util::enough_when(read(info, data, schema) && options.probe_only)
        }, cancel_flag)?;
        // None of them tells. What is read in this one is the same in the other
        for (info, data) in held {
            read(info, &data, Schema::Wm169);
        }
        let (product_name, proto_file) = (cut_short(&names.0), cut_short(&names.1));
        log::debug!("Product {product_name:?} declares {proto_file:?}, parsed with {which_proto:?}");
        if unread > 0 {
            let why = first_error.map(|e| e.to_string()).unwrap_or_default();
            log::warn!("DJI: {unread} of the {delivered} telemetry samples of this {product_name:?} ({proto_file:?}, read as {which_proto:?}) can't be read, the first of them because: {why}");
        }

        // The frames are timed by the camera's frame clock, the rate of their own timestamps, and the video's exact frame
        // rate. The stated rates are single-precision floats, of the nominal video rate and of a sensor rate the camera
        // measured or took as nominal (`timing::sensor_rate`)
        let video_fps = video_frame_rate(&ctx).unwrap_or(fps);
        let sensor_fps = timing::sensor_rate(&frames, 1000.0 / video_fps, stated_sensor_fps).unwrap_or(video_fps);
        log::debug!("DJI: timed at a sensor frame rate of {sensor_fps:.6} fps and a video frame rate of {video_fps:.6} fps (stated {fps:.6})");
        let fps_ratio = video_fps / sensor_fps;
        if let Some(ref mut v) = self.frame_readout_time {
            *v /= fps_ratio;
        }
        if !clip_meta_read && which_proto.is_some() {
            if !samples.is_empty() {
                log::warn!("DJI: the clip metadata, which only the first sample of the track has, is missing (the sample is empty or damaged): there's no lens profile, sensor readout time or camera model");
            } else {
                // The product schema is chosen by the product the clip metadata names
                let schema = if product_name.is_empty() { ": without the product it names, a 360 camera's schema can't be told" } else { "" };
                log::warn!("DJI: the clip metadata, which only the first sample of the track has, is missing (the sample is empty or damaged), and none of the frames could be read{schema}");
            }
        }

        // The single-lens frames are timed from the first frame's time in the video
        let first_frame_ms = first_timestamp.map_or(0.0, |(_, ms)| ms);
        for (k, h) in held_quaternions.into_iter().enumerate() {
            let Some(tag_map) = samples.get_mut(h.sample).and_then(|s| s.tag_map.as_mut()) else { continue };
            let quats = h.timed(first_frame_ms, sensor_fps, video_fps);
            if k == 0 { log::debug!("Quaternions: {:?}", quats); }
            util::insert_tag(tag_map, tag!(parsed GroupId::Quaternion, TagId::Data, "Quaternion data",  Vec_TimeQuaternion_f64, |v| format!("{:?}", v), quats, Vec::new()), &options);
        }

        // A 360 packet stamps its first IMU reading on the frame's microsecond
        // clock; the flat-camera `offset` convention puts these samples about
        // 25 ms early on an Osmo 360. Each series is placed on the reading grid
        // its own stamps fit (`timing::reading_grid`).
        if !held_imu.is_empty() {
            let anchor = |h: &HeldImu, stamp: u32| timing::anchor_us(h.frame_relative_us, h.frame_us, stamp);
            let attitude: Vec<_> = held_imu.iter().filter_map(|h| h.attitude.as_ref().map(|a| (anchor(h, a.0), a.1))).collect();
            let raw: Vec<_> = held_imu.iter().filter_map(|h| h.raw.as_ref().map(|r| (anchor(h, r.0 as u32), r.1.len()))).collect();
            // One packet cannot be fitted; it is spaced by the stated rate.
            let period = 1e6 / stated_imu_rate.unwrap_or(2000.0);
            let grid = |packets: Vec<(i64, usize)>| timing::reading_grid(&packets, stated_imu_rate)
                .unwrap_or_else(|| packets.iter().map(|p| (p.0 as f64, period)).collect())
                .into_iter();
            let mut attitude_grid = grid(attitude);
            let mut raw_grid = grid(raw);
            let orientation = raw_imu_orientation(!rig_pairs.is_empty());

            // The readings are timed from the first frame's time in the video, as the frames are
            for h in held_imu {
                let Some(tag_map) = samples.get_mut(h.sample).and_then(|s| s.tag_map.as_mut()) else { continue };
                let on = |(first, spacing): (f64, f64), i: usize| first_frame_ms + (first + i as f64 * spacing) / 1000.0 / fps_ratio;
                if let Some((_, _, readings)) = h.attitude && let Some(g) = attitude_grid.next() {
                    let quats: Vec<_> = readings.into_iter().map(|(i, v)| TimeQuaternion { t: on(g, i), v }).collect();
                    insert_tag(tag_map, tag!(parsed GroupId::Quaternion, TagId::Data, "Quaternion data", Vec_TimeQuaternion_f64, |v| format!("{:?}", v), quats, vec![]), &options);
                }
                if let Some((_, readings)) = h.raw && let Some(g) = raw_grid.next() {
                    // An IMU vector is timed in seconds.
                    let at = |i| on(g, i) / 1000.0;
                    let axes = |i: usize, r: &[f32; 6], o: usize| TimeVector3 { t: at(i), x: r[o] as f64, y: r[o + 1] as f64, z: r[o + 2] as f64 };
                    let gyro: Vec<_> = readings.iter().enumerate().map(|(i, r)| axes(i, r, 0)).collect();
                    let accl: Vec<_> = readings.iter().enumerate().map(|(i, r)| axes(i, r, 3)).collect();
                    insert_tag(tag_map, tag!(parsed GroupId::Gyroscope,     TagId::Data,        "Gyroscope data",     Vec_TimeVector3_f64, |v| format!("{:?}", v), gyro, vec![]), &options);
                    insert_tag(tag_map, tag!(parsed GroupId::Gyroscope,     TagId::Unit,        "Gyroscope unit",     String, |v| v.to_string(), "rad/s".into(), Vec::new()), &options);
                    insert_tag(tag_map, tag!(parsed GroupId::Gyroscope,     TagId::Orientation, "IMU orientation",    String, |v| v.to_string(), orientation.into(), Vec::new()), &options);
                    insert_tag(tag_map, tag!(parsed GroupId::Accelerometer, TagId::Data,        "Accelerometer data", Vec_TimeVector3_f64, |v| format!("{:?}", v), accl, vec![]), &options);
                    insert_tag(tag_map, tag!(parsed GroupId::Accelerometer, TagId::Unit,        "Accelerometer unit", String, |v| v.to_string(), "g".into(), Vec::new()), &options);
                    insert_tag(tag_map, tag!(parsed GroupId::Accelerometer, TagId::Orientation, "IMU orientation",    String, |v| v.to_string(), orientation.into(), Vec::new()), &options);
                }
            }
        }

        let video_tracks = moving_video_track_dims(&ctx);
        let video_dim = video_tracks.first().copied();

        match (samples.first_mut(), focal_length, distortion_coeffs) {
            (Some(sample), Some(focal_length), Some(coeffs)) if coeffs.len() >= 4 => {
                if let Some((w, h)) = video_dim {
                    let profile = self.get_lens_profile(w, h, focal_length, &coeffs);
                    if let Some(ref mut tag_map) = sample.tag_map {
                        insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::Data, "Lens profile", Json, |v| serde_json::to_string(v).unwrap(), profile, vec![]), &options);
                    }
                }
            },
            _ => { }
        }

        if !rig_pairs.is_empty()
            && let Some(sample) = samples.first_mut()
            && let Some(ref mut tag_map) = sample.tag_map
            && let Some(camera_rig) = rig::camera_rig(
                &names.0,
                &rig_pairs,
                extri_lens_mode,
                &video_tracks,
                focal_length,
                crate::rig::readout(self.frame_readout_time),
            )
        {
            insert_tag(tag_map, tag!(parsed GroupId::Lens, TagId::Rig, "Camera rig", CameraRig, |v: &crate::rig::CameraRig| serde_json::to_string(v).unwrap_or_default(), camera_rig, vec![]), &options);
        }

        Ok(samples)
    }

    fn get_lens_profile(&self, width: u32, height: u32, focal_length: f64, coeffs: &[f32]) -> serde_json::Value {
        let model = self.model.clone().unwrap_or_default();
        let half_width = width as f64 / 2.0;
        let half_height = height as f64 / 2.0;
        let output_size = Self::get_output_size(width, height);
        serde_json::json!({
            "calibrated_by": "DJI",
            "camera_brand": "DJI",
            "camera_model": model,
            "calib_dimension":  { "w": width, "h": height },
            "orig_dimension":   { "w": width, "h": height },
            "output_dimension": { "w": output_size.0, "h": output_size.1 },
            "frame_readout_time": self.frame_readout_time,
            "official": true,
            "fisheye_params": {
              "camera_matrix": [
                [ focal_length, 0.0, half_width ],
                [ 0.0, focal_length, half_height ],
                [ 0.0, 0.0, 1.0 ]
              ],
              "distortion_coeffs": coeffs
            },
            "sync_settings": {
              "initial_offset": 0,
              "initial_offset_inv": false,
              "search_size": 0.5,
              "max_sync_points": 5,
              "every_nth_frame": 1,
              "time_per_syncpoint": 0.6,
              "do_autosync": false
            },
            "calibrator_version": "---"
        })
    }

    fn get_output_size(width: u32, height: u32) -> (u32, u32) {
        let aspect = (width as f64 / height as f64 * 100.0) as u32;
        match aspect {
            133 => (width, (width as f64 / 1.7777777777777).round() as u32), // 4:3 -> 16:9
            _   => (width, height)
        }
    }
}

/// Fast bounded probe for DJI `color_mode` from sample 0 of the `djmd` track.
///
/// Walks only top-level MP4 box headers (seeking directly past `mdat` without
/// reading media payload), parses `moov`, and reads only sample 0 of the
/// metadata track (~1–4 KiB). Returns `(product_name, color_mode)` when present.
pub fn probe_color_mode<T: Read + Seek>(stream: &mut T, size: u64) -> Option<(String, i32)> {
    const MAX_MOOV_BYTES: u64 = 64 << 20;
    const MAX_SAMPLE0_BYTES: u64 = 1 << 20;
    const MAX_TOP_LEVEL_BOXES: usize = 512;

    stream.seek(SeekFrom::Start(0)).ok()?;
    let mut pos = 0u64;
    let mut moov: Option<Vec<u8>> = None;
    let mut hdr = [0u8; 8];
    let mut ext = [0u8; 8];
    let mut boxes_visited = 0usize;
    while pos + 8 <= size && boxes_visited < MAX_TOP_LEVEL_BOXES {
        boxes_visited += 1;
        stream.seek(SeekFrom::Start(pos)).ok()?;
        stream.read_exact(&mut hdr).ok()?;
        let len32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
        // Fast-reject non-ISO-BMFF streams on box 0 without walking further.
        if boxes_visited == 1
            && !matches!(&fourcc, b"ftyp" | b"wide" | b"free" | b"skip" | b"moov" | b"mdat")
        {
            return None;
        }
        let (box_len, header_len) = match len32 {
            0 => (size.checked_sub(pos)?, 8u64),
            1 => {
                if pos + 16 > size {
                    break;
                }
                stream.read_exact(&mut ext).ok()?;
                (u64::from_be_bytes(ext), 16u64)
            }
            n => (n, 8u64),
        };
        if box_len < header_len {
            break;
        }
        let end = pos.checked_add(box_len)?;
        if end > size {
            break;
        }
        if &fourcc == b"moov" {
            if box_len > MAX_MOOV_BYTES {
                return None;
            }
            let mut buf = vec![0u8; box_len as usize];
            stream.seek(SeekFrom::Start(pos)).ok()?;
            stream.read_exact(&mut buf).ok()?;
            moov = Some(buf);
            break;
        }
        pos = end;
    }

    let moov = moov?;
    // Fast-path reject: any non-DJI MP4/MOV without a `djmd` handler/box skips
    // `mp4parse` completely (zero allocations, zero sample reads).
    if memmem::find(&moov, b"djmd").is_none() {
        return None;
    }
    let ctx = mp4parse::read_mp4(&mut Cursor::new(&moov), mp4parse::ParseStrictness::Permissive).ok()?;
    let has_meta = ctx.tracks.iter().any(|t| t.track_type == mp4parse::TrackType::Metadata);
    let want_type = if has_meta { mp4parse::TrackType::Metadata } else { mp4parse::TrackType::Unknown };

    const MAX_CANDIDATE_TRACKS: usize = 4;
    const MAX_TOTAL_SAMPLE_BYTES: u64 = 1 << 20;
    let mut total_read = 0u64;

    for track in ctx.tracks.iter().filter(|t| t.track_type == want_type).take(MAX_CANDIDATE_TRACKS) {
        // O(1) sample-0 offset and length directly from `stco`/`co64` and `stsz`
        // without allocating a full sample table over the entire clip.
        let Some(&start) = track.stco.as_ref().and_then(|c| c.offsets.first()) else {
            continue;
        };
        let Some(stsz) = track.stsz.as_ref() else {
            continue;
        };
        let len = if stsz.sample_size > 0 {
            u64::from(stsz.sample_size)
        } else {
            match stsz.sample_sizes.first() {
                Some(&n) => u64::from(n),
                None => continue,
            }
        };
        if !(5..=MAX_SAMPLE0_BYTES).contains(&len) {
            continue;
        }
        if total_read.saturating_add(len) > MAX_TOTAL_SAMPLE_BYTES {
            break;
        }
        if start.checked_add(len).is_none_or(|e| e > size) {
            continue;
        }
        total_read += len;
        let mut data = vec![0u8; len as usize];
        stream.seek(SeekFrom::Start(start)).ok()?;
        stream.read_exact(&mut data).ok()?;

        let Some((product_name, proto_file_name)) = declared_names(&data) else { continue };
        let schema = Schema::named(&product_name, &proto_file_name).unwrap_or(Schema::Wm169);
        let color_mode = match schema {
            Schema::Oq101 => dvtm_oq101::ProductMeta::decode(data.as_slice())
                .ok()
                .and_then(|p| p.stream_meta?.color_mode)
                .map(|c| c.color_mode),
            Schema::Wa530 => dvtm_eagle4_wa530::ProductMeta::decode(data.as_slice())
                .ok()
                .and_then(|p| p.stream_meta?.camera_stream_meta?.color_mode)
                .map(|c| c.color_mode),
            Schema::Wm169 | Schema::Aircraft => None,
        };
        if let Some(cm) = color_mode {
            return Some((product_name, cm));
        }
    }
    None
}

#[cfg(test)]
#[path = "aircraft_tests.rs"]
mod aircraft_tests;
