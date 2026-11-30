use time::{OffsetDateTime, PrimitiveDateTime, Time};

pub(crate) fn format_time(time: Time) -> String {
    let (hour, minute, second, nanos) = time.as_hms_nano();
    let mut text = format!("{hour:02}:{minute:02}:{second:02}");
    // Keep the fractional precision used by existing query results and dumps.
    match nanos {
        0 => {}
        n if n.is_multiple_of(1_000_000) => text.push_str(&format!(".{:03}", n / 1_000_000)),
        n if n.is_multiple_of(1_000) => text.push_str(&format!(".{:06}", n / 1_000)),
        n => text.push_str(&format!(".{n:09}")),
    }
    text
}

pub(crate) fn format_timestamp(value: PrimitiveDateTime) -> String {
    format!("{} {}", value.date(), format_time(value.time()))
}

pub(crate) fn format_zoned(value: OffsetDateTime) -> String {
    let minutes = value.offset().whole_minutes();
    let sign = if minutes < 0 { '-' } else { '+' };
    let minutes = minutes.unsigned_abs();
    format!(
        "{}T{}{sign}{:02}:{:02}",
        value.date(),
        format_time(value.time()),
        minutes / 60,
        minutes % 60
    )
}
