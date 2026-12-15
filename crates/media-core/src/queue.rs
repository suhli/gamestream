//! Bounded low-latency queues with explicit stale-frame drop policy.

use crate::video::{FrameType, VideoFrame};
use std::collections::VecDeque;

/// Result of pushing a video frame into [`BoundedFrameQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// Queued without dropping any frame.
    Enqueued,
    /// Dropped `dropped` stale frames to preserve low latency; `need_idr` indicates
    /// whether the caller should request an IDR keyframe for clean recovery.
    DroppedStale { dropped: usize, need_idr: bool },
}

/// Fixed-capacity video frame queue enforcing bounded memory and low latency.
///
/// Under congestion, stale non-IDR frames are evicted first; if an incoming IDR arrives,
/// all older queued frames are flushed immediately so the decoder jumps straight to live.
#[derive(Debug)]
pub struct BoundedFrameQueue {
    capacity: usize,
    queue: VecDeque<VideoFrame>,
    dropped_total: u64,
    awaiting_idr: bool,
}

impl BoundedFrameQueue {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            queue: VecDeque::with_capacity(cap),
            dropped_total: 0,
            awaiting_idr: false,
        }
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn dropped_total(&self) -> u64 {
        self.dropped_total
    }

    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// Push a frame according to the low-latency drop policy.
    pub fn push(&mut self, frame: VideoFrame) -> PushOutcome {
        if frame.frame_type == FrameType::Idr {
            // An IDR supersedes all queued stale frames.
            let dropped = self.queue.len();
            self.queue.clear();
            self.dropped_total += dropped as u64;
            self.awaiting_idr = false;
            self.queue.push_back(frame);
            if dropped > 0 {
                return PushOutcome::DroppedStale {
                    dropped,
                    need_idr: false,
                };
            }
            return PushOutcome::Enqueued;
        }

        // If a previous P-frame was dropped, drop subsequent P-frames until an IDR arrives
        // to avoid decoding artifacts from broken reference chains.
        if self.awaiting_idr {
            self.dropped_total += 1;
            return PushOutcome::DroppedStale {
                dropped: 1,
                need_idr: true,
            };
        }

        if self.queue.len() < self.capacity {
            self.queue.push_back(frame);
            return PushOutcome::Enqueued;
        }

        // Queue full and incoming is a P-frame: drop queued stale frames + this P-frame,
        // mark awaiting_idr so encoder emits a fresh IDR.
        let dropped = self.queue.len() + 1;
        self.queue.clear();
        self.dropped_total += dropped as u64;
        self.awaiting_idr = true;
        PushOutcome::DroppedStale {
            dropped,
            need_idr: true,
        }
    }

    pub fn pop(&mut self) -> Option<VideoFrame> {
        self.queue.pop_front()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.awaiting_idr = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{VideoCodec, VideoPayload};
    use bytes::Bytes;

    fn dummy_frame(idx: u32, frame_type: FrameType) -> VideoFrame {
        VideoFrame {
            frame_index: idx,
            capture_pts_us: idx as u64 * 16_666,
            capture_duration_us: 100,
            encode_duration_us: 0,
            frame_type,
            payload: VideoPayload::Encoded {
                codec: VideoCodec::H264,
                data: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            },
        }
    }

    #[test]
    fn congestion_drops_stale_pframes_and_recovers_on_idr() {
        let mut q = BoundedFrameQueue::new(2);
        assert_eq!(
            q.push(dummy_frame(1, FrameType::Idr)),
            PushOutcome::Enqueued
        );
        assert_eq!(
            q.push(dummy_frame(2, FrameType::PFrame)),
            PushOutcome::Enqueued
        );
        // Queue full -> triggers drop + need_idr
        assert_eq!(
            q.push(dummy_frame(3, FrameType::PFrame)),
            PushOutcome::DroppedStale {
                dropped: 3,
                need_idr: true
            }
        );
        assert!(q.is_awaiting_idr());
        // Subsequent P-frame also dropped while awaiting IDR
        assert_eq!(
            q.push(dummy_frame(4, FrameType::PFrame)),
            PushOutcome::DroppedStale {
                dropped: 1,
                need_idr: true
            }
        );
        // IDR recovers cleanly
        assert_eq!(
            q.push(dummy_frame(5, FrameType::Idr)),
            PushOutcome::Enqueued
        );
        assert!(!q.is_awaiting_idr());
        assert_eq!(q.pop().unwrap().frame_index, 5);
    }
}
