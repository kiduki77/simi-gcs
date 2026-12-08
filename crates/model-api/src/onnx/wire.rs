//! The protobuf wire format over a seekable source. Nothing is read ahead of
//! what the caller asks for, so a field the walker skips costs a seek, not
//! memory.

use std::io::{Read, Seek};

use super::not_onnx;
use crate::Rejected;

/// One field's value. A length-delimited payload is left unread: the reader
/// stands at its first byte and `len` is known to fit the enclosing message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Value {
    Varint(u64),
    Fixed32,
    Fixed64,
    Len(u64),
}

pub(super) struct Reader<S> {
    source: S,
    pub(super) at: u64,
}

impl<S: Read + Seek> Reader<S> {
    pub(super) fn new(source: S) -> Self {
        Reader { source, at: 0 }
    }

    fn byte(&mut self, end: u64) -> Result<u8, Rejected> {
        if self.at >= end {
            return Err(not_onnx());
        }
        let mut byte = [0u8; 1];
        self.source.read_exact(&mut byte).map_err(|_| not_onnx())?;
        self.at += 1;
        Ok(byte[0])
    }

    /// A varint of at most `max_bytes` (ten or fewer) bytes. Bits past the
    /// 64th are dropped, as protobuf drops them.
    fn varint_within(&mut self, end: u64, max_bytes: u32) -> Result<u64, Rejected> {
        let mut value = 0u64;
        for index in 0..max_bytes {
            let byte = self.byte(end)?;
            value |= u64::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(not_onnx())
    }

    pub(super) fn varint(&mut self, end: u64) -> Result<u64, Rejected> {
        self.varint_within(end, 10)
    }

    /// The next field of a message that ends at `end`: its number and value.
    pub(super) fn field(&mut self, end: u64) -> Result<(u32, Value), Rejected> {
        // A tag is a 32-bit varint: five bytes at most.
        let tag = self.varint_within(end, 5)?;
        let number = u32::try_from(tag).map_err(|_| not_onnx())? >> 3;
        if number == 0 {
            return Err(not_onnx());
        }
        let value = match tag & 7 {
            0 => Value::Varint(self.varint(end)?),
            1 => {
                self.skip(8, end)?;
                Value::Fixed64
            }
            2 => {
                // A length is a 32-bit varint too.
                let len = self.varint_within(end, 5)?;
                if len > end - self.at {
                    return Err(not_onnx());
                }
                Value::Len(len)
            }
            5 => {
                self.skip(4, end)?;
                Value::Fixed32
            }
            // Groups are long deprecated and appear in no ONNX field.
            _ => return Err(not_onnx()),
        };
        Ok((number, value))
    }

    pub(super) fn skip(&mut self, len: u64, end: u64) -> Result<(), Rejected> {
        if len > end - self.at {
            return Err(not_onnx());
        }
        self.seek(self.at + len)
    }

    pub(super) fn seek(&mut self, to: u64) -> Result<(), Rejected> {
        if to != self.at {
            // Relative, so that a buffered source keeps its buffer over a
            // short hop.
            let offset = to.cast_signed() - self.at.cast_signed();
            self.source.seek_relative(offset).map_err(|_| not_onnx())?;
            self.at = to;
        }
        Ok(())
    }

    /// The next `len` bytes. The caller has bounded `len`.
    pub(super) fn bytes(&mut self, len: u64) -> Result<Vec<u8>, Rejected> {
        let mut bytes = vec![0u8; usize::try_from(len).map_err(|_| not_onnx())?];
        self.source.read_exact(&mut bytes).map_err(|_| not_onnx())?;
        self.at += len;
        Ok(bytes)
    }

    /// Calls `each` with every varint of a packed field that ends at `end`.
    pub(super) fn packed_varints(
        &mut self,
        end: u64,
        mut each: impl FnMut(u64),
    ) -> Result<(), Rejected> {
        let mut chunk = [0u8; 4096];
        let mut value = 0u64;
        let mut index = 0u32;
        while self.at < end {
            let take = usize::try_from(end - self.at).map_or(chunk.len(), |n| n.min(chunk.len()));
            self.source
                .read_exact(&mut chunk[..take])
                .map_err(|_| not_onnx())?;
            self.at += take as u64;
            for &byte in &chunk[..take] {
                value |= u64::from(byte & 0x7f) << (7 * index);
                index += 1;
                if byte & 0x80 == 0 {
                    each(value);
                    value = 0;
                    index = 0;
                } else if index == 10 {
                    return Err(not_onnx());
                }
            }
        }
        if index != 0 {
            return Err(not_onnx());
        }
        Ok(())
    }

    /// Calls `each` with every little-endian `i64` up to `end`.
    pub(super) fn fixed_i64s(
        &mut self,
        end: u64,
        mut each: impl FnMut(i64),
    ) -> Result<(), Rejected> {
        let mut word = [0u8; 8];
        while self.at < end {
            self.source.read_exact(&mut word).map_err(|_| not_onnx())?;
            self.at += 8;
            each(i64::from_le_bytes(word));
        }
        Ok(())
    }
}
