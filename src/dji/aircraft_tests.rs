// SPDX-License-Identifier: MIT OR Apache-2.0

//! The camera drones, whose frames have the aircraft where other cameras have their IMU, and how a layout is told

use std::cell::RefCell;
use std::io::Cursor;
use std::sync::{Arc, Once};

use prost::Message;

use super::dvtm_aircraft::{self as aircraft, ClipMeta, EulerAngle, FrameMetaHeader, FrameMetaOfDrone, FrameMetaOfGimbal};
use super::dvtm_wm169::ClipMetaHeader;
use super::{dvtm_eagle4_wa530 as wa530, dvtm_wm169 as wm169};
use crate::tags_impl::*;
use crate::test_files::{Mp4, Track};
use crate::{Input, InputOptions};

thread_local!(static LOGGED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });

/// Keeps the warnings of each test's own thread.
struct Warnings;
impl log::Log for Warnings {
    fn enabled(&self, metadata: &log::Metadata) -> bool { metadata.level() <= log::Level::Warn }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) { LOGGED.with_borrow_mut(|lines| lines.push(record.args().to_string())); }
    }
    fn flush(&self) { }
}

/// The clip with these telemetry samples, and the warnings of reading it.
fn read_with(samples: Vec<Vec<u8>>, options: InputOptions) -> (Input, Vec<String>) {
    static LOGGER: Once = Once::new();
    LOGGER.call_once(|| {
        log::set_logger(&Warnings).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });
    LOGGED.take();
    let video = Track { typ: b"vide", handler: "VideoHandler", entry: b"hvc1", samples: vec![vec![0; 4]; samples.len()] };
    let file = Mp4 { tracks: vec![video, Track::metadata("CAM meta", b"djmd", samples)], ..Default::default() }.bytes();
    let (size, options) = (file.len() as u64, InputOptions { dont_look_for_sidecar_files: true, ..options });
    let input = Input::from_stream_with_options(&mut Cursor::new(file), size, "DJI_0001.MP4", |_| {}, Arc::default(), options).unwrap();
    (input, LOGGED.take())
}

fn read(samples: Vec<Vec<u8>>) -> (Input, Vec<String>) {
    read_with(samples, InputOptions::default())
}

fn clip(product: &str, schema: &str) -> ClipMeta {
    let header = ClipMetaHeader { proto_file_name: schema.into(), product_name: product.into(), product_sn: "SERIAL".into(), ..Default::default() };
    ClipMeta { clip_meta_header: Some(header), ..Default::default() }
}

/// The attitude of a camera that looks `yaw` from north, in degrees.
fn looking(yaw: f32) -> wa530::Quaternion {
    let (sin, cos) = (yaw.to_radians() / 2.0).sin_cos();
    wa530::Quaternion { quaternion_w: cos, quaternion_x: 0.0, quaternion_y: 0.0, quaternion_z: sin }
}

/// A drone's clip: one frame for each speed, in m/s to the north. The camera looks a degree further in each.
fn drone(product: &str, schema: &str, speeds: &[f32]) -> Vec<Vec<u8>> {
    let sample = |(i, speed): (usize, &f32)| {
        let drone = FrameMetaOfDrone {
            velocity: Some(wa530::Velocity { velocity_x: *speed, ..Default::default() }),
            relative_altitude: Some(wa530::RelativeAltitude { relative_altitude_mm: 1_500.0, is_relative_altitude_valid: true }),
            gps: Some(wa530::GpsBasic { gps_altitude_mm: 7, ..Default::default() }),
            ..Default::default()
        };
        let gimbal = FrameMetaOfGimbal {
            attitude: Some(EulerAngle { yaw_decidegree: 10 * i as i32, ..Default::default() }),
            quaternion: Some(looking(i as f32)),
            ..Default::default()
        };
        let frame = aircraft::FrameMeta {
            frame_meta_header: Some(FrameMetaHeader { frame_seq_num: i as u64, frame_timestamp: 1_000_000 * (i as u64 + 1), ..Default::default() }),
            drone_frame_meta: Some(drone),
            gimbal_frame_meta: Some(gimbal),
        };
        let clip_meta = (i == 0).then(|| clip(product, schema));
        let mut sample = aircraft::ProductMeta { clip_meta, stream_meta: None, frame_meta: Some(frame) }.encode_to_vec();
        // The camera's message, whose field 7 is a float: no other schema has one there. A field that comes twice is one
        sample.extend([0x1a, 9, 0x12, 7, 0x3a, 5, 0x0d, 0, 0, 0x80, 0x3f]);
        sample
    };
    speeds.iter().enumerate().map(sample).collect()
}

/// A camera's clip in the schema of DJI's single-lens cameras, with two readings of its attitude in each frame that
/// `has_attitude`.
fn camera(product: &str, schema: &str, has_attitude: &[bool]) -> Vec<Vec<u8>> {
    let sample = |(i, has): (usize, &bool)| {
        let level = wm169::Quaternion { quaternion_w: 1.0, ..Default::default() };
        let attitude = wm169::DeviceAttitude { timestamp: 1 + i as u32, vsync: 1, attitude: vec![level; 2], offset: 0.0 };
        let frame = wm169::FrameMeta {
            frame_meta_header: Some(FrameMetaHeader { frame_seq_num: i as u64, frame_timestamp: 1_000_000 * (i as u64 + 1), ..Default::default() }),
            camera_frame_meta: Some(wm169::FrameMetaOfCamera { iso: Some(wm169::Iso { iso: 200.0 }), ..Default::default() }),
            imu_frame_meta: Some(wm169::FrameMetaOfImu { imu_attitude_after_fusion: has.then_some(attitude), ..Default::default() }),
        };
        let clip_meta = (i == 0).then(|| clip(product, schema));
        wm169::ProductMeta { clip_meta, stream_meta: None, frame_meta: Some(frame) }.encode_to_vec()
    };
    has_attitude.iter().enumerate().map(sample).collect()
}

/// For each sample: how many readings of the motion in the picture it has, and where the camera looks on its gimbal, in
/// degrees from north.
fn motion_and_gimbal(input: &Input) -> Vec<(usize, Option<f64>)> {
    input.samples.iter().map(|sample| {
        let tags = sample.tag_map.as_ref().unwrap();
        let of = |group: GroupId, id: TagId| tags.get(&group).and_then(|group| group.get_t(id) as Option<&Vec<TimeQuaternion<f64>>>);
        let gimbal = of(GroupId::CameraOrientation, TagId::Custom("Quaternion".into())).map(|series| {
            assert_eq!((series.len(), series[0].t), (1, sample.timestamp_ms));
            (2.0 * series[0].v.z.atan2(series[0].v.w).to_degrees() * 100.0).round() / 100.0
        });
        (of(GroupId::Quaternion, TagId::Data).map_or(0, Vec::len), gimbal)
    }).collect()
}

const NO_MOTION: [(usize, Option<f64>); 5] = [(0, Some(0.0)), (0, Some(1.0)), (0, Some(2.0)), (0, Some(3.0)), (0, Some(4.0))];

/// Every frame of a drone is read, also while it flies. The attitude is the camera's on its gimbal, and not motion that is
/// left in the picture.
#[test]
fn a_drones_frames_are_read_in_flight() {
    for (product, schema) in [
        ("DJI Air3", "dvtm_Air3.proto"), ("DJI Air3", "dvtm_wa233.proto"), ("DJI Mini4 Pro", "dvtm_Mini4_Pro.proto"),
        ("DJI Mini5Pro", "dvtm_Mini5Pro.proto"), ("DJI Later", "dvtm_later.proto"), ("", ""),
    ] {
        let (input, warnings) = read(drone(product, schema, &[0.0, 0.0, 3.5, -1.0, 0.0]));
        assert_eq!(motion_and_gimbal(&input), NO_MOTION, "{schema}");
        assert_eq!(input.camera_model().map_or("", String::as_str), product.replace("DJI ", ""), "{schema}");
        assert_eq!(warnings, [""; 0], "{schema}");
        let frame = input.samples[2].tag_map.as_ref().unwrap()[&GroupId::Custom("FrameMetadata".into())].values().next().unwrap();
        let frame = serde_json::to_value(&frame.value).unwrap();
        let drone = &frame["drone_frame_meta"];
        assert_eq!((&drone["velocity"]["velocity_x"], &drone["relative_altitude"]["relative_altitude_mm"]), (&3.5.into(), &1_500.0.into()));
        assert_eq!(drone["gps"]["gps_altitude_mm"], 7);
    }
}

/// An attitude that isn't one, as an empty field gives, is left out.
#[test]
fn a_gimbal_without_an_attitude_has_none() {
    let mut samples = drone("DJI Air3", "dvtm_Air3.proto", &[1.0, 1.0]);
    let empty = FrameMetaOfGimbal { quaternion: Some(Default::default()), ..Default::default() };
    let frame = aircraft::FrameMeta { gimbal_frame_meta: Some(empty), ..Default::default() };
    samples[1] = aircraft::ProductMeta { clip_meta: None, stream_meta: None, frame_meta: Some(frame) }.encode_to_vec();
    assert_eq!(motion_and_gimbal(&read(samples).0), [(0, Some(0.0)), (0, None)]);
}

/// A single-lens camera whose names aren't known is told by its frames, whichever of them is the first to say it.
#[test]
fn a_camera_is_told_by_the_first_frame_that_says_what_it_is() {
    for (has_attitude, readings) in [([true; 4], [2; 4]), ([false, false, true, true], [0, 0, 2, 2]), ([false; 4], [0; 4])] {
        let (input, warnings) = read(camera("DJI Later", "dvtm_ac999.proto", &has_attitude));
        assert_eq!(motion_and_gimbal(&input), readings.map(|n| (n, None)), "{has_attitude:?}");
        let has_iso = |sample: &crate::util::SampleInfo| sample.tag_map.as_ref().unwrap().contains_key(&GroupId::Exposure);
        assert!(input.samples.iter().all(has_iso) && input.camera_model().is_some_and(|model| model == "Later"));
        assert_eq!(warnings, [""; 0]);
    }
}

/// Some frames of a Mini 4 Pro have a field that is another message in the schema of the Avata 360: an integer and a float.
#[test]
fn a_frame_with_a_field_that_isnt_known_is_read() {
    let mut samples = drone("DJI Mini4 Pro", "dvtm_Mini4_Pro.proto", &[0.0, 2.0, 2.0, 2.0, 2.0]);
    for i in [0, 2, 3] {
        samples[i].extend([0x1a, 11, 0x1a, 9, 0x52, 7, 0x08, 1, 0x15, 0, 0, 0x80, 0x3f]);
    }
    let (input, warnings) = read(samples);
    assert_eq!(motion_and_gimbal(&input), NO_MOTION);
    assert_eq!((input.camera_model().map(String::as_str), warnings.len()), (Some("Mini4 Pro"), 0), "{warnings:?}");
}

/// A first sample that is unlike what any layout has there doesn't settle it for the others.
#[test]
fn an_odd_first_sample_tells_no_layout() {
    // An attitude with its offset alone, and one with a text in place of its time, which can't be read
    let ahead = |sample: &mut Vec<u8>, odd: &[u8]| {
        let size = odd.len() as u8;
        // Of two frames in a sample the first one is what the layout is told by
        sample.splice(0..0, [&[0x1a, size + 4, 0x1a, size + 2, 0x12, size], odd].concat());
    };
    let offset = [0x25, 0, 0, 0x80, 0x3f];
    for odd in [&offset[..], &[0x0a, 1, b'x']] {
        let mut samples = camera("DJI Later", "dvtm_ac999.proto", &[false, true, true, true, true]);
        ahead(&mut samples[0], odd);
        let (input, _) = read(samples);
        assert_eq!(motion_and_gimbal(&input), [0, 2, 2, 2, 2].map(|n| (n, None)), "{odd:?}");
        assert_eq!(input.camera_model().map(String::as_str), Some("Later"));
    }
    let mut samples = drone("DJI Later", "dvtm_later.proto", &[0.0, 2.0, 2.0, 2.0, 2.0]);
    ahead(&mut samples[0], &offset);
    assert_eq!(motion_and_gimbal(&read(samples).0), NO_MOTION);
}

/// A clip that doesn't tell its layout is read on as it comes, not held in memory to its end.
#[test]
fn what_is_held_of_a_clip_has_a_limit() {
    let mut samples = camera("DJI Later", "dvtm_ac999.proto", &[false; 48]);
    // A field that nobody reads, of a megabyte
    let filling = [&[0x7a, 0x80, 0x80, 0x40][..], &[0; 1 << 20]].concat();
    samples.iter_mut().for_each(|sample| sample.extend(&filling));
    // What the last ones say comes too late to be another layout
    let last = drone("", "", &[1.0, 1.0]).pop().unwrap();
    samples.push(last);
    let (input, warnings) = read(samples);
    assert_eq!((input.samples.len(), warnings.len()), (48, 1), "{warnings:?}");
    assert!(warnings[0].contains("1 of the 49"), "{warnings:?}");
}

/// A name of any length makes a short line.
#[test]
fn a_long_name_is_cut_short_in_the_log() {
    let name = "\u{e9}".repeat(50_000);
    let mut samples = drone(&name, &name, &[1.0; 3]);
    samples[1].extend([0x1a, 0x7f]);
    let (_, warnings) = read(samples);
    assert!(warnings.len() == 1 && warnings[0].len() < 500, "{} letters", warnings.iter().map(String::len).sum::<usize>());
}

/// The question alone what a clip is ends with its first sample, also where that doesn't tell the layout.
#[test]
fn a_probe_reads_one_sample() {
    for samples in [drone("DJI Later", "dvtm_later.proto", &[0.0; 5]), drone("DJI Air3", "dvtm_Air3.proto", &[2.0; 5]), camera("DJI Later", "", &[false; 5])] {
        let (input, _) = read_with(samples, InputOptions { probe_only: true, ..Default::default() });
        assert_eq!(input.samples.len(), 1);
        assert!(input.camera_model().is_some());
    }
}

/// What can't be read is told once, with how much of the clip it is, and the camera's name is read all the same.
#[test]
fn what_cant_be_read_is_told_once() {
    // A field that says it is longer than the sample
    let damage = |samples: &mut Vec<Vec<u8>>, at: &[usize]| at.iter().for_each(|&i| samples[i].extend([0x1a, 0x7f]));
    let (whole, later) = ([true; 5], [0usize, 2, 4]);
    let mut clips = [
        ("Air3", drone("DJI Air3", "dvtm_Air3.proto", &[1.0; 5])),
        ("FC8183", camera("DJI FC8183", "dvtm_wm169.proto", &whole)),
        ("Later", camera("DJI Later", "dvtm_ac999.proto", &whole)),
    ];
    for (model, samples) in &mut clips {
        damage(samples, &later);
        let (input, warnings) = read(samples.clone());
        assert_eq!(input.camera_model().map(String::as_str), Some(*model));
        assert_eq!(input.samples.iter().map(|sample| sample.sample_index).collect::<Vec<_>>(), [0, 1, 3], "{model}");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("3 of the 5 telemetry samples") && warnings[0].contains(*model), "{warnings:?}");
    }

    // A layout that nobody knows: 3.3.2 with a text in place of a time
    let named = wm169::ProductMeta { clip_meta: Some(clip("DJI Later", "dvtm_later.proto")), ..Default::default() }.encode_to_vec();
    let frame = vec![0x1a, 7, 0x1a, 5, 0x12, 3, 0x0a, 1, b'x'];
    let (input, warnings) = read(vec![[named, frame.clone()].concat(), frame.clone(), frame]);
    assert_eq!((input.samples.len(), input.camera_model().map(String::as_str)), (1, Some("Later")));
    assert!(warnings.len() == 1 && warnings[0].contains("3 of the 3"), "{warnings:?}");
}
