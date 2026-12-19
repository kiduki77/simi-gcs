//! The one rule for naming a sortie, `device_id/sortie_id`. The archive keeps each sortie in a
//! directory of that name, and lineage keys spell it the same way, so every producer and reader
//! folds a device id here.

/// The longest device or sortie id. Real ones are 19 (`dx-` and 16 digits) and 36 (a UUID).
const MAX_ID_BYTES: usize = 64;
const WINDOWS_DEVICE_NAMES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// One archive directory name: ASCII letters, digits, `-` and `_`, at most 64 bytes, and not a
/// Windows device name.
fn is_directory_name(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !WINDOWS_DEVICE_NAMES.contains(&id.to_ascii_lowercase().as_str())
}

/// The companion device id in its one spelling, the registry's and the drone's: lowercase through
/// the first `-`, uppercase after it, as in `dx-0123456789ABCDEF`. Windows folds case in paths,
/// so two spellings would share a directory. `None` when it names no archive directory.
pub fn canonical_device_id(id: &str) -> Option<String> {
    if !is_directory_name(id) {
        return None;
    }
    let split = id.find('-').map_or(0, |dash| dash + 1);
    let (prefix, digits) = id.split_at(split);
    Some(prefix.to_ascii_lowercase() + &digits.to_ascii_uppercase())
}

/// Whether a sortie id as the vehicle gave it names one archive directory. The wire contract
/// checks its exact form.
pub fn is_sortie_id(id: &str) -> bool {
    is_directory_name(id)
}
