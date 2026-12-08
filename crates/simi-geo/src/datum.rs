//! Which frame a coordinate and an altitude are in. A datum mix-up at low altitude is a flight
//! safety accident, so an altitude cannot exist without its horizontal CRS, vertical datum and
//! reference, and a reference that needs one datum refuses the other (old
//! `backend/contracts/geo.py`).

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HorizontalCrs {
    /// EPSG:4326.
    Wgs84,
    /// EPSG:5186, Korea 2000 / Central Belt 2010.
    KoreaCentral,
    /// EPSG:5179, Korea 2000 / Unified CS.
    KoreaUtmk,
}

impl HorizontalCrs {
    pub const fn epsg(self) -> u32 {
        match self {
            Self::Wgs84 => 4326,
            Self::KoreaCentral => 5186,
            Self::KoreaUtmk => 5179,
        }
    }
}

/// A GPS height is above the ellipsoid; a map elevation is above the geoid. They differ by the
/// geoid height, about 25 m over Korea.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerticalDatum {
    EllipsoidalWgs84,
    OrthometricKngeoid18,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AltitudeReference {
    Ellipsoid,
    Amsl,
    Agl,
    WaterSurface,
    /// Above the vehicle's home. The mission frame decides the meaning, so any datum goes.
    RelativeHome,
}

impl AltitudeReference {
    /// The only datum this reference may use, or `None` for a relative reference.
    pub const fn required_datum(self) -> Option<VerticalDatum> {
        match self {
            Self::Ellipsoid => Some(VerticalDatum::EllipsoidalWgs84),
            Self::Amsl => Some(VerticalDatum::OrthometricKngeoid18),
            Self::Agl | Self::WaterSurface | Self::RelativeHome => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatumError {
    /// The reference needs `required`, and `got` came.
    Mismatch {
        reference: AltitudeReference,
        required: VerticalDatum,
        got: VerticalDatum,
    },
    NonFinite,
}

impl fmt::Display for DatumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mismatch {
                reference,
                required,
                got,
            } => write!(
                f,
                "altitude reference {reference:?} needs datum {required:?}, got {got:?}"
            ),
            Self::NonFinite => f.write_str("altitude must be finite"),
        }
    }
}

impl std::error::Error for DatumError {}

/// An altitude in metres with the frame it is measured in. Only [`Altitude::new`] makes one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Altitude {
    metres: f64,
    horizontal: HorizontalCrs,
    datum: VerticalDatum,
    reference: AltitudeReference,
}

impl Altitude {
    pub fn new(
        metres: f64,
        horizontal: HorizontalCrs,
        datum: VerticalDatum,
        reference: AltitudeReference,
    ) -> Result<Self, DatumError> {
        if !metres.is_finite() {
            return Err(DatumError::NonFinite);
        }
        match reference.required_datum() {
            Some(required) if required != datum => Err(DatumError::Mismatch {
                reference,
                required,
                got: datum,
            }),
            _ => Ok(Self {
                metres,
                horizontal,
                datum,
                reference,
            }),
        }
    }

    pub fn metres(&self) -> f64 {
        self.metres
    }

    pub fn horizontal(&self) -> HorizontalCrs {
        self.horizontal
    }

    pub fn datum(&self) -> VerticalDatum {
        self.datum
    }

    pub fn reference(&self) -> AltitudeReference {
        self.reference
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amsl_needs_the_geoid_and_ellipsoid_needs_the_ellipsoid() {
        let wgs = HorizontalCrs::Wgs84;
        assert!(
            Altitude::new(
                120.0,
                wgs,
                VerticalDatum::OrthometricKngeoid18,
                AltitudeReference::Amsl
            )
            .is_ok()
        );
        assert_eq!(
            Altitude::new(
                120.0,
                wgs,
                VerticalDatum::EllipsoidalWgs84,
                AltitudeReference::Amsl
            ),
            Err(DatumError::Mismatch {
                reference: AltitudeReference::Amsl,
                required: VerticalDatum::OrthometricKngeoid18,
                got: VerticalDatum::EllipsoidalWgs84,
            })
        );
        assert!(
            Altitude::new(
                145.0,
                wgs,
                VerticalDatum::OrthometricKngeoid18,
                AltitudeReference::Ellipsoid
            )
            .is_err()
        );
        for datum in [
            VerticalDatum::EllipsoidalWgs84,
            VerticalDatum::OrthometricKngeoid18,
        ] {
            assert!(Altitude::new(30.0, wgs, datum, AltitudeReference::Agl).is_ok());
            assert!(Altitude::new(30.0, wgs, datum, AltitudeReference::RelativeHome).is_ok());
        }
        assert_eq!(
            Altitude::new(
                f64::NAN,
                wgs,
                VerticalDatum::EllipsoidalWgs84,
                AltitudeReference::Agl
            ),
            Err(DatumError::NonFinite)
        );
    }
}
