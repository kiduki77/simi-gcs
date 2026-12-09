//! Units: the one a field's name carries and the one a reply writes after a number.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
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
const FIELD_SUFFIXES: &[(&str, Unit)] = &[
    ("_m_s", Unit::MetersPerSecond),
    ("_mps", Unit::MetersPerSecond),
    ("_kmh", Unit::KmPerHour),
    ("_mah", Unit::MilliampHours),
    ("_pct", Unit::Percent),
    ("_deg", Unit::Degrees),
    ("_min", Unit::Minutes),
    ("_km", Unit::Kilometers),
    ("_ms", Unit::Millis),
    ("_m", Unit::Meters),
    ("_s", Unit::Seconds),
    ("_h", Unit::Hours),
    ("_c", Unit::Celsius),
    ("_v", Unit::Volts),
    ("_a", Unit::Amps),
];

/// Unit words after a number, longest first so `km/h` wins over `km` and `m`.
const TEXT_UNITS: &[(&str, Unit)] = &[
    ("km/h", Unit::KmPerHour),
    ("m/s", Unit::MetersPerSecond),
    ("mAh", Unit::MilliampHours),
    ("킬로미터", Unit::Kilometers),
    ("퍼센트", Unit::Percent),
    ("미터", Unit::Meters),
    ("시간", Unit::Hours),
    ("프로", Unit::Percent),
    ("min", Unit::Minutes),
    ("km", Unit::Kilometers),
    ("ms", Unit::Millis),
    ("°C", Unit::Celsius),
    ("℃", Unit::Celsius),
    ("%", Unit::Percent),
    ("°", Unit::Degrees),
    ("초", Unit::Seconds),
    ("분", Unit::Minutes),
    ("도", Unit::Degrees),
    ("m", Unit::Meters),
    ("s", Unit::Seconds),
    ("h", Unit::Hours),
    ("V", Unit::Volts),
    ("A", Unit::Amps),
];

/// The unit a field's name carries, as in `alt_m` or `battery_pct`.
pub fn of_field(name: &str) -> Option<Unit> {
    let name = name.to_ascii_lowercase();
    FIELD_SUFFIXES
        .iter()
        .find(|(suffix, _)| name.ends_with(suffix))
        .map(|&(_, unit)| unit)
}

/// The unit written right after a number, if any. `rest` is the text after the number.
pub fn after_number(rest: &str) -> Option<Unit> {
    let rest = rest.trim_start_matches([' ', '\t']);
    TEXT_UNITS.iter().find_map(|&(word, unit)| {
        let after = rest.strip_prefix(word)?;
        let ends_word = !word.ends_with(|c: char| c.is_ascii_alphabetic())
            || !after.starts_with(|c: char| c.is_ascii_alphabetic());
        ends_word.then_some(unit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_are_read_from_field_names_and_from_text() {
        assert_eq!(of_field("alt_m"), Some(Unit::Meters));
        assert_eq!(of_field("speed_m_s"), Some(Unit::MetersPerSecond));
        assert_eq!(of_field("flight_time_s"), Some(Unit::Seconds));
        assert_eq!(of_field("battery"), None);
        assert_eq!(after_number(" m, 배터리"), Some(Unit::Meters));
        assert_eq!(after_number("km/h"), Some(Unit::KmPerHour));
        assert_eq!(after_number("분 비행"), Some(Unit::Minutes));
        assert_eq!(after_number(" sorties"), None);
        assert_eq!(after_number("대"), None);
    }
}
