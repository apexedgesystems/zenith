//! Tunable values on their way to the vehicle: the constraint rails and
//! the encoding of each field into its bytes.

/// Validate edited values against the dictionary's constraint rails
/// before anything is encoded or uploaded, whatever form a value comes
/// in. Arrays apply their rails per element. A value is judged as the
/// number its bytes will hold, whether it comes as a JSON number, as
/// the hex of its bytes (a float, or an array, whole or element by
/// element), or as an 8-byte integer's string: hex is decoded through
/// the parameter read's own decode in the dictionary's byte order
/// (`big_endian`), so every form of the same bytes gets the same
/// verdict. An 8-byte integer is compared exactly, a float32 in
/// float32 terms (`FieldConstraints::check_single`), any other number
/// as an f64. A float that is not finite lies outside any rails. A
/// value no number is read from (a string's text, a form its field does
/// not take, a float32 past its range, which `encode_field` refuses) is
/// left to `encode_field`. Returns "field: reason" strings for every
/// violation.
pub(crate) fn constraint_violations(
    fields: &[crate::core::config_manager::FieldDef],
    edits: &serde_json::Map<String, serde_json::Value>,
    big_endian: bool,
) -> Vec<String> {
    let mut violations = Vec::new();
    for field in fields {
        let (Some(value), Some(rails)) = (edits.get(&field.name), field.constraints.as_ref())
        else {
            continue;
        };
        for judged in rail_values(field, value, big_endian) {
            let verdict = match judged {
                RailValue::Integer(n) => rails.check_integer(n),
                RailValue::Single(x) if x.is_finite() => rails.check_single(x),
                RailValue::Number(x) if x.is_finite() => rails.check(x),
                RailValue::Single(x) => Err(format!("{x} is not finite, so outside the rails")),
                RailValue::Number(x) => Err(format!("{x} is not finite, so outside the rails")),
            };
            if let Err(reason) = verdict {
                violations.push(format!("{}: {}", field.name, reason));
            }
        }
    }
    violations
}

/// A number a field's rails judge: an 8-byte integer exactly, a float32
/// as the float32 it is written as, any other as an f64.
pub(crate) enum RailValue {
    Integer(i128),
    Single(f32),
    Number(f64),
}

/// The numbers `value` gives `field` for its rails: one for a scalar,
/// one per element for an array, none where no number is read from it.
/// An array's elements come as JSON elements, each in any form an
/// element takes, or together as the hex of the whole field.
pub(crate) fn rail_values(
    field: &crate::core::config_manager::FieldDef,
    value: &serde_json::Value,
    big_endian: bool,
) -> Vec<RailValue> {
    let array = field.field_type == "array";
    // The field's own (count, size, type), or its elements'.
    let shape = if array {
        array_elements(field)
    } else {
        Some((1, field.size, field.field_type.as_str()))
    };
    let Some((count, size, ty)) = shape else {
        return Vec::new();
    };
    let element = |v: &serde_json::Value| rail_value(field, v, ty, size, big_endian);
    match value {
        serde_json::Value::Array(a) if array => a.iter().filter_map(element).collect(),
        serde_json::Value::String(_) if array => match hex_form(value, field.size) {
            Some(bytes) => (0..count)
                .filter_map(|i| decoded_rail_value(field, &bytes, i * size, size, ty, big_endian))
                .collect(),
            None => Vec::new(),
        },
        v if !array => element(v).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// The number one value gives an element of (`ty`, `size`), in any form
/// the encoder takes for it: an 8-byte integer's JSON integer or string
/// (`wide_integer`), a float's number or the hex of its bytes, any other
/// number as it is.
pub(crate) fn rail_value(
    field: &crate::core::config_manager::FieldDef,
    v: &serde_json::Value,
    ty: &str,
    size: usize,
    big_endian: bool,
) -> Option<RailValue> {
    match (ty, size) {
        ("int" | "uint", 8) => wide_integer(v).ok().map(RailValue::Integer),
        ("float", 4) | ("float" | "double", 8) => match v {
            serde_json::Value::String(_) => {
                decoded_rail_value(field, &hex_form(v, size)?, 0, size, ty, big_endian)
            }
            v => {
                let x = v.as_f64()?;
                // A float32 as the float32 it is written as; one past
                // float32's range is refused by encode_field.
                match size {
                    4 => Some(x as f32)
                        .filter(|s| s.is_finite())
                        .map(RailValue::Single),
                    _ => Some(RailValue::Number(x)),
                }
            }
        },
        _ => v.as_f64().map(RailValue::Number),
    }
}

/// The number an element's bytes hold, at `offset` in `bytes`, as the
/// parameter read decodes them: an 8-byte integer exactly, a float32 as
/// itself, any other as an f64 (every narrower integer is exact there).
pub(crate) fn decoded_rail_value(
    field: &crate::core::config_manager::FieldDef,
    bytes: &[u8],
    offset: usize,
    size: usize,
    ty: &str,
    big_endian: bool,
) -> Option<RailValue> {
    use crate::core::config_manager::{scalar, Scalar};
    Some(
        match scalar(bytes, &element_def(field, offset, size, ty), big_endian)? {
            Scalar::Integer(n) if size == 8 => RailValue::Integer(n),
            Scalar::Integer(n) => RailValue::Number(n as f64),
            // A float32 widens to f64 exactly, and narrows back the same.
            Scalar::Float(x) if size == 4 => RailValue::Single(x as f32),
            Scalar::Float(x) => RailValue::Number(x),
        },
    )
}

/// Encode one edited field into the payload buffer, in its dictionary's
/// byte order (`big_endian`). A field takes back what the parameter read
/// returned for it and writes the bytes it was read from: a number; an
/// 8-byte integer's decimal string (it also takes a 0x string or a JSON
/// integer, see `wide_integer`); or, for a field the read returns as
/// hex (a string, an array, a shape it reads no number from, a float
/// that is not finite or is negative zero), that hex form, written as
/// the bytes it holds. A value the field cannot hold is refused with
/// the reason, never written: the wrong JSON type, an integer outside
/// the field's width (an unchecked cast would store 300 in a uint8 as
/// 44), a bool other than 0 or 1, a float beyond float32's range for a
/// float32, a string longer than its buffer, an array of the wrong
/// length, or a (type, size) given neither a value nor its hex form.
/// Callers fail the request naming the field: a value skipped here
/// would upload the OLD value under a SUCCESS response, which reads as
/// "applied" while changing nothing.
pub(crate) fn encode_field(
    buf: &mut [u8],
    field: &crate::core::config_manager::FieldDef,
    value: &serde_json::Value,
    big_endian: bool,
) -> Result<(), String> {
    let off = field.offset;
    let size = field.size;
    if off + size > buf.len() {
        return Err(format!("lies past the {}-byte payload", buf.len()));
    }
    let bits = size * 8;
    // A scalar's little-endian bytes, put in the dictionary's order.
    let mut put = |le: &[u8]| {
        let dst = &mut buf[off..off + le.len()];
        dst.copy_from_slice(le);
        if big_endian {
            dst.reverse();
        }
    };
    match (field.field_type.as_str(), size) {
        // An 8-byte integer is read exactly, in any of its forms, then
        // checked against its type's range.
        ("uint", 8) => {
            let v = u64::try_from(wide_integer(value)?)
                .map_err(|_| format!("{value} is outside uint64's range 0..={}", u64::MAX))?;
            put(&v.to_le_bytes());
        }
        ("int", 8) => {
            let v = i64::try_from(wide_integer(value)?).map_err(|_| {
                format!(
                    "{value} is outside int64's range {}..={}",
                    i64::MIN,
                    i64::MAX
                )
            })?;
            put(&v.to_le_bytes());
        }
        // A narrower integer is checked against the field's width, then
        // written as its low `size` bytes, exact for any value in range.
        ("uint", 1 | 2 | 4) => {
            let max = u64::MAX >> (64 - bits);
            let v = match (value.as_u64(), value.as_i64()) {
                (Some(v), _) if v <= max => v,
                (Some(_), _) | (None, Some(_)) => {
                    return Err(format!("{value} is outside uint{bits}'s range 0..={max}"));
                }
                (None, None) => return Err(format!("{value} is not an integer")),
            };
            put(&v.to_le_bytes()[..size]);
        }
        ("int", 1 | 2 | 4) => {
            let (min, max) = (i64::MIN >> (64 - bits), i64::MAX >> (64 - bits));
            let v = match (value.as_i64(), value.as_u64()) {
                (Some(v), _) if (min..=max).contains(&v) => v,
                (Some(_), _) | (None, Some(_)) => {
                    return Err(format!(
                        "{value} is outside int{bits}'s range {min}..={max}"
                    ));
                }
                (None, None) => return Err(format!("{value} is not an integer")),
            };
            put(&v.to_le_bytes()[..size]);
        }
        ("bool", 1) => match value.as_u64() {
            Some(v @ (0 | 1)) => put(&[v as u8]),
            _ => return Err(format!("{value} is not a bool (0 or 1)")),
        },
        ("float", 4) => match (value.as_f64(), hex_form(value, 4)) {
            (Some(v), _) => {
                let v = v as f32;
                if !v.is_finite() {
                    return Err(format!("{value} is outside float32's range"));
                }
                put(&v.to_le_bytes());
            }
            (None, Some(bytes)) => buf[off..off + 4].copy_from_slice(&bytes),
            (None, None) => return Err(format!("{value} is not a number")),
        },
        ("float", 8) | ("double", 8) => match (value.as_f64(), hex_form(value, 8)) {
            (Some(v), _) => put(&v.to_le_bytes()),
            (None, Some(bytes)) => buf[off..off + 8].copy_from_slice(&bytes),
            (None, None) => return Err(format!("{value} is not a number")),
        },
        // Bounded string: fixed char buffer, NUL-padded. A value longer
        // than the field is refused, never truncated -- the packer on
        // the producing side errors the same way.
        // The hex form of its n bytes is 2n characters, which no text
        // that fits can be.
        ("string", n) => match value.as_str() {
            Some(s) if s.len() <= n => {
                buf[off..off + n].fill(0);
                buf[off..off + s.len()].copy_from_slice(s.as_bytes());
            }
            Some(s) => match hex_form(value, n) {
                Some(bytes) => buf[off..off + n].copy_from_slice(&bytes),
                None => return Err(format!("{} bytes do not fit {n}", s.len())),
            },
            None => return Err(format!("{value} is not a string")),
        },
        // Array: exact element count required; each element encodes by
        // element_type at its slot (strings recurse into the bounded-
        // string rule above).
        ("array", total) => {
            let Some(arr) = value.as_array() else {
                return match hex_form(value, total) {
                    Some(bytes) => {
                        buf[off..off + total].copy_from_slice(&bytes);
                        Ok(())
                    }
                    None => Err(format!("{value} is not an array")),
                };
            };
            let Some((count, elem_size, elem_type)) = array_elements(field) else {
                return Err("the dictionary gives this array no element size".to_string());
            };
            if arr.len() != count {
                return Err(format!(
                    "{} elements where the field holds {count}",
                    arr.len()
                ));
            }
            for (i, v) in arr.iter().enumerate() {
                let elem = element_def(field, off + i * elem_size, elem_size, elem_type);
                encode_field(buf, &elem, v, big_endian).map_err(|e| format!("element {i}: {e}"))?;
            }
        }
        (ty, _) => match hex_form(value, size) {
            Some(bytes) => buf[off..off + size].copy_from_slice(&bytes),
            None => {
                return Err(format!(
                    "a {size}-byte {ty} field takes only the hex form it reads as"
                ))
            }
        },
    }
    Ok(())
}

/// The bytes `value` holds as a field's hex form: hex digits for exactly
/// `size` bytes, the form the parameter read returns a field in when it
/// reads no number from it.
pub(crate) fn hex_form(value: &serde_json::Value, size: usize) -> Option<Vec<u8>> {
    let bytes = hex::decode(value.as_str()?).ok()?;
    (bytes.len() == size).then_some(bytes)
}

/// An array field's elements: their count, size and type (uint when
/// the dictionary names none). None when the dictionary gives the array
/// no whole element size.
pub(crate) fn array_elements(
    field: &crate::core::config_manager::FieldDef,
) -> Option<(usize, usize, &str)> {
    let count = field
        .dims
        .as_ref()
        .map(|d| d.iter().product::<usize>())
        .unwrap_or(0);
    (count > 0 && field.size.is_multiple_of(count)).then(|| {
        (
            count,
            field.size / count,
            field.element_type.as_deref().unwrap_or("uint"),
        )
    })
}

/// One element of an array field as a field of its own, of the
/// element's type and size at `offset`: what the encoder writes and the
/// rails decode.
pub(crate) fn element_def(
    field: &crate::core::config_manager::FieldDef,
    offset: usize,
    size: usize,
    ty: &str,
) -> crate::core::config_manager::FieldDef {
    crate::core::config_manager::FieldDef {
        name: field.name.clone(),
        field_type: ty.to_string(),
        offset,
        size,
        value: serde_json::Value::Null,
        element_type: None,
        dims: None,
        constraints: None,
        struct_ref: None,
        enum_ref: None,
    }
}

/// The integer an 8-byte integer field is given, read exactly: a JSON
/// integer, or a string holding a whole number in decimal (digits with
/// an optional leading minus; a string of digits is always decimal) or
/// in hex after a 0x prefix. The read gives these fields as decimal
/// strings, since a JSON number past 2^53 does not survive a browser's
/// JSON.parse, and nothing here goes through a float: a fraction, an
/// exponent and a hex-bytes string without the prefix are refused. An
/// integer past both 64-bit ranges, which serde_json reads as a float,
/// is returned past them for the range check to name; the result is
/// not yet checked against the field's type.
pub(crate) fn wide_integer(value: &serde_json::Value) -> Result<i128, String> {
    let exact = match value {
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
            .or_else(|| {
                let f = n.as_f64()?;
                let inside = -(2f64.powi(63))..2f64.powi(64);
                (f.fract() == 0.0 && !inside.contains(&f)).then_some(f as i128)
            }),
        serde_json::Value::String(s) => whole_number_text(s),
        _ => None,
    };
    exact.ok_or_else(|| {
        format!("{value} is not an integer (a JSON integer, or a decimal or 0x string)")
    })
}

/// A whole number written as text: decimal digits with an optional
/// leading minus, or hex digits after a 0x (or 0X) prefix. Nothing else
/// is taken: no sign on hex, no plus, no surrounding space. A value too
/// large for i128 saturates, past every range a caller checks.
pub(crate) fn whole_number_text(s: &str) -> Option<i128> {
    let (negative, digits, radix) = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => (false, hex, 16),
        None => match s.strip_prefix('-') {
            Some(decimal) => (true, decimal, 10),
            None => (false, s, 10),
        },
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let magnitude = u128::from_str_radix(digits, radix).unwrap_or(u128::MAX);
    let magnitude = i128::try_from(magnitude).unwrap_or(i128::MAX);
    Some(if negative { -magnitude } else { magnitude })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;

    use serde_json::json;

    use crate::core::config_manager::{ComponentDict, FieldDef, StructDictionary};

    fn field(field_type: &str, size: usize) -> FieldDef {
        serde_json::from_value(json!({
            "name": "f", "type": field_type, "offset": 0, "size": size,
        }))
        .unwrap()
    }

    /// `value` encoded into `field` alone: the bytes, or the refusal.
    fn encoded(field: &FieldDef, value: &serde_json::Value) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; field.size];
        encode_field(&mut buf, field, value, false).map(|()| buf)
    }

    /// @test A tunable value its field cannot hold is refused, never
    /// written: an integer outside its field's width in either
    /// direction, a bool other than 0 or 1, a fraction for an integer, a
    /// float32 beyond its range, and an array element out of range. The
    /// refusal names the value and the range; each width's own limits
    /// encode exactly, little-endian.
    #[test]
    fn tunable_values_outside_their_field_are_refused() {
        // A field, a value, and its bytes or a fragment of its refusal.
        type Row = (FieldDef, serde_json::Value, Result<Vec<u8>, &'static str>);
        let ff = |n: usize| Ok(vec![0xFF; n]);
        let rows: Vec<Row> = vec![
            (field("uint", 1), json!(255), ff(1)),
            (
                field("uint", 1),
                json!(300),
                Err("300 is outside uint8's range 0..=255"),
            ),
            (
                field("uint", 1),
                json!(-1),
                Err("-1 is outside uint8's range 0..=255"),
            ),
            (field("uint", 2), json!(65_535), ff(2)),
            (
                field("uint", 2),
                json!(70_000),
                Err("70000 is outside uint16's range"),
            ),
            (field("uint", 4), json!(4_294_967_295u64), ff(4)),
            (
                field("uint", 4),
                json!(5_000_000_000u64),
                Err("outside uint32's range"),
            ),
            (field("uint", 8), json!(u64::MAX), ff(8)),
            (
                field("uint", 8),
                json!(-1),
                Err("-1 is outside uint64's range"),
            ),
            (field("int", 1), json!(-128), Ok(vec![0x80])),
            (field("int", 1), json!(127), Ok(vec![0x7F])),
            (
                field("int", 1),
                json!(200),
                Err("200 is outside int8's range -128..=127"),
            ),
            (
                field("int", 1),
                json!(-200),
                Err("-200 is outside int8's range -128..=127"),
            ),
            (field("int", 2), json!(-32_768), Ok(vec![0x00, 0x80])),
            (
                field("int", 2),
                json!(32_768),
                Err("32768 is outside int16's range"),
            ),
            (field("int", 4), json!(i32::MIN), Ok(vec![0, 0, 0, 0x80])),
            (
                field("int", 4),
                json!(1u64 << 31),
                Err("2147483648 is outside int32's range"),
            ),
            (
                field("int", 8),
                json!(i64::MIN),
                Ok(vec![0, 0, 0, 0, 0, 0, 0, 0x80]),
            ),
            (
                field("int", 8),
                json!(u64::MAX),
                Err("is outside int64's range"),
            ),
            (field("bool", 1), json!(0), Ok(vec![0])),
            (field("bool", 1), json!(1), Ok(vec![1])),
            (field("bool", 1), json!(2), Err("2 is not a bool (0 or 1)")),
            (
                field("bool", 1),
                json!(-1),
                Err("-1 is not a bool (0 or 1)"),
            ),
            (field("uint", 1), json!(1.5), Err("1.5 is not an integer")),
            (
                field("float", 4),
                json!(f32::MAX),
                Ok(f32::MAX.to_le_bytes().to_vec()),
            ),
            (
                field("float", 4),
                json!(3.5e38),
                Err("3.5e+38 is outside float32's range"),
            ),
            (
                field("float", 4),
                json!(-3.5e38),
                Err("-3.5e+38 is outside float32's range"),
            ),
        ];
        let pair: FieldDef = serde_json::from_value(json!({
            "name": "f", "type": "array", "offset": 0, "size": 2,
            "element_type": "uint", "dims": [2],
        }))
        .unwrap();
        let rows = rows.into_iter().chain([
            (pair.clone(), json!([1, 2]), Ok(vec![1, 2])),
            (
                pair,
                json!([1, 256]),
                Err("element 1: 256 is outside uint8's range"),
            ),
        ]);

        let mut written = Vec::new();
        let mut refusals = Vec::new();
        for (field, value, want) in rows {
            let shape = format!("{}{} <- {}", field.field_type, field.size * 8, value);
            match (want, encoded(&field, &value)) {
                (Ok(bytes), got) => assert_eq!(got, Ok(bytes), "{shape}"),
                (Err(_), Ok(bytes)) => written.push(format!("{shape} wrote {bytes:?}")),
                (Err(reason), Err(said)) => refusals.push((shape, reason, said)),
            }
        }
        assert!(
            written.is_empty(),
            "values their field cannot hold were written: {written:?}"
        );
        for (shape, reason, said) in refusals {
            assert!(said.contains(reason), "{shape}: refused as {said:?}");
        }
    }

    /// @test An 8-byte integer encodes exactly from each form the update
    /// takes, in either byte order: a decimal string, a 0x string and a
    /// JSON integer, at 2^53 + 1, the signed limits and the unsigned
    /// maximum. A string of digits is decimal. A value past its type, a
    /// fraction, an exponent, a hex-bytes string without the prefix, a
    /// sign or space the forms do not take and another JSON type are
    /// refused, naming the value.
    #[test]
    fn eight_byte_integers_encode_exactly_from_each_form() {
        let (int64, uint64) = (field("int", 8), field("uint", 8));
        let mut forms: Vec<(&FieldDef, serde_json::Value, [u8; 8])> = Vec::new();
        for v in [
            9_007_199_254_740_993i64,
            -9_007_199_254_740_993,
            i64::MAX,
            i64::MIN,
        ] {
            forms.push((&int64, json!(v.to_string()), v.to_le_bytes()));
            forms.push((&int64, json!(v), v.to_le_bytes()));
            if v >= 0 {
                forms.push((&int64, json!(format!("0x{v:X}")), v.to_le_bytes()));
            }
        }
        for v in [
            9_007_199_254_740_993u64,
            9_223_372_036_854_775_807,
            u64::MAX,
        ] {
            forms.push((&uint64, json!(v.to_string()), v.to_le_bytes()));
            forms.push((&uint64, json!(v), v.to_le_bytes()));
            forms.push((&uint64, json!(format!("0x{v:x}")), v.to_le_bytes()));
        }
        forms.push((
            &int64,
            json!("0100000000002000"),
            100_000_000_002_000i64.to_le_bytes(),
        ));

        let mut wrong = Vec::new();
        for big_endian in [false, true] {
            for (field, value, le) in &forms {
                let mut want = le.to_vec();
                if big_endian {
                    want.reverse();
                }
                let mut buf = vec![0u8; 8];
                let got = encode_field(&mut buf, field, value, big_endian).map(|()| buf);
                if got.as_ref() != Ok(&want) {
                    wrong.push(format!(
                        "{}64 <- {value} (be {big_endian}): {got:?}",
                        field.field_type
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "written otherwise: {wrong:#?}");

        let past_both: serde_json::Value = serde_json::from_str("18446744073709551616").unwrap();
        for (field, value, reason) in [
            (
                &int64,
                json!("9223372036854775808"),
                "\"9223372036854775808\" is outside int64's range \
                 -9223372036854775808..=9223372036854775807",
            ),
            (
                &int64,
                json!("-9223372036854775809"),
                "is outside int64's range",
            ),
            (
                &int64,
                json!(9_223_372_036_854_775_808u64),
                "is outside int64's range",
            ),
            (
                &uint64,
                json!("18446744073709551616"),
                "is outside uint64's range 0..=18446744073709551615",
            ),
            (&uint64, json!("-1"), "\"-1\" is outside uint64's range"),
            (&uint64, past_both, "is outside uint64's range"),
            (&int64, json!("1.5"), "\"1.5\" is not an integer"),
            (&int64, json!(1.5), "1.5 is not an integer"),
            (&int64, json!("1e3"), "is not an integer"),
            (&int64, json!(1e3), "is not an integer"),
            (&uint64, json!("ffffffffffffdfff"), "is not an integer"),
            (&int64, json!("-0x10"), "is not an integer"),
            (&int64, json!("+5"), "is not an integer"),
            (&int64, json!(" 5"), "is not an integer"),
            (&int64, json!("0x"), "is not an integer"),
            (&int64, json!(""), "is not an integer"),
            (&int64, json!(true), "true is not an integer"),
        ] {
            match encoded(field, &value) {
                Err(said) => assert!(said.contains(reason), "{value}: refused as {said:?}"),
                Ok(bytes) => wrong.push(format!("{value} wrote {bytes:?}")),
            }
        }
        assert!(wrong.is_empty(), "values refused nowhere: {wrong:#?}");
    }

    /// @test The rails judge an 8-byte integer exactly, in whatever form
    /// it comes: an int64 with max 2^53 refuses 2^53 + 1 as a decimal
    /// string, a 0x string and a JSON integer, each of which an f64
    /// reads as the max itself, passes 2^53, and judges each element of
    /// an int64 array. A narrower field keeps the float check, and a
    /// value no number is read from is left to the encoder.
    #[test]
    fn rails_judge_an_eight_byte_integer_exactly() {
        let fields: Vec<FieldDef> = serde_json::from_value(json!([
            { "name": "wide", "type": "int", "offset": 0, "size": 8,
              "constraints": { "max": 9_007_199_254_740_992u64 } },
            { "name": "lanes", "type": "array", "offset": 8, "size": 16,
              "element_type": "int", "dims": [2],
              "constraints": { "max": 9_007_199_254_740_992u64 } },
            { "name": "level", "type": "uint", "offset": 24, "size": 1,
              "constraints": { "max": 10 } },
        ]))
        .unwrap();
        let violations = |edits: serde_json::Value| {
            constraint_violations(&fields, edits.as_object().unwrap(), false)
        };
        for over in [
            json!("9007199254740993"),
            json!("0x20000000000001"),
            json!(9_007_199_254_740_993u64),
        ] {
            assert_eq!(
                violations(json!({ "wide": over })),
                ["wide: 9007199254740993 above max 9007199254740992"],
                "{over}"
            );
        }
        assert!(violations(json!({ "wide": "9007199254740992", "level": 10 })).is_empty());
        assert_eq!(
            violations(json!({ "lanes": ["1", "9007199254740993"] })),
            ["lanes: 9007199254740993 above max 9007199254740992"]
        );
        assert_eq!(
            violations(json!({ "level": 11 })),
            ["level: 11 above max 10"]
        );
        assert!(
            violations(json!({ "wide": "ffff", "lanes": "00" })).is_empty(),
            "left to the encoder"
        );
    }

    /// A component with one tunable block and the given byte-order stamp.
    fn block_dicts(
        byte_order: Option<&str>,
        fields: serde_json::Value,
        size: usize,
    ) -> StructDictionary {
        let dict: ComponentDict = serde_json::from_value(json!({
            "component": "Block",
            "byte_order": byte_order,
            "structs": { "BlockParams": {
                "category": "TUNABLE_PARAM", "size": size, "fields": fields,
            }},
        }))
        .unwrap();
        StructDictionary {
            components: HashMap::from([("Block".to_string(), dict)]),
        }
    }

    /// @test A tunable value is written in its dictionary's byte order:
    /// a big-endian field gets its most significant byte first, array
    /// elements each in turn, and every scalar a block decodes to is
    /// written back to the block's own bytes in either order, so the
    /// values a read returns, given back, rewrite what was read.
    #[test]
    fn tunable_values_encode_in_the_dictionary_byte_order() {
        let mut buf = [0u8; 2];
        encode_field(&mut buf, &field("uint", 2), &json!(0x1234), true).unwrap();
        assert_eq!(buf, [0x12, 0x34], "big-endian uint16");
        let pair: FieldDef = serde_json::from_value(json!({
            "name": "f", "type": "array", "offset": 0, "size": 4,
            "element_type": "int", "dims": [2],
        }))
        .unwrap();
        let mut buf = [0u8; 4];
        encode_field(&mut buf, &pair, &json!([-2, 0x0102]), true).unwrap();
        assert_eq!(buf, [0xFF, 0xFE, 0x01, 0x02], "big-endian int16 elements");

        let fields = json!([
            { "name": "wide", "type": "int", "offset": 0, "size": 8 },
            { "name": "flag", "type": "bool", "offset": 8, "size": 1 },
            { "name": "tiny", "type": "int", "offset": 9, "size": 1 },
            { "name": "short", "type": "uint", "offset": 10, "size": 2 },
            { "name": "word", "type": "int", "offset": 12, "size": 4 },
            { "name": "ratio", "type": "float", "offset": 16, "size": 4 },
            { "name": "precise", "type": "double", "offset": 20, "size": 8 },
        ]);
        // The block's values, each field's bytes in the given order.
        let block = |big_endian: bool| {
            let mut out = Vec::new();
            for le in [
                &(-2i64).to_le_bytes()[..],
                &[1],
                &(-5i8).to_le_bytes(),
                &0x1234u16.to_le_bytes(),
                &(-100_000i32).to_le_bytes(),
                &1.5f32.to_le_bytes(),
                &(-0.25f64).to_le_bytes(),
            ] {
                let mut bytes = le.to_vec();
                if big_endian {
                    bytes.reverse();
                }
                out.extend(bytes);
            }
            out
        };
        for (stamp, big_endian) in [(None, false), (Some("le"), false), (Some("be"), true)] {
            let bytes = block(big_endian);
            let dicts = block_dicts(stamp, fields.clone(), 28);
            let decoded = dicts
                .decode_payload("Block", "BlockParams", &bytes)
                .unwrap();
            let mut written = vec![0u8; 28];
            for field in &dicts.components["Block"].structs["BlockParams"].fields {
                encode_field(&mut written, field, &decoded[&field.name], big_endian)
                    .unwrap_or_else(|e| panic!("{stamp:?} {}: {e}", field.name));
            }
            assert_eq!(written, bytes, "{stamp:?}: {decoded}");
        }
    }

    /// @test Every field a tunable block reads takes the read's value
    /// back and writes the block's own bytes: numbers as numbers, an
    /// 8-byte integer as its decimal text, and a field the read returns
    /// as hex (a string, an array, a shape it reads no number from, a
    /// float that is not finite or is negative zero) as that hex, so the
    /// values a read returns, given back, rewrite the block unchanged in
    /// either byte order, junk after a string's NUL included. None of
    /// those forms is one a browser's JSON changes: no number past 2^53
    /// and no negative zero, which it writes as 0. Edits still go in as
    /// values: text for a string, elements for an array.
    #[test]
    fn every_field_takes_back_what_the_read_returned() {
        let fields = json!([
            { "name": "count", "type": "uint", "offset": 0, "size": 2 },
            { "name": "tag", "type": "string", "offset": 2, "size": 6 },
            { "name": "taps", "type": "array", "offset": 8, "size": 8,
              "element_type": "float", "dims": [2] },
            { "name": "names", "type": "array", "offset": 16, "size": 8,
              "element_type": "string", "dims": [2] },
            { "name": "odd", "type": "uint", "offset": 24, "size": 3 },
            { "name": "blob", "type": "nested", "offset": 27, "size": 5 },
            { "name": "gain", "type": "float", "offset": 32, "size": 4 },
            { "name": "scale", "type": "double", "offset": 36, "size": 8 },
            { "name": "nought", "type": "float", "offset": 44, "size": 4 },
            { "name": "nil", "type": "double", "offset": 48, "size": 8 },
            { "name": "wide", "type": "int", "offset": 56, "size": 8 },
            { "name": "huge", "type": "uint", "offset": 64, "size": 8 },
        ]);
        // The block in the given byte order: each scalar's bytes, and
        // each element's, ordered as a big-endian writer would.
        let block = |big_endian: bool| {
            let order = |le: &[u8]| {
                let mut bytes = le.to_vec();
                if big_endian {
                    bytes.reverse();
                }
                bytes
            };
            let mut out = order(&0x0102u16.to_le_bytes());
            out.extend(b"ab\0\x7f\x01\x02");
            out.extend(order(&1.5f32.to_le_bytes()));
            out.extend(order(&(-2.0f32).to_le_bytes()));
            out.extend(b"x\0\0\0yz\0\0");
            out.extend([1, 2, 3, 9, 8, 7, 6, 5]);
            out.extend(order(&f32::NAN.to_le_bytes()));
            out.extend(order(&f64::INFINITY.to_le_bytes()));
            out.extend(order(&(-0.0f32).to_le_bytes()));
            out.extend(order(&(-0.0f64).to_le_bytes()));
            out.extend(order(&(-9_007_199_254_740_993i64).to_le_bytes()));
            out.extend(order(&u64::MAX.to_le_bytes()));
            out
        };

        let mut refused = Vec::new();
        for (stamp, big_endian) in [(None, false), (Some("le"), false), (Some("be"), true)] {
            let bytes = block(big_endian);
            assert_eq!(bytes.len(), 72);
            let dicts = block_dicts(stamp, fields.clone(), 72);
            let decoded = dicts
                .decode_payload("Block", "BlockParams", &bytes)
                .unwrap();
            for (name, form) in [
                ("nought", json!(hex::encode(&bytes[44..48]))),
                ("nil", json!(hex::encode(&bytes[48..56]))),
                ("wide", json!("-9007199254740993")),
                ("huge", json!("18446744073709551615")),
            ] {
                assert_eq!(decoded[name], form, "{stamp:?} {name}");
            }
            let mut written = vec![0u8; 72];
            for field in &dicts.components["Block"].structs["BlockParams"].fields {
                let value = &decoded[&field.name];
                if let Err(e) = encode_field(&mut written, field, value, big_endian) {
                    refused.push(format!("{stamp:?} {}: {e}", field.name));
                }
            }
            if refused.is_empty() {
                assert_eq!(written, bytes, "{stamp:?}: {decoded}");
            }
        }
        assert!(refused.is_empty(), "read values refused: {refused:#?}");

        let dicts = block_dicts(None, fields, 72);
        let fields = &dicts.components["Block"].structs["BlockParams"].fields;
        let mut edited = block(false);
        encode_field(&mut edited, &fields[1], &json!("new"), false).unwrap();
        assert_eq!(&edited[2..8], b"new\0\0\0");
        encode_field(&mut edited, &fields[2], &json!([0.5, 4.0]), false).unwrap();
        assert_eq!(&edited[8..12], 0.5f32.to_le_bytes());
        assert_eq!(&edited[12..16], 4.0f32.to_le_bytes());
        for (field, wrong) in [
            (&fields[1], json!("0102030405")),
            (&fields[2], json!("abcd")),
            (&fields[4], json!("01")),
        ] {
            assert!(
                encode_field(&mut edited, field, &wrong, false).is_err(),
                "{}: {wrong} taken",
                field.name
            );
        }
    }

    /// @test The hex and JSON forms of the same bytes get one verdict
    /// from the rails, in either byte order: a double past its max, at
    /// it and at negative zero; float32s at the nearest value to a
    /// decimal rail and one step past, and exactly at a rail and one step
    /// past; uint64 and int16 arrays one past a rail and at it; a float32
    /// array at both rails and one step past. A non-finite element in
    /// hex is outside the rails.
    #[test]
    fn hex_and_json_forms_of_the_same_bytes_get_one_verdict() {
        // A field's definition, the values its bytes hold, and whether
        // they lie outside its rails.
        enum Held {
            Double(f64),
            Single(f32),
            Wide(Vec<u64>),
            Short(Vec<i16>),
            Singles(Vec<f32>),
        }
        // The next float32 above a positive value, and below a nonzero one.
        let above = |x: f32| f32::from_bits(x.to_bits() + 1);
        let below = |x: f32| {
            if x > 0.0 {
                f32::from_bits(x.to_bits() - 1)
            } else {
                f32::from_bits(x.to_bits() + 1)
            }
        };
        let field = |ty: &str,
                     size: usize,
                     element: Option<(&str, usize)>,
                     rails: serde_json::Value| {
            let mut def =
                json!({ "name": "f", "type": ty, "offset": 0, "size": size, "constraints": rails });
            if let Some((element_type, count)) = element {
                def["element_type"] = json!(element_type);
                def["dims"] = json!([count]);
            }
            serde_json::from_value::<FieldDef>(def).unwrap()
        };
        let double = field("double", 8, None, json!({ "min": 0, "max": 10 }));
        let tenth = field("float", 4, None, json!({ "min": 0.1 }));
        let capped = field("float", 4, None, json!({ "max": 2.5 }));
        let wide = field("array", 16, Some(("uint", 2)), json!({ "max": 100 }));
        let short = field("array", 4, Some(("int", 2)), json!({ "min": -5 }));
        let gains = field(
            "array",
            16,
            Some(("float", 4)),
            json!({ "min": -1.0, "max": 1.0 }),
        );
        let rows: Vec<(&FieldDef, Held, bool)> = vec![
            (&double, Held::Double(11.0), true),
            (&double, Held::Double(10.0), false),
            (&double, Held::Double(-0.0), false),
            (&tenth, Held::Single(0.1), false),
            (&tenth, Held::Single(below(0.1)), true),
            (&capped, Held::Single(2.5), false),
            (&capped, Held::Single(above(2.5)), true),
            (&wide, Held::Wide(vec![u64::MAX, 1]), true),
            (&wide, Held::Wide(vec![101, 1]), true),
            (&wide, Held::Wide(vec![100, 0]), false),
            (&short, Held::Short(vec![-6, 0]), true),
            (&short, Held::Short(vec![-5, 3]), false),
            (&gains, Held::Singles(vec![1.0, -1.0, 0.5, 0.0]), false),
            (&gains, Held::Singles(vec![above(1.0), 0.0, 0.0, 0.0]), true),
            (
                &gains,
                Held::Singles(vec![0.0, below(-1.0), 0.0, 0.0]),
                true,
            ),
        ];

        let mut wrong = Vec::new();
        for big_endian in [false, true] {
            let ordered = |le: &[u8]| {
                let mut bytes = le.to_vec();
                if big_endian {
                    bytes.reverse();
                }
                bytes
            };
            for (def, held, outside) in &rows {
                let (bytes, json_form): (Vec<u8>, serde_json::Value) = match held {
                    Held::Double(x) => (ordered(&x.to_le_bytes()), json!(x)),
                    Held::Single(x) => (ordered(&x.to_le_bytes()), json!(f64::from(*x))),
                    Held::Wide(v) => (
                        v.iter().flat_map(|x| ordered(&x.to_le_bytes())).collect(),
                        json!(v),
                    ),
                    Held::Short(v) => (
                        v.iter().flat_map(|x| ordered(&x.to_le_bytes())).collect(),
                        json!(v),
                    ),
                    Held::Singles(v) => (
                        v.iter().flat_map(|x| ordered(&x.to_le_bytes())).collect(),
                        json!(v.iter().map(|x| f64::from(*x)).collect::<Vec<_>>()),
                    ),
                };
                let verdict = |form: serde_json::Value| {
                    let edits = serde_json::Map::from_iter([("f".to_string(), form)]);
                    constraint_violations(std::slice::from_ref(*def), &edits, big_endian)
                };
                let (by_hex, by_json) = (verdict(json!(hex::encode(&bytes))), verdict(json_form));
                if by_hex != by_json || by_hex.is_empty() == *outside {
                    wrong.push(format!(
                        "be {big_endian} {} {}: hex {by_hex:?}, json {by_json:?}",
                        def.field_type,
                        hex::encode(&bytes)
                    ));
                }
            }
            let nan: Vec<u8> = [f32::NAN, 0.0, 0.0, 0.0]
                .iter()
                .flat_map(|x| ordered(&x.to_le_bytes()))
                .collect();
            let edits = serde_json::Map::from_iter([("f".to_string(), json!(hex::encode(&nan)))]);
            let verdict = constraint_violations(std::slice::from_ref(&gains), &edits, big_endian);
            if verdict != ["f: NaN is not finite, so outside the rails"] {
                wrong.push(format!("be {big_endian} NaN element: {verdict:?}"));
            }
        }
        assert!(wrong.is_empty(), "verdicts differ or miss: {wrong:#?}");
    }

    /// @test A float32 gets one verdict from its rails in every form,
    /// in either byte order, as a field or as an array element: the
    /// number as an operator writes it, the hex of the bytes it is
    /// written as (whole, or as the element's own hex), and the number
    /// the read gives for those bytes. A value equal to a rail as the
    /// dictionary writes it is inside: 0.1 under max 0.1, 0.2, 0.3 and
    /// 0.001 likewise, 0.7 over min 0.7, 0.1 and 0.5 in the allowed set
    /// [0.1, 0.5], 1000.1 and 100000.1 on a step of 0.1, the largest
    /// float32 under max 3.4028234663852886e38, and zero on a step of
    /// 0.1 from min -0.3. The float32 one step past each rail, and a
    /// value off its step or out of its set, is outside: zero among
    /// them on a step of 3 from min -10^16, whose on-step values there
    /// are -1 and 2, and from min -2^127, where they are -2 and 1. A
    /// min of 16777217 under a step with a fraction is a tie between
    /// two float32s: 16777216, the even one, is inside and 16777218 is
    /// not. An integer min one above the tie 2^62 + 2^38, which no
    /// double tells from the tie, is written as the float32 above it:
    /// that one is inside and 2^62 is not. One step of that tie from a
    /// min of 2^-20 lands 2^-20 above it, with the same verdicts.
    #[test]
    fn a_float32_gets_one_verdict_in_every_form() {
        // The float32 one step above, and below, a positive value.
        let above = |x: f32| f32::from_bits(x.to_bits() + 1);
        let below = |x: f32| f32::from_bits(x.to_bits() - 1);
        // Rails, an element inside them to pair a value with in an
        // array, then each value as written (a float32, and the number
        // text an operator types for it) and whether it is inside.
        type Row = (serde_json::Value, f32, Vec<(f32, String, bool)>);
        let past = |x: f32| (x, format!("{x}"), false);
        let rows: Vec<Row> = vec![
            (
                json!({ "max": 0.1 }),
                0.0,
                vec![(0.1, "0.1".into(), true), past(above(0.1))],
            ),
            (
                json!({ "max": 0.2 }),
                0.0,
                vec![(0.2, "0.2".into(), true), past(above(0.2))],
            ),
            (
                json!({ "max": 0.3 }),
                0.0,
                vec![(0.3, "0.3".into(), true), past(above(0.3))],
            ),
            (
                json!({ "max": 0.001 }),
                0.0,
                vec![(0.001, "0.001".into(), true), past(above(0.001))],
            ),
            (
                json!({ "min": 0.7 }),
                0.7,
                vec![(0.7, "0.7".into(), true), past(below(0.7))],
            ),
            (
                json!({ "allowed": [0.1, 0.5] }),
                0.5,
                vec![
                    (0.1, "0.1".into(), true),
                    (0.5, "0.5".into(), true),
                    (0.3, "0.3".into(), false),
                    past(above(0.1)),
                ],
            ),
            (
                json!({ "step": 0.1 }),
                0.0,
                vec![
                    (1000.1, "1000.1".into(), true),
                    (100000.1, "100000.1".into(), true),
                    (1000.15, "1000.15".into(), false),
                    (0.15, "0.15".into(), false),
                ],
            ),
            (
                json!({ "max": 3.4028234663852886e38 }),
                0.0,
                vec![(
                    f32::MAX,
                    "340282350000000000000000000000000000000".into(),
                    true,
                )],
            ),
            (
                json!({ "min": -0.3, "step": 0.1 }),
                0.0,
                vec![
                    (0.0, "0".into(), true),
                    (-0.3, "-0.3".into(), true),
                    (0.1, "0.1".into(), true),
                    (0.05, "0.05".into(), false),
                ],
            ),
            (
                json!({ "min": -10000000000000000.0, "step": 3.0 }),
                2.0,
                vec![
                    (2.0, "2".into(), true),
                    (-1.0, "-1".into(), true),
                    (0.0, "0".into(), false),
                ],
            ),
            (
                json!({ "min": -1.7014118346046923e38, "step": 3.0 }),
                1.0,
                vec![
                    (1.0, "1".into(), true),
                    (-2.0, "-2".into(), true),
                    (0.0, "0".into(), false),
                ],
            ),
            (
                json!({ "min": 16777217, "step": 33554432.5 }),
                16777216.0,
                vec![
                    (16777216.0, "16777216".into(), true),
                    (16777218.0, "16777218".into(), false),
                ],
            ),
            (
                json!({ "min": 4611686293305294849i64, "step": 4503599627370495.5 }),
                4611686568183201792.0,
                vec![
                    (4611686568183201792.0, "4611686568183201792".into(), true),
                    (4611686018427387904.0, "4611686018427387904".into(), false),
                ],
            ),
            (
                json!({ "min": 0.00000095367431640625, "step": 4611686293305294848i64 }),
                4611686568183201792.0,
                vec![
                    (4611686568183201792.0, "4611686568183201792".into(), true),
                    (4611686018427387904.0, "4611686018427387904".into(), false),
                ],
            ),
        ];

        let mut wrong = Vec::new();
        for big_endian in [false, true] {
            let ordered = |x: f32| {
                let mut bytes = x.to_le_bytes().to_vec();
                if big_endian {
                    bytes.reverse();
                }
                bytes
            };
            for (rails, filler, values) in &rows {
                let scalar: FieldDef = serde_json::from_value(json!({
                    "name": "f", "type": "float", "offset": 0, "size": 4, "constraints": rails,
                }))
                .unwrap();
                let pair: FieldDef = serde_json::from_value(json!({
                    "name": "f", "type": "array", "offset": 0, "size": 8,
                    "element_type": "float", "dims": [2], "constraints": rails,
                }))
                .unwrap();
                for (x, typed, inside) in values {
                    let typed: serde_json::Value = serde_json::from_str(typed).unwrap();
                    assert_eq!(
                        typed.as_f64().map(|t| t as f32),
                        Some(*x),
                        "{typed} is not {x}"
                    );
                    let hex = json!(hex::encode(ordered(*x)));
                    let read = json!(f64::from(*x));
                    let mut pair_hex = ordered(*x);
                    pair_hex.extend(ordered(*filler));
                    let other = json!(f64::from(*filler));
                    let forms = [
                        (&scalar, typed.clone()),
                        (&scalar, hex.clone()),
                        (&scalar, read.clone()),
                        (&pair, json!([typed, other])),
                        (&pair, json!([hex, other])),
                        (&pair, json!([read, other])),
                        (&pair, json!(hex::encode(pair_hex))),
                    ];
                    let verdicts: Vec<Vec<String>> = forms
                        .iter()
                        .map(|(def, form)| {
                            let edits =
                                serde_json::Map::from_iter([("f".to_string(), form.clone())]);
                            constraint_violations(std::slice::from_ref(*def), &edits, big_endian)
                        })
                        .collect();
                    if verdicts.iter().any(|v| *v != verdicts[0])
                        || verdicts[0].is_empty() != *inside
                    {
                        wrong.push(format!("be {big_endian} {rails} {x}: {verdicts:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "verdicts differ or miss: {wrong:#?}");
    }
}
