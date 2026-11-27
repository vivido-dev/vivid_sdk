//! Producer-side file-drop binding and receiver connection APIs.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use vivid_protocol::cbor::Value;
use vivid_protocol::file_drop::{
    self, AcceptFileDrop, AdvanceFileTransfer, CancelFileDrop, FileDropAccepted, FileDropBinding,
    FileDropBindingOperation, FileDropBindingState, FileDropDestination, FileDropGrant,
    FileDropStatus, FileFinish, FileResult, FileTransferAbort, FileTransferAccepted,
    FileTransferFlow, FileTransferOpen, MaximumFileData, QueryFileDrop,
};
use vivid_protocol::messages;
use vivid_protocol::messages as records;
use vivid_protocol::revision::{
    FileDropEpoch, FileDropGrantGeneration, FileTransferGeneration, SurfaceGeneration,
};
use vivid_protocol::wire::{Connection, ConnectionKind, ConnectionReader, ConnectionWriter};

use crate::*;

/// Builds the zero-limit payload used for explicit disable or prospective withdrawal.
pub fn disabled_file_drop_binding(
    producer_epoch: FileDropEpoch,
    context_id: u64,
    surface_id: u64,
    surface_generation: SurfaceGeneration,
) -> FileDropBinding {
    FileDropBinding {
        producer_epoch,
        context_id,
        surface_id,
        surface_generation,
        destination: None,
        maximum_file_bytes: 0,
        maximum_pending_offers: 0,
        maximum_active_transfers: 0,
        maximum_record_body: 0,
        acceptance_timeout_us: 0,
        idle_timeout_us: 0,
    }
}

/// Producer-side lifecycle guard for one file-drop binding.
///
/// It advances the producer epoch on every enable/disable transition and rejects grants that do
/// not match the complete binding identity. It deliberately does not perform UI consent: consent
/// belongs to the presenter that owns the local source file.
#[derive(Debug, Default)]
pub struct FileDropBindingGuard {
    epoch: FileDropEpoch,
    requested: Option<(FileDropBinding, FileDropBindingOperation)>,
    grant: Option<FileDropGrant>,
}

impl FileDropBindingGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn epoch(&self) -> FileDropEpoch {
        self.epoch
    }

    pub const fn grant(&self) -> Option<FileDropGrant> {
        self.grant
    }

    /// Build the next enable request for this binding.
    ///
    /// # Errors
    ///
    /// Returns an error for an exhausted epoch, an invalid destination identity, or limits
    /// outside the protocol bounds.
    #[expect(
        clippy::too_many_arguments,
        reason = "public signature carries the file-drop binding fields; grouping them would break callers"
    )]
    pub fn enable(
        &mut self,
        context_id: u64,
        surface_id: u64,
        surface_generation: SurfaceGeneration,
        destination: FileDropDestination,
        maximum_file_bytes: u64,
        maximum_pending_offers: u64,
        maximum_active_transfers: u64,
        maximum_record_body: u32,
        acceptance_timeout_us: u64,
        idle_timeout_us: u64,
    ) -> io::Result<FileDropBinding> {
        let epoch = self.epoch.advance()?;
        let binding = FileDropBinding {
            producer_epoch: epoch,
            context_id,
            surface_id,
            surface_generation,
            destination: Some(destination),
            maximum_file_bytes,
            maximum_pending_offers,
            maximum_active_transfers,
            maximum_record_body,
            acceptance_timeout_us,
            idle_timeout_us,
        };
        binding.validate(surface_id)?;
        self.epoch = epoch;
        self.requested = Some((binding.clone(), FileDropBindingOperation::Set));
        self.grant = None;
        Ok(binding)
    }

    /// Build a disable request for the current binding.
    ///
    /// # Errors
    ///
    /// Returns an error if the binding is absent or already disabled, or its epoch is
    /// exhausted.
    pub fn disable(&mut self) -> io::Result<FileDropBinding> {
        self.remove(FileDropBindingOperation::Set)
    }

    /// Builds a prospective withdrawal while retaining the identity for later explicit revocation.
    ///
    /// # Errors
    ///
    /// Returns an error for a missing or disabled binding or an exhausted producer epoch.
    pub fn withdraw(&mut self) -> io::Result<FileDropBinding> {
        self.remove(FileDropBindingOperation::Withdraw)
    }

    fn remove(&mut self, operation: FileDropBindingOperation) -> io::Result<FileDropBinding> {
        let (current, previous) = self
            .requested
            .as_ref()
            .ok_or_else(|| invalid_data("file-drop binding is absent"))?;
        if current.disabled()
            && !(*previous == FileDropBindingOperation::Withdraw
                && operation == FileDropBindingOperation::Set)
        {
            return Err(invalid_data("file-drop binding is already disabled"));
        }
        let epoch = self.epoch.advance()?;
        let binding = disabled_file_drop_binding(
            epoch,
            current.context_id,
            current.surface_id,
            current.surface_generation,
        );
        self.epoch = epoch;
        self.requested = Some((binding.clone(), operation));
        self.grant = None;
        Ok(binding)
    }

    /// Apply the presenter’s reply to the outstanding binding request.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsolicited reply, mismatched owner or epoch, or a grant
    /// inconsistent with the requested destination or limits.
    pub fn handle_bound(&mut self, grant: FileDropGrant) -> io::Result<()> {
        let (requested, _) = self
            .requested
            .as_ref()
            .ok_or_else(|| invalid_data("FILE_DROP_BOUND arrived without a binding request"))?;
        validate_binding_grant(requested, &grant)?;
        self.grant = (grant.state == FileDropBindingState::Enabled).then_some(grant);
        Ok(())
    }

    pub fn release(&mut self) {
        self.requested = None;
        self.grant = None;
    }
}

/// Parameters needed to open one accepted presenter-to-producer transfer generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncomingFileTransferRequest {
    pub context_id: u64,
    pub surface_id: u64,
    pub producer_epoch: FileDropEpoch,
    pub grant_generation: FileDropGrantGeneration,
    pub surface_generation: SurfaceGeneration,
    pub drop_id: u64,
    pub transfer_id: u64,
    pub transfer_generation: FileTransferGeneration,
    pub resume_offset: u64,
    pub declared_length: u64,
    pub maximum_record_body: u32,
    pub maximum_body_bytes: u64,
    pub maximum_records: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncomingFileTransferEvent {
    Data { offset: u64, bytes: Vec<u8> },
    Finished(FileFinish),
    Aborted(FileTransferAbort),
}

/// One authenticated, independently flow-controlled incoming transfer generation.
pub struct IncomingFileTransfer {
    reader: Option<ConnectionReader>,
    writer: ConnectionWriter,
    request: IncomingFileTransferRequest,
    flow: FileTransferFlow,
    /// Whether this session negotiated `file-drop-path-v1` and may disclose a committed path.
    committed_path_allowed: bool,
}

impl std::fmt::Debug for IncomingFileTransfer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IncomingFileTransfer")
            .field("drop_id", &self.request.drop_id)
            .field("transfer_id", &self.request.transfer_id)
            .field("generation", &self.request.transfer_generation)
            .field("next_offset", &self.flow.next_offset())
            .finish_non_exhaustive()
    }
}

impl IncomingFileTransfer {
    /// A transport shutdown handle that interrupts a blocked read on this transfer only.
    pub fn close_handle(&self) -> Arc<dyn Fn() -> io::Result<()> + Send + Sync> {
        let writer = self.writer.clone();
        Arc::new(move || writer.shutdown())
    }

    pub const fn request(&self) -> IncomingFileTransferRequest {
        self.request
    }

    pub const fn next_offset(&self) -> u64 {
        self.flow.next_offset()
    }

    /// Bound every subsequent read to a timeout, or `None` for unbounded reads.
    ///
    /// A transfer connection is read from a dedicated worker by every binding, and a peer that
    /// stops sending must not pin that worker forever. Native socket transports honour the
    /// deadline at the socket; anything else reports `Unsupported`.
    ///
    /// # Errors
    ///
    /// Returns an error for an offline reader, an unsupported transport or a failed deadline
    /// update.
    pub fn set_read_deadline(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        let reader = self.reader.as_mut().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "offline file-transfer connections have no incoming records",
            )
        })?;
        reader.set_read_deadline(timeout)
    }

    /// Read and validate the next data, finish or abort record for this transfer.
    ///
    /// # Errors
    ///
    /// Returns an error on an offline reader, transport failure, presenter refusal, unexpected
    /// record, invalid identity, offset, credit or length.
    pub fn read_event(&mut self) -> io::Result<IncomingFileTransferEvent> {
        let reader = self.reader.as_mut().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "offline file-transfer connections have no incoming records",
            )
        })?;
        let record = reader.read_record()?;
        if record.object_id != self.request.transfer_id {
            return Err(invalid_data(
                "file-transfer record has the wrong transfer ID",
            ));
        }
        match record.record_type {
            records::FILE_DATA => {
                let data = file_drop::parse_file_data(&record.body)?;
                let payload_length = u32::try_from(data.data.len())
                    .map_err(|_| invalid_data("FILE_DATA payload exceeds u32"))?;
                if u64::from(payload_length)
                    > self.request.declared_length.saturating_sub(data.offset)
                {
                    return Err(invalid_data("FILE_DATA exceeds the declared file length"));
                }
                self.flow.admit(data.offset, payload_length)?;
                Ok(IncomingFileTransferEvent::Data {
                    offset: data.offset,
                    bytes: data.data.to_vec(),
                })
            }
            records::FILE_FINISH => {
                let finish = FileFinish::decode(&record.body)?;
                self.validate_generation(finish.transfer_id, finish.transfer_generation)?;
                if finish.final_length != self.request.declared_length
                    || finish.final_length != self.flow.next_offset()
                {
                    return Err(invalid_data(
                        "FILE_FINISH length does not match the offer and streamed bytes",
                    ));
                }
                Ok(IncomingFileTransferEvent::Finished(finish))
            }
            records::FILE_TRANSFER_ABORT => {
                let abort = FileTransferAbort::decode(&record.body)?;
                self.validate_generation(abort.transfer_id, abort.transfer_generation)?;
                if abort.final_offset != self.flow.next_offset() {
                    return Err(invalid_data("FILE_TRANSFER_ABORT has an impossible offset"));
                }
                Ok(IncomingFileTransferEvent::Aborted(abort))
            }
            messages::ERROR => Err(presenter_error(&record.body)?),
            _ => Err(invalid_data(
                "unexpected record on a file-transfer connection",
            )),
        }
    }

    /// Advertise cumulative byte and record credit to the sender.
    ///
    /// # Errors
    ///
    /// Returns an error if the credit record cannot be encoded or written on this connection.
    pub fn grant(&mut self, maximum_body_bytes: u64, maximum_records: u64) -> io::Result<()> {
        let maximum = MaximumFileData {
            transfer_id: self.request.transfer_id,
            transfer_generation: self.request.transfer_generation,
            maximum_body_bytes,
            maximum_records,
        };
        let body = maximum.encode()?;
        self.writer
            .write_record(records::MAX_FILE_DATA, 0, self.request.transfer_id, &body)?;
        self.flow.raise_maxima(file_drop::FileCredit {
            maximum_body_bytes,
            maximum_records,
        });
        Ok(())
    }

    /// Send the terminal result for this transfer generation.
    ///
    /// # Errors
    ///
    /// Returns an error for a stale transfer identity, an unnegotiated committed path, an
    /// invalid result or a failed write.
    pub fn send_result(&self, result: &FileResult) -> io::Result<()> {
        self.validate_generation(result.transfer_id, result.transfer_generation)?;
        // A presenter that never negotiated the profile rejects key 5 outright, which would fail
        // the whole transfer. Catch it here so a caller that forgets the check gets a local error
        // instead of poisoning the connection.
        if result.committed_path.is_some() && !self.committed_path_allowed {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "file-drop-path-v1 was not negotiated",
            ));
        }
        self.writer.write_record(
            records::FILE_RESULT,
            0,
            self.request.transfer_id,
            &result.encode()?,
        )?;
        Ok(())
    }

    /// Abort this transfer generation at its current read offset.
    ///
    /// # Errors
    ///
    /// Returns an error if the abort record cannot be encoded or written.
    pub fn abort(&self, reason: u64) -> io::Result<()> {
        let abort = FileTransferAbort {
            transfer_id: self.request.transfer_id,
            transfer_generation: self.request.transfer_generation,
            reason,
            final_offset: self.flow.next_offset(),
        };
        self.writer.write_record(
            records::FILE_TRANSFER_ABORT,
            0,
            self.request.transfer_id,
            &abort.encode()?,
        )?;
        Ok(())
    }

    fn validate_generation(
        &self,
        transfer_id: u64,
        generation: FileTransferGeneration,
    ) -> io::Result<()> {
        if transfer_id != self.request.transfer_id || generation != self.request.transfer_generation
        {
            Err(invalid_data(
                "file-transfer record has a stale complete identity",
            ))
        } else {
            Ok(())
        }
    }
}

/// File-transfer operations on one authenticated producer session.
///
/// A worker may wait on its independent bulk connection while the session owner continues
/// to drive media and input. Dropping the owning session revokes this handle.
#[derive(Clone)]
pub struct FileDropReceiver {
    control: ControlPlane,
    lifecycle: Arc<SessionLifecycle>,
    next_request_id: Arc<std::sync::atomic::AtomicU64>,
    session_id: u64,
    channel_key: vivid_protocol::auth::Secret32,
    bulk: Option<vivid_protocol::wire::Endpoint>,
    connection_factory: Option<Arc<dyn ConnectionFactory>>,
    trace_dir: Option<std::path::PathBuf>,
    enabled: bool,
    paths: bool,
    withdraw: bool,
    control_deadline: Option<Duration>,
}

impl std::fmt::Debug for FileDropReceiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileDropReceiver")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Returns a worker handle scoped to this authenticated session.
    #[must_use]
    pub fn file_drop_receiver(&self) -> FileDropReceiver {
        self.file_receiver(Some(Duration::from_secs(5)))
    }

    fn file_receiver(&self, control_deadline: Option<Duration>) -> FileDropReceiver {
        FileDropReceiver {
            control_deadline,
            control: self.control.clone(),
            lifecycle: Arc::clone(&self.lifecycle),
            next_request_id: Arc::clone(&self.next_request_id),
            session_id: self.info.session_id,
            channel_key: self.channel_key.clone(),
            bulk: self.endpoints.bulk.clone(),
            connection_factory: self.connection_factory.clone(),
            trace_dir: self.trace_dir.clone(),
            enabled: self.supports(FILE_DROP),
            paths: self.supports(FILE_DROP_PATH),
            withdraw: self.supports(FILE_DROP_WITHDRAW),
        }
    }
    /// See [`FileDropReceiver::set_file_drop_binding`].
    ///
    /// # Errors
    ///
    /// Returns an error for a closed session, missing file-drop profile, invalid request,
    /// presenter refusal, transport failure or malformed grant.
    pub fn set_file_drop_binding(
        &self,
        binding: &FileDropBinding,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropGrant> {
        self.file_receiver(None)
            .set_file_drop_binding(binding, metadata)
    }

    /// Withdraws a destination from future file drops while accepted copies continue.
    ///
    /// # Errors
    ///
    /// Returns an error for an unavailable profile, invalid binding, or unsuccessful control exchange.
    pub fn withdraw_file_drop_binding(
        &self,
        binding: &FileDropBinding,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropGrant> {
        self.file_receiver(None)
            .withdraw_file_drop_binding(binding, metadata)
    }

    /// See [`FileDropReceiver::accept_file_drop`].
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot issue the request, the acceptance is invalid or
    /// refused, or the presenter returns an invalid acceptance reply.
    pub fn accept_file_drop(
        &self,
        acceptance: AcceptFileDrop,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropAccepted> {
        self.file_receiver(None)
            .accept_file_drop(acceptance, metadata)
    }

    /// Confirms acceptance or reconciles a lost reply before opening a bulk connection.
    ///
    /// # Errors
    ///
    /// Returns the session, timeout and status-validation errors described by
    /// [`FileDropReceiver::confirm_file_drop_acceptance`].
    pub fn confirm_file_drop_acceptance(
        &self,
        acceptance: AcceptFileDrop,
        metadata: &RequestMetadata,
        timeout: Duration,
    ) -> io::Result<()> {
        self.file_receiver(None)
            .confirm_file_drop_acceptance(acceptance, metadata, timeout)
    }

    /// See [`FileDropReceiver::cancel_file_drop`].
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot issue the cancellation or the presenter refuses
    /// it or returns an invalid reply.
    pub fn cancel_file_drop(
        &self,
        cancellation: CancelFileDrop,
        metadata: &RequestMetadata,
    ) -> io::Result<()> {
        self.file_receiver(None)
            .cancel_file_drop(cancellation, metadata)
    }

    /// See [`FileDropReceiver::advance_file_transfer`].
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot issue the request, the advance is invalid or
    /// refused, or the reply is malformed.
    pub fn advance_file_transfer(
        &self,
        advance: AdvanceFileTransfer,
        metadata: &RequestMetadata,
    ) -> io::Result<file_drop::FileTransferAdvanced> {
        self.file_receiver(None)
            .advance_file_transfer(advance, metadata)
    }

    /// See [`FileDropReceiver::query_file_drop`].
    ///
    /// # Errors
    ///
    /// Returns an error for an offline session, an unavailable or refused query, or a reply
    /// that cannot be decoded for this drop.
    pub fn query_file_drop(
        &self,
        query: QueryFileDrop,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropStatus> {
        self.file_receiver(None).query_file_drop(query, metadata)
    }

    /// See [`FileDropReceiver::open_incoming_file_transfer`].
    ///
    /// # Errors
    ///
    /// Returns an error for a closed session, missing profile, invalid resume offset or credit,
    /// nonce generation failure, or unsuccessful transport establishment or authentication.
    pub fn open_incoming_file_transfer(
        &self,
        request: IncomingFileTransferRequest,
    ) -> io::Result<IncomingFileTransfer> {
        self.file_receiver(None)
            .open_incoming_file_transfer(request)
    }
}

impl FileDropReceiver {
    fn next_request(&self) -> io::Result<u64> {
        crate::session::allocate_request_id(&self.next_request_id)
    }

    fn request(
        &self,
        kind: u16,
        object: u64,
        payload: messages::PayloadMap,
        metadata: &RequestMetadata,
    ) -> io::Result<Option<vivid_protocol::wire::Record>> {
        let id = self.next_request()?;
        let mut envelope = messages::Envelope::correlated(id, payload)?;
        metadata.apply(&mut envelope)?;
        let expected = match kind {
            records::SET_FILE_DROP_BINDING | records::WITHDRAW_FILE_DROP_BINDING => {
                records::FILE_DROP_BOUND
            }
            records::ACCEPT_FILE_DROP => records::FILE_DROP_ACCEPTED,
            records::CANCEL_FILE_DROP => records::OK,
            records::ADVANCE_FILE_TRANSFER => records::FILE_TRANSFER_ADVANCED,
            records::QUERY_FILE_DROP => records::FILE_DROP_STATUS,
            _ => return Err(invalid_input("unsupported file control request")),
        };
        let reply = self.control.request_wait(
            id,
            kind,
            object,
            &envelope.encode()?,
            self.control_deadline.map(|timeout| (timeout, expected)),
        )?;
        if let Some(record) = &reply {
            if record.record_type == messages::ERROR {
                return Err(presenter_error(&record.body)?);
            }
            if messages::decode_control(&record.body)?.request_id != id {
                return Err(invalid_data("file control reply has another request ID"));
            }
        }
        Ok(reply)
    }
    /// Request a destination binding and its effective limits.
    ///
    /// # Errors
    ///
    /// Returns an error for a closed session, missing file-drop profile, invalid request,
    /// presenter refusal, transport failure or malformed grant.
    pub fn set_file_drop_binding(
        &self,
        binding: &FileDropBinding,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropGrant> {
        self.update_binding(records::SET_FILE_DROP_BINDING, binding, metadata)
    }

    /// Withdraws a destination while preserving transfers it has already accepted.
    ///
    /// Supply a disabled binding at a fresh epoch, or retry the same withdrawal.
    ///
    /// # Errors
    ///
    /// Returns an error for missing negotiation, an invalid binding, or an unsuccessful control exchange.
    pub fn withdraw_file_drop_binding(
        &self,
        binding: &FileDropBinding,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropGrant> {
        if !self.withdraw {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "file-drop-withdraw-v1 was not negotiated",
            ));
        }
        file_drop::FileDropBindingOperation::Withdraw.validate(binding, binding.surface_id)?;
        self.update_binding(records::WITHDRAW_FILE_DROP_BINDING, binding, metadata)
    }

    fn update_binding(
        &self,
        kind: u16,
        binding: &FileDropBinding,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropGrant> {
        self.require_file_drop_profile()?;
        let reply = self.request(kind, binding.surface_id, binding.payload()?, metadata)?;
        if let Some(record) = reply {
            expect_record(&record, records::FILE_DROP_BOUND, binding.surface_id)?;
            let grant =
                FileDropGrant::decode(binding.surface_id, &Value::Map(decoded_payload(&record)?))?;
            validate_binding_grant(binding, &grant)?;
            return Ok(grant);
        }
        Ok(offline_grant(binding))
    }

    /// Accept an offer and allocate an independent bulk transfer.
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot issue the request, the acceptance is invalid or
    /// refused, or the presenter returns an invalid acceptance reply.
    pub fn accept_file_drop(
        &self,
        acceptance: AcceptFileDrop,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropAccepted> {
        self.require_file_drop_profile()?;
        let reply = self.request(
            records::ACCEPT_FILE_DROP,
            acceptance.binding.drop_id,
            acceptance.payload()?,
            metadata,
        )?;
        if let Some(record) = reply {
            expect_record(
                &record,
                records::FILE_DROP_ACCEPTED,
                acceptance.binding.drop_id,
            )?;
            return Ok(FileDropAccepted::decode(
                acceptance.binding.drop_id,
                &Value::Map(decoded_payload(&record)?),
            )?);
        }
        Ok(FileDropAccepted {
            drop_id: acceptance.binding.drop_id,
            transfer_id: acceptance.transfer_id,
            transfer_generation: acceptance.transfer_generation,
            open_timeout_us: file_drop::DEFAULT_FILE_TRANSFER_IDLE_US,
        })
    }

    /// Confirm an acceptance on this session before opening its first bulk connection.
    ///
    /// If the correlated acceptance reply is late, query the same drop. Only the exact
    /// transfer in its initial accepted state authorizes the first open. The timeout
    /// bounds each reply wait and never establishes acceptance by itself. This operation
    /// requires a live session. It never resumes through a different control owner.
    ///
    /// # Errors
    ///
    /// Returns an error for a closed session, conflicting status, missing status reply,
    /// or a timeout outside `(0, 60s]`.
    pub fn confirm_file_drop_acceptance(
        &self,
        acceptance: AcceptFileDrop,
        metadata: &RequestMetadata,
        timeout: Duration,
    ) -> io::Result<()> {
        self.require_file_drop_profile()?;
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(invalid_input(
                "file acceptance reply timeout must be in (0, 60s]",
            ));
        }
        let drop_id = acceptance.binding.drop_id;
        let call = |kind, reply_kind, payload, metadata: &RequestMetadata| {
            let id = self.next_request()?;
            let mut envelope = messages::Envelope::correlated(id, payload)?;
            metadata.apply(&mut envelope)?;
            let reply = self.control.request_wait(
                id,
                kind,
                drop_id,
                &envelope.encode()?,
                Some((timeout, reply_kind)),
            )?;
            if let Some(record) = &reply {
                if record.record_type == messages::ERROR {
                    return Err(presenter_error(&record.body)?);
                }
                expect_record(record, reply_kind, drop_id)?;
            }
            Ok(reply)
        };
        match call(
            records::ACCEPT_FILE_DROP,
            records::FILE_DROP_ACCEPTED,
            acceptance.payload()?,
            metadata,
        ) {
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "offline sessions cannot confirm file acceptance",
                ));
            }
            Ok(Some(record)) => {
                let reply =
                    FileDropAccepted::decode(drop_id, &Value::Map(decoded_payload(&record)?))?;
                if reply.transfer_id != acceptance.transfer_id
                    || reply.transfer_generation != acceptance.transfer_generation
                {
                    return Err(invalid_data(
                        "file acceptance reply names a different transfer",
                    ));
                }
                return Ok(());
            }
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {}
            Err(err) => return Err(err),
        }
        let query = QueryFileDrop { drop_id };
        let record = call(
            records::QUERY_FILE_DROP,
            records::FILE_DROP_STATUS,
            query.payload()?,
            &RequestMetadata::default(),
        )?
        .ok_or_else(|| invalid_data("missing file acceptance status"))?;
        let status = FileDropStatus::decode(drop_id, &Value::Map(decoded_payload(&record)?))?;
        if status.state != file_drop::FileDropState::Accepted
            || status.transfer_id != acceptance.transfer_id
            || status.generation != acceptance.transfer_generation
            || status.committed_offset != 0
            || status.result.is_some()
        {
            return Err(invalid_data(
                "file status does not confirm initial acceptance",
            ));
        }
        Ok(())
    }

    /// Cancel the offer identified by its binding tuple.
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot issue the cancellation or the presenter refuses
    /// it or returns an invalid reply.
    pub fn cancel_file_drop(
        &self,
        cancellation: CancelFileDrop,
        metadata: &RequestMetadata,
    ) -> io::Result<()> {
        self.require_file_drop_profile()?;
        let reply = self.request(
            records::CANCEL_FILE_DROP,
            cancellation.binding.drop_id,
            cancellation.payload()?,
            metadata,
        )?;
        if let Some(record) = reply {
            if record.record_type == messages::OK {
                expect_empty_ok(&record)?;
            } else {
                expect_record(
                    &record,
                    records::FILE_DROP_CANCELLED,
                    cancellation.binding.drop_id,
                )?;
                CancelFileDrop::decode(
                    "FILE_DROP_CANCELLED",
                    cancellation.binding.drop_id,
                    &Value::Map(decoded_payload(&record)?),
                )?;
            }
        }
        Ok(())
    }

    /// Request a replacement connection generation at a committed offset.
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot issue the request, the advance is invalid or
    /// refused, or the reply is malformed.
    pub fn advance_file_transfer(
        &self,
        advance: AdvanceFileTransfer,
        metadata: &RequestMetadata,
    ) -> io::Result<file_drop::FileTransferAdvanced> {
        self.require_file_drop_profile()?;
        let reply = self.request(
            records::ADVANCE_FILE_TRANSFER,
            advance.transfer_id,
            advance.payload()?,
            metadata,
        )?;
        if let Some(record) = reply {
            expect_record(
                &record,
                records::FILE_TRANSFER_ADVANCED,
                advance.transfer_id,
            )?;
            return Ok(file_drop::FileTransferAdvanced::decode(
                advance.transfer_id,
                &Value::Map(decoded_payload(&record)?),
            )?);
        }
        Ok(file_drop::FileTransferAdvanced {
            transfer_id: advance.transfer_id,
            generation: advance.new_generation,
            committed_offset: advance.committed_offset,
            open_timeout_us: file_drop::DEFAULT_FILE_TRANSFER_IDLE_US,
        })
    }

    /// Read the state and final basename of this drop.
    ///
    /// # Errors
    ///
    /// Returns an error for an offline session, an unavailable or refused query, or a reply
    /// that cannot be decoded for this drop.
    pub fn query_file_drop(
        &self,
        query: QueryFileDrop,
        metadata: &RequestMetadata,
    ) -> io::Result<FileDropStatus> {
        self.require_file_drop_profile()?;
        let reply = self
            .request(
                records::QUERY_FILE_DROP,
                query.drop_id,
                query.payload()?,
                metadata,
            )?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "offline sessions have no file-drop status",
                )
            })?;
        expect_record(&reply, records::FILE_DROP_STATUS, query.drop_id)?;
        Ok(FileDropStatus::decode(
            query.drop_id,
            &Value::Map(decoded_payload(&reply)?),
        )?)
    }

    /// Open the authenticated bulk lane for an accepted generation.
    ///
    /// # Errors
    ///
    /// Returns an error for a closed session, missing profile, invalid resume offset or credit,
    /// nonce generation failure, or unsuccessful transport establishment or authentication.
    pub fn open_incoming_file_transfer(
        &self,
        request: IncomingFileTransferRequest,
    ) -> io::Result<IncomingFileTransfer> {
        self.require_file_drop_profile()?;
        if request.resume_offset > request.declared_length {
            return Err(invalid_input(
                "file-transfer resume offset exceeds file length",
            ));
        }
        let mut nonce = [0; file_drop::FILE_TRANSFER_NONCE_BYTES];
        random_bytes(&mut nonce)?;
        let mut open = FileTransferOpen {
            session_id: self.session_id,
            context_id: request.context_id,
            surface_id: request.surface_id,
            producer_epoch: request.producer_epoch,
            grant_generation: request.grant_generation,
            surface_generation: request.surface_generation,
            drop_id: request.drop_id,
            transfer_id: request.transfer_id,
            transfer_generation: request.transfer_generation,
            resume_offset: request.resume_offset,
            maximum_record_body: request.maximum_record_body,
            maximum_body_bytes: request.maximum_body_bytes,
            maximum_records: request.maximum_records,
            client_nonce: nonce,
            authentication_tag: [0; file_drop::FILE_TRANSFER_TAG_BYTES],
        };
        open.sign(&vivid_protocol::auth::ChannelKey::new(
            *self.channel_key.expose(),
        ));
        let mut connection = if let Some(directory) = &self.trace_dir {
            Connection::trace(
                &directory.join(format!(
                    "file-drop-{}-{}-{}.ndjson",
                    request.drop_id,
                    request.transfer_id,
                    request.transfer_generation.get()
                )),
                ConnectionKind::FileTransfer,
            )?
        } else if matches!(&self.control, ControlPlane::Offline { .. }) {
            Connection::sink(ConnectionKind::FileTransfer)?
        } else if let Some(factory) = &self.connection_factory {
            factory.open(ConnectionKind::FileTransfer, Some(LaneClass::Bulk))?
        } else {
            Connection::open(
                self.bulk
                    .as_ref()
                    .ok_or_else(|| invalid_input("missing Vivid bulk endpoint"))?,
                ConnectionKind::FileTransfer,
            )?
        };
        connection.set_receive_body_limit(request.maximum_record_body)?;
        connection.write_record(
            records::FILE_TRANSFER_OPEN,
            0,
            request.transfer_id,
            &zeroize::Zeroizing::new(open.encode()?),
        )?;
        let offline = matches!(&self.control, ControlPlane::Offline { .. });
        let (reader, writer) = if offline {
            (None, connection.writer())
        } else {
            let reply = connection.read_record()?;
            if reply.record_type == messages::ERROR {
                return Err(presenter_error(&reply.body)?);
            }
            expect_record(&reply, records::FILE_TRANSFER_ACCEPTED, request.transfer_id)?;
            let accepted = FileTransferAccepted::decode(&reply.body)?;
            if accepted.transfer_id != request.transfer_id
                || accepted.transfer_generation != request.transfer_generation
                || accepted.resume_offset != request.resume_offset
            {
                return Err(invalid_data(
                    "FILE_TRANSFER_ACCEPTED returned a different complete identity",
                ));
            }
            let (reader, writer) = connection.split()?;
            (Some(reader), writer)
        };
        Ok(IncomingFileTransfer {
            reader,
            writer,
            request,
            committed_path_allowed: self.paths,
            flow: FileTransferFlow::new(
                request.transfer_generation,
                request.resume_offset,
                vivid_protocol::file_drop::FileCredit {
                    maximum_body_bytes: request.maximum_body_bytes,
                    maximum_records: request.maximum_records,
                },
            )?,
        })
    }

    fn require_file_drop_profile(&self) -> io::Result<()> {
        self.lifecycle.ensure_active()?;
        if self.enabled {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "file-drop-v1 was not negotiated",
            ))
        }
    }
}

fn validate_binding_grant(requested: &FileDropBinding, grant: &FileDropGrant) -> io::Result<()> {
    if grant.producer_epoch != requested.producer_epoch
        || grant.context_id != requested.context_id
        || grant.surface_id != requested.surface_id
        || grant.surface_generation != requested.surface_generation
    {
        return Err(invalid_data(
            "FILE_DROP_BOUND returned a different complete binding identity",
        ));
    }
    if requested.disabled() {
        if grant.state != FileDropBindingState::Disabled
            || grant.grant_generation != FileDropGrantGeneration::ZERO
        {
            return Err(invalid_data(
                "disabled file-drop binding returned a live grant",
            ));
        }
    } else if grant.state == FileDropBindingState::Enabled
        && (grant.grant_generation == FileDropGrantGeneration::ZERO
            || grant.destination != requested.destination
            || grant.maximum_file_bytes > requested.maximum_file_bytes
            || grant.maximum_pending_offers > requested.maximum_pending_offers
            || grant.maximum_active_transfers > requested.maximum_active_transfers
            || grant.maximum_record_body > requested.maximum_record_body
            || grant.acceptance_timeout_us > requested.acceptance_timeout_us
            || grant.idle_timeout_us > requested.idle_timeout_us)
    {
        return Err(invalid_data(
            "FILE_DROP_BOUND did not narrow requested limits",
        ));
    }
    Ok(())
}

fn offline_grant(binding: &FileDropBinding) -> FileDropGrant {
    FileDropGrant {
        producer_epoch: binding.producer_epoch,
        grant_generation: if binding.disabled() {
            FileDropGrantGeneration::ZERO
        } else {
            FileDropGrantGeneration::ONE
        },
        context_id: binding.context_id,
        surface_id: binding.surface_id,
        surface_generation: binding.surface_generation,
        state: if binding.disabled() {
            FileDropBindingState::Disabled
        } else {
            FileDropBindingState::Enabled
        },
        destination: binding.destination,
        maximum_file_bytes: binding.maximum_file_bytes,
        maximum_pending_offers: binding.maximum_pending_offers,
        maximum_active_transfers: binding.maximum_active_transfers,
        maximum_record_body: binding.maximum_record_body,
        acceptance_timeout_us: binding.acceptance_timeout_us,
        idle_timeout_us: binding.idle_timeout_us,
        reason: 0,
    }
}

fn expect_empty_ok(record: &vivid_protocol::wire::Record) -> io::Result<()> {
    let payload = decoded_payload(record)?;
    if !payload.is_empty() {
        return Err(invalid_data("malformed OK reply"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vivid_protocol::file_drop::FileCredit;
    use vivid_protocol::wire::RecordHeader;

    #[test]
    fn refused_data_preserves_the_resume_offset_and_record_credit() {
        let request = IncomingFileTransferRequest {
            context_id: 1,
            surface_id: 0,
            producer_epoch: FileDropEpoch::ONE,
            grant_generation: FileDropGrantGeneration::ONE,
            surface_generation: SurfaceGeneration::ZERO,
            drop_id: 2,
            transfer_id: 3,
            transfer_generation: FileTransferGeneration::ONE,
            resume_offset: 4,
            declared_length: 6,
            maximum_record_body: 1024,
            maximum_body_bytes: 64,
            maximum_records: 1,
        };
        let mut records = Vec::new();
        for (sequence, data) in [(1, &b"abc"[..]), (2, &b"xy"[..])] {
            let prefix = file_drop::file_data_prefix(request.resume_offset, data.len()).unwrap();
            records.extend(
                RecordHeader {
                    body_length: u32::try_from(prefix.len() + data.len()).unwrap(),
                    record_type: records::FILE_DATA,
                    flags: 0,
                    object_id: request.transfer_id,
                    sequence,
                }
                .encode(),
            );
            records.extend(prefix);
            records.extend(data);
        }
        let connection = Connection::from_streams(
            io::Cursor::new(records),
            io::sink(),
            ConnectionKind::FileTransfer,
        )
        .unwrap();
        let (reader, writer) = connection.split().unwrap();
        let mut transfer = IncomingFileTransfer {
            reader: Some(reader),
            writer,
            request,
            flow: FileTransferFlow::new(
                request.transfer_generation,
                request.resume_offset,
                FileCredit {
                    maximum_body_bytes: request.maximum_body_bytes,
                    maximum_records: request.maximum_records,
                },
            )
            .unwrap(),
            committed_path_allowed: false,
        };
        assert_eq!(
            transfer.read_event().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(transfer.next_offset(), 4);
        assert_eq!(
            transfer.read_event().unwrap(),
            IncomingFileTransferEvent::Data {
                offset: 4,
                bytes: b"xy".to_vec(),
            }
        );
        assert_eq!(transfer.next_offset(), request.declared_length);
    }
}
