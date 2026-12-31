// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2022 Adrian <adrian.eddy at gmail>

use std::io::*;
use std::sync::atomic::AtomicBool;
use crate::tags_impl::*;
use crate::*;

// WARNING: Flight logs from DJI FPV are not usable in Gyroflow due to low sampling rate and lack of camera angle information.

pub fn parse<T: Read + Seek>(stream: &mut T, _size: u64, cancel_flag: &AtomicBool, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
    let mut headers = None;

    let mut gyro = Vec::new();
    let mut accl = Vec::new();
    let mut magn = Vec::new();
    let mut quat = Vec::new();

    let mut last_timestamp = 0.0;
    let mut first_timestamp = 0.0;

    let csv = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .delimiter(b',')
        .from_reader(stream);

    let mut rows = util::Rows::new(csv, cancel_flag);
    while let Some(row) = rows.next() {
        let row = row?;
        if let Some(ref h) = headers {
            let map = util::create_csv_map(&row, &h);

            let Some(ts) = map.get("Clock:offsetTime").and_then(|x| x.parse::<f64>().ok()) else { rows.leave_out(); continue; };
            if first_timestamp == 0.0 {
                first_timestamp = ts;
            }
            let readings_before = accl.len() + gyro.len() + magn.len() + quat.len();
            // if ts > 20.0 {
            //     dbg!(&map);
            // }

            crate::try_block!({
                accl.push(TimeVector3 {
                    t: ts as f64,
                    x: map.get("IMU_ATTI(0):accelX")?.parse::<f64>().ok()?,
                    y: map.get("IMU_ATTI(0):accelY")?.parse::<f64>().ok()?,
                    z: map.get("IMU_ATTI(0):accelZ")?.parse::<f64>().ok()?
                });
            });
            crate::try_block!({
                gyro.push(TimeVector3 {
                    t: ts as f64,
                    x: map.get("IMU_ATTI(0):gyroX")?.parse::<f64>().ok()?,
                    y: map.get("IMU_ATTI(0):gyroY")?.parse::<f64>().ok()?,
                    z: map.get("IMU_ATTI(0):gyroZ")?.parse::<f64>().ok()?
                });
            });
            crate::try_block!({
                magn.push(TimeVector3 {
                    t: ts as f64,
                    x: map.get("IMU_ATTI(0):magX")?.parse::<f64>().ok()?,
                    y: map.get("IMU_ATTI(0):magY")?.parse::<f64>().ok()?,
                    z: map.get("IMU_ATTI(0):magZ")?.parse::<f64>().ok()?
                });
            });
            crate::try_block!({
                quat.push(TimeQuaternion {
                    t: ts as f64 * 1000.0,
                    v: util::multiply_quats(
                        (map.get("IMU_ATTI(0):quatW:D")?.parse::<f64>().ok()?,
                        map.get("IMU_ATTI(0):quatX:D")?.parse::<f64>().ok()?,
                        map.get("IMU_ATTI(0):quatY:D")?.parse::<f64>().ok()?,
                        map.get("IMU_ATTI(0):quatZ:D")?.parse::<f64>().ok()?),
                        (0.5, -0.5, -0.5, 0.5),
                    ),
                });
            });
            // The other modules' rows have none, one shorter than the header is cut
            let has_readings = accl.len() + gyro.len() + magn.len() + quat.len() > readings_before;
            if !has_readings && row.len() < h.len() { rows.leave_out(); continue; }
            last_timestamp = ts;
        } else if row.len() > 3 {
            headers = Some(row.iter().map(|x| x.trim().into()).collect::<Vec<String>>());
        }
    }

    rows.finish(!gyro.is_empty() || !accl.is_empty() || !magn.is_empty() || !quat.is_empty())?;

    let mut map = GroupedTagMap::new();

    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Data, "Accelerometer data", Vec_TimeVector3_f64, |v| format!("{:?}", v), accl, vec![]), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Data, "Gyroscope data",     Vec_TimeVector3_f64, |v| format!("{:?}", v), gyro, vec![]), &options);

    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Unit, "Accelerometer unit", String, |v| v.to_string(), "g".into(), Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Unit, "Gyroscope unit",     String, |v| v.to_string(), "deg/s".into(), Vec::new()), &options);

    let imu_orientation = "zyx";
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);

    util::insert_tag(&mut map, tag!(parsed GroupId::Magnetometer,  TagId::Data, "Magnetometer data", Vec_TimeVector3_f64, |v| format!("{:?}", v), magn, vec![]), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Magnetometer,  TagId::Unit, "Magnetometer unit", String, |v| v.to_string(), "μT".into(), Vec::new()), &options);

    util::insert_tag(&mut map, tag!(parsed GroupId::Quaternion,    TagId::Data, "Quaternion data",   Vec_TimeQuaternion_f64,  |v| format!("{:?}", v), quat, vec![]), &options);

    Ok(vec![
        SampleInfo { timestamp_ms: first_timestamp as f64, duration_ms: (last_timestamp - first_timestamp) as f64, tag_map: Some(map), ..Default::default() }
    ])
}
