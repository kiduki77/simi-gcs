//! The model file formats an upload may be, one row each.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelFormat {
    Onnx,
    Pytorch,
    Tensorrt,
    Tflite,
    OpenvinoBlob,
    Dxmodel,
}

/// Bytes a file of the format carries at `offset`, any one of `any_of`.
struct Magic {
    offset: usize,
    any_of: &'static [&'static [u8]],
}

struct Row {
    format: ModelFormat,
    name: &'static str,
    extensions: &'static [&'static str],
    /// `None` where the format has no stable signature.
    magic: Option<Magic>,
    /// The drone runs ONNX through onnxruntime (TensorRT as its execution
    /// provider); a `.dxmodel` carries an ONNX model.
    drone_runtime_supported: bool,
}

const ZIP: &[u8] = b"PK\x03\x04";

const FORMATS: &[Row] = &[
    Row {
        format: ModelFormat::Onnx,
        name: "onnx",
        extensions: &["onnx"],
        // ModelProto field 1 (ir_version, varint) comes first.
        magic: Some(Magic {
            offset: 0,
            any_of: &[b"\x08"],
        }),
        drone_runtime_supported: true,
    },
    Row {
        format: ModelFormat::Pytorch,
        name: "pytorch",
        extensions: &["pt", "pth"],
        // A zip since PyTorch 1.6, a bare pickle before.
        magic: Some(Magic {
            offset: 0,
            any_of: &[ZIP, b"\x80"],
        }),
        drone_runtime_supported: false,
    },
    Row {
        format: ModelFormat::Tensorrt,
        name: "tensorrt",
        extensions: &["engine", "plan"],
        magic: None,
        drone_runtime_supported: false,
    },
    Row {
        format: ModelFormat::Tflite,
        name: "tflite",
        extensions: &["tflite"],
        // The FlatBuffers file identifier.
        magic: Some(Magic {
            offset: 4,
            any_of: &[b"TFL3"],
        }),
        drone_runtime_supported: false,
    },
    Row {
        format: ModelFormat::OpenvinoBlob,
        name: "openvino_blob",
        extensions: &["blob"],
        magic: None,
        drone_runtime_supported: false,
    },
    Row {
        format: ModelFormat::Dxmodel,
        name: "dxmodel",
        extensions: &["dxmodel"],
        magic: Some(Magic {
            offset: 0,
            any_of: &[ZIP],
        }),
        drone_runtime_supported: true,
    },
];

/// Bytes [`ModelFormat::sniff`] needs from the start of a file.
pub const SNIFF_BYTES: usize = 8;

impl ModelFormat {
    fn row(self) -> &'static Row {
        FORMATS
            .iter()
            .find(|row| row.format == self)
            .expect("every format has a row")
    }

    /// The format a file name's extension names, if any.
    pub fn from_filename(filename: &str) -> Option<ModelFormat> {
        let (_, extension) = filename.rsplit_once('.')?;
        FORMATS
            .iter()
            .find(|row| {
                row.extensions
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(extension))
            })
            .map(|row| row.format)
    }

    pub fn as_str(self) -> &'static str {
        self.row().name
    }

    /// The format's first file extension, without the dot.
    pub(crate) fn extension(self) -> &'static str {
        self.row().extensions[0]
    }

    pub fn parse(text: &str) -> Option<ModelFormat> {
        FORMATS
            .iter()
            .find(|row| row.name == text)
            .map(|row| row.format)
    }

    pub fn drone_runtime_supported(self) -> bool {
        self.row().drone_runtime_supported
    }

    /// Whether `head`, the first [`SNIFF_BYTES`] of a file or all of a
    /// shorter one, could start a file of this format.
    pub fn sniff(self, head: &[u8]) -> bool {
        let Some(magic) = &self.row().magic else {
            return true;
        };
        magic
            .any_of
            .iter()
            .any(|bytes| head.get(magic.offset..magic.offset + bytes.len()) == Some(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_name_formats() {
        assert_eq!(
            ModelFormat::from_filename("Det.ONNX"),
            Some(ModelFormat::Onnx)
        );
        assert_eq!(
            ModelFormat::from_filename("w.pth"),
            Some(ModelFormat::Pytorch)
        );
        assert_eq!(
            ModelFormat::from_filename("a.plan"),
            Some(ModelFormat::Tensorrt)
        );
        assert_eq!(ModelFormat::from_filename("model.zip"), None);
        assert_eq!(ModelFormat::from_filename("onnx"), None);
    }

    #[test]
    fn names_round_trip() {
        for row in FORMATS {
            assert_eq!(ModelFormat::parse(row.format.as_str()), Some(row.format));
        }
    }

    #[test]
    fn sniff_checks_the_signature_where_there_is_one() {
        assert!(ModelFormat::Tflite.sniff(b"\x1c\0\0\0TFL3"));
        assert!(!ModelFormat::Tflite.sniff(b"\x1c\0\0\0"));
        assert!(ModelFormat::Pytorch.sniff(b"\x80\x02"));
        assert!(!ModelFormat::Dxmodel.sniff(b"\x80\x02"));
        assert!(ModelFormat::Tensorrt.sniff(b""));
    }
}
