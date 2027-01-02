//! Serde helpers for flexible deserialization.
//!
//! When the `tracing` feature is enabled, this module also logs warnings for any
//! unknown fields encountered during deserialization, helping detect API changes.

#[cfg(any(
    feature = "bridge",
    feature = "clob",
    feature = "data",
    feature = "gamma",
))]
use serde::de::DeserializeOwned;
#[cfg(all(
    feature = "tracing",
    any(
        feature = "bridge",
        feature = "clob",
        feature = "data",
        feature = "gamma",
    )
))]
use serde_json::Value;

/// A `serde_as` type that deserializes strings or integers as `String`.
///
/// Use with `#[serde_as(as = "StringFromAny")]` for `String` fields
/// or `#[serde_as(as = "Option<StringFromAny>")]` for `Option<String>`.
#[cfg(any(feature = "clob", feature = "gamma"))]
pub struct StringFromAny;

#[cfg(any(feature = "clob", feature = "gamma"))]
impl<'de> serde_with::DeserializeAs<'de, String> for StringFromAny {
    fn deserialize_as<D>(deserializer: D) -> std::result::Result<String, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use std::fmt;

        use serde::de::{self, Visitor};

        struct StringOrNumberVisitor;

        impl Visitor<'_> for StringOrNumberVisitor {
            type Value = String;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("string or integer")
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(v.to_owned())
            }

            fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(v)
            }

            fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(v.to_string())
            }

            fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(v.to_string())
            }
        }

        deserializer.deserialize_any(StringOrNumberVisitor)
    }
}

#[cfg(any(feature = "clob", feature = "gamma"))]
impl serde_with::SerializeAs<String> for StringFromAny {
    fn serialize_as<S>(source: &String, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(source)
    }
}

/// Strip leading and trailing ASCII JSON whitespace (`' '`, `'\t'`, `'\n'`, `'\r'`).
#[cfg(any(
    feature = "bridge",
    feature = "clob",
    feature = "data",
    feature = "gamma",
))]
fn trim_json_whitespace(bytes: &[u8]) -> &[u8] {
    let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');
    let Some(start) = bytes.iter().position(|b| !is_ws(*b)) else {
        return &[];
    };
    let end = bytes
        .iter()
        .rposition(|b| !is_ws(*b))
        .map_or(start, |idx| idx + 1);
    bytes.get(start..end).unwrap_or(&[])
}

/// Deserialize JSON bytes with unknown field warnings when the `tracing` feature is enabled.
///
/// Streams directly from the raw response bytes without building an intermediate
/// `serde_json::Value` DOM tree or cloning it on the success path. JSON `null` payloads
/// return `Ok(None)`, while empty or whitespace-only payloads return a JSON EOF decode
/// error (matching the prior `serde_json` behavior). `serde_ignored` tracking and
/// `serde_json::Value` diagnostic re-parsing are gated behind `WARN`, while failure-path
/// logging is gated behind `ERROR` and raw payload formatting behind `TRACE`.
///
/// # Example
///
/// ```ignore
/// let raw = br#"{"known_field":"value","unknown_field":"extra"}"#;
/// let result: Option<MyType> = deserialize_with_warnings(raw)?;
/// // Logs: WARN Unknown field "unknown_field" with value "extra" in MyType
/// ```
#[cfg(all(
    feature = "tracing",
    any(
        feature = "bridge",
        feature = "clob",
        feature = "data",
        feature = "gamma"
    )
))]
pub fn deserialize_with_warnings<T: DeserializeOwned>(bytes: &[u8]) -> crate::Result<Option<T>> {
    use std::any::type_name;

    let trimmed = trim_json_whitespace(bytes);
    if trimmed == b"null" {
        return Ok(None);
    }

    if tracing::enabled!(tracing::Level::TRACE) {
        let raw = String::from_utf8_lossy(trimmed);
        tracing::trace!(
            type_name = %type_name::<T>(),
            json = %raw,
            "deserializing JSON"
        );
    }

    let mut de = serde_json::Deserializer::from_slice(trimmed);

    let result: T = if tracing::enabled!(tracing::Level::WARN) {
        let mut unknown_paths: Vec<String> = Vec::new();
        let value = serde_ignored::deserialize(&mut de, |path| {
            unknown_paths.push(path.to_string());
        })
        .inspect_err(|_err| {
            log_deserialization_error::<T>(trimmed);
        })?;
        de.end()?;

        if !unknown_paths.is_empty() {
            let type_name = type_name::<T>();
            let original: Option<Value> = serde_json::from_slice(trimmed).ok();
            for path in unknown_paths {
                let field_value = original.as_ref().and_then(|v| lookup_value(v, &path));
                let value_display = format_value(field_value);

                tracing::warn!(
                    type_name = %type_name,
                    field = %path,
                    value = %value_display,
                    "unknown field in API response"
                );
            }
        }

        value
    } else {
        let value = T::deserialize(&mut de).inspect_err(|_err| {
            log_deserialization_error::<T>(trimmed);
        })?;
        de.end()?;
        value
    };

    Ok(Some(result))
}

#[cfg(all(
    feature = "tracing",
    any(
        feature = "bridge",
        feature = "clob",
        feature = "data",
        feature = "gamma"
    )
))]
#[cold]
#[inline(never)]
fn log_deserialization_error<T: DeserializeOwned>(trimmed: &[u8]) {
    use std::any::type_name;

    if tracing::enabled!(tracing::Level::ERROR) {
        let jd = &mut serde_json::Deserializer::from_slice(trimmed);
        let path_result: Result<T, _> = serde_path_to_error::deserialize(jd);
        if let Err(path_err) = path_result {
            let path = path_err.path().to_string();
            let inner_error = path_err.inner();
            let original: Option<Value> = serde_json::from_slice(trimmed).ok();
            let value_at_path = original.as_ref().and_then(|v| lookup_value(v, &path));
            let value_display = format_value(value_at_path);

            tracing::error!(
                type_name = %type_name::<T>(),
                path = %path,
                value = %value_display,
                error = %inner_error,
                "deserialization failed"
            );
        }
    }
}

/// Direct streaming deserialization from JSON bytes when tracing is disabled.
///
/// Avoids constructing an intermediate `serde_json::Value` DOM tree. JSON `null`
/// payloads return `Ok(None)`, while empty or whitespace-only payloads return a JSON
/// EOF decode error.
#[cfg(all(
    not(feature = "tracing"),
    any(
        feature = "bridge",
        feature = "clob",
        feature = "data",
        feature = "gamma"
    )
))]
pub fn deserialize_with_warnings<T: DeserializeOwned>(bytes: &[u8]) -> crate::Result<Option<T>> {
    let trimmed = trim_json_whitespace(bytes);
    if trimmed == b"null" {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(trimmed)?))
}

/// Look up a value in a JSON structure by path.
///
/// Handles paths from both `serde_ignored` and `serde_path_to_error`:
/// - `?` for Option wrappers (skipped, as JSON has no Option representation)
/// - Numeric indices for arrays: `items.0` or `items[0]`
/// - Field names for objects: `foo.bar` or `foo.bar[0].baz`
///
/// Returns `None` if the path doesn't exist or traverses a non-container value.
#[cfg(all(
    feature = "tracing",
    any(
        feature = "bridge",
        feature = "clob",
        feature = "data",
        feature = "gamma",
    )
))]
fn lookup_value<'value>(value: &'value Value, path: &str) -> Option<&'value Value> {
    if path.is_empty() {
        return Some(value);
    }

    let mut current = value;

    // Parse path segments, handling both dot notation and bracket notation
    // e.g., "data[15].condition_id" -> ["data", "15", "condition_id"]
    let segments = parse_path_segments(path);

    for segment in segments {
        if segment.is_empty() || segment == "?" {
            continue;
        }

        match current {
            Value::Object(map) => {
                current = map.get(&segment)?;
            }
            Value::Array(arr) => {
                let index: usize = segment.parse().ok()?;
                current = arr.get(index)?;
            }
            _ => return None,
        }
    }

    Some(current)
}

/// Parse a path string into segments, handling both dot and bracket notation.
///
/// Examples:
/// - `"foo.bar"` -> `["foo", "bar"]`
/// - `"data[15].condition_id"` -> `["data", "15", "condition_id"]`
/// - `"items[0][1].value"` -> `["items", "0", "1", "value"]`
#[cfg(all(
    feature = "tracing",
    any(
        feature = "bridge",
        feature = "clob",
        feature = "data",
        feature = "gamma",
    )
))]
fn parse_path_segments(path: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();

    let mut chars = path.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '.' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
            }
            '[' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                // Collect until closing bracket
                for inner in chars.by_ref() {
                    if inner == ']' {
                        break;
                    }
                    current.push(inner);
                }
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
            }
            ']' => {
                // Shouldn't happen if well-formed, but handle gracefully
            }
            _ => {
                current.push(ch);
            }
        }
    }

    if !current.is_empty() {
        segments.push(current);
    }

    segments
}

/// Format a JSON value for logging.
#[cfg(all(
    feature = "tracing",
    any(
        feature = "bridge",
        feature = "clob",
        feature = "data",
        feature = "gamma",
    )
))]
fn format_value(value: Option<&Value>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "<unable to retrieve>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    // Imports for tracing-gated tests in the outer module
    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    use serde_json::Value;

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    use super::{format_value, lookup_value};

    // ========== deserialize_with_warnings tests ==========
    #[cfg(any(
        feature = "bridge",
        feature = "clob",
        feature = "data",
        feature = "gamma"
    ))]
    mod deserialize_with_warnings_tests {
        use serde::Deserialize;

        use super::super::deserialize_with_warnings;

        #[derive(Debug, Deserialize, PartialEq)]
        struct TestStruct {
            known_field: String,
            #[serde(default)]
            optional_field: Option<i32>,
        }

        #[test]
        fn deserialize_known_fields_only() {
            let bytes = br#"{"known_field":"value","optional_field":42}"#;

            let result: Option<TestStruct> =
                deserialize_with_warnings(bytes).expect("deserialization failed");
            assert_eq!(
                result,
                Some(TestStruct {
                    known_field: "value".to_owned(),
                    optional_field: Some(42),
                })
            );
        }

        #[test]
        fn deserialize_null_returns_none() {
            for raw in [b"null".as_slice(), b"  null\r\n"] {
                let result: Option<TestStruct> =
                    deserialize_with_warnings(raw).expect("null should return Ok(None)");
                assert!(
                    result.is_none(),
                    "Expected None for payload {:?}",
                    String::from_utf8_lossy(raw)
                );
            }
        }

        #[test]
        fn deserialize_empty_and_whitespace_return_err() {
            for raw in [b"".as_slice(), b"   \n\t "] {
                let err = deserialize_with_warnings::<TestStruct>(raw)
                    .expect_err("empty/whitespace should fail with JSON EOF error");
                assert_eq!(err.kind(), crate::error::Kind::Internal);
                let json_err = err
                    .downcast_ref::<serde_json::Error>()
                    .expect("source should be serde_json::Error");
                assert!(
                    json_err.is_eof(),
                    "Expected JSON EOF error for {:?}, got: {json_err}",
                    String::from_utf8_lossy(raw)
                );
            }
        }

        #[test]
        fn deserialize_with_unknown_fields() {
            let bytes = br#"{"known_field":"value","unknown_field":"extra","another_unknown":123}"#;

            // Should succeed - extra fields are logged but not an error
            let result: Option<TestStruct> =
                deserialize_with_warnings(bytes).expect("deserialization failed");
            assert_eq!(
                result,
                Some(TestStruct {
                    known_field: "value".to_owned(),
                    optional_field: None,
                })
            );
        }

        #[test]
        fn deserialize_missing_required_field_fails() {
            let bytes = br#"{"optional_field":42}"#;

            let result: crate::Result<Option<TestStruct>> = deserialize_with_warnings(bytes);
            result.unwrap_err();
        }

        #[test]
        fn deserialize_array() {
            let bytes = b"[1, 2, 3]";

            let result: Option<Vec<i32>> =
                deserialize_with_warnings(bytes).expect("deserialization failed");
            assert_eq!(result, Some(vec![1, 2, 3]));
        }

        #[derive(Debug, Deserialize, PartialEq)]
        struct NestedStruct {
            outer: String,
            inner: InnerStruct,
        }

        #[derive(Debug, Deserialize, PartialEq)]
        struct InnerStruct {
            value: i32,
        }

        #[test]
        fn deserialize_nested_unknown_fields() {
            let bytes = br#"{"outer":"test","inner":{"value":42,"nested_unknown":"surprise"}}"#;

            let result: Option<NestedStruct> =
                deserialize_with_warnings(bytes).expect("deserialization failed");
            assert_eq!(
                result,
                Some(NestedStruct {
                    outer: "test".to_owned(),
                    inner: InnerStruct { value: 42 },
                })
            );
        }

        #[cfg(feature = "tracing")]
        fn capture_tracing_output<F: FnOnce()>(max_level: tracing::Level, f: F) -> String {
            use std::sync::{Arc, Mutex};

            #[derive(Clone)]
            struct CaptureMaker(Arc<Mutex<Vec<String>>>);
            struct CaptureWriter(Arc<Mutex<Vec<String>>>);

            impl std::io::Write for CaptureWriter {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    if let Ok(s) = std::str::from_utf8(buf) {
                        self.0.lock().expect("lock").push(s.to_owned());
                    }
                    Ok(buf.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }

            impl<'writer> tracing_subscriber::fmt::MakeWriter<'writer> for CaptureMaker {
                type Writer = CaptureWriter;
                fn make_writer(&'writer self) -> Self::Writer {
                    CaptureWriter(Arc::clone(&self.0))
                }
            }

            let captured = Arc::new(Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(max_level)
                .with_ansi(false)
                .with_writer(CaptureMaker(Arc::clone(&captured)))
                .finish();

            tracing::subscriber::with_default(subscriber, f);

            let output = captured.lock().expect("lock");
            output.join("")
        }

        /// Test that verifies warnings are actually emitted for unknown fields.
        /// This test captures tracing output to prove the feature works.
        #[cfg(feature = "tracing")]
        #[test]
        fn warning_is_emitted_for_unknown_fields() {
            let all_output = capture_tracing_output(tracing::Level::TRACE, || {
                let bytes = br#"{"known_field":"value","secret_new_field":"surprise!","another_unknown":42}"#;

                let result: Option<TestStruct> =
                    deserialize_with_warnings(bytes).expect("deserialization should succeed");
                assert_eq!(
                    result,
                    Some(TestStruct {
                        known_field: "value".to_owned(),
                        optional_field: None,
                    })
                );
            });

            assert!(
                all_output.contains("unknown field"),
                "Expected 'unknown field' in output, got: {all_output}"
            );
            assert!(
                all_output.contains("secret_new_field"),
                "Expected 'secret_new_field' in output, got: {all_output}"
            );
        }

        #[cfg(feature = "tracing")]
        #[test]
        fn error_path_is_emitted_on_deserialization_failure() {
            let all_output = capture_tracing_output(tracing::Level::TRACE, || {
                let bytes = br#"{"known_field":"value","optional_field":"not_an_int"}"#;
                deserialize_with_warnings::<TestStruct>(bytes).unwrap_err();
            });

            assert!(
                all_output.contains("deserialization failed"),
                "Expected failure log in output, got: {all_output}"
            );
            assert!(
                all_output.contains("optional_field"),
                "Expected failing field path in output, got: {all_output}"
            );
        }

        #[cfg(feature = "tracing")]
        #[test]
        fn warning_fallback_respects_tracing_level_filter() {
            let all_output = capture_tracing_output(tracing::Level::ERROR, || {
                let bytes = br#"{"known_field":"value","ignored_extra":"x"}"#;
                let result: Option<TestStruct> =
                    deserialize_with_warnings(bytes).expect("deserialization should succeed");
                assert_eq!(
                    result,
                    Some(TestStruct {
                        known_field: "value".to_owned(),
                        optional_field: None,
                    })
                );
            });

            assert!(
                all_output.is_empty(),
                "WARN disabled should not emit unknown field warnings, got: {all_output}"
            );
        }

        #[cfg(feature = "tracing")]
        #[test]
        fn error_path_is_emitted_when_warn_disabled() {
            let all_output = capture_tracing_output(tracing::Level::ERROR, || {
                let bytes = br#"{"known_field":"value","optional_field":"not_an_int"}"#;
                deserialize_with_warnings::<TestStruct>(bytes).unwrap_err();
            });

            assert!(
                all_output.contains("deserialization failed"),
                "Expected failure log when WARN is disabled, got: {all_output}"
            );
            assert!(
                all_output.contains("optional_field"),
                "Expected failing field path when WARN is disabled, got: {all_output}"
            );
        }

        #[test]
        fn deserialize_rejects_trailing_bytes() {
            let bytes = br#"{"known_field":"value"} trailing"#;
            let err = deserialize_with_warnings::<TestStruct>(bytes).unwrap_err();
            assert_eq!(err.kind(), crate::error::Kind::Internal);

            #[cfg(feature = "tracing")]
            {
                let _warn_err = capture_tracing_output(tracing::Level::WARN, || {
                    let err = deserialize_with_warnings::<TestStruct>(bytes).unwrap_err();
                    assert_eq!(err.kind(), crate::error::Kind::Internal);
                });
            }
        }
    }

    // ========== StringFromAny tests ==========
    #[cfg(any(feature = "clob", feature = "gamma"))]
    mod string_from_any_tests {
        use serde::Deserialize;

        use super::super::StringFromAny;

        #[derive(Debug, Deserialize, PartialEq, serde::Serialize)]
        struct StringFromAnyStruct {
            #[serde(with = "serde_with::As::<StringFromAny>")]
            id: String,
        }

        #[derive(Debug, Deserialize, PartialEq, serde::Serialize)]
        struct OptionalStringFromAny {
            #[serde(with = "serde_with::As::<Option<StringFromAny>>")]
            id: Option<String>,
        }

        #[test]
        fn string_from_any_deserialize_string() {
            let json = serde_json::json!({ "id": "hello" });
            let result: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, "hello");
        }

        #[test]
        fn string_from_any_deserialize_positive_integer() {
            let json = serde_json::json!({ "id": 12345 });
            let result: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, "12345");
        }

        #[test]
        fn string_from_any_deserialize_negative_integer() {
            let json = serde_json::json!({ "id": -42 });
            let result: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, "-42");
        }

        #[test]
        fn string_from_any_deserialize_zero() {
            let json = serde_json::json!({ "id": 0 });
            let result: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, "0");
        }

        #[test]
        fn string_from_any_deserialize_large_u64() {
            // Test u64 max value
            let json = serde_json::json!({ "id": u64::MAX });
            let result: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, u64::MAX.to_string());
        }

        #[test]
        fn string_from_any_deserialize_large_negative_i64() {
            // Test i64 min value
            let json = serde_json::json!({ "id": i64::MIN });
            let result: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, i64::MIN.to_string());
        }

        #[test]
        fn string_from_any_serialize_back_to_string() {
            let obj = StringFromAnyStruct {
                id: "12345".to_owned(),
            };
            let json = serde_json::to_value(&obj).expect("serialization failed");
            assert_eq!(json, serde_json::json!({ "id": "12345" }));
        }

        #[test]
        fn string_from_any_roundtrip_from_string() {
            let json = serde_json::json!({ "id": "hello" });
            let obj: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            let back = serde_json::to_value(&obj).expect("serialization failed");
            assert_eq!(back, serde_json::json!({ "id": "hello" }));
        }

        #[test]
        fn string_from_any_roundtrip_from_integer() {
            let json = serde_json::json!({ "id": 42 });
            let obj: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            // After roundtrip, integer becomes string
            let back = serde_json::to_value(&obj).expect("serialization failed");
            assert_eq!(back, serde_json::json!({ "id": "42" }));
        }

        #[test]
        fn string_from_any_option_some_string() {
            let json = serde_json::json!({ "id": "hello" });
            let result: OptionalStringFromAny =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, Some("hello".to_owned()));
        }

        #[test]
        fn string_from_any_option_some_integer() {
            let json = serde_json::json!({ "id": 123 });
            let result: OptionalStringFromAny =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, Some("123".to_owned()));
        }

        #[test]
        fn string_from_any_option_none() {
            let json = serde_json::json!({ "id": null });
            let result: OptionalStringFromAny =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, None);
        }

        #[test]
        fn string_from_any_option_serialize_some() {
            let obj = OptionalStringFromAny {
                id: Some("test".to_owned()),
            };
            let json = serde_json::to_value(&obj).expect("serialization failed");
            assert_eq!(json, serde_json::json!({ "id": "test" }));
        }

        #[test]
        fn string_from_any_option_serialize_none() {
            let obj = OptionalStringFromAny { id: None };
            let json = serde_json::to_value(&obj).expect("serialization failed");
            assert_eq!(json, serde_json::json!({ "id": null }));
        }

        #[test]
        fn string_from_any_empty_string() {
            let json = serde_json::json!({ "id": "" });
            let result: StringFromAnyStruct =
                serde_json::from_value(json).expect("deserialization failed");
            assert_eq!(result.id, "");
        }
    }

    // ========== lookup_value tests ==========

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_simple_path() {
        let json = serde_json::json!({
            "foo": "bar"
        });

        let result = lookup_value(&json, "foo");
        assert_eq!(result, Some(&Value::String("bar".to_owned())));
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_nested_path() {
        let json = serde_json::json!({
            "outer": {
                "inner": "value"
            }
        });

        let result = lookup_value(&json, "outer.inner");
        assert_eq!(result, Some(&Value::String("value".to_owned())));
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_array_index() {
        let json = serde_json::json!({
            "items": ["a", "b", "c"]
        });

        let result = lookup_value(&json, "items.1");
        assert_eq!(result, Some(&Value::String("b".to_owned())));
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_empty_path_returns_root() {
        let json = serde_json::json!({"foo": "bar"});
        let result = lookup_value(&json, "");
        assert_eq!(result, Some(&json));
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_consecutive_dots_handled() {
        let json = serde_json::json!({"foo": {"bar": "value"}});
        // Path "foo..bar" should skip the empty segment and find "foo.bar"
        let result = lookup_value(&json, "foo..bar");
        assert_eq!(result, Some(&Value::String("value".to_owned())));
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_leading_dot_handled() {
        let json = serde_json::json!({"foo": "bar"});
        // Path ".foo" should skip the leading empty segment
        let result = lookup_value(&json, ".foo");
        assert_eq!(result, Some(&Value::String("bar".to_owned())));
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_invalid_array_index_returns_none() {
        let json = serde_json::json!({"items": [1, 2, 3]});
        let result = lookup_value(&json, "items.abc");
        assert_eq!(result, None);
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_array_out_of_bounds_returns_none() {
        let json = serde_json::json!({"items": [1, 2, 3]});
        let result = lookup_value(&json, "items.100");
        assert_eq!(result, None);
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_through_primitive_returns_none() {
        let json = serde_json::json!({"foo": "bar"});
        // Can't traverse through a string
        let result = lookup_value(&json, "foo.baz");
        assert_eq!(result, None);
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn format_shows_full_string() {
        let long_string = "a".repeat(300);
        let value = Value::String(long_string.clone());

        let formatted = format_value(Some(&value));
        // Full JSON string with quotes
        assert_eq!(formatted, format!("\"{long_string}\""));
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn format_array_shows_full_json() {
        let value = serde_json::json!([1, 2, 3, 4, 5]);

        let formatted = format_value(Some(&value));
        assert_eq!(formatted, "[1,2,3,4,5]");
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn format_object_shows_full_json() {
        let value = serde_json::json!({"a": 1, "b": 2});

        let formatted = format_value(Some(&value));
        // JSON object serialization order may vary, check both keys present
        assert!(formatted.contains("\"a\":1"));
        assert!(formatted.contains("\"b\":2"));
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn format_none_shows_placeholder() {
        let formatted = format_value(None);
        assert_eq!(formatted, "<unable to retrieve>");
    }

    #[cfg(all(
        feature = "tracing",
        any(
            feature = "bridge",
            feature = "clob",
            feature = "data",
            feature = "gamma",
        )
    ))]
    #[test]
    fn lookup_option_marker_skipped() {
        // serde_ignored uses '?' for Option wrappers
        let json = serde_json::json!({"outer": {"inner": "value"}});
        // Path "?.outer.?.inner" should skip ? markers
        let result = lookup_value(&json, "?.outer.?.inner");
        assert_eq!(result, Some(&Value::String("value".to_owned())));
    }
}
