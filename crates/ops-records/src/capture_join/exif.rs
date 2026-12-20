//! What a photo's EXIF gives a capture record: exposure, focus distance and the camera clock.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use exif::{DateTime, Field, In, Reader, Tag, Value};

/// The EXIF fields a record reads. Every field is absent when the photo has no EXIF.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct PhotoExif {
    pub shutter_s: Option<f64>,
    pub aperture: Option<f64>,
    pub iso: Option<u32>,
    pub focus_m: Option<f64>,
    /// `DateTimeOriginal` minus `OffsetTimeOriginal`, in UTC nanoseconds. A time without its
    /// offset is a camera's local guess and gives none.
    pub taken_utc_ns: Option<i64>,
}

/// Why a photo's EXIF gave nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unreadable;

/// The photo's EXIF. A photo without EXIF reads as all absent; one that cannot be opened or
/// parsed (truncated, an unsupported container) is [`Unreadable`].
pub(crate) fn read(path: &Path) -> Result<PhotoExif, Unreadable> {
    let file = File::open(path).map_err(|_| Unreadable)?;
    match Reader::new().read_from_container(&mut BufReader::new(file)) {
        Ok(exif) => {
            let field = |tag| exif.get_field(tag, In::PRIMARY);
            Ok(PhotoExif {
                shutter_s: field(Tag::ExposureTime).and_then(positive),
                aperture: field(Tag::FNumber).and_then(positive),
                iso: field(Tag::PhotographicSensitivity).and_then(whole),
                focus_m: field(Tag::SubjectDistance).and_then(positive),
                taken_utc_ns: taken_utc_ns(
                    field(Tag::DateTimeOriginal),
                    field(Tag::OffsetTimeOriginal),
                ),
            })
        }
        Err(exif::Error::NotFound(_)) => Ok(PhotoExif::default()),
        Err(_) => Err(Unreadable),
    }
}

fn positive(field: &Field) -> Option<f64> {
    let value = match &field.value {
        Value::Rational(values) => values.first().map(exif::Rational::to_f64),
        Value::SRational(values) => values.first().map(exif::SRational::to_f64),
        Value::Float(values) => values.first().map(|value| f64::from(*value)),
        Value::Double(values) => values.first().copied(),
        _ => None,
    }?;
    (value.is_finite() && value > 0.0).then_some(value)
}

fn whole(field: &Field) -> Option<u32> {
    match &field.value {
        Value::Short(values) => values.first().map(|value| u32::from(*value)),
        Value::Long(values) => values.first().copied(),
        _ => None,
    }
    .filter(|value| *value > 0)
}

fn ascii(field: Option<&Field>) -> Option<&[u8]> {
    match &field?.value {
        Value::Ascii(values) => values.first().map(Vec::as_slice),
        _ => None,
    }
}

fn taken_utc_ns(taken: Option<&Field>, offset: Option<&Field>) -> Option<i64> {
    let mut time = DateTime::from_ascii(ascii(taken)?).ok()?;
    time.parse_offset(ascii(offset)?).ok()?;
    let offset_s = i64::from(time.offset?) * 60;
    let days = days_from_civil(
        i64::from(time.year),
        i64::from(time.month),
        i64::from(time.day),
    )?;
    let local_s = days * 86_400
        + i64::from(time.hour) * 3_600
        + i64::from(time.minute) * 60
        + i64::from(time.second);
    (local_s - offset_s).checked_mul(1_000_000_000)
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_days_match_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert_eq!(days_from_civil(2000, 3, 1), Some(11_017));
        assert_eq!(days_from_civil(2026, 12, 8), Some(20_795));
        assert_eq!(days_from_civil(2026, 13, 8), None);
    }

    #[test]
    fn a_missing_file_is_unreadable() {
        let dir = std::env::temp_dir().join("g6-18-no-such-photo.jpg");
        assert_eq!(read(&dir), Err(Unreadable));
    }
}
