//! Vivid 1.5 virtual presenter used by panes.
//!
//! This module terminates the inner session. Nothing secret-bearing or authoritative is relayed:
//! projection snapshots contain validated semantic state and portable media bodies only.

#[path = "bridge_file_drop.rs"]
mod bridge_file_drop;
pub use bridge_file_drop::{BridgeFileDropBinding, BridgeFileDropOffer};
#[path = "bridge_recovery.rs"]
mod bridge_recovery;
#[path = "desktop_input.rs"]
mod desktop_input;
#[doc(inline)]
pub use bridge_recovery::BridgeRecoveryFence;
#[path = "overlay_input.rs"]
mod overlay_input;
pub use desktop_input::DesktopInputTarget;
#[cfg(feature = "vector-audio")]
#[path = "native_audio.rs"]
mod native_audio;
#[cfg(any(feature = "vector-audio", feature = "vector-video"))]
#[path = "native_hold.rs"]
mod native_hold;
#[cfg(all(
    test,
    feature = "vector-audio",
    feature = "vector-video",
    feature = "testing"
))]
#[path = "native_sync_tests.rs"]
mod native_sync_tests;
#[cfg(feature = "vector-render")]
#[path = "native_text.rs"]
pub mod native_text;
#[cfg(feature = "vector-render")]
#[path = "native_vector.rs"]
pub mod native_vector;
#[cfg(feature = "vector-video")]
#[path = "native_video.rs"]
pub(super) mod native_video;
#[path = "overlay_actions.rs"]
pub(crate) mod overlay_actions;
#[path = "overlay_clipboard.rs"]
pub(crate) mod overlay_clipboard;
#[path = "overlay_presentations.rs"]
pub(crate) mod overlay_presentations;
#[path = "overlay_tasks.rs"]
mod overlay_tasks;
#[path = "pane_leases.rs"]
mod pane_leases;
#[cfg(test)]
#[path = "resume_race_tests.rs"]
mod resume_race_tests;
#[path = "resume_wait.rs"]
mod resume_wait;
use pane_leases::LeaseKey;
#[path = "session_status.rs"]
mod session_status;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use vivid_protocol::anchor::{self, AnchorKey};
use vivid_protocol::auth::{self, Secret32};
use vivid_protocol::cbor::Value;
use vivid_protocol::geometry::{NodeGeometry, decode_clip};
use vivid_protocol::identity::{PresenterInstanceId, SessionIdentity};
use vivid_protocol::lease::{
    AttemptDecision, CleanupPolicy, LeaseMachine, LeaseState, SessionLeaseDefinition,
};
use vivid_protocol::media;
use vivid_protocol::messages::{
    self, ChannelOpen, Envelope, ErrorDetail, ErrorReply, Hello, HelloAuthentication, StrictMap,
    Welcome, WelcomeAuthentication,
};
use vivid_protocol::registry;
use vivid_protocol::resource::{Resource, ResourceContract};
use vivid_protocol::revision::{
    ChannelGeneration, ResumeGeneration, SceneRevision, SurfaceGeneration, SurfaceRevision,
    TargetGeneration,
};
use vivid_protocol::scene::SceneNode as ProtocolSceneNode;
use vivid_protocol::surface::{SurfaceDefinition, SurfaceDescriptor, SurfaceState};
use vivid_protocol::target::DesktopTarget;
use vivid_protocol::track::{
    AudioGain, ImageConfiguration, KindConfiguration, MILESTONE_BUFFERED_ENDED,
    MILESTONE_CHANNEL_ACCEPTED, MILESTONE_CHANNEL_DETACHED, MILESTONE_CLOCK_STARTED,
    MILESTONE_DECODER_INITIALIZED, MILESTONE_EOS_ACCEPTED, MILESTONE_OUTPUT_READY,
    MILESTONE_PRESENTED, RasterConfiguration, TrackConfiguration, TrackMode, TrackState,
    VectorConfiguration, VideoConfiguration,
};
use vivid_protocol::wire::{ConnectionKind, RECORD_OPTIONAL, Record};
use zeroize::Zeroizing;

use super::config::{
    BridgeClipRect, BridgeNode, BridgeOverlayWindow, BridgePlayRequest, BridgeSource,
    BridgeSourceDescriptor, BridgeSourceKey, BridgeSourceKind, BridgeSurface, BridgeSurfaceKey,
    PaneMediaNodeStatus, PaneMediaStatus, PaneMediaSurfaceStatus, PaneMediaTrackStatus,
};
use super::config::{
    DeliveryMetrics, MediaConfig, PaneId, PaneMediaSurfaceDescriptor, PresenterConfig, RelayMetrics,
};
use super::overlay_host::OverlayReply;
use super::transport::{Reader, Writer};
use crate::presenter::{KEYFRAME_REASON_TRANSPORT_LOSS, PresenterListener, Transport};

const MAX_SESSIONS: usize = 16;
// Keep retirement coordination inside the existing absolute handshake budget.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
// One connection per configured media source, plus bounded space for control,
// interactive lanes, authentication and retiring/replacement session transports.
const CONNECTION_HEADROOM: usize = MAX_SESSIONS * 4;
const MAX_LEASES: usize = 64;
const MAX_WAITS: usize = 64;
const CHANNEL_OPEN_DEADLINE_US: u64 = 30_000_000;
/// Longest a parked track wait goes without re-evaluating its condition.
///
/// Waits are woken by `State::wake_waits`, so this is not how they normally complete. It only
/// bounds the delay that a mutation which forgets to wake them would add. Shorter values spend idle
/// wake-ups on every pending wait; longer ones make such a bug look like a stalled wait.
const WAIT_RECHECK_INTERVAL: Duration = Duration::from_millis(100);
const INITIAL_FLOW_RECORDS: u64 = 1;
// Start with one record so a newly projected video observes recovery promptly, then expand after
// the first completed delivery. Keeping the startup grant forever turns linked audio into a
// stop-and-wait stream across both bridge hops; one acknowledgement round trip per access unit is
// enough to underrun 21 ms AAC packets while video is active.
const ROLLING_FLOW_RECORDS: u64 = 8;
const MAX_ACTIVE_ANCHORS: usize = 256;
const MAX_DISCONNECT_GRACE_US: u64 = 10_000_000;

pub type ProducerId = u64;
pub type SourceKey = BridgeSourceKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeRequestOutcome {
    Forwarded,
    Damped,
    Ignored,
}

#[derive(Debug)]
pub struct OuterMediaProjection<'a> {
    pub compatibility_revision: u64,
    pub apply_sequence: u64,
    pub bridge_instance_id: Option<u64>,
    pub bridge_local_revision: u64,
    pub attachment_generations: &'a HashMap<BridgeSourceKey, u64>,
}

#[derive(Debug, Clone)]
pub struct AudioSourceConfig {
    pub linked_video_source_id: Option<u64>,
    pub codec: String,
    pub packetization: String,
    pub extradata: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
    pub channel_mask: u64,
    pub bitrate: u64,
    pub max_access_unit_bytes: u32,
    pub codec_string: Option<String>,
}

#[derive(Debug, Clone)]
pub enum SourceDescriptor {
    Raster(RasterConfiguration),
    Image(ImageConfiguration),
    Video(VideoConfiguration),
    Audio(AudioSourceConfig),
    VectorScene(VectorConfiguration),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayRequest {
    pub start_pts_us: i64,
    pub minimum_buffer_us: u64,
    pub maximum_latency_us: u64,
    pub rate_32_32: i64,
    pub late_policy: u64,
    pub loop_count: u64,
    pub start_policy: u64,
    pub hold_serial: Option<u64>,
}

impl PlayRequest {
    fn baseline() -> Self {
        Self {
            start_pts_us: 0,
            minimum_buffer_us: 1,
            maximum_latency_us: 1_000_000,
            rate_32_32: 1_i64 << 32,
            late_policy: 1,
            loop_count: 0,
            start_policy: 1,
            hold_serial: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SemanticDescriptor {
    pub role: u64,
    pub title: String,
    pub content_revision: u64,
    pub semantic_availability: u64,
    pub locator: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeConfig {
    pub node_id: u64,
    pub track: SourceKey,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub z_index: i64,
    pub visible: bool,
    pub anchor_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipRect {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneNodeConfig {
    pub node: NodeConfig,
    pub clip: Option<ClipRect>,
}

#[derive(Debug, Clone)]
pub struct SceneNode {
    pub producer: ProducerId,
    pub pane: PaneId,
    pub config: SceneNodeConfig,
}

#[derive(Debug, Clone)]
pub struct ProjectionSnapshot {
    pub revision: u64,
    /// Ordinary surfaces followed by overlays in each pane's bottom-to-top stack order.
    /// Hidden overlays retain their position for host reconstruction.
    pub surfaces: Vec<SnapshotSurface>,
    pub sources: Vec<SnapshotSource>,
    pub nodes: Vec<SceneNode>,
    pub live_nodes: Vec<(ProducerId, u64)>,
    pub videos_needing_keyframes: Vec<SourceKey>,
}

#[derive(Debug, Clone)]
pub struct BridgeProjection {
    pub surfaces: Vec<BridgeSurface>,
    pub sources: Vec<BridgeSource>,
    pub nodes: Vec<BridgeNode>,
}

impl ProjectionSnapshot {
    /// Converts validated inner objects into the owner-qualified outer bridge model without
    /// carrying any hop-local protocol identity, revision, generation, epoch, or key material.
    pub fn bridge_projection(&self) -> BridgeProjection {
        let surfaces = self
            .surfaces
            .iter()
            .map(|surface| BridgeSurface {
                key: BridgeSurfaceKey {
                    producer: surface.producer,
                    context: surface.context,
                    surface: surface.surface,
                },
                logical_width: surface.logical_width,
                logical_height: surface.logical_height,
                capture_policy: surface.capture_policy,
                descriptor: bridge_semantic_descriptor(&surface.semantic_descriptor),
                overlay_layouts: surface.overlay_layouts.clone(),
                overlay_window: surface.overlay_window.map(|window| BridgeOverlayWindow {
                    parent: window.parent,
                    min_width: window.min_width,
                    min_height: window.min_height,
                    offset_x: 0,
                    offset_y: 0,
                    generation: window.generation,
                    revision: window.revision,
                    x: window.x,
                    y: window.y,
                    width: window.width,
                    height: window.height,
                    mode: window.mode,
                    visible: window.visible,
                }),
            })
            .collect();
        let sources = self
            .sources
            .iter()
            .map(|source| BridgeSource {
                key: source.key,
                kind: bridge_source_kind(source),
                decoder_reset_serial: source.decoder_reset_serial,
                live: source.live,
                active: source.active,
                audio_gain: source.audio_gain.map(AudioGain::raw),
                capture_policy: source.capture_policy,
                descriptor: source
                    .semantic_descriptor
                    .as_ref()
                    .map(bridge_semantic_descriptor),
                playing: source.playing,
                play_request: BridgePlayRequest {
                    start_pts_us: source.play_request.start_pts_us,
                    minimum_buffer_us: source.play_request.minimum_buffer_us,
                    maximum_latency_us: source.play_request.maximum_latency_us,
                    rate_32_32: source.play_request.rate_32_32,
                    late_policy: source.play_request.late_policy,
                    loop_count: source.play_request.loop_count,
                    start_policy: source.play_request.start_policy,
                    hold_serial: source.play_request.hold_serial,
                },
                eos_epoch: source.eos_epoch,
                causation_id: source.causation_id,
            })
            .collect();
        let nodes = self
            .nodes
            .iter()
            .map(|node| {
                let placement = node.config.node;
                let clip = node.config.clip.unwrap_or(ClipRect {
                    x: placement.x,
                    y: placement.y,
                    width: placement.width,
                    height: placement.height,
                });
                BridgeNode {
                    producer: node.producer,
                    node: placement.node_id,
                    fragment: 0,
                    surface: BridgeSurfaceKey {
                        producer: placement.track.producer,
                        context: placement.track.context,
                        surface: placement.track.surface,
                    },
                    x: placement.x,
                    y: placement.y,
                    width: placement.width,
                    height: placement.height,
                    z_index: placement.z_index,
                    visible: placement.visible,
                    clip: BridgeClipRect {
                        x: clip.x,
                        y: clip.y,
                        width: clip.width,
                        height: clip.height,
                    },
                }
            })
            .collect();
        BridgeProjection {
            surfaces,
            sources,
            nodes,
        }
    }
}

fn bridge_semantic_descriptor(descriptor: &SemanticDescriptor) -> BridgeSourceDescriptor {
    BridgeSourceDescriptor {
        role: descriptor.role,
        title: descriptor.title.clone(),
        content_revision: descriptor.content_revision,
        semantic_availability: descriptor.semantic_availability,
        locator: descriptor.locator.clone(),
    }
}

fn bridge_source_kind(source: &SnapshotSource) -> BridgeSourceKind {
    match &source.descriptor {
        SourceDescriptor::Raster(config) => BridgeSourceKind::Raster {
            width: config.width,
            height: config.height,
            alpha_mode: config.alpha_mode,
            compression_mode: u64::from(config.zstd_enabled),
            delta_operation_limit: source.raster_delta_operation_limit,
        },
        SourceDescriptor::Image(config) => BridgeSourceKind::Image {
            encoding: config.encoding,
            width: config.width,
            height: config.height,
            encoded_length: config.encoded_length,
            sha256: config.sha256,
        },
        SourceDescriptor::Video(config) => BridgeSourceKind::Video {
            codec: config.codec.clone(),
            packetization: config.packetization.clone(),
            extradata: config.extradata.clone(),
            width: config.coded_width,
            height: config.coded_height,
            profile: config.profile,
            level: config.level,
            bitrate: u64::from(config.maximum_access_unit_bytes)
                .saturating_mul(8)
                .saturating_mul(240),
            color_primaries: config.color_primaries,
            transfer: config.transfer,
            matrix: config.matrix,
            range: config.signal_range,
            sar_num: u32::try_from(config.aspect_numerator).unwrap_or(u32::MAX),
            sar_den: u32::try_from(config.aspect_denominator).unwrap_or(u32::MAX),
            max_access_unit_bytes: config.maximum_access_unit_bytes,
            codec_string: config.codec_string.clone(),
            decoder_config: config.decoder_configuration.clone(),
        },
        SourceDescriptor::Audio(config) => BridgeSourceKind::Audio {
            linked_video: config.linked_video_source_id.map(|track| BridgeSourceKey {
                producer: source.key.producer,
                context: source.key.context,
                surface: source.key.surface,
                track,
            }),
            codec: config.codec.clone(),
            packetization: config.packetization.clone(),
            extradata: config.extradata.clone(),
            sample_rate: config.sample_rate,
            channels: config.channels,
            channel_mask: config.channel_mask,
            bitrate: config.bitrate,
            max_access_unit_bytes: config.max_access_unit_bytes,
            codec_string: config.codec_string.clone(),
        },
        SourceDescriptor::VectorScene(config) => BridgeSourceKind::VectorScene {
            width: config.width,
            height: config.height,
            maximum_scene_bytes: config.maximum_scene_bytes,
        },
    }
}

/// An overlay window's bounds, mode, visibility, generation and revision, present on a
/// [`SnapshotSurface`] whose surface hosts a `vector-scene-v1` track. Geometry is rounded to
/// logical pixels, matching every other geometry field this bridge model carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotOverlayWindow {
    pub parent: Option<BridgeSurfaceKey>,
    pub min_width: i64,
    pub min_height: i64,
    pub generation: u64,
    pub revision: u64,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    /// `WindowMode` as its wire discriminant: 0 Floating, 1 Popup, 2 Modal.
    pub mode: u64,
    pub visible: bool,
}

#[derive(Debug, Clone)]
pub struct SnapshotSurface {
    pub producer: ProducerId,
    /// The presentation principal this surface's session authenticated against. A scene node
    /// carries its own pane, but an overlay window has no node: it is placed by its bounds, and
    /// a relay needs the pane to know which rectangle those bounds are relative to.
    pub pane: PaneId,
    pub context: u64,
    pub surface: u64,
    pub logical_width: u64,
    pub logical_height: u64,
    pub capture_policy: u64,
    pub semantic_descriptor: SemanticDescriptor,
    pub overlay_window: Option<SnapshotOverlayWindow>,
    pub overlay_layouts: Vec<super::OverlayLayout>,
}

#[derive(Debug, Clone)]
pub struct SnapshotSource {
    pub key: SourceKey,
    pub descriptor: SourceDescriptor,
    pub decoder_reset_serial: u64,
    pub live: bool,
    pub active: bool,
    pub audio_gain: Option<AudioGain>,
    /// Retained immutable image body or latest vector frame.
    pub retained: Option<Arc<[u8]>>,
    /// The fully composed latest raster, independent of the producer's delta chain.
    pub retained_raster: Option<RetainedRaster>,
    /// Ordered assets, latest scene, and releases needed to rebuild an overlay track.
    pub retained_vector: Vec<(u16, Arc<[u8]>)>,
    pub first_visible_presented: bool,
    pub playing: bool,
    pub play_request: PlayRequest,
    pub eos_epoch: Option<u32>,
    pub last_inner_record_sequence: u64,
    pub causation_id: Option<[u8; messages::CAUSATION_ID_BYTES]>,
    pub capture_policy: u64,
    pub semantic_descriptor: Option<SemanticDescriptor>,
    pub raster_delta_operation_limit: Option<u32>,
}

/// Everything one pane's capture found: what it could compose, and what it deliberately could not.
#[derive(Debug, Clone)]
pub struct PaneCapture {
    pub layers: Vec<CaptureLayer>,
    /// Visual sources that contributed nothing, each with the reason. A blank capture that says
    /// why is a fact; a blank capture that says nothing reads as a broken request.
    pub skipped: Vec<SkippedSource>,
}

#[derive(Debug, Clone)]
pub struct SkippedSource {
    pub source: SourceKey,
    pub node_id: u64,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Encoded video is relayed to the presenter and never decoded here, so there are no pixels
    /// to compose and there never will be without a decoder.
    UndecodedVideo,
    /// The track is one this could compose, but the gateway holds nothing for it yet: it has sent
    /// no frame, or its delta chain broke and it is awaiting recovery.
    NoRetainedPixels,
    /// The producer marked the node invisible.
    NodeHidden,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UndecodedVideo => "undecoded_video",
            Self::NoRetainedPixels => "no_retained_pixels",
            Self::NodeHidden => "node_hidden",
        }
    }
}

/// A pane's media without its pixels, for discovery across a whole session.
#[derive(Debug, Clone)]
pub struct PaneMediaSummary {
    pub surfaces: Vec<String>,
    pub tracks: Vec<PaneTrackSummary>,
}

impl PaneMediaSummary {
    pub fn is_empty(&self) -> bool {
        self.surfaces.is_empty() && self.tracks.is_empty()
    }

    /// Whether a capture of this pane would produce anything at all.
    pub fn capturable(&self) -> bool {
        self.tracks.iter().any(|track| track.capturable)
    }
}

#[derive(Debug, Clone)]
pub struct PaneTrackSummary {
    pub source: SourceKey,
    pub kind: &'static str,
    pub capturable: bool,
}

/// One node's retained pixels and the rectangle they occupy, for a read-only pane capture.
#[derive(Debug, Clone)]
pub struct CaptureLayer {
    pub source: SourceKey,
    pub node_id: u64,
    pub z_index: i64,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub clip: Option<ClipRect>,
    pub content: CaptureContent,
}

/// Retained pixels in whichever form the track holds them.
///
/// Raster tracks are held decoded and already composed through their delta chain. Encoded-image
/// tracks keep the producer's original bytes, which a capture can serve without a re-encode.
#[derive(Debug, Clone)]
pub enum CaptureContent {
    Raster(RetainedRaster),
    EncodedImage(Arc<[u8]>),
}

#[derive(Debug, Clone)]
pub struct RetainedRaster {
    pub epoch: u32,
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<[u8]>,
}

#[derive(Debug)]
pub struct MediaEvent {
    pub delivery_id: u64,
    pub source: SourceKey,
    pub record_type: u16,
    pub recovered_keyframe: Option<(u32, i64)>,
    pub body: Vec<u8>,
}

/// Where a runtime sends the media records its tracks accept.
enum MediaEventDelivery {
    /// Hand each accepted record to the host, which retires every delivery with
    /// [`VirtualVivid::complete_bridge_delivery`] or [`VirtualVivid::release_bridge_delivery`].
    Push(mpsc::SyncSender<MediaEvent>),
    /// The runtime owns a bounded queue that a [`VirtualVivid::wait_media_event`] caller drains.
    Pull,
    /// Terminate media at the runtime. Successful validation is immediately reusable flow, no
    /// event is ever queued, and no delivery needs retirement.
    Eventless,
}

#[derive(Debug, Clone)]
pub struct GatewayLeaseReady {
    pub context_id: u64,
    pub lease_id: u64,
    pub permitted_profiles: Vec<String>,
    pub contract: ResourceContract,
    pub activation_timeout_us: u64,
    pub disconnect_grace_us: u64,
    pub cleanup_policy: CleanupPolicy,
    pub revision: u64,
}

impl GatewayLeaseReady {
    fn from_entry(entry: &LeaseEntry) -> Self {
        Self {
            context_id: entry.definition.context_id,
            lease_id: entry.definition.lease_id,
            permitted_profiles: entry.definition.permitted_profiles.clone(),
            contract: entry.contract.clone(),
            activation_timeout_us: entry.definition.activation_timeout_us,
            disconnect_grace_us: entry.definition.requested_disconnect_grace_us,
            cleanup_policy: entry.definition.cleanup_policy,
            revision: entry.revision,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SurfaceKey {
    session: u64,
    context: u64,
    surface: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TrackKey {
    surface: SurfaceKey,
    track: u64,
}

fn bridge_track_key(key: TrackKey) -> SourceKey {
    SourceKey {
        producer: key.surface.session,
        context: key.surface.context,
        surface: key.surface.surface,
        track: key.track,
    }
}

fn inner_track_key(key: SourceKey) -> TrackKey {
    TrackKey {
        surface: SurfaceKey {
            session: key.producer,
            context: key.context,
            surface: key.surface,
        },
        track: key.track,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct NodeKey {
    session: u64,
    context: u64,
    node: u64,
}

#[derive(Clone, Copy)]
struct TerminalAnchor {
    row: i32,
    column: usize,
    alternate: bool,
}

struct SessionRuntime {
    status_revision: vivid_protocol::session_status::Revision,
    control_body_limit: u32,
    pane: PaneId,
    closed: bool,
    accepted_profiles: HashSet<String>,
    session_tag: [u8; messages::SESSION_TAG_BYTES],
    channel_key: Secret32,
    anchor_key: AnchorKey,
    writer: Arc<Writer>,
    root_context: u64,
    scene_revision: SceneRevision,
    target_generation: TargetGeneration,
    anchors: HashMap<(u64, u64), TerminalAnchor>,
    alternate_screen: bool,
    seen_anchors: HashSet<(u64, u64)>,
    cancelled_waits: HashSet<u64>,
    pending_waits: usize,
    lease: Option<LeaseKey>,
    resume_key: Secret32,
    resume_generation: u64,
    /// The interactive lane's writer, present once this session's overlay lane authenticates.
    /// Unsolicited overlay records (window events, submission outcomes, viewport/environment
    /// snapshots) are pushed here as soon as they are queued, rather than waiting for a request.
    overlay_lane: Option<Arc<Writer>>,
    desktop_input: desktop_input::InputState,
}

// An exact authenticated transcript can recognize a lost-response retry after old keys
// have been erased. No activation secret or previous resume key is retained here.
struct EstablishmentRetry {
    transcript_hash: [u8; 32],
    profile_fingerprint: [u8; 32],
    deadline: Instant,
    maximum: u32,
}

struct LeaseEntry {
    desktop_input_classes: u64,
    pane: PaneId,
    definition: SessionLeaseDefinition,
    contract: ResourceContract,
    revision: u64,
    issued_at: Instant,
    active_session: Option<u64>,
    machine: LeaseMachine,
    resume_key: Option<Secret32>,
    grace_deadline: Option<Instant>,
    retry: Option<EstablishmentRetry>,
}

struct SurfaceEntry {
    state: SurfaceState,
    active_slots: HashMap<u64, u64>,
    hold: Option<crate::PlaybackHold>,
    #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
    native_checkpoint: native_hold::Checkpoint,
}

struct TrackEntry {
    #[cfg(feature = "vector-audio")]
    audio_reservation: Option<Arc<native_audio::Reservation>>,
    #[cfg(feature = "vector-audio")]
    native_audio: Option<native_audio::Binding>,
    #[cfg(feature = "vector-audio")]
    audio_play_serial: u64,
    #[cfg(feature = "vector-video")]
    native_video: Option<native_video::Frame>,
    #[cfg(all(feature = "vector-video", feature = "vector-audio"))]
    live_video_pending: Option<native_video::Pending>,
    #[cfg(all(feature = "vector-video", feature = "vector-audio"))]
    live_video_scope: Option<native_video::Admission>,
    #[cfg(feature = "vector-video")]
    video_reservation: Option<Arc<native_video::Reservation>>,
    #[cfg(feature = "vector-video")]
    video_playback: Option<native_video::Playback>,
    #[cfg(feature = "vector-video")]
    native_frame_serial: u64,
    #[cfg(feature = "vector-video")]
    video_drained: Option<u32>,
    microphone: Option<MicrophoneEndpoint>,
    configuration: TrackConfiguration,
    state: TrackState,
    // Local lifetime identity survives channel changes but not destroy/recreate.
    incarnation: Arc<()>,
    decoder_reset_serial: u64,
    hold_pause_decoder: Option<u64>,
    flush_pending_channel_advance: bool,
    channel_advance_pending_flush: bool,
    audio_gain: AudioGain,
    channel_writer: Option<Arc<Writer>>,
    retained: Option<Arc<[u8]>>,
    retained_raster: Option<RetainedRaster>,
    retained_vector: super::vector_retention::VectorRetention,
    playing: bool,
    play_request: PlayRequest,
    eos_epoch: Option<u32>,
    last_record_sequence: u64,
    last_pts_us: i64,
    outer_presented: bool,
    native_visual_presented: Option<(ChannelGeneration, u32, u64)>,
    accepted_surface_generation: Option<(SurfaceGeneration, ChannelGeneration)>,
    outer_position: Option<super::BridgePositionSnapshot>,
    recovery_pending: bool,
    recovery_requested: bool,
    /// Released surface hold for which FLUSH has already armed this track's replacement epoch.
    resume_flush_serial: Option<u64>,
    recovery_minimum_epoch: u32,
    /// The track worker has already read one record and is holding it behind an unapplied
    /// projection. A recovery request issued in that state must discard that record even when it
    /// happens to be random-access: the producer cannot observe the request until the blocked
    /// send returns, so accepting it would let the request overtake its own recovery keyframe.
    projection_blocked: bool,
    discard_blocked_for_recovery: bool,
    gate_linked_audio_for_recovery: bool,
    /// Linked audio below the replacement video's accepted recovery PTS is stale. Consume it
    /// locally so the physical audio clock restarts beside the recovered video rather than
    /// several seconds behind it.
    resume_after_pts_us: Option<i64>,
    causation_id: Option<[u8; messages::CAUSATION_ID_BYTES]>,
}

#[derive(Clone)]
enum NodeMutation {
    Create(ProtocolSceneNode),
    Update(ProtocolSceneNode),
    Delete(NodeKey),
}

struct NodeEntry {
    pane: PaneId,
    node: ProtocolSceneNode,
}

struct PendingDelivery {
    track: TrackKey,
    bytes: u64,
    random_access: bool,
    surface_generation: SurfaceGeneration,
    channel_generation: ChannelGeneration,
}

#[derive(Clone)]
struct CachedMutation {
    fingerprint: [u8; 32],
    record_type: u16,
    object_id: u64,
    body: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Metrics {
    generation: u64,
    viewport_width: u32,
    viewport_height: u32,
    columns: u32,
    rows: u32,
    cell_width: u32,
    cell_height: u32,
}

#[derive(Clone)]
struct TargetState {
    generation: u64,
    descriptor: Vec<(u64, Value)>,
}

struct State {
    file_drops: bridge_file_drop::Drops,
    maintenance_started: bool,
    #[cfg(feature = "vector-audio")]
    audio_drains: HashMap<(u64, [u8; 16]), native_audio::PendingDrain>,
    #[cfg(feature = "vector-audio")]
    audio_host: bool,
    #[cfg(feature = "vector-audio")]
    native_audio_configured: bool,
    #[cfg(feature = "vector-audio")]
    audio_workers: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(all(feature = "vector-audio", feature = "testing"))]
    audio_test_device: native_audio::DeviceSelection,
    #[cfg(feature = "vector-video")]
    video_host: bool,
    #[cfg(feature = "vector-render")]
    native_charges: Vec<(usize, std::sync::Weak<()>)>,
    #[cfg(any(feature = "vector-video", feature = "vector-audio"))]
    native_media_budget: Option<crate::resource_budget::ResourceBudget>,
    #[cfg(feature = "vector-render")]
    native_hidden: HashSet<PaneId>,
    #[cfg(feature = "vector-render")]
    native_visibility: HashMap<PaneId, u64>,
    #[cfg(feature = "vector-render")]
    native_host_generation: u64,
    #[cfg(feature = "vector-render")]
    native_host_alive: std::sync::Weak<AtomicBool>,
    config: PresenterConfig,
    input_focus: Option<(DesktopInputTarget, u64)>,
    presenter: PresenterInstanceId,
    capabilities: HashMap<PaneId, Secret32>,
    root_nonces: HashMap<(PaneId, [u8; 32]), Instant>,
    leases: HashMap<LeaseKey, LeaseEntry>,
    metrics: HashMap<PaneId, Metrics>,
    targets: HashMap<PaneId, TargetState>,
    alternate_panes: HashSet<PaneId>,
    sessions: HashMap<u64, SessionRuntime>,
    surfaces: HashMap<SurfaceKey, SurfaceEntry>,
    tracks: HashMap<TrackKey, TrackEntry>,
    nodes: HashMap<NodeKey, NodeEntry>,
    transactions: HashMap<(u64, u64, u64), Vec<NodeMutation>>,
    next_session: u64,
    /// Media resources this instance has minted, by opaque id.
    resources: HashMap<String, crate::presenter::resource::ResourceRecord>,
    next_resource: u64,
    projection_revision: u64,
    projected_sources: HashSet<SourceKey>,
    /// Decoder-reset serial acknowledged by the outer presenter for each projected source.
    ///
    /// A timed seek preserves the logical source key while replacing its channel and decoder.
    /// Keeping only the key would let the new generation enter an outer decoder that is still
    /// applying the previous snapshot. The exact serial therefore participates in the delivery
    /// gate even though it is not part of source identity.
    projected_decoder_resets: HashMap<SourceKey, u64>,
    deliveries: HashMap<u64, PendingDelivery>,
    idempotency: HashMap<(u64, [u8; messages::IDEMPOTENCY_KEY_BYTES]), CachedMutation>,
    idempotency_order: std::collections::VecDeque<(u64, [u8; messages::IDEMPOTENCY_KEY_BYTES])>,
    next_delivery: u64,
    events: Option<mpsc::SyncSender<MediaEvent>>,
    media_wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(any(test, feature = "testing"))]
    play_commands: Vec<BridgeSourceKey>,
    connections: usize,
    connection_limit: usize,
    delivery_metrics: DeliveryMetrics,
    /// Overlay window/focus/revision bookkeeping, shared by every session this presenter accepts.
    /// Only populated when `config.overlay` is set; otherwise no session ever negotiates the
    /// profiles that would let anything reach it.
    overlays: crate::presenter::overlay_host::Overlays,
    overlay_relay: super::overlay_relay::OverlayRelay,
    overlay_layouts: HashMap<SurfaceKey, Vec<super::OverlayLayout>>,
    released_overlay_layouts: HashSet<(SurfaceKey, u64)>,
    /// Wakes parked track waits. Paired only with this state's own mutex.
    wait_changed: Arc<Condvar>,
    /// Track waits currently parked on `wait_changed`.
    parked_waits: usize,
    #[cfg(test)]
    waiting_resumes: usize,
}

impl State {
    #[cfg(feature = "vector-render")]
    fn native_pane_hidden(&self, pane: PaneId) -> bool {
        self.native_hidden.contains(&pane)
            || (self.native_host_generation > 1 && !self.native_visibility.contains_key(&pane))
    }

    fn timed_track_held(&self, key: TrackKey) -> bool {
        #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
        if native_hold::blocked(self, key.surface) {
            return true;
        }
        if self
            .surfaces
            .get(&key.surface)
            .and_then(|surface| surface.hold.as_ref())
            .is_some_and(|hold| hold.held)
        {
            return true;
        }
        #[cfg(feature = "vector-render")]
        if self.tracks.get(&key).is_some_and(|track| {
            track.configuration.mode == TrackMode::Timed
                && self
                    .sessions
                    .get(&key.surface.session)
                    .is_some_and(|session| self.native_pane_hidden(session.pane))
        }) {
            return true;
        }
        false
    }

    /// Wake every parked track wait so it re-evaluates its condition.
    ///
    /// Call this while still holding the state lock after any mutation that can satisfy or fail a
    /// wait: a track revision, milestone, outer presentation or position, last media ID, or loss;
    /// a channel generation change; a surface hold; a wait cancellation; or a track removal.
    fn wake_waits(&self) {
        if self.parked_waits != 0 {
            self.wait_changed.notify_all();
        }
    }
}

fn notify_anchor_gone(session: &SessionRuntime, context: u64, anchor: u64) {
    if let Ok(body) = Envelope::new(
        0,
        vec![
            (0, Value::Unsigned(context)),
            (1, Value::Unsigned(anchor)),
            (2, Value::Unsigned(1)),
        ],
    )
    .encode()
    {
        let _ = session
            .writer
            .write_record(messages::ANCHOR_GONE, anchor, &body);
    }
}

/// Events queued for a pull-mode [`VirtualVivid::wait_media_event`] caller.
/// Full queues retain one admitted packet per media channel without success credit;
/// the wait releases the state lock so control and other owners remain live.
const MEDIA_EVENT_QUEUE_BOUND: usize = 16;

pub struct VirtualVivid {
    endpoint: String,
    state: Arc<Mutex<State>>,
    delivery_changed: Arc<Condvar>,
    shutdown: Arc<AtomicBool>,
    listener_shutdown: Option<super::ConnectionCancel>,
    /// Present in pull mode, where the runtime owns the media event channel and a caller drains
    /// it with [`VirtualVivid::wait_media_event`]. Push mode keeps the caller's receiver instead.
    media_events: Mutex<Option<mpsc::Receiver<MediaEvent>>>,
}

/// An opaque relay input destination pinned to one original inner editor incarnation.
#[derive(Clone)]
pub struct OverlayDocumentTarget {
    state: std::sync::Weak<Mutex<State>>,
    surface: BridgeSurfaceKey,
    stamp: super::overlay_host::EditorStamp,
    writer: Arc<Writer>,
    resume: u64,
}
impl OverlayDocumentTarget {
    fn is_current(&self, state: &State) -> bool {
        let surface = self.surface;
        state.overlay_relay.enabled
            && state.overlays.document_relay
            && document_source_current(state, surface)
            && state
                .sessions
                .get(&surface.producer)
                .is_some_and(|session| {
                    !session.closed
                        && session.resume_generation == self.resume
                        && Arc::ptr_eq(&session.writer, &self.writer)
                })
            && state
                .overlays
                .editor_stamp(surface.producer, surface.context, surface.surface)
                == Some(self.stamp)
    }
}
impl std::fmt::Debug for OverlayDocumentTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverlayDocumentTarget")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for VirtualVivid {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VirtualVivid")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

fn forward_overlay_input(
    state: &mut State,
    surface: BridgeSurfaceKey,
    input: vivid_protocol::overlay::wire::InputEvent,
) -> bool {
    let changes_projection = matches!(
        input.event,
        vivid_protocol::overlay::Event::Geometry { .. }
            | vivid_protocol::overlay::Event::Focus(_)
            | vivid_protocol::overlay::Event::Dismissed(_)
    );
    let closed = matches!(input.event, vivid_protocol::overlay::Event::Dismissed(_));
    let address = input.address;
    let accepted = state.overlays.relay_input(surface.producer, input);
    if accepted && closed {
        for grant in state.overlay_relay.actions.values_mut() {
            grant.observe_close(surface, address);
        }
    }
    if accepted && changes_projection {
        advance_projection(state);
    }
    flush_overlay_lane(state, surface.producer);
    accepted
}

fn capture_document_target(
    shared: &Arc<Mutex<State>>,
    state: &State,
    surface: BridgeSurfaceKey,
) -> Option<OverlayDocumentTarget> {
    if !state.overlay_relay.enabled || !state.overlays.document_relay {
        return None;
    }
    let stamp = state
        .overlays
        .editor_stamp(surface.producer, surface.context, surface.surface)?;
    let session = state.sessions.get(&surface.producer)?;
    if session.closed
        || !session.accepted_profiles.contains(registry::OVERLAY_EDITOR)
        || !document_source_current(state, surface)
    {
        return None;
    }
    Some(OverlayDocumentTarget {
        state: Arc::downgrade(shared),
        surface,
        stamp,
        writer: session.writer.clone(),
        resume: session.resume_generation,
    })
}

fn document_source_current(state: &State, surface: BridgeSurfaceKey) -> bool {
    let Some(submission) =
        state
            .overlays
            .editor_submission(surface.producer, surface.context, surface.surface)
    else {
        return false;
    };
    let key = SurfaceKey {
        session: surface.producer,
        context: surface.context,
        surface: surface.surface,
    };
    state
        .surfaces
        .get(&key)
        .is_some_and(|source| source.state.generation.get() == submission.address.generation)
        && state
            .tracks
            .get(&TrackKey {
                surface: key,
                track: submission.track_id,
            })
            .is_some_and(|track| {
                track.state.channel_generation.get() == submission.channel_generation
            })
}

impl VirtualVivid {
    pub fn pane_for_overlay_surface(&self, surface: BridgeSurfaceKey) -> Option<PaneId> {
        let state = lock(&self.state);
        state.surfaces.get(&SurfaceKey {
            session: surface.producer,
            context: surface.context,
            surface: surface.surface,
        })?;
        state
            .sessions
            .get(&surface.producer)
            .map(|session| session.pane)
    }
    /// Delivers decoded physical input to the named original overlay surface.
    ///
    /// # Errors
    ///
    /// Returns an error for a malformed control envelope or input payload, or if the context
    /// does not match the named surface. An unroutable event returns `Ok(false)`.
    pub fn relay_overlay_input(&self, surface: BridgeSurfaceKey, body: &[u8]) -> io::Result<bool> {
        let envelope = messages::decode_control(body)?;
        let input = vivid_protocol::overlay::wire::InputEvent::decode(
            surface.surface,
            &Value::Map(envelope.payload),
        )?;
        if input.address.context_id != surface.context {
            return Err(invalid("overlay input owner mismatch"));
        }
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        Ok(forward_overlay_input(&mut state, surface, input))
    }

    /// Captures the exact inner editor, input lane and authenticated session incarnation.
    ///
    /// Only available for a negotiated document relay with a current displayed
    /// context. Queued host requests must use [`Self::take_overlay_document_target`]
    /// to obtain the grant from admission. Ordinary repaint preserves this target,
    /// and delivery checks the exact mapped scene.
    pub fn overlay_document_target(
        &self,
        surface: BridgeSurfaceKey,
    ) -> Option<OverlayDocumentTarget> {
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        capture_document_target(&self.state, &state, surface)
    }

    /// Claims the original editor grant captured when a document publication was admitted.
    /// A cleared, completed, foreign or previously claimed publication yields no target.
    pub fn take_overlay_document_target(
        &self,
        id: u64,
        surface: BridgeSurfaceKey,
    ) -> Option<OverlayDocumentTarget> {
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        let pending = state.overlay_relay.pending.get_mut(&id)?;
        if pending.document.as_ref()?.surface != surface {
            return None;
        }
        pending
            .document
            .take()
            .filter(|target| target.is_current(&state))
    }

    /// Revalidates one typed document edit against its original inner grant.
    ///
    /// Stale, foreign, replaced, resumed or revoked targets return false. Callers
    /// must retain the captured target rather than sampling new authority at input
    /// delivery time. Input queuing and socket flushing follow ordinary overlay routing.
    ///
    /// # Errors
    /// Rejects malformed edits or an address outside the target's surface context.
    pub fn relay_overlay_document_edit(
        &self,
        target: &OverlayDocumentTarget,
        edit: &vivid_protocol::overlay::wire::text::editor::Edit,
    ) -> io::Result<bool> {
        self.deliver_overlay_document_edit(target, edit, None)
    }

    /// Delivers a queued edit only before its original physical input deadline.
    /// Checks expiry while holding the same state lock used for admission.
    ///
    /// # Errors
    /// Returns the same edit and ownership errors as [`Self::relay_overlay_document_edit`].
    pub fn relay_overlay_document_edit_before(
        &self,
        target: &OverlayDocumentTarget,
        edit: &vivid_protocol::overlay::wire::text::editor::Edit,
        deadline: Instant,
    ) -> io::Result<bool> {
        self.deliver_overlay_document_edit(target, edit, Some(deadline))
    }

    fn deliver_overlay_document_edit(
        &self,
        target: &OverlayDocumentTarget,
        edit: &vivid_protocol::overlay::wire::text::editor::Edit,
        deadline: Option<Instant>,
    ) -> io::Result<bool> {
        edit.validate().map_err(io::Error::other)?;
        let surface = target.surface;
        if edit.address.context_id != surface.context || edit.address.surface_id != surface.surface
        {
            return Err(invalid("overlay document owner mismatch"));
        }
        if !target.state.ptr_eq(&Arc::downgrade(&self.state)) {
            return Ok(false);
        }
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        if !target.is_current(&state) || deadline.is_some_and(|end| Instant::now() >= end) {
            return Ok(false);
        }
        let accepted = state.overlays.relay_editor_edit(surface.producer, edit);
        flush_overlay_lane(&mut state, surface.producer);
        Ok(accepted)
    }

    /// Bound aggregate overlay windows across all authenticated owners and panes.
    ///
    /// Configure route admission before producers authenticate. A gateway mapping
    /// several inner owners onto one outer session should use
    /// [`vivid_protocol::overlay::MAX_WINDOWS_PER_OWNER`]. Existing windows and
    /// updates keep their authority; closing a window returns admission capacity.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::InvalidInput`] for zero, a value above the protocol
    /// aggregate ceiling, or a value below the number of existing windows.
    pub fn set_overlay_window_capacity(&self, maximum: usize) -> io::Result<()> {
        lock(&self.state)
            .overlays
            .set_window_capacity(maximum)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))
    }

    /// Route font measurement and retained-layout requests to the physical presenter.
    pub fn enable_overlay_host_relay(&self) {
        lock(&self.state).overlay_relay.enabled = true;
    }

    /// Only offer optional host services that the current physical presenter negotiated.
    pub fn set_overlay_host_profiles(&self, profiles: &[String]) {
        self.set_overlay_profiles(profiles, false);
    }

    /// Installs physical host profiles for a route that preserves opaque document input.
    ///
    /// Use only with a typed document relay bound to this presenter. The legacy
    /// host-profile setter deliberately withholds document editing even if listed.
    /// Missing capabilities revoke cached contexts; a repeated unchanged set
    /// preserves the existing input grant. Font-only local hosts still decline it.
    pub fn set_overlay_document_host_profiles(&self, profiles: &[String]) {
        self.set_overlay_profiles(profiles, true);
    }

    fn set_overlay_profiles(&self, profiles: &[String], document_route: bool) {
        let mut state = lock(&self.state);
        let document = document_route
            && state.overlay_relay.enabled
            && !state.overlay_relay.local_host_claimed
            && profiles
                .iter()
                .any(|profile| profile == registry::OVERLAY_EDITOR);
        state.overlays.set_document_relay(document);
        for profile in [
            registry::OVERLAY_EDITOR,
            registry::OVERLAY_CLIPBOARD,
            registry::OVERLAY_A11Y,
            registry::OVERLAY_TYPOGRAPHY,
        ] {
            state
                .config
                .supported_profiles
                .retain(|supported| supported != profile);
            if profiles.iter().any(|supported| supported == profile)
                && (profile != registry::OVERLAY_EDITOR || document)
            {
                state.config.supported_profiles.push(profile.into());
            }
        }
        state.config.supported_profiles.sort();
    }

    pub fn take_overlay_host_requests(&self) -> Vec<super::OverlayHostRequest> {
        lock(&self.state).overlay_relay.queued.drain(..).collect()
    }

    pub fn complete_overlay_host_request(&self, id: u64, response: Result<Vec<u8>, String>) {
        self.try_complete_overlay_host_request(id, response);
    }

    /// Whether an original host request still has a waiter registered.
    pub fn overlay_host_request_pending(&self, id: u64) -> bool {
        lock(&self.state).overlay_relay.pending.contains_key(&id)
    }

    /// Delivers a host reply, returning false when its original waiter has retired
    /// or has already received a reply.
    pub fn try_complete_overlay_host_request(
        &self,
        id: u64,
        response: Result<Vec<u8>, String>,
    ) -> bool {
        let mut state = lock(&self.state);
        if let Some(grant) = state.overlay_relay.clipboard.get_mut(&id) {
            grant.finished = true;
        }
        if let Some(pending) = state.overlay_relay.pending.get_mut(&id) {
            pending.document = None;
            let response = response.and_then(|body| {
                if body.len() > super::overlay_relay::MAX_OVERLAY_HOST_BODY {
                    Err("overlay host reply exceeds transport budget".into())
                } else {
                    Ok(body)
                }
            });
            return pending.reply.try_send(response).is_ok();
        }
        false
    }

    /// Microphones are independent of viewport visibility and presentation-slot projection.
    pub fn microphone_requests(&self) -> Vec<super::MicrophoneRequest> {
        let state = lock(&self.state);
        state
            .tracks
            .iter()
            .filter_map(|(key, track)| {
                let session = state.sessions.get(&key.surface.session)?;
                let surface = state.surfaces.get(&key.surface)?;
                if session.closed || track.microphone.is_none() {
                    return None;
                }
                Some(super::MicrophoneRequest {
                    source: bridge_track_key(*key),
                    generation: track.state.channel_generation.get(),
                    pane: session.pane,
                    title: surface.state.definition.descriptor.title.clone(),
                })
            })
            .collect()
    }

    /// Enqueue without device I/O or waiting on the actor. Empty bytes revoke the current route.
    ///
    /// # Errors
    ///
    /// Returns an error if nonempty bytes do not decode as a microphone packet. A missing or
    /// stale route, or failure to enqueue a packet, returns `Ok(false)`.
    pub fn queue_microphone(
        &self,
        source: SourceKey,
        generation: u64,
        bytes: &[u8],
    ) -> io::Result<bool> {
        let packet = if bytes.is_empty() {
            None
        } else {
            Some((Instant::now(), crate::InputPacket::decode(bytes)?))
        };
        let mut state = lock(&self.state);
        let key = TrackKey {
            surface: SurfaceKey {
                session: source.producer,
                context: source.context,
                surface: source.surface,
            },
            track: source.track,
        };
        let Some(track) = state
            .tracks
            .get_mut(&key)
            .filter(|t| t.state.channel_generation.get() == generation)
        else {
            return Ok(false);
        };
        let Some(endpoint) = &track.microphone else {
            return Ok(false);
        };
        if packet.is_none() {
            // Cancel even when its queue is full, so revocation never waits behind speech.
            track.microphone.take();
            return Ok(true);
        }
        Ok(endpoint.sender.try_send(packet).is_ok())
    }

    /// Revocation on detach is owner-local; remote devices remain alive and supply silence.
    pub fn revoke_microphones(&self) {
        let mut state = lock(&self.state);
        for track in state.tracks.values_mut() {
            track.microphone.take();
        }
        advance_projection(&mut state);
    }

    /// Starts a terminal presenter with a pull queue for media events.
    ///
    /// # Errors
    ///
    /// Returns the configuration, capacity and worker startup errors of
    /// [`Self::start_configured`].
    pub fn start<L: PresenterListener>(listener: L, config: MediaConfig) -> io::Result<Self> {
        Self::start_configured(listener, PresenterConfig::terminal(config), None)
    }

    /// Starts a terminal presenter with the selected media-event delivery mode.
    ///
    /// # Errors
    ///
    /// Returns the configuration, capacity and worker startup errors of
    /// [`Self::start_configured`].
    pub fn start_with_events<L: PresenterListener>(
        listener: L,
        config: MediaConfig,
        events: Option<mpsc::SyncSender<MediaEvent>>,
    ) -> io::Result<Self> {
        Self::start_configured(listener, PresenterConfig::terminal(config), events)
    }

    /// Start a runtime that terminates media locally.
    ///
    /// Accepted records never become bridge deliveries: successful validation is immediately
    /// reusable flow, no [`MediaEvent`] is queued, and no delivery needs retirement. Focused
    /// presenter and bridge tests use this to exercise media flow without hosting a consumer.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid media capacity, unavailable randomness, or failure to
    /// start a presenter worker.
    pub fn start_eventless<L: PresenterListener>(
        listener: L,
        config: MediaConfig,
    ) -> io::Result<Self> {
        Self::start_with_delivery(
            listener,
            PresenterConfig::terminal(config),
            MediaEventDelivery::Eventless,
        )
    }

    /// Starts a presenter with the supplied target policy and media-event destination.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid limits, incompatible negotiated profiles or target
    /// configuration, unavailable randomness, or failure to start the listener or a
    /// maintenance worker.
    pub fn start_configured<L: PresenterListener>(
        listener: L,
        config: PresenterConfig,
        events: Option<mpsc::SyncSender<MediaEvent>>,
    ) -> io::Result<Self> {
        Self::start_with_delivery(
            listener,
            config,
            events.map_or(MediaEventDelivery::Pull, MediaEventDelivery::Push),
        )
    }

    /// Start a configured presenter whose consumer terminates accepted media locally.
    ///
    /// # Errors
    ///
    /// Returns the configuration and runtime startup errors described by
    /// [`Self::start_configured`].
    pub fn start_configured_eventless<L: PresenterListener>(
        listener: L,
        config: PresenterConfig,
    ) -> io::Result<Self> {
        Self::start_with_delivery(listener, config, MediaEventDelivery::Eventless)
    }

    fn start_with_delivery<L: PresenterListener>(
        listener: L,
        mut config: PresenterConfig,
        delivery: MediaEventDelivery,
    ) -> io::Result<Self> {
        let connection_limit = config
            .media
            .max_sources
            .checked_add(CONNECTION_HEADROOM)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "presenter connection capacity overflows usize",
                )
            })?;
        if config.supported_profiles.iter().any(|p| {
            matches!(
                p.as_str(),
                registry::FILE_DROP | registry::FILE_DROP_PATH | registry::FILE_DROP_WITHDRAW
            )
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "terminating file drops require a live relay",
            ));
        }
        if config
            .supported_profiles
            .iter()
            .any(|p| p == registry::TERMINAL_INPUT)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "terminal input requires a live PTY owner",
            ));
        }
        config.supported_profiles.sort();
        config.supported_profiles.dedup();
        if !config.overlay
            && config.supported_profiles.iter().any(|profile| {
                matches!(
                    profile.as_str(),
                    registry::TERMINAL_OVERLAY
                        | registry::VECTOR_SCENE
                        | registry::OVERLAY_INPUT
                        | registry::OVERLAY_TEXT
                        | registry::OVERLAY_EDITOR
                        | registry::OVERLAY_TEXT_LAYOUT
                        | registry::OVERLAY_TYPOGRAPHY
                        | registry::OVERLAY_PAINT
                        | registry::OVERLAY_POINTER
                        | registry::OVERLAY_ENV
                        | registry::OVERLAY_A11Y
                )
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this terminating presenter has no vector overlay renderer or pane input router",
            ));
        }

        if !config
            .supported_profiles
            .iter()
            .any(|profile| profile == registry::CORE_CONTROL)
            || !config
                .supported_profiles
                .iter()
                .any(|profile| profile == config.target.profile_name())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "supported profiles must contain core and the selected target profile",
            ));
        }
        // Pull mode: the runtime owns the queue so a language binding can park a worker on
        // `wait_media_event` without supplying a Rust channel or a callback. The bound is what
        // keeps a stalled reader from growing retention without limit; overflow takes the same
        // recovery path as a busy push consumer.
        let (media_events, events) = match delivery {
            MediaEventDelivery::Push(caller) => (Mutex::new(None), Some(caller)),
            MediaEventDelivery::Pull => {
                let (sender, receiver) = mpsc::sync_channel(MEDIA_EVENT_QUEUE_BOUND);
                (Mutex::new(Some(receiver)), Some(sender))
            }
            MediaEventDelivery::Eventless => (Mutex::new(None), None),
        };
        registry::validate_profile_set(config.supported_profiles.iter().map(String::as_str))
            .map_err(io::Error::other)?;
        config
            .target
            .validate_configuration()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let advertised_endpoint = listener.endpoint();
        let mut presenter = [0_u8; 16];
        getrandom::fill(&mut presenter).map_err(io::Error::other)?;
        let state = Arc::new(Mutex::new(State {
            file_drops: Default::default(),
            maintenance_started: false,
            #[cfg(feature = "vector-audio")]
            audio_drains: HashMap::new(),
            #[cfg(feature = "vector-audio")]
            audio_host: false,
            #[cfg(feature = "vector-audio")]
            native_audio_configured: false,
            #[cfg(feature = "vector-audio")]
            audio_workers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(all(feature = "vector-audio", feature = "testing"))]
            audio_test_device: native_audio::DeviceSelection::Default,
            #[cfg(feature = "vector-video")]
            video_host: false,
            #[cfg(feature = "vector-render")]
            native_charges: Vec::new(),
            #[cfg(any(feature = "vector-video", feature = "vector-audio"))]
            native_media_budget: None,
            #[cfg(feature = "vector-render")]
            native_hidden: HashSet::new(),
            #[cfg(feature = "vector-render")]
            native_visibility: HashMap::new(),
            #[cfg(feature = "vector-render")]
            native_host_generation: 0,
            #[cfg(feature = "vector-render")]
            native_host_alive: std::sync::Weak::new(),
            config,
            input_focus: None,
            presenter: PresenterInstanceId(presenter),
            capabilities: HashMap::new(),
            root_nonces: HashMap::new(),
            leases: HashMap::new(),
            metrics: HashMap::new(),
            targets: HashMap::new(),
            alternate_panes: HashSet::new(),
            sessions: HashMap::new(),
            surfaces: HashMap::new(),
            tracks: HashMap::new(),
            nodes: HashMap::new(),
            transactions: HashMap::new(),
            next_session: 0,
            resources: HashMap::new(),
            next_resource: 0,
            projection_revision: 0,
            projected_sources: HashSet::new(),
            projected_decoder_resets: HashMap::new(),
            deliveries: HashMap::new(),
            idempotency: HashMap::new(),
            idempotency_order: std::collections::VecDeque::new(),
            next_delivery: 0,
            events,
            media_wakeup: None,
            #[cfg(any(test, feature = "testing"))]
            play_commands: Vec::new(),
            connections: 0,
            connection_limit,
            delivery_metrics: DeliveryMetrics::default(),
            overlays: crate::presenter::overlay_host::Overlays::default(),
            overlay_relay: Default::default(),
            overlay_layouts: HashMap::new(),
            released_overlay_layouts: HashSet::new(),
            wait_changed: Arc::new(Condvar::new()),
            parked_waits: 0,
            #[cfg(test)]
            waiting_resumes: 0,
        }));
        let delivery_changed = Arc::new(Condvar::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let service = Self {
            listener_shutdown: listener.shutdown_handle(),
            endpoint: advertised_endpoint,
            state: state.clone(),
            delivery_changed: delivery_changed.clone(),
            shutdown: shutdown.clone(),
            media_events,
        };
        let needs_maintenance = {
            let state = lock(&state);
            state
                .config
                .resource_contract
                .as_ref()
                .is_some_and(|contract| contract.get(Resource::ChildSessionLeases) > 0)
                || state.config.supported_profiles.iter().any(|profile| {
                    matches!(
                        profile.as_str(),
                        registry::DESKTOP_INPUT | registry::OVERLAY_INPUT
                    )
                })
        };
        if needs_maintenance {
            desktop_input::start_maintenance(state.clone(), shutdown.clone())?;
            lock(&state).maintenance_started = true;
        }
        thread::Builder::new()
            .name("vivid-presenter-listener".into())
            .spawn(move || accept_loop(listener, state, delivery_changed, shutdown))?;
        Ok(service)
    }

    pub fn endpoint(&self) -> String {
        self.endpoint.clone()
    }

    /// Counts live connection handlers, including bounded incomplete handshakes.
    ///
    /// After revoking a principal, a worker can wait for its dedicated presenter's
    /// handlers to retire before returning runtime admission capacity.
    pub fn active_connection_count(&self) -> usize {
        lock(&self.state).connections
    }

    /// Counts live transport handlers and native audio device workers.
    ///
    /// Wait for zero after shutdown before releasing a dedicated runtime's
    /// admission permit. Native calls can delay retirement without blocking GUI
    /// or control work; their resource reservation remains charged meanwhile.
    pub fn active_worker_count(&self) -> usize {
        let state = lock(&self.state);
        #[cfg(feature = "vector-audio")]
        let audio = state.audio_workers.load(Ordering::Acquire);
        #[cfg(not(feature = "vector-audio"))]
        let audio = 0;
        state.connections + audio
    }

    /// Stops listener admission and cancels every session owned by this presenter.
    ///
    /// Idempotent. Dedicated-runtime supervisors can wait for
    /// `active_worker_count` to reach zero before releasing admission capacity.
    /// Incomplete handshakes retain their existing bounded deadline.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = &self.listener_shutdown {
            handle.cancel();
        }
        let mut state = lock(&self.state);
        desktop_input::shutdown(&mut state);
        let sessions: Vec<_> = state.sessions.keys().copied().collect();
        for session in sessions {
            cleanup_session(&mut state, session);
        }
        state.capabilities.clear();
        state.leases.clear();
        state.events = None;
        state.wake_waits();
        self.delivery_changed.notify_all();
    }

    pub fn set_media_wakeup(&self, wakeup: Arc<dyn Fn() + Send + Sync>) {
        lock(&self.state).media_wakeup = Some(wakeup);
    }

    /// Take the next media event, waiting up to `timeout` for one to arrive.
    ///
    /// This is the pull-mode counterpart of [`VirtualVivid::set_media_wakeup`]: instead of a
    /// wakeup callback reaching into a host scheduler, a binding parks a worker here and turns
    /// each returned event into work on its own terms. Available only when the runtime was started
    /// without a caller-supplied event channel; in push mode this reports `Unsupported` because
    /// the events are already going to the caller's receiver.
    ///
    /// Returns `Ok(None)` once the runtime has been dropped and the queue is drained, which ends
    /// a caller's event loop. The wait is bounded regardless, so a worker holding a shutdown flag
    /// always regains control.
    ///
    /// # Errors
    ///
    /// Returns `Unsupported` when no pull queue was configured, or an error if its lock was
    /// poisoned. A timeout or drained, disconnected queue returns `Ok(None)`.
    pub fn wait_media_event(&self, timeout: Duration) -> io::Result<Option<MediaEvent>> {
        let receiver = self
            .media_events
            .lock()
            .map_err(|_| io::Error::other("media event queue lock was poisoned"))?;
        let Some(receiver) = receiver.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this runtime has no pull-mode media event queue",
            ));
        };
        match receiver.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    /// Issues a fresh root capability for this pane.
    ///
    /// # Errors
    ///
    /// Returns an error if the operating system cannot generate a fresh secret.
    pub fn issue_pane_capability(&self, pane: PaneId) -> io::Result<String> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        let mut state = lock(&self.state);
        state.capabilities.insert(pane, Secret32::new(bytes));
        if let Some(descriptor) = state.config.target.initial_descriptor() {
            state.targets.insert(
                pane,
                TargetState {
                    generation: 1,
                    descriptor,
                },
            );
        }
        Ok(hex(&bytes))
    }

    /// Retires a pane's Vivid sessions and scenes while preserving its root capability and geometry.
    ///
    /// A process whose terminal was reset can authenticate again with its existing root.
    /// Existing producer connections and delegated leases for this pane are retired atomically.
    pub fn reset_pane_scene(&self, pane: PaneId) {
        let mut state = lock(&self.state);
        retire_pane_sessions(&mut state, pane);
        state.alternate_panes.remove(&pane);
        advance_projection(&mut state);
        self.delivery_changed.notify_all();
    }

    pub fn revoke_pane(&self, pane: PaneId) {
        let mut state = lock(&self.state);
        state.capabilities.remove(&pane);
        retire_pane_sessions(&mut state, pane);
        state.overlays.remove_pane(pane);
        state.metrics.remove(&pane);
        state.targets.remove(&pane);
        state.alternate_panes.remove(&pane);
        advance_projection(&mut state);
        self.delivery_changed.notify_all();
    }

    /// Registers a controller-minted activation verifier for one delegated inner session.
    ///
    /// The activation secret never crosses this API: the controller retains it and the presenter
    /// stores only the protocol verifier carried by `SessionLeaseDefinition`.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid definition, incompatible permitted profiles, lease
    /// capacity exhaustion, or reuse of an identity with different terms or a different pane.
    pub fn issue_lease(
        &self,
        pane: PaneId,
        mut definition: SessionLeaseDefinition,
    ) -> io::Result<GatewayLeaseReady> {
        definition.validate().map_err(io::Error::other)?;
        definition.requested_disconnect_grace_us = match definition.cleanup_policy {
            CleanupPolicy::Immediate => 0,
            CleanupPolicy::SuspendOnUncleanLoss => definition
                .requested_disconnect_grace_us
                .min(MAX_DISCONNECT_GRACE_US),
            // A policy this build does not know keeps no grace: clean up immediately.
            _ => 0,
        };
        let mut state = lock(&self.state);
        if !definition
            .permitted_profiles
            .iter()
            .all(|profile| state.config.supported_profiles.contains(profile))
            || !definition
                .permitted_profiles
                .iter()
                .any(|profile| profile == state.config.target.profile_name())
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "lease profile set is not supported by this presentation target",
            ));
        }
        let ceiling = state
            .config
            .resource_contract
            .clone()
            .unwrap_or_else(|| presenter_contract(&state.config));
        let contract = definition.requested_contract.component_min(&ceiling);
        let key = LeaseKey::host(definition.context_id, definition.lease_id);
        if let Some(existing) = state.leases.get(&key) {
            if existing.pane != pane || existing.definition != definition {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "lease identity is already bound to different terms",
                ));
            }
            return Ok(GatewayLeaseReady::from_entry(existing));
        }
        if state.leases.len() >= MAX_LEASES {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "inner lease capacity is exhausted",
            ));
        }
        if let Some(descriptor) = state.config.target.initial_descriptor() {
            state.targets.entry(pane).or_insert(TargetState {
                generation: 1,
                descriptor,
            });
        }
        let ready = pane_leases::insert(&mut state, key, pane, definition, contract);
        Ok(ready)
    }

    /// Revokes one exact lease and removes only the session and objects owned by it.
    ///
    /// # Errors
    ///
    /// Local revocation is infallible. An absent lease is already revoked.
    pub fn revoke_lease(&self, context_id: u64, lease_id: u64) -> io::Result<()> {
        let mut state = lock(&self.state);
        let key = LeaseKey::host(context_id, lease_id);
        let Some(lease) = state.leases.remove(&key) else {
            return Ok(());
        };
        if let Some(session) = lease.active_session {
            cleanup_session(&mut state, session);
        }
        if !state
            .leases
            .values()
            .any(|candidate| candidate.pane == lease.pane)
        {
            state.targets.remove(&lease.pane);
        }
        advance_projection(&mut state);
        Ok(())
    }

    pub fn update_metrics(&self, pane: PaneId, columns: u16, rows: u16, cell: (u16, u16)) {
        if columns == 0 || rows == 0 || cell.0 == 0 || cell.1 == 0 {
            return;
        }
        let mut state = lock(&self.state);
        if !state.config.target.accepts_anchors() {
            return;
        }
        let generation = state
            .metrics
            .get(&pane)
            .and_then(|metrics| metrics.generation.checked_add(1))
            .unwrap_or(1);
        let metrics = Metrics {
            generation,
            viewport_width: u32::from(columns) * u32::from(cell.0),
            viewport_height: u32::from(rows) * u32::from(cell.1),
            columns: u32::from(columns),
            rows: u32::from(rows),
            cell_width: u32::from(cell.0),
            cell_height: u32::from(cell.1),
        };
        state.metrics.insert(pane, metrics);
        let target = TargetState {
            generation,
            descriptor: target_descriptor(metrics),
        };
        state.targets.insert(pane, target.clone());
        announce_target_change(&mut state, pane, &target, 0x1f);
        // An overlay window lays out against the pane it sits in, so a resize moves its viewport.
        if state.config.overlay
            && let Some(viewport) = overlay_viewport(&metrics)
        {
            for session_id in overlay_sessions_for_pane(&state, pane) {
                state.overlays.set_viewport(session_id, viewport);
                flush_overlay_lane(&mut state, session_id);
            }
        }
    }

    /// Advances one desktop principal's target and announces the new descriptor to its live
    /// session. Generation one is installed when its root capability or lease is issued.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid target, a non-desktop presenter, an unknown pane, or a
    /// target generation that cannot advance.
    pub fn update_desktop_target(
        &self,
        pane: PaneId,
        target: DesktopTarget,
        reason_mask: u64,
    ) -> io::Result<u64> {
        target.validate().map_err(io::Error::other)?;
        let mut state = lock(&self.state);
        if state.config.target.profile_name() != registry::DESKTOP_SURFACE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "desktop target updates require a desktop presenter",
            ));
        }
        if !state.capabilities.contains_key(&pane)
            && !state.leases.values().any(|lease| lease.pane == pane)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "presentation principal is unknown",
            ));
        }
        let generation = state
            .targets
            .get(&pane)
            .and_then(|current| current.generation.checked_add(1))
            .ok_or_else(|| io::Error::other("target generation exhausted"))?;
        let target = TargetState {
            generation,
            descriptor: target.encode(),
        };
        state.targets.insert(pane, target.clone());
        announce_target_change(&mut state, pane, &target, reason_mask);
        Ok(generation)
    }
}

fn announce_target_change(state: &mut State, pane: PaneId, target: &TargetState, reason_mask: u64) {
    bridge_file_drop::retire_target(state, pane);
    let owners: Vec<_> = state
        .sessions
        .iter()
        .filter_map(|(owner, session)| (session.pane == pane).then_some(*owner))
        .collect();
    for owner in owners {
        desktop_input::revoke(state, owner, 4, false);
    }
    for session in state
        .sessions
        .values_mut()
        .filter(|session| session.pane == pane && !session.closed)
    {
        session.target_generation = TargetGeneration::new(target.generation);
        // The descriptor is inline: keys 0..=8 are the target itself, 9 its generation, and
        // 10 the reason mask. A nested producer validates that shape exactly, so a wrapped
        // descriptor leaves it stuck on the generation it read at WELCOME and every scene
        // commit it makes afterwards is rejected as stale.
        let body = Envelope::new(0, target_changed_payload(target, reason_mask)).encode();
        if let Ok(body) = body {
            let _ = session
                .writer
                .write_record(messages::TARGET_CHANGED, 0, &body);
        }
    }
}
impl VirtualVivid {
    /// Sends a best-effort capabilities notification to live sessions.
    ///
    /// # Errors
    ///
    /// Returns an error if the notification cannot be encoded. Delivery to each session is
    /// best effort.
    pub fn notify_capabilities_changed(&self, reason_mask: u64) -> io::Result<u64> {
        let state = lock(&self.state);
        let body = Envelope::new(
            0,
            vec![(0, Value::Unsigned(1)), (1, Value::Unsigned(reason_mask))],
        )
        .encode()?;
        for session in state.sessions.values().filter(|session| !session.closed) {
            let _ = session
                .writer
                .write_record(messages::CAPS_CHANGED, 0, &body);
        }
        Ok(1)
    }

    /// Records the location of a verified terminal anchor in its owning pane.
    ///
    /// # Panics
    ///
    /// Panics if the authenticated session disappears between marker verification and insertion
    /// while the presenter lock is held.
    pub fn observe_marker(
        &self,
        pane: PaneId,
        value: &str,
        row: i32,
        column: usize,
        alternate: bool,
    ) {
        let marker = anchor::parse_marker(value).or_else(|_| anchor::parse_conpty_marker(value));
        let Ok(marker) = marker else {
            return;
        };
        let mut state = lock(&self.state);
        if !state.config.target.accepts_anchors() {
            return;
        }
        let Some((&owner, session)) = state.sessions.iter().find(|(_, session)| {
            !session.closed
                && session.pane == pane
                && session.session_tag == marker.session_tag
                && anchor::verify_marker(&session.anchor_key, &marker)
        }) else {
            return;
        };
        let key = (marker.context_id, marker.anchor_id);
        if marker.context_id != session.root_context {
            return;
        }
        if pane_leases::check_count(&state, owner, Resource::ActiveTerminalAnchors, || {
            session.anchors.len() + usize::from(!session.anchors.contains_key(&key))
        })
        .is_err()
            || pane_leases::check_count(&state, owner, Resource::SeenTerminalAnchorIds, || {
                session.seen_anchors.len() + usize::from(!session.seen_anchors.contains(&key))
            })
            .is_err()
        {
            return;
        }
        let session = state
            .sessions
            .get_mut(&owner)
            .expect("checked original session");
        if session.seen_anchors.len() >= MAX_ACTIVE_ANCHORS && !session.seen_anchors.contains(&key)
        {
            return;
        }
        session.seen_anchors.insert(key);
        session.anchors.insert(
            key,
            TerminalAnchor {
                row,
                column,
                alternate,
            },
        );
        let body = Envelope::new(
            0,
            vec![
                (0, Value::Unsigned(marker.context_id)),
                (1, Value::Unsigned(marker.anchor_id)),
                (
                    2,
                    Value::Unsigned(u64::try_from(column).unwrap_or(u64::MAX)),
                ),
                (3, nonnegative(row)),
                (4, Value::Bool(true)),
                (5, Value::Unsigned(session.target_generation.get())),
            ],
        )
        .encode();
        if let Ok(body) = body {
            let _ = session
                .writer
                .write_record(messages::ANCHOR_READY, marker.anchor_id, &body);
        }
        advance_projection(&mut state);
    }

    pub fn scroll_anchors(&self, pane: PaneId, lines: i32, alternate: bool) {
        let mut state = lock(&self.state);
        if !state.config.target.accepts_anchors() {
            return;
        }
        let mut changed = false;
        for session in state
            .sessions
            .values_mut()
            .filter(|session| session.pane == pane)
        {
            for anchor in session
                .anchors
                .values_mut()
                .filter(|anchor| anchor.alternate == alternate)
            {
                let row = anchor.row.saturating_sub(lines);
                changed |= row != anchor.row;
                anchor.row = row;
            }
        }
        if changed {
            advance_projection(&mut state);
        }
    }

    pub fn clear_anchors(&self, pane: PaneId, alternate: bool) {
        let mut state = lock(&self.state);
        if !state.config.target.accepts_anchors() {
            return;
        }
        let mut changed = false;
        for session in state
            .sessions
            .values_mut()
            .filter(|session| session.pane == pane)
        {
            let removed = session
                .anchors
                .iter()
                .filter_map(|(&key, anchor)| (anchor.alternate == alternate).then_some(key))
                .collect::<Vec<_>>();
            for (context, anchor) in removed {
                session.anchors.remove(&(context, anchor));
                notify_anchor_gone(session, context, anchor);
                changed = true;
            }
        }
        if changed {
            advance_projection(&mut state);
        }
    }

    pub fn set_alternate_screen(&self, pane: PaneId, alternate: bool) {
        let mut state = lock(&self.state);
        let changed = if alternate {
            state.alternate_panes.insert(pane)
        } else {
            state.alternate_panes.remove(&pane)
        };
        if !changed {
            return;
        }
        for session in state
            .sessions
            .values_mut()
            .filter(|session| session.pane == pane)
        {
            session.alternate_screen = alternate;
            if !alternate {
                let removed = session
                    .anchors
                    .iter()
                    .filter_map(|(&key, anchor)| anchor.alternate.then_some(key))
                    .collect::<Vec<_>>();
                for (context, anchor) in removed {
                    session.anchors.remove(&(context, anchor));
                    notify_anchor_gone(session, context, anchor);
                }
            }
        }
        advance_projection(&mut state);
    }

    pub fn pane_for_source(&self, source: SourceKey) -> Option<PaneId> {
        let state = lock(&self.state);
        state
            .sessions
            .get(&source.producer)
            .map(|session| session.pane)
    }

    pub fn revision(&self) -> u64 {
        lock(&self.state).projection_revision
    }

    /// Drain the exact track identities named by accepted PLAY commands.
    ///
    /// This test-support hook intentionally records the command target before linked surface state
    /// is propagated. Snapshot state alone cannot distinguish PLAY(video) from PLAY(audio), while
    /// a real presenter starts the physical audio device only for the latter.
    #[cfg(any(test, feature = "testing"))]
    pub fn take_play_commands(&self) -> Vec<BridgeSourceKey> {
        std::mem::take(&mut lock(&self.state).play_commands)
    }

    pub fn projection_snapshot(&self, panes: &HashSet<PaneId>) -> ProjectionSnapshot {
        self.projection_snapshot_inner(panes, &HashMap::new(), Some(true), None)
    }

    pub fn projection_snapshot_with_viewports(
        &self,
        panes: &HashSet<PaneId>,
        viewport_offsets: &HashMap<PaneId, usize>,
    ) -> ProjectionSnapshot {
        self.projection_snapshot_inner(panes, viewport_offsets, Some(true), None)
    }

    /// Build a projection without exposing newly visible timed sources to their workers.
    ///
    /// A relay uses this form while it submits the snapshot to a physical presenter. It must call
    /// [`Self::activate_bridge_projection`] only after that presenter acknowledges the exact
    /// snapshot. Sources removed by the snapshot are parked immediately.
    /// The retained pixels for one pane, ordered back to front, without moving any state.
    ///
    /// Deliberately not a projection snapshot: preparing one parks falling edges and publishes
    /// rising ones on the acknowledgement, so an observation taken that way would move the
    /// projection it is observing. A capture is `observe`-class and must not.
    ///
    /// A layer appears only when the gateway already holds its pixels. A track that has sent
    /// nothing, or whose delta chain broke and is awaiting recovery, is skipped rather than
    /// reported as a blank layer.
    pub fn capture_pane(&self, pane: PaneId, viewport_offset: usize) -> PaneCapture {
        let state = lock(&self.state);
        let mut layers = Vec::new();
        let mut skipped = Vec::new();
        for (key, entry) in &state.nodes {
            if entry.pane != pane {
                continue;
            }
            let surface = SurfaceKey {
                session: key.session,
                context: entry.node.surface_context_id,
                surface: entry.node.surface_id,
            };
            let Some(track_key) = selected_visual_track(&state, surface) else {
                continue;
            };
            let Some(session) = state.sessions.get(&key.session) else {
                continue;
            };
            let Some(config) = projected_node_config(
                &entry.node,
                bridge_track_key(track_key),
                session,
                viewport_offset,
                state.config.target.profile_name(),
                state.config.target.extent(),
            ) else {
                continue;
            };
            let Some(track) = state.tracks.get(&track_key) else {
                continue;
            };
            let source = bridge_track_key(track_key);
            let node_id = entry.node.node_id;
            if !config.node.visible {
                skipped.push(SkippedSource {
                    source,
                    node_id,
                    reason: SkipReason::NodeHidden,
                });
                continue;
            }
            let content = if let Some(raster) = track.retained_raster.clone() {
                CaptureContent::Raster(raster)
            } else if let Some(encoded) = track.retained.clone() {
                CaptureContent::EncodedImage(encoded)
            } else {
                // Say why nothing was contributed. A silently blank capture reads as a bug in the
                // caller's own request, and the two reasons want completely different responses:
                // encoded video is never going to appear here, while a track awaiting recovery
                // will as soon as its keyframe lands.
                skipped.push(SkippedSource {
                    source,
                    node_id,
                    reason: match track.configuration.kind {
                        KindConfiguration::Video(_) => SkipReason::UndecodedVideo,
                        _ => SkipReason::NoRetainedPixels,
                    },
                });
                continue;
            };
            layers.push(CaptureLayer {
                source,
                node_id,
                z_index: config.node.z_index,
                x: config.node.x,
                y: config.node.y,
                width: config.node.width,
                height: config.node.height,
                clip: config.clip,
                content,
            });
        }
        // Back to front, with the node id breaking a tie so a capture is reproducible.
        layers.sort_by_key(|layer| (layer.z_index, layer.node_id));
        skipped.sort_by_key(|entry| entry.node_id);
        PaneCapture { layers, skipped }
    }

    /// What media a pane carries, without its pixels.
    ///
    /// The cheap half of [`Self::capture_pane`], for answering "which pane is the browser, and can
    /// I capture it" across a whole session in one call rather than one round trip per pane.
    pub fn pane_media_summary(&self, pane: PaneId) -> PaneMediaSummary {
        let state = lock(&self.state);
        let mut surfaces = Vec::new();
        let mut tracks = Vec::new();
        for (key, surface) in &state.surfaces {
            if state
                .sessions
                .get(&key.session)
                .is_none_or(|session| session.pane != pane)
            {
                continue;
            }
            let title = surface.state.definition.descriptor.title.clone();
            if !title.is_empty() && !surfaces.contains(&title) {
                surfaces.push(title);
            }
        }
        for (key, track) in &state.tracks {
            if state
                .sessions
                .get(&key.surface.session)
                .is_none_or(|session| session.pane != pane)
            {
                continue;
            }
            let (kind, visual) = match track.configuration.kind {
                KindConfiguration::Raster(_) => ("raster", true),
                KindConfiguration::EncodedImage(_) => ("image", true),
                KindConfiguration::Video(_) => ("video", true),
                KindConfiguration::Audio(_) => ("audio", false),
                KindConfiguration::VectorScene(_) => ("vector", false),
                _ => continue,
            };
            tracks.push(PaneTrackSummary {
                source: bridge_track_key(*key),
                kind,
                // Capturable means the pixels are in hand right now, which is a stronger claim
                // than the track being visual: video never is, and a raster awaiting recovery
                // is not yet.
                capturable: visual && (track.retained_raster.is_some() || track.retained.is_some()),
            });
        }
        tracks.sort_by_key(|track| (track.source.surface, track.source.track));
        PaneMediaSummary { surfaces, tracks }
    }

    pub fn prepare_projection_snapshot_with_viewports(
        &self,
        panes: &HashSet<PaneId>,
        viewport_offsets: &HashMap<PaneId, usize>,
    ) -> ProjectionSnapshot {
        self.projection_snapshot_inner(panes, viewport_offsets, Some(false), None)
    }

    /// Read scene and retained content without changing playback visibility or ingress flow.
    /// Additional visual subscribers must not become authorities for the timed projection.
    pub fn inspect_projection_snapshot_with_viewports(
        &self,
        panes: &HashSet<PaneId>,
        viewport_offsets: &HashMap<PaneId, usize>,
    ) -> ProjectionSnapshot {
        self.projection_snapshot_inner(panes, viewport_offsets, None, None)
    }

    fn projection_snapshot_inner(
        &self,
        panes: &HashSet<PaneId>,
        viewport_offsets: &HashMap<PaneId, usize>,
        activation: Option<bool>,
        recovery: Option<(&HashSet<SourceKey>, &mut bridge_recovery::Scopes)>,
    ) -> ProjectionSnapshot {
        let mut state = lock(&self.state);
        let sessions = state
            .sessions
            .iter()
            .filter_map(|(id, session)| panes.contains(&session.pane).then_some(*id))
            .collect::<HashSet<_>>();
        // Creation order is part of window stacking. Re-originating a hash-map
        // iteration can reverse overlapping windows after an outer replacement.
        let stacking = state
            .overlays
            .stacked_windows()
            .enumerate()
            .map(|(rank, window)| {
                let context = window.identity.context();
                (
                    SurfaceKey {
                        session: context.session().session_id(),
                        context: context.context_id(),
                        surface: window.identity.surface_id(),
                    },
                    rank,
                )
            })
            .collect::<HashMap<_, _>>();
        let mut surfaces = state
            .surfaces
            .iter()
            .filter(|(key, _)| sessions.contains(&key.session))
            .map(|(key, surface)| {
                let overlay_window = super::overlay_host::owner(key.session)
                    .context(key.context)
                    .ok()
                    .and_then(|context| context.surface(key.surface).ok())
                    .and_then(|identity| state.overlays.window(identity))
                    .map(|window| SnapshotOverlayWindow {
                        parent: window.options.parent.map(|parent| BridgeSurfaceKey {
                            producer: parent.context().session().session_id(),
                            context: parent.context().context_id(),
                            surface: parent.surface_id(),
                        }),
                        min_width: window.options.min_width.get().round() as i64,
                        min_height: window.options.min_height.get().round() as i64,
                        generation: window.generation,
                        revision: window.revision,
                        x: window.options.bounds.origin.x.get().round() as i64,
                        y: window.options.bounds.origin.y.get().round() as i64,
                        width: window.options.bounds.width.get().round() as i64,
                        height: window.options.bounds.height.get().round() as i64,
                        mode: window.options.mode.wire_value(),
                        visible: window.options.visible,
                    });
                SnapshotSurface {
                    overlay_layouts: state.overlay_layouts.get(key).cloned().unwrap_or_default(),
                    overlay_window,
                    producer: key.session,
                    pane: state
                        .sessions
                        .get(&key.session)
                        .map_or(0, |session| session.pane),
                    context: key.context,
                    surface: key.surface,
                    logical_width: surface.state.definition.logical_width,
                    logical_height: surface.state.definition.logical_height,
                    capture_policy: surface.state.definition.policy,
                    semantic_descriptor: semantic_descriptor(&surface.state.definition.descriptor),
                }
            })
            .collect::<Vec<_>>();
        // Ordinary surfaces keep a deterministic identity order. Overlay windows
        // retain the complete pane stack, including temporarily hidden entries.
        surfaces.sort_by_key(|surface| {
            let rank = stacking.get(&SurfaceKey {
                session: surface.producer,
                context: surface.context,
                surface: surface.surface,
            });
            (
                rank.is_some(),
                rank.copied().unwrap_or_default(),
                surface.producer,
                surface.context,
                surface.surface,
            )
        });
        let sources =
            state
                .tracks
                .iter()
                .filter(|(key, track)| {
                    sessions.contains(&key.surface.session)
                        && !track.state.lost
                        && track.configuration.direction != crate::TrackDirection::Uplink
                })
                .filter_map(|(key, track)| {
                    Some(SnapshotSource {
                        key: bridge_track_key(*key),
                        descriptor: source_descriptor(&state.tracks, *key, track)?,
                        decoder_reset_serial: track.decoder_reset_serial,
                        live: track.configuration.mode == TrackMode::Live,
                        active: state.surfaces.get(&key.surface).is_some_and(|surface| {
                            surface
                                .active_slots
                                .values()
                                .any(|track_id| *track_id == key.track)
                        }),
                        audio_gain: (matches!(
                            track.configuration.kind,
                            KindConfiguration::Audio(_)
                        ) && state.sessions.get(&key.surface.session).is_some_and(
                            |session| session.accepted_profiles.contains(registry::AUDIO_GAIN),
                        ))
                        .then_some(track.audio_gain),
                        retained: track.retained.clone(),
                        retained_raster: track.retained_raster.clone(),
                        retained_vector: track.retained_vector.snapshot(),
                        first_visible_presented: track.outer_presented,
                        playing: track.playing,
                        play_request: track.play_request,
                        eos_epoch: track.eos_epoch,
                        last_inner_record_sequence: track.last_record_sequence,
                        causation_id: track.causation_id,
                        capture_policy: state
                            .surfaces
                            .get(&key.surface)
                            .map_or(0, |surface| surface.state.definition.policy),
                        semantic_descriptor: state.surfaces.get(&key.surface).map(|surface| {
                            semantic_descriptor(&surface.state.definition.descriptor)
                        }),
                        raster_delta_operation_limit: match &track.configuration.kind {
                            KindConfiguration::Raster(config) if config.delta_enabled => {
                                Some(u32::from(config.maximum_delta_operations))
                            }
                            _ => None,
                        },
                    })
                })
                .collect::<Vec<_>>();
        let recovery_retired = recovery.is_some_and(|(selected, scopes)| {
            bridge_recovery::retire(&mut state, &sources, selected, scopes)
        });
        let mut nodes = Vec::new();
        for (key, entry) in &state.nodes {
            if !sessions.contains(&key.session) {
                continue;
            }
            let surface = SurfaceKey {
                session: key.session,
                context: entry.node.surface_context_id,
                surface: entry.node.surface_id,
            };
            let Some(track_key) = selected_visual_track(&state, surface) else {
                continue;
            };
            let Some(session) = state.sessions.get(&key.session) else {
                continue;
            };
            let Some(config) = projected_node_config(
                &entry.node,
                bridge_track_key(track_key),
                session,
                *viewport_offsets.get(&entry.pane).unwrap_or(&0),
                state.config.target.profile_name(),
                state.config.target.extent(),
            ) else {
                continue;
            };
            nodes.push(SceneNode {
                producer: key.session,
                pane: entry.pane,
                config,
            });
        }
        let live_nodes = state
            .nodes
            .keys()
            .map(|key| (key.session, key.node))
            .collect::<Vec<_>>();
        let Some(activate_immediately) = activation else {
            return ProjectionSnapshot {
                revision: state.projection_revision,
                surfaces,
                sources,
                nodes,
                live_nodes,
                videos_needing_keyframes: Vec::new(),
            };
        };
        let projected_sources = sources
            .iter()
            .map(|source| source.key)
            .collect::<HashSet<_>>();
        let timed_surfaces = state
            .tracks
            .iter()
            .filter(|(_, track)| track.configuration.mode == TrackMode::Timed)
            .map(|(key, _)| key.surface)
            .collect::<HashSet<_>>();
        for surface in timed_surfaces {
            let visible = projected_sources
                .iter()
                .any(|source| inner_track_key(*source).surface == surface);
            set_playback_hold(
                &mut state,
                surface,
                !visible,
                vivid_protocol::timed::HOLD_NOT_VISIBLE,
            );
        }
        let projected_decoder_resets = sources
            .iter()
            .map(|source| (source.key, source.decoder_reset_serial))
            .collect::<HashMap<_, _>>();
        let hidden_sources = state
            .projected_sources
            .difference(&projected_sources)
            .copied()
            .collect::<Vec<_>>();
        let hidden_tracks = hidden_sources
            .iter()
            .copied()
            .map(inner_track_key)
            .collect::<HashSet<_>>();
        for source in &hidden_sources {
            retire_held_decoder(&mut state, inner_track_key(*source));
            let Some(track) = state.tracks.get_mut(&inner_track_key(*source)) else {
                continue;
            };
            if track.configuration.mode == TrackMode::Timed
                && matches!(track.configuration.kind, KindConfiguration::Video(_))
            {
                // A hidden tab removes its outer decoder just like a detached foreground client.
                // Re-arm recovery before allowing the source into a later projection so no
                // inter-frame packet can become the first input to the replacement decoder.
                track.recovery_pending = true;
                track.recovery_requested = false;
                track.recovery_minimum_epoch = track.state.media_epoch;
                track.discard_blocked_for_recovery = false;
                track.gate_linked_audio_for_recovery = true;
            }
        }
        // Media events already admitted for a source can still be sitting in the session actor's
        // dedicated queue when the tab falls out of projection. Retire their delivery identities
        // now; otherwise their event shells can be forwarded after re-apply and splice old-epoch
        // packets behind the replacement keyframe.
        let stale_deliveries = state
            .deliveries
            .iter()
            .filter_map(|(delivery_id, delivery)| {
                hidden_tracks
                    .contains(&delivery.track)
                    .then_some(*delivery_id)
            })
            .collect::<Vec<_>>();
        for delivery_id in &stale_deliveries {
            if let Some(delivery) = state.deliveries.remove(delivery_id) {
                release_delivery_allowance(&mut state, &delivery);
            }
        }
        if activate_immediately {
            state.projected_sources = projected_sources;
            state.projected_decoder_resets = projected_decoder_resets;
        } else {
            // Falling edges are immediate: once a tab is hidden, no later timed packet may enter
            // the outer bridge being torn down. A decoder-reset serial change is also a falling
            // edge even though the source key stays stable: the old acknowledgement must not
            // release packets belonging to the replacement decoder. Rising edges wait for the
            // exact applied ack.
            state
                .projected_sources
                .retain(|source| projected_sources.contains(source));
            state
                .projected_decoder_resets
                .retain(|source, _| projected_sources.contains(source));
        }
        let videos_needing_keyframes = state
            .tracks
            .iter()
            .filter_map(|(key, track)| {
                (sessions.contains(&key.surface.session)
                    && track.recovery_pending
                    && (track.recovery_requested
                        || track.gate_linked_audio_for_recovery
                        || track.outer_presented)
                    && matches!(track.configuration.kind, KindConfiguration::Video(_)))
                .then_some(bridge_track_key(*key))
            })
            .collect::<Vec<_>>();
        let snapshot = ProjectionSnapshot {
            revision: state.projection_revision,
            surfaces,
            sources,
            nodes,
            live_nodes,
            videos_needing_keyframes,
        };
        drop(state);
        if activate_immediately || recovery_retired || !stale_deliveries.is_empty() {
            self.delivery_changed.notify_all();
        }
        snapshot
    }

    /// Publish the exact source set acknowledged by the foreground physical presenter.
    pub fn activate_bridge_projection(&self, sources: &HashSet<SourceKey>) {
        let mut state = lock(&self.state);
        state.projected_decoder_resets = sources
            .iter()
            .filter_map(|source| {
                state
                    .tracks
                    .get(&inner_track_key(*source))
                    .map(|track| (*source, track.decoder_reset_serial))
            })
            .collect();
        state.projected_sources = sources.clone();
        drop(state);
        self.delivery_changed.notify_all();
    }

    /// Publish a bridge snapshot with the decoder generations it actually acknowledged.
    ///
    /// Unlike [`Self::activate_bridge_projection`], this accepts historical serials. That matters
    /// when several snapshots are in flight: applying an older snapshot must not wake a worker
    /// whose source key is unchanged but whose seek generation is newer.
    pub fn activate_bridge_projection_at_resets(&self, sources: &HashMap<SourceKey, u64>) {
        let mut state = lock(&self.state);
        state.projected_sources = sources.keys().copied().collect();
        state.projected_decoder_resets = sources.clone();
        drop(state);
        self.delivery_changed.notify_all();
    }

    pub fn deactivate_bridge(&self) {
        let mut state = lock(&self.state);
        let surfaces = state
            .tracks
            .iter()
            .filter(|(_, track)| track.configuration.mode == TrackMode::Timed)
            .map(|(key, _)| key.surface)
            .collect::<HashSet<_>>();
        for surface in surfaces {
            set_playback_hold(
                &mut state,
                surface,
                true,
                vivid_protocol::timed::HOLD_DETACHED,
            );
        }
        let retiring = state.projected_sources.iter().copied().collect::<Vec<_>>();
        for source in retiring {
            retire_held_decoder(&mut state, inner_track_key(source));
        }
        state.projected_sources.clear();
        state.projected_decoder_resets.clear();
        for track in state.tracks.values_mut() {
            if matches!(track.configuration.kind, KindConfiguration::Video(_))
                && track.configuration.mode == TrackMode::Timed
            {
                track.recovery_pending = true;
                // A later foreground presenter owns a fresh decoder. Re-arm producer recovery for
                // that handoff instead of damping its first NEED_KEYFRAME against the request
                // state owned by the presenter that just detached.
                track.recovery_requested = false;
                track.recovery_minimum_epoch = track.state.media_epoch;
                track.discard_blocked_for_recovery = false;
                track.gate_linked_audio_for_recovery = true;
            }
        }
        let deliveries = std::mem::take(&mut state.deliveries);
        for delivery in deliveries.values() {
            release_delivery_allowance(&mut state, delivery);
        }
        drop(state);
        // Wake both ordinary delivery waiters and timed channel workers observing the projection.
        // The latter will remain parked until a new foreground projection includes their source.
        self.delivery_changed.notify_all();
    }

    pub fn complete_bridge_delivery(&self, delivery_id: u64, delivered: bool) -> bool {
        let mut state = lock(&self.state);
        let Some(delivery) = state.deliveries.remove(&delivery_id) else {
            return false;
        };
        let mut resync = !delivered;
        let mut recovery_completed = false;
        release_delivery_allowance(&mut state, &delivery);
        if state
            .tracks
            .get(&delivery.track)
            .is_none_or(|track| track.state.channel_generation != delivery.channel_generation)
        {
            return false;
        }
        let delivered = delivered
            && state
                .surfaces
                .get(&delivery.track.surface)
                .is_some_and(|surface| surface.state.generation == delivery.surface_generation);
        if let Some(track) = state.tracks.get_mut(&delivery.track) {
            if delivered {
                let first_outer_delivery = !track.outer_presented;
                track.outer_presented = true;
                track.state.milestones |= MILESTONE_PRESENTED;
                if first_outer_delivery {
                    // The initial one-record grant proves that this exact source can traverse the
                    // bridge. Open its bounded rolling window once; subsequent completions return
                    // only the record they retired. Reopening the whole window after every
                    // completion makes cumulative flow credit grow by ROLLING_FLOW_RECORDS - 1
                    // per packet and eventually overruns the foreground client's bounded queue.
                    grant_rolling_flow(delivery.track, track);
                }
                if delivery.random_access && track.recovery_pending {
                    // A keyframe has recovered the nested path only after the foreground bridge
                    // confirms that it reached the outer track. Clearing this at inner ingest
                    // lets a delayed recovery request overtake the delivery acknowledgement and
                    // incorrectly send Vivi back into recovery after its good keyframe.
                    track.recovery_pending = false;
                    track.recovery_requested = false;
                    track.recovery_minimum_epoch = track.state.media_epoch;
                    track.discard_blocked_for_recovery = false;
                    track.gate_linked_audio_for_recovery = false;
                    recovery_completed = true;
                }
            } else {
                track.resume_flush_serial = None;
                if !track.recovery_pending || delivery.random_access {
                    // The failed packet starts a new recovery episode, while a failed random-access
                    // packet means the previously requested recovery was not usable.
                    track.recovery_requested = false;
                    track.discard_blocked_for_recovery = false;
                }
                track.recovery_pending = true;
                resync = true;
                if matches!(track.configuration.kind, KindConfiguration::Video(_))
                    && delivery.random_access
                {
                    // Only a replacement keyframe that failed to reach the outer leaves the outer
                    // decoder with nothing to resume on, which is the state linked audio must not
                    // run ahead of. Re-arming on a failed inter frame instead parks audio behind a
                    // keyframe the gateway has already accepted and handed to the bridge, and the
                    // bridge publishes the replacement PLAY that would drain it only once linked
                    // audio has submitted its own pre-roll.
                    track.gate_linked_audio_for_recovery = true;
                }
            }
        }
        state.wake_waits();
        let wakeup = recovery_completed
            .then(|| {
                advance_projection(&mut state);
                state.media_wakeup.clone()
            })
            .flatten();
        drop(state);
        self.delivery_changed.notify_all();
        if let Some(wakeup) = wakeup {
            // Publish the falling edge of videos_needing_keyframes so the bridge can arm a later,
            // genuinely new recovery episode.
            wakeup();
        }
        resync
    }

    /// Release a delivery superseded by a newer outer attachment generation.
    ///
    /// This returns its bounded ingress allowance without claiming that the old packet was
    /// presented and without turning an intentional recovery discard into a new source loss.
    pub fn release_bridge_delivery(&self, delivery_id: u64) -> bool {
        let mut state = lock(&self.state);
        let Some(delivery) = state.deliveries.remove(&delivery_id) else {
            return false;
        };
        release_delivery_allowance(&mut state, &delivery);
        drop(state);
        self.delivery_changed.notify_all();
        true
    }

    /// Whether an actor-queued event still owns the exact live bridge delivery it names.
    pub fn bridge_delivery_is_pending(&self, delivery_id: u64, source: SourceKey) -> bool {
        let state = lock(&self.state);
        state.deliveries.get(&delivery_id).is_some_and(|delivery| {
            delivery.track == inner_track_key(source)
                && state.tracks.get(&delivery.track).is_some_and(|track| {
                    track.state.channel_generation == delivery.channel_generation
                })
                && state
                    .surfaces
                    .get(&delivery.track.surface)
                    .is_some_and(|surface| surface.state.generation == delivery.surface_generation)
        })
    }

    pub fn complete_retained_hydration(&self, source: SourceKey) {
        let mut state = lock(&self.state);
        let key = inner_track_key(source);
        let surface_generation = state
            .surfaces
            .get(&key.surface)
            .map(|surface| surface.state.generation);
        if let Some(track) = state.tracks.get_mut(&key).filter(|track| {
            track.accepted_surface_generation
                == surface_generation.map(|generation| (generation, track.state.channel_generation))
        }) {
            track.outer_presented = true;
            track.state.milestones |= MILESTONE_PRESENTED;
            state.wake_waits();
        }
    }

    pub fn request_keyframe(
        &self,
        source: SourceKey,
        minimum_epoch: Option<u32>,
        reason: u64,
    ) -> KeyframeRequestOutcome {
        let mut state = lock(&self.state);
        let key = inner_track_key(source);
        let hold = state
            .surfaces
            .get(&key.surface)
            .and_then(|surface| surface.hold.clone());
        let recovery_inflight = state
            .deliveries
            .values()
            .any(|delivery| delivery.track == key && delivery.random_access);
        let Some(track) = state.tracks.get_mut(&key) else {
            return KeyframeRequestOutcome::Ignored;
        };
        if !matches!(track.configuration.kind, KindConfiguration::Video(_)) {
            return KeyframeRequestOutcome::Ignored;
        }
        if track.recovery_pending && (track.recovery_requested || recovery_inflight) {
            return KeyframeRequestOutcome::Damped;
        }
        // A fresh foreground can send its snapshot's recovery hint after the producer
        // has already observed the release and flushed. Incrementing the epoch here would
        // reject the very keyframe the producer is priming for this hold serial.
        if track.recovery_pending
            && reason == KEYFRAME_REASON_TRANSPORT_LOSS
            && minimum_epoch.is_none()
            && hold.as_ref().is_some_and(|hold| {
                !hold.held
                    && hold.recovery_required
                    && track.resume_flush_serial == Some(hold.serial)
            })
        {
            return KeyframeRequestOutcome::Damped;
        }
        track.recovery_pending = true;
        let replacement_handoff =
            track.gate_linked_audio_for_recovery || track.playing || track.outer_presented;
        let requested_epoch = if reason == KEYFRAME_REASON_TRANSPORT_LOSS {
            minimum_epoch.unwrap_or(0).max(if replacement_handoff {
                track.state.media_epoch.saturating_add(1)
            } else {
                track.state.media_epoch
            })
        } else {
            minimum_epoch
                .unwrap_or(0)
                .max(track.state.media_epoch.saturating_add(1))
        };
        let delivered = if let Some(hold) = hold.filter(|hold| !hold.held && hold.recovery_required)
        {
            let mut payload = vivid_protocol::track::need_keyframe_payload(
                track_address(key, track),
                requested_epoch,
                vivid_protocol::timed::PRESENTATION_RESUMED,
            );
            if let Some(position) = hold.position {
                payload.push((7, signed(position.pts_us)));
            }
            payload.push((8, Value::Unsigned(hold.serial)));
            Envelope::new(0, payload).encode().ok().is_some_and(|body| {
                track.channel_writer.as_ref().is_some_and(|writer| {
                    writer
                        .write_record(messages::NEED_KEYFRAME, key.track, &body)
                        .is_ok()
                })
            })
        } else {
            send_need_keyframe(key, track, requested_epoch, reason)
        };
        if !delivered {
            return KeyframeRequestOutcome::Ignored;
        }
        track.recovery_requested = true;
        track.recovery_minimum_epoch = requested_epoch;
        // The channel event is observed only after an already-blocked media send returns. Do not
        // let that pre-request record masquerade as the requested recovery keyframe.
        track.discard_blocked_for_recovery = track.projection_blocked;
        if replacement_handoff {
            track.gate_linked_audio_for_recovery = true;
        }
        KeyframeRequestOutcome::Forwarded
    }

    pub fn request_full_frames(&self, sources: &[SourceKey], _reason: u64) {
        let mut state = lock(&self.state);
        for source in sources {
            let key = inner_track_key(*source);
            let Some(track) = state.tracks.get_mut(&key) else {
                continue;
            };
            if matches!(track.configuration.kind, KindConfiguration::Raster(_)) {
                track.recovery_pending = true;
                send_need_full_frame(key, track);
            }
        }
    }

    pub fn reject_incompatible_playback(&self, source: SourceKey, decoder_reset_serial: u64) {
        let mut state = lock(&self.state);
        let key = inner_track_key(source);
        let Some(track) = state.tracks.get_mut(&key) else {
            return;
        };
        if track.decoder_reset_serial != decoder_reset_serial || track.state.lost {
            return;
        }
        if track.state.lose().is_err() {
            return;
        }
        if let Some(writer) = track.channel_writer.take() {
            writer.close();
        }
        let revision = track.state.revision.get();
        let body = Envelope::new(0, vec![
            (0, Value::Unsigned(key.surface.context)), (1, Value::Unsigned(key.surface.surface)),
            (2, Value::Unsigned(key.track)), (3, Value::Unsigned(messages::ERROR_UNSUPPORTED_PROFILE)),
            (4, Value::Unsigned(revision)), (5, Value::Map(vec![])),
            (6, Value::Text("downstream presenter does not support timed-media-sync-v1; synchronized playback cannot be downgraded".into())),
        ]).encode();
        if let Ok(body) = body
            && let Some(session) = state.sessions.get(&key.surface.session)
        {
            let _ = session
                .writer
                .write_record(messages::TRACK_LOST, key.track, &body);
        }
        retire_track_deliveries(&mut state, key);
        advance_projection(&mut state);
        state.wake_waits();
    }

    pub fn apply_downstream_hold(&self, source: SourceKey, observed: super::BridgeHoldSnapshot) {
        let mut state = lock(&self.state);
        let key = inner_track_key(source);
        let Some(track) = state.tracks.get(&key) else {
            return;
        };
        if track.decoder_reset_serial != observed.decoder_reset_serial {
            return;
        }
        let position = observed.position_pts_us.map(|pts_us| crate::HeldPosition {
            track_id: key.track,
            channel_generation: track.state.channel_generation.get(),
            epoch: track.state.media_epoch,
            pts_us,
            estimated: observed.estimated,
        });
        set_playback_hold(
            &mut state,
            key.surface,
            observed.held,
            vivid_protocol::timed::HOLD_DOWNSTREAM,
        );
        if let Some(position) = position
            && let Some(hold) = state
                .surfaces
                .get_mut(&key.surface)
                .and_then(|surface| surface.hold.as_mut())
            && hold.position != Some(position)
            && let Some(serial) = hold.serial.checked_add(1)
        {
            hold.position = Some(position);
            hold.serial = serial;
            if let Ok(payload) = hold.payload()
                && let Ok(body) = Envelope::new(0, payload).encode()
                && let Some(session) = state.sessions.get(&key.surface.session)
            {
                let _ = session.writer.write_record(
                    messages::PLAYBACK_HOLD,
                    key.surface.surface,
                    &body,
                );
            }
        }
    }

    pub fn apply_outer_position(&self, source: SourceKey, position: super::BridgePositionSnapshot) {
        let mut state = lock(&self.state);
        let held = state
            .surfaces
            .get(&inner_track_key(source).surface)
            .and_then(|surface| surface.hold.as_ref())
            .is_some_and(|hold| hold.held);
        let Some(track) = state.tracks.get_mut(&inner_track_key(source)) else {
            return;
        };
        let frozen_reply = held
            && position.state == 3
            && track.hold_pause_decoder == Some(position.decoder_reset_serial);
        if (!frozen_reply && position.decoder_reset_serial != track.decoder_reset_serial)
            || position.playing != track.playing
            || position.start_pts_us != track.play_request.start_pts_us
            || position.state > 5
        {
            return;
        }
        if frozen_reply {
            track.hold_pause_decoder = None;
        }
        track.outer_position = Some(position);
        if position.state == 2 {
            track.state.milestones |= MILESTONE_CLOCK_STARTED;
        }
        let clock_generation = track.state.channel_generation.get();
        let clock_epoch = track.state.media_epoch;
        let resume_serial = track.play_request.hold_serial;
        let key = inner_track_key(source).surface;
        state.wake_waits();
        if position.state == 2
            && let Some(hold) = state
                .surfaces
                .get_mut(&key)
                .and_then(|surface| surface.hold.as_mut())
            && !hold.held
            && hold.recovery_required
            && resume_serial == Some(hold.serial)
            && let Some(serial) = hold.serial.checked_add(1)
        {
            hold.serial = serial;
            hold.recovery_required = false;
            hold.position = position.clock_pts_us.map(|pts_us| crate::HeldPosition {
                track_id: source.track,
                channel_generation: clock_generation,
                epoch: clock_epoch,
                pts_us,
                estimated: false,
            });
            if let Ok(payload) = hold.payload()
                && let Ok(body) = Envelope::new(0, payload).encode()
                && let Some(session) = state.sessions.get(&key.session)
            {
                let _ = session
                    .writer
                    .write_record(messages::PLAYBACK_HOLD, key.surface, &body);
            }
        }
        if frozen_reply
            && let Some(pts_us) = position.clock_pts_us
            && let Some(hold) = state
                .surfaces
                .get_mut(&key)
                .and_then(|surface| surface.hold.as_mut())
            && hold.held
            && let Some(serial) = hold.serial.checked_add(1)
        {
            hold.serial = serial;
            hold.position = Some(crate::HeldPosition {
                track_id: source.track,
                channel_generation: clock_generation,
                epoch: clock_epoch,
                pts_us,
                estimated: false,
            });
            let payload = hold.payload();
            if let Ok(payload) = payload
                && let Ok(body) = Envelope::new(0, payload).encode()
                && let Some(session) = state.sessions.get(&key.session)
            {
                let _ = session
                    .writer
                    .write_record(messages::PLAYBACK_HOLD, key.surface, &body);
            }
        }
    }

    pub fn apply_outer_playback(
        &self,
        source: SourceKey,
        decoder_reset_serial: u64,
        state_value: u64,
        eos_state: u64,
    ) {
        let mut state = lock(&self.state);
        let key = inner_track_key(source);
        if let Some(track) = state.tracks.get_mut(&key) {
            if track.decoder_reset_serial != decoder_reset_serial {
                return;
            }
            if state_value == 2 {
                track.state.milestones |= MILESTONE_CLOCK_STARTED;
            }
            if eos_state >= 1 {
                track.state.milestones |= MILESTONE_EOS_ACCEPTED;
            }
            if eos_state >= 2 {
                track.state.milestones |= MILESTONE_BUFFERED_ENDED;
            }
            state.wake_waits();
        }
    }

    pub fn pane_status(
        &self,
        pane: PaneId,
        outer: OuterMediaProjection<'_>,
        relay: RelayMetrics,
    ) -> PaneMediaStatus {
        let state = lock(&self.state);
        let sessions = state
            .sessions
            .iter()
            .filter_map(|(id, session)| (session.pane == pane).then_some(*id))
            .collect::<HashSet<_>>();
        let mut surfaces = state
            .surfaces
            .iter()
            .filter(|(key, _)| sessions.contains(&key.session))
            .map(|(key, surface)| {
                let descriptor = &surface.state.definition.descriptor;
                let mut active_slots = surface
                    .active_slots
                    .iter()
                    .map(|(slot, track)| (*slot, *track))
                    .collect::<Vec<_>>();
                active_slots.sort_unstable();
                PaneMediaSurfaceStatus {
                    producer_id: key.session,
                    context_id: key.context,
                    surface_id: key.surface,
                    lifecycle: "live".into(),
                    surface_revision: surface.state.revision.get(),
                    surface_generation: surface.state.generation.get(),
                    visible: state.projected_sources.iter().any(|track| {
                        track.producer == key.session
                            && track.context == key.context
                            && track.surface == key.surface
                    }),
                    capture_policy: surface.state.definition.policy,
                    descriptor: Some(PaneMediaSurfaceDescriptor {
                        role: descriptor.role as u64,
                        title: Some(descriptor.title.clone()),
                        content_revision: Some(descriptor.semantic_content_revision),
                        semantic_availability: Some(descriptor.semantic_availability),
                        locator: Some(descriptor.locator_hint.clone()),
                    }),
                    active_slots,
                }
            })
            .collect::<Vec<_>>();
        surfaces
            .sort_by_key(|surface| (surface.producer_id, surface.context_id, surface.surface_id));
        let mut tracks = state
            .tracks
            .iter()
            .filter(|(key, _)| sessions.contains(&key.surface.session))
            .map(|(key, track)| {
                let source = bridge_track_key(*key);
                PaneMediaTrackStatus {
                    #[cfg(feature = "testing")]
                    observed_presenter: Some(state.presenter),
                    #[cfg(feature = "testing")]
                    test_position: track_position(track),
                    producer_id: source.producer,
                    context_id: source.context,
                    surface_id: source.surface,
                    track_id: source.track,
                    kind: kind_name(&track.configuration.kind).into(),
                    lifecycle: if track.state.lost {
                        "lost"
                    } else if track.eos_epoch.is_some() {
                        "ended"
                    } else if track.playing {
                        "playing"
                    } else {
                        "live"
                    }
                    .into(),
                    track_revision: track.state.revision.get(),
                    epoch: track.state.media_epoch,
                    channel_state: if track.channel_writer.is_some() { 1 } else { 0 },
                    inner_channel_generation: track.state.channel_generation.get(),
                    outer_channel_generation: outer.attachment_generations.get(&source).copied(),
                    outer_mapping_fresh: outer.bridge_instance_id.is_some(),
                    visible: state.projected_sources.contains(&source),
                    retained_static: has_retained_media(track),
                    keyframe_needed: track.recovery_pending,
                    milestones: track.state.milestones,
                    queued_packets: state
                        .deliveries
                        .values()
                        .filter(|delivery| delivery.track == *key)
                        .count() as u64,
                    queued_bytes: state
                        .deliveries
                        .values()
                        .filter(|delivery| delivery.track == *key)
                        .map(|delivery| delivery.bytes)
                        .sum(),
                    available_packet_credit: track
                        .state
                        .flow
                        .maximum_media_records
                        .saturating_sub(track.state.flow.sent_media_records),
                    available_byte_credit: track
                        .state
                        .flow
                        .maximum_body_bytes
                        .saturating_sub(track.state.flow.sent_body_bytes),
                }
            })
            .collect::<Vec<_>>();
        tracks.sort_by_key(|track| {
            (
                track.producer_id,
                track.context_id,
                track.surface_id,
                track.track_id,
            )
        });
        let mut nodes = state
            .nodes
            .iter()
            .filter(|(key, entry)| sessions.contains(&key.session) && entry.pane == pane)
            .filter_map(|(key, entry)| {
                let surface = SurfaceKey {
                    session: key.session,
                    context: entry.node.surface_context_id,
                    surface: entry.node.surface_id,
                };
                let track = selected_visual_track(&state, surface)?;
                let config = projected_node_config(
                    &entry.node,
                    bridge_track_key(track),
                    state.sessions.get(&key.session)?,
                    0,
                    state.config.target.profile_name(),
                    state.config.target.extent(),
                )?;
                Some(PaneMediaNodeStatus {
                    producer_id: key.session,
                    context_id: entry.node.owning_context_id,
                    node_id: key.node,
                    surface_context_id: entry.node.surface_context_id,
                    surface_id: entry.node.surface_id,
                    visible: config.node.visible,
                    x: config.node.x,
                    y: config.node.y,
                    width: config.node.width,
                    height: config.node.height,
                })
            })
            .collect::<Vec<_>>();
        nodes.sort_by_key(|node| (node.producer_id, node.node_id));
        let virtual_scene_revision = state
            .sessions
            .iter()
            .filter(|(_, session)| session.pane == pane)
            .map(|(_, session)| session.scene_revision.get())
            .max()
            .unwrap_or(0);
        PaneMediaStatus {
            virtual_projection_revision: state.projection_revision,
            virtual_scene_revision,
            outer_projection_revision: outer.compatibility_revision,
            outer_apply_sequence: outer.apply_sequence,
            bridge_instance_id: outer.bridge_instance_id,
            bridge_local_revision: outer.bridge_local_revision,
            surfaces,
            tracks,
            nodes,
            relay: RelayMetrics {
                delivery: state.delivery_metrics,
                ..relay
            },
        }
    }

    /// Mint an opaque reference to media this presenter holds.
    ///
    /// The id is minted here rather than by the producer or the mesh, because only the runtime
    /// holding the content knows how it was composed. It is scoped to this instance and means
    /// nothing to any other one — including the far side of a gateway, which must mint its own.
    ///
    /// A pinned reference captures every revision, generation and epoch now, and will refuse to
    /// resolve once any of them moves. A live reference remembers only the surface.
    ///
    /// # Errors
    ///
    /// Returns [`ResourceError::Unknown`](crate::presenter::ResourceError::Unknown) if the
    /// source track or its owning surface is absent.
    pub fn announce_media_resource(
        &self,
        source: SourceKey,
        binding: crate::presenter::Binding,
    ) -> Result<String, crate::presenter::ResourceError> {
        use crate::presenter::resource::{PinnedFacts, ResourceRecord};

        let mut state = lock(&self.state);
        let Some((key, track)) = state
            .tracks
            .iter()
            .find(|(key, _)| bridge_track_key(**key) == source)
            .map(|(key, track)| (*key, track))
        else {
            // Announcing a track that is not here would mint an id guaranteed to be stale, which
            // is a worse answer than refusing.
            return Err(crate::presenter::ResourceError::Unknown);
        };
        let Some(surface) = state.surfaces.get(&key.surface) else {
            return Err(crate::presenter::ResourceError::Unknown);
        };

        let pinned = match binding {
            crate::presenter::Binding::Pinned => Some(PinnedFacts {
                track_id: key.track,
                surface_revision: surface.state.revision.get(),
                surface_generation: surface.state.generation.get(),
                track_revision: track.state.revision.get(),
                channel_generation: track.state.channel_generation.get(),
                media_epoch: track.state.media_epoch,
            }),
            crate::presenter::Binding::Live => None,
        };
        let record = ResourceRecord {
            producer: key.surface.session,
            context_id: key.surface.context,
            surface_id: key.surface.surface,
            pinned,
        };

        // Qualified by this presenter instance so an id minted by a restarted runtime cannot be
        // mistaken for one of its predecessor's, and opaque so nothing reads structure into it.
        state.next_resource = state.next_resource.saturating_add(1);
        let instance = state
            .presenter
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let id = format!("{instance}-{}", state.next_resource);
        state.resources.insert(id.clone(), record);
        Ok(id)
    }

    /// Resolve a resource against this instance's current state.
    ///
    /// A pinned reference that no longer matches returns [`ResourceError::Stale`] and never the
    /// content that replaced it. Answering with whatever is there now would be the media equivalent
    /// of an address retargeting after a tab is reordered: the caller asked for one thing and would
    /// be handed another with no way to tell.
    ///
    /// [`ResourceError::Stale`]: crate::presenter::ResourceError::Stale
    ///
    /// # Errors
    ///
    /// Returns [`ResourceError::Unknown`](crate::presenter::ResourceError::Unknown) for an
    /// unknown ID. Returns [`ResourceError::Stale`] if the owner or surface has disappeared,
    /// or if pinned track facts have changed.
    pub fn describe_media_resource(
        &self,
        id: &str,
    ) -> Result<crate::presenter::MediaResourceDescription, crate::presenter::ResourceError> {
        use crate::presenter::{MediaResourceDescription, ResourceError, TrackFacts};

        let state = lock(&self.state);
        let record = *state.resources.get(id).ok_or(ResourceError::Unknown)?;

        // Both kinds die with their owner: a session that is gone cannot be described, and its
        // numbers may already belong to somebody else.
        if !state.sessions.contains_key(&record.producer) {
            return Err(ResourceError::Stale);
        }
        let surface_key = SurfaceKey {
            session: record.producer,
            context: record.context_id,
            surface: record.surface_id,
        };
        let surface = state
            .surfaces
            .get(&surface_key)
            .ok_or(ResourceError::Stale)?;

        let facts = |key: TrackKey, track: &TrackEntry| TrackFacts {
            track_id: key.track,
            revision: track.state.revision.get(),
            channel_generation: track.state.channel_generation.get(),
            media_epoch: track.state.media_epoch,
            capturable: has_retained_media(track),
        };

        let track = match record.pinned {
            Some(pinned) => {
                let key = TrackKey {
                    surface: surface_key,
                    track: pinned.track_id,
                };
                let track = state.tracks.get(&key).ok_or(ResourceError::Stale)?;
                let current = facts(key, track);
                let unchanged = surface.state.revision.get() == pinned.surface_revision
                    && surface.state.generation.get() == pinned.surface_generation
                    && current.revision == pinned.track_revision
                    && current.channel_generation == pinned.channel_generation
                    && current.media_epoch == pinned.media_epoch;
                if !unchanged {
                    return Err(ResourceError::Stale);
                }
                Some(current)
            }
            None => state
                .tracks
                .iter()
                .filter(|(key, _)| key.surface == surface_key)
                .min_by_key(|(key, _)| key.track)
                .map(|(key, track)| facts(*key, track)),
        };

        Ok(MediaResourceDescription {
            binding: record.binding(),
            producer: record.producer,
            context_id: record.context_id,
            surface_id: record.surface_id,
            surface_revision: surface.state.revision.get(),
            surface_generation: surface.state.generation.get(),
            track,
        })
    }

    /// Forget a resource. A reference to it then reports as unknown rather than stale.
    pub fn release_media_resource(&self, id: &str) -> bool {
        lock(&self.state).resources.remove(id).is_some()
    }

    /// Block until this pane holds media a capture could compose, or the timeout elapses.
    ///
    /// Not test-only despite having started that way: any consumer that captures a pane needs to
    /// know when there is something to capture, and a bounded condvar wait is strictly better than
    /// the polling loop it would otherwise write.
    pub fn wait_for_retained_media(&self, pane: PaneId, timeout: Duration) -> bool {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return false;
        };
        let mut state = lock(&self.state);
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                return false;
            }
            if state.tracks.iter().any(|(key, track)| {
                has_retained_media(track)
                    && state
                        .sessions
                        .get(&key.surface.session)
                        .is_some_and(|session| session.pane == pane)
            }) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next, timed) = self
                .delivery_changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
            if timed.timed_out() {
                return false;
            }
        }
    }
}

impl Drop for VirtualVivid {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn accept_loop<L: PresenterListener>(
    listener: L,
    state: Arc<Mutex<State>>,
    changed: Arc<Condvar>,
    shutdown: Arc<AtomicBool>,
) {
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok(stream) => {
                {
                    let mut state = lock(&state);
                    if shutdown.load(Ordering::Acquire)
                        || state.connections >= state.connection_limit
                    {
                        continue;
                    }
                    state.connections += 1;
                }
                let state_clone = state.clone();
                let changed_clone = changed.clone();
                let spawned = thread::Builder::new()
                    .name("vivid-presenter-connection".into())
                    .spawn(move || {
                        if let Err(error) = handle_connection(stream, &state_clone, &changed_clone)
                        {
                            log::debug!("inner Vivid connection closed: {error}");
                        }
                        let mut state = lock(&state_clone);
                        state.connections = state.connections.saturating_sub(1);
                    });
                if spawned.is_err() {
                    let mut state = lock(&state);
                    state.connections = state.connections.saturating_sub(1);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn handle_connection(
    stream: Transport,
    state: &Arc<Mutex<State>>,
    changed: &Arc<Condvar>,
) -> io::Result<()> {
    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    stream
        .set_read_deadline(HANDSHAKE_TIMEOUT)
        .map_err(|error| with_context(error, "setting handshake deadline"))?;
    let (mut reader, preface, preface_bytes) =
        Reader::new(stream).map_err(|error| with_context(error, "reading Vivid preface"))?;
    match preface.kind {
        ConnectionKind::Control => handle_control(
            &mut reader,
            &preface_bytes,
            state,
            changed,
            handshake_deadline,
        ),
        ConnectionKind::Track => handle_track(&mut reader, state, changed),
        ConnectionKind::Lane => {
            let serves_input = {
                let state = lock(state);
                state.config.overlay
                    || state
                        .config
                        .supported_profiles
                        .iter()
                        .any(|profile| profile == registry::DESKTOP_INPUT)
            };
            if serves_input {
                handle_lane(&mut reader, state)
            } else {
                let writer = reader.writer();
                let first = reader.read_record(ConnectionKind::Lane)?;
                let request = messages::decode_control(&first.body)
                    .map(|envelope| envelope.request_id)
                    .unwrap_or(0);
                writer.write_record(
                    messages::ERROR,
                    first.object_id,
                    &protocol_error(
                        request,
                        messages::ERROR_UNSUPPORTED_PROFILE,
                        true,
                        "this presenter does not serve Vivid lane connections",
                    )?,
                )?;
                Ok(())
            }
        }
        ConnectionKind::FileTransfer => bridge_file_drop::serve(&mut reader, state),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported Vivid connection kind",
        )),
    }
}

/// Serves one independently authenticated interactive connection per session.
/// It carries negotiated desktop input or overlay input, renewal, and host notifications.
/// A stalled or malformed bulk track must never delay this connection, so it shares nothing
/// with `handle_track` but the session lookup.
fn handle_lane(reader: &mut Reader, shared: &Arc<Mutex<State>>) -> io::Result<()> {
    let writer = reader.writer();
    let first = reader.read_record(ConnectionKind::Lane)?;
    if first.record_type != messages::LANE_OPEN {
        return Err(invalid("lane connection did not open a lane"));
    }
    let envelope = messages::decode_control(&first.body)?;
    let request_id = envelope.request_id;
    let open = messages::LaneOpen::decode(&first.body)?;
    let session_id = open.session_id;
    {
        let mut state = lock(shared);
        let Some(session) = state.sessions.get(&session_id) else {
            return Err(send_fatal(
                &writer,
                request_id,
                messages::ERROR_NOT_FOUND,
                "session does not exist",
            ));
        };
        if session.closed {
            return Err(send_fatal(
                &writer,
                request_id,
                messages::ERROR_NOT_FOUND,
                "session is no longer live",
            ));
        }
        if !session.accepted_profiles.contains(registry::OVERLAY_INPUT)
            && !session.accepted_profiles.contains(registry::DESKTOP_INPUT)
        {
            return Err(send_fatal(
                &writer,
                request_id,
                messages::ERROR_UNSUPPORTED_PROFILE,
                "no interactive input profile was negotiated",
            ));
        }
        if !open.verify(&auth::ChannelKey::new(*session.channel_key.expose())) {
            return Err(send_fatal(
                &writer,
                request_id,
                messages::ERROR_AUTH_FAILED,
                "lane authentication failed",
            ));
        }
        let accepted_body = Envelope::new(
            request_id,
            vec![
                (0, Value::Unsigned(session_id)),
                (1, Value::Unsigned(messages::LaneClass::Interactive as u64)),
                (2, Value::Unsigned(open.lane_generation)),
                (
                    3,
                    Value::Unsigned(u64::from(vivid_protocol::LANE_MAX_RECORD_BODY)),
                ),
            ],
        )
        .encode()?;
        if open.lane_generation <= session.desktop_input.lane_generation {
            let duplicate_live = open.lane_generation == session.desktop_input.lane_generation
                && session.desktop_input.lane_nonce == Some(open.client_nonce)
                && session
                    .overlay_lane
                    .as_ref()
                    .is_some_and(|lane| !lane.is_closed());
            return Err(send_fatal(
                &writer,
                request_id,
                if duplicate_live {
                    messages::ERROR_CHANNEL_BUSY
                } else {
                    messages::ERROR_BAD_STATE
                },
                "input lane generation is stale or already active",
            ));
        }
        desktop_input::revoke(&mut state, session_id, 6, true);
        let session = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| invalid("input lane session retired"))?;
        session.desktop_input.lane_generation = open.lane_generation;
        session.desktop_input.lane_nonce = Some(open.client_nonce);
        writer.write_record(messages::LANE_ACCEPTED, 0, &accepted_body)?;
        session.overlay_lane = Some(writer.clone());
        // Deliver the initial viewport and environment as soon as the lane authenticates.
        if session.accepted_profiles.contains(registry::OVERLAY_INPUT) {
            state.overlays.open_lane(session_id, open.lane_generation);
            advance_projection(&mut state);
            flush_overlay_lane(&mut state, session_id);
        }
    }
    let lane_guard = desktop_input::LaneGuard::new(shared.clone(), session_id, writer.clone());
    // Refuse inbound records larger than the allowance just granted. Without this the lane would
    // accept whatever the connection preface negotiated, which is the bulk ceiling.
    reader.set_maximum(vivid_protocol::LANE_MAX_RECORD_BODY)?;
    reader.clear_read_deadline()?;
    loop {
        let record = match reader.read_record(ConnectionKind::Lane) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        };
        let envelope = messages::decode_control(&record.body)?;
        let mut state = lock(shared);
        overlay_input::maintain(&mut state);
        // A session end or a newer lane superseding this one both retire it without error: the
        // producer's own transport close or replacement lane already explains why.
        let Some(session) = state.sessions.get(&session_id) else {
            break;
        };
        if session.closed
            || !session
                .overlay_lane
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &writer))
        {
            break;
        }
        if session.accepted_profiles.contains(registry::DESKTOP_INPUT) {
            if record.record_type == messages::PING {
                drop(state);
                writer.write_record(
                    messages::PONG,
                    0,
                    &crate::wire::pong_body(envelope.request_id, envelope.payload)?,
                )?;
                continue;
            }
            if record.record_type == messages::PONG {
                continue;
            }
            if record.record_type == messages::ERROR {
                if messages::parse_error_reply(&record.body)?.fatal {
                    break;
                }
                continue;
            }
        }
        if session.accepted_profiles.contains(registry::DESKTOP_INPUT)
            && record.record_type == messages::SET_INPUT_BINDING
        {
            if envelope.request_id == 0 {
                return Err(invalid("input binding requires a request ID"));
            }
            let result = vivid_protocol::input::InputBinding::decode(
                record.object_id,
                &Value::Map(envelope.payload.clone()),
            )
            .map_err(io::Error::from)
            .and_then(|binding| desktop_input::bind(&mut state, session_id, binding));
            let (kind, body) = match result {
                Ok(status) => (
                    messages::INPUT_BOUND,
                    Envelope::new(envelope.request_id, desktop_input::status_payload(status))
                        .encode()?,
                ),
                Err(_) => (
                    messages::ERROR,
                    protocol_error(
                        envelope.request_id,
                        messages::ERROR_BAD_STATE,
                        false,
                        "desktop input binding is invalid or unavailable",
                    )?,
                ),
            };
            drop(state);
            writer.write_record(kind, record.object_id, &body)?;
            continue;
        }
        let mut outcome: OverlayReply = match record.record_type {
            messages::OVERLAY_INPUT_RENEW => {
                state
                    .overlays
                    .renew(session_id, record.object_id, &envelope.payload)
            }
            messages::OVERLAY_INPUT_CAPTURE => {
                state
                    .overlays
                    .capture(session_id, record.object_id, &envelope.payload)
            }
            _ => Err("record is not carried on the overlay interactive lane"),
        };
        if outcome.is_ok()
            && state.overlay_relay.enabled
            && !state.overlays.local_native()
            && record.record_type == messages::OVERLAY_INPUT_CAPTURE
        {
            let capture = vivid_protocol::overlay::wire::Capture::decode(
                record.object_id,
                &Value::Map(envelope.payload.clone()),
            )?;
            if state.overlay_relay.pending.len() >= 64 {
                outcome = Err("overlay host request capacity exhausted");
            } else {
                let id = state
                    .overlay_relay
                    .next_id
                    .checked_add(1)
                    .ok_or_else(|| invalid("host request ID exhausted"))?;
                state.overlay_relay.next_id = id;
                let (sender, receiver) = mpsc::sync_channel(1);
                state.overlay_relay.pending.insert(
                    id,
                    super::overlay_relay::PendingRequest {
                        reply: sender,
                        document: None,
                    },
                );
                state
                    .overlay_relay
                    .queued
                    .push_back(super::OverlayHostRequest {
                        id,
                        surface: BridgeSurfaceKey {
                            producer: session_id,
                            context: capture.address.context_id,
                            surface: capture.address.surface_id,
                        },
                        record_type: record.record_type,
                        body: record.body.clone(),
                        layout_ids: Vec::new(),
                    });
                let wakeup = state.media_wakeup.clone();
                drop(state);
                if let Some(wakeup) = wakeup {
                    wakeup();
                }
                let response = receiver.recv_timeout(Duration::from_secs(2));
                state = lock(shared);
                state.overlay_relay.pending.remove(&id);
                state
                    .overlay_relay
                    .queued
                    .retain(|request| request.id != id);
                if !matches!(response, Ok(Ok(_))) {
                    outcome = Err("outer pointer capture failed");
                }
            }
        }
        let (reply_type, body) = match outcome {
            Ok((reply, fields)) => (reply, Envelope::new(envelope.request_id, fields).encode()?),
            Err(reason) => (
                messages::ERROR,
                protocol_error(
                    envelope.request_id,
                    messages::ERROR_BAD_STATE,
                    false,
                    reason,
                )?,
            ),
        };
        drop(state);
        writer.write_record(reply_type, record.object_id, &body)?;
        let mut state = lock(shared);
        flush_overlay_lane(&mut state, session_id);
    }
    drop(lane_guard);
    Ok(())
}

fn handle_control(
    reader: &mut Reader,
    preface: &[u8; 16],
    shared: &Arc<Mutex<State>>,
    changed: &Arc<Condvar>,
    handshake_deadline: Instant,
) -> io::Result<()> {
    let writer = reader.writer();
    let first = reader
        .read_record(ConnectionKind::Control)
        .map_err(|error| with_context(error, "reading HELLO"))?;
    let body = Zeroizing::new(first.body);
    let (request_id, hello) = Hello::decode(&body)
        .map_err(|error| io::Error::other(format!("decoding HELLO: {error}")))?;
    resume_wait::retire(shared, changed, preface, &hello, handshake_deadline)?;
    let (session_id, maximum) =
        establish_session(shared, writer.clone(), preface, &hello, request_id, &body)
            .map_err(|error| with_context(error, "establishing root session"))?;
    drop(hello);
    drop(body);
    let wait_changed = lock(shared).wait_changed.clone();
    let mut clean = false;
    let mut terminal_error = None;
    let run_result = (|| -> io::Result<()> {
        reader.set_maximum(maximum)?;
        writer.set_maximum(maximum)?;
        reader.clear_read_deadline()?;
        loop {
            let record = match reader.read_record(ConnectionKind::Control) {
                Ok(record) => record,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(error) => {
                    terminal_error = Some(error);
                    break;
                }
            };
            let dispatched = match overlay_tasks::defer(shared, session_id, &writer, &record) {
                Ok(true) => continue,
                Ok(false) => dispatch_control_for_connection(shared, session_id, &record, &writer),
                Err(error) => Err(error),
            };
            #[cfg(feature = "vector-audio")]
            if record.record_type == messages::PLAY && dispatched.is_ok() {
                native_audio::prime_requested(shared, changed, Some(session_id));
            }
            // Control records advance revisions and generations, start clocks, cancel waits, and
            // destroy tracks. Waking every parked wait after each one is cheaper and safer than
            // tracking which of the many control mutations a wait reads. The mutation is already
            // visible under the state lock, so notifying after releasing it loses no wakeup.
            wait_changed.notify_all();
            match dispatched {
                Ok(Some((record_type, object_id, body))) => {
                    writer.write_record(record_type, object_id, &body)?;
                }
                Ok(None) => {}
                Err(error) => {
                    let request = messages::decode_control(&record.body)
                        .map(|envelope| envelope.request_id)
                        .unwrap_or(0);
                    let fatal = request == 0;
                    writer.write_record(
                        messages::ERROR,
                        record.object_id,
                        &protocol_error(request, error.code, fatal, error.message)?,
                    )?;
                    if fatal {
                        break;
                    }
                }
            }
            if matches!(
                record.record_type,
                messages::ADVANCE_CHANNEL | messages::FLUSH
            ) {
                // Media may be parked behind projection or linked-video recovery.
                // Wake it after retirement becomes visible so a generation change
                // exits, or an old epoch releases its ingress capacity. Neither
                // transition can depend on a subsequent outer projection update.
                changed.notify_all();
            }
            if record.record_type == messages::GOODBYE {
                clean = true;
                break;
            }
        }
        Ok(())
    })();
    // Drain the final response without holding global state, then terminate the old transport
    // before marking it eligible for replacement.
    let drain_result = writer.flush();
    reader.cancel().cancel();
    let expiry = {
        let mut state = lock(shared);
        let lease = state
            .sessions
            .get(&session_id)
            .and_then(|session| session.lease);
        let expiry = if let Some(lease_key) = lease {
            let invalid = terminal_error
                .as_ref()
                .is_some_and(|error| error.kind() == io::ErrorKind::InvalidData);
            if !clean && !invalid {
                suspend_session(&mut state, session_id, lease_key)
            } else {
                cleanup_session(&mut state, session_id);
                if let Some(mut lease) = state.leases.remove(&lease_key) {
                    let _ = lease.machine.confirm_transport_lost(true);
                    pane_leases::notify(&state, lease_key, &lease, 1);
                }
                None
            }
        } else {
            if clean {
                detach_session(&mut state, session_id);
            } else {
                cleanup_session(&mut state, session_id);
            }
            None
        };
        advance_projection(&mut state);
        expiry
    };
    if let Some((lease_key, generation, deadline)) = expiry {
        spawn_lease_expiry(shared.clone(), lease_key, session_id, generation, deadline);
    }
    // A timed channel can be parked behind projection backpressure when its control session is
    // torn down. Wake it so it observes that its owner-scoped track disappeared and exits.
    changed.notify_all();
    run_result
        .and(drain_result)
        .and(terminal_error.map_or(Ok(()), Err))
}

fn establishment_hash(preface: &[u8; 16], body: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(preface)
        .chain_update(body)
        .finalize()
        .into()
}

fn admit_session_post_hello(state: &mut State, session_id: u64) {
    let key = state
        .sessions
        .get(&session_id)
        .and_then(|session| session.lease);
    if let Some(lease) = key.and_then(|key| state.leases.get_mut(&key)) {
        let _ = lease.machine.admit_post_hello();
        lease.retry = None;
    }
}

fn retry_establishment(
    state: &mut State,
    writer: &Arc<Writer>,
    preface: &[u8; 16],
    hello: &Hello,
    body: &[u8],
) -> Option<io::Result<(u64, u32)>> {
    let (key, attempt_id) = match &hello.authentication {
        HelloAuthentication::LeaseActivation {
            context_id,
            lease_id,
            attempt_id,
            ..
        }
        | HelloAuthentication::Resume {
            context_id,
            lease_id,
            attempt_id,
            ..
        } => ((*context_id, *lease_id), *attempt_id),
        // Root authentication, and any kind this build does not know, have no lease to retry.
        _ => return None,
    };
    let hash = establishment_hash(preface, body);
    let mut candidates = state
        .leases
        .iter()
        .filter(|(identity, _)| identity.matches(key.0, key.1));
    let (&first, _) = candidates.next()?;
    let key = if candidates.next().is_none() {
        first
    } else {
        state.leases.iter().find_map(|(&identity, lease)| {
            (identity.matches(key.0, key.1)
                && lease
                    .retry
                    .as_ref()
                    .is_some_and(|retry| auth::verify_proof(&retry.transcript_hash, &hash)))
            .then_some(identity)
        })?
    };
    let lease = state.leases.get_mut(&key)?;
    let retry = lease.retry.as_ref()?;
    let session_id = lease.active_session?;
    let session = state.sessions.get_mut(&session_id)?;
    if !session.closed
        || retry.deadline <= Instant::now()
        || !auth::verify_proof(&retry.transcript_hash, &establishment_hash(preface, body))
    {
        return Some(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "establishment retry rejected",
        )));
    }
    let maximum = retry.maximum;
    let decision = match &hello.authentication {
        HelloAuthentication::LeaseActivation { .. } => {
            lease
                .machine
                .begin_activation(vivid_protocol::lease::EstablishmentAttempt {
                    attempt_id,
                    client_nonce: hello.client_nonce,
                    hello_bytes: body,
                    profile_fingerprint: retry.profile_fingerprint,
                    session_id,
                    server_nonce: [0; 32],
                    welcome: Vec::new(),
                })
        }
        HelloAuthentication::Resume {
            resume_generation, ..
        } => lease.machine.begin_resume(
            ResumeGeneration::new(*resume_generation),
            vivid_protocol::lease::EstablishmentAttempt {
                attempt_id,
                client_nonce: hello.client_nonce,
                hello_bytes: body,
                profile_fingerprint: retry.profile_fingerprint,
                session_id,
                server_nonce: [0; 32],
                welcome: Vec::new(),
            },
        ),
        _ => unreachable!("only lease authentication reaches establishment retry"),
    };
    Some((|| {
        let AttemptDecision::ExactReplay { welcome, .. } = decision.map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "establishment retry rejected",
            )
        })?
        else {
            return Err(io::Error::other("retry unexpectedly created a new session"));
        };
        if lease.machine.state() == LeaseState::Reserved {
            lease
                .machine
                .commit_welcome()
                .map_err(|_| io::Error::other("retry commit failed"))?;
        }
        // The old control transport was cancelled before its session was marked closed.
        session.writer = writer.clone();
        session.closed = false;
        if let Err(error) = writer.write_record(messages::WELCOME, 0, &welcome) {
            session.closed = true;
            let _ = lease.machine.confirm_transport_lost(false);
            return Err(error);
        }
        Ok((session_id, maximum))
    })())
}

fn establish_session(
    shared: &Arc<Mutex<State>>,
    writer: Arc<Writer>,
    preface: &[u8; 16],
    hello: &Hello,
    request_id: u64,
    hello_body: &[u8],
) -> io::Result<(u64, u32)> {
    enum Principal {
        Root {
            pane: PaneId,
            secret: Secret32,
        },
        Activation {
            key: LeaseKey,
            secret: Secret32,
            attempt_id: [u8; 16],
        },
        Resume {
            key: LeaseKey,
            secret: Secret32,
            attempt_id: [u8; 16],
            session_id: u64,
            generation: u64,
        },
    }

    let mut state = lock(shared);
    if let Some(result) = retry_establishment(&mut state, &writer, preface, hello, hello_body) {
        return result;
    }
    let root_contract = state
        .config
        .resource_contract
        .clone()
        .unwrap_or_else(|| presenter_contract(&state.config));
    let principal = match &hello.authentication {
        HelloAuthentication::Root { proof } => {
            let authless = hello.authless_payload()?;
            let matches = state
                .capabilities
                .iter()
                .filter_map(|(pane, secret)| {
                    auth::verify_root_hello_proof(secret, preface, &authless, proof)
                        .then_some(*pane)
                })
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                return Err(send_fatal(
                    &writer,
                    request_id,
                    messages::ERROR_AUTH_FAILED,
                    "root authentication failed",
                ));
            }
            let pane = matches[0];
            let now = Instant::now();
            state.root_nonces.retain(|_, deadline| *deadline > now);
            if state.root_nonces.contains_key(&(pane, hello.client_nonce)) {
                return Err(send_fatal(
                    &writer,
                    request_id,
                    messages::ERROR_AUTH_FAILED,
                    "root authentication replay rejected",
                ));
            }
            if state.root_nonces.len() >= 4096 {
                return Err(send_fatal(
                    &writer,
                    request_id,
                    messages::ERROR_LIMIT_EXCEEDED,
                    "root authentication capacity exhausted",
                ));
            }
            let secret = state
                .capabilities
                .get(&pane)
                .map(|secret| Secret32::new(*secret.expose()))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::PermissionDenied, "principal was revoked")
                })?;
            Principal::Root { pane, secret }
        }
        HelloAuthentication::LeaseActivation {
            context_id,
            lease_id,
            activation_secret,
            attempt_id,
            ..
        } => {
            let Some((key, lease)) =
                pane_leases::activation(&state, *context_id, *lease_id, activation_secret)
            else {
                return Err(send_fatal(
                    &writer,
                    request_id,
                    messages::ERROR_AUTH_FAILED,
                    "lease activation failed",
                ));
            };
            let expired = lease.issued_at.elapsed().as_micros()
                >= u128::from(lease.definition.activation_timeout_us);
            if expired
                || lease.active_session.is_some()
                || lease.machine.state() != LeaseState::Issued
                || !auth::verify_activation_secret(
                    *lease_id,
                    activation_secret,
                    &lease.definition.activation_verifier,
                )
            {
                return Err(send_fatal(
                    &writer,
                    request_id,
                    messages::ERROR_AUTH_FAILED,
                    "lease activation failed",
                ));
            }
            Principal::Activation {
                key,
                secret: Secret32::new(*activation_secret.expose()),
                attempt_id: *attempt_id,
            }
        }
        HelloAuthentication::Resume {
            context_id,
            lease_id,
            session_id,
            resume_generation,
            attempt_id,
            ..
        } => {
            let Some((key, lease)) =
                pane_leases::for_session(&state, *session_id, *context_id, *lease_id)
            else {
                return Err(send_fatal(
                    &writer,
                    request_id,
                    messages::ERROR_AUTH_FAILED,
                    "lease resume failed",
                ));
            };
            let valid_deadline = lease
                .grace_deadline
                .is_some_and(|deadline| deadline > Instant::now());
            let valid_identity = lease.active_session == Some(*session_id)
                && lease.machine.state() == LeaseState::Suspended
                && lease.machine.resume_generation().get() == *resume_generation;
            let Some(prior) = lease
                .resume_key
                .as_ref()
                .filter(|_| valid_deadline && valid_identity)
                .map(|key| Secret32::new(*key.expose()))
            else {
                return Err(send_fatal(
                    &writer,
                    request_id,
                    messages::ERROR_AUTH_FAILED,
                    "lease resume failed",
                ));
            };
            if !hello.verify_resume(&auth::ResumeKey::new(*prior.expose()), preface)? {
                return Err(send_fatal(
                    &writer,
                    request_id,
                    messages::ERROR_AUTH_FAILED,
                    "lease resume failed",
                ));
            }
            Principal::Resume {
                key,
                secret: prior,
                attempt_id: *attempt_id,
                session_id: *session_id,
                generation: *resume_generation,
            }
        }
        _ => {
            return Err(send_fatal(
                &writer,
                request_id,
                messages::ERROR_AUTH_FAILED,
                "authentication kind is not supported",
            ));
        }
    };
    let (
        pane,
        lease_key,
        permitted_profiles,
        session_contract,
        authentication_kind,
        leased_context,
    ) = match &principal {
        Principal::Root { pane, .. } => (
            *pane,
            None,
            None,
            root_contract,
            messages::AUTHENTICATION_ROOT,
            None,
        ),
        Principal::Activation { key, .. } => {
            let lease = state.leases.get(key).expect("authenticated lease exists");
            (
                lease.pane,
                Some(*key),
                Some(lease.definition.permitted_profiles.clone()),
                lease.contract.clone(),
                messages::AUTHENTICATION_LEASE_ACTIVATION,
                Some(key.context),
            )
        }
        Principal::Resume { key, .. } => {
            let lease = state.leases.get(key).expect("authenticated lease exists");
            (
                lease.pane,
                Some(*key),
                Some(lease.definition.permitted_profiles.clone()),
                lease.contract.clone(),
                messages::AUTHENTICATION_RESUME,
                Some(key.context),
            )
        }
    };
    let target_profile = state.config.target.profile_name();
    if hello.target_profile != target_profile {
        return Err(send_fatal(
            &writer,
            request_id,
            messages::ERROR_UNSUPPORTED_PROFILE,
            "inner presenter target profile does not match the route",
        ));
    }
    // Document callbacks require local immutable native focus targets. A relay
    // or font-only attachment cannot negotiate this service by configuration.
    let supported: Vec<_> = state
        .config
        .supported_profiles
        .iter()
        .filter(|profile| {
            profile.as_str() != registry::OVERLAY_EDITOR || state.overlays.document_host_available()
        })
        .cloned()
        .collect();
    if hello.required_profiles.iter().any(|profile| {
        !supported.contains(profile)
            || permitted_profiles
                .as_ref()
                .is_some_and(|permitted| !permitted.contains(profile))
    }) {
        return Err(send_fatal(
            &writer,
            request_id,
            messages::ERROR_UNSUPPORTED_PROFILE,
            "required Vivid profile is unsupported",
        ));
    }
    let Some(target) = state.targets.get(&pane).cloned() else {
        return Err(send_fatal(
            &writer,
            request_id,
            messages::ERROR_BAD_STATE,
            "presentation target is not ready",
        ));
    };
    if state
        .sessions
        .values()
        .filter(|session| !session.closed)
        .count()
        >= MAX_SESSIONS
    {
        return Err(send_fatal(
            &writer,
            request_id,
            messages::ERROR_LIMIT_EXCEEDED,
            "inner session capacity is exhausted",
        ));
    }
    let mut accepted = hello.required_profiles.clone();
    accepted.extend(
        hello
            .optional_profiles
            .iter()
            .filter(|profile| {
                supported.contains(profile)
                    && permitted_profiles
                        .as_ref()
                        .is_none_or(|permitted| permitted.contains(profile))
            })
            .cloned(),
    );
    accepted.sort();
    accepted.dedup();
    registry::validate_profile_set(accepted.iter().map(String::as_str))
        .map_err(io::Error::other)?;
    let session_id = match &principal {
        Principal::Resume { session_id, .. } => *session_id,
        _ => {
            state.next_session = state
                .next_session
                .checked_add(1)
                .ok_or_else(|| io::Error::other("inner session ID exhausted"))?;
            state.next_session
        }
    };
    let identity = SessionIdentity::new(state.presenter, session_id).map_err(io::Error::other)?;
    let root_context = match leased_context {
        Some(context) => context,
        None => identity.context(1).map_err(io::Error::other)?.context_id(),
    };
    let mut server_nonce = [0_u8; auth::NONCE_BYTES];
    let mut session_tag = [0_u8; messages::SESSION_TAG_BYTES];
    getrandom::fill(&mut server_nonce).map_err(io::Error::other)?;
    getrandom::fill(&mut session_tag).map_err(io::Error::other)?;
    let secret = match &principal {
        Principal::Root { secret, .. }
        | Principal::Activation { secret, .. }
        | Principal::Resume { secret, .. } => secret,
    };
    let resume_generation = match &principal {
        Principal::Resume { generation, .. } => generation.saturating_add(1),
        _ => 0,
    };
    let prk = auth::extract_handshake_prk(
        secret,
        &vivid_protocol::auth::HandshakeNonces {
            client: hello.client_nonce,
            server: server_nonce,
        },
        &[0; 32],
    );
    let maximum = hello
        .maximum_control_body
        .min(vivid_protocol::CONTROL_MAX_RECORD_BODY);
    let maximum = if lease_key.is_some_and(|key| key.issuer.is_some()) {
        maximum.min(
            u32::try_from(session_contract.get(Resource::ControlRecordBody)).unwrap_or(u32::MAX),
        )
    } else {
        maximum
    };
    let session_contract_input_limit = session_contract
        .get(Resource::InputEventsPerSecond)
        .min(1000);
    let mut welcome = Welcome {
        session_id,
        session_tag,
        root_context_id: root_context,
        target_generation: target.generation,
        target_profile: target_profile.into(),
        target_descriptor: target.descriptor,
        accepted_profiles: accepted,
        maximum_control_body: maximum,
        server_nonce,
        authentication: WelcomeAuthentication {
            kind: authentication_kind,
            confirmation: [0; 32],
            lease_state: if lease_key.is_some() {
                LeaseState::Active as u64
            } else {
                0
            },
            activation_attempt_status: 0,
        },
        session_revision: state.sessions.get(&session_id).map_or(Ok(1), |session| {
            session
                .status_revision
                .get()
                .checked_add(1)
                .ok_or_else(|| io::Error::other("session revision exhausted"))
        })?,
        scene_revision: state
            .sessions
            .get(&session_id)
            .map_or(0, |session| session.scene_revision.get()),
        resource_contract: session_contract,
        establishment_state: u64::from(matches!(principal, Principal::Resume { .. })),
        resume_generation,
        extensions: vec![],
    };
    if welcome
        .accepted_profiles
        .iter()
        .any(|profile| profile == registry::VECTOR_SCENE)
    {
        welcome
            .extensions
            .push((15, state.overlays.limits().to_value()));
    }
    welcome.confirm(&prk)?;
    let candidate_welcome = welcome.encode(request_id)?;
    let fingerprint = profile_fingerprint(target_profile, &welcome.accepted_profiles);
    let (decided_nonce, decided_welcome) = match &principal {
        Principal::Root { .. } => (server_nonce, candidate_welcome),
        Principal::Activation {
            key, attempt_id, ..
        } => {
            let lease = state
                .leases
                .get_mut(key)
                .ok_or_else(|| io::Error::other("lease disappeared during activation"))?;
            let decision = lease
                .machine
                .begin_activation(vivid_protocol::lease::EstablishmentAttempt {
                    attempt_id: *attempt_id,
                    client_nonce: hello.client_nonce,
                    hello_bytes: hello_body,
                    profile_fingerprint: fingerprint,
                    session_id,
                    server_nonce,
                    welcome: candidate_welcome,
                })
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::PermissionDenied, "lease activation failed")
                })?;
            match decision {
                AttemptDecision::Fresh {
                    server_nonce,
                    welcome,
                    ..
                }
                | AttemptDecision::ExactReplay {
                    server_nonce,
                    welcome,
                    ..
                } => (server_nonce, welcome),
            }
        }
        Principal::Resume {
            key,
            attempt_id,
            generation,
            ..
        } => {
            let lease = state
                .leases
                .get_mut(key)
                .ok_or_else(|| io::Error::other("lease disappeared during resume"))?;
            let decision = lease
                .machine
                .begin_resume(
                    ResumeGeneration::new(*generation),
                    vivid_protocol::lease::EstablishmentAttempt {
                        attempt_id: *attempt_id,
                        client_nonce: hello.client_nonce,
                        hello_bytes: hello_body,
                        profile_fingerprint: fingerprint,
                        session_id,
                        server_nonce,
                        welcome: candidate_welcome,
                    },
                )
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::PermissionDenied, "lease resume failed")
                })?;
            lease.resume_key = None;
            match decision {
                AttemptDecision::Fresh {
                    server_nonce,
                    welcome,
                    ..
                }
                | AttemptDecision::ExactReplay {
                    server_nonce,
                    welcome,
                    ..
                } => (server_nonce, welcome),
            }
        }
    };
    let (_, decided) = Welcome::decode(&decided_welcome).map_err(io::Error::other)?;
    let session_tag = decided.session_tag;
    let accepted_profiles = decided.accepted_profiles.iter().cloned().collect();
    let prk = auth::extract_handshake_prk(
        secret,
        &vivid_protocol::auth::HandshakeNonces {
            client: hello.client_nonce,
            server: decided_nonce,
        },
        &[0; 32],
    );
    let (keys, anchor_key) =
        auth::derive_session_keys(&prk, session_id, resume_generation, &session_tag);
    let (scene_revision, target_generation) = state
        .sessions
        .get(&session_id)
        .map(|session| (session.scene_revision, session.target_generation))
        .unwrap_or((
            SceneRevision::ZERO,
            TargetGeneration::new(target.generation),
        ));
    let alternate_screen = state.alternate_panes.contains(&pane);
    if matches!(principal, Principal::Root { .. }) {
        state.root_nonces.insert(
            (pane, hello.client_nonce),
            Instant::now() + Duration::from_secs(300),
        );
    }
    if state.config.overlay
        && decided
            .accepted_profiles
            .iter()
            .any(|profile| profile == registry::VECTOR_SCENE)
    {
        state
            .overlays
            .bind_session(session_id, pane)
            .map_err(io::Error::other)?;
    }
    let mut input_state = state
        .sessions
        .get_mut(&session_id)
        .map(|session| std::mem::take(&mut session.desktop_input))
        .unwrap_or_default();
    input_state.limit = session_contract_input_limit;
    state.sessions.insert(
        session_id,
        SessionRuntime {
            status_revision: vivid_protocol::session_status::Revision::new(
                decided.session_revision,
            )
            .map_err(io::Error::other)?,
            control_body_limit: decided.maximum_control_body,
            pane,
            closed: false,
            accepted_profiles,
            session_tag,
            channel_key: Secret32::new(*keys.channel_key().expose()),
            anchor_key,
            writer: writer.clone(),
            root_context,
            scene_revision,
            target_generation,
            anchors: HashMap::new(),
            alternate_screen,
            seen_anchors: HashSet::new(),
            cancelled_waits: HashSet::new(),
            pending_waits: 0,
            lease: lease_key,
            resume_key: Secret32::new(*keys.resume_key().expose()),
            resume_generation,
            overlay_lane: None,
            desktop_input: input_state,
        },
    );
    // Seed this session's viewport from the pane it authenticated against, so its first window
    // query or action has geometry to answer with. The lane's initial snapshot delivers it; a
    // later resize is pushed by `update_metrics`.
    if state.config.overlay
        && decided
            .accepted_profiles
            .iter()
            .any(|profile| profile == registry::VECTOR_SCENE)
        && let Some(viewport) = state.metrics.get(&pane).and_then(overlay_viewport)
    {
        state
            .overlays
            .install_session_viewport(session_id, pane, viewport)
            .map_err(io::Error::other)?;
    }
    if let Some(key) = lease_key
        && let Some(lease) = state.leases.get_mut(&key)
    {
        lease.active_session = Some(session_id);
        let deadline = lease.grace_deadline.unwrap_or_else(|| {
            lease.issued_at + Duration::from_micros(lease.definition.activation_timeout_us)
        });
        lease.retry = Some(EstablishmentRetry {
            transcript_hash: establishment_hash(preface, hello_body),
            profile_fingerprint: fingerprint,
            deadline,
            maximum,
        });
        lease.grace_deadline = None;
        lease.machine.commit_welcome().map_err(|error| {
            io::Error::other(format!("lease establishment commit failed: {error:?}"))
        })?;
        lease.revision = lease.revision.saturating_add(1);
    }
    if let Err(error) = writer.write_record(messages::WELCOME, 0, &decided_welcome) {
        if let Some(key) = lease_key {
            if let Some((key, generation, deadline)) = suspend_session(&mut state, session_id, key)
            {
                spawn_lease_expiry(shared.clone(), key, session_id, generation, deadline);
            }
        } else {
            cleanup_session(&mut state, session_id);
        }
        return Err(error);
    }
    if let Some(key) = lease_key
        && let Some(lease) = state.leases.get(&key)
    {
        pane_leases::notify(
            &state,
            key,
            lease,
            if matches!(principal, Principal::Resume { .. }) {
                3
            } else {
                0
            },
        );
    }
    Ok((session_id, maximum))
}

#[derive(Debug)]
struct ControlError {
    code: u64,
    message: &'static str,
}

impl ControlError {
    fn bad(message: &'static str) -> Self {
        Self {
            code: messages::ERROR_BAD_MESSAGE,
            message,
        }
    }
    fn state(message: &'static str) -> Self {
        Self {
            code: messages::ERROR_BAD_STATE,
            message,
        }
    }
    fn missing(message: &'static str) -> Self {
        Self {
            code: messages::ERROR_NOT_FOUND,
            message,
        }
    }
}

type ControlReply = Option<(u16, u64, Vec<u8>)>;

fn is_idempotent_mutation(record_type: u16) -> bool {
    matches!(
        record_type,
        messages::SET_OBSERVATION
            | messages::CREATE_SESSION_LEASE
            | messages::REVOKE_SESSION_LEASE
            | messages::CREATE_SURFACE
            | messages::UPDATE_SURFACE
            | messages::DESTROY_SURFACE
            | messages::CREATE_TRACK
            | messages::DESTROY_TRACK
            | messages::ADVANCE_CHANNEL
            | messages::SET_AUDIO_GAIN
            | messages::ACTIVATE_TRACK
            | messages::BEGIN_TXN
            | messages::CREATE_NODE
            | messages::UPDATE_NODE
            | messages::DELETE_NODE
            | messages::ABORT_TXN
            | messages::COMMIT_TXN
            | messages::CANCEL_WAIT
            | messages::PLAY
            | messages::PAUSE
            | messages::FLUSH
            | messages::DRAIN
    )
}

fn mutation_fingerprint(record_type: u16, object_id: u64, envelope: &Envelope) -> [u8; 32] {
    let mut canonical = envelope.clone();
    canonical.request_id = 1;
    let mut digest = Sha256::new();
    digest.update(record_type.to_be_bytes());
    digest.update(object_id.to_be_bytes());
    if let Ok(encoded) = canonical.encode() {
        digest.update(encoded);
    }
    digest.finalize().into()
}

fn recorrelate_cached_reply(kind: u16, body: &[u8], request_id: u64) -> io::Result<Vec<u8>> {
    if kind == messages::ERROR {
        let mut error = messages::parse_error_reply(body).map_err(io::Error::other)?;
        error.request_id = request_id;
        return error.encode().map_err(io::Error::other);
    }
    let mut envelope = messages::decode_control(body)?;
    envelope.request_id = request_id;
    envelope.encode().map_err(io::Error::other)
}

/// Every live, `vector-scene-v1`-negotiated session belonging to `pane`. A pane ordinarily has
/// exactly one, but nothing here assumes that: two producers can authenticate against the same
/// pane, and each must be reachable independently.
fn overlay_sessions_for_pane(state: &State, pane: PaneId) -> Vec<u64> {
    state
        .sessions
        .iter()
        .filter(|(_, session)| {
            session.pane == pane
                && !session.closed
                && session.accepted_profiles.contains(registry::VECTOR_SCENE)
        })
        .map(|(id, _)| *id)
        .collect()
}

/// The logical-pixel rectangle a pane's overlay windows lay out against.
///
/// It is derived from the pane's own cell grid rather than set separately: the two would drift,
/// and an overlay window laid out against a stale viewport is placed wrong. `update_metrics`
/// already computes the pixel extent, so there is exactly one source of truth.
fn overlay_viewport(metrics: &Metrics) -> Option<vivid_protocol::overlay::wire::Viewport> {
    Some(vivid_protocol::overlay::wire::Viewport {
        width: vivid_protocol::vector::Scalar::new(f64::from(metrics.viewport_width)).ok()?,
        height: vivid_protocol::vector::Scalar::new(f64::from(metrics.viewport_height)).ok()?,
        scale_numerator: 1,
        scale_denominator: 1,
    })
}

impl VirtualVivid {
    /// Reports the host environment (appearance, font defaults, motion preference) a pane's
    /// overlay windows should match, and pushes the change to every negotiated session.
    pub fn set_overlay_environment(
        &self,
        pane: PaneId,
        environment: vivid_protocol::overlay::wire::Environment,
    ) {
        let mut state = lock(&self.state);
        state.overlays.set_environment(environment);
        let sessions = overlay_sessions_for_pane(&state, pane);
        flush_overlay_lanes(&mut state, &sessions);
    }

    /// Delivers a pointer event in viewport logical pixels to a pane's overlay windows. `button`
    /// is `(button, pressed)`. Returns whether any session's overlay consumed it.
    ///
    /// # Errors
    ///
    /// Returns an error if the coordinates cannot be represented as a protocol point.
    pub fn overlay_pointer(
        &self,
        pane: PaneId,
        x: f64,
        y: f64,
        button: Option<(u16, bool)>,
        modifiers: u32,
    ) -> io::Result<bool> {
        let position = vivid_protocol::vector::Point::new(x, y).map_err(io::Error::other)?;
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        let sessions = overlay_sessions_for_pane(&state, pane);
        let consumed = state
            .overlays
            .pointer(&sessions, position, button, modifiers, None);
        flush_overlay_lanes(&mut state, &sessions);
        Ok(consumed)
    }

    /// Delivers a pressure sample, as a device that has one reports.
    ///
    /// # Errors
    ///
    /// Returns an error if the coordinates or pressure cannot be represented by the
    /// protocol's bounded numeric types.
    pub fn overlay_pressure(
        &self,
        pane: PaneId,
        x: f64,
        y: f64,
        pressure: f64,
    ) -> io::Result<bool> {
        let position = vivid_protocol::vector::Point::new(x, y).map_err(io::Error::other)?;
        let pressure = vivid_protocol::vector::Scalar::new(pressure).map_err(io::Error::other)?;
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        let sessions = overlay_sessions_for_pane(&state, pane);
        let consumed = state
            .overlays
            .pointer(&sessions, position, None, 0, Some(pressure));
        flush_overlay_lanes(&mut state, &sessions);
        Ok(consumed)
    }

    /// Delivers a wheel delta in viewport logical pixels to a pane's overlay windows.
    ///
    /// # Errors
    ///
    /// Returns an error if the coordinates or scroll deltas cannot be represented by the
    /// protocol's bounded numeric types.
    pub fn overlay_wheel(
        &self,
        pane: PaneId,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: u32,
    ) -> io::Result<bool> {
        let position = vivid_protocol::vector::Point::new(x, y).map_err(io::Error::other)?;
        let scroll = vivid_protocol::overlay::Scroll {
            dx: vivid_protocol::vector::Scalar::new(dx).map_err(io::Error::other)?,
            dy: vivid_protocol::vector::Scalar::new(dy).map_err(io::Error::other)?,
            // A terminal reports wheel detents, not pixel-precise motion; the caller has already
            // converted them to logical pixels, which is exactly what `precise` being false means.
            precise: false,
            phase: vivid_protocol::overlay::ScrollPhase::Changed,
        };
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        let sessions = overlay_sessions_for_pane(&state, pane);
        let consumed = state.overlays.wheel(&sessions, position, scroll, modifiers);
        flush_overlay_lanes(&mut state, &sessions);
        Ok(consumed)
    }

    /// Delivers a physical key transition to a pane's overlay windows. `usage` is a USB HID
    /// keyboard-page usage. Escape dismissal is the host's policy, keyed off the usage.
    pub fn overlay_key(&self, pane: PaneId, usage: u32, down: bool, modifiers: u32) -> bool {
        self.overlay_key_event(pane, usage, down, false, modifiers)
    }

    pub fn overlay_has_focus(&self, pane: PaneId) -> bool {
        let state = lock(&self.state);
        state
            .overlays
            .focus_belongs_to(&overlay_sessions_for_pane(&state, pane))
    }

    pub fn overlay_key_event(
        &self,
        pane: PaneId,
        usage: u32,
        down: bool,
        repeat: bool,
        modifiers: u32,
    ) -> bool {
        let event = vivid_protocol::overlay::Event::Key {
            physical: usage,
            down,
            repeat,
            modifiers,
        };
        let escape = usage == 0x29;
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        let sessions = overlay_sessions_for_pane(&state, pane);
        let consumed = state.overlays.keyboard(&sessions, event, escape);
        flush_overlay_lanes(&mut state, &sessions);
        consumed
    }

    /// Delivers committed text to a pane's overlay windows, as a platform text-input path would
    /// after a key or an IME commit.
    pub fn overlay_text(&self, pane: PaneId, text: &str) -> bool {
        let event = vivid_protocol::overlay::Event::Text(text.to_owned());
        let mut state = lock(&self.state);
        overlay_input::maintain(&mut state);
        let sessions = overlay_sessions_for_pane(&state, pane);
        let consumed = state.overlays.keyboard(&sessions, event, false);
        flush_overlay_lanes(&mut state, &sessions);
        consumed
    }

    /// Gains or loses native pane focus, which cancels gestures and held input state in every
    /// overlay window of the pane.
    pub fn set_overlay_pane_focus(&self, pane: PaneId, focused: bool) {
        let mut state = lock(&self.state);
        let sessions = overlay_sessions_for_pane(&state, pane);
        state.overlays.set_pane_focus(pane, &sessions, focused);
        flush_overlay_lanes(&mut state, &sessions);
    }
}

fn dispatch_control_for_connection(
    shared: &Arc<Mutex<State>>,
    session_id: u64,
    record: &Record,
    connection: &Arc<Writer>,
) -> Result<ControlReply, ControlError> {
    if record.flags & !RECORD_OPTIONAL != 0 {
        return Err(ControlError::bad("unknown control record flags"));
    }
    let envelope = messages::decode_control(&record.body)
        .map_err(|_| ControlError::bad("invalid strict control envelope"))?;
    envelope
        .validate_request()
        .map_err(|_| ControlError::bad("request ID must be nonzero"))?;
    let request_id = envelope.request_id;
    let value = Value::Map(envelope.payload.clone());
    let mut state = lock(shared);
    overlay_input::maintain(&mut state);
    if !state.sessions.contains_key(&session_id) {
        return Err(ControlError::missing("session does not exist"));
    }
    if state
        .sessions
        .get(&session_id)
        .is_none_or(|session| session.closed || !Arc::ptr_eq(&session.writer, connection))
    {
        return Err(ControlError::state(
            "control connection is no longer current",
        ));
    }
    #[cfg(feature = "vector-audio")]
    native_audio::tick(&mut state);
    #[cfg(feature = "vector-video")]
    native_video::tick(&mut state);
    admit_session_post_hello(&mut state, session_id);
    let relay_action = record.record_type == messages::OVERLAY_ACTION
        && state.overlay_relay.action_route.is_some();
    if state.overlay_relay.enabled
        && (relay_action
            || matches!(
                record.record_type,
                messages::MEASURE_OVERLAY_TEXT
                    | messages::MEASURE_OVERLAY_TEXT_BATCH
                    | messages::RELEASE_OVERLAY_TEXT_LAYOUTS
                    | messages::SET_OVERLAY_EDITOR
                    | messages::SET_OVERLAY_TEXT_CONTEXT
                    | messages::SET_OVERLAY_CLIPBOARD
                    | messages::SET_OVERLAY_SEMANTICS
            ))
    {
        use vivid_protocol::overlay::wire::text::styled::{MeasureBatch, ReleaseLayouts};
        if state.overlay_relay.local_host_claimed && !state.overlay_relay.local_host_available {
            return Err(ControlError::state("native overlay host is unavailable"));
        }
        if record.body.len() > super::overlay_relay::MAX_OVERLAY_HOST_BODY {
            return Err(ControlError::bad(
                "overlay host request exceeds transport budget",
            ));
        }
        let profile = match record.record_type {
            messages::OVERLAY_ACTION => registry::TERMINAL_OVERLAY,
            messages::SET_OVERLAY_EDITOR | messages::MEASURE_OVERLAY_TEXT => registry::OVERLAY_TEXT,
            messages::SET_OVERLAY_TEXT_CONTEXT => registry::OVERLAY_EDITOR,
            messages::SET_OVERLAY_CLIPBOARD => registry::OVERLAY_CLIPBOARD,
            messages::SET_OVERLAY_SEMANTICS => registry::OVERLAY_A11Y,
            _ => registry::OVERLAY_TEXT_LAYOUT,
        };
        if !state
            .sessions
            .get(&session_id)
            .is_some_and(|session| session.accepted_profiles.contains(profile))
        {
            return Err(ControlError::state(
                "overlay host profile was not negotiated",
            ));
        }
        let mut clipboard = None;
        let mut publishes_document = false;
        let address = match record.record_type {
            messages::OVERLAY_ACTION => {
                let query = vivid_protocol::overlay::wire::Action::decode(record.object_id, &value)
                    .map_err(|_| ControlError::bad("invalid window action"))?;
                state
                    .overlays
                    .validate_action_request(session_id, query)
                    .map_err(ControlError::state)?;
                query.address
            }
            messages::MEASURE_OVERLAY_TEXT => {
                vivid_protocol::overlay::wire::text::MeasureText::decode(record.object_id, &value)
                    .map_err(|_| ControlError::bad("invalid text measurement request"))?
                    .address
            }
            messages::MEASURE_OVERLAY_TEXT_BATCH => {
                MeasureBatch::decode(record.object_id, &value)
                    .map_err(|_| ControlError::bad("invalid text measurement request"))?
                    .address
            }
            messages::RELEASE_OVERLAY_TEXT_LAYOUTS => {
                ReleaseLayouts::decode(record.object_id, &value)
                    .map_err(|_| ControlError::bad("invalid text layout release"))?
                    .address
            }
            messages::SET_OVERLAY_EDITOR => {
                state
                    .overlays
                    .set_editor_geometry(session_id, record.object_id, &envelope.payload)
                    .map_err(ControlError::state)?;
                vivid_protocol::overlay::wire::text::EditorGeometry::decode(
                    record.object_id,
                    &value,
                )
                .map_err(|_| ControlError::bad("invalid editor geometry"))?
                .address
            }
            messages::SET_OVERLAY_TEXT_CONTEXT => {
                if !state.overlays.document_host_available() {
                    return Err(ControlError::state(
                        "native document editing is unavailable",
                    ));
                }
                state
                    .overlays
                    .set_text_context(session_id, record.object_id, &envelope.payload)
                    .map_err(ControlError::state)?;
                let publication = vivid_protocol::overlay::wire::text::editor::SetContext::decode(
                    record.object_id,
                    &value,
                )
                .map_err(|_| ControlError::bad("invalid editor context"))?;
                publishes_document = publication.context.is_some();
                publication.address
            }
            messages::SET_OVERLAY_CLIPBOARD => {
                let request = state
                    .overlays
                    .validate_clipboard(session_id, record.object_id, &envelope.payload)
                    .map_err(ControlError::state)?;
                let address = request.address;
                clipboard = Some(overlay_clipboard::Grant::capture(
                    &state, session_id, request,
                )?);
                address
            }
            messages::SET_OVERLAY_SEMANTICS => {
                state
                    .overlays
                    .set_semantics(session_id, record.object_id, &envelope.payload)
                    .map_err(ControlError::state)?;
                vivid_protocol::overlay::wire::SetSemantics::decode(record.object_id, &value)
                    .map_err(|_| ControlError::bad("invalid semantics"))?
                    .address
            }
            _ => unreachable!(),
        };
        let key = SurfaceKey {
            session: session_id,
            context: address.context_id,
            surface: address.surface_id,
        };
        if state
            .surfaces
            .get(&key)
            .is_none_or(|surface| surface.state.generation.get() != address.generation)
        {
            return Err(ControlError::missing("overlay surface is absent or stale"));
        }
        if state.overlay_relay.pending.len() >= 64 {
            return Err(ControlError::state(
                "overlay host request capacity exhausted",
            ));
        }
        let measurement = (record.record_type == messages::MEASURE_OVERLAY_TEXT_BATCH)
            .then(|| MeasureBatch::decode(record.object_id, &value))
            .transpose()
            .map_err(|_| ControlError::bad("invalid text measurement request"))?;
        if measurement.as_ref().is_some_and(|query| {
            query
                .texts
                .iter()
                .any(|text| text.typography != Default::default())
        }) && !state.sessions.get(&session_id).is_some_and(|session| {
            session
                .accepted_profiles
                .contains(registry::OVERLAY_TYPOGRAPHY)
        }) {
            return Err(ControlError::state(
                "overlay typography profile was not negotiated",
            ));
        }
        let mut retained_layouts = Vec::new();
        if let Some(query) = measurement.as_ref().filter(|query| query.retain) {
            let current = state.overlay_layouts.get(&key);
            let reserved_count: usize = state
                .overlay_relay
                .reservations
                .values()
                .filter(|(surface, _, _)| {
                    surface.producer == session_id
                        && surface.context == key.context
                        && surface.surface == key.surface
                })
                .map(|(_, count, _)| count)
                .sum();
            if current.map_or(0, Vec::len) + reserved_count + query.texts.len() > 256 {
                return Err(ControlError::state(
                    "retained overlay layout limit exceeded",
                ));
            }
            let mut bytes = state
                .overlay_layouts
                .values()
                .flatten()
                .map(|layout| layout.body.len())
                .sum::<usize>()
                + state
                    .overlay_relay
                    .reservations
                    .values()
                    .map(|(_, _, bytes)| bytes)
                    .sum::<usize>();
            for text in &query.texts {
                let single = MeasureBatch {
                    address,
                    texts: vec![text.clone()],
                    retain: true,
                };
                let body = Envelope::new(
                    1,
                    single
                        .payload()
                        .map_err(|_| ControlError::bad("invalid text"))?,
                )
                .encode()
                .map_err(|_| ControlError::bad("invalid text"))?;
                bytes = bytes
                    .checked_add(body.len())
                    .ok_or_else(|| ControlError::state("layout budget overflow"))?;
                if bytes > super::overlay_relay::MAX_RETAINED_LAYOUT_BYTES {
                    return Err(ControlError::state("retained layout byte limit exceeded"));
                }
                state.overlay_relay.next_layout = state
                    .overlay_relay
                    .next_layout
                    .checked_add(1)
                    .ok_or_else(|| ControlError::state("layout ID exhausted"))?;
                retained_layouts.push(super::OverlayLayout {
                    id: state.overlay_relay.next_layout,
                    body,
                });
            }
        }
        let id = state
            .overlay_relay
            .next_id
            .checked_add(1)
            .ok_or_else(|| ControlError::state("overlay host request ID exhausted"))?;
        state.overlay_relay.next_id = id;
        let host_request = super::OverlayHostRequest {
            id,
            surface: BridgeSurfaceKey {
                producer: session_id,
                context: address.context_id,
                surface: address.surface_id,
            },
            record_type: record.record_type,
            body: record.body.clone(),
            layout_ids: retained_layouts.iter().map(|layout| layout.id).collect(),
        };
        let action_grant = relay_action
            .then(|| overlay_actions::Grant::capture(&state, &host_request))
            .transpose()?;
        state.overlay_relay.reservations.insert(
            id,
            (
                BridgeSurfaceKey {
                    producer: session_id,
                    context: key.context,
                    surface: key.surface,
                },
                retained_layouts.len(),
                retained_layouts
                    .iter()
                    .map(|layout| layout.body.len())
                    .sum(),
            ),
        );
        let (sender, receiver) = mpsc::sync_channel(1);
        let document = publishes_document
            .then(|| capture_document_target(shared, &state, host_request.surface))
            .flatten();
        state.overlay_relay.pending.insert(
            id,
            super::overlay_relay::PendingRequest {
                reply: sender,
                document,
            },
        );
        if let Some(clipboard) = clipboard {
            state.overlay_relay.clipboard.insert(id, clipboard);
        }
        if let Some(grant) = action_grant {
            state.overlay_relay.actions.insert(id, grant);
        }
        state.overlay_relay.queued.push_back(host_request);
        let action_deadline = state
            .overlay_relay
            .actions
            .get(&id)
            .map(overlay_actions::Grant::deadline);
        let wakeup = state.media_wakeup.clone();
        drop(state);
        if let Some(wakeup) = wakeup {
            wakeup();
        }
        // This is a bounded host worker, never the control reader or the global state lock.
        let remaining = action_deadline.map_or(Duration::from_secs(10), |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        let response = receiver.recv_timeout(remaining);
        let mut state = lock(shared);
        state.overlay_relay.pending.remove(&id);
        state.overlay_relay.reservations.remove(&id);
        state.overlay_relay.clipboard.remove(&id);
        let action_grant = state.overlay_relay.actions.remove(&id);
        state
            .overlay_relay
            .queued
            .retain(|request| request.id != id);
        let body = response
            .map_err(|_| ControlError::state("overlay host request timed out"))?
            .map_err(|_| ControlError::state("outer overlay host refused request"))?;
        if state
            .sessions
            .get(&session_id)
            .is_none_or(|session| session.closed || !Arc::ptr_eq(&session.writer, connection))
        {
            return Err(ControlError::state(
                "control connection changed during host request",
            ));
        }
        if state
            .surfaces
            .get(&key)
            .is_none_or(|surface| surface.state.generation.get() != address.generation)
        {
            return Err(ControlError::missing(
                "overlay surface disappeared during host request",
            ));
        }
        let response = messages::decode_control(&body)
            .map_err(|_| ControlError::bad("invalid outer overlay reply"))?;
        if relay_action {
            if !action_grant
                .as_ref()
                .is_some_and(|grant| grant.claimed && !grant.expired())
            {
                return Err(ControlError::state("window action was not admitted"));
            }
            if !response.payload.is_empty() {
                return Err(ControlError::bad("invalid window-action acknowledgement"));
            }
            let action = vivid_protocol::overlay::wire::Action::decode(record.object_id, &value)
                .map_err(|_| ControlError::bad("invalid window action"))?;
            state
                .overlays
                .acknowledge_action_request(
                    session_id,
                    action,
                    action_grant
                        .as_ref()
                        .and_then(|grant| grant.centered_bounds),
                    action_grant
                        .as_ref()
                        .is_some_and(|grant| grant.closed_observed),
                )
                .map_err(ControlError::state)?;
            advance_projection(&mut state);
        } else if let Some(query) = measurement {
            let answer = vivid_protocol::overlay::wire::text::styled::BatchMeasured::decode(
                address,
                &Value::Map(response.payload.clone()),
            )
            .map_err(|_| ControlError::bad("invalid outer measurement"))?;
            if answer.layouts.len() != query.texts.len() {
                return Err(ControlError::bad("outer measurement count mismatch"));
            }
            for (index, ((id, metrics), text)) in
                answer.layouts.iter().zip(&query.texts).enumerate()
            {
                if *id != retained_layouts.get(index).map_or(0, |layout| layout.id) {
                    return Err(ControlError::bad("outer layout identity mismatch"));
                }
                metrics
                    .validate_text(&text.text())
                    .map_err(|_| ControlError::bad("invalid outer text geometry"))?;
            }
            state
                .overlay_layouts
                .entry(key)
                .or_default()
                .extend(retained_layouts);
            advance_projection(&mut state);
        } else if record.record_type == messages::MEASURE_OVERLAY_TEXT {
            let query =
                vivid_protocol::overlay::wire::text::MeasureText::decode(record.object_id, &value)
                    .map_err(|_| ControlError::bad("invalid text measurement request"))?;
            let metrics = vivid_protocol::overlay::wire::text::TextMeasurement::decode(
                address,
                &Value::Map(response.payload.clone()),
            )
            .map_err(|_| ControlError::bad("invalid outer text measurement"))?;
            metrics
                .validate_text(&query.text.text)
                .map_err(|_| ControlError::bad("invalid outer text geometry"))?;
        } else if record.record_type == messages::RELEASE_OVERLAY_TEXT_LAYOUTS {
            let release = ReleaseLayouts::decode(record.object_id, &value)
                .map_err(|_| ControlError::bad("invalid layout release"))?;
            state
                .released_overlay_layouts
                .extend(release.ids.into_iter().map(|id| (key, id)));
            prune_overlay_layouts(&mut state, key);
            advance_projection(&mut state);
        }
        let kind = match record.record_type {
            messages::MEASURE_OVERLAY_TEXT_BATCH => messages::OVERLAY_TEXT_BATCH_MEASURED,
            messages::MEASURE_OVERLAY_TEXT => messages::OVERLAY_TEXT_MEASURED,
            _ => messages::OK,
        };
        return Ok(Some((
            kind,
            record.object_id,
            Envelope::new(request_id, response.payload)
                .encode()
                .map_err(|_| ControlError::bad("invalid outer overlay reply"))?,
        )));
    }
    let projection_revision_before = state.projection_revision;
    if is_idempotent_mutation(record.record_type)
        && envelope.idempotency_key.is_some()
        && pane_leases::check_count(&state, session_id, Resource::IdempotencyEntries, || 1).is_err()
    {
        return Err(ControlError {
            code: messages::ERROR_LIMIT_EXCEEDED,
            message: "idempotency capacity is exhausted",
        });
    }
    let mutation_cache = if is_idempotent_mutation(record.record_type) {
        envelope.idempotency_key.map(|key| {
            (
                key,
                mutation_fingerprint(record.record_type, record.object_id, &envelope),
            )
        })
    } else {
        None
    };
    if let Some((key, fingerprint)) = mutation_cache
        && let Some(cached) = state.idempotency.get(&(session_id, key))
    {
        if cached.fingerprint != fingerprint {
            return Err(ControlError::bad(
                "idempotency key was reused with different mutation bytes",
            ));
        }
        let body = recorrelate_cached_reply(cached.record_type, &cached.body, request_id)
            .map_err(|_| ControlError::bad("cached mutation reply is invalid"))?;
        return Ok(Some((cached.record_type, cached.object_id, body)));
    }
    #[cfg(feature = "vector-audio")]
    if let Some((key, fingerprint)) = mutation_cache
        && let Some(pending) = state.audio_drains.get(&(session_id, key))
        && pending.fingerprint != fingerprint
    {
        return Err(ControlError::bad(
            "idempotency key changed during audio DRAIN",
        ));
    }
    if is_idempotent_mutation(record.record_type) {
        state.sessions[&session_id]
            .status_revision
            .check_advance()
            .map_err(|_| ControlError::state("session revision exhausted"))?;
    }
    if record.record_type == messages::DRAIN
        && state.timed_track_held(track_key_from_value(session_id, &value)?)
    {
        return Err(ControlError {
            code: messages::ERROR_NOT_VISIBLE,
            message: "timed surface is held",
        });
    }
    #[cfg(feature = "vector-audio")]
    if record.record_type == messages::DRAIN {
        let key = track_key_from_value(session_id, &value)?;
        let pending = mutation_cache
            .is_some_and(|(id, _)| state.audio_drains.contains_key(&(session_id, id)));
        if pending
            || state
                .tracks
                .get(&key)
                .is_some_and(|t| t.audio_reservation.is_some())
        {
            StrictMap::new("audio DRAIN", &value, &[0, 1, 2])
                .map_err(|_| ControlError::bad("invalid audio DRAIN"))?;
            match native_audio::prepare_drain(
                &mut state,
                shared,
                key,
                request_id,
                record.object_id,
                mutation_cache,
            )? {
                native_audio::DrainAdmission::Complete => {}
                native_audio::DrainAdmission::Joined => return Ok(None),
                native_audio::DrainAdmission::Start(wait) => {
                    drop(state);
                    wait.spawn()?;
                    return Ok(None);
                }
            }
        }
    }
    let reply = match record.record_type {
        messages::SET_FILE_DROP_BINDING
        | messages::WITHDRAW_FILE_DROP_BINDING
        | messages::ACCEPT_FILE_DROP
        | messages::CANCEL_FILE_DROP
        | messages::QUERY_FILE_DROP
        | messages::ADVANCE_FILE_TRANSFER => {
            let (kind, object, fields) =
                bridge_file_drop::control(&mut state, session_id, record, &value)?;
            (kind, object, Envelope::new(request_id, fields).encode())
        }
        messages::CREATE_SESSION_LEASE => {
            let payload = pane_leases::create(&mut state, session_id, record.object_id, &value)?;
            (
                messages::SESSION_LEASE_READY,
                record.object_id,
                Envelope::new(request_id, payload).encode(),
            )
        }
        messages::REVOKE_SESSION_LEASE => {
            pane_leases::revoke(&mut state, session_id, record.object_id, &value)?;
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::QUERY_SESSION => {
            let page = session_status::query(
                &mut state,
                session_id,
                record.object_id,
                request_id,
                &value,
            )?;
            (
                messages::SESSION_STATUS,
                0,
                Envelope::new(request_id, page).encode(),
            )
        }
        messages::PING => (
            messages::PONG,
            0,
            crate::wire::pong_body(request_id, envelope.payload),
        ),
        messages::GOODBYE => (messages::OK, 0, Ok(messages::ok(request_id))),
        messages::SET_OBSERVATION => (messages::OK, 0, Ok(messages::ok(request_id))),
        messages::CREATE_SURFACE => {
            let definition = SurfaceDefinition::decode_create(record.object_id, &value)
                .map_err(|_| ControlError::bad("invalid surface definition"))?;
            validate_surface_for_target(state.config.target.as_ref(), &definition)?;
            require_root_context(&state, session_id, definition.context_id)?;
            let key = SurfaceKey {
                session: session_id,
                context: definition.context_id,
                surface: definition.surface_id,
            };
            if state.surfaces.contains_key(&key) {
                return Err(ControlError::state("surface identity is already live"));
            }
            pane_leases::check_count(&state, session_id, Resource::Surfaces, || {
                state
                    .surfaces
                    .keys()
                    .filter(|k| k.session == session_id)
                    .count()
                    + 1
            })?;
            let surface =
                SurfaceState::new(definition).map_err(|_| ControlError::bad("invalid surface"))?;
            let payload = surface_ready_payload(key, &surface);
            state.surfaces.insert(
                key,
                SurfaceEntry {
                    state: surface,
                    active_slots: HashMap::new(),
                    hold: None,
                    #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
                    native_checkpoint: native_hold::Checkpoint::default(),
                },
            );
            advance_projection(&mut state);
            (
                messages::SURFACE_READY,
                record.object_id,
                Envelope::new(request_id, payload).encode(),
            )
        }
        messages::UPDATE_SURFACE => {
            let map = StrictMap::new(
                "UPDATE_SURFACE",
                &value,
                &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
            )
            .map_err(|_| ControlError::bad("invalid surface update"))?;
            let key = surface_key_from_map(session_id, &map)?;
            let current = state
                .surfaces
                .get(&key)
                .ok_or_else(|| ControlError::missing("surface does not exist"))?;
            let replacement = SurfaceDefinition {
                context_id: key.context,
                surface_id: key.surface,
                semantic_profile: current.state.definition.semantic_profile.clone(),
                coordinate_model: current.state.definition.coordinate_model,
                logical_width: required_u64(&map, 4)?,
                logical_height: required_u64(&map, 5)?,
                scale_numerator: required_u64(&map, 6)?,
                scale_denominator: required_u64(&map, 7)?,
                rotation: u16::try_from(required_u64(&map, 8)?)
                    .map_err(|_| ControlError::bad("invalid rotation"))?,
                descriptor: SurfaceDescriptor::from_value(
                    map.required(9)
                        .map_err(|_| ControlError::bad("missing descriptor"))?,
                )
                .map_err(|_| ControlError::bad("invalid descriptor"))?,
                policy: required_u64(&map, 10)?,
                profile_parameters: map
                    .required_map(11)
                    .map_err(|_| ControlError::bad("invalid profile parameters"))?
                    .to_vec(),
            };
            validate_surface_for_target(state.config.target.as_ref(), &replacement)?;
            let mut updated = current.state.clone();
            updated
                .replace_mutable(
                    SurfaceRevision::new(required_u64(&map, 2)?),
                    SurfaceGeneration::new(required_u64(&map, 3)?),
                    replacement,
                )
                .map_err(|_| ControlError::state("stale surface revision or generation"))?;
            if updated.generation != state.surfaces[&key].state.generation {
                bridge_file_drop::retire_surface(&mut state, key);
                desktop_input::invalidate_surface(&mut state, key, 4);
                for (track_key, track) in &mut state.tracks {
                    if track_key.surface == key {
                        track.state.milestones &= !MILESTONE_PRESENTED;
                        track.outer_presented = false;
                        track.native_visual_presented = track
                            .native_visual_presented
                            .map(|_| (track.state.channel_generation, 0, 0));
                    }
                }
            }
            state
                .surfaces
                .get_mut(&key)
                .expect("validated surface")
                .state = updated;
            advance_projection(&mut state);
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::DESTROY_SURFACE => {
            let map = StrictMap::new("surface identity", &value, &[0, 1])
                .map_err(|_| ControlError::bad("invalid surface identity"))?;
            let key = surface_key_from_map(session_id, &map)?;
            desktop_input::invalidate_surface(&mut state, key, 3);
            if state.surfaces.remove(&key).is_none() {
                return Err(ControlError::missing("surface does not exist"));
            }
            remove_surface_children(&mut state, key);
            advance_projection(&mut state);
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::QUERY_SURFACE => {
            let map = StrictMap::new("surface identity", &value, &[0, 1])
                .map_err(|_| ControlError::bad("invalid surface identity"))?;
            let key = surface_key_from_map(session_id, &map)?;
            let surface = state
                .surfaces
                .get(&key)
                .ok_or_else(|| ControlError::missing("surface does not exist"))?;
            (
                messages::SURFACE_STATUS,
                record.object_id,
                Envelope::new(request_id, surface_status_payload(key, surface)).encode(),
            )
        }
        messages::PROBE_TRACK_CONFIG => {
            let configuration = TrackConfiguration::decode(0, &value, true)
                .map_err(|_| ControlError::bad("invalid track probe"))?;
            let supported = supports_track(&configuration, state.overlays.local_native())
                && raster_capacity_available(&state, &configuration)
                && (configuration.direction != crate::TrackDirection::Uplink
                    || state
                        .sessions
                        .get(&session_id)
                        .is_some_and(|s| s.accepted_profiles.contains(registry::AUDIO_INPUT)))
                && (!matches!(configuration.kind, KindConfiguration::VectorScene(_))
                    || state
                        .sessions
                        .get(&session_id)
                        .is_some_and(|s| s.accepted_profiles.contains(registry::VECTOR_SCENE)));
            #[cfg(feature = "vector-video")]
            let supported = supported && native_video::admissible(&state, &configuration);
            #[cfg(feature = "vector-audio")]
            let supported = supported && native_audio::admissible(&state, &configuration);
            (
                messages::TRACK_SUPPORT,
                0,
                Envelope::new(
                    request_id,
                    vec![
                        (0, Value::Bool(supported)),
                        (
                            1,
                            Value::Text(if supported {
                                if cfg!(feature = "vector-video")
                                    && state.overlays.local_native()
                                    && matches!(configuration.kind, KindConfiguration::Video(_))
                                {
                                    if configuration.mode == TrackMode::Timed {
                                        "native-ffmpeg-timed-srgb".into()
                                    } else {
                                        "native-ffmpeg-live-srgb".into()
                                    }
                                } else if cfg!(feature = "vector-audio")
                                    && state.overlays.local_native()
                                    && matches!(configuration.kind, KindConfiguration::Audio(_))
                                    && configuration.direction == crate::TrackDirection::Downlink
                                {
                                    "native-ffmpeg-audio".into()
                                } else {
                                    "vvmux-relay".into()
                                }
                            } else {
                                "unsupported".into()
                            }),
                        ),
                        (2, Value::Unsigned(1)),
                        (
                            3,
                            Value::Map(configuration.payload(true).unwrap_or_default()),
                        ),
                    ],
                )
                .encode(),
            )
        }
        messages::CREATE_TRACK => {
            let configuration = TrackConfiguration::decode(record.object_id, &value, false)
                .map_err(|_| ControlError::bad("invalid track configuration"))?;
            let surface = SurfaceKey {
                session: session_id,
                context: configuration.context_id,
                surface: configuration.surface_id,
            };
            if !state.surfaces.contains_key(&surface) {
                return Err(ControlError::missing("owning surface does not exist"));
            }
            let supported = supports_track(&configuration, state.overlays.local_native());
            #[cfg(feature = "vector-audio")]
            let supported = supported
                && (!state.overlays.local_native()
                    || !matches!(configuration.kind, KindConfiguration::Audio(_))
                    || configuration.direction == crate::TrackDirection::Uplink
                    || state.audio_host);
            if !supported
                || (configuration.direction == crate::TrackDirection::Uplink
                    && !state
                        .sessions
                        .get(&session_id)
                        .is_some_and(|s| s.accepted_profiles.contains(registry::AUDIO_INPUT)))
                || (matches!(configuration.kind, KindConfiguration::VectorScene(_))
                    && !state
                        .sessions
                        .get(&session_id)
                        .is_some_and(|s| s.accepted_profiles.contains(registry::VECTOR_SCENE)))
            {
                return Err(ControlError {
                    code: messages::ERROR_UNSUPPORTED_CONFIG,
                    message: "track configuration is unsupported",
                });
            }
            let key = TrackKey {
                surface,
                track: configuration.track_id,
            };
            if state.tracks.contains_key(&key) {
                return Err(ControlError::state("track identity is already live"));
            }
            pane_leases::check_track(&state, session_id, &configuration)?;
            let is_vector_scene = matches!(configuration.kind, KindConfiguration::VectorScene(_));
            if state.tracks.len() >= state.config.media.max_sources {
                return Err(ControlError {
                    code: messages::ERROR_LIMIT_EXCEEDED,
                    message: "track capacity is exhausted",
                });
            }
            if !raster_capacity_available(&state, &configuration) {
                return Err(ControlError {
                    code: messages::ERROR_LIMIT_EXCEEDED,
                    message: "aggregate retained raster canvas budget is exhausted",
                });
            }
            let track_state = TrackState::new();
            #[cfg(feature = "vector-audio")]
            let audio_reservation = if state.overlays.local_native()
                && configuration.direction == crate::TrackDirection::Downlink
                && matches!(configuration.kind, KindConfiguration::Audio(_))
            {
                Some(
                    native_audio::reserve(&mut state, &configuration).map_err(|_| {
                        ControlError {
                            code: messages::ERROR_LIMIT_EXCEEDED,
                            message: "native audio resource capacity exhausted",
                        }
                    })?,
                )
            } else {
                None
            };
            #[cfg(feature = "vector-video")]
            let video_reservation = if state.overlays.local_native()
                && matches!(configuration.kind, KindConfiguration::Video(_))
            {
                Some(
                    native_video::reserve(&mut state, &configuration).map_err(|_| {
                        ControlError {
                            code: messages::ERROR_LIMIT_EXCEEDED,
                            message: "native video resource capacity exhausted",
                        }
                    })?,
                )
            } else {
                None
            };
            let payload = track_ready_payload(key, &configuration, &track_state);
            state.tracks.insert(
                key,
                TrackEntry {
                    #[cfg(feature = "vector-audio")]
                    audio_reservation,
                    #[cfg(feature = "vector-audio")]
                    native_audio: None,
                    #[cfg(feature = "vector-audio")]
                    audio_play_serial: 0,
                    #[cfg(feature = "vector-video")]
                    native_video: None,
                    #[cfg(all(feature = "vector-video", feature = "vector-audio"))]
                    live_video_pending: None,
                    #[cfg(all(feature = "vector-video", feature = "vector-audio"))]
                    live_video_scope: None,
                    #[cfg(feature = "vector-video")]
                    video_playback: native_video::playback_for(&video_reservation),
                    #[cfg(feature = "vector-video")]
                    video_reservation,
                    #[cfg(feature = "vector-video")]
                    native_frame_serial: 0,
                    #[cfg(feature = "vector-video")]
                    video_drained: None,
                    microphone: None,
                    configuration,
                    state: track_state,
                    incarnation: Arc::new(()),
                    decoder_reset_serial: 1,
                    hold_pause_decoder: None,
                    flush_pending_channel_advance: false,
                    channel_advance_pending_flush: false,
                    audio_gain: AudioGain::UNITY,
                    channel_writer: None,
                    retained: None,
                    retained_raster: None,
                    retained_vector: Default::default(),
                    playing: false,
                    play_request: PlayRequest::baseline(),
                    eos_epoch: None,
                    last_record_sequence: 0,
                    last_pts_us: 0,
                    outer_presented: false,
                    native_visual_presented: None,
                    accepted_surface_generation: None,
                    outer_position: None,
                    recovery_pending: true,
                    recovery_requested: false,
                    resume_flush_serial: None,
                    recovery_minimum_epoch: 0,
                    projection_blocked: false,
                    discard_blocked_for_recovery: false,
                    gate_linked_audio_for_recovery: false,
                    resume_after_pts_us: None,
                    causation_id: envelope.causation_id,
                },
            );
            if is_vector_scene {
                state.overlays.note_track(
                    session_id,
                    key.track,
                    key.surface.context,
                    key.surface.surface,
                );
            }
            advance_projection(&mut state);
            (
                messages::TRACK_READY,
                record.object_id,
                Envelope::new(request_id, payload).encode(),
            )
        }
        messages::DESTROY_TRACK => {
            let key = track_key_from_value(session_id, &value)?;
            remove_track(&mut state, key)?;
            advance_projection(&mut state);
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::QUERY_TRACK => {
            #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
            native_hold::tick(&mut state);
            let key = track_key_from_value(session_id, &value)?;
            let gain_supported = state
                .sessions
                .get(&session_id)
                .is_some_and(|session| session.accepted_profiles.contains(registry::AUDIO_GAIN));
            let track = state
                .tracks
                .get(&key)
                .ok_or_else(|| ControlError::missing("track does not exist"))?;
            let mut payload = track_status_payload(key, track, gain_supported);
            if let Some(hold) = state
                .surfaces
                .get(&key.surface)
                .and_then(|surface| surface.hold.as_ref())
            {
                payload.push((
                    24,
                    Value::Map(
                        hold.payload()
                            .map_err(|_| ControlError::state("invalid hold state"))?,
                    ),
                ));
            }
            (
                messages::TRACK_STATUS,
                record.object_id,
                Envelope::new(request_id, payload).encode(),
            )
        }
        messages::ADVANCE_CHANNEL => {
            let advance = vivid_protocol::track::AdvanceChannel::decode(&value)
                .map_err(|_| ControlError::bad("invalid channel advance"))?;
            let key = track_key(
                session_id,
                advance.context_id,
                advance.surface_id,
                advance.track_id,
            );
            let reason = advance.reason;
            let (generation, revision) = {
                let track = state
                    .tracks
                    .get_mut(&key)
                    .ok_or_else(|| ControlError::missing("track does not exist"))?;
                track
                    .state
                    .advance_channel(advance.current_generation, advance.next_generation)
                    .map_err(|_| ControlError::state("channel advance is stale"))?;
                if track.flush_pending_channel_advance {
                    track.flush_pending_channel_advance = false;
                } else {
                    track.resume_flush_serial = None;
                    track.decoder_reset_serial = track
                        .decoder_reset_serial
                        .checked_add(1)
                        .ok_or_else(|| ControlError::state("decoder reset serial exhausted"))?;
                    track.channel_advance_pending_flush = true;
                }
                track.channel_writer = None;
                #[cfg(feature = "vector-audio")]
                native_audio::clear(track);
                #[cfg(feature = "vector-video")]
                {
                    native_video::clear(track);
                }
                track.hold_pause_decoder = None;
                track.eos_epoch = None;
                track.outer_position = None;
                track.microphone.take();
                track.recovery_pending = true;
                track.recovery_requested = false;
                track.discard_blocked_for_recovery = false;
                // A timeline discontinuity carrying a causation ID is an explicit linked-track
                // reset group. Snapshots expose that direct cause so a terminating gateway can
                // wait for the matching linked members instead of projecting half a seek.
                track.causation_id = (reason
                    == vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY)
                    .then_some(envelope.causation_id)
                    .flatten();
                (
                    track.state.channel_generation.get(),
                    track.state.revision.get(),
                )
            };
            // Forwarded scenes belong to the retired channel even if physical
            // outcomes are still queued. They cannot reserve replacement capacity.
            if let Ok(window) = super::overlay_host::owner(key.surface.session)
                .context(key.surface.context)
                .and_then(|context| context.surface(key.surface.surface))
            {
                state.overlays.forget_presentation_track(window, key.track);
                flush_overlay_lane(&mut state, session_id);
            }
            // Actor-queued records were admitted under the retired generation. Removing their
            // delivery identities makes the actor drop their event shells instead of forwarding
            // them after the replacement projection is acknowledged.
            retire_track_deliveries(&mut state, key);
            advance_projection(&mut state);
            (
                messages::CHANNEL_ADVANCED,
                record.object_id,
                Envelope::new(
                    request_id,
                    vec![
                        (0, Value::Unsigned(key.surface.context)),
                        (1, Value::Unsigned(key.surface.surface)),
                        (2, Value::Unsigned(key.track)),
                        (3, Value::Unsigned(generation)),
                        (4, Value::Unsigned(CHANNEL_OPEN_DEADLINE_US)),
                        (5, Value::Unsigned(revision)),
                    ],
                )
                .encode(),
            )
        }
        messages::SET_AUDIO_GAIN => {
            if !state
                .sessions
                .get(&session_id)
                .is_some_and(|session| session.accepted_profiles.contains(registry::AUDIO_GAIN))
            {
                return Err(ControlError {
                    code: messages::ERROR_UNSUPPORTED_PROFILE,
                    message: "audio-gain-v1 was not negotiated",
                });
            }
            let request = vivid_protocol::track::SetAudioGain::decode(&value)
                .map_err(|_| ControlError::bad("invalid audio gain or gain above 200 percent"))?;
            let key = track_key(
                session_id,
                request.context_id,
                request.surface_id,
                request.track_id,
            );
            let gain = request.gain;
            let track = state
                .tracks
                .get_mut(&key)
                .ok_or_else(|| ControlError::missing("track does not exist"))?;
            if !matches!(track.configuration.kind, KindConfiguration::Audio(_)) {
                return Err(ControlError::state("audio gain requires an audio track"));
            }
            track.audio_gain = gain;
            track.state.revision = track
                .state
                .revision
                .advance()
                .map_err(|_| ControlError::state("track revision exhausted"))?;
            advance_projection(&mut state);
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::ACTIVATE_TRACK => {
            let activation = vivid_protocol::track::ActivateTrack::decode(&value)
                .map_err(|_| ControlError::bad("invalid activation"))?;
            let surface_key = SurfaceKey {
                session: session_id,
                context: activation.context_id,
                surface: activation.surface_id,
            };
            let expected_revision = activation.expected_surface_revision;
            let mut active = HashMap::new();
            for binding in &activation.bindings {
                let slot = binding.slot;
                let track_id = binding.track_id;
                if track_id == 0 {
                    continue;
                }
                let track = state
                    .tracks
                    .get(&TrackKey {
                        surface: surface_key,
                        track: track_id,
                    })
                    .ok_or_else(|| ControlError::missing("activation track is absent"))?;
                if track.configuration.direction == crate::TrackDirection::Uplink
                    || track.configuration.slot != slot
                    || track.state.channel_generation != binding.channel_generation
                    || track.state.milestones & binding.required_milestone == 0
                {
                    return Err(ControlError::state(
                        "activation generation or milestone is not ready",
                    ));
                }
                active.insert(slot, track_id);
            }
            #[cfg(feature = "vector-audio")]
            native_audio::validate_activation(&state, surface_key, &active).map_err(|_| {
                ControlError::state(
                    "native A/V activation requires matching modes and timed intent",
                )
            })?;
            let surface = state
                .surfaces
                .get_mut(&surface_key)
                .ok_or_else(|| ControlError::missing("surface does not exist"))?;
            if surface.state.revision != expected_revision {
                return Err(ControlError::state("surface activation revision is stale"));
            }
            surface.state.revision = surface
                .state
                .revision
                .advance()
                .map_err(|_| ControlError::state("surface revision exhausted"))?;
            surface.active_slots = active.clone();
            let surface_revision = surface.state.revision;
            let mut active_payload = active
                .iter()
                .map(|(slot, track)| (*slot, Value::Unsigned(*track)))
                .collect::<Vec<_>>();
            active_payload.sort_by_key(|(slot, _)| *slot);
            advance_projection(&mut state);
            (
                messages::TRACK_ACTIVATED,
                record.object_id,
                Envelope::new(
                    request_id,
                    vec![
                        (0, Value::Unsigned(surface_key.context)),
                        (1, Value::Unsigned(surface_key.surface)),
                        (2, Value::Map(active_payload)),
                        (3, Value::Unsigned(surface_revision.get())),
                        (4, Value::Unsigned(surface_revision.get())),
                    ],
                )
                .encode(),
            )
        }
        messages::BEGIN_TXN => {
            let begin = vivid_protocol::scene::BeginTxn::decode(&value)
                .map_err(|_| ControlError::bad("invalid transaction"))?;
            let context = begin.context_id;
            require_root_context(&state, session_id, context)?;
            let transaction = begin.transaction_id;
            pane_leases::check_count(&state, session_id, Resource::OpenSceneTransactions, || {
                state
                    .transactions
                    .keys()
                    .filter(|k| k.0 == session_id)
                    .count()
                    + 1
            })?;
            if state
                .transactions
                .insert((session_id, context, transaction), Vec::new())
                .is_some()
            {
                return Err(ControlError::state("transaction is already live"));
            }
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::CREATE_NODE | messages::UPDATE_NODE => {
            let transaction = envelope
                .transaction_id
                .ok_or_else(|| ControlError::bad("node mutation omits transaction"))?;
            let node = ProtocolSceneNode::decode(record.object_id, &value)
                .map_err(|_| ControlError::bad("invalid scene node"))?;
            let key = (session_id, node.owning_context_id, transaction);
            let pending = state
                .transactions
                .get_mut(&key)
                .ok_or_else(|| ControlError::missing("transaction does not exist"))?;
            pending.push(if record.record_type == messages::CREATE_NODE {
                NodeMutation::Create(node)
            } else {
                NodeMutation::Update(node)
            });
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::DELETE_NODE => {
            let transaction = envelope
                .transaction_id
                .ok_or_else(|| ControlError::bad("node deletion omits transaction"))?;
            let delete = vivid_protocol::scene::DeleteNode::decode(&value)
                .map_err(|_| ControlError::bad("invalid node deletion"))?;
            let context = delete.context_id;
            let node = delete.node_id;
            let pending = state
                .transactions
                .get_mut(&(session_id, context, transaction))
                .ok_or_else(|| ControlError::missing("transaction does not exist"))?;
            pending.push(NodeMutation::Delete(NodeKey {
                session: session_id,
                context,
                node,
            }));
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::ABORT_TXN => {
            let transaction = envelope.transaction_id.unwrap_or(record.object_id);
            state
                .transactions
                .retain(|(session, _, txn), _| *session != session_id || *txn != transaction);
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::COMMIT_TXN => {
            let transaction = envelope.transaction_id.unwrap_or(record.object_id);
            let session = state
                .sessions
                .get(&session_id)
                .ok_or_else(|| ControlError::missing("session does not exist"))?;
            // The two preconditions carry different registered codes and different producer
            // recoveries: a moved target is re-planned against the announcement that caused it,
            // while a failed revision precondition needs the scene re-read. Reporting both as one
            // makes a producer retry a commit that can never succeed.
            if envelope.expected_target_generation != Some(session.target_generation.get()) {
                return Err(ControlError {
                    code: messages::ERROR_STALE_TARGET_GENERATION,
                    message: "scene commit names a stale target generation",
                });
            }
            if envelope
                .preconditions
                .iter()
                .find_map(|(key, value)| (*key == 0).then(|| value.as_u64()).flatten())
                != Some(session.scene_revision.get())
            {
                return Err(ControlError {
                    code: messages::ERROR_PRECONDITION_FAILED,
                    message: "scene commit names a stale scene revision",
                });
            }
            let transaction_key = state
                .transactions
                .keys()
                .find(|(session, _, txn)| *session == session_id && *txn == transaction)
                .copied()
                .ok_or_else(|| ControlError::missing("transaction does not exist"))?;
            let pending = state
                .transactions
                .get(&transaction_key)
                .cloned()
                .unwrap_or_default();
            validate_node_mutations(&state, session_id, &pending)?;
            let session = state
                .sessions
                .get_mut(&session_id)
                .ok_or_else(|| ControlError::missing("session does not exist"))?;
            let revision = session
                .scene_revision
                .advance()
                .map_err(|_| ControlError::state("scene revision exhausted"))?;
            session.scene_revision = revision;
            let target = session.target_generation;
            apply_node_mutations(&mut state, session_id, pending);
            state.transactions.remove(&transaction_key);
            advance_projection(&mut state);
            (
                messages::SCENE_PRESENTED,
                record.object_id,
                Envelope::new(
                    request_id,
                    vec![
                        (0, Value::Unsigned(revision.get())),
                        (1, Value::Unsigned(target.get())),
                    ],
                )
                .encode(),
            )
        }
        messages::QUERY_ANCHOR => {
            let query = vivid_protocol::anchor::QueryAnchor::decode(&value)
                .map_err(|_| ControlError::bad("invalid anchor query"))?;
            let context = query.context_id;
            let anchor = query.anchor_id;
            let session = state.sessions.get(&session_id).unwrap();
            let position = session.anchors.get(&(context, anchor));
            let mut payload = vec![
                (0, Value::Unsigned(context)),
                (1, Value::Unsigned(anchor)),
                (2, Value::Unsigned(if position.is_some() { 1 } else { 0 })),
            ];
            if let Some(position) = position {
                payload.push((3, Value::Unsigned(position.column as u64)));
                payload.push((4, nonnegative(position.row)));
                payload.push((5, Value::Bool(true)));
            }
            payload.push((6, Value::Unsigned(session.target_generation.get())));
            (
                messages::ANCHOR_STATUS,
                record.object_id,
                Envelope::new(request_id, payload).encode(),
            )
        }
        messages::WAIT_TRACK => {
            let wait = vivid_protocol::track::WaitTrack::decode(&value)
                .map_err(|_| ControlError::bad("invalid track wait"))?;
            let key = track_key(session_id, wait.context_id, wait.surface_id, wait.track_id);
            let condition = wait.condition;
            let condition_value = wait.condition_value;
            let timeout = wait.timeout_us;
            let generation = wait.channel_generation.get();
            let track = state
                .tracks
                .get(&key)
                .ok_or_else(|| ControlError::missing("track does not exist"))?;
            if track.state.channel_generation.get() != generation {
                return Err(ControlError {
                    code: messages::ERROR_STALE_CHANNEL_GENERATION,
                    message: "track wait generation is stale",
                });
            }
            if matches!(condition, 3..=6) && state.timed_track_held(key) {
                return Err(ControlError {
                    code: messages::ERROR_NOT_VISIBLE,
                    message: "timed surface is held",
                });
            }
            if let Some(observed) = evaluate_wait(track, condition, condition_value) {
                (
                    messages::WAIT_SATISFIED,
                    record.object_id,
                    Envelope::new(request_id, wait_payload(key, track, condition, observed))
                        .encode(),
                )
            } else {
                pane_leases::check_count(&state, session_id, Resource::RegisteredWaits, || {
                    state.sessions[&session_id].pending_waits + 1
                })?;
                let session = state.sessions.get_mut(&session_id).unwrap();
                if session.pending_waits >= MAX_WAITS {
                    return Err(ControlError {
                        code: messages::ERROR_LIMIT_EXCEEDED,
                        message: "track wait capacity is exhausted",
                    });
                }
                session.pending_waits += 1;
                let writer = session.writer.clone();
                drop(state);
                spawn_wait(
                    shared.clone(),
                    writer,
                    session_id,
                    key,
                    request_id,
                    record.object_id,
                    condition,
                    condition_value,
                    generation,
                    timeout,
                );
                return Ok(None);
            }
        }
        messages::CANCEL_WAIT => {
            let cancel = vivid_protocol::messages::CancelWait::decode(&value)
                .map_err(|_| ControlError::bad("invalid wait cancellation"))?;
            state
                .sessions
                .get_mut(&session_id)
                .unwrap()
                .cancelled_waits
                .insert(cancel.request_id);
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::PLAY | messages::PAUSE | messages::FLUSH | messages::DRAIN => {
            let key = track_key_from_value(session_id, &value)?;
            if record.record_type == messages::PLAY {
                let requested = value.map_value(11).and_then(Value::as_u64);
                let current = state
                    .surfaces
                    .get(&key.surface)
                    .and_then(|surface| surface.hold.as_ref())
                    .map(|hold| hold.serial);
                if requested.is_some() && requested != current {
                    return Err(ControlError::state("PLAY names a stale hold transition"));
                }
            }
            let sync_supported = state.sessions.get(&session_id).is_some_and(|session| {
                session
                    .accepted_profiles
                    .contains(registry::TIMED_MEDIA_SYNC)
            });
            let paused_supported = state.sessions.get(&session_id).is_some_and(|session| {
                session
                    .accepted_profiles
                    .contains(registry::TIMED_MEDIA_PAUSED)
            });
            let mut linked_play = None;
            let mut linked_pause = false;
            let mut retire_deliveries = false;
            let track = state
                .tracks
                .get(&key)
                .ok_or_else(|| ControlError::missing("track does not exist"))?;
            match record.record_type {
                messages::PLAY => {
                    let map =
                        StrictMap::new("PLAY", &value, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11])
                            .map_err(|_| ControlError::bad("invalid PLAY"))?;
                    let request = PlayRequest {
                        start_pts_us: map
                            .required(3)
                            .map_err(|_| ControlError::bad("missing start PTS"))?
                            .as_i64()
                            .ok_or_else(|| ControlError::bad("invalid start PTS"))?,
                        minimum_buffer_us: required_u64(&map, 4)?,
                        maximum_latency_us: required_u64(&map, 5)?,
                        rate_32_32: map
                            .required(6)
                            .map_err(|_| ControlError::bad("missing rate"))?
                            .as_i64()
                            .ok_or_else(|| ControlError::bad("invalid rate"))?,
                        late_policy: required_u64(&map, 7)?,
                        loop_count: required_u64(&map, 8)?,
                        start_policy: required_u64(&map, 9)?,
                        hold_serial: map
                            .optional_u64(11)
                            .map_err(|_| ControlError::bad("invalid hold serial"))?,
                    };
                    let positioned_paused = request.start_policy == 3;
                    if request.minimum_buffer_us > request.maximum_latency_us
                        || request.rate_32_32 != 1_i64 << 32
                        || request.late_policy != 1
                        || request.loop_count != 0
                        || !(request.start_policy == 1
                            || (sync_supported && request.start_policy == 2)
                            || (paused_supported
                                && positioned_paused
                                && request.minimum_buffer_us == 0
                                && request.start_pts_us != i64::MIN))
                        || request.hold_serial == Some(0)
                        || (request.hold_serial.is_some() && request.start_policy != 2)
                        || required_u64(&map, 10)? != track.state.channel_generation.get()
                    {
                        return Err(ControlError::state("PLAY policy or generation is invalid"));
                    }
                    if positioned_paused {
                        let slots = &state.surfaces[&key.surface].active_slots;
                        if track.configuration.mode != TrackMode::Timed
                            || track.state.lost
                            || !slots.values().any(|id| *id == key.track)
                            || slots.values().any(|id| {
                                state
                                    .tracks
                                    .get(&TrackKey {
                                        surface: key.surface,
                                        track: *id,
                                    })
                                    .is_some_and(|member| member.playing)
                            })
                        {
                            return Err(ControlError::state("PLAY needs a paused timed group"));
                        }
                    }
                    #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
                    native_hold::validate_play(&state, key.surface, request).map_err(|_| {
                        ControlError::state(
                            "native replacement PLAY requires fresh synchronized members",
                        )
                    })?;
                    #[cfg(feature = "vector-video")]
                    native_video::validate_group_play(&state, key, request).map_err(|_| {
                        ControlError::state("native timed PLAY exceeds admitted group policy")
                    })?;
                    #[cfg(feature = "vector-audio")]
                    native_audio::admit_group_play(&mut state, key, request).map_err(|_| {
                        ControlError::state("native timed audio PLAY exceeds admitted group policy")
                    })?;
                    let track = state.tracks.get_mut(&key).expect("validated PLAY target");
                    track.outer_position = None;
                    track.playing = !positioned_paused;
                    track.play_request = request;
                    track.hold_pause_decoder = None;
                    let clock_started = request.start_policy == 1;
                    #[cfg(feature = "vector-audio")]
                    let clock_started = clock_started && track.audio_reservation.is_none();
                    if clock_started {
                        track.state.milestones |= MILESTONE_CLOCK_STARTED;
                    } else {
                        track.state.milestones &= !MILESTONE_CLOCK_STARTED;
                    }
                    linked_play = Some(request);
                    #[cfg(any(test, feature = "testing"))]
                    state.play_commands.push(bridge_track_key(key));
                }
                messages::PAUSE => {
                    let track = state.tracks.get_mut(&key).expect("validated PAUSE target");
                    track.outer_position = None;
                    track.playing = false;
                    linked_pause = true;
                }
                messages::FLUSH => {
                    let released_serial = state.surfaces[&key.surface]
                        .hold
                        .as_ref()
                        .filter(|hold| !hold.held && hold.recovery_required)
                        .map(|hold| hold.serial);
                    let track = state.tracks.get_mut(&key).expect("validated FLUSH target");
                    let epoch = vivid_protocol::track::Flush::decode(&value)
                        .map_err(|_| ControlError::bad("invalid FLUSH"))?
                        .epoch;
                    if epoch <= track.state.media_epoch {
                        return Err(ControlError::state("FLUSH epoch did not advance"));
                    }
                    track.state.media_epoch = epoch;
                    track.resume_flush_serial = released_serial;
                    track.state.last_media_id = 0;
                    track.eos_epoch = None;
                    track.outer_position = None;
                    track.hold_pause_decoder = None;
                    track.state.milestones &= !(MILESTONE_EOS_ACCEPTED
                        | MILESTONE_BUFFERED_ENDED
                        | MILESTONE_OUTPUT_READY
                        | MILESTONE_PRESENTED
                        | MILESTONE_CLOCK_STARTED);
                    track.recovery_pending = true;
                    track.recovery_requested = false;
                    track.recovery_minimum_epoch = epoch;
                    track.discard_blocked_for_recovery = false;
                    track.retained = None;
                    track.retained_raster = None;
                    #[cfg(feature = "vector-audio")]
                    native_audio::clear(track);
                    #[cfg(feature = "vector-video")]
                    {
                        native_video::clear(track);
                    }
                    retire_deliveries = true;
                    linked_pause = true;
                    if track.channel_advance_pending_flush {
                        track.channel_advance_pending_flush = false;
                    } else {
                        track.decoder_reset_serial = track
                            .decoder_reset_serial
                            .checked_add(1)
                            .ok_or_else(|| ControlError::state("decoder reset serial exhausted"))?;
                        track.flush_pending_channel_advance = true;
                    }
                }
                messages::DRAIN => {
                    if track.eos_epoch.is_none() {
                        return Err(ControlError::state("DRAIN requires channel EOS"));
                    }
                }
                _ => unreachable!(),
            }
            let positioning_paused = linked_play.is_some_and(|request| request.start_policy == 3);
            if linked_play.is_some() || linked_pause {
                let active_tracks = state
                    .surfaces
                    .get(&key.surface)
                    .map(|surface| surface.active_slots.values().copied().collect::<Vec<_>>())
                    .unwrap_or_default();
                for track_id in active_tracks {
                    let member = TrackKey {
                        surface: key.surface,
                        track: track_id,
                    };
                    let Some(track) = state.tracks.get_mut(&member) else {
                        continue;
                    };
                    track.outer_position = None;
                    if let Some(request) = linked_play {
                        track.playing = !positioning_paused;
                        track.play_request = request;
                        if positioning_paused {
                            track.outer_position = Some(super::BridgePositionSnapshot {
                                decoder_reset_serial: track.decoder_reset_serial,
                                playing: false,
                                start_pts_us: request.start_pts_us,
                                state: 3,
                                clock_pts_us: Some(request.start_pts_us),
                                decoded_pts_us: 0,
                                presented_pts_us: 0,
                                presentation_id: 0,
                            });
                        }
                        let clock_started = request.start_policy == 1;
                        #[cfg(feature = "vector-audio")]
                        let clock_started = clock_started && track.audio_reservation.is_none();
                        if clock_started {
                            track.state.milestones |= MILESTONE_CLOCK_STARTED;
                        } else {
                            track.state.milestones &= !MILESTONE_CLOCK_STARTED;
                        }
                    } else {
                        track.playing = false;
                    }
                }
            }
            #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
            if (linked_play.is_some() || linked_pause)
                && record.record_type != messages::FLUSH
                && !native_hold::intent(
                    &mut state,
                    key.surface,
                    linked_play.is_some() && !positioning_paused,
                    linked_play.is_some(),
                )
            {
                return Err(ControlError::state("native hold intent publication failed"));
            }
            #[cfg(feature = "vector-audio")]
            if record.record_type != messages::PLAY {
                native_audio::tick(&mut state);
            }
            #[cfg(feature = "vector-video")]
            native_video::control(&mut state, key, record.record_type, linked_play)
                .map_err(|_| ControlError::state("native video playback control failed"))?;
            #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
            if linked_play.is_some() && !positioning_paused {
                native_hold::arm_play(&mut state, key.surface);
            }
            if retire_deliveries {
                retire_track_deliveries(&mut state, key);
            }
            if !state.overlays.local_native()
                && let Some(hold) = state
                    .surfaces
                    .get_mut(&key.surface)
                    .and_then(|surface| surface.hold.as_mut())
            {
                if linked_play.is_some() {
                    hold.playing_intent = !positioning_paused;
                    // An explicit reposition wins over feedback from the old pause operation.
                    if hold.held {
                        hold.position = None;
                    }
                } else if linked_pause {
                    hold.playing_intent = false;
                }
            }
            advance_projection(&mut state);
            (messages::OK, record.object_id, Ok(messages::ok(request_id)))
        }
        messages::SET_OVERLAY_WINDOW if state.config.overlay => {
            let (reply_type, fields) = state
                .overlays
                .set_window(session_id, record.object_id, &envelope.payload)
                .map_err(ControlError::state)?;
            // A relay places the window from the projection, and a text request can name the
            // window before any scene does; an unchanged revision would publish neither.
            advance_projection(&mut state);
            flush_overlay_lane(&mut state, session_id);
            (
                reply_type,
                record.object_id,
                Envelope::new(request_id, fields).encode(),
            )
        }
        messages::OVERLAY_ACTION if state.config.overlay => {
            let (reply_type, fields) = state
                .overlays
                .action(session_id, record.object_id, &envelope.payload)
                .map_err(ControlError::state)?;
            // Closing, centering, and focusing change what a relay projects, as input does.
            advance_projection(&mut state);
            flush_overlay_lane(&mut state, session_id);
            (
                reply_type,
                record.object_id,
                Envelope::new(request_id, fields).encode(),
            )
        }
        messages::QUERY_OVERLAY if state.config.overlay => {
            let (reply_type, fields) = state
                .overlays
                .status(session_id, record.object_id, &envelope.payload)
                .map_err(ControlError::state)?;
            (
                reply_type,
                record.object_id,
                Envelope::new(request_id, fields).encode(),
            )
        }
        messages::SET_OVERLAY_CLIPBOARD if state.config.overlay => {
            let (reply_type, fields) = state
                .overlays
                .set_clipboard(session_id, record.object_id, &envelope.payload)
                .map_err(ControlError::state)?;
            (
                reply_type,
                record.object_id,
                Envelope::new(request_id, fields).encode(),
            )
        }
        messages::SET_OVERLAY_SEMANTICS if state.config.overlay => {
            let (reply_type, fields) = state
                .overlays
                .set_semantics(session_id, record.object_id, &envelope.payload)
                .map_err(ControlError::state)?;
            (
                reply_type,
                record.object_id,
                Envelope::new(request_id, fields).encode(),
            )
        }
        messages::SET_OVERLAY_TEXT_CONTEXT if state.config.overlay => {
            return Err(ControlError::state(
                "document editing requires a native vector host",
            ));
        }
        messages::SET_OVERLAY_EDITOR if state.config.overlay => {
            let (reply_type, fields) = state
                .overlays
                .set_editor_geometry(session_id, record.object_id, &envelope.payload)
                .map_err(ControlError::state)?;
            (
                reply_type,
                record.object_id,
                Envelope::new(request_id, fields).encode(),
            )
        }
        messages::MEASURE_OVERLAY_TEXT_BATCH if state.config.overlay => {
            let (reply_type, fields) = state
                .overlays
                .measure_text_batch(session_id, record.object_id, &envelope.payload)
                .map_err(ControlError::state)?;
            (
                reply_type,
                record.object_id,
                Envelope::new(request_id, fields).encode(),
            )
        }
        messages::RELEASE_OVERLAY_TEXT_LAYOUTS if state.config.overlay => {
            let (reply_type, fields) = state
                .overlays
                .release_text_layouts(session_id, record.object_id, &envelope.payload)
                .map_err(ControlError::state)?;
            (
                reply_type,
                record.object_id,
                Envelope::new(request_id, fields).encode(),
            )
        }
        _ if record.flags & RECORD_OPTIONAL != 0 => return Ok(None),
        _ => {
            return Err(ControlError {
                code: messages::ERROR_UNSUPPORTED_PROFILE,
                message: "control record is not implemented by this presenter",
            });
        }
    };
    let body = reply
        .2
        .map_err(|_| ControlError::bad("reply encoding failed"))?;
    let response = (reply.0, reply.1, body);
    if is_idempotent_mutation(record.record_type) {
        state
            .sessions
            .get_mut(&session_id)
            .expect("checked session")
            .status_revision
            .advance()
            .map_err(|_| ControlError::state("session revision exhausted"))?;
    }
    if let Some((key, fingerprint)) = mutation_cache {
        let cache_key = (session_id, key);
        if !state.idempotency.contains_key(&cache_key) {
            if pane_leases::check_count(&state, session_id, Resource::IdempotencyEntries, || {
                state
                    .idempotency
                    .keys()
                    .filter(|(owner, _)| *owner == session_id)
                    .count()
                    + 1
            })
            .is_err()
                && let Some(idx) = state
                    .idempotency_order
                    .iter()
                    .position(|(owner, _)| *owner == session_id)
                && let Some(old) = state.idempotency_order.remove(idx)
            {
                state.idempotency.remove(&old);
            }
            while state.idempotency.len() >= 256 {
                let Some(oldest) = state.idempotency_order.pop_front() else {
                    break;
                };
                state.idempotency.remove(&oldest);
            }
            state.idempotency_order.push_back(cache_key);
        }
        state.idempotency.insert(
            cache_key,
            CachedMutation {
                fingerprint,
                record_type: response.0,
                object_id: response.1,
                body: response.2.clone(),
            },
        );
    }
    #[cfg(feature = "vector-audio")]
    native_audio::tick(&mut state);
    #[cfg(feature = "vector-video")]
    native_video::tick(&mut state);
    let wakeup = (state.projection_revision != projection_revision_before)
        .then(|| state.media_wakeup.clone())
        .flatten();
    drop(state);
    if let Some(wakeup) = wakeup {
        // Control and media use independent producer connections. In particular, PAUSE normally
        // stops the packet stream immediately, so there may be no later media event to wake the
        // session actor and publish this projection edge. Notify after releasing presenter state
        // so a callback may safely inspect the new authoritative snapshot.
        wakeup();
    }
    Ok(Some(response))
}

struct MicrophoneEndpoint {
    sender: mpsc::SyncSender<Option<(Instant, crate::InputPacket)>>,
    cancel: super::ConnectionCancel,
}

impl Drop for MicrophoneEndpoint {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Write progress the microphone relay publishes to its deadline watchdog.
#[derive(Default)]
struct RelayProgress {
    writing_since: Option<Instant>,
    finished: bool,
}

/// The relay's side of [`RelayProgress`]. Dropping it, by return or panic, ends the watchdog.
struct RelayWatch(Arc<(Mutex<RelayProgress>, Condvar)>);

impl RelayWatch {
    fn writing(&self, since: Option<Instant>) {
        lock(&self.0.0).writing_since = since;
        self.0.1.notify_all();
    }
}

impl Drop for RelayWatch {
    fn drop(&mut self) {
        lock(&self.0.0).finished = true;
        self.0.1.notify_all();
    }
}

fn microphone_channel(
    reader: &mut Reader,
    shared: &Arc<Mutex<State>>,
    key: TrackKey,
    generation: ChannelGeneration,
    configuration: &TrackConfiguration,
) -> io::Result<()> {
    let attachment = reader.writer();
    let writer = attachment.clone();
    let sender = Arc::new(crate::AudioInputSender::new(
        configuration,
        generation,
        move |kind, object, body| writer.write_record(kind, object, body),
    )?);
    let (tx, rx) = mpsc::sync_channel::<Option<(Instant, crate::InputPacket)>>(
        vivid_protocol::audio_input::QUEUE_PACKETS,
    );
    let cancel = reader.cancel();
    let worker_cancel = cancel.clone();
    let worker_sender = sender.clone();
    let progress = Arc::new((Mutex::new(RelayProgress::default()), Condvar::new()));
    // Created before either spawn, so a relay that never starts still ends the watchdog.
    let relay_watch = RelayWatch(progress.clone());
    let watchdog_cancel = cancel.clone();
    thread::Builder::new()
        .name("vivid-microphone-deadline".into())
        .spawn(move || {
            let (state, changed) = &*progress;
            let mut current = lock(state);
            while !current.finished {
                current = match current.writing_since {
                    None => changed
                        .wait(current)
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                    Some(at) => {
                        let Some(remaining) = Duration::from_millis(200).checked_sub(at.elapsed())
                        else {
                            watchdog_cancel.cancel();
                            break;
                        };
                        changed
                            .wait_timeout(current, remaining)
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .0
                    }
                };
            }
        })?;
    thread::Builder::new()
        .name("vivid-microphone-relay".into())
        .spawn(move || {
            let watch = relay_watch;
            while let Ok(Some((at, packet))) = rx.recv() {
                if at.elapsed() <= Duration::from_millis(200) {
                    watch.writing(Some(Instant::now()));
                    let result = worker_sender.try_send(&packet);
                    watch.writing(None);
                    if result.is_err() {
                        break;
                    }
                }
            }
            watch.writing(Some(Instant::now()));
            let _ = worker_sender.eos();
            worker_cancel.cancel();
        })?;
    let wake = {
        let mut state = lock(shared);
        let track = state
            .tracks
            .get_mut(&key)
            .filter(|t| owns_media_channel(t, generation, &attachment))
            .ok_or_else(|| io::Error::other("microphone owner disappeared"))?;
        track.microphone = Some(MicrophoneEndpoint { sender: tx, cancel });
        advance_projection(&mut state);
        state.media_wakeup.clone()
    };
    if let Some(wake) = wake {
        wake();
    }
    let result = (|| loop {
        sender.grant(&reader.read_record(ConnectionKind::Track)?)?;
    })();
    let wake = {
        let mut state = lock(shared);
        if let Some(track) = state
            .tracks
            .get_mut(&key)
            .filter(|t| owns_media_channel(t, generation, &attachment))
        {
            track.microphone.take();
            track.channel_writer = None;
            let _ = track.state.detach();
            state.wake_waits();
        }
        advance_projection(&mut state);
        state.media_wakeup.clone()
    };
    if let Some(wake) = wake {
        wake();
    }
    result
}

fn handle_track(
    reader: &mut Reader,
    shared: &Arc<Mutex<State>>,
    changed: &Arc<Condvar>,
) -> io::Result<()> {
    let writer = reader.writer();
    let first = reader.read_record(ConnectionKind::Track)?;
    let envelope = messages::decode_control(&first.body)?;
    let request_id = envelope.request_id;
    let open = ChannelOpen::decode(first.object_id, &first.body)?;
    let key = TrackKey {
        surface: SurfaceKey {
            session: open.session_id,
            context: open.context_id,
            surface: open.surface_id,
        },
        track: open.track_id,
    };
    let generation = ChannelGeneration::new(open.channel_generation);
    let is_vector_scene;
    {
        let mut state = lock(shared);
        let session = state
            .sessions
            .get(&open.session_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "session does not exist"))?;
        if session.closed {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "session is no longer live",
            ));
        }
        if !open.verify(&vivid_protocol::auth::ChannelKey::new(
            *session.channel_key.expose(),
        )) {
            writer.write_record(
                messages::ERROR,
                open.track_id,
                &protocol_error(
                    request_id,
                    messages::ERROR_AUTH_FAILED,
                    true,
                    "channel authentication failed",
                )?,
            )?;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "channel authentication failed",
            ));
        }
        admit_session_post_hello(&mut state, open.session_id);
        if pane_leases::check_count(
            &state,
            open.session_id,
            Resource::PendingChannelOpenAttempts,
            || 1,
        )
        .is_err()
            || pane_leases::check_count(&state, open.session_id, Resource::TrackConnections, || {
                state
                    .tracks
                    .iter()
                    .filter(|(key, entry)| {
                        key.surface.session == open.session_id && entry.channel_writer.is_some()
                    })
                    .count()
                    + 1
            })
            .is_err()
        {
            writer.write_record(
                messages::ERROR,
                open.track_id,
                &protocol_error(
                    request_id,
                    messages::ERROR_LIMIT_EXCEEDED,
                    true,
                    "leased channel capacity exhausted",
                )?,
            )?;
            return Err(io::Error::other("leased channel capacity exhausted"));
        }
        let track = state
            .tracks
            .get_mut(&key)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "track does not exist"))?;
        if track.state.channel_generation.get() != open.channel_generation
            || track.configuration.kind.kind() != open.track_kind
            || track.configuration.lane != open.lane
        {
            writer.write_record(
                messages::ERROR,
                open.track_id,
                &protocol_error(
                    request_id,
                    messages::ERROR_STALE_CHANNEL_GENERATION,
                    true,
                    "CHANNEL_OPEN does not match the live track generation",
                )?,
            )?;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stale channel generation",
            ));
        }
        if track.channel_writer.is_some() {
            writer.write_record(
                messages::ERROR,
                open.track_id,
                &protocol_error(
                    request_id,
                    messages::ERROR_CHANNEL_BUSY,
                    true,
                    "track generation already has a live channel",
                )?,
            )?;
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "track channel is busy",
            ));
        }
        reader.set_maximum(track.configuration.maximum_record_body)?;
        if track.configuration.direction == crate::TrackDirection::Uplink {
            let configuration = track.configuration.clone();
            track.state.milestones = MILESTONE_CHANNEL_ACCEPTED;
            track.state.revision = track.state.revision.advance()?;
            track.channel_writer = Some(writer.clone());
            let revision = track.state.revision.get();
            state.wake_waits();
            drop(state);
            writer.write_record(
                messages::CHANNEL_ACCEPTED,
                open.track_id,
                &Envelope::new(
                    request_id,
                    vec![
                        (0, Value::Unsigned(open.context_id)),
                        (1, Value::Unsigned(open.surface_id)),
                        (2, Value::Unsigned(open.track_id)),
                        (3, Value::Unsigned(open.channel_generation)),
                        (4, Value::Unsigned(0)),
                        (5, Value::Unsigned(0)),
                        (
                            6,
                            Value::Unsigned(u64::from(configuration.maximum_record_body)),
                        ),
                        (7, Value::Unsigned(revision)),
                    ],
                )
                .encode()?,
            )?;
            reader.clear_read_deadline()?;
            return microphone_channel(reader, shared, key, generation, &configuration);
        }
        let maximum_bytes = u64::from(track.configuration.maximum_record_body);
        track
            .state
            .accept_channel(
                generation,
                maximum_bytes,
                INITIAL_FLOW_RECORDS,
                track.configuration.maximum_record_body,
            )
            .map_err(io::Error::other)?;
        track.channel_writer = Some(writer.clone());
        track.last_record_sequence = 0;
        writer.write_record(
            messages::CHANNEL_ACCEPTED,
            open.track_id,
            &Envelope::new(
                request_id,
                vec![
                    (0, Value::Unsigned(open.context_id)),
                    (1, Value::Unsigned(open.surface_id)),
                    (2, Value::Unsigned(open.track_id)),
                    (3, Value::Unsigned(open.channel_generation)),
                    (4, Value::Unsigned(maximum_bytes)),
                    (5, Value::Unsigned(INITIAL_FLOW_RECORDS)),
                    (
                        6,
                        Value::Unsigned(u64::from(track.configuration.maximum_record_body)),
                    ),
                    (7, Value::Unsigned(track.state.revision.get())),
                ],
            )
            .encode()?,
        )?;
        is_vector_scene = matches!(track.configuration.kind, KindConfiguration::VectorScene(_));
        #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
        native_hold::tick(&mut state);
        state.wake_waits();
    }
    reader.clear_read_deadline()?;
    let result = if is_vector_scene {
        vector_track_loop(reader, shared, changed, key, generation, &writer)
    } else {
        track_loop(reader, shared, changed, key, generation, &writer)
    };
    let mut state = lock(shared);
    let mut changed_payload = None;
    let gain_supported = state
        .sessions
        .get(&key.surface.session)
        .is_some_and(|session| session.accepted_profiles.contains(registry::AUDIO_GAIN));
    #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
    if state.tracks.get(&key).is_some_and(|track| {
        owns_media_channel(track, generation, &writer)
            && (result.is_err() || track.eos_epoch.is_none())
    }) {
        native_hold::device_failed(&mut state, key);
    }
    if let Some(track) = state.tracks.get_mut(&key).filter(|track| {
        track.state.channel_generation == generation
            && track
                .channel_writer
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &writer))
    }) {
        // A retired channel can observe EOF after ADVANCE_CHANNEL has already accepted its
        // replacement. Only the generation that still owns the track attachment may detach or
        // mark it lost; otherwise the old cleanup stops the newly opened video generation.
        track.channel_writer = None;
        let _ = track.state.detach();
        if result.is_err() || track.eos_epoch.is_none() {
            #[cfg(feature = "vector-audio")]
            native_audio::clear(track);
            #[cfg(feature = "vector-video")]
            {
                native_video::clear(track);
            }
            let _ = track.state.lose();
            track.recovery_pending = true;
            track.recovery_requested = false;
            track.discard_blocked_for_recovery = false;
        }
        changed_payload = Envelope::new(0, track_status_payload(key, track, gain_supported))
            .encode()
            .ok();
        state.wake_waits();
    }
    let control = state
        .sessions
        .get(&key.surface.session)
        .map(|session| session.writer.clone());
    if changed_payload.is_some() {
        advance_projection(&mut state);
    }
    drop(state);
    if let Some(payload) = changed_payload
        && let Some(control) = control
    {
        let _ = control.write_record(messages::TRACK_CHANGED, key.track, &payload);
    }
    if result.is_err()
        && let Ok(body) = protocol_error(
            0,
            messages::ERROR_BAD_MESSAGE,
            true,
            "track channel failed validation",
        )
    {
        let _ = writer.write_record(messages::ERROR, key.track, &body);
    }
    result
}

fn owns_media_channel(
    track: &TrackEntry,
    generation: ChannelGeneration,
    connection: &Arc<Writer>,
) -> bool {
    track.state.channel_generation == generation
        && track
            .channel_writer
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, connection))
}

// Call only after structural validation and exact channel-ownership checks, under
// the presenter lock. FLUSH deliberately does not wait for media ingress. An old
// record still consumes its wire allowance, but cannot initialize the new epoch,
// satisfy its key-unit requirement, or acquire decode/presentation authority.
fn discard_stale_media(
    key: TrackKey,
    track: &mut TrackEntry,
    record: &Record,
    epoch: u32,
    already_admitted: bool,
) -> io::Result<bool> {
    if epoch >= track.state.media_epoch {
        return Ok(false);
    }
    if track.state.lost {
        return Err(invalid("stale media belongs to a lost track"));
    }
    let length = u32::try_from(record.body.len()).map_err(|_| invalid("media body exceeds u32"))?;
    let flow = &mut track.state.flow;
    let bytes = flow
        .maximum_body_bytes
        .checked_add(u64::from(length))
        .ok_or_else(|| invalid("stale media byte allowance exhausted"))?;
    let records = flow
        .maximum_media_records
        .checked_add(1)
        .ok_or_else(|| invalid("stale media record allowance exhausted"))?;
    if !already_admitted {
        flow.admit(length).map_err(io::Error::other)?;
    }
    flow.raise_maxima(bytes, records);
    track.projection_blocked = false;
    if let Some(writer) = &track.channel_writer {
        writer.write_record(
            messages::ERROR,
            key.track,
            &protocol_error(
                0,
                messages::ERROR_STALE_EPOCH,
                false,
                "media record belongs to a retired epoch",
            )?,
        )?;
    }
    send_flow_update(key, track);
    Ok(true)
}

fn track_loop(
    reader: &mut Reader,
    shared: &Arc<Mutex<State>>,
    changed: &Arc<Condvar>,
    key: TrackKey,
    generation: ChannelGeneration,
    connection: &Arc<Writer>,
) -> io::Result<()> {
    #[cfg(feature = "vector-video")]
    let mut video = native_video::Decoder::default();
    'records: loop {
        let record = match reader.read_record(ConnectionKind::Track) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        };
        if record.object_id != key.track {
            return Err(invalid("track record object ID is not the accepted track"));
        }
        if record.record_type == messages::CHANNEL_EOS {
            let envelope = messages::decode_control(&record.body)?;
            if envelope.request_id != 0 {
                return Err(invalid("CHANNEL_EOS must be uncorrelated"));
            }
            let value = Value::Map(envelope.payload);
            let eos =
                vivid_protocol::track::ChannelEos::decode(&value).map_err(io::Error::other)?;
            let mut state = lock(shared);
            #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
            let native_surface_generation = state
                .overlays
                .local_native()
                .then(|| state.surfaces.get(&key.surface).map(|s| s.state.generation))
                .flatten();
            let track = state
                .tracks
                .get_mut(&key)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "track disappeared"))?;
            if !owns_media_channel(track, generation, connection) {
                return Ok(());
            }
            if eos.context_id != key.surface.context
                || eos.surface_id != key.surface.surface
                || eos.track_id != key.track
                || eos.channel_generation != generation
                || eos.last_media_sequence != track.last_record_sequence
            {
                return Err(invalid("CHANNEL_EOS identity or sequence is invalid"));
            }
            let epoch = eos.epoch;
            if epoch < track.state.media_epoch {
                return Err(invalid("CHANNEL_EOS epoch is stale"));
            }
            #[cfg(feature = "vector-audio")]
            if track.audio_reservation.is_some() && epoch != track.state.media_epoch {
                return Err(invalid("native audio EOS epoch mismatch"));
            }
            track.eos_epoch = Some(epoch);
            track.state.milestones |= MILESTONE_EOS_ACCEPTED;
            #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
            if track.configuration.mode == TrackMode::Timed
                && matches!(
                    track.configuration.kind,
                    KindConfiguration::Audio(_) | KindConfiguration::Video(_)
                )
                && let Some(surface) = native_surface_generation
            {
                // Empty streams still admit this exact surface/channel pair.
                // Decoder-drained EOS, not this admission, resolves readiness.
                track.accepted_surface_generation = Some((surface, generation));
            }
            advance_projection(&mut state);
            state.wake_waits();
            #[cfg(feature = "vector-audio")]
            if state.audio_host
                && matches!(
                    state.tracks[&key].configuration.kind,
                    KindConfiguration::Audio(_)
                )
            {
                let admission =
                    native_audio::Admission::capture(&state, key, generation, connection)
                        .ok_or_else(|| invalid("native audio EOS source retired"))?;
                drop(state);
                native_audio::submit(shared, changed, admission, None)?;
                continue;
            }
            #[cfg(feature = "vector-video")]
            if state.events.is_none()
                && state.overlays.local_native()
                && matches!(
                    state.tracks[&key].configuration.kind,
                    KindConfiguration::Video(_)
                )
            {
                let admission =
                    native_video::Admission::capture(&state, key, generation, connection)
                        .ok_or_else(|| invalid("native video EOS source retired"))?;
                drop(state);
                video.finish(shared, changed, &admission)?;
            }
            continue;
        }

        let mut state = lock(shared);
        let events = state.events.clone();
        let wakeup = state.media_wakeup.clone();
        let Some(track) = state.tracks.get(&key) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "track disappeared"));
        };
        if !owns_media_channel(track, generation, connection) {
            return Ok(());
        }
        let configuration = track.configuration.clone();
        let ValidatedMedia {
            epoch,
            media_id,
            random_access,
            pts,
            update,
        } = validate_media_record(&configuration, &record)?;
        let retained = update.is_some();
        if discard_stale_media(
            key,
            state.tracks.get_mut(&key).unwrap(),
            &record,
            epoch,
            false,
        )? {
            continue;
        }
        let timed = matches!(
            configuration.kind,
            KindConfiguration::Video(_) | KindConfiguration::Audio(_)
        );
        #[cfg(feature = "vector-audio")]
        let native_audio = events.is_none()
            && state.audio_host
            && matches!(configuration.kind, KindConfiguration::Audio(_));
        #[cfg(not(feature = "vector-audio"))]
        let native_audio = false;
        #[cfg(feature = "vector-video")]
        let native_video = events.is_none()
            && state.overlays.local_native()
            && matches!(configuration.kind, KindConfiguration::Video(_));
        #[cfg(not(feature = "vector-video"))]
        let native_video = false;
        let source = bridge_track_key(key);
        let linked_video = matches!(configuration.kind, KindConfiguration::Audio(_))
            .then(|| {
                state.tracks.iter().find_map(|(candidate, track)| {
                    (candidate.surface == key.surface
                        && matches!(track.configuration.kind, KindConfiguration::Video(_)))
                    .then_some(*candidate)
                })
            })
            .flatten();
        // The first record of a replacement generation on an audio track the outer already
        // presented is a seek's new epoch, not a stale sample from the retired one.
        let audio_seek_handoff = configuration.mode == TrackMode::Timed
            && matches!(configuration.kind, KindConfiguration::Audio(_))
            && generation != ChannelGeneration::ONE
            && state.tracks.get(&key).is_some_and(|track| {
                track.outer_presented && track.state.milestones & MILESTONE_OUTPUT_READY == 0
            });
        let prime_live_audio_before_projection = !native_audio
            && configuration.mode == TrackMode::Live
            && matches!(configuration.kind, KindConfiguration::Audio(_))
            && state
                .tracks
                .get(&key)
                .is_some_and(|track| track.state.milestones & MILESTONE_OUTPUT_READY == 0);
        if prime_live_audio_before_projection {
            // A live PCM producer must send packet 1 before it can wait for OUTPUT_READY and
            // activate the audio slot. The outer snapshot acknowledgement can be delayed behind
            // an already-live raster stream, so gating admission on that acknowledgement creates
            // a cycle: no admitted packet, no readiness, and therefore no activation. Admit only
            // the first packet here, but keep its delivery parked below. Its consumed one-record
            // allowance also keeps every later packet bounded until the projection is applied.
            let track = state.tracks.get_mut(&key).unwrap();
            track
                .state
                .admit_media(vivid_protocol::track::ReceivedMedia {
                    generation,
                    body_length: u32::try_from(record.body.len())
                        .map_err(|_| invalid("media body exceeds u32"))?,
                    epoch,
                    media_id,
                    random_access,
                })
                .map_err(io::Error::other)?;
            track.flush_pending_channel_advance = false;
            track.channel_advance_pending_flush = false;
            track.state.milestones |= MILESTONE_DECODER_INITIALIZED | MILESTONE_OUTPUT_READY;
            track.last_record_sequence = record.sequence;
            track.last_pts_us = pts;
            state.wake_waits();
            changed.notify_all();
        }
        loop {
            // Waiting for an outer projection releases the state lock. FLUSH
            // may overtake even a packet already primed for live audio; return
            // that packet's capacity exactly once without forwarding old work.
            if discard_stale_media(
                key,
                state.tracks.get_mut(&key).unwrap(),
                &record,
                epoch,
                prime_live_audio_before_projection,
            )? {
                continue 'records;
            }
            let projected = state.projected_sources.contains(&source)
                && state.tracks.get(&key).is_some_and(|track| {
                    state.projected_decoder_resets.get(&source) == Some(&track.decoder_reset_serial)
                });
            // The recovery gate holds linked audio that still belongs to the retired epoch. A seek
            // hands over a whole replacement generation instead, and the outer relay publishes the
            // replacement PLAY only once every linked member has submitted pre-roll — so parking
            // that handoff record holds the PLAY the recovery itself is waiting for. Let it pass:
            // the outer clock cannot start before the producer's own atomic activation, and
            // `resume_after_pts_us` still discards anything below the recovered keyframe.
            let linked_video_recovering = !audio_seek_handoff
                && linked_video.is_some_and(|video| {
                    state.tracks.get(&video).is_some_and(|track| {
                        track.recovery_pending && track.gate_linked_audio_for_recovery
                    })
                });
            if native_video || native_audio || !timed || (projected && !linked_video_recovering) {
                break;
            }
            // Hidden and detached timed media must exert backpressure. Rejecting a packet and
            // immediately returning its allowance lets independent audio/video producers race
            // through the file at disk speed; audio can reach EOS while video is still recovering.
            // Linked audio also stays parked until the replacement video keyframe is accepted, so
            // stale samples cannot start the new physical audio clock.
            if !projected && let Some(track) = state.tracks.get_mut(&key) {
                track.projection_blocked = true;
            }
            state = changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match state.tracks.get(&key) {
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "track disappeared while waiting for projection",
                    ));
                }
                Some(track) if !owns_media_channel(track, generation, connection) => return Ok(()),
                Some(_) => {}
            }
        }
        let (
            recovery_pending,
            recovery_minimum_epoch,
            discard_blocked_for_recovery,
            recovery_gates_audio,
        ) = {
            let track = state.tracks.get_mut(&key).unwrap();
            track.projection_blocked = false;
            (
                track.recovery_pending,
                track.recovery_minimum_epoch,
                std::mem::take(&mut track.discard_blocked_for_recovery),
                track.gate_linked_audio_for_recovery,
            )
        };
        let is_video = matches!(configuration.kind, KindConfiguration::Video(_));
        let recovery_keyframe_inflight = is_video
            && recovery_pending
            && state
                .deliveries
                .values()
                .any(|delivery| delivery.track == key && delivery.random_access);
        let recovering_keyframe = is_video
            && recovery_pending
            && !recovery_keyframe_inflight
            && random_access
            && epoch >= recovery_minimum_epoch
            && !discard_blocked_for_recovery;
        let discard_for_recovery = is_video
            && recovery_pending
            && !recovery_keyframe_inflight
            && (!random_access || epoch < recovery_minimum_epoch || discard_blocked_for_recovery);
        let discard_for_audio_catchup = if matches!(configuration.kind, KindConfiguration::Audio(_))
        {
            let track = state.tracks.get_mut(&key).unwrap();
            match track.resume_after_pts_us {
                Some(floor) if pts == i64::MIN || pts < floor => true,
                Some(_) => {
                    track.resume_after_pts_us = None;
                    false
                }
                None => false,
            }
        } else {
            false
        };
        let discard_locally = discard_for_recovery || discard_for_audio_catchup;
        let native_image = events.is_none()
            && state.overlays.local_native()
            && matches!(configuration.kind, KindConfiguration::EncodedImage(_));
        {
            let track = state.tracks.get_mut(&key).unwrap();
            if !prime_live_audio_before_projection {
                let previous_epoch = track.state.media_epoch;
                track
                    .state
                    .admit_media(vivid_protocol::track::ReceivedMedia {
                        generation,
                        body_length: u32::try_from(record.body.len())
                            .map_err(|_| invalid("media body exceeds u32"))?,
                        epoch,
                        media_id,
                        random_access,
                    })
                    .map_err(io::Error::other)?;
                #[cfg(feature = "vector-video")]
                if native_video && epoch > previous_epoch {
                    // A new key epoch cannot inherit queued pictures or delayed
                    // codec output from the preceding native timeline.
                    track.decoder_reset_serial = track
                        .decoder_reset_serial
                        .checked_add(1)
                        .ok_or_else(|| invalid("decoder reset serial exhausted"))?;
                    native_video::clear(track);
                    track.outer_position = None;
                    track.native_visual_presented = None;
                    track.state.milestones &= !(MILESTONE_OUTPUT_READY
                        | MILESTONE_PRESENTED
                        | MILESTONE_CLOCK_STARTED
                        | MILESTONE_EOS_ACCEPTED
                        | MILESTONE_BUFFERED_ENDED);
                    track.eos_epoch = None;
                    if track.video_playback.is_some() {
                        track.playing = false;
                    }
                }
                #[cfg(feature = "vector-audio")]
                if native_audio && epoch > previous_epoch {
                    native_audio::clear(track);
                    track.eos_epoch = None;
                    track.state.milestones &= !(MILESTONE_OUTPUT_READY
                        | MILESTONE_PRESENTED
                        | MILESTONE_CLOCK_STARTED
                        | MILESTONE_EOS_ACCEPTED
                        | MILESTONE_BUFFERED_ENDED);
                }
                #[cfg(not(feature = "vector-video"))]
                let _ = previous_epoch;
                track.flush_pending_channel_advance = false;
                track.channel_advance_pending_flush = false;
                if !discard_locally && !native_image && !native_video && !native_audio {
                    track.state.milestones |=
                        MILESTONE_DECODER_INITIALIZED | MILESTONE_OUTPUT_READY;
                }
                track.last_record_sequence = record.sequence;
                track.last_pts_us = pts;
            }
            if audio_seek_handoff {
                // A first generation earns its rolling window from its first completed delivery.
                // A replacement generation cannot: the outer relay forwards one pre-PLAY pre-roll
                // record per track, and the producer will not issue that PLAY until it has filled
                // the audio prebuffer the window exists for. Re-grant the window this exact track
                // already earned, so the seek's prebuffer does not deadlock against its own PLAY.
                grant_rolling_flow(key, track);
            }
            if random_access && events.is_none() && !native_video && !native_audio {
                // Focused eventless tests terminate delivery locally. A live bridge keeps
                // recovery pending until complete_bridge_delivery confirms outer acceptance.
                track.recovery_pending = false;
                track.recovery_requested = false;
                track.discard_blocked_for_recovery = false;
            }
            if let Some(update) = update {
                update_retained_media(key, track, update)?;
            }
        }
        let admitted_surface_generation = state.surfaces[&key.surface].state.generation;
        state
            .tracks
            .get_mut(&key)
            .expect("admitted track")
            .accepted_surface_generation = Some((admitted_surface_generation, generation));
        state.wake_waits();
        if recovering_keyframe && recovery_gates_audio {
            let linked_audio = state
                .tracks
                .iter()
                .filter_map(|(candidate, track)| {
                    (candidate.surface == key.surface
                        && matches!(track.configuration.kind, KindConfiguration::Audio(_)))
                    .then_some(*candidate)
                })
                .collect::<Vec<_>>();
            for audio in linked_audio {
                if let Some(track) = state.tracks.get_mut(&audio) {
                    track.resume_after_pts_us = Some(pts);
                }
            }
            // Accepting the replacement keyframe is what arms the catch-up floor above, and that
            // floor - not a parked worker - is what keeps stale samples out of the new physical
            // audio clock. Release linked audio here rather than on the outer acknowledgement:
            // the outer relay forwards one pre-PLAY record per track and publishes the replacement
            // PLAY only once every linked member has submitted one, so audio held for that
            // acknowledgement is holding the activation the acknowledgement is waiting for. A
            // failed delivery re-arms the gate along with recovery.
            let track = state.tracks.get_mut(&key).unwrap();
            track.gate_linked_audio_for_recovery = false;
        }
        if discard_locally {
            // Recovery video and pre-recovery linked audio cannot enter the replacement outer
            // clock. Consume and credit them locally; audio catch-up intentionally runs without
            // media-time pacing so it reaches the accepted video PTS promptly.
            let track = state.tracks.get_mut(&key).unwrap();
            track.state.flow.raise_maxima(
                track
                    .state
                    .flow
                    .maximum_body_bytes
                    .saturating_add(record.body.len() as u64),
                track.state.flow.maximum_media_records.saturating_add(1),
            );
            send_flow_update(key, track);
            drop(state);
            changed.notify_all();
            continue;
        }
        if events.is_none() {
            #[cfg(feature = "vector-audio")]
            if native_audio {
                let admission =
                    native_audio::Admission::capture(&state, key, generation, connection)
                        .ok_or_else(|| invalid("native audio source retired"))?;
                drop(state);
                native_audio::submit(shared, changed, admission, Some(record))?;
                continue;
            }
            #[cfg(feature = "vector-video")]
            if native_video {
                let admission =
                    native_video::Admission::capture(&state, key, generation, connection)
                        .ok_or_else(|| invalid("native video source retired"))?;
                drop(state);
                video.decode(shared, changed, &admission, &record)?;
                continue;
            }
            // The eventless constructor is used by focused presenter/bridge tests. It terminates
            // the media locally, so successful validation is immediately reusable flow.
            let native_visual = state.overlays.local_native()
                && matches!(
                    state.tracks[&key].configuration.kind,
                    KindConfiguration::Raster(_) | KindConfiguration::EncodedImage(_)
                );
            let track = state.tracks.get_mut(&key).unwrap();
            if native_visual
                && track
                    .native_visual_presented
                    .is_none_or(|(channel, epoch, _)| {
                        channel != track.state.channel_generation
                            || epoch != track.state.media_epoch
                    })
            {
                track.native_visual_presented =
                    Some((track.state.channel_generation, track.state.media_epoch, 0));
                track.outer_presented = false;
            }
            if !native_visual {
                track.outer_presented = true;
                track.state.milestones |= MILESTONE_PRESENTED;
            }
            track.state.flow.raise_maxima(
                track
                    .state
                    .flow
                    .maximum_body_bytes
                    .saturating_add(record.body.len() as u64),
                track.state.flow.maximum_media_records.saturating_add(1),
            );
            send_flow_update(key, track);
            advance_projection(&mut state);
            state.wake_waits();
            drop(state);
            changed.notify_all();
            continue;
        }
        state.next_delivery = state
            .next_delivery
            .checked_add(1)
            .ok_or_else(|| io::Error::other("delivery ID exhausted"))?;
        let delivery_id = state.next_delivery;
        state.deliveries.insert(
            delivery_id,
            PendingDelivery {
                track: key,
                bytes: record.body.len() as u64,
                random_access,
                surface_generation: admitted_surface_generation,
                channel_generation: generation,
            },
        );
        let recovered_keyframe = recovering_keyframe.then_some((epoch, pts));
        let event = MediaEvent {
            delivery_id,
            source,
            record_type: record.record_type,
            recovered_keyframe,
            body: record.body,
        };
        let sender = events.as_ref().expect("eventful media route");
        let Some(next) =
            queue_media_event(state, changed, sender, event, key, generation, connection)?
        else {
            return Ok(());
        };
        state = next;
        // Timed packets change delivery state, not the outer scene projection. Advancing the
        // projection for every audio/video packet makes the attached bridge reconcile a no-op
        // snapshot before nearly every media record; linked audio then accumulates behind video
        // and catches up only after video EOS. Retained image/raster bodies do belong to the
        // authoritative projection and still advance it for rehydration.
        if retained {
            advance_projection(&mut state);
        }
        drop(state);
        changed.notify_all();
        if let Some(wakeup) = wakeup {
            wakeup();
        }
    }
}

/// Validate overlay records and deliver them through the same bounded, acknowledged bridge
/// path as other media. Only an eventless presenter can return credit at local acceptance.
fn vector_track_loop(
    reader: &mut Reader,
    shared: &Arc<Mutex<State>>,
    changed: &Arc<Condvar>,
    key: TrackKey,
    generation: ChannelGeneration,
    connection: &Arc<Writer>,
) -> io::Result<()> {
    loop {
        let record = match reader.read_record(ConnectionKind::Track) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        };
        if record.object_id != key.track {
            return Err(invalid("track record object ID is not the accepted track"));
        }
        if record.record_type == messages::CHANNEL_EOS {
            // An overlay window's vector track has no timed EOS concept; a producer that stops
            // updating a window simply lets it be a static, still-valid final scene.
            return Ok(());
        }
        let length = u32::try_from(record.body.len())
            .map_err(|_| invalid("vector record body exceeds u32"))?;
        let mut state = lock(shared);
        let Some(track) = state.tracks.get_mut(&key) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "track disappeared"));
        };
        if !owns_media_channel(track, generation, connection) {
            return Ok(());
        }
        // Charge the record against the grant this channel was given before doing anything with
        // it: a producer that overran its window broke the channel's contract.
        if track.state.flow.admit(length).is_err() {
            return Err(invalid("vector record exceeded its channel flow grant"));
        }
        let retained_bytes = state
            .tracks
            .values()
            .map(|track| track.retained_vector.bytes())
            .sum::<u64>();
        if record.record_type != messages::VECTOR_ASSET_RELEASE
            && u64::from(length)
                > state
                    .config
                    .media
                    .aggregate_retained_bytes
                    .saturating_sub(retained_bytes)
        {
            return Err(invalid("aggregate retained vector budget exceeded"));
        }
        if record.record_type == messages::VECTOR_FRAME && state.overlay_relay.enabled {
            let frame =
                vivid_protocol::vector::Frame::decode(&record.body).map_err(io::Error::other)?;
            for command in frame.canvas.commands() {
                if let vivid_protocol::vector::Command::TextLayout { layout, .. } = command
                    && (state
                        .released_overlay_layouts
                        .contains(&(key.surface, *layout))
                        || !state
                            .overlay_layouts
                            .get(&key.surface)
                            .is_some_and(|layouts| {
                                layouts.iter().any(|candidate| candidate.id == *layout)
                            }))
                {
                    return Err(invalid(
                        "vector scene references an absent or foreign layout",
                    ));
                }
            }
        }
        let mut retained = state
            .tracks
            .get(&key)
            .ok_or_else(|| invalid("vector track disappeared"))?
            .retained_vector
            .clone();
        retained.accept(record.record_type, &record.body)?;
        let window = super::overlay_host::owner(key.surface.session)
            .context(key.surface.context)
            .and_then(|context| context.surface(key.surface.surface))
            .map_err(io::Error::other)?;
        let accepted = state.overlays.media_record_for(
            window,
            record.record_type,
            key.track,
            generation.get(),
            &record.body,
        );
        if accepted {
            state
                .tracks
                .get_mut(&key)
                .expect("validated vector track")
                .retained_vector = retained;
        }
        if accepted
            && let Some(track) = state.tracks.get_mut(&key)
            && record.record_type == messages::VECTOR_FRAME
        {
            // A published display list is all the readiness an overlay window has: there is
            // no decoder to initialize and no picture to wait for. The producer holds its
            // first `ACTIVATE_TRACK` behind this milestone, so the window would never reach
            // its slot without it.
            track.state.milestones |= MILESTONE_OUTPUT_READY;
            track.retained = track.retained_vector.frame();
            state.wake_waits();
        }
        flush_overlay_lane(&mut state, key.surface.session);
        if !accepted {
            return Err(invalid("vector track record was refused"));
        }
        if record.record_type == messages::VECTOR_FRAME {
            let surface_generation = state.surfaces[&key.surface].state.generation;
            state
                .tracks
                .get_mut(&key)
                .expect("validated vector track")
                .accepted_surface_generation = Some((surface_generation, generation));
            prune_overlay_layouts(&mut state, key.surface);
        }
        let wakeup = state.media_wakeup.clone();
        if let Some(events) = state.events.clone() {
            state.next_delivery = state
                .next_delivery
                .checked_add(1)
                .ok_or_else(|| io::Error::other("delivery ID exhausted"))?;
            let delivery_id = state.next_delivery;
            let surface_generation = state.surfaces[&key.surface].state.generation;
            state.deliveries.insert(
                delivery_id,
                PendingDelivery {
                    track: key,
                    bytes: u64::from(length),
                    random_access: false,
                    surface_generation,
                    channel_generation: generation,
                },
            );
            let event = MediaEvent {
                delivery_id,
                source: bridge_track_key(key),
                record_type: record.record_type,
                recovered_keyframe: None,
                body: record.body,
            };
            let Some(next) =
                queue_media_event(state, changed, &events, event, key, generation, connection)?
            else {
                return Ok(());
            };
            state = next;
        } else if let Some(track) = state.tracks.get_mut(&key) {
            grant_rolling_flow(key, track);
        }
        advance_projection(&mut state);
        drop(state);
        changed.notify_all();
        if let Some(wakeup) = wakeup {
            wakeup();
        }
    }
}

// One admitted packet stays on its original channel while the bounded host queue
// drains. Waiting releases the presenter lock and never grants success credit.
fn queue_media_event<'a>(
    mut state: std::sync::MutexGuard<'a, State>,
    changed: &Condvar,
    events: &mpsc::SyncSender<MediaEvent>,
    mut event: MediaEvent,
    key: TrackKey,
    generation: ChannelGeneration,
    connection: &Arc<Writer>,
) -> io::Result<Option<std::sync::MutexGuard<'a, State>>> {
    let delivery_id = event.delivery_id;
    loop {
        if state
            .tracks
            .get(&key)
            .is_none_or(|track| !owns_media_channel(track, generation, connection))
        {
            state.deliveries.remove(&delivery_id);
            return Ok(None);
        }
        if !state.deliveries.contains_key(&delivery_id) {
            // A recovery cut discarded this delivery, not the still-current channel.
            return Ok(Some(state));
        }
        match events.try_send(event) {
            Ok(()) => return Ok(Some(state)),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                state.deliveries.remove(&delivery_id);
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "bridge media consumer closed",
                ));
            }
            Err(mpsc::TrySendError::Full(pending)) => event = pending,
        }
        // Push consumers cannot notify this condvar; the bounded fallback also
        // rechecks cancellation when no unrelated media is making progress.
        state = changed
            .wait_timeout(state, Duration::from_millis(50))
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0;
    }
}

fn has_retained_media(track: &TrackEntry) -> bool {
    track.retained.is_some() || track.retained_raster.is_some()
}

fn prune_overlay_layouts(state: &mut State, surface: SurfaceKey) {
    let mut referenced = HashSet::new();
    for (key, track) in &state.tracks {
        if key.surface == surface
            && matches!(track.configuration.kind, KindConfiguration::VectorScene(_))
            && let Some(body) = &track.retained
            && let Ok(frame) = vivid_protocol::vector::Frame::decode(body)
        {
            for command in frame.canvas.commands() {
                if let vivid_protocol::vector::Command::TextLayout { layout, .. } = command {
                    referenced.insert(*layout);
                }
            }
        }
    }
    if let Some(layouts) = state.overlay_layouts.get_mut(&surface) {
        layouts.retain(|layout| {
            !state
                .released_overlay_layouts
                .contains(&(surface, layout.id))
                || referenced.contains(&layout.id)
        });
    }
    state
        .released_overlay_layouts
        .retain(|(key, id)| *key != surface || referenced.contains(id));
}

/// Terminate an inner raster delta chain into one owner-scoped latest framebuffer.
///
/// A nested presenter cannot retain only the last full record: interactive producers such as
/// vvpaint send an initial full canvas followed by small overwrite deltas. Replaying that old full
/// record after an outer attachment is recreated restores a blank canvas. Compose every accepted
/// delta here so a later outer hop starts from the actual latest pixels and gets a new hop-local
/// full-frame identity.
enum RetainedUpdate<'a> {
    Full(media::ParsedRasterFrame<'a>, Cow<'a, [u8]>),
    Delta(media::ParsedRasterDeltaFrame<'a>),
    Image(&'a [u8]),
}

fn update_retained_media(
    key: TrackKey,
    track: &mut TrackEntry,
    update: RetainedUpdate<'_>,
) -> io::Result<()> {
    match update {
        RetainedUpdate::Image(bytes) => {
            track.retained = Some(Arc::from(bytes));
        }
        RetainedUpdate::Full(frame, pixels) => {
            if let Some(retained) = track.retained_raster.as_mut()
                && let Some(previous) = Arc::get_mut(&mut retained.pixels)
            {
                // Raster dimensions are immutable for the lifetime of this track.
                previous.copy_from_slice(&pixels);
                retained.epoch = frame.epoch;
                retained.frame_id = frame.frame_id;
            } else {
                track.retained_raster = Some(RetainedRaster {
                    epoch: frame.epoch,
                    frame_id: frame.frame_id,
                    width: frame.width,
                    height: frame.height,
                    pixels: Arc::from(pixels.as_ref()),
                });
            }
        }
        RetainedUpdate::Delta(frame) => {
            let Some(retained) = track.retained_raster.as_mut() else {
                track.recovery_pending = true;
                send_need_full_frame(key, track);
                return Err(invalid("raster delta has no retained full-frame base"));
            };
            if retained.epoch != frame.epoch || retained.frame_id != frame.base_frame_id {
                track.recovery_pending = true;
                send_need_full_frame(key, track);
                return Err(invalid(
                    "raster delta does not name the retained base frame",
                ));
            }
            let pixels = Arc::make_mut(&mut retained.pixels);
            for operation in frame.operations {
                apply_retained_raster_operation(
                    pixels,
                    retained.width,
                    retained.height,
                    operation,
                )?;
            }
            retained.epoch = frame.epoch;
            retained.frame_id = frame.frame_id;
        }
    }
    Ok(())
}

fn apply_retained_raster_operation(
    pixels: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    operation: media::ParsedRasterDeltaOperation<'_>,
) -> io::Result<()> {
    let stride = usize::try_from(canvas_width)
        .ok()
        .and_then(|width| width.checked_mul(4))
        .ok_or_else(|| invalid("raster stride overflows"))?;
    let expected = media::rgba8_pixel_len(canvas_width, canvas_height)
        .map_err(|_| invalid("raster dimensions overflow"))? as usize;
    if pixels.len() != expected {
        return Err(invalid("retained raster pixel length is inconsistent"));
    }
    match operation {
        media::ParsedRasterDeltaOperation::Overwrite {
            x,
            y,
            width,
            height,
            rgba,
        } => {
            let row_bytes = usize::try_from(width)
                .ok()
                .and_then(|width| width.checked_mul(4))
                .ok_or_else(|| invalid("raster overwrite row overflows"))?;
            let x_bytes = usize::try_from(x)
                .ok()
                .and_then(|x| x.checked_mul(4))
                .ok_or_else(|| invalid("raster overwrite offset overflows"))?;
            let height = usize::try_from(height)
                .map_err(|_| invalid("raster overwrite height exceeds address space"))?;
            for row in 0..height {
                let destination = usize::try_from(y)
                    .ok()
                    .and_then(|y| y.checked_add(row))
                    .and_then(|y| y.checked_mul(stride))
                    .and_then(|offset| offset.checked_add(x_bytes))
                    .ok_or_else(|| invalid("raster overwrite destination overflows"))?;
                let source = row
                    .checked_mul(row_bytes)
                    .ok_or_else(|| invalid("raster overwrite source overflows"))?;
                let destination_end = destination
                    .checked_add(row_bytes)
                    .ok_or_else(|| invalid("raster overwrite destination extent overflows"))?;
                let source_end = source
                    .checked_add(row_bytes)
                    .ok_or_else(|| invalid("raster overwrite source extent overflows"))?;
                if destination_end > pixels.len() || source_end > rgba.len() {
                    return Err(invalid("raster overwrite extent exceeds its buffers"));
                }
                pixels[destination..destination_end].copy_from_slice(&rgba[source..source_end]);
            }
        }
        media::ParsedRasterDeltaOperation::Copy {
            destination_x,
            destination_y,
            width,
            height,
            source_x,
            source_y,
        } => {
            let row_bytes = usize::try_from(width)
                .ok()
                .and_then(|width| width.checked_mul(4))
                .ok_or_else(|| invalid("raster copy row overflows"))?;
            let source_x = usize::try_from(source_x)
                .ok()
                .and_then(|x| x.checked_mul(4))
                .ok_or_else(|| invalid("raster copy source offset overflows"))?;
            let destination_x = usize::try_from(destination_x)
                .ok()
                .and_then(|x| x.checked_mul(4))
                .ok_or_else(|| invalid("raster copy destination offset overflows"))?;
            let height = usize::try_from(height)
                .map_err(|_| invalid("raster copy height exceeds address space"))?;
            let mut copy_row = |row: usize| -> io::Result<()> {
                let source = usize::try_from(source_y)
                    .ok()
                    .and_then(|y| y.checked_add(row))
                    .and_then(|y| y.checked_mul(stride))
                    .and_then(|offset| offset.checked_add(source_x))
                    .ok_or_else(|| invalid("raster copy source overflows"))?;
                let destination = usize::try_from(destination_y)
                    .ok()
                    .and_then(|y| y.checked_add(row))
                    .and_then(|y| y.checked_mul(stride))
                    .and_then(|offset| offset.checked_add(destination_x))
                    .ok_or_else(|| invalid("raster copy destination overflows"))?;
                let source_end = source
                    .checked_add(row_bytes)
                    .ok_or_else(|| invalid("raster copy source extent overflows"))?;
                let destination_end = destination
                    .checked_add(row_bytes)
                    .ok_or_else(|| invalid("raster copy destination extent overflows"))?;
                if source_end > pixels.len() || destination_end > pixels.len() {
                    return Err(invalid("raster copy extent exceeds the retained canvas"));
                }
                pixels.copy_within(source..source_end, destination);
                Ok(())
            };
            if destination_y > source_y {
                for row in (0..height).rev() {
                    copy_row(row)?;
                }
            } else {
                for row in 0..height {
                    copy_row(row)?;
                }
            }
        }
        _ => return Err(invalid("unsupported raster delta operation")),
    }
    Ok(())
}

struct ValidatedMedia<'a> {
    epoch: u32,
    media_id: u64,
    random_access: bool,
    pts: i64,
    update: Option<RetainedUpdate<'a>>,
}

fn validate_media_record<'a>(
    configuration: &TrackConfiguration,
    record: &'a Record,
) -> io::Result<ValidatedMedia<'a>> {
    match (&configuration.kind, record.record_type) {
        (KindConfiguration::Video(config), messages::VIDEO_PACKET) => {
            let packet = media::parse_video_packet(&record.body)?;
            if packet.data.len() > config.maximum_access_unit_bytes as usize {
                return Err(invalid("video packet exceeds immutable configuration"));
            }
            Ok(ValidatedMedia {
                epoch: packet.epoch,
                media_id: packet.packet_id,
                random_access: packet.flags & media::VIDEO_PACKET_KEY != 0,
                pts: packet.pts_us,
                update: None,
            })
        }
        (KindConfiguration::Audio(config), messages::AUDIO_PACKET) => {
            let packet = media::parse_audio_packet(&record.body)?;
            if packet.data.len() > config.maximum_access_unit_bytes as usize {
                return Err(invalid("audio packet exceeds immutable configuration"));
            }
            Ok(ValidatedMedia {
                epoch: packet.epoch,
                media_id: packet.packet_id,
                random_access: true,
                pts: packet.pts_us,
                update: None,
            })
        }
        (KindConfiguration::Raster(config), messages::RASTER_FRAME) => {
            let flags = record
                .body
                .get(4..8)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_be_bytes)
                .ok_or_else(|| invalid("raster record is truncated"))?;
            if flags & media::RASTER_FRAME_DELTA == 0 {
                let frame = media::parse_full_raster_frame(&record.body)?;
                if (frame.width, frame.height) != (config.width, config.height) {
                    return Err(invalid("raster dimensions differ from track configuration"));
                }
                let pixels = if frame.compressed {
                    Cow::Owned(media::decode_raster_pixels(frame)?)
                } else {
                    Cow::Borrowed(frame.pixels)
                };
                validate_raster_alpha(config.alpha_mode, &pixels)?;
                Ok(ValidatedMedia {
                    epoch: frame.epoch,
                    media_id: frame.frame_id,
                    random_access: true,
                    pts: frame.pts_us,
                    update: Some(RetainedUpdate::Full(frame, pixels)),
                })
            } else {
                if !config.delta_enabled {
                    return Err(invalid("raster delta was not negotiated"));
                }
                let frame = media::parse_delta_raster_frame(
                    &record.body,
                    vivid_protocol::media::RasterSize {
                        width: config.width,
                        height: config.height,
                    },
                    u32::from(config.maximum_delta_operations),
                )?;
                for operation in &frame.operations {
                    if let media::ParsedRasterDeltaOperation::Overwrite { rgba, .. } = operation {
                        validate_raster_alpha(config.alpha_mode, rgba)?;
                    }
                }
                // The composed retained canvas changed just as it does for a full frame.
                // Snapshot subscribers must observe that revision even though this is a delta.
                Ok(ValidatedMedia {
                    epoch: frame.epoch,
                    media_id: frame.frame_id,
                    random_access: false,
                    pts: frame.pts_us,
                    update: Some(RetainedUpdate::Delta(frame)),
                })
            }
        }
        (KindConfiguration::EncodedImage(config), messages::IMAGE_DATA) => {
            if record.body.len() != config.encoded_length as usize
                || config.sha256.is_some_and(|expected| {
                    let actual: [u8; 32] = Sha256::digest(&record.body).into();
                    actual != expected
                })
            {
                return Err(invalid(
                    "image length or hash differs from track configuration",
                ));
            }
            Ok(ValidatedMedia {
                epoch: 0,
                media_id: 1,
                random_access: true,
                pts: 0,
                update: Some(RetainedUpdate::Image(&record.body)),
            })
        }
        _ => Err(invalid("media record type does not match its track kind")),
    }
}

// Parsing has already bounded and checked the complete RGBA sample length.
// Validate every supplied overwrite before any retained canvas is mutated.
fn validate_raster_alpha(alpha_mode: u64, rgba: &[u8]) -> io::Result<()> {
    if alpha_mode == 2
        && rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[..3].iter().any(|channel| *channel > pixel[3]))
    {
        return Err(invalid("premultiplied raster color exceeds alpha"));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "moves the track-wait request fields into the wait thread"
)]
fn spawn_wait(
    shared: Arc<Mutex<State>>,
    writer: Arc<Writer>,
    session_id: u64,
    key: TrackKey,
    request_id: u64,
    object_id: u64,
    condition: u64,
    condition_value: Option<u64>,
    generation: u64,
    timeout_us: u64,
) {
    thread::spawn(move || {
        enum WaitOutcome {
            Satisfied(Vec<u8>),
            Failed(u64, &'static str),
            TimedOut,
        }
        let deadline = Instant::now() + Duration::from_micros(timeout_us);
        let mut state = lock(&shared);
        let wait_changed = state.wait_changed.clone();
        let outcome = loop {
            let cancelled = state
                .sessions
                .get_mut(&session_id)
                .is_some_and(|session| session.cancelled_waits.remove(&request_id));
            let outcome = if cancelled {
                Some(WaitOutcome::Failed(
                    messages::ERROR_CANCELLED,
                    "track wait was cancelled",
                ))
            } else {
                match state.tracks.get(&key) {
                    None => Some(WaitOutcome::Failed(
                        messages::ERROR_NOT_FOUND,
                        "track was destroyed while waiting",
                    )),
                    Some(track) if track.state.channel_generation.get() != generation => {
                        Some(WaitOutcome::Failed(
                            messages::ERROR_STALE_CHANNEL_GENERATION,
                            "channel generation changed while waiting",
                        ))
                    }
                    Some(_) if matches!(condition, 3..=6) && state.timed_track_held(key) => Some(
                        WaitOutcome::Failed(messages::ERROR_NOT_VISIBLE, "timed surface is held"),
                    ),
                    Some(track) => {
                        evaluate_wait(track, condition, condition_value).map(|observed| {
                            match Envelope::new(
                                request_id,
                                wait_payload(key, track, condition, observed),
                            )
                            .encode()
                            {
                                Ok(body) => WaitOutcome::Satisfied(body),
                                Err(_) => WaitOutcome::Failed(
                                    messages::ERROR_BAD_MESSAGE,
                                    "wait reply encoding failed",
                                ),
                            }
                        })
                    }
                }
            };
            if let Some(outcome) = outcome {
                break outcome;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break WaitOutcome::TimedOut;
            }
            // Park until a mutation calls `State::wake_waits`. Counting parked waits under the
            // lock lets every mutation skip the notify when nothing waits.
            state.parked_waits = state.parked_waits.saturating_add(1);
            state = wait_changed
                .wait_timeout(state, remaining.min(WAIT_RECHECK_INTERVAL))
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
            state.parked_waits = state.parked_waits.saturating_sub(1);
        };
        drop(state);
        let reply = match outcome {
            WaitOutcome::Satisfied(body) => Ok((messages::WAIT_SATISFIED, body)),
            WaitOutcome::Failed(code, diagnostic) => {
                protocol_error(request_id, code, false, diagnostic)
                    .map(|body| (messages::ERROR, body))
            }
            WaitOutcome::TimedOut => protocol_error(
                request_id,
                messages::ERROR_TIMEOUT,
                false,
                "track wait timed out",
            )
            .map(|body| (messages::ERROR, body)),
        };
        if let Ok((record_type, body)) = reply {
            let _ = writer.write_record(record_type, object_id, &body);
        }
        if let Some(session) = lock(&shared).sessions.get_mut(&session_id) {
            session.pending_waits = session.pending_waits.saturating_sub(1);
        }
    });
}

fn evaluate_wait(track: &TrackEntry, condition: u64, value: Option<u64>) -> Option<u64> {
    match condition {
        1 => (track.state.revision.get() > value?).then_some(track.state.revision.get()),
        2 => {
            let mask = value?;
            (mask != 0 && track.state.milestones & mask == mask).then_some(track.state.milestones)
        }
        3 => {
            let presented = track.native_visual_presented.map_or(
                if track.outer_presented {
                    track.state.last_media_id
                } else {
                    0
                },
                |(channel, epoch, id)| {
                    if channel == track.state.channel_generation && epoch == track.state.media_epoch
                    {
                        id
                    } else {
                        0
                    }
                },
            );
            (presented != 0 && presented >= value?).then_some(presented)
        }
        4 => {
            let pts = i64::try_from(value?).ok()?;
            let position = track
                .outer_position
                .filter(|p| p.decoder_reset_serial == track.decoder_reset_serial)?;
            (position.presentation_id != 0 && position.presented_pts_us >= pts)
                .then_some(position.presented_pts_us.max(0) as u64)
        }
        5 => (track.state.milestones & MILESTONE_CLOCK_STARTED != 0).then_some(1),
        6 => (track.state.milestones & MILESTONE_BUFFERED_ENDED != 0).then_some(1),
        7 => (track.state.milestones & MILESTONE_CHANNEL_ACCEPTED != 0).then_some(1),
        8 => (track.state.milestones & MILESTONE_CHANNEL_DETACHED != 0).then_some(1),
        9 => track.state.lost.then_some(1),
        _ => None,
    }
}

fn wait_payload(
    key: TrackKey,
    track: &TrackEntry,
    condition: u64,
    observed: u64,
) -> Vec<(u64, Value)> {
    vec![
        (0, Value::Unsigned(key.surface.context)),
        (1, Value::Unsigned(key.surface.surface)),
        (2, Value::Unsigned(key.track)),
        (3, Value::Unsigned(track.state.revision.get())),
        (4, Value::Unsigned(track.state.channel_generation.get())),
        (5, Value::Unsigned(condition)),
        (6, Value::Unsigned(observed)),
    ]
}

fn validate_node_mutations(
    state: &State,
    session_id: u64,
    mutations: &[NodeMutation],
) -> Result<(), ControlError> {
    let mut live = state
        .nodes
        .iter()
        .filter_map(|(key, entry)| {
            (key.session == session_id).then_some((*key, entry.node.clone()))
        })
        .collect::<HashMap<_, _>>();
    for mutation in mutations {
        match mutation {
            NodeMutation::Create(node) => {
                let key = NodeKey {
                    session: session_id,
                    context: node.owning_context_id,
                    node: node.node_id,
                };
                if live.contains_key(&key) {
                    return Err(ControlError::state("scene node identity is already live"));
                }
                validate_node_surface(state, session_id, node)?;
                live.insert(key, node.clone());
            }
            NodeMutation::Update(node) => {
                let key = NodeKey {
                    session: session_id,
                    context: node.owning_context_id,
                    node: node.node_id,
                };
                if !live.contains_key(&key) {
                    return Err(ControlError::missing("scene node does not exist"));
                }
                validate_node_surface(state, session_id, node)?;
                live.insert(key, node.clone());
            }
            NodeMutation::Delete(key) => {
                if live.remove(key).is_none() {
                    return Err(ControlError::missing("scene node does not exist"));
                }
            }
        }
    }
    pane_leases::check_count(state, session_id, Resource::Nodes, || live.len())?;
    if live.len() > state.config.media.max_nodes {
        return Err(ControlError {
            code: messages::ERROR_LIMIT_EXCEEDED,
            message: "scene node capacity is exhausted",
        });
    }
    Ok(())
}

fn validate_node_surface(
    state: &State,
    session_id: u64,
    node: &ProtocolSceneNode,
) -> Result<(), ControlError> {
    state
        .config
        .target
        .validate_node(node)
        .map_err(ControlError::bad)?;
    let surface = SurfaceKey {
        session: session_id,
        context: node.surface_context_id,
        surface: node.surface_id,
    };
    if !state.surfaces.contains_key(&surface) {
        return Err(ControlError::missing(
            "scene node references a missing surface",
        ));
    }
    if node.owning_context_id
        != state
            .sessions
            .get(&session_id)
            .map_or(0, |session| session.root_context)
    {
        return Err(ControlError::state(
            "scene node is outside the root context",
        ));
    }
    Ok(())
}

fn validate_surface_for_target(
    target: &dyn crate::presenter::PresentationTarget,
    definition: &SurfaceDefinition,
) -> Result<(), ControlError> {
    target
        .validate_surface(definition)
        .map_err(ControlError::bad)
}

fn apply_node_mutations(state: &mut State, session_id: u64, mutations: Vec<NodeMutation>) {
    let pane = state
        .sessions
        .get(&session_id)
        .map_or(0, |session| session.pane);
    for mutation in mutations {
        match mutation {
            NodeMutation::Create(node) | NodeMutation::Update(node) => {
                state.nodes.insert(
                    NodeKey {
                        session: session_id,
                        context: node.owning_context_id,
                        node: node.node_id,
                    },
                    NodeEntry { pane, node },
                );
            }
            NodeMutation::Delete(key) => {
                state.nodes.remove(&key);
            }
        }
    }
}

fn selected_visual_track(state: &State, surface: SurfaceKey) -> Option<TrackKey> {
    let active = state.surfaces.get(&surface)?.active_slots.values();
    for track in active {
        let key = TrackKey {
            surface,
            track: *track,
        };
        if state
            .tracks
            .get(&key)
            .is_some_and(|entry| !matches!(entry.configuration.kind, KindConfiguration::Audio(_)))
        {
            return Some(key);
        }
    }
    state.tracks.iter().find_map(|(key, entry)| {
        (key.surface == surface && !matches!(entry.configuration.kind, KindConfiguration::Audio(_)))
            .then_some(*key)
    })
}

fn projected_node_config(
    node: &ProtocolSceneNode,
    track: SourceKey,
    session: &SessionRuntime,
    viewport_offset: usize,
    target_profile: &str,
    target_extent: Option<vivid_protocol::geometry::TargetExtent>,
) -> Option<SceneNodeConfig> {
    if target_profile == registry::DESKTOP_SURFACE {
        let geometry = NodeGeometry::decode(&node.geometry).ok()?;
        let rect = geometry.project(target_extent?).ok()?;
        let clip = node.clip.as_ref().and_then(|clip| {
            decode_clip(clip).ok().map(|clip| ClipRect {
                x: clip.x,
                y: clip.y,
                width: clip.width,
                height: clip.height,
            })
        });
        return Some(SceneNodeConfig {
            node: NodeConfig {
                node_id: node.node_id,
                track,
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
                z_index: node.z_index,
                visible: node.visible,
                anchor_id: None,
            },
            clip,
        });
    }
    let geometry_value = Value::Map(node.geometry.clone());
    let geometry = StrictMap::new(
        "terminal scene geometry",
        &geometry_value,
        &[0, 1, 2, 3, 4, 5, 6, 7],
    )
    .ok()?;
    let kind = geometry.required_u64(0).ok()?;
    let mut x = geometry.required(1).ok()?.as_i64()?;
    let mut y = geometry.required(2).ok()?.as_i64()?;
    let width = geometry.required(3).ok()?.as_i64()?;
    let height = geometry.required(4).ok()?.as_i64()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let anchor_id = if kind == 2 {
        let context = geometry.required_u64(6).ok()?;
        let anchor = geometry.required_u64(7).ok()?;
        let position = session.anchors.get(&(context, anchor)).copied()?;
        if position.alternate != session.alternate_screen {
            return None;
        }
        x = x.checked_add(i64::try_from(position.column).ok()?.checked_shl(32)?)?;
        y = y.checked_add(i64::from(position.row).checked_shl(32)?)?;
        Some(anchor)
    } else if kind == 1 {
        None
    } else {
        return None;
    };
    // Copy mode displays logical row `r` at viewport row `r + offset`: revealing older
    // scrollback pushes the live grid, and media anchored to it, down the pane.  Applying the
    // inverse transform here made anchored images climb upward while their text moved downward.
    y = y.checked_add(i64::try_from(viewport_offset).ok()?.checked_shl(32)?)?;
    let clip = node.clip.as_ref().and_then(|clip| {
        let clip_value = Value::Map(clip.clone());
        let clip = StrictMap::new("terminal clip", &clip_value, &[0, 1, 2, 3]).ok()?;
        Some(ClipRect {
            x: clip.required(0).ok()?.as_i64()?,
            y: clip.required(1).ok()?.as_i64()?,
            width: clip.required(2).ok()?.as_i64()?,
            height: clip.required(3).ok()?.as_i64()?,
        })
    });
    Some(SceneNodeConfig {
        node: NodeConfig {
            node_id: node.node_id,
            track,
            x,
            y,
            width,
            height,
            z_index: node.z_index,
            visible: node.visible,
            anchor_id,
        },
        clip,
    })
}

fn source_descriptor(
    tracks: &HashMap<TrackKey, TrackEntry>,
    key: TrackKey,
    track: &TrackEntry,
) -> Option<SourceDescriptor> {
    Some(match &track.configuration.kind {
        KindConfiguration::VectorScene(config) => SourceDescriptor::VectorScene(config.clone()),
        KindConfiguration::Raster(config) => SourceDescriptor::Raster(config.clone()),
        KindConfiguration::EncodedImage(config) => SourceDescriptor::Image(config.clone()),
        KindConfiguration::Video(config) => SourceDescriptor::Video(config.clone()),
        KindConfiguration::Audio(config) => {
            let linked_video_source_id = tracks.iter().find_map(|(candidate, entry)| {
                (candidate.surface == key.surface
                    && candidate.track != key.track
                    && matches!(entry.configuration.kind, KindConfiguration::Video(_)))
                .then_some(candidate.track)
            });
            SourceDescriptor::Audio(AudioSourceConfig {
                linked_video_source_id,
                codec: config.codec.clone(),
                packetization: config.packetization.clone(),
                extradata: config.extradata.clone(),
                sample_rate: config.sample_rate,
                channels: u16::from(config.channels),
                channel_mask: config.channel_mask,
                bitrate: track.configuration.maximum_encoded_bits_per_second,
                max_access_unit_bytes: config.maximum_access_unit_bytes,
                codec_string: config.codec_string.clone(),
            })
        }
        _ => return None,
    })
}

fn semantic_descriptor(descriptor: &SurfaceDescriptor) -> SemanticDescriptor {
    SemanticDescriptor {
        role: descriptor.role as u64,
        title: descriptor.title.clone(),
        content_revision: descriptor.semantic_content_revision,
        semantic_availability: descriptor.semantic_availability,
        locator: descriptor.locator_hint.clone(),
    }
}

/// Reserve the immutable canvas at track admission, before any owner can send pixels.
/// Capture/projection clients own any older generations they keep after an update.
fn raster_capacity_available(state: &State, configuration: &TrackConfiguration) -> bool {
    let KindConfiguration::Raster(requested) = &configuration.kind else {
        return true;
    };
    let Ok(bytes) = media::rgba8_pixel_len(requested.width, requested.height) else {
        return false;
    };
    state
        .tracks
        .values()
        .try_fold(u64::from(bytes), |total, track| {
            if let KindConfiguration::Raster(canvas) = &track.configuration.kind {
                total.checked_add(u64::from(
                    media::rgba8_pixel_len(canvas.width, canvas.height).ok()?,
                ))
            } else {
                Some(total)
            }
        })
        .is_some_and(|total| total <= state.config.media.aggregate_retained_bytes)
}

fn supports_track(configuration: &TrackConfiguration, native: bool) -> bool {
    if configuration.direction == crate::TrackDirection::Uplink {
        return vivid_protocol::audio_input::supports(configuration);
    }
    if native
        && configuration.mode == TrackMode::Timed
        && !matches!(
            configuration.kind,
            KindConfiguration::Video(_) | KindConfiguration::Audio(_)
        )
    {
        return false;
    }
    #[cfg(feature = "vector-render")]
    if native && !native_vector::supports_kind(&configuration.kind) {
        return false;
    }
    #[cfg(feature = "vector-video")]
    if native
        && matches!(configuration.kind, KindConfiguration::Video(_))
        && !native_video::supports(configuration)
    {
        return false;
    }
    #[cfg(not(feature = "vector-render"))]
    let _ = native;
    (1..=5).contains(&configuration.slot)
        && match &configuration.kind {
            KindConfiguration::Video(video) => {
                media::is_portable_packetization(&video.codec, &video.packetization)
            }
            KindConfiguration::Audio(audio) => {
                media::validate_audio_initialization(vivid_protocol::media::AudioInitialization {
                    codec: &audio.codec,
                    packetization: &audio.packetization,
                    extradata: &audio.extradata,
                    sample_rate: audio.sample_rate,
                    channels: u16::from(audio.channels),
                })
                .is_ok()
            }
            KindConfiguration::Raster(_) | KindConfiguration::EncodedImage(_) => true,
            // Structurally supported; whether this session negotiated `vector-scene-v1` at all is
            // checked at the CREATE_TRACK/PROBE_TRACK_CONFIG call sites, which have the session.
            KindConfiguration::VectorScene(_) => true,
            _ => false,
        }
}

fn surface_ready_payload(key: SurfaceKey, surface: &SurfaceState) -> Vec<(u64, Value)> {
    vivid_protocol::surface::SurfaceReady {
        context_id: key.context,
        surface_id: key.surface,
        revision: surface.revision,
        generation: surface.generation,
        policy: surface.definition.policy,
        profile_parameters: surface.definition.profile_parameters.clone(),
    }
    .payload()
}

fn surface_status_payload(key: SurfaceKey, surface: &SurfaceEntry) -> Vec<(u64, Value)> {
    let definition = &surface.state.definition;
    let mut active_slots = surface
        .active_slots
        .iter()
        .map(|(slot, track)| (*slot, Value::Unsigned(*track)))
        .collect::<Vec<_>>();
    active_slots.sort_unstable_by_key(|(slot, _)| *slot);
    vec![
        (0, Value::Unsigned(key.context)),
        (1, Value::Unsigned(key.surface)),
        (2, Value::Unsigned(surface.state.revision.get())),
        (3, Value::Unsigned(surface.state.generation.get())),
        (4, Value::Text(definition.semantic_profile.clone())),
        (5, Value::Unsigned(definition.coordinate_model as u64)),
        (6, Value::Unsigned(definition.logical_width)),
        (7, Value::Unsigned(definition.logical_height)),
        (8, Value::Unsigned(definition.scale_numerator)),
        (9, Value::Unsigned(definition.scale_denominator)),
        (10, Value::Unsigned(u64::from(definition.rotation))),
        (
            11,
            definition
                .descriptor
                .to_value()
                .unwrap_or(Value::Map(vec![])),
        ),
        (12, Value::Unsigned(definition.policy)),
        (13, Value::Map(active_slots)),
        (14, Value::Unsigned(1)),
        (15, Value::Map(definition.profile_parameters.clone())),
    ]
}

fn track_ready_payload(
    key: TrackKey,
    configuration: &TrackConfiguration,
    state: &TrackState,
) -> Vec<(u64, Value)> {
    let mut payload = vec![
        (0, Value::Unsigned(key.surface.context)),
        (1, Value::Unsigned(key.surface.surface)),
        (2, Value::Unsigned(key.track)),
        (3, Value::Unsigned(state.revision.get())),
        (4, Value::Unsigned(state.channel_generation.get())),
        (5, Value::Unsigned(CHANNEL_OPEN_DEADLINE_US)),
        (
            6,
            Value::Unsigned(u64::from(configuration.maximum_record_body)),
        ),
        (
            7,
            Value::Map(configuration.payload(false).unwrap_or_default()),
        ),
        (8, Value::Bool(true)),
    ];
    if let KindConfiguration::Raster(raster) = &configuration.kind
        && raster.delta_enabled
    {
        payload.push((
            9,
            Value::Unsigned(u64::from(raster.maximum_delta_operations)),
        ));
    }
    payload
}

/// Retire the physical decoder identity on a visibility falling edge. A delayed PAUSE reply
/// may confirm this retirement once, but cannot confirm a subsequent hide or a new producer PLAY.
fn retire_held_decoder(state: &mut State, key: TrackKey) {
    if state
        .surfaces
        .get(&key.surface)
        .is_none_or(|surface| surface.hold.is_none())
    {
        return;
    }
    let Some(track) = state.tracks.get_mut(&key) else {
        return;
    };
    if track.configuration.mode != TrackMode::Timed {
        return;
    }
    let Some(next) = track.decoder_reset_serial.checked_add(1) else {
        let _ = track.state.lose();
        if let Some(writer) = track.channel_writer.take() {
            writer.close();
        }
        state.wake_waits();
        return;
    };
    track.hold_pause_decoder = Some(track.decoder_reset_serial);
    track.decoder_reset_serial = next;
}

/// Hold is surface intent, independent of the producer's PAUSE. The control writer is bounded
/// and asynchronous, so visibility transitions never wait on a hidden media connection.
fn set_playback_hold(state: &mut State, key: SurfaceKey, held: bool, reason: u64) {
    if !state.sessions.get(&key.session).is_some_and(|session| {
        session
            .accepted_profiles
            .contains(registry::TIMED_MEDIA_SYNC)
    }) {
        return;
    }
    let Some(surface) = state.surfaces.get(&key) else {
        return;
    };
    let old_reasons = surface.hold.as_ref().map_or(0, |hold| hold.reasons);
    let cleared = if reason == vivid_protocol::timed::HOLD_NOT_VISIBLE {
        reason | vivid_protocol::timed::HOLD_DETACHED
    } else {
        reason
    };
    let reasons = if held {
        old_reasons | reason
    } else {
        old_reasons & !cleared
    };
    let held = reasons != 0;
    if surface
        .hold
        .as_ref()
        .is_some_and(|hold| hold.held == held && hold.reasons == reasons)
        || (surface.hold.is_none() && !held)
    {
        return;
    }
    let Some(serial) = surface
        .hold
        .as_ref()
        .map_or(Some(1), |hold| hold.serial.checked_add(1))
    else {
        if let Some(session) = state.sessions.get(&key.session) {
            session.writer.close();
        }
        return;
    };
    let previous = surface.hold.as_ref().and_then(|hold| hold.position);
    let clock = state
        .tracks
        .iter()
        .filter(|(track, entry)| {
            track.surface == key && entry.configuration.mode == TrackMode::Timed
        })
        .max_by_key(|(_, entry)| matches!(entry.configuration.kind, KindConfiguration::Audio(_)));
    let observed = clock.and_then(|(track, entry)| {
        entry
            .outer_position
            .and_then(|p| p.clock_pts_us)
            .map(|pts_us| crate::HeldPosition {
                track_id: track.track,
                channel_generation: entry.state.channel_generation.get(),
                epoch: entry.state.media_epoch,
                pts_us,
                estimated: true,
            })
    });
    let position = if held {
        observed.or(previous)
    } else {
        previous.or(observed)
    };
    let playing_intent = state
        .tracks
        .iter()
        .any(|(track, entry)| track.surface == key && entry.playing);
    let hold = crate::PlaybackHold {
        context_id: key.context,
        surface_id: key.surface,
        serial,
        held,
        reasons,
        playing_intent,
        recovery_required: true,
        position,
    };
    if let Ok(payload) = hold.payload()
        && let Ok(body) = Envelope::new(0, payload).encode()
        && let Some(session) = state.sessions.get(&key.session)
    {
        let _ = session
            .writer
            .write_record(messages::PLAYBACK_HOLD, key.surface, &body);
    }
    state.surfaces.get_mut(&key).unwrap().hold = Some(hold);
    state.wake_waits();
}

fn track_position(track: &TrackEntry) -> Option<super::BridgePositionSnapshot> {
    let position = track
        .outer_position
        .filter(|p| p.decoder_reset_serial == track.decoder_reset_serial);
    #[cfg(feature = "vector-video")]
    let position = native_video::playback_position(track, Instant::now()).or(position);
    position
}

fn track_status_payload(
    key: TrackKey,
    track: &TrackEntry,
    gain_supported: bool,
) -> Vec<(u64, Value)> {
    let position = track_position(track);
    let timed_video = matches!(track.configuration.kind, KindConfiguration::Video(_));
    let mut payload = vec![
        (0, Value::Unsigned(key.surface.context)),
        (1, Value::Unsigned(key.surface.surface)),
        (2, Value::Unsigned(key.track)),
        (3, Value::Unsigned(track.state.revision.get())),
        (4, Value::Unsigned(track.configuration.kind.kind() as u64)),
        (5, Value::Unsigned(track.configuration.mode as u64)),
        (6, Value::Unsigned(if track.state.lost { 6 } else { 1 })),
        (7, Value::Unsigned(track.state.channel_generation.get())),
        (
            8,
            Value::Unsigned(if track.channel_writer.is_some() { 1 } else { 0 }),
        ),
        (9, Value::Unsigned(track.state.milestones)),
        (10, Value::Unsigned(u64::from(track.state.media_epoch))),
        (11, Value::Unsigned(track.state.last_media_id)),
        (12, Value::Unsigned(track.last_record_sequence)),
        (13, signed(position.map_or(0, |p| p.decoded_pts_us))),
        (14, signed(position.map_or(0, |p| p.presented_pts_us))),
        (
            15,
            Value::Unsigned(position.map_or(
                if timed_video {
                    0
                } else {
                    track.native_visual_presented.map_or(
                        u64::from(track.outer_presented),
                        |(channel, epoch, id)| {
                            if channel == track.state.channel_generation
                                && epoch == track.state.media_epoch
                            {
                                id
                            } else {
                                0
                            }
                        },
                    )
                },
                |p| p.presentation_id,
            )),
        ),
        (16, Value::Unsigned(track.state.flow.sent_body_bytes)),
        (17, Value::Unsigned(track.state.flow.sent_media_records)),
        (18, Value::Unsigned(track.state.flow.maximum_body_bytes)),
        (19, Value::Unsigned(track.state.flow.maximum_media_records)),
        (20, Value::Unsigned(0)),
    ];
    if let Some(position) = position
        && let Some(pts) = position.clock_pts_us
    {
        payload.push((
            21,
            Value::Map(vec![
                (3, Value::Unsigned(position.state)),
                (4, signed(pts)),
                (5, Value::Unsigned(u64::from(track.state.media_epoch))),
                (10, Value::Unsigned(track.state.revision.get())),
            ]),
        ));
    }
    #[cfg(feature = "vector-video")]
    if let Some(fields) = native_video::playback_fields(key, track, Instant::now()) {
        payload.retain(|(key, _)| *key != 21);
        payload.push((
            21,
            Value::Map(fields.into_iter().filter(|(key, _)| *key >= 3).collect()),
        ));
    }
    if gain_supported && matches!(track.configuration.kind, KindConfiguration::Audio(_)) {
        payload.push((23, Value::Unsigned(track.audio_gain.raw())));
    }
    payload
}

fn surface_key_from_map(session: u64, map: &StrictMap<'_>) -> Result<SurfaceKey, ControlError> {
    Ok(SurfaceKey {
        session,
        context: required_u64(map, 0)?,
        surface: required_u64(map, 1)?,
    })
}

fn track_key(session: u64, context: u64, surface: u64, track: u64) -> TrackKey {
    TrackKey {
        surface: SurfaceKey {
            session,
            context,
            surface,
        },
        track,
    }
}

fn track_key_from_map(session: u64, map: &StrictMap<'_>) -> Result<TrackKey, ControlError> {
    Ok(TrackKey {
        surface: surface_key_from_map(session, map)?,
        track: required_u64(map, 2)?,
    })
}

fn track_key_from_value(session: u64, value: &Value) -> Result<TrackKey, ControlError> {
    let map = StrictMap::new(
        "track identity",
        value,
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
    )
    .map_err(|_| ControlError::bad("invalid track identity"))?;
    track_key_from_map(session, &map)
}

fn required_u64(map: &StrictMap<'_>, key: u64) -> Result<u64, ControlError> {
    map.required_u64(key)
        .map_err(|_| ControlError::bad("missing or invalid unsigned field"))
}

fn require_root_context(
    state: &State,
    session_id: u64,
    context_id: u64,
) -> Result<(), ControlError> {
    if state
        .sessions
        .get(&session_id)
        .is_some_and(|session| session.root_context == context_id)
    {
        Ok(())
    } else {
        Err(ControlError::state(
            "this presenter exposes only its finite root context",
        ))
    }
}

fn retire_track_deliveries(state: &mut State, key: TrackKey) {
    let pending_deliveries = state
        .deliveries
        .iter()
        .filter_map(|(delivery_id, delivery)| (delivery.track == key).then_some(*delivery_id))
        .collect::<Vec<_>>();
    for delivery_id in pending_deliveries {
        if let Some(delivery) = state.deliveries.remove(&delivery_id) {
            // Release while the track and its channel writer still exist. The actor can retain the
            // event shell, but its missing delivery identity makes that shell harmless.
            release_delivery_allowance(state, &delivery);
        }
    }
}

fn remove_track(state: &mut State, key: TrackKey) -> Result<(), ControlError> {
    if !state.tracks.contains_key(&key) {
        return Err(ControlError::missing("track does not exist"));
    }
    if let Ok(window) = super::overlay_host::owner(key.surface.session)
        .context(key.surface.context)
        .and_then(|context| context.surface(key.surface.surface))
    {
        state.overlays.forget_track(window, key.track);
    }
    retire_track_deliveries(state, key);
    let removed = state
        .tracks
        .remove(&key)
        .expect("track existence checked above");
    if let Some(writer) = removed.channel_writer {
        // The connection reader owns another writer reference. Removing the
        // retained track alone cannot unblock an idle authenticated channel.
        writer.close();
    }
    state.wake_waits();
    if let Some(surface) = state.surfaces.get_mut(&key.surface) {
        let slots = surface.active_slots.len();
        surface
            .active_slots
            .retain(|_, track_id| *track_id != key.track);
        if surface.active_slots.len() != slots {
            surface.state.revision = surface
                .state
                .revision
                .advance()
                .map_err(|_| ControlError::state("surface revision exhausted"))?;
        }
    }
    Ok(())
}

fn cancel_overlay_host_requests(state: &mut State, matches: impl Fn(BridgeSurfaceKey) -> bool) {
    let mut ids: HashSet<_> = state
        .overlay_relay
        .reservations
        .iter()
        .filter_map(|(id, (surface, _, _))| matches(*surface).then_some(*id))
        .collect();
    ids.extend(
        state
            .overlay_relay
            .queued
            .iter()
            .filter_map(|request| matches(request.surface).then_some(request.id)),
    );
    for id in &ids {
        state.overlay_relay.pending.remove(id);
        state.overlay_relay.reservations.remove(id);
        state.overlay_relay.clipboard.remove(id);
        state.overlay_relay.actions.remove(id);
    }
    state
        .overlay_relay
        .queued
        .retain(|request| !ids.contains(&request.id));
}

fn remove_surface_children(state: &mut State, surface: SurfaceKey) {
    bridge_file_drop::retire_surface(state, surface);
    if let Ok(id) = super::overlay_host::owner(surface.session)
        .context(surface.context)
        .and_then(|context| context.surface(surface.surface))
    {
        state.overlays.close_surface(id);
    }
    cancel_overlay_host_requests(state, |key| {
        key.producer == surface.session
            && key.context == surface.context
            && key.surface == surface.surface
    });
    state.overlay_layouts.remove(&surface);
    state
        .released_overlay_layouts
        .retain(|(key, _)| *key != surface);
    let tracks = state
        .tracks
        .keys()
        .copied()
        .filter(|key| key.surface == surface)
        .collect::<Vec<_>>();
    for track in tracks {
        let _ = remove_track(state, track);
    }
    state.nodes.retain(|key, node| {
        !(key.session == surface.session
            && node.node.surface_context_id == surface.context
            && node.node.surface_id == surface.surface)
    });
}

/// Write every overlay lane record queued for one session, in arrival order. A session whose lane
/// has not authenticated yet simply keeps its queue; the initial snapshot [`Overlays::open_lane`]
/// queues on lane authentication drains it once the writer exists.
fn flush_overlay_lane(state: &mut State, session_id: u64) {
    if state.overlays.take_lane_overflow(session_id) {
        desktop_input::revoke(state, session_id, 9, true);
        return;
    }
    let Some(writer) = state
        .sessions
        .get(&session_id)
        .and_then(|session| session.overlay_lane.clone())
    else {
        return;
    };
    for record in state.overlays.take_pending(session_id) {
        let Ok(body) = Envelope::new(0, record.payload).encode() else {
            continue;
        };
        if writer
            .write_record_retained(
                record.record_type,
                record.object_id,
                &body,
                record
                    .retention
                    .map(|permit| Box::new(permit) as Box<dyn Send>),
            )
            .is_err()
        {
            break;
        }
    }
}

/// Write every overlay lane record queued for each of these sessions.
fn flush_overlay_lanes(state: &mut State, sessions: &[u64]) {
    for session_id in sessions {
        flush_overlay_lane(state, *session_id);
    }
}

fn retire_pane_sessions(state: &mut State, pane: PaneId) {
    let owners: Vec<_> = state
        .sessions
        .iter()
        .filter_map(|(id, session)| (session.pane == pane).then_some(*id))
        .collect();
    state.leases.retain(|_, lease| lease.pane != pane);
    for owner in owners {
        cleanup_session(state, owner);
    }
}

fn cleanup_session(state: &mut State, session: u64) {
    bridge_file_drop::retire_session(state, session);
    pane_leases::retire_children(state, session);
    cancel_overlay_host_requests(state, |key| key.producer == session);
    desktop_input::revoke(state, session, 5, true);
    state
        .overlay_layouts
        .retain(|key, _| key.session != session);
    state
        .released_overlay_layouts
        .retain(|(key, _)| key.session != session);
    if let Some(runtime) = state.sessions.remove(&session) {
        runtime.writer.close();
        if let Some(lane) = runtime.overlay_lane {
            lane.close();
        }
    }
    state.overlays.remove_session(session);
    let surfaces = state
        .surfaces
        .keys()
        .copied()
        .filter(|key| key.session == session)
        .collect::<Vec<_>>();
    for surface in surfaces {
        state.surfaces.remove(&surface);
        remove_surface_children(state, surface);
    }
    state.nodes.retain(|key, _| key.session != session);
    state
        .transactions
        .retain(|(owner, _, _), _| *owner != session);
    state.idempotency.retain(|(owner, _), _| *owner != session);
    #[cfg(feature = "vector-audio")]
    state.audio_drains.retain(|(owner, _), _| *owner != session);
    state
        .idempotency_order
        .retain(|(owner, _)| *owner != session);
    state
        .projected_sources
        .retain(|source| source.producer != session);
    state.wake_waits();
}

fn suspend_session(
    state: &mut State,
    session_id: u64,
    lease_key: LeaseKey,
) -> Option<(LeaseKey, u64, Instant)> {
    bridge_file_drop::retire_session(state, session_id);
    #[cfg(feature = "vector-render")]
    state.overlays.suspend_native(session_id);
    cancel_overlay_host_requests(state, |key| key.producer == session_id);
    desktop_input::revoke(state, session_id, 7, true);
    let (resume_key, generation) = state.sessions.get(&session_id).map(|session| {
        (
            Secret32::new(*session.resume_key.expose()),
            session.resume_generation,
        )
    })?;
    let deadline = {
        let lease = state.leases.get_mut(&lease_key)?;
        let next_state = lease.machine.confirm_transport_lost(false).ok();
        if matches!(next_state, Some(LeaseState::Active | LeaseState::Reserved))
            && let Some(retry) = &lease.retry
        {
            let deadline = retry.deadline;
            if let Some(session) = state.sessions.get_mut(&session_id) {
                session.closed = true;
            }
            return Some((lease_key, generation, deadline));
        }
        if next_state != Some(LeaseState::Suspended) {
            cleanup_session(state, session_id);
            state.leases.remove(&lease_key);
            return None;
        }
        let deadline =
            Instant::now() + Duration::from_micros(lease.definition.requested_disconnect_grace_us);
        lease.resume_key = Some(resume_key);
        lease.grace_deadline = Some(deadline);
        lease.revision = lease.revision.saturating_add(1);
        deadline
    };
    #[cfg(any(feature = "vector-audio", feature = "vector-video"))]
    if !native_hold::suspend(state, session_id) {
        cleanup_session(state, session_id);
        state.leases.remove(&lease_key);
        return None;
    }
    if let Some(session) = state.sessions.get_mut(&session_id) {
        session.closed = true;
        session.cancelled_waits.clear();
        session.pending_waits = 0;
        session.anchors.clear();
        session.seen_anchors.clear();
    }
    // The writer/resume incarnation has retired. Its unresolved physical copies
    // can never complete, and must not retain the resumed owner's scene budget.
    state.overlays.forget_presentations(session_id);
    // Uncommitted work cannot survive the connection that owned its transaction.
    state
        .transactions
        .retain(|(owner, _, _), _| *owner != session_id);
    for (key, track) in &mut state.tracks {
        if key.surface.session != session_id {
            continue;
        }
        if let Some(writer) = track.channel_writer.take() {
            writer.close();
        }
        track.microphone.take();
        track.playing = false;
        track.recovery_pending = matches!(track.configuration.kind, KindConfiguration::Video(_));
        track.recovery_requested = false;
        track.discard_blocked_for_recovery = false;
        if matches!(
            track.configuration.kind,
            KindConfiguration::Video(_) | KindConfiguration::Audio(_)
        ) {
            track.retained = None;
            track.retained_raster = None;
            #[cfg(feature = "vector-audio")]
            native_audio::clear(track);
            #[cfg(feature = "vector-video")]
            {
                native_video::clear(track);
            }
        }
        let _ = track.state.detach();
    }
    if let Some(lease) = state.leases.get(&lease_key) {
        pane_leases::notify(state, lease_key, lease, 2);
    }
    state.wake_waits();
    state
        .deliveries
        .retain(|_, delivery| delivery.track.surface.session != session_id);
    state
        .projected_sources
        .retain(|source| source.producer != session_id);
    Some((lease_key, generation, deadline))
}

fn spawn_lease_expiry(
    shared: Arc<Mutex<State>>,
    lease_key: LeaseKey,
    session_id: u64,
    generation: u64,
    deadline: Instant,
) {
    if lease_key.issuer.is_some() {
        // Wire-created leases share the bounded maintenance sweep, including repeat disconnects.
        return;
    }
    let _ = thread::Builder::new()
        .name("vivid-presenter-lease-grace".into())
        .spawn(move || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                thread::sleep(remaining);
            }
            let mut state = lock(&shared);
            let expired = state.leases.get(&lease_key).is_some_and(|lease| {
                lease.active_session == Some(session_id)
                    && lease.machine.resume_generation().get() == generation
                    && ((lease.machine.state() == LeaseState::Suspended
                        && lease
                            .grace_deadline
                            .is_some_and(|value| value <= Instant::now()))
                        || lease
                            .retry
                            .as_ref()
                            .is_some_and(|retry| retry.deadline <= Instant::now()))
            });
            if expired {
                cleanup_session(&mut state, session_id);
                if let Some(mut lease) = state.leases.remove(&lease_key) {
                    let _ = lease.machine.expire();
                    pane_leases::notify(&state, lease_key, &lease, 7);
                }
                advance_projection(&mut state);
            }
        });
}

fn detach_session(state: &mut State, session: u64) {
    bridge_file_drop::retire_session(state, session);
    pane_leases::retire_children(state, session);
    cancel_overlay_host_requests(state, |key| key.producer == session);
    desktop_input::revoke(state, session, 10, true);
    let Some(runtime) = state.sessions.get_mut(&session) else {
        return;
    };
    runtime.closed = true;
    runtime.cancelled_waits.clear();
    runtime.pending_waits = 0;
    let anchors = runtime.anchors.clone();

    // Clean root close may retain anchored static pixels, but vector windows
    // and text services have ended. Retire their native scenes and owner charges.
    state.overlays.remove_session(session);
    state
        .overlay_layouts
        .retain(|key, _| key.session != session);
    state
        .released_overlay_layouts
        .retain(|(key, _)| key.session != session);

    let tracks = state
        .tracks
        .keys()
        .copied()
        .filter(|key| key.surface.session == session)
        .collect::<Vec<_>>();
    for key in tracks {
        let retain = state.tracks.get(&key).is_some_and(|track| {
            has_retained_media(track)
                && matches!(
                    track.configuration.kind,
                    KindConfiguration::EncodedImage(_) | KindConfiguration::Raster(_)
                )
        });
        if retain {
            if let Some(track) = state.tracks.get_mut(&key) {
                // Retained pixels outlive the owner, but its transport must not.
                // The reader holds another writer reference until explicitly closed.
                if let Some(writer) = track.channel_writer.take() {
                    writer.close();
                }
                track.playing = false;
            }
        } else {
            let _ = remove_track(state, key);
        }
    }

    let static_surfaces = state
        .tracks
        .keys()
        .filter(|key| key.surface.session == session)
        .map(|key| key.surface)
        .collect::<HashSet<_>>();
    let retained_surfaces = state
        .nodes
        .values()
        .filter_map(|node| {
            let surface = SurfaceKey {
                session,
                context: node.node.surface_context_id,
                surface: node.node.surface_id,
            };
            (node_uses_live_anchor(&node.node, &anchors) && static_surfaces.contains(&surface))
                .then_some(surface)
        })
        .collect::<HashSet<_>>();
    let tracks = state
        .tracks
        .keys()
        .copied()
        .filter(|key| key.surface.session == session && !retained_surfaces.contains(&key.surface))
        .collect::<Vec<_>>();
    for track in tracks {
        let _ = remove_track(state, track);
    }
    state
        .surfaces
        .retain(|key, _| key.session != session || retained_surfaces.contains(key));
    state.nodes.retain(|key, node| {
        key.session != session
            || (node_uses_live_anchor(&node.node, &anchors)
                && retained_surfaces.contains(&SurfaceKey {
                    session,
                    context: node.node.surface_context_id,
                    surface: node.node.surface_id,
                }))
    });
    state
        .transactions
        .retain(|(owner, _, _), _| *owner != session);
    state.idempotency.retain(|(owner, _), _| *owner != session);
    #[cfg(feature = "vector-audio")]
    state.audio_drains.retain(|(owner, _), _| *owner != session);
    state
        .idempotency_order
        .retain(|(owner, _)| *owner != session);
}

fn node_uses_live_anchor(
    node: &ProtocolSceneNode,
    anchors: &HashMap<(u64, u64), TerminalAnchor>,
) -> bool {
    let geometry = Value::Map(node.geometry.clone());
    let Ok(geometry) = StrictMap::new(
        "terminal scene geometry",
        &geometry,
        &[0, 1, 2, 3, 4, 5, 6, 7],
    ) else {
        return false;
    };
    geometry.required_u64(0).ok() == Some(2)
        && geometry
            .required_u64(6)
            .ok()
            .zip(geometry.required_u64(7).ok())
            .is_some_and(|anchor| anchors.contains_key(&anchor))
}

/// The bounded rolling window a projected track's producer may keep in flight.
///
/// The immutable inflight-byte limit the track declared is the ceiling; `ROLLING_FLOW_RECORDS`
/// keeps a single source from occupying the bridge with more small records than an
/// acknowledgement round trip needs.
fn rolling_flow_window(track: &TrackEntry) -> (u64, u64) {
    let maximum_record_body = u64::from(track.configuration.maximum_record_body);
    let records = ROLLING_FLOW_RECORDS.min(
        track
            .configuration
            .maximum_inflight_body_bytes
            .checked_div(maximum_record_body)
            .unwrap_or(0)
            .max(INITIAL_FLOW_RECORDS),
    );
    let bytes = track
        .configuration
        .maximum_inflight_body_bytes
        .min(maximum_record_body.saturating_mul(records));
    (bytes, records)
}

/// Expand a track to its bounded rolling window and publish the new maxima.
fn grant_rolling_flow(key: TrackKey, track: &mut TrackEntry) {
    let (bytes, records) = rolling_flow_window(track);
    track.state.flow.raise_maxima(
        track.state.flow.sent_body_bytes.saturating_add(bytes),
        track.state.flow.sent_media_records.saturating_add(records),
    );
    send_flow_update(key, track);
}

/// Return the flow allowance a finished delivery was holding.
///
/// A pane producer spends allowance when it writes a record and only gets it back when the
/// record leaves the bridge. Whether the outer presenter displayed the record decides milestones
/// and recovery, not flow: a delivery the bridge failed or abandoned - which every outer resize
/// can cause, since it rebuilds the outer session under in-flight media - has stopped occupying
/// the bridge either way. Withholding the allowance from those would shrink the producer's window
/// by one record each time until it reaches zero and the producer blocks in a credit wait forever.
fn release_delivery_allowance(state: &mut State, delivery: &PendingDelivery) {
    let Some(track) = state.tracks.get_mut(&delivery.track) else {
        return;
    };
    if track.state.channel_generation != delivery.channel_generation {
        return;
    }
    // Flow maxima and sent totals are cumulative. A completed delivery returns exactly the bytes
    // and one record that it occupied; topping the *available* balance back up to the full rolling
    // window here would grant a fresh window for every one record retired. The one-time transition
    // from the initial grant to rolling flow is handled by `complete_bridge_delivery`.
    track.state.flow.raise_maxima(
        track
            .state
            .flow
            .maximum_body_bytes
            .saturating_add(delivery.bytes),
        track.state.flow.maximum_media_records.saturating_add(1),
    );
    send_flow_update(delivery.track, track);
}

/// The reason a raster delta chain cannot continue: no base frame to apply it to, media §13.
const NEED_FULL_FRAME_NO_BASE: u64 = 1;

fn track_address(key: TrackKey, track: &TrackEntry) -> vivid_protocol::track::TrackAddress {
    vivid_protocol::track::TrackAddress {
        context_id: key.surface.context,
        surface_id: key.surface.surface,
        track_id: key.track,
        channel_generation: track.state.channel_generation,
    }
}

fn send_flow_update(key: TrackKey, track: &TrackEntry) {
    let Some(writer) = &track.channel_writer else {
        return;
    };
    if let Ok(body) = Envelope::new(
        0,
        vivid_protocol::track::max_channel_data_payload(
            track_address(key, track),
            track.state.flow.maximum_body_bytes,
            track.state.flow.maximum_media_records,
        ),
    )
    .encode()
    {
        let _ = writer.write_record(messages::MAX_CHANNEL_DATA, key.track, &body);
    }
}

fn send_need_keyframe(key: TrackKey, track: &TrackEntry, minimum_epoch: u32, reason: u64) -> bool {
    let Some(writer) = &track.channel_writer else {
        return false;
    };
    if let Ok(body) = Envelope::new(
        0,
        vivid_protocol::track::need_keyframe_payload(
            track_address(key, track),
            minimum_epoch,
            reason,
        ),
    )
    .encode()
    {
        return writer
            .write_record(messages::NEED_KEYFRAME, key.track, &body)
            .is_ok();
    }
    false
}

fn send_need_full_frame(key: TrackKey, track: &TrackEntry) {
    let Some(writer) = &track.channel_writer else {
        return;
    };
    if let Ok(body) = Envelope::new(
        0,
        vivid_protocol::track::need_full_frame_payload(
            track_address(key, track),
            NEED_FULL_FRAME_NO_BASE,
        ),
    )
    .encode()
    {
        let _ = writer.write_record(messages::NEED_FULL_FRAME, key.track, &body);
    }
}

pub(super) fn presenter_contract(policy: &PresenterConfig) -> ResourceContract {
    let config = &policy.media;
    let target = policy.target.as_ref();
    let mut contract = ResourceContract::denied();
    for (resource, value) in [
        (Resource::Surfaces, config.max_sources as u64),
        (Resource::Tracks, config.max_sources as u64),
        (Resource::Nodes, config.max_nodes as u64),
        (Resource::VideoTracks, config.max_sources as u64),
        (Resource::AudioTracks, config.max_sources as u64),
        (Resource::RasterTracks, config.max_sources as u64),
        (Resource::ImageTracks, config.max_sources as u64),
        (Resource::DecoderInstances, config.max_sources as u64),
        (Resource::CodedPixelsPerTrack, 8192 * 8192),
        (Resource::DecodedPixelsPerSecond, 8192 * 8192 * 60),
        (Resource::EncodedBitsPerSecond, 1_000_000_000),
        (Resource::MediaRecordsPerSecond, 4_000),
        (Resource::AudioSampleRate, 192_000),
        (Resource::AudioChannelsPerTrack, 8),
        (Resource::InflightMediaBytes, config.ipc_queue_bytes as u64),
        (Resource::TrackConnections, config.max_sources as u64),
        (
            Resource::RetainedPixels,
            config.aggregate_retained_bytes / 4,
        ),
        (
            Resource::MediaRecordBody,
            u64::from(vivid_protocol::HARD_MAX_RECORD_BODY),
        ),
        (
            Resource::ControlRecordBody,
            u64::from(vivid_protocol::CONTROL_MAX_RECORD_BODY),
        ),
        (Resource::PendingRequests, 256),
        (Resource::RegisteredWaits, MAX_WAITS as u64),
        (Resource::IdempotencyEntries, 256),
        (Resource::ChildSessionLeases, 0),
        (Resource::DisconnectGraceUs, 0),
        (
            Resource::InputEventsPerSecond,
            if policy
                .supported_profiles
                .iter()
                .any(|profile| profile == registry::DESKTOP_INPUT)
            {
                1000
            } else {
                0
            },
        ),
        (Resource::ObservationQueueEntries, 64),
        (Resource::ImageCacheBytes, config.aggregate_retained_bytes),
        (Resource::OpenSceneTransactions, config.max_nodes as u64),
        (Resource::ChildContexts, 0),
        (Resource::SuspendedChildSessions, 0),
        (
            Resource::PendingChannelOpenAttempts,
            config.max_sources as u64,
        ),
        (
            Resource::ActiveTerminalAnchors,
            if target.accepts_anchors() {
                config.max_anchors as u64
            } else {
                0
            },
        ),
        (
            Resource::SeenTerminalAnchorIds,
            if target.accepts_anchors() {
                config.max_anchors as u64
            } else {
                0
            },
        ),
    ] {
        contract.set(resource, value);
    }
    contract
}

fn target_descriptor(metrics: Metrics) -> Vec<(u64, Value)> {
    vec![
        (0, Value::Unsigned(u64::from(metrics.viewport_width))),
        (1, Value::Unsigned(u64::from(metrics.viewport_height))),
        (2, Value::Unsigned(u64::from(metrics.columns))),
        (3, Value::Unsigned(u64::from(metrics.rows))),
        (4, Value::Unsigned(u64::from(metrics.cell_width))),
        (5, Value::Unsigned(u64::from(metrics.cell_height))),
        (6, Value::Bool(true)),
        (7, Value::Unsigned(3)),
        (8, Value::Unsigned(MAX_ACTIVE_ANCHORS as u64)),
    ]
}

fn target_changed_payload(target: &TargetState, reason_mask: u64) -> Vec<(u64, Value)> {
    let mut payload = target.descriptor.clone();
    payload.push((9, Value::Unsigned(target.generation)));
    payload.push((10, Value::Unsigned(reason_mask)));
    payload
}

fn protocol_error(
    request_id: u64,
    code: u64,
    fatal: bool,
    diagnostic: impl Into<String>,
) -> io::Result<Vec<u8>> {
    ErrorReply {
        code,
        request_id,
        detail: ErrorDetail::new(vec![]).map_err(io::Error::other)?,
        fatal,
        diagnostic: diagnostic.into(),
    }
    .encode()
    .map_err(io::Error::other)
}

fn send_fatal(writer: &Writer, request_id: u64, code: u64, diagnostic: &'static str) -> io::Error {
    if let Ok(body) = protocol_error(request_id, code, true, diagnostic) {
        let _ = writer.write_record(messages::ERROR, 0, &body);
    }
    io::Error::new(io::ErrorKind::InvalidData, diagnostic)
}

fn advance_projection(state: &mut State) {
    state.projection_revision = state.projection_revision.saturating_add(1);
}

fn kind_name(kind: &KindConfiguration) -> &'static str {
    match kind {
        KindConfiguration::Video(_) => "video",
        KindConfiguration::Audio(_) => "audio",
        KindConfiguration::VectorScene(_) => "vector",
        KindConfiguration::Raster(_) => "raster",
        KindConfiguration::EncodedImage(_) => "image",
        _ => "unknown",
    }
}

fn nonnegative(value: i32) -> Value {
    if value >= 0 {
        Value::Unsigned(value as u64)
    } else {
        Value::Negative(i64::from(value))
    }
}

fn signed(value: i64) -> Value {
    if value >= 0 {
        Value::Unsigned(value as u64)
    } else {
        Value::Negative(value)
    }
}

fn hex(bytes: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut value = String::with_capacity(64);
    for byte in bytes {
        value.push(DIGITS[(byte >> 4) as usize] as char);
        value.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    value
}

fn profile_fingerprint(target_profile: &str, accepted_profiles: &[String]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"VIVID-GATEWAY-PROFILES-1");
    hasher.update((target_profile.len() as u64).to_be_bytes());
    hasher.update(target_profile.as_bytes());
    for profile in accepted_profiles {
        hasher.update((profile.len() as u64).to_be_bytes());
        hasher.update(profile.as_bytes());
    }
    hasher.finalize().into()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn with_context(error: io::Error, context: &'static str) -> io::Error {
    io::Error::new(error.kind(), format!("{context}: {error}"))
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
#[path = "overlay_backlog_socket_tests.rs"]
mod backlog_socket_tests;

#[cfg(test)]
mod tests {
    use super::super::config::BridgeSourceKey;
    use super::*;
    use crate::{
        CoordinateModel, Fit, LaneClass, MILESTONE_OUTPUT_READY, ProducerAuthentication,
        ProducerConfig, RequestMetadata, SceneNode, SessionLeaseBuilder, SlotBinding,
        SurfaceDefinition, SurfaceDescriptor, SurfaceRole, TrackWaitCondition,
    };
    use vivid_protocol::track::{
        AudioConfiguration, KindConfiguration, RasterConfiguration, TrackMode,
    };

    /// A local `PresenterListener` for gateway tests. Unix uses a filesystem socket while Windows
    /// uses the same loopback TCP transport as the shipping nested presenter.
    #[cfg(unix)]
    struct TestSocketListener {
        inner: std::os::unix::net::UnixListener,
        endpoint: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl TestSocketListener {
        fn bind(path: std::path::PathBuf) -> io::Result<Self> {
            let inner = std::os::unix::net::UnixListener::bind(&path)?;
            inner.set_nonblocking(true)?;
            Ok(Self {
                inner,
                endpoint: path,
            })
        }
    }

    #[cfg(unix)]
    impl PresenterListener for TestSocketListener {
        fn endpoint(&self) -> String {
            format!("unix:{}", self.endpoint.display())
        }

        fn accept(&self) -> io::Result<Transport> {
            let (stream, _) = self.inner.accept()?;
            stream.set_nonblocking(false)?;
            let reader = stream.try_clone()?;
            let cancel_reader = reader.try_clone()?;
            let cancel_writer = stream.try_clone()?;
            let cancel = crate::presenter::ConnectionCancel::new(move || {
                let _ = cancel_reader.shutdown(std::net::Shutdown::Both);
                let _ = cancel_writer.shutdown(std::net::Shutdown::Both);
            });
            let timeout = Arc::new(|_: Option<Duration>| Ok(()));
            Ok(Transport::new(
                Box::new(reader),
                Box::new(stream),
                cancel,
                timeout,
            ))
        }
    }

    #[test]
    fn terminating_presenter_cannot_advertise_unimplemented_overlay_profiles() {
        use crate::presenter::SocketListener;
        for profile in [
            registry::VECTOR_SCENE,
            registry::TERMINAL_OVERLAY,
            registry::OVERLAY_INPUT,
            registry::OVERLAY_TEXT,
            registry::OVERLAY_TEXT_LAYOUT,
            registry::OVERLAY_TYPOGRAPHY,
            registry::OVERLAY_PAINT,
            registry::OVERLAY_POINTER,
            registry::OVERLAY_ENV,
            registry::OVERLAY_A11Y,
        ] {
            let listener = SocketListener::bind("tcp:127.0.0.1:0").unwrap();
            let mut config = PresenterConfig::terminal(MediaConfig::default());
            config.supported_profiles.push(profile.to_owned());
            let error = VirtualVivid::start_configured(listener, config, None)
                .expect_err("must reject unsupported renderer");
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
    }

    #[cfg(windows)]
    struct TestSocketListener {
        inner: std::net::TcpListener,
        endpoint: String,
    }

    #[cfg(windows)]
    impl TestSocketListener {
        fn bind(_path: std::path::PathBuf) -> io::Result<Self> {
            let inner = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
            inner.set_nonblocking(true)?;
            let endpoint = format!("tcp:{}", inner.local_addr()?);
            Ok(Self { inner, endpoint })
        }
    }

    #[cfg(windows)]
    impl PresenterListener for TestSocketListener {
        fn endpoint(&self) -> String {
            self.endpoint.clone()
        }

        fn accept(&self) -> io::Result<Transport> {
            let (stream, peer) = self.inner.accept()?;
            if !peer.ip().is_loopback() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "test presenter peer is not loopback",
                ));
            }
            stream.set_nonblocking(false)?;
            super::super::socket::tcp_transport(stream)
        }
    }

    pub(super) fn producer(endpoint: String, secret: &str) -> ProducerConfig {
        ProducerConfig {
            endpoint_control: Some(endpoint.clone()),
            endpoint_interactive: Some(endpoint.clone()),
            endpoint_realtime: Some(endpoint.clone()),
            endpoint_bulk: Some(endpoint),
            authentication: ProducerAuthentication::root_hex(secret).unwrap(),
            producer_name: "vvmux-inner-test".into(),
            producer_version: "1.5".into(),
            target_profile: crate::TERMINAL_SURFACE.into(),
            required_profiles: vec![
                crate::LIVE_MEDIA.into(),
                crate::OBSERVABILITY.into(),
                crate::TERMINAL_SURFACE.into(),
                crate::TIMED_MEDIA.into(),
                crate::CORE_CONTROL.into(),
            ],
            optional_profiles: vec![crate::AUDIO_GAIN.into()],
            ..ProducerConfig::default()
        }
    }

    #[test]
    fn anchorless_terminal_motion_does_not_advance_projection() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        let revision = presenter.revision();

        for _ in 0..1_000 {
            presenter.scroll_anchors(7, 1, false);
            presenter.clear_anchors(7, false);
        }

        assert_eq!(presenter.revision(), revision);
    }

    pub(super) fn surface(context_id: u64, surface_id: u64) -> SurfaceDefinition {
        SurfaceDefinition {
            context_id,
            surface_id,
            semantic_profile: crate::GENERIC_CONTENT.into(),
            coordinate_model: CoordinateModel::DesktopLogicalPixels,
            logical_width: 2,
            logical_height: 2,
            scale_numerator: 1,
            scale_denominator: 1,
            rotation: 0,
            descriptor: SurfaceDescriptor {
                role: SurfaceRole::Figure,
                title: "nested-test".into(),
                semantic_content_revision: 1,
                semantic_availability: 0,
                locator_hint: String::new(),
            },
            policy: 0,
            profile_parameters: vec![],
        }
    }

    pub(super) fn raster(context_id: u64, surface_id: u64, track_id: u64) -> TrackConfiguration {
        TrackConfiguration {
            direction: Default::default(),
            context_id,
            surface_id,
            track_id,
            slot: 3,
            mode: TrackMode::Live,
            lane: LaneClass::Bulk,
            maximum_record_body: media::rgba8_raw_frame_body_len(2, 2).unwrap(),
            maximum_rate_millihertz: 60_000,
            maximum_encoded_bits_per_second: 1_000_000,
            maximum_records_per_second: 60,
            maximum_inflight_body_bytes: 1024,
            kind: KindConfiguration::Raster(RasterConfiguration {
                width: 2,
                height: 2,
                alpha_mode: 1,
                delta_enabled: false,
                maximum_delta_operations: 1,
                zstd_enabled: false,
            }),
            target_latency_us: 16_000,
            maximum_latency_us: 100_000,
            retained_pixel_charge: 4,
        }
    }

    fn video(context_id: u64, surface_id: u64, track_id: u64) -> TrackConfiguration {
        TrackConfiguration {
            direction: Default::default(),
            context_id,
            surface_id,
            track_id,
            slot: 1,
            mode: TrackMode::Timed,
            lane: LaneClass::Realtime,
            maximum_record_body: media::video_body_len(1024).unwrap(),
            maximum_rate_millihertz: 60_000,
            maximum_encoded_bits_per_second: 8_000_000,
            maximum_records_per_second: 60,
            maximum_inflight_body_bytes: 16 * 1024,
            kind: KindConfiguration::Video(VideoConfiguration {
                codec: "h264".into(),
                packetization: "h264-annexb-au-v1".into(),
                extradata: Vec::new(),
                coded_width: 16,
                coded_height: 16,
                profile: 0,
                level: 0,
                maximum_reorder_depth: 16,
                color_primaries: 1,
                transfer: 1,
                matrix: 1,
                signal_range: 1,
                aspect_numerator: 1,
                aspect_denominator: 1,
                maximum_access_unit_bytes: 1024,
                codec_string: None,
                decoder_configuration: None,
            }),
            target_latency_us: 20_000,
            maximum_latency_us: 1_000_000,
            retained_pixel_charge: 256,
        }
    }

    #[cfg(feature = "vector-video")]
    fn native_video_owner(
        presenter: &VirtualVivid,
    ) -> (
        crate::Session,
        crate::Track,
        crate::TrackChannel,
        TrackKey,
        Arc<Writer>,
    ) {
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        client
            .create_surface(surface(1, 1), &RequestMetadata::default())
            .unwrap();
        let mut configuration = video(1, 1, 1);
        configuration.mode = TrackMode::Live;
        if let KindConfiguration::Video(video) = &mut configuration.kind {
            video.maximum_reorder_depth = 0;
            video.matrix = 2;
            video.transfer = 2;
        }
        let track = client
            .create_track(configuration, &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&track).unwrap();
        let key = track_key(client.info().session_id, 1, 1, 1);
        let writer = lock(&presenter.state).tracks[&key]
            .channel_writer
            .clone()
            .unwrap();
        (client, track, channel, key, writer)
    }

    #[cfg(feature = "vector-video")]
    fn native_video_record(epoch: u32, id: u64, pts: i64) -> Record {
        Record {
            record_type: messages::VIDEO_PACKET,
            flags: 0,
            object_id: 1,
            sequence: id,
            body: media::video_packet_body(media::VideoPacket {
                epoch,
                key: true,
                packet_id: id,
                pts_us: pts,
                dts_us: pts,
                duration_us: 40_000,
                data: &include_bytes!("../../video/fixtures/red.h264")[..652],
            })
            .unwrap(),
        }
    }

    #[cfg(feature = "vector-video")]
    fn native_video_flush_handoff(eos: bool) {
        use crate::presenter::{NativeVectorHost, SocketListener};
        let presenter = Arc::new(
            VirtualVivid::start_configured_eventless(
                SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
                PresenterConfig::terminal_with_overlay(MediaConfig::default()),
            )
            .unwrap(),
        );
        let _host = NativeVectorHost::attach(presenter.clone(), "").unwrap();
        presenter.update_metrics(7, 32, 32, (1, 1));
        let (mut a, track_a, _channel_a, key_a, writer_a) = native_video_owner(&presenter);
        let (b, track_b, _channel_b, key_b, writer_b) = native_video_owner(&presenter);
        let mut decoder = native_video::Decoder::default();
        let mut peer_decoder = native_video::Decoder::default();
        let pending = native_video_record(0, 1, 10_000);
        // Model the exact handoff: admission is complete under the presenter lock,
        // but the worker has not entered the native decoder yet.
        {
            let mut state = lock(&presenter.state);
            for key in [key_a, key_b] {
                state
                    .tracks
                    .get_mut(&key)
                    .unwrap()
                    .state
                    .admit_media(vivid_protocol::track::ReceivedMedia {
                        generation: ChannelGeneration::ONE,
                        body_length: pending.body.len() as u32,
                        epoch: 0,
                        media_id: 1,
                        random_access: true,
                    })
                    .unwrap();
            }
        }
        let capture = |key, writer: &Arc<Writer>| {
            native_video::Admission::capture(
                &lock(&presenter.state),
                key,
                ChannelGeneration::ONE,
                writer,
            )
            .unwrap()
        };
        let admission = capture(key_a, &writer_a);
        peer_decoder
            .decode(
                &presenter.state,
                &presenter.delivery_changed,
                &capture(key_b, &writer_b),
                &pending,
            )
            .unwrap();
        if eos {
            decoder
                .decode(
                    &presenter.state,
                    &presenter.delivery_changed,
                    &admission,
                    &pending,
                )
                .unwrap();
            let mut state = lock(&presenter.state);
            let track = state.tracks.get_mut(&key_a).unwrap();
            track.eos_epoch = Some(0);
            track.state.milestones |= MILESTONE_EOS_ACCEPTED;
        }
        a.flush(&track_a, 1).unwrap();
        if eos {
            decoder
                .finish(&presenter.state, &presenter.delivery_changed, &admission)
                .unwrap();
        } else {
            decoder
                .decode(
                    &presenter.state,
                    &presenter.delivery_changed,
                    &admission,
                    &pending,
                )
                .unwrap();
        }
        let state = lock(&presenter.state);
        let retired = &state.tracks[&key_a];
        assert!(
            retired.native_video.is_none(),
            "old work published in the flushed epoch"
        );
        assert!(
            retired.video_drained.is_none(),
            "old EOS drained the flushed epoch"
        );
        assert_eq!(
            retired.state.milestones & (MILESTONE_OUTPUT_READY | MILESTONE_BUFFERED_ENDED),
            0
        );
        let peer = &state.tracks[&key_b];
        assert_eq!(peer.native_video.as_ref().unwrap().pts, 10_000);
        assert_eq!(peer.state.media_epoch, 0);
        assert!(peer.video_drained.is_none());
        drop(state);
        assert_eq!(b.query_track(&track_b).unwrap().last_decoded_pts_us, 10_000);
    }

    #[test]
    #[cfg(feature = "vector-video")]
    fn native_video_flush_cancels_a_packet_between_admission_and_decode() {
        native_video_flush_handoff(false);
    }

    #[test]
    #[cfg(feature = "vector-video")]
    fn native_video_flush_cancels_eos_between_admission_and_drain() {
        native_video_flush_handoff(true);
    }

    fn wait_for_connection_count(presenter: &VirtualVivid, maximum: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let connections = lock(&presenter.state).connections;
            if connections <= maximum {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "retired track transports remained counted: {connections} > {maximum}"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn audio(context_id: u64, surface_id: u64, track_id: u64) -> TrackConfiguration {
        let maximum_record_body = media::audio_body_len(256).unwrap();
        TrackConfiguration {
            direction: Default::default(),
            context_id,
            surface_id,
            track_id,
            slot: 2,
            mode: TrackMode::Timed,
            lane: LaneClass::Realtime,
            maximum_record_body,
            maximum_rate_millihertz: 50_000,
            maximum_encoded_bits_per_second: 512_000,
            maximum_records_per_second: 50,
            maximum_inflight_body_bytes: u64::from(maximum_record_body) * ROLLING_FLOW_RECORDS,
            kind: KindConfiguration::Audio(AudioConfiguration {
                codec: "pcm_s16le".into(),
                packetization: "pcm-packet-v1".into(),
                extradata: Vec::new(),
                sample_rate: 48_000,
                channels: 2,
                channel_mask: 3,
                maximum_access_unit_bytes: 256,
                codec_string: None,
            }),
            target_latency_us: 0,
            maximum_latency_us: 1_000_000,
            retained_pixel_charge: 0,
        }
    }

    #[test]
    #[cfg(all(feature = "vector-audio", feature = "testing"))]
    fn native_audio_drain_is_bounded_idempotent_and_cancelled_with_its_admitted_epoch() {
        native_audio_drain(false);
    }

    #[test]
    #[cfg(all(feature = "vector-audio", feature = "testing"))]
    fn hidden_audio_drain_wakes_all_joined_requests_and_allows_the_same_nonce_after_show() {
        native_audio_drain(true);
    }

    #[cfg(all(feature = "vector-audio", feature = "testing"))]
    fn native_audio_drain(visibility: bool) {
        let presenter = Arc::new(
            VirtualVivid::start_configured_eventless(
                crate::presenter::SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
                PresenterConfig::terminal_with_overlay(MediaConfig::default()),
            )
            .unwrap(),
        );
        let mut host = native_vector::NativeVectorHost::attach(presenter.clone(), "").unwrap();
        host.enable_audio().unwrap();
        host.use_test_audio_output().unwrap();
        presenter.update_metrics(7, 32, 32, (1, 1));
        let mut peers = Vec::new();
        for _ in 0..2 {
            let secret = presenter.issue_pane_capability(7).unwrap();
            let mut client =
                crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
            client
                .create_surface(surface(1, 1), &Default::default())
                .unwrap();
            let track = client
                .create_track(audio(1, 1, 1), &Default::default())
                .unwrap();
            let channel = client.open_track_channel(&track).unwrap();
            channel
                .send_audio(media::AudioPacket {
                    epoch: 0,
                    packet_id: 1,
                    pts_us: 0,
                    dts_us: 0,
                    duration_us: 0,
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                    data: &[0; 256],
                })
                .unwrap();
            channel.eos().unwrap();
            client
                .wait_track(
                    &track,
                    crate::TrackWaitCondition::MilestoneSet,
                    Some(MILESTONE_EOS_ACCEPTED),
                    5_000_000,
                )
                .unwrap();
            peers.push((Arc::new(client), track, channel));
        }
        let a = peers[0].0.clone();
        let owner = a.info().session_id;
        let metadata = crate::RequestMetadata {
            idempotency_key: Some([0x51; 16]),
            ..Default::default()
        };
        let payload = || {
            vec![
                (0, Value::Unsigned(1)),
                (1, Value::Unsigned(1)),
                (2, Value::Unsigned(1)),
            ]
        };
        let mut results = Vec::new();
        let mut threads = Vec::new();
        for _ in 0..2 {
            let client = a.clone();
            let metadata = metadata.clone();
            let body = payload();
            let (tx, rx) = mpsc::sync_channel(1);
            threads.push(thread::spawn(move || {
                tx.send(client.request_ok(messages::DRAIN, 1, body, &metadata))
                    .unwrap()
            }));
            results.push(rx);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if lock(&presenter.state).sessions[&owner].pending_waits == 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "idempotent audio DRAIN did not park"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(lock(&presenter.state).audio_drains.len(), 1);
        a.query_session().unwrap();
        for result in &results {
            assert!(result.try_recv().is_err());
        }
        let changed = a
            .request_ok(messages::DESTROY_TRACK, 1, payload(), &metadata)
            .unwrap_err();
        assert_eq!(
            changed
                .get_ref()
                .and_then(|e| e.downcast_ref::<crate::PresenterError>())
                .unwrap()
                .code,
            messages::ERROR_BAD_MESSAGE
        );
        // Saturation is refused before allocating another waiter or changing the
        // pending operation. Keep the original two real requests parked.
        lock(&presenter.state)
            .sessions
            .get_mut(&owner)
            .unwrap()
            .pending_waits = MAX_WAITS;
        let limit = a.drain(&peers[0].1).unwrap_err();
        assert_eq!(
            limit
                .get_ref()
                .and_then(|e| e.downcast_ref::<crate::PresenterError>())
                .unwrap()
                .code,
            messages::ERROR_LIMIT_EXCEEDED
        );
        lock(&presenter.state)
            .sessions
            .get_mut(&owner)
            .unwrap()
            .pending_waits = 2;
        if visibility {
            let client = a.clone();
            let track = peers[0].1.clone();
            let waiter = thread::spawn(move || {
                client.wait_track(
                    &track,
                    crate::TrackWaitCondition::PlaybackEnded,
                    None,
                    5_000_000,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while lock(&presenter.state).sessions[&owner].pending_waits != 3 {
                assert!(
                    Instant::now() < deadline,
                    "native playback wait did not park"
                );
                thread::sleep(Duration::from_millis(2));
            }
            host.set_visible(7, false).unwrap();
            let error = waiter.join().unwrap().unwrap_err();
            assert_eq!(
                error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<crate::PresenterError>())
                    .unwrap()
                    .code,
                messages::ERROR_NOT_VISIBLE
            );
            for result in &results {
                let error = result
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap_err();
                assert_eq!(
                    error
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<crate::PresenterError>())
                        .unwrap()
                        .code,
                    messages::ERROR_NOT_VISIBLE
                );
            }
            for thread in threads.drain(..) {
                thread.join().unwrap();
            }
            assert!(
                !lock(&presenter.state)
                    .idempotency
                    .contains_key(&(owner, [0x51; 16]))
            );
            host.set_visible(7, true).unwrap();
            results.clear();
            for _ in 0..2 {
                let client = a.clone();
                let metadata = metadata.clone();
                let body = payload();
                let (tx, rx) = mpsc::sync_channel(1);
                threads.push(thread::spawn(move || {
                    tx.send(client.request_ok(messages::DRAIN, 1, body, &metadata))
                        .unwrap()
                }));
                results.push(rx);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while lock(&presenter.state).sessions[&owner].pending_waits != 2 {
                assert!(
                    Instant::now() < deadline,
                    "shown DRAIN nonce did not park again"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }
        a.request_ok(
            messages::FLUSH,
            1,
            vec![
                (0, Value::Unsigned(1)),
                (1, Value::Unsigned(1)),
                (2, Value::Unsigned(1)),
                (3, Value::Unsigned(1)),
            ],
            &Default::default(),
        )
        .unwrap();
        for result in results {
            let error = result
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap_err();
            assert!(
                error
                    .get_ref()
                    .is_some_and(|e| e.is::<crate::PresenterError>()),
                "audio DRAIN returned a nonprotocol failure: {error:?}"
            );
            assert_eq!(
                error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<crate::PresenterError>())
                    .unwrap()
                    .code,
                messages::ERROR_CANCELLED
            );
        }
        for thread in threads {
            thread.join().unwrap();
        }
        let retry = a
            .request_ok(messages::DRAIN, 1, payload(), &metadata)
            .unwrap_err();
        assert_eq!(
            retry
                .get_ref()
                .and_then(|e| e.downcast_ref::<crate::PresenterError>())
                .unwrap()
                .code,
            messages::ERROR_CANCELLED
        );
        let replaced = a.query_track(&peers[0].1).unwrap();
        assert_eq!(replaced.media_epoch, 1);
        assert_eq!(replaced.milestones & MILESTONE_BUFFERED_ENDED, 0);
        let peer = peers[1].0.query_track(&peers[1].1).unwrap();
        assert_eq!(peer.media_epoch, 0);
        assert_ne!(peer.milestones & MILESTONE_EOS_ACCEPTED, 0);
        assert_eq!(peer.milestones & MILESTONE_BUFFERED_ENDED, 0);
        presenter.shutdown();
    }

    #[test]
    #[cfg(all(feature = "vector-audio", feature = "testing"))]
    fn a_native_audio_error_returning_after_flush_cannot_fail_the_replacement_epoch() {
        let presenter = Arc::new(
            VirtualVivid::start_configured_eventless(
                crate::presenter::SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
                PresenterConfig::terminal_with_overlay(MediaConfig::default()),
            )
            .unwrap(),
        );
        let mut host = native_vector::NativeVectorHost::attach(presenter.clone(), "").unwrap();
        host.enable_audio().unwrap();
        presenter.update_metrics(7, 32, 32, (1, 1));
        let mut owners = Vec::new();
        for _ in 0..2 {
            let secret = presenter.issue_pane_capability(7).unwrap();
            let mut client =
                crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
            client
                .create_surface(surface(1, 1), &Default::default())
                .unwrap();
            let mut config = audio(1, 1, 1);
            config.mode = TrackMode::Live;
            let length = config.maximum_record_body as usize;
            let track = client.create_track(config, &Default::default()).unwrap();
            let channel = client.open_track_channel(&track).unwrap();
            let key = track_key(client.info().session_id, 1, 1, 1);
            let mut state = lock(&presenter.state);
            let entry = state.tracks.get_mut(&key).unwrap();
            entry
                .state
                .admit_media(vivid_protocol::track::ReceivedMedia {
                    generation: ChannelGeneration::ONE,
                    body_length: length as u32,
                    epoch: 0,
                    media_id: 1,
                    random_access: true,
                })
                .unwrap();
            let scope = native_audio::Admission::capture(
                &state,
                key,
                ChannelGeneration::ONE,
                state.tracks[&key].channel_writer.as_ref().unwrap(),
            )
            .unwrap();
            drop(state);
            owners.push((client, track, channel, scope, key, length));
        }
        let (client, track, _, scope, key, length) = &mut owners[0];
        client.flush(track, 1).unwrap();
        assert!(
            native_audio::complete(
                &presenter.state,
                &presenter.delivery_changed,
                scope,
                Some(*length),
                Err(invalid("retired decoder failure"))
            )
            .is_ok()
        );
        let state = lock(&presenter.state);
        assert_eq!(state.tracks[key].state.media_epoch, 1);
        assert!(!state.tracks[key].state.lost);
        assert_eq!(state.tracks[key].state.flow.maximum_media_records, 2);
        drop(state);
        let (_, _, _, scope, key, length) = &owners[1];
        assert!(
            native_audio::complete(
                &presenter.state,
                &presenter.delivery_changed,
                scope,
                Some(*length),
                Err(invalid("current decoder failure"))
            )
            .is_err()
        );
        let state = lock(&presenter.state);
        assert_eq!(state.tracks[key].state.media_epoch, 0);
        assert_eq!(state.tracks[key].state.flow.maximum_media_records, 2);
    }

    #[test]
    fn root_nonce_capacity_expires_without_evicting_live_entries() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("root-capacity.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        presenter.update_metrics(1, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(1).unwrap();
        {
            let mut state = lock(&presenter.state);
            for index in 0u64..4096 {
                let mut nonce = [0; 32];
                nonce[..8].copy_from_slice(&index.to_be_bytes());
                state
                    .root_nonces
                    .insert((1, nonce), Instant::now() + Duration::from_secs(30));
            }
        }
        let error = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap_err();
        assert_eq!(
            error
                .get_ref()
                .unwrap()
                .downcast_ref::<crate::PresenterError>()
                .unwrap()
                .code,
            messages::ERROR_LIMIT_EXCEEDED
        );
        {
            let mut state = lock(&presenter.state);
            assert_eq!(state.root_nonces.len(), 4096);
            for deadline in state.root_nonces.values_mut() {
                *deadline = Instant::now();
            }
        }
        let session = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        assert_eq!(lock(&presenter.state).root_nonces.len(), 1);
        session.close().unwrap();
    }

    #[test]
    fn microphone_rejects_oversized_header_before_reading_body_and_preserves_other_owner() {
        use std::io::Write;
        use std::net::TcpStream;
        use vivid_protocol::wire::{Connection, RecordHeader};

        struct RawTrackFactory {
            address: String,
            track: Mutex<Option<TcpStream>>,
        }
        impl crate::ConnectionFactory for RawTrackFactory {
            fn open(&self, kind: ConnectionKind, _: Option<LaneClass>) -> io::Result<Connection> {
                let stream = TcpStream::connect(&self.address)?;
                if kind == ConnectionKind::Track {
                    *lock(&self.track) = Some(stream.try_clone()?);
                }
                Connection::from_streams(Box::new(stream.try_clone()?), Box::new(stream), kind)
            }
        }

        let presenter = VirtualVivid::start(
            crate::presenter::SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        let factory = Arc::new(RawTrackFactory {
            address: presenter
                .endpoint()
                .strip_prefix("tcp:")
                .unwrap()
                .to_owned(),
            track: Mutex::new(None),
        });
        let mut owners = Vec::new();
        for pane in [7, 8] {
            presenter.update_metrics(pane, 80, 24, (8, 16));
            let secret = presenter.issue_pane_capability(pane).unwrap();
            let mut config = producer(presenter.endpoint(), &secret);
            config.optional_profiles.push(registry::AUDIO_INPUT.into());
            config.optional_profiles.sort();
            let mut session = if pane == 7 {
                crate::Session::connect_with_factory(config, factory.clone()).unwrap()
            } else {
                crate::Session::connect(config).unwrap()
            };
            let context = session.info().root_context_id;
            session
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let track = session
                .create_track(
                    vivid_protocol::audio_input::configuration(context, 9, 11),
                    &RequestMetadata::default(),
                )
                .unwrap();
            let channel = session.open_track_channel(&track).unwrap();
            owners.push((session, track, channel));
        }
        // Only CHANNEL_OPEN has been written on this transport. Send the next header without
        // its body: rejection must happen before allocating or waiting for the claimed bytes.
        lock(&factory.track)
            .as_mut()
            .unwrap()
            .write_all(
                &RecordHeader {
                    body_length: vivid_protocol::audio_input::BODY_BYTES + 1,
                    record_type: messages::MAX_CHANNEL_DATA,
                    flags: 0,
                    object_id: 11,
                    sequence: 2,
                }
                .encode(),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let rejected = loop {
            if owners[0].2.take_audio_input().is_err() {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(5));
        };
        // Close the raw transport even if the regression still waits for the missing body.
        let _ = lock(&factory.track)
            .as_ref()
            .unwrap()
            .shutdown(std::net::Shutdown::Both);
        assert!(rejected, "oversized microphone header waited for its body");

        owners[1].2.grant_audio_input().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut packet = crate::InputPacket {
            epoch: 1,
            packet_id: 1,
            pts_us: 0,
            pcm: [23; vivid_protocol::audio_input::PCM_BYTES],
        };
        loop {
            assert!(Instant::now() < deadline, "unrelated microphone stopped");
            // Capture is best effort before credit arrives. Submit fresh
            // sequential samples at the capture cadence instead of replaying
            // one ID while a previous delivery may still be in flight.
            if let Some(route) = presenter.microphone_requests().iter().find(|r| r.pane == 8) {
                presenter
                    .queue_microphone(route.source, route.generation, &packet.encode().unwrap())
                    .unwrap();
            }
            packet.packet_id += 1;
            packet.pts_us += 20_000;
            thread::sleep(Duration::from_millis(20));
            if let Some(received) = owners[1].2.take_audio_input().unwrap() {
                assert_eq!(received.pcm, [23; vivid_protocol::audio_input::PCM_BYTES]);
                break;
            }
        }
        for (mut session, _, _) in owners {
            session.abort().unwrap();
        }
    }

    #[test]
    fn microphone_flow_and_revocation_are_scoped_to_complete_owner() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("mic.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        let mut owners = Vec::new();
        for pane in [7, 8] {
            presenter.update_metrics(pane, 80, 24, (8, 16));
            let secret = presenter.issue_pane_capability(pane).unwrap();
            let mut config = producer(presenter.endpoint(), &secret);
            config.optional_profiles.push(registry::AUDIO_INPUT.into());
            config.optional_profiles.sort();
            let mut session = crate::Session::connect(config).unwrap();
            let context = session.info().root_context_id;
            session
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let track = session
                .create_track(
                    vivid_protocol::audio_input::configuration(context, 9, 11),
                    &RequestMetadata::default(),
                )
                .unwrap();
            let channel = session.open_track_channel(&track).unwrap();
            channel.grant_audio_input().unwrap();
            owners.push((session, track, channel));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while presenter.microphone_requests().len() < 2 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let requests = presenter.microphone_requests();
        assert_eq!(requests[0].source.context, requests[1].source.context);
        assert_eq!(requests[0].source.surface, requests[1].source.surface);
        assert_eq!(requests[0].source.track, requests[1].source.track);
        let route_b = requests.iter().find(|r| r.pane == 8).unwrap();
        let mut pcm = crate::InputPacket {
            epoch: 1,
            packet_id: 1,
            pts_us: 0,
            pcm: [17; vivid_protocol::audio_input::PCM_BYTES],
        };
        presenter.revoke_pane(7);
        let received = loop {
            assert!(Instant::now() < deadline);
            presenter
                .queue_microphone(route_b.source, route_b.generation, &pcm.encode().unwrap())
                .unwrap();
            pcm.packet_id += 1;
            pcm.pts_us += 20_000;
            thread::sleep(Duration::from_millis(20));
            if let Some(packet) = owners[1].2.take_audio_input().unwrap() {
                break packet;
            }
        };
        assert_eq!(received.pcm, [17; vivid_protocol::audio_input::PCM_BYTES]);
        assert!(
            !presenter
                .queue_microphone(
                    route_b.source,
                    route_b.generation + 1,
                    &pcm.encode().unwrap()
                )
                .unwrap()
        );
        assert!(
            presenter
                .projection_snapshot(&HashSet::from([8]))
                .sources
                .is_empty()
        );
        for (mut owner, _, _) in owners {
            owner.abort().unwrap();
        }
    }

    #[test]
    fn overflowing_connection_capacity_is_rejected_before_startup() {
        let directory = tempfile::tempdir().unwrap();
        let error = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("overflow.sock")).unwrap(),
            MediaConfig {
                max_sources: usize::MAX,
                ..MediaConfig::default()
            },
        )
        .expect_err("overflowing connection capacity accepted");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn configured_media_capacity_keeps_control_and_same_id_peer_transports_live() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("capacity.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let mut owners = Vec::new();
        for _ in 0..2 {
            let secret = presenter.issue_pane_capability(7).unwrap();
            let mut session =
                crate::Session::connect(producer(presenter.endpoint().to_owned(), &secret))
                    .unwrap();
            let context = session.info().root_context_id;
            let surface = session
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let mut tracks = Vec::new();
            let mut channels = Vec::new();
            for id in 1..=32 {
                let track = session
                    .create_track(
                        raster(context, surface.id(), id),
                        &RequestMetadata::default(),
                    )
                    .unwrap();
                channels.push(session.open_track_channel(&track).unwrap_or_else(|error| {
                    panic!(
                        "configured source {id} could not attach: {error}; live connections={}",
                        lock(&presenter.state).connections
                    )
                }));
                tracks.push(track);
            }
            owners.push((session, tracks, channels));
        }
        for (owner, tracks, channels) in &owners {
            channels[0].send_raster(0, 1, &[255; 16], false).unwrap();
            owner
                .wait_track(
                    &tracks[0],
                    TrackWaitCondition::MilestoneSet,
                    Some(MILESTONE_OUTPUT_READY),
                    5_000_000,
                )
                .unwrap();
            assert_eq!(owner.query_track(&tracks[0]).unwrap().last_media_id, 1);
            assert_eq!(
                owner.query_track(&tracks[31]).unwrap().terminal_loss_code,
                None
            );
        }
        let (retired, _, channels) = owners.remove(0);
        for channel in channels {
            channel.close().unwrap();
        }
        retired.close().unwrap();
        wait_for_connection_count(&presenter, 33);
        let (peer, tracks, channels) = owners.pop().unwrap();
        assert_eq!(peer.query_track(&tracks[0]).unwrap().last_media_id, 1);
        channels[1].send_raster(0, 1, &[0; 16], false).unwrap();
        peer.wait_track(
            &tracks[1],
            TrackWaitCondition::MilestoneSet,
            Some(MILESTONE_OUTPUT_READY),
            5_000_000,
        )
        .unwrap();
        assert_eq!(peer.query_track(&tracks[1]).unwrap().last_media_id, 1);
        for channel in channels {
            channel.close().unwrap();
        }
        peer.close().unwrap();
        wait_for_connection_count(&presenter, 0);
    }

    #[test]
    fn retired_track_transports_release_connection_slots_without_touching_another_owner() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret_a = presenter.issue_pane_capability(7).unwrap();
        let mut owner_a =
            crate::Session::connect(producer(presenter.endpoint().to_owned(), &secret_a)).unwrap();
        let secret_b = presenter.issue_pane_capability(7).unwrap();
        let mut owner_b =
            crate::Session::connect(producer(presenter.endpoint().to_owned(), &secret_b)).unwrap();
        let context_a = owner_a.info().root_context_id;
        let context_b = owner_b.info().root_context_id;
        // Both owners deliberately reuse every local numeric ID. Transport retirement must remain
        // scoped to the complete session/context/surface/track identity.
        let surface_a = owner_a
            .create_surface(surface(context_a, 9), &RequestMetadata::default())
            .unwrap();
        let surface_b = owner_b
            .create_surface(surface(context_b, 9), &RequestMetadata::default())
            .unwrap();
        let track_a = owner_a
            .create_track(
                raster(context_a, surface_a.id(), 11),
                &RequestMetadata::default(),
            )
            .unwrap();
        let track_b = owner_b
            .create_track(
                raster(context_b, surface_b.id(), 11),
                &RequestMetadata::default(),
            )
            .unwrap();
        let unrelated_channel = owner_b.open_track_channel(&track_b).unwrap();

        let connection_limit = lock(&presenter.state).connection_limit;
        for epoch in 1_u32..=u32::try_from(connection_limit + 8).unwrap() {
            let channel = owner_a
                .open_track_channel(&track_a)
                .unwrap_or_else(|error| {
                    let status = owner_a.query_track(&track_a);
                    let connections = lock(&presenter.state).connections;
                    panic!(
                        "replacement channel {epoch} exhausted connection slots: {error}; \
                         connections={connections}; status={status:?}"
                    )
                });
            owner_a
                .advance_channel(
                    &track_a,
                    vivid_protocol::registry::channel_advance_reason::RECOVERY,
                    &RequestMetadata::default(),
                )
                .unwrap();
            channel.close().unwrap();
            drop(channel);
            owner_a.flush(&track_a, epoch.saturating_add(1)).unwrap();
            // Two control connections and owner B's still-live track connection remain.
            wait_for_connection_count(&presenter, 3);
        }

        let unrelated = owner_b.query_track(&track_b).unwrap();
        assert_eq!(unrelated.attachment_state, 1);
        assert_eq!(track_b.channel_generation(), ChannelGeneration::ONE);
        unrelated_channel.close().unwrap();
        drop(unrelated_channel);
        wait_for_connection_count(&presenter, 2);
        owner_a.close().unwrap();
        owner_b.close().unwrap();
    }

    #[test]
    fn idempotency_fingerprint_ignores_only_request_correlation() {
        let mut first = Envelope::new(41, vec![(0, Value::Unsigned(7))]);
        first.idempotency_key = Some([3; messages::IDEMPOTENCY_KEY_BYTES]);
        let mut retried = first.clone();
        retried.request_id = 99;
        assert_eq!(
            mutation_fingerprint(messages::PAUSE, 17, &first),
            mutation_fingerprint(messages::PAUSE, 17, &retried)
        );

        retried.payload = vec![(0, Value::Unsigned(8))];
        assert_ne!(
            mutation_fingerprint(messages::PAUSE, 17, &first),
            mutation_fingerprint(messages::PAUSE, 17, &retried)
        );

        let cached = messages::ok(41);
        let recorrelated = recorrelate_cached_reply(messages::OK, &cached, 99).unwrap();
        assert_eq!(
            messages::decode_control(&recorrelated).unwrap().request_id,
            99
        );
        let error = protocol_error(41, messages::ERROR_CANCELLED, false, "retired source").unwrap();
        let retried = recorrelate_cached_reply(messages::ERROR, &error, 99).unwrap();
        let reply = messages::parse_error_reply(&retried).unwrap();
        assert_eq!(
            (reply.request_id, reply.code),
            (99, messages::ERROR_CANCELLED)
        );
    }

    #[test]
    #[cfg(unix)]
    fn play_and_pause_control_edges_wake_projection_without_media() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("control-wakeup.sock");
        let listener = match TestSocketListener::bind(socket) {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping control wakeup socket test: {error}");
                return;
            }
            Err(error) => panic!("control wakeup listener failed: {error}"),
        };
        let presenter = VirtualVivid::start(listener, MediaConfig::default()).unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();

        let (wakeup_sender, wakeup_receiver) = mpsc::sync_channel(4);
        presenter.set_media_wakeup(Arc::new(move || {
            let _ = wakeup_sender.try_send(());
        }));

        client.play(&track, 0, 1, 1_000_000).unwrap();
        wakeup_receiver
            .recv_timeout(Duration::from_millis(200))
            .expect("PLAY did not wake the projection consumer");
        client.pause(&track).unwrap();
        wakeup_receiver
            .recv_timeout(Duration::from_millis(200))
            .expect("PAUSE did not wake the projection consumer");
    }

    #[test]
    fn root_authenticated_sdk_session_relays_one_priming_raster() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        let surface = client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(raster(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&track).unwrap();
        channel
            .send_raster(0, 1, &[0, 0, 0, 255].repeat(4), false)
            .unwrap();
        let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            event.source,
            BridgeSourceKey {
                producer: client.info().session_id,
                context,
                surface: 9,
                track: 11,
            }
        );
        assert_eq!(event.record_type, messages::RASTER_FRAME);
        assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
        client
            .activate_tracks(
                &surface,
                &[SlotBinding {
                    slot: 3,
                    track_id: track.id(),
                    expected_channel_generation: track.channel_generation(),
                    required_milestone: MILESTONE_OUTPUT_READY,
                }],
                &RequestMetadata::default(),
            )
            .unwrap();
        let bridged = presenter
            .projection_snapshot(&HashSet::from([7]))
            .bridge_projection();
        assert!(bridged.sources[0].live);
        assert!(bridged.sources[0].active);
        client.close().unwrap();
    }

    #[test]
    fn negotiated_audio_gain_is_reported_and_projected_to_the_outer_bridge() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("audio-gain.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        assert!(client.supports(registry::AUDIO_GAIN));
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(audio(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let gain = AudioGain::from_percent(35).unwrap();

        client.set_audio_gain(&track, gain).unwrap();

        assert_eq!(client.query_track(&track).unwrap().audio_gain, Some(gain));
        let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
        let projected = snapshot
            .sources
            .iter()
            .find(|source| source.key.track == track.id())
            .expect("audio source is projected");
        assert_eq!(projected.audio_gain, Some(gain));
        assert_eq!(
            snapshot.bridge_projection().sources[0].audio_gain,
            Some(gain.raw())
        );
        client.close().unwrap();
    }

    #[test]
    fn keyframe_recovery_remains_pending_until_outer_delivery_completes() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&track).unwrap();
        presenter.projection_snapshot(&HashSet::from([7]));
        channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 41_667,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0x88],
            })
            .unwrap();
        let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
        let source = BridgeSourceKey {
            producer: client.info().session_id,
            context,
            surface: 9,
            track: 11,
        };
        assert_eq!(event.source, source);
        assert_eq!(
            presenter.request_keyframe(source, None, 5),
            KeyframeRequestOutcome::Damped,
            "a recovery request racing a good in-flight keyframe must not make Vivi discard the \
             rest of the GOP"
        );
        assert!(
            lock(&presenter.state)
                .tracks
                .get(&inner_track_key(source))
                .is_some_and(|track| track.recovery_pending),
            "recovery must remain pending until the outer delivery completes"
        );
        let recovering = presenter.projection_snapshot(&HashSet::from([7]));
        assert!(
            recovering.videos_needing_keyframes.is_empty(),
            "a good in-flight keyframe must not make a brand-new projection request a replacement"
        );

        assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
        let recovered = presenter.projection_snapshot(&HashSet::from([7]));
        assert!(
            recovered.videos_needing_keyframes.is_empty(),
            "successful outer delivery must publish the end of the recovery episode"
        );
        assert_eq!(
            presenter.request_keyframe(source, None, 5),
            KeyframeRequestOutcome::Forwarded,
            "a later recovery episode must still reach the producer"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match channel.take_event().unwrap() {
                Some(crate::ChannelEvent::NeedKeyframe(_)) => break,
                Some(other) => panic!("unexpected video channel event: {other:?}"),
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
                None => panic!("the later recovery request never reached the producer"),
            }
        }

        channel
            .send_video(media::VideoPacket {
                epoch: 2,
                packet_id: 2,
                pts_us: 41_667,
                dts_us: 41_667,
                duration_us: 41_667,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0x99],
            })
            .unwrap();
        let recovered = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(recovered.delivery_id, true));
        {
            let mut state = lock(&presenter.state);
            state
                .tracks
                .get_mut(&inner_track_key(source))
                .unwrap()
                .playing = true;
        }

        presenter.projection_snapshot(&HashSet::new());
        assert_eq!(
            presenter
                .projection_snapshot(&HashSet::from([7]))
                .videos_needing_keyframes,
            [source],
            "returning to a hidden tab must recover its replacement video decoder"
        );

        presenter.deactivate_bridge();
        let detached = presenter.projection_snapshot(&HashSet::from([7]));
        assert_eq!(
            detached.videos_needing_keyframes,
            [source],
            "a playing video must require decoder recovery after its presenter detaches"
        );
        channel
            .send_video(media::VideoPacket {
                epoch: 2,
                packet_id: 3,
                pts_us: 83_334,
                dts_us: 83_334,
                duration_us: 41_667,
                key: false,
                data: &[0, 0, 0, 1, 0x41, 0x77],
            })
            .unwrap();
        thread::sleep(Duration::from_millis(20));
        assert!(
            received.try_recv().is_err(),
            "inter-frame video must not poison the fresh decoder while recovery is pending"
        );
        assert_eq!(
            presenter.request_keyframe(source, None, 5),
            KeyframeRequestOutcome::Forwarded,
            "a fresh presenter must re-arm recovery instead of inheriting the detached bridge's \
             damped request state"
        );
        assert_eq!(
            presenter.request_keyframe(source, None, 5),
            KeyframeRequestOutcome::Damped,
            "only one producer request should be issued for the reattached recovery episode"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match channel.take_event().unwrap() {
                Some(crate::ChannelEvent::NeedKeyframe(_)) => break,
                Some(other) => panic!("unexpected video channel event: {other:?}"),
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
                None => panic!("reattached presenter recovery never reached the producer"),
            }
        }
        channel
            .send_video(media::VideoPacket {
                epoch: 3,
                packet_id: 4,
                pts_us: 125_001,
                dts_us: 125_001,
                duration_us: 41_667,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0xaa],
            })
            .unwrap();
        let reattached_keyframe = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(reattached_keyframe.recovered_keyframe, Some((3, 125_001)));
        assert!(!presenter.complete_bridge_delivery(reattached_keyframe.delivery_id, true));
        assert!(
            presenter
                .projection_snapshot(&HashSet::from([7]))
                .videos_needing_keyframes
                .is_empty(),
            "successful reattached keyframe delivery must complete the recovery episode"
        );
        client.close().unwrap();
    }

    #[test]
    fn retained_recovery_fence_rejects_destroyed_and_recreated_track_ids() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(8);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("recovery-cut.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut owners = Vec::new();
        for _ in 0..2 {
            let mut client =
                crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
            let context = client.info().root_context_id;
            client
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let track = client
                .create_track(raster(context, 9, 11), &RequestMetadata::default())
                .unwrap();
            let channel = client.open_track_channel(&track).unwrap();
            channel.send_raster(1, 1, &[0xab; 16], false).unwrap();
            let event = received.recv_timeout(Duration::from_secs(3)).unwrap();
            owners.push((client, track, channel, event));
        }
        let source = owners[0].3.source;
        let peer = owners[1].3.source;
        assert_eq!(
            (source.context, source.surface, source.track),
            (peer.context, peer.surface, peer.track)
        );
        assert_ne!(source.producer, peer.producer);
        let (_, cut) = presenter.prepare_bridge_recovery_snapshot_with_viewports(
            &HashSet::from([7]),
            &HashMap::new(),
            &HashSet::from([source]),
        );
        assert!(presenter.bridge_recovery_source_is_current(&cut, source));
        let next = {
            let (client, track, _, _) = &mut owners[0];
            client
                .destroy_track(track, &RequestMetadata::default())
                .unwrap();
            let replacement = client
                .create_track(
                    raster(source.context, source.surface, source.track),
                    &RequestMetadata::default(),
                )
                .unwrap();
            let next = client.open_track_channel(&replacement).unwrap();
            assert_eq!(replacement.channel_generation(), track.channel_generation());
            assert!(
                !presenter.bridge_recovery_source_is_current(&cut, source),
                "old cut targeted a replacement with the same numeric generations"
            );
            next
        };
        next.send_raster(1, 1, &[0xcd; 16], false).unwrap();
        let fresh = received.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(fresh.source, source);
        assert!(presenter.bridge_delivery_is_pending(owners[1].3.delivery_id, peer));
        assert!(presenter.bridge_delivery_is_pending(fresh.delivery_id, source));
        let (_, fresh_cut) = presenter.prepare_bridge_recovery_snapshot_with_viewports(
            &HashSet::from([7]),
            &HashMap::new(),
            &HashSet::from([source]),
        );
        assert!(presenter.bridge_recovery_source_is_current(&fresh_cut, source));
        assert!(presenter.bridge_delivery_is_pending(owners[1].3.delivery_id, peer));
    }

    #[test]
    fn superseded_delivery_releases_flow_without_starting_another_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("superseded.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&track).unwrap();
        presenter.projection_snapshot(&HashSet::from([7]));
        let send = |packet_id, key| {
            channel
                .send_video(media::VideoPacket {
                    epoch: 1,
                    packet_id,
                    pts_us: i64::try_from(packet_id).unwrap() * 41_667,
                    dts_us: i64::try_from(packet_id).unwrap() * 41_667,
                    duration_us: 41_667,
                    key,
                    data: if key {
                        &[0, 0, 0, 1, 0x65, 0x88]
                    } else {
                        &[0, 0, 0, 1, 0x41, 0x88]
                    },
                })
                .unwrap();
        };

        send(1, true);
        let keyframe = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(keyframe.delivery_id, true));
        send(2, false);
        let superseded = received.recv_timeout(Duration::from_secs(2)).unwrap();
        let (_, static_cut) = presenter.prepare_bridge_recovery_snapshot_with_viewports(
            &HashSet::from([7]),
            &HashMap::new(),
            &HashSet::from([superseded.source]),
        );
        assert!(
            presenter.bridge_delivery_is_pending(superseded.delivery_id, superseded.source),
            "static replay retired an unretained video packet"
        );
        assert!(!presenter.bridge_recovery_source_is_current(&static_cut, superseded.source));
        assert!(presenter.release_bridge_delivery(superseded.delivery_id));

        let source = BridgeSourceKey {
            producer: client.info().session_id,
            context,
            surface: 9,
            track: 11,
        };
        assert!(
            !lock(&presenter.state)
                .tracks
                .get(&inner_track_key(source))
                .unwrap()
                .recovery_pending,
            "superseding an obsolete interframe started a new recovery episode"
        );
        send(3, false);
        let next = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(next.delivery_id, true));
        client.close().unwrap();
    }

    #[test]
    fn retired_channel_cleanup_cannot_stop_its_replacement_or_another_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(16);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut seeking = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let mut neighbor =
            crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let seeking_context = seeking.info().root_context_id;
        let neighbor_context = neighbor.info().root_context_id;
        // Both owners deliberately reuse the same numeric surface and track IDs.
        let seeking_surface = seeking
            .create_surface(surface(seeking_context, 9), &RequestMetadata::default())
            .unwrap();
        let neighbor_surface = neighbor
            .create_surface(surface(neighbor_context, 9), &RequestMetadata::default())
            .unwrap();
        let seeking_track = seeking
            .create_track(video(seeking_context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let neighbor_track = neighbor
            .create_track(video(neighbor_context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let seeking_old_channel = seeking.open_track_channel(&seeking_track).unwrap();
        let neighbor_channel = neighbor.open_track_channel(&neighbor_track).unwrap();
        presenter.projection_snapshot(&HashSet::from([7]));

        for (channel, pts_us) in [(&seeking_old_channel, 0), (&neighbor_channel, 1_000)] {
            channel
                .send_video(media::VideoPacket {
                    epoch: 1,
                    packet_id: 1,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: 41_667,
                    key: true,
                    data: &[0, 0, 0, 1, 0x65, 0x88],
                })
                .unwrap();
        }
        for _ in 0..2 {
            let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
        }
        for (session, surface, track) in [
            (&mut seeking, &seeking_surface, &seeking_track),
            (&mut neighbor, &neighbor_surface, &neighbor_track),
        ] {
            session
                .wait_track(
                    track,
                    crate::TrackWaitCondition::MilestoneSet,
                    Some(MILESTONE_OUTPUT_READY),
                    1_000_000,
                )
                .unwrap();
            session
                .activate_tracks(
                    surface,
                    &[SlotBinding {
                        slot: 1,
                        track_id: track.id(),
                        expected_channel_generation: track.channel_generation(),
                        required_milestone: MILESTONE_OUTPUT_READY,
                    }],
                    &RequestMetadata::default(),
                )
                .unwrap();
            session.play(track, 0, 1, 1_000_000).unwrap();
        }

        let source = BridgeSourceKey {
            producer: seeking.info().session_id,
            context: seeking_context,
            surface: 9,
            track: 11,
        };
        let old_reset =
            lock(&presenter.state).tracks[&inner_track_key(source)].decoder_reset_serial;
        seeking_old_channel.eos().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock(&presenter.state).tracks[&inner_track_key(source)]
            .eos_epoch
            .is_none()
        {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        seeking.pause(&seeking_track).unwrap();
        seeking
            .advance_channel(&seeking_track, 1, &RequestMetadata::default())
            .unwrap();
        // A producer seeking during a blocked write cancels that write after retiring its
        // generation, before flushing or opening its replacement. Force EOF to win this race.
        seeking_old_channel.close().unwrap();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(seeking.query_track(&seeking_track).unwrap().lifecycle, 1);
        seeking.flush(&seeking_track, 2).unwrap();
        presenter.apply_outer_playback(source, old_reset, 2, 2);
        let reset_state = lock(&presenter.state);
        let reset_track = &reset_state.tracks[&inner_track_key(source)];
        assert!(reset_track.eos_epoch.is_none());
        assert_eq!(
            reset_track.state.milestones & (MILESTONE_EOS_ACCEPTED | MILESTONE_BUFFERED_ENDED),
            0
        );
        drop(reset_state);
        let seeking_new_channel = seeking.open_track_channel(&seeking_track).unwrap();
        // The replacement decoder is not eligible to deliver until the outer presenter has
        // acknowledged a projection carrying this exact reset serial.
        presenter.projection_snapshot(&HashSet::from([7]));
        seeking_old_channel.close().unwrap();
        drop(seeking_old_channel);

        // Give the retired channel worker time to observe EOF after generation two is live. Its
        // cleanup used to detach and lose the replacement track here.
        thread::sleep(Duration::from_millis(100));
        let seeking_status = seeking.query_track(&seeking_track).unwrap();
        let neighbor_status = neighbor.query_track(&neighbor_track).unwrap();
        assert_eq!(seeking_status.lifecycle, 1);
        assert_eq!(seeking_status.channel_generation, ChannelGeneration::new(2));
        assert_eq!(seeking_status.attachment_state, 1);
        assert_eq!(neighbor_status.lifecycle, 1);
        assert_eq!(neighbor_status.channel_generation, ChannelGeneration::ONE);
        assert_eq!(neighbor_status.attachment_state, 1);

        seeking_new_channel
            .send_video(media::VideoPacket {
                epoch: 2,
                packet_id: 2,
                pts_us: 10_000_000,
                dts_us: 10_000_000,
                duration_us: 41_667,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0x99],
            })
            .unwrap();
        neighbor_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 2,
                pts_us: 42_667,
                dts_us: 42_667,
                duration_us: 41_667,
                key: false,
                data: &[0, 0, 0, 1, 0x41, 0x88],
            })
            .unwrap();
        for _ in 0..2 {
            let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
        }
        seeking
            .wait_track(
                &seeking_track,
                crate::TrackWaitCondition::MilestoneSet,
                Some(MILESTONE_OUTPUT_READY),
                1_000_000,
            )
            .unwrap();
        seeking
            .activate_tracks(
                &seeking_surface,
                &[SlotBinding {
                    slot: 1,
                    track_id: seeking_track.id(),
                    expected_channel_generation: seeking_track.channel_generation(),
                    required_milestone: MILESTONE_OUTPUT_READY,
                }],
                &RequestMetadata::default(),
            )
            .unwrap();
        seeking
            .play(&seeking_track, 10_000_000, 1, 1_000_000)
            .unwrap();

        let projection = presenter.projection_snapshot(&HashSet::from([7]));
        let source_playing = |producer| {
            projection
                .sources
                .iter()
                .find(|source| source.key.producer == producer && source.key.track == 11)
                .is_some_and(|source| source.playing)
        };
        assert!(source_playing(seeking.info().session_id));
        assert!(source_playing(neighbor.info().session_id));
        seeking.close().unwrap();
        neighbor.close().unwrap();
    }

    fn flush_overtakes_parked_audio(mode: TrackMode) {
        use crate::presenter::SocketListener;
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let owner = || {
            let mut client =
                crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
            client
                .create_surface(surface(1, 1), &RequestMetadata::default())
                .unwrap();
            let mut configuration = audio(1, 1, 1);
            configuration.mode = mode;
            let track = client
                .create_track(configuration, &RequestMetadata::default())
                .unwrap();
            let channel = client.open_track_channel(&track).unwrap();
            (client, track, channel)
        };
        let (mut a, track_a, channel_a) = owner();
        let (b, track_b, channel_b) = owner();
        let key_a = track_key(a.info().session_id, 1, 1, 1);
        let key_b = track_key(b.info().session_id, 1, 1, 1);
        let send = |channel: &crate::TrackChannel, epoch, id| {
            channel
                .send_audio(media::AudioPacket {
                    epoch,
                    packet_id: id,
                    pts_us: 0,
                    dts_us: 0,
                    duration_us: 20_000,
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                    data: &[0; 16],
                })
                .unwrap();
        };
        send(&channel_a, 0, 1);
        send(&channel_b, 0, 1);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let state = lock(&presenter.state);
            if state.tracks[&key_a].projection_blocked && state.tracks[&key_b].projection_blocked {
                // Live audio is primed before projection; timed audio is not.
                assert_eq!(
                    state.tracks[&key_a].state.flow.sent_media_records,
                    u64::from(mode == TrackMode::Live)
                );
                break;
            }
            drop(state);
            assert!(
                Instant::now() < deadline,
                "audio did not park at projection"
            );
            thread::sleep(Duration::from_millis(1));
        }
        a.flush(&track_a, 1).unwrap();
        let event = channel_a.wait_event(Duration::from_secs(3)).unwrap();
        let Some(crate::ChannelEvent::Error(error)) = event else {
            panic!("expected stale audio rejection: {event:?}");
        };
        assert_eq!(error.code, messages::ERROR_STALE_EPOCH);
        assert!(!error.fatal);
        {
            let state = lock(&presenter.state);
            let track = &state.tracks[&key_a];
            assert!(!track.state.lost);
            assert_eq!(track.state.last_media_id, 0);
            assert_eq!(track.state.flow.sent_media_records, 1);
            assert_eq!(track.state.flow.sent_body_bytes, 64);
            assert_eq!(track.state.flow.maximum_media_records, 2);
            assert!(state.tracks[&key_b].projection_blocked);
        }
        assert!(received.try_recv().is_err(), "old audio reached the bridge");
        send(&channel_a, 1, 2);
        presenter.projection_snapshot(&HashSet::from([7]));
        let mut owners = HashSet::new();
        for _ in 0..2 {
            let event = received.recv_timeout(Duration::from_secs(3)).unwrap();
            let packet = media::parse_audio_packet(&event.body).unwrap();
            if event.source.producer == a.info().session_id {
                assert_eq!((packet.epoch, packet.packet_id), (1, 2));
            } else {
                assert_eq!(event.source.producer, b.info().session_id);
                assert_eq!((packet.epoch, packet.packet_id), (0, 1));
            }
            owners.insert(event.source.producer);
            assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
        }
        assert_eq!(owners.len(), 2);
        assert_eq!(b.query_track(&track_b).unwrap().media_epoch, 0);
    }

    #[test]
    fn flush_rejects_primed_live_audio_parked_at_projection_and_returns_one_credit() {
        flush_overtakes_parked_audio(TrackMode::Live);
    }

    #[test]
    fn flush_rejects_unadmitted_timed_audio_parked_at_projection_and_returns_one_credit() {
        flush_overtakes_parked_audio(TrackMode::Timed);
    }

    #[test]
    fn advancing_a_parked_timed_channel_wakes_only_its_retired_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(16);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut seeking = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let mut neighbor =
            crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let seeking_context = seeking.info().root_context_id;
        let neighbor_context = neighbor.info().root_context_id;
        seeking
            .create_surface(surface(seeking_context, 9), &RequestMetadata::default())
            .unwrap();
        neighbor
            .create_surface(surface(neighbor_context, 9), &RequestMetadata::default())
            .unwrap();
        let seeking_track = seeking
            .create_track(audio(seeking_context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let neighbor_track = neighbor
            .create_track(audio(neighbor_context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let seeking_channel = Arc::new(seeking.open_track_channel(&seeking_track).unwrap());
        let neighbor_channel = Arc::new(neighbor.open_track_channel(&neighbor_track).unwrap());
        let neighbor_keepalive = neighbor_channel.clone();

        let spawn_two_packets = |channel: Arc<crate::TrackChannel>, pts_us: i64| {
            let (done_sender, done_receiver) = mpsc::sync_channel(1);
            let worker = thread::spawn(move || {
                let send = |packet_id, packet_pts_us| {
                    channel.send_audio(media::AudioPacket {
                        epoch: 1,
                        packet_id,
                        pts_us: packet_pts_us,
                        dts_us: packet_pts_us,
                        duration_us: 20_000,
                        trim_start_samples: 0,
                        trim_end_samples: 0,
                        data: &[0; 16],
                    })
                };
                let result = send(1, pts_us).and_then(|_| send(2, pts_us + 20_000));
                let _ = done_sender.send(result);
            });
            (worker, done_receiver)
        };
        let (seeking_worker, seeking_done) = spawn_two_packets(seeking_channel, 0);
        let (neighbor_worker, neighbor_done) = spawn_two_packets(neighbor_channel, 1_000_000);

        let track_key = |session, context| TrackKey {
            surface: SurfaceKey {
                session,
                context,
                surface: 9,
            },
            track: 11,
        };
        let seeking_key = track_key(seeking.info().session_id, seeking_context);
        let neighbor_key = track_key(neighbor.info().session_id, neighbor_context);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let state = lock(&presenter.state);
            if state
                .tracks
                .get(&seeking_key)
                .is_some_and(|track| track.projection_blocked)
                && state
                    .tracks
                    .get(&neighbor_key)
                    .is_some_and(|track| track.projection_blocked)
            {
                break;
            }
            drop(state);
            assert!(
                Instant::now() < deadline,
                "timed audio channels never parked"
            );
            thread::sleep(Duration::from_millis(2));
        }

        seeking
            .advance_channel(&seeking_track, 1, &RequestMetadata::default())
            .unwrap();
        assert!(
            seeking_done.recv_timeout(Duration::from_secs(2)).is_ok(),
            "the retired audio sender stayed parked after ADVANCE_CHANNEL"
        );
        assert!(
            neighbor_done
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "advancing one owner completed the unrelated owner's parked sender"
        );
        let replacement = seeking.open_track_channel(&seeking_track).unwrap();
        assert_eq!(
            seeking
                .query_track(&seeking_track)
                .unwrap()
                .channel_generation,
            ChannelGeneration::new(2)
        );
        assert_eq!(
            lock(&presenter.state)
                .tracks
                .get(&neighbor_key)
                .unwrap()
                .state
                .channel_generation,
            ChannelGeneration::ONE
        );

        presenter.projection_snapshot(&HashSet::from([7]));
        for _ in 0..2 {
            let delivery = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(delivery.source.producer, neighbor.info().session_id);
            assert!(!presenter.complete_bridge_delivery(delivery.delivery_id, true));
        }
        assert!(
            neighbor_done
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .is_ok()
        );
        assert_eq!(neighbor.query_track(&neighbor_track).unwrap().lifecycle, 1);

        seeking_worker.join().unwrap();
        neighbor_worker.join().unwrap();
        replacement.close().unwrap();
        neighbor_keepalive.close().unwrap();
        seeking.close().unwrap();
        neighbor.close().unwrap();
    }

    #[test]
    fn failed_video_recovery_is_scoped_when_owners_reuse_numeric_ids() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(8);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        presenter.update_metrics(8, 80, 24, (8, 16));
        let first_secret = presenter.issue_pane_capability(7).unwrap();
        let second_secret = presenter.issue_pane_capability(8).unwrap();
        let mut first =
            crate::Session::connect(producer(presenter.endpoint(), &first_secret)).unwrap();
        let mut second =
            crate::Session::connect(producer(presenter.endpoint(), &second_secret)).unwrap();
        let first_context = first.info().root_context_id;
        let second_context = second.info().root_context_id;
        for (client, context) in [(&mut first, first_context), (&mut second, second_context)] {
            client
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
        }
        let first_track = first
            .create_track(video(first_context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let second_track = second
            .create_track(video(second_context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let first_channel = first.open_track_channel(&first_track).unwrap();
        let second_channel = second.open_track_channel(&second_track).unwrap();
        let first_source = BridgeSourceKey {
            producer: first.info().session_id,
            context: first_context,
            surface: 9,
            track: 11,
        };
        let second_source = BridgeSourceKey {
            producer: second.info().session_id,
            context: second_context,
            surface: 9,
            track: 11,
        };
        presenter.projection_snapshot(&HashSet::from([7, 8]));

        for channel in [&first_channel, &second_channel] {
            channel
                .send_video(media::VideoPacket {
                    epoch: 1,
                    packet_id: 1,
                    pts_us: 0,
                    dts_us: 0,
                    duration_us: 41_667,
                    key: true,
                    data: &[0, 0, 0, 1, 0x65, 0x88],
                })
                .unwrap();
        }
        let initial = [
            received.recv_timeout(Duration::from_secs(2)).unwrap(),
            received.recv_timeout(Duration::from_secs(2)).unwrap(),
        ];
        assert_eq!(
            initial
                .iter()
                .map(|event| event.source)
                .collect::<HashSet<_>>(),
            HashSet::from([first_source, second_source])
        );
        for event in initial {
            assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
        }

        first_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 2,
                pts_us: 41_667,
                dts_us: 41_667,
                duration_us: 41_667,
                key: false,
                data: &[0, 0, 0, 1, 0x41, 0x77],
            })
            .unwrap();
        let failed = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(failed.source, first_source);
        assert!(presenter.complete_bridge_delivery(failed.delivery_id, false));

        let recovering = presenter.projection_snapshot(&HashSet::from([7, 8]));
        assert_eq!(recovering.sources.len(), 2);
        assert_eq!(
            recovering
                .videos_needing_keyframes
                .iter()
                .copied()
                .collect::<HashSet<_>>(),
            HashSet::from([first_source])
        );
        let unaffected = recovering
            .sources
            .iter()
            .find(|source| source.key == second_source)
            .unwrap();
        assert!(
            unaffected.first_visible_presented,
            "the unrelated owner's presented state was changed by another owner's failure"
        );

        second_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 2,
                pts_us: 41_667,
                dts_us: 41_667,
                duration_us: 41_667,
                key: false,
                data: &[0, 0, 0, 1, 0x41, 0x99],
            })
            .unwrap();
        let next = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(next.source, second_source);
        assert!(!presenter.complete_bridge_delivery(next.delivery_id, true));
        let after = presenter.projection_snapshot(&HashSet::from([7, 8]));
        assert_eq!(
            after
                .sources
                .iter()
                .find(|source| source.key == second_source)
                .unwrap()
                .last_inner_record_sequence,
            3,
            "the unrelated owner could not deliver its next valid media update"
        );
        assert_eq!(
            after
                .videos_needing_keyframes
                .iter()
                .copied()
                .collect::<HashSet<_>>(),
            HashSet::from([first_source])
        );
        first.close().unwrap();
        second.close().unwrap();
    }

    #[test]
    fn late_foreground_keyframe_request_keeps_the_flushed_resume_epoch() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(8);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("resume.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        let metadata = RequestMetadata::default();
        let mut owners = Vec::new();
        for pane in [7, 8] {
            presenter.update_metrics(pane, 80, 24, (8, 16));
            let secret = presenter.issue_pane_capability(pane).unwrap();
            let mut config = producer(presenter.endpoint(), &secret);
            config
                .optional_profiles
                .push(registry::TIMED_MEDIA_SYNC.into());
            let mut client = crate::Session::connect(config).unwrap();
            let context = client.info().root_context_id;
            client
                .create_surface(surface(context, 9), &metadata)
                .unwrap();
            let track = client
                .create_track(video(context, 9, 11), &metadata)
                .unwrap();
            let channel = client.open_track_channel(&track).unwrap();
            let source = BridgeSourceKey {
                producer: client.info().session_id,
                context,
                surface: 9,
                track: 11,
            };
            owners.push((client, track, channel, source));
        }
        let [affected, peer] = owners.as_mut_slice() else {
            unreachable!()
        };
        let panes = HashSet::from([7, 8]);
        presenter.projection_snapshot(&panes);
        let send = |channel: &crate::TrackChannel, epoch, packet_id, key| {
            channel
                .send_video(media::VideoPacket {
                    epoch,
                    packet_id,
                    pts_us: 0,
                    dts_us: 0,
                    duration_us: 40_000,
                    key,
                    data: if key {
                        &[0, 0, 0, 1, 0x65, 0x88]
                    } else {
                        &[0, 0, 0, 1, 0x41, 0x77]
                    },
                })
                .unwrap();
        };
        let accept = |source| {
            let delivery = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(delivery.source, source);
            presenter.complete_bridge_delivery(delivery.delivery_id, true);
        };
        for owner in [&*affected, &*peer] {
            send(&owner.2, 1, 1, true);
            accept(owner.3);
        }
        presenter.projection_snapshot(&HashSet::from([8]));
        presenter.prepare_projection_snapshot_with_viewports(&panes, &HashMap::new());
        let hold = affected
            .0
            .query_track(&affected.1)
            .unwrap()
            .playback_hold
            .unwrap();
        assert!(!hold.held && hold.recovery_required);
        affected
            .0
            .advance_channel(
                &affected.1,
                registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
                &metadata,
            )
            .unwrap();
        affected.0.flush(&affected.1, 2).unwrap();
        affected.2 = affected.0.open_track_channel(&affected.1).unwrap();
        // The foreground still holds the snapshot made before it saw the producer's FLUSH.
        assert_eq!(
            presenter.request_keyframe(affected.3, None, KEYFRAME_REASON_TRANSPORT_LOSS),
            KeyframeRequestOutcome::Damped
        );
        presenter.projection_snapshot(&panes);
        send(&affected.2, 2, 2, true);
        accept(affected.3);
        send(&peer.2, 1, 2, false);
        accept(peer.3);
        assert_eq!(peer.0.query_track(&peer.1).unwrap().media_epoch, 1);
    }

    #[test]
    fn physical_position_feedback_is_generation_and_owner_scoped() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("positions.sock")).unwrap(),
            MediaConfig::default(),
            None,
        )
        .unwrap();
        let mut owners = Vec::new();
        for pane in [7, 8] {
            presenter.update_metrics(pane, 80, 24, (8, 16));
            let secret = presenter.issue_pane_capability(pane).unwrap();
            let mut config = producer(presenter.endpoint(), &secret);
            config
                .optional_profiles
                .push(registry::TIMED_MEDIA_SYNC.into());
            let mut client = crate::Session::connect(config).unwrap();
            let context = client.info().root_context_id;
            client
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let track = client
                .create_track(video(context, 9, 11), &RequestMetadata::default())
                .unwrap();
            let snapshot = presenter.projection_snapshot(&HashSet::from([7, 8]));
            let producer = snapshot
                .surfaces
                .iter()
                .find(|surface| surface.pane == pane)
                .unwrap()
                .producer;
            let projected = snapshot
                .sources
                .iter()
                .find(|source| source.key.producer == producer)
                .unwrap();
            let key = projected.key;
            {
                let mut state = lock(&presenter.state);
                let entry = state.tracks.get_mut(&inner_track_key(key)).unwrap();
                entry.outer_presented = true;
                entry.last_pts_us = 9_000_000; // Admitted/delivered is not physically presented.
            }
            owners.push((client, track, key, projected.decoder_reset_serial));
        }
        assert_ne!(owners[0].2, owners[1].2);
        presenter.projection_snapshot(&HashSet::from([7, 8]));
        let position = super::super::BridgePositionSnapshot {
            decoder_reset_serial: owners[0].3,
            playing: false,
            start_pts_us: 0,
            state: 3,
            clock_pts_us: Some(1_000_000),
            decoded_pts_us: 1_040_000,
            presented_pts_us: 1_000_000,
            presentation_id: 25,
        };
        assert_eq!(
            owners[0]
                .0
                .query_track(&owners[0].1)
                .unwrap()
                .last_presentation_id,
            0
        );
        presenter.apply_outer_position(owners[0].2, position);
        let observed = owners[0].0.track_query_handle().unwrap()(&owners[0].1).unwrap();
        assert_eq!(observed.last_presented_pts_us, 1_000_000);
        presenter.apply_outer_position(
            owners[0].2,
            super::super::BridgePositionSnapshot {
                decoder_reset_serial: position.decoder_reset_serial + 1,
                presented_pts_us: 8_000_000,
                ..position
            },
        );
        assert_eq!(
            owners[0]
                .0
                .query_track(&owners[0].1)
                .unwrap()
                .last_presented_pts_us,
            1_000_000
        );
        assert_eq!(
            owners[1]
                .0
                .query_track(&owners[1].1)
                .unwrap()
                .last_presentation_id,
            0
        );
        presenter.apply_outer_position(
            owners[1].2,
            super::super::BridgePositionSnapshot {
                decoder_reset_serial: owners[1].3,
                presented_pts_us: 2_000_000,
                ..position
            },
        );
        assert_eq!(
            owners[1]
                .0
                .query_track(&owners[1].1)
                .unwrap()
                .last_presented_pts_us,
            2_000_000
        );
        let state = lock(&presenter.state);
        let first = &state.tracks[&inner_track_key(owners[0].2)];
        assert!(evaluate_wait(first, 4, Some(2_000_000)).is_none());
        assert_eq!(evaluate_wait(first, 4, Some(1_000_000)), Some(1_000_000));
        drop(state);

        // Visibility holds the whole owning surface while a second producer with identical
        // local IDs retains its clock observations and mutable scene authority.
        presenter.projection_snapshot(&HashSet::from([8]));
        let held = owners[0]
            .0
            .query_track(&owners[0].1)
            .unwrap()
            .playback_hold
            .unwrap();
        assert!(held.held);
        assert!(held.position.unwrap().estimated);
        let other = owners[1].0.query_track(&owners[1].1).unwrap();
        assert!(other.playback_hold.is_none_or(|hold| !hold.held));
        // A retained-content subscriber may inspect either owner's scene without releasing the
        // hidden owner's hold or removing the visible owner's active projection.
        let projection_before = lock(&presenter.state).projected_sources.clone();
        let observed = presenter
            .inspect_projection_snapshot_with_viewports(&HashSet::from([7]), &HashMap::new());
        assert_eq!(observed.sources.len(), 1);
        assert_eq!(lock(&presenter.state).projected_sources, projection_before);
        assert_eq!(
            owners[0]
                .0
                .query_track(&owners[0].1)
                .unwrap()
                .playback_hold
                .unwrap()
                .serial,
            held.serial
        );
        assert!(
            owners[1]
                .0
                .query_track(&owners[1].1)
                .unwrap()
                .playback_hold
                .is_none_or(|hold| !hold.held)
        );
        presenter.apply_outer_position(owners[0].2, position);
        let confirmed = owners[0]
            .0
            .query_track(&owners[0].1)
            .unwrap()
            .playback_hold
            .unwrap();
        assert!(confirmed.serial > held.serial);
        assert!(!confirmed.position.unwrap().estimated);
        assert_eq!(confirmed.position.unwrap().pts_us, 1_000_000);
        presenter.projection_snapshot(&HashSet::from([7, 8]));
        let released = owners[0]
            .0
            .query_track(&owners[0].1)
            .unwrap()
            .playback_hold
            .unwrap();
        assert!(!released.held && released.recovery_required);
        assert_eq!(released.position, confirmed.position);
        assert!(released.serial > confirmed.serial);
        presenter.projection_snapshot(&HashSet::from([7, 8]));
        assert_eq!(
            owners[0]
                .0
                .query_track(&owners[0].1)
                .unwrap()
                .playback_hold
                .unwrap()
                .serial,
            released.serial
        );
        // A second hide retires another decoder identity. Neither a duplicate completion of
        // the first pause nor its delayed running observation may confirm the second hold.
        presenter.projection_snapshot(&HashSet::from([8]));
        let second_hold = owners[0]
            .0
            .query_track(&owners[0].1)
            .unwrap()
            .playback_hold
            .unwrap();
        presenter.apply_outer_position(owners[0].2, position);
        assert_eq!(
            owners[0]
                .0
                .query_track(&owners[0].1)
                .unwrap()
                .playback_hold
                .unwrap(),
            second_hold
        );
        presenter.apply_outer_position(
            owners[0].2,
            super::super::BridgePositionSnapshot {
                decoder_reset_serial: position.decoder_reset_serial + 1,
                clock_pts_us: Some(1_080_000),
                ..position
            },
        );
        let second_confirmed = owners[0]
            .0
            .query_track(&owners[0].1)
            .unwrap()
            .playback_hold
            .unwrap();
        assert!(!second_confirmed.position.unwrap().estimated);
        assert_eq!(second_confirmed.position.unwrap().pts_us, 1_080_000);
        assert_eq!(
            owners[1]
                .0
                .query_track(&owners[1].1)
                .unwrap()
                .last_presented_pts_us,
            other.last_presented_pts_us
        );
    }

    #[test]
    fn first_audio_delivery_opens_a_source_scoped_rolling_window() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(32);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let video = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let audio = client
            .create_track(audio(context, 9, 12), &RequestMetadata::default())
            .unwrap();
        let video_channel = Arc::new(client.open_track_channel(&video).unwrap());
        let audio_channel = Arc::new(client.open_track_channel(&audio).unwrap());
        let projection = presenter.projection_snapshot(&HashSet::from([7]));
        assert_eq!(projection.sources.len(), 2);

        video_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 41_667,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0x88],
            })
            .unwrap();
        audio_channel
            .send_audio(media::AudioPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 21_333,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 16],
            })
            .unwrap();

        let first = received.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = received.recv_timeout(Duration::from_secs(2)).unwrap();
        let (audio_delivery, video_delivery) = if first.source.track == 12 {
            (first.delivery_id, second.delivery_id)
        } else {
            (second.delivery_id, first.delivery_id)
        };
        assert!(!presenter.complete_bridge_delivery(audio_delivery, true));

        let (audio_written, audio_writes) = mpsc::sync_channel(ROLLING_FLOW_RECORDS as usize);
        let audio_writer = {
            let channel = audio_channel.clone();
            thread::spawn(move || {
                for packet_id in 2..=ROLLING_FLOW_RECORDS + 1 {
                    channel
                        .send_audio(media::AudioPacket {
                            epoch: 1,
                            packet_id,
                            pts_us: i64::try_from(packet_id - 1).unwrap() * 21_333,
                            dts_us: i64::try_from(packet_id - 1).unwrap() * 21_333,
                            duration_us: 21_333,
                            trim_start_samples: 0,
                            trim_end_samples: 0,
                            data: &[0; 16],
                        })
                        .unwrap();
                    audio_written.send(packet_id).unwrap();
                }
            })
        };
        let (video_written, video_writes) = mpsc::sync_channel(1);
        let video_writer = {
            let channel = video_channel.clone();
            thread::spawn(move || {
                channel
                    .send_video(media::VideoPacket {
                        epoch: 1,
                        packet_id: 2,
                        pts_us: 41_667,
                        dts_us: 41_667,
                        duration_us: 41_667,
                        key: false,
                        data: &[0, 0, 0, 1, 0x41, 0x88],
                    })
                    .unwrap();
                video_written.send(()).unwrap();
            })
        };

        for packet_id in 2..=ROLLING_FLOW_RECORDS + 1 {
            assert_eq!(
                audio_writes.recv_timeout(Duration::from_secs(2)).ok(),
                Some(packet_id),
                "audio remained stop-and-wait instead of receiving its bounded rolling window"
            );
        }
        let rolling_audio_deliveries = (0..ROLLING_FLOW_RECORDS)
            .map(|_| received.recv_timeout(Duration::from_secs(2)).unwrap())
            .map(|delivery| {
                assert_eq!(delivery.source.track, 12);
                delivery.delivery_id
            })
            .collect::<Vec<_>>();

        // Retiring one record from a full rolling window must admit exactly one replacement.
        // The former cumulative-credit arithmetic topped the available balance back up to eight
        // after every completion, so this second write also succeeded and outstanding audio grew
        // until the vvmux client queue began dropping packets.
        assert!(!presenter.complete_bridge_delivery(rolling_audio_deliveries[0], true));
        let (replacement_written, replacement_writes) = mpsc::sync_channel(2);
        let replacement_channel = audio_channel.clone();
        let replacement_writer = thread::spawn(move || {
            for packet_id in ROLLING_FLOW_RECORDS + 2..=ROLLING_FLOW_RECORDS + 3 {
                replacement_channel
                    .send_audio(media::AudioPacket {
                        epoch: 1,
                        packet_id,
                        pts_us: i64::try_from(packet_id - 1).unwrap() * 21_333,
                        dts_us: i64::try_from(packet_id - 1).unwrap() * 21_333,
                        duration_us: 21_333,
                        trim_start_samples: 0,
                        trim_end_samples: 0,
                        data: &[0; 16],
                    })
                    .unwrap();
                replacement_written.send(packet_id).unwrap();
            }
        });
        assert_eq!(
            replacement_writes.recv_timeout(Duration::from_secs(2)).ok(),
            Some(ROLLING_FLOW_RECORDS + 2)
        );
        assert!(
            replacement_writes
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "one audio completion replenished more than the one record it retired"
        );
        let replacement_delivery = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(replacement_delivery.source.track, 12);
        assert!(!presenter.complete_bridge_delivery(rolling_audio_deliveries[1], true));
        assert_eq!(
            replacement_writes.recv_timeout(Duration::from_secs(2)).ok(),
            Some(ROLLING_FLOW_RECORDS + 3)
        );
        replacement_writer.join().unwrap();
        assert!(
            video_writes
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "returning audio allowance must not enlarge an unrelated video track's window"
        );

        assert!(!presenter.complete_bridge_delivery(video_delivery, true));
        video_writes.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(presenter.bridge_delivery_is_pending(
            replacement_delivery.delivery_id,
            replacement_delivery.source
        ));
        audio_writer.join().unwrap();
        video_writer.join().unwrap();
        client.close().unwrap();
    }

    /// A parked track wait completes on the mutation that satisfies it, not on its periodic
    /// recheck. The outer playback report is a presenter API call rather than a control record, so
    /// only an explicit wake from that call can complete the wait promptly.
    #[test]
    fn a_parked_track_wait_wakes_on_the_mutation_that_satisfies_it() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start_eventless(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let source = BridgeSourceKey {
            producer: client.info().session_id,
            context,
            surface: 9,
            track: 11,
        };
        let decoder_reset_serial =
            lock(&presenter.state).tracks[&inner_track_key(source)].decoder_reset_serial;

        thread::scope(|scope| {
            let wait = scope.spawn(|| {
                client.wait_track(
                    &track,
                    TrackWaitCondition::MilestoneSet,
                    Some(MILESTONE_BUFFERED_ENDED),
                    5_000_000,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while lock(&presenter.state).parked_waits == 0 {
                assert!(Instant::now() < deadline, "the track wait never parked");
                thread::yield_now();
            }
            let satisfied_at = Instant::now();
            presenter.apply_outer_playback(source, decoder_reset_serial, 0, 2);
            let satisfied = wait.join().unwrap().unwrap();
            assert!(
                satisfied_at.elapsed() < WAIT_RECHECK_INTERVAL / 2,
                "the wait completed on its recheck interval instead of on the wake"
            );
            assert_ne!(
                satisfied.observed_value.unwrap() & MILESTONE_BUFFERED_ENDED,
                0
            );
        });
        assert_eq!(lock(&presenter.state).parked_waits, 0);
        client.close().unwrap();
    }

    #[test]
    fn live_audio_primes_before_projection_ack_but_delivery_remains_parked() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let mut configuration = audio(context, 9, 12);
        configuration.mode = TrackMode::Live;
        let audio = client
            .create_track(configuration, &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&audio).unwrap();
        let prepared = presenter
            .prepare_projection_snapshot_with_viewports(&HashSet::from([7]), &HashMap::new());
        let source = prepared.sources[0].key;

        channel
            .send_audio(media::AudioPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 20_000,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 16],
            })
            .unwrap();
        client
            .wait_track(
                &audio,
                TrackWaitCondition::MilestoneSet,
                Some(MILESTONE_OUTPUT_READY),
                500_000,
            )
            .unwrap();
        assert!(
            received.recv_timeout(Duration::from_millis(100)).is_err(),
            "the priming packet escaped before the outer projection acknowledgement"
        );

        presenter.activate_bridge_projection(
            &prepared.sources.iter().map(|source| source.key).collect(),
        );
        let delivered = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(delivered.source, source);
        assert!(!presenter.complete_bridge_delivery(delivered.delivery_id, true));
        client.close().unwrap();
    }

    /// A seek retires both channels, and the outer relay will not publish the replacement PLAY
    /// until every linked member has submitted pre-roll. Parking the replacement audio behind the
    /// linked video's recovery, or making it earn its prebuffer window from an outer delivery that
    /// PLAY gates, closes a cycle the producer resolves only by dropping sound for the rest of the
    /// file.
    #[test]
    fn seek_hands_over_replacement_audio_without_waiting_on_video_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(32);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let video = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let audio = client
            .create_track(audio(context, 9, 12), &RequestMetadata::default())
            .unwrap();
        let video_channel = client.open_track_channel(&video).unwrap();
        let audio_channel = client.open_track_channel(&audio).unwrap();
        let prepared = presenter
            .prepare_projection_snapshot_with_viewports(&HashSet::from([7]), &HashMap::new());
        let video_source = prepared
            .sources
            .iter()
            .find(|source| matches!(source.descriptor, SourceDescriptor::Video(_)))
            .unwrap()
            .key;
        let audio_source = prepared
            .sources
            .iter()
            .find(|source| matches!(source.descriptor, SourceDescriptor::Audio(_)))
            .unwrap()
            .key;
        presenter.activate_bridge_projection(
            &prepared.sources.iter().map(|source| source.key).collect(),
        );

        // Present one generation of each track so the seek below is a replacement handoff.
        video_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 40_000,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0x88],
            })
            .unwrap();
        let first_video = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first_video.source, video_source);
        assert!(!presenter.complete_bridge_delivery(first_video.delivery_id, true));
        audio_channel
            .send_audio(media::AudioPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 20_000,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 16],
            })
            .unwrap();
        let first_audio = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first_audio.source, audio_source);
        assert!(!presenter.complete_bridge_delivery(first_audio.delivery_id, true));

        // Seek: retire both generations, then arm the linked-audio recovery gate exactly as the
        // outer presenter does when it recreates the video track for the new epoch.
        let seek_group = [0x5a; messages::CAUSATION_ID_BYTES];
        let seek_metadata = RequestMetadata {
            causation_id: Some(seek_group),
            ..RequestMetadata::default()
        };
        client
            .advance_channel(
                &video,
                vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
                &seek_metadata,
            )
            .unwrap();
        let _ = video_channel.close();
        client.flush(&video, 2).unwrap();
        let video_channel = client.open_track_channel(&video).unwrap();
        client
            .advance_channel(
                &audio,
                vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
                &seek_metadata,
            )
            .unwrap();
        let _ = audio_channel.close();
        client.flush(&audio, 2).unwrap();
        let audio_channel = client.open_track_channel(&audio).unwrap();
        {
            let state = lock(&presenter.state);
            for source in [video_source, audio_source] {
                let track = state.tracks.get(&inner_track_key(source)).unwrap();
                assert_eq!(
                    track.decoder_reset_serial, 2,
                    "a paired FLUSH and ADVANCE_CHANNEL must publish one outer decoder reset"
                );
                assert!(!track.flush_pending_channel_advance);
                assert!(!track.channel_advance_pending_flush);
                assert_eq!(
                    track.causation_id,
                    Some(seek_group),
                    "the linked discontinuity lost its projection group"
                );
            }
        }
        assert_eq!(
            presenter.request_keyframe(video_source, None, 5),
            KeyframeRequestOutcome::Forwarded
        );
        {
            let state = lock(&presenter.state);
            let track = state.tracks.get(&inner_track_key(video_source)).unwrap();
            assert!(track.recovery_pending && track.gate_linked_audio_for_recovery);
        }
        let replacement = presenter
            .prepare_projection_snapshot_with_viewports(&HashSet::from([7]), &HashMap::new());
        presenter.activate_bridge_projection_at_resets(
            &replacement
                .sources
                .iter()
                .map(|source| (source.key, source.decoder_reset_serial))
                .collect(),
        );

        // The producer's next step is its 100 ms prebuffer, and it has not sent a replacement
        // keyframe yet. Both must complete against the retired-generation flow the track already
        // earned, with no outer acknowledgement available.
        let target_pts_us = 8_000_000;
        let audio_channel = Arc::new(audio_channel);
        let (written, writes) = mpsc::sync_channel(8);
        let prebuffer_channel = audio_channel.clone();
        let prebuffer = thread::spawn(move || {
            for packet_id in 2_u64..=6 {
                let pts_us = target_pts_us + i64::try_from(packet_id - 2).unwrap() * 20_000;
                prebuffer_channel
                    .send_audio(media::AudioPacket {
                        epoch: 2,
                        packet_id,
                        pts_us,
                        dts_us: pts_us,
                        duration_us: 20_000,
                        trim_start_samples: 0,
                        trim_end_samples: 0,
                        data: &[0; 16],
                    })
                    .unwrap();
                written.send(packet_id).unwrap();
            }
        });
        for packet_id in 2_u64..=6 {
            assert_eq!(
                writes.recv_timeout(Duration::from_secs(2)).ok(),
                Some(packet_id),
                "replacement audio blocked on a window only the outer PLAY it gates could return"
            );
        }
        client
            .wait_track(
                &audio,
                TrackWaitCondition::MilestoneSet,
                Some(MILESTONE_OUTPUT_READY),
                500_000,
            )
            .expect("replacement audio readiness waited on the linked video's recovery");
        let handoff = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            handoff.source, audio_source,
            "the replacement audio the outer relay needs before PLAY never reached the bridge"
        );
        assert!(!presenter.complete_bridge_delivery(handoff.delivery_id, true));

        // Accepting the replacement keyframe releases the gate for the rest of the generation and
        // arms the catch-up floor that keeps retired-epoch samples out of the new clock.
        video_channel
            .send_video(media::VideoPacket {
                epoch: 3,
                packet_id: 2,
                pts_us: target_pts_us - 400_000,
                dts_us: target_pts_us - 400_000,
                duration_us: 40_000,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0xaa],
            })
            .unwrap();
        let recovered = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(recovered.source, video_source);
        assert_eq!(
            recovered.recovered_keyframe,
            Some((3, target_pts_us - 400_000))
        );
        {
            let state = lock(&presenter.state);
            let track = state.tracks.get(&inner_track_key(video_source)).unwrap();
            assert!(
                !track.gate_linked_audio_for_recovery,
                "linked audio stayed parked on an acknowledgement that the activation it gates has to precede"
            );
        }
        for _ in 0..4 {
            let queued = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(queued.source, audio_source);
            assert!(!presenter.complete_bridge_delivery(queued.delivery_id, true));
        }

        prebuffer.join().unwrap();
        let _ = video_channel.close();
        let _ = audio_channel.close();
        client.close().unwrap();
    }

    #[test]
    fn seek_generation_waits_for_its_exact_projection_ack() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(8);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let video = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let first_channel = client.open_track_channel(&video).unwrap();
        let initial = presenter
            .prepare_projection_snapshot_with_viewports(&HashSet::from([7]), &HashMap::new());
        let source = initial.sources[0].key;
        let initial_resets = initial
            .sources
            .iter()
            .map(|source| (source.key, source.decoder_reset_serial))
            .collect::<HashMap<_, _>>();
        presenter.activate_bridge_projection_at_resets(&initial_resets);

        first_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 40_000,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0x88],
            })
            .unwrap();
        let first = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(first.delivery_id, true));

        // Leave one old-generation event in the actor's hands. The channel advance must retire
        // its delivery identity before any replacement acknowledgement can make it observable.
        first_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 2,
                pts_us: 40_000,
                dts_us: 40_000,
                duration_us: 40_000,
                key: false,
                data: &[0, 0, 0, 1, 0x41, 0x88],
            })
            .unwrap();
        let retired = received.recv_timeout(Duration::from_secs(2)).unwrap();
        client
            .advance_channel(&video, 1, &RequestMetadata::default())
            .unwrap();
        assert!(
            !presenter.bridge_delivery_is_pending(retired.delivery_id, source),
            "the actor could still forward a record admitted under the retired generation"
        );
        let _ = first_channel.close();
        client.flush(&video, 2).unwrap();
        let replacement_channel = client.open_track_channel(&video).unwrap();
        let replacement = presenter
            .prepare_projection_snapshot_with_viewports(&HashSet::from([7]), &HashMap::new());
        let replacement_resets = replacement
            .sources
            .iter()
            .map(|source| (source.key, source.decoder_reset_serial))
            .collect::<HashMap<_, _>>();
        assert_ne!(replacement_resets, initial_resets);

        let (returned, did_return) = mpsc::sync_channel(1);
        let sender = thread::spawn(move || {
            replacement_channel
                .send_video(media::VideoPacket {
                    epoch: 2,
                    packet_id: 3,
                    pts_us: 8_000_000,
                    dts_us: 8_000_000,
                    duration_us: 40_000,
                    key: true,
                    data: &[0, 0, 0, 1, 0x65, 0xaa],
                })
                .unwrap();
            returned.send(()).unwrap();
        });
        assert!(received.recv_timeout(Duration::from_millis(100)).is_err());

        // An older in-flight projection names the same source, but not the replacement decoder.
        // Its acknowledgement must leave the new keyframe parked.
        presenter.activate_bridge_projection_at_resets(&initial_resets);
        assert!(received.recv_timeout(Duration::from_millis(100)).is_err());

        presenter.activate_bridge_projection_at_resets(&replacement_resets);
        let replacement = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(replacement.source, source);
        assert_eq!(replacement.recovered_keyframe, Some((2, 8_000_000)));
        did_return.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(replacement.delivery_id, true));
        sender.join().unwrap();
        client.close().unwrap();
    }

    #[test]
    fn hidden_and_detached_timed_media_stay_bounded_and_owner_scoped() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(32);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        presenter.update_metrics(8, 80, 24, (8, 16));
        let first_secret = presenter.issue_pane_capability(7).unwrap();
        let second_secret = presenter.issue_pane_capability(8).unwrap();
        let mut first =
            crate::Session::connect(producer(presenter.endpoint(), &first_secret)).unwrap();
        let mut second =
            crate::Session::connect(producer(presenter.endpoint(), &second_secret)).unwrap();
        let mut channels = Vec::new();
        for client in [&mut first, &mut second] {
            let context = client.info().root_context_id;
            client
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let track = client
                .create_track(audio(context, 9, 12), &RequestMetadata::default())
                .unwrap();
            channels.push(Arc::new(client.open_track_channel(&track).unwrap()));
        }
        let first_source = BridgeSourceKey {
            producer: first.info().session_id,
            context: first.info().root_context_id,
            surface: 9,
            track: 12,
        };
        let second_source = BridgeSourceKey {
            producer: second.info().session_id,
            context: second.info().root_context_id,
            surface: 9,
            track: 12,
        };
        presenter.projection_snapshot(&HashSet::from([7, 8]));

        for channel in &channels {
            channel
                .send_audio(media::AudioPacket {
                    epoch: 1,
                    packet_id: 1,
                    pts_us: 0,
                    dts_us: 0,
                    duration_us: 20_000,
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                    data: &[0; 16],
                })
                .unwrap();
        }
        for _ in 0..2 {
            let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
        }

        // Tab 1 is now hidden. Both owners deliberately use surface 9 / track 12, so this also
        // proves the visibility mutation and backpressure stay scoped by full owner identity.
        presenter.projection_snapshot(&HashSet::from([8]));
        let hidden_packets = ROLLING_FLOW_RECORDS + 3;
        let (written, writes) = mpsc::channel();
        let hidden_channel = channels[0].clone();
        let hidden_writer = thread::spawn(move || {
            for packet_id in 2..=hidden_packets + 1 {
                hidden_channel
                    .send_audio(media::AudioPacket {
                        epoch: 1,
                        packet_id,
                        pts_us: i64::try_from(packet_id - 1).unwrap() * 20_000,
                        dts_us: i64::try_from(packet_id - 1).unwrap() * 20_000,
                        duration_us: 20_000,
                        trim_start_samples: 0,
                        trim_end_samples: 0,
                        data: &[0; 16],
                    })
                    .unwrap();
                written.send(packet_id).unwrap();
            }
        });
        for packet_id in 2..=ROLLING_FLOW_RECORDS + 1 {
            assert_eq!(
                writes.recv_timeout(Duration::from_secs(2)).ok(),
                Some(packet_id),
                "the hidden source did not spend its already-granted bounded window"
            );
        }
        assert!(
            writes.recv_timeout(Duration::from_millis(100)).is_err(),
            "the hidden audio source kept racing through the file after its bounded window"
        );
        assert!(
            received.try_recv().is_err(),
            "a hidden timed packet escaped into the outer delivery queue"
        );

        channels[1]
            .send_audio(media::AudioPacket {
                epoch: 1,
                packet_id: 2,
                pts_us: 20_000,
                dts_us: 20_000,
                duration_us: 20_000,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 16],
            })
            .unwrap();
        let unaffected = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(unaffected.source, second_source);
        assert!(!presenter.complete_bridge_delivery(unaffected.delivery_id, true));

        let prepared = presenter
            .prepare_projection_snapshot_with_viewports(&HashSet::from([7, 8]), &HashMap::new());
        assert!(
            received.recv_timeout(Duration::from_millis(100)).is_err(),
            "submitting a visible tab must not release timed media before its apply ack"
        );
        presenter.activate_bridge_projection(
            &prepared.sources.iter().map(|source| source.key).collect(),
        );
        for _ in 0..hidden_packets {
            let resumed = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(resumed.source, first_source);
            assert!(!presenter.complete_bridge_delivery(resumed.delivery_id, true));
        }
        hidden_writer.join().unwrap();
        assert_eq!(
            writes.try_iter().collect::<Vec<_>>(),
            ((ROLLING_FLOW_RECORDS + 2)..=hidden_packets + 1).collect::<Vec<_>>()
        );

        // A foreground detach removes every projected source. It must use the same bounded pause
        // instead of returning credits in a discard loop until the audio worker reaches EOS.
        presenter.deactivate_bridge();
        let detached_first_id = hidden_packets + 2;
        let detached_packets = ROLLING_FLOW_RECORDS * 4;
        let (detached_written, detached_writes) = mpsc::channel();
        let detached_channel = channels[0].clone();
        let detached_writer = thread::spawn(move || {
            for packet_id in detached_first_id..detached_first_id + detached_packets {
                detached_channel
                    .send_audio(media::AudioPacket {
                        epoch: 1,
                        packet_id,
                        pts_us: i64::try_from(packet_id - 1).unwrap() * 20_000,
                        dts_us: i64::try_from(packet_id - 1).unwrap() * 20_000,
                        duration_us: 20_000,
                        trim_start_samples: 0,
                        trim_end_samples: 0,
                        data: &[0; 16],
                    })
                    .unwrap();
                detached_written.send(packet_id).unwrap();
            }
        });
        let mut detached_before_projection = Vec::new();
        while let Ok(packet_id) = detached_writes.recv_timeout(Duration::from_millis(100)) {
            detached_before_projection.push(packet_id);
        }
        assert!(
            detached_before_projection.len() < detached_packets as usize,
            "detached audio consumed the file instead of stopping at its bounded grant"
        );
        assert!(received.try_recv().is_err());

        let prepared = presenter
            .prepare_projection_snapshot_with_viewports(&HashSet::from([7, 8]), &HashMap::new());
        assert!(
            received.recv_timeout(Duration::from_millis(100)).is_err(),
            "reattach submission released audio before the new presenter applied its tracks"
        );
        presenter.activate_bridge_projection(
            &prepared.sources.iter().map(|source| source.key).collect(),
        );
        for _ in 0..detached_packets {
            let resumed = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(resumed.source, first_source);
            assert!(!presenter.complete_bridge_delivery(resumed.delivery_id, true));
        }
        detached_writer.join().unwrap();
        detached_before_projection.extend(detached_writes.try_iter());
        assert_eq!(
            detached_before_projection,
            (detached_first_id..detached_first_id + detached_packets).collect::<Vec<_>>()
        );
        first.close().unwrap();
        second.close().unwrap();
    }

    #[test]
    fn reapplied_video_holds_and_catches_up_linked_audio_to_its_recovery_pts() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(16);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let video = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let audio = client
            .create_track(audio(context, 9, 12), &RequestMetadata::default())
            .unwrap();
        let video_channel = Arc::new(client.open_track_channel(&video).unwrap());
        let audio_channel = Arc::new(client.open_track_channel(&audio).unwrap());
        let initial = presenter.projection_snapshot(&HashSet::from([7]));
        let video_source = initial
            .sources
            .iter()
            .find(|source| matches!(source.descriptor, SourceDescriptor::Video(_)))
            .unwrap()
            .key;
        let audio_source = initial
            .sources
            .iter()
            .find(|source| matches!(source.descriptor, SourceDescriptor::Audio(_)))
            .unwrap()
            .key;

        video_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 40_000,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0x88],
            })
            .unwrap();
        let initial_video = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(initial_video.source, video_source);
        assert!(!presenter.complete_bridge_delivery(initial_video.delivery_id, true));
        audio_channel
            .send_audio(media::AudioPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 20_000,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 16],
            })
            .unwrap();
        let initial_audio = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(initial_audio.source, audio_source);
        assert!(!presenter.complete_bridge_delivery(initial_audio.delivery_id, true));
        video_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 2,
                pts_us: 40_000,
                dts_us: 40_000,
                duration_us: 40_000,
                key: false,
                data: &[0, 0, 0, 1, 0x41, 0x88],
            })
            .unwrap();
        let stale_before_hide = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(stale_before_hide.source, video_source);
        {
            let mut state = lock(&presenter.state);
            for track in state
                .tracks
                .iter_mut()
                .filter(|(key, _)| key.surface.session == client.info().session_id)
                .map(|(_, track)| track)
            {
                track.playing = true;
            }
        }

        presenter.projection_snapshot(&HashSet::new());
        assert!(
            !presenter.bridge_delivery_is_pending(
                stale_before_hide.delivery_id,
                stale_before_hide.source
            ),
            "a delivery admitted before the falling visibility edge survived the handoff"
        );
        let (video_returned, video_return) = mpsc::sync_channel(1);
        let blocked_video = video_channel.clone();
        let blocked_video_writer = thread::spawn(move || {
            blocked_video
                .send_video(media::VideoPacket {
                    epoch: 1,
                    packet_id: 3,
                    pts_us: 80_000,
                    dts_us: 80_000,
                    duration_us: 40_000,
                    key: true,
                    data: &[0, 0, 0, 1, 0x65, 0x99],
                })
                .unwrap();
            video_returned.send(()).unwrap();
        });
        let (audio_returned, audio_return) = mpsc::sync_channel(1);
        let blocked_audio = audio_channel.clone();
        let blocked_audio_writer = thread::spawn(move || {
            blocked_audio
                .send_audio(media::AudioPacket {
                    epoch: 1,
                    packet_id: 2,
                    pts_us: 20_000,
                    dts_us: 20_000,
                    duration_us: 20_000,
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                    data: &[0; 16],
                })
                .unwrap();
            audio_returned.send(()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let blocked = {
                let state = lock(&presenter.state);
                state
                    .tracks
                    .get(&inner_track_key(video_source))
                    .is_some_and(|track| track.projection_blocked)
                    && state
                        .tracks
                        .get(&inner_track_key(audio_source))
                        .is_some_and(|track| track.projection_blocked)
            };
            if blocked {
                break;
            }
            assert!(Instant::now() < deadline, "timed tracks never parked");
            thread::sleep(Duration::from_millis(2));
        }

        let prepared = presenter
            .prepare_projection_snapshot_with_viewports(&HashSet::from([7]), &HashMap::new());
        assert_eq!(prepared.videos_needing_keyframes, [video_source]);
        assert_eq!(
            presenter.request_keyframe(video_source, None, 5),
            KeyframeRequestOutcome::Forwarded
        );
        presenter.activate_bridge_projection(
            &prepared.sources.iter().map(|source| source.key).collect(),
        );
        video_return.recv_timeout(Duration::from_secs(2)).unwrap();
        {
            let state = lock(&presenter.state);
            let video = state.tracks.get(&inner_track_key(video_source)).unwrap();
            assert!(video.recovery_pending);
            assert!(video.gate_linked_audio_for_recovery);
        }
        assert!(
            received.try_recv().is_err(),
            "the video packet blocked before the recovery request reached the replacement decoder"
        );
        audio_return.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            received.try_recv().is_err(),
            "linked audio escaped while video recovery was still pending"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match video_channel.take_event().unwrap() {
                Some(crate::ChannelEvent::NeedKeyframe(_)) => break,
                Some(other) => panic!("unexpected video channel event: {other:?}"),
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
                None => panic!("recovery request never reached the video producer"),
            }
        }

        let recovery_pts_us = 8_000_000;
        video_channel
            .send_video(media::VideoPacket {
                epoch: 2,
                packet_id: 4,
                pts_us: recovery_pts_us,
                dts_us: recovery_pts_us,
                duration_us: 40_000,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0xaa],
            })
            .unwrap();
        let recovered = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(recovered.source, video_source);
        assert_eq!(recovered.recovered_keyframe, Some((2, recovery_pts_us)));

        video_channel
            .send_video(media::VideoPacket {
                epoch: 2,
                packet_id: 5,
                pts_us: recovery_pts_us + 40_000,
                dts_us: recovery_pts_us + 40_000,
                duration_us: 40_000,
                key: false,
                data: &[0, 0, 0, 1, 0x41, 0xbb],
            })
            .unwrap();
        let recovery_follower = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(recovery_follower.source, video_source);
        assert_eq!(recovery_follower.recovered_keyframe, None);
        assert_eq!(
            media::parse_video_packet(&recovery_follower.body)
                .unwrap()
                .pts_us,
            recovery_pts_us + 40_000,
            "interframes following an admitted recovery keyframe must remain contiguous while its outer delivery is in flight"
        );

        assert!(!presenter.complete_bridge_delivery(recovered.delivery_id, true));
        assert!(!presenter.complete_bridge_delivery(recovery_follower.delivery_id, true));

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let consumed = lock(&presenter.state)
                .tracks
                .get(&inner_track_key(audio_source))
                .is_some_and(|track| track.state.last_media_id >= 2);
            if consumed {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "linked audio did not resume after video recovery"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert!(received.try_recv().is_err());
        audio_channel
            .send_audio(media::AudioPacket {
                epoch: 1,
                packet_id: 3,
                pts_us: recovery_pts_us - 20_000,
                dts_us: recovery_pts_us - 20_000,
                duration_us: 20_000,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 16],
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let consumed = lock(&presenter.state)
                .tracks
                .get(&inner_track_key(audio_source))
                .is_some_and(|track| track.state.last_media_id >= 3);
            if consumed {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "linked audio did not catch up toward the video recovery PTS"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            received.try_recv().is_err(),
            "audio below the accepted video recovery PTS reached the outer presenter"
        );
        audio_channel
            .send_audio(media::AudioPacket {
                epoch: 1,
                packet_id: 4,
                pts_us: recovery_pts_us + 1_000,
                dts_us: recovery_pts_us + 1_000,
                duration_us: 20_000,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 16],
            })
            .unwrap();
        let caught_up = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(caught_up.source, audio_source);
        assert!(!presenter.complete_bridge_delivery(caught_up.delivery_id, true));

        blocked_video_writer.join().unwrap();
        blocked_audio_writer.join().unwrap();
        client.close().unwrap();
    }

    #[test]
    fn timed_packet_ingest_does_not_advance_the_scene_projection() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let video = client
            .create_track(video(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let audio = client
            .create_track(audio(context, 9, 12), &RequestMetadata::default())
            .unwrap();
        let video_channel = client.open_track_channel(&video).unwrap();
        let audio_channel = client.open_track_channel(&audio).unwrap();
        presenter.projection_snapshot(&HashSet::from([7]));
        let projection_before_packets = presenter.revision();

        video_channel
            .send_video(media::VideoPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 41_667,
                key: true,
                data: &[0, 0, 0, 1, 0x65, 0x88],
            })
            .unwrap();
        audio_channel
            .send_audio(media::AudioPacket {
                epoch: 1,
                packet_id: 1,
                pts_us: 0,
                dts_us: 0,
                duration_us: 21_333,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 16],
            })
            .unwrap();
        let first = received.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = received.recv_timeout(Duration::from_secs(2)).unwrap();

        assert_eq!(
            presenter.revision(),
            projection_before_packets,
            "ordinary timed packets must not generate no-op scene snapshots"
        );
        presenter.complete_bridge_delivery(first.delivery_id, true);
        presenter.complete_bridge_delivery(second.delivery_id, true);
        client.close().unwrap();
    }

    /// A freshly accepted channel carries one record of allowance, so a producer can only write
    /// its next frame once the previous delivery has returned what it held. An outer resize fails
    /// deliveries in bulk - it rebuilds the outer session under whatever is in flight - and if a
    /// failed one kept its allowance the producer would run out and block in a credit wait with
    /// no event able to release it: the pane would freeze mid-frame and stop reading its input.
    #[test]
    fn full_media_queue_preserves_control_recovery_and_reused_peer_channels() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(1);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("queue.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let mut owners = Vec::new();
        for _ in 0..2 {
            let secret = presenter.issue_pane_capability(7).unwrap();
            let mut owner =
                crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
            let context = owner.info().root_context_id;
            owner
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let track = owner
                .create_track(raster(context, 9, 11), &RequestMetadata::default())
                .unwrap();
            let channel = owner.open_track_channel(&track).unwrap();
            owners.push((owner, track, channel));
        }
        let first = owners[0].0.info().session_id;
        let peer = owners[1].0.info().session_id;
        let pending = |owner| {
            lock(&presenter.state)
                .deliveries
                .iter()
                .find_map(|(id, delivery)| (delivery.track.surface.session == owner).then_some(*id))
        };
        owners[0].2.send_raster(0, 1, &[255; 16], false).unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        while pending(first).is_none() {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(1));
        }
        owners[1].2.send_raster(0, 1, &[0; 16], false).unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        while pending(peer).is_none() {
            let status = owners[1].0.query_track(&owners[1].1).unwrap();
            assert_eq!(
                status.terminal_loss_code, None,
                "queue saturation lost the peer source"
            );
            assert!(
                Instant::now() < end,
                "peer packet was not retained under backpressure"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            owners[0].0.query_track(&owners[0].1).unwrap().last_media_id,
            1
        );
        assert_eq!(
            owners[1].0.query_track(&owners[1].1).unwrap().last_media_id,
            1
        );
        let discarded = pending(peer).unwrap();
        let selected = BridgeSourceKey {
            producer: peer,
            context: owners[1].1.context_id(),
            surface: 9,
            track: 11,
        };
        presenter.prepare_bridge_recovery_snapshot_with_viewports(
            &HashSet::from([7]),
            &Default::default(),
            &HashSet::from([selected]),
        );
        assert!(!presenter.bridge_delivery_is_pending(discarded, selected));
        owners[1].2.send_raster(0, 2, &[0; 16], false).unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        while pending(peer).is_none() {
            assert_eq!(
                owners[1]
                    .0
                    .query_track(&owners[1].1)
                    .unwrap()
                    .terminal_loss_code,
                None
            );
            assert!(
                Instant::now() < end,
                "recovery cut retired the live peer channel"
            );
            thread::sleep(Duration::from_millis(1));
        }
        let (retired, _, channel) = owners.remove(0);
        channel.close().unwrap();
        retired.close().unwrap();
        // GOODBYE's response precedes asynchronous transport/session retirement.
        // Observe that retirement before checking the queued event's authority.
        let end = Instant::now() + Duration::from_secs(2);
        while lock(&presenter.state)
            .sessions
            .get(&first)
            .is_some_and(|session| !session.closed)
        {
            assert!(Instant::now() < end, "closed owner was not retired");
            thread::sleep(Duration::from_millis(1));
        }
        let stale = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(stale.source.producer, first);
        assert!(!presenter.bridge_delivery_is_pending(stale.delivery_id, stale.source));
        let current = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(current.source, selected);
        assert_ne!(current.delivery_id, discarded);
        assert!(presenter.bridge_delivery_is_pending(current.delivery_id, current.source));
        assert!(!presenter.complete_bridge_delivery(current.delivery_id, true));
        assert!(!presenter.bridge_delivery_is_pending(current.delivery_id, current.source));
        let (owner, track, channel) = owners.pop().unwrap();
        assert_eq!(owner.query_track(&track).unwrap().last_media_id, 2);
        channel.send_raster(0, 3, &[255; 16], false).unwrap();
        let next = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(next.source, selected);
        assert!(presenter.bridge_delivery_is_pending(next.delivery_id, next.source));
        assert!(!presenter.complete_bridge_delivery(next.delivery_id, true));
        assert_eq!(owner.query_track(&track).unwrap().last_media_id, 3);
        assert_eq!(owner.query_track(&track).unwrap().terminal_loss_code, None);
        channel.close().unwrap();
        owner.close().unwrap();
    }

    #[test]
    fn a_delivery_the_bridge_failed_returns_the_allowance_it_held() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(raster(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&track).unwrap();

        let frames = 4;
        let (written, writes) = mpsc::sync_channel(0);
        let writer = thread::spawn(move || {
            for frame in 1..=frames {
                if channel
                    .send_raster(0, frame, &[0, 0, 0, 255].repeat(4), false)
                    .is_err()
                    || written.send(frame).is_err()
                {
                    return;
                }
            }
        });

        for frame in 1..=frames {
            assert_eq!(
                writes.recv_timeout(Duration::from_secs(10)).ok(),
                Some(frame),
                "frame {frame} never left the producer, so a failed delivery kept its allowance"
            );
            let event = received.recv_timeout(Duration::from_secs(10)).unwrap();
            presenter.complete_bridge_delivery(event.delivery_id, false);
        }
        writer.join().unwrap();
        client.close().unwrap();
    }

    #[test]
    fn clean_goodbye_retires_held_raster_transports_without_touching_same_id_peer() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("goodbye.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let mut owners = Vec::new();
        for _ in 0..2 {
            let secret = presenter.issue_pane_capability(7).unwrap();
            let mut owner =
                crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
            let context = owner.info().root_context_id;
            owner
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let track = owner
                .create_track(raster(context, 9, 11), &RequestMetadata::default())
                .unwrap();
            let channel = owner.open_track_channel(&track).unwrap();
            channel.send_raster(0, 1, &[255; 16], false).unwrap();
            let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
            owners.push((owner, track, channel));
        }
        let (retired, _, held_channel) = owners.remove(0);
        retired.close().unwrap();
        wait_for_connection_count(&presenter, 2);
        assert!(held_channel.send_raster(0, 2, &[0; 16], false).is_err());
        let (peer, track, held_peer_channel) = owners.pop().unwrap();
        assert_eq!(peer.query_track(&track).unwrap().last_media_id, 1);
        assert_eq!(peer.query_track(&track).unwrap().terminal_loss_code, None);
        held_peer_channel
            .send_raster(0, 2, &[0; 16], false)
            .unwrap();
        let next = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(next.source.producer, peer.info().session_id);
        assert!(!presenter.complete_bridge_delivery(next.delivery_id, true));
        assert_eq!(peer.query_track(&track).unwrap().last_media_id, 2);
        peer.close().unwrap();
        wait_for_connection_count(&presenter, 0);
        drop(held_channel);
        drop(held_peer_channel);
    }

    #[test]
    fn clean_goodbye_retains_only_anchored_static_content() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let session = client.info().session_id;
        let context = client.info().root_context_id;
        let surface = client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(raster(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&track).unwrap();
        channel
            .send_raster(0, 1, &[0, 0, 0, 255].repeat(4), false)
            .unwrap();
        let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));

        let marker = client.anchor_marker(context, 13).unwrap();
        presenter.observe_marker(7, &marker[2..marker.len() - 2], 2, 3, false);
        client
            .create_node(
                &SceneNode {
                    owning_context_id: context,
                    node_id: 17,
                    surface_context_id: surface.context_id(),
                    surface_id: surface.id(),
                    geometry: vec![
                        (0, Value::Unsigned(2)),
                        (1, Value::Unsigned(0)),
                        (2, Value::Unsigned(0)),
                        (3, Value::Unsigned(2_u64 << 32)),
                        (4, Value::Unsigned(2_u64 << 32)),
                        (5, Value::Unsigned(1)),
                        (6, Value::Unsigned(context)),
                        (7, Value::Unsigned(13)),
                    ],
                    fit: Fit::Contain,
                    linear_sampling: true,
                    z_index: 0,
                    visible: true,
                    opacity: u16::MAX,
                    clip: None,
                },
                &RequestMetadata::default(),
            )
            .unwrap();
        client
            .create_node(
                &SceneNode {
                    owning_context_id: context,
                    node_id: 18,
                    surface_context_id: surface.context_id(),
                    surface_id: surface.id(),
                    geometry: vec![
                        (0, Value::Unsigned(1)),
                        (1, Value::Unsigned(0)),
                        (2, Value::Unsigned(0)),
                        (3, Value::Unsigned(80_u64 << 32)),
                        (4, Value::Unsigned(24_u64 << 32)),
                        (5, Value::Unsigned(1)),
                    ],
                    fit: Fit::Contain,
                    linear_sampling: true,
                    z_index: 1,
                    visible: true,
                    opacity: u16::MAX,
                    clip: None,
                },
                &RequestMetadata::default(),
            )
            .unwrap();

        presenter.set_alternate_screen(7, true);
        let alternate = presenter.projection_snapshot(&HashSet::from([7]));
        assert_eq!(alternate.nodes.len(), 1);
        assert_eq!(alternate.nodes[0].config.node.node_id, 18);
        assert_eq!(alternate.nodes[0].config.node.anchor_id, None);
        presenter.set_alternate_screen(7, false);
        assert_eq!(
            presenter
                .projection_snapshot(&HashSet::from([7]))
                .nodes
                .len(),
            2
        );
        client
            .delete_node(context, 18, &RequestMetadata::default())
            .unwrap();
        client.close().unwrap();

        let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
        assert_eq!(snapshot.surfaces.len(), 1);
        assert_eq!(snapshot.sources.len(), 1);
        assert_eq!(snapshot.nodes.len(), 1);
        assert_eq!(snapshot.sources[0].key.producer, session);
        assert!(snapshot.sources[0].retained_raster.is_some());
        assert_eq!(snapshot.nodes[0].config.node.anchor_id, Some(13));

        let scrolled = presenter
            .projection_snapshot_with_viewports(&HashSet::from([7]), &HashMap::from([(7, 4)]));
        assert_eq!(
            scrolled.nodes[0].config.node.y,
            6_i64 << 32,
            "revealing four scrollback rows must push an anchor at row two down to row six"
        );

        presenter.set_alternate_screen(7, true);
        assert!(
            presenter
                .projection_snapshot(&HashSet::from([7]))
                .nodes
                .is_empty(),
            "primary-screen images must be hidden behind an alternate-screen application"
        );
        presenter.set_alternate_screen(7, false);
        assert_eq!(
            presenter
                .projection_snapshot(&HashSet::from([7]))
                .nodes
                .len(),
            1,
            "leaving the alternate screen must reveal the retained primary-screen image"
        );
    }

    #[test]
    fn two_owners_reusing_local_ids_capture_only_their_own_pixels() {
        // Both producers use the identical context, surface, track, and node numbers. Capture is
        // addressed by pane, so anything keyed on the local numbers alone would hand one owner the
        // other's screen — the failure this test exists to make impossible.
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(8);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        presenter.update_metrics(8, 80, 24, (8, 16));

        let mut clients = Vec::new();
        for (pane, fill) in [(7_u64, 0x11_u8), (8, 0x22)] {
            let secret = presenter.issue_pane_capability(pane).unwrap();
            let mut client =
                crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
            let context = client.info().root_context_id;
            let surface = client
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            let track = client
                .create_track(raster(context, 9, 11), &RequestMetadata::default())
                .unwrap();
            let channel = client.open_track_channel(&track).unwrap();
            client
                .create_node(
                    &SceneNode {
                        owning_context_id: context,
                        node_id: 21,
                        surface_context_id: surface.context_id(),
                        surface_id: surface.id(),
                        geometry: vec![
                            (0, Value::Unsigned(1)),
                            (1, Value::Unsigned(0)),
                            (2, Value::Unsigned(0)),
                            (3, Value::Unsigned(80_u64 << 32)),
                            (4, Value::Unsigned(24_u64 << 32)),
                            (5, Value::Unsigned(1)),
                        ],
                        fit: Fit::Contain,
                        linear_sampling: true,
                        z_index: 0,
                        visible: true,
                        opacity: u16::MAX,
                        clip: None,
                    },
                    &RequestMetadata::default(),
                )
                .unwrap();
            channel.send_raster(1, 1, &[fill; 16], false).unwrap();
            let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));
            clients.push((client, channel));
        }

        for (pane, fill) in [(7_u64, 0x11_u8), (8, 0x22)] {
            let captured = presenter.capture_pane(pane, 0);
            let layers = &captured.layers;
            assert_eq!(
                layers.len(),
                1,
                "pane {pane} captured the wrong layer count"
            );
            let CaptureContent::Raster(raster) = &layers[0].content else {
                panic!("pane {pane} captured a non-raster layer");
            };
            assert!(
                raster.pixels.iter().all(|byte| *byte == fill),
                "pane {pane} captured another owner's pixels"
            );
            let projected = presenter.projection_snapshot(&HashSet::from([pane]));
            let backing = &projected.sources[0]
                .retained_raster
                .as_ref()
                .unwrap()
                .pixels;
            assert_eq!(backing.len(), 16);
            assert!(
                Arc::ptr_eq(backing, &raster.pixels),
                "capture duplicated the retained canvas"
            );
            assert_eq!(layers[0].width, 80_i64 << 32);
            assert_eq!(layers[0].height, 24_i64 << 32);
        }

        // Capture is observe-class: after reading both panes, each owner's retained canvas and its
        // projection must be exactly where they were.
        for (pane, fill) in [(7_u64, 0x11_u8), (8, 0x22)] {
            let snapshot = presenter.projection_snapshot(&HashSet::from([pane]));
            let retained = snapshot.sources[0]
                .retained_raster
                .as_ref()
                .expect("capture consumed a retained canvas");
            assert!(retained.pixels.iter().all(|byte| *byte == fill));
        }

        // And a pane nobody is producing into captures nothing rather than someone else's screen.
        let empty = presenter.capture_pane(9, 0);
        assert!(empty.layers.is_empty() && empty.skipped.is_empty());
    }

    #[test]
    fn exhausted_scene_revision_preserves_both_owners_nodes() {
        let presenter = VirtualVivid::start_eventless(
            super::super::SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        let connect = |pane| {
            presenter.update_metrics(pane, 80, 24, (8, 16));
            let secret = presenter.issue_pane_capability(pane).unwrap();
            let mut client =
                crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
            let context = client.info().root_context_id;
            let surface = client
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            client
                .place_terminal_surface(&surface, 21, 0, 0, 1 << 32, 1 << 32, 1)
                .unwrap();
            let key = NodeKey {
                session: client.info().session_id,
                context,
                node: 21,
            };
            (client, key)
        };
        let (mut first, first_key) = connect(11);
        let (mut peer, peer_key) = connect(12);
        let end = SceneRevision::new(u64::MAX);
        first.info.scene_revision = end;
        lock(&presenter.state)
            .sessions
            .get_mut(&first_key.session)
            .unwrap()
            .scene_revision = end;
        let error = first
            .delete_node(
                first_key.context,
                first_key.node,
                &RequestMetadata::default(),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("scene revision exhausted"),
            "{error}"
        );
        {
            let state = lock(&presenter.state);
            assert!(state.nodes.contains_key(&first_key));
            assert!(state.nodes.contains_key(&peer_key));
        }
        peer.delete_node(peer_key.context, peer_key.node, &RequestMetadata::default())
            .unwrap();
        let state = lock(&presenter.state);
        assert!(state.nodes.contains_key(&first_key));
        assert!(!state.nodes.contains_key(&peer_key));
    }

    #[test]
    fn a_hidden_node_is_left_out_of_a_capture() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        let surface = client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let track = client
            .create_track(raster(context, 9, 11), &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&track).unwrap();
        client
            .create_node(
                &SceneNode {
                    owning_context_id: context,
                    node_id: 21,
                    surface_context_id: surface.context_id(),
                    surface_id: surface.id(),
                    geometry: vec![
                        (0, Value::Unsigned(1)),
                        (1, Value::Unsigned(0)),
                        (2, Value::Unsigned(0)),
                        (3, Value::Unsigned(80_u64 << 32)),
                        (4, Value::Unsigned(24_u64 << 32)),
                        (5, Value::Unsigned(1)),
                    ],
                    fit: Fit::Contain,
                    linear_sampling: true,
                    z_index: 0,
                    visible: false,
                    opacity: u16::MAX,
                    clip: None,
                },
                &RequestMetadata::default(),
            )
            .unwrap();
        channel.send_raster(1, 1, &[0xab; 16], false).unwrap();
        let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(event.delivery_id, true));

        let captured = presenter.capture_pane(7, 0);
        assert!(
            captured.layers.is_empty(),
            "a node the producer marked invisible must not appear in a capture"
        );
        assert_eq!(
            captured.skipped.first().map(|entry| entry.reason),
            Some(SkipReason::NodeHidden),
            "and the capture must say why it composed nothing"
        );
    }

    #[test]
    fn retained_raster_composes_vvpaint_style_deltas_into_latest_canvas() {
        let directory = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
            Some(events),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();
        let context = client.info().root_context_id;
        client
            .create_surface(surface(context, 9), &RequestMetadata::default())
            .unwrap();
        let mut configuration = raster(context, 9, 11);
        let KindConfiguration::Raster(raster) = &mut configuration.kind else {
            unreachable!()
        };
        raster.delta_enabled = true;
        raster.maximum_delta_operations = 4;
        let track = client
            .create_track(configuration, &RequestMetadata::default())
            .unwrap();
        let channel = client.open_track_channel(&track).unwrap();

        let blank = [0xff_u8; 16];
        channel.send_raster(1, 1, &blank, false).unwrap();
        let full = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(full.delivery_id, true));

        let stroke = [0x10, 0x20, 0x30, 0xff];
        channel
            .send_raster_delta(
                1,
                2,
                1,
                16_000,
                16_000,
                &[media::RasterDeltaOperation::Overwrite {
                    x: 1,
                    y: 0,
                    width: 1,
                    height: 1,
                    rgba: &stroke,
                }],
                false,
            )
            .unwrap();
        let delta = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!presenter.complete_bridge_delivery(delta.delivery_id, true));

        let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
        let retained = snapshot.sources[0]
            .retained_raster
            .as_ref()
            .expect("delta-capable raster did not retain a composed canvas");
        assert_eq!(retained.epoch, 1);
        assert_eq!(retained.frame_id, 2);
        let mut expected = blank;
        expected[4..8].copy_from_slice(&stroke);
        assert_eq!(&*retained.pixels, expected);
        assert!(snapshot.sources[0].retained.is_none());

        client.close().unwrap();
    }

    #[test]
    fn lost_resume_welcome_replays_without_old_keys_and_preserves_other_owner() {
        use vivid_protocol::wire::{Connection, Endpoint, encode_preface};
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("retry.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        let mut clients = Vec::new();
        for owner in [41, 42] {
            presenter.update_metrics(owner, 80, 24, (8, 16));
            let mut config = producer(presenter.endpoint(), &"11".repeat(32));
            let mut profiles = config.required_profiles.clone();
            profiles.extend(config.optional_profiles.clone());
            profiles.sort();
            let (definition, mut activation) = SessionLeaseBuilder::new(owner, 9)
                .permitted_profiles(profiles)
                .contract(ResourceContract::new(
                    [u64::MAX / 4; vivid_protocol::resource::RESOURCE_COUNT],
                ))
                .cleanup_policy(CleanupPolicy::SuspendOnUncleanLoss)
                .disconnect_grace_us(5_000_000)
                .build()
                .unwrap();
            presenter.issue_lease(owner, definition).unwrap();
            config.authentication = ProducerAuthentication::lease_activation_bytes(
                owner,
                9,
                activation.take().unwrap(),
            )
            .unwrap();
            let mut client = crate::Session::connect(config).unwrap();
            client
                .create_surface(surface(owner, 9), &RequestMetadata::default())
                .unwrap();
            client
                .create_track(raster(owner, 9, 11), &RequestMetadata::default())
                .unwrap();
            clients.push(client);
        }
        let first = clients.remove(0);
        let second = clients.remove(0);
        let session_id = first.info().session_id;
        let other_id = second.info().session_id;
        if let crate::session::ControlPlane::Live { writer, .. } = &first.control {
            writer.shutdown().unwrap();
        }
        drop(first);
        let wait = |predicate: &dyn Fn(&State) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if predicate(&lock(&presenter.state)) {
                    break;
                }
                assert!(Instant::now() < deadline, "presenter transition timed out");
                thread::sleep(Duration::from_millis(1));
            }
        };
        wait(&|state| {
            state
                .leases
                .get(&LeaseKey::host(41, 9))
                .is_some_and(|lease| lease.machine.state() == LeaseState::Suspended)
        });
        let prior = Secret32::new(
            *lock(&presenter.state).leases[&LeaseKey::host(41, 9)]
                .resume_key
                .as_ref()
                .unwrap()
                .expose(),
        );
        let config = producer(presenter.endpoint(), &"11".repeat(32));
        let mut hello = Hello {
            producer_name: config.producer_name,
            producer_version: config.producer_version,
            required_profiles: config.required_profiles,
            optional_profiles: config.optional_profiles,
            maximum_control_body: vivid_protocol::CONTROL_MAX_RECORD_BODY,
            client_nonce: [0x71; 32],
            target_profile: config.target_profile,
            authentication: HelloAuthentication::Resume {
                context_id: 41,
                lease_id: 9,
                session_id,
                resume_generation: 0,
                attempt_id: [0x72; 16],
                proof: [0; 32],
            },
            extensions: vec![],
        };
        let preface = encode_preface(
            ConnectionKind::Control,
            vivid_protocol::CONTROL_MAX_RECORD_BODY,
        );
        hello
            .authenticate_resume(
                &vivid_protocol::auth::ResumeKey::new(*prior.expose()),
                &preface,
            )
            .unwrap();
        let body = hello.encode(1).unwrap();
        let endpoint = Endpoint::parse(&presenter.endpoint()).unwrap();
        let connect = || {
            let mut connection = Connection::open(&endpoint, ConnectionKind::Control).unwrap();
            connection
                .write_record(messages::HELLO, 0, 0, &body)
                .unwrap();
            connection
        };
        let lost = connect();
        wait(&|state| {
            state.leases[&LeaseKey::host(41, 9)]
                .machine
                .resume_generation()
                == ResumeGeneration::ONE
        });
        // Close without reading WELCOME: the response never reaches the producer handshake.
        lost.writer().shutdown().unwrap();
        drop(lost);
        wait(&|state| state.sessions[&session_id].closed);
        {
            let state = lock(&presenter.state);
            assert!(
                state.leases[&LeaseKey::host(41, 9)].resume_key.is_none(),
                "old resume key must be erased"
            );
            assert_eq!(
                state.leases[&LeaseKey::host(41, 9)].machine.state(),
                LeaseState::Active
            );
            assert!(!state.sessions[&other_id].closed);
        }
        // A changed proof is not an exact retry, even with the same identity and nonce.
        let mut altered = Hello::decode(&body).unwrap().1;
        if let HelloAuthentication::Resume { proof, .. } = &mut altered.authentication {
            proof[0] ^= 1;
        }
        let mut wrong = Connection::open(&endpoint, ConnectionKind::Control).unwrap();
        wrong
            .write_record(messages::HELLO, 0, 0, &altered.encode(1).unwrap())
            .unwrap();
        assert!(wrong.read_record().is_err());
        let mut replay = connect();
        let welcome = replay.read_record().unwrap();
        assert_eq!(welcome.record_type, messages::WELCOME);
        assert_eq!(
            Welcome::decode(&welcome.body).unwrap().1.resume_generation,
            1
        );
        let mut competing = connect();
        assert!(
            competing.read_record().is_err(),
            "a live replacement excludes another retry"
        );
        replay.writer().shutdown().unwrap();
        drop(replay);
        wait(&|state| state.sessions[&session_id].closed);
        let mut repeated = connect();
        assert_eq!(repeated.read_record().unwrap().body, welcome.body);
        repeated
            .write_record(messages::PING, 0, 0, &messages::empty(2))
            .unwrap();
        assert_eq!(repeated.read_record().unwrap().record_type, messages::PONG);
        assert!(
            lock(&presenter.state).leases[&LeaseKey::host(41, 9)]
                .retry
                .is_none()
        );
        repeated.writer().shutdown().unwrap();
        drop(repeated);
        wait(&|state| {
            state.leases[&LeaseKey::host(41, 9)].machine.state() == LeaseState::Suspended
        });
        let mut stale = connect();
        let rejection = stale.read_record().unwrap();
        assert_eq!(rejection.record_type, messages::ERROR);
        // Expire only the resumed owner's suspension, without a wall-clock grace sleep.
        let deadline = Instant::now();
        lock(&presenter.state)
            .leases
            .get_mut(&LeaseKey::host(41, 9))
            .unwrap()
            .grace_deadline = Some(deadline);
        spawn_lease_expiry(
            presenter.state.clone(),
            LeaseKey::host(41, 9),
            session_id,
            1,
            deadline,
        );
        wait(&|state| !state.sessions.contains_key(&session_id));
        let state = lock(&presenter.state);
        assert!(state.surfaces.contains_key(&SurfaceKey {
            session: other_id,
            context: 42,
            surface: 9
        }));
        assert!(state.tracks.contains_key(&TrackKey {
            surface: SurfaceKey {
                session: other_id,
                context: 42,
                surface: 9
            },
            track: 11
        }));
        assert!(!state.sessions[&other_id].closed);
        drop(state);
        second.close().unwrap();
    }

    #[test]
    fn reused_numeric_identities_are_isolated_by_session_and_pane() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        presenter.update_metrics(8, 80, 24, (8, 16));
        let first_secret = presenter.issue_pane_capability(7).unwrap();
        let second_secret = presenter.issue_pane_capability(8).unwrap();
        let mut first =
            crate::Session::connect(producer(presenter.endpoint(), &first_secret)).unwrap();
        let mut second =
            crate::Session::connect(producer(presenter.endpoint(), &second_secret)).unwrap();
        for client in [&mut first, &mut second] {
            let context = client.info().root_context_id;
            client
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            client
                .create_track(raster(context, 9, 11), &RequestMetadata::default())
                .unwrap();
        }
        presenter.revoke_pane(7);
        let snapshot = presenter.projection_snapshot(&HashSet::from([8]));
        assert_eq!(snapshot.sources.len(), 1);
        assert_eq!(snapshot.sources[0].key.producer, second.info().session_id);
        assert_eq!(
            snapshot.sources[0].key.context,
            second.info().root_context_id
        );
        assert_eq!(snapshot.sources[0].key.surface, 9);
        assert_eq!(snapshot.sources[0].key.track, 11);
        second.close().unwrap();
    }

    #[test]
    fn reused_numeric_identities_are_isolated_across_exact_lease_revocation() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        let profiles = vec![
            crate::CORE_CONTROL.into(),
            crate::LIVE_MEDIA.into(),
            crate::OBSERVABILITY.into(),
            crate::TERMINAL_SURFACE.into(),
            crate::TIMED_MEDIA.into(),
        ];
        let contract =
            ResourceContract::new([u64::MAX / 4; vivid_protocol::resource::RESOURCE_COUNT]);
        let mut clients = Vec::new();
        let mut retry_secret = None;
        for context in [41_u64, 42] {
            presenter.update_metrics(context, 80, 24, (8, 16));
            let (definition, mut activation) = SessionLeaseBuilder::new(context, 9)
                .permitted_profiles(profiles.clone())
                .contract(contract.clone())
                .build()
                .unwrap();
            presenter.issue_lease(context, definition).unwrap();
            let secret = activation.take().unwrap();
            if context == 41 {
                retry_secret = Some(Secret32::new(*secret.expose()));
            }
            let mut config = producer(presenter.endpoint(), &"11".repeat(32));
            config.authentication =
                ProducerAuthentication::lease_activation_bytes(context, 9, secret).unwrap();
            clients.push(crate::Session::connect(config).unwrap());
        }

        let mut retry = producer(presenter.endpoint(), &"11".repeat(32));
        retry.authentication = ProducerAuthentication::lease_activation_bytes(
            41,
            9,
            retry_secret.expect("first secret was retained only for a replay check"),
        )
        .unwrap();
        assert!(
            crate::Session::connect(retry).is_err(),
            "a lease activation secret is one-use"
        );

        for (pane, client) in [41_u64, 42].into_iter().zip(clients.iter_mut()) {
            let context = client.info().root_context_id;
            let surface = client
                .create_surface(surface(context, 9), &RequestMetadata::default())
                .unwrap();
            client
                .create_track(raster(context, 9, 11), &RequestMetadata::default())
                .unwrap();
            let marker = client.anchor_marker(context, 13).unwrap();
            presenter.observe_marker(pane, &marker[2..marker.len() - 2], 2, 3, false);
            client
                .create_node(
                    &SceneNode {
                        owning_context_id: context,
                        node_id: 17,
                        surface_context_id: surface.context_id(),
                        surface_id: surface.id(),
                        geometry: vec![
                            (0, Value::Unsigned(2)),
                            (1, Value::Unsigned(0)),
                            (2, Value::Unsigned(0)),
                            (3, Value::Unsigned(2_u64 << 32)),
                            (4, Value::Unsigned(2_u64 << 32)),
                            (5, Value::Unsigned(1)),
                            (6, Value::Unsigned(context)),
                            (7, Value::Unsigned(13)),
                        ],
                        fit: Fit::Contain,
                        linear_sampling: true,
                        z_index: 0,
                        visible: true,
                        opacity: u16::MAX,
                        clip: None,
                    },
                    &RequestMetadata::default(),
                )
                .unwrap();
        }

        let before = presenter.projection_snapshot(&HashSet::from([41, 42]));
        assert_eq!(before.sources.len(), 2);
        assert_eq!(before.nodes.len(), 2);
        presenter.revoke_lease(41, 9).unwrap();
        let after = presenter.projection_snapshot(&HashSet::from([41, 42]));
        assert_eq!(after.sources.len(), 1);
        assert_eq!(after.nodes.len(), 1);
        assert_eq!(after.sources[0].key.producer, clients[1].info().session_id);
        assert_eq!(after.sources[0].key.surface, 9);
        assert_eq!(after.sources[0].key.track, 11);
        assert_eq!(after.nodes[0].config.node.node_id, 17);

        let survivor_context = clients[1].info().root_context_id;
        clients[1]
            .create_surface(surface(survivor_context, 10), &RequestMetadata::default())
            .unwrap();
        clients[1]
            .create_track(
                raster(survivor_context, 10, 12),
                &RequestMetadata::default(),
            )
            .unwrap();
        let final_snapshot = presenter.projection_snapshot(&HashSet::from([42]));
        assert_eq!(final_snapshot.sources.len(), 2);
        assert!(
            final_snapshot
                .sources
                .iter()
                .all(|source| { source.key.producer == clients[1].info().session_id })
        );
        clients.swap_remove(1).close().unwrap();
    }

    #[test]
    fn pane_resize_emits_an_sdk_compatible_flat_target_change() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut client = crate::Session::connect(producer(presenter.endpoint(), &secret)).unwrap();

        presenter.update_metrics(7, 100, 40, (9, 18));
        let deadline = Instant::now() + Duration::from_secs(1);
        let payload = loop {
            if let Some(crate::SessionEvent::TargetChanged(payload)) = client.take_event().unwrap()
            {
                break payload;
            }
            assert!(
                Instant::now() < deadline,
                "virtual presenter did not deliver TARGET_CHANGED"
            );
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(
            payload.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            (0..=10).collect::<Vec<_>>(),
            "the target descriptor must be flat in the event payload"
        );
        assert_eq!(
            client.apply_target_changed(&payload).unwrap(),
            TargetGeneration::new(2)
        );
        assert_eq!(client.info().target_descriptor[3].1.as_u64(), Some(40));
        client.close().unwrap();
    }

    #[test]
    fn wrong_and_revoked_pane_secrets_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let presenter = VirtualVivid::start(
            TestSocketListener::bind(directory.path().join("vivid.sock")).unwrap(),
            MediaConfig::default(),
        )
        .unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let revoked = presenter.issue_pane_capability(7).unwrap();
        presenter.revoke_pane(7);
        assert!(crate::Session::connect(producer(presenter.endpoint(), &revoked)).is_err());

        presenter.update_metrics(7, 80, 24, (8, 16));
        let valid = presenter.issue_pane_capability(7).unwrap();
        let mut wrong = valid.into_bytes();
        wrong[0] = if wrong[0] == b'0' { b'1' } else { b'0' };
        let wrong = String::from_utf8(wrong).unwrap();
        assert!(crate::Session::connect(producer(presenter.endpoint(), &wrong)).is_err());
    }
}

#[cfg(test)]
mod media_event_tests {
    use super::*;
    use crate::presenter::SocketListener;

    fn idle_source() -> SourceKey {
        BridgeSourceKey {
            producer: 1,
            context: 1,
            surface: 1,
            track: 1,
        }
    }

    /// Pull mode is what a language binding uses, so the two behaviours that matter are: the wait
    /// returns on its own deadline when nothing arrives, and a queued event is delivered the
    /// moment one exists.
    #[test]
    fn wait_media_event_parks_until_the_deadline_and_delivers_when_queued() {
        use std::time::Instant;

        let presenter = VirtualVivid::start(
            SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
            MediaConfig::default(),
        )
        .unwrap();

        let started = Instant::now();
        assert!(
            presenter
                .wait_media_event(Duration::from_millis(80))
                .unwrap()
                .is_none()
        );
        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "the wait returned early, which makes an event loop a spin"
        );

        let sender = lock(&presenter.state).events.clone().unwrap();
        let event = MediaEvent {
            delivery_id: 1,
            source: idle_source(),
            record_type: 0x8000,
            recovered_keyframe: None,
            body: vec![1, 2, 3],
        };
        sender.try_send(event).unwrap();
        let started = Instant::now();
        let received = presenter
            .wait_media_event(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(received.delivery_id, 1);
        assert_eq!(received.body, vec![1, 2, 3]);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the waiter slept through a queued event"
        );
    }

    /// Push mode keeps events for the caller's receiver and says so, rather than silently
    /// splitting the stream between two consumers.
    #[test]
    fn wait_media_event_is_unavailable_in_push_mode() {
        let (sender, receiver) = mpsc::sync_channel(4);
        let presenter = VirtualVivid::start_with_events(
            SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
            MediaConfig::default(),
            Some(sender),
        )
        .unwrap();
        assert!(
            presenter
                .wait_media_event(Duration::from_millis(50))
                .is_err()
        );
        drop(receiver);
    }
}
