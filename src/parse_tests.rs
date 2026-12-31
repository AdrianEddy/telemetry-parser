// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2026 Adrian <adrian.eddy at gmail>

//! How a parse ends: read whole, stopped by its caller, ended early by itself (a probe), or failed

use std::sync::atomic::Ordering::Relaxed;

use super::*;
use crate::test_files::*;

fn options(probe_only: bool) -> InputOptions {
    InputOptions { probe_only, dont_look_for_sidecar_files: true, ..Default::default() }
}

fn parse(file: &[u8], name: &str, probe_only: bool, cancel_flag: &Arc<AtomicBool>, progress: impl Fn(f64)) -> Result<Input> {
    Input::from_stream_with_options(&mut Cursor::new(file), file.len() as u64, name, progress, cancel_flag.clone(), options(probe_only))
}

/// A sample of a Blackmagic RAW clip's motion track: a reading of `kind` (`mogy`, `moac`)
fn motion_sample(kind: &[u8; 4]) -> Vec<u8> {
    [&20u32.to_be_bytes()[..], kind, &1f32.to_le_bytes(), &2f32.to_le_bytes(), &3f32.to_le_bytes()].concat()
}

/// A file per way a parser reads one: the samples of a track, the boxes of the file, its records, its lines
fn files() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let mut ego_metadata = 0u32.to_le_bytes().to_vec();
    ego_metadata.extend(b"QooCam EGO");
    vec![
        ("GoPro", "GX010001.MP4", gopro(3)),
        // An empty clip header, and a field no schema has
        ("Dji", "DJI_0001.MP4", Mp4::of("CAM meta", b"djmd", vec![vec![0x0a, 0, 0x7a, 4, 0, 0, 0, 0]; 3]).bytes()),
        ("Camm", "camm.mp4", Mp4::of("camm", b"camm", vec![vec![0; 16]; 3]).bytes()),
        ("Vuze", "HET_0001.MP4", Mp4 { udta: vuze::BOXES.map(|name| boxed(name, &[b"XR"])).concat(), ..Default::default() }.bytes()),
        ("QoocamEgo", "ego.mp4", Mp4 { tail: boxed(b"kfix", &[&ego_metadata]), ..Default::default() }.bytes()),
        ("KanDao", "imu.bin", [&b"KANDAO_IMU_DATA="[..], &[0; 60], b"GYROACC=", &[0; 64]].concat()),
        ("GyroflowGcsv", "log.gcsv", b"GYROFLOW IMU LOG\nversion,1.3\ntscale,0.001\ngscale,1\nascale,1\nt,gx,gy,gz\n0,1,2,3\n1,1,2,3\n".to_vec()),
    ]
}

#[test]
fn a_whole_parse_leaves_the_flag_and_reads_the_file() {
    for (parser, name, file) in files() {
        let flag = Arc::default();
        let input = parse(&file, name, false, &flag, |_| ()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(input.parser_name(), parser);
        assert!(!flag.load(Relaxed), "{name}");
    }
}

#[test]
fn a_cancelled_parse_is_interrupted() {
    for (_, name, file) in files() {
        let result = parse(&file, name, false, &Arc::new(AtomicBool::new(true)), |_| ());
        assert_eq!(result.err().map(|e| e.kind()), Some(ErrorKind::Interrupted), "{name}");
    }
}

#[test]
fn a_parse_cancelled_on_its_way_reads_no_further() {
    let file = gopro(500);
    let flag = Arc::new(AtomicBool::new(false));
    let calls = std::cell::Cell::new(0);
    let result = parse(&file, "GX010001.MP4", false, &flag, |_| {
        calls.set(calls.get() + 1);
        if calls.get() == 3 { flag.store(true, Relaxed); }
    });
    assert_eq!(result.err().map(|e| e.kind()), Some(ErrorKind::Interrupted));
    assert_eq!(calls.get(), 3);
}

/// A probe ends its parse by itself, and the flag its caller may share with other work stays unset
#[test]
fn a_probe_reads_the_first_sample_and_is_no_cancelled_parse() {
    for (parser, name, file) in files() {
        let flag = Arc::default();
        let input = parse(&file, name, true, &flag, |_| ()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(input.parser_name(), parser);
        assert!(!flag.load(Relaxed), "{name}: the caller's flag was set");
        if matches!(parser, "GoPro" | "Dji") {
            assert_eq!(input.samples.len(), 1, "{name}");
        }
    }
}

/// The clip's frames and its motion are in tracks of their own: a probe that has read enough of the first reads the other
#[test]
fn a_probe_of_a_blackmagic_clip_reads_a_motion_sample() {
    let frame = boxed(b"bmdf", &[&boxed(b"isoe", &[&800u32.to_be_bytes()])]);
    let file = Mp4 {
        tracks: vec![
            Track { typ: b"vide", handler: "VideoHandle", entry: b"brhq", samples: vec![frame; 3] },
            Track::metadata("Motion data", b"mebx", vec![motion_sample(b"mogy"); 3]),
        ],
        udta: boxed(b"free", &[b"Blackmagic Design braw_compression_ratio"]),
        ..Default::default()
    }.bytes();
    let input = parse(&file, "A001.braw", true, &Arc::default(), |_| ()).unwrap();
    assert_eq!(input.parser_name(), "BlackmagicBraw");
    let gyro: Vec<usize> = input.samples.iter()
        .filter_map(|x| x.tag_map.as_ref()?.get(&tags_impl::GroupId::Gyroscope))
        .filter_map(|map| tags_impl::GetWithType::get_t(map, tags_impl::TagId::Data) as Option<&Vec<tags_impl::TimeVector3<f64>>>)
        .map(Vec::len).collect();
    assert_eq!((input.samples.len(), gyro), (2, vec![1]), "the clip's sample and a frame's, and a reading");
}

/// A folder of its own for a test's files, which goes with it
struct Folder(std::path::PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("telemetry-parser-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    /// Writes the file `name` and gives its path
    fn write(&self, name: &str, data: &[u8]) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, data).unwrap();
        path.to_str().unwrap().to_owned()
    }
}
impl Drop for Folder {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

/// The groups of readings and how many are in each, of the log found beside a video without telemetry of its own
fn of_sidecar(folder: &Folder, options: InputOptions) -> Vec<(tags_impl::GroupId, usize)> {
    use tags_impl::{GetWithType, GroupId, TagId, TimeVector3};
    let video = video_without_telemetry();
    let path = folder.write("clip.mp4", &video);
    let input = Input::from_stream_with_options(&mut Cursor::new(&video), video.len() as u64, &path, |_| (), Arc::default(), options).unwrap();
    let map = input.samples[0].tag_map.as_ref().unwrap();
    [GroupId::Gyroscope, GroupId::Accelerometer].into_iter()
        .filter_map(|group| {
            let readings = map.get(&group)?.get_t(TagId::Data) as Option<&Vec<TimeVector3<f64>>>;
            Some((group, readings?.len()))
        }).collect()
}

fn video_without_telemetry() -> Vec<u8> {
    Mp4::of("VideoHandler", b"none", Vec::new()).bytes()
}

#[test]
fn a_log_beside_the_video_is_read_by_the_callers_options() {
    use tags_impl::GroupId;
    let folder = Folder::new("sidecar");
    let row = |i: u32| format!("{i},{},1,2,3,4,5,6\n", i * 1000);
    let log = (0..100).map(row).collect::<String>();
    folder.write("clip.csv", format!("loopIteration,time,gyroADC[0],gyroADC[1],gyroADC[2],accSmooth[0],accSmooth[1],accSmooth[2]\n{log}").as_bytes());

    assert_eq!(of_sidecar(&folder, InputOptions::default()), [(GroupId::Gyroscope, 100), (GroupId::Accelerometer, 100)]);
    let probe = InputOptions { probe_only: true, ..Default::default() };
    assert_eq!(of_sidecar(&folder, probe), [(GroupId::Gyroscope, 1), (GroupId::Accelerometer, 1)]);
    let gyroscope = InputOptions { tag_whitelist: [TagFilter::EntireGroup(GroupId::Gyroscope)].into(), ..Default::default() };
    assert_eq!(of_sidecar(&folder, gyroscope), [(GroupId::Gyroscope, 100)]);
}

#[test]
fn a_file_its_parser_cant_read_is_an_error_that_names_it() {
    // An Insta360 footer that states a trailer larger than the file
    let mut file = vec![0; 64];
    file.extend([0; 32]);
    file.extend(u32::MAX.to_le_bytes());
    file.extend(3u32.to_le_bytes());
    file.extend(insta360::MAGIC);
    let error = parse(&file, "VID_1.insv", false, &Arc::default(), |_| ()).err().expect("the file is damaged");
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert!(error.to_string().contains("VID_1.insv") && error.to_string().contains("Insta360"), "{error}");
}

#[test]
fn a_file_of_no_known_format_is_an_error() {
    let error = parse(&[7; 4096], "clip.mp4", false, &Arc::default(), |_| ()).err().unwrap();
    assert_eq!(error.to_string(), "Unsupported file format");
}
