//! Núcleo compartilhado entre as interfaces do Lira Clean.

pub mod call;
pub mod internet;
#[cfg(feature = "native-media")]
pub mod media;
pub mod room;
pub mod social;
pub mod updates;
pub mod web;
pub mod wire;
