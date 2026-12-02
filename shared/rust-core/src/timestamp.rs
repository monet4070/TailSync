use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

pub fn now_seconds() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

pub fn now_millis() -> i64 {
    OffsetDateTime::now_utc()
        .unix_timestamp_nanos()
        .div_euclid(1_000_000) as i64
}

pub fn now_rfc3339() -> String {
    format_utc(OffsetDateTime::now_utc()).expect("current time is a valid RFC 3339 timestamp")
}

pub fn parse_rfc3339(value: &str) -> Result<OffsetDateTime, time::error::Parse> {
    OffsetDateTime::parse(value, &Rfc3339)
}

pub fn format_utc(value: OffsetDateTime) -> Result<String, time::error::Format> {
    let utc = value
        .checked_to_offset(UtcOffset::UTC)
        .ok_or(time::error::Format::InvalidComponent("year"))?;
    let encoded = utc.format(&Rfc3339)?;
    let mut utc = encoded.strip_suffix('Z').unwrap_or(&encoded).to_owned();
    utc.push_str("+00:00");
    Ok(utc)
}

#[cfg(test)]
mod tests {
    use super::{format_utc, parse_rfc3339};

    #[test]
    fn keeps_existing_utc_suffix_and_normalizes_offsets() {
        let timestamp = parse_rfc3339("2026-12-02T08:00:00.123456+08:00").unwrap();
        assert_eq!(
            format_utc(timestamp).unwrap(),
            "2026-12-02T00:00:00.123456+00:00"
        );
        let timestamp = parse_rfc3339("2026-12-02T00:00:00Z").unwrap();
        assert_eq!(format_utc(timestamp).unwrap(), "2026-12-02T00:00:00+00:00");
        assert!(parse_rfc3339("2026-12-02T00:00:00").is_err());
        let timestamp = parse_rfc3339("9999-12-31T23:59:59-01:00").unwrap();
        assert!(format_utc(timestamp).is_err());
    }
}
