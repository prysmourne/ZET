//! Reorder against the 48 kHz RTP clock, then let libopus conceal only the
//! samples missing at the speaker deadline. An input queue drop also advances
//! that clock even though the sender did not assign it an RTP sequence number.
use super::{CHANNELS, MAX_AGE, RATE, SAMPLES};
use opus::{Channels, Decoder, packet};
use std::ops::Range;
use webrtc::rtp::packet::Packet;

// The shortest Opus frame is 2.5 ms, the longest packet spans 120 ms.
const QUANTUM: i32 = RATE as i32 / 400;
const LONGEST: usize = RATE as usize * 120 / 1000;
const HORIZON: i32 = (MAX_AGE.as_millis() as u32 * RATE / 1000) as i32;

pub(super) struct Rendered {
    pub active: bool,
    pub concealed: bool,
}

pub(super) struct Jitter {
    decoder: Decoder,
    queued: Vec<Packet>,
    next: Option<u32>,
    played_until: Option<u32>,
    started: bool,
    silent_blocks: u8,
    // A packet may produce more or fewer samples than one native device block.
    pcm: Vec<i16>,
    remaining: Range<usize>,
    dropped: u64,
}

impl Jitter {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: Decoder::new(RATE, Channels::Stereo)?,
            queued: Vec::new(),
            next: None,
            played_until: None,
            started: false,
            silent_blocks: 0,
            pcm: vec![0; LONGEST * CHANNELS as usize],
            remaining: 0..0,
            dropped: 0,
        })
    }

    pub fn clear(&mut self) {
        self.dropped += self.queued.len() as u64;
        self.queued.clear();
        self.remaining = 0..0;
        self.next = None;
        self.started = false;
        self.silent_blocks = 0;
        // Decoder is valid for its whole lifetime; the library reset never
        // depends on a packet or other external data.
        self.decoder.reset_state().expect("valid Opus decoder");
    }

    // After a short interruption the first block may already be late.
    // Resume on the original clock rather than buffering it for another
    // 20 ms. A discontinuity beyond the jitter horizon starts a new clock.
    pub fn resume_after(&self) -> Option<std::time::Duration> {
        let ticks = self.next?.wrapping_sub(self.played_until?);
        (ticks <= HORIZON as u32)
            .then(|| std::time::Duration::from_secs_f64(f64::from(ticks) / f64::from(RATE)))
    }

    pub fn take_drops(&mut self) -> u64 {
        std::mem::take(&mut self.dropped)
    }

    /// True when a new jitter window must be primed. Pending timestamps in a
    /// window are unique and on the 2.5 ms grid, bounding its size to 33.
    pub fn push(&mut self, rtp: Packet) -> bool {
        let stamp = rtp.header.timestamp;
        if packet::get_nb_samples(&rtp.payload, RATE).is_err()
            || self
                .played_until
                .is_some_and(|floor| (stamp.wrapping_sub(floor) as i32) < 0)
        {
            self.dropped += 1;
            return false;
        }
        if let Some(next) = self.next {
            let distance = stamp.wrapping_sub(next) as i32;
            if distance > HORIZON {
                self.clear();
            } else if (distance < 0
                && (self.started
                    || distance < -HORIZON
                    || self
                        .queued
                        .iter()
                        .any(|p| (p.header.timestamp.wrapping_sub(stamp) as i32) > HORIZON)))
                || distance % QUANTUM != 0
                || self.queued.iter().any(|p| p.header.timestamp == stamp)
                || (distance >= 0 && distance < (self.remaining.len() / 2) as i32)
            {
                self.dropped += 1;
                return false;
            } else if distance < 0 {
                self.next = Some(stamp);
            }
        }
        let prime = self.next.is_none();
        self.next.get_or_insert(stamp);
        self.queued.push(rtp);
        prime
    }

    pub fn render(&mut self, out: &mut [i16; SAMPLES]) -> Result<Rendered, opus::Error> {
        let mut stamp = self.next.expect("playout clock primed");
        self.started = true;
        let mut offset = 0;
        let mut missing = 0;
        while offset < out.len() {
            if self.remaining.is_empty()
                && let Some(index) = self.queued.iter().position(|p| p.header.timestamp == stamp)
            {
                let packet = self.queued.swap_remove(index);
                match self.decoder.decode(&packet.payload, &mut self.pcm, false) {
                    Ok(count) => {
                        self.remaining = 0..count * CHANNELS as usize;
                        #[cfg(all(feature = "qa", target_os = "macos"))]
                        crate::rtc::udp::audio_played(stamp);
                    }
                    Err(_) => self.dropped += 1,
                }
            }
            let available = out.len() - offset;
            let samples = if !self.remaining.is_empty() {
                let n = available.min(self.remaining.len());
                let start = self.remaining.start;
                out[offset..offset + n].copy_from_slice(&self.pcm[start..start + n]);
                self.remaining.start += n;
                n
            } else {
                let gap = self
                    .queued
                    .iter()
                    .map(|p| p.header.timestamp.wrapping_sub(stamp))
                    .min()
                    .unwrap_or(u32::MAX)
                    .min((available / 2) as u32) as usize;
                // Every accepted timestamp and every valid Opus duration is a
                // multiple of QUANTUM. PLC can therefore fill this exact gap.
                let n = gap * CHANNELS as usize;
                self.decoder
                    .decode(&[], &mut out[offset..offset + n], false)?;
                missing += n;
                n
            };
            offset += samples;
            stamp = stamp.wrapping_add((samples / 2) as u32);
            // A malformed overlapping packet could start inside the sample
            // range just rendered. It can never become eligible for playout.
            self.queued.retain(|p| {
                let keep = (p.header.timestamp.wrapping_sub(stamp) as i32) >= 0;
                self.dropped += u64::from(!keep);
                keep
            });
        }
        self.played_until = Some(stamp);
        self.next = Some(stamp);
        self.silent_blocks = if missing == SAMPLES {
            self.silent_blocks + 1
        } else {
            0
        };
        if self.silent_blocks >= 4 && self.queued.is_empty() {
            self.clear();
        }
        Ok(Rendered {
            active: self.next.is_some(),
            concealed: missing != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{BITRATE_BPS, FRAMES, PACKET_BYTES, encoder, test_tone, verifies_tone};

    fn packet(stamp: u32, data: Vec<u8>) -> Packet {
        let mut p = Packet::default();
        p.header.timestamp = stamp;
        p.payload = data.into();
        p
    }

    #[test]
    fn real_stereo_cbr_codec_survives_reorder_timestamp_wrap_and_one_missing_block() {
        let mut enc = encoder().unwrap();
        let tone = test_tone();
        let first = u32::MAX - 511;
        let packets: Vec<_> = (0..6)
            .map(|i| {
                let bytes = enc.encode_vec(&tone, PACKET_BYTES).unwrap();
                assert_eq!(bytes.len() * 8 * 100, BITRATE_BPS as usize);
                packet(first.wrapping_add(i * FRAMES as u32), bytes)
            })
            .collect();
        let mut j = Jitter::new().unwrap();
        assert!(j.push(packets[1].clone()));
        assert!(!j.push(packets[0].clone()));
        j.push(packets[1].clone());
        j.push(packets[3].clone());
        j.push(packets[4].clone());
        let mut out = [0; SAMPLES];
        for i in 0..5 {
            let rendered = j.render(&mut out).unwrap();
            assert_eq!(rendered.concealed, i == 2);
            if i == 1 || i == 4 {
                assert!(verifies_tone(&out));
            }
        }
        assert!(!j.push(packets[2].clone()));
        assert_eq!(j.take_drops(), 2);
    }

    #[test]
    fn variable_duration_packets_fill_native_blocks_and_silence_eventually_stops() {
        let mut enc = encoder().unwrap();
        let tone = test_tone();
        let mut j = Jitter::new().unwrap();
        let mut out = [0; SAMPLES];
        let short = |enc: &mut opus::Encoder| enc.encode_vec(&tone[..SAMPLES / 2], 300).unwrap();
        j.push(packet(0, short(&mut enc)));
        j.push(packet(240, short(&mut enc)));
        let double = tone.repeat(2);
        j.push(packet(480, enc.encode_vec(&double, 1000).unwrap()));
        for _ in 0..3 {
            assert!(!j.render(&mut out).unwrap().concealed);
        }
        for i in 0..4 {
            let r = j.render(&mut out).unwrap();
            assert!(r.concealed);
            assert_eq!(r.active, i < 3);
        }
        assert!(!j.push(packet(480, short(&mut enc))));
        assert!(j.push(packet(RATE * 5, short(&mut enc))));
    }

    #[test]
    fn short_underflow_recovers_the_playout_clock_across_timestamp_wrap() {
        let mut j = Jitter::new().unwrap();
        let data = encoder()
            .unwrap()
            .encode_vec(&test_tone(), PACKET_BYTES)
            .unwrap();
        let start = u32::MAX - FRAMES as u32;
        j.push(packet(start, data.clone()));
        assert_eq!(j.resume_after(), None);
        let mut pcm = [0; SAMPLES];
        while j.render(&mut pcm).unwrap().active {}
        assert!(j.push(packet(start.wrapping_add(6 * FRAMES as u32), data.clone())));
        assert_eq!(j.resume_after(), Some(super::super::PERIOD));
        j.clear();
        assert!(j.push(packet(RATE, data)));
        assert_eq!(j.resume_after(), None);
    }

    #[test]
    fn invalid_duplicate_and_overlapping_packets_cannot_pin_playout() {
        let mut enc = encoder().unwrap();
        let mut j = Jitter::new().unwrap();
        assert!(!j.push(packet(123, vec![])));
        let frame = enc.encode_vec(&test_tone(), PACKET_BYTES).unwrap();
        assert!(j.push(packet(1000, frame.clone())));
        for ts in [1000, 1001, 1120] {
            j.push(packet(ts, frame.clone()));
        }
        assert!(!j.render(&mut [0; SAMPLES]).unwrap().concealed);
        assert_eq!(j.take_drops(), 4);
        assert!(j.push(packet(1000 + RATE, frame)));
    }

    #[test]
    fn startup_reordering_is_bounded_even_when_every_packet_is_earlier() {
        let valid = encoder()
            .unwrap()
            .encode_vec(&test_tone(), PACKET_BYTES)
            .unwrap();
        let mut j = Jitter::new().unwrap();
        for i in 0..100 {
            j.push(packet(RATE - i * QUANTUM as u32, valid.clone()));
        }
        assert_eq!(j.queued.len(), (HORIZON / QUANTUM + 1) as usize);
        assert_eq!(j.take_drops() as usize, 100 - j.queued.len());
    }
}
