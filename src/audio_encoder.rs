//! AAC-ELD, raw access units. The handle and all buffers stay on the owning audio thread.
use anyhow::{Result, ensure};
use fdk_aac_sys::*;
use std::ptr;

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const BITRATE: u32 = 128_000;

pub struct EldEncoder {
    handle: HANDLE_AACENCODER,
    pub frames: usize,
    pub priming: usize,
    pub cookie: Vec<u8>,
    output: Vec<u8>,
}
fn check(status: AACENC_ERROR) -> Result<()> {
    ensure!(
        status == AACENC_ERROR_AACENC_OK,
        "FDK AAC encoder error {status:#x}"
    );
    Ok(())
}
impl EldEncoder {
    pub fn new(frames: usize) -> Result<Self> {
        ensure!(
            matches!(frames, 480 | 512),
            "ELD requires 480 or 512 frames"
        );
        let mut encoder = Self {
            handle: ptr::null_mut(),
            frames,
            priming: 0,
            cookie: vec![],
            output: vec![],
        };
        // SAFETY: FDK allocates the handle; RAII closes it on every error path.
        unsafe {
            check(aacEncOpen(&mut encoder.handle, 0, CHANNELS as u32))?;
        }
        let handle = encoder.handle;
        ensure!(!handle.is_null(), "FDK returned a null encoder");
        unsafe {
            for (param, value) in [
                (
                    AACENC_PARAM_AACENC_AOT,
                    AUDIO_OBJECT_TYPE_AOT_ER_AAC_ELD as u32,
                ),
                (AACENC_PARAM_AACENC_SAMPLERATE, RATE),
                (AACENC_PARAM_AACENC_CHANNELMODE, CHANNEL_MODE_MODE_2 as u32),
                (AACENC_PARAM_AACENC_CHANNELORDER, 1),
                (AACENC_PARAM_AACENC_BITRATE, BITRATE),
                (
                    AACENC_PARAM_AACENC_TRANSMUX,
                    TRANSPORT_TYPE_TT_MP4_RAW as u32,
                ),
                (AACENC_PARAM_AACENC_SBR_MODE, 0),
                (AACENC_PARAM_AACENC_GRANULE_LENGTH, frames as u32),
            ] {
                check(aacEncoder_SetParam(handle, param, value))?;
            }
            check(aacEncEncode(
                handle,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
            ))?;
            let mut info: AACENC_InfoStruct = std::mem::zeroed();
            check(aacEncInfo(handle, &mut info))?;
            ensure!(
                info.frameLength as usize == frames && info.inputChannels == 2,
                "unexpected FDK audio format"
            );
            ensure!(
                info.confSize > 0 && info.confSize as usize <= info.confBuf.len(),
                "invalid FDK ASC"
            );
            ensure!(
                info.maxOutBufBytes > 0 && info.maxOutBufBytes <= 16373,
                "invalid FDK packet capacity"
            );
            encoder.priming = info.nDelay as usize;
            encoder.cookie = info.confBuf[..info.confSize as usize].to_vec();
            encoder.output.resize(info.maxOutBufBytes as usize, 0);
        }
        Ok(encoder)
    }
    /// Exactly one block in, one raw AAC packet out. Never flush or pad a capture gap.
    pub fn encode(&mut self, samples: &[i16]) -> Result<Vec<u8>> {
        ensure!(
            samples.len() == self.frames * CHANNELS,
            "wrong PCM block length"
        );
        // FDK's API takes void* but does not mutate input audio. Use an owned mutable copy
        // rather than casting an immutable Rust reference into a mutable foreign pointer.
        let mut input = samples.to_vec();
        let mut input_ptr = input.as_mut_ptr().cast();
        let mut input_id = AACENC_BufferIdentifier_IN_AUDIO_DATA as i32;
        let mut input_size = std::mem::size_of_val(samples) as i32;
        let mut input_element = 2;
        let input_desc = AACENC_BufDesc {
            numBufs: 1,
            bufs: &mut input_ptr,
            bufferIdentifiers: &mut input_id,
            bufSizes: &mut input_size,
            bufElSizes: &mut input_element,
        };
        let mut output_ptr = self.output.as_mut_ptr().cast();
        let mut output_id = AACENC_BufferIdentifier_OUT_BITSTREAM_DATA as i32;
        let mut output_size = self.output.len() as i32;
        let mut output_element = 1;
        let output_desc = AACENC_BufDesc {
            numBufs: 1,
            bufs: &mut output_ptr,
            bufferIdentifiers: &mut output_id,
            bufSizes: &mut output_size,
            bufElSizes: &mut output_element,
        };
        let args = AACENC_InArgs {
            numInSamples: samples.len() as i32,
            numAncBytes: 0,
        };
        unsafe {
            let mut out: AACENC_OutArgs = std::mem::zeroed();
            check(aacEncEncode(
                self.handle,
                &input_desc,
                &output_desc,
                &args,
                &mut out,
            ))?;
            ensure!(
                out.numInSamples == args.numInSamples
                    && out.numOutBytes > 0
                    && out.numOutBytes as usize <= self.output.len(),
                "FDK did not produce one complete access unit"
            );
            Ok(self.output[..out.numOutBytes as usize].to_vec())
        }
    }
    pub fn reset(&mut self) -> Result<()> {
        // A fresh encoder also clears lookahead/input FIFO, exactly as a new segment requires.
        *self = Self::new(self.frames)?;
        Ok(())
    }
}
impl Drop for EldEncoder {
    fn drop(&mut self) {
        unsafe {
            aacEncClose(&mut self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Decoder(HANDLE_AACDECODER);
    impl Drop for Decoder {
        fn drop(&mut self) {
            unsafe {
                aacDecoder_Close(self.0);
            }
        }
    }
    #[test]
    fn sine_roundtrip_and_swift_asc_for_both_frame_lengths() {
        for frames in [480, 512] {
            let mut enc = EldEncoder::new(frames).unwrap();
            // Real AudioToolbox cookies, unwrapped by EldConfig.kt; AudioMessageTest.kt:123-135.
            assert_eq!(
                enc.cookie,
                if frames == 480 {
                    vec![0xf8, 0xe6, 0x50, 0]
                } else {
                    vec![0xf8, 0xe6, 0x40, 0]
                }
            );
            assert_eq!(enc.priming, frames / 2);
            let decoder = Decoder(unsafe { aacDecoder_Open(TRANSPORT_TYPE_TT_MP4_RAW, 1) });
            assert!(!decoder.0.is_null());
            let mut asc = enc.cookie.clone();
            let mut asc_ptr = asc.as_mut_ptr();
            let asc_len = asc.len() as u32;
            assert_eq!(
                unsafe { aacDecoder_ConfigRaw(decoder.0, &mut asc_ptr, &asc_len) },
                0
            );
            let mut decoded = vec![];
            let mut input_tone = vec![];
            for n in 0..100 {
                let pcm: Vec<i16> = (0..frames)
                    .flat_map(|i| {
                        let v = (((n * frames + i) as f64 * 1000. * std::f64::consts::TAU
                            / RATE as f64)
                            .sin()
                            * 8192.) as i16;
                        [v, v]
                    })
                    .collect();
                input_tone.extend(pcm.iter().step_by(2).copied());
                let mut packet = enc.encode(&pcm).unwrap();
                assert!(
                    (8..=1024).contains(&packet.len()),
                    "packet size {}",
                    packet.len()
                );
                let size = packet.len() as u32;
                let mut valid = size;
                let mut packet_ptr = packet.as_mut_ptr();
                assert_eq!(
                    unsafe { aacDecoder_Fill(decoder.0, &mut packet_ptr, &size, &mut valid) },
                    0
                );
                assert_eq!(valid, 0);
                let mut out = vec![0i16; frames * 2];
                assert_eq!(
                    unsafe {
                        aacDecoder_DecodeFrame(decoder.0, out.as_mut_ptr(), out.len() as i32, 0)
                    },
                    0
                );
                let info = unsafe { &*aacDecoder_GetStreamInfo(decoder.0) };
                assert_eq!(
                    (info.sampleRate, info.numChannels, info.frameSize),
                    (48000, 2, frames as i32)
                );
                decoded.extend(out.iter().step_by(2).map(|x| *x as f64));
            }
            let steady = &decoded[frames * 5..];
            let rms = (steady.iter().map(|x| x * x).sum::<f64>() / steady.len() as f64).sqrt();
            assert!((4000. ..7000.).contains(&rms), "RMS {rms}");
            let crossings = steady
                .windows(2)
                .filter(|w| w[0] <= 0. && w[1] > 0.)
                .count();
            let hz = crossings as f64 * RATE as f64 / steady.len() as f64;
            assert!((hz - 1000.).abs() < 3., "frequency {hz}");
            // Correlation verifies the advertised delay, rather than assuming Apple's priming.
            let delay = enc.priming;
            let start = frames * 5;
            let error = (start..decoded.len())
                .map(|i| (decoded[i] - input_tone[i - delay] as f64).powi(2))
                .sum::<f64>()
                / (decoded.len() - start) as f64;
            assert!(
                error.sqrt() < 1500.,
                "priming {}: RMS error {}",
                delay,
                error.sqrt()
            );
            enc.reset().unwrap();
            let mut fresh = EldEncoder::new(frames).unwrap();
            let silence = vec![0; frames * 2];
            assert_eq!(
                enc.encode(&silence).unwrap(),
                fresh.encode(&silence).unwrap()
            );
            assert!(enc.encode(&[0; 2]).is_err());
        }
    }
}
