// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2026 Adrian <adrian.eddy at gmail>

//! Small files for the tests, with the parts of a camera's file the code under test reads

use std::io::*;

pub(crate) fn boxed(name: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    [&(body.len() as u32 + 8).to_be_bytes()[..], name, &body].concat()
}

fn be(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|x| x.to_be_bytes()).collect()
}

/// A track of an MP4, whose samples are 1 s long
pub(crate) struct Track {
    /// Its handler type (`hdlr`)
    pub typ: &'static [u8; 4],
    /// Its handler name
    pub handler: &'static str,
    /// Its samples' format (`stsd`)
    pub entry: &'static [u8; 4],
    pub samples: Vec<Vec<u8>>,
}

impl Track {
    pub fn metadata(handler: &'static str, entry: &'static [u8; 4], samples: Vec<Vec<u8>>) -> Self {
        Self { typ: b"meta", handler, entry, samples }
    }

    /// The track's box, its first sample at `at` in the file
    fn trak(&self, id: u32, mut at: u32) -> Vec<u8> {
        let count = self.samples.len() as u32;
        let sizes: Vec<u32> = self.samples.iter().map(|s| s.len() as u32).collect();
        let offsets: Vec<u32> = sizes.iter().map(|size| { at += size; at - size }).collect();
        // A video's sample entry has the picture's fields after the common ones (ISO/IEC 14496-12 §12.1.3)
        let fields: &[u8] = if self.typ == b"vide" { &[0; 70] } else { &[] };
        let stbl = boxed(b"stbl", &[
            &boxed(b"stsd", &[&be(&[0, 1]), &boxed(self.entry, &[&be(&[0, 1]), fields])]),
            &boxed(b"stts", &[&be(&[0, 1, count, 1000])]),
            &boxed(b"stsc", &[&be(&[0, 1, 1, 1, 1])]),
            &boxed(b"stsz", &[&be(&[0, 0, count]), &be(&sizes)]),
            &boxed(b"stco", &[&be(&[0, count]), &be(&offsets)]),
        ]);
        let mdia = boxed(b"mdia", &[
            &boxed(b"mdhd", &[&be(&[0, 0, 0, 1000, 1000 * count, 0])]),
            &boxed(b"hdlr", &[&be(&[0, 0]), self.typ, &[0; 12], self.handler.as_bytes(), &[0]]),
            &boxed(b"minf", &[&stbl]),
        ]);
        boxed(b"trak", &[&boxed(b"tkhd", &[&be(&[7, 0, 0, id, 0, 1000 * count]), &[0; 60]]), &mdia])
    }
}

/// The parts of an MP4 a test chooses
#[derive(Default)]
pub(crate) struct Mp4 {
    pub tracks: Vec<Track>,
    /// What the media data has before the samples
    pub media: Vec<u8>,
    /// The boxes in `moov/udta`
    pub udta: Vec<u8>,
    /// What the file has after its index
    pub tail: Vec<u8>,
}

impl Mp4 {
    /// A file of one metadata track
    pub fn of(handler: &'static str, entry: &'static [u8; 4], samples: Vec<Vec<u8>>) -> Self {
        Self { tracks: vec![Track::metadata(handler, entry, samples)], ..Default::default() }
    }

    pub fn bytes(&self) -> Vec<u8> {
        let ftyp = boxed(b"ftyp", &[b"isom", &[0; 4], b"isom"]);
        let mut mdat = self.media.clone();
        let mut moov = boxed(b"mvhd", &[&be(&[0, 0, 0, 1000, 0]), &[0; 80]]);
        for (i, track) in self.tracks.iter().enumerate() {
            moov.extend(track.trak(i as u32 + 1, (ftyp.len() + 8 + mdat.len()) as u32));
            mdat.extend(track.samples.concat());
        }
        if !self.udta.is_empty() { moov.extend(boxed(b"udta", &[&self.udta])); }
        [ftyp, boxed(b"mdat", &[&mdat]), boxed(b"moov", &[&moov]), self.tail.clone()].concat()
    }
}

/// A packet of a GoPro's `gpmd` track: a device of no streams
pub(crate) fn gpmf_packet() -> Vec<u8> {
    let name = [b"DVNM", &b"c\x01\x00\x08"[..], b"Hero Cam"].concat();
    [b"DEVC", &[0, 1][..], &(name.len() as u16).to_be_bytes(), &name].concat()
}

/// A GoPro's file of `count` packets
pub(crate) fn gopro(count: usize) -> Vec<u8> {
    Mp4::of("GoPro MET", b"gpmd", vec![gpmf_packet(); count]).bytes()
}

/// A stream that says where it was read
pub(crate) struct Watched<R> {
    pub inner: R,
    pub reads: Vec<std::ops::Range<u64>>,
}

impl<R> Watched<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, reads: Vec::new() }
    }
    pub fn bytes_read(&self) -> u64 {
        self.reads.iter().map(|r| r.end - r.start).sum()
    }
}
impl<R: Read + Seek> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let at = self.inner.stream_position()?;
        let n = self.inner.read(buf)?;
        self.reads.push(at..at + n as u64);
        Ok(n)
    }
}
impl<R: Seek> Seek for Watched<R> {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> { self.inner.seek(pos) }
}
