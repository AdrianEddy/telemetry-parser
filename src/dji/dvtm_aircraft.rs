// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2027 Adrian <adrian.eddy at gmail>

//! The messages of `dvtm_aircraft.proto`, with those that other schemas have taken from there

pub use super::dvtm_eagle4_wa530::{EulerAngle, GpsBasic, MetaHeaderOfDevice, Quaternion, RelativeAltitude, Velocity};
pub use super::dvtm_wm169::{ClipMeta, FrameMetaHeader, StreamMeta};

#[derive(::serde::Serialize, Clone, PartialEq, ::prost::Message)]
pub struct ProductMeta {
    #[prost(message, optional, tag = "1")]
    pub clip_meta: Option<ClipMeta>,
    #[prost(message, optional, tag = "2")]
    pub stream_meta: Option<StreamMeta>,
    #[prost(message, optional, tag = "3")]
    pub frame_meta: Option<FrameMeta>,
}

#[derive(::serde::Serialize, Clone, PartialEq, ::prost::Message)]
pub struct FrameMeta {
    #[prost(message, optional, tag = "1")]
    pub frame_meta_header: Option<FrameMetaHeader>,
    #[prost(message, optional, tag = "3")]
    pub drone_frame_meta: Option<FrameMetaOfDrone>,
    #[prost(message, optional, tag = "4")]
    pub gimbal_frame_meta: Option<FrameMetaOfGimbal>,
}

#[derive(::serde::Serialize, Clone, PartialEq, ::prost::Message)]
pub struct FrameMetaOfDrone {
    #[prost(message, optional, tag = "1")]
    pub drone_dev_header: Option<MetaHeaderOfDevice>,
    #[prost(message, optional, tag = "2")]
    pub velocity: Option<Velocity>,
    #[prost(message, optional, tag = "3")]
    pub attitude: Option<EulerAngle>,
    #[prost(message, optional, tag = "4")]
    pub gps: Option<GpsBasic>,
    #[prost(message, optional, tag = "5")]
    pub relative_altitude: Option<RelativeAltitude>,
}

#[derive(::serde::Serialize, Clone, PartialEq, ::prost::Message)]
pub struct FrameMetaOfGimbal {
    #[prost(message, optional, tag = "1")]
    pub gimbal_dev_header: Option<MetaHeaderOfDevice>,
    #[prost(message, optional, tag = "3")]
    pub attitude: Option<EulerAngle>,
    #[prost(message, optional, tag = "4")]
    pub quaternion: Option<Quaternion>,
}
