// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2022 Adrian <adrian.eddy at gmail>

use std::io::*;
use std::sync::atomic::AtomicBool;
use crate::tags_impl::*;
use crate::*;

fn is_numbers_only(buf: &[u8]) -> bool {
    if buf.len() < 10 { return false; }

    for c in buf {
        // OpenCamera Sensors produces csv files without any letters/headers, so numbers and comma are the only valid contents
        if !(c.is_ascii_digit() || *c == b'.' || *c == b'e' || *c == b'E' || *c == b',' || *c == b'-' || c.is_ascii_whitespace()) {
            return false;
        }
    }
    return true;
}

fn get_possible_paths(path: &str) -> Vec<String> {
    let filename = filesystem::get_filename(path);

    let mut ret = Vec::new();
    let mut buf = vec![0u8; 200];

    if let Ok(mut f) = filesystem::open_file(&path) {
        if let Ok(_) = f.file.read_exact(&mut buf) {
            if filename.ends_with("gyro.csv") || filename.ends_with("accel.csv") || filename.ends_with("_imu_timestamps.csv") || filename.ends_with("magnetic.csv") {
                if is_numbers_only(&buf) {
                    let name_start = filename.replace("gyro.csv", "")
                                             .replace("accel.csv", "")
                                             .replace("_imu_timestamps.csv", "")
                                             .replace("magnetic.csv", "");
                    let files = filesystem::list_folder(&filesystem::get_folder(path));
                    let expected = [ format!("{}gyro.csv", name_start), format!("{}accel.csv", name_start), format!("{}magnetic.csv", name_start) ];
                    for x in files.iter().filter_map(|(n, p)| if expected.contains(n) { Some(p) } else { None }) {
                        ret.push(x.clone());
                    }
                }
            }
            if filename.ends_with(".mp4") {
                let new_name = format!("{}gyro.csv", filename.replace(".mp4", ""));

                let part = filename.replace("VID_", "").replace(".mp4", "");
                let files = filesystem::list_folder(&filesystem::get_folder(path));
                if let Some(p) = files.iter().find_map(|(name, path)| if name == &part { Some(path) } else { None }) {
                    let files = filesystem::list_folder(p);
                    if let Some(p) = files.iter().find_map(|(name, path)| if name == &new_name { Some(path) } else { None }) {
                        return get_possible_paths(&p);
                    }
                }
                if let Some(p) = files.iter().find_map(|(name, path)| if name == &new_name { Some(path) } else { None }) {
                    return get_possible_paths(&p);
                }
            }
        }
    }
    ret
}

pub fn detect(_buffer: &[u8], filepath: &str, options: &crate::InputOptions) -> bool {
    if options.dont_look_for_sidecar_files {
        return false;
    }
    !get_possible_paths(filepath).is_empty()
}

pub fn parse<T: Read + Seek>(_stream: &mut T, _size: u64, filepath: &str, cancel_flag: &AtomicBool, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
    let paths = get_possible_paths(filepath);

    let mut gyro = Vec::new();
    let mut accl = Vec::new();
    let mut magn = Vec::new();

    let mut last_timestamp = 0.0;
    let mut first_timestamp = 0.0;

    let mut left_out = 0;
    for path in paths {
        let filename = filesystem::get_filename(&path);
        let mut file = filesystem::open_file(&path)?;

        let csv = csv::ReaderBuilder::new()
            .has_headers(false)
            .trim(csv::Trim::All)
            .delimiter(b',')
            .from_reader(&mut file.file);

        let mut rows = util::Rows::new(csv, cancel_flag);
        while let Some(row) = rows.next() {
            let row = row?;
            let numbers = row.iter().map(|x| x.parse::<f64>().ok()).collect::<Option<Vec<_>>>();
            let Some(&[x, y, z, time]) = numbers.as_deref() else { rows.leave_out(); continue; };
            last_timestamp = time / 1_000_000_000.0;
            if first_timestamp == 0.0 {
                first_timestamp = last_timestamp;
            }
            let reading = TimeVector3 { t: last_timestamp - first_timestamp, x, y, z };
            if filename.ends_with("gyro.csv") {
                gyro.push(reading);
            } else if filename.ends_with("accel.csv") {
                accl.push(reading);
            } else if filename.ends_with("magnetic.csv") {
                magn.push(reading);
            }
        }
        left_out += rows.left_out;
    }
    util::report_rows_left_out(left_out, !gyro.is_empty() || !accl.is_empty() || !magn.is_empty())?;

    let mut map = GroupedTagMap::new();

    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Data, "Accelerometer data", Vec_TimeVector3_f64, |v| format!("{:?}", v), accl, vec![]), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Data, "Gyroscope data",     Vec_TimeVector3_f64, |v| format!("{:?}", v), gyro, vec![]), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Magnetometer,  TagId::Data, "Magnetometer data",  Vec_TimeVector3_f64, |v| format!("{:?}", v), magn, vec![]), &options);

    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Unit, "Accelerometer unit", String, |v| v.to_string(), "m/s²" .into(), Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Unit, "Gyroscope unit",     String, |v| v.to_string(), "rad/s".into(), Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Magnetometer,  TagId::Unit, "Magnetometer unit",  String, |v| v.to_string(), "μT"   .into(), Vec::new()), &options);

    let imu_orientation = "XYZ";
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Magnetometer,  TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);

    Ok(vec![
        SampleInfo { timestamp_ms: first_timestamp as f64, duration_ms: (last_timestamp - first_timestamp) as f64, tag_map: Some(map), ..Default::default() }
    ])
}
