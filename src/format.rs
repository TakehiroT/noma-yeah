//! Display formatting ported from the React UI (`src/lib/utils.ts`), same outputs.

const BYTE_UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];

/// File size with one decimal, e.g. `2.0 KB`.
pub fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_owned();
    }
    let index = (1..BYTE_UNITS.len())
        .rev()
        .find(|&unit| bytes >= 1 << (10 * unit))
        .unwrap_or(0);
    let unit = 1_u128 << (10 * index);
    // Exact integer rounding: it equals JS `toFixed(1)`, which rounds ties up
    // (`{:.1}` rounds them to even and would print 1.2 KB for 1280 bytes).
    let tenths = (u128::from(bytes) * 20 + unit) / (2 * unit);
    format!("{}.{} {}", tenths / 10, tenths % 10, BYTE_UNITS[index])
}

/// `mm:ss.mmm`, or `--:--` when the length is unknown.
pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "--:--".to_owned();
    }
    let total = (seconds * 1000.0).round().max(0.0) as u64;
    let (minutes, secs, ms) = (total / 60_000, total % 60_000 / 1000, total % 1000);
    format!("{minutes:02}:{secs:02}.{ms:03}")
}

/// Compact `m:ss` duration for track sheet columns and totals (§4.10).
pub fn format_duration_short_ms(ms: u64) -> String {
    let total_secs = (ms + 500) / 1000;
    let minutes = total_secs / 60;
    let secs = total_secs % 60;
    format!("{minutes}:{secs:02}")
}

/// Middle-ellipsizes a long path or filename so both prefix and extension stay legible (G7, §6.2).
pub fn middle_ellipsis(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return text.to_owned();
    }
    let keep_tail = (max_chars / 2).max(2);
    let keep_head = max_chars.saturating_sub(keep_tail + 1);
    let head: String = chars[..keep_head].iter().collect();
    let tail: String = chars[chars.len() - keep_tail..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_zero() {
        assert_eq!(format_bytes(0), "0 B");
    }

    #[test]
    fn formats_kb() {
        assert_eq!(format_bytes(2048), "2.0 KB");
    }

    #[test]
    fn formats_mb() {
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    // Expected strings below were produced by running the original
    // `formatBytes` in Node, not by this implementation.
    #[test]
    fn matches_the_javascript_rounding_at_ties_and_unit_boundaries() {
        for (bytes, expected) in [
            (1_u64, "1.0 B"),
            (1023, "1023.0 B"),
            (1024, "1.0 KB"),
            (1280, "1.3 KB"),
            (1792, "1.8 KB"),
            (2304, "2.3 KB"),
            (1_048_575, "1024.0 KB"),
            (1_048_576, "1.0 MB"),
            (1_073_741_823, "1024.0 MB"),
            (1_073_741_824, "1.0 GB"),
            (5000 * 1024 * 1024 * 1024, "5000.0 GB"),
        ] {
            assert_eq!(format_bytes(bytes), expected, "{bytes} bytes");
        }
    }

    #[test]
    fn formats_sub_minute_durations() {
        assert_eq!(format_duration(12.345), "00:12.345");
    }

    #[test]
    fn pads_minutes_and_seconds() {
        assert_eq!(format_duration(65.01), "01:05.010");
    }

    #[test]
    fn returns_placeholder_for_non_finite_input() {
        assert_eq!(format_duration(f64::INFINITY), "--:--");
        assert_eq!(format_duration(f64::NEG_INFINITY), "--:--");
        assert_eq!(format_duration(f64::NAN), "--:--");
    }

    // Same provenance as the byte cases: values from the original `formatDuration`.
    #[test]
    fn matches_the_javascript_rounding_clamping_and_overflowing_minutes() {
        for (seconds, expected) in [
            (0.0, "00:00.000"),
            (-1.0, "00:00.000"),
            (0.0005, "00:00.001"),
            (0.000_499_9, "00:00.000"),
            (59.9995, "01:00.000"),
            (3599.9996, "60:00.000"),
            (1000.0, "16:40.000"),
            (6000.5, "100:00.500"),
        ] {
            assert_eq!(format_duration(seconds), expected, "{seconds} s");
        }
    }
}
