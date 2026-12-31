// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2021 Adrian <adrian.eddy at gmail>

use std::io::*;
use std::sync::atomic::AtomicBool;
use byteorder::ReadBytesExt;

use crate::tags_impl::*;
use crate::*;
use memchr::memmem;

pub fn detect(buffer: &[u8]) -> bool {
    let hdr = &buffer[..200.min(buffer.len() - 1)];

    memmem::find(hdr, b"Time").is_some() &&
    memmem::find(hdr, b"Xg").is_some() &&
    memmem::find(hdr, b"Yg").is_some() &&
    memmem::find(hdr, b"Zg").is_some() &&
    memmem::find(hdr, b"Pitch").is_some() &&
    memmem::find(hdr, b"Roll").is_some() &&
    memmem::find(hdr, b"Yaw").is_some()
}

pub fn parse<T: Read + Seek>(stream: &mut T, size: u64, cancel_flag: &AtomicBool, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
    let mut gyro = Vec::new();
    let mut accl = Vec::new();

    let mut last_timestamp = 0.0;
    let mut first_timestamp = 0.0;

    // Replace all repeating whitespace with a single space
    let mut buffer = Vec::with_capacity(crate::util::in_memory(size)?);
    let mut prev_chr = '\0';
    while stream.stream_position()? < size {
        util::check_cancelled(cancel_flag)?;
        let chr = stream.read_u8()? as char;
        if !(prev_chr.is_ascii_whitespace() && chr.is_ascii_whitespace()) || chr == '\n' {
            buffer.push(chr as u8);
            prev_chr = chr;
        }
    }
    let d = Cursor::new(&buffer[..]);

    let mut csv = csv::ReaderBuilder::new()
        .has_headers(true)
        .trim(csv::Trim::All)
        .delimiter(if memmem::find(&buffer, b"Time Xg Yg Zg").is_some() { b' ' } else { b',' })
        .flexible(true)
        .from_reader(d);

    let h = csv.headers()?.clone();
    let mut rows = util::Rows::new(csv, cancel_flag);
    while let Some(row) = rows.next() {
        let row = row?;
        let map = util::create_csv_map_hdr(&row, &h);

        let Some(mut ts) = map.get("Time").and_then(|x| x.parse::<f64>().ok()) else { rows.leave_out(); continue; };
        if first_timestamp == 0.0 {
            first_timestamp = ts;
        }
        let (time, readings_before) = (ts, accl.len() + gyro.len());
        ts -= first_timestamp;

        crate::try_block!({
            accl.push(TimeVector3 {
                t: ts as f64,
                x: map.get("Xg")?.parse::<f64>().ok()?,
                y: map.get("Yg")?.parse::<f64>().ok()?,
                z: map.get("Zg")?.parse::<f64>().ok()?
            });
        });
        crate::try_block!({
            gyro.push(TimeVector3 {
                t: ts as f64,
                x: map.get("Pitch")?.parse::<f64>().ok()?,
                y: map.get("Roll") ?.parse::<f64>().ok()?,
                z: map.get("Yaw")  ?.parse::<f64>().ok()?
            });
        });
        if accl.len() + gyro.len() == readings_before { rows.leave_out(); continue; }
        last_timestamp = time;
    }
    rows.finish(!gyro.is_empty() || !accl.is_empty())?;

    let mut map = GroupedTagMap::new();

    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Data, "Accelerometer data", Vec_TimeVector3_f64, |v| format!("{:?}", v), accl, vec![]), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Unit, "Accelerometer unit", String, |v| v.to_string(), "m/s²".into(),  Vec::new()), &options);

    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Data, "Gyroscope data",     Vec_TimeVector3_f64, |v| format!("{:?}", v), gyro, vec![]), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Unit, "Gyroscope unit",     String, |v| v.to_string(), "rad/s".into(), Vec::new()), &options);

    let imu_orientation = "XYZ"; // TODO
    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Orientation, "IMU orientation", String, |v| v.to_string(), imu_orientation.into(), Vec::new()), &options);

    Ok(vec![
        SampleInfo { timestamp_ms: first_timestamp as f64, duration_ms: (last_timestamp - first_timestamp) as f64, tag_map: Some(map), ..Default::default() }
    ])
}
