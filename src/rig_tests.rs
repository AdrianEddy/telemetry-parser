// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2026 Adrian <adrian.eddy at gmail>

//! What a host asks before it reads a file's telemetry: whether a rig can be in it, and what its other file is called

use std::io::{Cursor, Error};

use super::*;
use crate::test_files::{Mp4, Watched, boxed};

fn stated(file: &[u8]) -> bool {
    is_stated(&mut Cursor::new(file), file.len() as u64).unwrap()
}

fn plain() -> Mp4 {
    named("VideoHandler")
}

fn named(handler: &'static str) -> Mp4 {
    Mp4::of(handler, b"none", Vec::new())
}

fn vuze_boxes(names: &[&[u8; 4]]) -> Vec<u8> {
    names.iter().flat_map(|name| boxed(name, &[&[1; 20]])).collect()
}

#[test]
fn every_camera_of_rigs_is_told_by_its_mark() {
    for handler in ["CAM meta", "DJI meta", "GoPro MET", "\u{b}GoPro MET  "] {
        assert!(stated(&named(handler).bytes()), "{handler:?}");
    }
    assert!(stated(&Mp4 { udta: vuze_boxes(&crate::vuze::BOXES), ..plain() }.bytes()), "Vuze");
    assert!(stated(&Mp4 { udta: boxed(b"GPMF", &[b"DEVC"]), ..plain() }.bytes()), "a GoPro rewrapped without its track");
    // After the index, where the camera writes it
    assert!(stated(&Mp4 { tail: boxed(b"kfix", &[&[1; 40], b"QooCam EGO", &[0; 20]]), ..plain() }.bytes()), "KanDao");
    assert!(stated(&[plain().bytes(), [0; 40].to_vec(), crate::insta360::MAGIC.to_vec()].concat()), "Insta360");
}

#[test]
fn a_file_without_a_mark_states_nothing() {
    assert!(!stated(&plain().bytes()));
    for handler in ["GoPro TCD", "CAM dbgi", "Core Media Metadata", ""] {
        assert!(!stated(&named(handler).bytes()), "{handler:?}");
    }
    assert!(!stated(&Mp4 { udta: vuze_boxes(&crate::vuze::BOXES[1..]), ..plain() }.bytes()), "three of the Vuze's boxes");
    assert!(!stated(&Mp4 { tail: boxed(b"kfix", &[b"QooCam 3"]), ..plain() }.bytes()), "a KanDao without a known rig");
    // The marks as bytes of a picture, which a search of the file's ends finds
    let media = [&b"bmdt modl slno cali QooCam EGO GoPro MET djmd CAM meta"[..], crate::insta360::MAGIC].concat();
    assert!(!stated(&Mp4 { media, ..plain() }.bytes()));
    assert!(!stated(b""));
    assert!(!stated(&[0xff; 4096]));
    assert!(!stated(&plain().bytes()[..60]), "a file cut in its boxes");
}

#[test]
fn asking_reads_no_media() {
    let file = Mp4 { media: vec![0; 32 << 20], udta: vuze_boxes(&crate::vuze::BOXES), ..plain() }.bytes();
    let mut stream = Watched::new(Cursor::new(&file));
    assert!(is_stated(&mut stream, file.len() as u64).unwrap());
    assert!(stream.bytes_read() < 1024, "{} bytes", stream.bytes_read());
    // Each a round trip from a cloud drive: the footer, and one for each of the 14 boxes, no more
    assert_eq!(stream.reads.len(), 1 + 14 + 1, "{:?}", stream.reads);
}

/// What damage leaves of a box ends the walk, and no size takes it past the box it is in
#[test]
fn a_damaged_box_ends_the_walk() {
    let ending = |box_: &[u8]| [plain().bytes(), box_.to_vec()].concat();
    for tail in [&[0, 0, 0][..], &[0, 0, 0, 0], &[0, 0, 0, 4, b'm', b'o', b'o', b'v'], &[0, 0, 0, 1, b'm', b'o', b'o', b'v'], &[0xff; 9]] {
        assert!(!stated(&ending(tail)), "{tail:?}");
    }
    // A box without a size of its own is the rest of the one it is in
    let mut open = boxed(b"kfix", &[b"QooCam EGO"]);
    open[..4].fill(0);
    assert!(stated(&ending(&open)));
    let within = Mp4 { udta: vec![0; 5], ..plain() }.bytes();
    assert!(!stated(&within));
}

#[test]
fn a_stream_that_fails_is_an_error() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> Result<usize> { Err(Error::other("offline")) }
    }
    impl Seek for Broken {
        fn seek(&mut self, _: SeekFrom) -> Result<u64> { Ok(0) }
    }
    assert_eq!(is_stated(&mut Broken, 1 << 20).unwrap_err().to_string(), "offline");
}

fn partner(path: &str) -> Option<(SiblingRole, SiblingDir, String)> {
    partner_by_name(path).map(|hint| (hint.role, hint.directory, hint.file_name))
}

#[test]
fn a_fusions_halves_name_each_other() {
    let relative = |folder: &str| SiblingDir::Relative(format!("../{folder}"));
    assert_eq!(partner("card/103GFRNT/GPFR4425.MP4"), Some((SiblingRole::Back, relative("103GBACK"), "GPBK4425.MP4".into())));
    assert_eq!(partner("card\\103GBACK\\GPBK4425.MP4"), Some((SiblingRole::Front, relative("103GFRNT"), "GPFR4425.MP4".into())));
    // The recording's further chapters
    assert_eq!(partner("103GFRNT/GF010002.MP4"), Some((SiblingRole::Back, relative("103GBACK"), "GB010002.MP4".into())));
    assert_eq!(partner("103GBACK/gb120002.mp4"), Some((SiblingRole::Front, relative("103GFRNT"), "GF120002.mp4".into())));
    // Moved out of the camera's folders, and as a trim of it is named
    // A date is no number of a Fusion's
    for name in ["GB20240101.mp4", "GF20240101.mp4", "GPFR20240101.mp4"] { assert_eq!(partner(name), None, "{name}"); }
    assert_eq!(partner("clips/gpfr4425_trimmed.mp4"), Some((SiblingRole::Back, SiblingDir::Same, "GPBK4425_trimmed.mp4".into())));
    for other in ["103GFRNT/GPFR4425.THM", "103GFRNT/GPFR4425.LRV", "GOPR4425.MP4", "GPFRONT1.MP4", "GPFR44.MP4", "GP014425.MP4", "GF010002.JPG", "GF0100.MP4", "GH010002.MP4", "GBack0002.mp4"] {
        assert_eq!(partner(other), None, "{other}");
    }
}

#[test]
fn an_insta360_pair_is_told_by_the_name_the_camera_writes() {
    let back = Some((SiblingRole::Back, SiblingDir::Same, "VID_20250416_143628_10_005.insv".into()));
    assert_eq!(partner("a/VID_20250416_143628_00_005.insv"), back);
    assert_eq!(partner("VID_20250416_143628_10_005.INSV"), Some((SiblingRole::Front, SiblingDir::Same, "VID_20250416_143628_00_005.INSV".into())));
    // The lens field is the one before the sequence number, whatever else the name holds
    assert_eq!(partner("VID_00_20230101_120000_10_001.insv").map(|p| p.2).as_deref(), Some("VID_00_20230101_120000_00_001.insv"));
    let others = [
        "VID_00_20230101_120000_001.insv", "VID_20230101_120000_00_001_cut.insv", "take_00_001.360",
        "recording_10_001.mp4", "PRO_VID_20250416_143628_10_053.mp4", "LRV_20250416_143628_11_005.insv", "cam_2026-11-23_00_30.mp4", "00.insv", "ünï_ü0_1.insv", "",
    ];
    for other in others {
        assert_eq!(partner(other), None, "{other}");
    }
}

/// The name alone and the file's own statement name the same other file
#[test]
fn the_name_and_the_trailer_agree_on_the_partner() {
    let name = "VID_20250416_143628_00_005.insv";
    assert_eq!(partner_by_name(name), crate::insta360::rig::sibling_hint(0, 2, &format!("/DCIM/Camera01/{name}")));
}

#[test]
fn a_camera_is_named_with_its_maker_once() {
    use crate::util::camera_name;
    assert_eq!(camera_name("GoPro", "GoPro Max"), "GoPro Max");
    assert_eq!(camera_name("GOPRO", "GoPro Max"), "GoPro Max");
    assert_eq!(camera_name("DJI", "Osmo 360"), "DJI Osmo 360");
    assert_eq!(camera_name("Insta", "Insta360 X4"), "Insta Insta360 X4", "a whole word, not the start of one");
    assert_eq!(camera_name(" Apple ", " iPhone 15 Pro "), "Apple iPhone 15 Pro");
    assert_eq!(camera_name("Insta360", "Antigravity A1"), "Antigravity A1", "a maker of its own");
    assert_eq!(camera_name("Sony", ""), "Sony");
    assert_eq!(camera_name("", "X5"), "X5");
    assert_eq!(camera_name("Łódź", "Łó"), "Łódź Łó");
}

/// What a host fetches ahead is what the parse then reads of the telemetry
#[test]
fn the_ranges_ahead_are_the_samples_the_parse_reads() {
    let samples: Vec<Vec<u8>> = (0..40).map(|i| if i == 7 { vec![0; 4] } else { crate::test_files::gpmf_packet() }).collect();
    let file = Mp4 { media: vec![0; 24 << 20], ..Mp4::of("GoPro MET", b"gpmd", samples) }.bytes();
    let size = file.len() as u64;
    let ranges = crate::util::telemetry_ranges(&mut Cursor::new(&file), size);
    assert_eq!(ranges.len(), 39, "all but the empty one");

    let mut stream = Watched::new(Cursor::new(&file));
    let options = crate::InputOptions { dont_look_for_sidecar_files: true, ..Default::default() };
    crate::Input::from_stream_with_options(&mut stream, size, "GX010001.MP4", |_| (), Default::default(), options).unwrap();
    let read: Vec<_> = stream.reads.iter().filter(|r| ranges.contains(r)).cloned().collect();
    assert_eq!(read, ranges);
}

/// Of a recording cut short, what is there
#[test]
fn a_range_past_the_end_of_the_file_is_none() {
    let packets = vec![crate::test_files::gpmf_packet(); 4];
    let file = Mp4::of("GoPro MET", b"gpmd", packets).bytes();
    let ranges = |size: u64| crate::util::telemetry_ranges(&mut Cursor::new(&file), size);
    let whole = ranges(file.len() as u64);
    assert_eq!(whole.len(), 4);
    // The samples' table places two of them past where the file ends
    let mut cut = file.clone();
    let table = memchr::memmem::find(&cut, b"stco").unwrap() + 12;
    for entry in [2, 3] {
        cut[table + entry * 4..table + entry * 4 + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    }
    assert_eq!(crate::util::telemetry_ranges(&mut Cursor::new(&cut), cut.len() as u64), whole[..2]);
}

#[test]
fn a_file_that_is_no_mp4_has_no_ranges() {
    let file = vec![0; 1 << 20];
    let mut stream = Watched::new(Cursor::new(&file));
    assert_eq!(crate::util::telemetry_ranges(&mut stream, file.len() as u64), []);
    assert!(stream.bytes_read() < 64, "{} bytes", stream.bytes_read());
}
