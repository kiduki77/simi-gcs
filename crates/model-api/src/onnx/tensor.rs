//! `check_tensor` and `check_sparse_tensor` (onnx/checker.cc). Tensor data
//! is counted or skipped, never held.

use std::io::{Read, Seek};

use super::schema::Message;
use super::walk::{Name, Walker, enter};
use super::wire::Value;
use super::{MAX_DIMS, too_large};
use crate::Rejected;

/// `TensorProto.DataType` numbers.
mod data_type {
    pub(super) const INT64: i32 = 7;
    pub(super) const STRING: i32 = 8;
}

/// What the checks around a tensor need of it.
pub(super) struct Tensor {
    pub(super) name: Option<Name>,
    /// `data_location` is `EXTERNAL`.
    pub(super) external: bool,
    /// `check_tensor` passed.
    valid: bool,
    data_type: i32,
    rank: u64,
    /// The first two dimensions, 0 where absent.
    leading: [i64; 2],
    /// Where `raw_data` sits: offset and length.
    raw: Option<(u64, u64)>,
    int64_count: u64,
    /// Where the tensor itself sits: start and end.
    span: (u64, u64),
}

#[derive(Default)]
struct Counts {
    float: u64,
    int32: u64,
    string: u64,
    int64: u64,
    double: u64,
    uint64: u64,
}

/// The product of the dimensions read so far, as `safe_dim_product` has it:
/// `None` after a negative dimension or an overflow.
struct Dims {
    rank: u64,
    leading: [i64; 2],
    elements: Option<i64>,
}

/// An `int32_data` value a six-bit float type cannot hold.
fn exceeds_six_bits(value: u64) -> bool {
    !(0..=0x3f).contains(&(value as u32).cast_signed())
}

impl Dims {
    fn push(&mut self, dim: u64) {
        let dim = dim.cast_signed();
        if let Some(slot) = self.leading.get_mut(self.rank as usize) {
            *slot = dim;
        }
        self.rank += 1;
        self.elements = self
            .elements
            .filter(|_| dim >= 0)
            .and_then(|elements| elements.checked_mul(dim));
    }
}

impl<S: Read + Seek> Walker<S> {
    /// A `TensorProto` that ends at `end`, checked. `keep_name` holds its
    /// name, for an initializer.
    pub(super) fn tensor(
        &mut self,
        end: u64,
        depth: u32,
        keep_name: bool,
    ) -> Result<Tensor, Rejected> {
        let mut name = None;
        let mut dims = Dims {
            rank: 0,
            leading: [0; 2],
            elements: Some(1),
        };
        let mut data_type = None;
        let mut counts = Counts::default();
        let mut raw = None;
        let start = self.reader.at;
        // Some `int32_data` value does not fit six bits.
        let mut int32_wide = false;
        let mut external = false;
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let at = self.reader.at;
            match (number, value) {
                (1, Value::Varint(dim)) => dims.push(dim),
                (1, Value::Len(len)) => {
                    self.reader.packed_varints(at + len, |dim| dims.push(dim))?;
                }
                (2, Value::Varint(v)) => data_type = Some((v as u32).cast_signed()),
                (4, Value::Fixed32) => counts.float += 1,
                (4, Value::Len(len)) => {
                    counts.float += len / 4;
                    self.other(Message::Tensor, number, len, depth)?;
                }
                (5, Value::Varint(v)) => {
                    counts.int32 += 1;
                    int32_wide |= exceeds_six_bits(v);
                }
                (5, Value::Len(len)) => self.reader.packed_varints(at + len, |v| {
                    counts.int32 += 1;
                    int32_wide |= exceeds_six_bits(v);
                })?,
                (6, Value::Len(len)) => {
                    counts.string += 1;
                    self.reader.skip(len, end)?;
                }
                (7, Value::Varint(_)) => counts.int64 += 1,
                (7, Value::Len(len)) => {
                    self.reader
                        .packed_varints(at + len, |_| counts.int64 += 1)?;
                }
                (8, Value::Len(len)) if keep_name => name = Some(self.held(len)?),
                (9, Value::Len(len)) => {
                    raw = Some((at, len));
                    self.reader.skip(len, end)?;
                }
                (10, Value::Fixed64) => counts.double += 1,
                (10, Value::Len(len)) => {
                    counts.double += len / 8;
                    self.other(Message::Tensor, number, len, depth)?;
                }
                (11, Value::Varint(_)) => counts.uint64 += 1,
                (11, Value::Len(len)) => {
                    self.reader
                        .packed_varints(at + len, |_| counts.uint64 += 1)?;
                }
                // A closed enum read as int32: an unknown number changes nothing.
                (14, Value::Varint(v)) => match v as u32 {
                    0 => external = false,
                    1 => external = true,
                    _ => {}
                },
                (_, Value::Len(len)) => self.other(Message::Tensor, number, len, depth)?,
                _ => {}
            }
        }

        let data_type = data_type.unwrap_or(0);
        // The checker lets an external tensor pass when its file exists next
        // to the process. No model with data outside the file is registered.
        let valid = !external
            && data_type != 0
            && match dims.elements {
                Some(elements) => {
                    self.tensor_data_fits(data_type, elements, &counts, raw, int32_wide)?
                }
                None => false,
            };
        self.invalid |= !valid;
        Ok(Tensor {
            name,
            external,
            valid,
            data_type,
            rank: dims.rank,
            leading: dims.leading,
            raw,
            int64_count: counts.int64,
            span: (start, end),
        })
    }

    /// The value field rules of `check_tensor` for `elements` elements.
    fn tensor_data_fits(
        &mut self,
        data_type: i32,
        elements: i64,
        counts: &Counts,
        raw: Option<(u64, u64)>,
        int32_wide: bool,
    ) -> Result<bool, Rejected> {
        let raw = raw.filter(|&(_, len)| len > 0);
        let value_fields = [
            counts.float,
            counts.int32,
            counts.string,
            counts.int64,
            counts.double,
            counts.uint64,
        ]
        .iter()
        .filter(|&&count| count > 0)
        .count()
            + usize::from(raw.is_some());
        if value_fields != usize::from(elements != 0) {
            return Ok(false);
        }
        // The raw bytes or the typed values `elements` elements need. `None`
        // is a size past what the type can be checked for.
        let scaled = |per: i64| elements.checked_mul(per);
        let packed = |per: i64| Some(elements.saturating_add(per - 1) / per);
        if let Some((at, len)) = raw {
            let needed = match data_type {
                data_type::STRING => return Ok(false),
                21..=23 => packed(2),
                25 | 26 => packed(4),
                27 | 28 => {
                    let Some(bits) = scaled(6) else {
                        return Ok(false);
                    };
                    let bytes = bits / 8 + i64::from(bits % 8 != 0);
                    if bits % 8 != 0 && len.cast_signed() >= bytes {
                        // The bits past the last element are zero.
                        let back = self.reader.at;
                        self.reader.seek(at + bytes.cast_unsigned() - 1)?;
                        let last = self.reader.bytes(1)?[0];
                        self.reader.seek(back)?;
                        if last & (0xffu8 << (bits % 8)) != 0 {
                            return Ok(false);
                        }
                    }
                    Some(bytes)
                }
                2 | 3 | 9 | 17..=20 | 24 => scaled(1),
                4 | 5 | 10 | 16 => scaled(2),
                1 | 6 | 12 => scaled(4),
                7 | 11 | 13 | 14 => scaled(8),
                15 => scaled(16),
                _ => Some(0),
            };
            return Ok(needed.is_some_and(|needed| len.cast_signed() >= needed));
        }
        let (count, needed) = match data_type {
            1 => (counts.float, scaled(1)),
            14 => (counts.float, scaled(2)),
            11 => (counts.double, scaled(1)),
            15 => (counts.double, scaled(2)),
            2..=6 | 9 | 10 | 16..=20 | 24 => (counts.int32, scaled(1)),
            27 | 28 if int32_wide => return Ok(false),
            27 | 28 => (counts.int32, scaled(1)),
            21..=23 => (counts.int32, packed(8)),
            25 | 26 => (counts.int32, packed(16)),
            data_type::INT64 => (counts.int64, scaled(1)),
            12 | 13 => (counts.uint64, scaled(1)),
            data_type::STRING => (counts.string, scaled(1)),
            _ => return Ok(false),
        };
        Ok(needed.is_some_and(|needed| count.cast_signed() >= needed))
    }

    /// A `SparseTensorProto` that ends at `end`, checked. Gives the name of
    /// its values when `keep_name`.
    pub(super) fn sparse_tensor(
        &mut self,
        end: u64,
        depth: u32,
        keep_name: bool,
    ) -> Result<Option<Name>, Rejected> {
        let mut values = None;
        let mut indices = None;
        let mut dims = Vec::new();
        // A singular message given twice would be merged by protobuf.
        let mut repeated = false;
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let at = self.reader.at;
            let mut push = |dim: u64| {
                if dims.len() <= MAX_DIMS {
                    dims.push(dim.cast_signed());
                }
            };
            match (number, value) {
                (1, Value::Len(len)) => {
                    repeated |= values.is_some();
                    values = Some(self.tensor(at + len, enter(depth)?, keep_name)?);
                }
                (2, Value::Len(len)) => {
                    repeated |= indices.is_some();
                    indices = Some(self.tensor(at + len, enter(depth)?, false)?);
                }
                (3, Value::Varint(dim)) => push(dim),
                (3, Value::Len(len)) => self.reader.packed_varints(at + len, push)?,
                (_, Value::Len(len)) => self.other(Message::SparseTensor, number, len, depth)?,
                _ => {}
            }
            if dims.len() > MAX_DIMS {
                return Err(too_large());
            }
        }
        let valid = !repeated
            && match &values {
                Some(values) => self.sparse_fits(values, indices.as_ref(), &dims)?,
                None => false,
            };
        self.invalid |= !valid;
        Ok(values.and_then(|values| values.name))
    }

    fn sparse_fits(
        &mut self,
        values: &Tensor,
        indices: Option<&Tensor>,
        dims: &[i64],
    ) -> Result<bool, Rejected> {
        if !values.valid || values.rank != 1 || dims.is_empty() || dims.iter().any(|&dim| dim <= 0)
        {
            return Ok(false);
        }
        let nonzero = values.leading[0];
        let Some(indices) = indices else {
            return Ok(nonzero == 0);
        };
        if !indices.valid || indices.data_type != data_type::INT64 || indices.leading[0] != nonzero
        {
            return Ok(false);
        }
        // Each row of indices is one position: a linear index, or one index
        // per dimension. Positions are in range and strictly ascending.
        let linear;
        let columns: &[i64] = match indices.rank {
            1 => {
                let Some(size) = dims
                    .iter()
                    .try_fold(1i64, |size, &dim| size.checked_mul(dim))
                else {
                    return Ok(false);
                };
                linear = [size];
                &linear
            }
            2 if indices.leading[1].cast_unsigned() == dims.len() as u64 => dims,
            _ => return Ok(false),
        };
        let Some(count) = nonzero.cast_unsigned().checked_mul(columns.len() as u64) else {
            return Ok(false);
        };
        let mut sorted = true;
        let mut column = 0;
        let mut position = Some(0i64);
        let mut previous = -1i64;
        let each = |index: i64| {
            let size = columns[column];
            position = position
                .filter(|_| (0..size).contains(&index))
                .and_then(|position| position.checked_mul(size)?.checked_add(index));
            column += 1;
            if column == columns.len() {
                sorted &= position.is_some_and(|position| position > previous);
                previous = position.unwrap_or(previous);
                position = Some(0);
                column = 0;
            }
        };
        Ok(self.index_data(indices, count, each)? && sorted)
    }

    /// Feeds `each` the `count` values of an INT64 tensor, as `ParseData`
    /// reads them: the head of `raw_data` when present, else `int64_data`.
    /// False when the tensor does not hold them.
    fn index_data(
        &mut self,
        tensor: &Tensor,
        count: u64,
        mut each: impl FnMut(i64),
    ) -> Result<bool, Rejected> {
        let back = self.reader.at;
        let read = match tensor.raw {
            Some((at, len)) => {
                let needed = count.checked_mul(8).filter(|&needed| needed <= len);
                if let Some(needed) = needed {
                    self.reader.seek(at)?;
                    self.reader.fixed_i64s(at + needed, each)?;
                }
                needed.is_some()
            }
            None if tensor.int64_count == count => {
                let (start, end) = tensor.span;
                self.reader.seek(start)?;
                while self.reader.at < end {
                    match self.reader.field(end)? {
                        (7, Value::Varint(index)) => each(index.cast_signed()),
                        (7, Value::Len(len)) => {
                            let end = self.reader.at + len;
                            self.reader
                                .packed_varints(end, |index| each(index.cast_signed()))?;
                        }
                        (_, Value::Len(len)) => self.reader.skip(len, end)?,
                        _ => {}
                    }
                }
                true
            }
            None => false,
        };
        self.reader.seek(back)?;
        Ok(read)
    }
}
