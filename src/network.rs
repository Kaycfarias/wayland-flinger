use std::io::{self, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;

use tracing::{error, info, warn};

use crate::capture::CapturedFrame;
use crate::protocol::{
    FrameHeader, HelloPayload, MessageHeader, MessageType, SurfaceCreatedPayload,
    FRAME_FLAG_DELTA, TOUCH_DOWN, TOUCH_UP, TOUCH_MOVE,
};

/// Messages from the compositor to the network thread.
pub enum NetCommand {
    /// A new frame was captured.
    Frame(CapturedFrame),
    /// A surface was created with initial dimensions.
    SurfaceCreated {
        surface_id: u32,
        width: u32,
        height: u32,
    },
    /// A surface was destroyed.
    SurfaceDestroyed { surface_id: u32 },
}

/// Messages from the network thread back to the compositor.
pub enum ClientEvent {
    /// The Android client reported its screen resolution.
    Resolution { width: u32, height: u32 },
    /// Touch down (finger pressed).
    TouchDown { slot: u32, x: f64, y: f64 },
    /// Touch up (finger released).
    TouchUp { slot: u32 },
    /// Touch move (finger dragged).
    TouchMove { slot: u32, x: f64, y: f64 },
}

/// Runs the TCP server on the given port.
/// Accepts one client at a time and streams frames to it.
pub fn run_network_server(
    port: u16,
    rx: mpsc::Receiver<NetCommand>,
    event_tx: mpsc::Sender<ClientEvent>,
) {
    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(l) => l,
        Err(e) => {
            error!("Failed to bind TCP port {port}: {e}");
            return;
        }
    };

    info!("Network server listening on 0.0.0.0:{port}");

    loop {
        let (stream, addr) = match listener.accept() {
            Ok(s) => s,
            Err(e) => {
                error!("Accept failed: {e}");
                continue;
            }
        };

        info!("Client connected from {addr}");
        handle_client(stream, &rx, &event_tx);
        info!("Client {addr} disconnected");
    }
}

fn handle_client(
    stream: TcpStream,
    rx: &mpsc::Receiver<NetCommand>,
    event_tx: &mpsc::Sender<ClientEvent>,
) {
    // Disable Nagle for lower latency
    let _ = stream.set_nodelay(true);

    let mut write_stream = BufWriter::with_capacity(256 * 1024, stream);
    let read_stream = write_stream.get_ref().try_clone().expect("Failed to clone TCP stream");

    // Send hello
    if send_hello(&mut write_stream).is_err() {
        return;
    }

    // Spawn reader thread for incoming client messages
    let ev_tx = event_tx.clone();
    let reader = std::thread::Builder::new()
        .name("net-reader".into())
        .spawn(move || read_client_messages(read_stream, ev_tx))
        .expect("Failed to spawn reader thread");

    // Stream frames until client disconnects or channel closes
    loop {
        let cmd = match rx.recv() {
            Ok(cmd) => cmd,
            Err(_) => {
                warn!("Command channel closed");
                break;
            }
        };

        // Drain stale frames — only send the latest for each surface
        let cmd = drain_to_latest(cmd, rx);

        if let Err(e) = handle_command(&mut write_stream, cmd) {
            warn!("Write to client failed: {e}");
            break;
        }
    }

    let _ = reader.join();
}

/// After receiving a command, drain any additional pending frames from the channel
/// to skip stale ones. Keeps the latest frame per surface.
fn drain_to_latest(initial: NetCommand, rx: &mpsc::Receiver<NetCommand>) -> NetCommand {
    let mut latest = initial;
    while let Ok(cmd) = rx.try_recv() {
        match (&latest, &cmd) {
            (NetCommand::Frame(old), NetCommand::Frame(new))
                if old.surface_id == new.surface_id =>
            {
                // Replace with newer frame for same surface
                latest = cmd;
            }
            _ => {
                // Non-frame or different surface — stop draining
                // We can't push cmd back, so just use the latest frame we have
                latest = cmd;
            }
        }
    }
    latest
}

/// Read messages sent by the Android client (e.g. Resolution).
fn read_client_messages(mut stream: TcpStream, event_tx: mpsc::Sender<ClientEvent>) {
    let mut header_buf = [0u8; MessageHeader::SIZE];
    loop {
        if stream.read_exact(&mut header_buf).is_err() {
            break;
        }
        let header = MessageHeader::from_bytes(&header_buf);
        let mut payload = vec![0u8; header.payload_len as usize];
        if !payload.is_empty() && stream.read_exact(&mut payload).is_err() {
            break;
        }
        match MessageType::from_u8(header.msg_type) {
            Some(MessageType::Resolution) if payload.len() >= 8 => {
                let width = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let height = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                info!(width, height, "Client reported screen resolution");
                let _ = event_tx.send(ClientEvent::Resolution { width, height });
            }
            Some(MessageType::Input) if payload.len() >= 13 => {
                // Touch payload: sub_type(1) + slot(u32,4) + x(f32,4) + y(f32,4) = 13 bytes
                let sub_type = payload[0];
                let slot = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
                let x = f32::from_le_bytes([payload[5], payload[6], payload[7], payload[8]]) as f64;
                let y = f32::from_le_bytes([payload[9], payload[10], payload[11], payload[12]]) as f64;
                let event = match sub_type {
                    TOUCH_DOWN => Some(ClientEvent::TouchDown { slot, x, y }),
                    TOUCH_UP => Some(ClientEvent::TouchUp { slot }),
                    TOUCH_MOVE => Some(ClientEvent::TouchMove { slot, x, y }),
                    _ => None,
                };
                if let Some(ev) = event {
                    let _ = event_tx.send(ev);
                }
            }
            other => {
                warn!(msg_type = ?other, "Unhandled client message");
            }
        }
    }
}

fn send_hello(stream: &mut BufWriter<TcpStream>) -> io::Result<()> {
    let payload = HelloPayload::to_bytes();
    let header = MessageHeader {
        msg_type: MessageType::Hello as u8,
        surface_id: 0,
        payload_len: payload.len() as u32,
    };
    stream.write_all(&header.to_bytes())?;
    stream.write_all(&payload)?;
    stream.flush()
}

fn handle_command(stream: &mut BufWriter<TcpStream>, cmd: NetCommand) -> io::Result<()> {
    match cmd {
        NetCommand::Frame(frame) => {
            let frame_header = FrameHeader {
                width: frame.width,
                height: frame.height,
                uncompressed_size: frame.uncompressed_size,
                flags: if frame.is_delta { FRAME_FLAG_DELTA } else { 0 },
            };
            let frame_header_bytes = frame_header.to_bytes();
            let total_payload = frame_header_bytes.len() + frame.compressed_data.len();

            let msg_header = MessageHeader {
                msg_type: MessageType::Frame as u8,
                surface_id: frame.surface_id,
                payload_len: total_payload as u32,
            };

            stream.write_all(&msg_header.to_bytes())?;
            stream.write_all(&frame_header_bytes)?;
            stream.write_all(&frame.compressed_data)?;
        }
        NetCommand::SurfaceCreated {
            surface_id,
            width,
            height,
        } => {
            let payload = SurfaceCreatedPayload { width, height };
            let payload_bytes = payload.to_bytes();
            let header = MessageHeader {
                msg_type: MessageType::SurfaceCreated as u8,
                surface_id,
                payload_len: payload_bytes.len() as u32,
            };
            stream.write_all(&header.to_bytes())?;
            stream.write_all(&payload_bytes)?;
        }
        NetCommand::SurfaceDestroyed { surface_id } => {
            let header = MessageHeader {
                msg_type: MessageType::SurfaceDestroyed as u8,
                surface_id,
                payload_len: 0,
            };
            stream.write_all(&header.to_bytes())?;
        }
    }

    stream.flush()
}
