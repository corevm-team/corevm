//! VM management — lifecycle, event handler, framebuffer encoding.

pub mod manager;
pub(crate) mod allocation;
pub mod event_handler;
pub mod framebuffer_encoder;
pub mod input_translator;

#[cfg(all(feature = "linux", target_os = "linux"))]
pub(crate) mod gpu_worker;
