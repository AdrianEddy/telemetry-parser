// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2021 Gro2mi

use std::io::*;
use std::sync::atomic::AtomicBool;

use crate::tags_impl::*;
use crate::*;
use memchr::memmem;

pub fn detect(buffer: &[u8]) -> bool {
    memmem::find(buffer, b"time,seconds_elapsed").is_some()
}

pub fn parse<T: Read + Seek>(stream: &mut T, _size: u64, path: &str, cancel_flag: &AtomicBool, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
    // Of the gyroscope, the accelerometer and the magnetometer: the readings of the file of each, and of its uncalibrated
    // one, which are taken where there are any
    const SENSORS: [&str; 3] = ["Gyroscope", "Accelerometer", "Magnetometer"];
    let mut readings: [[Vec<TimeVector3<f64>>; 2]; 3] = Default::default();
    let mut left_out = 0;

    let mut last_timestamp = 0.0;
    let mut first_timestamp = 0.0;

    let mut read_from_stream = |filename: &str, stream: &mut dyn Read| -> Result<()> {
        let mut csv = csv::ReaderBuilder::new()
            .has_headers(true)
            .trim(csv::Trim::All)
            .from_reader(stream);

        let h = csv.headers()?.clone();
        let mut of_file = SENSORS.iter().position(|sensor| filename.contains(sensor))
            .map(|i| &mut readings[i][filename.contains("Uncalibrated") as usize]);

        let mut rows = util::Rows::new(csv, cancel_flag);
        while let Some(row) = rows.next() {
            let row = row?;
            let map = util::create_csv_map_hdr(&row, &h);

            let reading = crate::try_block!(_, {
                let time = map.get("time")?.parse::<f64>().ok()?; // nanoseconds since UNIX epoch
                if first_timestamp == 0.0 {
                    first_timestamp = time;
                }
                let t = (time - first_timestamp) * 1.0e-9; // nanoseconds to seconds
                (time, TimeVector3 { t, x: map.get("x")?.parse().ok()?, y: map.get("y")?.parse().ok()?, z: map.get("z")?.parse().ok()? })
            });
            let Some((time, reading)) = reading else { if of_file.is_some() { rows.leave_out(); } continue; };
            last_timestamp = time;
            if let Some(of_file) = &mut of_file {
                of_file.push(reading);
            }
        }
        left_out += rows.left_out;
        Ok(())
    };

    let filename = filesystem::get_filename(&path);
    read_from_stream(&filename, stream)?;

    let other_filenames = [ "Accelerometer.csv", "Gyroscope.csv", "Magnetometer.csv", "AccelerometerUncalibrated.csv", "GyroscopeUncalibrated.csv", "MagnetometerUncalibrated.csv" ];
    for x in filesystem::list_folder(&filesystem::get_folder(path)) {
        if filename == x.0 { continue; }
        if other_filenames.contains(&x.0.as_str()) {
            if let Ok(mut buffer) = filesystem::open_file(&x.1) {
                read_from_stream(&x.0, &mut buffer.file)?;
            }
        }
    }

    util::report_rows_left_out(left_out, readings.as_flattened().iter().any(|x| !x.is_empty()))?;
    let [gyro, accl, magn] = readings.map(|[calibrated, uncalibrated]| if uncalibrated.is_empty() { calibrated } else { uncalibrated });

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
