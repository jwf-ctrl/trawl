#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Range {
    pub low: u64,
    pub high: u64,
}

const NOTHING: Range = Range { low: 1, high: 0 };

impl Range {
    #[inline]
    pub fn holds(&self, value: u64) -> bool {
        value >= self.low && value <= self.high
    }

    pub fn parse(text: &str, point: impl Fn(&str) -> Option<Point>) -> Option<Range> {
        if let Some(rest) = text.strip_prefix(">=") {
            return Some(Range { low: point(rest)?.from, high: u64::MAX });
        }
        if let Some(rest) = text.strip_prefix('>') {
            return Some(Range { low: point(rest)?.after, high: u64::MAX });
        }
        if let Some(rest) = text.strip_prefix("<=") {
            return Some(Range { low: 0, high: point(rest)?.upto });
        }
        if let Some(rest) = text.strip_prefix('<') {
            return Some(point(rest)?.from.checked_sub(1).map_or(NOTHING, |high| Range { low: 0, high }));
        }
        let text = text.strip_prefix('=').unwrap_or(text);
        if let Some((low, high)) = text.split_once("..") {
            let low = if low.is_empty() { 0 } else { point(low)?.from };
            let high = if high.is_empty() { u64::MAX } else { point(high)?.upto };
            return Some(Range { low, high });
        }
        let found = point(text)?;
        Some(Range { low: found.from, high: found.through })
    }
}

#[derive(Clone, Copy)]
pub struct Point {
    from: u64,
    through: u64,
    after: u64,
    upto: u64,
}

impl Point {
    pub fn exact(value: u64) -> Point {
        Point::rounded(value, 1)
    }

    pub fn rounded(value: u64, step: u64) -> Point {
        let through = value.saturating_add(step.saturating_sub(1));
        Point { from: value, through, after: value.saturating_add(1), upto: value }
    }

    pub fn stretch(from: u64, end: u64) -> Point {
        let last = end.saturating_sub(1);
        Point { from, through: last, after: end, upto: last }
    }

    pub fn since(from: u64) -> Point {
        Point { from, through: u64::MAX, after: from, upto: u64::MAX }
    }

    pub fn start(&self) -> u64 {
        self.from
    }
}
