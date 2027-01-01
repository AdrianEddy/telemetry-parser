// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the box of a 360 GoPro states of the camera, and which device of it says so

use std::path::Path;

use video_types::geometry::ProjectionKind;

use super::build::*;
use crate::rig::CameraRig;

/// The rig of the clip at `path` with the box `gpmf`.
fn rig(path: &str, gpmf: &[u8], picture: (u32, u32)) -> Option<CameraRig> {
    super::camera_rig(gpmf, Some(Path::new(path)), picture, &Default::default())
}

fn readout(ms: f32) -> Vec<u8> {
    klv(b"SROT", b'f', 4, 1, &ms.to_be_bytes())
}

/// A Fusion's box, whose settings have these entries and no model.
fn fusion(settings: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let angles = [b"ANGX", b"ANGY", b"ANGZ"].map(|key| f64s(key, &[if key == b"ANGY" { 180.0 } else { 0.1 }]));
    let shifts = [b"SHFX", b"SHFY", b"SHFZ"].map(|key| f64s(key, &[1.5]));
    let window = [u32s(b"CAPW", &[3104]), u32s(b"CAPH", &[3000]), i16s(b"WEWC", &[2704, 3104])];
    let lens = |p: f64| [f64s(b"POLY", &[p, 0.0, 0.0, 0.0, 0.0]), f64s(b"MFOV", &[100.0])];
    vec![
        device("Global Settings", settings),
        device("Geometry Calibrations", &[&window[..], &angles, &shifts].concat()),
        device("Front Lens", &lens(900.0)),
        device("Back Lens", &lens(901.0)),
    ]
}

/// Each half of the pair has the model and the readout that the camera's settings state, and none that another device does:
/// without one it is the 20 ms measured for this mode.
#[test]
fn a_fusions_model_and_readout_are_its_settings_own() {
    let other = device("Another", &[readout(17.0), text(b"MINF", "Another")]);
    for (settings, model, ms) in [(vec![readout(15.0), text(b"MINF", "A Fusion")], "A Fusion", 15.0), (vec![], "Fusion", 20.0)] {
        let gpmf = stream(&[fusion(&settings), vec![other.clone()]].concat());
        for path in ["/DCIM/103GFRNT/GPFR4425.MP4", "/DCIM/103GBACK/GPBK4425.MP4"] {
            let rig = rig(path, &gpmf, (2704, 2624)).unwrap();
            assert_eq!(rig.model, model, "{path}");
            let ProjectionKind::Rig { cameras, .. } = &rig.projection.kind else { panic!("{rig:?}") };
            assert!(cameras.iter().all(|lens| lens.readout == crate::rig::readout(Some(ms))), "{path}: {cameras:?}");
        }
    }
}

/// A name that is filled up with blanks or NULs is the same one, and what a camera had in memory behind a NUL is none of it.
#[test]
fn a_padded_name_is_the_devices() {
    for (name, model) in [
        ("Global Settings ", "MAX2"),
        ("Global Settings\0\0", "MAX2\0\0"),
        (" Global Settings", " MAX2 "),
        ("Global Settings\0old", "MAX2\0C3350000000000"),
    ] {
        let global = [fourcc(b"PRJT", b"EACO"), u32s(b"PMOD", &[48, 2016, 2016, 48]), text(b"MINF", model)];
        let rig = rig("clip.360", &device(name, &global), (5952, 1920)).unwrap_or_else(|| panic!("{name:?}"));
        assert_eq!(rig.model, "MAX2");
    }
}

/// A `.360` clip that doesn't say which model it is of is a 360 clip all the same.
#[test]
fn a_max_without_a_model_has_its_rig() {
    let global = [fourcc(b"PRJT", b"EACO"), u32s(b"PMOD", &[32, 1408, 1376])];
    assert_eq!(rig("clip.360", &device("Global Settings", &global), (4096, 1344)).map(|rig| rig.model).as_deref(), Some("Max"));
}
