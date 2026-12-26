//! NVIDIA's encoder interface (part of the video driver), generated from its public header by the
//! nvidia-video-codec-sdk crate, © 2023 Viliam Vadocz, MIT (see LICENSE here). Nothing is linked: the driver's DLL is opened at run time.
#![allow(warnings, clippy::all)]
pub mod api;
mod guid;
mod version;
