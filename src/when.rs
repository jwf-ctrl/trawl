use crate::range::Point;
use crate::win;

const DAY: u32 = 86_400;
const MONTHS: [&str; 12] = [
    "january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november",
    "december",
];
const WEEKDAYS: [&str; 7] = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];

fn span(from: u32, end: u32) -> Point {
    Point::stretch(from.into(), end.into())
}

fn position(list: &[&str], text: &str) -> Option<usize> {
    list.iter().position(|name| *name == text || (text.len() == 3 && name.starts_with(text)))
}

fn next_month(year: u16, month: u16) -> (u16, u16) {
    if month == 12 { (year + 1, 1) } else { (year, month + 1) }
}

fn month_span(year: u16, month: u16) -> Option<Point> {
    let (next_year, next) = next_month(year, month);
    Some(span(win::local_midnight(year, month, 1)?, win::local_midnight(next_year, next, 1)?))
}

fn days(midnight: u32, from: i64, end: i64) -> Option<Point> {
    let start_of = |day: i64| {
        let noon = midnight as i64 + day * DAY as i64 + DAY as i64 / 2;
        let date = win::to_local(u32::try_from(noon).ok()?);
        win::local_midnight(date.year, date.month, date.day)
    };
    Some(span(start_of(from)?, start_of(end)?))
}

fn named(text: &str, now: u32) -> Option<Point> {
    let today = win::to_local(now);
    let midnight = win::local_midnight(today.year, today.month, today.day)?;
    let monday = -((today.weekday as i64 + 6) % 7);
    Some(match text {
        "today" => days(midnight, 0, 1)?,
        "yesterday" => days(midnight, -1, 0)?,
        "tomorrow" => days(midnight, 1, 2)?,
        "thisweek" => days(midnight, monday, monday + 7)?,
        "lastweek" => days(midnight, monday - 7, monday)?,
        "thismonth" => month_span(today.year, today.month)?,
        "lastmonth" if today.month == 1 => month_span(today.year - 1, 12)?,
        "lastmonth" => month_span(today.year, today.month - 1)?,
        "thisyear" => date(&[today.year.to_string().as_str()])?,
        "lastyear" => date(&[(today.year - 1).to_string().as_str()])?,
        "unknown" => span(0, 1),
        _ => {
            if let Some(month) = position(&MONTHS, text) {
                let month = month as u16 + 1;
                return month_span(if month > today.month { today.year - 1 } else { today.year }, month);
            }
            let back = (today.weekday as i64 + 7 - position(&WEEKDAYS, text)? as i64) % 7;
            days(midnight, -back, 1 - back)?
        }
    })
}

fn recent(text: &str, now: u32) -> Option<Point> {
    let rest = text.strip_prefix("last").or_else(|| text.strip_prefix("past"))?;
    let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let count: u32 = if digits == 0 { 1 } else { rest[..digits].parse().ok()? };
    let unit = match &rest[digits..] {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "min" | "m" | "minute" | "minutes" | "mins" => 60,
        "h" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => DAY,
        "w" | "week" | "weeks" => DAY * 7,
        "mo" | "month" | "months" => DAY * 30,
        "y" | "year" | "years" => DAY * 365,
        _ => return None,
    };
    Some(Point::since(now.saturating_sub(count.saturating_mul(unit)).into()))
}

fn date(parts: &[&str]) -> Option<Point> {
    let year: u16 = parts.first()?.parse().ok()?;
    if !(1970..=2105).contains(&year) {
        return None;
    }
    let number = |text: &str| text.parse::<u16>().ok();
    match *parts {
        [_] => Some(span(win::local_midnight(year, 1, 1)?, win::local_midnight(year + 1, 1, 1)?)),
        [_, month] => month_span(year, number(month).filter(|month| (1..=12).contains(month))?),
        [_, month, day] => days(win::local_midnight(year, number(month)?, number(day)?)?, 0, 1),
        _ => None,
    }
}

fn at_time(day: Point, time: &str) -> Option<Point> {
    let parts: Vec<u16> = time.split(':').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    let (clock, step) = match *parts.as_slice() {
        [hour] => ([hour, 0, 0], 3600),
        [hour, minute] => ([hour, minute, 0], 60),
        [hour, minute, second] => ([hour, minute, second], 1),
        _ => return None,
    };
    let date = win::to_local(day.start() as u32);
    let from = win::from_local(date.year, date.month, date.day, clock)?;
    Some(span(from, from.saturating_add(step)))
}

pub fn point(text: &str, now: u32) -> Option<Point> {
    let lower = text.to_ascii_lowercase();
    if let Some(found) = named(&lower, now).or_else(|| recent(&lower, now)) {
        return Some(found);
    }
    if let Some((day, time)) = lower.split_once('t') {
        return at_time(point(day, now)?, time);
    }
    let split: Vec<&str> = lower.split(['-', '.', '/']).collect();
    if split[0].len() == 4 {
        return date(&split);
    }
    match *split.as_slice() {
        [month, year] if year.len() == 4 => date(&[year, month]),
        [a, b, year] if year.len() == 4 => {
            let day_first = lower.contains('.') || a.parse::<u16>().is_ok_and(|a| a > 12) || win::is_day_first();
            if day_first { date(&[year, b, a]) } else { date(&[year, a, b]) }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::range::Range;

    fn stretch(text: &str, now: u32) -> Option<(u64, u64)> {
        Range::parse(text, |text| point(text, now)).map(|range| (range.low, range.high + 1))
    }

    #[test]
    fn days_follow_each_other_when_the_clocks_change() {
        let mut before = stretch("2025-12-31", 0).unwrap();
        for month in 1..=12 {
            for day in 1..=31 {
                let text = format!("2026-{month}-{day}");
                let Some(date) = stretch(&text, 0) else { continue };
                assert_eq!(date.0, before.1, "{text}");
                for hour in [6, 12, 23] {
                    let from = stretch(&format!("{text}t{hour}"), 0).unwrap().0 as u32;
                    assert_eq!((win::to_local(from).day, win::to_local(from).hour), (day, hour), "{text}");
                }
                let noon = date.0 as u32 + DAY / 2;
                assert_eq!(stretch("yesterday", noon).unwrap().0, before.0, "{text}");
                assert_eq!(stretch("today", noon).unwrap().1, date.1, "{text}");
                assert_eq!(stretch("tomorrow", noon).unwrap().0, date.1, "{text}");
                let (last, this) = (stretch("lastweek", noon).unwrap(), stretch("thisweek", noon).unwrap());
                assert_eq!((last.1, win::to_local(this.0 as u32).hour), (this.0, 0), "{text}");
                before = date;
            }
        }
        assert!(["2026-02-30", "2026-03-01t24", "2026-03-01t12:60", "2026-03-01t1:2:3:4"].iter().all(|text| stretch(text, 0).is_none()));
        assert_eq!(before.1, stretch("2027", 0).unwrap().0);
    }
}
