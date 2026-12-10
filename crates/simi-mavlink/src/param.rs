//! Parameter values in PARAM_VALUE and PARAM_SET's float32 slot. ArduPilot casts integers to
//! float. PX4 copies the integer's bytes into the float. Mixing the two stores a wrong value
//! and still echoes success.

use mavlink::dialects::ardupilotmega::MavParamType;

use crate::profile::Firmware;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamConvention {
    Cast,
    Bytewise,
}

/// The parameter types that fit a float32 slot. Neither firmware uses the 64-bit types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamType {
    Int(IntType),
    Real32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntType {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
}

/// Integers stay integers so a screen can tell `1` from `1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamValue {
    Int(i64),
    Real(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamEncodeError {
    /// NaN or infinity. A vehicle that stores one breaks every later calculation silently.
    NotFinite,
    NotInteger,
    OutOfRange,
    /// ArduPilot stores every parameter as float32, so an integer float32 cannot hold exactly
    /// would be stored as a neighbouring value.
    NotRepresentable,
}

impl ParamConvention {
    pub fn of(firmware: Firmware) -> Self {
        match firmware {
            Firmware::ArduPilot => Self::Cast,
            Firmware::Px4 => Self::Bytewise,
        }
    }

    pub fn decode(self, wire: f32, ty: ParamType) -> ParamValue {
        let ParamType::Int(int) = ty else {
            return ParamValue::Real(wire);
        };
        match self {
            // Python's round() is half-to-even, and the old GCS decoded with it.
            Self::Cast => ParamValue::Int(f64::from(wire).round_ties_even() as i64),
            Self::Bytewise => {
                let bits = wire.to_bits();
                ParamValue::Int(match int {
                    IntType::U8 => i64::from(bits as u8),
                    IntType::I8 => i64::from(bits as u8 as i8),
                    IntType::U16 => i64::from(bits as u16),
                    IntType::I16 => i64::from(bits as u16 as i16),
                    IntType::U32 => i64::from(bits),
                    IntType::I32 => i64::from(bits as i32),
                })
            }
        }
    }

    pub fn encode(self, value: f64, ty: ParamType) -> Result<f32, ParamEncodeError> {
        if !value.is_finite() {
            return Err(ParamEncodeError::NotFinite);
        }
        let ParamType::Int(int) = ty else {
            let wire = value as f32;
            return if wire.is_finite() {
                Ok(wire)
            } else {
                Err(ParamEncodeError::NotFinite)
            };
        };
        if value.fract() != 0.0 {
            return Err(ParamEncodeError::NotInteger);
        }
        let (low, high) = int.range();
        if value < low as f64 || value > high as f64 {
            return Err(ParamEncodeError::OutOfRange);
        }
        let integer = value as i64;
        match self {
            Self::Cast => {
                let wire = integer as f32;
                if wire as i64 == integer {
                    Ok(wire)
                } else {
                    Err(ParamEncodeError::NotRepresentable)
                }
            }
            Self::Bytewise => Ok(f32::from_bits((integer as u32) & int.mask())),
        }
    }
}

impl ParamType {
    pub fn from_mav(ty: MavParamType) -> Option<Self> {
        match ty {
            MavParamType::MAV_PARAM_TYPE_UINT8 => Some(Self::Int(IntType::U8)),
            MavParamType::MAV_PARAM_TYPE_INT8 => Some(Self::Int(IntType::I8)),
            MavParamType::MAV_PARAM_TYPE_UINT16 => Some(Self::Int(IntType::U16)),
            MavParamType::MAV_PARAM_TYPE_INT16 => Some(Self::Int(IntType::I16)),
            MavParamType::MAV_PARAM_TYPE_UINT32 => Some(Self::Int(IntType::U32)),
            MavParamType::MAV_PARAM_TYPE_INT32 => Some(Self::Int(IntType::I32)),
            MavParamType::MAV_PARAM_TYPE_REAL32 => Some(Self::Real32),
            MavParamType::MAV_PARAM_TYPE_UINT64
            | MavParamType::MAV_PARAM_TYPE_INT64
            | MavParamType::MAV_PARAM_TYPE_REAL64 => None,
        }
    }

    pub fn to_mav(self) -> MavParamType {
        match self {
            Self::Int(IntType::U8) => MavParamType::MAV_PARAM_TYPE_UINT8,
            Self::Int(IntType::I8) => MavParamType::MAV_PARAM_TYPE_INT8,
            Self::Int(IntType::U16) => MavParamType::MAV_PARAM_TYPE_UINT16,
            Self::Int(IntType::I16) => MavParamType::MAV_PARAM_TYPE_INT16,
            Self::Int(IntType::U32) => MavParamType::MAV_PARAM_TYPE_UINT32,
            Self::Int(IntType::I32) => MavParamType::MAV_PARAM_TYPE_INT32,
            Self::Real32 => MavParamType::MAV_PARAM_TYPE_REAL32,
        }
    }
}

impl IntType {
    /// Inclusive.
    pub fn range(self) -> (i64, i64) {
        match self {
            Self::U8 => (0, u8::MAX.into()),
            Self::I8 => (i8::MIN.into(), i8::MAX.into()),
            Self::U16 => (0, u16::MAX.into()),
            Self::I16 => (i16::MIN.into(), i16::MAX.into()),
            Self::U32 => (0, u32::MAX.into()),
            Self::I32 => (i32::MIN.into(), i32::MAX.into()),
        }
    }

    fn mask(self) -> u32 {
        match self {
            Self::U8 | Self::I8 => 0xFF,
            Self::U16 | Self::I16 => 0xFFFF,
            Self::U32 | Self::I32 => 0xFFFF_FFFF,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I8: ParamType = ParamType::Int(IntType::I8);
    const U8: ParamType = ParamType::Int(IntType::U8);
    const I16: ParamType = ParamType::Int(IntType::I16);
    const I32: ParamType = ParamType::Int(IntType::I32);

    #[test]
    fn px4_int_param_bitcast() {
        let px4 = ParamConvention::of(Firmware::Px4);
        let ardupilot = ParamConvention::of(Firmware::ArduPilot);

        let wire = px4.encode(1000.0, I32).unwrap();
        assert_eq!(wire.to_bits(), 1000);
        assert_eq!(px4.decode(wire, I32), ParamValue::Int(1000));
        assert_eq!(ardupilot.encode(1000.0, I32), Ok(1000.0));
        assert_ne!(wire, 1000.0);

        assert_eq!(px4.encode(-1.0, I8).map(f32::to_bits), Ok(0xFF));
        assert_eq!(px4.encode(-100.0, I16).map(f32::to_bits), Ok(0xFF9C));
        assert_eq!(
            px4.decode(f32::from_bits(0xFF9C), I16),
            ParamValue::Int(-100)
        );

        for value in [i32::MIN, -1, 0, 1, 1000, i32::MAX] {
            let wire = px4.encode(value.into(), I32).unwrap();
            assert_eq!(px4.decode(wire, I32), ParamValue::Int(value.into()));
        }
    }

    const U32: ParamType = ParamType::Int(IntType::U32);

    #[test]
    fn cast_decodes_half_to_even() {
        let cast = ParamConvention::Cast;
        assert_eq!(cast.decode(2.5, I32), ParamValue::Int(2));
        assert_eq!(cast.decode(3.5, I32), ParamValue::Int(4));
    }

    #[test]
    fn cast_refuses_integers_float32_cannot_hold() {
        let cast = ParamConvention::Cast;
        for value in [1 << 24, -(1 << 24), 1 << 30] {
            let wire = cast.encode(value as f64, I32).unwrap();
            assert_eq!(cast.decode(wire, I32), ParamValue::Int(value), "{value}");
        }
        for value in [(1 << 24) + 1, -(1 << 24) - 1, i64::from(i32::MAX)] {
            assert_eq!(
                cast.encode(value as f64, I32),
                Err(ParamEncodeError::NotRepresentable),
                "{value}"
            );
        }
        let u32_max = f64::from(u32::MAX);
        assert_eq!(
            cast.encode(u32_max, U32),
            Err(ParamEncodeError::NotRepresentable)
        );
        let px4 = ParamConvention::Bytewise;
        let wire = px4.encode(u32_max, U32).unwrap();
        assert_eq!(px4.decode(wire, U32), ParamValue::Int(u32::MAX.into()));
    }

    #[test]
    fn real_params_ignore_convention() {
        for convention in [ParamConvention::Cast, ParamConvention::Bytewise] {
            assert_eq!(convention.encode(3.5, ParamType::Real32), Ok(3.5));
            assert_eq!(
                convention.decode(3.5, ParamType::Real32),
                ParamValue::Real(3.5)
            );
        }
    }

    #[test]
    fn integers_refuse_fractions_range_and_non_finite() {
        let cast = ParamConvention::Cast;
        assert_eq!(cast.encode(1.5, I32), Err(ParamEncodeError::NotInteger));
        assert_eq!(cast.encode(256.0, U8), Err(ParamEncodeError::OutOfRange));
        assert_eq!(cast.encode(-1.0, U8), Err(ParamEncodeError::OutOfRange));
        assert_eq!(
            cast.encode(f64::NAN, ParamType::Real32),
            Err(ParamEncodeError::NotFinite)
        );
    }

    #[test]
    fn reals_that_overflow_float32_are_not_finite() {
        for convention in [ParamConvention::Cast, ParamConvention::Bytewise] {
            // Halfway between f32::MAX and 2^128 rounds to even, which is infinity.
            for value in [1e300, -1e39, 3.4028235677973366e38] {
                assert_eq!(
                    convention.encode(value, ParamType::Real32),
                    Err(ParamEncodeError::NotFinite),
                    "{convention:?} {value}"
                );
            }
        }
    }

    #[test]
    fn negative_zero_survives_as_a_real() {
        for convention in [ParamConvention::Cast, ParamConvention::Bytewise] {
            let wire = convention.encode(-0.0, ParamType::Real32).unwrap();
            assert_eq!(wire.to_bits(), (-0.0f32).to_bits(), "{convention:?}");
        }
    }

    #[test]
    fn sixty_four_bit_types_are_not_params() {
        assert_eq!(
            ParamType::from_mav(MavParamType::MAV_PARAM_TYPE_REAL64),
            None
        );
        assert_eq!(
            ParamType::from_mav(MavParamType::MAV_PARAM_TYPE_INT64),
            None
        );
    }
}
