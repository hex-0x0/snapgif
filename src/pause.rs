//! Pausing a live recording.
//!
//! The pipeline keeps running while paused, as stopping live screen and audio
//! sources leaves gaps or stalls them. Instead, buffers captured while paused
//! are dropped and later ones are moved back in time to close the gap.

use std::sync::{Arc, Mutex};

use gst::prelude::*;

#[derive(Debug, Clone, Copy)]
struct Interval {
    start: gst::ClockTime,
    /// `None` while still paused.
    end: Option<gst::ClockTime>,
}

/// Paused intervals in pipeline running time, shared with streaming threads.
#[derive(Debug, Clone, Default)]
pub struct PauseControl(Arc<Mutex<Vec<Interval>>>);

impl PauseControl {
    pub fn pause(&self, now: gst::ClockTime) {
        let mut intervals = self.0.lock().unwrap();
        if intervals.last().is_some_and(|i| i.end.is_none()) {
            return;
        }
        intervals.push(Interval {
            start: now,
            end: None,
        });
    }

    pub fn resume(&self, now: gst::ClockTime) {
        if let Some(interval) = self.0.lock().unwrap().last_mut()
            && interval.end.is_none()
        {
            interval.end = Some(now.max(interval.start));
        }
    }

    /// Time recorded until `now`, not counting pauses.
    pub fn recorded_time(&self, now: gst::ClockTime) -> gst::ClockTime {
        let mut paused = gst::ClockTime::ZERO;
        for interval in self.0.lock().unwrap().iter() {
            if now < interval.start {
                break;
            }
            let end = interval.end.unwrap_or(now).min(now);
            paused += end.saturating_sub(interval.start);
        }
        now.saturating_sub(paused)
    }

    /// Position of a buffer in the recording, or `None` if it was captured
    /// while paused. Works by timestamp, as buffers can arrive late.
    fn map(&self, pts: gst::ClockTime) -> Option<gst::ClockTime> {
        let mut paused = gst::ClockTime::ZERO;
        for interval in self.0.lock().unwrap().iter() {
            if pts < interval.start {
                break;
            }
            match interval.end {
                Some(end) if pts >= end => paused += end - interval.start,
                _ => return None,
            }
        }
        Some(pts.saturating_sub(paused))
    }

    /// Applies the pauses to buffers passing through `pad`.
    pub fn attach(&self, pad: &impl IsA<gst::Pad>) {
        let this = self.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let Some(buffer) = info.buffer_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            let Some(pts) = buffer.pts() else {
                return gst::PadProbeReturn::Ok;
            };
            match this.map(pts) {
                Some(new_pts) => {
                    if new_pts != pts {
                        buffer.make_mut().set_pts(new_pts);
                    }
                    gst::PadProbeReturn::Ok
                }
                None => gst::PadProbeReturn::Drop,
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(secs: u64) -> gst::ClockTime {
        gst::ClockTime::from_seconds(secs)
    }

    #[test]
    fn closes_gaps() {
        let control = PauseControl::default();
        control.pause(secs(5));
        assert_eq!(control.map(secs(4)), Some(secs(4)));
        assert_eq!(control.map(secs(6)), None);
        assert_eq!(control.recorded_time(secs(9)), secs(5));

        control.resume(secs(10));
        // Late buffers from the pause are still dropped.
        assert_eq!(control.map(secs(6)), None);
        assert_eq!(control.map(secs(10)), Some(secs(5)));

        control.pause(secs(12));
        control.resume(secs(15));
        assert_eq!(control.map(secs(11)), Some(secs(6)));
        assert_eq!(control.map(secs(16)), Some(secs(8)));
        assert_eq!(control.recorded_time(secs(16)), secs(8));
    }

    #[test]
    fn repeated_calls_are_ignored() {
        let control = PauseControl::default();
        control.resume(secs(1));
        control.pause(secs(2));
        control.pause(secs(3));
        control.resume(secs(4));
        control.resume(secs(9));
        assert_eq!(control.map(secs(9)), Some(secs(7)));
    }
}
