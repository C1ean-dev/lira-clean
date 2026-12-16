//! Núcleo compartilhado entre as interfaces do Lira Clean.

pub mod account;
pub mod call;
#[cfg(feature = "native-media")]
pub mod files;
pub mod internet;
pub mod lira_compat;
#[cfg(feature = "native-media")]
pub mod media;
pub mod room;
pub mod social;
pub mod updates;
pub mod web;
pub mod wire;
