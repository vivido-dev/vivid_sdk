//! A private, revocable Metal dependency for an outstanding producer revision.
use super::*;
use objc2_metal::MTLCommandBufferStatus;

#[derive(Debug)]
enum State {
    Offered,
    Waiting(Arc<OnceLock<bool>>),
    Finished,
    Cancelled,
    Failed,
}

pub(super) struct Handoff {
    pub(super) signal: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    state: Mutex<State>,
}

impl Handoff {
    pub(super) fn new(
        slot: &OnceLock<Option<Retained<ProtocolObject<dyn MTLSharedEvent>>>>,
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> io::Result<Self> {
        let signal = slot
            .get_or_init(|| device.newSharedEvent())
            .clone()
            .ok_or_else(|| io::Error::other("Metal import event unavailable"))?;
        Ok(Self {
            signal,
            state: Mutex::new(State::Offered),
        })
    }

    pub(super) fn finish(&self) -> io::Result<bool> {
        let mut state = self.state.lock().expect("Metal import state");
        match &*state {
            State::Waiting(retired) => match retired.get() {
                Some(true) => {}
                Some(false) => {
                    return Err(io::Error::other("private Metal import failed"));
                }
                None => return Ok(false),
            },
            State::Cancelled | State::Failed => {
                return Err(io::Error::other("private Metal import unavailable"));
            }
            State::Offered | State::Finished => {}
        }
        *state = State::Finished;
        Ok(true)
    }

    pub(super) fn cancel(&self, id: u64) {
        let mut state = self.state.lock().expect("Metal import state");
        if matches!(*state, State::Waiting(_)) {
            // This only retires a wait-only command. It cannot authorize reading the mapping:
            // the separate producer event, WGPU submission and renderer health still gate that.
            self.signal.setSignaledValue(id);
        }
        *state = State::Cancelled;
    }
}

/// The original mapping and submission deadline, offered to the GUI before sampling is safe.
#[derive(Clone, Debug)]
pub struct PendingImport(pub(super) Arc<Frame>, pub(super) Instant);

impl PendingImport {
    /// Size of the exact producer mapping bound to this ticket.
    pub fn size(&self) -> [u32; 2] {
        self.0.size()
    }

    /// Arms one private Metal queue if the export is still outstanding. Returns true only when
    /// this call prequeued a GPU dependency. Ready, expired, superseded and repeated offers
    /// require no submission. No wait is encoded on the presentation queue.
    ///
    /// # Errors
    /// Returns an error if Metal cannot create a native command on the mapping's device.
    pub fn prepare(&self) -> io::Result<bool> {
        let frame = &self.0;
        let Some(import) = &frame.handoff else {
            return Ok(false);
        };
        let mut state = import.state.lock().expect("Metal import state");
        if !matches!(*state, State::Offered)
            || self.1.elapsed() >= GPU_TIMEOUT
            || frame._storage.allocation().ready.signaledValue() >= frame.id
        {
            return Ok(false);
        }
        let command = CVMetalTextureGetTexture(&frame._storage.allocation().texture)
            .and_then(|texture| texture.device().newCommandQueue())
            .and_then(|queue| queue.commandBuffer());
        let Some(command) = command else {
            *state = State::Failed;
            return Err(io::Error::other("private Metal import queue unavailable"));
        };
        command.encodeWaitForEvent_value(ProtocolObject::from_ref(&*import.signal), frame.id);
        let retired = Arc::new(OnceLock::new());
        let status = retired.clone();
        let complete = block2::RcBlock::new(
            move |buffer: ptr::NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                // SAFETY: Metal supplies the live command buffer during its completion callback.
                let completed =
                    unsafe { buffer.as_ref() }.status() == MTLCommandBufferStatus::Completed;
                let _ = status.set(completed);
            },
        );
        // SAFETY: Metal copies this correctly typed block before submission. It owns only
        // a thread-safe completion cell and does not retain the frame, storage or device.
        unsafe {
            command.addCompletedHandler(block2::RcBlock::as_ptr(&complete));
        }
        command.commit();
        *state = State::Waiting(retired);
        Ok(true)
    }
}
