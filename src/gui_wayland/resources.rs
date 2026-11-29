//! Owner-local counts for accepted Wayland connections and their receive queues.

// Rust guideline compliant 2026-10-07
use super::*;
use smithay::wayland::shm::ShmHandler as _;
use std::{fs::File, io::Read, os::fd::AsRawFd, os::unix::net::UnixStream};

/// Resource usage and capacity refusals for one hosted application display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    /// Connections currently owned by this display.
    pub connections: usize,
    /// Live backend protocol objects across accepted connections.
    pub protocol_objects: usize,
    /// Backing bytes reserved by the SHM importer.
    pub shm_bytes: usize,
    /// Backing pools retained directly or by buffers.
    pub shm_pools: usize,
    /// Buffer descriptors retained by the SHM importer.
    pub shm_buffers: usize,
    /// Bytes in owned decoded surface images, excluding the composed canvas.
    pub decoded_surface_bytes: usize,
    /// Bytes retained in pending and committed surrounding text.
    pub surrounding_text_bytes: usize,
    /// Active native clipboard and primary selection jobs.
    pub selection_jobs: usize,
    /// Issued source writers awaiting transfer completion and peer hangup or disconnect.
    pub selection_source_endpoints: usize,
    /// Unique server-side I/O descriptors held by native selection transfers and endpoint records.
    pub selection_io_descriptors: usize,
    /// Payload bytes buffered by copy/paste jobs, excluding platform queues and PNG decoding.
    pub selection_buffered_bytes: usize,
    /// Cumulative native selection requests declined at a job or issued-endpoint limit.
    pub selection_refusals: u64,
    /// Native drag transfers currently relaying bytes on this display.
    pub drag_jobs: usize,
    /// Drag writers still active, queued for delivery, or held by their source client.
    pub drag_source_endpoints: usize,
    /// Source endpoints and receiver-supplied output descriptors retained by the host.
    pub drag_io_descriptors: usize,
    /// Drag bytes read from sources and awaiting delivery to receivers.
    pub drag_buffered_bytes: usize,
    /// Cumulative drag receive requests refused at the issued-endpoint limit.
    pub drag_refusals: u64,
    /// Client DMA-BUFs imported on the display's opt-in import device.
    pub dmabuf_buffers: usize,
    /// Backing bytes of those imported DMA-BUFs, owned by their clients.
    pub dmabuf_bytes: u64,
    /// Commits waiting for client DMA-BUF write fences.
    pub dmabuf_pending_acquires: usize,
    /// Cumulative DMA-BUF imports refused for limits, layout or device support.
    pub dmabuf_refusals: u64,
    /// Client plane descriptors retained by buffer params that have not created a buffer.
    pub dmabuf_pending_planes: usize,
    /// Live explicit-sync timelines imported through `linux-drm-syncobj-v1`.
    pub syncobj_timelines: usize,
    /// Bytes Linux reports queued for receipt on these server-side sockets.
    pub kernel_receive_bytes: u64,
    /// Incoming SCM_RIGHTS descriptors queued on these sockets, when procfs reports all of them.
    pub kernel_receive_descriptors: Option<u64>,
}

impl WaylandHost {
    /// Samples this display's protocol state and Linux socket receive queues.
    ///
    /// The kernel can receive new messages between socket samples. This diagnostic
    /// runs only when called and does not consume messages or duplicate descriptors.
    /// Older kernels and restricted procfs mounts can omit the descriptor count.
    ///
    /// # Errors
    /// Returns an error if the kernel cannot report a socket's queued bytes.
    pub fn resource_usage(&self) -> io::Result<ResourceUsage> {
        let backend = self.display.handle().backend_handle();
        let shm = self
            .state
            .shm_state()
            .usage()
            .expect("nested display initializes bounded SHM");
        let mut usage = ResourceUsage {
            shm_bytes: shm.bytes,
            shm_pools: shm.pools,
            shm_buffers: shm.buffers,
            connections: self.clients.len(),
            decoded_surface_bytes: self.state.scene.decoded_bytes(),
            surrounding_text_bytes: self.state.text_input.context_bytes(),
            kernel_receive_descriptors: Some(0),
            ..ResourceUsage::default()
        };
        if let Some(clipboard) = &self.state.clipboard {
            clipboard.account(&mut usage);
        }
        if let Some(dmabufs) = &self.state.dmabufs {
            dmabufs.account(&mut usage);
        }
        for connection in &self.clients {
            let _ = backend
                .with_all_objects_for(connection.client.id(), |_| usage.protocol_objects += 1);
            usage.kernel_receive_bytes += rustix::io::ioctl_fionread(connection.socket.as_ref())?;
            usage.kernel_receive_descriptors = usage
                .kernel_receive_descriptors
                .and_then(|sum| queued_descriptors(&connection.socket)?.checked_add(sum));
        }
        Ok(usage)
    }
}

fn queued_descriptors(socket: &UnixStream) -> Option<u64> {
    let mut data = String::new();
    File::open(format!("/proc/self/fdinfo/{}", socket.as_raw_fd()))
        .ok()?
        .take(4096)
        .read_to_string(&mut data)
        .ok()?;
    data.lines()
        .find_map(|line| line.strip_prefix("scm_fds:")?.trim().parse().ok())
}
