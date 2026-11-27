//! Inner, independently authenticated file transfers for a terminating gateway.

// Rust guideline compliant 2026-10-07
use super::*;
use crate::presenter::ConnectionCancel;
use serde::{Deserialize, Serialize};
use vivid_protocol::file_drop as wire;
use vivid_protocol::file_drop::{FileDropGrant, FileDropState, FileDropStatus, FileResultCode};
use vivid_protocol::messages::{MessageError, PayloadMap};
use vivid_protocol::revision::{FileDropGrantGeneration, FileTransferGeneration};

/// Maximum source storage for one re-originated file.
const MAX_BYTES: u64 = 1024 * 1024;
/// Per-owner bounds reserve independent admission and terminal replay capacity for peers.
const MAX_BINDINGS: usize = 64;
const MAX_OUTCOMES: usize = 32;
/// One prior accepted grant can finish while a replacement accepts its first offer.
const MAX_LIVE_PER_OWNER: usize = 2;
/// The inner connection can choose a smaller receive size.
const MAX_RECORD: u32 = 64 * 1024;

/// A complete inner destination and its current grant, safe for gateway projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeFileDropBinding {
    /// Public instance identity changes when the terminating server restarts.
    pub presenter: [u8; 16],
    pub pane: u64,
    pub producer: u64,
    pub resume_generation: u64,
    pub context: u64,
    pub surface: u64,
    pub surface_generation: u64,
    pub producer_epoch: u64,
    pub grant_generation: u64,
    pub maximum_file_bytes: u64,
    /// Registry destination (shell cwd or desktop folder).
    pub destination: u64,
}

/// Presenter-local handle to one re-originated offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeFileDropOffer {
    presenter: PresenterInstanceId,
    producer: u64,
    id: u64,
}

#[derive(Default)]
pub(super) struct Drops {
    enabled: bool,
    next_grant: u64,
    next_offer: u64,
    bindings: HashMap<
        SurfaceKey,
        (
            wire::FileDropBinding,
            FileDropGrant,
            wire::FileDropBindingOperation,
        ),
    >,
    offers: HashMap<(u64, u64), Offer>,
}

struct Offer {
    tuple: wire::FileDropTuple,
    source: Option<Arc<[u8]>>,
    status: FileDropStatus,
    transfer: Option<Transfer>,
    idle: Duration,
    record_limit: u32,
    deadline: Instant,
}

struct Transfer {
    accepted: wire::AcceptFileDrop,
    maximum_body: u64,
    maximum_records: u64,
    sent_offset: u64,
    opened: bool,
    cancel: Option<ConnectionCancel>,
}

impl Offer {
    fn finish(&mut self, state: FileDropState, code: FileResultCode, name: String) {
        self.source = None;
        self.status.state = state;
        self.status.result = Some(code);
        self.status.final_name = name;
        self.deadline = Instant::now() + Duration::from_micros(wire::FILE_DROP_RESULT_RETENTION_US);
        if let Some(cancel) = self.transfer.as_mut().and_then(|x| x.cancel.take()) {
            cancel.cancel();
        }
    }
}

fn descriptor(
    state: &State,
    key: SurfaceKey,
    grant: FileDropGrant,
) -> Option<BridgeFileDropBinding> {
    let session = state.sessions.get(&key.session)?;
    if session.closed
        || !state.file_drops.enabled
        || grant.state != wire::FileDropBindingState::Enabled
    {
        return None;
    }
    Some(BridgeFileDropBinding {
        presenter: state.presenter.0,
        pane: session.pane,
        producer: key.session,
        resume_generation: session.resume_generation,
        context: key.context,
        surface: key.surface,
        surface_generation: grant.surface_generation.get(),
        producer_epoch: grant.producer_epoch.get(),
        grant_generation: grant.grant_generation.get(),
        maximum_file_bytes: grant.maximum_file_bytes,
        destination: grant.destination? as u64,
    })
}

impl VirtualVivid {
    /// Enables file-drop negotiation while a compatible terminating foreground is attached.
    pub fn enable_file_drop_relay(&self, enabled: bool) {
        let mut state = lock(&self.state);
        if state.file_drops.enabled == enabled {
            return;
        }
        if enabled {
            if !state.maintenance_started {
                if desktop_input::start_maintenance(self.state.clone(), self.shutdown.clone())
                    .is_err()
                {
                    return;
                }
                state.maintenance_started = true;
            }
            state.config.supported_profiles.extend([
                registry::FILE_DROP.to_owned(),
                registry::FILE_DROP_WITHDRAW.to_owned(),
            ]);
            state.config.supported_profiles.sort();
        } else {
            state
                .config
                .supported_profiles
                .retain(|p| p != registry::FILE_DROP && p != registry::FILE_DROP_WITHDRAW);
            for key in state
                .file_drops
                .bindings
                .keys()
                .copied()
                .collect::<Vec<_>>()
            {
                retire_surface(&mut state, key);
            }
        }
        state.file_drops.enabled = enabled;
        advance_projection(&mut state);
    }

    /// Lists currently granted inner destinations.
    pub fn file_drop_bindings(&self) -> Vec<BridgeFileDropBinding> {
        let state = lock(&self.state);
        let mut bindings = state
            .file_drops
            .bindings
            .iter()
            .filter_map(|(&key, (_, grant, _))| descriptor(&state, key, *grant))
            .collect::<Vec<_>>();
        bindings.sort_by_key(|b| (b.pane, b.producer, b.context, b.surface));
        bindings
    }

    /// Offers validated outer bytes to the exact current inner binding.
    ///
    /// # Errors
    ///
    /// Returns an error for a stale grant, unsafe basename, exceeded budget or disconnected owner.
    pub fn offer_file_drop(
        &self,
        binding: &BridgeFileDropBinding,
        suggested_name: &str,
        bytes: Vec<u8>,
    ) -> io::Result<BridgeFileDropOffer> {
        wire::validate_suggested_name(suggested_name)?;
        let mut state = lock(&self.state);
        expire(&mut state);
        let key = SurfaceKey {
            session: binding.producer,
            context: binding.context,
            surface: binding.surface,
        };
        let grant = state
            .file_drops
            .bindings
            .get(&key)
            .map(|entry| entry.1)
            .filter(|g| descriptor(&state, key, *g).as_ref() == Some(binding))
            .ok_or_else(|| invalid("file-drop binding is stale"))?;
        let mut owner_offers = state
            .file_drops
            .offers
            .iter()
            .filter(|((owner, _), _)| *owner == key.session);
        if bytes.len() as u64 > grant.maximum_file_bytes
            || owner_offers.clone().count() >= MAX_OUTCOMES
            || owner_offers
                .clone()
                .filter(|(_, o)| o.source.is_some())
                .count()
                >= MAX_LIVE_PER_OWNER
            || owner_offers.any(|(_, o)| {
                o.source.is_some() && o.tuple.grant_generation == grant.grant_generation
            })
        {
            return Err(io::Error::other("file-drop admission limit reached"));
        }
        let id = state
            .file_drops
            .next_offer
            .checked_add(1)
            .ok_or_else(|| invalid("drop id exhausted"))?;
        let tuple = wire::FileDropTuple {
            producer_epoch: grant.producer_epoch,
            grant_generation: grant.grant_generation,
            context_id: key.context,
            surface_id: key.surface,
            surface_generation: grant.surface_generation,
            drop_id: id,
        };
        let offer = wire::FileDropOffer {
            binding: tuple,
            suggested_name: suggested_name.to_owned(),
            declared_length: bytes.len() as u64,
        };
        let body = Envelope::new(0, offer.payload()?).encode()?;
        state.sessions[&key.session]
            .writer
            .write_record(messages::FILE_DROP_OFFER, id, &body)?;
        state.file_drops.next_offer = id;
        state.file_drops.offers.insert(
            (key.session, id),
            Offer {
                tuple,
                source: Some(bytes.into()),
                status: FileDropStatus {
                    drop_id: id,
                    state: FileDropState::Offered,
                    transfer_id: 0,
                    generation: FileTransferGeneration::ZERO,
                    committed_offset: 0,
                    result: None,
                    final_name: String::new(),
                },
                transfer: None,
                idle: Duration::from_micros(grant.idle_timeout_us),
                record_limit: grant.maximum_record_body,
                deadline: Instant::now() + Duration::from_micros(grant.acceptance_timeout_us),
            },
        );
        Ok(BridgeFileDropOffer {
            presenter: state.presenter,
            producer: key.session,
            id,
        })
    }

    /// Polls the inner outcome, including its final collision-resolved basename.
    ///
    /// # Errors
    ///
    /// Returns an error when the owner or cached result has expired.
    pub fn file_drop_result(
        &self,
        offer: &BridgeFileDropOffer,
    ) -> io::Result<Option<(FileResultCode, String)>> {
        let mut state = lock(&self.state);
        expire(&mut state);
        let entry = state
            .file_drops
            .offers
            .get(&(offer.producer, offer.id))
            .filter(|_| state.presenter == offer.presenter)
            .ok_or_else(|| invalid("file drop retired"))?;
        Ok(entry
            .status
            .result
            .map(|code| (code, entry.status.final_name.clone())))
    }

    /// Cancels an outstanding offer and interrupts its bulk connection.
    pub fn cancel_file_drop(&self, offer: &BridgeFileDropOffer) {
        let mut state = lock(&self.state);
        if state.presenter == offer.presenter {
            cancel(&mut state, (offer.producer, offer.id), 0);
        }
    }
}

fn cancel(state: &mut State, key: (u64, u64), reason: u64) {
    let Some(entry) = state.file_drops.offers.get_mut(&key) else {
        return;
    };
    if entry.status.result.is_some() {
        return;
    }
    entry.finish(
        FileDropState::Cancelled,
        FileResultCode::Cancelled,
        String::new(),
    );
    let cancellation = wire::CancelFileDrop {
        binding: entry.tuple,
        reason,
    };
    if let Some(session) = state.sessions.get(&key.0)
        && let Ok(payload) = cancellation.payload()
        && let Ok(body) = Envelope::new(0, payload).encode()
    {
        let _ = session
            .writer
            .write_record(messages::FILE_DROP_CANCELLED, key.1, &body);
    }
}

pub(super) fn retire_surface(state: &mut State, key: SurfaceKey) {
    if state.file_drops.bindings.remove(&key).is_none() {
        return;
    }
    let ids: Vec<_> = state
        .file_drops
        .offers
        .iter()
        .filter(|((owner, _), e)| {
            *owner == key.session
                && e.tuple.context_id == key.context
                && e.tuple.surface_id == key.surface
                && e.status.result.is_none()
        })
        .map(|(id, _)| *id)
        .collect();
    for id in ids {
        cancel(state, id, 2);
    }
    advance_projection(state);
}

pub(super) fn retire_session(state: &mut State, owner: u64) {
    let keys: Vec<_> = state
        .file_drops
        .bindings
        .keys()
        .copied()
        .filter(|k| k.session == owner)
        .collect();
    for key in keys {
        retire_surface(state, key);
    }
    state
        .file_drops
        .offers
        .retain(|(producer, _), _| *producer != owner);
}

pub(super) fn retire_target(state: &mut State, pane: PaneId) {
    let keys: Vec<_> = state
        .file_drops
        .bindings
        .keys()
        .copied()
        .filter(|k| {
            k.surface == 0
                && state
                    .sessions
                    .get(&k.session)
                    .is_some_and(|s| s.pane == pane)
        })
        .collect();
    for key in keys {
        retire_surface(state, key);
    }
}

pub(super) fn expire(state: &mut State) {
    let now = Instant::now();
    state
        .file_drops
        .offers
        .retain(|_, o| o.status.result.is_none() || o.deadline > now);
    let timed_out: Vec<_> = state
        .file_drops
        .offers
        .iter()
        .filter(|(_, e)| e.status.result.is_none() && e.deadline <= now)
        .map(|(key, _)| *key)
        .collect();
    for key in timed_out {
        cancel(state, key, 1);
    }
}

fn malformed(_: MessageError) -> ControlError {
    ControlError::bad("invalid file-drop payload")
}

fn set_binding(
    state: &mut State,
    owner: u64,
    request: wire::FileDropBinding,
    operation: wire::FileDropBindingOperation,
) -> Result<FileDropGrant, ControlError> {
    operation
        .validate(&request, request.surface_id)
        .map_err(malformed)?;
    require_root_context(state, owner, request.context_id)?;
    let key = SurfaceKey {
        session: owner,
        context: request.context_id,
        surface: request.surface_id,
    };
    if key.surface != 0
        && state
            .surfaces
            .get(&key)
            .is_none_or(|s| s.state.generation != request.surface_generation)
    {
        return Err(ControlError::missing(
            "file-drop surface is absent or stale",
        ));
    }
    if let Some((previous, result, previous_operation)) = state.file_drops.bindings.get(&key) {
        if request.producer_epoch < previous.producer_epoch {
            return Err(ControlError::state("stale file-drop producer epoch"));
        }
        if request.producer_epoch == previous.producer_epoch {
            return (previous == &request && *previous_operation == operation)
                .then_some(*result)
                .ok_or_else(|| ControlError::bad("file-drop epoch reused with different fields"));
        }
    } else if state
        .file_drops
        .bindings
        .keys()
        .filter(|k| k.session == owner)
        .count()
        >= MAX_BINDINGS
    {
        return Err(ControlError::state("file-drop binding capacity exhausted"));
    }
    let disabled = request.disabled();
    let pane = state.sessions[&owner].pane;
    let occupied = !disabled
        && key.surface == 0
        && state
            .file_drops
            .bindings
            .iter()
            .any(|(other, (_, grant, _))| {
                *other != key
                    && other.surface == 0
                    && grant.state == wire::FileDropBindingState::Enabled
                    && state
                        .sessions
                        .get(&other.session)
                        .is_some_and(|s| s.pane == pane)
            });
    let generation = if disabled {
        0
    } else {
        state
            .file_drops
            .next_grant
            .checked_add(1)
            .ok_or_else(|| ControlError::state("file-drop grant generation exhausted"))?
    };
    let grant = FileDropGrant {
        producer_epoch: request.producer_epoch,
        grant_generation: FileDropGrantGeneration::new(generation),
        context_id: key.context,
        surface_id: key.surface,
        surface_generation: request.surface_generation,
        state: if disabled {
            wire::FileDropBindingState::Disabled
        } else if occupied {
            wire::FileDropBindingState::Denied
        } else {
            wire::FileDropBindingState::Enabled
        },
        destination: request.destination,
        maximum_file_bytes: request.maximum_file_bytes.min(MAX_BYTES),
        maximum_pending_offers: request.maximum_pending_offers.min(1),
        maximum_active_transfers: request.maximum_active_transfers.min(1),
        maximum_record_body: request.maximum_record_body.min(MAX_RECORD),
        acceptance_timeout_us: request
            .acceptance_timeout_us
            .min(wire::DEFAULT_FILE_DROP_ACCEPTANCE_US),
        idle_timeout_us: request
            .idle_timeout_us
            .min(wire::DEFAULT_FILE_TRANSFER_IDLE_US),
        reason: u64::from(occupied),
    };
    if grant.state == wire::FileDropBindingState::Enabled
        || operation == wire::FileDropBindingOperation::Withdraw
    {
        // A focus change can replace the current destination. An accepted transfer continues
        // against its original complete tuple; only pending offers lose their authority.
        let pending: Vec<_> = state
            .file_drops
            .offers
            .iter()
            .filter(|((producer, _), offer)| {
                *producer == owner
                    && offer.tuple.context_id == key.context
                    && offer.tuple.surface_id == key.surface
                    && offer.status.state == FileDropState::Offered
            })
            .map(|(id, _)| *id)
            .collect();
        for id in pending {
            cancel(state, id, 2);
        }
    } else {
        retire_surface(state, key);
    }
    state.file_drops.next_grant = state.file_drops.next_grant.max(generation);
    state
        .file_drops
        .bindings
        .insert(key, (request, grant, operation));
    advance_projection(state);
    Ok(grant)
}

pub(super) fn control(
    state: &mut State,
    owner: u64,
    record: &Record,
    value: &Value,
) -> Result<(u16, u64, PayloadMap), ControlError> {
    if !state.sessions[&owner]
        .accepted_profiles
        .contains(registry::FILE_DROP)
    {
        return Err(ControlError {
            code: messages::ERROR_UNSUPPORTED_PROFILE,
            message: "file drop was not negotiated",
        });
    }
    expire(state);
    let id = record.object_id;
    match record.record_type {
        messages::SET_FILE_DROP_BINDING | messages::WITHDRAW_FILE_DROP_BINDING
            if state.file_drops.enabled =>
        {
            let operation = if record.record_type == messages::WITHDRAW_FILE_DROP_BINDING {
                if !state.sessions[&owner]
                    .accepted_profiles
                    .contains(registry::FILE_DROP_WITHDRAW)
                {
                    return Err(ControlError {
                        code: messages::ERROR_UNSUPPORTED_PROFILE,
                        message: "file-drop-withdraw-v1 was not negotiated",
                    });
                }
                wire::FileDropBindingOperation::Withdraw
            } else {
                wire::FileDropBindingOperation::Set
            };
            let request = wire::FileDropBinding::decode(id, value).map_err(malformed)?;
            Ok((
                messages::FILE_DROP_BOUND,
                id,
                set_binding(state, owner, request, operation)?.payload(),
            ))
        }
        messages::ACCEPT_FILE_DROP => {
            let req = wire::AcceptFileDrop::decode(id, value).map_err(malformed)?;
            let occupied = state
                .file_drops
                .offers
                .iter()
                .any(|((producer, drop_id), o)| {
                    *producer == owner && *drop_id != id && o.status.transfer_id == req.transfer_id
                });
            let offer = live_offer(state, owner, id)?;
            if offer.tuple != req.binding
                || req.maximum_record_body > offer.record_limit
                || occupied
            {
                return Err(ControlError::state(
                    "file-drop acceptance does not match grant or available transfer ID",
                ));
            }
            if let Some(transfer) = &offer.transfer {
                if transfer.accepted != req || offer.status.generation != req.transfer_generation {
                    return Err(ControlError::state("file-drop acceptance changed"));
                }
            } else {
                offer.transfer = Some(Transfer {
                    accepted: req,
                    maximum_body: req.initial_maximum_body_bytes,
                    maximum_records: req.initial_maximum_records,
                    sent_offset: 0,
                    opened: false,
                    cancel: None,
                });
                offer.status.transfer_id = req.transfer_id;
                offer.status.generation = req.transfer_generation;
                offer.status.state = FileDropState::Accepted;
                offer.deadline = Instant::now() + offer.idle;
            }
            Ok((
                messages::FILE_DROP_ACCEPTED,
                id,
                wire::FileDropAccepted {
                    drop_id: id,
                    transfer_id: req.transfer_id,
                    transfer_generation: req.transfer_generation,
                    open_timeout_us: offer.idle.as_micros() as u64,
                }
                .payload(),
            ))
        }
        messages::CANCEL_FILE_DROP => {
            let req =
                wire::CancelFileDrop::decode("CANCEL_FILE_DROP", id, value).map_err(malformed)?;
            let offer = state
                .file_drops
                .offers
                .get(&(owner, id))
                .filter(|o| o.tuple == req.binding)
                .ok_or_else(|| {
                    ControlError::state("file-drop cancellation does not match offer")
                })?;
            if offer.status.result.is_none() {
                cancel(state, (owner, id), req.reason);
            }
            Ok((messages::OK, id, Vec::new()))
        }
        messages::QUERY_FILE_DROP => {
            wire::QueryFileDrop::decode(id, value).map_err(malformed)?;
            let offer = state
                .file_drops
                .offers
                .get(&(owner, id))
                .ok_or_else(|| ControlError::missing("file drop is absent"))?;
            Ok((
                messages::FILE_DROP_STATUS,
                id,
                offer.status.payload().map_err(malformed)?,
            ))
        }
        messages::ADVANCE_FILE_TRANSFER => {
            let req = wire::AdvanceFileTransfer::decode(id, value).map_err(malformed)?;
            let offer = state
                .file_drops
                .offers
                .get_mut(&(owner, req.drop_id))
                .ok_or_else(|| ControlError::missing("file drop is absent"))?;
            if offer.tuple.context_id != req.context_id
                || offer.tuple.surface_id != req.surface_id
                || offer.status.transfer_id != req.transfer_id
                || offer.status.generation != req.expected_generation
            {
                return Err(ControlError::state(
                    "file-transfer advance has stale identity",
                ));
            }
            if offer.status.result.is_some() {
                return Ok((
                    messages::FILE_DROP_STATUS,
                    req.drop_id,
                    offer.status.payload().map_err(malformed)?,
                ));
            }
            let t = offer
                .transfer
                .as_mut()
                .ok_or_else(|| ControlError::state("file drop has no transfer"))?;
            if req.committed_offset < offer.status.committed_offset
                || req.committed_offset > t.sent_offset
                || (req.maximum_records != 0
                    && req.maximum_body_bytes < u64::from(t.accepted.maximum_record_body))
            {
                return Err(ControlError::state(
                    "invalid file-transfer resume offset or credit",
                ));
            }
            if let Some(cancel) = t.cancel.take() {
                cancel.cancel();
            }
            t.opened = false;
            t.maximum_body = req.maximum_body_bytes;
            t.maximum_records = req.maximum_records;
            t.sent_offset = req.committed_offset;
            offer.status.generation = req.new_generation;
            offer.status.committed_offset = req.committed_offset;
            offer.status.state = FileDropState::Accepted;
            offer.deadline = Instant::now() + offer.idle;
            let advanced = wire::FileTransferAdvanced {
                transfer_id: id,
                generation: req.new_generation,
                committed_offset: req.committed_offset,
                open_timeout_us: offer.idle.as_micros() as u64,
            };
            Ok((
                messages::FILE_TRANSFER_ADVANCED,
                id,
                advanced.payload().map_err(malformed)?,
            ))
        }
        _ => Err(ControlError::state("file-drop route is unavailable")),
    }
}

fn live_offer(state: &mut State, owner: u64, id: u64) -> Result<&mut Offer, ControlError> {
    state
        .file_drops
        .offers
        .get_mut(&(owner, id))
        .filter(|o| o.source.is_some())
        .ok_or_else(|| ControlError::state("file-drop offer is absent or terminal"))
}

/// Handles a bounded bulk connection on its own worker. Control and peer media stay independent.
pub(super) fn serve(reader: &mut Reader, shared: &Arc<Mutex<State>>) -> io::Result<()> {
    // A canonical OPEN has 15 fixed-size scalar/nonce fields. No file bytes travel toward us.
    reader.set_maximum(1024)?;
    let first = reader.read_record(ConnectionKind::FileTransfer)?;
    let writer = reader.writer();
    if !lock(shared).file_drops.enabled {
        writer.write_record(
            messages::ERROR,
            first.object_id,
            &protocol_error(
                0,
                messages::ERROR_UNSUPPORTED_PROFILE,
                true,
                "file-drop route is unavailable",
            )?,
        )?;
        return writer.flush();
    }
    let open = wire::FileTransferOpen::decode(&first.body)?;
    if first.flags != 0 || first.object_id != open.transfer_id {
        return Err(invalid("invalid file-transfer open header"));
    }
    let source = {
        let mut state = lock(shared);
        let session = state
            .sessions
            .get(&open.session_id)
            .filter(|s| !s.closed && s.accepted_profiles.contains(registry::FILE_DROP))
            .ok_or_else(|| invalid("file-transfer authentication failed"))?;
        if !open.verify(&auth::ChannelKey::new(*session.channel_key.expose())) {
            return Err(invalid("file-transfer authentication failed"));
        }
        expire(&mut state);
        let offer = state
            .file_drops
            .offers
            .get_mut(&(open.session_id, open.drop_id))
            .ok_or_else(|| invalid("file drop is absent"))?;
        let t = offer
            .transfer
            .as_mut()
            .ok_or_else(|| invalid("file transfer is absent"))?;
        if offer.tuple.context_id != open.context_id
            || offer.tuple.surface_id != open.surface_id
            || offer.tuple.surface_generation != open.surface_generation
            || offer.tuple.producer_epoch != open.producer_epoch
            || offer.tuple.grant_generation != open.grant_generation
            || t.accepted.transfer_id != open.transfer_id
            || offer.status.generation != open.transfer_generation
            || offer.status.committed_offset != open.resume_offset
            || t.accepted.maximum_record_body != open.maximum_record_body
            || t.maximum_body != open.maximum_body_bytes
            || t.maximum_records != open.maximum_records
            || t.opened
        {
            return Err(invalid(
                "file-transfer open differs from current accepted transfer",
            ));
        }
        let bytes = offer
            .source
            .clone()
            .ok_or_else(|| invalid("file drop is terminal"))?;
        t.opened = true;
        t.cancel = Some(reader.cancel());
        offer.status.state = FileDropState::Transferring;
        offer.deadline = Instant::now() + offer.idle;
        bytes
    };
    let result = (|| {
        reader.clear_read_deadline()?;
        writer.set_maximum(open.maximum_record_body)?;
        writer.write_record(
            messages::FILE_TRANSFER_ACCEPTED,
            open.transfer_id,
            &wire::FileTransferAccepted {
                transfer_id: open.transfer_id,
                transfer_generation: open.transfer_generation,
                resume_offset: open.resume_offset,
            }
            .encode()?,
        )?;
        stream(shared, reader, &writer, &open, &source)
    })();
    let mut state = lock(shared);
    if let Ok(offer) = current_offer(&mut state, &open) {
        // A transport loss keeps only this generation's watermark for a correlated advance.
        offer.status.state = FileDropState::Accepted;
        offer.deadline = Instant::now() + offer.idle;
        if let Some(t) = offer.transfer.as_mut() {
            t.cancel = None;
        }
    }
    let wake = state.media_wakeup.clone();
    drop(state);
    if let Some(wake) = wake {
        wake();
    }
    result
}

fn current_offer<'a>(
    state: &'a mut State,
    open: &wire::FileTransferOpen,
) -> io::Result<&'a mut Offer> {
    state
        .file_drops
        .offers
        .get_mut(&(open.session_id, open.drop_id))
        .filter(|o| {
            o.status.generation == open.transfer_generation
                && o.status.state == FileDropState::Transferring
                && o.source.is_some()
        })
        .ok_or_else(|| invalid("file-transfer generation retired"))
}

fn stream(
    shared: &Mutex<State>,
    reader: &mut Reader,
    writer: &Writer,
    open: &wire::FileTransferOpen,
    source: &[u8],
) -> io::Result<()> {
    let mut flow = wire::FileTransferFlow::new(
        open.transfer_generation,
        open.resume_offset,
        wire::FileCredit {
            maximum_body_bytes: open.maximum_body_bytes,
            maximum_records: open.maximum_records,
        },
    )?;
    let size = open.maximum_record_body as usize - wire::FILE_DATA_PREFIX_SIZE;
    let mut finished = false;
    loop {
        let offset =
            usize::try_from(flow.next_offset()).map_err(|_| invalid("invalid file offset"))?;
        let tail = source
            .get(offset..)
            .ok_or_else(|| invalid("invalid file offset"))?;
        let chunk = &tail[..tail.len().min(size)];
        if !chunk.is_empty() && flow.admit(offset as u64, chunk.len() as u32).is_ok() {
            let prefix = wire::file_data_prefix(offset as u64, chunk.len())?;
            {
                let mut state = lock(shared);
                let offer = current_offer(&mut state, open)?;
                writer.write_record_parts(
                    messages::FILE_DATA,
                    open.transfer_id,
                    &[&prefix, chunk],
                )?;
                if let Some(t) = offer.transfer.as_mut() {
                    t.sent_offset = flow.next_offset();
                }
                offer.deadline = Instant::now() + offer.idle;
            }
            // Each worker can have at most one undelivered chunk, independent of peer credit.
            writer.flush()?;
            continue;
        }
        if !finished && chunk.is_empty() {
            let finish = wire::FileFinish {
                transfer_id: open.transfer_id,
                transfer_generation: open.transfer_generation,
                final_length: source.len() as u64,
                sha256: Sha256::digest(source).into(),
            };
            let mut state = lock(shared);
            current_offer(&mut state, open)?;
            writer.write_record(messages::FILE_FINISH, open.transfer_id, &finish.encode()?)?;
            finished = true;
        }
        let record = reader.read_record(ConnectionKind::FileTransfer)?;
        if record.flags != 0 || record.object_id != open.transfer_id {
            return Err(invalid("invalid file-transfer record header"));
        }
        let mut state = lock(shared);
        let offer = current_offer(&mut state, open)?;
        match record.record_type {
            messages::MAX_FILE_DATA => {
                let credit = wire::MaximumFileData::decode(&record.body)?;
                if credit.transfer_generation != open.transfer_generation
                    || credit.transfer_id != open.transfer_id
                {
                    return Err(invalid("file-transfer credit has stale identity"));
                }
                // Reordered credit cannot shrink the window. Only actual data progress extends idle time.
                flow.raise_maxima(wire::FileCredit {
                    maximum_body_bytes: credit.maximum_body_bytes,
                    maximum_records: credit.maximum_records,
                });
            }
            messages::FILE_RESULT if finished => {
                let result = wire::FileResult::decode(&record.body)?;
                let success = matches!(
                    result.result,
                    FileResultCode::Committed | FileResultCode::AlreadyCommitted
                );
                if result.transfer_generation != open.transfer_generation
                    || result.transfer_id != open.transfer_id
                    || result.committed_path.is_some()
                    || result.committed_length > source.len() as u64
                    || (success && result.committed_length != source.len() as u64)
                {
                    return Err(invalid("invalid file-transfer result"));
                }
                let terminal = if success {
                    FileDropState::Committed
                } else if result.result == FileResultCode::Cancelled {
                    FileDropState::Cancelled
                } else {
                    FileDropState::Failed
                };
                offer.status.committed_offset = result.committed_length;
                offer.finish(terminal, result.result, result.final_name);
                return Ok(());
            }
            messages::FILE_TRANSFER_ABORT => {
                let abort = wire::FileTransferAbort::decode(&record.body)?;
                if abort.transfer_id != open.transfer_id
                    || abort.transfer_generation != open.transfer_generation
                    || abort.final_offset > flow.next_offset()
                {
                    return Err(invalid("invalid file-transfer abort"));
                }
                cancel(&mut state, (open.session_id, open.drop_id), abort.reason);
                return Ok(());
            }
            _ => return Err(invalid("unexpected file-transfer record")),
        }
    }
}

#[cfg(test)]
#[path = "bridge_file_drop_tests.rs"]
mod tests;
