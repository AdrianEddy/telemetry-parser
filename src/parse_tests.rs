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

/// A text log: its parser, its name, what is before its rows, and a row with the turn 1, 2, 3 and its time, `#`: a number
/// from 1000, or `@`: a time of day (`$` with a colon before the milliseconds)
struct Log<'a>(&'static str, &'static str, &'static str, &'a str);

impl Log<'_> {
    fn row(&self, i: usize) -> String {
        let time = |dot| format!("10:{:02}:{:02}{dot}{:03}", i / 60_000, i / 1000 % 60, i % 1000);
        self.3.replace('#', &(1000 + i).to_string()).replace('@', &time('.')).replace('$', &time(':'))
    }
    fn of_rows(&self, rows: usize) -> Vec<u8> {
        (0..rows).fold(self.2.as_bytes().to_vec(), |mut log, i| { log.extend(self.row(i).as_bytes()); log })
    }
}

/// A log per parser of one, and per form it reads
fn logs() -> Vec<Log<'static>> {
    vec![
        Log("GyroflowGcsv", "log.gcsv", "GYROFLOW IMU LOG\nversion,1.3\ntscale,0.001\nt,gx,gy,gz,ax,ay,az\n", "#,1,2,3,4,5,6\n"),
        Log("BlackBox", "log.csv", "\"loopIteration\",\"time\",\"gyroADC[0]\",\"gyroADC[1]\",\"gyroADC[2]\"\n", "#,#,1,2,3\n"),
        Log("ArduPilot", "log.log", "FMT,1\nPARM,1\n", "VSTB,#,1,2,3,4,5,6\n"),
        Log("Dji", "flight.csv", "Clock:Tick,Clock:offsetTime,IMU_ATTI(0):gyroX,IMU_ATTI(0):gyroY,IMU_ATTI(0):gyroZ\n", "1,#,1,2,3\n"),
        Log("Runcam", "RC_0001.csv", "time,x,y,z,ax,ay,az\n", "#,1,2,3,4,5,6\n"),
        Log("WitMotion", "log.txt", "Time(s)\tChipTime\tAngleX(deg)\twx(deg/s)\twy(deg/s)\twz(deg/s)\n", "#\t2024-05-01 @\t1\t1\t2\t3\n"),
        Log("WitMotion", "log2.txt", "Date Time ax ay az wx wy wz AngleX AngleY AngleZ\n", "2024-05-01 @ 4 5 6 1 2 3 7 8 9\n"),
        Log("WitMotion", "log3.txt", "time\tAccX(g)\tAccY(g)\tAccZ(g)\tAsX(°/s)\tAsY(°/s)\tAsZ(°/s)\n", "2024-05-01 $\t4\t5\t6\t1\t2\t3\n"),
        Log("WitMotion", "log4.txt", "Time\tChip Time()\tAngular velocity X(°/s)\tAngular velocity Y(°/s)\tAngular velocity Z(°/s)\tQuaternions 0()\n", "#\t2024-05-01 $\t1\t2\t3\t1\n"),
        Log("PhoneApps", "sensor_logger.csv", "SamplingTime, AccelerationX, AccelerationY, AccelerationZ, GyroX, GyroY, GyroZ\n", "#,4,5,6,1,2,3\n"),
        Log("PhoneApps", "gyro.csv", "Time, Rotation Rate (X), Rotation Rate (Y), Rotation Rate (Z)\n", "#,1,2,3\n"),
        Log("PhoneApps", "sensor_record.csv", "Timestamp,Milliseconds,X,Y,Z\n", "1,#,1,2,3\n"),
        Log("PhoneApps", "recorder.csv", "Time,Xg,Yg,Zg,Pitch,Roll,Yaw\n", "#,4,5,6,1,2,3\n"),
        Log("PhoneApps", "Gyroscope.csv", "time,seconds_elapsed,z,y,x\n", "#,#,1,2,3\n"),
    ]
}

#[test]
fn a_log_cancelled_on_its_way_is_read_no_further() {
    // Past the read of the whole file its format is told by, and into the parse
    const INTO: usize = 64 << 10;
    // These are in memory by then
    const IN_MEMORY: [&str; 4] = ["RC_0001.csv", "log2.txt", "log3.txt", "log4.txt"];
    let of_rows = logs().into_iter().filter(|log| !IN_MEMORY.contains(&log.1)).map(|log| (log.0, log.1, log.of_rows(100_000)));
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

/// A stream whose drive is gone once `left` bytes were read, `flag` set by it
struct Fails<'a> { inner: Cursor<&'a [u8]>, left: usize, flag: Option<Arc<AtomicBool>> }
impl Read for Fails<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.left == 0 && !buf.is_empty() {
            if let Some(flag) = &self.flag { flag.store(true, Relaxed); }
            return Err(Error::other("the drive is gone"));
        }
        let most = buf.len().min(self.left);
        let n = self.inner.read(&mut buf[..most])?;
        self.left -= n;
        Ok(n)
    }
}
impl Seek for Fails<'_> {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> { self.inner.seek(pos) }
}

/// Wherever in its file a parse is when the drive goes, it is an error, or a stop where the drive went by one
#[test]
fn a_reader_that_fails_on_the_way_fails_the_parse() {
    let of_logs = logs().into_iter().map(|log| (log.0, log.1, log.of_rows(100)));
    for (parser, name, file) in files().into_iter().chain(probed(3)).chain(of_logs) {
        let mut whole = Watched::new(Cursor::new(&file[..]));
        Input::from_stream_with_options(&mut whole, file.len() as u64, name, |_| (), Arc::default(), options(false)).unwrap();
        let bytes = whole.bytes_read() as usize;
        for left in (0..bytes).step_by(bytes.div_ceil(60)).chain([bytes - 1]) {
            for (stops, expected) in [(false, ErrorKind::Other), (true, ErrorKind::Interrupted)] {
                let flag = Arc::new(AtomicBool::new(false));
                let mut stream = Fails { inner: Cursor::new(&file), left, flag: stops.then(|| flag.clone()) };
                let result = Input::from_stream_with_options(&mut stream, file.len() as u64, name, |_| (), flag, options(false));
                assert_eq!(result.err().map(|e| e.kind()), Some(expected), "{parser} {name}, after {left} of {bytes} bytes");
            }
        }
    }
}

/// Whatever a stop makes of a parse, it is a stop: an error of the reader or of the format, or a file read whole
#[test]
fn a_stop_is_interrupted_whatever_it_came_with() {
    let flag = Arc::new(AtomicBool::new(false));
    let kind = |result: Result<Input>| result.err().map(|e| e.kind());
    let mut fails = Fails { inner: Cursor::new(&[]), left: 0, flag: Some(flag.clone()) };
    assert_eq!(kind(Input::from_stream(&mut fails, 4096, "clip.mp4", |_| (), flag)), Some(ErrorKind::Interrupted));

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

fn gyroscope_readings(input: &Input) -> Vec<tags_impl::TimeVector3<f64>> {
    use tags_impl::{GetWithType, GroupId, TagId, TimeVector3};
    input.samples.iter()
        .filter_map(|x| x.tag_map.as_ref()?.get(&GroupId::Gyroscope)?.get_t(TagId::Data) as Option<&Vec<TimeVector3<f64>>>)
        .flatten().cloned().collect()
}

/// The power goes while a camera writes its log, which then ends anywhere in a row
#[test]
fn a_log_cut_off_in_a_row_keeps_the_rows_before_it() {
    for log in logs() {
        let Log(parser, name, ..) = log;
        let read = |file: &[u8]| parse(file, name, false, &Arc::default(), |_| ()).unwrap_or_else(|e| panic!("{name}: {e}"));
        let (file, row) = (log.of_rows(100), log.row(100));
        let (whole, longer) = (read(&file), read(&log.of_rows(101)));
        assert_eq!((whole.parser_name(), gyroscope_readings(&whole).len()), (parser, 100), "{name}");
        let duration = |input: &Input| input.samples[0].duration_ms;
        assert!(duration(&whole) >= 0.0, "{name}");
        for at in 1..row.len() {
            let cut = read(&[&file, &row.as_bytes()[..at]].concat());
            let of = format!("{name}, a last row of {:?}", &row[..at]);
            let readings = gyroscope_readings(&cut);
            assert!([100, 101].contains(&readings.len()), "{of}: {} readings", readings.len());
            assert!(readings.iter().all(|r| (r.x, r.y, r.z) == (readings[0].x, readings[0].y, readings[0].z)), "{of}: {:?}", readings.last());
            assert!([duration(&whole), duration(&longer)].contains(&duration(&cut)), "{of}: {}", duration(&cut));
            assert_eq!((cut.camera_type(), cut.camera_model()), (whole.camera_type(), whole.camera_model()), "{of}");
        }
    }
}

/// A damaged sector has a few bytes of its own
#[test]
fn a_log_with_a_few_damaged_bytes_keeps_its_other_rows() {
    for log in logs() {
        let file = [log.of_rows(100), vec![0xff, 0xfe, 0x80, b'\n'], log.row(100).into_bytes()].concat();
        let input = parse(&file, log.1, false, &Arc::default(), |_| ()).unwrap_or_else(|e| panic!("{}: {e}", log.1));
        assert_eq!(gyroscope_readings(&input).len(), 101, "{}", log.1);
    }
    // In the header of a .gcsv
    let file = [&b"GYROFLOW IMU LOG\nversion,1.3\nnote,\xff\xfe\nid,a_camera\ntscale,0.001\nt,gx,gy,gz\n"[..], b"1,1,2,3\n"].concat();
    let input = parse(&file, "log.gcsv", false, &Arc::default(), |_| ()).unwrap();
    assert_eq!((input.camera_model().map(|x| x.as_str()), gyroscope_readings(&input).len()), (Some("a camera"), 1));
}

#[test]
fn a_log_none_of_whose_rows_can_be_read_is_an_error() {
    // DJI's has rows without the readings of these columns: they are other modules'
    for log in logs().into_iter().filter(|log| log.0 != "Dji") {
        let row = log.3.replace(|c: char| ('1'..='9').contains(&c), "?");
        let error = parse(&Log(log.0, log.1, log.2, &row).of_rows(20), log.1, false, &Arc::default(), |_| ()).err();
        assert_eq!(error.unwrap_or_else(|| panic!("{} was read", log.1)).kind(), ErrorKind::InvalidData, "{}", log.1);
    }
}

#[test]
fn a_scale_that_is_no_number_is_an_error() {
    for scale in ["tscale", "gscale", "ascale", "mscale"] {
        let file = format!("GYROFLOW IMU LOG\nversion,1.3\n{scale},abc\nt,gx,gy,gz\n1,1,2,3\n");
        let error = parse(file.as_bytes(), "log.gcsv", false, &Arc::default(), |_| ()).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains(scale), "{error}");
    }
}

/// A gyroscope value past its range is none: nor are the row's others another row's
#[test]
fn a_blackbox_reading_out_of_range_is_left_out_alone() {
    let rows = "0,1000,9999,8,8\n1,2000,1,2,3\n2,3000,9999,8,8\n";
    let file = format!("loopIteration,time,gyroADC[0],gyroADC[1],gyroADC[2]\n{rows}");
    let input = parse(file.as_bytes(), "log.csv", false, &Arc::default(), |_| ()).unwrap();
    let readings = gyroscope_readings(&input);
    assert_eq!(readings.iter().map(|r| [r.x, r.y, r.z]).collect::<Vec<_>>(), [[1.0, 2.0, 3.0]]);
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
    assert_eq!((error.kind(), error.to_string().as_str()), (ErrorKind::Unsupported, "Unsupported file format"));
}

/// A phone's app writes a file per sensor, the gyroscope's calibrated and as it came: the latter is taken where it has readings
#[test]
fn an_android_recording_keeps_the_readings_of_the_file_that_has_them() {
    const HEAD: &str = "time,seconds_elapsed,z,y,x\n";
    let rows = |z: &str| (0..100).map(|i| format!("{},{i},{z},2,1\n", 1000 + i)).collect::<String>();
    let z_of = |uncalibrated: &str| {
        let folder = Folder::new("android");
        let calibrated = format!("{HEAD}{}", rows("3"));
        let path = folder.write("Gyroscope.csv", calibrated.as_bytes());
        folder.write("GyroscopeUncalibrated.csv", format!("{HEAD}{uncalibrated}").as_bytes());
        let input = Input::from_stream(&mut Cursor::new(calibrated.as_bytes()), calibrated.len() as u64, &path, |_| (), Arc::default()).unwrap();
        let readings = gyroscope_readings(&input);
        (readings.len(), readings[0].z)
    };
    assert_eq!(z_of(""), (100, 3.0), "the header alone");
    assert_eq!(z_of("1000,0,"), (100, 3.0), "cut in its first row");
    assert_eq!(z_of(&rows("4")), (100, 4.0), "whole");
}

#[test]
fn a_recording_none_of_whose_files_has_readings_is_an_error() {
    let numbers = "1,,3,1000\n".repeat(30);
    for (name, others, log) in [
        ("Gyroscope.csv", ["GyroscopeUncalibrated.csv", "Accelerometer.csv"], "time,seconds_elapsed,z,y,x\n1000,1,?,?,?\n".to_owned()),
        ("VID_1gyro.csv", ["VID_1accel.csv", "VID_1magnetic.csv"], numbers),
    ] {
        let folder = Folder::new(name);
        let path = folder.write(name, log.as_bytes());
        for other in others { folder.write(other, log.as_bytes()); }
        let result = Input::from_stream(&mut Cursor::new(log.as_bytes()), log.len() as u64, &path, |_| (), Arc::default());
        assert_eq!(result.err().map(|e| e.kind()), Some(ErrorKind::InvalidData), "{name}");
    }
}

#[test]
fn an_opencamera_recordings_length_is_from_its_first_reading_to_its_last() {
    let folder = Folder::new("opencamera");
    let log = (0..100).map(|i| format!("1,2,3,{}\n", 5_000_000_000u64 + i * 10_000_000)).collect::<String>();
    let path = folder.write("VID_1gyro.csv", log.as_bytes());
    let input = Input::from_stream(&mut Cursor::new(log.as_bytes()), log.len() as u64, &path, |_| (), Arc::default()).unwrap();
    assert_eq!(gyroscope_readings(&input).len(), 100);
    assert!((input.samples[0].duration_ms - 990.0).abs() < 1e-6, "{}", input.samples[0].duration_ms);
}

/// A network's stream gives a read less than it asks for
#[test]
fn a_stream_of_short_reads_is_read_whole() {
    struct Short<'a>(Cursor<&'a [u8]>);
    impl Read for Short<'_> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> { let most = buf.len().min(100); self.0.read(&mut buf[..most]) }
    }
    impl Seek for Short<'_> {
        fn seek(&mut self, pos: SeekFrom) -> Result<u64> { self.0.seek(pos) }
    }
    let of_logs = logs().into_iter().map(|log| (log.0, log.1, log.of_rows(100)));
    for (parser, name, file) in files().into_iter().chain(probed(3)).chain(of_logs) {
        let whole = parse(&file, name, false, &Arc::default(), |_| ()).unwrap();
        let input = Input::from_stream_with_options(&mut Short(Cursor::new(&file)), file.len() as u64, name, |_| (), Arc::default(), options(false))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((input.parser_name(), input.samples.len()), (parser, whole.samples.len()), "{name}");
        assert_eq!(gyroscope_readings(&input).len(), gyroscope_readings(&whole).len(), "{name}");
    }
}

/// A reading's time is in seconds and a sample's in milliseconds, whatever unit the log's rows are in
#[test]
fn a_logs_length_is_in_milliseconds() {
    let mut stated = 0;
    for log in logs() {
        let input = parse(&log.of_rows(100), log.1, false, &Arc::default(), |_| ()).unwrap();
        let length = input.samples[0].duration_ms;
        // These state none
        if matches!(log.0, "GyroflowGcsv" | "BlackBox" | "ArduPilot" | "Runcam") { assert_eq!(length, 0.0, "{}", log.1); continue; }
        let readings = gyroscope_readings(&input);
        let of_readings = (readings[99].t - readings[0].t) * 1000.0;
        assert!((length - of_readings).abs() < 1e-3 && length > 0.0, "{}: {length} ms, its readings' {of_readings}", log.1);
        stated += 1;
    }
    assert_eq!(stated, 10);
}

/// The text of a SenseFlow's header names the device; its readings don't depend on it
#[test]
fn a_damaged_name_in_a_senseflows_header_costs_no_reading() {
    use tags_impl::{GetWithType, GroupId, TagId};
    let mut header = [&b"SenseFlow\xff  1\xfe\xff2"[..], &[0; 496]].concat();
    header[92] = 200; // Hz
    // A gyroscope's reading: its mark, what it holds, the values and their sum
    let packet = [0xaa, 0x55, 0b10, 1, 0, 2, 0, 3, 0, 6];
    for packets in [0, 3] {
        let file = [&header[..], &packet.repeat(packets)].concat();
        let input = parse(&file, "log.bin", false, &Arc::default(), |_| ()).unwrap();
        assert_eq!((input.parser_name(), gyroscope_readings(&input).len()), ("SenseFlow", packets));
        let named = input.samples[0].tag_map.as_ref().unwrap()[&GroupId::Default].get_t(TagId::Metadata) as Option<&serde_json::Value>;
        let named = named.unwrap();
        assert_eq!((named["brand"].as_str(), named["version"].as_str()), (Some("SenseFlow\u{fffd}  "), Some("1\u{fffd}\u{fffd}2")));
        assert!(input.samples[0].duration_ms >= 0.0, "{packets} packets");
    }
}
