//! MySQL value and column-type conversion.
//!
//! MySQL returns text-protocol cells as raw bytes (or binary-protocol typed
//! values) plus per-column metadata. Everything is converted to the same
//! optional-string cell representation the PostgreSQL driver uses; SQL `NULL`
//! is `None`.

use mysql_async::Row;
use mysql_async::Value;
use mysql_async::consts::{ColumnFlags, ColumnType};

/// Collation/charset id MySQL uses for binary strings (`binary`).
const BINARY_CHARSET: u16 = 63;

/// Whether a string/blob column holds binary data rather than text.
///
/// `BINARY_FLAG` alone is not reliable: MySQL also sets it on text columns
/// that merely use a binary collation (e.g. `utf8mb3_bin`, `utf8mb4_bin`), such
/// as `information_schema.SCHEMATA.SCHEMA_NAME` on MySQL 9.x. The column's
/// character set id is authoritative: only `binary` (63) is real binary data.
fn is_binary(flags: ColumnFlags, character_set: u16) -> bool {
    character_set == BINARY_CHARSET
        || (character_set == 0 && flags.contains(ColumnFlags::BINARY_FLAG))
}

/// Convert one cell of a row into its text representation.
///
/// `character_set` is the column's collation/charset id (`63` = binary),
/// `column_length` the metadata column length (used for `BIT(n)` width) and
/// `decimals` the fractional-second precision of temporal columns.
pub(crate) fn cell_value(
    column_type: ColumnType,
    flags: ColumnFlags,
    character_set: u16,
    column_length: u32,
    decimals: u8,
    value: Option<&Value>,
) -> Option<String> {
    match value? {
        Value::NULL => None,
        Value::Bytes(bytes) => Some(format_bytes(
            column_type,
            flags,
            character_set,
            column_length,
            bytes,
        )),
        Value::Int(value) => Some(value.to_string()),
        Value::UInt(value) => Some(value.to_string()),
        Value::Float(value) => Some(value.to_string()),
        Value::Double(value) => Some(value.to_string()),
        Value::Date(year, month, day, hour, minute, second, micros) => Some(format_date(
            (*year, *month, *day, *hour, *minute, *second),
            *micros,
            decimals,
        )),
        Value::Time(negative, days, hours, minutes, seconds, micros) => Some(format_time(
            *negative, *days, *hours, *minutes, *seconds, *micros, decimals,
        )),
    }
}

/// Convert every cell of `row` using the row's own column metadata.
pub(crate) fn row_cells(row: &Row) -> Vec<Option<String>> {
    let columns = row.columns_ref();
    (0..columns.len())
        .map(|index| {
            let column = &columns[index];
            cell_value(
                column.column_type(),
                column.flags(),
                column.character_set(),
                column.column_length(),
                column.decimals(),
                row.as_ref(index),
            )
        })
        .collect()
}

/// Human-readable MySQL type name for a result column.
pub(crate) fn column_type_name(
    column_type: ColumnType,
    flags: ColumnFlags,
    character_set: u16,
) -> String {
    use ColumnType::*;
    let binary = is_binary(flags, character_set);
    let unsigned = flags.contains(ColumnFlags::UNSIGNED_FLAG);
    let (name, numeric) = match column_type {
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => ("decimal", true),
        MYSQL_TYPE_TINY => ("tinyint", true),
        MYSQL_TYPE_SHORT => ("smallint", true),
        MYSQL_TYPE_LONG => ("int", true),
        MYSQL_TYPE_FLOAT => ("float", true),
        MYSQL_TYPE_DOUBLE => ("double", true),
        MYSQL_TYPE_NULL => ("null", false),
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => ("timestamp", false),
        MYSQL_TYPE_LONGLONG => ("bigint", true),
        MYSQL_TYPE_INT24 => ("mediumint", true),
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => ("date", false),
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => ("time", false),
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => ("datetime", false),
        MYSQL_TYPE_YEAR => ("year", false),
        MYSQL_TYPE_VARCHAR => (if binary { "varbinary" } else { "varchar" }, false),
        MYSQL_TYPE_BIT => ("bit", false),
        MYSQL_TYPE_JSON => ("json", false),
        MYSQL_TYPE_ENUM => ("enum", false),
        MYSQL_TYPE_SET => ("set", false),
        MYSQL_TYPE_TINY_BLOB => (if binary { "tinyblob" } else { "tinytext" }, false),
        MYSQL_TYPE_MEDIUM_BLOB => (if binary { "mediumblob" } else { "mediumtext" }, false),
        MYSQL_TYPE_LONG_BLOB => (if binary { "longblob" } else { "longtext" }, false),
        MYSQL_TYPE_BLOB => (if binary { "blob" } else { "text" }, false),
        MYSQL_TYPE_VAR_STRING => (if binary { "varbinary" } else { "varchar" }, false),
        MYSQL_TYPE_STRING => (if binary { "binary" } else { "char" }, false),
        MYSQL_TYPE_GEOMETRY => ("geometry", false),
        MYSQL_TYPE_VECTOR => ("vector", false),
        MYSQL_TYPE_TYPED_ARRAY | MYSQL_TYPE_UNKNOWN => ("unknown", false),
    };
    if numeric && unsigned {
        format!("{name} unsigned")
    } else {
        name.to_string()
    }
}

fn format_bytes(
    column_type: ColumnType,
    flags: ColumnFlags,
    character_set: u16,
    column_length: u32,
    bytes: &[u8],
) -> String {
    use ColumnType::*;
    match column_type {
        MYSQL_TYPE_BIT => format_bit(bytes, column_length),
        MYSQL_TYPE_GEOMETRY => hex_prefixed(bytes),
        MYSQL_TYPE_STRING
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_VARCHAR
        | MYSQL_TYPE_BLOB
        | MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB => {
            if is_binary(flags, character_set) {
                hex_prefixed(bytes)
            } else {
                String::from_utf8_lossy(bytes).into_owned()
            }
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Render raw bytes like PostgreSQL's `bytea` text format (`\x` + hex).
fn hex_prefixed(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(2 + bytes.len() * 2);
    output.push_str("\\x");
    for &byte in bytes {
        output.push(HEX[usize::from(byte >> 4)] as char);
        output.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    output
}

/// `BIT(1)` renders as `"0"`/`"1"`; wider bit fields render as `b'1010'`.
fn format_bit(bytes: &[u8], column_length: u32) -> String {
    let total_bits = if column_length > 0 {
        column_length as usize
    } else {
        bytes.len() * 8
    };
    if total_bits == 1 {
        let bit = bytes.last().map_or(0, |byte| byte & 1);
        return if bit == 1 { "1".into() } else { "0".into() };
    }
    let mut bits = String::with_capacity(total_bits);
    for position in (0..total_bits).rev() {
        let byte_from_right = position / 8;
        let bit_in_byte = position % 8;
        let bit = if byte_from_right < bytes.len() {
            (bytes[bytes.len() - 1 - byte_from_right] >> bit_in_byte) & 1
        } else {
            0
        };
        bits.push(if bit == 1 { '1' } else { '0' });
    }
    format!("b'{bits}'")
}

fn format_date(
    (year, month, day, hour, minute, second): (u16, u8, u8, u8, u8, u8),
    micros: u32,
    decimals: u8,
) -> String {
    if hour == 0 && minute == 0 && second == 0 && micros == 0 && decimals == 0 {
        return format!("{year:04}-{month:02}-{day:02}");
    }
    let mut output = format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
    append_fraction(&mut output, micros, decimals);
    output
}

fn format_time(
    negative: bool,
    days: u32,
    hours: u8,
    minutes: u8,
    seconds: u8,
    micros: u32,
    decimals: u8,
) -> String {
    let total_hours = u64::from(days) * 24 + u64::from(hours);
    let mut output = String::new();
    if negative && (total_hours != 0 || minutes != 0 || seconds != 0 || micros != 0) {
        output.push('-');
    }
    output.push_str(&format!("{total_hours:02}:{minutes:02}:{seconds:02}"));
    append_fraction(&mut output, micros, decimals);
    output
}

fn append_fraction(output: &mut String, micros: u32, decimals: u8) {
    if decimals > 0 {
        let digits = usize::from(decimals.min(6));
        let frac = format!("{micros:06}");
        output.push('.');
        output.push_str(&frac[..digits]);
    } else if micros != 0 {
        let frac = format!("{micros:06}");
        let trimmed = frac.trim_end_matches('0');
        if !trimmed.is_empty() {
            output.push('.');
            output.push_str(trimmed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_protocol_values_pass_through_as_text() {
        let value = Value::Bytes(b"18446744073709551615".to_vec());
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_LONGLONG,
                ColumnFlags::UNSIGNED_FLAG,
                0,
                20,
                0,
                Some(&value),
            ),
            Some("18446744073709551615".to_string())
        );

        let decimal = Value::Bytes(b"12345678901234567890.1234567890".to_vec());
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_NEWDECIMAL,
                ColumnFlags::empty(),
                0,
                30,
                10,
                Some(&decimal),
            ),
            Some("12345678901234567890.1234567890".to_string())
        );

        let zero_date = Value::Bytes(b"0000-00-00".to_vec());
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_DATE,
                ColumnFlags::empty(),
                0,
                10,
                0,
                Some(&zero_date),
            ),
            Some("0000-00-00".to_string())
        );

        let negative_time = Value::Bytes(b"-12:34:56.789".to_vec());
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_TIME,
                ColumnFlags::empty(),
                0,
                16,
                3,
                Some(&negative_time),
            ),
            Some("-12:34:56.789".to_string())
        );

        let null = Value::NULL;
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_LONG,
                ColumnFlags::empty(),
                0,
                11,
                0,
                Some(&null),
            ),
            None
        );
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_LONG,
                ColumnFlags::empty(),
                0,
                11,
                0,
                None,
            ),
            None
        );
    }

    #[test]
    fn binary_and_blob_columns_render_as_hex() {
        let blob = Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_BLOB,
                ColumnFlags::BINARY_FLAG,
                63,
                65535,
                0,
                Some(&blob),
            ),
            Some("\\xdeadbeef".to_string())
        );

        let text = Value::Bytes("hello äöü".as_bytes().to_vec());
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_BLOB,
                ColumnFlags::empty(),
                45,
                65535,
                0,
                Some(&text),
            ),
            Some("hello äöü".to_string())
        );

        let varbinary = Value::Bytes(vec![0x00, 0xff]);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_VAR_STRING,
                ColumnFlags::BINARY_FLAG,
                63,
                16,
                0,
                Some(&varbinary),
            ),
            Some("\\x00ff".to_string())
        );

        let geometry = Value::Bytes(vec![0x00, 0x00, 0x00, 0x00, 0x01]);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_GEOMETRY,
                ColumnFlags::BINARY_FLAG,
                63,
                25,
                0,
                Some(&geometry),
            ),
            Some("\\x0000000001".to_string())
        );
    }

    #[test]
    fn binary_collated_text_is_not_treated_as_binary() {
        // MySQL 9 reports information_schema.SCHEMATA.SCHEMA_NAME as
        // VAR_STRING with BINARY_FLAG and a utf8mb3_bin collation (charset
        // 83); other text columns may use utf8mb4_bin (charset 46). Both are
        // text, not binary data.
        for character_set in [83u16, 46] {
            let schema = Value::Bytes(b"nullpunkt_test".to_vec());
            assert_eq!(
                cell_value(
                    ColumnType::MYSQL_TYPE_VAR_STRING,
                    ColumnFlags::BINARY_FLAG,
                    character_set,
                    32,
                    0,
                    Some(&schema),
                ),
                Some("nullpunkt_test".to_string()),
                "charset {character_set} must render as text"
            );
            assert_eq!(
                column_type_name(
                    ColumnType::MYSQL_TYPE_VAR_STRING,
                    ColumnFlags::BINARY_FLAG,
                    character_set,
                ),
                "varchar"
            );

            let blob = Value::Bytes("hello äöü".as_bytes().to_vec());
            assert_eq!(
                cell_value(
                    ColumnType::MYSQL_TYPE_BLOB,
                    ColumnFlags::BINARY_FLAG,
                    character_set,
                    65535,
                    0,
                    Some(&blob),
                ),
                Some("hello äöü".to_string()),
                "charset {character_set} blob must render as text"
            );
            assert_eq!(
                column_type_name(
                    ColumnType::MYSQL_TYPE_BLOB,
                    ColumnFlags::BINARY_FLAG,
                    character_set,
                ),
                "text"
            );
        }

        // Charset 63 (`binary`) is real binary data even without the flag
        // being needed to detect it.
        let bytes = Value::Bytes(b"sys".to_vec());
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_VAR_STRING,
                ColumnFlags::BINARY_FLAG,
                63,
                32,
                0,
                Some(&bytes),
            ),
            Some("\\x737973".to_string())
        );
        assert_eq!(
            column_type_name(
                ColumnType::MYSQL_TYPE_VAR_STRING,
                ColumnFlags::BINARY_FLAG,
                63,
            ),
            "varbinary"
        );
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_BLOB,
                ColumnFlags::BINARY_FLAG,
                63,
                65535,
                0,
                Some(&bytes),
            ),
            Some("\\x737973".to_string())
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_BLOB, ColumnFlags::BINARY_FLAG, 63),
            "blob"
        );
    }

    #[test]
    fn bit_columns_render_bool_ish_or_bit_literal() {
        let one = Value::Bytes(vec![1]);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_BIT,
                ColumnFlags::UNSIGNED_FLAG,
                0,
                1,
                0,
                Some(&one),
            ),
            Some("1".to_string())
        );
        let zero = Value::Bytes(vec![0]);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_BIT,
                ColumnFlags::UNSIGNED_FLAG,
                0,
                1,
                0,
                Some(&zero),
            ),
            Some("0".to_string())
        );
        let bits = Value::Bytes(vec![0b0000_0101]);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_BIT,
                ColumnFlags::UNSIGNED_FLAG,
                0,
                8,
                0,
                Some(&bits),
            ),
            Some("b'00000101'".to_string())
        );
        let wide = Value::Bytes(vec![0x01, 0x02]);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_BIT,
                ColumnFlags::UNSIGNED_FLAG,
                0,
                16,
                0,
                Some(&wide),
            ),
            Some("b'0000000100000010'".to_string())
        );
    }

    #[test]
    fn typed_binary_protocol_values() {
        let int = Value::Int(-42);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_LONG,
                ColumnFlags::empty(),
                0,
                11,
                0,
                Some(&int),
            ),
            Some("-42".to_string())
        );
        let uint = Value::UInt(u64::MAX);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_LONGLONG,
                ColumnFlags::UNSIGNED_FLAG,
                0,
                20,
                0,
                Some(&uint),
            ),
            Some(u64::MAX.to_string())
        );
        let float = Value::Float(1.5);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_FLOAT,
                ColumnFlags::empty(),
                0,
                12,
                31,
                Some(&float),
            ),
            Some("1.5".to_string())
        );
        let double = Value::Double(2.25);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_DOUBLE,
                ColumnFlags::empty(),
                0,
                22,
                31,
                Some(&double),
            ),
            Some("2.25".to_string())
        );
    }

    #[test]
    fn typed_dates_never_panic_and_preserve_zero_dates_and_negatives() {
        let date = Value::Date(2024, 1, 2, 0, 0, 0, 0);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_DATE,
                ColumnFlags::empty(),
                0,
                10,
                0,
                Some(&date),
            ),
            Some("2024-01-02".to_string())
        );

        let zero_date = Value::Date(0, 0, 0, 0, 0, 0, 0);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_DATE,
                ColumnFlags::empty(),
                0,
                10,
                0,
                Some(&zero_date),
            ),
            Some("0000-00-00".to_string())
        );

        let datetime = Value::Date(2024, 1, 2, 3, 4, 5, 678_000);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_DATETIME,
                ColumnFlags::empty(),
                0,
                26,
                3,
                Some(&datetime),
            ),
            Some("2024-01-02 03:04:05.678".to_string())
        );

        let negative_time = Value::Time(true, 0, 12, 34, 56, 789_000);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_TIME,
                ColumnFlags::empty(),
                0,
                17,
                3,
                Some(&negative_time),
            ),
            Some("-12:34:56.789".to_string())
        );

        let multi_day = Value::Time(false, 2, 3, 4, 5, 0);
        assert_eq!(
            cell_value(
                ColumnType::MYSQL_TYPE_TIME,
                ColumnFlags::empty(),
                0,
                17,
                0,
                Some(&multi_day),
            ),
            Some("51:04:05".to_string())
        );
    }

    #[test]
    fn column_type_names_cover_mysql_types() {
        assert_eq!(
            column_type_name(
                ColumnType::MYSQL_TYPE_LONGLONG,
                ColumnFlags::UNSIGNED_FLAG,
                0,
            ),
            "bigint unsigned"
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_NEWDECIMAL, ColumnFlags::empty(), 0),
            "decimal"
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_VAR_STRING, ColumnFlags::empty(), 0),
            "varchar"
        );
        assert_eq!(
            column_type_name(
                ColumnType::MYSQL_TYPE_VAR_STRING,
                ColumnFlags::BINARY_FLAG,
                63,
            ),
            "varbinary"
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_BLOB, ColumnFlags::BINARY_FLAG, 63),
            "blob"
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_BLOB, ColumnFlags::empty(), 0),
            "text"
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_JSON, ColumnFlags::empty(), 0),
            "json"
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_ENUM, ColumnFlags::empty(), 0),
            "enum"
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_SET, ColumnFlags::empty(), 0),
            "set"
        );
        assert_eq!(
            column_type_name(ColumnType::MYSQL_TYPE_BIT, ColumnFlags::UNSIGNED_FLAG, 0,),
            "bit"
        );
    }
}
