//! Pure CBOR decoder for the `QuestieDB` Forever payloads.
//!
//! Reproduces the Python importer's `decode_cbor` in `importer/src/wowmap_import/npcs.py` item for item: the same major
//! types, the same additional-information rules, the same handling of truncated input (byte and text slices are clamped
//! to the buffer, fixed-size reads fail), and the same trailing-data rule (only the first item is decoded). Major type 6
//! (tags), simple values other than `false`, `true`, `null` and `undefined`, and indefinite lengths are rejected, as the
//! Python decoder rejects them. Half-, single- and double-precision floats decode to `Python float`.
//!
//! The helpers [`CborValue::py_str`], [`CborValue::py_repr`] and [`CborValue::is_truthy`] give the Python `str()`,
//! `repr()` and truth value of a decoded item, because the importer applies `str()` and `or` to decoded fields.

use std::fmt::Write as _;

use crate::error::{Result, format_error};

/// Deepest nesting of arrays and maps accepted by [`decode_cbor`].
///
/// The Python decoder stops at its recursion limit (about 1000 frames); the exact depth at which it fails is not
/// reproduced, only the failure itself.
const MAX_DEPTH: usize = 990;

/// A decoded CBOR data item, with the Python type the importer's decoder would produce for it.
#[derive(Debug, Clone, PartialEq)]
pub enum CborValue {
    /// An unsigned integer (major type 0) or a negative integer (major type 1). Python `int`.
    Int(i128),
    /// A byte string (major type 2). Python `bytes`.
    Bytes(Vec<u8>),
    /// A UTF-8 text string (major type 3). Python `str`.
    Text(String),
    /// An array (major type 4). Python `list`.
    Array(Vec<CborValue>),
    /// A map (major type 5) in first-insertion order. A repeated key keeps its position and takes the later value, as a
    /// Python `dict` does. Python `dict`.
    Map(Vec<(CborValue, CborValue)>),
    /// A half, single or double precision float (simple values 25, 26 and 27). Python `float`.
    Float(f64),
    /// `false` (simple value 20) or `true` (simple value 21). Python `bool`.
    Bool(bool),
    /// `null` (simple value 22) or `undefined` (simple value 23). Python `None`.
    Null,
}

impl CborValue {
    /// Python truth value of the item: zero, empty containers, `false`, `None` and `0.0` are false, everything else is
    /// true (`NaN` included).
    ///
    /// # Returns
    ///
    /// `true` when Python would treat the value as truthy in an `or` or an `if`.
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Int(value) => *value != 0,
            Self::Bytes(bytes) => !bytes.is_empty(),
            Self::Text(text) => !text.is_empty(),
            Self::Array(items) => !items.is_empty(),
            Self::Map(entries) => !entries.is_empty(),
            Self::Float(value) => *value != 0.0,
            Self::Bool(value) => *value,
            Self::Null => false,
        }
    }

    /// Python `str()` of the item: a text string is returned unchanged, every other type gives its `repr()`.
    ///
    /// # Returns
    ///
    /// The text the Python importer would store.
    #[must_use]
    pub fn py_str(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            other => other.py_repr(),
        }
    }

    /// Python `repr()` of the item, including the quoting of strings and bytes and the nested `list` and `dict` forms.
    ///
    /// # Returns
    ///
    /// The representation text.
    pub fn py_repr(&self) -> String {
        match self {
            Self::Int(value) => value.to_string(),
            Self::Bytes(bytes) => py_repr_bytes(bytes),
            Self::Text(text) => py_repr_str(text),
            Self::Array(items) => {
                let inner: Vec<String> = items.iter().map(Self::py_repr).collect();
                format!("[{}]", inner.join(", "))
            }
            Self::Map(entries) => {
                let inner: Vec<String> = entries
                    .iter()
                    .map(|(key, value)| format!("{}: {}", key.py_repr(), value.py_repr()))
                    .collect();
                format!("{{{}}}", inner.join(", "))
            }
            Self::Float(value) => py_float_repr(*value),
            Self::Bool(true) => "True".to_owned(),
            Self::Bool(false) => "False".to_owned(),
            Self::Null => "None".to_owned(),
        }
    }

    /// Python type name of the item, used in error messages.
    ///
    /// # Returns
    ///
    /// The name, for example `list` or `dict`.
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Int(_) => "int",
            Self::Bytes(_) => "bytes",
            Self::Text(_) => "str",
            Self::Array(_) => "list",
            Self::Map(_) => "dict",
            Self::Float(_) => "float",
            Self::Bool(_) => "bool",
            Self::Null => "NoneType",
        }
    }
}

/// Decodes the first CBOR data item of a byte payload into Python-equivalent values.
///
/// Bytes after the first item are ignored, as in the Python decoder.
///
/// # Arguments
///
/// * `data` - Raw CBOR bytes.
///
/// # Returns
///
/// The decoded item.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the payload is truncated, uses an unsupported major type, additional
/// information or simple value, contains invalid UTF-8 in a text string, or uses a map key that Python cannot hash (an
/// array or a map).
pub fn decode_cbor(data: &[u8]) -> Result<CborValue> {
    decode_item(data, 0, 0).map(|(value, _)| value)
}

/// Decodes one item starting at `offset` and returns it with the offset just after it.
///
/// # Arguments
///
/// * `data` - Raw CBOR bytes.
/// * `offset` - Byte offset of the item's initial byte.
/// * `depth` - Current nesting depth, checked against [`MAX_DEPTH`].
///
/// # Returns
///
/// The item and the offset after it. The offset can point past the end of `data` when a byte or text string was
/// truncated, as the Python decoder's offset does.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] for the same cases as [`decode_cbor`], and when nesting exceeds
/// [`MAX_DEPTH`].
fn decode_item(data: &[u8], offset: usize, depth: usize) -> Result<(CborValue, usize)> {
    if depth > MAX_DEPTH {
        return Err(format_error("CBOR nesting is too deep"));
    }
    if offset >= data.len() {
        return Err(format_error("Unexpected end of CBOR payload"));
    }
    let initial = data[offset];
    let offset = offset + 1;
    let major = initial >> 5;
    let add_info = initial & 0x1F;

    match major {
        0 => {
            let (value, next) = read_argument(data, offset, add_info)?;
            Ok((CborValue::Int(i128::from(value)), next))
        }
        1 => {
            let (value, next) = read_argument(data, offset, add_info)?;
            Ok((CborValue::Int(-1 - i128::from(value)), next))
        }
        2 => {
            let (length, next) = read_argument(data, offset, add_info)?;
            let (slice, end) = take_clamped(data, next, length);
            Ok((CborValue::Bytes(slice.to_vec()), end))
        }
        3 => {
            let (length, next) = read_argument(data, offset, add_info)?;
            let (slice, end) = take_clamped(data, next, length);
            let text = std::str::from_utf8(slice).map_err(|error| {
                format_error(format!("invalid UTF-8 in CBOR text string: {error}"))
            })?;
            Ok((CborValue::Text(text.to_owned()), end))
        }
        4 => {
            let (length, mut next) = read_argument(data, offset, add_info)?;
            let mut items = Vec::new();
            for _ in 0..length {
                let (item, after) = decode_item(data, next, depth + 1)?;
                items.push(item);
                next = after;
            }
            Ok((CborValue::Array(items), next))
        }
        5 => {
            let (length, mut next) = read_argument(data, offset, add_info)?;
            let mut entries: Vec<(CborValue, CborValue)> = Vec::new();
            for _ in 0..length {
                let (key, after_key) = decode_item(data, next, depth + 1)?;
                let (value, after_value) = decode_item(data, after_key, depth + 1)?;
                next = after_value;
                if matches!(key, CborValue::Array(_) | CborValue::Map(_)) {
                    return Err(format_error(format!(
                        "unhashable CBOR map key of type {}",
                        key.type_name()
                    )));
                }
                let position = entries
                    .iter()
                    .position(|(existing, _)| py_key_equal(existing, &key));
                match position {
                    Some(index) => entries[index].1 = value,
                    None => entries.push((key, value)),
                }
            }
            Ok((CborValue::Map(entries), next))
        }
        7 => match add_info {
            20 => Ok((CborValue::Bool(false), offset)),
            21 => Ok((CborValue::Bool(true), offset)),
            22 | 23 => Ok((CborValue::Null, offset)),
            25 => {
                let bytes = take_exact::<2>(data, offset)?;
                Ok((
                    CborValue::Float(f64::from(half::f16::from_bits(u16::from_be_bytes(bytes)))),
                    offset + 2,
                ))
            }
            26 => {
                let bytes = take_exact::<4>(data, offset)?;
                Ok((
                    CborValue::Float(f64::from(f32::from_be_bytes(bytes))),
                    offset + 4,
                ))
            }
            27 => {
                let bytes = take_exact::<8>(data, offset)?;
                Ok((CborValue::Float(f64::from_be_bytes(bytes)), offset + 8))
            }
            _ => Err(format_error(format!(
                "Unsupported CBOR major={major} add_info={add_info}"
            ))),
        },
        _ => Err(format_error(format!(
            "Unsupported CBOR major={major} add_info={add_info}"
        ))),
    }
}

/// Reads the argument of an item: the value in the initial byte, or the 1, 2, 4 or 8 bytes after it.
///
/// # Arguments
///
/// * `data` - Raw CBOR bytes.
/// * `offset` - Byte offset just after the initial byte.
/// * `add_info` - The low five bits of the initial byte.
///
/// # Returns
///
/// The argument and the offset just after it.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the argument is truncated or `add_info` is 28 to 31.
fn read_argument(data: &[u8], offset: usize, add_info: u8) -> Result<(u64, usize)> {
    match add_info {
        value @ 0..=23 => Ok((u64::from(value), offset)),
        24 => Ok((u64::from(take_exact::<1>(data, offset)?[0]), offset + 1)),
        25 => Ok((
            u64::from(u16::from_be_bytes(take_exact::<2>(data, offset)?)),
            offset + 2,
        )),
        26 => Ok((
            u64::from(u32::from_be_bytes(take_exact::<4>(data, offset)?)),
            offset + 4,
        )),
        27 => Ok((
            u64::from_be_bytes(take_exact::<8>(data, offset)?),
            offset + 8,
        )),
        _ => Err(format_error(format!(
            "Unsupported CBOR integer additional info: {add_info}"
        ))),
    }
}

/// Takes `N` bytes at `offset`, failing when fewer are available.
///
/// # Arguments
///
/// * `data` - Raw CBOR bytes.
/// * `offset` - Byte offset of the first byte.
///
/// # Returns
///
/// The bytes as an array.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when fewer than `N` bytes remain.
fn take_exact<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N]> {
    data.get(offset..)
        .and_then(|rest| rest.get(..N))
        .and_then(|bytes| <[u8; N]>::try_from(bytes).ok())
        .ok_or_else(|| format_error("Unexpected end of CBOR payload"))
}

/// Takes the byte string `data[start : start + length]`, clamped to the buffer as a Python slice is.
///
/// # Arguments
///
/// * `data` - Raw CBOR bytes.
/// * `start` - Byte offset of the string's first byte.
/// * `length` - Declared length of the string.
///
/// # Returns
///
/// The bytes that exist, and the unclamped end offset `start + length` (which the Python decoder keeps as its offset).
fn take_clamped(data: &[u8], start: usize, length: u64) -> (&[u8], usize) {
    let declared = usize::try_from(length).unwrap_or(usize::MAX);
    let end = start.saturating_add(declared);
    let start_clamped = start.min(data.len());
    let end_clamped = end.min(data.len());
    (&data[start_clamped..end_clamped], end)
}

/// Python `==` between two dictionary keys, as used to detect a repeated key.
///
/// # Arguments
///
/// * `left` - The key already in the map.
/// * `right` - The new key.
///
/// # Returns
///
/// `true` when Python would consider the keys equal. Numbers compare across `int`, `float` and `bool`; `NaN` never
/// equals anything.
#[allow(
    clippy::float_cmp,
    reason = "Python dict keys compare floats for exact IEEE-754 equality"
)]
fn py_key_equal(left: &CborValue, right: &CborValue) -> bool {
    match (left, right) {
        (CborValue::Int(a), CborValue::Int(b)) => a == b,
        (CborValue::Float(a), CborValue::Float(b)) => a == b,
        (CborValue::Bool(a), CborValue::Bool(b)) => a == b,
        (CborValue::Int(a), CborValue::Bool(b)) | (CborValue::Bool(b), CborValue::Int(a)) => {
            *a == i128::from(*b)
        }
        (CborValue::Int(a), CborValue::Float(b)) | (CborValue::Float(b), CborValue::Int(a)) => {
            float_equals_int(*b, *a)
        }
        (CborValue::Float(a), CborValue::Bool(b)) | (CborValue::Bool(b), CborValue::Float(a)) => {
            *a == if *b { 1.0 } else { 0.0 }
        }
        (CborValue::Bytes(a), CborValue::Bytes(b)) => a == b,
        (CborValue::Text(a), CborValue::Text(b)) => a == b,
        (CborValue::Null, CborValue::Null) => true,
        _ => false,
    }
}

/// Whether a float is exactly equal to an integer.
///
/// # Arguments
///
/// * `float` - The float operand.
/// * `int` - The integer operand.
///
/// # Returns
///
/// `true` when the float is finite, has no fraction and holds the same value as `int`.
#[allow(
    clippy::cast_possible_truncation,
    reason = "bounds check ensures float fits exactly in i128"
)]
fn float_equals_int(float: f64, int: i128) -> bool {
    if !float.is_finite() || float.fract() != 0.0 {
        return false;
    }
    // Every f64 with no fraction inside the i128 range converts exactly; the bounds below are the first values outside.
    let lower = -170_141_183_460_469_231_731_687_303_715_884_105_728.0_f64;
    let upper = 170_141_183_460_469_231_731_687_303_715_884_105_728.0_f64;
    float >= lower && float < upper && float as i128 == int
}

/// Python `repr()` of a `float`, with the `r` format rules: shortest round-trip digits, fixed notation for decimal
/// exponents from -4 to 15, scientific notation with a signed, two-digit exponent otherwise.
///
/// # Arguments
///
/// * `value` - The float.
///
/// # Returns
///
/// The representation, for example `1.5`, `1e+16` or `-0.0`.
fn py_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_owned();
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent_text) = match scientific.split_once('e') {
        Some(parts) => parts,
        None => (scientific.as_str(), "0"),
    };
    let exponent: i32 = exponent_text.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let decimal_point = exponent + 1;
    let digit_count = i32::try_from(digits.len()).unwrap_or(i32::MAX);

    let mut out = String::new();
    if mantissa.starts_with('-') {
        out.push('-');
    }
    if -4 < decimal_point && decimal_point <= 16 {
        if decimal_point <= 0 {
            out.push_str("0.");
            out.push_str(&"0".repeat(usize::try_from(-decimal_point).unwrap_or(0)));
            out.push_str(&digits);
        } else if decimal_point >= digit_count {
            out.push_str(&digits);
            out.push_str(&"0".repeat(usize::try_from(decimal_point - digit_count).unwrap_or(0)));
            out.push_str(".0");
        } else {
            let split = usize::try_from(decimal_point).unwrap_or(0);
            out.push_str(&digits[..split]);
            out.push('.');
            out.push_str(&digits[split..]);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        let _ = write!(out, "{:02}", exponent.unsigned_abs());
    }
    out
}

/// Python `repr()` of a `str`: single quotes unless the text holds a single quote and no double quote, with the
/// backslash, quote, tab, newline and carriage-return escapes and `\x`, `\u` or `\U` escapes for other non-printable
/// characters.
///
/// # Arguments
///
/// * `text` - The text.
///
/// # Returns
///
/// The quoted representation.
fn py_repr_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other if other == quote => {
                out.push('\\');
                out.push(other);
            }
            other if is_printable(other) => out.push(other),
            other if u32::from(other) < 0x100 => {
                let _ = write!(out, "\\x{:02x}", u32::from(other));
            }
            other if u32::from(other) < 0x1_0000 => {
                let _ = write!(out, "\\u{:04x}", u32::from(other));
            }
            other => {
                let _ = write!(out, "\\U{:08x}", u32::from(other));
            }
        }
    }
    out.push(quote);
    out
}

/// Python `repr()` of a `bytes` value: single quotes unless the value holds a single quote and no double quote, with
/// `\\`, the quote, `\t`, `\n`, `\r` and `\xhh` escapes for every byte outside printable ASCII.
///
/// # Arguments
///
/// * `bytes` - The byte string.
///
/// # Returns
///
/// The `b`-prefixed quoted representation.
fn py_repr_bytes(bytes: &[u8]) -> String {
    let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(bytes.len() + 3);
    out.push('b');
    out.push(quote);
    for &byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            other if char::from(other) == quote => {
                out.push('\\');
                out.push(char::from(other));
            }
            0x20..=0x7E => out.push(char::from(byte)),
            other => {
                let _ = write!(out, "\\x{other:02x}");
            }
        }
    }
    out.push(quote);
    out
}

/// Whether Python's `str.isprintable()` keeps a character, approximated with the Rust character properties: control
/// characters and whitespace other than the ASCII space are not printable. Format, private-use, surrogate and
/// unassigned characters are treated as printable.
///
/// # Arguments
///
/// * `character` - The character to test.
///
/// # Returns
///
/// `true` when the character is printed as itself inside a `repr`.
fn is_printable(character: char) -> bool {
    !(character.is_control() || character.is_whitespace() && character != ' ')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `0xF9 0x3C 0x00` is the half-precision encoding of `1.0`.
    #[test]
    fn half_precision_floats_decode() {
        assert_eq!(
            decode_cbor(&[0xF9, 0x3C, 0x00]).expect("half float"),
            CborValue::Float(1.0)
        );
    }

    /// Single and double precision floats keep decoding to the same value.
    #[test]
    fn single_and_double_precision_floats_decode() {
        assert_eq!(
            decode_cbor(&[0xFA, 0x3F, 0x80, 0x00, 0x00]).expect("float32"),
            CborValue::Float(1.0)
        );
        assert_eq!(
            decode_cbor(&[0xFB, 0x3F, 0xF0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]).expect("float64"),
            CborValue::Float(1.0)
        );
    }

    #[test]
    fn decode_cbor_covers_major_types_lengths_and_deduplicates_keys() {
        assert_eq!(decode_cbor(&[23]).expect("u5"), CborValue::Int(23));
        assert_eq!(decode_cbor(&[24, 42]).expect("u8"), CborValue::Int(42));
        assert_eq!(
            decode_cbor(&[25, 0x01, 0x00]).expect("u16"),
            CborValue::Int(256)
        );
        assert_eq!(
            decode_cbor(&[26, 0, 1, 0, 0]).expect("u32"),
            CborValue::Int(65_536)
        );
        assert_eq!(
            decode_cbor(&[27, 0, 0, 0, 0, 0, 0, 0, 7]).expect("u64"),
            CborValue::Int(7)
        );
        assert_eq!(decode_cbor(&[0x20]).expect("neg"), CborValue::Int(-1));
        assert_eq!(
            decode_cbor(&[0x45, b'h', b'i']).expect("clamped bytes"),
            CborValue::Bytes(b"hi".to_vec())
        );
        assert_eq!(
            decode_cbor(&[0x65, b'o', b'k']).expect("clamped text"),
            CborValue::Text("ok".to_owned())
        );
        assert_eq!(decode_cbor(&[0xF4]).expect("false"), CborValue::Bool(false));
        assert_eq!(decode_cbor(&[0xF5]).expect("true"), CborValue::Bool(true));
        assert_eq!(decode_cbor(&[0xF6]).expect("null"), CborValue::Null);
        assert_eq!(decode_cbor(&[0xF7]).expect("undefined"), CborValue::Null);

        // Map key deduplication follows Python equality: int 1 == bool True == float 1.0.
        let map_bytes = [0xA3, 1, 10, 0xF5, 20, 0xF9, 0x3C, 0x00, 0x18, 30];
        assert_eq!(
            decode_cbor(&map_bytes).expect("dedup map"),
            CborValue::Map(vec![(CborValue::Int(1), CborValue::Int(30))])
        );
        let nested = [0x82, 0xA1, 0x61, b'a', 0xF6, 0x41, b'z'];
        assert_eq!(
            decode_cbor(&nested).expect("nested"),
            CborValue::Array(vec![
                CborValue::Map(vec![(CborValue::Text("a".to_owned()), CborValue::Null)]),
                CborValue::Bytes(b"z".to_vec()),
            ])
        );
    }

    #[test]
    fn decode_cbor_rejects_invalid_inputs_and_excessive_depth() {
        assert!(decode_cbor(&[]).is_err());
        assert!(decode_cbor(&[0x62, 0xFF, 0xFF]).is_err());
        assert!(decode_cbor(&[0xA1, 0x80, 0x01]).is_err());
        assert!(decode_cbor(&[0xA1, 0xA0, 0x01]).is_err());
        assert!(decode_cbor(&[0xC0, 0x01]).is_err());
        assert!(decode_cbor(&[0xF8]).is_err());
        assert!(decode_cbor(&[0x1C]).is_err());
        assert!(decode_cbor(&[0x18]).is_err());
        let deep = vec![0x81; MAX_DEPTH + 2];
        let handle = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || decode_cbor(&deep))
            .expect("spawn depth thread");
        assert!(handle.join().expect("join").is_err());
    }

    #[test]
    fn python_truthy_str_and_repr_helpers_match_rules() {
        assert!(!CborValue::Int(0).is_truthy());
        assert!(CborValue::Int(1).is_truthy());
        assert!(!CborValue::Bytes(vec![]).is_truthy());
        assert!(!CborValue::Text(String::new()).is_truthy());
        assert!(!CborValue::Array(vec![]).is_truthy());
        assert!(!CborValue::Map(vec![]).is_truthy());
        assert!(!CborValue::Float(0.0).is_truthy());
        assert!(CborValue::Float(f64::NAN).is_truthy());
        assert!(!CborValue::Bool(false).is_truthy());
        assert!(!CborValue::Null.is_truthy());

        assert_eq!(CborValue::Text("raw".to_owned()).py_str(), "raw");
        assert_eq!(CborValue::Bool(true).py_str(), "True");
        assert_eq!(CborValue::Bool(false).py_str(), "False");
        assert_eq!(CborValue::Null.py_str(), "None");
        assert_eq!(
            CborValue::Text("a'b\t\n\r\\\x01\u{0085}\u{0100}".to_owned()).py_repr(),
            "\"a'b\\t\\n\\r\\\\\\x01\\x85\u{0100}\""
        );
        assert_eq!(
            CborValue::Bytes(b"x'y\t\n\r\\\xff".to_vec()).py_repr(),
            "b\"x'y\\t\\n\\r\\\\\\xff\""
        );
        assert_eq!(CborValue::Float(f64::NAN).py_repr(), "nan");
        assert_eq!(CborValue::Float(f64::INFINITY).py_repr(), "inf");
        assert_eq!(CborValue::Float(f64::NEG_INFINITY).py_repr(), "-inf");
        assert_eq!(CborValue::Float(-0.0).py_repr(), "-0.0");
        assert_eq!(CborValue::Float(0.0).py_repr(), "0.0");
        assert_eq!(CborValue::Float(1e-6).py_repr(), "1e-06");
        assert_eq!(CborValue::Float(0.0012).py_repr(), "0.0012");
        assert_eq!(CborValue::Float(1200.0).py_repr(), "1200.0");
        assert_eq!(CborValue::Float(1.5).py_repr(), "1.5");
        assert_eq!(CborValue::Float(1e16).py_repr(), "1e+16");
        assert_eq!(
            CborValue::Map(vec![(
                CborValue::Int(1),
                CborValue::Array(vec![CborValue::Int(2)])
            )])
            .py_repr(),
            "{1: [2]}"
        );
        assert!(py_key_equal(&CborValue::Float(1.0), &CborValue::Bool(true)));
        assert!(!py_key_equal(&CborValue::Float(1.5), &CborValue::Int(1)));
        assert!(!py_key_equal(&CborValue::Null, &CborValue::Bool(false)));
        assert!(py_key_equal(
            &CborValue::Bytes(vec![1]),
            &CborValue::Bytes(vec![1])
        ));
        assert!(py_key_equal(
            &CborValue::Text("a".to_owned()),
            &CborValue::Text("a".to_owned())
        ));
        assert!(py_key_equal(&CborValue::Null, &CborValue::Null));
        assert_eq!(CborValue::Bytes(vec![]).type_name(), "bytes");
        assert_eq!(CborValue::Text(String::new()).type_name(), "str");
        assert_eq!(CborValue::Int(0).type_name(), "int");
        assert_eq!(CborValue::Float(0.0).type_name(), "float");
        assert_eq!(CborValue::Bool(false).type_name(), "bool");
        assert_eq!(CborValue::Null.type_name(), "NoneType");
    }
}
