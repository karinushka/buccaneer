use crate::cooler::DeviceSnapshot;
use crate::error::{BuccaneerError, BuccaneerResult};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

pub const DEFAULT_SOCKET_PATH: &str = "/tmp/buccaneer.socket";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RegulatorState {
    pub name: String,
    pub target: f32,
    pub temp_history: Vec<(f64, f64)>,
    pub fan_history: Vec<u64>,
    pub status_text: String,
    #[serde(default)]
    pub associated_devices: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AppState {
    pub regulators: Vec<RegulatorState>,
    pub global_snapshot: DeviceSnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum ServerMessage {
    StateSnapshot(AppState),
    Error(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum ClientMessage {
    SetTarget { regulator_idx: usize, target: f32 },
    GetState,
    Quit,
}

/// Binds a UNIX domain socket, removing any stale socket file and restricting mode to `0600`.
pub fn bind_socket<P: AsRef<Path>>(path: P) -> BuccaneerResult<UnixListener> {
    let p = path.as_ref();
    if p.exists() {
        // Probe if an active daemon is already listening on this socket.
        match UnixStream::connect(p) {
            Ok(_) => {
                return Err(BuccaneerError::Ipc(format!(
                    "Daemon is already running on socket {:?}",
                    p
                )));
            }
            Err(_) => {
                warn!("Removing stale socket file at {:?}", p);
                let _ = fs::remove_file(p);
            }
        }
    }

    let listener = UnixListener::bind(p)?;

    let perms = fs::Permissions::from_mode(0o600);
    if let Err(e) = fs::set_permissions(p, perms) {
        warn!("Failed to set 0600 permissions on socket {:?}: {}", p, e);
    }

    info!("UNIX IPC server bound to {:?}", p);
    Ok(listener)
}

/// Serializes a message as a newline-terminated JSON line.
pub fn serialize_message<M: Serialize>(msg: &M) -> BuccaneerResult<String> {
    let mut json = serde_json::to_string(msg)?;
    json.push('\n');
    Ok(json)
}

/// Writes a pre-serialized JSON frame and flushes the underlying writer.
pub fn write_frame<W: Write>(writer: &mut W, frame: &[u8]) -> BuccaneerResult<()> {
    writer.write_all(frame)?;
    writer.flush()?;
    Ok(())
}

/// Sends a serializable message as a line-delimited JSON string over a writer.
pub fn send_message<W: Write, M: Serialize>(writer: &mut W, msg: &M) -> BuccaneerResult<()> {
    let json = serialize_message(msg)?;
    write_frame(writer, json.as_bytes())
}

/// Reads a single line-delimited JSON message from a buffered reader.
pub fn receive_message<R: BufRead, M: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> BuccaneerResult<Option<M>> {
    let mut line = String::new();
    let bytes_read = reader.read_line(&mut line)?;
    if bytes_read == 0 {
        return Ok(None); // EOF / Disconnected
    }
    let msg: M = serde_json::from_str(line.trim())?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::create_temp_dir;
    use std::io::BufReader;
    use std::thread;

    #[test]
    fn test_stale_socket_cleanup() {
        let (_guard, dir_path) = create_temp_dir("ipc");
        let socket_path = dir_path.join("test_stale.sock");

        fs::write(&socket_path, "dummy data").unwrap();
        assert!(socket_path.exists());

        let listener = bind_socket(&socket_path);
        assert!(listener.is_ok());
        assert!(socket_path.exists());
    }

    #[test]
    fn test_multi_daemon_lockout() {
        let (_guard, dir_path) = create_temp_dir("ipc");
        let socket_path = dir_path.join("test_lockout.sock");

        let _listener = bind_socket(&socket_path).expect("First bind should succeed");

        let second_bind = bind_socket(&socket_path);
        assert!(matches!(second_bind, Err(BuccaneerError::Ipc(_))));
        let err_msg = second_bind.err().unwrap().to_string();
        assert!(err_msg.contains("Daemon is already running"));
    }

    #[test]
    fn test_client_server_roundtrip() {
        let (_guard, dir_path) = create_temp_dir("ipc");
        let socket_path = dir_path.join("test_roundtrip.sock");
        let socket_path_clone = socket_path.clone();

        let listener = bind_socket(&socket_path).expect("Bind should succeed");

        let server_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("Should accept connection");
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            let cmd: Option<ClientMessage> =
                receive_message(&mut reader).expect("Should read command");
            assert_eq!(cmd, Some(ClientMessage::GetState));

            let state = AppState {
                regulators: vec![RegulatorState {
                    name: "Test Loop".to_string(),
                    target: 45.0,
                    temp_history: vec![(0.0, 42.0)],
                    fan_history: vec![50],
                    status_text: "OK".to_string(),
                    associated_devices: vec!["Mock Device".to_string()],
                }],
                global_snapshot: DeviceSnapshot::default(),
            };
            send_message(&mut stream, &ServerMessage::StateSnapshot(state))
                .expect("Should send state");
        });

        let mut client_stream =
            UnixStream::connect(&socket_path_clone).expect("Client should connect");
        send_message(&mut client_stream, &ClientMessage::GetState).expect("Should send GetState");

        let mut client_reader = BufReader::new(client_stream.try_clone().unwrap());
        let resp: Option<ServerMessage> =
            receive_message(&mut client_reader).expect("Should receive response");

        match resp {
            Some(ServerMessage::StateSnapshot(state)) => {
                assert_eq!(state.regulators.len(), 1);
                assert_eq!(state.regulators[0].target, 45.0);
            }
            other => panic!("Expected StateSnapshot, got {:?}", other),
        }

        server_thread.join().unwrap();
    }
}
