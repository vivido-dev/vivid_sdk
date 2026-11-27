//! Authenticated track-channel generations: the flow authority for media bytes.
//!
//! One [`TrackChannel`] is one accepted transport generation for one track. It owns the absolute
//! cumulative flow window, the sustained-rate bucket, and the media sequence discipline that
//! survives a channel advance.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use std::{io, thread};

use vivid_protocol::cbor::Value;
use vivid_protocol::media::{AudioPacket, VideoPacket};
use vivid_protocol::messages::{ChannelOpen, Envelope, TrackKind};
use vivid_protocol::resource::{ChannelFlow, ResourceError, TokenBucket};
use vivid_protocol::revision::{ChannelGeneration, TrackRevision};
use vivid_protocol::track::{KindConfiguration, RasterConfiguration, TrackConfiguration};
use vivid_protocol::wire::{Connection, ConnectionReader, ConnectionWriter};
use vivid_protocol::{media, messages};

use crate::*;

pub(crate) struct FlowSync {
    pub(crate) state: Mutex<FlowLocal>,
    pub(crate) changed: Condvar,
}

struct ChannelHandleLifetime {
    flow: Arc<FlowSync>,
    writer: ConnectionWriter,
}

impl Drop for ChannelHandleLifetime {
    fn drop(&mut self) {
        if let Ok(mut state) = self.flow.state.lock() {
            state.closed = true;
            self.flow.changed.notify_all();
        }
        let _ = self.writer.shutdown();
    }
}

/// The reverse-channel event queue and the signal that wakes a bounded waiter.
#[derive(Default)]
pub(crate) struct ChannelEvents {
    pub(crate) queue: Mutex<VecDeque<ChannelEvent>>,
    /// Signalled when an event is queued and when the reverse reader ends.
    pub(crate) ready: Condvar,
}

pub(crate) struct FlowLocal {
    pub(crate) flow: ChannelFlow,
    pub(crate) initial_maximum_body_bytes: u64,
    pub(crate) initial_maximum_media_records: u64,
    pub(crate) closed: bool,
    pub(crate) diagnostic: Option<String>,
}

pub(crate) struct ChannelMediaState {
    pub(crate) last_sequence: u64,
    pub(crate) needs_recovery: bool,
    pub(crate) minimum_recovery_epoch: u32,
    pub(crate) recovery_revision: u64,
    pub(crate) image_sent: bool,
    pub(crate) eos: bool,
    vector_assets: BTreeMap<u64, u64>,
    vector_asset_bytes: u64,
    last_vector_asset_id: u64,
}

pub(crate) struct ChannelRateState {
    pub(crate) body_bytes: TokenBucket,
    pub(crate) records: TokenBucket,
    pub(crate) updated_at: Instant,
}

/// Where a media send actually spent its time.
///
/// A producer adapting to a slow session has to know *which* limit it hit, because the three have
/// opposite answers. Waiting on the declared-rate limiter is self-imposed pacing and means nothing
/// is wrong. Waiting for channel-flow capacity means the presenter is behind on *records*, which
/// fewer, larger frames would not help. Only time inside the transport write says the link itself
/// will not take the bytes, which is the one case where encoding at a lower rate is the answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SendPressure {
    /// Held back by this producer's own `maximum_encoded_bits_per_second`/records-per-second claim.
    pub rate_limited: Duration,
    /// Waiting for the presenter to return channel-flow capacity.
    pub flow_limited: Duration,
    /// Inside the transport write.
    pub transport: Duration,
    /// Media records that completed while this pressure accumulated.
    pub records: u64,
}

impl SendPressure {
    fn accumulate(&mut self, other: Self) {
        self.rate_limited = self.rate_limited.saturating_add(other.rate_limited);
        self.flow_limited = self.flow_limited.saturating_add(other.flow_limited);
        self.transport = self.transport.saturating_add(other.transport);
        self.records = self.records.saturating_add(other.records);
    }
}

/// One accepted, authenticated track-channel generation.
#[derive(Clone)]
pub struct TrackChannel {
    input: Arc<Mutex<VecDeque<(Instant, crate::InputPacket)>>>,
    pub(crate) track: Track,
    pub(crate) generation: ChannelGeneration,
    pub(crate) writer: ConnectionWriter,
    pub(crate) lifecycle: Arc<SessionLifecycle>,
    pub(crate) flow: Arc<FlowSync>,
    /// Serializes stateful media sends without blocking the reverse-channel reader.
    pub(crate) send_order: Arc<Mutex<()>>,
    pub(crate) track_sequence: Arc<Mutex<TrackMediaSequence>>,
    pub(crate) media: Arc<Mutex<ChannelMediaState>>,
    pub(crate) events: Arc<ChannelEvents>,
    pub(crate) rate: Option<Arc<Mutex<ChannelRateState>>>,
    pub(crate) pressure: Arc<Mutex<SendPressure>>,
    _handle_lifetime: Arc<ChannelHandleLifetime>,
}

impl std::fmt::Debug for TrackChannel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TrackChannel")
            .field("track", &self.track)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl TrackChannel {
    pub(crate) fn establish(
        mut connection: Connection,
        open_body: Vec<u8>,
        track: Track,
        lifecycle: Arc<SessionLifecycle>,
        offline: bool,
        timed_sync: bool,
    ) -> io::Result<Self> {
        let open_body = zeroize::Zeroizing::new(open_body);
        let snapshot = lock(&track.inner, "track")?.clone();
        let uplink = snapshot.configuration.direction == TrackDirection::Uplink;
        if uplink && (!vivid_protocol::audio_input::supports(&snapshot.configuration) || offline) {
            return Err(invalid_input(
                "microphone requires a live PCM uplink channel",
            ));
        }
        connection.write_record(
            messages::CHANNEL_OPEN,
            0,
            snapshot.configuration.track_id,
            &open_body,
        )?;
        let (maximum_bytes, maximum_records, maximum_body, revision, reader) = if offline {
            let bytes = snapshot
                .configuration
                .maximum_inflight_body_bytes
                .max(u64::from(snapshot.maximum_record_body))
                .max(OFFLINE_FLOW_BYTES);
            (
                bytes,
                OFFLINE_FLOW_RECORDS,
                snapshot.maximum_record_body,
                snapshot.revision.advance()?,
                None,
            )
        } else {
            let reply = connection.read_record().map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "reading CHANNEL_ACCEPTED for track {} generation {}: {error}",
                        snapshot.configuration.track_id,
                        snapshot.channel_generation.get()
                    ),
                )
            })?;
            if reply.record_type == messages::ERROR {
                return Err(presenter_error(&reply.body)?);
            }
            expect_record(
                &reply,
                messages::CHANNEL_ACCEPTED,
                snapshot.configuration.track_id,
            )?;
            let accepted = messages::decode_control(&reply.body)?;
            if accepted.request_id != 1 {
                return Err(invalid_data(
                    "CHANNEL_ACCEPTED request ID does not match CHANNEL_OPEN",
                ));
            }
            let payload = accepted.payload;
            validate_exact_payload_keys("CHANNEL_ACCEPTED", &payload, 0..=7)?;
            validate_track_tuple(&payload, &snapshot.configuration)?;
            let accepted_generation = ChannelGeneration::new(required_u64(&payload, 3)?);
            if accepted_generation != snapshot.channel_generation {
                return Err(invalid_data("CHANNEL_ACCEPTED returned a stale generation"));
            }
            (
                required_u64(&payload, 4)?,
                required_u64(&payload, 5)?,
                required_u32(&payload, 6)?,
                TrackRevision::new(required_u64(&payload, 7)?),
                Some(()),
            )
        };
        if (uplink && (maximum_bytes != 0 || maximum_records != 0))
            || (!uplink && (maximum_bytes < u64::from(maximum_body) || maximum_records == 0))
            || maximum_body == 0
            || maximum_body > snapshot.maximum_record_body
        {
            return Err(invalid_data(
                "CHANNEL_ACCEPTED returned unusable flow maxima",
            ));
        }
        connection.set_send_body_limit(maximum_body)?;
        if !offline {
            connection.set_receive_body_limit(64 * 1024)?;
        }
        let (reader, writer) = if reader.is_some() {
            let (reader, writer) = connection.split()?;
            (Some(reader), writer)
        } else {
            (None, connection.writer())
        };
        {
            let mut state = lock(&track.inner, "track")?;
            state.revision = revision;
        }
        let flow = Arc::new(FlowSync {
            state: Mutex::new(FlowLocal {
                flow: ChannelFlow::new(maximum_bytes, maximum_records),
                initial_maximum_body_bytes: maximum_bytes,
                initial_maximum_media_records: maximum_records,
                closed: false,
                diagnostic: None,
            }),
            changed: Condvar::new(),
        });
        lifecycle.register_track_flow(&flow)?;
        let media = Arc::new(Mutex::new(ChannelMediaState {
            last_sequence: 0,
            needs_recovery: true,
            minimum_recovery_epoch: lock(&snapshot.media_sequence, "track media sequence")?
                .last_epoch,
            recovery_revision: 0,
            image_sent: false,
            eos: false,
            vector_assets: BTreeMap::new(),
            vector_asset_bytes: 0,
            last_vector_asset_id: 0,
        }));
        {
            let mut state = lock(&track.inner, "track")?;
            if state.channel_generation != snapshot.channel_generation {
                return Err(invalid_data(
                    "track generation changed while its channel was opening",
                ));
            }
            if state
                .active_flow
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|active| active.state.lock().is_ok_and(|active| !active.closed))
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "track already has a live channel for this generation",
                ));
            }
            state.active_flow = Some(Arc::downgrade(&flow));
            state.active_media = Some(Arc::downgrade(&media));
        }
        let events = Arc::new(ChannelEvents::default());
        let input = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(reader) = reader {
            spawn_channel_reader(
                reader,
                TrackConfiguration::clone(&snapshot.configuration),
                snapshot.channel_generation,
                flow.clone(),
                media.clone(),
                events.clone(),
                input.clone(),
                snapshot.media_sequence.clone(),
                timed_sync,
            )?;
        }
        let handle_lifetime = Arc::new(ChannelHandleLifetime {
            flow: flow.clone(),
            writer: writer.clone(),
        });
        Ok(Self {
            input,
            track,
            generation: snapshot.channel_generation,
            writer,
            lifecycle,
            flow,
            send_order: Arc::new(Mutex::new(())),
            track_sequence: snapshot.media_sequence,
            media,
            events,
            rate: (!offline).then(|| {
                let byte_rate = snapshot
                    .configuration
                    .maximum_encoded_bits_per_second
                    .saturating_add(7)
                    / 8;
                Arc::new(Mutex::new(ChannelRateState {
                    body_bytes: TokenBucket::new(
                        byte_rate,
                        u64::from(snapshot.maximum_record_body),
                    ),
                    records: TokenBucket::new(snapshot.configuration.maximum_records_per_second, 1),
                    updated_at: Instant::now(),
                }))
            }),
            pressure: Arc::new(Mutex::new(SendPressure::default())),
            _handle_lifetime: handle_lifetime,
        })
    }

    /// Take and reset the accumulated [`SendPressure`] for this channel.
    pub fn take_send_pressure(&self) -> SendPressure {
        self.pressure
            .lock()
            .map(|mut pressure| std::mem::take(&mut *pressure))
            .unwrap_or_default()
    }

    pub fn track(&self) -> &Track {
        &self.track
    }

    /// Grant the initial bounded receive window, or replenish capacity after consumption.
    ///
    /// # Errors
    ///
    /// Returns an error for a closed or non-uplink channel, exhausted credit counters,
    /// or a failed credit update.
    pub fn grant_audio_input(&self) -> io::Result<()> {
        let configuration = self.track.shared_configuration()?;
        if configuration.direction != TrackDirection::Uplink {
            return Err(invalid_input("audio input credit requires an uplink track"));
        }
        // Queue and flow locks have the same order as the receiving worker.
        let queue = lock(&self.input, "microphone queue")?;
        let queued = queue.len();
        let (bytes, records) = {
            let mut state = lock(&self.flow.state, "microphone flow")?;
            if state.closed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "microphone channel closed",
                ));
            }
            let free = (vivid_protocol::audio_input::QUEUE_PACKETS - queued) as u64;
            let records = state
                .flow
                .sent_media_records
                .checked_add(free)
                .ok_or_else(|| invalid_data("microphone record maximum exhausted"))?;
            let bytes = records
                .checked_mul(u64::from(vivid_protocol::audio_input::BODY_BYTES))
                .ok_or_else(|| invalid_data("microphone byte maximum exhausted"))?;
            state.flow.raise_maxima(bytes, records);
            (bytes, records)
        };
        drop(queue);
        let payload = vivid_protocol::track::max_channel_data_payload(
            vivid_protocol::track::TrackAddress {
                context_id: configuration.context_id,
                surface_id: configuration.surface_id,
                track_id: configuration.track_id,
                channel_generation: self.generation,
            },
            bytes,
            records,
        );
        self.writer.write_record(
            messages::MAX_CHANNEL_DATA,
            0,
            configuration.track_id,
            &Envelope::new(0, payload).encode()?,
        )?;
        Ok(())
    }

    /// Take one packet without waiting. Replenish with `grant_audio_input` after consuming it.
    ///
    /// # Errors
    ///
    /// Returns an error if the channel closed or replenishing credit for expired packets fails.
    pub fn take_audio_input(&self) -> io::Result<Option<crate::InputPacket>> {
        let mut input = lock(&self.input, "microphone queue")?;
        if lock(&self.flow.state, "microphone flow")?.closed {
            input.clear();
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "microphone channel closed",
            ));
        }
        let mut expired = false;
        while input
            .front()
            .is_some_and(|(at, _)| at.elapsed() > Duration::from_millis(200))
        {
            input.pop_front();
            expired = true;
        }
        let packet = input.pop_front().map(|(_, packet)| packet);
        drop(input);
        if expired {
            self.grant_audio_input()?;
        }
        Ok(packet)
    }

    /// Returns the next available media ID for this track across transport generations.
    ///
    /// Sending validates the ID again if another sender advances the track.
    ///
    /// # Errors
    ///
    /// Returns an error if the sequence lock is poisoned or all IDs are exhausted.
    pub fn next_media_id(&self) -> io::Result<u64> {
        lock(&self.track_sequence, "track media sequence")?
            .last_id
            .checked_add(1)
            .ok_or_else(|| invalid_input("track media ID exhausted"))
    }

    pub fn generation(&self) -> ChannelGeneration {
        self.generation
    }

    /// Takes the next queued reverse-channel event without waiting.
    ///
    /// # Errors
    ///
    /// Returns an error if the event queue lock is poisoned.
    pub fn take_event(&self) -> io::Result<Option<ChannelEvent>> {
        Ok(lock(&self.events.queue, "channel event queue")?.pop_front())
    }

    /// Take the next reverse-channel event, waiting up to `timeout` for one to arrive.
    ///
    /// Returns `None` on timeout and `None` once the channel's transport has ended and its queue
    /// is drained. A keyframe request that arrives while nobody is looking is the difference
    /// between a fast recovery and a frozen picture, so a video sender should park here rather
    /// than poll [`TrackChannel::take_event`] between frames.
    ///
    /// # Errors
    ///
    /// Returns an error for an unrepresentable deadline or poisoned event or flow locks.
    pub fn wait_event(&self, timeout: Duration) -> io::Result<Option<ChannelEvent>> {
        let mut queue = lock(&self.events.queue, "channel event queue")?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| crate::invalid_input("event timeout is out of range"))?;
        loop {
            if let Some(event) = queue.pop_front() {
                return Ok(Some(event));
            }
            if lock(&self.flow.state, "channel flow state")?.closed {
                return Ok(None);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let (guard, _) = self
                .events
                .ready
                .wait_timeout(queue, remaining)
                .map_err(|_| invalid_data("channel event queue lock was poisoned"))?;
            queue = guard;
        }
    }

    /// Wait until the presenter has made the ingress capacity used by every media record already
    /// submitted on this channel reusable.
    ///
    /// This is an ingress-storage barrier, not a decode or presentation acknowledgment. A caller
    /// that keeps at most one record outstanding can use it to avoid advancing another control or
    /// media connection ahead of the presenter's processing of that record.
    ///
    /// # Errors
    ///
    /// Returns an error if the channel closes before the required credit is available
    /// or its flow state cannot be read.
    pub fn wait_for_reusable_media_capacity(&self) -> io::Result<()> {
        if self.rate.is_none() {
            // Offline sessions have no peer or reverse channel to return capacity.
            return Ok(());
        }
        let mut state = lock(&self.flow.state, "channel flow state")?;
        let required_body_bytes = state
            .initial_maximum_body_bytes
            .checked_add(state.flow.sent_body_bytes)
            .ok_or_else(|| invalid_data("channel byte flow maximum would saturate"))?;
        let required_media_records = state
            .initial_maximum_media_records
            .checked_add(state.flow.sent_media_records)
            .ok_or_else(|| invalid_data("channel record flow maximum would saturate"))?;
        loop {
            self.lifecycle.ensure_active()?;
            if state.closed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    state
                        .diagnostic
                        .clone()
                        .unwrap_or_else(|| "track channel is closed".into()),
                ));
            }
            if state.flow.maximum_body_bytes >= required_body_bytes
                && state.flow.maximum_media_records >= required_media_records
            {
                return Ok(());
            }
            state = self
                .flow
                .changed
                .wait(state)
                .map_err(|_| io::Error::other("channel flow lock is poisoned"))?;
        }
    }

    /// Whether one more media record of `body_length` bytes fits the current window right now.
    ///
    /// This is a non-blocking read of the same absolute cumulative flow the send path charges, for
    /// a producer that must not enter a wait only the presenter can end - one servicing keyboard
    /// input on the thread that writes media, for instance. It is a point-in-time answer: a `true`
    /// is only authoritative for the single sender that asked.
    pub fn media_credit_available(&self, body_length: u32) -> bool {
        if self.lifecycle.ensure_active().is_err() {
            return false;
        }
        let Ok(state) = self.flow.state.lock() else {
            return false;
        };
        if state.closed {
            return false;
        }
        let mut admitted = state.flow;
        admitted.admit(body_length).is_ok()
    }

    /// Sends one encoded video packet.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid packet, an incompatible track or sequence,
    /// a record exceeding its grant, or a channel write failure.
    pub fn send_video(&self, packet: VideoPacket<'_>) -> io::Result<u64> {
        if self.track.kind() != TrackKind::Video {
            return Err(invalid_input("VIDEO_PACKET requires a video track"));
        }
        // The prefix validates the packet; its payload reaches the transport without a copy.
        let prefix = media::video_packet_prefix(&packet)?;
        self.send_media(
            messages::VIDEO_PACKET,
            packet.packet_id,
            packet.epoch,
            packet.key,
            &[&prefix, packet.data],
            None,
        )
    }

    /// Sends one encoded audio packet.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid packet, an incompatible track or sequence,
    /// a record exceeding its grant, or a channel write failure.
    pub fn send_audio(&self, packet: AudioPacket<'_>) -> io::Result<u64> {
        if self.track.kind() != TrackKind::Audio {
            return Err(invalid_input("AUDIO_PACKET requires an audio track"));
        }
        let prefix = media::audio_packet_prefix(&packet)?;
        self.send_media(
            messages::AUDIO_PACKET,
            packet.packet_id,
            packet.epoch,
            true,
            &[&prefix, packet.data],
            None,
        )
    }

    /// Sends a complete RGBA frame with the requested encoding.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid geometry or pixel length, unavailable or unnegotiated
    /// compression, an invalid track or sequence, or a failed channel write.
    pub fn send_raster(
        &self,
        epoch: u32,
        frame_id: u64,
        rgba: &[u8],
        compress: bool,
    ) -> io::Result<u64> {
        let configuration = self.track.shared_configuration()?;
        let KindConfiguration::Raster(raster) = &configuration.kind else {
            return Err(invalid_input("RASTER_FRAME requires a raster track"));
        };
        if !compress {
            return self.send_raw_raster(epoch, frame_id, raster, rgba);
        }
        if !raster.zstd_enabled {
            return Err(invalid_input(
                "track configuration did not permit zstd raster frames",
            ));
        }
        let body = media::raster_frame_body_with_compression(
            &vivid_protocol::media::RasterFrame {
                epoch,
                frame_id,
                width: raster.width,
                height: raster.height,
                rgba,
            },
            true,
        )?;
        self.send_media(
            messages::RASTER_FRAME,
            frame_id,
            epoch,
            true,
            &[&body],
            None,
        )
    }

    /// Send a full uncompressed frame as its prefix followed by the caller's pixels.
    ///
    /// The pixels are written straight from `rgba`, so a raw frame never copies the framebuffer.
    fn send_raw_raster(
        &self,
        epoch: u32,
        frame_id: u64,
        raster: &RasterConfiguration,
        rgba: &[u8],
    ) -> io::Result<u64> {
        let prefix = media::raster_full_frame_prefix(&media::RasterFrame {
            epoch,
            frame_id,
            width: raster.width,
            height: raster.height,
            rgba,
        })?;
        self.send_media(
            messages::RASTER_FRAME,
            frame_id,
            epoch,
            true,
            &[&prefix, rgba],
            None,
        )
    }

    /// Send a full raster frame using zstd only when the negotiated track permits it and the
    /// encoded body is smaller than the raw representation.
    ///
    /// The size check is important because a track's maximum record body is commonly claimed from
    /// the raw framebuffer size. An incompressible zstd frame can be slightly larger than that
    /// claim, while a raw fallback is always admissible.
    /// An unavailable compression codec also selects raw encoding; malformed input still fails.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid pixels, a failed codec operation, an incompatible
    /// track or sequence, or a failed channel write.
    pub fn send_raster_adaptive(&self, epoch: u32, frame_id: u64, rgba: &[u8]) -> io::Result<u64> {
        let configuration = self.track.shared_configuration()?;
        let KindConfiguration::Raster(raster) = &configuration.kind else {
            return Err(invalid_input("RASTER_FRAME requires a raster track"));
        };
        if raster.zstd_enabled {
            let compressed = match media::raster_frame_body_with_compression(
                &vivid_protocol::media::RasterFrame {
                    epoch,
                    frame_id,
                    width: raster.width,
                    height: raster.height,
                    rgba,
                },
                true,
            )
            .map_err(io::Error::from)
            {
                Ok(body) => body,
                Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                    return self.send_raw_raster(epoch, frame_id, raster, rgba);
                }
                Err(error) => return Err(error),
            };
            let raw_length = usize::try_from(
                media::rgba8_raw_frame_body_len(raster.width, raster.height)
                    .map_err(|error| invalid_input(error.to_string()))?,
            )
            .map_err(|_| invalid_input("raw raster body exceeds address space"))?;
            if compressed.len() < raw_length {
                return self.send_media(
                    messages::RASTER_FRAME,
                    frame_id,
                    epoch,
                    true,
                    &[&compressed],
                    None,
                );
            }
        }
        // Falling back costs only the prefix: the raw pixels are never re-encoded or copied.
        self.send_raw_raster(epoch, frame_id, raster, rgba)
    }

    /// Applies raster operations to the preceding accepted frame.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid base, invalid rectangles, an exceeded operation limit,
    /// unavailable or unnegotiated compression, or a failed channel write.
    #[expect(
        clippy::too_many_arguments,
        reason = "public signature carries the RASTER_FRAME delta fields; grouping them would break callers"
    )]
    pub fn send_raster_delta(
        &self,
        epoch: u32,
        frame_id: u64,
        base_frame_id: u64,
        pts_us: i64,
        duration_us: u64,
        operations: &[RasterDeltaOperation<'_>],
        compress: bool,
    ) -> io::Result<u64> {
        let body = self.raster_delta_body(
            epoch,
            frame_id,
            base_frame_id,
            pts_us,
            duration_us,
            operations,
            compress,
        )?;
        self.send_media(
            messages::RASTER_FRAME,
            frame_id,
            epoch,
            false,
            &[&body],
            None,
        )
    }

    /// Send a raster delta using zstd only when every negotiated constraint permits it and the
    /// resulting body is smaller than the raw delta.
    /// An unavailable compression codec selects the validated raw delta.
    ///
    /// # Errors
    ///
    /// Returns an error if a full recovery frame is required, the base or operations
    /// are invalid, or encoding or sending the delta fails.
    pub fn send_raster_delta_adaptive(
        &self,
        epoch: u32,
        frame_id: u64,
        base_frame_id: u64,
        pts_us: i64,
        duration_us: u64,
        operations: &[RasterDeltaOperation<'_>],
    ) -> io::Result<u64> {
        // Copy descriptors contain no pixel payload for zstd to compress.
        if operations.len() <= media::RASTER_DELTA_OPERATION_LIMIT as usize
            && operations
                .iter()
                .all(|op| matches!(op, RasterDeltaOperation::Copy { .. }))
        {
            return self.send_raster_delta(
                epoch,
                frame_id,
                base_frame_id,
                pts_us,
                duration_us,
                operations,
                false,
            );
        }
        let raw = self.raster_delta_body(
            epoch,
            frame_id,
            base_frame_id,
            pts_us,
            duration_us,
            operations,
            false,
        )?;
        let configuration = self.track.shared_configuration()?;
        let KindConfiguration::Raster(raster) = &configuration.kind else {
            return Err(invalid_input("RASTER_FRAME requires a raster track"));
        };
        let body = if raster.zstd_enabled {
            match self.raster_delta_body(
                epoch,
                frame_id,
                base_frame_id,
                pts_us,
                duration_us,
                operations,
                true,
            ) {
                Ok(compressed) if compressed.len() < raw.len() => compressed,
                Ok(_) => raw,
                Err(error) if error.kind() == io::ErrorKind::Unsupported => raw,
                Err(error) => return Err(error),
            }
        } else {
            raw
        };
        self.send_media(
            messages::RASTER_FRAME,
            frame_id,
            epoch,
            false,
            &[&body],
            None,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shares the RASTER_FRAME delta fields of its public callers"
    )]
    fn raster_delta_body(
        &self,
        epoch: u32,
        frame_id: u64,
        base_frame_id: u64,
        pts_us: i64,
        duration_us: u64,
        operations: &[RasterDeltaOperation<'_>],
        compress: bool,
    ) -> io::Result<Vec<u8>> {
        // Read only the two fields this needs; the track state also holds the claim map.
        let (configuration, delta_operation_limit) = {
            let state = lock(&self.track.inner, "track")?;
            (
                Arc::clone(&state.configuration),
                state.delta_operation_limit,
            )
        };
        let KindConfiguration::Raster(raster) = &configuration.kind else {
            return Err(invalid_input("RASTER_FRAME requires a raster track"));
        };
        if compress && !raster.zstd_enabled {
            return Err(invalid_input(
                "track configuration did not permit zstd raster frames",
            ));
        }
        if !raster.delta_enabled || delta_operation_limit == 0 {
            return Err(invalid_input(
                "track configuration did not permit raster deltas",
            ));
        }
        if lock(&self.media, "channel media state")?.needs_recovery {
            return Err(invalid_input(
                "a recovered raster channel must begin with a full frame",
            ));
        }
        if base_frame_id != lock(&self.track_sequence, "track media sequence")?.last_id {
            return Err(invalid_input(
                "raster delta base must be the immediately preceding accepted frame",
            ));
        }
        media::raster_delta_frame_body(
            &vivid_protocol::media::RasterDeltaFrame {
                epoch,
                frame_id,
                base_frame_id,
                pts_us,
                duration_us,
                width: raster.width,
                height: raster.height,
                operations,
            },
            delta_operation_limit,
            compress,
        )
        .map_err(io::Error::from)
    }

    /// Sends an encoded image on an image track.
    ///
    /// # Errors
    ///
    /// Returns an error for an incompatible track, an invalid image record, or a failed write.
    pub fn send_image(&self, encoded: &[u8]) -> io::Result<u64> {
        self.lifecycle.ensure_active()?;
        let _send_order = lock(&self.send_order, "channel send order")?;
        let configuration = self.track.shared_configuration()?;
        let KindConfiguration::EncodedImage(image) = &configuration.kind else {
            return Err(invalid_input("IMAGE_DATA requires an encoded-image track"));
        };
        if encoded.len() != image.encoded_length as usize {
            return Err(invalid_input(
                "encoded image length differs from immutable track configuration",
            ));
        }
        let recovery_revision = {
            let state = lock(&self.media, "channel media state")?;
            if state.eos {
                return Err(invalid_input("media cannot follow CHANNEL_EOS"));
            }
            if state.image_sent {
                return Err(invalid_input(
                    "encoded-image track accepts exactly one IMAGE_DATA record per generation",
                ));
            }
            state.recovery_revision
        };
        let sequence =
            self.write_charged_record(messages::IMAGE_DATA, configuration.track_id, &[encoded])?;
        let mut state = lock(&self.media, "channel media state")?;
        state.last_sequence = sequence;
        if state.recovery_revision == recovery_revision {
            state.needs_recovery = false;
        }
        state.image_sent = true;
        Ok(sequence)
    }

    /// Submit a complete portable vector scene on this authenticated bulk channel.
    /// Scene revisions are strictly increasing across channel generations, like raster frame IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if the scene or its references violate the negotiated track limits,
    /// the sequence is invalid, or the channel write fails.
    pub fn send_vector(&self, frame: &vivid_protocol::vector::Frame) -> io::Result<u64> {
        let limits = lock(&self.track.inner, "track")?
            .vector_limits
            .clone()
            .ok_or_else(|| invalid_input("vector-scene-v1 was not accepted"))?;
        frame
            .canvas
            .validate_with_limits(&limits)
            .map_err(|e| invalid_input(e.to_string()))?;
        let configuration = self.track.shared_configuration()?;
        let KindConfiguration::VectorScene(vector) = &configuration.kind else {
            return Err(invalid_input("VECTOR_FRAME requires a vector-scene track"));
        };
        let body = frame.encode().map_err(|e| invalid_input(e.to_string()))?;
        if body.len() as u64 > u64::from(lock(&self.track.inner, "track")?.maximum_record_body) {
            return Err(invalid_input(
                "vector frame exceeds the granted record limit",
            ));
        }
        if body.len().saturating_sub(12) > vector.maximum_scene_bytes as usize {
            return Err(invalid_input(
                "vector scene exceeds immutable track configuration",
            ));
        }
        self.send_media(
            messages::VECTOR_FRAME,
            frame.revision,
            frame.epoch,
            true,
            &[&body],
            Some(frame),
        )
    }

    /// Upload one immutable RGBA image retained within this channel generation.
    /// The presenter enforces negotiated per-image and retained-resource limits before admission.
    ///
    /// # Errors
    ///
    /// Returns an error for an incompatible track, an invalid or reused asset ID, an
    /// exceeded resource limit, or a failed channel write.
    pub fn send_vector_asset(&self, asset: &vivid_protocol::vector::ImageAsset) -> io::Result<u64> {
        self.lifecycle.ensure_active()?;
        let _send_order = lock(&self.send_order, "channel send order")?;
        let configuration = self.track.shared_configuration()?;
        if !matches!(configuration.kind, KindConfiguration::VectorScene(_)) {
            return Err(invalid_input("VECTOR_ASSET requires a vector-scene track"));
        }
        let limits = lock(&self.track.inner, "track")?
            .vector_limits
            .clone()
            .ok_or_else(|| invalid_input("vector-scene-v1 was not accepted"))?;
        asset.validate().map_err(|e| invalid_input(e.to_string()))?;
        let asset_bytes =
            u64::try_from(asset.rgba.len()).map_err(|_| invalid_input("asset size exceeds u64"))?;
        let body_bytes = asset_bytes
            .checked_add(16)
            .ok_or_else(|| invalid_input("asset body overflows u64"))?;
        if body_bytes > u64::from(configuration.maximum_record_body)
            || body_bytes > u64::from(lock(&self.track.inner, "track")?.maximum_record_body)
        {
            return Err(invalid_input(
                "vector asset exceeds the granted record limit",
            ));
        }
        {
            let media = lock(&self.media, "channel media state")?;
            if media.eos {
                return Err(invalid_input("assets cannot follow CHANNEL_EOS"));
            }
            if asset.id <= media.last_vector_asset_id {
                return Err(invalid_input(
                    "retained asset IDs must increase in this channel generation",
                ));
            }
            if asset_bytes > limits.values()[7]
                || media.vector_assets.len() as u64 >= limits.values()[8]
                || media
                    .vector_asset_bytes
                    .checked_add(asset_bytes)
                    .is_none_or(|bytes| bytes > limits.values()[9])
            {
                return Err(invalid_input(
                    "retained asset exceeds negotiated resource limits",
                ));
            }
        }
        let body = asset.encode().map_err(|e| invalid_input(e.to_string()))?;
        let sequence =
            self.write_charged_record(messages::VECTOR_ASSET, configuration.track_id, &[&body])?;
        // Assets are ordered before EOS, but do not consume a scene revision or satisfy readiness.
        let mut media = lock(&self.media, "channel media state")?;
        media.last_sequence = sequence;
        media.vector_assets.insert(asset.id, asset_bytes);
        media.vector_asset_bytes += asset_bytes;
        media.last_vector_asset_id = asset.id;
        Ok(sequence)
    }

    /// Remove an asset from future scene lookup. Already submitted scenes retain their images.
    ///
    /// # Errors
    ///
    /// Returns an error if the asset is absent, the channel has ended, or the write fails.
    pub fn release_vector_asset(&self, id: u64) -> io::Result<u64> {
        self.lifecycle.ensure_active()?;
        let _send_order = lock(&self.send_order, "channel send order")?;
        let configuration = self.track.shared_configuration()?;
        let bytes = {
            let media = lock(&self.media, "channel media state")?;
            if media.eos {
                return Err(invalid_input("asset release cannot follow CHANNEL_EOS"));
            }
            *media
                .vector_assets
                .get(&id)
                .ok_or_else(|| invalid_input("retained asset is absent"))?
        };
        let body = vivid_protocol::vector::AssetRelease { id }
            .encode()
            .map_err(|e| invalid_input(e.reason()))?;
        let sequence = self.write_charged_record(
            messages::VECTOR_ASSET_RELEASE,
            configuration.track_id,
            &[&body],
        )?;
        let mut media = lock(&self.media, "channel media state")?;
        media.last_sequence = sequence;
        media.vector_assets.remove(&id);
        media.vector_asset_bytes -= bytes;
        Ok(sequence)
    }

    /// Sends the end-of-stream record for this generation.
    ///
    /// # Errors
    ///
    /// Returns an error for an uplink track, a repeated end-of-stream, or a failed write.
    pub fn eos(&self) -> io::Result<u64> {
        self.lifecycle.ensure_active()?;
        let _send_order = lock(&self.send_order, "channel send order")?;
        let configuration = self.track.shared_configuration()?;
        if configuration.direction == TrackDirection::Uplink {
            return Err(invalid_input("only the presenter may send uplink EOS"));
        }
        let last_sequence = {
            let media_state = lock(&self.media, "channel media state")?;
            if media_state.eos {
                return Err(invalid_input("CHANNEL_EOS was already sent"));
            }
            media_state.last_sequence
        };
        let body = Envelope::new(
            0,
            vec![
                (0, Value::Unsigned(configuration.context_id)),
                (1, Value::Unsigned(configuration.surface_id)),
                (2, Value::Unsigned(configuration.track_id)),
                (3, Value::Unsigned(self.generation.get())),
                (
                    4,
                    Value::Unsigned(u64::from(
                        lock(&self.track_sequence, "track media sequence")?.last_epoch,
                    )),
                ),
                (5, Value::Unsigned(last_sequence)),
            ],
        )
        .encode()?;
        let sequence =
            self.writer
                .write_record(messages::CHANNEL_EOS, 0, configuration.track_id, &body)?;
        lock(&self.media, "channel media state")?.eos = true;
        Ok(sequence)
    }

    /// Closes the channel transport and wakes blocked readers and writers.
    ///
    /// # Errors
    ///
    /// Returns an error if the flow or event lock is poisoned or transport shutdown fails.
    pub fn close(&self) -> io::Result<()> {
        {
            let mut state = lock(&self.flow.state, "channel flow state")?;
            state.closed = true;
            self.flow.changed.notify_all();
        }
        // Synchronize with the queue lock so an offline waiter cannot miss the close notification.
        let queue = lock(&self.events.queue, "channel event queue")?;
        self.events.ready.notify_all();
        drop(queue);
        // The reverse-channel reader owns the other half of this independent connection. Closing
        // only local flow leaves both that reader and the presenter's connection handler blocked,
        // so repeated channel generations eventually exhaust the presenter's connection budget.
        // Transport shutdown wakes both sides and is shared by every TrackChannel clone.
        self.writer.shutdown()
    }

    /// Send one media record whose body is the concatenation of `body`.
    ///
    /// `scene` is the frame a `VECTOR_FRAME` body encodes. Its image references are checked
    /// against the retained assets under the same send order that releases them.
    pub(crate) fn send_media(
        &self,
        record_type: u16,
        media_id: u64,
        epoch: u32,
        recovery_unit: bool,
        body: &[&[u8]],
        scene: Option<&vivid_protocol::vector::Frame>,
    ) -> io::Result<u64> {
        self.lifecycle.ensure_active()?;
        let _send_order = lock(&self.send_order, "channel send order")?;
        let configuration = self.track.shared_configuration()?;
        let recovery_revision = {
            if configuration.direction == TrackDirection::Uplink {
                return Err(invalid_input("only the presenter may send uplink media"));
            }
            let media_state = lock(&self.media, "channel media state")?;
            if media_state.eos {
                return Err(invalid_input("media cannot follow CHANNEL_EOS"));
            }
            if let Some(frame) = scene {
                for command in frame.canvas.commands() {
                    if let vivid_protocol::vector::Command::Image { asset, .. } = command
                        && !media_state.vector_assets.contains_key(asset)
                    {
                        return Err(invalid_input(
                            "scene references an absent or released image",
                        ));
                    }
                }
            }
            if media_state.needs_recovery && !recovery_unit {
                return Err(invalid_input(
                    "channel generation must begin with a recovery unit",
                ));
            }
            if recovery_unit && epoch < media_state.minimum_recovery_epoch {
                return Err(invalid_input(
                    "recovery unit epoch is below the presenter-requested minimum",
                ));
            }
            media_state.recovery_revision
        };
        // Validate this record against the accepted sequence, then release the lock before
        // transport I/O and merge the result afterwards.
        //
        // `send_order` above is what orders media sends against each other, so this lock only
        // protects the value. Holding it across the write hands a media write that blocks — a
        // presenter that has stopped reading because it is holding decoded output for PLAY — the
        // power to stall every control request that reconciles `TRACK_STATUS`, which is exactly
        // the observer the producer needs in order to issue that PLAY and unblock its own write.
        let mut next_sequence = *lock(&self.track_sequence, "track media sequence")?;
        next_sequence.accept(media_id, epoch)?;
        let sequence = self.write_charged_record(record_type, configuration.track_id, body)?;
        {
            // Merge rather than overwrite: a control reply may have reconciled the presenter's
            // view while this record was in transport, and both are monotone progress.
            let mut track_sequence = lock(&self.track_sequence, "track media sequence")?;
            track_sequence.last_id = track_sequence.last_id.max(next_sequence.last_id);
            track_sequence.last_epoch = track_sequence.last_epoch.max(next_sequence.last_epoch);
            track_sequence.last_record_sequence = track_sequence.last_record_sequence.max(sequence);
        }
        let mut media_state = lock(&self.media, "channel media state")?;
        media_state.last_sequence = sequence;
        if recovery_unit && media_state.recovery_revision == recovery_revision {
            media_state.needs_recovery = false;
            media_state.minimum_recovery_epoch = epoch;
        }
        Ok(sequence)
    }

    /// Charge rate and flow for one record whose body is the concatenation of `body`, then write
    /// it without joining the parts.
    pub(crate) fn write_charged_record(
        &self,
        record_type: u16,
        object_id: u64,
        body: &[&[u8]],
    ) -> io::Result<u64> {
        let body_length = body
            .iter()
            .try_fold(0_u32, |length, part| {
                u32::try_from(part.len())
                    .ok()
                    .and_then(|part| length.checked_add(part))
            })
            .ok_or_else(|| invalid_input("record body exceeds u32"))?;
        let rate_started = Instant::now();
        self.wait_for_rate(body_length)?;
        let rate_limited = rate_started.elapsed();
        let flow_started = Instant::now();
        let mut state = lock(&self.flow.state, "channel flow state")?;
        loop {
            self.lifecycle.ensure_active()?;
            if state.closed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    state
                        .diagnostic
                        .clone()
                        .unwrap_or_else(|| "track channel is closed".into()),
                ));
            }
            let mut admitted = state.flow;
            match admitted.admit(body_length) {
                Ok(()) => {
                    let flow_limited = flow_started.elapsed();
                    // Commit the allowance before entering transport I/O, then release the flow
                    // lock. The reverse-channel reader needs this same lock to publish
                    // MAX_CHANNEL_DATA. Holding it across a blocked media write can fill both
                    // socket directions: the presenter cannot finish returning credit, and the
                    // producer cannot observe the credit that would let it make progress.
                    state.flow = admitted;
                    drop(state);
                    let transport_started = Instant::now();
                    let result = self
                        .writer
                        .write_record_parts(record_type, 0, object_id, body);
                    if result.is_ok() {
                        self.record_send_pressure(SendPressure {
                            rate_limited,
                            flow_limited,
                            transport: transport_started.elapsed(),
                            records: 1,
                        });
                    }
                    return result;
                }
                Err(ResourceError::FlowControl) => {
                    state = self
                        .flow
                        .changed
                        .wait(state)
                        .map_err(|_| io::Error::other("channel flow lock is poisoned"))?;
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
    }

    fn record_send_pressure(&self, pressure: SendPressure) {
        if let Ok(mut total) = self.pressure.lock() {
            total.accumulate(pressure);
        }
    }

    pub(crate) fn wait_for_rate(&self, body_length: u32) -> io::Result<()> {
        let Some(rate) = &self.rate else {
            return Ok(());
        };
        let body_length = u64::from(body_length);
        // Sleep on the flow condvar for exactly the token deficit. Channel close and session
        // close both notify it, so a closing channel still wakes the sender immediately.
        let mut flow = lock(&self.flow.state, "channel flow state")?;
        loop {
            self.lifecycle.ensure_active()?;
            if flow.closed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "track channel is closed",
                ));
            }
            let wait = {
                let mut state = lock(rate, "channel rate state")?;
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(state.updated_at);
                state.updated_at = now;
                state
                    .body_bytes
                    .replenish(elapsed)
                    .map_err(io::Error::other)?;
                state.records.replenish(elapsed).map_err(io::Error::other)?;
                let wait = state
                    .body_bytes
                    .time_until(body_length)
                    .map_err(io::Error::other)?
                    .max(state.records.time_until(1).map_err(io::Error::other)?);
                let Some(wait) = wait else {
                    state
                        .body_bytes
                        .charge(body_length)
                        .map_err(io::Error::other)?;
                    state.records.charge(1).map_err(io::Error::other)?;
                    return Ok(());
                };
                wait
            };
            flow = self
                .flow
                .changed
                .wait_timeout(flow, wait)
                .map_err(|_| io::Error::other("channel flow lock is poisoned"))?
                .0;
        }
    }
}

impl Session {
    /// Opens the current generation of a live track.
    ///
    /// # Errors
    ///
    /// Returns an error if the track is unavailable or establishing its media connection fails.
    pub fn open_track_channel(&self, track: &Track) -> io::Result<TrackChannel> {
        self.lifecycle.ensure_active()?;
        let state = lock(&track.inner, "track")?.clone();
        ensure_live_track(&state)?;
        if !state.connection_required {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TRACK_READY reported a cache hit that requires no channel",
            ));
        }
        let endpoint = match state.configuration.lane {
            LaneClass::Realtime => self.endpoints.realtime.as_ref(),
            LaneClass::Bulk => self.endpoints.bulk.as_ref(),
            _ => return Err(invalid_input("track lane must be realtime or bulk")),
        };
        let mut nonce = [0; 16];
        random_bytes(&mut nonce)?;
        let mut open = ChannelOpen {
            session_id: self.info.session_id,
            context_id: state.configuration.context_id,
            surface_id: state.configuration.surface_id,
            track_id: state.configuration.track_id,
            channel_generation: state.channel_generation.get(),
            track_kind: state.configuration.kind.kind(),
            lane: state.configuration.lane,
            client_nonce: nonce,
            authentication_tag: [0; 16],
        };
        open.sign(&vivid_protocol::auth::ChannelKey::new(
            *self.channel_key.expose(),
        ));
        let open_body = messages::encode_payload(1, open.payload())?;
        let connection = if let Some(directory) = &self.trace_dir {
            Connection::trace(
                &directory.join(format!(
                    "track-{}-{}-{}-{}.ndjson",
                    state.configuration.context_id,
                    state.configuration.surface_id,
                    state.configuration.track_id,
                    state.channel_generation.get()
                )),
                ConnectionKind::Track,
            )?
        } else if matches!(self.control, ControlPlane::Offline { .. }) {
            Connection::sink(ConnectionKind::Track)?
        } else if let Some(factory) = &self.connection_factory {
            factory.open(ConnectionKind::Track, Some(state.configuration.lane))?
        } else {
            Connection::open(
                endpoint.ok_or_else(|| invalid_input("missing Vivid track endpoint"))?,
                ConnectionKind::Track,
            )?
        };
        TrackChannel::establish(
            connection,
            open_body,
            track.clone(),
            self.lifecycle.clone(),
            matches!(&self.control, ControlPlane::Offline { .. }),
            self.supports(vivid_protocol::registry::TIMED_MEDIA_SYNC),
        )
    }

    /// Requests a fresh transport generation for the track.
    ///
    /// # Errors
    ///
    /// Returns an error if the track is unavailable, the generation is exhausted,
    /// or the presenter rejects the request or returns an invalid reply.
    pub fn advance_channel(
        &mut self,
        track: &Track,
        reason: u64,
        metadata: &RequestMetadata,
    ) -> io::Result<ChannelGeneration> {
        let snapshot = lock(&track.inner, "track")?.clone();
        ensure_live_track(&snapshot)?;
        let next = snapshot.channel_generation.advance()?;
        let reply = self.request(
            messages::ADVANCE_CHANNEL,
            snapshot.configuration.track_id,
            vec![
                (0, Value::Unsigned(snapshot.configuration.context_id)),
                (1, Value::Unsigned(snapshot.configuration.surface_id)),
                (2, Value::Unsigned(snapshot.configuration.track_id)),
                (3, Value::Unsigned(snapshot.channel_generation.get())),
                (4, Value::Unsigned(next.get())),
                (5, Value::Unsigned(reason)),
            ],
            metadata,
            None,
            None,
        )?;
        let (generation, deadline, revision) = if let Some(record) = reply {
            expect_record(
                &record,
                messages::CHANNEL_ADVANCED,
                snapshot.configuration.track_id,
            )?;
            let payload = decoded_payload(&record)?;
            validate_exact_payload_keys("CHANNEL_ADVANCED", &payload, 0..=5)?;
            validate_track_tuple(&payload, &snapshot.configuration)?;
            (
                ChannelGeneration::new(required_u64(&payload, 3)?),
                required_u64(&payload, 4)?,
                TrackRevision::new(required_u64(&payload, 5)?),
            )
        } else {
            (next, 30_000_000, snapshot.revision.advance()?)
        };
        if generation != next {
            return Err(invalid_data(
                "CHANNEL_ADVANCED did not return the requested next generation",
            ));
        }
        revision.require_nonzero()?;
        if deadline == 0 || deadline > 30_000_000 {
            return Err(invalid_data(
                "CHANNEL_ADVANCED returned an invalid open deadline",
            ));
        }
        let mut state = lock(&track.inner, "track")?;
        let old_flow = state.active_flow.take();
        state.active_media = None;
        lock(&state.media_sequence, "track media sequence")?.last_record_sequence = 0;
        state.channel_generation = generation;
        state.open_deadline_us = deadline;
        state.revision = revision;
        drop(state);
        close_track_flow(old_flow.as_ref(), "track channel generation advanced");
        Ok(generation)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "moves each shared channel handle into the reader thread"
)]
pub(crate) fn spawn_channel_reader(
    mut reader: ConnectionReader,
    configuration: TrackConfiguration,
    generation: ChannelGeneration,
    flow: Arc<FlowSync>,
    media: Arc<Mutex<ChannelMediaState>>,
    events: Arc<ChannelEvents>,
    input: Arc<Mutex<VecDeque<(Instant, crate::InputPacket)>>>,
    input_sequence: Arc<Mutex<TrackMediaSequence>>,
    timed_sync: bool,
) -> io::Result<()> {
    thread::Builder::new()
        .name(format!("vivid-track-reader-{}", configuration.track_id))
        .spawn(move || {
            let result = (|| -> io::Result<()> {
                let mut last_input_id = 0;
                let mut last_input_pts = None;
                let mut last_input_sequence = 0;
                let mut input_rate = TokenBucket::new(50, 1);
                let mut input_updated = Instant::now();
                loop {
                    let record = reader.read_record()?;
                    if record.object_id != configuration.track_id {
                        return Err(invalid_data("reverse track record has the wrong object ID"));
                    }
                    if record.record_type == messages::ERROR {
                        let error = messages::parse_error_reply(&record.body)?;
                        push_channel_event(&events, ChannelEvent::Error(error.into()))?;
                        continue;
                    }
                    if configuration.direction == TrackDirection::Uplink
                        && record.record_type == messages::AUDIO_PACKET
                    {
                        let packet = crate::InputPacket::decode(&record.body)?;
                        let now = Instant::now();
                        input_rate
                            .replenish(now.saturating_duration_since(input_updated))
                            .map_err(io::Error::other)?;
                        input_updated = now;
                        input_rate.charge(1).map_err(io::Error::other)?;
                        if packet.epoch != 1
                            || packet.packet_id <= last_input_id
                            || last_input_pts
                                .is_some_and(|pts: i64| packet.pts_us < pts.saturating_add(20_000))
                        {
                            return Err(invalid_data(
                                "microphone packet sequence or timeline regressed",
                            ));
                        }
                        let mut queue = lock(&input, "microphone queue")?;
                        let mut state = lock(&flow.state, "microphone flow")?;
                        if state.closed {
                            return Err(invalid_data("retired microphone generation"));
                        }
                        state
                            .flow
                            .admit(vivid_protocol::audio_input::BODY_BYTES)
                            .map_err(io::Error::other)?;
                        if queue.len() >= vivid_protocol::audio_input::QUEUE_PACKETS {
                            return Err(invalid_data("microphone queue exceeded its bound"));
                        }
                        last_input_id = packet.packet_id;
                        lock(&input_sequence, "microphone sequence")?
                            .accept(packet.packet_id, packet.epoch)?;
                        last_input_pts = Some(packet.pts_us);
                        last_input_sequence = record.sequence;
                        queue.push_back((Instant::now(), packet));
                        continue;
                    }
                    let payload = decoded_payload(&record)?;
                    validate_track_tuple(&payload, &configuration)?;
                    if required_u64(&payload, 3)? != generation.get() {
                        return Err(invalid_data(
                            "reverse track record uses a stale channel generation",
                        ));
                    }
                    match record.record_type {
                        messages::CHANNEL_EOS
                            if configuration.direction == TrackDirection::Uplink =>
                        {
                            validate_exact_payload_keys("CHANNEL_EOS", &payload, 0..=5)?;
                            if required_u64(&payload, 4)? != u64::from(last_input_id != 0)
                                || required_u64(&payload, 5)? != last_input_sequence
                            {
                                return Err(invalid_data("microphone EOS barrier mismatch"));
                            }
                            lock(&input, "microphone queue")?.clear();
                            return Ok(());
                        }
                        messages::MAX_CHANNEL_DATA => {
                            if configuration.direction == TrackDirection::Uplink {
                                return Err(invalid_data("presenter cannot grant uplink credit"));
                            }
                            validate_exact_payload_keys("MAX_CHANNEL_DATA", &payload, 0..=5)?;
                            let maximum_bytes = required_u64(&payload, 4)?;
                            let maximum_records = required_u64(&payload, 5)?;
                            let mut state = lock(&flow.state, "channel flow state")?;
                            state.flow.raise_maxima(maximum_bytes, maximum_records);
                            flow.changed.notify_all();
                        }
                        messages::NEED_KEYFRAME => {
                            let recovery = vivid_protocol::timed::NeedKeyframe::decode(
                                &Value::Map(payload.clone()),
                            )?;
                            if recovery.reason == vivid_protocol::timed::PRESENTATION_RESUMED
                                && !timed_sync
                            {
                                return Err(invalid_data(
                                    "presentation recovery requires timed-media-sync-v1",
                                ));
                            }
                            if recovery.reason == vivid_protocol::timed::PRESENTATION_RESUMED {
                                // This asks for a correlated replacement transaction, not a
                                // decoder repair in this channel. In particular a duplicate must
                                // not poison a replacement generation that is already priming.
                                push_channel_event(&events, ChannelEvent::NeedKeyframe(payload))?;
                                continue;
                            }
                            let minimum_epoch = recovery.minimum_epoch;
                            let mut state = lock(&media, "channel media state")?;
                            state.recovery_revision =
                                state.recovery_revision.checked_add(1).ok_or_else(|| {
                                    invalid_data("channel recovery revision exhausted")
                                })?;
                            state.needs_recovery = true;
                            state.minimum_recovery_epoch =
                                state.minimum_recovery_epoch.max(minimum_epoch);
                            // Publish the event before exposing `needs_recovery` to a sender. If
                            // the media lock were released first, an interframe could observe the
                            // new requirement, fail locally, and still find no event to explain
                            // how to recover. Keeping the lock across the bounded event enqueue
                            // makes the state transition and its recovery instruction observable
                            // in one order.
                            push_channel_event(&events, ChannelEvent::NeedKeyframe(payload))?;
                            drop(state);
                        }
                        messages::NEED_FULL_FRAME => {
                            validate_exact_payload_keys("NEED_FULL_FRAME", &payload, 0..=4)?;
                            let mut state = lock(&media, "channel media state")?;
                            state.recovery_revision =
                                state.recovery_revision.checked_add(1).ok_or_else(|| {
                                    invalid_data("channel recovery revision exhausted")
                                })?;
                            state.needs_recovery = true;
                            push_channel_event(&events, ChannelEvent::NeedFullFrame(payload))?;
                            drop(state);
                        }
                        _ if record.flags & vivid_protocol::wire::RECORD_OPTIONAL != 0 => {}
                        _ => {
                            return Err(invalid_data("unexpected required reverse track record"));
                        }
                    }
                }
            })();
            if let Ok(mut state) = flow.state.lock() {
                state.closed = true;
                state.diagnostic = result.err().map(|error| error.to_string());
                flow.changed.notify_all();
            }
            events.ready.notify_all();
        })
        .map(|_| ())
}

pub(crate) fn push_channel_event(events: &ChannelEvents, event: ChannelEvent) -> io::Result<()> {
    let mut queue = lock(&events.queue, "channel event queue")?;
    if queue.len() == MAX_CHANNEL_EVENTS {
        return Err(invalid_data("track event queue exceeded its bound"));
    }
    queue.push_back(event);
    drop(queue);
    events.ready.notify_all();
    Ok(())
}

pub(crate) fn close_track_flow(flow: Option<&Weak<FlowSync>>, message: &str) {
    let Some(flow) = flow.and_then(Weak::upgrade) else {
        return;
    };
    if let Ok(mut state) = flow.state.lock() {
        state.closed = true;
        state.diagnostic.get_or_insert_with(|| message.to_owned());
        flow.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use vivid_protocol::messages::LaneClass;
    use vivid_protocol::resource::TokenBucket;
    use vivid_protocol::track::{
        KindConfiguration, RasterConfiguration, TrackConfiguration, TrackMode,
    };
    use vivid_protocol::wire::{Connection, ConnectionKind};

    use crate::{
        CoordinateModel, ProducerConfig, RequestMetadata, Session, SurfaceDefinition,
        SurfaceDescriptor, SurfaceRole,
    };

    fn vector_channel() -> (Session, super::TrackChannel) {
        let mut config = ProducerConfig::offline();
        config.required_profiles.push(crate::VECTOR_SCENE.into());
        config.required_profiles.sort();
        let mut session = Session::connect(config).unwrap();
        let definition = crate::SurfaceBuilder::new(&session, 1, 1)
            .unwrap()
            .build()
            .unwrap();
        let surface = session
            .create_surface(definition, &RequestMetadata::default())
            .unwrap();
        let mut configuration = crate::TrackBuilder::new(
            &surface,
            crate::SLOT_RASTER,
            TrackMode::Live,
            LaneClass::Bulk,
        )
        .raster(1, 1)
        .unwrap()
        .build(&session.info().resource_contract, 2)
        .unwrap();
        configuration.slot = crate::SLOT_VECTOR;
        configuration.maximum_record_body = 1024;
        configuration.maximum_inflight_body_bytes = 8192;
        configuration.maximum_encoded_bits_per_second = 1_000_000;
        configuration.kind = KindConfiguration::VectorScene(crate::VectorConfiguration {
            width: 1,
            height: 1,
            maximum_scene_bytes: 512,
        });
        let track = session
            .create_track(configuration, &RequestMetadata::default())
            .unwrap();
        let channel = session.open_track_channel(&track).unwrap();
        (session, channel)
    }

    /// Give an offline channel a record bucket that is already empty, so the next send must wait.
    fn drain_record_rate(channel: &mut super::TrackChannel, records_per_second: u64) {
        let mut records = TokenBucket::new(records_per_second, 1);
        records.charge(records_per_second).unwrap();
        channel.rate = Some(Arc::new(Mutex::new(super::ChannelRateState {
            body_bytes: TokenBucket::new(1 << 20, 1024),
            records,
            updated_at: Instant::now(),
        })));
    }

    #[test]
    fn rate_wait_sleeps_for_the_token_deficit() {
        let (_session, mut channel) = vector_channel();
        drain_record_rate(&mut channel, 50);
        let started = Instant::now();
        channel.wait_for_rate(1).unwrap();
        let waited = started.elapsed();
        // One record at 50 per second is owed 20 ms after the bucket empties.
        assert!(
            waited >= Duration::from_millis(15),
            "waited only {waited:?}"
        );
        assert!(waited < Duration::from_secs(1), "waited {waited:?}");
    }

    #[test]
    fn closing_the_channel_wakes_a_sender_waiting_for_rate() {
        let (_session, mut channel) = vector_channel();
        // At one record per second the deficit alone would hold the sender for a full second.
        drain_record_rate(&mut channel, 1);
        let flow = Arc::downgrade(&channel.flow);
        let closer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            super::close_track_flow(Some(&flow), "closed by test");
        });
        let started = Instant::now();
        let error = channel.wait_for_rate(1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(started.elapsed() < Duration::from_millis(500));
        closer.join().unwrap();
    }

    #[test]
    fn vector_assets_do_not_consume_scene_ids_and_eos_orders_both_record_kinds() {
        let (_session, channel) = vector_channel();
        let asset = vivid_protocol::vector::ImageAsset {
            id: 7,
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
        };
        channel.send_vector_asset(&asset).unwrap();
        assert!(channel.media.lock().unwrap().needs_recovery);
        assert_eq!(channel.track_sequence.lock().unwrap().last_id, 0);
        assert!(channel.send_vector_asset(&asset).is_err());
        let frame = vivid_protocol::vector::Frame {
            epoch: 1,
            revision: 3,
            canvas: vivid_protocol::vector::Canvas::new(),
        };
        channel.send_vector(&frame).unwrap();
        assert!(!channel.media.lock().unwrap().needs_recovery);
        assert!(channel.send_vector(&frame).is_err());
        let second = vivid_protocol::vector::ImageAsset {
            id: 8,
            ..asset.clone()
        };
        let asset_sequence = channel.send_vector_asset(&second).unwrap();
        assert_eq!(channel.media.lock().unwrap().last_sequence, asset_sequence);
        assert_eq!(channel.track_sequence.lock().unwrap().last_id, 3);
        let release_sequence = channel.release_vector_asset(7).unwrap();
        assert!(release_sequence > asset_sequence);
        assert_eq!(channel.media.lock().unwrap().vector_asset_bytes, 4);
        assert!(channel.release_vector_asset(7).is_err());
        assert!(channel.send_vector_asset(&asset).is_err());
        assert_eq!(channel.track_sequence.lock().unwrap().last_id, 3);
        assert!(channel.eos().unwrap() > release_sequence);
        assert!(channel.release_vector_asset(8).is_err());
        assert!(
            channel
                .send_vector_asset(&vivid_protocol::vector::ImageAsset { id: 9, ..asset })
                .is_err()
        );
        assert!(
            channel
                .send_vector(&vivid_protocol::vector::Frame {
                    revision: 4,
                    ..frame
                })
                .is_err()
        );
    }

    #[test]
    fn vector_asset_budgets_are_shared_by_channel_clones_and_isolated_between_sessions() {
        let (_a, first) = vector_channel();
        let (_b, second) = vector_channel();
        let mut limits = *vivid_protocol::vector::Limits::default().values();
        limits[7] = 4;
        limits[8] = 1;
        limits[9] = 4;
        first.track.inner.lock().unwrap().vector_limits =
            Some(vivid_protocol::vector::Limits::new(limits).unwrap());
        let asset = vivid_protocol::vector::ImageAsset {
            id: 1,
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
        };
        first.send_vector_asset(&asset).unwrap();
        assert!(
            first
                .clone()
                .send_vector_asset(&vivid_protocol::vector::ImageAsset {
                    id: 2,
                    ..asset.clone()
                })
                .is_err()
        );
        second.send_vector_asset(&asset).unwrap();
        first.close().unwrap();
        second
            .send_vector_asset(&vivid_protocol::vector::ImageAsset { id: 2, ..asset })
            .unwrap();
        assert_eq!(second.media.lock().unwrap().vector_asset_bytes, 8);
    }

    #[test]
    fn oversized_vector_records_do_not_consume_credit_or_scene_revisions() {
        let (_session, channel) = vector_channel();
        channel.track.inner.lock().unwrap().maximum_record_body = 16;
        let before = channel.flow.state.lock().unwrap().flow;
        let asset = vivid_protocol::vector::ImageAsset {
            id: 1,
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        };
        assert!(channel.send_vector_asset(&asset).is_err());
        let mut canvas = vivid_protocol::vector::Canvas::new();
        canvas
            .push(vivid_protocol::vector::Command::Opacity(u16::MAX))
            .unwrap();
        assert!(
            channel
                .send_vector(&vivid_protocol::vector::Frame {
                    epoch: 1,
                    revision: 1,
                    canvas
                })
                .is_err()
        );
        assert_eq!(channel.flow.state.lock().unwrap().flow, before);
        assert_eq!(channel.track_sequence.lock().unwrap().last_id, 0);
        assert!(channel.media.lock().unwrap().vector_assets.is_empty());
    }

    struct BlockingWriter {
        armed: Arc<AtomicBool>,
        entered: mpsc::SyncSender<()>,
        release: mpsc::Receiver<()>,
    }

    impl Write for BlockingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.armed.swap(false, Ordering::SeqCst) {
                let _ = self.entered.send(());
                let _ = self.release.recv();
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn blocked_media_write_does_not_hide_flow_credit_or_recovery() {
        let mut session = Session::connect(ProducerConfig::offline()).unwrap();
        let context = session.info().root_context_id;
        let surface = session
            .create_surface(
                SurfaceDefinition {
                    context_id: context,
                    surface_id: 1,
                    semantic_profile: crate::GENERIC_CONTENT.into(),
                    coordinate_model: CoordinateModel::DesktopLogicalPixels,
                    logical_width: 1,
                    logical_height: 1,
                    scale_numerator: 1,
                    scale_denominator: 1,
                    rotation: 0,
                    descriptor: SurfaceDescriptor {
                        role: SurfaceRole::Figure,
                        title: "flow-lock-test".into(),
                        semantic_content_revision: 1,
                        semantic_availability: 0,
                        locator_hint: String::new(),
                    },
                    policy: 0,
                    profile_parameters: Vec::new(),
                },
                &RequestMetadata::default(),
            )
            .unwrap();
        let track = session
            .create_track(
                TrackConfiguration {
                    direction: Default::default(),
                    context_id: context,
                    surface_id: surface.id(),
                    track_id: 2,
                    slot: 3,
                    mode: TrackMode::Live,
                    lane: LaneClass::Bulk,
                    maximum_record_body: 1024,
                    maximum_rate_millihertz: 60_000,
                    maximum_encoded_bits_per_second: 1_000_000,
                    maximum_records_per_second: 60,
                    maximum_inflight_body_bytes: 2048,
                    kind: KindConfiguration::Raster(RasterConfiguration {
                        width: 1,
                        height: 1,
                        alpha_mode: 1,
                        delta_enabled: false,
                        maximum_delta_operations: 1,
                        zstd_enabled: false,
                    }),
                    target_latency_us: 16_000,
                    maximum_latency_us: 100_000,
                    retained_pixel_charge: 4,
                },
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut channel = session.open_track_channel(&track).unwrap();

        // A worker and its owner commonly hold cloned handles to the same channel. Retiring a
        // temporary owner-side clone must not close the sender's shared flow state.
        drop(channel.clone());
        assert!(
            !channel.flow.state.lock().unwrap().closed,
            "dropping one TrackChannel clone closed every remaining handle"
        );

        let armed = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let connection = Connection::from_streams(
            Box::new(io::empty()),
            Box::new(BlockingWriter {
                armed: armed.clone(),
                entered: entered_tx,
                release: release_rx,
            }),
            ConnectionKind::Track,
        )
        .unwrap();
        channel.writer = connection.writer();

        armed.store(true, Ordering::SeqCst);
        let sending = channel.clone();
        let sender = thread::spawn(move || sending.send_raster(1, 1, &[0, 0, 0, 0], false));
        entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("test transport never blocked");
        let reader_can_publish_credit = channel.flow.state.try_lock().is_ok();
        let reader_can_publish_recovery = channel.media.try_lock().is_ok();
        let control_can_reconcile_status = channel.track_sequence.try_lock().is_ok();
        // A presenter holding decoded output for PLAY stops reading, which blocks the producer's
        // next media write. Every control request the producer could use to notice that and issue
        // PLAY reconciles TRACK_STATUS through this lock, so a write that holds it deadlocks the
        // producer against itself. The reconcile that gets through must also survive the write.
        if let Ok(mut sequence) = channel.track_sequence.try_lock() {
            sequence.last_id = 99;
            sequence.last_epoch = 7;
        }
        {
            let mut media = channel
                .media
                .try_lock()
                .expect("a blocked media send held the reverse reader's recovery lock");
            media.recovery_revision += 1;
            media.needs_recovery = true;
        }
        release_tx.send(()).unwrap();
        sender.join().unwrap().unwrap();
        assert!(
            reader_can_publish_credit,
            "a blocked transport write held the flow lock needed by MAX_CHANNEL_DATA"
        );
        assert!(
            reader_can_publish_recovery,
            "a blocked media write held the state lock needed by NEED_KEYFRAME"
        );
        assert!(
            control_can_reconcile_status,
            "a blocked media write held the sequence lock every TRACK_STATUS reconcile takes"
        );
        assert!(
            channel.media.lock().unwrap().needs_recovery,
            "the completed in-flight frame erased a newer recovery request"
        );
        let sequence = *channel.track_sequence.lock().unwrap();
        assert_eq!(
            (sequence.last_id, sequence.last_epoch),
            (99, 7),
            "the completed in-flight record overwrote presenter progress instead of merging it"
        );
    }
}
