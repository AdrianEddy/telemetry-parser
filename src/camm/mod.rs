// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2023 Adrian <adrian.eddy at gmail>

use std::io::*;
use std::sync::{ Arc, atomic::AtomicBool };

use crate::tags_impl::*;
use crate::*;
use byteorder::{ ReadBytesExt, LittleEndian };
use memchr::memmem;

#[derive(Default)]
pub struct Camm {
    pub model: Option<String>,
    frame_readout_time: Option<f64>
}

// We could parse that too
// https://github.com/google/spatial-media/blob/master/docs/spherical-video-v2-rfc.md

impl Camm {
    pub fn camera_type(&self) -> String {
        "CAMM".to_owned()
    }
    pub fn has_accurate_timestamps(&self) -> bool {
        false
    }
    pub fn possible_extensions() -> Vec<&'static str> {
        vec!["mp4", "mov"]
    }
    pub fn frame_readout_time(&self) -> Option<f64> {
        self.frame_readout_time
    }
    pub fn normalize_imu_orientation(v: String) -> String {
        v
    }

    pub fn detect<P: AsRef<std::path::Path>>(buffer: &[u8], _filepath: P, _options: &crate::InputOptions) -> Option<Self> {
        for camm_pos in memmem::find_iter(buffer, b"camm") {
            if buffer.len() > 16 + camm_pos && &buffer[4..8] == b"ftyp" && &buffer[camm_pos-4-4-4-4..camm_pos-4-4-4] == b"stsd" {
                return Some(Self::default());
            }
        }
        None
    }

    pub fn parse<T: Read + Seek, F: Fn(f64)>(&mut self, stream: &mut T, size: u64, progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
        let mut gyro = Vec::new();
        let mut accl = Vec::new();
        let mut magn = Vec::new();
        let mut pos = Vec::new();
        let mut quats = Vec::new();
        let mut gps = Vec::new();

        let mut samples = Vec::new();

        util::get_metadata_track_samples(stream, size, false, |info: SampleInfo, data: &[u8], file_position: u64, _video_md: Option<&VideoMetadata>| {
            if size > 0 {
                progress_cb(((info.track_index as f64 - 1.0) + (file_position as f64 / size as f64)) / 3.0);
            }

            if data.len() >= 4 {
                // https://developers.google.com/streetview/publish/camm-spec
                let mut d = Cursor::new(data);
                crate::try_block!({
                    let _reserved = d.read_u16::<LittleEndian>().ok()?;
                    let typ = d.read_u16::<LittleEndian>().ok()?;
                    match typ {
                        0 => { // angle_axis
                            let x = d.read_f32::<LittleEndian>().ok()? as f64;
                            let y = -d.read_f32::<LittleEndian>().ok()? as f64;
                            let z = -d.read_f32::<LittleEndian>().ok()? as f64;

                            // The vector's direction is the axis and its length is the angle
                            let angle_rad = (x*x + y*y + z*z).sqrt();

                            // Convert to quaternion. No rotation has no axis, and is the identity quaternion
                            let s = if angle_rad > 0.0 { (angle_rad / 2.0).sin() / angle_rad } else { 0.0 };
                            let quat = Quaternion {
                                x: x * s,
                                y: y * s,
                                z: z * s,
                                w: (angle_rad / 2.0).cos()
                            };

                            quats.push(TimeQuaternion { t: info.timestamp_ms, v: quat });
                        },
                        1 => {
                            let _pixel_exposure_time = d.read_i32::<LittleEndian>().ok()?;
                            let rolling_shutter_skew_time = d.read_i32::<LittleEndian>().ok()?;
                            self.frame_readout_time = Some(rolling_shutter_skew_time as f64 / 1000000.0); // nanoseconds to milliseconds
                        },
                        2 => { // gyro
                            gyro.push(TimeVector3 { t: info.timestamp_ms / 1000.0,
                                x: d.read_f32::<LittleEndian>().ok()? as f64,
                                y: d.read_f32::<LittleEndian>().ok()? as f64,
                                z: d.read_f32::<LittleEndian>().ok()? as f64
                            });
                        },
                        3 => { // acceleration
                            accl.push(TimeVector3 { t: info.timestamp_ms / 1000.0,
                                x: d.read_f32::<LittleEndian>().ok()? as f64,
                                y: d.read_f32::<LittleEndian>().ok()? as f64,
                                z: d.read_f32::<LittleEndian>().ok()? as f64
                            });
                        },
                        4 => { // position
                            pos.push(TimeVector3 { t: info.timestamp_ms,
                                x: d.read_f32::<LittleEndian>().ok()? as f64,
                                y: d.read_f32::<LittleEndian>().ok()? as f64,
                                z: d.read_f32::<LittleEndian>().ok()? as f64
                            });
                        },
                        5 => { // minimal gps
                            let latitude  = d.read_f64::<LittleEndian>().ok()?; // degrees
                            let longitude = d.read_f64::<LittleEndian>().ok()?; // degrees
                            let altitude  = d.read_f64::<LittleEndian>().ok()?; // degrees
                            gps.push(GpsData {
                                is_acquired: true,
                                unix_timestamp: info.timestamp_ms / 1000.0,
                                lat: latitude,
                                lon: longitude,
                                speed: 0.0,
                                track: 0.0,
                                altitude
                            });
                        },
                        6 => { // gps
                            let time_gps_epoch      = d.read_f64::<LittleEndian>().ok()?; // seconds
                            let gps_fix_type        = d.read_i32::<LittleEndian>().ok()?; // 0 (no fix), 2 (2D fix), 3 (3D fix)
                            let latitude            = d.read_f64::<LittleEndian>().ok()?; // degrees
                            let longitude           = d.read_f64::<LittleEndian>().ok()?; // degrees
                            let altitude            = d.read_f32::<LittleEndian>().ok()? as f64; // meters
                            let _horizontal_accuracy = d.read_f32::<LittleEndian>().ok()?; // meters
                            let _vertical_accuracy   = d.read_f32::<LittleEndian>().ok()?; // meters
                            let _velocity_east       = d.read_f32::<LittleEndian>().ok()?; // meters/seconds
                            let _velocity_north      = d.read_f32::<LittleEndian>().ok()?; // meters/seconds
                            let _velocity_up         = d.read_f32::<LittleEndian>().ok()?; // meters/seconds
                            let _speed_accuracy      = d.read_f32::<LittleEndian>().ok()?; // meters/seconds

                            gps.push(GpsData {
                                is_acquired: gps_fix_type > 0,
                                unix_timestamp: time_gps_epoch,
                                lat: latitude,
                                lon: longitude,
                                speed: 0.0, // TODO
                                track: 0.0, // TODO
                                altitude
                            });
                        },
                        7 => { // magnetic_field
                            magn.push(TimeVector3 { t: info.timestamp_ms / 1000.0,
                                x: d.read_f32::<LittleEndian>().ok()? as f64,
                                y: d.read_f32::<LittleEndian>().ok()? as f64,
                                z: d.read_f32::<LittleEndian>().ok()? as f64
                            });
                        },
                        _ => {
                            log::warn!("Unknown CAMM type: {typ}: {}", pretty_hex::pretty_hex(&data));
                        }
                    }
                });
            }
            ControlFlow::Continue(())
        }, cancel_flag)?;

        let mut map = GroupedTagMap::new();

        util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Data, "Accelerometer data", Vec_TimeVector3_f64, |v| format!("{:?}", v), accl, vec![]), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Data, "Gyroscope data",     Vec_TimeVector3_f64, |v| format!("{:?}", v), gyro, vec![]), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Magnetometer,  TagId::Data, "Magnetometer data",  Vec_TimeVector3_f64, |v| format!("{:?}", v), magn, vec![]), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Position3D,    TagId::Data, "3D position data",   Vec_TimeVector3_f64, |v| format!("{:?}", v), pos, vec![]), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Quaternion,    TagId::Data, "Quaternion data",    Vec_TimeQuaternion_f64, |v| format!("{:?}", v), quats, vec![]), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::GPS,           TagId::Data, "GPS data",           Vec_GpsData, |v| format!("{:?}", v), gps, vec![]), &options);

        util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Unit, "Accelerometer unit", String, |v| v.to_string(), "m/s²".into(),  Vec::new()), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Unit, "Gyroscope unit",     String, |v| v.to_string(), "rad/s".into(), Vec::new()), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Magnetometer,  TagId::Unit, "Magnetometer unit",  String, |v| v.to_string(), "μT".into(), Vec::new()), &options);

        let imu_orientation = "yxz";
        util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Magnetometer,  TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);

        samples.insert(0, SampleInfo { tag_map: Some(map), ..Default::default() });

        Ok(samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(typ: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        [&(body.len() as u32 + 8).to_be_bytes()[..], typ, &body].concat()
    }

    /// The tags of an MP4 whose only track is a CAMM one, of a single sample
    fn parse_camm_sample(typ: u16, payload: &[u8]) -> GroupedTagMap {
        let sample = [&[0, 0][..], &typ.to_le_bytes(), payload].concat();
        let ftyp = atom(b"ftyp", &[b"isom", &[0; 4], b"isom"]);
        let be = |v: &[u32]| v.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<u8>>();

        let stbl = atom(b"stbl", &[
            &atom(b"stsd", &[&be(&[0, 1]), &atom(b"camm", &[&be(&[0, 1])])]),
            &atom(b"stts", &[&be(&[0, 1, 1, 1000])]),
            &atom(b"stsc", &[&be(&[0, 1, 1, 1, 1])]),
            &atom(b"stsz", &[&be(&[0, sample.len() as u32, 1])]),
            &atom(b"stco", &[&be(&[0, 1, ftyp.len() as u32 + 8])]),
        ]);
        let mdia = atom(b"mdia", &[
            &atom(b"mdhd", &[&be(&[0, 0, 0, 1000, 1000, 0])]),
            &atom(b"hdlr", &[&be(&[0, 0]), b"meta", &[0; 13]]),
            &atom(b"minf", &[&stbl]),
        ]);
        let mvhd = atom(b"mvhd", &[&be(&[0, 0, 0, 1000, 1000]), &[0; 80]]);
        let tkhd = atom(b"tkhd", &[&be(&[7, 0, 0, 1, 0, 1000]), &[0; 60]]);
        let moov = atom(b"moov", &[&mvhd, &atom(b"trak", &[&tkhd, &mdia])]);
        let file = [ftyp, atom(b"mdat", &[&sample]), moov].concat();

        let mut camm = Camm::detect(&file, "", &Default::default()).unwrap();
        let samples = camm.parse(&mut Cursor::new(&file), file.len() as u64, |_| (), Default::default(), Default::default()).unwrap();
        samples.into_iter().next().unwrap().tag_map.unwrap()
    }

    fn quaternion_of(angle_axis: [f32; 3]) -> [f64; 4] {
        let payload = angle_axis.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
        let map = parse_camm_sample(0, &payload);
        let quats: &Vec<TimeQuaternion<f64>> = map.get(&GroupId::Quaternion).unwrap().get_t(TagId::Data).unwrap();
        assert_eq!(quats.len(), 1);
        let q = &quats[0].v;
        [q.w, q.x, q.y, q.z]
    }

    #[test]
    fn no_rotation_is_the_identity_quaternion() {
        assert_eq!(quaternion_of([0.0, 0.0, 0.0]), [1.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn a_rotation_is_split_into_its_axis_and_half_its_angle() {
        let q = quaternion_of([std::f32::consts::FRAC_PI_2, 0.0, 0.0]);
        let half = std::f64::consts::FRAC_1_SQRT_2;
        assert!((q[0] - half).abs() < 1e-6 && (q[1] - half).abs() < 1e-6, "{q:?}");
        assert_eq!(q[2..], [0.0, 0.0]);
    }
}
