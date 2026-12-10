//! ESC calibration (spec FLT-33). ArduPilot calibrates its ESCs at the next power-up when
//! `ESC_CALIBRATION` is 3, spinning the motors to full throttle, so the write needs the operator to
//! say the propellers are off and passes `ArmedGuard(EscCalibration)` right before it is sent.
//! The vehicle puts the parameter back to 0 once it has calibrated.

use ops_api::{GuardSite, ParamName, Sysid};
use serde_json::json;
use simi_http::{Actor, EventKind};
use simi_mavlink::{Firmware, ParamValue};

use crate::params::write::{ParamWrites, Target, WriteError, as_f64, audit, run_to_end};

const ESC_CALIBRATION: &str = "ESC_CALIBRATION";
/// "Start-up and automatically calibrate ESCs".
const CALIBRATE_AT_NEXT_BOOT: i64 = 3;
const CALIBRATION: EventKind = EventKind::setting("fleet.esc_calibration");

/// Why a vehicle cannot calibrate its ESCs through the GCS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscUnsupported {
    /// PX4 calibrates ESCs in an interactive session, not with a parameter.
    Firmware,
    /// The vehicle's list has no `ESC_CALIBRATION`.
    ParameterMissing,
}

impl EscUnsupported {
    pub fn as_str(self) -> &'static str {
        match self {
            EscUnsupported::Firmware => "firmware",
            EscUnsupported::ParameterMissing => "parameter_missing",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EscError {
    PropsNotRemoved,
    Unsupported(EscUnsupported),
    Write(WriteError),
}

impl From<WriteError> for EscError {
    fn from(error: WriteError) -> Self {
        EscError::Write(error)
    }
}

/// The calibration is set for the next power-up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EscArmedForBoot {
    pub previous: ParamValue,
    /// As read back.
    pub value: ParamValue,
}

impl ParamWrites {
    /// Sets the vehicle to calibrate its ESCs at its next power-up. `props_removed` is the
    /// operator's statement that no propeller is mounted.
    pub async fn calibrate_escs(
        &self,
        sysid: Sysid,
        props_removed: bool,
        actor: Actor,
    ) -> Result<EscArmedForBoot, EscError> {
        if !props_removed {
            return Err(EscError::PropsNotRemoved);
        }
        let inner = std::sync::Arc::clone(&self.inner);
        let name = ParamName::new(ESC_CALIBRATION).expect("a MAVLink parameter id");
        let result = run_to_end(async move {
            let current = inner.params().current(sysid)?;
            if current.list.firmware != Firmware::ArduPilot {
                return Ok(Err(EscUnsupported::Firmware));
            }
            let target = match Target::of(sysid, &current, &name) {
                Err(WriteError::UnknownParam(_)) => {
                    return Ok(Err(EscUnsupported::ParameterMissing));
                }
                other => other?,
            };
            let _turn = inner.turn(sysid)?;
            let wanted = ParamValue::Int(CALIBRATE_AT_NEXT_BOOT);
            let landed = inner
                .land(GuardSite::EscCalibration, &target, wanted)
                .await?;
            let audited = json!({
                "sysid": sysid.get(),
                "props_removed": true,
                "previous": as_f64(target.previous),
                "value": CALIBRATE_AT_NEXT_BOOT,
                "read_back": landed.read().map(as_f64),
                "outcome": landed.as_str(),
            });
            let path = format!("/vehicles/{}/esc-calibration", sysid.get());
            audit(&inner.store, actor, CALIBRATION, path, audited).await;
            let value = landed.into_result(&name)?;
            Ok(Ok(EscArmedForBoot {
                previous: target.previous,
                value,
            }))
        })
        .await?;
        result.map_err(EscError::Unsupported)
    }
}
