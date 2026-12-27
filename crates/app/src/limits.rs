//! Query limit defaults, clamping and stored-limit parsing (port of
//! `src/lib/limits.ts`).

use db_core::QueryLimits;

pub const HARD_MAX_ROWS: usize = 100_000;
pub const MAX_CELL_CHARS_LIMIT: usize = 1_000_000;

pub const DEFAULT_LIMITS: QueryLimits = QueryLimits {
    max_rows: 500,
    max_cell_chars: 10_000,
};

pub const LIMITS_STORAGE_KEY: &str = "nullpunkt.limits";

fn clamp_integer(value: f64, min: usize, max: usize) -> Option<usize> {
    if !value.is_finite() {
        return None;
    }
    let truncated = value.trunc();
    if truncated < min as f64 {
        Some(min)
    } else if truncated > max as f64 {
        Some(max)
    } else {
        Some(truncated as usize)
    }
}

/// Clamp raw numeric limits into the ranges the settings dialog and backend
/// allow; non-finite values fall back to the defaults.
pub fn clamp_limits_values(max_rows: f64, max_cell_chars: f64) -> QueryLimits {
    QueryLimits {
        max_rows: clamp_integer(max_rows, 1, HARD_MAX_ROWS).unwrap_or(DEFAULT_LIMITS.max_rows),
        max_cell_chars: clamp_integer(max_cell_chars, 1, MAX_CELL_CHARS_LIMIT)
            .unwrap_or(DEFAULT_LIMITS.max_cell_chars),
    }
}

/// Clamp limits into the ranges the settings dialog and backend allow.
pub fn clamp_limits(limits: QueryLimits) -> QueryLimits {
    clamp_limits_values(limits.max_rows as f64, limits.max_cell_chars as f64)
}

/// Parse a stored JSON limits object; `None` when missing or malformed.
pub fn parse_stored_limits(raw: Option<&str>) -> Option<QueryLimits> {
    let raw = raw.filter(|raw| !raw.is_empty())?;
    let Ok(serde_json::Value::Object(record)) = serde_json::from_str::<serde_json::Value>(raw)
    else {
        return None;
    };
    let number = |key: &str| record.get(key).and_then(serde_json::Value::as_f64);
    let max_rows = number("maxRows").and_then(|v| clamp_integer(v, 1, HARD_MAX_ROWS));
    let max_cell_chars =
        number("maxCellChars").and_then(|v| clamp_integer(v, 1, MAX_CELL_CHARS_LIMIT));
    if max_rows.is_none() && max_cell_chars.is_none() {
        return None;
    }
    Some(QueryLimits {
        max_rows: max_rows.unwrap_or(DEFAULT_LIMITS.max_rows),
        max_cell_chars: max_cell_chars.unwrap_or(DEFAULT_LIMITS.max_cell_chars),
    })
}

/// Page sizes offered by the data tab; the active limit is always included.
pub fn page_size_options(max_rows: u32) -> Vec<u32> {
    let base = [100u32, 500, 1000, 5000];
    let mut allowed: Vec<u32> = base.into_iter().filter(|&size| size <= max_rows).collect();
    if !allowed.contains(&max_rows) {
        allowed.push(max_rows);
    }
    allowed.sort_unstable();
    allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_storage_key_matches_web() {
        assert_eq!(LIMITS_STORAGE_KEY, "nullpunkt.limits");
    }

    #[test]
    fn clamp_limits_keeps_valid_and_clamps_bounds() {
        assert_eq!(
            clamp_limits(QueryLimits {
                max_rows: 500,
                max_cell_chars: 10_000
            }),
            DEFAULT_LIMITS
        );
        assert_eq!(
            clamp_limits_values(0.0, 0.0),
            QueryLimits {
                max_rows: 1,
                max_cell_chars: 1
            }
        );
        assert_eq!(
            clamp_limits_values(999_999.0, 5_000_000.0),
            QueryLimits {
                max_rows: HARD_MAX_ROWS,
                max_cell_chars: MAX_CELL_CHARS_LIMIT
            }
        );
        assert_eq!(
            clamp_limits_values(250.9, 10.2),
            QueryLimits {
                max_rows: 250,
                max_cell_chars: 10
            }
        );
        assert_eq!(clamp_limits_values(f64::NAN, f64::INFINITY), DEFAULT_LIMITS);
    }

    #[test]
    fn parse_stored_limits_parses_and_clamps() {
        assert_eq!(
            parse_stored_limits(Some(r#"{"maxRows":1000,"maxCellChars":2000}"#)),
            Some(QueryLimits {
                max_rows: 1000,
                max_cell_chars: 2000
            })
        );
        assert_eq!(
            parse_stored_limits(Some(r#"{"maxRows":-5,"maxCellChars":9e9}"#)),
            Some(QueryLimits {
                max_rows: 1,
                max_cell_chars: MAX_CELL_CHARS_LIMIT
            })
        );
        for raw in [
            None,
            Some(""),
            Some("not json"),
            Some("[]"),
            Some(r#"{"maxRows":"lots"}"#),
        ] {
            assert_eq!(parse_stored_limits(raw), None, "{raw:?}");
        }
        assert_eq!(
            parse_stored_limits(Some(r#"{"maxRows":200}"#)),
            Some(QueryLimits {
                max_rows: 200,
                max_cell_chars: DEFAULT_LIMITS.max_cell_chars
            })
        );
    }

    #[test]
    fn page_size_options_include_limit() {
        assert_eq!(page_size_options(500), vec![100, 500]);
        assert_eq!(page_size_options(5000), vec![100, 500, 1000, 5000]);
        assert_eq!(
            page_size_options(100_000),
            vec![100, 500, 1000, 5000, 100_000]
        );
        assert_eq!(page_size_options(250), vec![100, 250]);
        assert_eq!(page_size_options(20), vec![20]);
    }
}
