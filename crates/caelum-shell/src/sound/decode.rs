//! Sound files to the PCM the server's sample cache takes: interleaved
//! signed 16-bit little-endian, one or two channels, the file's own rate.
//! Ogg Vorbis (`.oga`, `.ogg`; the sound themes) through `lewton`, RIFF WAVE
//! (8/16/24/32-bit integer and 32-bit float) here. A file is decoded once,
//! uploaded, and dropped.

use std::io::Read;
use std::path::Path;

/// pipewire-pulse buffers an upload in a 4 MiB ring (`MAXLENGTH`); longer
/// sounds are cut there (21.8 s of 48 kHz stereo).
pub const MAX_BYTES: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pcm {
    pub rate: u32,
    pub channels: u8,
    /// s16le, interleaved.
    pub data: Vec<u8>,
}

impl Pcm {
    fn new(rate: u32, channels: u8, samples: impl IntoIterator<Item = i16>) -> Option<Pcm> {
        if !(1..=2).contains(&channels) || rate == 0 || rate > 384_000 {
            return None;
        }
        let frame = 2 * channels as usize;
        let mut data = Vec::new();
        for s in samples {
            if data.len() >= MAX_BYTES {
                break;
            }
            data.extend_from_slice(&s.to_le_bytes());
        }
        data.truncate(data.len().min(MAX_BYTES) / frame * frame);
        (!data.is_empty()).then_some(Pcm {
            rate,
            channels,
            data,
        })
    }

    /// How long it plays.
    pub fn length(&self) -> std::time::Duration {
        let frames = self.data.len() / (2 * self.channels as usize);
        std::time::Duration::from_secs_f64(frames as f64 / f64::from(self.rate))
    }
}

/// Decodes `path`, or `None` if it is not a sound this reads.
pub fn load(path: &Path) -> Option<Pcm> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 4];
    f.read_exact(&mut head).ok()?;
    drop(f);
    match &head {
        b"OggS" => vorbis(path),
        b"RIFF" => wav(&std::fs::read(path).ok()?),
        _ => None,
    }
}

fn vorbis(path: &Path) -> Option<Pcm> {
    let f = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let mut r = lewton::inside_ogg::OggStreamReader::new(f).ok()?;
    let (rate, channels) = (r.ident_hdr.audio_sample_rate, r.ident_hdr.audio_channels);
    let mut samples: Vec<i16> = Vec::new();
    let mut whole = true;
    while let Ok(Some(p)) = r.read_dec_packet_itl() {
        samples.extend(p);
        if samples.len() * 2 >= MAX_BYTES {
            whole = false;
            break;
        }
    }
    // The last page's granule position is the stream's length in frames:
    // the decoder returns whole blocks, so the end is trimmed to it, as
    // libvorbisfile does.
    if whole && let Some(frames) = r.get_last_absgp() {
        let n = usize::try_from(frames)
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::from(channels));
        samples.truncate(n);
    }
    Pcm::new(rate, channels, samples)
}

fn wav(b: &[u8]) -> Option<Pcm> {
    if b.len() < 12 || &b[8..12] != b"WAVE" {
        return None;
    }
    let u16le = |o: usize| b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]]));
    let u32le = |o: usize| {
        b.get(o..o + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };
    let mut at = 12;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    while at + 8 <= b.len() {
        let id = &b[at..at + 4];
        let len = u32le(at + 4)? as usize;
        let body = at + 8;
        let end = body.checked_add(len)?.min(b.len());
        if id == b"fmt " {
            let mut tag = u16le(body)?;
            if tag == 0xFFFE {
                // WAVE_FORMAT_EXTENSIBLE: the sub-format's first two bytes.
                tag = u16le(body + 24)?;
            }
            fmt = Some((tag, u16le(body + 2)?, u32le(body + 4)?, u16le(body + 14)?));
        } else if id == b"data" {
            let (tag, channels, rate, bits) = fmt?;
            let d = &b[body..end];
            let ch = u8::try_from(channels).ok()?;
            let samples: Vec<i16> = match (tag, bits) {
                (1, 8) => d.iter().map(|&x| (i16::from(x) - 128) << 8).collect(),
                (1, 16) => d
                    .chunks_exact(2)
                    .map(|s| i16::from_le_bytes([s[0], s[1]]))
                    .collect(),
                (1, 24) => d
                    .chunks_exact(3)
                    .map(|s| i16::from_le_bytes([s[1], s[2]]))
                    .collect(),
                (1, 32) => d
                    .chunks_exact(4)
                    .map(|s| i16::from_le_bytes([s[2], s[3]]))
                    .collect(),
                (3, 32) => d
                    .chunks_exact(4)
                    .map(|s| {
                        let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                        (v.clamp(-1.0, 1.0) * 32767.0) as i16
                    })
                    .collect(),
                _ => return None,
            };
            return Pcm::new(rate, ch, samples);
        }
        // Chunks are padded to even lengths.
        at = body.checked_add(len + (len & 1))?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_bytes(tag: u16, channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
        let mut v = b"RIFF\0\0\0\0WAVE".to_vec();
        v.extend_from_slice(b"fmt \x10\0\0\0");
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * u32::from(channels * bits / 8)).to_le_bytes());
        v.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        // An odd-length chunk before the data, padded.
        v.extend_from_slice(b"LIST\x03\0\0\0abc\0");
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(data);
        v
    }

    #[test]
    fn wave_formats_become_s16() {
        let p = wav(&wav_bytes(1, 2, 44100, 16, &[1, 0, 2, 0, 3, 0, 4, 0])).unwrap();
        assert_eq!((p.rate, p.channels), (44100, 2));
        assert_eq!(p.data, vec![1, 0, 2, 0, 3, 0, 4, 0]);
        let p = wav(&wav_bytes(1, 1, 8000, 8, &[128, 255, 0])).unwrap();
        assert_eq!(p.data, vec![0, 0, 0, 127, 0, 128]);
        let p = wav(&wav_bytes(3, 1, 48000, 32, &1.0f32.to_le_bytes())).unwrap();
        assert_eq!(p.data, 32767i16.to_le_bytes().to_vec());
        let p = wav(&wav_bytes(1, 1, 48000, 24, &[0xAA, 0x34, 0x12])).unwrap();
        assert_eq!(p.data, vec![0x34, 0x12]);
        // Five channels, or no data: not a sound for the cache.
        assert_eq!(wav(&wav_bytes(1, 5, 48000, 16, &[0; 10])), None);
        assert_eq!(wav(&wav_bytes(1, 1, 48000, 16, &[])), None);
        assert_eq!(wav(b"RIFF\0\0\0\0AVI "), None);
    }

    #[test]
    fn the_ocean_volume_tick_decodes_to_its_length() {
        let f = Path::new("/usr/share/sounds/ocean/stereo/audio-volume-change.oga");
        if !f.exists() {
            return;
        }
        let p = load(f).unwrap();
        assert_eq!((p.rate, p.channels), (48000, 2));
        // 0.300750 s (ffprobe) = 14436 frames of 4 bytes: the last page's
        // granule position, not the 14912 frames of whole decoded blocks.
        assert_eq!(p.data.len(), 14436 * 4);
        assert!(p.data.iter().any(|&b| b != 0));
    }
}
