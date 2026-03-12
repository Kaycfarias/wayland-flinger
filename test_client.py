#!/usr/bin/env python3
"""
Minimal TCP client to verify wayland-flinger is streaming frames.
Connects to the server and prints received messages.
"""
import socket
import struct
import sys

HOST = "127.0.0.1"
PORT = 9867

MSG_TYPES = {
    1: "SurfaceCreated",
    2: "SurfaceDestroyed",
    3: "Frame",
    4: "Input",
    5: "Hello",
}

def recv_exact(sock, n):
    data = b""
    while len(data) < n:
        chunk = sock.recv(n - len(data))
        if not chunk:
            raise ConnectionError("Connection closed")
        data += chunk
    return data

def main():
    print(f"Connecting to {HOST}:{PORT}...")
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.connect((HOST, PORT))
    print("Connected! Waiting for messages...\n")

    frame_count = 0
    try:
        while True:
            # Read MessageHeader: msg_type(1) + surface_id(4) + payload_len(4) = 9 bytes
            header = recv_exact(sock, 9)
            msg_type = header[0]
            surface_id = struct.unpack_from("<I", header, 1)[0]
            payload_len = struct.unpack_from("<I", header, 5)[0]

            type_name = MSG_TYPES.get(msg_type, f"Unknown({msg_type})")

            # Read payload
            payload = recv_exact(sock, payload_len) if payload_len > 0 else b""

            if msg_type == 5:  # Hello
                magic = payload[:4].decode("ascii", errors="replace")
                version = struct.unpack_from("<I", payload, 4)[0]
                print(f"[Hello] magic={magic} version={version}")
            elif msg_type == 1:  # SurfaceCreated
                w = struct.unpack_from("<I", payload, 0)[0]
                h = struct.unpack_from("<I", payload, 4)[0]
                print(f"[SurfaceCreated] surface_id={surface_id} size={w}x{h}")
            elif msg_type == 2:  # SurfaceDestroyed
                print(f"[SurfaceDestroyed] surface_id={surface_id}")
            elif msg_type == 3:  # Frame
                fw = struct.unpack_from("<I", payload, 0)[0]
                fh = struct.unpack_from("<I", payload, 4)[0]
                uncomp = struct.unpack_from("<I", payload, 8)[0]
                compressed_size = payload_len - 12
                frame_count += 1
                ratio = compressed_size / uncomp * 100 if uncomp > 0 else 0
                print(
                    f"[Frame #{frame_count}] surface={surface_id} "
                    f"{fw}x{fh} compressed={compressed_size}B "
                    f"uncompressed={uncomp}B ratio={ratio:.1f}%"
                )
            else:
                print(f"[{type_name}] surface_id={surface_id} payload={payload_len}B")

    except KeyboardInterrupt:
        print(f"\n\nTotal frames received: {frame_count}")
    except ConnectionError as e:
        print(f"\nDisconnected: {e}")
    finally:
        sock.close()

if __name__ == "__main__":
    main()
