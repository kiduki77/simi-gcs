//! The confidence table (`data/capture_confidence@1.json`): score ladders, caps and the sigmas that
//! stand in for unknown ones. Changing a value means a new file and a new `table` version.

use std::sync::OnceLock;

use record_api::capture::{PositionFix, TimeSource};
use serde::Deserialize;

const TABLE_JSON: &str = include_str!("../../data/capture_confidence@1.json");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Table {
    pub table: u32,
    pub pose: PoseTable,
    pub time: TimeTable,
    pub image: ImageTable,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PoseTable {
    pub fix_cap: ByFix,
    pub sigma_h_m: Ladder,
    pub table_sigma_h_m: ByFix,
    pub table_sigma_v_m: ByFix,
    pub geoid_sigma_v_m: f64,
    pub attitude_sigma_deg: f64,
    pub attitude_missing_cap: f64,
    pub gimbal_missing_cap: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimeTable {
    pub source_cap: BySource,
    pub error_m: Ladder,
    pub unknown_speed_mps: f64,
    pub unknown_stamp_sigma_ms: f64,
    pub epoch_sigma_ms: f64,
    pub drift_ppm: f64,
    pub exif_sigma_ms: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageTable {
    pub blur_px: Ladder,
    pub blur_high_px: f64,
    pub blur_unknown_cap: f64,
    pub high_iso: u32,
    pub high_iso_cap: f64,
    pub exif_unreadable_cap: f64,
    pub pitch_floor_deg: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ByFix {
    rtk_fixed: f64,
    rtk_float: f64,
    dgps: f64,
    gnss3d: f64,
    degraded: f64,
    unknown: f64,
}

impl ByFix {
    pub fn get(&self, fix: PositionFix) -> f64 {
        match fix {
            PositionFix::RtkFixed => self.rtk_fixed,
            PositionFix::RtkFloat => self.rtk_float,
            PositionFix::Dgps => self.dgps,
            PositionFix::Gnss3d => self.gnss3d,
            PositionFix::Degraded => self.degraded,
            PositionFix::Unknown => self.unknown,
        }
    }

    fn values(&self) -> [f64; 6] {
        [
            self.rtk_fixed,
            self.rtk_float,
            self.dgps,
            self.gnss3d,
            self.degraded,
            self.unknown,
        ]
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BySource {
    gnss_pps: f64,
    companion_ntp: f64,
    system_time_anchor: f64,
    exif_clock: f64,
}

impl BySource {
    pub fn get(&self, source: TimeSource) -> f64 {
        match source {
            TimeSource::GnssPps => self.gnss_pps,
            TimeSource::CompanionNtp => self.companion_ntp,
            TimeSource::SystemTimeAnchor => self.system_time_anchor,
            TimeSource::ExifClock => self.exif_clock,
        }
    }

    fn values(&self) -> [f64; 4] {
        [
            self.gnss_pps,
            self.companion_ntp,
            self.system_time_anchor,
            self.exif_clock,
        ]
    }
}

/// Scores by an error that only gets worse: the score of the first step whose bound the value
/// does not pass, else `beyond`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ladder {
    steps: Vec<(f64, f64)>,
    beyond: f64,
}

impl Ladder {
    pub fn score(&self, value: f64) -> f64 {
        self.steps
            .iter()
            .find(|(bound, _)| value <= *bound)
            .map_or(self.beyond, |(_, score)| *score)
    }

    /// Bounds strictly rising, scores never rising, every score in 0..=1.
    fn check(&self) -> Result<(), String> {
        let bounds_rise = self.steps.windows(2).all(|pair| pair[0].0 < pair[1].0);
        let mut scores: Vec<f64> = self.steps.iter().map(|(_, score)| *score).collect();
        scores.push(self.beyond);
        let scores_fall = scores.windows(2).all(|pair| pair[0] >= pair[1]);
        let bounds_finite = self
            .steps
            .iter()
            .all(|(bound, _)| bound.is_finite() && *bound >= 0.0);
        if !bounds_rise || !scores_fall || !bounds_finite {
            return Err("a ladder is not monotone".to_owned());
        }
        check_scores(&scores)
    }
}

fn check_scores(scores: &[f64]) -> Result<(), String> {
    if scores.iter().all(|score| (0.0..=1.0).contains(score)) {
        Ok(())
    } else {
        Err("a score outside 0..=1".to_owned())
    }
}

fn check_positive(values: &[f64]) -> Result<(), String> {
    if values.iter().all(|value| value.is_finite() && *value > 0.0) {
        Ok(())
    } else {
        Err("a sigma, speed or bound that is not positive".to_owned())
    }
}

impl Table {
    pub fn parse(text: &str) -> Result<Table, String> {
        let table: Table = serde_json::from_str(text).map_err(|error| error.to_string())?;
        table.check()?;
        Ok(table)
    }

    fn check(&self) -> Result<(), String> {
        let (pose, time, image) = (&self.pose, &self.time, &self.image);
        pose.sigma_h_m.check()?;
        time.error_m.check()?;
        image.blur_px.check()?;
        let fix_caps = pose.fix_cap.values();
        if fix_caps.windows(2).any(|pair| pair[0] < pair[1]) {
            return Err("fix caps do not fall from rtk_fixed to unknown".to_owned());
        }
        let source_caps = time.source_cap.values();
        if source_caps.windows(2).any(|pair| pair[0] < pair[1]) {
            return Err("source caps do not fall from gnss_pps to exif_clock".to_owned());
        }
        check_scores(&fix_caps)?;
        check_scores(&source_caps)?;
        check_scores(&[
            pose.attitude_missing_cap,
            pose.gimbal_missing_cap,
            image.blur_unknown_cap,
            image.high_iso_cap,
            image.exif_unreadable_cap,
        ])?;
        let mut positive = vec![
            pose.geoid_sigma_v_m,
            pose.attitude_sigma_deg,
            time.unknown_speed_mps,
            time.unknown_stamp_sigma_ms,
            time.epoch_sigma_ms,
            time.drift_ppm,
            time.exif_sigma_ms,
            image.blur_high_px,
            image.pitch_floor_deg,
        ];
        positive.extend(pose.table_sigma_h_m.values());
        positive.extend(pose.table_sigma_v_m.values());
        check_positive(&positive)?;
        if image.pitch_floor_deg > 90.0 {
            return Err("the pitch floor is past straight down".to_owned());
        }
        Ok(())
    }
}

/// The shipped table, checked once.
pub(crate) fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        Table::parse(TABLE_JSON).expect("data/capture_confidence@1.json is a valid table")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_table_loads() {
        assert_eq!(table().table, 1);
        assert_eq!(table().pose.fix_cap.get(PositionFix::RtkFloat), 0.4);
        assert_eq!(table().time.source_cap.get(TimeSource::ExifClock), 0.3);
    }

    fn with(edit: impl FnOnce(&mut serde_json::Value)) -> Result<Table, String> {
        let mut value: serde_json::Value = serde_json::from_str(TABLE_JSON).unwrap();
        edit(&mut value);
        Table::parse(&value.to_string())
    }

    #[test]
    fn a_ladder_whose_score_rises_is_refused() {
        let refused = with(|table| {
            table["time"]["error_m"]["steps"][1][1] = serde_json::json!(1.0);
            table["time"]["error_m"]["steps"][0][1] = serde_json::json!(0.5);
        });
        assert!(refused.is_err());
    }

    #[test]
    fn a_ladder_whose_bounds_fall_is_refused() {
        let refused = with(|table| {
            table["image"]["blur_px"]["steps"][1][0] = serde_json::json!(0.1);
        });
        assert!(refused.is_err());
    }

    #[test]
    fn a_score_outside_zero_to_one_is_refused() {
        assert!(
            with(|table| table["pose"]["attitude_missing_cap"] = serde_json::json!(1.5)).is_err()
        );
        assert!(
            with(|table| table["image"]["blur_px"]["beyond"] = serde_json::json!(-0.1)).is_err()
        );
    }

    #[test]
    fn fix_caps_must_fall() {
        assert!(
            with(|table| table["pose"]["fix_cap"]["unknown"] = serde_json::json!(0.5)).is_err()
        );
    }

    #[test]
    fn an_unknown_key_is_refused() {
        assert!(with(|table| table["pose"]["extra"] = serde_json::json!(1)).is_err());
    }

    #[test]
    fn ladders_score_by_the_first_bound_not_passed() {
        let ladder = &table().time.error_m;
        assert_eq!(ladder.score(0.0), 1.0);
        assert_eq!(ladder.score(0.08), 0.9);
        assert_eq!(ladder.score(0.48), 0.6);
        assert_eq!(ladder.score(100.0), 0.1);
    }
}
