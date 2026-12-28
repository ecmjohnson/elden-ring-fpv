//! The drone's sound: a waveOut thread (44.1 kHz, stereo, 16-bit, four
//! 512-frame buffers) pulling fpv_audio_read (INTEGRATION.md, "Audio"). It
//! plays through the default output device, next to the game's own sound.
//!
//! Reaction sounds: no way to play an Elden Ring sound is known, so a hit is
//! libfpv's own knock (`fpv_audio_set_impact_sound`), and there are none for
//! the rest (launch, refused); a refused action is in the log only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    HWAVEOUT, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WHDR_DONE, waveOutClose, waveOutOpen,
    waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader, waveOutWrite,
};

use crate::fpv::Api;
use crate::log;

const RATE: u32 = 44_100;
const FRAMES: usize = 512;
const BUFFERS: usize = 4;

/// After the output device was lost, or with none there: so long until it is
/// tried again.
const RETRY: Duration = if cfg!(test) { Duration::from_millis(20) } else { Duration::from_secs(5) };

/// A buffer takes 12 ms: a device that hasn't finished one for so long is gone.
const STALLED: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(2) };

static RUNNING: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

pub fn start(api: &'static Api) {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    configure(api);
    let spawned = thread::Builder::new().name("libfpv-audio".into()).spawn(move || {
        play(api, |api| run(api, &STOP));
        RUNNING.store(false, Ordering::SeqCst);
    });
    if let Err(e) = spawned {
        log!("audio: no thread ({e}): no drone sound");
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// libfpv's audio at the mod's rate, stereo, with its knock at each hit.
fn configure(api: &Api) {
    unsafe { (api.fpv_audio_set_impact_sound)(1) };
    let r = unsafe { (api.fpv_audio_configure)(RATE, 2) };
    if r != 0 {
        log!("audio: fpv_audio_configure failed ({r})");
    }
}

/// The audio thread's body: `run`, a panic in it logged (the game goes on
/// without the drone's sound).
fn play(api: &'static Api, run: fn(&'static Api)) {
    if let Err(e) = std::panic::catch_unwind(|| run(api)) {
        log!("audio thread panicked: {e:?}");
    }
}

pub fn stop() {
    STOP.store(true, Ordering::SeqCst);
}

/// 16-bit stereo PCM at `RATE`.
fn wave_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// libfpv's float samples (-1..1) as 16-bit PCM, clipped.
fn to_pcm(floats: &[f32], out: &mut [i16]) {
    for (s, v) in out.iter_mut().zip(floats) {
        *s = (v.clamp(-1.0, 1.0) * 32767.0) as i16;
    }
}

/// Plays until `stop`, on whichever device is the default one: a headset can
/// be unplugged, or plugged in after the game's start.
fn run(api: &'static Api, stop: &AtomicBool) {
    let mut last = String::new();
    while !stop.load(Ordering::SeqCst) {
        let Err(e) = session(api, stop) else { return };
        // (Each only once: without a device it is tried for hours.)
        if e != last {
            log!("audio: {e}; no drone sound until a device takes it");
            last = e;
        }
        thread::sleep(RETRY);
    }
}

/// Plays on the default device until `stop`; an error once it takes no more.
fn session(api: &'static Api, stop: &AtomicBool) -> Result<(), String> {
    let fmt = wave_format();
    let mut hwo = HWAVEOUT::default();
    let r = unsafe { waveOutOpen(Some(&mut hwo), WAVE_MAPPER, &fmt, None, None, Default::default()) };
    if r != 0 {
        return Err(format!("waveOutOpen failed ({r})"));
    }
    log!("audio: waveOut open, {RATE} Hz stereo");
    let mut pcm: Vec<Vec<i16>> = (0..BUFFERS).map(|_| vec![0i16; FRAMES * 2]).collect();
    let mut hdrs: Vec<WAVEHDR> = (0..BUFFERS).map(|_| unsafe { std::mem::zeroed() }).collect();
    let mut floats = vec![0f32; FRAMES * 2];
    let hsize = std::mem::size_of::<WAVEHDR>() as u32;
    for i in 0..BUFFERS {
        hdrs[i].lpData = windows::core::PSTR(pcm[i].as_mut_ptr() as *mut u8);
        hdrs[i].dwBufferLength = (FRAMES * 4) as u32;
        unsafe { waveOutPrepareHeader(hwo, &mut hdrs[i], hsize) };
        hdrs[i].dwFlags |= WHDR_DONE;
    }
    let mut played = Ok(());
    let mut last = Instant::now();
    while played.is_ok() && !stop.load(Ordering::SeqCst) {
        let mut wrote = false;
        for i in 0..BUFFERS {
            if hdrs[i].dwFlags & WHDR_DONE == 0 {
                continue;
            }
            unsafe { (api.fpv_audio_read)(floats.as_mut_ptr(), FRAMES as u32) };
            to_pcm(&floats, &mut pcm[i]);
            hdrs[i].dwFlags &= !WHDR_DONE;
            let r = unsafe { waveOutWrite(hwo, &mut hdrs[i], hsize) };
            if r != 0 {
                // It will never be done: the device is gone.
                played = Err(format!("waveOutWrite failed ({r})"));
                break;
            }
            wrote = true;
        }
        if wrote {
            last = Instant::now();
        } else if last.elapsed() > STALLED {
            played = Err("the device plays no more".to_string());
        } else {
            thread::sleep(Duration::from_millis(2));
        }
    }
    unsafe {
        waveOutReset(hwo);
        for h in hdrs.iter_mut() {
            waveOutUnprepareHeader(hwo, h, hsize);
        }
        waveOutClose(hwo);
    }
    played
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn refuses(_rate: u32, _channels: u32) -> crate::fpv::fpv_result {
        -3
    }

    fn panics(_api: &'static Api) {
        panic!("no sound");
    }

    #[test]
    fn a_refused_configuration_and_a_panic_are_logged() {
        let mut api = Api::stub();
        api.fpv_audio_configure = refuses;
        let api: &'static Api = Box::leak(Box::new(api));
        crate::log::take_lines();
        configure(api);
        play(api, panics);
        let log = crate::log::take_lines();
        assert_eq!(log[0], "audio: fpv_audio_configure failed (-3)");
        assert!(log[1].starts_with("audio thread panicked:"), "{log:?}");
        thread_local!(static KNOCKS: std::cell::Cell<std::ffi::c_int> = const { std::cell::Cell::new(0) });
        unsafe extern "C" fn knocks(on: std::ffi::c_int) {
            KNOCKS.set(on);
        }
        let mut api = Api::stub();
        api.fpv_audio_set_impact_sound = knocks;
        configure(&api);
        assert_eq!((crate::log::take_lines().len(), KNOCKS.get()), (0, 1), "configured, with libfpv's knock");
    }

    #[test]
    fn a_pc_without_a_sound_device_flies_silently() {
        crate::log::take_lines();
        let api: &'static Api = Box::leak(Box::new(Api::stub()));
        // It is tried again and again, and told once.
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let later = thread::spawn(|| {
            thread::sleep(RETRY * 6);
            stop.store(true, Ordering::SeqCst);
        });
        crate::testing::faults::all_failing(&["waveOutOpen"], 0, || run(api, stop));
        later.join().unwrap();
        assert_eq!(crate::log::take_lines(), ["audio: waveOutOpen failed (6); no drone sound until a device takes it"]);
    }

    #[test]
    fn a_lost_device_is_an_error_and_the_sound_comes_back_on_the_next_one() {
        static READS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        static STOPPED: AtomicBool = AtomicBool::new(false);
        // libfpv is asked for sound until the second device has had some.
        unsafe extern "C" fn read(_out: *mut f32, frames: u32) -> u32 {
            if READS.fetch_add(1, Ordering::SeqCst) >= 12 {
                STOPPED.store(true, Ordering::SeqCst);
            }
            frames
        }
        let mut api = Api::stub();
        api.fpv_audio_read = read;
        let api: &'static Api = Box::leak(Box::new(api));
        crate::log::take_lines();
        // (Without a sound device, as on CI, the first opening fails already.)
        thread::spawn(|| {
            thread::sleep(Duration::from_secs(5));
            STOPPED.store(true, Ordering::SeqCst);
        });
        crate::testing::faults::failing(&["waveOutWrite"], 5, || run(api, &STOPPED));
        let log = crate::log::take_lines();
        if log[0].starts_with("audio: waveOut open") {
            assert_eq!(log[1], "audio: waveOutWrite failed (6); no drone sound until a device takes it");
            assert!(log[2].starts_with("audio: waveOut open") && log.len() == 3, "{log:?}");
        }
    }

    #[test]
    fn a_device_that_takes_sound_and_plays_none_is_gone_too() {
        crate::log::take_lines();
        let api: &'static Api = Box::leak(Box::new(Api::stub()));
        let r = crate::testing::faults::all_answering("waveOutWrite", 0, || session(api, &AtomicBool::new(false)));
        // (Without a sound device, as on CI, it is the opening that fails.)
        let e = r.unwrap_err();
        assert!(e == "the device plays no more" || e.starts_with("waveOutOpen failed"), "{e}");
    }

    #[test]
    fn without_a_thread_there_is_no_sound_and_it_can_be_started_again() {
        crate::log::take_lines();
        let api: &'static Api = Box::leak(Box::new(Api::stub()));
        crate::testing::faults::failing(&["CreateThread"], 0, || start(api));
        let log = crate::log::take_lines();
        assert!(log.len() == 1 && log[0].starts_with("audio: no thread (") && !RUNNING.load(Ordering::SeqCst), "{log:?}");
    }

    #[test]
    fn silence_stays_silent() {
        let mut out = [7i16; 4];
        to_pcm(&[0.0; 4], &mut out);
        assert_eq!(out, [0; 4]);
    }

    #[test]
    fn full_scale_is_the_16_bit_range() {
        let mut out = [0i16; 3];
        to_pcm(&[1.0, -1.0, 0.5], &mut out);
        assert_eq!(out, [32767, -32767, 16383]);
    }

    #[test]
    fn loud_samples_are_clipped() {
        let mut out = [0i16; 3];
        to_pcm(&[3.0, -8.0, f32::INFINITY], &mut out);
        assert_eq!(out, [32767, -32767, 32767]);
    }

    #[test]
    fn a_short_buffer_converts_what_fits() {
        let mut out = [0i16; 2];
        to_pcm(&[0.5, 0.5, 0.5, 0.5], &mut out);
        assert_eq!(out, [16383, 16383]);
    }

    #[test]
    fn the_format_is_stereo_16_bit_pcm() {
        // WAVEFORMATEX is packed: copy the fields out before comparing.
        let f = wave_format();
        let (tag, ch, bits, rate, align, avg) = (f.wFormatTag, f.nChannels, f.wBitsPerSample, f.nSamplesPerSec, f.nBlockAlign, f.nAvgBytesPerSec);
        assert_eq!((tag as u32, ch, bits, rate), (WAVE_FORMAT_PCM, 2, 16, RATE));
        assert_eq!(align as u32, ch as u32 * bits as u32 / 8);
        assert_eq!(avg, rate * align as u32);
    }

    #[test]
    fn buffers_hold_about_12_ms_each() {
        let ms = FRAMES as f64 / RATE as f64 * 1000.0;
        assert!((11.0..13.0).contains(&ms), "{ms} ms");
        assert!(BUFFERS >= 3);
    }
}
