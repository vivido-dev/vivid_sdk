//! Producer-side admission of terminal input on a dedicated native Unix connection.

use std::io;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;

use vivid_protocol::identity::{ContextIdentity, PresenterInstanceId, SessionIdentity};
use vivid_protocol::revision::{ChannelGeneration, InputEpoch, TargetGeneration};
use vivid_protocol::terminal_input::{
    Accepted, Binding, Delivery, Lane, Operation, Receiver, Record, Released, Sender,
};
use vivid_protocol::time::Monotonic;
use vivid_protocol::wire::{ConnectionWriter, Endpoint, RecordHeader};

use crate::{ConnectionKind, ProducerConfig, Session, SessionEvent, invalid_data};

/// One ordered notification at the application's input boundary.
#[non_exhaustive]
#[derive(Debug)]
pub enum TerminalInputEvent {
    /// Apply a complete input event.
    Input(Delivery),
    /// Release only the listed physical keys.
    Release(Released),
}

/// A bounded authenticated terminal-input lane with one application reader.
///
/// The session is dedicated to terminal input. Poll this guard on the application input thread
/// and apply notifications synchronously. Dropping the guard closes the transport. Call
/// [`Self::retire`] first if the application and its held-key state will outlive it.
#[derive(Debug)]
pub struct TerminalInputLane {
    session: Session,
    context: ContextIdentity,
    target: TargetGeneration,
    scope: Lane,
    receiver: Receiver,
    incoming: mpsc::Receiver<Record>,
    outgoing: mpsc::SyncSender<Record>,
    writer: ConnectionWriter,
    failed: Arc<AtomicBool>,
    started: Instant,
    epoch: InputEpoch,
    bound: bool,
    active: bool,
}

impl TerminalInputLane {
    /// Authenticate the lane on a dedicated native Unix terminal-input session.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal-input profile, dedicated endpoint, or lane is unavailable.
    pub fn connect(config: ProducerConfig) -> io::Result<Self> {
        if config.endpoint_control != config.endpoint_interactive
            || config
                .endpoint_interactive
                .as_deref()
                .and_then(|address| Endpoint::parse(address).ok())
                .is_none_or(|endpoint| endpoint.as_unix().is_none())
        {
            return Err(unavailable());
        }
        let session = Session::connect(config)?;
        if session.trace_dir.is_some() {
            return Err(unavailable());
        }
        let info = session.info();
        let context = SessionIdentity::new(PresenterInstanceId(info.session_tag), info.session_id)
            .and_then(|identity| identity.context(info.root_context_id))
            .map_err(|error| invalid_data(error.to_string()))?;
        let target = info.target_generation;
        let scope = scope(context, target)?;
        let (mut connection, offline, maximum_body) = session.open_interactive_connection(
            ChannelGeneration::ONE.get(),
            vivid_protocol::registry::TERMINAL_INPUT,
        )?;
        if offline {
            return Err(unavailable());
        }
        connection
            .set_receive_body_limit(maximum_body.min(vivid_protocol::terminal_input::MAX_BODY))?;
        let (mut reader, writer) = connection.split()?;
        // Room for a full receipt window and interleaved grant lifecycle records. Full queues
        // retire the connection so input cannot accumulate behind a stalled application.
        const QUEUE: usize = 2 * vivid_protocol::terminal_input::MAX_IN_FLIGHT as usize;
        let (send_incoming, incoming) = mpsc::sync_channel(QUEUE);
        let (outgoing, receive_outgoing) = mpsc::sync_channel::<Record>(QUEUE);
        let failed = Arc::new(AtomicBool::new(false));
        let read_failed = failed.clone();
        let read_writer = writer.clone();
        let profiles = info.accepted_profiles.clone();
        thread::Builder::new()
            .name("vivid-terminal-input-rx".into())
            .spawn(move || {
                while let Ok(record) = reader.read_record() {
                    let header = RecordHeader {
                        body_length: u32::try_from(record.body.len())
                            .expect("bounded terminal input"),
                        record_type: record.record_type,
                        flags: record.flags,
                        object_id: record.object_id,
                        sequence: record.sequence,
                    };
                    let body = zeroize::Zeroizing::new(record.body);
                    let Ok(record) = Record::decode(
                        &header,
                        &body,
                        ConnectionKind::Lane,
                        &profiles,
                        Sender::Presenter,
                    ) else {
                        break;
                    };
                    if send_incoming.try_send(record).is_err() {
                        break;
                    }
                }
                read_failed.store(true, Ordering::Release);
                let _ = read_writer.shutdown();
            })?;
        let write_failed = failed.clone();
        let write_writer = writer.clone();
        if let Err(error) = thread::Builder::new()
            .name("vivid-terminal-input-tx".into())
            .spawn(move || {
                for record in receive_outgoing {
                    let Ok(body) = record.encode() else { break };
                    let body = zeroize::Zeroizing::new(body);
                    if write_writer
                        .write_record(
                            record.record_type(),
                            0,
                            record.grant.binding.context_id,
                            &body,
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                write_failed.store(true, Ordering::Release);
                let _ = write_writer.shutdown();
            })
        {
            let _ = writer.shutdown();
            return Err(error);
        }
        Ok(Self {
            session,
            context,
            target,
            scope,
            receiver: Receiver::new(scope),
            incoming,
            outgoing,
            writer,
            failed,
            started: Instant::now(),
            epoch: InputEpoch::ZERO,
            bound: false,
            active: false,
        })
    }

    /// Request a new grant when no binding or grant is outstanding.
    ///
    /// Returns true if a BIND was queued.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is closed or the bounded transport cannot accept BIND.
    pub fn bind(&mut self) -> io::Result<bool> {
        self.check_transport()?;
        if self.bound {
            return Ok(false);
        }
        self.sync_target()?;
        let target = self.session.info().target_generation;
        if self.target != target {
            let scope = scope(self.context, target)?;
            self.receiver
                .retarget(scope)
                .map_err(|error| invalid_data(error.to_string()))?;
            self.target = target;
            self.scope = scope;
        }
        let epoch = self
            .epoch
            .advance()
            .map_err(|error| invalid_data(error.to_string()))?;
        let info = self.session.info();
        let record = self
            .receiver
            .bind(Binding {
                context_id: info.root_context_id,
                target_generation: info.target_generation,
                epoch,
            })
            .map_err(|error| invalid_data(error.to_string()))?;
        self.send(record)?;
        self.epoch = epoch;
        self.bound = true;
        Ok(true)
    }

    /// Whether a binding attempt or granted binding is outstanding.
    pub fn has_binding(&self) -> bool {
        self.bound
    }

    /// Whether a grant has activated and taken over keyboard delivery.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Apply one available record and enqueue its confirmation after application admission.
    ///
    /// Returns true when a record was consumed. On error, call [`Self::retire`] to clear held keys
    /// and close the lane. Poll regularly even when idle so the watchdog can expire.
    ///
    /// # Errors
    ///
    /// Returns an error if the lane or control session closes, the grant expires, or input is invalid.
    pub fn poll(&mut self, apply: impl FnOnce(TerminalInputEvent)) -> io::Result<bool> {
        self.try_poll(|event| {
            apply(event);
            Ok(())
        })
    }

    /// Apply one record through a fallible admission boundary before confirming it.
    ///
    /// # Errors
    /// Returns an error on failed admission or retirement. Close the lane on error.
    pub fn try_poll(
        &mut self,
        apply: impl FnOnce(TerminalInputEvent) -> io::Result<()>,
    ) -> io::Result<bool> {
        self.check_transport()?;
        self.sync_target()?;
        let now = Monotonic::from_micros(
            u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX),
        );
        if let Some(held) = self.receiver.expire(now) {
            self.active = false;
            self.bound = false;
            apply(TerminalInputEvent::Release(held))?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "terminal input grant expired",
            ));
        }
        let Ok(record) = self.incoming.try_recv() else {
            return Ok(false);
        };
        if self.target != self.session.info().target_generation
            && !matches!(record.operation, Operation::End(_) | Operation::Renew)
        {
            return Err(invalid_data(
                "terminal input arrived for a superseded target",
            ));
        }
        let activates = matches!(record.operation, Operation::Active);
        match self
            .receiver
            .receive(self.scope, record, now)
            .map_err(|error| invalid_data(error.to_string()))?
        {
            Accepted::Progress => self.active |= activates,
            Accepted::Deliver { item, receipt } => {
                apply(TerminalInputEvent::Input(item))?;
                self.send(receipt)?;
            }
            Accepted::Ended { held, confirmation } => {
                self.bound = false;
                self.active = false;
                apply(TerminalInputEvent::Release(held))?;
                if let Some(record) = confirmation {
                    self.send(record)?;
                }
            }
            _ => return Err(invalid_data("unsupported terminal input transition")),
        }
        Ok(true)
    }

    /// Clear held input at the application boundary and close the lane.
    pub fn retire(mut self, release: impl FnOnce(Released)) {
        release(self.receiver.retire());
    }

    fn sync_target(&mut self) -> io::Result<()> {
        for _ in 0..vivid_protocol::terminal_input::MAX_IN_FLIGHT {
            match self.session.take_event()? {
                Some(SessionEvent::TargetChanged(payload)) => {
                    self.session.apply_target_changed(&payload)?;
                }
                Some(_) => {}
                None => break,
            }
        }
        Ok(())
    }

    fn check_transport(&self) -> io::Result<()> {
        self.session.lifecycle.ensure_active()?;
        if self.failed.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "terminal input lane closed",
            ));
        }
        Ok(())
    }

    fn send(&self, record: Record) -> io::Result<()> {
        self.outgoing.try_send(record).map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "terminal input send queue unavailable",
            )
        })
    }
}

impl Drop for TerminalInputLane {
    fn drop(&mut self) {
        let _ = self.writer.shutdown();
    }
}

fn scope(context: ContextIdentity, target: TargetGeneration) -> io::Result<Lane> {
    // A guard owns one session and one connection generation. Its queues cannot outlive it.
    Lane::new(context, ChannelGeneration::ONE, target, NonZeroU64::MIN)
        .map_err(|error| invalid_data(error.to_string()))
}

fn unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "dedicated Unix terminal input is unavailable",
    )
}
