use std::collections::{HashMap, HashSet};
#[cfg(feature = "gbm-support")]
use std::os::fd::AsFd;
use std::sync::mpsc;

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Fourcc, Format, Modifier};
use smithay::delegate_compositor;
use smithay::delegate_data_device;
use smithay::delegate_dmabuf;
use smithay::delegate_output;
use smithay::delegate_primary_selection;
use smithay::delegate_seat;
use smithay::delegate_shm;
use smithay::delegate_viewporter;
use smithay::delegate_xdg_decoration;
use smithay::delegate_xdg_shell;
use smithay::backend::input::TouchSlot;
use smithay::input::pointer::CursorImageStatus;
use smithay::input::touch::{
    DownEvent as TouchDownEvent, MotionEvent as TouchMotionEvent, UpEvent as TouchUpEvent,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Output, PhysicalProperties, Subpixel};
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer;
use smithay::reexports::wayland_server::protocol::wl_seat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle, Resource};
use smithay::utils::{Serial, Size, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    CompositorClientState, CompositorHandler, CompositorState,
};
pub use smithay::wayland::compositor::BufferAssignment;
use smithay::wayland::dmabuf::{
    DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
#[cfg(feature = "gbm-support")]
use smithay::wayland::dmabuf::DmabufFeedbackBuilder;
use smithay::wayland::output::OutputHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::shell::xdg::decoration::{
    XdgDecorationHandler, XdgDecorationState,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode;
use tracing::{debug, info, warn};

use crate::capture::{capture_surface, CapturedFrame, SurfaceId, SurfaceTracker};
#[cfg(feature = "gbm-support")]
use crate::capture::{capture_dmabuf, GbmDevice};
#[cfg(not(feature = "gbm-support"))]
use crate::capture::GbmDevice;
use crate::network::NetCommand;

/// Main compositor state.
pub struct App {
    pub display_handle: DisplayHandle,
    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: DmabufGlobal,
    pub xdg_shell_state: XdgShellState,
    pub seat_state: SeatState<Self>,
    pub seat: Seat<Self>,
    pub output: Output,
    pub surface_tracker: SurfaceTracker,
    pub gbm_device: Option<GbmDevice>,
    pub net_tx: mpsc::SyncSender<NetCommand>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub xdg_decoration_state: XdgDecorationState,
    pub viewporter_state: ViewporterState,
    /// Surfaces used as cursor images — skip capturing these.
    cursor_surfaces: HashSet<u64>,
    /// Previous raw pixels per surface for delta encoding.
    prev_frames: HashMap<SurfaceId, Vec<u8>>,
    /// Last frame content hash per surface — skip sending if unchanged.
    last_frame_hash: HashMap<SurfaceId, u64>,
}

impl App {
    pub fn new(display: &Display<Self>, net_tx: mpsc::SyncSender<NetCommand>) -> Self {
        let dh = display.handle();

        let compositor_state = CompositorState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);

        // DMA-BUF: discover render node and advertise with device feedback
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_formats = [Fourcc::Argb8888, Fourcc::Xrgb8888, Fourcc::Abgr8888, Fourcc::Xbgr8888];
        let formats: Vec<Format> = dmabuf_formats
            .iter()
            .flat_map(|&code| [
                Format { code, modifier: Modifier::Invalid }, // implicit — driver picks
                Format { code, modifier: Modifier::Linear },
            ])
            .collect();
        #[cfg(feature = "gbm-support")]
        let dmabuf_global = match find_render_device() {
            Some(dev) => {
                info!(device = dev, "Using render device for DMA-BUF feedback");
                let feedback = DmabufFeedbackBuilder::new(dev, formats.clone())
                    .build()
                    .expect("Failed to build DMA-BUF feedback");
                dmabuf_state.create_global_with_default_feedback::<Self>(&dh, &feedback)
            }
            None => {
                warn!("No render node found, DMA-BUF v3 only (EGL apps may not work)");
                dmabuf_state.create_global::<Self>(&dh, formats)
            }
        };
        #[cfg(not(feature = "gbm-support"))]
        let dmabuf_global = {
            warn!("GBM support disabled — DMA-BUF v3 only");
            dmabuf_state.create_global::<Self>(&dh, formats)
        };

        let xdg_shell_state = XdgShellState::new::<Self>(&dh);

        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);

        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "wayland-flinger");

        // Add keyboard and pointer capabilities so clients don't hang waiting for them.
        seat.add_keyboard(Default::default(), 200, 25)
            .expect("Failed to init keyboard");
        seat.add_pointer();
        seat.add_touch();

        // Create a virtual output so clients know the screen dimensions.
        let output = Output::new(
            "WFNG-1".to_string(),
            PhysicalProperties {
                size: Size::from((0, 0)),
                subpixel: Subpixel::Unknown,
                make: "wayland-flinger".to_string(),
                model: "virtual".to_string(),
            },
        );
        let mode = smithay::output::Mode {
            size: Size::from((1920, 1080)),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
        output.set_preferred(mode);
        output.create_global::<Self>(&dh);

        // Open GBM device for DMA-BUF import+map
        #[cfg(feature = "gbm-support")]
        let gbm_device = open_gbm_device();
        #[cfg(not(feature = "gbm-support"))]
        let gbm_device: Option<GbmDevice> = None;

        Self {
            display_handle: dh,
            compositor_state,
            shm_state,
            dmabuf_state,
            dmabuf_global,
            xdg_shell_state,
            seat_state,
            seat,
            output,
            surface_tracker: SurfaceTracker::new(),
            gbm_device,
            net_tx,
            data_device_state,
            primary_selection_state,
            xdg_decoration_state,
            viewporter_state,
            cursor_surfaces: HashSet::new(),
            prev_frames: HashMap::new(),
            last_frame_hash: HashMap::new(),
        }
    }

    /// Update the output resolution to match the Android client's screen.
    pub fn set_resolution(&mut self, width: u32, height: u32) {
        let mode = smithay::output::Mode {
            size: Size::from((width as i32, height as i32)),
            refresh: 60_000,
        };
        self.output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
        self.output.set_preferred(mode);

        // Reconfigure all existing toplevels to the new size.
        let toplevels: Vec<_> = self
            .xdg_shell_state
            .toplevel_surfaces()
            .to_vec();
        for surface in toplevels {
            surface.with_pending_state(|state| {
                state.size = Some(Size::from((width as i32, height as i32)));
            });
            surface.send_configure();
        }
    }

    /// Handle a touch-down: native Wayland touch event.
    pub fn touch_down(&mut self, slot: u32, x: f64, y: f64) {
        let serial = SERIAL_COUNTER.next_serial();
        let time = current_millis();
        let location = (x, y).into();
        let focus = self.find_surface_under(x, y);

        let touch = self.seat.get_touch().unwrap();
        touch.down(
            self,
            focus,
            &TouchDownEvent {
                slot: TouchSlot::from(Some(slot)),
                location,
                serial,
                time,
            },
        );
        touch.frame(self);
    }

    /// Handle a touch-move: native Wayland touch motion.
    pub fn touch_move(&mut self, slot: u32, x: f64, y: f64) {
        let time = current_millis();
        let location = (x, y).into();
        let focus = self.find_surface_under(x, y);

        let touch = self.seat.get_touch().unwrap();
        touch.motion(
            self,
            focus,
            &TouchMotionEvent {
                slot: TouchSlot::from(Some(slot)),
                location,
                time,
            },
        );
        touch.frame(self);
    }

    /// Handle a touch-up: native Wayland touch release.
    pub fn touch_up(&mut self, slot: u32) {
        let serial = SERIAL_COUNTER.next_serial();
        let time = current_millis();

        let touch = self.seat.get_touch().unwrap();
        touch.up(
            self,
            &TouchUpEvent {
                slot: TouchSlot::from(Some(slot)),
                serial,
                time,
            },
        );
        touch.frame(self);
    }

    /// Find the top-level surface under the given coordinates.
    /// Returns (WlSurface, surface_origin) for pointer focus.
    fn find_surface_under(&self, _x: f64, _y: f64) -> Option<(WlSurface, smithay::utils::Point<f64, smithay::utils::Logical>)> {
        // In our simple case, all toplevels are fullscreen at (0,0).
        // Pick the first one.
        self.xdg_shell_state
            .toplevel_surfaces()
            .first()
            .map(|tl| (tl.wl_surface().clone(), (0.0, 0.0).into()))
    }
}

// -- Per-client state --

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {
        debug!("Client initialized");
    }
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        debug!("Client disconnected");
    }
}

// -- Compositor handler: this is where buffer interception happens --

impl CompositorHandler for App {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        // Skip cursor surfaces — they're tiny icons, not app content.
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            surface.id().hash(&mut h);
            h.finish()
        };
        if self.cursor_surfaces.contains(&key) {
            send_frame_callbacks(surface);
            return;
        }

        // Get or assign a surface ID
        let surface_id = self.surface_tracker.get_or_insert(surface);

        // Try DMA-BUF (via GBM) first, then fall back to SHM
        #[cfg(feature = "gbm-support")]
        let raw = capture_dmabuf(surface, surface_id, self.gbm_device.as_ref())
            .or_else(|| capture_surface(surface, surface_id));
        #[cfg(not(feature = "gbm-support"))]
        let raw = capture_surface(surface, surface_id);

        if let Some(raw) = raw {
            // Delta encode: XOR current pixels with previous frame
            let (data_to_compress, is_delta) = match self.prev_frames.get(&surface_id) {
                Some(prev) if prev.len() == raw.pixels.len() => {
                    let delta: Vec<u8> = raw.pixels.iter()
                        .zip(prev.iter())
                        .map(|(&a, &b)| a ^ b)
                        .collect();
                    (delta, true)
                }
                _ => (raw.pixels.clone(), false),
            };
            self.prev_frames.insert(surface_id, raw.pixels);

            let uncompressed_size = data_to_compress.len() as u32;
            let compressed_data = lz4_flex::compress_prepend_size(&data_to_compress);

            // Hash dedup: skip if compressed data is identical to last send
            let hash = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                compressed_data.hash(&mut h);
                h.finish()
            };
            let prev_hash = self.last_frame_hash.insert(surface_id, hash);
            if prev_hash != Some(hash) {
                let frame = CapturedFrame {
                    surface_id,
                    width: raw.width,
                    height: raw.height,
                    compressed_data,
                    uncompressed_size,
                    is_delta,
                };
                let _ = self.net_tx.try_send(NetCommand::Frame(frame));
            }
        }

        // Fire frame callbacks so the client submits its next frame.
        send_frame_callbacks(surface);
    }
}

impl AsMut<CompositorState> for App {
    fn as_mut(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }
}

// -- SHM handler --

impl BufferHandler for App {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for App {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

// -- XDG Shell handler --

impl XdgShellHandler for App {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // Configure the surface to match the current output resolution.
        let (w, h) = self
            .output
            .current_mode()
            .map(|m| (m.size.w, m.size.h))
            .unwrap_or((1920, 1080));

        surface.with_pending_state(|state| {
            state.size = Some(Size::from((w, h)));
        });
        surface.send_configure();

        let wl_surface = surface.wl_surface().clone();
        let sid = self.surface_tracker.get_or_insert(&wl_surface);
        info!(surface_id = sid, width = w, height = h, "New toplevel");

        let _ = self.net_tx.send(NetCommand::SurfaceCreated {
            surface_id: sid,
            width: w as u32,
            height: h as u32,
        });
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        surface.send_configure().ok();
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        // No grab handling for now
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        _positioner: PositionerState,
        token: u32,
    ) {
        surface.send_repositioned(token);
        surface.send_configure().ok();
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let wl_surface = surface.wl_surface().clone();
        if let Some(sid) = self.surface_tracker.remove(&wl_surface) {
            info!(surface_id = sid, "Toplevel destroyed");
            let _ = self.net_tx.send(NetCommand::SurfaceDestroyed { surface_id: sid });
        }
    }
}

// -- Seat handler --

impl SeatHandler for App {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&WlSurface>) {}

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        use std::hash::{Hash, Hasher};
        match image {
            CursorImageStatus::Surface(ref surface) => {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                surface.id().hash(&mut h);
                self.cursor_surfaces.insert(h.finish());
            }
            _ => {}
        }
    }
}

// -- DMA-BUF handler --

impl DmabufHandler for App {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        _dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        // We accept all DMA-BUFs — we read from them via mmap in the commit path.
        let _ = notifier.successful::<Self>();
    }
}

// -- Output handler --

impl OutputHandler for App {}

// -- Selection / Data Device / Primary Selection handlers --

impl SelectionHandler for App {
    type SelectionUserData = ();
}

impl ClientDndGrabHandler for App {}
impl ServerDndGrabHandler for App {}

impl DataDeviceHandler for App {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl PrimarySelectionHandler for App {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

// -- XDG Decoration handler --

impl XdgDecorationHandler for App {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        // Tell the client to draw its own decorations (client-side).
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ClientSide);
        });
        toplevel.send_configure();
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ClientSide);
        });
        toplevel.send_configure();
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ClientSide);
        });
        toplevel.send_configure();
    }
}

// -- Delegate macros --

delegate_compositor!(App);
delegate_shm!(App);
delegate_dmabuf!(App);
delegate_xdg_shell!(App);
delegate_seat!(App);
delegate_output!(App);
delegate_data_device!(App);
delegate_primary_selection!(App);
delegate_xdg_decoration!(App);
delegate_viewporter!(App);

/// Drain and fire all pending frame callbacks on a surface so clients keep
/// submitting new frames.
fn send_frame_callbacks(surface: &WlSurface) {
    use smithay::wayland::compositor::with_states;
    use smithay::wayland::compositor::SurfaceAttributes;

    let millis = current_millis();

    with_states(surface, |data| {
        let mut guard = data.cached_state.get::<SurfaceAttributes>();
        let attrs = guard.current();
        let callbacks: Vec<_> = std::mem::take(&mut attrs.frame_callbacks);
        for cb in callbacks {
            cb.done(millis);
        }
    });
}

fn current_millis() -> u32 {
    use std::time::SystemTime;
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u32
}

/// Find the first DRM render node and return its dev_t.
#[cfg(feature = "gbm-support")]
fn find_render_device() -> Option<libc::dev_t> {
    for i in 128..136 {
        let path = format!("/dev/dri/renderD{i}");
        if let Ok(file) = std::fs::File::open(&path) {
            if let Ok(stat) = rustix::fs::fstat(file.as_fd()) {
                info!(path, rdev = stat.st_rdev, "Found render node");
                return Some(stat.st_rdev);
            }
        }
    }
    None
}

/// Open a GBM device on the first available render node.
#[cfg(feature = "gbm-support")]
fn open_gbm_device() -> Option<GbmDevice> {
    for i in 128..136 {
        let path = format!("/dev/dri/renderD{i}");
        if let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(&path) {
            match gbm::Device::new(file) {
                Ok(dev) => {
                    info!(path, "Opened GBM device");
                    return Some(dev);
                }
                Err(e) => warn!(path, error = %e, "Failed to create GBM device"),
            }
        }
    }
    warn!("No GBM device available — tiled DMA-BUF capture disabled");
    None
}
