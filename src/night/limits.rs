//! What an agent says when it hits its usage limit, and when the limit lifts.
//!
//! A limit message ends an agent's turn; its task goes back in the queue and
//! the agent returns when its window resets. The patterns are matched only
//! near the end of what the agent printed, or after a failed exit, so a reply
//! that merely mentions "the rate limiter" is not a limit.

use std::sync::LazyLock;

use regex::Regex;
use time::{Date, Duration, Month, OffsetDateTime, Time};

/// Limit wording shared by every agent.
pub(crate) const COMMON_PATTERNS: &[&str] = &[
    r"(?i)hit your (?:[\w-]+ ){0,3}limit",
    r"(?i)\b(?:usage|session|hour|weekly|go|plan) limit reached",
    r"(?im)rate[- ](?:limit (?:exceeded|reached)|limited(?:\s+(?:you|by)\b|[[:punct:]]|\s*$))",
    r"(?im)(?:^|error:?\s*)quota (?:exceeded|exhausted)",
    r"(?i)exceeded your current quota",
    r#"(?i)(?:"resource_exhausted"|resource_exhausted:)"#,
    r"(?i)(?:weekly|daily|monthly) limit (?:(?:was|has been) )?(?:reached|exceeded)",
];

/// A limit only after the agent failed: a reply about a 429 it handled is not one.
const FAILURE_ONLY_PATTERNS: &[&str] = &[
    r"(?i)too many requests",
    r"(?i)\b(?:(?:error|status|code|http)(?:\s+code)?\W{0,3}|http/[\d.]+\s+)429\b",
];

/// Bytes of the reply's end that are read for a limit message.
const WINDOW_BYTES: usize = 3000;
/// The subject of the exhaustion phrase may start just before the window.
const SUBJECT_CONTEXT_BYTES: usize = 32;

static ACCOUNT_EXHAUSTION: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:you(?:['’]re| are(?: all)?|['’]ve run| have run| ran)|your (?:account|workspace) is) (out of (?:credits|tokens|usage))\b",
    )
    .ok()
});
static EPOCH: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?:\||resets?_at"?\s*[:=]\s*)(\d{10})\b"#).ok());
static DATED: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:try again|retry) (?:at|after)|resets? at|available at)\s+(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2})(?::(\d{2})(?:\.\d+)?)?\s*(?:(?:UTC)?([+-][0-9]{2}:?[0-9]{2})|UTC|Z)\b",
    )
    .ok()
});
static WITHIN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:try again in|resets? in|refresh(?:es)? in|available in|retry in|retry after|try again after|wait|pausing [^.\n]{0,40}?\bfor)\s+~?((?:\d+(?:\.\d+)?\s*[a-z]+(?:[\s,]+(?:and\s+)?)?)+)",
    )
    .ok()
});
static PART: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*([a-z]+)").ok());
static CLOCK: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:resets?|reset at|try again at|available at|continuing(?: automatically)? at|until)\s+(?:on\s+)?(?:at\s+)?(?:(?P<weekday>(?:mon|tue|wed|thu|fri|sat|sun)[a-z]*)\s+)?(?:(?P<month>jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?\s+(?P<day>\d{1,2})(?:st|nd|rd|th)?(?:,?\s+(?P<year>\d{4}))?,?\s+(?:at\s+)?)?(?P<hour>\d{1,2})(?::(?P<minute>\d{2}))?\s*(?P<ampm>[ap]\.?m\.?)?",
    )
    .ok()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitStatus {
    Ok,
    Failed,
}

pub(crate) struct Matcher {
    patterns: Vec<Regex>,
    failure_patterns: Vec<Regex>,
}

impl Matcher {
    pub(crate) fn new(extra: &[String]) -> Matcher {
        let mut patterns: Vec<Regex> = COMMON_PATTERNS
            .iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect();
        for p in extra {
            // An empty pattern matches any reply, so it would count every run as a limit.
            if p.trim().is_empty() {
                continue;
            }
            if let Ok(re) = Regex::new(p) {
                patterns.push(re);
            }
        }
        let failure_patterns = FAILURE_ONLY_PATTERNS
            .iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect();
        Matcher {
            patterns,
            failure_patterns,
        }
    }

    /// Whether the reply that ended in `tail` says the agent hit its limit.
    /// `total_len` is the whole reply's length: a long successful reply that
    /// mentions a limit early on is a finished task, not a limit.
    pub(crate) fn hit(&self, tail: &str, exit: ExitStatus, total_len: u64) -> bool {
        if exit == ExitStatus::Ok && total_len > 4096 {
            return false;
        }
        let window = last_chars(tail, WINDOW_BYTES);
        if self.patterns.iter().any(|re| re.is_match(window)) {
            return true;
        }
        if exit == ExitStatus::Failed && self.failure_patterns.iter().any(|re| re.is_match(window))
        {
            return true;
        }
        // The subject may cross the cutoff. The exhaustion phrase must start inside the window.
        let context = last_chars(tail, WINDOW_BYTES + SUBJECT_CONTEXT_BYTES);
        let window_start = context.len() - window.len();
        ACCOUNT_EXHAUSTION.as_ref().is_some_and(|pattern| {
            pattern.captures_iter(context).any(|captures| {
                captures
                    .get(1)
                    .is_some_and(|phrase| phrase.start() >= window_start)
            })
        })
    }
}

fn last_chars(text: &str, n: usize) -> &str {
    if text.len() <= n {
        return text;
    }
    let mut start = text.len() - n;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// When the limit a message names lifts: a Unix timestamp, a dated deadline
/// (`Try again at 2026-12-14 09:00:00 UTC`), a span (`resets in 1h 20m`), or
/// the next wall-clock time (`resets 3am`, `resets Nov 25 at 9am`), in the
/// local offset of `now`. None when the message names none of these.
pub(crate) fn parse_reset(text: &str, now: OffsetDateTime) -> Option<OffsetDateTime> {
    let text = last_chars(text, WINDOW_BYTES);

    let epoch = EPOCH
        .as_ref()
        .and_then(|epoch| epoch.captures_iter(text).last());
    if let Some(secs) = epoch {
        let secs: i64 = secs[1].parse().ok()?;
        return OffsetDateTime::from_unix_timestamp(secs)
            .ok()
            .map(|at| at.to_offset(now.offset()));
    }

    // Only a later, valid wait can supersede the last valid dated deadline.
    let mut reset = None;
    let mut remaining = text;
    if let Some(dated) = DATED.as_ref() {
        for c in dated.captures_iter(text) {
            if let Some(deadline) = dated_deadline(&c) {
                reset = Some(deadline);
                remaining = &text[c.get(0)?.end()..];
            }
        }
    }
    if let Some(within) = WITHIN.as_ref() {
        for c in within.captures_iter(remaining) {
            let Some(part) = PART.as_ref() else {
                break;
            };
            // `[a-z]+` stops at a digit, so spans like `1h30m`, `6m0s` and `1m12.5s`
            // split into their parts. The sum is taken in microseconds so decimals like
            // 0.1h pick up no float noise, then rounded up to whole seconds.
            let mut micros: i64 = 0;
            for p in part.captures_iter(&c[1]) {
                let n: f64 = p[1].parse().unwrap_or(0.0);
                let unit_secs = match p[2].to_ascii_lowercase().as_str() {
                    "d" | "day" | "days" => 86_400.0,
                    "h" | "hr" | "hrs" | "hour" | "hours" => 3_600.0,
                    "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
                    "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
                    "ms" => 0.001,
                    // `try again in 3 files`: not a span.
                    _ => {
                        micros = 0;
                        break;
                    }
                };
                micros = micros.saturating_add((n * unit_secs * 1e6).round() as i64);
            }
            if micros > 0 {
                let seconds = Duration::seconds((micros + 999_999) / 1_000_000);
                if let Some(at) = now.checked_add(seconds) {
                    reset = Some(at);
                }
            }
        }
    }
    if reset.is_some() {
        return reset;
    }

    CLOCK
        .as_ref()?
        .captures_iter(text)
        .filter_map(|c| parse_clock_capture(&c, now))
        .last()
}

/// The deadline a dated match names, in the zone it gives or UTC.
fn dated_deadline(c: &regex::Captures<'_>) -> Option<OffsetDateTime> {
    let date = Date::from_calendar_date(
        c[1].parse().ok()?,
        Month::try_from(c[2].parse::<u8>().ok()?).ok()?,
        c[3].parse().ok()?,
    )
    .ok()?;
    let time = Time::from_hms(
        c[4].parse().ok()?,
        c[5].parse().ok()?,
        c.get(6)
            .map(|s| s.as_str().parse().ok())
            .unwrap_or(Some(0))?,
    )
    .ok()?;
    let offset = match c.get(7) {
        Some(offset) => offset_of(offset.as_str())?,
        None => time::UtcOffset::UTC,
    };
    Some(date.with_time(time).assume_offset(offset))
}

/// `+03`, `+03:00` or `-0300` as an offset.
fn offset_of(text: &str) -> Option<time::UtcOffset> {
    let (sign, rest) = match text.split_at(1) {
        ("+", rest) => (1, rest),
        ("-", rest) => (-1, rest),
        _ => return None,
    };
    let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
    let (hours, minutes) = match digits.len() {
        2 => (digits.as_str(), "0"),
        4 => (digits.get(..2)?, digits.get(2..)?),
        _ => return None,
    };
    let seconds = sign * (hours.parse::<i32>().ok()? * 3600 + minutes.parse::<i32>().ok()? * 60);
    time::UtcOffset::from_whole_seconds(seconds).ok()
}

/// The reset time a `CLOCK` match names: a clock time today or on a coming
/// day, or a dated one. A clock time without a date is the first time it
/// comes round after `now`, so a weekly window that resets on a Wednesday
/// reads `Wed 09:00`, not a bare `09:00` that looks like this morning.
fn parse_clock_capture(c: &regex::Captures<'_>, now: OffsetDateTime) -> Option<OffsetDateTime> {
    let mut hour: u8 = c.name("hour")?.as_str().parse().ok()?;
    let minutes: Option<u8> = c.name("minute").and_then(|m| m.as_str().parse().ok());
    let minute = match c.name("ampm").map(|m| m.as_str().to_ascii_lowercase()) {
        Some(ampm) if ampm.starts_with('p') && hour < 12 => {
            hour += 12;
            minutes.unwrap_or(0)
        }
        Some(ampm) if ampm.starts_with('a') && hour == 12 => {
            hour = 0;
            minutes.unwrap_or(0)
        }
        Some(_) => minutes.unwrap_or(0),
        // A bare number with no minutes and no am/pm is not a clock time.
        None => minutes?,
    };
    let time = Time::from_hms(hour, minute, 0).ok()?;
    let offset = now.offset();
    let (month, day) = match (c.name("month"), c.name("day")) {
        (Some(month), Some(day)) => (Some(month), Some(day)),
        _ => (None, None),
    };
    let Some(month) = month else {
        // A weekday (`resets Mon 12:00am`, Claude Code's weekly limit) is the
        // next such day whose time is still ahead.
        let wanted = c.name("weekday").map(|w| weekday_number(w.as_str()));
        let mut date = Some(now.date());
        for _ in 0..8 {
            let day = date?;
            let candidate = day.with_time(time).assume_offset(offset);
            let weekday_matches =
                wanted.is_none_or(|wanted| day.weekday().number_from_monday() == wanted);
            if candidate > now && weekday_matches {
                return Some(candidate);
            }
            date = day.next_day();
        }
        return None;
    };
    let month = Month::try_from(month_number(month.as_str())?).ok()?;
    let day: u8 = day.and_then(|d| d.as_str().parse().ok())?;
    // Codex writes the year (`Dec 14th, 2026 9:00 AM`); without one, a
    // date that has passed is next year's.
    let date = match c.name("year") {
        Some(year) => Date::from_calendar_date(year.as_str().parse().ok()?, month, day).ok()?,
        None => {
            let this_year = Date::from_calendar_date(now.year(), month, day).ok()?;
            if this_year < now.date() - Duration::days(1) {
                Date::from_calendar_date(now.year() + 1, month, day).ok()?
            } else {
                this_year
            }
        }
    };
    Some(date.with_time(time).assume_offset(offset))
}

/// `mon`..`sun` as `time`'s weekday number, Monday 1.
fn weekday_number(name: &str) -> u8 {
    const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    WEEKDAYS
        .iter()
        .position(|day| name.to_ascii_lowercase().starts_with(day))
        .map_or(0, |i| i as u8 + 1)
}

fn month_number(name: &str) -> Option<u8> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    MONTHS
        .iter()
        .position(|m| name.to_ascii_lowercase().starts_with(m))
        .and_then(|i| u8::try_from(i + 1).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn at(hour: u8, minute: u8) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(8)
            .unwrap()
            .replace_time(Time::from_hms(hour, minute, 0).unwrap())
    }

    #[test]
    fn a_429_is_a_limit_only_as_an_http_status() {
        let m = Matcher::new(&[]);
        for text in [
            "Error: 429 Too Many Requests",
            "error 429",
            "HTTP 429",
            "HTTP/1.1 429 Too Many Requests",
            "status: 429",
            "status code 429",
            r#"{"error": {"code": 429, "message": "slow down"}}"#,
        ] {
            assert!(m.hit(text, ExitStatus::Failed, 80), "{text}");
        }
        for text in [
            "Fixed #429: the upload form now checks the file size.",
            "Fix issue 429 in the upload form",
            "Reviewed PR 429 and left two comments.",
            "Can now decode 429 files.",
        ] {
            assert!(!m.hit(text, ExitStatus::Ok, 80), "{text}");
            assert!(!m.hit(text, ExitStatus::Failed, 80), "{text}");
        }
        for reply in [
            "The login endpoint now returns status 429 after 5 failed tries. Tests pass.",
            "Clients that send too many requests now get a Retry-After header. Tests pass.",
        ] {
            assert!(!m.hit(reply, ExitStatus::Ok, reply.len() as u64), "{reply}");
        }
    }

    #[test]
    fn detects_limits_only_near_the_end_or_on_failure() {
        let m = Matcher::new(&[]);
        assert!(m.hit(
            "Claude AI usage limit reached|1796000000",
            ExitStatus::Failed,
            40
        ));
        assert!(m.hit("You've hit your limit · resets 3am", ExitStatus::Failed, 60));
        assert!(!m.hit("all done", ExitStatus::Failed, 8));
        for reply in [
            "Added a usage limit to each API key. Tests pass.",
            "Show a banner when the team is out of credits. Tests pass.",
            "The gRPC client now retries RESOURCE_EXHAUSTED with backoff. Tests pass.",
            "The sync now shows a friendly error when Drive says quota exceeded. Tests pass.",
            "The upload form now shows a Limit reached badge when the folder is full. Tests pass.",
            "Rate-limited the login endpoint to 5 tries a minute. Tests pass.",
        ] {
            assert!(!m.hit(reply, ExitStatus::Ok, reply.len() as u64), "{reply}");
        }
        assert!(m.hit(
            "[API Error: Quota exceeded for quota metric 'Generate Content API requests per minute']",
            ExitStatus::Failed,
            88,
        ));
        for (text, exit) in [
            ("You're out of credits.", ExitStatus::Failed),
            ("You’re out of credits.", ExitStatus::Failed),
            ("Your account is out of credits.", ExitStatus::Failed),
            ("You are all out of credits.", ExitStatus::Failed),
            (
                "You have run out of usage for this month.",
                ExitStatus::Failed,
            ),
            ("You've run out of tokens.", ExitStatus::Ok),
            ("You’ve run out of tokens.", ExitStatus::Ok),
        ] {
            assert!(m.hit(text, exit, text.len() as u64), "{text}");
        }
        for reply in [
            "Added a daily limit to password reset emails. Tests pass.",
            "Lowered the monthly limit for free accounts to 50 exports. Tests pass.",
            "Users now see a banner when the daily limit is reached. Tests pass.",
        ] {
            assert!(!m.hit(reply, ExitStatus::Ok, reply.len() as u64), "{reply}");
        }
        let long = format!(
            "{}\nadded a rate limiter, fixed usage limit docs",
            "x".repeat(5000)
        );
        assert!(!m.hit(&long, ExitStatus::Ok, long.len() as u64));
    }

    #[test]
    fn account_exhaustion_can_start_before_the_match_window() {
        let m = Matcher::new(&[]);
        let padding = "x".repeat(WINDOW_BYTES - "out of credits.\n".len());
        for warning in [
            "You're out of credits.",
            "You’re out of credits.",
            "Your account is out of credits.",
            "You are all out of credits.",
        ] {
            let reply = format!("{warning}\n{padding}");
            assert!(
                m.hit(&reply, ExitStatus::Failed, reply.len() as u64),
                "{warning}"
            );
            let older = format!("{reply}x");
            assert!(
                !m.hit(&older, ExitStatus::Failed, older.len() as u64),
                "{warning}"
            );
        }
        let reply = format!("The team is out of credits.\n{padding}");
        assert!(!m.hit(&reply, ExitStatus::Failed, reply.len() as u64));
    }

    #[test]
    fn custom_patterns_and_empty_ones() {
        let m = Matcher::new(&["out of juice".to_string(), "  ".to_string()]);
        assert!(m.hit("agent: out of juice", ExitStatus::Failed, 20));
        assert!(!m.hit("all good", ExitStatus::Failed, 20));
    }

    #[test]
    fn reset_times_in_the_usage_limit_dialogs_of_claude_code_and_codex_parse() {
        // Tuesday 2026-12-08, 14:00 local.
        let now = at(14, 0);
        // Claude Code, while it waits for a claude.ai limit and when it reports one:
        // https://code.claude.com/docs/en/interactive-mode#wait-for-a-usage-limit-to-reset
        // https://code.claude.com/docs/en/errors#youve-hit-your-session-limit
        assert_eq!(
            parse_reset("Usage limit reached · limit resets 3:45pm", now),
            Some(at(15, 45))
        );
        assert_eq!(
            parse_reset("Continuing automatically at 3:45pm · esc to cancel", now),
            Some(at(15, 45))
        );
        assert_eq!(
            parse_reset("You've hit your session limit · resets 3:00pm", now),
            Some(at(15, 0))
        );
        assert_eq!(
            parse_reset(
                "You’ve hit your weekly limit · resets Mon 12:00am · /usage to see more",
                now
            ),
            Some(at(0, 0) + Duration::days(6)),
            "the next Monday is 2026-12-14"
        );
        // Codex 0.177.1 (agent-signals fact 098) and the 2025 form of its notice.
        assert_eq!(
            parse_reset(
                "■ You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at 10:21 PM.",
                now
            ),
            Some(at(22, 21))
        );
        assert_eq!(
            parse_reset("⚠ 5h limit: only <1% left · resets at 22:21", now),
            Some(at(22, 21))
        );
        assert_eq!(
            parse_reset(
                "You've hit your usage limit. Upgrade to Pro (https://openai.com/chatgpt/pricing) or try again in 2 hours 15 minutes.",
                now
            ),
            Some(at(16, 15))
        );
        // A time that already passed today is tomorrow's.
        assert_eq!(
            parse_reset("You've hit your session limit · resets 9am", now),
            Some(at(9, 0) + Duration::days(1))
        );
    }

    #[test]
    fn reset_times_read_from_every_shape_a_limit_message_uses() {
        let now = at(23, 41);
        let tomorrow = Duration::days(1);
        assert_eq!(
            parse_reset("limit reached|1796000000", now).map(|t| t.unix_timestamp()),
            Some(1_796_000_000)
        );
        assert_eq!(
            parse_reset("resets_at: 1796000000", now).map(|t| t.unix_timestamp()),
            Some(1_796_000_000)
        );
        assert_eq!(
            parse_reset("Try again at 2026-12-09 07:00:00 UTC.", now),
            Some(at(7, 0) + tomorrow)
        );
        assert_eq!(
            parse_reset("Try again at 2026-12-09T10:00:00.000Z", now),
            Some(at(10, 0) + tomorrow)
        );
        assert_eq!(parse_reset("resets 3am", now), Some(at(3, 0) + tomorrow));
        assert_eq!(parse_reset("resets 11pm", now), Some(at(23, 0) + tomorrow));
        assert_eq!(
            parse_reset("resets 12:30am", now),
            Some(at(0, 30) + tomorrow)
        );
        assert_eq!(
            parse_reset("Your limit resets Nov 25 at 9am", now),
            Some(
                Date::from_calendar_date(2027, Month::November, 25)
                    .unwrap()
                    .with_time(Time::from_hms(9, 0, 0).unwrap())
                    .assume_utc()
            )
        );
        assert_eq!(
            parse_reset("resets Dec 14th, 2026 9:00 AM", now),
            Some(
                Date::from_calendar_date(2026, Month::December, 14)
                    .unwrap()
                    .with_time(Time::from_hms(9, 0, 0).unwrap())
                    .assume_utc()
            )
        );
        assert_eq!(
            parse_reset("resets in 1h 20m", now),
            Some(now + Duration::minutes(80))
        );
        assert_eq!(
            parse_reset("Try again in 1h30m", now),
            Some(now + Duration::minutes(90))
        );
        assert_eq!(
            parse_reset("pausing 2 pending messages for 5 minutes", now),
            Some(now + Duration::minutes(5))
        );
        assert_eq!(
            parse_reset("resets in 45 minutes", now),
            Some(now + Duration::minutes(45))
        );
        assert_eq!(
            parse_reset("Try again in 1m12.5s", now),
            Some(now + Duration::seconds(73))
        );
        assert_eq!(parse_reset("try again in 3 files", now), None);
        assert_eq!(parse_reset("resets 3", now), None);
        assert_eq!(parse_reset("no reset here", now), None);
        // A time later today is today's.
        assert_eq!(parse_reset("resets 11:50pm", now), Some(at(23, 50)));
    }

    #[test]
    fn offsets_with_a_zone_are_honored() {
        let now = at(23, 41);
        // 09:00 at +03:00 is 06:00 UTC on this clock (which is UTC in the test).
        assert_eq!(
            parse_reset("Try again at 2026-12-09 09:00:00+03:00", now),
            Some(at(6, 0) + Duration::days(1))
        );
        assert_eq!(
            parse_reset("Try again at 2026-12-09 09:00:00 -0300", now),
            Some(at(12, 0) + Duration::days(1))
        );
    }
}
