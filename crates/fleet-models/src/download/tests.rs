use super::*;

const SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn sha256_path_parameter_is_an_allowlist() {
    assert_eq!(
        ModelSha256::parse(SHA256).map(|sha256| sha256.as_str().to_owned()),
        Some(SHA256.to_owned()),
        "64 lowercase hex characters name a model"
    );

    let one_off_hex = format!("{}g", &SHA256[..63]);
    let one_non_ascii = format!("{}é", &SHA256[..63]);
    let arabic_digits = "٠".repeat(64);
    let refused = [
        String::new(),
        SHA256.to_uppercase(),
        format!("{}A", &SHA256[..63]),
        SHA256[..63].to_owned(),
        format!("{SHA256}0"),
        one_off_hex,
        one_non_ascii,
        arabic_digits,
        "../../gcs.db".to_owned(),
        "..%2F..%2Fgcs.db".to_owned(),
        "..\\gcs-secrets.json".to_owned(),
        "%2e%2e".to_owned(),
        "..".to_owned(),
        ".".to_owned(),
        "CON".to_owned(),
        "aux.onnx".to_owned(),
        format!("{SHA256}:stream"),
        format!("{SHA256}::$DATA"),
        format!("{SHA256}\0"),
        format!("{SHA256}%00"),
        format!("{SHA256}\n"),
        format!(" {SHA256}"),
        format!("{SHA256} "),
        format!("{SHA256}/"),
        format!("../{}", &SHA256[..61]),
    ];
    for text in &refused {
        assert_eq!(
            ModelSha256::parse(text),
            None,
            "{text:?} is not 64 characters of [0-9a-f]"
        );
    }
}

/// The parts of `attachment; filename="<fallback>"; filename*=UTF-8''<encoded>`.
fn disposition_parts(value: &str) -> (&str, &str) {
    let rest = value
        .strip_prefix("attachment; filename=\"")
        .unwrap_or_else(|| panic!("{value:?} starts with the attachment and filename"));
    rest.split_once("\"; filename*=UTF-8''")
        .unwrap_or_else(|| panic!("{value:?} carries filename* after the fallback"))
}

fn is_attr_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte)
}

/// Decodes RFC 8187 `value-chars`, refusing anything outside `attr-char` and `%XX`.
fn percent_decode(encoded: &str) -> Vec<u8> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = encoded
                .get(at + 1..at + 3)
                .unwrap_or_else(|| panic!("{encoded:?}: % is followed by two hex digits"));
            out.push(
                u8::from_str_radix(hex, 16)
                    .unwrap_or_else(|_| panic!("{encoded:?}: %{hex} is a hex escape")),
            );
            at += 3;
        } else {
            assert!(
                is_attr_char(bytes[at]),
                "{encoded:?}: {:?} is an RFC 8187 attr-char",
                bytes[at] as char
            );
            out.push(bytes[at]);
            at += 1;
        }
    }
    out
}

#[test]
fn content_disposition_is_built_from_an_allowlist() {
    let cases = [
        ("det-1.onnx", ModelFormat::Onnx, "det-1.onnx"),
        (
            "(v2)+final_x.dxmodel",
            ModelFormat::Dxmodel,
            "(v2)+final_x.dxmodel",
        ),
        ("한글 모델.onnx", ModelFormat::Onnx, "__ __.onnx"),
        ("a b\"c\\d;e%f.onnx", ModelFormat::Onnx, "a b_c_d_e_f.onnx"),
        ("..hidden.onnx", ModelFormat::Onnx, "..hidden.onnx"),
        (
            "a\r\nSet-Cookie: x=1.onnx",
            ModelFormat::Onnx,
            "a__Set-Cookie_ x_1.onnx",
        ),
        ("....", ModelFormat::Onnx, "model.onnx"),
        (".", ModelFormat::Dxmodel, "model.dxmodel"),
        ("", ModelFormat::Dxmodel, "model.dxmodel"),
    ];
    for (filename, format, fallback) in cases {
        let value = content_disposition(filename, format);
        assert!(
            value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)),
            "{filename:?}: {value:?} holds only visible ASCII and spaces"
        );
        let (got_fallback, encoded) = disposition_parts(&value);
        assert_eq!(got_fallback, fallback, "{filename:?}: the ASCII fallback");
        assert!(
            got_fallback
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._+()- ".contains(&byte)),
            "{filename:?}: the fallback {got_fallback:?} holds only allowlisted bytes"
        );
        if !filename.is_empty() {
            assert_eq!(
                percent_decode(encoded),
                filename.as_bytes(),
                "{filename:?}: filename* carries the UTF-8 name, percent-encoded"
            );
        }
    }
}
