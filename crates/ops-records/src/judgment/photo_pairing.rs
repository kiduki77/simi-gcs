//! Which shutter took each photo file: by the link the vehicle recorded, then by time, then by
//! order when the counts match and nothing else ties them. Photos left over and shutters without
//! a photo are counted as they are, never pushed into place. The files are not opened.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::material::{PairingBasis, PhotoPairing};

/// A photo and a shutter this close in time are the same exposure.
pub const TIME_PAIR_WINDOW_S: f64 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutterRef {
    pub number: u32,
    pub at_us: Option<i64>,
    pub seq: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoRef {
    pub path: String,
    pub taken_at_us: Option<i64>,
    /// The flight controller shutter number the vehicle wrote into the file.
    pub linked_seq: Option<i64>,
}

pub fn pair_photos(shutters: &[ShutterRef], photos: &[PhotoRef]) -> PhotoPairing {
    let mut paired: BTreeMap<u32, String> = BTreeMap::new();
    let by_seq: HashMap<i64, &ShutterRef> = shutters
        .iter()
        .filter_map(|s| s.seq.map(|seq| (seq, s)))
        .collect();
    let mut leftover: Vec<&PhotoRef> = Vec::new();
    for photo in photos {
        let shutter = photo.linked_seq.and_then(|seq| by_seq.get(&seq));
        match shutter {
            Some(s) if !paired.contains_key(&s.number) => {
                paired.insert(s.number, photo.path.clone());
            }
            _ => leftover.push(photo),
        }
    }
    let linked = paired.len();

    let mut candidates: Vec<(f64, &str, u32)> = Vec::new();
    for photo in &leftover {
        let Some(taken) = photo.taken_at_us else {
            continue;
        };
        for shutter in shutters.iter().filter(|s| !paired.contains_key(&s.number)) {
            let Some(at) = shutter.at_us else {
                continue;
            };
            let gap = (taken - at).abs() as f64 / 1e6;
            if gap <= TIME_PAIR_WINDOW_S {
                candidates.push((gap, &photo.path, shutter.number));
            }
        }
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)).then(a.2.cmp(&b.2)));
    let mut used: HashSet<&str> = HashSet::new();
    for (_, path, number) in candidates {
        if !used.contains(path) && !paired.contains_key(&number) {
            paired.insert(number, path.to_owned());
            used.insert(path);
        }
    }
    let timed = paired.len() - linked;
    let mut leftover: Vec<&PhotoRef> = leftover
        .into_iter()
        .filter(|p| !used.contains(p.path.as_str()))
        .collect();

    let mut basis = if linked > 0 {
        PairingBasis::OnboardLink
    } else if timed > 0 {
        PairingBasis::Time
    } else {
        PairingBasis::None
    };
    if paired.is_empty() && !shutters.is_empty() && shutters.len() == photos.len() {
        let mut by_path: Vec<&PhotoRef> = photos.iter().collect();
        by_path.sort_by(|a, b| a.path.cmp(&b.path));
        for (shutter, photo) in shutters.iter().zip(by_path) {
            paired.insert(shutter.number, photo.path.clone());
        }
        leftover.clear();
        basis = PairingBasis::Order;
    }
    PhotoPairing {
        shutters_without_photo: shutters
            .iter()
            .map(|s| s.number)
            .filter(|n| !paired.contains_key(n))
            .collect(),
        paired: paired.into_iter().collect(),
        unpaired_photos: leftover.into_iter().map(|p| p.path.clone()).collect(),
        basis,
    }
}
