// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2021 Adrian <adrian.eddy at gmail>

use std::collections::BTreeMap;
use std::rc::*;
use std::io::*;
use std::sync::{ Arc, atomic::AtomicBool };

use crate::tags_impl::*;
use crate::*;

pub fn parse<T: Read + Seek, F: Fn(f64)>(stream: &mut T, _size: u64, _progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
    let gyro_only = options.blackbox_gyro_only;

    let mut metadata = BTreeMap::new();

    let mut headers = None;

    let csv = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(stream);
    let mut has_readings = false;
    let mut rows = util::Rows::new(csv, &cancel_flag);
    while let Some(row) = rows.next() {
        let row = row?;
        if row.len() == 2 {
            metadata.insert(row[0].to_owned(), row[1].to_owned());
            continue;
        }
        if &row[0] == "loopIteration" {
            let hdrlist = row.iter().collect::<Vec<&str>>();
            headers = Some(super::BlackBox::prepare_vectors_from_headers(&hdrlist));
            continue;
        }
        if let Some(ref h) = headers {
            let Some(time) = row.get(1).and_then(|time| time.parse::<i64>().ok()).filter(|_| row.len() >= h.columns.len()) else {
                rows.leave_out();
                continue;
            };
            let is_motion = |col: &super::HeaderTagDesc| matches!(col.desc.borrow().group, GroupId::Gyroscope | GroupId::Accelerometer);
            if h.columns.iter().zip(row.iter()).any(|(col, value)| is_motion(col) && value.parse::<f64>().is_err()) {
                rows.leave_out();
                continue;
            }
            let time = time as f64 / 1000000.0;
            has_readings = true;
            for (col, value) in h.columns.iter().zip(row.iter()) {
                let mut desc = col.desc.as_ref().borrow_mut();
                if let Ok(f) = value.parse::<f64>() {
                    super::BlackBox::insert_value_to_vec(&mut desc, time, f, col.index, gyro_only);
                } else {
                    super::BlackBox::insert_value_to_vec(&mut desc, time, f64::NAN, col.index, gyro_only);
                    // eprintln!("Invalid float {}", value);
                }
            }
            if options.probe_only {
                break;
            }
        }
    }
    rows.finish(has_readings)?;

    let mut map = GroupedTagMap::new();

    // Remove from `metadata` because we will have it in the Scale tag
    let accl_scale = util::header_number(&mut metadata, "acc_1G", 1.0)?;
    let gyro_scale = util::header_number(&mut metadata, "gyro_scale", 1.0)?;

    util::insert_tag(&mut map,
        tag!(parsed GroupId::Default, TagId::Metadata, "Extra metadata", Json, |v| format!("{:?}", v), serde_json::to_value(metadata).map_err(|_| Error::new(ErrorKind::Other, "Serialize error"))?, vec![]),
    &options);

    util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Scale, "Gyroscope scale",     f64, |v| format!("{:?}", v), gyro_scale, vec![]), &options);
    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Scale, "Accelerometer scale", f64, |v| format!("{:?}", v), accl_scale, vec![]), &options);

    util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Unit,  "Accelerometer unit", String, |v| v.to_string(), "g".into(),  Vec::new()), &options);

    if let Some(mut column_struct) = headers {
        drop(column_struct.columns); // Release all weak pointers

        // Add filled vectors to the tag map
        for desc in column_struct.descriptions.drain(..) {
            if let Ok(desc) = Rc::try_unwrap(desc) {
                util::insert_tag(&mut map, desc.into_inner(), &options);
            }
        }

        Ok(vec![
            SampleInfo { tag_map: Some(map), ..Default::default() }
        ])
    } else {
        Err(ErrorKind::InvalidInput.into())
    }
}
