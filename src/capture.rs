use std::collections::HashMap;
#[cfg(feature = "gbm-support")]
use std::os::fd::BorrowedFd;

#[cfg(feature = "gbm-support")]
use gbm::BufferObjectFlags;
#[cfg(feature = "gbm-support")]
use smithay::backend::allocator::Buffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::wayland::compositor::{with_states, SurfaceAttributes};
#[cfg(feature = "gbm-support")]
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::shm::{with_buffer_contents, BufferData};
use tracing::{debug, warn};

use crate::compositor::BufferAssignment;

/// Type alias for our GBM device (backed by a std::fs::File).
#[cfg(feature = "gbm-support")]
pub type GbmDevice = gbm::Device<std::fs::File>;

#[cfg(not(feature = "gbm-support"))]
pub type GbmDevice = ();

/// Unique ID for each Wayland surface we track.
pub type SurfaceId = u32;

/// A captured frame ready to be sent over the network.
pub struct CapturedFrame {
    pub surface_id: SurfaceId,
    pub width: u32,
    pub height: u32,
    /// LZ4-compressed pixel data (may be delta-encoded).
    pub compressed_data: Vec<u8>,
    /// Size of uncompressed pixel data.
    pub uncompressed_size: u32,
    /// Whether this frame is XOR-delta encoded against the previous.
    pub is_delta: bool,
}

/// Raw captured pixels before delta encoding and compression.
pub struct RawCapture {
    pub surface_id: SurfaceId,
    pub width: u32,
    pub height: u32,
    /// Uncompressed ARGB8888 pixel data (row-major, no stride padding).
    pub pixels: Vec<u8>,
}

/// Tracks surfaces and assigns them numeric IDs.
pub struct SurfaceTracker {
    next_id: SurfaceId,
    /// Map from WlSurface ObjectId hash to our surface ID.
    surfaces: HashMap<u64, SurfaceId>,
}

impl SurfaceTracker {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            surfaces: HashMap::new(),
        }
    }

    /// Get or assign a numeric ID for this surface.
    pub fn get_or_insert(&mut self, surface: &WlSurface) -> SurfaceId {
        let key = surface_key(surface);
        *self.surfaces.entry(key).or_insert_with(|| {
            let id = self.next_id;
            self.next_id += 1;
            debug!(surface_id = id, "New surface tracked");
            id
        })
    }

    /// Remove a surface, returning its ID if it existed.
    pub fn remove(&mut self, surface: &WlSurface) -> Option<SurfaceId> {
        let key = surface_key(surface);
        self.surfaces.remove(&key)
    }

    pub fn get(&self, surface: &WlSurface) -> Option<SurfaceId> {
        let key = surface_key(surface);
        self.surfaces.get(&key).copied()
    }
}

fn surface_key(surface: &WlSurface) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    surface.id().hash(&mut hasher);
    hasher.finish()
}

/// Extract pixel data from a committed surface's SHM buffer, compress it,
/// and return a CapturedFrame.
pub fn capture_surface(surface: &WlSurface, surface_id: SurfaceId) -> Option<RawCapture> {
    with_states(surface, |data| {
        let mut attrs = data.cached_state.get::<SurfaceAttributes>();
        let current = attrs.current();

        let buffer = match &current.buffer {
            Some(BufferAssignment::NewBuffer(buf)) => buf.clone(),
            _ => return None,
        };

        match with_buffer_contents(&buffer, |ptr, len, meta: BufferData| {
            let width = meta.width as u32;
            let height = meta.height as u32;
            let stride = meta.stride as usize;
            let offset = meta.offset as usize;
            let bpp = 4usize; // ARGB8888

            let row_bytes = (width as usize) * bpp;
            let required = offset + (height as usize).saturating_sub(1) * stride + row_bytes;
            if len < required {
                warn!(
                    width,
                    height,
                    stride,
                    offset,
                    len,
                    "Buffer too small for declared dimensions"
                );
                return None;
            }

            // Copy pixel rows, stripping stride padding.
            let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * bpp);
            for y in 0..height as usize {
                let row_start = offset + y * stride;
                let row_end = row_start + row_bytes;
                // SAFETY: ptr is valid for `len` bytes during this closure.
                // We read within bounds (checked above). The client MAY mutate
                // concurrently, but we tolerate torn reads for a streaming use case
                // (visual glitch at worst).
                let row = unsafe { std::slice::from_raw_parts(ptr.add(row_start), row_end - row_start) };
                pixels.extend_from_slice(row);
            }

            Some(RawCapture {
                surface_id,
                width,
                height,
                pixels,
            })
        }) {
            Ok(Some(frame)) => Some(frame),
            Ok(None) => None,
            Err(e) => {
                warn!("Buffer access error: {e}");
                None
            }
        }
    })
}

/// Extract pixel data from a committed surface's DMA-BUF buffer via GBM import+map,
/// compress it, and return a CapturedFrame.
#[cfg(feature = "gbm-support")]
pub fn capture_dmabuf(
    surface: &WlSurface,
    surface_id: SurfaceId,
    gbm: Option<&GbmDevice>,
) -> Option<RawCapture> {
    let gbm = gbm?;

    with_states(surface, |data| {
        let mut attrs = data.cached_state.get::<SurfaceAttributes>();
        let current = attrs.current();

        let buffer = match &current.buffer {
            Some(BufferAssignment::NewBuffer(buf)) => buf.clone(),
            _ => return None,
        };

        let dmabuf = match get_dmabuf(&buffer) {
            Ok(dmabuf) => dmabuf.clone(),
            Err(_) => return None, // Not a DMA-BUF — let SHM path handle it
        };

        let size = dmabuf.size();
        let width = size.w as u32;
        let height = size.h as u32;
        let format = dmabuf.format();
        let bpp = 4usize;
        let row_bytes = width as usize * bpp;

        // Collect plane info from the Dmabuf
        let num_planes = dmabuf.num_planes() as u32;
        let fds: Vec<BorrowedFd<'_>> = dmabuf.handles().collect();
        let strides: Vec<u32> = dmabuf.strides().collect();
        let offsets: Vec<u32> = dmabuf.offsets().collect();

        // Build the 4-element arrays GBM expects
        let mut fd_arr: [Option<BorrowedFd<'_>>; 4] = [None, None, None, None];
        let mut stride_arr = [0i32; 4];
        let mut offset_arr = [0i32; 4];
        for i in 0..fds.len().min(4) {
            fd_arr[i] = Some(fds[i]);
            stride_arr[i] = strides.get(i).copied().unwrap_or(0) as i32;
            offset_arr[i] = offsets.get(i).copied().unwrap_or(0) as i32;
        }

        let gbm_format = gbm::Format::try_from(format.code as u32).ok()?;
        let gbm_modifier = gbm::Modifier::from(u64::from(format.modifier));

        // Import the DMA-BUF into GBM — this handles tiled formats
        let bo = match gbm.import_buffer_object_from_dma_buf_with_modifiers::<()>(
            num_planes,
            fd_arr,
            width,
            height,
            gbm_format,
            BufferObjectFlags::empty(),
            stride_arr,
            offset_arr,
            gbm_modifier,
        ) {
            Ok(bo) => bo,
            Err(e) => {
                warn!("GBM import failed: {e}");
                return None;
            }
        };

        // Map the entire buffer — GBM detiles automatically
        let pixels = match bo.map(0, 0, width, height, |mapped| {
            let stride = mapped.stride() as usize;
            let buf = mapped.buffer();
            let mut pixels = Vec::with_capacity(height as usize * row_bytes);
            for y in 0..height as usize {
                let row_start = y * stride;
                let row_end = row_start + row_bytes;
                if row_end <= buf.len() {
                    pixels.extend_from_slice(&buf[row_start..row_end]);
                }
            }
            pixels
        }) {
            Ok(pixels) => pixels,
            Err(e) => {
                warn!("GBM map failed: {e}");
                return None;
            }
        };

        if pixels.len() != height as usize * row_bytes {
            warn!(
                expected = height as usize * row_bytes,
                got = pixels.len(),
                "GBM map returned incomplete data"
            );
            return None;
        }

        Some(RawCapture {
            surface_id,
            width,
            height,
            pixels,
        })
    })
}
