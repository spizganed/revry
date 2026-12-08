//! Save cue: a short chime (rodio) and an optional desktop notification.
//!
//! Both fail soft: no audio device or no D-Bus session gives one log line.

use std::num::{NonZeroU16, NonZeroU32};
use std::path::Path;
use std::time::Duration;

/// Sample rate of the chime.
pub const CHIME_RATE: u32 = 48_000;

/// Synthesize the chime: two sine tones (E6 for 80 ms, then A6 for 120 ms), with a
/// fast attack and an exponential decay. Mono F32.
pub fn chime_samples() -> Vec<f32> {
    let tone = |freq: f32, ms: u32| {
        let n = (CHIME_RATE * ms / 1000) as usize;
        (0..n).map(move |i| {
            let t = i as f32 / CHIME_RATE as f32;
            let attack = (t / 0.004).min(1.0);
            let decay = (-t * 30.0).exp();
            0.35 * attack * decay * (2.0 * std::f32::consts::PI * freq * t).sin()
        })
    };
    tone(1318.5, 80).chain(tone(1760.0, 120)).collect()
}

/// Play the chime and block until it ends. Errors are logged.
pub fn play_chime() {
    let mut sink = match rodio::DeviceSinkBuilder::open_default_sink() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("save cue: no audio output: {e}");
            return;
        }
    };
    let samples = chime_samples();
    let len = Duration::from_secs_f32(samples.len() as f32 / CHIME_RATE as f32);
    sink.log_on_drop(false);
    let player = rodio::Player::connect_new(sink.mixer());
    let (Some(channels), Some(rate)) = (NonZeroU16::new(1), NonZeroU32::new(CHIME_RATE)) else {
        return;
    };
    player.append(rodio::buffer::SamplesBuffer::new(channels, rate, samples));
    player.sleep_until_end();
    // Let the device play the last period before the stream closes.
    std::thread::sleep(len.min(Duration::from_millis(50)));
}

/// Show a desktop notification for a saved clip. Errors are logged.
pub fn notify_saved(path: &Path) {
    let r = notify_rust::Notification::new()
        .appname("Revry")
        .summary("Clip saved")
        .body(&path.display().to_string())
        .icon("media-record")
        .timeout(notify_rust::Timeout::Milliseconds(4000))
        .show();
    if let Err(e) = r {
        log::warn!("save notification: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chime_is_short_and_in_range() {
        let s = chime_samples();
        let secs = s.len() as f32 / CHIME_RATE as f32;
        assert!((0.15..0.3).contains(&secs), "{secs}");
        assert!(s.iter().all(|x| x.abs() <= 0.35));
        assert!(s.iter().any(|x| x.abs() > 0.1));
        // Starts silent: no click.
        assert!(s[0].abs() < 1e-3);
    }

    #[test]
    fn play_without_device_does_not_panic() {
        play_chime();
    }
}
