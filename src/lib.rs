#![forbid(unsafe_code)]

pub mod config;
pub mod cti;
#[cfg(feature = "headset")]
pub mod headset;
pub mod media;
pub mod sip;
