//! Resume authentication and post-resume re-association.
//!
//! A resumed session keeps its logical identity but shares no key material with the connection it
//! replaces, so handles are adopted explicitly rather than assumed to have survived.

use std::io;
use std::sync::Arc;

use vivid_protocol::auth;
use vivid_protocol::auth::Secret32;
use vivid_protocol::messages::PayloadMap;
use vivid_protocol::revision::TargetGeneration;

use crate::*;

/// An opaque activation or resume credential and its retryable establishment attempt.
///
/// Prepare once with the worker's endpoints and profiles, then retry `connect` on transport
/// failure within the original deadline. Identity is observable without exporting secret bytes.
pub struct LeaseConnection {
    authentication: ProducerAuthentication,
    attempt: Option<EstablishmentAttempt>,
    context_id: u64,
    lease_id: u64,
    session_id: Option<u64>,
    resume_generation: Option<u64>,
}

impl LeaseConnection {
    /// Wrap the activation secret returned by the lease builder.
    ///
    /// # Errors
    /// Returns an error if the one-use secret was already taken or randomness is unavailable.
    pub fn activation(context_id: u64, mut secret: ActivationSecret) -> io::Result<Self> {
        let lease_id = secret.lease_id();
        let bytes = secret
            .take()
            .ok_or_else(|| invalid_input("lease activation already taken"))?;
        Ok(Self {
            authentication: ProducerAuthentication::lease_activation_bytes(
                context_id, lease_id, bytes,
            )?,
            attempt: None,
            context_id,
            lease_id,
            session_id: None,
            resume_generation: None,
        })
    }

    /// Prepare a credential for a currently connected leased producer.
    ///
    /// # Errors
    /// Returns an error for a root session or unavailable resume authentication.
    pub fn resume(session: &Session) -> io::Result<Self> {
        let authentication = session.resume_authentication()?;
        let ProducerAuthentication::Resume {
            context_id,
            lease_id,
            session_id,
            resume_generation,
            ..
        } = authentication
        else {
            return Err(invalid_data("expected lease resume authentication"));
        };
        Ok(Self {
            authentication,
            attempt: None,
            context_id,
            lease_id,
            session_id: Some(session_id),
            resume_generation: Some(resume_generation),
        })
    }

    /// Return the public context, lease, previous session, and previous resume generation.
    pub fn identity(&self) -> (u64, u64, Option<u64>, Option<u64>) {
        (
            self.context_id,
            self.lease_id,
            self.session_id,
            self.resume_generation,
        )
    }

    /// Bind one authenticated attempt to the supplied transport and negotiation settings.
    ///
    /// # Errors
    /// Invalid configuration leaves the credential available for another preparation.
    pub fn prepare(
        &mut self,
        mut config: ProducerConfig,
        timeout: std::time::Duration,
    ) -> io::Result<()> {
        if self.attempt.is_some()
            || !matches!(
                config.authentication,
                ProducerAuthentication::RootFromEnvironment
            )
        {
            return Err(invalid_input(
                "credential already prepared or conflicting authentication supplied",
            ));
        }
        std::mem::swap(&mut self.authentication, &mut config.authentication);
        let result = EstablishmentAttempt::prepare(&mut config, timeout);
        std::mem::swap(&mut self.authentication, &mut config.authentication);
        self.attempt = Some(result?);
        Ok(())
    }

    /// Connect or retry the identical HELLO after a transport failure.
    ///
    /// # Errors
    /// Reports preparation, transport, expiry and authentication failures from the SDK.
    pub fn connect(&mut self) -> io::Result<Session> {
        self.attempt
            .as_mut()
            .ok_or_else(|| invalid_input("prepare the credential before connecting"))?
            .connect()
    }
}

impl Session {
    /// Prepare a fresh, secret-bearing resume authentication request for this leased session.
    ///
    /// Callers should retain this value before releasing the old session object. It implements
    /// neither `Debug` nor `Display`.
    ///
    /// # Errors
    ///
    /// Returns an error if this session has no lease identity or retained resume key, or a
    /// fresh attempt ID cannot be generated.
    pub fn resume_authentication(&self) -> io::Result<ProducerAuthentication> {
        let (context_id, lease_id) = self.lease_identity.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "root sessions are intentionally non-resumable",
            )
        })?;
        let resume_key = self
            .resume_key
            .as_ref()
            .ok_or_else(|| invalid_data("leased session has no resume key"))?;
        let mut attempt_id = [0; auth::ATTEMPT_ID_BYTES];
        random_bytes(&mut attempt_id)?;
        Ok(ProducerAuthentication::Resume {
            context_id,
            lease_id,
            session_id: self.info.session_id,
            resume_generation: self.info.resume_generation,
            attempt_id,
            prior_resume_key: Secret32::new(*resume_key.expose()),
        })
    }

    /// Validate and apply one terminal `TARGET_CHANGED` payload to the cached target snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid target fields, a backward generation, or reuse of a
    /// generation for anything except its matching final settle or a terminal stale-commit snapshot.
    pub fn apply_target_changed(&mut self, payload: &PayloadMap) -> io::Result<TargetGeneration> {
        // The descriptor's extent depends on the negotiated target profile; the generation and
        // reason always sit immediately above it at keys 9 and 10.
        let last = last_descriptor_key(&self.info.target_profile);
        validate_payload_keys("TARGET_CHANGED", payload, 0..=last, &[9, 10])?;
        let reason = required_u64(payload, 10)?;
        let generation = TargetGeneration::new(required_u64(payload, 9)?);
        generation.require_nonzero()?;
        let descriptor = payload
            .iter()
            .filter(|(key, _)| *key <= last)
            .cloned()
            .collect();
        validate_target_descriptor(&self.info.target_profile, &descriptor)?;
        if generation < self.info.target_generation {
            return Err(invalid_data(
                "TARGET_CHANGED moved the target generation backward",
            ));
        }
        if generation == self.info.target_generation {
            let profile = self.info.target_profile.clone();
            let settle_key = settled_key(&profile);
            let current = &self.info.target_descriptor;
            // Terminal §2: a stale scene commit re-announces the current target before its error.
            // This reason-zero snapshot can already have been consumed from an earlier event.
            if profile == TERMINAL_SURFACE && reason == 0 && *current == descriptor {
                return Ok(generation);
            }
            let current_settled = descriptor_settled(&profile, current)?;
            let next_settled = descriptor_settled(&profile, &descriptor)?;
            let same_geometry = current
                .iter()
                .filter(|(key, _)| *key != settle_key)
                .eq(descriptor.iter().filter(|(key, _)| *key != settle_key));
            if current_settled || !next_settled || !same_geometry {
                return Err(invalid_data(
                    "TARGET_CHANGED reused a generation without an identical final settle",
                ));
            }
            self.info.target_descriptor = descriptor;
            return Ok(generation);
        }
        self.info.target_generation = generation;
        self.info.target_descriptor = descriptor;
        Ok(generation)
    }

    /// Re-associate a retained surface handle after authenticated session resume.
    ///
    /// # Errors
    ///
    /// Returns an error if status cannot be reconciled, the surface is a tombstone, another
    /// handle occupies its identity, or its ID exhausts the allocator.
    pub fn adopt_surface(&mut self, surface: &Surface) -> io::Result<SurfaceStatus> {
        let status = self.query_surface(surface)?;
        if status.lifecycle == 3 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "cannot adopt a surface tombstone",
            ));
        }
        let key = (status.context_id, status.surface_id);
        if let Some(existing) = self.surfaces.get(&key) {
            if Arc::ptr_eq(existing, &surface.inner) {
                return Ok(status);
            }
            return Err(invalid_input(
                "a different retained surface uses the same owner-qualified identity",
            ));
        }
        self.surfaces.insert(key, surface.inner.clone());
        self.advance_allocator_past(status.surface_id)?;
        Ok(status)
    }

    /// Re-associate a retained immutable track handle after its surface has been adopted.
    ///
    /// # Errors
    ///
    /// Returns an error if the owning surface is absent, status reconciliation fails, the
    /// track is lost or destroyed, a different handle occupies its identity, or the allocator
    /// is exhausted.
    pub fn adopt_track(&mut self, track: &Track) -> io::Result<TrackStatus> {
        let configuration = track.configuration()?;
        if !self
            .surfaces
            .contains_key(&(configuration.context_id, configuration.surface_id))
        {
            return Err(invalid_input(
                "adopt the track's owner surface before adopting the track",
            ));
        }
        let status = self.query_track(track)?;
        if matches!(status.lifecycle, 6 | 7) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "cannot adopt a lost track or tombstone",
            ));
        }
        let key = (status.context_id, status.surface_id, status.track_id);
        let mut tracks = lock(&self.tracks, "track registry")?;
        if let Some(existing) = tracks.get(&key) {
            if Arc::ptr_eq(existing, &track.inner) {
                return Ok(status);
            }
            return Err(invalid_input(
                "a different retained track uses the same complete identity",
            ));
        }
        tracks.insert(key, track.inner.clone());
        drop(tracks);
        self.advance_allocator_past(status.track_id)?;
        Ok(status)
    }
}
