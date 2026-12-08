use serde_json::json;
use simi_wire::strict_text::{StrictJsonError, parse, parse_object, parse_object_capped};
use simi_wire::to_canonical;

#[test]
fn integers_python_keeps_exact_are_refused_rather_than_rounded() {
    // Python reads the first of each pair as an int and the second as a float, so the drone hashes
    // them differently. serde_json alone would read both as one f64 and hash them the same.
    for (refused, accepted, canonical) in [
        (
            "18446744073709551616",
            "1.8446744073709552e19",
            "1.8446744073709552e+19",
        ),
        (
            "-9223372036854775809",
            "-9.223372036854776e18",
            "-9.223372036854776e+18",
        ),
    ] {
        assert_eq!(
            parse(refused.as_bytes()),
            Err(StrictJsonError::IntegerOutOfRange(refused.to_owned()))
        );
        let value = parse(accepted.as_bytes()).expect(accepted);
        assert_eq!(to_canonical(&value).as_deref(), Ok(canonical));
    }
    assert_eq!(
        parse(b"{\"a\":[1,-0]}"),
        Err(StrictJsonError::NegativeZeroInteger)
    );

    // The edges of 64 bits, -0.0, and 0 read exactly and canonicalize as Python writes them.
    let value = parse(b"[18446744073709551615,-9223372036854775808,-0.0,0,-1e5]").expect("edges");
    assert_eq!(
        to_canonical(&value).as_deref(),
        Ok("[18446744073709551615,-9223372036854775808,-0.0,0,-100000.0]")
    );
}

#[test]
fn number_like_text_inside_strings_is_left_alone() {
    let text = br#"{"a":"-0 18446744073709551616","b":"\"-0","c\\":-1}"#;
    assert_eq!(
        parse(text),
        Ok(json!({"a": "-0 18446744073709551616", "b": "\"-0", "c\\": -1}))
    );
}

#[test]
fn a_key_twice_in_one_object_is_refused() {
    assert_eq!(
        parse(br#"{"a":1,"a":2}"#),
        Err(StrictJsonError::DuplicateKey("a".to_owned()))
    );
    assert_eq!(
        parse(br#"[{"a":1},{"a":{"b":1,"b":2}}]"#),
        Err(StrictJsonError::DuplicateKey("b".to_owned()))
    );
    assert!(parse(br#"[{"a":1},{"a":2}]"#).is_ok());
}

#[test]
fn what_python_json_loads_refuses_is_refused() {
    for refused in [
        &b"\xef\xbb\xbf{}"[..],
        b"NaN",
        b"[Infinity]",
        b"1e400",
        b"{} {}",
        b"{\"a\":1,}",
        b"\"\xff\"",
    ] {
        assert!(
            matches!(parse(refused), Err(StrictJsonError::Syntax(_))),
            "{}",
            String::from_utf8_lossy(refused)
        );
    }
    assert!(matches!(
        parse_object(b"[]"),
        Err(StrictJsonError::Syntax(_))
    ));
    assert_eq!(parse_object(b" {} "), Ok(serde_json::Map::new()));
}

#[test]
fn the_value_cap_counts_every_value_and_stops_at_the_first_past_it() {
    // The object, the array, and three numbers.
    let text = br#"{"a":[1,2,3]}"#;
    assert!(parse_object_capped(text, 5).is_ok());
    assert_eq!(
        parse_object_capped(text, 4),
        Err(StrictJsonError::TooManyValues(4))
    );
    // It stops at the value past the cap, before the broken text after it.
    assert_eq!(
        parse_object_capped(br#"{"a":[1,2,3,4,5, oops"#, 4),
        Err(StrictJsonError::TooManyValues(4))
    );
}

#[test]
fn nesting_stops_at_depth_128() {
    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    assert!(parse(nested(127).as_bytes()).is_ok());
    assert!(matches!(
        parse(nested(128).as_bytes()),
        Err(StrictJsonError::Syntax(_))
    ));
}
