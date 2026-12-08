-- One row per distinct file. Times are Unix milliseconds. labels is a JSON
-- array, metadata the API's Metadata object or NULL.
CREATE TABLE models (
    sha256 TEXT PRIMARY KEY,
    format TEXT NOT NULL
        CHECK (format IN ('onnx', 'pytorch', 'tensorrt', 'tflite', 'openvino_blob', 'dxmodel')),
    size INTEGER NOT NULL,
    filename TEXT NOT NULL,
    name TEXT,
    version TEXT,
    labels TEXT NOT NULL,
    notes TEXT,
    metadata TEXT,
    uploaded_by TEXT NOT NULL,
    uploaded_at INTEGER NOT NULL
) STRICT;
