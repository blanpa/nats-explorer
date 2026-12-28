//! One line per event on stderr, where `docker logs` and the journal look.

use std::fmt::Arguments;

pub fn line(args: Arguments) {
    let now = time::OffsetDateTime::now_utc();
    eprintln!(
        "{:04}/{:02}/{:02} {:02}:{:02}:{:02}Z {args}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
}

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::logging::line(format_args!($($t)*)) };
}
