//! What a terminal draws while bytes move: the progress bar, the stream counter, the notice a
//! long walk of a chat prints, and the byte and duration formats every line shares.

use std::sync::{Arc, Mutex};

use crate::js::{len16, math_round, pad_end, pad_start, to_fixed1};

const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

pub fn format_bytes(n: f64) -> String {
    if !n.is_finite() {
        return "--".into();
    }
    if n < 1024.0 {
        return format!("{} B", crate::js::number_string(n));
    }
    let mut value = n;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{} {}", to_fixed1(value), UNITS[unit])
}

pub fn bytes(n: u64) -> String {
    format_bytes(n as f64)
}

pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "--".into();
    }
    let total = math_round(seconds) as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        return format!("{h}h{m}m");
    }
    if m > 0 {
        return format!("{m}m{s}s");
    }
    format!("{s}s")
}

/// "1 chunk" for one, "3 chunks" for the rest.
pub fn plural(n: u64, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

pub struct ProgressLine<'a> {
    pub done: u64,
    pub total: u64,
    pub elapsed_ms: u64,
    pub label: &'a str,
    pub transferred: u64,
}

pub fn render_progress(p: &ProgressLine) -> String {
    let width = 24.0;
    let ratio = if p.total == 0 {
        1.0
    } else {
        (p.done as f64 / p.total as f64).min(1.0)
    };
    let filled = math_round(ratio * width) as usize;
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(24 - filled.min(24)));

    // Speed measures what this run moved, not what the file already has: a resumed upload
    // starts with gigabytes behind it, and dividing those by a two-second-old run reports a
    // fictional speed and an ETA of almost nothing.
    let per_second = if p.elapsed_ms > 0 {
        p.transferred as f64 / (p.elapsed_ms as f64 / 1000.0)
    } else {
        0.0
    };
    let remaining = if per_second > 0.0 {
        ((p.total as f64 - p.done as f64) / per_second).max(0.0)
    } else {
        f64::INFINITY
    };

    let percent = pad_start(&((ratio * 100.0).floor() as u64).to_string(), 3);
    let speed = format!("{}/s", format_bytes(math_round(per_second)));

    format!(
        "{} {bar} {percent}% {}/{} {speed} ETA {}",
        p.label,
        bytes(p.done),
        bytes(p.total),
        format_duration(remaining)
    )
}

/// A percentage of an unknown total is an invented number, and an ETA from one is worse.
pub fn render_stream_progress(done: u64, elapsed_ms: u64, label: &str) -> String {
    let per_second = if elapsed_ms > 0 {
        done as f64 / (elapsed_ms as f64 / 1000.0)
    } else {
        0.0
    };
    format!(
        "{label} {} sent {}/s",
        bytes(done),
        format_bytes(math_round(per_second))
    )
}

pub type Writer = Arc<dyn Fn(&str) + Send + Sync>;

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| crate::js::now_ms() as u64)
}

struct BarState {
    started_at: u64,
    started_with: u64,
    done: u64,
    label: String,
    last_drawn_at: u64,
    widest: usize,
}

/// One bar for the whole transfer: the label names the chunk in flight, everything else
/// describes the file. `\r` only moves the cursor home, so every line is padded to the widest
/// one drawn so far.
#[derive(Clone)]
pub struct Progress {
    state: Arc<Mutex<BarState>>,
    total: Option<u64>,
    write: Writer,
    now: Clock,
    min_interval_ms: u64,
}

impl Progress {
    pub fn new(total: u64, done: u64, label: &str, write: Writer) -> Self {
        Self::with_clock(Some(total), done, label, write, system_clock())
    }

    pub fn stream(label: &str, write: Writer) -> Self {
        Self::with_clock(None, 0, label, write, system_clock())
    }

    pub fn with_clock(
        total: Option<u64>,
        done: u64,
        label: &str,
        write: Writer,
        now: Clock,
    ) -> Self {
        let started_at = now();
        Self {
            state: Arc::new(Mutex::new(BarState {
                started_at,
                started_with: done,
                done,
                label: label.to_string(),
                last_drawn_at: started_at,
                widest: 0,
            })),
            total,
            write,
            now,
            min_interval_ms: 200,
        }
    }

    fn draw(&self, state: &mut BarState, suffix: &str) {
        let elapsed = (self.now)().saturating_sub(state.started_at);
        let line = match self.total {
            Some(total) => render_progress(&ProgressLine {
                done: state.done,
                total,
                elapsed_ms: elapsed,
                label: &state.label,
                transferred: state.done - state.started_with,
            }),
            None => render_stream_progress(state.done, elapsed, &state.label),
        };
        state.widest = state.widest.max(len16(&line));
        (self.write)(&format!("\r{}{suffix}", pad_end(&line, state.widest)));
    }

    pub fn advance(&self, n: u64) {
        let mut state = self.state.lock().unwrap();
        state.done += n;
        let now = (self.now)();
        if now.saturating_sub(state.last_drawn_at) < self.min_interval_ms {
            return;
        }
        state.last_drawn_at = now;
        self.draw(&mut state, "");
    }

    /// Drawn at once: throttled, it would keep showing the previous chunk's number for the
    /// first 200ms of the new one.
    pub fn set_label(&self, label: &str) {
        let mut state = self.state.lock().unwrap();
        state.label = label.to_string();
        state.last_drawn_at = (self.now)();
        self.draw(&mut state, "");
    }

    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap();
        self.draw(&mut state, "\n");
    }
}

/// A walk of one page is over in about the time it takes to notice, so nothing is drawn for
/// the first stretch; past that, silence reads as a hang.
pub struct WalkNotice {
    write: Writer,
    now: Clock,
    started_at: u64,
    last_drawn_at: u64,
    widest: usize,
    quiet_ms: u64,
    interval_ms: u64,
}

impl WalkNotice {
    pub fn new(write: Writer, now: Clock) -> Self {
        let started_at = now();
        Self {
            write,
            now,
            started_at,
            last_drawn_at: 0,
            widest: 0,
            quiet_ms: 400,
            interval_ms: 200,
        }
    }

    pub fn tick(&mut self, text: &str) {
        let now = (self.now)();
        if now.saturating_sub(self.started_at) < self.quiet_ms {
            return;
        }
        if self.last_drawn_at != 0 && now.saturating_sub(self.last_drawn_at) < self.interval_ms {
            return;
        }
        self.last_drawn_at = now;
        self.widest = self.widest.max(len16(text));
        (self.write)(&format!("\r{}", pad_end(text, self.widest)));
    }

    pub fn clear(&self) {
        if self.widest == 0 {
            return;
        }
        (self.write)(&format!("\r{}\r", " ".repeat(self.widest)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(format_bytes(512.0), "512 B");
        assert_eq!(format_bytes(1536.0), "1.5 KB");
        assert_eq!(format_bytes(1800.0 * 1024.0 * 1024.0), "1.8 GB");
        assert_eq!(format_duration(59.6), "1m0s");
        assert_eq!(format_duration(3700.0), "1h1m");
        assert_eq!(format_duration(f64::INFINITY), "--");
        assert_eq!(plural(1, "chunk"), "1 chunk");
    }

    #[test]
    fn renders_a_bar() {
        let line = render_progress(&ProgressLine {
            done: 50,
            total: 100,
            elapsed_ms: 1000,
            label: "Chunk 1/2",
            transferred: 50,
        });
        assert_eq!(
            line,
            "Chunk 1/2 ████████████░░░░░░░░░░░░  50% 50 B/100 B 50 B/s ETA 1s"
        );
    }
}
