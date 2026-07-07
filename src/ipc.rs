use crate::cooler::DeviceSnapshot;
use crate::error::{BuccaneerError, BuccaneerResult};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

pub const DEFAULT_SOCKET_PATH: &str = "/tmp/buccaneer.socket";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RegulatorState {
    pub name: String,
    pub device_name: String,
    pub target: f32,
    pub temp_history: Vec<(f64, f64)>,
    pub fan_history: Vec<u64>,
    pub status_text: String,
    pub all_temperatures: HashMap<String, f32>,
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

/// Binds a UNIX domain socket, proactively cleaning up stale sockets and setting 0600 permissions.
pub fn bind_socket<P: AsRef<Path>>(path: P) -> BuccaneerResult<UnixListener> {
    let p = path.as_ref();
    if p.exists() {
        // Probe if an active daemon is running
        match UnixStream::connect(p) {
            Ok(_) => {
                return Err(BuccaneerError::Config(format!(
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

    let listener = UnixListener::bind(p).map_err(|e| {
        BuccaneerError::Config(format!("Failed to bind UNIX socket {:?}: {}", p, e))
    })?;

    // Restrict permissions to owner only (0600)
    let perms = fs::Permissions::from_mode(0o600);
    if let Err(e) = fs::set_permissions(p, perms) {
        warn!("Failed to set 0600 permissions on socket {:?}: {}", p, e);
    }

    info!("UNIX IPC server bound to {:?}", p);
    Ok(listener)
}

/// Sends a serializable message as a line-delimited JSON string over a writer.
pub fn send_message<W: Write, M: Serialize>(writer: &mut W, msg: &M) -> BuccaneerResult<()> {
    let mut json = serde_json::to_string(msg)
        .map_err(|e| BuccaneerError::Config(format!("JSON serialization failed: {}", e)))?;
    json.push('\n');
    writer
        .write_all(json.as_bytes())
        .map_err(|e| BuccaneerError::Config(format!("Failed to write to socket: {}", e)))?;
    writer
        .flush()
        .map_err(|e| BuccaneerError::Config(format!("Failed to flush socket: {}", e)))?;
    Ok(())
}

/// Reads a single line-delimited JSON message from a buffered reader.
pub fn receive_message<R: BufRead, M: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> BuccaneerResult<Option<M>> {
    let mut line = String::new();
    let bytes_read = reader
        .read_line(&mut line)
        .map_err(|e| BuccaneerError::Config(format!("Failed to read from socket: {}", e)))?;
    if bytes_read == 0 {
        return Ok(None); // EOF / Disconnected
    }
    let msg: M = serde_json::from_str(line.trim())
        .map_err(|e| BuccaneerError::Config(format!("JSON deserialization failed: {}", e)))?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::thread;
    use std::time::{Duration, SystemTime};

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn create_temp_dir() -> (TempDirGuard, std::path::PathBuf) {
        let unique_id = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir_path = std::env::temp_dir().join(format!("buccaneer_ipc_test_{}", unique_id));
        fs::create_dir_all(&dir_path).unwrap();
        (TempDirGuard(dir_path.clone()), dir_path)
    }

    #[test]
    fn test_stale_socket_cleanup() {
        let (_guard, dir_path) = create_temp_dir();
        let socket_path = dir_path.join("test_stale.sock");

        // Create a dummy regular file where the socket should be
        fs::write(&socket_path, "dummy data").unwrap();
        assert!(socket_path.exists());

        // bind_socket should detect it's not a live socket, remove it, and bind successfully
        let listener = bind_socket(&socket_path);
        assert!(listener.is_ok());
        assert!(socket_path.exists());
    }

    #[test]
    fn test_multi_daemon_lockout() {
        let (_guard, dir_path) = create_temp_dir();
        let socket_path = dir_path.join("test_lockout.sock");

        let _listener = bind_socket(&socket_path).expect("First bind should succeed");

        // Attempting to bind a second daemon while the first is open should fail
        let second_bind = bind_socket(&socket_path);
        assert!(second_bind.is_err());
        let err_msg = second_bind.err().unwrap().to_string();
        assert!(err_msg.contains("Daemon is already running"));
    }

    #[test]
    fn test_client_server_roundtrip() {
        let (_guard, dir_path) = create_temp_dir();
        let socket_path = dir_path.join("test_roundtrip.sock");
        let socket_path_clone = socket_path.clone();

        let listener = bind_socket(&socket_path).expect("Bind should succeed");

        let server_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("Should accept connection");
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            // Receive GetState command from client
            let cmd: Option<ClientMessage> =
                receive_message(&mut reader).expect("Should read command");
            assert_eq!(cmd, Some(ClientMessage::GetState));

            // Send StateSnapshot back
            let state = AppState {
                regulators: vec![RegulatorState {
                    name: "Test Loop".to_string(),
                    device_name: "Mock Device".to_string(),
                    target: 45.0,
                    temp_history: vec![(0.0, 42.0)],
                    fan_history: vec![50],
                    status_text: "OK".to_string(),
                    all_temperatures: HashMap::new(),
                }],
                global_snapshot: DeviceSnapshot::default(),
            };
            send_message(&mut stream, &ServerMessage::StateSnapshot(state))

                .expect("Should send state");
        });

        thread::sleep(Duration::from_millis(50)); // Allow server thread to reach accept()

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
