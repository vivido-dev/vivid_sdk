//! Per-display mediation of native drag offer streams.

// Rust guideline compliant 2026-10-07
use super::*;
use std::{ops::Range, os::fd::AsFd as _};

#[derive(Default)]
pub(super) struct Drags {
    issued: Vec<IssuedWriter>,
    jobs: Vec<Drag>,
    refused: u64,
}

impl Drags {
    pub(super) fn revoke(&mut self) {
        self.jobs.clear();
    }

    pub(super) fn receive(
        &mut self,
        source: &WlDataSource,
        offer: ClientDragOffer,
        mime: String,
        fd: OwnedFd,
    ) {
        let (Some(owner), Some(destination)) = (source.client(), offer.resource.client()) else {
            return;
        };
        self.issued.retain(IssuedWriter::pending);
        if self.issued.len() >= MAX_TRANSFERS {
            self.refused = self.refused.saturating_add(1);
            return;
        }
        let Ok(output) = nonblocking_writer(fd) else {
            return;
        };
        let Ok((reader, writer)) = UnixStream::pair() else {
            return;
        };
        if reader.set_nonblocking(true).is_err() {
            return;
        }
        let reader = Arc::new(reader);
        self.issued.push(IssuedWriter {
            owner: owner.clone(),
            reader: reader.clone(),
        });
        self.jobs.push(Drag {
            input: CopyReader(reader),
            output,
            owner,
            destination,
            offer,
            bytes: vec![0; IO_BUDGET].into_boxed_slice(),
            pending: 0..0,
            last_progress: Instant::now(),
        });
        source.send(mime, writer.as_fd());
    }

    pub(super) fn poll(&mut self) {
        self.jobs.retain_mut(Drag::step);
        self.issued.retain(IssuedWriter::pending);
    }

    pub(super) fn account(&self, usage: &mut ResourceUsage) {
        usage.drag_jobs = self.jobs.len();
        usage.drag_source_endpoints = self.issued.len();
        usage.drag_io_descriptors = self.issued.len() + self.jobs.len();
        usage.drag_buffered_bytes = self.jobs.iter().map(|job| job.pending.len()).sum();
        usage.drag_refusals = self.refused;
    }
}

struct Drag {
    input: CopyReader,
    output: File,
    owner: Client,
    destination: Client,
    offer: ClientDragOffer,
    bytes: Box<[u8]>,
    pending: Range<usize>,
    last_progress: Instant,
}

impl Drag {
    // Service at most one chunk per dispatch. Backpressure leaves the unconsumed
    // range in place and stops further source reads until the destination drains.
    fn step(&mut self) -> bool {
        if self.last_progress.elapsed() >= TRANSFER_TIMEOUT
            || self.offer.cancelled()
            || disconnected(&self.owner)
            || disconnected(&self.destination)
        {
            return false;
        }
        if self.pending.is_empty() {
            match self.input.0.as_ref().read(&mut self.bytes) {
                Ok(0) => return false,
                Ok(count) => {
                    self.pending = 0..count;
                    self.last_progress = Instant::now();
                }
                Err(error) => return retry(&error),
            }
        }
        match self.output.write(&self.bytes[self.pending.clone()]) {
            Ok(0) => false,
            Ok(count) => {
                self.pending.start += count;
                self.last_progress = Instant::now();
                true
            }
            Err(error) => retry(&error),
        }
    }
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}
