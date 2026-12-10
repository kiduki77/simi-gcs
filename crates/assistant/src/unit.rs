//! The unit a field's name carries.

use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FactUnit {
    Meters,
    Kilometers,
    Millis,
    Seconds,
    Minutes,
    Hours,
    Percent,
    MetersPerSecond,
    KmPerHour,
    Degrees,
    Celsius,
    Volts,
    Amps,
    MilliampHours,
}

/// Field name suffixes, longest first so `_m_s` wins over `_s`.
const FIELD_SUFFIXES: &[(&str, FactUnit)] = &[
    ("_m_s", FactUnit::MetersPerSecond),
    ("_mps", FactUnit::MetersPerSecond),
    ("_kmh", FactUnit::KmPerHour),
    ("_mah", FactUnit::MilliampHours),
    ("_pct", FactUnit::Percent),
    ("_deg", FactUnit::Degrees),
    ("_min", FactUnit::Minutes),
    ("_km", FactUnit::Kilometers),
    ("_ms", FactUnit::Millis),
    ("_m", FactUnit::Meters),
    ("_s", FactUnit::Seconds),
    ("_h", FactUnit::Hours),
    ("_c", FactUnit::Celsius),
    ("_v", FactUnit::Volts),
    ("_a", FactUnit::Amps),
];

/// The unit a field's name carries, as in `alt_m` or `battery_pct`. A whole key is a unit only
/// when it is a suffix word of two or more letters, as `deg` in `heading.value.deg`: `v` or `a`
/// alone says nothing, and neither does `min`, which is a parameter's minimum as often as
/// minutes.
pub fn of_field(name: &str) -> Option<FactUnit> {
    let name = name.to_ascii_lowercase();
    FIELD_SUFFIXES
        .iter()
        .find(|(suffix, _)| {
            let word = &suffix[1..];
            name.ends_with(suffix)
                || name == word
                    && word != "min"
                    && word.len() >= 2
                    && word.bytes().all(|b| b.is_ascii_alphabetic())
        })
        .map(|&(_, unit)| unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_are_read_from_field_names() {
        assert_eq!(of_field("alt_m"), Some(FactUnit::Meters));
        assert_eq!(of_field("speed_m_s"), Some(FactUnit::MetersPerSecond));
        assert_eq!(of_field("flight_time_s"), Some(FactUnit::Seconds));
        assert_eq!(of_field("remaining_pct"), Some(FactUnit::Percent));
        assert_eq!(of_field("battery"), None);
        assert_eq!(
            of_field("deg"),
            Some(FactUnit::Degrees),
            "a whole key that is a multi-letter suffix word is that unit: heading.value.deg"
        );
        assert_eq!(of_field("pct"), Some(FactUnit::Percent));
        assert_eq!(of_field("mps"), Some(FactUnit::MetersPerSecond));
        assert_eq!(of_field("kmh"), Some(FactUnit::KmPerHour));
        assert_eq!(of_field("mah"), Some(FactUnit::MilliampHours));
        assert_eq!(
            of_field("min"),
            None,
            "a bare min is a parameter's minimum as often as minutes"
        );
        assert_eq!(of_field("hold_min"), Some(FactUnit::Minutes));
        assert_eq!(of_field("km"), Some(FactUnit::Kilometers));
        for one_letter in ["v", "a", "h", "s", "m", "c"] {
            assert_eq!(
                of_field(one_letter),
                None,
                "a one-letter key is not a unit: {one_letter}"
            );
        }
        assert_eq!(
            serde_json::to_value(FactUnit::MetersPerSecond).unwrap(),
            "meters_per_second"
        );
        assert_eq!(serde_json::to_value(FactUnit::Percent).unwrap(), "percent");
        assert_eq!(serde_json::to_value(FactUnit::Degrees).unwrap(), "degrees");
    }
}
