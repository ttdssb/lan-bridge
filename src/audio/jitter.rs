use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Instant;

use super::{FRAMES_PER_PACKET, SAMPLE_RATE};

const FRAMES_PER_MS: usize = (SAMPLE_RATE / 1000) as usize; // 48
const FADE_OUT_FRAMES: usize = 64; // ~1.33ms smooth fade-to-zero on underrun
const FADE_IN_FRAMES: usize = 32; // ~0.67ms smooth fade-in after silence
const LOSS_WINDOW_PACKETS: u64 = 200; // ~1 second sliding window at 5ms/packet
const STREAM_RESET_JUMP_THRESHOLD: i64 = 400; // >2s jump indicates sender restart

/// Diagnostic snapshot from a `JitterBuffer`.
#[derive(Debug, Clone, Copy, Default)]
pub struct JitterStats {
    pub active: bool,
    pub buffered_ms: f32,
    pub target_ms: u32,
    pub packet_loss_pct: f32,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub overflow_drops: u64,
    pub underruns: u64,
}

struct JitterInner {
    channels: usize,
    target_ms: u32,
    target_frames: usize,
    max_frames: usize,

    /// Reordered packet queue keyed by monotonic unwrapped sequence number.
    queue: BTreeMap<u64, Vec<i16>>,
    queued_frames: usize,

    /// Currently playing packet slice and frame cursor.
    current_packet: Vec<i16>,
    current_frame_pos: usize,

    /// Unwrapped sequence tracking.
    initialized: bool,
    last_raw_seq: u32,
    last_ext_seq: u64,
    highest_ext_seq: u64,
    first_ext_seq: u64,
    next_play_seq: u64,

    /// Sliding window of received sequence numbers for live packet loss %.
    recent_received: BTreeSet<u64>,

    /// Playout & clickless fade state.
    primed: bool,
    last_sample: [i16; 2],
    fade_out_remaining: usize,
    fade_in_remaining: usize,
    last_push_time: Option<Instant>,

    /// Cumulative counters.
    packets_received: u64,
    overflow_drops: u64,
    underruns: u64,
}

impl JitterInner {
    fn new(channels: usize, target_ms: u32) -> Self {
        let clamped_ch = channels.clamp(1, 2);
        let mut inner = Self {
            channels: clamped_ch,
            target_ms: 30,
            target_frames: 0,
            max_frames: 0,
            queue: BTreeMap::new(),
            queued_frames: 0,
            current_packet: Vec::new(),
            current_frame_pos: 0,
            initialized: false,
            last_raw_seq: 0,
            last_ext_seq: 0,
            highest_ext_seq: 0,
            first_ext_seq: 0,
            next_play_seq: 0,
            recent_received: BTreeSet::new(),
            primed: false,
            last_sample: [0; 2],
            fade_out_remaining: 0,
            fade_in_remaining: 0,
            last_push_time: None,
            packets_received: 0,
            overflow_drops: 0,
            underruns: 0,
        };
        inner.set_target_ms(target_ms);
        inner
    }

    fn set_target_ms(&mut self, target_ms: u32) {
        let clamped = target_ms.clamp(5, 200);
        self.target_ms = clamped;
        self.target_frames = (clamped as usize * FRAMES_PER_MS).max(FRAMES_PER_PACKET);
        // Allow headroom above target before trimming to prevent oscillation while bounding max latency.
        self.max_frames = (self.target_frames * 2 + 4 * FRAMES_PER_PACKET).max(8 * FRAMES_PER_PACKET);
        self.trim_overflow();
    }

    fn clear(&mut self) {
        self.queue.clear();
        self.queued_frames = 0;
        self.current_packet.clear();
        self.current_frame_pos = 0;
        self.initialized = false;
        self.recent_received.clear();
        self.primed = false;
        self.last_sample = [0; 2];
        self.fade_out_remaining = 0;
        self.fade_in_remaining = 0;
        self.last_push_time = None;
    }

    fn reset_stream(&mut self, raw_seq: u32) {
        self.queue.clear();
        self.queued_frames = 0;
        self.current_packet.clear();
        self.current_frame_pos = 0;
        self.recent_received.clear();
        self.initialized = true;
        self.last_raw_seq = raw_seq;
        self.last_ext_seq = raw_seq as u64;
        self.highest_ext_seq = self.last_ext_seq;
        self.first_ext_seq = self.last_ext_seq;
        self.next_play_seq = self.last_ext_seq;
        self.primed = false;
        self.fade_in_remaining = FADE_IN_FRAMES;
    }

    fn unwrap_seq(&self, raw_seq: u32) -> (u64, i64) {
        let diff = raw_seq.wrapping_sub(self.last_raw_seq) as i32 as i64;
        let ext = if diff >= 0 {
            self.last_ext_seq.saturating_add(diff as u64)
        } else {
            self.last_ext_seq.saturating_sub((-diff) as u64)
        };
        (ext, diff)
    }

    fn total_buffered_frames(&self) -> usize {
        let current_rem = (self.current_packet.len() / self.channels)
            .saturating_sub(self.current_frame_pos);
        self.queued_frames + current_rem
    }

    fn trim_overflow(&mut self) {
        if self.queued_frames <= self.max_frames {
            return;
        }
        // Trim oldest queued packets down to target + 1 packet so runaway latency recovers immediately.
        let trim_goal = self.target_frames + FRAMES_PER_PACKET;
        while self.queued_frames > trim_goal {
            if let Some((dropped_seq, pkt)) = self.queue.pop_first() {
                let frames = pkt.len() / self.channels;
                self.queued_frames = self.queued_frames.saturating_sub(frames);
                self.overflow_drops += 1;
                if dropped_seq >= self.next_play_seq {
                    self.next_play_seq = dropped_seq + 1;
                }
            } else {
                break;
            }
        }
    }

    fn push(&mut self, raw_seq: u32, mut samples: Vec<i16>) {
        // Align sample length to channel boundary.
        let usable = (samples.len() / self.channels) * self.channels;
        if usable == 0 {
            return;
        }
        samples.truncate(usable);
        let frames = usable / self.channels;

        self.last_push_time = Some(Instant::now());

        let ext_seq = if !self.initialized {
            self.reset_stream(raw_seq);
            self.last_ext_seq
        } else {
            let (ext, diff) = self.unwrap_seq(raw_seq);
            if diff.abs() > STREAM_RESET_JUMP_THRESHOLD {
                // Sender restarted or stream discontinuity > 2s.
                self.reset_stream(raw_seq);
                self.last_ext_seq
            } else {
                if ext > self.last_ext_seq {
                    self.last_raw_seq = raw_seq;
                    self.last_ext_seq = ext;
                }
                ext
            }
        };

        // Update sliding window loss statistics.
        if ext_seq > self.highest_ext_seq {
            self.highest_ext_seq = ext_seq;
            let min_keep = self.highest_ext_seq.saturating_sub(LOSS_WINDOW_PACKETS - 1);
            self.recent_received.retain(|&s| s >= min_keep);
        }
        let min_keep = self.highest_ext_seq.saturating_sub(LOSS_WINDOW_PACKETS - 1);
        if ext_seq >= min_keep {
            self.recent_received.insert(ext_seq);
        }
        self.packets_received += 1;

        // Ignore packets that arrived too late (already played past them).
        if self.primed && ext_seq < self.next_play_seq {
            return;
        }

        // Insert into reorder map (deduplicating retransmissions).
        if let Some(old) = self.queue.insert(ext_seq, samples) {
            let old_frames = old.len() / self.channels;
            self.queued_frames = self.queued_frames.saturating_sub(old_frames);
        }
        self.queued_frames += frames;

        // If unprimed and packet came earlier than current play cursor, adjust play cursor.
        if !self.primed && ext_seq < self.next_play_seq {
            self.next_play_seq = ext_seq;
        }

        self.trim_overflow();
    }

    fn pull_next_packet(&mut self) -> bool {
        if self.queue.is_empty() {
            return false;
        }

        // Exact next expected sequence available.
        if let Some(pkt) = self.queue.remove(&self.next_play_seq) {
            let frames = pkt.len() / self.channels;
            self.queued_frames = self.queued_frames.saturating_sub(frames);
            self.current_packet = pkt;
            self.current_frame_pos = 0;
            self.next_play_seq += 1;
            return true;
        }

        // Peek earliest available packet in reorder queue.
        let (&first_seq, _) = match self.queue.first_key_value() {
            Some(kv) => kv,
            None => return false,
        };

        if first_seq < self.next_play_seq {
            // Discard stale packet older than play cursor and try again.
            if let Some((_, pkt)) = self.queue.pop_first() {
                let frames = pkt.len() / self.channels;
                self.queued_frames = self.queued_frames.saturating_sub(frames);
            }
            return self.pull_next_packet();
        }

        // A gap exists (first_seq > next_play_seq): a packet was lost or delayed.
        let gap = first_seq - self.next_play_seq;
        if gap > 2 || self.queued_frames >= self.target_frames {
            // Advance directly to earliest available packet rather than stalling playback.
            if let Some((seq, pkt)) = self.queue.pop_first() {
                let frames = pkt.len() / self.channels;
                self.queued_frames = self.queued_frames.saturating_sub(frames);
                self.current_packet = pkt;
                self.current_frame_pos = 0;
                self.next_play_seq = seq + 1;
                // Gentle micro-fade-in across discontinuity to avoid clicks.
                self.fade_in_remaining = (FADE_IN_FRAMES / 2).max(8);
                return true;
            }
        }

        // Missing single packet with low buffer: skip that sequence slot so next pull gets first_seq,
        // while triggering smooth underrun fade for this callback if needed.
        self.next_play_seq += 1;
        false
    }

    fn write_fade_or_silence(&mut self, out_samples: &mut [i16], start_frame: usize) -> bool {
        let total_frames = out_samples.len() / self.channels;
        let mut wrote_fade = false;

        for f in start_frame..total_frames {
            let base = f * self.channels;
            if self.fade_out_remaining > 0 {
                wrote_fade = true;
                self.fade_out_remaining -= 1;
                let gain = self.fade_out_remaining as f32 / FADE_OUT_FRAMES as f32;
                for ch in 0..self.channels {
                    let v = (self.last_sample[ch] as f32 * gain).round() as i16;
                    out_samples[base + ch] = v;
                }
                if self.fade_out_remaining == 0 {
                    self.last_sample = [0; 2];
                }
            } else {
                for ch in 0..self.channels {
                    out_samples[base + ch] = 0;
                }
            }
        }

        wrote_fade
    }

    fn pop_frames(&mut self, out_samples: &mut [i16]) -> bool {
        let total_frames = out_samples.len() / self.channels;
        if total_frames == 0 {
            return false;
        }

        if !self.primed {
            if self.total_buffered_frames() >= self.target_frames {
                self.primed = true;
                self.fade_in_remaining = FADE_IN_FRAMES;
                self.fade_out_remaining = 0;
            } else {
                return self.write_fade_or_silence(out_samples, 0);
            }
        }

        let mut out_frame = 0usize;
        let mut wrote_any_audio = false;

        while out_frame < total_frames {
            let pkt_frames = self.current_packet.len() / self.channels;
            if self.current_frame_pos >= pkt_frames {
                if !self.pull_next_packet() {
                    // Underrun! Exit primed state and smoothly fade from last_sample to 0.
                    self.primed = false;
                    self.underruns += 1;
                    if self.last_sample.iter().any(|&s| s != 0) && self.fade_out_remaining == 0 {
                        self.fade_out_remaining = FADE_OUT_FRAMES;
                    }
                    let faded = self.write_fade_or_silence(out_samples, out_frame);
                    return wrote_any_audio || faded;
                }
            }

            let pkt_frames = self.current_packet.len() / self.channels;
            let avail = pkt_frames - self.current_frame_pos;
            let need = total_frames - out_frame;
            let copy_frames = avail.min(need);

            for i in 0..copy_frames {
                let src_base = (self.current_frame_pos + i) * self.channels;
                let dst_base = (out_frame + i) * self.channels;

                let fade_gain = if self.fade_in_remaining > 0 {
                    let done = FADE_IN_FRAMES - self.fade_in_remaining + 1;
                    self.fade_in_remaining -= 1;
                    (done as f32 / FADE_IN_FRAMES as f32).min(1.0)
                } else {
                    1.0
                };

                for ch in 0..self.channels {
                    let raw = self.current_packet[src_base + ch];
                    let val = if fade_gain < 1.0 {
                        (raw as f32 * fade_gain).round() as i16
                    } else {
                        raw
                    };
                    out_samples[dst_base + ch] = val;
                    self.last_sample[ch] = val;
                }
            }

            self.current_frame_pos += copy_frames;
            out_frame += copy_frames;
            wrote_any_audio = true;
        }

        wrote_any_audio
    }

    fn loss_counts(&self) -> (u64, u64) {
        if !self.initialized {
            return (0, 0);
        }
        let window_start = self
            .first_ext_seq
            .max(self.highest_ext_seq.saturating_sub(LOSS_WINDOW_PACKETS - 1));
        let expected = self.highest_ext_seq.saturating_sub(window_start) + 1;
        let received = self
            .recent_received
            .range(window_start..=self.highest_ext_seq)
            .count() as u64;
        let lost = expected.saturating_sub(received);
        (lost, expected)
    }

    fn stats(&self) -> JitterStats {
        let stale = self
            .last_push_time
            .map(|t| t.elapsed().as_millis() > 1500)
            .unwrap_or(true);
        let buffered_ms = if stale {
            0.0
        } else {
            self.total_buffered_frames() as f32 / FRAMES_PER_MS as f32
        };
        let (lost, expected) = self.loss_counts();
        let packet_loss_pct = if stale || expected == 0 {
            0.0
        } else {
            ((lost as f32 / expected as f32) * 100.0).clamp(0.0, 100.0)
        };
        JitterStats {
            active: !stale,
            buffered_ms,
            target_ms: self.target_ms,
            packet_loss_pct,
            packets_received: self.packets_received,
            packets_lost: lost,
            overflow_drops: self.overflow_drops,
            underruns: self.underruns,
        }
    }
}

/// Thread-safe adaptive PCM jitter buffer supporting 15ms / 30ms / 60ms targets,
/// packet reordering, sliding-window loss measurement, overflow trimming,
/// and click-free fade-to-zero on underrun.
pub struct JitterBuffer {
    inner: Mutex<JitterInner>,
}

impl JitterBuffer {
    pub fn new(channels: usize, target_ms: u32) -> Self {
        Self {
            inner: Mutex::new(JitterInner::new(channels, target_ms)),
        }
    }

    pub fn set_target_ms(&self, target_ms: u32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.set_target_ms(target_ms);
        }
    }

    pub fn target_ms(&self) -> u32 {
        self.inner.lock().map(|g| g.target_ms).unwrap_or(30)
    }

    pub fn push(&self, seq: u32, samples: Vec<i16>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.push(seq, samples);
        }
    }

    /// Fill `out_samples` (length must be `frames * channels`).
    /// Returns `true` if audio or smooth fade-out tail was written; `false` if pure silence.
    pub fn pop_frames(&self, out_samples: &mut [i16]) -> bool {
        if let Ok(mut guard) = self.inner.lock() {
            guard.pop_frames(out_samples)
        } else {
            out_samples.fill(0);
            false
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.clear();
        }
    }

    pub fn buffered_ms(&self) -> f32 {
        self.stats().buffered_ms
    }

    pub fn packet_loss_pct(&self) -> f32 {
        self.stats().packet_loss_pct
    }

    pub fn stats(&self) -> JitterStats {
        self.inner
            .lock()
            .map(|g| g.stats())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_mono_packet(value: i16) -> Vec<i16> {
        vec![value; FRAMES_PER_PACKET]
    }

    fn make_stereo_packet(left: i16, right: i16) -> Vec<i16> {
        let mut v = Vec::with_capacity(FRAMES_PER_PACKET * 2);
        for _ in 0..FRAMES_PER_PACKET {
            v.push(left);
            v.push(right);
        }
        v
    }

    #[test]
    fn test_priming_and_in_order_playback() {
        let jb = JitterBuffer::new(2, 15); // 15ms = 3 packets (720 frames)
        jb.push(1, make_stereo_packet(1000, -1000));
        jb.push(2, make_stereo_packet(2000, -2000));

        // Not yet primed (only 10ms buffered < 15ms target)
        let mut out = vec![99i16; FRAMES_PER_PACKET * 2];
        assert!(!jb.pop_frames(&mut out));
        assert!(out.iter().all(|&s| s == 0));

        // Push 3rd packet -> reaches 15ms target and primes!
        jb.push(3, make_stereo_packet(3000, -3000));
        assert!(jb.pop_frames(&mut out));
        // Tail of first packet (after fade-in) equals exact sample value
        let last_idx = out.len() - 2;
        assert_eq!(out[last_idx], 1000);
        assert_eq!(out[last_idx + 1], -1000);

        // Next two packets come out in order
        assert!(jb.pop_frames(&mut out));
        assert_eq!(out[0], 2000);
        assert_eq!(out[1], -2000);

        assert!(jb.pop_frames(&mut out));
        assert_eq!(out[0], 3000);
        assert_eq!(out[1], -3000);
    }

    #[test]
    fn test_out_of_order_reordering_and_zero_loss() {
        let jb = JitterBuffer::new(1, 15);
        jb.push(10, make_mono_packet(100));
        jb.push(12, make_mono_packet(300));
        jb.push(11, make_mono_packet(200)); // arrives late, before playback

        let stats = jb.stats();
        assert_eq!(stats.packets_lost, 0);
        assert!((stats.packet_loss_pct - 0.0).abs() < 0.01);

        let mut out = vec![0i16; FRAMES_PER_PACKET];
        assert!(jb.pop_frames(&mut out));
        assert_eq!(*out.last().unwrap(), 100);

        assert!(jb.pop_frames(&mut out));
        assert_eq!(out[0], 200);

        assert!(jb.pop_frames(&mut out));
        assert_eq!(out[0], 300);
    }

    #[test]
    fn test_packet_loss_tracking() {
        let jb = JitterBuffer::new(1, 15);
        // Send 1, 2, 4, 5 (seq 3 missing => 1 lost out of 5 = 20%)
        jb.push(1, make_mono_packet(10));
        jb.push(2, make_mono_packet(20));
        jb.push(4, make_mono_packet(40));
        jb.push(5, make_mono_packet(50));

        let stats = jb.stats();
        assert_eq!(stats.packets_lost, 1);
        assert!((stats.packet_loss_pct - 20.0).abs() < 0.5);
    }

    #[test]
    fn test_overflow_trim_bounds_latency() {
        let jb = JitterBuffer::new(1, 15);
        // Push 60 packets = 300ms of audio into a 15ms buffer
        for seq in 0..60u32 {
            jb.push(seq, make_mono_packet((seq as i16) * 10));
        }
        let stats = jb.stats();
        assert!(stats.overflow_drops > 0);
        // Latency must stay tightly bounded (well below 100ms)
        assert!(
            stats.buffered_ms <= 55.0,
            "buffered_ms was {}, expected <= 55ms",
            stats.buffered_ms
        );
    }

    #[test]
    fn test_smooth_underrun_fade_to_zero() {
        let jb = JitterBuffer::new(1, 15);
        jb.push(1, make_mono_packet(16000));
        jb.push(2, make_mono_packet(16000));
        jb.push(3, make_mono_packet(16000));

        let mut out = vec![0i16; FRAMES_PER_PACKET];
        assert!(jb.pop_frames(&mut out));
        assert!(jb.pop_frames(&mut out));
        assert!(jb.pop_frames(&mut out));
        assert_eq!(*out.last().unwrap(), 16000);

        // Next pop hits underrun: must ramp smoothly from ~16000 down to 0, never popping instantly.
        let mut underrun_out = vec![0i16; FRAMES_PER_PACKET];
        assert!(jb.pop_frames(&mut underrun_out));
        assert!(underrun_out[0] > 14000, "first fade sample should be near 16000, got {}", underrun_out[0]);
        assert!(underrun_out[FADE_OUT_FRAMES / 2] > 4000 && underrun_out[FADE_OUT_FRAMES / 2] < 12000);
        assert_eq!(underrun_out[FADE_OUT_FRAMES], 0);
        assert_eq!(*underrun_out.last().unwrap(), 0);
        // Verify monotonic decrease across fade ramp
        for w in underrun_out[..FADE_OUT_FRAMES].windows(2) {
            assert!(w[0] >= w[1], "fade ramp should be non-increasing: {} < {}", w[0], w[1]);
        }

        // Subsequent pop while empty returns pure silence (false)
        assert!(!jb.pop_frames(&mut underrun_out));
        assert!(underrun_out.iter().all(|&s| s == 0));
    }

    #[test]
    fn test_dynamic_target_latency_switch() {
        let jb = JitterBuffer::new(1, 60);
        for seq in 0..20u32 {
            jb.push(seq, make_mono_packet(500));
        }
        assert!(jb.buffered_ms() >= 90.0);

        // Switch down to 15ms -> immediately trims excess backlog
        jb.set_target_ms(15);
        assert_eq!(jb.target_ms(), 15);
        assert!(jb.buffered_ms() <= 25.0);
    }
}
