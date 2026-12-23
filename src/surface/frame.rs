//! Local record: u32be length, u16be metadata length, MessagePack metadata,
//! four-byte format tag, payload. The length excludes its own four bytes.
use std::{
    io::Cursor,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use image::{ImageDecoder, codecs::jpeg::JpegDecoder};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{decimal, desktop::Rect, surface::SurfaceBindingRef};

pub const MAX_METADATA_BYTES: usize = 8 * 1024;
pub const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PIXELS: u32 = 2_097_152;
pub const MAX_DIMENSION: u32 = 8192;
pub const MAX_FPS: u8 = 30;
pub const DEFAULT_FPS: u8 = 15;
pub const SESSION_FRAME_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum FrameFormat {
    Rgb3,
    /// Planar Y, U, V with 2x2 chroma subsampling (BT.601 limited range).
    I420,
    Jpeg,
    Rept,
}

pub type FrameFormats = Vec<FrameFormat>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FrameSequence {
    #[serde(with = "decimal")]
    pub stream_generation: u64,
    #[serde(with = "decimal")]
    pub sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMetadata {
    pub binding: SurfaceBindingRef,
    pub frame: FrameSequence,
    pub bounds: Rect,
    pub width: u32,
    pub height: u32,
    #[serde(with = "decimal")]
    pub layout_revision: u64,
    #[serde(with = "decimal")]
    pub source_revision: u64,
    pub repeat_base: Option<FrameSequence>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LocalFrame {
    pub metadata: FrameMetadata,
    pub format: FrameFormat,
    pub payload: Arc<[u8]>,
}

impl std::fmt::Debug for LocalFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalFrame")
            .field("format", &self.format)
            .field("bytes", &self.payload.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameAck {
    Delivered(FrameSequence),
    Skipped(FrameSequence),
}

/// Per recipient. A newer successor may replace only the queued frame.
#[derive(Default)]
pub struct FrameMailbox {
    pub in_flight: Option<FrameSequence>,
    pub successor: Option<LocalFrame>,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("invalid frame record length")]
    Length,
    #[error("invalid frame metadata")]
    Metadata,
    #[error("invalid frame dimensions")]
    Dimensions,
    #[error("unknown frame tag")]
    Format,
    #[error("invalid frame payload")]
    Payload,
    #[error("no matching acknowledged base, send a full frame")]
    FullFrameRequired,
    #[error("obsolete frame sequence")]
    Stale,
    #[error("acknowledgement does not match the in-flight frame")]
    UnexpectedAck,
    #[error("session frame budget exceeded")]
    BudgetExceeded,
}

const RECORD_OVERHEAD: usize = 2 + 4;

/// Validate a transport prefix before reserving any space for the body.
pub fn record_length(prefix: [u8; 4]) -> Result<usize, FrameError> {
    let len = u32::from_be_bytes(prefix) as usize;
    if !(RECORD_OVERHEAD + 1..=RECORD_OVERHEAD + MAX_METADATA_BYTES + MAX_PAYLOAD_BYTES)
        .contains(&len)
    {
        return Err(FrameError::Length);
    }
    Ok(len)
}

impl FrameFormat {
    fn tag(self) -> [u8; 4] {
        match self {
            Self::Rgb3 => *b"RGB3",
            Self::I420 => *b"I420",
            Self::Jpeg => *b"JPEG",
            Self::Rept => *b"REPT",
        }
    }

    fn from_tag(tag: &[u8]) -> Result<Self, FrameError> {
        match tag {
            b"RGB3" => Ok(Self::Rgb3),
            b"I420" => Ok(Self::I420),
            b"JPEG" => Ok(Self::Jpeg),
            b"REPT" => Ok(Self::Rept),
            _ => Err(FrameError::Format),
        }
    }
}

impl FrameMetadata {
    fn pixels(&self) -> Result<usize, FrameError> {
        let Rect {
            x,
            y,
            width,
            height,
        } = self.bounds;
        if width == 0
            || height == 0
            || x.checked_add_unsigned(width - 1).is_none()
            || y.checked_add_unsigned(height - 1).is_none()
            || !(1..=MAX_DIMENSION).contains(&self.width)
            || !(1..=MAX_DIMENSION).contains(&self.height)
        {
            return Err(FrameError::Dimensions);
        }
        self.width
            .checked_mul(self.height)
            .filter(|&pixels| pixels <= MAX_PIXELS)
            .map(|pixels| pixels as usize)
            .ok_or(FrameError::Dimensions)
    }

    fn repeats(&self, base: &Self) -> bool {
        self.repeat_base == Some(base.frame)
            && self.frame.stream_generation == base.frame.stream_generation
            && self.frame.sequence > base.frame.sequence
            && self.binding == base.binding
            && self.bounds == base.bounds
            && self.width == base.width
            && self.height == base.height
            && self.layout_revision == base.layout_revision
            && self.source_revision == base.source_revision
    }
}

/// Clone once per recipient in the same Session. Reservations also cover
/// temporary I/O buffers outside the two mailbox slots.
#[derive(Clone, Default)]
pub struct FrameBudget(Arc<AtomicUsize>);

pub struct FrameReservation {
    budget: FrameBudget,
    bytes: usize,
}

impl FrameBudget {
    pub fn used(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    pub fn reserve(&self, bytes: usize) -> Result<FrameReservation, FrameError> {
        let mut reservation = FrameReservation {
            budget: self.clone(),
            bytes: 0,
        };
        reservation.resize(bytes)?;
        Ok(reservation)
    }
}

impl FrameReservation {
    fn resize(&mut self, bytes: usize) -> Result<(), FrameError> {
        let mut used = self.budget.used();
        loop {
            let next = (used - self.bytes)
                .checked_add(bytes)
                .filter(|&n| n <= SESSION_FRAME_BYTES)
                .ok_or(FrameError::BudgetExceeded)?;
            match self.budget.0.compare_exchange_weak(
                used,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => used = actual,
            }
        }
        self.bytes = bytes;
        Ok(())
    }
}

impl Drop for FrameReservation {
    fn drop(&mut self) {
        self.budget.0.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// One recipient's clean local channel. A transport ACK never publishes an
/// observation, sets a capture timestamp or acknowledges a model exchange.
pub struct FrameChannel {
    mailbox: FrameMailbox,
    budget: FrameBudget,
    queued: Option<FrameReservation>,
    sent: Option<(FrameMetadata, FrameReservation)>,
    base: Option<FrameMetadata>,
    latest: Option<FrameSequence>,
    skipped: u64,
}

impl FrameChannel {
    pub fn new(budget: FrameBudget) -> Self {
        Self {
            mailbox: FrameMailbox::default(),
            budget,
            queued: None,
            sent: None,
            base: None,
            latest: None,
            skipped: 0,
        }
    }

    pub fn mailbox(&self) -> &FrameMailbox {
        &self.mailbox
    }

    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    pub fn acknowledged_base(&self) -> Option<FrameSequence> {
        self.base.as_ref().map(|base| base.frame)
    }

    /// Replace only a waiting successor. Report its disposition to the sender.
    pub fn enqueue(&mut self, frame: LocalFrame) -> Result<Option<FrameAck>, FrameError> {
        self.validate(&frame.metadata, frame.format, &frame.payload)?;
        self.queue(frame.metadata, frame.format, frame.payload.len(), || {
            frame.payload
        })
    }

    fn queue(
        &mut self,
        meta: FrameMetadata,
        format: FrameFormat,
        bytes: usize,
        payload: impl FnOnce() -> Arc<[u8]>,
    ) -> Result<Option<FrameAck>, FrameError> {
        if self.latest.is_some_and(|latest| meta.frame <= latest) {
            return Err(FrameError::Stale);
        }
        if let Some(queued) = &mut self.queued {
            queued.resize(bytes)?;
        } else {
            self.queued = Some(self.budget.reserve(bytes)?);
        }
        self.latest = Some(meta.frame);
        let skipped = self.mailbox.successor.take().map(|old| {
            self.skipped = self.skipped.saturating_add(1);
            FrameAck::Skipped(old.metadata.frame)
        });
        self.mailbox.successor = Some(LocalFrame {
            metadata: meta,
            format,
            payload: payload(),
        });
        Ok(skipped)
    }

    /// Hand off at most one frame. A full frame acknowledged while a repeat
    /// was waiting may have displaced the repeat's base.
    pub fn take_next(&mut self) -> Result<Option<LocalFrame>, FrameError> {
        if self.mailbox.in_flight.is_some() {
            return Ok(None);
        }
        let Some(frame) = self.mailbox.successor.take() else {
            return Ok(None);
        };
        let charge = self.queued.take().unwrap();
        if frame.format == FrameFormat::Rept && self.require_base(&frame.metadata).is_err() {
            self.skipped = self.skipped.saturating_add(1);
            return Err(FrameError::FullFrameRequired);
        }
        self.mailbox.in_flight = Some(frame.metadata.frame);
        self.sent = Some((frame.metadata.clone(), charge));
        Ok(Some(frame))
    }

    pub fn acknowledge(&mut self, ack: FrameAck) -> Result<(), FrameError> {
        let (FrameAck::Delivered(id) | FrameAck::Skipped(id)) = ack;
        if self.mailbox.in_flight != Some(id) {
            return Err(FrameError::UnexpectedAck);
        }
        self.mailbox.in_flight = None;
        let (sent, _) = self.sent.take().unwrap();
        match ack {
            FrameAck::Delivered(_) if sent.repeat_base.is_none() => self.base = Some(sent),
            FrameAck::Delivered(_) => {}
            FrameAck::Skipped(_) => self.skipped = self.skipped.saturating_add(1),
        }
        Ok(())
    }

    /// Invalidate pending ACKs and require fresh pixels before any repeat.
    pub fn retire(&mut self) {
        self.skipped = self
            .skipped
            .saturating_add(u64::from(self.sent.is_some()) + u64::from(self.queued.is_some()));
        self.mailbox = FrameMailbox::default();
        self.queued = None;
        self.sent = None;
        self.base = None;
    }

    fn validate(
        &self,
        meta: &FrameMetadata,
        format: FrameFormat,
        data: &[u8],
    ) -> Result<(), FrameError> {
        let pixels = meta.pixels()?;
        if data.len() > MAX_PAYLOAD_BYTES {
            return Err(FrameError::Length);
        }
        if format != FrameFormat::Rept && meta.repeat_base.is_some() {
            return Err(FrameError::Metadata);
        }
        let rgb = pixels.checked_mul(3).ok_or(FrameError::Dimensions)?;
        match format {
            FrameFormat::Rgb3 if data.len() == rgb => Ok(()),
            FrameFormat::I420
                if meta.width.is_multiple_of(2)
                    && meta.height.is_multiple_of(2)
                    && data.len() == rgb / 2 =>
            {
                Ok(())
            }
            FrameFormat::Jpeg => self.validate_jpeg(meta, data),
            FrameFormat::Rept if data.is_empty() => self.require_base(meta),
            _ => Err(FrameError::Payload),
        }
    }

    fn require_base(&self, meta: &FrameMetadata) -> Result<(), FrameError> {
        if !self.base.as_ref().is_some_and(|base| meta.repeats(base)) {
            return Err(FrameError::FullFrameRequired);
        }
        Ok(())
    }

    fn validate_jpeg(&self, meta: &FrameMetadata, data: &[u8]) -> Result<(), FrameError> {
        if !data.starts_with(&[0xff, 0xd8]) || !data.ends_with(&[0xff, 0xd9]) {
            return Err(FrameError::Payload);
        }
        // The decoder buffers the encoded input. Check its header against the
        // bounded raster before allowing a pixel allocation.
        let _input = self.budget.reserve(data.len())?;
        let decoder = JpegDecoder::new(Cursor::new(data)).map_err(|_| FrameError::Payload)?;
        if decoder.dimensions() != (meta.width, meta.height) {
            return Err(FrameError::Dimensions);
        }
        let bytes = usize::try_from(decoder.total_bytes()).map_err(|_| FrameError::Dimensions)?;
        let _output = self.budget.reserve(bytes)?;
        decoder
            .read_image(&mut vec![0; bytes])
            .map_err(|_| FrameError::Payload)
    }

    pub fn encode(&self, frame: &LocalFrame) -> Result<EncodedFrame, FrameError> {
        self.validate(&frame.metadata, frame.format, &frame.payload)?;
        self.encode_validated(frame)
    }

    /// The queued frame was validated on insertion. Avoid decoding a JPEG a
    /// second time on the send path and release credit if encoding fails.
    pub fn encode_next(&mut self) -> Result<Option<EncodedFrame>, FrameError> {
        let Some(frame) = self.take_next()? else {
            return Ok(None);
        };
        match self.encode_validated(&frame) {
            Ok(record) => Ok(Some(record)),
            Err(error) => {
                self.acknowledge(FrameAck::Skipped(frame.metadata.frame))?;
                Err(error)
            }
        }
    }

    fn encode_validated(&self, frame: &LocalFrame) -> Result<EncodedFrame, FrameError> {
        let mut buf = [0; MAX_METADATA_BYTES];
        let mut writer = Cursor::new(&mut buf[..]);
        rmp_serde::encode::write_named(&mut writer, &frame.metadata)
            .map_err(|_| FrameError::Metadata)?;
        let meta_len = writer.position() as usize;
        let len = RECORD_OVERHEAD
            .checked_add(meta_len)
            .and_then(|v| v.checked_add(frame.payload.len()))
            .ok_or(FrameError::Length)?;
        let total = len.checked_add(4).ok_or(FrameError::Length)?;
        let charge = self.budget.reserve(total)?;
        let mut record = Vec::with_capacity(total);
        record.extend_from_slice(&(len as u32).to_be_bytes());
        record.extend_from_slice(&(meta_len as u16).to_be_bytes());
        record.extend_from_slice(&buf[..meta_len]);
        record.extend_from_slice(&frame.format.tag());
        record.extend_from_slice(&frame.payload);
        Ok(EncodedFrame {
            record,
            _charge: charge,
        })
    }

    /// Decode directly into the mailbox. Validate and reserve before copying
    /// the payload, with the same replacement semantics as enqueue.
    pub fn decode(&mut self, record: &[u8]) -> Result<Option<FrameAck>, FrameError> {
        let (metadata, format, data) = Self::parse_record(record)?;
        self.enqueue_record(metadata, format, data)
    }

    pub(super) fn parse_record(
        record: &[u8],
    ) -> Result<(FrameMetadata, FrameFormat, &[u8]), FrameError> {
        let (prefix, body) = record.split_first_chunk::<4>().ok_or(FrameError::Length)?;
        if record_length(*prefix)? != body.len() {
            return Err(FrameError::Length);
        }
        let meta_len = u16::from_be_bytes([body[0], body[1]]) as usize;
        if !(1..=MAX_METADATA_BYTES).contains(&meta_len) {
            return Err(FrameError::Metadata);
        }
        let (meta, rest) = body[2..]
            .split_at_checked(meta_len)
            .ok_or(FrameError::Length)?;
        let (tag, data) = rest.split_first_chunk::<4>().ok_or(FrameError::Length)?;
        let format = FrameFormat::from_tag(tag)?;
        let mut reader = rmp_serde::Deserializer::new(Cursor::new(meta));
        reader.set_max_depth(16);
        let metadata = FrameMetadata::deserialize(&mut reader).map_err(|_| FrameError::Metadata)?;
        if reader.position() != meta_len as u64 {
            return Err(FrameError::Metadata);
        }
        Ok((metadata, format, data))
    }

    pub(super) fn enqueue_record(
        &mut self,
        metadata: FrameMetadata,
        format: FrameFormat,
        data: &[u8],
    ) -> Result<Option<FrameAck>, FrameError> {
        self.validate(&metadata, format, data)?;
        self.queue(metadata, format, data.len(), || Arc::from(data))
    }
}

/// Keeps the wire bytes charged until the transport releases the record.
pub struct EncodedFrame {
    record: Vec<u8>,
    _charge: FrameReservation,
}

impl AsRef<[u8]> for EncodedFrame {
    fn as_ref(&self) -> &[u8] {
        &self.record
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};

    fn id(sequence: u64) -> FrameSequence {
        FrameSequence {
            stream_generation: 2,
            sequence,
        }
    }

    fn rgb(sequence: u64) -> LocalFrame {
        LocalFrame {
            metadata: FrameMetadata {
                binding: SurfaceBindingRef {
                    surface_id: 4,
                    binding_generation: 1,
                },
                frame: id(sequence),
                bounds: Rect {
                    x: -2,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                width: 2,
                height: 2,
                layout_revision: 3,
                source_revision: 4,
                repeat_base: None,
            },
            format: FrameFormat::Rgb3,
            payload: Arc::from([20; 12]),
        }
    }

    fn repeat(sequence: u64, base: u64) -> LocalFrame {
        let mut frame = rgb(sequence);
        frame.format = FrameFormat::Rept;
        frame.payload = Arc::from([]);
        frame.metadata.repeat_base = Some(id(base));
        frame
    }

    fn jpeg() -> LocalFrame {
        let mut frame = rgb(1);
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes)
            .encode(&frame.payload, 2, 2, ExtendedColorType::Rgb8)
            .unwrap();
        frame.format = FrameFormat::Jpeg;
        frame.payload = bytes.into();
        frame
    }

    fn channel() -> FrameChannel {
        FrameChannel::new(FrameBudget::default())
    }

    fn deliver(c: &mut FrameChannel, frame: LocalFrame) {
        let id = frame.metadata.frame;
        c.enqueue(frame).unwrap();
        c.take_next().unwrap().unwrap();
        c.acknowledge(FrameAck::Delivered(id)).unwrap();
    }

    #[test]
    fn binary_records_round_trip_with_exact_lengths_and_tags() {
        let mut i420 = rgb(1);
        i420.format = FrameFormat::I420;
        i420.payload = Arc::from([16, 16, 16, 16, 128, 128]);
        for frame in [rgb(1), i420, jpeg(), repeat(2, 1)] {
            let mut recipient = channel();
            if frame.format == FrameFormat::Rept {
                deliver(&mut recipient, rgb(1));
            }
            let record = recipient.encode(&frame).unwrap();
            let bytes = record.as_ref();
            assert_eq!(
                record_length(bytes[..4].try_into().unwrap()),
                Ok(bytes.len() - 4)
            );
            let len = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
            assert_eq!(&bytes[6 + len..10 + len], &frame.format.tag());
            assert_eq!(&bytes[10 + len..], frame.payload.as_ref());
            recipient.decode(bytes).unwrap();
            assert_eq!(recipient.take_next().unwrap(), Some(frame));
        }
    }

    #[test]
    fn malformed_records_are_rejected_without_consuming_a_slot() {
        let mut c = channel();
        let encoded = c.encode(&rgb(1)).unwrap();
        let bytes = encoded.as_ref();
        for n in 0..bytes.len() {
            assert!(c.decode(&bytes[..n]).is_err());
        }
        assert_eq!(
            record_length(u32::MAX.to_be_bytes()),
            Err(FrameError::Length)
        );
        for len in [0, (MAX_METADATA_BYTES + 1) as u16, u16::MAX] {
            let mut bad = bytes.to_vec();
            bad[4..6].copy_from_slice(&len.to_be_bytes());
            assert_eq!(c.decode(&bad), Err(FrameError::Metadata));
        }
        let mut bad = bytes.to_vec();
        let tag = 6 + u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
        bad[tag..tag + 4].copy_from_slice(b"BAD!");
        assert_eq!(c.decode(&bad), Err(FrameError::Format));
        bad[6] = 0xc1;
        bad[tag..tag + 4].copy_from_slice(b"RGB3");
        assert_eq!(c.decode(&bad), Err(FrameError::Metadata));
        assert!(c.mailbox().successor.is_none());
    }

    #[test]
    fn dimensions_raw_lengths_and_complete_jpeg_are_checked() {
        let mut c = channel();
        for (w, h) in [(0, 1), (u32::MAX, u32::MAX), (8193, 2), (2048, 1025)] {
            let mut frame = rgb(1);
            frame.metadata.width = w;
            frame.metadata.height = h;
            assert_eq!(c.enqueue(frame), Err(FrameError::Dimensions));
        }
        let mut bad = rgb(1);
        bad.metadata.bounds.x = i32::MAX;
        assert_eq!(c.enqueue(bad), Err(FrameError::Dimensions));
        let mut odd = rgb(1);
        odd.format = FrameFormat::I420;
        odd.metadata.width = 1;
        odd.payload = Arc::from([0; 3]);
        assert_eq!(c.enqueue(odd), Err(FrameError::Payload));
        let mut frame = rgb(1);
        frame.payload = Arc::from([0; 11]);
        assert_eq!(c.enqueue(frame), Err(FrameError::Payload));
        let mut bad = jpeg();
        bad.metadata.width = 3;
        assert_eq!(c.enqueue(bad), Err(FrameError::Dimensions));
        let mut bad = jpeg();
        bad.payload = Arc::from(&bad.payload[..bad.payload.len() - 1]);
        assert_eq!(c.enqueue(bad), Err(FrameError::Payload));
        let mut bad = jpeg();
        bad.payload = Arc::from([0xff, 0xd8, 0xff, 0xd9]);
        assert_eq!(c.enqueue(bad), Err(FrameError::Payload));
        let mut oversized = rgb(1);
        oversized.payload = vec![0; MAX_PAYLOAD_BYTES + 1].into();
        assert_eq!(c.enqueue(oversized), Err(FrameError::Length));
    }

    #[test]
    fn stall_keeps_one_in_flight_and_only_the_newest_successor() {
        let mut c = channel();
        c.enqueue(rgb(1)).unwrap();
        assert_eq!(c.take_next().unwrap(), Some(rgb(1)));
        c.enqueue(rgb(2)).unwrap();
        for seq in 3..=99 {
            assert_eq!(
                c.enqueue(rgb(seq)),
                Ok(Some(FrameAck::Skipped(id(seq - 1))))
            );
            assert_eq!(c.take_next().unwrap(), None);
        }
        assert_eq!(c.skipped(), 97);
        assert_eq!(c.enqueue(rgb(50)), Err(FrameError::Stale));
        assert_eq!(
            c.acknowledge(FrameAck::Delivered(id(98))),
            Err(FrameError::UnexpectedAck)
        );
        assert_eq!(c.mailbox().in_flight, Some(id(1)));
        c.acknowledge(FrameAck::Skipped(id(1))).unwrap();
        assert_eq!(c.skipped(), 98);
        assert_eq!(c.take_next().unwrap(), Some(rgb(99)));
        c.retire();
        assert_eq!(
            c.acknowledge(FrameAck::Delivered(id(99))),
            Err(FrameError::UnexpectedAck)
        );
    }

    #[test]
    fn repeat_needs_the_recipients_current_delivered_full_frame() {
        let mut c = channel();
        c.enqueue(rgb(1)).unwrap();
        c.take_next().unwrap();
        assert_eq!(c.enqueue(repeat(2, 1)), Err(FrameError::FullFrameRequired));
        c.acknowledge(FrameAck::Skipped(id(1))).unwrap();
        assert_eq!(c.enqueue(repeat(2, 1)), Err(FrameError::FullFrameRequired));
        deliver(&mut c, rgb(2));
        let record = c.encode(&repeat(3, 2)).unwrap();
        assert_eq!(
            channel().decode(record.as_ref()),
            Err(FrameError::FullFrameRequired)
        );
        deliver(&mut c, repeat(3, 2));
        assert_eq!(c.acknowledged_base(), Some(id(2)));
        assert_eq!(c.enqueue(repeat(4, 3)), Err(FrameError::FullFrameRequired));
        for change in 0..6 {
            let mut bad = repeat(4, 2);
            match change {
                0 => bad.metadata.frame.stream_generation += 1,
                1 => bad.metadata.binding.binding_generation += 1,
                2 => bad.metadata.layout_revision += 1,
                3 => bad.metadata.bounds.x += 1,
                4 => bad.metadata.source_revision += 1,
                _ => bad.metadata.width += 1,
            }
            assert_eq!(c.enqueue(bad), Err(FrameError::FullFrameRequired));
        }
        c.enqueue(rgb(4)).unwrap();
        c.take_next().unwrap();
        c.enqueue(repeat(5, 2)).unwrap();
        c.acknowledge(FrameAck::Delivered(id(4))).unwrap();
        assert_eq!(c.take_next(), Err(FrameError::FullFrameRequired));
        c.retire();
        assert_eq!(c.enqueue(repeat(6, 4)), Err(FrameError::FullFrameRequired));
    }

    #[test]
    fn session_budget_charges_mailboxes_and_wire_buffers_until_released() {
        let budget = FrameBudget::default();
        let mut first = FrameChannel::new(budget.clone());
        let mut second = FrameChannel::new(budget.clone());
        let held = budget.reserve(SESSION_FRAME_BYTES - 24).unwrap();
        first.enqueue(rgb(1)).unwrap();
        first.take_next().unwrap();
        first.enqueue(rgb(2)).unwrap();
        assert_eq!(budget.used(), SESSION_FRAME_BYTES);
        assert!(budget.reserve(usize::MAX).is_err());
        assert_eq!(second.enqueue(rgb(1)), Err(FrameError::BudgetExceeded));
        first.enqueue(rgb(3)).unwrap();
        first.acknowledge(FrameAck::Delivered(id(1))).unwrap();
        second.enqueue(rgb(1)).unwrap();
        drop(held);
        first.retire();
        drop(second);
        assert_eq!(budget.used(), 0);
        let record = first.encode(&rgb(4)).unwrap();
        assert_eq!(budget.used(), record.as_ref().len());
        drop(record);
        assert_eq!(budget.used(), 0);
    }
}
