// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2026 Adrian <adrian.eddy at gmail>

//! What a DJI clip's calibration slots state, read into a rig: which slot is
//! the body as recorded, how every other slot is labelled, and that nothing
//! the vendor's software decides is stated — [`camera_rig`] on synthetic
//! calibration slots, per lens mode.

use super::*;

/// A readable lens: an equidistant fisheye on a 3840² frame, level, its focal
/// length `fx` telling the families apart.
fn dewarp(fx: f64, yaw: f64) -> RawDewarp {
    RawDewarp {
        fx,
        fy: fx,
        cx: 1920.0,
        cy: 1920.0,
        width: 3840.0,
        height: 3840.0,
        yaw,
        pitch: 90.0,
        ..RawDewarp::default()
    }
}

fn pair(family: Family, fx: f64) -> Pair {
    (family, Some(dewarp(fx, 180.0)), Some(dewarp(fx, 0.0)))
}

/// An Osmo 360's slots in the file's own order: the ladder's label-0 member,
/// the unlabelled rung, the lens guards' and the dive case's calibrations, the
/// unrefined one, then the labelled rungs.
fn osmo_pairs() -> Vec<Pair> {
    vec![
        pair(Family::NativeRefine, 1041.0),
        pair(Family::RefineFar, 1039.0),
        pair(Family::LensGuards, 1060.0),
        pair(Family::AboveWater, 1070.0),
        pair(Family::UnderWater, 1080.0),
        pair(Family::Native, 1038.0),
        pair(Family::RefineFarAt(9.0), 1039.0),
        pair(Family::RefineFarAt(11.0), 1038.5),
        pair(Family::RefineFarAt(12.5), 1038.2),
    ]
}

fn kinds(rig: &CameraRig) -> Vec<VariantKind> {
    rig.variants.iter().map(|v| v.kind).collect()
}

fn cameras(projection: &Projection) -> &[Lens] {
    match &projection.kind {
        ProjectionKind::Rig { cameras, .. } => cameras,
        other => panic!("not a rig: {other:?}"),
    }
}

fn focal(projection: &Projection) -> f64 {
    cameras(projection)[0].intrinsics.focal[0]
}

const RUNG_0: VariantKind = VariantKind::ConvergenceLadder { nearness: Some(0.0) };
const RUNG_11: VariantKind = VariantKind::ConvergenceLadder { nearness: Some(11.0) };

#[test]
fn a_clip_with_nothing_on_its_lenses_states_its_first_refined_slot() {
    let rig = camera_rig("Osmo 360", &osmo_pairs(), 0, &[], None, None).expect("a rig");
    assert_eq!(rig.projection_kind, Some(RUNG_0), "the first readable slot in the file's order that is no housing");
    assert_eq!(focal(&rig.projection), 1041.0);
    // Every other slot is a variant, labelled, in the file's order — rung 11
    // among them, whichever slot a vendor's software then stitches with.
    assert_eq!(
        kinds(&rig),
        [
            VariantKind::ConvergenceLadder { nearness: None },
            VariantKind::Housing(Housing::LensGuard),
            VariantKind::Housing(Housing::AboveWater),
            VariantKind::Housing(Housing::UnderWater),
            VariantKind::Unrefined,
            VariantKind::ConvergenceLadder { nearness: Some(9.0) },
            RUNG_11,
            VariantKind::ConvergenceLadder { nearness: Some(12.5) },
        ]
    );
}

#[test]
fn a_clip_shot_in_a_housing_states_the_housing_its_lens_mode_names() {
    // Lens mode 1: the lens guards.
    let guarded = camera_rig("Osmo 360", &osmo_pairs(), 1, &[], None, None).expect("a rig");
    assert_eq!(guarded.projection_kind, Some(VariantKind::Housing(Housing::LensGuard)));
    assert_eq!(focal(&guarded.projection), 1060.0, "the guards' calibration");
    assert!(!kinds(&guarded).contains(&VariantKind::Housing(Housing::LensGuard)), "the projection is not also a variant");
    assert!(kinds(&guarded).contains(&RUNG_0) && kinds(&guarded).contains(&RUNG_11));

    // Lens mode 2: the dive case, under water.
    let under = camera_rig("Osmo 360", &osmo_pairs(), 2, &[], None, None).expect("a rig");
    assert_eq!(under.projection_kind, Some(VariantKind::Housing(Housing::UnderWater)));
    assert_eq!(focal(&under.projection), 1080.0);
}

#[test]
fn a_housing_the_file_did_not_fill_falls_back_to_the_body_with_nothing_on_it() {
    let pairs: Vec<Pair> = osmo_pairs().into_iter().filter(|p| p.0 != Family::LensGuards).collect();
    let rig = camera_rig("Osmo 360", &pairs, 1, &[], None, None).expect("a rig");
    assert_eq!(rig.projection_kind, Some(RUNG_0));

    // A body shipping only the unlabelled rung (the Avata 360's file).
    let avata = camera_rig("DJI Avata360", &[pair(Family::RefineFar, 1039.0)], 0, &[], None, None).expect("a rig");
    assert_eq!(avata.projection_kind, Some(VariantKind::ConvergenceLadder { nearness: None }));
    assert!(avata.variants.is_empty());

    // Nothing but housings, and no lens mode naming one: the file states no
    // calibration of the body as recorded.
    let housings: Vec<Pair> = osmo_pairs().into_iter().filter(|p| p.0.is_housing()).collect();
    assert!(camera_rig("Osmo 360", &housings, 0, &[], None, None).is_none());
}

#[test]
fn an_unreadable_slot_is_passed_over_like_an_empty_one() {
    let mut pairs = osmo_pairs();
    // The label-0 member filled with a focal length that is not one.
    pairs[0] = (Family::NativeRefine, Some(dewarp(f64::NAN, 180.0)), Some(dewarp(1041.0, 0.0)));
    let rig = camera_rig("Osmo 360", &pairs, 0, &[], None, None).expect("a rig");
    assert_eq!(rig.projection_kind, Some(VariantKind::ConvergenceLadder { nearness: None }));
    assert!(!kinds(&rig).contains(&RUNG_0), "an unreadable slot is no variant either");
}

/// The rig states the file and nothing a vendor's software decides: each
/// lens is trusted to where its picture ends (a hard cut at its validity), and
/// its only mask is the body outline the file itself draws — on the Osmo 360
/// as on every other body.
#[test]
fn a_lens_states_its_validity_and_the_files_own_mask_and_no_vendor_blend() {
    let mut pairs = osmo_pairs();
    for (_, slave, master) in &mut pairs {
        for d in [slave, master].into_iter().flatten() {
            d.occlusion_pt_x = vec![1500.0, 1600.0, 1800.0, 2000.0];
            d.occlusion_pt_y = vec![3000.0, 3100.0, 3200.0, 3100.0];
        }
    }
    let rig = camera_rig("Osmo 360", &pairs, 0, &[], None, None).expect("a rig");
    for projection in std::iter::once(&rig.projection).chain(rig.variants.iter().map(|v| &v.projection)) {
        for lens in cameras(projection) {
            let validity = lens.fov_limit.expect("the frame bounds every lens");
            assert_eq!(lens.blend, Blend::hard(validity));
            assert_eq!(lens.masks.len(), 1);
            assert_eq!(lens.masks[0].polarity, MaskPolarity::Exclude, "the file's own outline");
        }
    }
    assert_eq!(rig.vendor, crate::rig::VendorFacts::Dji(crate::rig::DjiFacts { extri_lens_mode: 0 }));
}

#[test]
fn extri_lens_mode_survives_in_vendor_facts_even_when_housing_slots_are_empty() {
    let pairs: Vec<Pair> = osmo_pairs().into_iter().filter(|p| p.0 != Family::LensGuards).collect();
    let rig = camera_rig("Osmo 360", &pairs, 1, &[], None, None).expect("a rig");
    assert_eq!(rig.projection_kind, Some(RUNG_0));
    assert_eq!(rig.vendor, crate::rig::VendorFacts::Dji(crate::rig::DjiFacts { extri_lens_mode: 1 }));
}

#[test]
fn a_rig_serialised_without_the_optional_fields_reads_back_with_their_defaults() {
    let rig = camera_rig("Osmo 360", &osmo_pairs(), 1, &[], None, None).expect("a rig");
    let mut doc = serde_json::to_value(&rig).expect("serialises");
    let object = doc.as_object_mut().expect("an object");
    object.remove("projection_kind");
    object.remove("vendor");
    object.remove("audio_source");
    let back: CameraRig = serde_json::from_value(doc).expect("the fields default");
    assert_eq!((back.projection_kind, back.vendor, back.audio_source), (None, crate::rig::VendorFacts::None, None));
    assert_eq!(back.variants, rig.variants);
}

#[test]
fn osmo_360_6k_uses_3776_centered_crop_and_strict_cropped_validity() {
    // Displaced principal point to exercise asymmetric visible edges.
    let mut s = dewarp(1061.0, 180.0);
    s.cx = 1945.0;
    s.cy = 1900.0;
    let m = dewarp(1061.0, 0.0);
    let pairs = vec![(Family::NativeRefine, Some(s.clone()), Some(m))];

    // 8K native: identity affine.
    let rig_8k = camera_rig("Osmo 360", &pairs, 0, &[(3840, 3840), (3840, 3840)], Some(1061.58), None).unwrap();
    let cam_8k = &cameras(&rig_8k.projection)[0];
    assert_eq!(cam_8k.calib_to_picture, Affine2::IDENTITY);

    // 6K Osmo 360: dfl ≈ 3000 * 0.2764537 = 829.36 confirms the 3776 crop.
    let rig_6k = camera_rig("Osmo 360", &pairs, 0, &[(3000, 3000), (3000, 3000)], Some(829.36), None).unwrap();
    let cam_6k = &cameras(&rig_6k.projection)[0];
    let expected_scale = 3000.0 / 3776.0;
    let expected_t = 0.5 * (3000.0 - 3840.0 * expected_scale);
    assert!((cam_6k.calib_to_picture.a[0][0] - expected_scale).abs() < 1e-12);
    assert!((cam_6k.calib_to_picture.t[0] - expected_t).abs() < 1e-9);
    // Calibration centre (1920, 1920) maps to picture centre (1500, 1500).
    let mapped_center = cam_6k.calib_to_picture.apply([1920.0, 1920.0]);
    assert!((mapped_center[0] - 1500.0).abs() < 1e-9 && (mapped_center[1] - 1500.0).abs() < 1e-9);

    // Cropped validity must be strictly smaller than 8K validity and map
    // strictly inside `[0, 3000]` on all four cardinal directions!
    let v_8k = cam_8k.fov_limit.unwrap();
    let v_6k = cam_6k.fov_limit.unwrap();
    assert!(v_6k < v_8k, "6K validity {} should be < 8K validity {}", v_6k.to_degrees(), v_8k.to_degrees());
    let r_cal = s.fx * v_6k; // k = 0 => theta_d == theta
    for [dx, dy] in [[r_cal, 0.0], [-r_cal, 0.0], [0.0, r_cal], [0.0, -r_cal]] {
        let p = cam_6k.calib_to_picture.apply([s.cx + dx, s.cy + dy]);
        assert!(p[0] >= -1e-9 && p[0] <= 3000.0 + 1e-9, "x out of bounds: {p:?}");
        assert!(p[1] >= -1e-9 && p[1] <= 3000.0 + 1e-9, "y out of bounds: {p:?}");
    }
}

#[test]
fn avata_360_3000x3000_keeps_full_frame_scale_regression() {
    // Avata 360 3000x3000 MUST NOT get the Osmo 360 3776 crop even if a
    // similar digital_focal_length is supplied!
    let pairs = vec![pair(Family::RefineFar, 1061.0)];
    let rig = camera_rig("DJI Avata360", &pairs, 0, &[(3000, 3000), (3000, 3000)], Some(829.36), None).unwrap();
    let cam = &cameras(&rig.projection)[0];
    let full = 3000.0 / 3840.0;
    assert!((cam.calib_to_picture.a[0][0] - full).abs() < 1e-12);
    assert_eq!(cam.calib_to_picture.t, [0.0, 0.0]);
}

#[test]
fn osmo_360_4k_heuristic_uses_dfl_over_cal_fx_mean() {
    let pairs = vec![pair(Family::NativeRefine, 1060.0)];
    // Suppose 4K 2000x2000 mode has dfl = 555.0 (non-proxy: 555 / 0.2764537 ≈ 2007 < 1.4 * 2000)
    let rig = camera_rig("Osmo 360", &pairs, 0, &[(2000, 2000), (2000, 2000)], Some(555.0), None).unwrap();
    let cam = &cameras(&rig.projection)[0];
    let expected = 555.0 / 1060.0;
    assert!((cam.calib_to_picture.a[0][0] - expected).abs() < 1e-12);
}

#[test]
fn single_track_sbs_lrf_proxy_binds_one_picture_with_local_affines() {
    let pairs = vec![pair(Family::NativeRefine, 1061.0)];
    // 8K parent `.LRF` (`dfl ≈ 1061`): ratio ≈ 1.0 => full-frame 1024/3840.
    let lrf_8k = camera_rig("Osmo 360", &pairs, 0, &[(2048, 1024)], Some(1061.58), None).unwrap();
    assert_eq!(lrf_8k.pictures, vec![RigPicture::VideoTrack(0)]);
    let cams_8k = cameras(&lrf_8k.projection);
    assert_eq!(cams_8k[0].picture, Picture { input: 0, rect: Some(Rect { x: 0, y: 0, w: 1024, h: 1024 }) });
    assert_eq!(cams_8k[1].picture, Picture { input: 0, rect: Some(Rect { x: 1024, y: 0, w: 1024, h: 1024 }) });
    assert_eq!(cams_8k[0].eye, None);
    assert_eq!(cams_8k[1].eye, None);
    assert!((cams_8k[0].calib_to_picture.a[0][0] - 1024.0 / 3840.0).abs() < 1e-12);
    // Master affine is local to its 1024x1024 rect (no double +1024 X offset!).
    assert_eq!(cams_8k[1].calib_to_picture.t, [0.0, 0.0]);

    // 6K parent `.LRF` (`dfl ≈ 829.36`, ratio < 0.9): uses 1024/3776 centered crop!
    let lrf_6k = camera_rig("Osmo 360", &pairs, 0, &[(2048, 1024)], Some(829.36), None).unwrap();
    let cams_6k = cameras(&lrf_6k.projection);
    let expected_s = 1024.0 / 3776.0;
    assert!((cams_6k[0].calib_to_picture.a[0][0] - expected_s).abs() < 1e-12);
    let mapped = cams_6k[1].calib_to_picture.apply([1920.0, 1920.0]);
    assert!((mapped[0] - 512.0).abs() < 1e-9 && (mapped[1] - 512.0).abs() < 1e-9);

    // Osmo 360 II `.LRF` must NOT apply the Osmo 360 6K heuristic!
    let lrf_ii = camera_rig("Osmo 360 II", &pairs, 0, &[(2048, 1024)], Some(829.36), None).unwrap();
    let cams_ii = cameras(&lrf_ii.projection);
    assert!((cams_ii[0].calib_to_picture.a[0][0] - 1024.0 / 3840.0).abs() < 1e-12);

    // A 4K-like ratio (~0.52) outside the verified 6K window [0.70..=0.88] must
    // NOT be misclassified as a 6K 3776 crop.
    let lrf_4k = camera_rig("Osmo 360", &pairs, 0, &[(2048, 1024)], Some(550.0), None).unwrap();
    let cams_4k = cameras(&lrf_4k.projection);
    assert!((cams_4k[0].calib_to_picture.a[0][0] - 1024.0 / 3840.0).abs() < 1e-12);
}

#[test]
fn leading_thumbnail_track_is_ignored_for_both_dims_and_video_frame_rate() {
    fn atom(typ: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        [&(body.len() as u32 + 8).to_be_bytes()[..], typ, &body].concat()
    }
    let be = |v: &[u32]| v.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<u8>>();
    let video_trak = |id: u32, w: u32, h: u32, timescale: u32, count: u32, delta: u32| -> Vec<u8> {
        let stbl = atom(b"stbl", &[
            &atom(b"stsd", &[&be(&[0, 1]), &atom(b"hvc1", &[&[0; 78]])]),
            &atom(b"stts", &[&be(&[0, 1, count, delta])]),
            &atom(b"stsc", &[&be(&[0, 1, 1, count, 1])]),
            &atom(b"stsz", &[&be(&[0, 4, count])]),
            &atom(b"stco", &[&be(&[0, 1, 32])]),
        ]);
        let mdia = atom(b"mdia", &[
            &atom(b"mdhd", &[&be(&[0, 0, 0, timescale, count * delta, 0])]),
            &atom(b"hdlr", &[&be(&[0, 0]), b"vide", &[0; 13]]),
            &atom(b"minf", &[&stbl]),
        ]);
        // tkhd v0 (84-byte body): version/flags(4), ctime(4), mtime(4), id(4),
        // reserved(4), duration(4), reserved(8), layer/alt/vol/res(8), matrix(36),
        // width 16.16(4), height 16.16(4).
        let tkhd = atom(b"tkhd", &[
            &be(&[7, 0, 0, id, 0, count * delta]),
            &[0; 52],
            &be(&[w << 16, h << 16]),
        ]);
        atom(b"trak", &[&tkhd, &mdia])
    };
    let ftyp = atom(b"ftyp", &[b"isom", &[0; 4], b"isom"]);
    let mvhd = atom(b"mvhd", &[&be(&[0, 0, 0, 1000, 4000]), &[0; 80]]);
    let thumb = video_trak(1, 960, 540, 1000, 1, 1000);
    let main = video_trak(2, 3840, 3840, 30_000, 120, 1001);
    let moov = atom(b"moov", &[&mvhd, &thumb, &main]);
    let file = [ftyp, moov].concat();

    let ctx = mp4parse::read_mp4(&mut std::io::Cursor::new(&file), mp4parse::ParseStrictness::Normal)
        .expect("parse synthetic mp4");
    assert_eq!(super::super::moving_video_track_dims(&ctx), vec![(3840, 3840)]);
    let fps = super::super::video_frame_rate(&ctx).expect("video fps");
    assert!((fps - 30_000.0 / 1001.0).abs() < 1e-6, "got {fps}");
}

/// What is told to another program is what this one reads by.
#[test]
fn a_name_has_the_layout_that_is_told_of_it() {
    let names: Vec<_> = layouts_by_name().collect();
    for &(product, file, layout) in &names {
        let schema = Schema::named(product, &file.to_uppercase()).map(|schema| format!("{schema:?}").to_lowercase());
        assert_eq!(schema.as_deref(), Some(layout), "{product:?} {file:?}");
    }
    assert!(names.contains(&("Osmo 360", "", "oq101")) && names.contains(&("", "dvtm_air3.proto", "aircraft")));
    assert_eq!(Schema::named("DJI FC8183", "*.proto"), None);
}
