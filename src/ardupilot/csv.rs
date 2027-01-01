// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2021 Adrian <adrian.eddy at gmail>

use std::io::*;
use std::sync::{ Arc, atomic::AtomicBool };

use crate::tags_impl::*;
use crate::*;

pub fn parse<T: Read + Seek, F: Fn(f64)>(stream: &mut T, _size: u64, _progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
    let mut gyro = Vec::new();
    let mut accl = Vec::new();

    let csv = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(stream);

    let time_scale = 1.0e-6;
    // Where a kind of message has its gyroscope and accelerometer readings, and the fewest fields it has
    let mut rows = util::Rows::new(csv, &cancel_flag);
    while let Some(row) = rows.next() {
        let row = row?;
        let (fields, g, a) = match &row[0] {
            "VSTB" => (8, Some(2), Some(5)),
            "IMU"  => (9, Some(3), Some(6)),
            "GYR"  => (7, Some(4), None),
            "ACC"  => (7, None, Some(4)),
            _ => continue,
        };
        if row.len() < fields { rows.leave_out(); continue; }

        let readings = crate::try_block!(_, {
            let t = row[1].parse::<f64>().ok()? * time_scale;
            let vector = |at: usize| Some(TimeVector3 { t, x: row[at].parse().ok()?, y: row[at + 1].parse().ok()?, z: row[at + 2].parse().ok()? });
            let g = match g { Some(at) => Some(vector(at)?), None => None };
            let a = match a { Some(at) => Some(vector(at)?), None => None };
            (g, a)
        });
        let Some((g, a)) = readings else { rows.leave_out(); continue; };
        gyro.extend(g);
        accl.extend(a);
    }
    rows.finish(!gyro.is_empty() || !accl.is_empty())?;

    let mut map = GroupedTagMap::new();

    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Data, "Accelerometer data", Vec_TimeVector3_f64, |v| format!("{:?}", v), accl, vec![]), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Data, "Gyroscope data",     Vec_TimeVector3_f64, |v| format!("{:?}", v), gyro, vec![]), &options);

    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Unit, "Accelerometer unit", String, |v| v.to_string(), "m/s²".into(),  Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Unit, "Gyroscope unit",     String, |v| v.to_string(), "rad/s".into(), Vec::new()), &options);

    let imu_orientation = "zyx";
    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);

    Ok(vec![
        SampleInfo { tag_map: Some(map), ..Default::default() }
    ])
}
