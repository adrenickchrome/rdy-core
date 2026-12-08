//! The deep gate's memory soak check. The soak lands one change at a time on one daemon serving a
//! project of realistic size, with views kept open across landings, and takes a [`Sample`] before
//! the first landing (landing 0) and after each cycle. "Net" is the daemon's live memory less the
//! bytes its capped caches say they hold. The check fails when:
//!
//! - (a) the daemon's anonymous resident memory (`RssAnon`) goes over [`RSS_ANON_LIMIT`] at any
//!   sample;
//! - (b) from landing [`LEVEL_FROM`] on, net goes over [`LEVEL_TENTHS`]/10 times the net at
//!   landing 0 (canon built and read, nothing landed). The views kept open and the count-capped
//!   caches of old landings and proposal versions are full by then; each one that held its own
//!   copy of the project, as the engine before scope sharing did, adds about canon's size;
//! - (c) the median net of the last [`TAIL_SAMPLES`] samples is more than half the net at landing 0
//!   over the net at landing [`LEVEL_FROM`]: a leak that grows with each landing.
//!
//! The check also fails when the net at landing 0 is under [`MIN_ZERO_NET`]: the project is then
//! too small for (b) and (c) to tell a copy of it from noise.

/// The most anonymous resident memory the daemon may hold at any sample (800 MiB).
pub const RSS_ANON_LIMIT: u64 = 800 * 1024 * 1024;
/// The landing from which rules (b) and (c) apply: the kept views and capped caches are full.
pub const LEVEL_FROM: u64 = 10;
/// Rule (b)'s bound on net, in tenths of the net at landing 0 (4.5 times).
pub const LEVEL_TENTHS: u64 = 45;
/// The least net at landing 0 for which the rules can tell a copy of the project from noise
/// (16 MiB).
pub const MIN_ZERO_NET: u64 = 16 * 1024 * 1024;
/// The samples at the end whose median rule (c) compares.
pub const TAIL_SAMPLES: usize = 5;

/// One reading of the daemon, taken after landing `landing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub landing: u64,
    /// `RssAnon` of the daemon, in bytes.
    pub rss_anon: u64,
    /// The bytes the daemon's allocator has handed out and not had back.
    pub live: u64,
    /// The bytes the daemon's capped caches say they hold.
    pub cache: u64,
}

impl Sample {
    /// Live memory less what the capped caches hold.
    pub fn net(&self) -> u64 {
        self.live.saturating_sub(self.cache)
    }
}

fn mib(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / (1024.0 * 1024.0))
}

/// Checks a soak's samples (in landing order, the first at landing 0) against rules (a) to (c).
/// The error names each rule that failed, with the numbers.
pub fn check(samples: &[Sample]) -> Result<(), String> {
    let mut failed = vec![];
    if let Some(s) = samples.iter().find(|s| s.rss_anon > RSS_ANON_LIMIT) {
        failed.push(format!(
            "RssAnon {} at landing {} is over the {} limit",
            mib(s.rss_anon),
            s.landing,
            mib(RSS_ANON_LIMIT)
        ));
    }
    let zero = match samples.first() {
        Some(z) if z.landing == 0 => z.net(),
        _ => {
            failed.push("no sample at landing 0".to_string());
            return Err(failed.join("; "));
        }
    };
    let after: Vec<&Sample> = samples.iter().filter(|s| s.landing >= LEVEL_FROM).collect();
    if zero < MIN_ZERO_NET {
        failed.push(format!(
            "net {} at landing 0 is under {}: the project is too small for the growth rules",
            mib(zero),
            mib(MIN_ZERO_NET)
        ));
    } else if after.len() <= TAIL_SAMPLES {
        failed.push(format!(
            "only {} samples from landing {LEVEL_FROM}: the rules need more than {TAIL_SAMPLES}",
            after.len()
        ));
    } else {
        let level = zero / 10 * LEVEL_TENTHS;
        if let Some(s) = after.iter().find(|s| s.net() > level) {
            failed.push(format!(
                "net {} at landing {} is over {} ({}.{} times the {} at landing 0)",
                mib(s.net()),
                s.landing,
                mib(level),
                LEVEL_TENTHS / 10,
                LEVEL_TENTHS % 10,
                mib(zero)
            ));
        }
        let base = after[0];
        let mut tail: Vec<u64> = after[after.len() - TAIL_SAMPLES..]
            .iter()
            .map(|s| s.net())
            .collect();
        tail.sort_unstable();
        let end = tail[TAIL_SAMPLES / 2];
        if end > base.net().saturating_add(zero / 2) {
            failed.push(format!(
                "net grew from {} at landing {} to {} at landing {} (median of the last \
                 {TAIL_SAMPLES}), more than half the {} at landing 0",
                mib(base.net()),
                base.landing,
                mib(end),
                after[after.len() - 1].landing,
                mib(zero)
            ));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// The landing from which the closure rule's flat test starts, and the last landing of its base
/// window (D-J4WJW: flat after landing 5, against the median of landings 5 to 9).
pub const CLOSURE_FROM: u64 = 5;
pub const CLOSURE_BASE_TO: u64 = 9;
/// The most the median net of the last [`TAIL_SAMPLES`] samples may be, in hundredths of the
/// median of landings [`CLOSURE_FROM`] to [`CLOSURE_BASE_TO`].
pub const FLAT_PERCENT: u64 = 102;
/// The most bytes the required-state counter may grow in one landing (64 KiB).
pub const REQUIRED_PER_LANDING: u64 = 64 * 1024;

/// Which canon a closure run lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Canon {
    /// Edits replace content and add none: the flat test reads net.
    Fixed,
    /// Each cycle adds a document: the flat test reads net less the required-state counter.
    Growing,
}

/// One reading of a closure run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClosureSample {
    pub landing: u64,
    /// The bytes the daemon's allocator has handed out and not had back.
    pub live: u64,
    /// The bytes the daemon's capped caches say they hold.
    pub cache: u64,
    /// The measured bytes of canon's required state, as the daemon's own counter reports them:
    /// the only ones taken off net.
    pub required: Option<u64>,
    /// The daemon's estimate of the same state's other bytes: never taken off net, and counted
    /// against the 64 KiB a landing.
    pub estimated: u64,
}

/// What a closure run that passed measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Closure {
    /// The median of landings 5 to 9 (net, or net less the required state).
    pub base: u64,
    /// The median of the last five samples.
    pub end: u64,
    /// The largest growth of the required state in one landing, its measured and estimated
    /// bytes together (0 for a fixed canon).
    pub max_required_step: u64,
    /// The estimated bytes at the last sample, which the verdict did not subtract.
    pub estimated: u64,
}

fn median(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    v[v.len() / 2]
}

/// The closure rule of the two bench proofs (D-J4WJW), apart from the release gate's [`check`].
/// `samples` are in landing order; a landing's value is its last sample. Every landing from
/// [`CLOSURE_FROM`] to the last must be there, and the last five samples must all come after
/// [`CLOSURE_BASE_TO`].
pub fn closure(samples: &[ClosureSample], canon: Canon) -> Result<Closure, String> {
    let Some(last) = samples.last().map(|s| s.landing) else {
        return Err("no sample".to_string());
    };
    let need = CLOSURE_BASE_TO + TAIL_SAMPLES as u64;
    if last < need {
        return Err(format!(
            "the run ends at landing {last}: the closure rule needs landing {need} or later"
        ));
    }
    let mut by: std::collections::BTreeMap<u64, ClosureSample> = Default::default();
    for s in samples {
        by.insert(s.landing, *s);
    }
    if let Some(l) = (CLOSURE_FROM..=last).find(|l| !by.contains_key(l)) {
        return Err(format!("no sample at landing {l}"));
    }
    let value = |s: &ClosureSample| -> Result<u64, String> {
        let net = s.live.saturating_sub(s.cache);
        match canon {
            Canon::Fixed => Ok(net),
            Canon::Growing => {
                let required = s
                    .required
                    .ok_or_else(|| format!("no required-state counter at landing {}", s.landing))?;
                net.checked_sub(required).ok_or_else(|| {
                    format!(
                        "over-subtraction at landing {}: the required state {required} passes \
                         net {net}",
                        s.landing
                    )
                })
            }
        }
    };
    let mut values = std::collections::BTreeMap::new();
    for (landing, s) in &by {
        values.insert(*landing, value(s)?);
    }
    let mut max_required_step = 0;
    if canon == Canon::Growing {
        let steps: Vec<(u64, u64)> = by
            .values()
            .map(|s| {
                (
                    s.landing,
                    s.required.unwrap_or_default().saturating_add(s.estimated),
                )
            })
            .collect();
        for w in steps.windows(2) {
            let ((from, a), (to, b)) = (w[0], w[1]);
            let per = b.saturating_sub(a).div_ceil(to - from);
            if per > REQUIRED_PER_LANDING {
                return Err(format!(
                    "the required state grew {per} bytes a landing from landing {from} to {to}, \
                     over {REQUIRED_PER_LANDING}"
                ));
            }
            max_required_step = max_required_step.max(per);
        }
    }
    let base = median(
        (CLOSURE_FROM..=CLOSURE_BASE_TO)
            .map(|l| values[&l])
            .collect(),
    );
    let tail = &samples[samples.len().saturating_sub(TAIL_SAMPLES)..];
    if tail.len() < TAIL_SAMPLES || tail[0].landing <= CLOSURE_BASE_TO {
        return Err(format!(
            "the last {TAIL_SAMPLES} samples must come after landing {CLOSURE_BASE_TO}"
        ));
    }
    let end = median(tail.iter().map(value).collect::<Result<_, _>>()?);
    let estimated = samples.last().map_or(0, |s| s.estimated);
    if u128::from(end) * 100 > u128::from(base) * u128::from(FLAT_PERCENT) {
        let unsubtracted = match canon {
            Canon::Fixed => String::new(),
            Canon::Growing => format!("; {estimated} estimated bytes are not subtracted"),
        };
        return Err(format!(
            "not flat: the median of the last {TAIL_SAMPLES} samples is {end}, over \
             {FLAT_PERCENT}% of the {base} of landings {CLOSURE_FROM} to \
             {CLOSURE_BASE_TO}{unsubtracted}"
        ));
    }
    Ok(Closure {
        base,
        end,
        max_required_step,
        estimated,
    })
}

/// The bytes of the `RssAnon:` line of a `/proc/<pid>/status` text (the kernel writes it in kB).
pub fn parse_rss_anon(status: &str) -> Option<u64> {
    let line = status.lines().find(|l| l.starts_with("RssAnon:"))?;
    let mut words = line["RssAnon:".len()..].split_whitespace();
    let n: u64 = words.next()?.parse().ok()?;
    match words.next() {
        Some("kB") => n.checked_mul(1024),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;
    /// The capped store map cache's budget (MAP_CACHE_BYTES).
    const CAP: u64 = 64 * MB;

    /// Landing 0 with net `zero`, then landings 1..=n from `f`.
    fn series(zero: u64, n: u64, f: impl Fn(u64) -> (u64, u64, u64)) -> Vec<Sample> {
        let mut v = vec![Sample {
            landing: 0,
            rss_anon: zero + 20 * MB,
            live: zero,
            cache: 0,
        }];
        v.extend((1..=n).map(|landing| {
            let (rss_anon, live, cache) = f(landing);
            Sample {
                landing,
                rss_anon,
                live,
                cache,
            }
        }));
        v
    }

    /// The fixed engine on the bench (net in MiB): 132 at landing 0, 477 at 10, then about
    /// 1.2 a landing; the capped cache fills about 1.6 a landing.
    fn fixed(l: u64) -> (u64, u64, u64) {
        let cache = (l * 16 * MB / 10).min(CAP);
        let net = if l < 10 {
            132 * MB + l * 34 * MB
        } else {
            477 * MB + (l - 10) * 12 * MB / 10
        };
        (net + cache + 100 * MB, net + cache, cache)
    }

    #[test]
    fn soak1_the_fixed_engine_passes() {
        assert_eq!(check(&series(132 * MB, 40, fixed)), Ok(()));
    }

    #[test]
    fn soak1_the_old_engine_fails_on_its_level() {
        // the bench before scope sharing: 155 at landing 0, 871 at 10, 915 at 40
        let s = series(155 * MB, 40, |l| {
            let net = if l < 10 {
                155 * MB + l * 72 * MB
            } else {
                871 * MB + (l - 10) * 15 * MB / 10
            };
            (700 * MB, net, 0)
        });
        let e = check(&s).unwrap_err();
        assert!(e.contains("4.5 times"), "{e}");
        assert!(!e.contains("grew"), "{e}");
    }

    #[test]
    fn soak1_rss_anon_over_800_mb_fails() {
        let s = series(132 * MB, 40, |l| {
            let (rss, live, cache) = fixed(l);
            (if l == 23 { 801 * MB } else { rss }, live, cache)
        });
        let e = check(&s).unwrap_err();
        assert!(e.contains("RssAnon") && e.contains("landing 23"), "{e}");
    }

    #[test]
    fn soak1_growth_after_landing_10_with_no_cache_growth_fails() {
        // under the level bound, but 3 MiB more each landing: 90 MiB from landing 10 to 40
        let s = series(132 * MB, 40, |l| (300 * MB, 300 * MB + 3 * l * MB, 8 * MB));
        let e = check(&s).unwrap_err();
        assert!(e.contains("grew") && e.contains("landing 10"), "{e}");
        assert!(!e.contains("times"), "{e}");
    }

    #[test]
    fn soak1_only_the_capped_cache_growing_to_its_cap_passes() {
        let s = series(300 * MB, 120, |l| {
            let cache = (l * 7 * MB / 10).min(CAP);
            let noise = (l % 3) * 4 * MB;
            (450 * MB + 3 * cache, 320 * MB + cache + noise, cache)
        });
        assert_eq!(check(&s), Ok(()));
        assert_eq!(s.last().unwrap().cache, CAP, "the cache reached its cap");
    }

    #[test]
    fn soak1_a_project_too_small_to_show_a_copy_fails() {
        // the first bench run: about 1.3 MiB of net
        let s = series(MB, 40, |l| (5 * MB, MB + l * 45 * 1024, 0));
        assert!(check(&s).unwrap_err().contains("too small"));
    }

    #[test]
    fn soak1_a_soak_too_short_or_with_no_landing_0_fails() {
        let s = series(132 * MB, 12, fixed);
        assert!(check(&s).unwrap_err().contains("need more than"));
        assert!(check(&s[1..]).unwrap_err().contains("landing 0"));
    }

    #[test]
    fn soak1_rss_anon_line_parses_in_kb() {
        let text = "Name:\trdy\nVmRSS:\t  600000 kB\nRssAnon:\t  547000 kB\nRssFile:\t 1 kB\n";
        assert_eq!(parse_rss_anon(text), Some(547_000 * 1024));
        assert_eq!(parse_rss_anon("VmRSS:\t1 kB\n"), None);
        assert_eq!(parse_rss_anon("RssAnon:\t12 MB\n"), None);
    }
    /// A run of `landings` landings (after four warm-up samples at landing 0): net is `net(l)` and
    /// the required-state counter `required(l)`, over a capped cache of 8 MiB.
    fn closure_run(
        landings: u64,
        net: impl Fn(u64) -> u64,
        required: impl Fn(u64) -> Option<u64>,
    ) -> Vec<ClosureSample> {
        std::iter::repeat_n(0, 5)
            .chain(1..=landings)
            .map(|landing| ClosureSample {
                landing,
                live: net(landing) + 8 * MB,
                cache: 8 * MB,
                required: required(landing),
                estimated: 0,
            })
            .collect()
    }

    /// r7001: an estimate is never subtracted. Net that rises with the estimated part of the
    /// required state is not flat, and the estimate counts against the 64 KiB a landing.
    #[test]
    fn r7001_an_estimate_is_never_subtracted() {
        const BASE: u64 = 10_000_000;
        let run = |measured: u64, estimated: u64| {
            let mut samples = closure_run(
                20,
                move |l| BASE + l * (measured + estimated),
                move |l| Some(1_000 + l * measured),
            );
            for s in &mut samples {
                s.estimated = s.landing * estimated;
            }
            samples
        };
        // the same growth, all measured: flat net of it
        assert!(closure(&run(65_000, 0), Canon::Growing).is_ok());
        // all estimated: nothing of it comes off net
        let e = closure(&run(0, 600_000), Canon::Growing).unwrap_err();
        assert!(e.contains("over 65536"), "{e}");
        let e = closure(&run(0, 60_000), Canon::Growing).unwrap_err();
        assert!(e.contains("102%") && e.contains("estimated"), "{e}");
        // measured and estimated together are what the state grew by
        let e = closure(&run(40_000, 30_000), Canon::Growing).unwrap_err();
        assert!(e.contains("70000") && e.contains("65536"), "{e}");
        let small = closure(&run(65_000, 536), Canon::Growing).unwrap();
        assert_eq!(small.max_required_step, 65_536);
        assert_eq!(small.estimated, 20 * 536);
    }

    /// r7001: the closure rule of the two bench proofs, at its exact boundaries. A fixed-size
    /// canon is flat when the median net of the last five samples is at most 102% of the median
    /// net of landings 5 to 9. A growing canon is flat on net less its required-state counter,
    /// and the counter grows by at most 65,536 bytes a landing.
    #[test]
    fn r7001_closure_rule_matches_the_answer() {
        const BASE: u64 = 100_000_000;
        // the medians, not the means: one outlier in each window moves neither
        let flat = |end: u64| {
            closure_run(
                20,
                move |l| match l {
                    0..=4 => 3 * BASE,
                    7 => 9 * BASE,
                    5..=9 => BASE,
                    18 => 9 * BASE,
                    16..=20 => end,
                    _ => 2 * BASE,
                },
                |_| None,
            )
        };
        let ok = closure(&flat(102_000_000), Canon::Fixed).unwrap();
        assert_eq!((ok.base, ok.end), (BASE, 102_000_000));
        let e = closure(&flat(102_000_001), Canon::Fixed).unwrap_err();
        assert!(e.contains("102000001") && e.contains("102%"), "{e}");

        // growing: the same test on net less the counter
        let grow = |per: u64, extra: u64| {
            closure_run(
                20,
                move |l| BASE + l * per + if l >= 16 { extra } else { 0 },
                move |l| Some(1_000 + l * per),
            )
        };
        // 2% of the 99,999,000 net less required of landings 5 to 9 is 1,999,980
        let ok = closure(&grow(65_536, 1_999_980), Canon::Growing).unwrap();
        assert_eq!(ok.max_required_step, 65_536);
        assert_eq!(ok.base, BASE - 1_000);
        let e = closure(&grow(65_536, 1_999_981), Canon::Growing).unwrap_err();
        assert!(e.contains("102%"), "{e}");
        let e = closure(&grow(65_537, 0), Canon::Growing).unwrap_err();
        assert!(e.contains("65537") && e.contains("65536"), "{e}");
        // a counter that falls is no growth
        let falls = closure_run(20, |_| BASE, |l| Some(1_000_000 - l * 10));
        // net less a falling counter rises by under 2%
        assert!(closure(&falls, Canon::Growing).is_ok());
        // the counter is never subtracted past net
        let over = closure_run(20, |_| BASE, |l| Some(if l == 12 { BASE + 1 } else { 1 }));
        let e = closure(&over, Canon::Growing).unwrap_err();
        assert!(
            e.contains("over-subtraction") && e.contains("landing 12"),
            "{e}"
        );
        // a growing run with no counter at some landing proves nothing
        let none = closure_run(20, |_| BASE, |l| (l != 8).then_some(1));
        let e = closure(&none, Canon::Growing).unwrap_err();
        assert!(
            e.contains("required-state") && e.contains("landing 8"),
            "{e}"
        );
        // a missing checkpoint, a run too short for two separate windows
        let mut gap = flat(BASE);
        gap.retain(|s| s.landing != 7);
        let e = closure(&gap, Canon::Fixed).unwrap_err();
        assert!(e.contains("landing 7"), "{e}");
        let e = closure(&closure_run(13, |_| BASE, |_| None), Canon::Fixed).unwrap_err();
        assert!(e.contains("landing 14"), "{e}");
        assert!(closure(&closure_run(14, |_| BASE, |_| None), Canon::Fixed).is_ok());
        assert!(closure(&[], Canon::Fixed).is_err());
    }
}
