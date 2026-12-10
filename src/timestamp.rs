use anyhow::{Context, Result, ensure};
use jiff::{SignedDuration, civil::DateTime};
use std::time::{Duration, SystemTime};

const UTC_EPOCH: DateTime = jiff::civil::datetime(1970, 1, 1, 0, 0, 0, 0);

pub fn parse_rfc3339(value: &str) -> Result<SystemTime> {
    let utc = value
        .strip_suffix('Z')
        .or_else(|| value.strip_suffix("+00:00"))
        .context("expected a UTC timestamp")?;
    let (seconds, fraction) = utc.split_once('.').unwrap_or((utc, ""));
    ensure!(
        seconds.len() == 19
            && seconds
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'-' | b'T' | b':'))
            && fraction.bytes().all(|digit| digit.is_ascii_digit()),
        "expected a full RFC 3339 timestamp"
    );
    // RFC 3339 allows more digits than SystemTime can represent.
    let end = if fraction.is_empty() {
        seconds.len()
    } else {
        utc.len().min(seconds.len() + 10)
    };
    let datetime = DateTime::strptime("%FT%T%.f", &utc.as_bytes()[..end])?;
    let duration = Duration::try_from(datetime.duration_since(UTC_EPOCH))
        .context("timestamp predates the Unix epoch")?;
    SystemTime::UNIX_EPOCH
        .checked_add(duration)
        .context("timestamp outside SystemTime range")
}

pub fn format_rfc3339_seconds(time: SystemTime) -> String {
    let duration = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("timestamp predates the Unix epoch");
    let duration = SignedDuration::try_from(duration).expect("timestamp outside RFC 3339 range");
    UTC_EPOCH
        .checked_add(duration)
        .expect("timestamp outside RFC 3339 range")
        .strftime("%FT%TZ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_utc_timestamps() {
        let timestamp = SystemTime::UNIX_EPOCH + Duration::new(1, 999_999_999);
        for value in [
            "1970-01-01T00:00:01.999999999Z",
            "1970-01-01T00:00:01.9999999999+00:00",
        ] {
            assert_eq!(parse_rfc3339(value).unwrap(), timestamp);
        }
        assert_eq!(format_rfc3339_seconds(timestamp), "1970-01-01T00:00:01Z");
        let last_second = "9999-12-31T23:59:59Z";
        assert_eq!(
            format_rfc3339_seconds(parse_rfc3339(last_second).unwrap()),
            last_second
        );

        for value in [
            "1969-12-31T23:59:59Z",
            "1970-01-01T00:00:01-01:00",
            "1970-01-01T00:00Z",
            "1970-01-01 00:00:01Z",
            "1970- 1-01T00:00:01Z",
        ] {
            assert!(parse_rfc3339(value).is_err(), "accepted {value}");
        }
    }
}
