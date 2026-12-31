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

/// The seven formats whose probes ended by setting the caller's flag beside GoPro's, DJI's and Blackmagic's: a file of
/// `count` samples with what their parsers take for one
fn probed(count: usize) -> Vec<(&'static str, &'static str, Vec<u8>)> {
    use prost::Message;
    let mp4 = |handler, entry, sample: Vec<u8>, mark: &[u8]| {
        Mp4 { udta: boxed(b"free", &[mark]), ..Mp4::of(handler, entry, vec![sample; count]) }.bytes()
    };
    let schema = b"dvtm_ae2504.proto";
    let named = |depth: usize| (0..depth).fold(schema.to_vec(), |inner, _| [&[0x0a, inner.len() as u8][..], &inner].concat());
    let message = gyroflow::gyroflow_proto::Main {
        magic_string: "GyroflowProtobuf".into(),
        frame: Some(gyroflow::gyroflow_proto::FrameMetadata { start_timestamp_us: 1.0, ..Default::default() }),
        ..Default::default()
    };
    let timecode = [&1u32.to_le_bytes()[..], &12u32.to_le_bytes(), &[0, 0], &2500u16.to_le_bytes(), &7u32.to_le_bytes(), &[0; 4]].concat();
    let klv = |key: [u8; 16], value: &[u8]| [&key[..], &[value.len() as u8], value].concat();
    let mut acquisition = [0; 16];
    acquisition[..4].copy_from_slice(&[0x06, 0x0e, 0x2b, 0x34]);
    let ancillary = [0x06, 0x0e, 0x2b, 0x34, 0x01, 0x02, 0x01, 0x01, 0x0d, 0x01, 0x03, 0x01, 0x17, 0x01, 0x02, 0x01];
    let mxf = [klv([0x06, 0x0e, 0x2b, 0x34, 2, 5, 1, 1, 0x0d, 1, 2, 1, 1, 5, 1, 0], b"MPC-3628"), klv(ancillary, &[0, 0]).repeat(count)].concat();
    vec![
        ("Canon", "canon.mp4", mp4("cndm", b"cndm", timecode, b"Canon EOS")),
        ("Freefly", "freefly.mp4", mp4("meta", b"mebx", [&b"TYPEc\x01\x00\x01B\0\0\0"[..], &[0; 8]].concat(), b"com.freeflysystems.frame-metadata")),
        ("GyroflowProtobuf", "gyroflow.mp4", mp4("meta", b"gfpb", message.encode_to_vec(), b"GyroflowProtobuf")),
        ("Sony", "C0001.MP4", mp4("meta", b"rtmd", [&[0, 0x1c][..], &[0; 0x1a], &acquisition].concat(), b"manufacturer=\"Sony\"")),
        ("Sony", "C0001.mxf", mxf),
        ("Xtra", "xtra.mp4", mp4("CAM meta", b"xtmd", named(3), b"")),
        ("Zcam", "zcam.mov", mp4("IMVT meta", b"zcmd", vec![0x7a, 4, 0, 0, 0, 0], b"")),
    ]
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

/// Stopped from its progress at the third sample, the walk of a track goes no further
#[test]
fn a_parse_cancelled_on_its_way_reads_no_further_sample() {
    let mut files = probed(500);
    files.push(("GoPro", "GX010001.MP4", gopro(500)));
    files.push(("Dji", "DJI_0001.MP4", Mp4::of("CAM meta", b"djmd", vec![vec![0x0a, 0, 0x7a, 4, 0, 0, 0, 0]; 500]).bytes()));
    files.push(("Camm", "camm.mp4", Mp4::of("camm", b"camm", vec![vec![0; 16]; 500]).bytes()));
    files.push(("ArduPilot", "log.bin", [&[0xA3, 0x95, 0x80, 0x80][..], b"BBnNZType,Length,Name,Format,Columns", &[0; 4096]].concat()));
    for (_, name, file) in files {
        let flag = Arc::new(AtomicBool::new(false));
        let calls = std::cell::Cell::new(0);
        let result = parse(&file, name, false, &flag, |_| {
            calls.set(calls.get() + 1);
            if calls.get() == 3 { flag.store(true, Relaxed); }
        });
        assert_eq!(result.err().map(|e| e.kind()), Some(ErrorKind::Interrupted), "{name}");
        assert_eq!(calls.get(), 3, "{name}");
    }
}

/// A stream that sets the flag once `left` bytes were read, and counts what is read after
struct Stopping<'a> { inner: Cursor<&'a [u8]>, left: usize, flag: Arc<AtomicBool>, after: usize }
impl Read for Stopping<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = self.inner.read(buf)?;
        if self.flag.load(Relaxed) { self.after += n; }
        self.left = self.left.saturating_sub(n);
        if self.left == 0 { self.flag.store(true, Relaxed); }
        Ok(n)
    }
}
impl Seek for Stopping<'_> {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> { self.inner.seek(pos) }
}

/// A text log of `rows` rows after `head`, `row` with the row's number where it has `#`
fn text(head: &str, row: &str, rows: usize) -> Vec<u8> {
    (0..rows).fold(head.as_bytes().to_vec(), |mut log, i| { log.extend(row.replace('#', &i.to_string()).as_bytes()); log })
}

/// The text logs a parser reads row by row, by the name of their parser
fn logs(rows: usize) -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let name = "\"loopIteration\",\"time\",\"gyroADC[0]\",\"gyroADC[1]\",\"gyroADC[2]\"\n";
    vec![
        ("GyroflowGcsv", "log.gcsv", text("GYROFLOW IMU LOG\nversion,1.3\ntscale,0.001\nt,gx,gy,gz\n", "#,1,2,3\n", rows)),
        ("BlackBox", "log.csv", text(name, "#,#,1,2,3\n", rows)),
        ("ArduPilot", "log.log", text("FMT,1\nPARM,1\n", "VSTB,#,1,2,3,4,5,6\n", rows)),
        ("Dji", "flight.csv", text("Clock:Tick,Clock:offsetTime,IMU_ATTI(0):gyroX,IMU_ATTI(0):gyroY,IMU_ATTI(0):gyroZ\n", "1,#,1,2,3\n", rows)),
        ("Runcam", "RC_0001.csv", text("time,x,y,z,ax,ay,az\n", "#,1,2,3,4,5,6\n", rows)),
        ("WitMotion", "log.txt", text("Time(s)\tChipTime\tAngleX(deg)\twx(deg/s)\twy(deg/s)\twz(deg/s)\n", "#\t\t1\t1\t2\t3\n", rows)),
        ("PhoneApps", "sensor_logger.csv", text("SamplingTime, AccelerationX, AccelerationY, AccelerationZ, GyroX, GyroY, GyroZ\n", "#,1,2,3,4,5,6\n", rows)),
        ("PhoneApps", "gyro.csv", text("Time, Rotation Rate (X), Rotation Rate (Y), Rotation Rate (Z)\n", "#,1,2,3\n", rows)),
        ("PhoneApps", "sensor_record.csv", text("Timestamp,Milliseconds,X,Y,Z\n", "1,#,1,2,3\n", rows)),
        ("PhoneApps", "recorder.csv", text("Time,Xg,Yg,Zg,Pitch,Roll,Yaw\n", "#,1,2,3,4,5,6\n", rows)),
    ]
}

#[test]
fn a_log_cancelled_on_its_way_is_read_no_further() {
    // Past the read of the whole file its format is told by, and into the parse
    const INTO: usize = 64 << 10;
    // RunCam's and this Blackbox's logs are in memory by then
    let of_rows = logs(100_000).into_iter().filter(|(parser, ..)| *parser != "Runcam");
    let zeros = |head: &[u8]| [head, &vec![0; 1 << 20]].concat();
    let binary = [
        ("SenseFlow", "log.bin", zeros(b"SenseFlow   ")),
        ("WitMotion", "log.bin", zeros(&[0x55, 0x51, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x55])),
        ("KanDao", "imu.bin", [&b"KANDAO_IMU_DATA="[..], &[0; 60], b"GYROACC=", &vec![0; 1 << 20]].concat()),
    ];
    for (parser, name, file) in of_rows.chain(binary) {
        let flag = Arc::new(AtomicBool::new(false));
        let mut stream = Stopping { inner: Cursor::new(&file), left: file.len() + INTO, flag: flag.clone(), after: 0 };
        let result = Input::from_stream_with_options(&mut stream, file.len() as u64, name, |_| (), flag, options(false));
        assert_eq!(result.err().map(|e| e.kind()), Some(ErrorKind::Interrupted), "{parser} {name}");
        assert!(stream.after <= INTO, "{parser} {name}: {} bytes read after the stop", stream.after);
    }
}

/// Whatever a stop makes of a parse, it is a stop: an error of the reader or of the format, or a file read whole
#[test]
fn a_stop_is_interrupted_whatever_it_came_with() {
    struct Fails(Arc<AtomicBool>);
    impl Read for Fails {
        fn read(&mut self, _: &mut [u8]) -> Result<usize> { self.0.store(true, Relaxed); Err(Error::other("the drive is gone")) }
    }
    impl Seek for Fails {
        fn seek(&mut self, _: SeekFrom) -> Result<u64> { Ok(0) }
    }
    let flag = Arc::new(AtomicBool::new(false));
    let kind = |result: Result<Input>| result.err().map(|e| e.kind());
    assert_eq!(kind(Input::from_stream(&mut Fails(flag.clone()), 4096, "clip.mp4", |_| (), flag)), Some(ErrorKind::Interrupted));

    // Set before the call, nothing of the file is read
    let file = vec![7; 4096];
    let mut stream = Watched::new(Cursor::new(&file));
    let set = Arc::new(AtomicBool::new(true));
    assert_eq!(kind(Input::from_stream_with_options(&mut stream, 4096, "clip.mp4", |_| (), set, options(false))), Some(ErrorKind::Interrupted));
    assert_eq!(stream.bytes_read(), 0);

    // Set while the file's two ends are read: of no format, but nobody knows yet
    let flag = Arc::new(AtomicBool::new(false));
    let mut stream = Stopping { inner: Cursor::new(&file), left: 100, flag: flag.clone(), after: 0 };
    assert_eq!(kind(Input::from_stream_with_options(&mut stream, 4096, "clip.mp4", |_| (), flag, options(false))), Some(ErrorKind::Interrupted));
}

fn gyroscope_readings(input: &Input) -> usize {
    use tags_impl::{GetWithType, GroupId, TagId, TimeVector3};
    input.samples.iter()
        .filter_map(|x| x.tag_map.as_ref()?.get(&GroupId::Gyroscope)?.get_t(TagId::Data) as Option<&Vec<TimeVector3<f64>>>)
        .map(Vec::len).sum()
}

/// The power goes while a camera writes its log, which then ends within a row
#[test]
fn a_log_cut_off_in_a_row_keeps_the_rows_before_it() {
    for (parser, name, mut file) in logs(100) {
        let whole = parse(&file, name, false, &Arc::default(), |_| ()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((whole.parser_name(), gyroscope_readings(&whole)), (parser, 100), "{name}");
        file.extend_from_slice(if parser == "ArduPilot" { b"VSTB,100,1,2,3,4,5,-" } else { b"100" });
        let cut = parse(&file, name, false, &Arc::default(), |_| ()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(gyroscope_readings(&cut), 100, "{name}");
        assert_eq!((cut.camera_type(), cut.camera_model()), (whole.camera_type(), whole.camera_model()), "{name}");
    }
}

#[test]
fn a_log_none_of_whose_rows_can_be_read_is_an_error() {
    for (name, file) in [
        ("RC_0001.csv", text("time,x,y,z,ax,ay,az\n", "#,?,?,?,?,?,?\n", 20)),
        ("log.log", text("FMT,1\nPARM,1\n", "VSTB,#,?,?,?,?,?,?\n", 20)),
        ("log.gcsv", text("GYROFLOW IMU LOG\nversion,1.3\nt,gx,gy,gz\n", "?,1,2,3\n", 20)),
    ] {
        let error = parse(&file, name, false, &Arc::default(), |_| ()).err().unwrap_or_else(|| panic!("{name} was read"));
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{name}");
    }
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

#[test]
fn a_probe_of_a_track_reads_its_first_sample_alone() {
    for (parser, name, file) in probed(3) {
        let of = |probe_only| {
            let flag = Arc::default();
            let input = parse(&file, name, probe_only, &flag, |_| ()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(input.parser_name(), parser);
            assert!(!flag.load(Relaxed), "{name}: the caller's flag was set");
            input.samples.len()
        };
        assert_eq!((of(false), of(true)), (3, 1), "{name}");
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
