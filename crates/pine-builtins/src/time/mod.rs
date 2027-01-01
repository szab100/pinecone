use crate::timeframe::exchange_timezone;
use chrono::{DateTime, Datelike, Days, FixedOffset, Months, NaiveDate, NaiveDateTime, Timelike};
use chrono_tz::Tz;
use pine_builtin_macro::BuiltinFunction;
use pine_core::{PineOutput, PineVersion, Timeframe, TimeframeUnit};
use pine_interpreter::{
    Builtin, BuiltinFn, BuiltinSignature, EvaluatedArg, Interpreter, RuntimeError, Value,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The `timenow` variable: the current UTC time in milliseconds. Unlike `time`
/// this is wall-clock rather than bar data, so it is re-read for every bar.
pub fn register_timenow<O: PineOutput>() -> Value<O> {
    // WebAssembly in a browser has no std clock (SystemTime::now panics there);
    // an editor analyzing a script there does not need the wall clock.
    if cfg!(all(target_arch = "wasm32", target_os = "unknown")) {
        return Value::Na;
    }
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since_epoch) => Value::Number(since_epoch.as_millis() as f64),
        // A clock set before 1970: report "unknown" rather than claim 1970.
        Err(_) => Value::Na,
    }
}

/// UNIX milliseconds (UTC) for the given date parts, or `None` if out of range.
fn ymd_to_millis(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    let date = NaiveDate::from_ymd_opt(y as i32, mo as u32, d as u32)?;
    let dt = date.and_hms_opt(h as u32, mi as u32, s as u32)?;
    Some(dt.and_utc().timestamp_millis())
}

/// Parse a date string (the `timestamp("01 Jan 2019 00:00")` form) to UNIX ms.
fn parse_date_string(s: &str) -> Option<i64> {
    let s = s.trim();
    const DATETIME_FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%d %b %Y %H:%M:%S",
        "%d %b %Y %H:%M",
    ];
    for fmt in DATETIME_FORMATS {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt.and_utc().timestamp_millis());
        }
    }
    const DATE_FORMATS: &[&str] = &["%Y-%m-%d", "%d %b %Y", "%d %B %Y"];
    for fmt in DATE_FORMATS {
        if let Ok(date) = NaiveDate::parse_from_str(s, fmt) {
            return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
        }
    }
    None
}

/// `timestamp(...)` — build a UNIX timestamp (ms) from date parts.
///
/// Handles the numeric form `timestamp(year, month, day, hour, minute, second)`,
/// in the exchange's timezone, the form `timestamp(tz, year, month, ...)`, and
/// the single date-string form `timestamp("01 Jan 2019 00:00")`.
fn timestamp_fn<O: PineOutput>() -> BuiltinFn<O> {
    Rc::new(|ctx: &mut Interpreter<O>, call_args| {
        let values: Vec<&Value<O>> = call_args
            .args
            .iter()
            .map(|arg| match arg {
                EvaluatedArg::Positional(v) => v,
                EvaluatedArg::Named { value, .. } => value,
            })
            .collect();

        // Single date-string form.
        if let [Value::String(s)] = values.as_slice() {
            return Ok(parse_date_string(s)
                .map(|ms| Value::Number(ms as f64))
                .unwrap_or(Value::Na));
        }

        // Numeric form, with an optional timezone in front of the numbers.
        let zone = match values.first() {
            Some(Value::String(zone)) => zone.clone(),
            _ => exchange_timezone(ctx),
        };
        let nums: Vec<i64> = values
            .iter()
            .filter_map(|v| v.as_number().ok().map(|n| n as i64))
            .collect();
        if nums.len() < 3 {
            return Ok(Value::Na);
        }
        let get = |i: usize| nums.get(i).copied().unwrap_or(0);
        Ok(
            ymd_to_millis(get(0), get(1), get(2), get(3), get(4), get(5))
                .map(|local| Value::Number(from_local(local, &zone) as f64))
                .unwrap_or(Value::Na),
        )
    })
}

/// A `"UTC"`/`"GMT"` timezone with an optional numeric offset (`"GMT-5"`,
/// `"UTC+05:30"`), as a fixed offset. `None` for anything else (an IANA name).
fn resolve_offset(tz: &str) -> Option<FixedOffset> {
    let rest = tz
        .strip_prefix("UTC")
        .or_else(|| tz.strip_prefix("GMT"))
        .unwrap_or(tz)
        .trim();
    if rest.is_empty() {
        return FixedOffset::east_opt(0);
    }
    let (sign, digits) = match rest.strip_prefix('+') {
        Some(digits) => (1, digits),
        None => (-1, rest.strip_prefix('-')?),
    };
    let (hours, minutes) = match digits.split_once(':') {
        Some((h, m)) => (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?),
        None => (digits.parse::<i32>().ok()?, 0),
    };
    FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// The instant `millis` (UNIX ms, UTC) as a local datetime in `tz`. `tz` accepts
/// a UTC offset (`""`, `"UTC"`, `"GMT-5"`, `"UTC+05:30"`) or an IANA name
/// (`"America/New_York"`); an unrecognised zone falls back to UTC.
pub(crate) fn datetime_at(millis: f64, tz: &str) -> Option<DateTime<FixedOffset>> {
    let utc = DateTime::from_timestamp_millis(millis as i64)?;
    let tz = tz.trim();
    if tz.is_empty() {
        return Some(utc.fixed_offset());
    }
    if let Some(offset) = resolve_offset(tz) {
        return Some(utc.with_timezone(&offset));
    }
    match tz.parse::<Tz>() {
        Ok(zone) => Some(utc.with_timezone(&zone).fixed_offset()),
        Err(_) => Some(utc.fixed_offset()),
    }
}

/// The instant at which clocks in `tz` read what a UTC clock reads at `local`.
fn from_local(local: i64, tz: &str) -> i64 {
    let offset = |at: i64| {
        datetime_at(at as f64, tz).map_or(0, |d| i64::from(d.offset().local_minus_utc()) * 1_000)
    };
    // Twice, for a guess that falls across a clock change.
    local - offset(local - offset(local))
}

// The date-part extractors, shared by the `x(time, timezone)` functions and the
// bare-value forms so the two can never disagree. `sunday = 1 … saturday = 7`.
fn year_of(ms: f64, tz: &str) -> Option<i64> {
    datetime_at(ms, tz).map(|d| d.year() as i64)
}
fn month_of(ms: f64, tz: &str) -> Option<i64> {
    datetime_at(ms, tz).map(|d| d.month() as i64)
}
fn dayofmonth_of(ms: f64, tz: &str) -> Option<i64> {
    datetime_at(ms, tz).map(|d| d.day() as i64)
}
fn dayofweek_of(ms: f64, tz: &str) -> Option<i64> {
    datetime_at(ms, tz).map(|d| d.weekday().num_days_from_sunday() as i64 + 1)
}
fn hour_of(ms: f64, tz: &str) -> Option<i64> {
    datetime_at(ms, tz).map(|d| d.hour() as i64)
}
fn minute_of(ms: f64, tz: &str) -> Option<i64> {
    datetime_at(ms, tz).map(|d| d.minute() as i64)
}
fn second_of(ms: f64, tz: &str) -> Option<i64> {
    datetime_at(ms, tz).map(|d| d.second() as i64)
}
fn weekofyear_of(ms: f64, tz: &str) -> Option<i64> {
    datetime_at(ms, tz).map(|d| d.iso_week().week() as i64)
}

/// Defines a `name(time, timezone)` date function returning an integer part (or
/// `na`). The timezone is optional and defaults to the exchange's.
macro_rules! date_fn {
    ($ident:ident, $name:literal, $extract:ident) => {
        #[derive(BuiltinFunction)]
        #[builtin(name = $name)]
        struct $ident {
            time: f64,
            #[arg(default = "")]
            timezone: String,
        }

        impl $ident {
            fn execute<O: PineOutput>(
                &self,
                ctx: &mut Interpreter<O>,
            ) -> Result<Value<O>, RuntimeError> {
                let exchange;
                let zone = if self.timezone.is_empty() {
                    exchange = exchange_timezone(ctx);
                    &exchange
                } else {
                    &self.timezone
                };
                Ok($extract(self.time, zone)
                    .map(Value::Int)
                    .unwrap_or(Value::Na))
            }
        }
    };
}

date_fn!(Year, "year", year_of);
date_fn!(Month, "month", month_of);
date_fn!(DayOfMonth, "dayofmonth", dayofmonth_of);
date_fn!(DayOfWeek, "dayofweek", dayofweek_of);
date_fn!(Hour, "hour", hour_of);
date_fn!(Minute, "minute", minute_of);
date_fn!(Second, "second", second_of);
date_fn!(Weekofyear, "weekofyear", weekofyear_of);

/// A date name that is both a function (`year(t)`) and a bare value (the current
/// bar's year, from the interpreter's `current_time`).
fn date_dual<O: PineOutput>(
    name: &str,
    call: BuiltinFn<O>,
    signature: &'static BuiltinSignature,
    extract: fn(f64, &str) -> Option<i64>,
) -> Value<O> {
    Value::Object {
        type_name: name.to_string(),
        fields: Rc::new(RefCell::new(HashMap::new())),
        call: Some(Builtin { call, signature }),
        value: Some(Rc::new(move |ctx: &mut Interpreter<O>| {
            Ok(ctx
                .current_time
                .and_then(|ms| extract(ms as f64, &exchange_timezone(ctx)))
                .map(Value::Int)
                .unwrap_or(Value::Na))
        })),
    }
}

/// Builds one `(name, date_dual)` entry from its function struct and extractor.
macro_rules! dual {
    ($name:literal, $struct:ident, $extract:ident) => {
        (
            $name.to_string(),
            date_dual(
                $name,
                Rc::new($struct::builtin_fn::<O>) as BuiltinFn<O>,
                $struct::signature(),
                $extract,
            ),
        )
    };
}

/// A `"0930-1600"` session: times of day, comma separated, each optionally with
/// the days it runs on (`:23456`, 1 = Sunday).
struct Session(Vec<(u32, u32, String)>);

impl Session {
    /// `days` are those of a part that names none, and none after it does.
    fn parse(spec: &str, days: &str) -> Option<Self> {
        let minute = |text: &str| {
            let (hours, minutes) = text.split_at_checked(2)?;
            let (hours, minutes): (u32, u32) = (hours.parse().ok()?, minutes.parse().ok()?);
            (hours <= 24 && minutes < 60).then_some(hours * 60 + minutes)
        };
        if spec == "24x7" {
            return Some(Self(vec![(0, 0, "1234567".into())]));
        }
        let mut days = days.to_string();
        let mut parts = Vec::new();
        for part in spec.split(',').rev() {
            let times = match part.split_once(':') {
                Some((times, own)) => {
                    days = own.to_string();
                    times
                }
                None => part,
            };
            let (start, end) = times.split_once('-')?;
            parts.push((minute(start)?, minute(end)?, days.clone()));
        }
        Some(Self(parts))
    }

    /// Whether a bar opening at `minute` of `weekday` is in the session. One
    /// that runs over midnight belongs to the day it ends on.
    fn contains(&self, minute: u32, weekday: u32) -> bool {
        self.0.iter().any(|(start, end, days)| {
            let on = |day: u32| days.contains(&day.to_string());
            if start < end {
                (*start..*end).contains(&minute) && on(weekday)
            } else if *start == 0 && *end == 0 {
                on(weekday)
            } else if minute >= *start {
                on(weekday % 7 + 1)
            } else {
                minute < *end && on(weekday)
            }
        })
    }

    /// Whether any of its days is `weekday`, which is all a daily bar can say.
    fn runs_on(&self, weekday: u32) -> bool {
        let day = weekday.to_string();
        self.0.iter().any(|(_, _, days)| days.contains(&day))
    }
}

/// The first instant of the `tf` period holding `ms`, and of the next one, on
/// the calendar of `tz`. Intraday periods count from the Unix epoch, as
/// `timeframe.change` does. Multiples of days and weeks count as one.
fn period_bounds(ms: i64, tz: &str, tf: &Timeframe) -> Option<(i64, i64)> {
    let months = match tf.unit {
        TimeframeUnit::Ticks => return None,
        TimeframeUnit::Seconds | TimeframeUnit::Minutes => {
            let length = tf.to_millis()?;
            let start = ms.div_euclid(length) * length;
            return Some((start, start + length));
        }
        TimeframeUnit::Monthly => Some(tf.multiplier.max(1)),
        _ => None,
    };
    let date = datetime_at(ms as f64, tz)?.date_naive();
    let (start, next) = match (tf.unit, months) {
        (_, Some(months)) => {
            let first = date.month0() / months * months;
            let start = NaiveDate::from_ymd_opt(date.year(), first + 1, 1)?;
            (start, start.checked_add_months(Months::new(months))?)
        }
        (TimeframeUnit::Weekly, _) => {
            let since = u64::from(date.weekday().num_days_from_monday());
            let start = date.checked_sub_days(Days::new(since))?;
            (start, start.checked_add_days(Days::new(7))?)
        }
        _ => (date, date.checked_add_days(Days::new(1))?),
    };
    let instant = |day: NaiveDate| {
        let local = day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
        Some(from_local(local, tz))
    };
    Some((instant(start)?, instant(next)?))
}

fn daily_or_longer(tf: &Timeframe) -> bool {
    !matches!(
        tf.unit,
        TimeframeUnit::Ticks | TimeframeUnit::Seconds | TimeframeUnit::Minutes
    )
}

/// `time(timeframe, session, timezone)` and `time_close` of the same: the open
/// (or close) of the `timeframe` period the bar is in, `na` if the bar opens
/// outside `session`. The `bars_back` forms are not modelled.
fn time_of<O: PineOutput>(ctx: &Interpreter<O>, args: &[EvaluatedArg<O>], close: bool) -> Value<O> {
    let arg = |index: usize, name: &str| {
        let found = args.iter().find_map(|a| match a {
            EvaluatedArg::Named { name: n, value } if n == name => Some(value),
            _ => None,
        });
        let positional = args.get(index).and_then(|a| match a {
            EvaluatedArg::Positional(value) => Some(value),
            _ => None,
        });
        match found.or(positional) {
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Series(series)) => match series.current.as_ref() {
                Value::String(text) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        }
    };
    let Some(now) = ctx.current_time else {
        return Value::Na;
    };
    let zone = arg(2, "timezone")
        .filter(|z| !z.is_empty())
        .unwrap_or_else(|| exchange_timezone(ctx));

    if let Some(spec) = arg(1, "session").filter(|s| !s.is_empty()) {
        let days = if ctx.version >= PineVersion::V5 {
            "1234567"
        } else {
            "23456"
        };
        let (Some(session), Some(at)) =
            (Session::parse(&spec, days), datetime_at(now as f64, &zone))
        else {
            return Value::Na;
        };
        let weekday = at.weekday().num_days_from_sunday() + 1;
        let inside = if daily_or_longer(&ctx.timeframe) {
            session.runs_on(weekday)
        } else {
            session.contains(at.hour() * 60 + at.minute(), weekday)
        };
        if !inside {
            return Value::Na;
        }
    }

    let other = arg(0, "timeframe")
        .and_then(|text| text.parse::<Timeframe>().ok())
        .filter(|tf| *tf != ctx.timeframe);
    match other {
        None if close => close_time(ctx),
        None => Value::Number(now as f64),
        Some(tf) => match period_bounds(now, &zone, &tf) {
            Some((start, next)) => Value::Number(if close { next } else { start } as f64),
            None => Value::Na,
        },
    }
}

/// The `time` name: a value (the bar's opening UNIX ms) and a function
/// (`time(timeframe, ...)`) at once.
pub fn register_time<O: PineOutput>() -> Value<O> {
    Value::Object {
        type_name: "time".to_string(),
        fields: Rc::new(RefCell::new(HashMap::new())),
        call: Some(Builtin::untyped(Rc::new(
            |ctx: &mut Interpreter<O>, args| Ok(time_of(ctx, &args.args, false)),
        ))),
        value: Some(Rc::new(|ctx: &mut Interpreter<O>| {
            Ok(ctx
                .current_time
                .map(|ms| Value::Number(ms as f64))
                .unwrap_or(Value::Na))
        })),
    }
}

/// The bar's closing UNIX ms: the last millisecond of the bar, i.e. its open time
/// plus the chart period, minus one.
fn close_time<O: PineOutput>(ctx: &Interpreter<O>) -> Value<O> {
    match (ctx.current_time, ctx.chart_period) {
        (Some(time), Some(period)) => Value::Number((time + period - 1) as f64),
        _ => Value::Na,
    }
}

/// The `time_close` name: a value (the bar's closing UNIX ms) and a function.
pub fn register_time_close<O: PineOutput>() -> Value<O> {
    Value::Object {
        type_name: "time_close".to_string(),
        fields: Rc::new(RefCell::new(HashMap::new())),
        call: Some(Builtin::untyped(Rc::new(
            |ctx: &mut Interpreter<O>, args| Ok(time_of(ctx, &args.args, true)),
        ))),
        value: Some(Rc::new(|ctx: &mut Interpreter<O>| Ok(close_time(ctx)))),
    }
}

/// The `time_tradingday` value: UTC midnight of the bar's date on the exchange.
pub fn register_time_tradingday<O: PineOutput>() -> Value<O> {
    Value::Object {
        type_name: "time_tradingday".to_string(),
        fields: Rc::new(RefCell::new(HashMap::new())),
        call: None,
        value: Some(Rc::new(|ctx: &mut Interpreter<O>| {
            const DAY_MS: i64 = 86_400_000;
            let zone = exchange_timezone(ctx);
            Ok(ctx
                .current_time
                .and_then(|ms| datetime_at(ms as f64, &zone))
                .map(|at| {
                    let local = at.naive_local().and_utc().timestamp_millis();
                    Value::Number((local.div_euclid(DAY_MS) * DAY_MS) as f64)
                })
                .unwrap_or(Value::Na))
        })),
    }
}

pub fn register_time_functions<O: PineOutput>() -> Vec<(String, Value<O>)> {
    vec![
        (
            "timestamp".to_string(),
            Value::BuiltinFunction(Builtin::untyped(timestamp_fn::<O>())),
        ),
        ("time".to_string(), register_time()),
        dual!("year", Year, year_of),
        dual!("month", Month, month_of),
        dual!("dayofmonth", DayOfMonth, dayofmonth_of),
        dual!("hour", Hour, hour_of),
        dual!("minute", Minute, minute_of),
        dual!("second", Second, second_of),
        dual!("weekofyear", Weekofyear, weekofyear_of),
    ]
}

/// The `dayofweek` name: a value (the current bar's day), a function
/// (`dayofweek(time)`), and a namespace (`dayofweek.monday` … constants) at once.
pub fn register_dayofweek<O: PineOutput>() -> Value<O> {
    let mut fields: HashMap<String, Value<O>> = HashMap::new();
    for (name, number) in [
        ("sunday", 1),
        ("monday", 2),
        ("tuesday", 3),
        ("wednesday", 4),
        ("thursday", 5),
        ("friday", 6),
        ("saturday", 7),
    ] {
        fields.insert(name.to_string(), Value::Int(number));
    }
    Value::Object {
        type_name: "dayofweek".to_string(),
        fields: Rc::new(RefCell::new(fields)),
        call: Some(Builtin {
            call: Rc::new(DayOfWeek::builtin_fn::<O>) as BuiltinFn<O>,
            signature: DayOfWeek::signature(),
        }),
        value: Some(Rc::new(|ctx: &mut Interpreter<O>| {
            Ok(ctx
                .current_time
                .and_then(|ms| dayofweek_of(ms as f64, &exchange_timezone(ctx)))
                .map(Value::Int)
                .unwrap_or(Value::Na))
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2021-01-01 00:00:00 UTC — a Friday.
    const NEW_YEAR_2021_UTC: f64 = 1_609_459_200_000.0;

    #[test]
    fn resolve_offset_parses_utc_and_gmt_forms() {
        assert_eq!(resolve_offset(""), FixedOffset::east_opt(0));
        assert_eq!(resolve_offset("UTC"), FixedOffset::east_opt(0));
        assert_eq!(resolve_offset("GMT"), FixedOffset::east_opt(0));
        assert_eq!(resolve_offset("GMT-5"), FixedOffset::east_opt(-5 * 3600));
        assert_eq!(resolve_offset("UTC+3"), FixedOffset::east_opt(3 * 3600));
        assert_eq!(
            resolve_offset("UTC+5:30"),
            FixedOffset::east_opt(5 * 3600 + 30 * 60)
        );
        // An IANA name is not an offset form.
        assert_eq!(resolve_offset("America/New_York"), None);
    }

    #[test]
    fn datetime_at_applies_offsets_and_iana_zones() {
        // UTC / empty: midnight.
        assert_eq!(hour_of(NEW_YEAR_2021_UTC, ""), Some(0));
        assert_eq!(minute_of(NEW_YEAR_2021_UTC, ""), Some(0));
        // A half-hour offset shifts hour and minute.
        assert_eq!(hour_of(NEW_YEAR_2021_UTC, "UTC+05:30"), Some(5));
        assert_eq!(minute_of(NEW_YEAR_2021_UTC, "UTC+05:30"), Some(30));
        // GMT-5 rolls back to the previous evening.
        assert_eq!(hour_of(NEW_YEAR_2021_UTC, "GMT-5"), Some(19));
        // An IANA zone (EST is -5 in January) matches the offset form.
        assert_eq!(hour_of(NEW_YEAR_2021_UTC, "America/New_York"), Some(19));
        // Timezone changes the weekday: Friday (6) in UTC, Thursday (5) at GMT-5.
        assert_eq!(dayofweek_of(NEW_YEAR_2021_UTC, ""), Some(6));
        assert_eq!(dayofweek_of(NEW_YEAR_2021_UTC, "GMT-5"), Some(5));
        // An unrecognised zone falls back to UTC rather than erroring.
        assert_eq!(hour_of(NEW_YEAR_2021_UTC, "Not/AZone"), Some(0));
    }
}
