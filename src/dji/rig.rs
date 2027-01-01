// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2026 Adrian <adrian.eddy at gmail>

//! Normalising DJI's `PanoDewarpParams` into a [`CameraRig`].
//!
//! Everything DJI-specific about how the 360 bodies' files are written lives
//! here: which schema a product's packets are written in, what each of the 24
//! calibration slots is calibrated for, which of them the clip's lens mode
//! names, which video track each lens was recorded to, and the shape of the
//! lens model itself. Downstream sees only the shared geometry descriptors.
//! Which slot DJI's own software stitches with, its blend and its masks are
//! that software's choices, not facts of the file, and are not made here.

use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
use video_types::{geometry::{
    Affine2, Blend, BlendMode, Intrinsics, Lens, LensModel, MAX_MASK_POINTS, MaskPolarity, MaskPoly, Picture,
    Projection, ProjectionKind, Quat, Readout, Rect, ThermalFocal,
}};

use crate::rig::{CameraRig, Housing, RigPicture, RigVariant, VariantKind};

/// The step [`validity_rad`] walks the calibration's radius in: a hundredth of
/// a degree, a fifth of a pixel at these focal lengths.
const VALIDITY_STEP_DEG: f64 = 0.01;

/// Ratio of Osmo 360 `digital_focal_length` to sensor stream width (`fx / W`).
/// On an Osmo 360, 8K (`3840`) writes `dfl ≈ 1061.6` (`3840 * 0.2764537`) and
/// 6K (`3000`, cropped from `3776`) writes `dfl ≈ 829.4` (`3000 * 0.2764537`).
const OSMO_360_DFL_TO_WIDTH: f64 = 0.2764537;

/// Effective active square width of the Osmo 360 6K sensor crop inside its
/// `3840×3840` calibration frame (`32 px` cropped symmetrically on each side).
const OSMO_360_6K_CROP_SPAN: f64 = 3776.0;

/// Bisection steps for [`validity_rad`] once the edge angle is bracketed.
const VALIDITY_BISECT_ITERS: usize = 32;

/// How far from its axis a lens's picture is READ — image validity.
///
/// DJI states no field of view and no image circle. What its own masks state
/// is the FRAME: away from the body wedge every bundled mask is on out to the
/// picture's edge (`docs/360/DJI.md` §10.2 — rim θ ≈ 97.7–99.1° under the
/// clip's calibration), and the picture is bright to within a degree of it
/// (azimuth-averaged luma flat to 99° on the Osmo 360 and to 99.5° on the
/// Osmo 360 II). So the validity is the frame, stated as the angle at which
/// the calibration's own radius reaches the visible frame's NEAREST edge — the
/// largest θ at which every direction still lands on a pixel that exists inside
/// the coded picture (honouring any cropped `calib_to_picture` such as the Osmo
/// 360's 6K `3776` crop) — or the angle the polynomial turns over at, if it
/// does so first (no body here does). Both are read off the clip; nothing is a
/// fitted constant. The frame's corners reach further and are cut by this.
///
/// Once the `0.01°` walk brackets the edge, bisection pins the returned angle
/// so `θ_d(validity) <= r_max` strictly inside the coded picture.
///
/// Radial only, each axis with its own focal: the tangential terms move a
/// rim sample by a fraction of a pixel and cannot change which edge is
/// nearest. `None` when the radius never reaches the frame — a calibration
/// describing a picture wholly inside its own edge is not one of these
/// cameras'.
fn validity_rad(
    d: &RawDewarp,
    k: &[f64; 5],
    calib_to_picture: Affine2,
    picture_dim: Option<(u32, u32)>,
) -> Option<f64> {
    let theta_d = |theta: f64| -> f64 {
        let t2 = theta * theta;
        theta * (1.0 + k[0] * t2 + k[1] * t2.powi(2) + k[2] * t2.powi(3) + k[3] * t2.powi(4) + k[4] * t2.powi(5))
    };
    let (x0, x1, y0, y1) = visible_calib_bounds(d, calib_to_picture, picture_dim)?;
    // `r = f·θ_d`, so the edge is reached where `θ_d` reaches `edge / f`, per
    // axis; the nearer of the four visible edges is the limit.
    let target = ((d.cx - x0) / d.fx)
        .min((x1 - d.cx) / d.fx)
        .min((d.cy - y0) / d.fy)
        .min((y1 - d.cy) / d.fy);
    if !(target > 0.0) {
        return None;
    }
    let step = VALIDITY_STEP_DEG.to_radians();
    let mut prev_theta = 0.0;
    let mut prev = 0.0;
    let mut theta = step;
    while theta <= std::f64::consts::PI {
        let td = theta_d(theta);
        if td < prev {
            // The polynomial folds: past here it re-reads the interior.
            return Some(prev_theta);
        }
        if td >= target {
            let (mut lo, mut hi) = (prev_theta, theta);
            for _ in 0..VALIDITY_BISECT_ITERS {
                let mid = 0.5 * (lo + hi);
                if theta_d(mid) <= target {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            return Some(lo);
        }
        prev_theta = theta;
        prev = td;
        theta += step;
    }
    None
}

/// Calibration-space rectangle `[x0, x1] × [y0, y1]` visible through
/// `calib_to_picture` inside the coded picture of size `picture_dim`, clipped
/// to `[0, d.width] × [0, d.height]`.
fn visible_calib_bounds(
    d: &RawDewarp,
    calib_to_picture: Affine2,
    picture_dim: Option<(u32, u32)>,
) -> Option<(f64, f64, f64, f64)> {
    let Some((w, h)) = picture_dim else {
        return Some((0.0, d.width, 0.0, d.height));
    };
    let inv = calib_to_picture.inverse()?;
    let (wf, hf) = (f64::from(w), f64::from(h));
    let corners = [inv.apply([0.0, 0.0]), inv.apply([wf, 0.0]), inv.apply([wf, hf]), inv.apply([0.0, hf])];
    let min_x = corners.iter().map(|c| c[0]).fold(f64::INFINITY, f64::min).max(0.0);
    let max_x = corners.iter().map(|c| c[0]).fold(f64::NEG_INFINITY, f64::max).min(d.width);
    let min_y = corners.iter().map(|c| c[1]).fold(f64::INFINITY, f64::min).max(0.0);
    let max_y = corners.iter().map(|c| c[1]).fold(f64::NEG_INFINITY, f64::max).min(d.height);
    (max_x > min_x && max_y > min_y).then_some((min_x, max_x, min_y, max_y))
}

/// Centered uniform scaling `calib -> picture`: scales `calib_dim` by `s`
/// about its centre into a `w × h` picture.
fn centered_scale(s: f64, calib_w: f64, calib_h: f64, w: u32, h: u32) -> Affine2 {
    Affine2 {
        a: [[s, 0.0], [0.0, s]],
        t: [0.5 * (f64::from(w) - calib_w * s), 0.5 * (f64::from(h) - calib_h * s)],
    }
}

/// Product-guarded calibration-to-picture mapping for one lens.
///
/// Full-frame scaling is ALWAYS the default so models whose downscale uses the
/// whole sensor (Avata 360 `3000×3000`, Osmo 360 II) or clips with missing
/// `digital_focal_length` stay exact. Only the verified Osmo 360 6K sensor crop
/// (`3776 -> 3000`, confirmed by `dfl`), Osmo 360 non-proxy `dfl` modes, and
/// Osmo 360 `.LRF` proxies (`6K` vs `8K` parent) apply a cropped scale.
fn calib_to_picture_map(
    product_name: &str,
    d: &RawDewarp,
    calib_dim: [u32; 2],
    picture_dim: Option<(u32, u32)>,
    cal_fx_mean: f64,
    digital_focal_length: Option<f64>,
    is_sbs_proxy: bool,
) -> Affine2 {
    let Some((w, h)) = picture_dim else {
        return Affine2::IDENTITY;
    };
    if (w, h) == (calib_dim[0], calib_dim[1]) {
        return Affine2::IDENTITY;
    }
    let is_osmo_360 = matches!(product_name, "Osmo 360" | "DJI Osmo360");
    let usable_dfl = digital_focal_length.filter(|f| f.is_finite() && *f > 0.0);

    if is_sbs_proxy {
        if is_osmo_360
            && w == h
            && calib_dim == [3840, 3840]
            && cal_fx_mean.is_finite()
            && cal_fx_mean > 0.0
            && let Some(dfl) = usable_dfl
            && (0.70..=0.88).contains(&(dfl / cal_fx_mean))
        {
            return centered_scale(f64::from(w) / OSMO_360_6K_CROP_SPAN, d.width, d.height, w, h);
        }
        return Affine2::scale(f64::from(w) / d.width, f64::from(h) / d.height);
    }

    if is_osmo_360 {
        if (w, h) == (3000, 3000)
            && calib_dim == [3840, 3840]
            && let Some(dfl) = usable_dfl
            && (dfl / OSMO_360_DFL_TO_WIDTH - 3000.0).abs() < 30.0
        {
            return centered_scale(3000.0 / OSMO_360_6K_CROP_SPAN, d.width, d.height, w, h);
        }
        if let Some(dfl) = usable_dfl
            && cal_fx_mean.is_finite()
            && cal_fx_mean > 0.0
            && dfl / OSMO_360_DFL_TO_WIDTH < 1.4 * f64::from(w)
        {
            let s = dfl / cal_fx_mean;
            if s.is_finite() && s > 0.0 {
                log::debug!(
                    "DJI Osmo 360 ({w}x{h}): heuristic calib scale {s:.6} from dfl={dfl:.3} / cal_fx_mean={cal_fx_mean:.3}"
                );
                return centered_scale(s, d.width, d.height, w, h);
            }
        }
    }

    Affine2::scale(f64::from(w) / d.width, f64::from(h) / d.height)
}

/// The layout that a clip's telemetry is written in.
///
/// Chosen by **product name** for the 360 cameras, never by the clip's
/// self-declared `proto_file_name`: DJI reuses one schema across products under
/// different declared names, and no `dvtm_AVATA360.proto` or `dvtm_OQ102.proto`
/// exists in any shipped build. The vendor's own player resolves a plugin by
/// product name through a plain hash lookup with no fallback, and feeding an
/// Avata 360 packet to the Osmo 360 schema silently yields a clip with no
/// calibration at all — the two put `pano_dewarp_params` at different field
/// numbers, so the wire types disagree and the submessage is dropped.
///
/// Of a clip whose names say nothing, the frames do ([`Self::of_form`]).
#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub(crate) enum Schema {
    /// `dvtm_wm169` — the non-360 DJI bodies. No pano dewarp.
    Wm169,
    /// The Eagle 4 layout: `pano_dewarp_params` at `StreamMeta` field 5.
    /// DJI Avata 360, Osmo 360 II.
    Wa530,
    /// The Osmo 360 layout: `pano_dewarp_params` at `StreamMeta` field 6.
    Oq101,
    /// `dvtm_aircraft` — the camera drones Air 3, Mini 4 Pro and Mini 5 Pro: the
    /// aircraft where the others have the camera's IMU.
    Aircraft,
}

/// The cameras whose clips have a layout by the name the clip gives its camera.
const BY_PRODUCT: &[(&str, Schema)] = &[
    ("Osmo 360", Schema::Oq101),
    ("DJI Osmo360", Schema::Oq101),
    ("DJI Avata360", Schema::Wa530),
    ("Osmo 360 II", Schema::Wa530),
    ("Osmo 360 Air", Schema::Wa530),
];

/// The layouts by what is in the name of the schema file, in lower case, that the clip declares.
const BY_PROTO_FILE: &[(&str, Schema)] = &[
    ("oq101", Schema::Oq101),
    ("wa530", Schema::Wa530),
    ("wm169", Schema::Wm169),
    ("dvtm_air3.proto", Schema::Aircraft),
    ("dvtm_wa233.proto", Schema::Aircraft),
    ("dvtm_mini4_pro.proto", Schema::Aircraft),
    ("dvtm_mini5pro.proto", Schema::Aircraft),
    ("dvtm_aircraft.proto", Schema::Aircraft),
];

/// The names by which the layout of a DJI clip's telemetry is known: a camera's name and a schema file's, one of them
/// empty, each with the name of the layout. For a program that reads these clips by a table of its own, to check it
/// against this one.
pub fn layouts_by_name() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    let name = |schema: Schema| match schema {
        Schema::Wm169 => "wm169",
        Schema::Wa530 => "wa530",
        Schema::Oq101 => "oq101",
        Schema::Aircraft => "aircraft",
    };
    let products = BY_PRODUCT.iter().map(move |&(product, schema)| (product, "", name(schema)));
    products.chain(BY_PROTO_FILE.iter().map(move |&(file, schema)| ("", file, name(schema))))
}

impl Schema {
    /// By `product_name` first, then by the declared `proto_file_name`. `None`
    /// for names that aren't known.
    pub(crate) fn named(product_name: &str, proto_file_name: &str) -> Option<Self> {
        let proto_file_name = proto_file_name.to_ascii_lowercase();
        let by_product = BY_PRODUCT.iter().find(|(name, _)| *name == product_name);
        let known = by_product.or_else(|| BY_PROTO_FILE.iter().find(|(name, _)| proto_file_name.contains(name)));
        known.map(|(_, schema)| *schema)
    }

    /// By field 3.3.2 of `sample`: the camera's attitude (two times, then the readings) in the one layout, the
    /// aircraft's speed (up to three floats) in the other. `None` for a sample that has neither, as a frame has no
    /// speed while the aircraft stands still: another one of the clip tells.
    pub(crate) fn of_form(sample: &[u8]) -> Option<Self> {
        let told_by = field(field(field(sample, 3)?, 3)?, 2)?;
        let fields: Vec<(u32, WireType)> = Fields(told_by).map(|(number, kind, _)| (number, kind)).collect();
        let is = |number, kind| fields.contains(&(number, kind));
        if fields.is_empty() {
            return None;
        }
        if fields.iter().all(|(number, kind)| (1..=3).contains(number) && *kind == WireType::ThirtyTwoBit) {
            Some(Self::Aircraft)
        } else {
            let is_attitude = is(3, WireType::LengthDelimited) || is(1, WireType::Varint) || is(2, WireType::Varint);
            is_attitude.then_some(Self::Wm169)
        }
    }
}

/// The message in field `wanted` of `message`, the first of them, also where what follows it can't be read.
pub(crate) fn field(message: &[u8], wanted: u32) -> Option<&[u8]> {
    Fields(message).find(|(number, ..)| *number == wanted).map(|(.., value)| value)
}

/// The fields of a protobuf message as far as it can be read: the number, the kind and, of one with a length, the bytes.
struct Fields<'a>(&'a [u8]);

impl<'a> Iterator for Fields<'a> {
    type Item = (u32, WireType, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let (number, kind) = decode_key(&mut self.0).ok()?;
        let length = match kind {
            WireType::LengthDelimited => usize::try_from(decode_varint(&mut self.0).ok()?).ok()?,
            _ => {
                skip_field(kind, number, &mut self.0, DecodeContext::default()).ok()?;
                0
            }
        };
        let (value, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some((number, kind, value))
    }
}

/// Which video track the **master** lens — the one at yaw ≈ 0 — was recorded
/// to. The other lens took the other track.
///
/// Read out of the vendor player's own product table: it maps the product to an
/// internal id, and three of the 360 bodies are in the set whose two decoders
/// are bound the other way round from every other product. A model that is not
/// in the table takes the majority branch, which is also what a full-resolution
/// seam metric on the reference clip prefers.
pub(crate) fn master_video_track(product_name: &str) -> u32 {
    match product_name {
        "Osmo 360 II" | "Osmo 360 Air" | "DJI Avata360" => 0,
        _ => 1,
    }
}

/// One calibration slot of `PanoDewarpParams`, by what it is calibrated for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Family {
    /// The per-unit refined calibration converged at infinity: the ladder's
    /// label-0 member (`fx` is linear in the label, and this is its intercept).
    NativeRefine,
    /// Refined, on the stitch-distance ladder, rung unlabelled.
    RefineFar,
    /// Refined, on the stitch-distance ladder, at labelled rung `.0`.
    RefineFarAt(f64),
    LensGuards,
    AboveWater,
    UnderWater,
    /// The factory calibration the refinement started from.
    Native,
}

impl Family {
    /// What this slot is, in terms nothing downstream has to know DJI to read.
    /// Every family has one: whichever family is the rig's own projection is
    /// labelled by it there ([`CameraRig::projection_kind`]), every other by it
    /// as a variant.
    fn variant_kind(self) -> VariantKind {
        match self {
            Self::NativeRefine => VariantKind::ConvergenceLadder { nearness: Some(0.0) },
            Self::RefineFar => VariantKind::ConvergenceLadder { nearness: None },
            Self::RefineFarAt(l) => VariantKind::ConvergenceLadder { nearness: Some(l) },
            Self::LensGuards => VariantKind::Housing(Housing::LensGuard),
            Self::AboveWater => VariantKind::Housing(Housing::AboveWater),
            Self::UnderWater => VariantKind::Housing(Housing::UnderWater),
            Self::Native => VariantKind::Unrefined,
        }
    }
}

/// The housing slot the clip's lens mode names: `1` is the lens guards, `2`
/// the dive case under water. `extri_lens_mode` is a proto3 enum, so an absent
/// field is the zero value — nothing on the lenses — and names none.
fn housing_of_lens_mode(extri_lens_mode: i32) -> Option<Family> {
    match extri_lens_mode {
        1 => Some(Family::LensGuards),
        2 => Some(Family::UnderWater),
        _ => None,
    }
}

impl Family {
    /// A slot calibrated for something on or around the lenses.
    fn is_housing(self) -> bool {
        matches!(self, Self::LensGuards | Self::AboveWater | Self::UnderWater)
    }
}

/// The schema-independent subset of a `DewarpParams` message. The generated
/// dialects declare the same field numbers under the same names, so this is a
/// copy rather than a conversion.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RawDewarp {
    pub fx: f64,
    pub fy: f64,
    pub cx: f64,
    pub cy: f64,
    /// `k1..k5`. `k6..k9` exist in the schema and are not read by the model.
    pub k: [f64; 5],
    /// Field 20. Not field 27 `tangent_coeff`: the vendor's own extractor reads
    /// only this one, and the two happen to carry the same values in the clips
    /// at hand, so reading the wrong one is silent until it is not.
    pub p: Vec<f64>,
    pub width: f64,
    pub height: f64,
    pub yaw: f64,
    pub pitch: f64,
    pub roll: f64,
    pub lens_model: f64,
    pub temperature: f64,
    pub temp_compen_enable: bool,
    pub temp_compen_k: f64,
    pub temp_compen_k_order: Vec<f64>,
    pub occlusion_pt_x: Vec<f64>,
    pub occlusion_pt_y: Vec<f64>,
}

/// Copy one dialect's `DewarpParams` into [`RawDewarp`]. A slot the camera left
/// empty has `fx == 0` and is not a calibration.
macro_rules! raw_dewarp {
    ($d:expr) => {{
        let d = $d;
        if d.fx == 0.0 {
            None
        } else {
            Some($crate::dji::rig::RawDewarp {
                fx: d.fx as f64,
                fy: d.fy as f64,
                cx: d.cx as f64,
                cy: d.cy as f64,
                k: [d.k1 as f64, d.k2 as f64, d.k3 as f64, d.k4 as f64, d.k5 as f64],
                p: d.p.iter().map(|v| *v as f64).collect(),
                width: d.width as f64,
                height: d.height as f64,
                yaw: d.yaw as f64,
                pitch: d.pitch as f64,
                roll: d.roll as f64,
                lens_model: d.lens_model as f64,
                temperature: d.temperature as f64,
                temp_compen_enable: d.temp_compen_enable,
                temp_compen_k: d.temp_compen_k as f64,
                temp_compen_k_order: d.temp_compen_k_order.iter().map(|v| *v as f64).collect(),
                occlusion_pt_x: d.occlusion_pt_x.iter().map(|v| *v as f64).collect(),
                occlusion_pt_y: d.occlusion_pt_y.iter().map(|v| *v as f64).collect(),
            })
        }
    }};
}
pub(crate) use raw_dewarp;

/// Pull the twelve `(family, slave, master)` pairs out of one dialect's
/// `PanoDewarpParams`.
///
/// The slot numbering is the vendor's enum + 1 and is stable across every
/// schema: even enum = slave, odd = master, so the two fields of a pair are
/// always adjacent with the slave first.
macro_rules! pano_pairs {
    ($p:expr) => {{
        let p = $p;
        let mut out: Vec<$crate::dji::rig::Pair> = Vec::with_capacity(12);
        macro_rules! pair {
            ($fam:expr, $slave:ident, $master:ident) => {
                out.push((
                    $fam,
                    p.$slave.as_ref().and_then(|d| $crate::dji::rig::raw_dewarp!(d)),
                    p.$master.as_ref().and_then(|d| $crate::dji::rig::raw_dewarp!(d)),
                ));
            };
        }
        use $crate::dji::rig::Family::*;
        pair!(NativeRefine, native_refine_slave, native_refine_master);
        pair!(RefineFar, native_refine_far_slave, native_refine_far_master);
        pair!(LensGuards, lens_guards_slave, lens_guards_master);
        pair!(AboveWater, water_proof_above_water_slave, water_proof_above_water_master);
        pair!(UnderWater, water_proof_under_water_slave, water_proof_under_water_master);
        pair!(Native, native_slave, native_master);
        pair!(RefineFarAt(7.0), native_refine_far_07_slave, native_refine_far_07_master);
        pair!(RefineFarAt(9.0), native_refine_far_09_slave, native_refine_far_09_master);
        pair!(RefineFarAt(11.0), native_refine_far_11_slave, native_refine_far_11_master);
        pair!(RefineFarAt(12.5), native_refine_far_12_5_slave, native_refine_far_12_5_master);
        pair!(RefineFarAt(14.0), native_refine_far_14_slave, native_refine_far_14_master);
        pair!(RefineFarAt(16.0), native_refine_far_16_slave, native_refine_far_16_master);
        out
    }};
}
pub(crate) use pano_pairs;

/// A calibration slot pair, with each half present only if the camera filled it.
pub(crate) type Pair = (Family, Option<RawDewarp>, Option<RawDewarp>);

/// How the two lenses are laid out across the clip's moving video track(s).
#[derive(Clone, Copy, Debug)]
struct LensLayout {
    slave_picture: Picture,
    master_picture: Picture,
    /// Coded `(width, height)` of one lens's picture region (whole track for
    /// dual-track `.OSV`, one square half for single-track SBS `.LRF`).
    lens_dim: Option<(u32, u32)>,
    is_sbs_proxy: bool,
}

fn lens_layout(product_name: &str, video_tracks: &[(u32, u32)]) -> (LensLayout, Vec<RigPicture>) {
    if let &[(w, h)] = video_tracks
        && h > 0
        && w == 2 * h
    {
        // Single-track side-by-side `.LRF` proxy (e.g. `2048×1024`): slave sits
        // in the left half `[0, h)` and master in the right half `[h, 2h)`.
        let layout = LensLayout {
            slave_picture: Picture { input: 0, rect: Some(Rect { x: 0, y: 0, w: h, h }) },
            master_picture: Picture { input: 0, rect: Some(Rect { x: h, y: 0, w: h, h }) },
            lens_dim: Some((h, h)),
            is_sbs_proxy: true,
        };
        return (layout, vec![RigPicture::VideoTrack(0)]);
    }
    let master_track = master_video_track(product_name);
    let slave_track = 1 - master_track;
    let layout = LensLayout {
        slave_picture: Picture::whole(slave_track),
        master_picture: Picture::whole(master_track),
        lens_dim: video_tracks.first().copied(),
        is_sbs_proxy: false,
    };
    (layout, vec![RigPicture::VideoTrack(0), RigPicture::VideoTrack(1)])
}

/// Build the rig from the calibration pairs the clip populated.
///
/// `video_tracks` holds the coded `(width, height)` of every moving video track
/// in track order: two square tracks for `.OSV`, or one `2H × H` side-by-side
/// track for `.LRF` proxies. `digital_focal_length` is `ClipMeta.6` when
/// present (used only for verified Osmo 360 crop detection).
///
/// The rig's own projection is the calibration the file states for the body
/// as it was recorded: the housing slot the lens mode names when the file
/// fills it readably, otherwise the first readable slot of the body with
/// nothing on its lenses, in the file's own slot order. Every other readable
/// slot is a variant, labelled.
pub(crate) fn camera_rig(
    product_name: &str,
    pairs: &[Pair],
    extri_lens_mode: i32,
    video_tracks: &[(u32, u32)],
    digital_focal_length: Option<f64>,
    readout: Option<Readout>,
) -> Option<CameraRig> {
    let (layout, pictures) = lens_layout(product_name, video_tracks);

    // A slot the camera filled with something that is not a calibration is
    // passed over exactly as an unfilled one is: "populated but unreadable" is
    // the same answer to "what does the file state for this slot" as "empty".
    // When no slot reads, there is no rig.
    let readable: Vec<(Family, Projection)> = pairs
        .iter()
        .filter_map(|(family, s, m)| {
            let projection = rig_projection(
                product_name,
                s.as_ref()?,
                m.as_ref()?,
                layout,
                digital_focal_length,
                readout,
            )?;
            Some((*family, projection))
        })
        .collect();
    let recorded = housing_of_lens_mode(extri_lens_mode)
        .and_then(|housing| readable.iter().position(|(f, _)| *f == housing))
        .or_else(|| readable.iter().position(|(f, _)| !f.is_housing()))?;

    let mut projection = None;
    let mut variants = Vec::with_capacity(readable.len().saturating_sub(1));
    for (i, (family, p)) in readable.into_iter().enumerate() {
        if i == recorded {
            projection = Some((family, p));
        } else {
            variants.push(RigVariant { kind: family.variant_kind(), projection: p });
        }
    }
    let (family, projection) = projection?;

    Some(CameraRig {
        brand: "DJI".into(),
        model: product_name.to_owned(),
        projection,
        pictures,
        variants,
        projection_kind: Some(family.variant_kind()),
        audio_source: None,
        siblings: Vec::new(),
        vendor: crate::rig::VendorFacts::Dji(crate::rig::DjiFacts { extri_lens_mode }),
    })
}

/// The two lenses in the vendor's own order — slave first, as the slot
/// numbering has them — each bound to the picture (or sub-rect) it was
/// recorded to.
fn rig_projection(
    product_name: &str,
    slave: &RawDewarp,
    master: &RawDewarp,
    layout: LensLayout,
    digital_focal_length: Option<f64>,
    readout: Option<Readout>,
) -> Option<Projection> {
    let cal_fx_mean = 0.5 * (slave.fx + master.fx);
    let projection = Projection::new(ProjectionKind::Rig {
        cameras: vec![
            lens_with_options(
                product_name,
                slave,
                layout.slave_picture,
                layout.lens_dim,
                cal_fx_mean,
                digital_focal_length,
                layout.is_sbs_proxy,
                readout,
            )?,
            lens_with_options(
                product_name,
                master,
                layout.master_picture,
                layout.lens_dim,
                cal_fx_mean,
                digital_focal_length,
                layout.is_sbs_proxy,
                readout,
            )?,
        ],
        blend: BlendMode::Feather,
        convergence_m: None,
    });
    Some(projection)
}

/// One `DewarpParams` as a [`Lens`].
///
/// The model is the equidistant θ-polynomial with a tangential pair:
///
/// ```text
/// θ_d = θ·(1 + k1θ² + k2θ⁴ + k3θ⁶ + k4θ⁸ + k5θ¹⁰)
/// x' = θ_d·X/ρ,  y' = θ_d·Y/ρ
/// xd = x' + 2p1·x'y' + p2(θ_d² + 2x'²),   yd = y' + p1(θ_d² + 2y'²) + 2p2·x'y'
/// u  = fx·xd + cx,  v = fy·yd + cy
/// ```
///
/// `xi` is not on this path — it belongs to the unified-sphere model the same
/// `lens_model` field selects with a different value, and it reads 0 here.
///
/// `None` when the packet does not describe a lens — see
/// [`checked_calib_dim`]. A lens is not the body mask: dropping the mask costs
/// a cosmetic detail of an otherwise correct picture, and dropping this costs
/// the rig, which is the point of dropping it. A rig built on a calibration
/// that is not one renders a wrong image and says nothing, where no rig at all
/// leaves the host to say so.
#[allow(dead_code)]
pub(crate) fn lens(
    d: &RawDewarp,
    video_track: u32,
    picture_dim: Option<(u32, u32)>,
    readout: Option<Readout>,
) -> Option<Lens> {
    lens_with_options("", d, Picture::whole(video_track), picture_dim, d.fx, None, false, readout)
}

#[allow(clippy::too_many_arguments)]
fn lens_with_options(
    product_name: &str,
    d: &RawDewarp,
    picture: Picture,
    picture_dim: Option<(u32, u32)>,
    cal_fx_mean: f64,
    digital_focal_length: Option<f64>,
    is_sbs_proxy: bool,
    readout: Option<Readout>,
) -> Option<Lens> {
    let (k, p) = model_coefficients(d);

    let calib_dim = match checked_calib_dim(d, &k, &p, picture_dim) {
        Ok(dim) => dim,
        Err(quantity) => {
            log::warn!(
                "Dropping the calibration for video track {}: its {quantity} is not a usable value.",
                picture.input
            );
            return None;
        }
    };
    let calib_to_picture = calib_to_picture_map(
        product_name,
        d,
        calib_dim,
        picture_dim,
        cal_fx_mean,
        digital_focal_length,
        is_sbs_proxy,
    );
    let Some(validity) = validity_rad(d, &k, calib_to_picture, picture_dim) else {
        log::warn!(
            "Dropping the calibration for video track {}: its radius never reaches the frame's edge.",
            picture.input
        );
        return None;
    };

    Some(Lens {
        picture,
        intrinsics: Intrinsics {
            model: LensModel::ThetaPoly { k, p },
            calib_dim,
            focal: [d.fx, d.fy],
            centre: [d.cx, d.cy],
            skew: 0.0,
            thermal: thermal(d),
        },
        calib_to_picture,
        mirror: false,
        // DJI states each lens's pose twice in the same packet — as `cam_extri_q`
        // and as this euler triple — and the quaternion is the triple composed
        // `Ry(yaw)·Rz(roll)·Rx(pitch)` (to 2e-6° on the reference clip). It is
        // an extrinsic in the computer-vision sense, **camera from rig**, in a
        // frame whose up is `z`, so `pitch ≈ 90°` is a level lens; re-basing
        // the pitch onto the rig frame's `y`-down and inverting is what makes it
        // the `rig_from_cam` the descriptor carries.
        //
        // Both halves of that reading are load-bearing. Composing the same
        // triple `Rz·Ry·Rx` flips the sign of the back lens's roll, because a
        // half turn of yaw sits between the two orders; taking the result as
        // `rig_from_cam` without inverting flips every angle's sense. Each
        // costs the back-to-back pair over a degree of relative roll, which the
        // stitch renders as the two hemispheres sliding past each other
        // VERTICALLY at both seams — 40 px on a 4096-wide equirect of the Osmo
        // 360, 27 px on the Avata 360 — and only the inverted `Ry·Rz·Rx`
        // registers both products' seams to within a pixel and puts their two
        // optical axes on one line (179.92° apart, against 178.77° the other
        // way, on a body that is machined back to back).
        //
        // `checked_calib_dim` has already refused a non-finite yaw/pitch/roll,
        // so the composition here is a rotation and the normalisation only
        // removes the drift of three multiplications.
        rotation: Quat::from_euler_yzx(d.yaw.to_radians(), d.roll.to_radians(), (d.pitch - 90.0).to_radians())
            .inverse()
            .normalized()
            .expect("a finite euler triple composes to a rotation"),
        // Zero, and not an omission: this vendor bakes the stitching distance
        // into a focal ladder instead of stating where the lens sits.
        translation: [0.0; 3],
        fov_limit: Some(validity),
        // DJI states no image circle: the frame is the boundary, and the angle
        // above is where the calibration's radius reaches it.
        image_circle: None,
        masks: occlusion_mask(d).into_iter().collect(),
        // The file states where the picture ends and nothing about where a
        // stitch stops trusting it: a hard cut at the frame.
        blend: Blend::hard(validity),
        photometric: None,
        // The body states ONE readout for the sensor and both lenses are read
        // by it, so the two cameras carry the same window.
        readout,
        eye: None,
    })
}

/// The calibration frame in whole pixels, once every quantity the lens is built
/// out of has been checked to be one a camera could have written. `Err` names
/// the first that is not, which is what the caller's warning says.
///
/// Everything here arrives as an IEEE float out of a vendor packet and nothing
/// on the wire says it is a real number, so this is where that is decided.
/// Leaving it to the shared descriptors is not the same thing twice: their
/// answer is `Err` for the ENTIRE rig — the projection, both lenses and both
/// pictures — where this one costs a single lens and names the quantity. The
/// orientation test carried a second reason that no longer holds and is
/// corrected here rather than left standing: a euler triple with a NaN in it
/// once produced the IDENTITY rotation, because `Quat::from_axis_angle`
/// answered a non-finite angle with it and `Quat::normalized` answered a
/// non-finite norm with it, so the lens came out pointing along the rig's
/// forward axis and validated cleanly. Both are loud now (`Quat::NAN`, and
/// `None`). And the frame size is divided by only when the calibration space
/// differs from the picture,
/// which it does not on any 360 body seen so far — so on those, a frame size
/// that is not one is silent all the way to the screen.
///
/// Every test is a positive statement of what the value has to be, negated once
/// at the front, because every comparison against a NaN is false whichever way
/// round it is put and only the negated form makes that a refusal.
fn checked_calib_dim(
    d: &RawDewarp,
    k: &[f64; 5],
    p: &[f64; 2],
    picture_dim: Option<(u32, u32)>,
) -> Result<[u32; 2], &'static str> {
    // Not `d.fx != 0.0`, which is what `raw_dewarp!` asks to tell a slot the
    // camera left empty from one it filled. That question has a different
    // answer: `NaN != 0.0` is true, so an empty-slot test passes a NaN through
    // as a populated calibration.
    if ![d.fx, d.fy].iter().all(|v| v.is_finite() && *v > 0.0) {
        return Err("focal length");
    }
    if ![d.cx, d.cy].iter().all(|v| v.is_finite()) {
        return Err("principal point");
    }
    if !k.iter().chain(p).all(|v| v.is_finite()) {
        return Err("distortion table");
    }
    if ![d.yaw, d.pitch, d.roll].iter().all(|v| v.is_finite()) {
        return Err("orientation");
    }
    // Rounded before the range is tested and not after, because a float cast to
    // `u32` saturates rather than wrapping, so the value that has to be in range
    // is the one being cast. The range is the whole test — false for a NaN, for
    // either infinity, for a negative or sub-pixel frame, and for one no `u32`
    // holds — and nothing is clamped to reach it: `f64::max` returns its
    // non-NaN operand, so a clamp written as one hands back its own bound for a
    // NaN, substituting a plausible-looking frame size for a value that was
    // never a frame size at all.
    let frame = [d.width.round(), d.height.round()];
    if !frame.iter().all(|v| (1.0..=f64::from(u32::MAX)).contains(v)) {
        return Err("calibration frame size");
    }
    // The coded picture is not part of the packet, but the map onto it is built
    // by dividing by the frame size, and a picture with a zero side collapses
    // that map instead of scaling it.
    if picture_dim.is_some_and(|(w, h)| w == 0 || h == 0) {
        return Err("coded picture size");
    }
    Ok([frame[0] as u32, frame[1] as u32])
}

/// The radial and tangential coefficients, with the vendor's own legacy fixup
/// applied.
///
/// When both tangential terms are zero the table is one written in the OpenCV
/// `[k1, k2, p1, p2, k3]` order, whose third and fourth entries landed in `k3`
/// and `k4`: DJI reinterprets them as the tangential pair and zeroes them.
fn model_coefficients(d: &RawDewarp) -> ([f64; 5], [f64; 2]) {
    let mut k = d.k;
    let mut p = [d.p.first().copied().unwrap_or(0.0), d.p.get(1).copied().unwrap_or(0.0)];
    if p[0] == 0.0 && p[1] == 0.0 {
        p = [k[2], k[3]];
        k[2] = 0.0;
        k[3] = 0.0;
    }
    (k, p)
}

/// The focal length's temperature model, when the camera measured one.
///
/// The multi-order coefficients win over the single one when the camera ships
/// them — that is the vendor's own precedence — and a body that ships neither,
/// or that clears the enable flag, has no model rather than an identity one.
///
/// This is the one quantity in the packet that degrades instead of costing the
/// lens, and that is what it means rather than a softer standard for it:
/// [`Intrinsics::focal`] is defined as the focal AT the reference temperature —
/// the calibrated value, unmodified — so a lens carrying no model renders at
/// its calibration temperature, which is what every camera that never measured
/// one does. That is a correct image, merely an uncorrected one, and it is a
/// reading a focal length that is not a number does not have.
fn thermal(d: &RawDewarp) -> Option<ThermalFocal> {
    if !d.temp_compen_enable {
        return None;
    }
    let k = match d.temp_compen_k_order.as_slice() {
        [k0, rest @ ..] if *k0 != 0.0 || rest.first().is_some_and(|k1| *k1 != 0.0) => {
            [*k0, rest.first().copied().unwrap_or(0.0)]
        }
        _ => [d.temp_compen_k, 0.0],
    };
    if k == [0.0, 0.0] {
        return None;
    }
    if ![k[0], k[1], d.temperature].iter().all(|v| v.is_finite()) {
        log::warn!("Dropping a temperature model of {k:?} at {} °C: it is not made of real numbers.", d.temperature);
        return None;
    }
    Some(ThermalFocal { reference_c: d.temperature, k })
}

/// Widest a body silhouette may sweep around the optical axis and still say
/// which side of itself it occludes.
///
/// The contour is closed by carrying its two ends away from the axis, so the
/// occluded side is the far one. Past a half turn that stops being a
/// statement: the closed curve then winds a whole turn about the principal
/// point and encloses it, and the even-odd fill comes out exactly inverted —
/// the body reads clear and the rest of the picture reads masked.
///
/// What is bounded is the contour's own **accumulated** turning about the
/// principal point, and not the separation of its two ends. The separation of
/// the ends is folded into `[0, π]` by construction, so it cannot report the
/// very case this bound exists for. The accumulated turn is exact rather than
/// approximate: the closing chord contributes `−wrap(S)` to the winding of the
/// closed curve, so the total is `S − wrap(S)`, which vanishes precisely when
/// `|S| ≤ π`. The gate is the invariant itself.
///
/// It catches that winding flip and nothing else. A contour that doubles back
/// over itself at another radius — out at −10°, round to 170°, back to −20°
/// further out — accumulates 10°, passes, and still self-intersects. Only an
/// O(n²) simplicity test would catch that one, which is not worth running on a
/// 13-point vendor table.
///
/// No clip in the corpus comes near the limit — the Osmo 360's body accumulates
/// 120° — and a table that did would be describing something other than a body.
const MAX_OCCLUSION_SWEEP_DEG: f64 = 170.0;

/// The camera body, which pokes into the bottom of both fisheye circles.
///
/// The vendor writes the silhouette as an **open contour** in calibration
/// pixels — 13 points marching across the bottom of the frame, at a very
/// nearly constant angle from the optical axis — prefixed with the one point
/// of it nearest the axis, which the contour already carries. Read as a closed
/// ring, that repeat pinches the ring into two lobes meeting at the repeated
/// vertex, and the even-odd rule then fills the two crescents between the
/// contour and the chords back to it: thin lens-shaped holes a few degrees
/// wide sitting in the middle of the picture, where the body is not, while the
/// body itself stays unmasked.
///
/// So the repeat is dropped, and the contour is closed where the body actually
/// is: on the far side of it from the optical axis. Both ends are carried
/// radially outward far enough that the segment joining them clears every
/// corner of the calibration frame, which needs nothing but the principal
/// point and holds whichever edge of the frame the body enters from.
///
/// Which repeat that is, is a question of **where** it sits. DJI's prefix
/// duplicates an interior vertex; a repeat in the last position instead means
/// a ring that already closes on its own first vertex, and such a ring is the
/// polygon already. Dropping its leading point rather than its trailing one
/// yields the same ring read from one vertex on, whose closing edge the
/// closure then replaces with a radial detour: the fill becomes ring XOR
/// wedge, the wedge as wide as the ring's vertex spacing and two frame
/// diagonals deep, either painting a stripe across the picture or cutting one
/// out of the body.
///
/// Nothing is emitted when the table cannot describe a body: fewer than three
/// points, an unfilled all-zero slot, a value that is not a real number, a
/// sweep past [`MAX_OCCLUSION_SWEEP_DEG`], or more points than the shared
/// descriptors carry. The last of those is a deliberate trade —
/// `occlusion_pt_x` is unbounded in the schema and the closure adds two, so a
/// long enough table would fail `MAX_MASK_POINTS` at validation instead, and
/// that takes the whole rig with it: the projection, both lenses and both
/// pictures, over one cosmetic mask on one of them.
fn occlusion_mask(d: &RawDewarp) -> Option<MaskPoly> {
    let n = d.occlusion_pt_x.len().min(d.occlusion_pt_y.len());
    if n < 3 {
        return None;
    }
    let mut points: Vec<[f64; 2]> = (0..n).map(|i| [d.occlusion_pt_x[i], d.occlusion_pt_y[i]]).collect();
    // An all-zero array is an unpopulated slot, not a polygon at the origin.
    if points.iter().all(|p| p[0] == 0.0 && p[1] == 0.0) {
        return None;
    }
    // Everything the closure is built out of has to be a real number, and this
    // is where that is decided. A NaN at an *interior* vertex never reaches the
    // sweep gate below and would ride out inside the polygon; an infinite
    // principal point turns the outward step into `inf/inf`. Either way the
    // only thing left to catch it is the geometry validator, which answers by
    // failing the entire rig.
    if !points.iter().flatten().chain([&d.cx, &d.cy, &d.width, &d.height]).all(|v| v.is_finite()) {
        return None;
    }

    // An interior repeat is the vendor's prefix and comes off the front; a
    // trailing one is a ring closing on itself and comes off the back, leaving
    // a polygon that must not then be closed a second time.
    let closed_ring = match points[1..].iter().position(|p| *p == points[0]) {
        Some(j) if j + 2 == points.len() => {
            points.pop();
            true
        }
        Some(_) => {
            points.remove(0);
            false
        }
        None => false,
    };

    if !closed_ring {
        let angle = |p: [f64; 2]| (p[1] - d.cy).atan2(p[0] - d.cx);
        let wrap = |a: f64| a - std::f64::consts::TAU * (a / std::f64::consts::TAU).round();
        let extent: f64 = points.windows(2).map(|w| wrap(angle(w[1]) - angle(w[0]))).sum();
        // Negated, so a contour that reduced to NaN above is refused too.
        if !(extent.abs() <= MAX_OCCLUSION_SWEEP_DEG.to_radians()) {
            return None;
        }
        let (first, last) = (*points.first()?, *points.last()?);
        // The joining segment runs between the outward images of the two ends,
        // so what sets its closest approach to the principal point is the ends'
        // own separation — `far·cos(sweep/2)` — whatever the contour did in
        // between. This puts it at twice the farthest corner of the frame.
        let sweep = {
            let raw = (angle(first) - angle(last)).abs();
            if raw > std::f64::consts::PI { std::f64::consts::TAU - raw } else { raw }
        };
        let far_x = d.cx.abs().max((d.width - d.cx).abs());
        let far_y = d.cy.abs().max((d.height - d.cy).abs());
        let far = 2.0 * far_x.hypot(far_y) / (0.5 * sweep).cos();
        let outward = |p: [f64; 2]| {
            let (dx, dy) = (p[0] - d.cx, p[1] - d.cy);
            let r = dx.hypot(dy);
            (r > 0.0).then(|| [d.cx + dx / r * far, d.cy + dy / r * far])
        };
        points.push(outward(last)?);
        points.push(outward(first)?);
    }

    if points.len() < 3 {
        return None;
    }
    if points.len() > MAX_MASK_POINTS as usize {
        log::warn!("Dropping a {}-point body mask: the geometry descriptors carry {MAX_MASK_POINTS}.", points.len());
        return None;
    }
    Some(MaskPoly { polarity: MaskPolarity::Exclude, points })
}

#[cfg(test)]
#[path = "rig_tests.rs"]
mod tests;
