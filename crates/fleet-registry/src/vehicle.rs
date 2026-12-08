use design_api::VehicleDesignRef;
use ops_api::Sysid;
use serde::{Deserialize, Serialize, Serializer};
use utoipa::ToSchema;

use crate::error::RegistryError;

/// A vehicle's identity color on every screen. The server picks the first one no other vehicle
/// has, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VehicleColor {
    Blue,
    Emerald,
    Purple,
    Orange,
    Pink,
    Cyan,
    Yellow,
    Red,
}

impl VehicleColor {
    pub const ALL: [VehicleColor; 8] = [
        VehicleColor::Blue,
        VehicleColor::Emerald,
        VehicleColor::Purple,
        VehicleColor::Orange,
        VehicleColor::Pink,
        VehicleColor::Cyan,
        VehicleColor::Yellow,
        VehicleColor::Red,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            VehicleColor::Blue => "blue",
            VehicleColor::Emerald => "emerald",
            VehicleColor::Purple => "purple",
            VehicleColor::Orange => "orange",
            VehicleColor::Pink => "pink",
            VehicleColor::Cyan => "cyan",
            VehicleColor::Yellow => "yellow",
            VehicleColor::Red => "red",
        }
    }

    pub fn parse(text: &str) -> Option<VehicleColor> {
        VehicleColor::ALL
            .into_iter()
            .find(|color| color.as_str() == text)
    }

    /// The first color none of `taken` has. With all eight taken, the one fewest vehicles have.
    pub fn first_free(taken: impl IntoIterator<Item = VehicleColor>) -> VehicleColor {
        let mut counts = [0usize; 8];
        for color in taken {
            counts[color as usize] += 1;
        }
        let fewest = counts.iter().copied().min().unwrap_or(0);
        VehicleColor::ALL
            .into_iter()
            .find(|color| counts[*color as usize] == fewest)
            .unwrap_or(VehicleColor::Blue)
    }
}

/// What operators call a vehicle: trimmed, 1 to 64 characters, no control characters. 64 is
/// the drone config's `vehicle.name` limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[schema(value_type = String)]
pub struct VehicleName(String);

impl VehicleName {
    pub const MAX_CHARS: usize = 64;

    pub fn parse(text: &str) -> Result<VehicleName, RegistryError> {
        let name = text.trim();
        let chars = name.chars().count();
        if chars == 0 || chars > Self::MAX_CHARS || name.chars().any(char::is_control) {
            return Err(RegistryError::InvalidName);
        }
        Ok(VehicleName(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub const MAX_NOTES_CHARS: usize = 2000;

/// One registered vehicle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RegistryVehicle {
    #[serde(serialize_with = "sysid_number")]
    #[schema(value_type = u8, minimum = 1, maximum = 250)]
    pub sysid: Sysid,
    pub name: VehicleName,
    pub color: VehicleColor,
    /// Shown on the operations map.
    pub visible: bool,
    pub notes: String,
    /// Unix milliseconds.
    pub registered_at: i64,
    /// Unix milliseconds.
    pub updated_at: i64,
    /// The design linked to the vehicle. Its stations are where payloads mount.
    pub design: Option<VehicleDesignRef>,
}

fn sysid_number<S: Serializer>(sysid: &Sysid, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u8(sysid.get())
}

/// A change to one vehicle. Absent fields stay as they are. A sysid with no row is registered,
/// and then `name` is required and `color` defaults to the first free one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RegistryPatch {
    pub name: Option<String>,
    pub color: Option<VehicleColor>,
    pub visible: Option<bool>,
    /// At most 2000 characters.
    pub notes: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_colors_fill_in_palette_order() {
        assert_eq!(VehicleColor::first_free([]), VehicleColor::Blue);
        assert_eq!(
            VehicleColor::first_free([VehicleColor::Blue, VehicleColor::Purple]),
            VehicleColor::Emerald
        );
        let all_but_red = &VehicleColor::ALL[..7];
        assert_eq!(
            VehicleColor::first_free(all_but_red.iter().copied()),
            VehicleColor::Red
        );
        let nine = VehicleColor::ALL.into_iter().chain([VehicleColor::Blue]);
        assert_eq!(VehicleColor::first_free(nine), VehicleColor::Emerald);
    }

    #[test]
    fn names_are_trimmed_and_bounded() {
        assert_eq!(VehicleName::parse("  알파 1 ").unwrap().as_str(), "알파 1");
        assert!(VehicleName::parse("   ").is_err());
        assert!(VehicleName::parse("a\u{7}b").is_err());
        assert!(VehicleName::parse(&"가".repeat(64)).is_ok());
        assert!(VehicleName::parse(&"가".repeat(65)).is_err());
    }
}
