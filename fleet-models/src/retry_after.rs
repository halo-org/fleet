use fleet_core::Timestamp;
use std::time::UNIX_EPOCH;

/// Returns the time a `Retry-After` header value names if it is after `now`.
///
/// The value is a number of seconds after `now` or an HTTP date.
#[must_use]
pub fn retry_after(value: &str, now: Timestamp) -> Option<Timestamp> {
    let now = u64::from(now);
    let value = value.trim();
    let until = if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        value
            .parse::<u64>()
            .ok()?
            .checked_mul(1_000)?
            .checked_add(now)?
    } else {
        let time = httpdate::parse_http_date(value).ok()?;
        u64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()?
    };
    (until > now).then(|| until.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_future_seconds_and_dates() {
        let now = Timestamp::from(1_445_412_480_000);
        let cases = [
            ("120", Some(1_445_412_600_000)),
            (" 1 ", Some(1_445_412_481_000)),
            ("Wed, 21 Oct 2015 07:30:00 GMT", Some(1_445_412_600_000)),
            ("0", None),
            ("Wed, 21 Oct 2015 07:28:00 GMT", None),
            ("Wed, 21 Oct 2015 07:20:00 GMT", None),
            ("", None),
            ("-1", None),
            ("+1", None),
            ("1.5", None),
            ("soon", None),
            ("99999999999999999999", None),
        ];

        for (value, expected) in cases {
            assert_eq!(
                retry_after(value, now),
                expected.map(Timestamp::from),
                "{value:?}"
            );
        }
    }
}
