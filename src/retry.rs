//! What the runner does with a turn the harness failed: a refusal for a model limit or an
//! overload is a wait on the model account, retried after the reset the error states (or with
//! a capped backoff); any other failure is retried a few times with a short backoff. Both are
//! bounded; past the bound the runner gives up on the item. Until the operator suspends a
//! runner that waits on the model account, the runner stays awake through the whole wait and
//! holds its worker slot all that time.

use std::time::{Duration, SystemTime};

/// What `waiting_for` says while a turn waits on a model limit.
pub const MODEL_ACCOUNT: &str = "model_account";

/// Added to a reset the error states, so the retry does not land a moment too early.
const RESET_MARGIN: Duration = Duration::from_secs(1);
/// The longest reset taken as stated; a longer one is read as no reset at all, and the turn
/// backs off as for an unstated one, within `limit_wait`.
const RESET_CAP: Duration = Duration::from_secs(8 * 24 * 3600);
/// The first wait on a model limit that states no reset, doubled for each one in a row.
const LIMIT_FIRST: Duration = Duration::from_secs(60);
const LIMIT_CAP: Duration = Duration::from_secs(30 * 60);
/// The longest wait after any other failure.
const OTHER_CAP: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A model limit or overload (429, 529, "rate limit", "overloaded", "usage limit"), with
    /// the reset the error states, if it states one.
    ModelLimit {
        reset: Option<Duration>,
    },
    Other,
}

impl Cause {
    pub fn name(self) -> &'static str {
        match self {
            Cause::ModelLimit { .. } => "model_limit",
            Cause::Other => "failure",
        }
    }
}

/// How the runner retries a failed turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// Retries of a turn that failed for anything but a model limit.
    pub turn_retries: u32,
    /// The wait before the first of those, doubled for each one after.
    pub first_backoff: Duration,
    /// Retries of a turn refused by a model limit.
    pub limit_retries: u32,
    /// How long, from its first failure, a turn may wait on model limits in all.
    pub limit_wait: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            turn_retries: 2,
            first_backoff: Duration::from_secs(15),
            limit_retries: 10,
            limit_wait: Duration::from_secs(6 * 3600),
        }
    }
}

/// The failures of the turn so far; set back once a turn ends without one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tries {
    pub other: u32,
    pub limit: u32,
    pub first_failure: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Send the turn again after `after`; it is retry `n` of at most `of`.
    Retry {
        after: Duration,
        n: u32,
        of: u32,
    },
    GiveUp(String),
}

impl Policy {
    pub fn decide(&self, tries: &mut Tries, cause: Cause, now: SystemTime) -> Decision {
        let first = *tries.first_failure.get_or_insert(now);
        match cause {
            Cause::ModelLimit { reset } => {
                tries.limit += 1;
                let n = tries.limit;
                if n > self.limit_retries {
                    return Decision::GiveUp(format!(
                        "the turn was refused by a model limit {n} times in a row"
                    ));
                }
                let after = match reset {
                    Some(r) => r.saturating_add(RESET_MARGIN),
                    None => backoff(LIMIT_FIRST, n, LIMIT_CAP),
                };
                // A stated reset is waited out however long it is (up to `RESET_CAP`). Until
                // the operator suspends a runner that waits on the model account, the runner
                // is awake and holds its worker slot for the whole wait. The bound in time is
                // for guessed waits only.
                let waited = now.duration_since(first).unwrap_or_default();
                if reset.is_none() && waited.saturating_add(after) > self.limit_wait {
                    return Decision::GiveUp(format!(
                        "the turn would wait on model limits for more than {}s in all",
                        self.limit_wait.as_secs()
                    ));
                }
                Decision::Retry {
                    after,
                    n,
                    of: self.limit_retries,
                }
            }
            Cause::Other => {
                tries.other += 1;
                let n = tries.other;
                if n > self.turn_retries {
                    return Decision::GiveUp(format!(
                        "the turn failed {} times",
                        self.turn_retries + 1
                    ));
                }
                Decision::Retry {
                    after: backoff(self.first_backoff, n, OTHER_CAP),
                    n,
                    of: self.turn_retries,
                }
            }
        }
    }
}

/// `first`, doubled for each retry after the first, at most `cap`.
fn backoff(first: Duration, n: u32, cap: Duration) -> Duration {
    first
        .saturating_mul(1u32 << n.saturating_sub(1).min(16))
        .min(cap)
}

/// What a turn's error says of its cause.
pub fn classify(error: &str) -> Cause {
    let e = error.to_lowercase();
    let limit = ["429", "529"].iter().any(|code| status(&e, code))
        || [
            "rate limit",
            "rate_limit",
            "ratelimit",
            "overloaded",
            "usage limit",
            "too many requests",
        ]
        .iter()
        .any(|m| e.contains(m));
    if limit {
        Cause::ModelLimit {
            reset: stated_reset(&e),
        }
    } else {
        Cause::Other
    }
}

/// Whether `code` stands on its own in `e`, not inside an id or a longer number.
fn status(e: &str, code: &str) -> bool {
    e.match_indices(code).any(|(i, _)| {
        let before = e[..i].chars().next_back();
        let after = e[i + code.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric())
            && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// The reset an error states, like "reset after 50m47s", "resets in 30 seconds" or
/// "retry after 120".
fn stated_reset(e: &str) -> Option<Duration> {
    const MARKERS: [&str; 8] = [
        "reset after ",
        "resets after ",
        "reset in ",
        "resets in ",
        "retry after ",
        "retry-after: ",
        "retry in ",
        "try again in ",
    ];
    MARKERS
        .iter()
        .find_map(|m| {
            let i = e.find(m)? + m.len();
            duration(&e[i..])
        })
        .filter(|d| *d <= RESET_CAP)
}

/// A duration at the start of `s`: `1h2m3s`, `50m47s`, `1h 30m`, `30s`, `1.5s`, `30 seconds`,
/// `2 hours 5 minutes`, or a bare number of seconds. Parts are added up while they read as one.
fn duration(s: &str) -> Option<Duration> {
    let words: Vec<&str> = s.split_whitespace().collect();
    let mut total = Duration::ZERO;
    let mut i = 0;
    let mut any = false;
    while i < words.len() {
        let Some((d, used)) = part(&words[i..]) else {
            break;
        };
        total = total.checked_add(d)?;
        any = true;
        // a part that ends in punctuation (`30m)`, `47s.`) ends the duration
        let last = words[i + used - 1];
        i += used;
        if last.ends_with(|c: char| !c.is_ascii_alphanumeric()) {
            break;
        }
        // a bare number is a whole duration of its own
        if used == 1 && last.parse::<f64>().is_ok() {
            break;
        }
    }
    any.then_some(total)
}

/// One part of a duration at the start of `words`, and how many words it took.
fn part(words: &[&str]) -> Option<(Duration, usize)> {
    let mut words = words.iter().copied();
    let first = words
        .next()?
        .trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    if let Ok(n) = first.parse::<f64>() {
        let unit = words
            .next()
            .unwrap_or("")
            .trim_end_matches(|c: char| !c.is_ascii_alphabetic());
        let (secs, used) = match unit {
            "ms" | "millisecond" | "milliseconds" => (n / 1000.0, 2),
            "s" | "sec" | "secs" | "second" | "seconds" => (n, 2),
            "m" | "min" | "mins" | "minute" | "minutes" => (n * 60.0, 2),
            "h" | "hr" | "hrs" | "hour" | "hours" => (n * 3600.0, 2),
            _ => (n, 1),
        };
        return Some((Duration::try_from_secs_f64(secs).ok()?, used));
    }
    let mut total = 0.0;
    let mut num = String::new();
    let mut chars = first.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let n: f64 = num.parse().ok()?;
        num.clear();
        let unit = match (c, chars.peek()) {
            ('m', Some('s')) => {
                chars.next();
                0.001
            }
            ('h', _) => 3600.0,
            ('m', _) => 60.0,
            ('s', _) => 1.0,
            _ => return None,
        };
        total += n * unit;
        any = true;
    }
    if !num.is_empty() || !any {
        return None;
    }
    Some((Duration::try_from_secs_f64(total).ok()?, 1))
}

/// The error's first line, at most 300 characters: what Matara shows as the wait's reason.
pub fn first_line(error: &str) -> String {
    let line = error.lines().next().unwrap_or("").trim();
    match line.char_indices().nth(300) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: SystemTime = SystemTime::UNIX_EPOCH;

    #[test]
    fn a_reset_past_eight_days_or_past_any_time_is_read_as_none_and_backs_off() {
        let week = "API Error: 429 (reset after 168h)";
        assert_eq!(
            classify(week),
            Cause::ModelLimit {
                reset: Some(Duration::from_secs(7 * 24 * 3600))
            }
        );
        for e in [
            "API Error: 429 (reset after 200h)",
            "API Error: 429 (retry after 18446744073709551615)",
            "API Error: 429 (reset after 1e300s)",
            "API Error: 429 (reset after 18446744073709551615h 18446744073709551615h)",
        ] {
            assert_eq!(classify(e), Cause::ModelLimit { reset: None }, "{e}");
        }
        let p = Policy {
            limit_wait: Duration::from_secs(3600),
            ..Policy::default()
        };
        let mut t = Tries::default();
        let huge = Cause::ModelLimit {
            reset: Some(Duration::MAX),
        };
        assert!(
            matches!(p.decide(&mut t, huge, AT), Decision::Retry { after, .. } if after == Duration::MAX)
        );
        let mut t = Tries::default();
        assert_eq!(
            p.decide(&mut t, classify("API Error: 429 (reset after 200h)"), AT),
            Decision::Retry {
                after: LIMIT_FIRST,
                n: 1,
                of: p.limit_retries
            },
            "guessed, under limit_wait"
        );
    }

    #[test]
    fn tells_a_model_limit_from_any_other_failure_and_reads_its_reset() {
        let cluster = "the claude-code harness failed the turn: Internal error: \"API Error: Request rejected (429) · This request would exceed your account's rate limit (reset after 50m47s)\"";
        assert_eq!(
            classify(cluster),
            Cause::ModelLimit {
                reset: Some(Duration::from_secs(50 * 60 + 47))
            }
        );
        assert_eq!(
            classify("API Error: 529 Overloaded"),
            Cause::ModelLimit { reset: None }
        );
        assert_eq!(
            classify("Rate limit reached; try again in 30 seconds."),
            Cause::ModelLimit {
                reset: Some(Duration::from_secs(30))
            }
        );
        assert_eq!(
            classify("usage limit, resets in 1h2m"),
            Cause::ModelLimit {
                reset: Some(Duration::from_secs(3720))
            }
        );
        assert_eq!(
            classify("429 Too Many Requests; Retry-After: 120"),
            Cause::ModelLimit {
                reset: Some(Duration::from_secs(120))
            }
        );
        assert_eq!(
            classify("429 rate limit (reset after 500ms)"),
            Cause::ModelLimit {
                reset: Some(Duration::from_millis(500))
            }
        );
        assert_eq!(
            classify("rate limit (reset after soon)"),
            Cause::ModelLimit { reset: None }
        );
        assert_eq!(
            classify("Internal error: tool crashed: ENOENT"),
            Cause::Other
        );
        assert_eq!(
            classify("tool failed (request req_011CV529aZ, line 4291)"),
            Cause::Other,
            "a code inside an id or a number is not a status"
        );
        assert_eq!(classify("status=529"), Cause::ModelLimit { reset: None });
        assert_eq!(
            classify("usage limit; resets in 1h 30m."),
            Cause::ModelLimit {
                reset: Some(Duration::from_secs(5400))
            }
        );
        assert_eq!(
            classify("rate limit, try again in 2 hours 5 minutes"),
            Cause::ModelLimit {
                reset: Some(Duration::from_secs(7500))
            }
        );
        assert_eq!(
            classify("rate limit (reset after 30 seconds) at 12:00"),
            Cause::ModelLimit {
                reset: Some(Duration::from_secs(30))
            }
        );
    }

    #[test]
    fn waits_out_a_stated_reset_and_backs_off_without_one_within_its_bounds() {
        let p = Policy {
            limit_retries: 3,
            limit_wait: Duration::from_secs(3 * 3600),
            ..Policy::default()
        };
        let mut t = Tries::default();
        let reset = Cause::ModelLimit {
            reset: Some(Duration::from_secs(50 * 60)),
        };
        assert_eq!(
            p.decide(&mut t, reset, AT),
            Decision::Retry {
                after: Duration::from_secs(50 * 60 + 1),
                n: 1,
                of: 3
            }
        );
        let none = Cause::ModelLimit { reset: None };
        let later = AT + Duration::from_secs(3600);
        assert_eq!(
            p.decide(&mut t, none, later),
            Decision::Retry {
                after: Duration::from_secs(120),
                n: 2,
                of: 3
            }
        );
        // a stated reset past the bound in time is waited out all the same
        let long = Cause::ModelLimit {
            reset: Some(Duration::from_secs(14 * 3600)),
        };
        assert_eq!(
            p.decide(&mut t, long, later),
            Decision::Retry {
                after: Duration::from_secs(14 * 3600 + 1),
                n: 3,
                of: 3
            }
        );
        // a guessed wait past it is not
        let mut t = Tries::default();
        let _ = p.decide(&mut t, none, AT);
        let late = AT + Duration::from_secs(3 * 3600);
        assert!(
            matches!(p.decide(&mut t, none, late), Decision::GiveUp(m) if m.contains("10800s"))
        );
        let mut t = Tries::default();
        for _ in 0..3 {
            assert!(matches!(p.decide(&mut t, none, AT), Decision::Retry { .. }));
        }
        assert!(matches!(p.decide(&mut t, none, AT), Decision::GiveUp(m) if m.contains("4 times")));
    }

    #[test]
    fn retries_any_other_failure_a_few_times_with_a_doubling_backoff() {
        let p = Policy::default();
        let mut t = Tries::default();
        let d = |t: &mut Tries| p.decide(t, Cause::Other, AT);
        assert_eq!(
            d(&mut t),
            Decision::Retry {
                after: Duration::from_secs(15),
                n: 1,
                of: 2
            }
        );
        assert_eq!(
            d(&mut t),
            Decision::Retry {
                after: Duration::from_secs(30),
                n: 2,
                of: 2
            }
        );
        assert!(matches!(d(&mut t), Decision::GiveUp(m) if m == "the turn failed 3 times"));
        assert_eq!(backoff(Duration::from_secs(15), 30, OTHER_CAP), OTHER_CAP);
    }

    #[test]
    fn the_reason_is_the_first_line_cut_short() {
        assert_eq!(first_line("one\ntwo"), "one");
        assert_eq!(first_line(&"x".repeat(400)).chars().count(), 301);
    }
}
