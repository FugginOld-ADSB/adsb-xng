//! Bring a station's radio back after it drops off USB.
//!
//! [`Reopening`] wraps a live radio. When the radio stops answering it is
//! closed and opened again, at growing intervals, until samples flow. Until
//! then reads return [`SdrError::Waiting`], so the session (and the
//! station's other radios and outputs) carries on and still sees a stop.
//!
//! When every radio of the station has been gone for [`Timing::all_lost`],
//! reads fail for good instead: the station ends with an error and its
//! service manager can start it afresh.

use num_complex::Complex;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xng_sdr::{IqSource, SdrError, StreamHealth};

/// Consecutive read errors after which a radio counts as lost: as many as
/// end a session whose source can't be reopened.
const MAX_ERRORS: u32 = 10;

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Wait before the first reopen; doubles after each failure.
    pub first_retry: Duration,
    /// Longest wait between reopens.
    pub max_retry: Duration,
    /// Longest a read of a lost radio blocks, so a stop is seen promptly.
    pub poll: Duration,
    /// How long every radio may be gone before the station gives up.
    pub all_lost: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            first_retry: Duration::from_secs(1),
            max_retry: Duration::from_secs(30),
            poll: Duration::from_millis(250),
            all_lost: Duration::from_secs(300),
        }
    }
}

/// The radios of one station, and how many of them are lost.
#[derive(Default)]
pub struct Radios(Mutex<Count>);

#[derive(Default)]
struct Count {
    open: usize,
    lost: usize,
    all_lost_since: Option<Instant>,
    /// Final: once one session has been told to end, a radio coming back
    /// must not leave the station running without that session.
    gave_up: bool,
}

impl Radios {
    fn update(&self, change: impl FnOnce(&mut Count)) {
        let mut c = self.0.lock().unwrap();
        change(&mut c);
        if c.open > 0 && c.lost == c.open {
            c.all_lost_since.get_or_insert_with(Instant::now);
        } else {
            c.all_lost_since = None;
        }
    }

    fn gave_up(&self, limit: Duration) -> bool {
        let mut c = self.0.lock().unwrap();
        c.gave_up |= c.all_lost_since.is_some_and(|t| t.elapsed() >= limit);
        c.gave_up
    }
}

/// Opens the radio at a centre frequency.
pub type Opener = Box<dyn FnMut(u64) -> anyhow::Result<Box<dyn IqSource>> + Send>;

pub struct Reopening {
    /// `None` while the radio is closed, waiting for `next_try`.
    source: Option<Box<dyn IqSource>>,
    open: Opener,
    radios: Arc<Radios>,
    timing: Timing,
    label: String,
    sample_rate: f64,
    center_hz: u64,
    errors: u32,
    /// Since when, until samples flow again.
    lost_since: Option<Instant>,
    attempts: u32,
    retry_in: Duration,
    next_try: Instant,
    /// Losses counted by the sources closed so far.
    past_health: Option<StreamHealth>,
}

impl Reopening {
    pub fn new(
        source: Box<dyn IqSource>,
        label: &str,
        radios: &Arc<Radios>,
        timing: Timing,
        open: Opener,
    ) -> Self {
        radios.update(|c| c.open += 1);
        Self {
            sample_rate: source.sample_rate(),
            center_hz: source.center_freq_hz(),
            source: Some(source),
            open,
            radios: radios.clone(),
            timing,
            label: label.trim().to_string(),
            errors: 0,
            lost_since: None,
            attempts: 0,
            retry_in: timing.first_retry,
            next_try: Instant::now(),
            past_health: None,
        }
    }

    /// Close the radio and schedule the next open.
    fn close(&mut self, why: &dyn std::fmt::Display) {
        self.past_health = self.stream_health();
        // Closed before it is opened again: two handles on one device clash.
        self.source = None;
        self.errors = 0;
        if self.lost_since.is_none() {
            self.lost_since = Some(Instant::now());
            self.radios.update(|c| c.lost += 1);
            tracing::warn!("{}: radio lost ({why}); reopening it until it is back", self.label);
        }
        self.next_try = Instant::now() + self.retry_in;
        self.retry_in = (self.retry_in * 2).min(self.timing.max_retry);
    }

    fn reopen(&mut self) {
        self.attempts += 1;
        let opened = (self.open)(self.center_hz).and_then(|s| {
            // The decoders are built for this rate.
            anyhow::ensure!(
                (s.sample_rate() - self.sample_rate).abs() < 1.0,
                "it came back at {} S/s instead of {}",
                s.sample_rate(),
                self.sample_rate
            );
            Ok(s)
        });
        match opened {
            Ok(s) => self.source = Some(s),
            Err(e) => {
                if self.attempts.is_power_of_two() {
                    tracing::warn!("{}: radio not back yet (attempt {}): {e:#}", self.label, self.attempts);
                }
                self.close(&e);
            }
        }
    }

    fn samples_flow(&mut self) {
        self.errors = 0;
        if let Some(since) = self.lost_since.take() {
            self.radios.update(|c| c.lost -= 1);
            tracing::info!("{}: radio is back after {:.0} s", self.label, since.elapsed().as_secs_f64());
            self.attempts = 0;
            self.retry_in = self.timing.first_retry;
        }
    }
}

impl IqSource for Reopening {
    fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    fn center_freq_hz(&self) -> u64 {
        self.center_hz
    }

    fn read(&mut self, buf: &mut [Complex<f32>]) -> Result<usize, SdrError> {
        if self.radios.gave_up(self.timing.all_lost) {
            return Err(SdrError::Device(format!(
                "every radio of the station has been lost for {} s",
                self.timing.all_lost.as_secs()
            )));
        }
        if self.source.is_none() {
            let wait = self.next_try.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait.min(self.timing.poll));
                return Err(SdrError::Waiting);
            }
            self.reopen();
        }
        let Some(source) = &mut self.source else {
            return Err(SdrError::Waiting);
        };
        match source.read(buf) {
            Ok(n) => {
                if n > 0 {
                    self.samples_flow();
                }
                Ok(n)
            }
            Err(e) => {
                self.errors += 1;
                // A live radio has no end of stream: its driver stopped.
                if self.errors >= MAX_ERRORS || matches!(e, SdrError::EndOfStream) {
                    self.close(&e);
                } else if self.lost_since.is_none() {
                    return Err(e);
                }
                Err(SdrError::Waiting)
            }
        }
    }

    fn retune(&mut self, center_hz: u64) -> Result<(), SdrError> {
        if let Some(source) = &mut self.source {
            source.retune(center_hz)?;
        }
        // A lost radio opens at the new frequency.
        self.center_hz = center_hz;
        Ok(())
    }

    /// Counted over every open, so the totals never go back.
    fn stream_health(&self) -> Option<StreamHealth> {
        let now = self.source.as_ref().and_then(|s| s.stream_health());
        match (&self.past_health, now) {
            (Some(p), Some(n)) => Some(StreamHealth {
                dropped_samples: p.dropped_samples + n.dropped_samples,
                overruns: p.overruns + n.overruns,
                detail: n.detail,
            }),
            (p, n) => n.or_else(|| p.clone()),
        }
    }
}

impl Drop for Reopening {
    fn drop(&mut self) {
        let lost = self.lost_since.is_some();
        self.radios.update(|c| {
            c.open -= 1;
            c.lost -= usize::from(lost);
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    pub(crate) const RATE: f64 = 2_400_000.0;

    /// Delivers `reads` reads, then fails with what `end` makes.
    pub(crate) struct Fake {
        pub reads: u32,
        pub center: u64,
        pub end: fn() -> SdrError,
    }

    impl IqSource for Fake {
        fn sample_rate(&self) -> f64 {
            RATE
        }
        fn center_freq_hz(&self) -> u64 {
            self.center
        }
        fn read(&mut self, buf: &mut [Complex<f32>]) -> Result<usize, SdrError> {
            if self.reads == 0 {
                return Err((self.end)());
            }
            self.reads -= 1;
            buf.fill(Complex::new(0.0, 0.0));
            Ok(buf.len())
        }
        fn retune(&mut self, center_hz: u64) -> Result<(), SdrError> {
            self.center = center_hz;
            Ok(())
        }
        fn stream_health(&self) -> Option<StreamHealth> {
            Some(StreamHealth { dropped_samples: 7, ..Default::default() })
        }
    }

    pub(crate) fn unplugged() -> SdrError {
        SdrError::Device("unplugged".into())
    }

    pub(crate) fn fake(reads: u32) -> Box<dyn IqSource> {
        Box::new(Fake { reads, center: 1_090_000_000, end: unplugged })
    }

    pub(crate) fn quick(all_lost: Duration) -> Timing {
        Timing {
            first_retry: Duration::from_millis(1),
            max_retry: Duration::from_millis(4),
            poll: Duration::from_millis(1),
            all_lost,
        }
    }

    const LONG: Duration = Duration::from_secs(600);

    /// Read until samples arrive; the errors seen on the way.
    fn until_samples(r: &mut Reopening) -> Vec<SdrError> {
        let mut buf = [Complex::new(0.0f32, 0.0); 16];
        let mut errors = Vec::new();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            match r.read(&mut buf) {
                Ok(n) if n > 0 => return errors,
                Ok(_) => {}
                Err(e) => errors.push(e),
            }
        }
        panic!("no samples; last error {:?}", errors.last());
    }

    #[test]
    fn a_lost_radio_is_reopened_until_samples_flow() {
        let opens = Arc::new(AtomicU32::new(0));
        let n = opens.clone();
        let mut r = Reopening::new(
            fake(1),
            "test",
            &Arc::default(),
            quick(LONG),
            Box::new(move |_| match n.fetch_add(1, Ordering::Relaxed) {
                // Not enumerated yet, twice; then open but silent; then well.
                0 | 1 => anyhow::bail!("no device"),
                2 => Ok(fake(0)),
                _ => Ok(fake(1_000)),
            }),
        );
        assert!(until_samples(&mut r).is_empty());
        let errors = until_samples(&mut r);
        assert_eq!(opens.load(Ordering::Relaxed), 4);
        // The errors before the loss pass through, one short of what ends a
        // session; everything after is a wait.
        let device = errors.iter().take_while(|e| matches!(e, SdrError::Device(_))).count();
        assert_eq!(device as u32, MAX_ERRORS - 1);
        assert!(errors[device..].iter().all(|e| matches!(e, SdrError::Waiting)), "{errors:?}");
        // The next loss starts from the short wait again.
        assert_eq!(r.retry_in, r.timing.first_retry);
        // Two sources that delivered plus the silent one, 7 lost each.
        assert_eq!(r.stream_health().unwrap().dropped_samples, 21);
    }

    #[test]
    fn brief_errors_do_not_reopen() {
        struct Hiccup(u32);
        impl IqSource for Hiccup {
            fn sample_rate(&self) -> f64 {
                RATE
            }
            fn center_freq_hz(&self) -> u64 {
                0
            }
            fn read(&mut self, buf: &mut [Complex<f32>]) -> Result<usize, SdrError> {
                self.0 += 1;
                if self.0 % MAX_ERRORS == 0 { Ok(buf.len()) } else { Err(unplugged()) }
            }
        }
        let open: Opener = Box::new(|_| panic!("reopened"));
        let mut r = Reopening::new(Box::new(Hiccup(0)), "test", &Arc::default(), quick(LONG), open);
        for _ in 0..5 {
            assert_eq!(until_samples(&mut r).len() as u32, MAX_ERRORS - 1);
        }
    }

    #[test]
    fn end_of_stream_is_a_loss_and_a_retuned_radio_comes_back_where_it_was() {
        let first = Fake { reads: 1, center: 5_800_000_000, end: || SdrError::EndOfStream };
        let open: Opener =
            Box::new(|center| Ok(Box::new(Fake { reads: 9, center, end: unplugged })));
        let mut r = Reopening::new(Box::new(first), "test", &Arc::default(), quick(LONG), open);
        until_samples(&mut r);
        r.retune(5_740_000_000).unwrap();
        assert!(until_samples(&mut r).iter().all(|e| matches!(e, SdrError::Waiting)));
        assert_eq!(r.source.as_ref().unwrap().center_freq_hz(), 5_740_000_000);
        assert_eq!(r.center_freq_hz(), 5_740_000_000);
    }

    #[test]
    fn a_radio_back_at_another_rate_is_refused() {
        struct Other;
        impl IqSource for Other {
            fn sample_rate(&self) -> f64 {
                1e6
            }
            fn center_freq_hz(&self) -> u64 {
                0
            }
            fn read(&mut self, _: &mut [Complex<f32>]) -> Result<usize, SdrError> {
                panic!("read at the wrong rate")
            }
        }
        let mut first = true;
        let open: Opener = Box::new(move |_| {
            Ok(if std::mem::take(&mut first) { Box::new(Other) as Box<dyn IqSource> } else { fake(1) })
        });
        until_samples(&mut Reopening::new(fake(0), "test", &Arc::default(), quick(LONG), open));
    }

    #[test]
    fn the_station_gives_up_only_when_every_radio_is_gone() {
        let radios = Arc::default();
        let limit = Duration::from_millis(50);
        let gone = || -> Opener { Box::new(|_| anyhow::bail!("no device")) };
        let mut a = Reopening::new(fake(0), "a", &radios, quick(limit), gone());
        let mut b = Reopening::new(fake(1), "b", &radios, quick(limit), gone());
        let mut buf = [Complex::new(0.0f32, 0.0); 16];
        // `a` is gone well past the limit; `b` has not failed yet.
        let start = Instant::now();
        let mut last = a.read(&mut buf);
        while start.elapsed() < limit * 4 {
            last = a.read(&mut buf);
        }
        assert!(matches!(last, Err(SdrError::Waiting)), "{last:?}");
        // `b` goes too.
        b.read(&mut buf).unwrap();
        while !matches!(b.read(&mut buf), Err(SdrError::Waiting)) {}
        assert!(matches!(a.read(&mut buf), Err(SdrError::Waiting)), "the limit starts now");
        std::thread::sleep(limit * 2);
        for r in [&mut a, &mut b] {
            let e = r.read(&mut buf).unwrap_err();
            assert!(e.to_string().contains("every radio"), "{e}");
        }
        // Final, even once one of them is no longer counted.
        drop(a);
        assert!(b.read(&mut buf).unwrap_err().to_string().contains("every radio"));
    }
}
