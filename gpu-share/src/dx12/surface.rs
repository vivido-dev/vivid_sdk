//! One revocable Windows scene surface. GUI writes and samples use the same immediate context.

use super::*;

struct Destination {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    context: ID3D11DeviceContext4,
    retirement: Option<Reading>,
    budget: Dx12FrameBudget,
    ready: bool,
    last_completed: u64,
    progress: Instant,
}

impl Destination {
    fn new(
        pool: &Dx12FramePool,
        ticket: &Dx12PendingFrame,
        device: &ID3D11Device,
    ) -> io::Result<Self> {
        let charge = pool.reserve()?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: ticket.width,
            Height: ticket.height,
            Format: ticket.format,
            ArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        // SAFETY: descriptors match the validated ticket and out-pointers are live.
        unsafe {
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or_else(|| io::Error::other("missing GUI texture"))?;
            let mut view = None;
            device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            let mut fence = None;
            device
                .cast::<ID3D11Device5>()?
                .CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence)?;
            Ok(Self {
                texture,
                view: view.ok_or_else(|| io::Error::other("missing GUI view"))?,
                context: device.GetImmediateContext()?.cast()?,
                budget: pool.budget.clone(),
                retirement: Some(Reading {
                    _source: None,
                    fence: fence.ok_or_else(|| io::Error::other("missing GUI draw fence"))?,
                    until: 0,
                    device: device.clone(),
                    _permit: charge,
                }),
                ready: false,
                last_completed: 0,
                progress: Instant::now(),
            })
        }
    }
}
impl Drop for Destination {
    fn drop(&mut self) {
        if let Some(read) = self.retirement.take()
            && read.in_flight()
        {
            self.budget
                .readers
                .lock()
                .expect("GPU retirement mutex")
                .push(read);
        }
    }
}

struct State {
    retired: bool,
    failed: bool,
    pending: Option<Dx12PendingFrame>,
    repaint: bool,
    dest: Option<Destination>,
}

/// One owner and geometry generation. The surface holds at most one pending export,
/// one reusable GUI texture and one final-draw fence.
pub struct Dx12Surface {
    pool: Dx12FramePool,
    size: [u32; 2],
    state: Mutex<State>,
}
impl std::fmt::Debug for Dx12Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dx12Surface")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}
impl Dx12Surface {
    /// Creates a generation with fixed physical dimensions.
    pub fn new(pool: Dx12FramePool, size: [u32; 2]) -> Self {
        Self {
            pool,
            size,
            state: Mutex::new(State {
                retired: false,
                failed: false,
                pending: None,
                repaint: false,
                dest: None,
            }),
        }
    }
    /// Export pool for the native producer worker.
    pub fn pool(&self) -> &Dx12FramePool {
        &self.pool
    }

    /// Hands one ticket to the GUI; stale, wrong-size, and concurrent offers are dropped.
    pub fn offer(&self, ticket: Dx12PendingFrame) -> bool {
        // Input and native event delivery must not wait for the GUI driver.
        let Ok(mut state) = self.state.try_lock() else {
            return false;
        };
        if state.retired
            || state.failed
            || state.pending.is_some()
            || ticket.layout().0 != self.size
            || !Arc::ptr_eq(&ticket.generation, &self.pool.generation)
        {
            return false;
        }
        state.pending = Some(ticket);
        true
    }
    /// Whether another paint is needed to resolve an outstanding export.
    pub fn pending(&self) -> bool {
        self.state
            .try_lock()
            .map_or(true, |state| state.pending.is_some())
    }
    /// Whether GPUI should redraw to adopt a ticket or retry a saturated draw queue.
    pub fn needs_redraw(&self) -> bool {
        let state = self.state.lock().expect("Windows surface mutex");
        state.pending.is_some() || state.repaint
    }
    /// Whether a prior import or draw failed and the owner should switch to readback.
    pub fn failed(&self) -> bool {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::WouldBlock) => return false,
            Err(std::sync::TryLockError::Poisoned(_)) => return true,
        };
        if state
            .pending
            .as_ref()
            .is_some_and(|ticket| Instant::now() >= ticket.deadline)
        {
            state.failed = true;
            state.pending = None;
            state.dest = None;
        }
        state.failed
    }
    /// Whether a GUI texture is available for sampling.
    pub fn ready(&self) -> bool {
        self.state
            .lock()
            .expect("Windows surface mutex")
            .dest
            .as_ref()
            .is_some_and(|d| d.ready)
    }
    /// Revokes even retained scenes synchronously; submitted work remains charged.
    pub fn retire(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.retired = true;
        state.pending = None;
        state.dest = None;
    }

    /// Runs the sampling callback against the current GUI texture and fences that draw.
    ///
    /// # Safety
    /// The caller must serialize access to this immediate context on its graphics thread.
    /// The callback must enqueue its sample on this device's immediate context before returning.
    pub unsafe fn draw(
        &self,
        device: &ID3D11Device,
        sample: &mut dyn FnMut(&ID3D11ShaderResourceView, [u32; 2]) -> io::Result<()>,
    ) {
        let mut state = self.state.lock().expect("Windows surface mutex");
        if state.retired || state.failed {
            return;
        }
        // SAFETY: the caller owns the immediate context for the entire callback.
        if let Err(_error) = unsafe { self.draw_locked(&mut state, device, sample) } {
            #[cfg(feature = "test-util")]
            eprintln!("Windows shared-frame draw failed: {_error}");
            state.failed = true;
            state.pending = None;
            state.dest = None;
        }
    }
    unsafe fn draw_locked(
        &self,
        state: &mut State,
        device: &ID3D11Device,
        sample: &mut dyn FnMut(&ID3D11ShaderResourceView, [u32; 2]) -> io::Result<()>,
    ) -> io::Result<()> {
        if let Some(ticket) = &state.pending {
            if Instant::now() >= ticket.deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "GUI import expired",
                ));
            }
            // A withheld first frame needs neither a GUI allocation nor queued work.
            // SAFETY: immutable query on the ticket's retained fence.
            if state.dest.is_none() && unsafe { ticket.producer_fence.GetCompletedValue() } == 0 {
                return Ok(());
            }
            if state.dest.is_none() {
                match Destination::new(&self.pool, ticket, device) {
                    Ok(dest) => state.dest = Some(dest),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
        }
        let Some(dest) = &mut state.dest else {
            return Ok(());
        };
        let receipt = dest.retirement.as_mut().expect("live GUI receipt");
        if &receipt.device != device {
            return Err(invalid("GUI device replaced"));
        }
        // SAFETY: read-only health query on a retained device.
        unsafe {
            device.GetDeviceRemovedReason()?;
        }
        // Bound commands retained by a stalled GUI queue. Two frames accommodate a
        // normal render/present overlap; another draw is retried on the next UI tick.
        // SAFETY: immutable query on this destination's own fence.
        let completed = unsafe { receipt.fence.GetCompletedValue() };
        if completed == u64::MAX {
            return Err(io::Error::other("GUI draw device lost"));
        }
        if completed == receipt.until || completed != dest.last_completed {
            dest.progress = Instant::now();
            dest.last_completed = completed;
        } else if dest.progress.elapsed() >= GPU_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "GUI draw retirement timed out",
            ));
        }
        if receipt.until.saturating_sub(completed) >= 2 {
            state.repaint = true;
            return Ok(());
        }
        state.repaint = false;
        // No wrap: u64::MAX is reserved for device removal by D3D11.
        receipt.until = receipt
            .until
            .checked_add(1)
            .filter(|n| *n != u64::MAX)
            .ok_or_else(|| io::Error::other("GUI draw revision exhausted"))?;
        let result = (|| {
            if let Some(ticket) = &mut state.pending {
                // SAFETY: exclusively using this GUI device's immediate context.
                if unsafe { self.pool.try_import(ticket, &dest.texture)? } {
                    #[cfg(feature = "test-util")]
                    if let Some((id, record)) = ticket.import_probe.take() {
                        record(id);
                    }
                    state.pending = None;
                    dest.ready = true;
                }
            }
            if dest.ready {
                sample(&dest.view, self.size)?;
            }
            Ok(())
        })();
        // Fence both the copy and sampling, including a partially failed draw.
        // SAFETY: the fence is private to this destination, on the same context.
        unsafe {
            dest.context.Signal(&receipt.fence, receipt.until)?;
            dest.context.Flush();
        }
        result
    }
}

#[cfg(feature = "gui")]
impl gpui::WindowsSurface for Dx12Surface {
    unsafe fn draw(
        &self,
        device: &ID3D11Device,
        sample: &mut dyn FnMut(&ID3D11ShaderResourceView, [u32; 2]) -> io::Result<()>,
    ) {
        // SAFETY: the scene renderer guarantees immediate-context ownership and synchronous recording.
        unsafe {
            self.draw(device, sample);
        }
    }
}
