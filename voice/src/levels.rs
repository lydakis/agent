//! The two levels the window's meter draws: what the mic heard, after
//! echo cancelling, and the voice's speech as played. Each is one slice
//! of a tenth of a second, Codex's meter rate, from frames the session
//! already has: the mic's frames keep the time, as the device sends them
//! as it hears, and the speech sent to be played is taken a slice's worth
//! for each slice heard, as the speaker plays it. A flush (the person
//! spoke over the voice) drops what was not yet played, so its level is
//! zero from the next slice. A level is a height from 0 (no sound) to 7,
//! by Codex's scale (`codex-rs/tui/src/chatwidget/realtime.rs`: a peak
//! past a floor of 512, full at 8192, in eight steps).
use crate::audio::{MIC_RATE, SPEAK_RATE};
use std::collections::VecDeque;

/// A slice, in mic samples and in speech samples: 100 ms.
const MIC_SLICE: usize = MIC_RATE as usize / 10;
const SPEAK_SLICE: usize = SPEAK_RATE as usize / 10;

/// A peak at or under this is no sound.
const FLOOR: u16 = 512;
/// A peak at or past this is the top of the scale.
const FULL: u16 = 8192;
/// The highest height.
pub const TOP: u8 = 7;

/// The two heights of one slice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Levels {
    pub mic: u8,
    pub voice: u8,
}

/// The height of a slice whose loudest sample is `peak`: Codex's
/// intensity (0 to 255 past the floor), then its eight steps.
pub fn height(peak: u16) -> u8 {
    let span = usize::from(FULL - FLOOR);
    let intensity = (usize::from(peak.saturating_sub(FLOOR)) * 255)
        .div_ceil(span)
        .min(255);
    (intensity * usize::from(TOP)).div_ceil(255) as u8
}

fn peak(samples: &[i16]) -> u16 {
    samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0)
}

#[derive(Default)]
pub struct Meter {
    /// The mic's slice so far: how many samples, its loudest.
    heard: usize,
    heard_peak: u16,
    /// Speech not yet played, a slice's height each, oldest first, and
    /// the slice being filled.
    speech: VecDeque<u8>,
    speaking: usize,
    speaking_peak: u16,
    /// What the window was last told.
    told: Levels,
}

impl Meter {
    /// Speech sent to be played.
    pub fn speak(&mut self, mut samples: &[i16]) {
        while !samples.is_empty() {
            let take = (SPEAK_SLICE - self.speaking).min(samples.len());
            self.speaking_peak = self.speaking_peak.max(peak(&samples[..take]));
            self.speaking += take;
            samples = &samples[take..];
            if self.speaking == SPEAK_SLICE {
                self.speech.push_back(height(self.speaking_peak));
                self.speaking = 0;
                self.speaking_peak = 0;
            }
        }
    }

    /// Speech not yet played dropped.
    pub fn flush(&mut self) {
        self.speech.clear();
        self.speaking = 0;
        self.speaking_peak = 0;
    }

    /// A mic frame heard: each slice it ends, with the speech played in
    /// it, as the levels the window is to be told, when they changed.
    pub fn heard(&mut self, mut samples: &[i16]) -> Option<Levels> {
        let mut changed = None;
        while !samples.is_empty() {
            let take = (MIC_SLICE - self.heard).min(samples.len());
            self.heard_peak = self.heard_peak.max(peak(&samples[..take]));
            self.heard += take;
            samples = &samples[take..];
            if self.heard < MIC_SLICE {
                break;
            }
            let voice = match self.speech.pop_front() {
                Some(voice) => voice,
                // The speech's last part, shorter than a slice, plays now.
                None if self.speaking > 0 => {
                    let voice = height(self.speaking_peak);
                    self.speaking = 0;
                    self.speaking_peak = 0;
                    voice
                }
                None => 0,
            };
            let levels = Levels {
                mic: height(self.heard_peak),
                voice,
            };
            self.heard = 0;
            self.heard_peak = 0;
            if levels != self.told {
                self.told = levels;
                changed = Some(levels);
            }
        }
        changed
    }

    /// A slice gone by with no mic open: the speech played in it.
    pub fn passed(&mut self) -> Option<Levels> {
        self.heard(&[0; MIC_SLICE])
    }

    /// The window's meter starts again, silent: as the mic opens.
    pub fn quiet(&mut self) {
        self.told = Levels::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heights_follow_codex_s_scale() {
        assert_eq!(height(0), 0);
        assert_eq!(height(FLOOR), 0);
        assert_eq!(height(FLOOR + 1), 1);
        assert_eq!(height(4352), 4);
        assert_eq!(height(FULL), TOP);
        assert_eq!(height(i16::MAX as u16 + 1), TOP);
    }

    #[test]
    fn silence_is_told_once_then_costs_nothing() {
        let mut meter = Meter::default();
        // Silence from the start: the window already draws it.
        for _ in 0..40 {
            assert_eq!(meter.heard(&[0; 512]), None);
        }
        let loud = [4000i16; 512];
        let mut told = Vec::new();
        for _ in 0..10 {
            told.extend(meter.heard(&loud));
        }
        // A steady sound is told as it starts, and not again.
        assert_eq!(told, [Levels { mic: 4, voice: 0 }]);
        let mut told = Vec::new();
        for _ in 0..10 {
            told.extend(meter.heard(&[0; 512]));
        }
        assert_eq!(told, [Levels::default()]);
    }

    #[test]
    fn speech_is_taken_a_slice_for_each_slice_heard_and_a_flush_drops_it() {
        let mut meter = Meter::default();
        // Three slices of speech sent at once, as Sonic sends faster than
        // it plays.
        meter.speak(&[8192; 2 * SPEAK_SLICE]);
        meter.speak(&[1000; SPEAK_SLICE / 2]);
        let slice = [0i16; MIC_SLICE];
        assert_eq!(meter.heard(&slice), Some(Levels { mic: 0, voice: 7 }));
        assert_eq!(meter.heard(&slice), None);
        // Its short last part plays in the slice after.
        assert_eq!(meter.heard(&slice), Some(Levels { mic: 0, voice: 1 }));
        assert_eq!(meter.heard(&slice), Some(Levels::default()));
        // Talked over: what was not played is gone from the next slice.
        meter.speak(&[8192; 10 * SPEAK_SLICE]);
        assert_eq!(
            meter.heard(&[6000; MIC_SLICE]),
            Some(Levels { mic: 6, voice: 7 })
        );
        meter.flush();
        assert_eq!(
            meter.heard(&[6000; MIC_SLICE]),
            Some(Levels { mic: 6, voice: 0 })
        );
    }

    #[test]
    fn mic_frames_make_slices_whatever_their_size() {
        let mut meter = Meter::default();
        // 512-sample frames: a slice ends partway through the fourth.
        assert_eq!(meter.heard(&[3000; 512]), None);
        assert_eq!(meter.heard(&[0; 512]), None);
        assert_eq!(meter.heard(&[0; 512]), None);
        assert_eq!(meter.heard(&[0; 512]), Some(Levels { mic: 3, voice: 0 }));
        // The rest of that frame begins the next slice.
        assert_eq!(meter.heard(&[0; 1600 - 448]), Some(Levels::default()));
    }

    #[test]
    fn the_mic_opening_again_tells_the_window_from_silence() {
        let mut meter = Meter::default();
        assert!(meter.heard(&[5000; MIC_SLICE]).is_some());
        meter.quiet();
        assert_eq!(
            meter.heard(&[5000; MIC_SLICE]),
            Some(Levels { mic: 5, voice: 0 })
        );
    }
}
