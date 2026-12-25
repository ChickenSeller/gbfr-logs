//! The game's frame rate, shown at the left of the debug view's status line: frames the game presents,
//! counted in the Present hook that draws the overlay, so it is what reaches the screen
//! (generated frames included).

use std::sync::Mutex;

use hudhook::imgui::ImColor32;
use std::time::{Duration, Instant};

/// How long frames are counted before the figure changes, so it can be read.
const SAMPLE: Duration = Duration::from_millis(500);

static COUNTER: Mutex<FrameCounter> = Mutex::new(FrameCounter {
    started: None,
    frames: 0,
    shown: None,
});

/// Frames per second over the last whole sample.
struct FrameCounter {
    started: Option<Instant>,
    frames: u32,
    shown: Option<f32>,
}

impl FrameCounter {
    fn frame(&mut self, now: Instant) {
        let started = *self.started.get_or_insert(now);
        self.frames += 1;
        let elapsed = now - started;
        if elapsed >= SAMPLE {
            self.shown = Some(self.frames as f32 / elapsed.as_secs_f32());
            self.started = Some(now);
            self.frames = 0;
        }
    }
}

/// Counts a presented frame; called once per overlay frame.
pub fn frame() {
    if let Ok(mut counter) = COUNTER.lock() {
        counter.frame(Instant::now());
    }
}

/// Frames per second, once the first sample is in.
pub fn current() -> Option<f32> {
    COUNTER.lock().ok().and_then(|counter| counter.shown)
}

/// Green at 55 and above, yellow from 28, red below.
pub fn color(fps: f32) -> ImColor32 {
    if fps >= 55.0 {
        ImColor32::from_rgb(90, 242, 115)
    } else if fps >= 28.0 {
        ImColor32::from_rgb(255, 219, 26)
    } else {
        ImColor32::from_rgb(255, 115, 102)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_frames_per_sample() {
        let mut counter = FrameCounter {
            started: None,
            frames: 0,
            shown: None,
        };
        let start = Instant::now();
        for i in 0..50 {
            counter.frame(start + Duration::from_millis(i * 10));
            assert!(counter.shown.is_none());
        }
        // The 51st frame, 500 ms after the first.
        counter.frame(start + Duration::from_millis(500));
        assert!((counter.shown.unwrap() - 102.0).abs() < 0.01);
    }
}
