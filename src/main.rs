mod capture;
mod compositor;
mod network;
mod protocol;

use std::sync::{mpsc, Arc};
use std::time::Duration;

use compositor::{App, ClientState};
use network::{run_network_server, ClientEvent, NetCommand};

use smithay::reexports::wayland_server::{Display, ListeningSocket};
use tracing::info;

const WAYLAND_SOCKET: &str = "wayland-flinger-0";
const TCP_PORT: u16 = 9867;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wayland_flinger=debug".into()),
        )
        .init();

    info!("wayland-flinger v{}", env!("CARGO_PKG_VERSION"));

    // Channel from compositor → network thread (bounded to limit backpressure)
    let (net_tx, net_rx) = mpsc::sync_channel::<NetCommand>(2);
    // Channel from network thread → compositor (client events)
    let (event_tx, event_rx) = mpsc::channel::<ClientEvent>();

    // Start network server in a background thread
    std::thread::Builder::new()
        .name("net-server".into())
        .spawn(move || {
            run_network_server(TCP_PORT, net_rx, event_tx);
        })?;

    // Create the Wayland display
    let mut display: Display<App> = Display::new()?;
    let mut state = App::new(&display, net_tx);

    // Listen for Wayland clients
    let listener = ListeningSocket::bind(WAYLAND_SOCKET)?;
    info!(socket = WAYLAND_SOCKET, "Wayland socket listening");
    info!(
        "Set WAYLAND_DISPLAY={WAYLAND_SOCKET} in your apps to connect"
    );

    let mut clients = Vec::new();

    // Simple polling event loop
    loop {
        // Accept new Wayland clients
        if let Some(stream) = listener.accept()? {
            info!("New Wayland client connected");
            let client = display
                .handle()
                .insert_client(stream, Arc::new(ClientState::default()))?;
            clients.push(client);
        }

        // Dispatch Wayland protocol messages
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;

        // Handle events from the Android client
        while let Ok(event) = event_rx.try_recv() {
            match event {
                ClientEvent::Resolution { width, height } => {
                    info!(width, height, "Updating output resolution");
                    state.set_resolution(width , height);
                }
                ClientEvent::TouchDown { slot, x, y } => {
                    state.touch_down(slot, x, y);
                }
                ClientEvent::TouchUp { slot } => {
                    state.touch_up(slot);
                }
                ClientEvent::TouchMove { slot, x, y } => {
                    state.touch_move(slot, x, y);
                }
            }
        }

        // Don't spin at 100% CPU — sleep a bit.
        // A real compositor would use calloop with fd-based polling.
        std::thread::sleep(Duration::from_millis(1));
    }
}
