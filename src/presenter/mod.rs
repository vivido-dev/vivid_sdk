//! Terminating Vivid 1.5 presenter.
//!
//! The other half of this crate. A producer opens sessions, surfaces, tracks, and channels; a
//! presenter accepts them, authenticates each principal, issues flow, and holds the retained scene.
//! The two share `vivid_protocol` and nothing else, which is why they can live together here
//! without either depending on the other.
//!
//! This module is namespaced rather than re-exported into the crate root, unlike every other
//! module: a presenter's `SceneNode` is its own projection of a node and is a different type from
//! the producer's [`crate::SceneNode`]. Flattening the two roles into one namespace would make that
//! collision look like an accident rather than the wire model.
//!
//! Products supply the accepted-connection listener; the module owns only protocol state.

mod config;
mod listener;
pub(crate) mod overlay_host;
mod overlay_relay;
pub(crate) mod resource;
mod service;
mod socket;
mod transport;
mod vector_retention;
pub use overlay_relay::{OverlayHostRequest, OverlayLayout};

#[cfg(any(feature = "vector-video", feature = "vector-audio"))]
#[doc(inline)]
pub use crate::resource_budget::{ResourceBudget, ResourcePermit};
pub use config::{
    BridgeClipRect, BridgeHoldSnapshot, BridgeKeyframeRequest, BridgeMetrics, BridgeNode,
    BridgeOverlayWindow, BridgePlayRequest, BridgePositionSnapshot, BridgeSource,
    BridgeSourceDescriptor, BridgeSourceKey, BridgeSourceKind, BridgeSurface, BridgeSurfaceKey,
    DeliveryMetrics, DisplayMetrics, IpcMetrics, MediaConfig, MicrophoneRequest, PaneId,
    PaneMediaNodeStatus, PaneMediaStatus, PaneMediaSurfaceDescriptor, PaneMediaSurfaceStatus,
    PaneMediaTrackStatus, PresentationTarget, PresenterConfig, RelayMetrics, TerminalTarget,
};
pub use listener::{ConnectionCancel, PresenterListener, Transport};
pub use resource::{Binding, MediaResourceDescription, ResourceError, TrackFacts};
#[doc(inline)]
pub use service::BridgeRecoveryFence;
pub use service::DesktopInputTarget;
#[cfg(feature = "vector-render")]
#[doc(inline)]
pub use service::native_text::NativeTextHost;
#[cfg(feature = "vector-render")]
#[doc(inline)]
pub use service::native_vector::{
    MAX_VECTOR_TEXT_BYTES, NativePaneVisibility, NativeVectorHost, VectorDocumentEdit,
    VectorEditorState, VectorFrame, VectorImeEdit, VectorInputEvent, VectorInputResult,
    VectorInputTarget, VectorTextTarget,
};
#[cfg(all(feature = "testing", feature = "vector-video"))]
pub use service::native_video::TimedVideoMemory;
#[doc(inline)]
pub use service::overlay_actions::{
    OverlayActionRequest, OverlayActionRoute, OverlayActionWindow, OverlayInputEpoch,
    OverlayRelayInput,
};
#[doc(inline)]
pub use service::overlay_clipboard::OverlayClipboardWrite;
#[doc(inline)]
pub use service::overlay_presentations::{
    OverlayPresentationAttempt, OverlayPresentationCapture, OverlayPresentationReceipt,
    OverlayPresentationRoute,
};
pub use service::{
    AudioSourceConfig, BridgeFileDropBinding, BridgeFileDropOffer, BridgeProjection,
    CaptureContent, CaptureLayer, ClipRect, GatewayLeaseReady, KeyframeRequestOutcome, MediaEvent,
    NodeConfig, OuterMediaProjection, OverlayDocumentTarget, PaneCapture, PaneMediaSummary,
    PaneTrackSummary, PlayRequest, ProducerId, ProjectionSnapshot, RetainedRaster, SceneNode,
    SceneNodeConfig, SemanticDescriptor, SkipReason, SkippedSource, SnapshotOverlayWindow,
    SnapshotSource, SnapshotSurface, SourceDescriptor, SourceKey, VirtualVivid,
};
pub use socket::SocketListener;
pub use transport::{Reader, Writer};

/// Why a presenter asked its producer for a keyframe.
///
/// The reason travels in key 5 of `NEED_KEYFRAME`. A transport loss is distinguished from a decoder
/// error because only the former hands the replacement channel a fresh media epoch.
pub const KEYFRAME_REASON_INITIAL: u64 = 1;
pub const KEYFRAME_REASON_DECODER_ERROR: u64 = 2;
pub const KEYFRAME_REASON_TRANSPORT_LOSS: u64 = 5;
