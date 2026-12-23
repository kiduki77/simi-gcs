//! The capture judgment of a sortie or a sortie group (spec REC-13, REC-14).

pub(crate) mod adapter;
pub mod answer;
pub mod assembly;
pub mod capabilities;
pub mod capture_geometry;
pub mod capture_overlap;
pub mod cell_layers;
pub mod exposure;
pub mod findings;
pub mod geometry;
pub mod gimbal_yaw;
pub mod ground_photos;
pub mod ground_surface;
pub(crate) mod http;
pub mod inputs;
pub mod ledger;
pub mod material;
pub mod photo_pairing;
pub mod photo_usability;
mod py;
pub mod reinspection;
pub mod service;
pub mod sun;
pub mod thresholds;
pub mod vocabulary;
