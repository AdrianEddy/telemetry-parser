// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2021 Adrian <adrian.eddy at gmail>

use std::rc::*;
use std::io::*;
use std::sync::{ Arc, atomic::AtomicBool };

use crate::tags_impl::*;
use crate::*;
use fc_blackbox::BlackboxRecord;
use fc_blackbox::MultiSegmentBlackboxReader;

pub fn parse<T: Read + Seek, F: Fn(f64)>(stream: &mut T, _size: u64, _progress_cb: F, cancel_flag: Arc<AtomicBool>, options: crate::InputOptions) -> Result<Vec<SampleInfo>> {
    let gyro_only = options.blackbox_gyro_only;

    let mut samples = Vec::new();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes)?;

    let mut first_timestamp = None;
    let mut last_timestamp = None;

    for (i, mut bbox) in MultiSegmentBlackboxReader::from_bytes(&bytes).successful_only().enumerate() {
        // Remove acc_1G from `other_headers` because we will have it in Accelerometer/Scale tag, instead of in metadata
        let accl_scale = match bbox.header.other_headers.remove("acc_1G") {
            Some(v) => v.parse::<f64>().map_err(|_| Error::new(ErrorKind::InvalidData, format!("the log's acc_1G isn't a number: {v:?}")))?,
            None => 1.0,
        };
        let gyro_scale = bbox.header.raw_gyro_scale as f64;

        let mut map = GroupedTagMap::new();

        // The log's other header fields, in the order of their names, as the CSV reader gives them: `fc_blackbox` holds
        // them in a `HashMap`, whose order changes from one run to the next
        let other_headers = bbox.header.other_headers.iter().collect::<std::collections::BTreeMap<_, _>>();
        util::insert_tag(&mut map, tag!(parsed GroupId::Default, TagId::Metadata, "Extra metadata", Json, |v| format!("{:?}", v), {
            serde_json::to_value(&other_headers).map_err(|_| Error::new(ErrorKind::Other, "Serialize error"))?
        }, vec![]), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Gyroscope,     TagId::Scale, "Gyroscope scale",     f64, |v| format!("{:?}", v), gyro_scale, vec![]), &options);
        util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Scale, "Accelerometer scale", f64, |v| format!("{:?}", v), accl_scale, vec![]), &options);

        util::insert_tag(&mut map, tag!(parsed GroupId::Accelerometer, TagId::Unit,  "Accelerometer unit", String, |v| v.to_string(), "g".into(),  Vec::new()), &options);

        let headers = bbox.header.ip_fields_in_order.iter().map(|x| x.name.as_str()).collect::<Vec<&str>>();
        let mut column_struct = super::BlackBox::prepare_vectors_from_headers(&headers);

        let mut prev_iteration = -1;
        let mut prev_time = -1;

        while let Some(record) = bbox.next() {
            util::check_cancelled(&cancel_flag)?;
            match record {
                BlackboxRecord::Main(values) => {
                    // In normal circumstances iterations and time go up, so if they don't, the rest of the log is corrupted
                    if prev_iteration > values[0] || prev_time > values[1] { break; }

                    prev_iteration = values[0];
                    prev_time = values[1];

                    let time = values[1] as f64 / 1_000_000.0;
                    if first_timestamp.is_none() {
                        first_timestamp = Some(time);
                    }
                    last_timestamp = Some(time);
                    for (col, &value) in column_struct.columns.iter().zip(values) {
                        let mut desc = col.desc.as_ref().borrow_mut();
                        super::BlackBox::insert_value_to_vec(&mut desc, time, value as f64, col.index, gyro_only);
                    }
                    if options.probe_only {
                        break;
                    }
                }
                BlackboxRecord::Event(fc_blackbox::frame::event::Frame::EndOfLog) => {
                    break;
                }
                _ => {}
            }
        }
        drop(column_struct.columns); // Release all weak pointers

        // Add filled vectors to the tag map
        for desc in column_struct.descriptions.drain(..) {
            let desc = Rc::try_unwrap(desc).unwrap().into_inner();
            util::insert_tag(&mut map, desc, &options);
        }

        let map = if prev_iteration == -1 {
            None // no usable data
        } else {
            Some(map)
        };

        samples.push(SampleInfo { sample_index: i as u64, timestamp_ms: first_timestamp.unwrap_or_default() * 1000.0, duration_ms: (last_timestamp.unwrap_or_default() - first_timestamp.unwrap_or_default()) * 1000.0, tag_map: map, ..Default::default() });

        if options.probe_only {
            break;
        }

        first_timestamp = None;
        last_timestamp = None;
    }

    Ok(samples)
}
