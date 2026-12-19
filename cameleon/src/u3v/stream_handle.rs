/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! This module contains low level streaming implementation for `U3V` device.

use std::{
    convert::TryInto,
    sync::mpsc,
    sync::{mpsc::TryRecvError, Arc, Mutex},
    time::Duration,
};

use cameleon_device::u3v::{self, async_read::AsyncPool, protocol::stream as u3v_stream};
use tracing::{error, info, warn};

use crate::{
    camera::PayloadStream,
    payload::{ImageInfo, Payload, PayloadSender, PayloadType},
    ControlError, ControlResult, DeviceControl, DeviceIoError, StreamError, StreamResult,
};

use super::register_map::Abrm;

/// This type is used to receive stream packets from the device.
pub struct StreamHandle {
    /// Inner channel to receive payload data.
    pub inner: Arc<Mutex<u3v::ReceiveChannel>>,
    /// Parameters for streaming.
    params: StreamParams,
    cancellation_tx: Option<mpsc::SyncSender<()>>,
}

macro_rules! unwrap_or_poisoned {
    ($res:expr) => {{
        $res.map_err(|cause| {
            let err = StreamError::Poisoned(cause.to_string().into());
            error!(?err);
            err
        })
    }};
}

impl StreamHandle {
    pub(super) fn new(device: &u3v::Device) -> ControlResult<Option<Self>> {
        let inner = device.stream_channel()?;
        Ok(inner.map(|inner| Self {
            inner: Arc::new(Mutex::new(inner)),
            params: StreamParams::default(),
            cancellation_tx: None,
        }))
    }

    /// Return params.
    #[must_use]
    pub fn params(&self) -> &StreamParams {
        &self.params
    }

    ///  Return mutable params.
    pub fn params_mut(&mut self) -> &mut StreamParams {
        &mut self.params
    }
}

impl PayloadStream for StreamHandle {
    fn open(&mut self) -> StreamResult<()> {
        unwrap_or_poisoned!(self.inner.lock())?.open().map_err(|e| {
            error!(?e);
            e.into()
        })
    }

    fn close(&mut self) -> StreamResult<()> {
        if self.is_loop_running() {
            self.stop_streaming_loop()?;
        }
        unwrap_or_poisoned!(self.inner.lock())?
            .close()
            .map_err(|e| {
                error!(?e);
                e.into()
            })
    }

    fn start_streaming_loop(
        &mut self,
        sender: PayloadSender,
        ctrl: &mut dyn DeviceControl,
    ) -> StreamResult<()> {
        self.params = StreamParams::from_control(ctrl).map_err(|e| {
            StreamError::Io(DeviceIoError::msg(format!(
                "failed to setup streaming parameters: {e}"
            )))
        })?;

        if self.is_loop_running() {
            return Err(StreamError::InStreaming);
        }

        // Sync channel of capacity 0 is a special rendez-vous mode, where every send() blocks.
        let (cancellation_tx, cancellation_rx) = mpsc::sync_channel(0);
        self.cancellation_tx = Some(cancellation_tx);

        let strm_loop = StreamingLoop {
            inner: self.inner.clone(),
            params: self.params.clone(),
            sender,
            cancellation_rx,
        };
        std::thread::spawn(|| {
            strm_loop.run();
        });

        info!("start streaming loop successfully");
        Ok(())
    }

    fn stop_streaming_loop(&mut self) -> StreamResult<()> {
        if self.is_loop_running() {
            let cancellation_tx = self.cancellation_tx.take().unwrap();
            // Since `cancellation` channel has a capacity of 0, this blocks until the streaming
            // loop receives it.
            cancellation_tx.send(()).map_err(|_| {
                StreamError::Poisoned("failed to send cancellation signal to streaming loop".into())
            })?;
        }

        info!("stop streaming loop successfully");
        Ok(())
    }

    fn is_loop_running(&self) -> bool {
        self.cancellation_tx.is_some()
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            error!(?e)
        }
    }
}

impl From<StreamHandle> for Box<dyn PayloadStream> {
    fn from(strm: StreamHandle) -> Self {
        Box::new(strm)
    }
}

struct StreamingLoop {
    inner: Arc<Mutex<u3v::ReceiveChannel>>,
    params: StreamParams,
    sender: PayloadSender,
    cancellation_rx: mpsc::Receiver<()>,
}

impl StreamingLoop {
    fn run(self) {
        let mut trailer_buf = vec![0; self.params.trailer_size];
        let mut payload_buf_opt = None;
        let mut leader_buf = vec![0; self.params.leader_size];
        let inner = self.inner.lock().unwrap();

        'outer: loop {
            // Stop the loop when
            // 1. `cancellation_tx` sends signal.
            // 2. `cancellation_tx` is dropped.
            match self.cancellation_rx.try_recv() {
                Ok(()) | Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {}
            }

            let maximum_payload_size = self.params.maximum_payload_size();
            let mut payload_buf = match payload_buf_opt.take() {
                Some(payload_buf) => payload_buf,
                None => match self.sender.try_recv() {
                    Ok(mut payload) => {
                        if payload.payload.len() != maximum_payload_size {
                            payload.payload.resize(maximum_payload_size, 0);
                        }
                        payload.payload
                    }
                    Err(_) => {
                        vec![0; maximum_payload_size]
                    }
                },
            };

            let mut async_pool = AsyncPool::new(&inner);

            if let Err(err) = read_leader(&mut async_pool, &self.params, &mut leader_buf) {
                // Report and send error if the error is fatal.
                if matches!(err, StreamError::Io(..) | StreamError::Disconnected) {
                    error!(?err);
                    self.sender.try_send(Err(err)).ok();
                }
                payload_buf_opt = Some(payload_buf);
                continue;
            };

            if let Err(err) = read_payload(&mut async_pool, &self.params, &mut payload_buf) {
                warn!(?err);
                // Reuse `payload_buf`.
                payload_buf_opt = Some(payload_buf);
                self.sender.try_send(Err(err)).ok();
                continue;
            };

            if let Err(err) = read_trailer(&mut async_pool, &self.params, &mut trailer_buf) {
                warn!(?err);
                // Reuse `payload_buf`.
                payload_buf_opt = Some(payload_buf);
                self.sender.try_send(Err(err)).ok();
                continue;
            };

            // We've submitted the bulk transfers, now wait for them.
            let mut first_buf_len = None;
            let mut last_buf_len = None;
            let mut payload_len = 0;

            while !async_pool.is_empty() {
                let len = match async_pool.poll(self.params.timeout) {
                    Ok(len) => len,
                    Err(err) => {
                        warn!(?err);
                        // Can't reuse `payload_buf` because we're in a loop.
                        self.sender.try_send(Err(err.into())).ok();
                        continue 'outer;
                    }
                };

                if first_buf_len.is_none() {
                    first_buf_len = Some(len);
                } else {
                    payload_len += len;
                }

                last_buf_len = Some(len);
            }

            let trailer_len = last_buf_len.unwrap();
            let payload_len = payload_len - trailer_len;

            let (leader, trailer) = match parse_headers(
                &leader_buf,
                first_buf_len.unwrap(),
                &trailer_buf,
                trailer_len,
            ) {
                Ok(headers) => headers,
                Err(err) => {
                    warn!(?err);
                    payload_buf_opt = Some(payload_buf);
                    self.sender.try_send(Err(err)).ok();
                    continue;
                }
            };

            let builder_result = PayloadBuilder {
                leader,
                payload_buf,
                read_payload_size: payload_len,
                trailer,
            }
            .build();

            let payload = match builder_result {
                Ok(payload) => payload,
                Err(e) => {
                    warn!(?e);
                    // Can't reuse `payload_buf` because we moved it
                    // into PayloadBuilder above.
                    payload_buf_opt = None;
                    self.sender.try_send(Err(e)).ok();
                    continue;
                }
            };

            if let Err(err) = self.sender.try_send(Ok(payload)) {
                warn!(?err);
            }
        }
    }
}

fn parse_headers<'a>(
    leader_buf: &'a [u8],
    leader_len: usize,
    trailer_buf: &'a [u8],
    trailer_len: usize,
) -> StreamResult<(u3v_stream::Leader<'a>, u3v_stream::Trailer<'a>)> {
    // The aligned buffers are reused. Bytes beyond the completed transfers may
    // belong to an earlier block, including the type-specific header fields.
    let leader = u3v_stream::Leader::parse(&leader_buf[..leader_len]).map_err(|e| {
        StreamError::InvalidPayload(
            format!("invalid leader ({leader_len} bytes received): {e}").into(),
        )
    })?;
    check_header_size("leader", leader.leader_size(), leader_len)?;

    let trailer = u3v_stream::Trailer::parse(&trailer_buf[..trailer_len]).map_err(|e| {
        StreamError::InvalidPayload(
            format!("invalid trailer ({trailer_len} bytes received): {e}").into(),
        )
    })?;
    check_header_size("trailer", trailer.trailer_size(), trailer_len)?;
    Ok((leader, trailer))
}

fn check_header_size(kind: &str, declared: u16, received: usize) -> StreamResult<()> {
    if usize::from(declared) > received {
        return Err(StreamError::InvalidPayload(
            format!("incomplete {kind} (expected {declared} bytes, received {received})").into(),
        ));
    }
    Ok(())
}

struct PayloadBuilder<'a> {
    leader: u3v_stream::Leader<'a>,
    payload_buf: Vec<u8>,
    read_payload_size: usize,
    trailer: u3v_stream::Trailer<'a>,
}

impl PayloadBuilder<'_> {
    fn build(self) -> StreamResult<Payload> {
        let payload_status = self.trailer.payload_status();
        if payload_status != u3v_stream::PayloadStatus::Success {
            return Err(StreamError::InvalidPayload(
                format!("trailer status indicates error: {payload_status:?}").into(),
            ));
        }

        if self.trailer.valid_payload_size() > self.read_payload_size as u64 {
            let err_msg = format!("the actual read payload size is smaller than the size specified in the trailer: expected {}, but got {}",
                                  self.trailer.valid_payload_size(),
                                  self.read_payload_size);
            return Err(StreamError::InvalidPayload(err_msg.into()));
        }

        match self.leader.payload_type() {
            u3v_stream::PayloadType::Image => self.build_image_payload(),
            u3v_stream::PayloadType::ImageExtendedChunk => self.build_image_extended_payload(),
            u3v_stream::PayloadType::Chunk => self.build_chunk_payload(),
        }
    }

    fn build_image_payload(self) -> StreamResult<Payload> {
        let leader: u3v_stream::ImageLeader = self.specific_leader_as()?;
        let trailer: u3v_stream::ImageTrailer = self.specific_trailer_as()?;

        let id = self.leader.block_id();
        let valid_payload_size = self.trailer.valid_payload_size() as usize;

        let image_info = Some(ImageInfo {
            width: leader.width() as usize,
            height: trailer.actual_height() as usize,
            x_offset: leader.x_offset() as usize,
            y_offset: leader.y_offset() as usize,
            pixel_format: leader.pixel_format(),
            image_size: valid_payload_size,
        });

        Ok(Payload {
            id,
            payload_type: PayloadType::Image,
            image_info,
            payload: self.payload_buf,
            valid_payload_size,
            timestamp: leader.timestamp(),
        })
    }

    fn build_image_extended_payload(self) -> StreamResult<Payload> {
        const CHUNK_ID_LEN: usize = 4;
        const CHUNK_SIZE_LEN: usize = 4;

        let leader: u3v_stream::ImageExtendedChunkLeader = self.specific_leader_as()?;
        let trailer: u3v_stream::ImageExtendedChunkTrailer = self.specific_trailer_as()?;

        let id = self.leader.block_id();
        let valid_payload_size = self.trailer.valid_payload_size() as usize;

        // Extract image size from the first chunk of the paload data.
        // Chunk data is designed to be decoded from the last byte to the first byte.
        // Use chunk parser of `cameleon_genapi` once it gets implemented.
        let mut current_offset = valid_payload_size;
        let image_size = loop {
            current_offset = current_offset.checked_sub(CHUNK_SIZE_LEN).ok_or_else(|| {
                StreamError::InvalidPayload("failed to parse chunk data: size field missing".into())
            })?;
            let data_size = u32::from_be_bytes(
                self.payload_buf[current_offset..current_offset + CHUNK_SIZE_LEN]
                    .try_into()
                    .unwrap(),
            ) as usize;
            current_offset = current_offset.checked_sub(data_size + CHUNK_ID_LEN).ok_or_else(|| {
                StreamError::InvalidPayload(
                    "failed to parse chunk data: chunk data size is smaller than specified size".into()
                )
            })?;

            if current_offset == 0 {
                break data_size;
            }
        };

        let image_info = Some(ImageInfo {
            width: leader.width() as usize,
            height: trailer.actual_height() as usize,
            x_offset: leader.x_offset() as usize,
            y_offset: leader.y_offset() as usize,
            pixel_format: leader.pixel_format(),
            image_size,
        });

        Ok(Payload {
            id,
            payload_type: PayloadType::ImageExtendedChunk,
            image_info,
            payload: self.payload_buf,
            valid_payload_size,
            timestamp: leader.timestamp(),
        })
    }

    fn build_chunk_payload(self) -> StreamResult<Payload> {
        let leader: u3v_stream::ChunkLeader = self.specific_leader_as()?;
        let _: u3v_stream::ChunkTrailer = self.specific_trailer_as()?;

        let id = self.leader.block_id();
        let valid_payload_size = self.trailer.valid_payload_size() as usize;

        Ok(Payload {
            id,
            payload_type: PayloadType::Chunk,
            image_info: None,
            payload: self.payload_buf,
            valid_payload_size,
            timestamp: leader.timestamp(),
        })
    }

    fn specific_leader_as<T: u3v_stream::SpecificLeader>(&self) -> StreamResult<T> {
        self.leader
            .specific_leader_as()
            .map_err(|e| StreamError::InvalidPayload(format!("{e}").into()))
    }

    fn specific_trailer_as<T: u3v_stream::SpecificTrailer>(&self) -> StreamResult<T> {
        self.trailer
            .specific_trailer_as()
            .map_err(|e| StreamError::InvalidPayload(format!("{e}").into()))
    }
}

/// Parameters to receive stream packets.
///
/// Both [`StreamHandle`] doesn't check the integrity of the parameters. That's up to user.
#[derive(Debug, Clone, Default)]
pub struct StreamParams {
    /// Maximum leader size.
    pub leader_size: usize,

    /// Maximum trailer size.
    pub trailer_size: usize,

    /// Payload transfer size.
    pub payload_size: usize,

    /// Payload transfer count.
    pub payload_count: usize,

    /// Payload transfer final1 size.
    pub payload_final1_size: usize,

    /// Payload transfer final2 size.
    pub payload_final2_size: usize,

    /// Timeout duration of each transaction between device.
    pub timeout: Duration,
}

impl StreamParams {
    /// Return upper bound of payload size calculated by current `StreamParams` values.
    ///
    /// NOTE: Payload size may dynamically change according to settings of camera.
    pub fn maximum_payload_size(&self) -> usize {
        self.payload_size * self.payload_count + self.payload_final1_size + self.payload_final2_size
    }
}

impl StreamParams {
    /// Construct `StreamParams`.
    #[must_use]
    pub fn new(
        leader_size: usize,
        trailer_size: usize,
        payload_size: usize,
        payload_count: usize,
        payload_final1_size: usize,
        payload_final2_size: usize,
        timeout: Duration,
    ) -> Self {
        Self {
            leader_size,
            trailer_size,
            payload_size,
            payload_count,
            payload_final1_size,
            payload_final2_size,
            timeout,
        }
    }

    /// Build `StreamParams` from [`DeviceControl`].
    pub fn from_control<Ctrl: DeviceControl + ?Sized>(ctrl: &mut Ctrl) -> ControlResult<Self> {
        let abrm = Abrm::new(ctrl)?;
        let sirm = abrm.sbrm(ctrl)?.sirm(ctrl)?.ok_or_else(|| {
            let msg = "the U3V device doesn't have `SIRM`";
            error!(msg);
            ControlError::InvalidDevice(msg.into())
        })?;
        let leader_size = sirm.maximum_leader_size(ctrl)? as usize;
        let trailer_size = sirm.maximum_trailer_size(ctrl)? as usize;

        let payload_size = sirm.payload_transfer_size(ctrl)? as usize;
        let payload_count = sirm.payload_transfer_count(ctrl)? as usize;
        let payload_final1_size = sirm.payload_final_transfer1_size(ctrl)? as usize;
        let payload_final2_size = sirm.payload_final_transfer2_size(ctrl)? as usize;
        let timeout = abrm.maximum_device_response_time(ctrl)?;

        let mut params = Self::new(
            leader_size,
            trailer_size,
            payload_size,
            payload_count,
            payload_final1_size,
            payload_final2_size,
            timeout,
        );
        if payload_final2_size != 0 {
            params.check_final_transfer(sirm.required_payload_size(ctrl)?);
        }
        Ok(params)
    }

    fn check_final_transfer(&mut self, required_payload_size: u64) {
        // Some cameras report a second final transfer even when the first
        // already completes the payload. Queuing it would consume the trailer.
        // The sizes and count are 32-bit SIRM registers.
        let covered =
            self.payload_size as u64 * self.payload_count as u64 + self.payload_final1_size as u64;
        if covered >= required_payload_size {
            self.payload_final2_size = 0;
        }
    }
}

fn read_leader(
    async_pool: &mut AsyncPool,
    params: &StreamParams,
    buf: &mut [u8],
) -> StreamResult<()> {
    let leader_size = params.leader_size;
    async_pool.submit(&mut buf[..leader_size])?;

    Ok(())
}

fn read_payload(
    async_pool: &mut AsyncPool,
    params: &StreamParams,
    buf: &mut [u8],
) -> StreamResult<()> {
    let payload_size = params.payload_size;
    let mut cursor = 0;
    for _ in 0..params.payload_count {
        async_pool.submit(&mut buf[cursor..cursor + payload_size])?;
        cursor += payload_size;
    }

    for size in [params.payload_final1_size, params.payload_final2_size] {
        if size != 0 {
            async_pool.submit(&mut buf[cursor..cursor + size])?;
            cursor += size;
        }
    }

    Ok(())
}

fn read_trailer(
    async_pool: &mut AsyncPool,
    params: &StreamParams,
    buf: &mut [u8],
) -> StreamResult<()> {
    let trailer_size = params.trailer_size;
    async_pool.submit(&mut buf[..trailer_size])?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A chunk leader and trailer from a previous transfer in aligned buffers.
    fn header_buffers() -> ([u8; 64], [u8; 64]) {
        let mut leader = [0; 64];
        leader[..4].copy_from_slice(b"U3VL");
        leader[6..8].copy_from_slice(&28_u16.to_le_bytes());
        leader[18..20].copy_from_slice(&0x4000_u16.to_le_bytes());
        let mut trailer = [0; 64];
        trailer[..4].copy_from_slice(b"U3VT");
        trailer[6..8].copy_from_slice(&32_u16.to_le_bytes());
        (leader, trailer)
    }

    #[test]
    fn short_first_leader_is_distinct_from_bad_magic() {
        let (_, trailer) = header_buffers();
        let mut leader = [0; 64];
        leader[..3].copy_from_slice(b"U3V");
        let err = parse_headers(&leader, 3, &trailer, 32).unwrap_err();
        assert!(err.to_string().contains("leader"), "{:?}", err);
        assert!(err.to_string().contains("3 bytes"), "{:?}", err);
        assert!(!err.to_string().contains("invalid prefix magic"));

        leader[3] = b'T';
        let err = parse_headers(&leader, 28, &trailer, 32).unwrap_err();
        assert!(err.to_string().contains("invalid prefix magic"));
    }

    #[test]
    fn short_transfers_cannot_reuse_previous_header_bytes() {
        let (leader, trailer) = header_buffers();
        for len in [0, 3, 19, 20, 27] {
            assert!(
                parse_headers(&leader, len, &trailer, 32).is_err(),
                "leader length {}",
                len
            );
        }
        for len in [0, 3, 27, 28, 31] {
            assert!(
                parse_headers(&leader, 28, &trailer, len).is_err(),
                "trailer length {}",
                len
            );
        }
    }

    #[test]
    fn complete_headers_can_be_shorter_than_the_aligned_buffers() {
        let (leader, trailer) = header_buffers();
        for (leader_len, trailer_len) in [(28, 32), (64, 64)] {
            let (leader, trailer) =
                parse_headers(&leader, leader_len, &trailer, trailer_len).unwrap();
            leader
                .specific_leader_as::<u3v_stream::ChunkLeader>()
                .unwrap();
            trailer
                .specific_trailer_as::<u3v_stream::ChunkTrailer>()
                .unwrap();
        }
    }

    #[test]
    fn skip_duplicate_final_transfer() {
        let mut params = StreamParams::new(52, 32, 65536, 0, 307200, 307200, Duration::ZERO);
        params.check_final_transfer(307200);
        assert_eq!(params.payload_final2_size, 0);
        assert_eq!(params.maximum_payload_size(), 307200);
    }

    #[test]
    fn count_full_transfers_and_preserve_alignment() {
        let mut params = StreamParams::new(52, 32, 1024, 2, 512, 512, Duration::ZERO);
        params.check_final_transfer(2559);
        assert_eq!(params.maximum_payload_size(), 2560);
        assert_eq!(params.payload_final1_size, 512);
    }

    #[test]
    fn keep_second_final_transfer_when_payload_needs_it() {
        let mut params = StreamParams::new(52, 32, 1024, 2, 512, 512, Duration::ZERO);
        params.check_final_transfer(2561);
        assert_eq!(params.payload_final2_size, 512);
        assert_eq!(params.maximum_payload_size(), 3072);
    }
}
