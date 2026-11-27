//! Authenticated original-session lease delegation for a pane presenter.

// Rust guideline compliant 2026-10-07
use super::*;
use vivid_protocol::resource::ReservationLedger;

/// Host-managed leases and each controller occupy independent namespaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct LeaseKey {
    pub(super) issuer: Option<u64>,
    pub(super) context: u64,
    id: u64,
}

impl LeaseKey {
    pub(super) fn host(context: u64, id: u64) -> Self {
        Self {
            issuer: None,
            context,
            id,
        }
    }

    pub(super) fn matches(self, context: u64, id: u64) -> bool {
        self.context == context && self.id == id
    }
}

pub(super) fn for_session(
    state: &State,
    session: u64,
    context: u64,
    id: u64,
) -> Option<(LeaseKey, &LeaseEntry)> {
    let key = state.sessions.get(&session)?.lease?;
    key.matches(context, id)
        .then_some((key, state.leases.get(&key)?))
}

pub(super) fn activation<'a>(
    state: &'a State,
    context: u64,
    id: u64,
    secret: &Secret32,
) -> Option<(LeaseKey, &'a LeaseEntry)> {
    // The wire names the local context and ID only. A bounded verifier scan resolves
    // that pair to the issuer. Reject an ambiguous proof rather than select an owner.
    let mut found = None;
    for (&key, entry) in &state.leases {
        if key.matches(context, id)
            && entry.machine.state() == LeaseState::Issued
            && auth::verify_activation_secret(id, secret, &entry.definition.activation_verifier)
        {
            if found.is_some() {
                return None;
            }
            found = Some((key, entry));
        }
    }
    found
}

pub(super) fn insert(
    state: &mut State,
    key: LeaseKey,
    pane: PaneId,
    definition: SessionLeaseDefinition,
    contract: ResourceContract,
) -> GatewayLeaseReady {
    let entry = LeaseEntry {
        desktop_input_classes: 0,
        pane,
        machine: LeaseMachine::new(
            definition.cleanup_policy,
            definition.requested_disconnect_grace_us,
        ),
        definition,
        contract,
        revision: 1,
        issued_at: Instant::now(),
        active_session: None,
        resume_key: None,
        grace_deadline: None,
        retry: None,
    };
    let ready = GatewayLeaseReady::from_entry(&entry);
    state.leases.insert(key, entry);
    ready
}

fn authorize(state: &State, issuer: u64, context: u64, id: u64) -> Result<LeaseKey, ControlError> {
    let session = &state.sessions[&issuer];
    if context != session.root_context {
        return Err(ControlError::missing(
            "lease context is not owned by this session",
        ));
    }
    if session.lease.is_some()
        || !state
            .config
            .resource_contract
            .as_ref()
            .is_some_and(|contract| contract.get(Resource::ChildSessionLeases) > 0)
    {
        return Err(ControlError {
            code: messages::ERROR_UNSUPPORTED_PROFILE,
            message: "pane session delegation is unavailable",
        });
    }
    Ok(LeaseKey {
        issuer: Some(issuer),
        context,
        id,
    })
}

pub(super) fn create(
    state: &mut State,
    issuer: u64,
    id: u64,
    value: &Value,
) -> Result<messages::PayloadMap, ControlError> {
    let mut def = SessionLeaseDefinition::decode(value)
        .map_err(|_| ControlError::bad("invalid session lease definition"))?;
    if id != def.lease_id {
        return Err(ControlError::bad("lease object ID mismatch"));
    }
    let key = authorize(state, issuer, def.context_id, id)?;
    let pane = state.sessions[&issuer].pane;
    let parent = &state.sessions[&issuer];
    if def.client_public_key.is_some()
        || !def
            .permitted_profiles
            .iter()
            .all(|p| parent.accepted_profiles.contains(p))
        || !def
            .permitted_profiles
            .iter()
            .any(|p| p == state.config.target.profile_name())
    {
        return Err(ControlError {
            code: messages::ERROR_UNSUPPORTED_PROFILE,
            message: "unsupported lease authentication or profile policy",
        });
    }
    expire(state);
    if state.leases.contains_key(&key)
        || state.leases.iter().any(|(other, entry)| {
            other.matches(key.context, key.id)
                && entry.machine.state() == LeaseState::Issued
                && auth::verify_proof(
                    &entry.definition.activation_verifier,
                    &def.activation_verifier,
                )
        })
    {
        return Err(ControlError {
            code: messages::ERROR_DUPLICATE_ID,
            message: "lease already exists within this context",
        });
    }
    let cap = state
        .config
        .resource_contract
        .as_ref()
        .expect("authorized lease capacity");
    let exhausted = || ControlError {
        code: messages::ERROR_LIMIT_EXCEEDED,
        message: "pane lease capacity exhausted",
    };
    let mut ledger = ReservationLedger::new(cap.clone());
    ledger
        .reserve(&usage(state, issuer)?, cap)
        .map_err(|_| exhausted())?;
    let mut count = 0_u64;
    let mut suspendable = 0_u64;
    for (_, lease) in state
        .leases
        .iter()
        .filter(|(other, _)| other.issuer == key.issuer)
    {
        count += 1;
        if lease.definition.requested_disconnect_grace_us > 0 {
            suspendable += 1;
        }
        ledger
            .reserve(&lease.contract, cap)
            .map_err(|_| exhausted())?;
    }
    if state.leases.len() >= MAX_LEASES || count >= cap.get(Resource::ChildSessionLeases) {
        return Err(exhausted());
    }
    def.requested_disconnect_grace_us = if def.cleanup_policy == CleanupPolicy::SuspendOnUncleanLoss
        && suspendable < cap.get(Resource::SuspendedChildSessions)
    {
        def.requested_disconnect_grace_us
            .min(cap.get(Resource::DisconnectGraceUs))
            .min(MAX_DISCONNECT_GRACE_US)
    } else {
        0
    };
    let mut policy = cap.clone();
    policy.set(Resource::ChildSessionLeases, 0);
    policy.set(Resource::SuspendedChildSessions, 0);
    policy.set(Resource::DisconnectGraceUs, 0);
    let contract = ledger
        .reserve(&def.requested_contract, &policy)
        .map_err(|_| exhausted())?;
    if contract.get(Resource::ControlRecordBody) == 0
        || contract.get(Resource::PendingRequests) == 0
    {
        return Err(exhausted());
    }
    let ready = insert(state, key, pane, def, contract);
    Ok(vec![
        (0, Value::Unsigned(ready.context_id)),
        (1, Value::Unsigned(id)),
        (2, Value::Unsigned(LeaseState::Issued as u64)),
        (3, Value::Unsigned(ready.activation_timeout_us)),
        (4, Value::Unsigned(ready.disconnect_grace_us)),
        (5, Value::Unsigned(ready.cleanup_policy as u64)),
        (
            6,
            Value::Array(
                ready
                    .permitted_profiles
                    .into_iter()
                    .map(Value::Text)
                    .collect(),
            ),
        ),
        (7, ready.contract.to_value()),
        (8, Value::Unsigned(ready.revision)),
    ])
}

pub(super) fn revoke(
    state: &mut State,
    issuer: u64,
    id: u64,
    value: &Value,
) -> Result<(), ControlError> {
    let def = vivid_protocol::lease::RevokeSessionLease::decode(value)
        .map_err(|_| ControlError::bad("invalid session lease revocation"))?;
    if id != def.lease_id {
        return Err(ControlError::bad("lease object ID mismatch"));
    }
    let key = authorize(state, issuer, def.context_id, id)?;
    let mut lease = state
        .leases
        .remove(&key)
        .ok_or_else(|| ControlError::missing("lease does not exist in this context"))?;
    let _ = lease.machine.revoke();
    notify(state, key, &lease, 4);
    if let Some(child) = lease.active_session {
        cleanup_session(state, child);
        advance_projection(state);
    }
    Ok(())
}

pub(super) fn retire_children(state: &mut State, issuer: u64) {
    let children: Vec<_> = state
        .leases
        .keys()
        .filter(|key| key.issuer == Some(issuer))
        .copied()
        .collect();
    for key in children {
        if let Some(child) = state.leases.remove(&key).and_then(|l| l.active_session) {
            cleanup_session(state, child);
        }
    }
}

fn limit() -> ControlError {
    ControlError {
        code: messages::ERROR_LIMIT_EXCEEDED,
        message: "pane session resource capacity exhausted",
    }
}

fn add(usage: &mut ResourceContract, resource: Resource, amount: u64) -> Result<(), ControlError> {
    usage.set(
        resource,
        usage.get(resource).checked_add(amount).ok_or_else(limit)?,
    );
    Ok(())
}

fn peak(usage: &mut ResourceContract, resource: Resource, amount: u64) {
    usage.set(resource, usage.get(resource).max(amount));
}

fn track_charge(
    usage: &mut ResourceContract,
    track: &TrackConfiguration,
) -> Result<(), ControlError> {
    let (kind, pixels) = match &track.kind {
        KindConfiguration::Video(v) => (
            Some(Resource::VideoTracks),
            u64::from(v.coded_width) * u64::from(v.coded_height),
        ),
        KindConfiguration::Audio(a) => {
            peak(usage, Resource::AudioSampleRate, u64::from(a.sample_rate));
            peak(
                usage,
                Resource::AudioChannelsPerTrack,
                u64::from(a.channels),
            );
            (Some(Resource::AudioTracks), 0)
        }
        KindConfiguration::Raster(r) => (
            Some(Resource::RasterTracks),
            u64::from(r.width) * u64::from(r.height),
        ),
        KindConfiguration::EncodedImage(i) => (
            Some(Resource::ImageTracks),
            u64::from(i.width) * u64::from(i.height),
        ),
        KindConfiguration::VectorScene(v) => (None, u64::from(v.width) * u64::from(v.height)),
        _ => return Err(ControlError::bad("unsupported leased track kind")),
    };
    if let Some(kind) = kind {
        add(usage, kind, 1)?;
    }
    let decoded = matches!(
        &track.kind,
        KindConfiguration::Video(_) | KindConfiguration::Raster(_)
    );
    if decoded {
        peak(usage, Resource::CodedPixelsPerTrack, pixels);
        add(
            usage,
            Resource::DecodedPixelsPerSecond,
            pixels
                .checked_mul(track.maximum_rate_millihertz)
                .ok_or_else(limit)?
                .div_ceil(1000),
        )?;
    }
    if matches!(
        &track.kind,
        KindConfiguration::Video(_) | KindConfiguration::Audio(_)
    ) {
        add(usage, Resource::DecoderInstances, 1)?;
    }
    add(usage, Resource::Tracks, 1)?;
    add(
        usage,
        Resource::EncodedBitsPerSecond,
        track.maximum_encoded_bits_per_second,
    )?;
    add(
        usage,
        Resource::MediaRecordsPerSecond,
        track.maximum_records_per_second,
    )?;
    add(
        usage,
        Resource::InflightMediaBytes,
        track.maximum_inflight_body_bytes,
    )?;
    add(usage, Resource::RetainedPixels, track.retained_pixel_charge)?;
    peak(
        usage,
        Resource::MediaRecordBody,
        u64::from(track.maximum_record_body),
    );
    Ok(())
}

fn usage(state: &State, owner: u64) -> Result<ResourceContract, ControlError> {
    let mut result = ResourceContract::denied();
    result.set(
        Resource::Surfaces,
        state
            .surfaces
            .keys()
            .filter(|key| key.session == owner)
            .count() as u64,
    );
    result.set(
        Resource::Nodes,
        state
            .nodes
            .keys()
            .filter(|key| key.session == owner)
            .count() as u64,
    );
    result.set(
        Resource::OpenSceneTransactions,
        state
            .transactions
            .keys()
            .filter(|key| key.0 == owner)
            .count() as u64,
    );
    for (key, track) in &state.tracks {
        if key.surface.session == owner {
            track_charge(&mut result, &track.configuration)?;
        }
    }
    Ok(result)
}

pub(super) fn enforced(state: &State, owner: u64) -> Option<ResourceContract> {
    let parent = state.sessions.get(&owner)?;
    if let Some(key) = parent.lease {
        return key
            .issuer
            .and_then(|_| state.leases.get(&key).map(|lease| lease.contract.clone()));
    }
    let mut children = state
        .leases
        .iter()
        .filter(|(k, _)| k.issuer == Some(owner))
        .peekable();
    children.peek()?;
    let cap = state.config.resource_contract.as_ref()?;
    let mut ledger = ReservationLedger::new(cap.clone());
    for (_, child) in children {
        ledger
            .reserve(&child.contract, cap)
            .expect("bounded component-wise reservation");
    }
    Some(ledger.available())
}

pub(super) fn check_count(
    state: &State,
    owner: u64,
    resource: Resource,
    value: impl FnOnce() -> usize,
) -> Result<(), ControlError> {
    if enforced(state, owner).is_some_and(|limit| value() as u64 > limit.get(resource)) {
        Err(limit())
    } else {
        Ok(())
    }
}

pub(super) fn check_track(
    state: &State,
    owner: u64,
    track: &TrackConfiguration,
) -> Result<(), ControlError> {
    if let Some(cap) = enforced(state, owner) {
        let mut used = usage(state, owner)?;
        track_charge(&mut used, track)?;
        if used.component_min(&cap) != used {
            return Err(limit());
        }
    }
    Ok(())
}

/// The issuer alone observes the state change. No proof or key leaves the presenter.
pub(super) fn notify(state: &State, key: LeaseKey, lease: &LeaseEntry, reason: u32) {
    let Some(owner) = key.issuer.and_then(|owner| state.sessions.get(&owner)) else {
        return;
    };
    let grace = lease
        .grace_deadline
        .filter(|_| lease.machine.state() == LeaseState::Suspended)
        .map_or(0, |deadline| {
            u64::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_micros(),
            )
            .unwrap_or(u64::MAX)
        });
    let values = [
        key.context,
        key.id,
        lease.machine.state() as u64,
        lease.machine.revision(),
        lease.machine.resume_generation().get(),
        1_u64 << reason,
        grace,
    ];
    if let Ok(body) = Envelope::new(
        0,
        values
            .into_iter()
            .enumerate()
            .map(|(k, v)| (k as u64, Value::Unsigned(v)))
            .collect(),
    )
    .encode()
    {
        let _ = owner
            .writer
            .write_record(messages::SESSION_LEASE_CHANGED, key.id, &body);
    }
}

/// Reap all pane-issued deadlines on the existing presenter maintenance worker.
pub(super) fn expire(state: &mut State) {
    let now = Instant::now();
    let expired: Vec<_> = state
        .leases
        .iter()
        .filter_map(|(&key, lease)| {
            key.issuer?;
            if lease.machine.state() == LeaseState::Issued
                && now.duration_since(lease.issued_at).as_micros()
                    >= u128::from(lease.definition.activation_timeout_us)
            {
                return Some((key, 6));
            }
            let session = state.sessions.get(&lease.active_session?)?;
            let timed_out = lease.grace_deadline.is_some_and(|d| d <= now)
                || lease.retry.as_ref().is_some_and(|r| r.deadline <= now);
            (session.closed && timed_out).then_some((key, 7))
        })
        .collect();
    for (key, reason) in expired {
        if let Some(mut lease) = state.leases.remove(&key) {
            if let Some(owner) = lease.active_session {
                cleanup_session(state, owner);
                advance_projection(state);
            }
            let _ = lease.machine.expire();
            notify(state, key, &lease, reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presenter::SocketListener;
    use crate::{ProducerAuthentication, RequestMetadata, Session, SessionLeaseBuilder};

    #[test]
    fn two_root_controllers_can_reuse_a_lease_id_and_reclaim_their_own_capacity() {
        let host = VirtualVivid::start_configured(
            SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
            PresenterConfig::terminal(MediaConfig::default()).with_pane_session_leases(),
            None,
        )
        .unwrap();
        host.update_metrics(1, 80, 24, (8, 16));
        let capability = host.issue_pane_capability(1).unwrap();
        let config = || super::super::tests::producer(host.endpoint(), &capability);
        let mut controllers = [
            Session::connect(config()).unwrap(),
            Session::connect(config()).unwrap(),
        ];
        let metadata = RequestMetadata::default();
        let mut children = Vec::new();
        for issuer in &mut controllers {
            let mut limits = issuer.info().resource_contract.clone();
            limits.set(Resource::Surfaces, 1);
            let (definition, mut secret) = SessionLeaseBuilder::new(1, 7)
                .permitted_profiles(issuer.info().accepted_profiles.clone())
                .contract(limits)
                .build()
                .unwrap();
            let ready = issuer.create_session_lease(&definition, &metadata).unwrap();
            assert_eq!(ready.contract.get(Resource::Surfaces), 1);
            assert_eq!(ready.contract.get(Resource::ChildSessionLeases), 0);
            let mut child = config();
            child.authentication =
                ProducerAuthentication::lease_activation_bytes(1, 7, secret.take().unwrap())
                    .unwrap();
            let mut child = Session::connect(child).unwrap();
            child
                .create_surface(super::super::tests::surface(1, 11), &metadata)
                .unwrap();
            assert!(
                child
                    .create_surface(super::super::tests::surface(1, 12), &metadata)
                    .is_err()
            );
            assert!(child.create_session_lease(&definition, &metadata).is_err());
            children.push(child);
        }
        assert_ne!(children[0].info().session_id, children[1].info().session_id);
        controllers[0]
            .revoke_session_lease(1, 7, &metadata)
            .unwrap();
        assert!(
            controllers[0]
                .revoke_session_lease(1, 7, &metadata)
                .is_err()
        );
        assert!(children[0].query_session().is_err());
        children[1].query_session().unwrap();
        // Root cleanup must retire its live descendants even when a peer reused every local ID.
        let other = controllers.into_iter().nth(1).unwrap();
        other.close().unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        while children[1].query_session().is_ok() {
            assert!(
                Instant::now() < until,
                "controller close left its child live"
            );
            std::thread::yield_now();
        }
    }
}
