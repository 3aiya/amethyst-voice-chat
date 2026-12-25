//! The sound devices: the microphone feeds [`Shared::push_mic`] at 48 kHz mono, and the
//! speakers play [`Shared::mix_frame`], each resampled to the device's own rate.

use crate::voice::{self, FRAME, RATE, Shared};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The names of the microphones and speakers the system offers.
pub fn device_names() -> (Vec<String>, Vec<String>) {
    let host = cpal::default_host();
    let names = |devices: Option<Vec<cpal::Device>>| -> Vec<String> {
        devices.unwrap_or_default().iter().filter_map(|d| d.name().ok()).collect()
    };
    (
        names(host.input_devices().ok().map(Iterator::collect)),
        names(host.output_devices().ok().map(Iterator::collect)),
    )
}

fn pick(devices: Option<Vec<cpal::Device>>, name: Option<&str>, fallback: Option<cpal::Device>) -> Option<cpal::Device> {
    if let Some(name) = name
        && let Some(found) = devices.unwrap_or_default().into_iter().find(|d| d.name().is_ok_and(|n| n == name))
    {
        return Some(found);
    }
    fallback
}

/// The device thread: opens the streams, keeps them alive and reopens them when the player
/// picks other devices.
pub struct AudioIo {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioIo {
    pub fn start(shared: Arc<Shared>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("amethyst-voice-audio".into())
            .spawn(move || run(shared, thread_stop))
            .ok();
        Self { stop, thread }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioIo {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        shared.devices_changed.store(false, Ordering::Relaxed);
        let streams = open(&shared);
        *voice::lock(&shared.device_error) = streams.as_ref().err().cloned();
        if let Err(e) = &streams {
            log::warn!("voice chat: {e}");
        }
        // Hold the streams (they stop when dropped) until asked to stop or to switch.
        while !stop.load(Ordering::Relaxed) && !shared.devices_changed.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(streams);
        shared.clear_mic();
    }
}

fn open(shared: &Arc<Shared>) -> Result<(Option<Stream>, Option<Stream>), String> {
    let (input_name, output_name) = {
        let c = shared.control();
        (c.input_device.clone(), c.output_device.clone())
    };
    let host = cpal::default_host();
    let input = pick(host.input_devices().ok().map(Iterator::collect), input_name.as_deref(), host.default_input_device());
    let output = pick(host.output_devices().ok().map(Iterator::collect), output_name.as_deref(), host.default_output_device());
    let mut errors = Vec::new();
    let input = match input {
        Some(d) => open_input(&d, shared.clone()).map_err(|e| errors.push(format!("microphone: {e}"))).ok(),
        None => {
            errors.push("no microphone found".to_owned());
            None
        }
    };
    let output = match output {
        Some(d) => open_output(&d, shared.clone()).map_err(|e| errors.push(format!("speakers: {e}"))).ok(),
        None => {
            errors.push("no speakers found".to_owned());
            None
        }
    };
    if input.is_none() && output.is_none() {
        return Err(errors.join("; "));
    }
    if !errors.is_empty() {
        log::warn!("voice chat: {}", errors.join("; "));
    }
    Ok((input, output))
}

/// Linear resampling of a stream, one sample at a time, keeping its place between calls.
struct Resampler {
    step: f64,
    pos: f64,
    prev: f32,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self { step: f64::from(from) / f64::from(to), pos: 0.0, prev: 0.0 }
    }

    /// Feeds one input sample, writing the output samples that fall before it.
    fn push(&mut self, sample: f32, mut out: impl FnMut(f32)) {
        while self.pos < 1.0 {
            let t = self.pos as f32;
            out(self.prev + (sample - self.prev) * t);
            self.pos += self.step;
        }
        self.pos -= 1.0;
        self.prev = sample;
    }
}

fn err_fn(e: cpal::StreamError) {
    log::warn!("voice chat audio: {e}");
}

fn open_input(device: &cpal::Device, shared: Arc<Shared>) -> Result<Stream, String> {
    let config = device.default_input_config().map_err(|e| e.to_string())?;
    let format = config.sample_format();
    let config: cpal::StreamConfig = config.into();
    let stream = match format {
        SampleFormat::F32 => input_stream::<f32>(device, &config, shared),
        SampleFormat::I16 => input_stream::<i16>(device, &config, shared),
        SampleFormat::U16 => input_stream::<u16>(device, &config, shared),
        SampleFormat::I32 => input_stream::<i32>(device, &config, shared),
        other => return Err(format!("sample format {other} is not supported")),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn input_stream<T>(device: &cpal::Device, config: &cpal::StreamConfig, shared: Arc<Shared>) -> Result<Stream, String>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let channels = usize::from(config.channels.max(1));
    let mut resampler = Resampler::new(config.sample_rate.0, RATE);
    let mut converted = Vec::with_capacity(4096);
    device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                converted.clear();
                for frame in data.chunks(channels) {
                    // Down to mono: the average of the channels.
                    let sum: f32 = frame.iter().map(|s| <f32 as cpal::FromSample<T>>::from_sample_(*s)).sum();
                    resampler.push(sum / frame.len() as f32, |s| converted.push(s));
                }
                shared.push_mic(converted.iter().copied());
            },
            err_fn,
            None,
        )
        .map_err(|e| e.to_string())
}

fn open_output(device: &cpal::Device, shared: Arc<Shared>) -> Result<Stream, String> {
    let config = device.default_output_config().map_err(|e| e.to_string())?;
    let format = config.sample_format();
    let config: cpal::StreamConfig = config.into();
    let stream = match format {
        SampleFormat::F32 => output_stream::<f32>(device, &config, shared),
        SampleFormat::I16 => output_stream::<i16>(device, &config, shared),
        SampleFormat::U16 => output_stream::<u16>(device, &config, shared),
        SampleFormat::I32 => output_stream::<i32>(device, &config, shared),
        other => return Err(format!("sample format {other} is not supported")),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn output_stream<T>(device: &cpal::Device, config: &cpal::StreamConfig, shared: Arc<Shared>) -> Result<Stream, String>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = usize::from(config.channels.max(1));
    let mut left = Resampler::new(RATE, config.sample_rate.0);
    let mut right = Resampler::new(RATE, config.sample_rate.0);
    let mut ready: VecDeque<[f32; 2]> = VecDeque::new();
    let mut frame = [[0f32; 2]; FRAME];
    let mut ls = Vec::with_capacity(FRAME * 4);
    let mut rs = Vec::with_capacity(FRAME * 4);
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                let wanted = data.len() / channels;
                while ready.len() < wanted {
                    shared.mix_frame(&mut frame);
                    ls.clear();
                    rs.clear();
                    for s in &frame {
                        left.push(s[0], |v| ls.push(v));
                        right.push(s[1], |v| rs.push(v));
                    }
                    ready.extend(ls.iter().zip(&rs).map(|(l, r)| [*l, *r]));
                }
                for out in data.chunks_mut(channels) {
                    let [l, r] = ready.pop_front().unwrap_or([0.0; 2]);
                    match out.len() {
                        1 => out[0] = T::from_sample_((l + r) * 0.5),
                        _ => {
                            out[0] = T::from_sample_(l);
                            out[1] = T::from_sample_(r);
                            for extra in &mut out[2..] {
                                *extra = T::from_sample_(0.0);
                            }
                        }
                    }
                }
            },
            err_fn,
            None,
        )
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::Resampler;

    #[test]
    fn resampling_keeps_the_rate_ratio() {
        let mut r = Resampler::new(44_100, 48_000);
        let mut n = 0;
        for i in 0..44_100 {
            r.push((i as f32 * 0.01).sin(), |_| n += 1);
        }
        assert!((n - 48_000_i32).abs() <= 2, "{n}");
        let mut down = Resampler::new(48_000, 16_000);
        let mut m = 0;
        for _ in 0..48_000 {
            down.push(0.0, |_| m += 1);
        }
        assert!((m - 16_000_i32).abs() <= 2, "{m}");
    }
}
