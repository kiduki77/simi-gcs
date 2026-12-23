//! Reading a held sortie for the join: the shutter log of `events.jsonl`, the window of
//! `channels/index.json`, and the channel samples a photo's pose comes from. Malformed lines are
//! skipped, as the series reader skips them.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use serde_json::{Map, Value};

use super::{JoinError, POSE_MAX_GAP_NS};
use crate::index::IndexedSortie;
use crate::series::each_line;

const EVENTS: &str = "events.jsonl";
const CHANNEL_INDEX: &str = "channels/index.json";
const MAX_INDEX_BYTES: u64 = 4 * 1024 * 1024;
/// A sample whose GPS UTC stamp and FC boot time disagree with the window's boot epoch by more
/// than this belongs to another boot of the FC.
const SAME_BOOT_NS: u64 = 1_000_000_000;

fn unreadable(path: &str) -> impl FnOnce(std::io::Error) -> JoinError + '_ {
    move |error| JoinError::Unreadable {
        path: path.to_owned(),
        error,
    }
}

/// The clock a stamp counts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Domain {
    FcBoot,
    GpsUtc,
    CompanionRealtime,
    Other,
}

/// The `at` stamp of a `capture.recorded` event.
#[derive(Debug, Clone, Copy)]
pub(super) struct ShutterStamp {
    pub t_ns: i64,
    pub domain: Domain,
    pub sigma_ns: Option<u64>,
    /// The FC reported the shutter itself (CAMERA_FEEDBACK or CAMERA_TRIGGER).
    pub camera_feedback: bool,
}

impl ShutterStamp {
    fn parse(stamp: &Value) -> Option<ShutterStamp> {
        let domain = match stamp.get("domain")?.as_str()? {
            "fc_boot" => Domain::FcBoot,
            "gps_utc" => Domain::GpsUtc,
            "companion_realtime" => Domain::CompanionRealtime,
            _ => Domain::Other,
        };
        let method = stamp.get("method").and_then(Value::as_str);
        Some(ShutterStamp {
            t_ns: stamp.get("t_ns")?.as_i64()?,
            domain,
            sigma_ns: stamp.get("sigma_ns").and_then(Value::as_u64),
            camera_feedback: matches!(method, Some("ap_camera_feedback" | "px4_camera_trigger")),
        })
    }
}

/// A `capture.photo_adopted` event: the shutter it was linked to and the camera's own time.
#[derive(Debug, Clone, Copy)]
pub(super) struct Adopted {
    pub seq: Option<u32>,
    pub photo_time_utc_us: Option<i64>,
}

/// The shutter log and channel window of a sortie.
pub(super) struct SortieFiles {
    /// The first `capture.recorded` of each shutter number.
    pub shutters: BTreeMap<u32, ShutterStamp>,
    /// The first `capture.photo_adopted` of each photo path.
    pub photos: BTreeMap<String, Adopted>,
    /// UTC of FC boot 0, from the drone's first SYSTEM_TIME pair.
    pub epoch: Option<i64>,
    /// `start_fc_boot_ns..end_fc_boot_ns` of the channel window.
    pub window: Option<(u64, u64)>,
}

impl SortieFiles {
    pub fn read(dir: &Path, sortie: &IndexedSortie) -> Result<SortieFiles, JoinError> {
        let mut shutters = BTreeMap::new();
        let mut photos = BTreeMap::new();
        let events = File::open(dir.join(EVENTS)).map_err(unreadable(EVENTS))?;
        each_line(BufReader::new(events), |line| {
            let detail = line.get("detail");
            let seq = detail
                .and_then(|detail| detail.get("seq"))
                .and_then(Value::as_u64)
                .and_then(|seq| u32::try_from(seq).ok());
            match line.get("name").and_then(Value::as_str) {
                Some("capture.recorded") => {
                    if let (Some(seq), Some(stamp)) =
                        (seq, line.get("at").and_then(ShutterStamp::parse))
                    {
                        shutters.entry(seq).or_insert(stamp);
                    }
                }
                Some("capture.photo_adopted") => {
                    let file = detail
                        .and_then(|detail| detail.get("file"))
                        .and_then(Value::as_str);
                    if let Some(file) = file {
                        let photo_time_utc_us = detail
                            .and_then(|detail| detail.get("photo_time_utc_us"))
                            .and_then(Value::as_i64)
                            .filter(|us| *us > 0);
                        photos.entry(file.to_owned()).or_insert(Adopted {
                            seq,
                            photo_time_utc_us,
                        });
                    }
                }
                _ => {}
            }
        })
        .map_err(unreadable(EVENTS))?;

        let (epoch, window) = if sortie.files.iter().any(|file| file.path == CHANNEL_INDEX) {
            let mut text = Vec::new();
            File::open(dir.join(CHANNEL_INDEX))
                .and_then(|file| file.take(MAX_INDEX_BYTES).read_to_end(&mut text))
                .map_err(unreadable(CHANNEL_INDEX))?;
            let index: Value = serde_json::from_slice(&text).unwrap_or(Value::Null);
            let window = index.get("window");
            let field = |name: &str| window.and_then(|window| window.get(name));
            let start = field("start_fc_boot_ns").and_then(Value::as_u64);
            let end = field("end_fc_boot_ns").and_then(Value::as_u64);
            (
                field("fc_boot_epoch_ns").and_then(Value::as_i64),
                start.zip(end).filter(|(start, end)| start <= end),
            )
        } else {
            (None, None)
        };
        Ok(SortieFiles {
            shutters,
            photos,
            epoch,
            window,
        })
    }
}

/// Where a shutter sits: on the FC boot clock, or in UTC when its stamp has no boot time.
#[derive(Debug, Clone, Copy)]
pub(super) enum Clock {
    Fc(u64),
    Utc(i64),
}

#[derive(Debug, Clone)]
struct Sample {
    fc: Option<u64>,
    utc: Option<i64>,
    values: Map<String, Value>,
}

/// The samples of one channel, in time order.
#[derive(Debug, Default)]
pub(super) struct Channel {
    samples: Vec<Sample>,
}

/// Sample values with their key on one clock, in key order.
type Keyed<'a> = Vec<(i128, &'a Map<String, Value>)>;

/// The two samples around a shutter, and how far between them it lies.
pub(super) enum Bracket<'a> {
    At(&'a Map<String, Value>, &'a Map<String, Value>, f64),
    /// The samples around it are too far apart, or none lies on one side.
    Gap,
    /// The channel has no sample on the shutter's clock.
    None,
}

impl Channel {
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// `(key, values)` on the shutter's clock, in key order.
    fn keyed(&self, at: Clock) -> (i128, Keyed<'_>) {
        let (at, key): (i128, fn(&Sample) -> Option<i128>) = match at {
            Clock::Fc(fc) => (i128::from(fc), |sample| sample.fc.map(i128::from)),
            Clock::Utc(utc) => (i128::from(utc), |sample| sample.utc.map(i128::from)),
        };
        let mut keyed: Keyed<'_> = self
            .samples
            .iter()
            .filter_map(|sample| Some((key(sample)?, &sample.values)))
            .collect();
        keyed.sort_by_key(|(key, _)| *key);
        (at, keyed)
    }

    pub fn bracket(&self, at: Clock) -> Bracket<'_> {
        let (at, keyed) = self.keyed(at);
        if keyed.is_empty() {
            return Bracket::None;
        }
        let after = keyed.partition_point(|(key, _)| *key < at);
        if let Some((key, values)) = keyed.get(after)
            && *key == at
        {
            return Bracket::At(values, values, 0.0);
        }
        let (Some(before), Some(next)) = (
            after.checked_sub(1).and_then(|at| keyed.get(at)),
            keyed.get(after),
        ) else {
            return Bracket::Gap;
        };
        let span = next.0 - before.0;
        if span > i128::from(POSE_MAX_GAP_NS) {
            return Bracket::Gap;
        }
        Bracket::At(before.1, next.1, (at - before.0) as f64 / span as f64)
    }

    /// The newest sample at or before the shutter, no older than `max_age_ns`.
    pub fn latest(&self, at: Clock, max_age_ns: u64) -> Option<&Map<String, Value>> {
        let (at, keyed) = self.keyed(at);
        let upto = keyed.partition_point(|(key, _)| *key <= at);
        let (key, values) = keyed.get(upto.checked_sub(1)?)?;
        (at - key <= i128::from(max_age_ns)).then_some(*values)
    }
}

fn finite(values: &Map<String, Value>, key: &str) -> Option<f64> {
    values
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn quaternion(values: &Map<String, Value>, key: &str) -> Option<[f64; 4]> {
    let parts = values.get(key)?.as_array()?;
    let q: Vec<f64> = parts
        .iter()
        .map(|part| part.as_f64().filter(|value| value.is_finite()))
        .collect::<Option<_>>()?;
    let q: [f64; 4] = q.try_into().ok()?;
    let norm = q.iter().map(|part| part * part).sum::<f64>().sqrt();
    (norm > 1e-9).then(|| q.map(|part| part / norm))
}

impl Bracket<'_> {
    /// Each named value, linear between the two samples. `None` when either lacks one.
    pub fn lerp(&self, keys: &[&str]) -> Option<Vec<f64>> {
        let Bracket::At(before, after, f) = self else {
            return None;
        };
        keys.iter()
            .map(|key| {
                let (a, b) = (finite(before, key)?, finite(after, key)?);
                Some(a + (b - a) * f)
            })
            .collect()
    }

    /// The quaternion at `key`, spherically between the two samples.
    pub fn slerp(&self, key: &str) -> Option<[f64; 4]> {
        let Bracket::At(before, after, f) = self else {
            return None;
        };
        let (a, mut b) = (quaternion(before, key)?, quaternion(after, key)?);
        let mut dot: f64 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        if dot < 0.0 {
            b = b.map(|part| -part);
            dot = -dot;
        }
        let mixed = if dot > 0.9995 {
            std::array::from_fn(|i| a[i] + (b[i] - a[i]) * f)
        } else {
            let theta = dot.clamp(-1.0, 1.0).acos();
            let (wa, wb) = (
                ((1.0 - f) * theta).sin() / theta.sin(),
                (f * theta).sin() / theta.sin(),
            );
            std::array::from_fn(|i| a[i] * wa + b[i] * wb)
        };
        let norm = mixed.iter().map(|part| part * part).sum::<f64>().sqrt();
        Some(mixed.map(|part| part / norm))
    }

    /// A text value both samples agree on.
    pub fn text(&self, key: &str) -> Option<&str> {
        let Bracket::At(before, after, _) = self else {
            return None;
        };
        let text = before.get(key)?.as_str()?;
        (after.get(key)?.as_str()? == text).then_some(text)
    }
}

/// The channels a pose reads. `gnss` and `gimbal` are the lowest instance with samples.
#[derive(Debug, Default)]
pub(super) struct Samples {
    pub position: Channel,
    pub attitude: Channel,
    pub velocity: Channel,
    pub gnss: Channel,
    pub gimbal: Channel,
    pub mission: Channel,
}

impl Samples {
    pub fn read(
        dir: &Path,
        sortie: &IndexedSortie,
        epoch: Option<i64>,
    ) -> Result<Samples, JoinError> {
        let held = |path: &str| sortie.files.iter().any(|file| file.path == path);
        let read = |path: &str| -> Result<Channel, JoinError> {
            if !held(path) {
                return Ok(Channel::default());
            }
            read_channel(dir, path, epoch)
        };
        let lowest = |kind: &str| -> Result<Channel, JoinError> {
            let mut instances: Vec<(u32, &str)> = sortie
                .files
                .iter()
                .filter_map(|file| {
                    let instance = file
                        .path
                        .strip_prefix(&format!("channels/{kind}."))?
                        .split_once('.')?;
                    let suffix = match kind {
                        "gnss" => "quality.jsonl",
                        _ => "attitude.jsonl",
                    };
                    (instance.1 == suffix)
                        .then(|| instance.0.parse::<u32>().ok())
                        .flatten()
                        .map(|n| (n, file.path.as_str()))
                })
                .collect();
            instances.sort_unstable();
            for (_, path) in instances {
                let channel = read_channel(dir, path, epoch)?;
                if !channel.samples.is_empty() {
                    return Ok(channel);
                }
            }
            Ok(Channel::default())
        };
        Ok(Samples {
            position: read("channels/vehicle.position.jsonl")?,
            attitude: read("channels/vehicle.attitude.jsonl")?,
            velocity: read("channels/vehicle.velocity.jsonl")?,
            gnss: lowest("gnss")?,
            gimbal: lowest("gimbal")?,
            mission: read("channels/mission.current.jsonl")?,
        })
    }
}

fn read_channel(dir: &Path, path: &str, epoch: Option<i64>) -> Result<Channel, JoinError> {
    let file = File::open(dir.join(path)).map_err(unreadable(path))?;
    let mut samples = Vec::new();
    each_line(BufReader::new(file), |line| {
        let Some(Value::Object(values)) = line.get("v") else {
            return;
        };
        let fc = line.get("fc_boot_ns").and_then(Value::as_u64);
        let stamp = line.get("t");
        let gps_utc = stamp
            .filter(|stamp| stamp.get("domain").and_then(Value::as_str) == Some("gps_utc"))
            .and_then(|stamp| stamp.get("t_ns"))
            .and_then(Value::as_i64);
        if let (Some(epoch), Some(fc), Some(utc)) = (epoch, fc, gps_utc) {
            let implied = i128::from(utc) - i128::from(fc) - i128::from(epoch);
            if implied.unsigned_abs() > u128::from(SAME_BOOT_NS) {
                return;
            }
        }
        let utc = gps_utc.or_else(|| {
            let fc = i64::try_from(fc?).ok()?;
            epoch?.checked_add(fc)
        });
        samples.push(Sample {
            fc,
            utc,
            values: values.clone(),
        });
    })
    .map_err(unreadable(path))?;
    Ok(Channel { samples })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn channel(points: &[(u64, f64)]) -> Channel {
        Channel {
            samples: points
                .iter()
                .map(|(fc, x)| Sample {
                    fc: Some(*fc),
                    utc: None,
                    values: json!({"x": x}).as_object().unwrap().clone(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_sample_on_the_shutter_is_taken_as_is() {
        let channel = channel(&[(100, 1.0), (200, 2.0)]);
        assert_eq!(
            channel.bracket(Clock::Fc(200)).lerp(&["x"]),
            Some(vec![2.0])
        );
    }

    #[test]
    fn samples_exactly_half_a_second_apart_still_bracket() {
        let channel = channel(&[(0, 0.0), (POSE_MAX_GAP_NS, 10.0)]);
        let half = channel.bracket(Clock::Fc(POSE_MAX_GAP_NS / 2)).lerp(&["x"]);
        assert_eq!(half, Some(vec![5.0]));
        let wider = super::tests::channel(&[(0, 0.0), (POSE_MAX_GAP_NS + 1, 10.0)]);
        assert!(matches!(wider.bracket(Clock::Fc(1)), Bracket::Gap));
    }

    #[test]
    fn a_utc_shutter_finds_nothing_on_samples_without_utc() {
        let channel = channel(&[(0, 0.0), (10, 1.0)]);
        assert!(matches!(channel.bracket(Clock::Utc(5)), Bracket::None));
    }

    #[test]
    fn latest_honours_its_age_bound() {
        let channel = channel(&[(0, 0.0), (10, 1.0)]);
        assert!(channel.latest(Clock::Fc(15), 5).is_some());
        assert!(channel.latest(Clock::Fc(16), 5).is_none());
        assert!(channel.latest(Clock::Fc(5), u64::MAX).is_some());
    }
}
