//! TVLinkIn 共享核心（規格書 2、3、4.1 節）。
pub mod bitrate;
pub mod casting;
pub mod control;
pub mod discovery;
pub mod media;
pub mod media_server;
pub mod mirror;
pub mod net;

pub use cast_protocol as protocol;
